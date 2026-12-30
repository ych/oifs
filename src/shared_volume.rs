//! Lock-free / sharded multi-threaded, daemonless shared-disk container API
//! built on top of [`crate::shared_lock`].
//!
//! - [`SharedVolume`] (`Clone + Send + Sync`): holds NO outer `RwLock` over the
//!   image. It opens strictly in `StorageMode::FileIo` (zero `mmap`, zero sidecar
//!   files), bypasses the 4 KiB `MetadataBlockCache` for 256-byte inode slot I/O
//!   to avoid false sharing between neighbor inodes across processes, and uses
//!   optimistic CRC32C + `inode.generation` directory lookup.
//! - [`SharedFileReader`] (`Send + Sync`): acquires a refcounted Level 1 shared
//!   lock on the file's 256-byte inode slot at open time and serves `read_at` /
//!   `read_all` with zero extra locks or `fcntl` syscalls.
//! - [`SharedFileWriter`] (`Send + !Sync`): enforces single-thread and
//!   single-process exclusivity per non-readonly file at both compile time
//!   (`!Sync` + `&mut self`) and runtime (64-shard `has_writer` + kernel 256-byte
//!   `F_WRLCK`). Compression, filtering, encryption, and CoW staging run outside
//!   any shared lock; only block allocation and ordered WAL v2 commit briefly
//!   acquire the Level 2 `[inode_bitmap, inode_table)` lock.

use std::cell::Cell;
use std::fs::File;
use std::io;
use std::marker::PhantomData;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, RwLock};

#[path = "shared_batch.rs"]
mod batch;
#[path = "shared_chunked.rs"]
mod chunked;
pub use batch::SharedWriteBatch;

use std::collections::BTreeMap;

use crate::directory::{
    DIR_BLOCK_DATA_LIMIT_CRC, DirectoryEntry, DirectoryIterator, dir_block_payload_slice_raw,
    find_entry_in_block_with_hash, find_insert_offset_in_block, hash_filename,
    remove_entry_in_block_bytes, seal_dir_block, validate_filename,
};
use crate::disk::caches::{
    BoundedInodeCache, ChunkReadCache, DecodedBlobCache, DirIndex, INODE_CACHE_CAPACITY,
    ShardedDirCache,
};
use crate::disk::{CompressionMode, DiskManager, DiskManagerError, DurabilityMode, SeekWhence};
use crate::encryption::{
    ENCRYPTION_SCHEME_AES256_GCM_V3, EncryptionCipher, EncryptionKey, compute_superblock_mac,
    decrypt_data_for_scheme, decrypt_filename_authenticated, encrypt_data_for_scheme,
    encrypt_filename_for_scheme, file_aad_for_scheme_stack, generate_nonce, verify_superblock_mac,
};
use crate::filters::{FilterConfig, apply_filters_cow, unapply_filters_in_place};
use crate::inode::{
    BlockPath, CHUNK_SIZE_64K, ChunkEntry, DIRECT_BLOCKS, FileType, INODE_FLAG_LARGE_DIR,
    INODE_FLAG_SEEKABLE_64K, Inode, PTRS_PER_BLOCK, PTRS_PER_BLOCK_CRC, seal_indirect_block,
    verify_indirect_block,
};
use crate::inode_format::{INODE_FORMAT_V2, INODE_SLOT_SIZE, decode_for, encode_v2};
use crate::journal::{
    JOURNAL_HEADER_LEN, JOURNAL_RESERVED_BLOCKS, JournalRing, JournalState, MetadataOp,
    TX_HEADER_LEN,
};
use crate::shared_lock::{
    EffectiveCoherence, InodeReadLease, InodeWriteLease, OpenWriteBehavior, PathWalkMode,
    SharedDiskOptions, VolumeLockCoord, alloc_wal_lock_range, detect_network_fs,
    inode_slot_lock_range, probe_byte_range_locking, recovery_lock_range, resolve_coherence,
    sort_dedup_inode_ids,
};
use crate::storage::{
    ImageBacking, file_read_exact_at, file_write_all_at, posix_fadvise_dontneed,
};
use crate::superblock::{
    FEATURE_INCOMPAT_METADATA_CRC, FeatureCompatDecision, FeatureFlagsHeader, SuperBlock,
};
use crate::metrics::{LatencyHistogram, LatencyStats};
use crate::xattr::{XattrBlock, validate_xattr_flags, validate_xattr_name};
use crate::zstd_pool::{compress_frame, decompress_frame_to_vec, par_for_index};
use crate::{BLOCK_SIZE, CachePadded, FxHashMap};

const NUM_DIR_GEN_SHARDS: usize = 64;
const MAX_DIR_DEPTH: usize = 64;
const SHARED_PAGE_CACHE_SHARDS: usize = 64;
const SHARED_PAGE_CACHE_PAGES_PER_SHARD: usize = 32; // 64 * 32 * 4 KiB = 8 MiB max per active volume (lazy)
const SHARED_PAGE_CACHE_BYPASS_BYTES: usize = 64 * 1024;
const MAX_COALESCED_EXTENT_BLOCKS: usize = 256; // 1 MiB per pread syscall
/// Payloads strictly larger than 64 KiB use 2-Phase CoW (brief Level 2 reserve,
/// lock-free contiguous data + indirect block streaming, brief Level 2 atomic commit).
pub(crate) const TWO_PHASE_COW_THRESHOLD_BYTES: usize = 64 * 1024;

/// RAII rollback guard for 2-Phase CoW and batched writes: if the writer drops
/// early (error or unwind) before disarming, it re-acquires Level 2, syncs WAL
/// state, and clears every reserved inode/data bitmap bit.
struct ReservedResourcesGuard<'a> {
    vol: &'a SharedVolumeInner,
    reserved_inodes: Vec<u64>,
    reserved_blocks: Vec<u64>,
    armed: bool,
}

impl<'a> ReservedResourcesGuard<'a> {
    #[inline]
    fn blocks(
        vol: &'a SharedVolumeInner,
        reserved_blocks: Vec<u64>,
        armed: bool,
    ) -> Self {
        Self {
            vol,
            reserved_inodes: Vec::new(),
            reserved_blocks,
            armed,
        }
    }

    #[inline]
    fn inodes_and_blocks(
        vol: &'a SharedVolumeInner,
        reserved_inodes: Vec<u64>,
        reserved_blocks: Vec<u64>,
        armed: bool,
    ) -> Self {
        Self {
            vol,
            reserved_inodes,
            reserved_blocks,
            armed,
        }
    }

    #[inline]
    fn arm_inodes_and_blocks(
        &mut self,
        reserved_inodes: Vec<u64>,
        reserved_blocks: Vec<u64>,
    ) {
        self.reserved_inodes = reserved_inodes;
        self.reserved_blocks = reserved_blocks;
        self.armed = !self.reserved_inodes.is_empty() || !self.reserved_blocks.is_empty();
    }

    #[inline]
    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for ReservedResourcesGuard<'_> {
    fn drop(&mut self) {
        if !self.armed || (self.reserved_inodes.is_empty() && self.reserved_blocks.is_empty()) {
            return;
        }
        let Ok(_wal) = self.vol.acquire_alloc_wal_timed() else {
            return;
        };
        let file = self.vol.coord.file_arc();
        let mut hints = crate::lock_unpoisoned(&self.vol.alloc_hints);
        let Ok(sb_snap) = self.vol.sync_alloc_state_and_wal(&file, &mut hints) else {
            return;
        };
        if !self.reserved_inodes.is_empty() {
            let mut ib_buf = std::mem::take(&mut hints.ib_scratch);
            if load_inode_bitmap_into(&file, &sb_snap, &mut ib_buf).is_ok() {
                for &id in &self.reserved_inodes {
                    set_bitmap_bit(&mut ib_buf, id as usize, false);
                }
                let _ = write_dirty_inode_bitmap_pages(
                    &file,
                    &sb_snap,
                    &ib_buf,
                    self.reserved_inodes.iter().copied(),
                );
            }
            hints.ib_scratch = ib_buf;
        }
        if !self.reserved_blocks.is_empty() {
            let mut db_buf = std::mem::take(&mut hints.db_scratch);
            if load_data_bitmap_into(&file, &sb_snap, &mut db_buf).is_ok() {
                for &b in &self.reserved_blocks {
                    if SharedVolumeInner::is_data_block(&sb_snap, b) {
                        set_bitmap_bit(&mut db_buf, (b - sb_snap.data_block_start) as usize, false);
                    }
                }
                let _ = write_dirty_data_bitmap_pages(
                    &file,
                    &sb_snap,
                    &db_buf,
                    self.reserved_blocks.iter().copied(),
                );
            }
            hints.db_scratch = db_buf;
        }
        if self.vol.coherence == EffectiveCoherence::NetworkStrict {
            let _ = file.sync_data();
        }
    }
}

pub(crate) use oifs_verified_extents::{
    estimate_indirect_blocks_needed, plan_dir_entry_insert, try_for_each_chunk_range,
    try_for_each_phys_run,
};

/// Returns `true` when an inode slot is allocated, unreachable from `root_inode`,
/// and is not `root_inode` itself.
#[inline]
pub(crate) fn is_orphan_inode(
    allocated: bool,
    reachable: bool,
    inode_id: u64,
    root_inode: u64,
) -> bool {
    allocated && !reachable && inode_id != root_inode
}

/// Encodes a directory entry directly into `buf[ins_off..end]` within `[0, payload_limit)`
/// using the Verus-verified [`plan_dir_entry_insert`] bounds check.
///
/// Guarantees that bytes in `buf[payload_limit..]` (such as an `ODIR` CRC32C trailer)
/// are never touched on success or failure.
pub(crate) fn encode_dir_entry_at(
    buf: &mut [u8],
    ins_off: usize,
    payload_limit: usize,
    inode_id: u64,
    hash: u64,
    name_bytes: &[u8],
) -> Option<usize> {
    if payload_limit > buf.len() {
        return None;
    }
    let span = plan_dir_entry_insert(
        ins_off,
        name_bytes.len(),
        DirectoryEntry::MAX_FILENAME_LEN,
        payload_limit,
    )?;
    buf[span.start..span.start + 8].copy_from_slice(&inode_id.to_le_bytes());
    buf[span.start + 8..span.start + 16].copy_from_slice(&hash.to_le_bytes());
    buf[span.start + 16..span.start + 18]
        .copy_from_slice(&(name_bytes.len() as u16).to_le_bytes());
    buf[span.start + 18..span.end].copy_from_slice(name_bytes);
    Some(span.end)
}

/// Result of staging a directory entry insertion, including any newly allocated
/// or modified `OIND` indirect pointer blocks.
pub(crate) struct DirInsertPlan {
    pub(crate) dir_blk_phys: u64,
    pub(crate) dir_blk_bytes: [u8; BLOCK_SIZE],
    pub(crate) indirect_writes: Vec<(u64, [u8; BLOCK_SIZE])>,
    pub(crate) newly_allocated: Vec<u64>,
}

/// Snapshot observability counters for a [`SharedVolume`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct SharedVolumeMetrics {
    pub lock_wait: LatencyStats,
    pub dir_cache_hits: u64,
    pub dir_cache_misses: u64,
    pub single_phase_cow_commits: u64,
    pub two_phase_cow_commits: u64,
    pub orphan_blocks_reclaimed: u64,
}

#[inline]
fn dir_gen_shard_idx(dir_id: u64) -> usize {
    let h = dir_id.wrapping_mul(0x9E37_79B9_7F4A_7C15);
    ((h >> 58) as usize) & (NUM_DIR_GEN_SHARDS - 1)
}

#[derive(Default)]
struct AllocHints {
    free_inode_hint: u64,
    free_block_hint: u64,
    last_tx_seq: u64,
    wal_scratch: Vec<u8>,
    ib_scratch: Vec<u8>,
    db_scratch: Vec<u8>,
}

type PageKey = (u64, u64, u64); // (inode_id, generation, logical_blk_idx)

struct PageCacheEntry {
    key: PageKey,
    data: Box<[u8; BLOCK_SIZE]>,
    referenced: AtomicBool,
}

struct PageCacheShard {
    map: FxHashMap<PageKey, usize>,
    entries: Vec<PageCacheEntry>,
    clock_hand: usize,
    cap: usize,
}

impl PageCacheShard {
    fn new(cap: usize) -> Self {
        Self {
            map: FxHashMap::default(),
            entries: Vec::new(),
            clock_hand: 0,
            cap,
        }
    }

    fn insert(&mut self, key: PageKey, data: Box<[u8; BLOCK_SIZE]>) {
        if let Some(&idx) = self.map.get(&key) {
            self.entries[idx].data = data;
            self.entries[idx].referenced.store(true, Ordering::Relaxed);
            return;
        }
        if self.entries.len() < self.cap {
            let idx = self.entries.len();
            self.entries.push(PageCacheEntry {
                key,
                data,
                referenced: AtomicBool::new(true),
            });
            self.map.insert(key, idx);
            return;
        }
        if self.cap == 0 {
            return;
        }
        let len = self.entries.len();
        let mut idx = self.clock_hand % len;
        loop {
            if !self.entries[idx].referenced.swap(false, Ordering::Relaxed) {
                let old_key = self.entries[idx].key;
                self.map.remove(&old_key);
                self.entries[idx].key = key;
                self.entries[idx].data = data;
                self.entries[idx].referenced.store(true, Ordering::Relaxed);
                self.map.insert(key, idx);
                self.clock_hand = (idx + 1) % len;
                return;
            }
            idx = (idx + 1) % len;
        }
    }

    fn invalidate_inode(&mut self, inode_id: u64) {
        if self.entries.is_empty() {
            return;
        }
        let before = self.entries.len();
        self.entries.retain(|e| e.key.0 != inode_id);
        if self.entries.len() != before {
            self.map.clear();
            for (idx, e) in self.entries.iter().enumerate() {
                self.map.insert(e.key, idx);
            }
            if !self.entries.is_empty() {
                self.clock_hand %= self.entries.len();
            } else {
                self.clock_hand = 0;
            }
        }
    }
}

/// 64-shard generation-keyed Second-Chance Clock page cache for [`SharedVolume`].
///
/// Keyed by `(inode_id, generation, logical_blk_idx)` so stale data can never be
/// served even when another process mutates the file over Local FS, NFS, or Lustre.
/// Lazy-allocated so idle volumes in [`crate::SharedImagePool`] consume zero page buffers.
struct SharedPageCache {
    shards: Box<[CachePadded<RwLock<PageCacheShard>>]>,
}

impl SharedPageCache {
    fn new() -> Self {
        let mut shards = Vec::with_capacity(SHARED_PAGE_CACHE_SHARDS);
        for _ in 0..SHARED_PAGE_CACHE_SHARDS {
            shards.push(CachePadded::new(RwLock::new(PageCacheShard::new(
                SHARED_PAGE_CACHE_PAGES_PER_SHARD,
            ))));
        }
        Self {
            shards: shards.into_boxed_slice(),
        }
    }

    #[inline]
    fn shard_idx(inode_id: u64, blk_idx: u64) -> usize {
        let h = inode_id
            .wrapping_mul(0x9E37_79B9_7F4A_7C15)
            .wrapping_add(blk_idx.wrapping_mul(0xBF58_476D_1CE4_E5B9));
        ((h >> 58) as usize) & (SHARED_PAGE_CACHE_SHARDS - 1)
    }

    #[inline]
    fn get_into(
        &self,
        inode_id: u64,
        generation: u64,
        blk_idx: u64,
        in_blk: usize,
        dst: &mut [u8],
    ) -> bool {
        let shard = &self.shards[Self::shard_idx(inode_id, blk_idx)];
        let guard = crate::read_unpoisoned(shard);
        let key = (inode_id, generation, blk_idx);
        if let Some(&idx) = guard.map.get(&key) {
            let entry = &guard.entries[idx];
            entry.referenced.store(true, Ordering::Relaxed);
            dst.copy_from_slice(&entry.data[in_blk..in_blk + dst.len()]);
            return true;
        }
        false
    }

    #[inline]
    fn insert(&self, inode_id: u64, generation: u64, blk_idx: u64, data: Box<[u8; BLOCK_SIZE]>) {
        let shard = &self.shards[Self::shard_idx(inode_id, blk_idx)];
        crate::write_unpoisoned(shard).insert((inode_id, generation, blk_idx), data);
    }

    fn invalidate_inode(&self, inode_id: u64) {
        for shard in self.shards.iter() {
            if crate::read_unpoisoned(shard).entries.is_empty() {
                continue;
            }
            crate::write_unpoisoned(shard).invalidate_inode(inode_id);
        }
    }

    fn clear(&self) {
        for shard in self.shards.iter() {
            let mut guard = crate::write_unpoisoned(shard);
            guard.map.clear();
            guard.entries.clear();
            guard.clock_hand = 0;
        }
    }
}

/// Per-`SharedFileReader` indirect-block pointer cache (`Send + Sync`).
///
/// Safe with zero invalidation because `SharedFileReader` holds a Level 1 shared lock
/// (`F_RDLCK`) for its entire lifetime, preventing any mutation of the file's block tree.
#[derive(Default)]
struct IndirectReadCache {
    sib: OnceLock<Box<[u64; PTRS_PER_BLOCK]>>,
    dib: OnceLock<Box<[u64; PTRS_PER_BLOCK]>>,
    tib: OnceLock<Box<[u64; PTRS_PER_BLOCK]>>,
    sub_blocks: RwLock<FxHashMap<u64, Arc<[u64; PTRS_PER_BLOCK]>>>,
}

type DirGenShard = CachePadded<RwLock<FxHashMap<u64, u64>>>;

struct SharedVolumeInner {
    coord: Arc<VolumeLockCoord>,
    backing_path: PathBuf,
    read_only: bool,
    coherence: EffectiveCoherence,
    opts: SharedDiskOptions,
    sb: RwLock<SuperBlock>,
    file_len: AtomicU64,
    metadata_crc: bool,
    encryption_key: Option<EncryptionKey>,
    inode_cache: BoundedInodeCache,
    dir_cache: ShardedDirCache,
    dir_gens: Box<[DirGenShard]>,
    chunk_read_cache: ChunkReadCache,
    decoded_blob_cache: DecodedBlobCache,
    page_cache: SharedPageCache,
    alloc_hints: Mutex<AllocHints>,
    lock_wait: LatencyHistogram,
    single_phase_cow_commits: CachePadded<AtomicU64>,
    two_phase_cow_commits: CachePadded<AtomicU64>,
    orphan_blocks_reclaimed: CachePadded<AtomicU64>,
    sb_fstat_probes: CachePadded<AtomicU64>,
}

/// Lock-free / sharded shared-disk volume supporting concurrent multi-process
/// and multi-threaded access over Local FS, NFSv3/v4, and Lustre with zero
/// sidecar files.
#[derive(Clone)]
pub struct SharedVolume {
    inner: Arc<SharedVolumeInner>,
}

/// Pinned shared-read handle to a single regular file (`Send + Sync`).
///
/// Holds a refcounted Level 1 shared lock on the file's 256-byte inode slot for
/// its lifetime; all `read_at` / `read_all` calls execute with zero additional
/// locks or `fcntl` syscalls.
pub struct SharedFileReader {
    vol: Arc<SharedVolumeInner>,
    _lease: InodeReadLease,
    inode_id: u64,
    inode: Inode,
    is_raw: bool,
    ind_cache: IndirectReadCache,
}

/// Exclusive write handle to a single regular file (`Send + !Sync`).
///
/// Guarantees at both compile time (`!Sync` + `&mut self`) and runtime (64-shard
/// in-process `has_writer` + kernel 256-byte `F_WRLCK`) that a non-readonly file
/// is open for writing by at most one thread and one process at a time.
///
/// Changes are staged locally and committed atomically via CoW + ordered WAL v2
/// when [`Self::commit`] (or [`Self::commit_if_generation`]) is called. Dropping
/// without committing leaves the on-disk file completely unchanged.
pub struct SharedFileWriter {
    vol: Arc<SharedVolumeInner>,
    _lease: InodeWriteLease,
    inode_id: u64,
    base_inode: Inode,
    staged: Option<Vec<u8>>,
    staged_chunks: BTreeMap<usize, Vec<u8>>,
    staged_size: Option<u64>,
    compression: CompressionMode,
    filters: FilterConfig,
    _not_sync: PhantomData<Cell<()>>,
}

const _: () = {
    const fn assert_send<T: Send>() {}
    const fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<SharedVolume>();
    assert_send_sync::<SharedFileReader>();
    assert_send::<SharedFileWriter>();
};

// -----------------------------------------------------------------------------
// SharedVolume constructors & accessors
// -----------------------------------------------------------------------------

impl SharedVolume {
    /// Creates a new v3 journaled unencrypted image (with `FEATURE_INCOMPAT_METADATA_CRC`)
    /// and opens it as a [`SharedVolume`].
    pub fn create<P: AsRef<Path>>(
        path: P,
        total_size: u64,
        opts: SharedDiskOptions,
    ) -> Result<Self, DiskManagerError> {
        validate_shared_options(&opts)?;
        let path_ref = path.as_ref();
        {
            let dm = DiskManager::open_file_io_journaled(path_ref, total_size)?;
            drop(dm);
        }
        Self::open(path_ref, opts)
    }

    /// Creates a new v3 journaled encrypted image and opens it as a [`SharedVolume`].
    pub fn create_with_password<P: AsRef<Path>>(
        path: P,
        total_size: u64,
        password: &str,
        cipher: EncryptionCipher,
        opts: SharedDiskOptions,
    ) -> Result<Self, DiskManagerError> {
        validate_shared_options(&opts)?;
        let path_ref = path.as_ref();
        {
            let dm = DiskManager::create_encrypted_with_cipher(
                path_ref,
                total_size,
                password,
                true,
                crate::storage::StorageMode::FileIo,
                cipher,
            )?;
            drop(dm);
        }
        Self::open_with_password(path_ref, password, opts)
    }

    /// Opens an existing journaled unencrypted image for shared multi-process read/write access.
    pub fn open<P: AsRef<Path>>(
        path: P,
        opts: SharedDiskOptions,
    ) -> Result<Self, DiskManagerError> {
        Self::open_internal(path.as_ref(), None, false, opts)
    }

    /// Opens an existing journaled encrypted image for shared multi-process read/write access.
    pub fn open_with_password<P: AsRef<Path>>(
        path: P,
        password: &str,
        opts: SharedDiskOptions,
    ) -> Result<Self, DiskManagerError> {
        Self::open_internal(path.as_ref(), Some(password), false, opts)
    }

    /// Opens an existing unencrypted image in shared read-only mode.
    ///
    /// Unlike `DiskManager::open_read_only` (which holds a persistent whole-file
    /// `F_RDLCK`), this mode holds zero locks when idle and takes brief per-inode
    /// shared leases on open, so occasional writers are never blocked.
    pub fn open_read_only<P: AsRef<Path>>(
        path: P,
        opts: SharedDiskOptions,
    ) -> Result<Self, DiskManagerError> {
        Self::open_internal(path.as_ref(), None, true, opts)
    }

    /// Opens an existing encrypted image in shared read-only mode without blocking writers.
    pub fn open_read_only_with_password<P: AsRef<Path>>(
        path: P,
        password: &str,
        opts: SharedDiskOptions,
    ) -> Result<Self, DiskManagerError> {
        Self::open_internal(path.as_ref(), Some(password), true, opts)
    }

    fn open_internal(
        path: &Path,
        password: Option<&str>,
        read_only: bool,
        opts: SharedDiskOptions,
    ) -> Result<Self, DiskManagerError> {
        validate_shared_options(&opts)?;
        let backing_path = crate::session::canonicalize_path(path);
        let coord = VolumeLockCoord::open_or_get(&backing_path, !read_only)?;
        let file = coord.file_arc();

        let is_net = detect_network_fs(&file);
        let coherence = resolve_coherence(opts.coherence, is_net);

        let file_len = file.metadata()?.len();
        if file_len < BLOCK_SIZE as u64 {
            return Err(DiskManagerError::FileTooSmall);
        }

        // Probe byte-range locking support before doing any work (fail-loud on e.g. Lustre noflock).
        probe_byte_range_locking(
            &file,
            crate::shared_lock::ByteRange {
                start: 0,
                len: BLOCK_SIZE as u64,
            },
        )?;

        let mut block0 = [0u8; BLOCK_SIZE];
        file_read_exact_at(&file, 0, &mut block0)?;
        let sb: SuperBlock = bincode::deserialize(&block0)?;
        let img_len_usize = usize::try_from(file_len).map_err(|_| {
            DiskManagerError::CorruptedSuperblock("Image size exceeds platform address space")
        })?;
        sb.validate(img_len_usize)
            .map_err(DiskManagerError::CorruptedSuperblock)?;

        if !read_only && !sb.has_journal_layout() {
            return Err(DiskManagerError::Io(io::Error::new(
                io::ErrorKind::InvalidInput,
                "SharedVolume writable mode requires a journaled (WAL v2) image",
            )));
        }

        let feature_opt = FeatureFlagsHeader::decode_from_block0(&block0, sb.encrypted)
            .map_err(DiskManagerError::CorruptedSuperblock)?;
        let (feature_flags, feature_mac) = match feature_opt {
            Some((h, mac)) => {
                match h.classify_mount_compatibility() {
                    FeatureCompatDecision::ReadWrite => {}
                    FeatureCompatDecision::ForceReadOnly { .. } if read_only => {}
                    FeatureCompatDecision::ForceReadOnly { .. } => {
                        return Err(DiskManagerError::ReadOnly);
                    }
                    FeatureCompatDecision::Incompatible { unknown_incompat } => {
                        return Err(DiskManagerError::IncompatibleFeatures { unknown_incompat });
                    }
                }
                (h, Some(mac))
            }
            None => (FeatureFlagsHeader::default(), None),
        };
        let metadata_crc = (feature_flags.incompat_flags & FEATURE_INCOMPAT_METADATA_CRC) != 0;

        let encryption_key = if sb.encrypted {
            let pwd = password.ok_or(DiskManagerError::PasswordRequired)?;
            let keyslots = crate::keyslot::KeyslotTable::decode_from_block0(&block0)
                .map_err(DiskManagerError::CorruptedSuperblock)?;
            let key = if let Some(ref table) = keyslots {
                table.unwrap_dek_with_password(pwd).map_err(|e| match e {
                    crate::encryption::EncryptionError::DecryptionFailed => {
                        DiskManagerError::DecryptionFailed
                    }
                    other => DiskManagerError::Encryption(other),
                })?
            } else {
                crate::encryption::derive_key(pwd, &sb.encryption_salt)?
            };
            if !read_only && DiskManager::is_legacy_v1_encryption_write_frozen(&sb) {
                return Err(DiskManagerError::ReadOnly);
            }
            if sb.has_header_mac() && !verify_superblock_mac(&key, &sb) {
                return Err(DiskManagerError::DecryptionFailed);
            }
            if sb.encryption_version >= ENCRYPTION_SCHEME_AES256_GCM_V3 && !sb.has_header_mac() {
                return Err(DiskManagerError::DecryptionFailed);
            }
            if let Some(ref table) = keyslots
                && !table.verify_mac(&key, &sb)
            {
                return Err(DiskManagerError::DecryptionFailed);
            }
            if feature_mac.is_some() {
                let raw_feat: &[u8; crate::superblock::FEATURE_FLAGS_LEN] = block0
                    [crate::superblock::FEATURE_FLAGS_OFFSET
                        ..crate::superblock::FEATURE_FLAGS_OFFSET
                            + crate::superblock::FEATURE_FLAGS_LEN]
                    .try_into()
                    .expect("64-byte feature flags slot");
                if !FeatureFlagsHeader::verify_mac(raw_feat, &sb, &key) {
                    return Err(DiskManagerError::DecryptionFailed);
                }
            }
            Some(key)
        } else {
            if password.is_some() {
                return Err(DiskManagerError::NotEncrypted);
            }
            None
        };

        let mut dir_gens = Vec::with_capacity(NUM_DIR_GEN_SHARDS);
        for _ in 0..NUM_DIR_GEN_SHARDS {
            dir_gens.push(CachePadded::new(RwLock::new(FxHashMap::default())));
        }

        let inner = Arc::new(SharedVolumeInner {
            coord,
            backing_path,
            read_only,
            coherence,
            opts,
            sb: RwLock::new(sb),
            file_len: AtomicU64::new(file_len),
            metadata_crc,
            encryption_key,
            inode_cache: BoundedInodeCache::with_capacity(INODE_CACHE_CAPACITY),
            dir_cache: ShardedDirCache::new(),
            dir_gens: dir_gens.into_boxed_slice(),
            chunk_read_cache: ChunkReadCache::new(),
            decoded_blob_cache: DecodedBlobCache::new(),
            page_cache: SharedPageCache::new(),
            alloc_hints: Mutex::new(AllocHints::default()),
            lock_wait: LatencyHistogram::new(),
            single_phase_cow_commits: CachePadded::new(AtomicU64::new(0)),
            two_phase_cow_commits: CachePadded::new(AtomicU64::new(0)),
            orphan_blocks_reclaimed: CachePadded::new(AtomicU64::new(0)),
            sb_fstat_probes: CachePadded::new(AtomicU64::new(0)),
        });

        // Pre-MAC encrypted images authenticate by checking encrypted root directory entries.
        if sb.encrypted
            && !sb.has_header_mac()
            && let Some(ref key) = inner.encryption_key
        {
            let root_inode = inner.read_inode_direct(sb.root_inode)?;
            let entries = inner.read_raw_dir_entries(&root_inode)?;
            let mut total_enc = 0usize;
            let mut valid_enc = 0usize;
            for entry in &entries {
                if entry.name.starts_with("_e_") {
                    total_enc += 1;
                    if decrypt_filename_authenticated(
                        key,
                        sb.root_inode,
                        &entry.name,
                        sb.encryption_version,
                    )
                    .is_ok()
                    {
                        valid_enc += 1;
                    }
                }
            }
            if total_enc > 0 && valid_enc != total_enc {
                return Err(DiskManagerError::DecryptionFailed);
            }
        }

        // Refuse read-only mounts of unrecovered dirty journals so callers never read stale state.
        if read_only
            && sb.has_journal_layout()
            && let Some(state) = read_journal_state(&file, &sb)?
            && (!state.cleanly_unmounted || state.head != state.tail)
        {
            return Err(DiskManagerError::ReadOnly);
        }

        // If writable and WAL shows uncheckpointed frames, recover under full metadata lock.
        if !read_only
            && sb.has_journal_layout()
            && let Some(state) = read_journal_state(&file, &sb)?
        {
            if !state.cleanly_unmounted || state.head != state.tail {
                let rec_range = recovery_lock_range(&sb).ok_or(
                    DiskManagerError::CorruptedSuperblock("Invalid recovery lock range"),
                )?;
                let _rec = inner.coord.acquire_recovery(rec_range, opts.lock_timeout)?;
                inner.recover_wal_and_refresh(&file)?;
            } else {
                crate::lock_unpoisoned(&inner.alloc_hints).last_tx_seq = state.tx_seq;
            }
        }

        Ok(Self { inner })
    }

    #[inline]
    pub fn is_read_only(&self) -> bool {
        self.inner.read_only
    }

    #[inline]
    pub fn coherence_mode(&self) -> EffectiveCoherence {
        self.inner.coherence
    }

    #[inline]
    pub fn backing_path(&self) -> &Path {
        &self.inner.backing_path
    }

    #[inline]
    pub fn superblock(&self) -> SuperBlock {
        *crate::read_unpoisoned(&self.inner.sb)
    }

    /// Returns a snapshot of lock-wait latency, directory cache, CoW commit, and
    /// orphan-reclaim counters for this volume handle.
    pub fn metrics_snapshot(&self) -> SharedVolumeMetrics {
        let dir_metrics = self.inner.dir_cache.metrics_snapshot();
        SharedVolumeMetrics {
            lock_wait: self.inner.lock_wait.snapshot(),
            dir_cache_hits: dir_metrics.hits,
            dir_cache_misses: dir_metrics.misses,
            single_phase_cow_commits: self
                .inner
                .single_phase_cow_commits
                .load(Ordering::Relaxed),
            two_phase_cow_commits: self.inner.two_phase_cow_commits.load(Ordering::Relaxed),
            orphan_blocks_reclaimed: self
                .inner
                .orphan_blocks_reclaimed
                .load(Ordering::Relaxed),
        }
    }

    #[doc(hidden)]
    pub fn debug_sb_fstat_probes(&self) -> u64 {
        self.inner.sb_fstat_probes.load(Ordering::Relaxed)
    }

    /// Returns `true` when this pooled handle is the sole `SharedVolume` reference
    /// and holds zero active read/write/allocator/recovery leases.
    #[inline]
    pub(crate) fn is_idle_for_eviction(&self) -> bool {
        Arc::strong_count(&self.inner) == 1 && self.inner.coord.active_lease_count() == 0
    }

    /// Walks all reachable inodes from `sb.root_inode` under the exclusive full-metadata
    /// recovery lock and reclaims both unreachable allocated orphan inode slots (e.g.,
    /// reserved by a writer that received `SIGKILL` during Phase B of a 2-phase
    /// `SharedWriteBatch`) and unreferenced allocated data bitmap bits (e.g., blocks
    /// reserved during Phase 2 of a large-file 2-Phase CoW write).
    ///
    /// Returns the number of reclaimed orphan data blocks.
    pub fn reclaim_orphan_blocks(&self) -> Result<u64, DiskManagerError> {
        const RECLAIM_WAL_CHUNK_OPS: usize = 2048;
        enum ReclaimItem {
            Inode(u64),
            DataBlock(u64),
        }

        if self.inner.read_only {
            return Err(DiskManagerError::ReadOnly);
        }
        let sb_snap = self.superblock();
        let rec_range = recovery_lock_range(&sb_snap)
            .ok_or(DiskManagerError::CorruptedSuperblock("Invalid recovery lock range"))?;
        let t0 = std::time::Instant::now();
        let _rec = self
            .inner
            .coord
            .acquire_recovery(rec_range, self.inner.opts.lock_timeout)?;
        self.inner
            .lock_wait
            .record(t0.elapsed().as_nanos().min(u64::MAX as u128) as u64);

        let file = self.inner.coord.file_arc();
        let mut hints = crate::lock_unpoisoned(&self.inner.alloc_hints);
        let _ = self.inner.refresh_superblock_if_grown(&file)?;
        let mut sb = self.inner.sync_alloc_state_and_wal(&file, &mut hints)?;
        let mut ib_buf = std::mem::take(&mut hints.ib_scratch);
        let mut db_buf = std::mem::take(&mut hints.db_scratch);
        load_inode_bitmap_into(&file, &sb, &mut ib_buf)?;
        load_data_bitmap_into(&file, &sb, &mut db_buf)?;

        let data_cap = sb.block_count.saturating_sub(sb.data_block_start) as usize;
        let mut live = vec![false; data_cap];
        let inode_limit = sb.usable_inode_count() as usize;
        let mut reachable = vec![false; inode_limit];
        let mut worklist = Vec::new();
        if (sb.root_inode as usize) < inode_limit {
            reachable[sb.root_inode as usize] = true;
            worklist.push(sb.root_inode);
        }
        while let Some(inode_id) = worklist.pop() {
            let inode = self.inner.read_inode_direct(inode_id)?;
            for b in self.inner.collect_inode_all_blocks(&file, &mut sb, &inode)? {
                if b >= sb.data_block_start && b < sb.block_count {
                    live[(b - sb.data_block_start) as usize] = true;
                }
            }
            if inode.xattr_block >= sb.data_block_start && inode.xattr_block < sb.block_count {
                live[(inode.xattr_block - sb.data_block_start) as usize] = true;
            }
            if inode.mode == FileType::Directory {
                for entry in self.inner.read_raw_dir_entries(&inode)? {
                    let child = entry.inode as usize;
                    if child < inode_limit && !reachable[child] {
                        reachable[child] = true;
                        worklist.push(entry.inode);
                    }
                }
            }
        }

        let ib = crate::bitmap::BitmapRef::new(&ib_buf);
        let mut orphan_inodes = Vec::new();
        for (inode_id, &is_reachable) in reachable.iter().enumerate() {
            if is_orphan_inode(ib.get(inode_id), is_reachable, inode_id as u64, sb.root_inode) {
                orphan_inodes.push(inode_id as u64);
            }
        }

        let db = crate::bitmap::BitmapRef::new(&db_buf);
        let mut orphans = Vec::new();
        for (rel, &is_live) in live.iter().enumerate() {
            if !is_live && db.get(rel) {
                orphans.push(sb.data_block_start + rel as u64);
            }
        }
        if orphans.is_empty() && orphan_inodes.is_empty() {
            hints.ib_scratch = ib_buf;
            hints.db_scratch = db_buf;
            return Ok(0);
        }

        let mut items = Vec::with_capacity(orphan_inodes.len() + orphans.len());
        for &oid in &orphan_inodes {
            items.push(ReclaimItem::Inode(oid));
        }
        for &b in &orphans {
            items.push(ReclaimItem::DataBlock(b));
        }

        let zero_inode = Inode::new(FileType::File);
        try_for_each_chunk_range(items.len(), RECLAIM_WAL_CHUNK_OPS, |range| {
            let chunk = &items[range.start..range.end];
            let mut ops = Vec::with_capacity(chunk.len());
            let mut chunk_inodes = Vec::new();
            let mut chunk_blocks = Vec::new();
            for item in chunk {
                match *item {
                    ReclaimItem::Inode(oid) => {
                        set_bitmap_bit(&mut ib_buf, oid as usize, false);
                        ops.push(MetadataOp::SetInodeBitmap {
                            inode_id: oid,
                            allocated: false,
                        });
                        chunk_inodes.push(oid);
                    }
                    ReclaimItem::DataBlock(b) => {
                        set_bitmap_bit(&mut db_buf, (b - sb.data_block_start) as usize, false);
                        ops.push(MetadataOp::SetDataBitmap {
                            block_id: b,
                            allocated: false,
                        });
                        chunk_blocks.push(b);
                    }
                }
            }
            self.inner.flush_wal_and_checkpoint(
                &file,
                &sb,
                &mut hints,
                &ops,
                || {
                    for &oid in &chunk_inodes {
                        self.inner.write_inode_direct(&file, &sb, oid, &zero_inode)?;
                    }
                    if !chunk_inodes.is_empty() {
                        write_dirty_inode_bitmap_pages(
                            &file,
                            &sb,
                            &ib_buf,
                            chunk_inodes.iter().copied(),
                        )?;
                    }
                    if !chunk_blocks.is_empty() {
                        write_dirty_data_bitmap_pages(
                            &file,
                            &sb,
                            &db_buf,
                            chunk_blocks.iter().copied(),
                        )?;
                    }
                    Ok(())
                },
            )
        })?;
        hints.ib_scratch = ib_buf;
        hints.db_scratch = db_buf;

        for &oid in &orphan_inodes {
            self.inner.evict_inode_caches(oid);
        }

        let reclaimed = orphans.len() as u64;
        self.inner
            .orphan_blocks_reclaimed
            .fetch_add(reclaimed, Ordering::Relaxed);
        Ok(reclaimed)
    }

    // -------------------------------------------------------------------------
    // Directory lookup, stat, listing
    // -------------------------------------------------------------------------

    /// Resolves `path` to its `inode_id` using the configured [`PathWalkMode`].
    pub fn lookup(&self, path: &str) -> Result<u64, DiskManagerError> {
        let components = parse_path_components(path)?;
        let sb = self.superblock();
        let mut cur = sb.root_inode;
        for name in components {
            let inode = self.inner.read_inode_direct(cur)?;
            if inode.mode != FileType::Directory {
                return Err(io_not_found("Parent component is not a directory"));
            }
            cur = self
                .inner
                .dir_lookup_component(cur, &inode, name)?
                .ok_or_else(|| io_not_found("Path not found"))?;
        }
        Ok(cur)
    }

    /// Resolves `path` and returns `(inode_id, Inode)` from its on-disk 256-byte slot.
    pub fn stat(&self, path: &str) -> Result<(u64, Inode), DiskManagerError> {
        let inode_id = self.lookup(path)?;
        let inode = self.inner.read_inode_direct(inode_id)?;
        Ok((inode_id, inode))
    }

    /// Lists directory entries at `path` (decrypting filenames on encrypted images).
    pub fn list_dir(&self, path: &str) -> Result<Vec<DirectoryEntry>, DiskManagerError> {
        let dir_id = self.lookup(path)?;
        let sb = self.superblock();
        let range = inode_slot_lock_range(&sb, dir_id)
            .ok_or_else(|| io_invalid_input("Directory inode ID out of bounds"))?;
        let _lease =
            self.inner
                .coord
                .acquire_inode_read(dir_id, range, self.inner.opts.lock_timeout)?;
        let dir_inode = self.inner.read_inode_direct(dir_id)?;
        if dir_inode.mode != FileType::Directory {
            return Err(io_invalid_input("Target is not a directory"));
        }
        self.inner.read_dir_entries(dir_id, &dir_inode)
    }

    // -------------------------------------------------------------------------
    // File handle openers
    // -------------------------------------------------------------------------

    /// Opens an existing regular file at `path` for lock-free concurrent reading.
    pub fn open_read(&self, path: &str) -> Result<SharedFileReader, DiskManagerError> {
        let inode_id = self.lookup(path)?;
        self.open_read_inode(inode_id)
    }

    /// Opens an existing regular file by `inode_id` for lock-free concurrent reading.
    pub fn open_read_inode(&self, inode_id: u64) -> Result<SharedFileReader, DiskManagerError> {
        let sb = self.superblock();
        let range = inode_slot_lock_range(&sb, inode_id)
            .ok_or_else(|| io_invalid_input("Inode ID out of bounds"))?;
        let lease =
            self.inner
                .coord
                .acquire_inode_read(inode_id, range, self.inner.opts.lock_timeout)?;
        let inode = self.inner.read_inode_direct(inode_id)?;
        if inode.mode != FileType::File {
            return Err(io_invalid_input("Cannot open non-file inode for reading"));
        }
        if self.inner.is_forged_unencrypted_file(&inode) {
            return Err(DiskManagerError::DecryptionFailed);
        }
        if self.inner.opts.fadvise_dontneed_on_stale
            && self.inner.coherence == EffectiveCoherence::NetworkStrict
            && let Some(cached) = self.inner.inode_cache.get(inode_id)
            && cached.generation != inode.generation
        {
            let file = self.inner.coord.file_arc();
            let data_start = sb.data_block_start.saturating_mul(BLOCK_SIZE as u64);
            let data_len = self
                .inner
                .file_len
                .load(Ordering::Acquire)
                .saturating_sub(data_start);
            posix_fadvise_dontneed(&file, data_start, data_len);
        }
        self.inner.inode_cache.insert(inode_id, inode);
        let is_raw = inode.compressed_size == 0
            && !inode.encrypted
            && !sb.encrypted
            && (inode.flags & INODE_FLAG_SEEKABLE_64K) == 0
            && !inode.filter_delta
            && !inode.filter_shuffle
            && !inode.filter_bitshuffle;
        Ok(SharedFileReader {
            vol: self.inner.clone(),
            _lease: lease,
            inode_id,
            inode,
            is_raw,
            ind_cache: IndirectReadCache::default(),
        })
    }

    /// Opens an existing regular file at `path` for exclusive single-thread / single-process writing.
    pub fn open_write(&self, path: &str) -> Result<SharedFileWriter, DiskManagerError> {
        if self.inner.read_only {
            return Err(DiskManagerError::ReadOnly);
        }
        let inode_id = self.lookup(path)?;
        self.open_write_inode(inode_id)
    }

    /// Opens an existing regular file by `inode_id` for exclusive single-thread / single-process writing.
    pub fn open_write_inode(&self, inode_id: u64) -> Result<SharedFileWriter, DiskManagerError> {
        if self.inner.read_only {
            return Err(DiskManagerError::ReadOnly);
        }
        let sb = self.superblock();
        let range = inode_slot_lock_range(&sb, inode_id)
            .ok_or_else(|| io_invalid_input("Inode ID out of bounds"))?;
        let lease = self.inner.coord.acquire_inode_write(
            inode_id,
            range,
            self.inner.opts.open_write_behavior,
            self.inner.opts.lock_timeout,
        )?;
        let inode = self.inner.read_inode_direct(inode_id)?;
        if inode.mode != FileType::File {
            return Err(io_invalid_input("Cannot open non-file inode for writing"));
        }
        if self.inner.is_forged_unencrypted_file(&inode) {
            return Err(DiskManagerError::DecryptionFailed);
        }
        let initial_compression = if (inode.flags & INODE_FLAG_SEEKABLE_64K) != 0 {
            CompressionMode::Seekable {
                chunk_size: CHUNK_SIZE_64K as u32,
                level: 3,
            }
        } else {
            CompressionMode::Never
        };
        Ok(SharedFileWriter {
            vol: self.inner.clone(),
            _lease: lease,
            inode_id,
            base_inode: inode,
            staged: None,
            staged_chunks: BTreeMap::new(),
            staged_size: None,
            compression: initial_compression,
            filters: FilterConfig::default(),
            _not_sync: PhantomData,
        })
    }

    /// Atomically creates a new empty regular file at `path` and returns an
    /// exclusive [`SharedFileWriter`] holding only the new file's 256-byte lease.
    pub fn create_write(&self, path: &str) -> Result<SharedFileWriter, DiskManagerError> {
        if self.inner.read_only {
            return Err(DiskManagerError::ReadOnly);
        }
        let (parent_id, name) = self.resolve_parent_and_name(path)?;
        let sb = self.superblock();
        let parent_range = inode_slot_lock_range(&sb, parent_id)
            .ok_or_else(|| io_invalid_input("Parent inode ID out of bounds"))?;

        // Lock parent briefly for directory insertion + allocation, then release parent
        // before returning the writer holding only the child's 256-byte lease.
        let parent_lease = self.inner.coord.acquire_inode_write(
            parent_id,
            parent_range,
            OpenWriteBehavior::WaitTimeout,
            self.inner.opts.lock_timeout,
        )?;
        let (child_id, child_inode, child_lease) =
            self.inner
                .create_entry_under_parent(parent_id, &name, FileType::File)?;
        drop(parent_lease);

        let lease = child_lease.expect("file creation holds child write lease");
        Ok(SharedFileWriter {
            vol: self.inner.clone(),
            _lease: lease,
            inode_id: child_id,
            base_inode: child_inode,
            staged: None,
            staged_chunks: BTreeMap::new(),
            staged_size: None,
            compression: CompressionMode::Never,
            filters: FilterConfig::default(),
            _not_sync: PhantomData,
        })
    }

    // -------------------------------------------------------------------------
    // Namespace mutations
    // -------------------------------------------------------------------------

    /// Creates a new directory at `path` and returns its inode ID.
    pub fn mkdir(&self, path: &str) -> Result<u64, DiskManagerError> {
        if self.inner.read_only {
            return Err(DiskManagerError::ReadOnly);
        }
        let (parent_id, name) = self.resolve_parent_and_name(path)?;
        let sb = self.superblock();
        let parent_range = inode_slot_lock_range(&sb, parent_id)
            .ok_or_else(|| io_invalid_input("Parent inode ID out of bounds"))?;
        let _parent_lease = self.inner.coord.acquire_inode_write(
            parent_id,
            parent_range,
            OpenWriteBehavior::WaitTimeout,
            self.inner.opts.lock_timeout,
        )?;
        let (child_id, _, _) =
            self.inner
                .create_entry_under_parent(parent_id, &name, FileType::Directory)?;
        Ok(child_id)
    }

    /// Removes a file or empty directory at `path`.
    ///
    /// Acquires Level 1 locks on `{parent_id, target_id}` in strictly ascending
    /// `inode_id` order to prevent deadlocks.
    pub fn remove(&self, path: &str) -> Result<(), DiskManagerError> {
        if self.inner.read_only {
            return Err(DiskManagerError::ReadOnly);
        }
        let (parent_id, name) = self.resolve_parent_and_name(path)?;
        let parent_inode = self.inner.read_inode_direct(parent_id)?;
        let target_id = self
            .inner
            .dir_lookup_component(parent_id, &parent_inode, &name)?
            .ok_or_else(|| io_not_found("Target not found"))?;
        if target_id == self.superblock().root_inode {
            return Err(io_invalid_input("Cannot remove root directory"));
        }

        let sb = self.superblock();
        let mut ids = [parent_id, target_id];
        let count = sort_dedup_inode_ids(&mut ids);
        let mut _leases = Vec::with_capacity(count);
        for &id in &ids[..count] {
            let r = inode_slot_lock_range(&sb, id)
                .ok_or_else(|| io_invalid_input("Inode ID out of bounds"))?;
            _leases.push(self.inner.coord.acquire_inode_write(
                id,
                r,
                self.inner.opts.open_write_behavior,
                self.inner.opts.lock_timeout,
            )?);
        }

        // Re-verify mapping under the locked parent.
        let parent_inode = self.inner.read_inode_direct(parent_id)?;
        let stored_name = self.inner.encode_entry_name(parent_id, &name)?;
        let current_target = self
            .inner
            .find_stored_name_in_dir(&parent_inode, &stored_name)?
            .ok_or_else(|| io_not_found("Target disappeared concurrently"))?;
        if current_target != target_id {
            return Err(DiskManagerError::Io(io::Error::new(
                io::ErrorKind::Interrupted,
                "Directory entry changed concurrently; retry remove",
            )));
        }
        let target_inode = self.inner.read_inode_direct(target_id)?;
        if target_inode.mode == FileType::Directory {
            let entries = self.inner.read_dir_entries(target_id, &target_inode)?;
            if !entries.is_empty() {
                return Err(io_invalid_input("Directory not empty"));
            }
        }

        self.inner
            .remove_entry_committed(parent_id, parent_inode, &stored_name, target_id, &target_inode)
    }

    /// Atomically renames `old_path` to `new_path`, locking all involved inodes
    /// in strictly ascending deduplicated order.
    pub fn rename(&self, old_path: &str, new_path: &str) -> Result<(), DiskManagerError> {
        if self.inner.read_only {
            return Err(DiskManagerError::ReadOnly);
        }
        let (src_parent, src_name) = self.resolve_parent_and_name(old_path)?;
        let (dst_parent, dst_name) = self.resolve_parent_and_name(new_path)?;
        if src_parent == dst_parent && src_name == dst_name {
            return Ok(());
        }

        let sb = self.superblock();
        let sp_snap = self.inner.read_inode_direct(src_parent)?;
        let target_id = self
            .inner
            .dir_lookup_component(src_parent, &sp_snap, &src_name)?
            .ok_or_else(|| io_not_found("Source path not found"))?;
        let dp_snap = self.inner.read_inode_direct(dst_parent)?;
        let victim_opt = self
            .inner
            .dir_lookup_component(dst_parent, &dp_snap, &dst_name)?;

        let mut ids = [
            src_parent,
            dst_parent,
            target_id,
            victim_opt.unwrap_or(src_parent),
        ];
        let count = sort_dedup_inode_ids(&mut ids);
        let mut _leases = Vec::with_capacity(count);
        for &id in &ids[..count] {
            let r = inode_slot_lock_range(&sb, id)
                .ok_or_else(|| io_invalid_input("Inode ID out of bounds"))?;
            _leases.push(self.inner.coord.acquire_inode_write(
                id,
                r,
                OpenWriteBehavior::WaitTimeout,
                self.inner.opts.lock_timeout,
            )?);
        }

        let sp_inode = self.inner.read_inode_direct(src_parent)?;
        let stored_src = self.inner.encode_entry_name(src_parent, &src_name)?;
        let cur_target = self
            .inner
            .find_stored_name_in_dir(&sp_inode, &stored_src)?
            .ok_or_else(|| io_not_found("Source disappeared concurrently"))?;
        if cur_target != target_id {
            return Err(DiskManagerError::Io(io::Error::new(
                io::ErrorKind::Interrupted,
                "Source entry changed concurrently; retry rename",
            )));
        }

        let dp_inode = self.inner.read_inode_direct(dst_parent)?;
        let stored_dst = self.inner.encode_entry_name(dst_parent, &dst_name)?;
        let cur_victim = self.inner.find_stored_name_in_dir(&dp_inode, &stored_dst)?;
        if cur_victim != victim_opt {
            return Err(DiskManagerError::Io(io::Error::new(
                io::ErrorKind::Interrupted,
                "Destination entry changed concurrently; retry rename",
            )));
        }

        let target_inode = self.inner.read_inode_direct(target_id)?;
        if let Some(vid) = cur_victim {
            let v_inode = self.inner.read_inode_direct(vid)?;
            if target_inode.mode == FileType::Directory && v_inode.mode != FileType::Directory {
                return Err(io_invalid_input("Cannot overwrite file with directory"));
            }
            if target_inode.mode != FileType::Directory && v_inode.mode == FileType::Directory {
                return Err(io_invalid_input("Cannot overwrite directory with file"));
            }
            if v_inode.mode == FileType::Directory
                && !self.inner.read_dir_entries(vid, &v_inode)?.is_empty()
            {
                return Err(io_invalid_input("Destination directory not empty"));
            }
        }

        // Prevent moving a directory inside itself.
        if target_inode.mode == FileType::Directory {
            let dst_comps = parse_path_components(new_path)?;
            let src_comps = parse_path_components(old_path)?;
            if dst_comps.len() >= src_comps.len() && dst_comps[..src_comps.len()] == src_comps[..]
            {
                return Err(io_invalid_input("Cannot move directory into itself"));
            }
        }

        self.inner.rename_committed(
            src_parent,
            sp_inode,
            &stored_src,
            dst_parent,
            dp_inode,
            &stored_dst,
            target_id,
            target_inode,
            cur_victim,
        )
    }

    fn resolve_parent_and_name(&self, path: &str) -> Result<(u64, String), DiskManagerError> {
        let components = parse_path_components(path)?;
        let (last, parents) = components
            .split_last()
            .ok_or_else(|| io_invalid_input("Path cannot be root"))?;
        validate_filename(last).map_err(|e| io_invalid_input(&e.to_string()))?;
        let sb = self.superblock();
        let mut cur = sb.root_inode;
        for name in parents {
            let inode = self.inner.read_inode_direct(cur)?;
            if inode.mode != FileType::Directory {
                return Err(io_not_found("Parent component is not a directory"));
            }
            cur = self
                .inner
                .dir_lookup_component(cur, &inode, name)?
                .ok_or_else(|| io_not_found("Parent directory not found"))?;
        }
        Ok((cur, (*last).to_string()))
    }

    // -------------------------------------------------------------------------
    // Explicit multi-op write batch
    // -------------------------------------------------------------------------

    /// Begins a new explicit multi-operation write batch against this shared volume.
    pub fn begin_write_batch(&self) -> SharedWriteBatch<'_> {
        SharedWriteBatch::new(self)
    }

    /// Performs a partial random write into a Seekable 64K file at `path` without
    /// rebuilding untouched chunks, returning the new persistent `inode.generation`.
    pub fn write_chunked_64k(
        &self,
        path: &str,
        file_offset: u64,
        data: &[u8],
        level: i32,
    ) -> Result<u64, DiskManagerError> {
        if self.inner.read_only {
            return Err(DiskManagerError::ReadOnly);
        }
        let inode_id = self.lookup(path)?;
        self.write_chunked_64k_inode(inode_id, file_offset, data, level)
    }

    /// Performs a partial random write into a Seekable 64K file by `inode_id` without
    /// rebuilding untouched chunks, returning the new persistent `inode.generation`.
    pub fn write_chunked_64k_inode(
        &self,
        inode_id: u64,
        file_offset: u64,
        data: &[u8],
        level: i32,
    ) -> Result<u64, DiskManagerError> {
        let mut w = self.open_write_inode(inode_id)?;
        w.set_compression(CompressionMode::Seekable {
            chunk_size: CHUNK_SIZE_64K as u32,
            level,
        });
        w.set_filters(FilterConfig::default());
        w.write_at(file_offset, data)?;
        w.commit()
    }

    // -------------------------------------------------------------------------
    // POSIX extended attributes (xattr)
    // -------------------------------------------------------------------------

    /// Reads an extended attribute value at `path`, returning `Ok(None)` if absent.
    pub fn get_xattr(&self, path: &str, name: &str) -> Result<Option<Vec<u8>>, DiskManagerError> {
        validate_xattr_name(name).map_err(DiskManagerError::Io)?;
        let inode_id = self.lookup(path)?;
        self.get_xattr_inode(inode_id, name)
    }

    /// Reads an extended attribute value for `inode_id`, returning `Ok(None)` if absent.
    pub fn get_xattr_inode(
        &self,
        inode_id: u64,
        name: &str,
    ) -> Result<Option<Vec<u8>>, DiskManagerError> {
        validate_xattr_name(name).map_err(DiskManagerError::Io)?;
        let mut sb = self.superblock();
        let range = inode_slot_lock_range(&sb, inode_id)
            .ok_or_else(|| io_invalid_input("Inode ID out of bounds"))?;
        let _lease =
            self.inner
                .coord
                .acquire_inode_read(inode_id, range, self.inner.opts.lock_timeout)?;
        let file = self.inner.coord.file_arc();
        if !self.inner.is_inode_allocated(&file, &sb, inode_id)? {
            return Err(io_not_found("Inode not found"));
        }
        let inode = self.inner.read_inode_direct(inode_id)?;
        let xb = self.inner.load_xattr_block(&file, &mut sb, inode_id, &inode)?;
        Ok(xb.get(name).map(<[u8]>::to_vec))
    }

    /// Lists all extended attribute names on `path` in sorted order.
    pub fn list_xattrs(&self, path: &str) -> Result<Vec<String>, DiskManagerError> {
        let inode_id = self.lookup(path)?;
        self.list_xattrs_inode(inode_id)
    }

    /// Lists all extended attribute names on `inode_id` in sorted order.
    pub fn list_xattrs_inode(&self, inode_id: u64) -> Result<Vec<String>, DiskManagerError> {
        let mut sb = self.superblock();
        let range = inode_slot_lock_range(&sb, inode_id)
            .ok_or_else(|| io_invalid_input("Inode ID out of bounds"))?;
        let _lease =
            self.inner
                .coord
                .acquire_inode_read(inode_id, range, self.inner.opts.lock_timeout)?;
        let file = self.inner.coord.file_arc();
        if !self.inner.is_inode_allocated(&file, &sb, inode_id)? {
            return Err(io_not_found("Inode not found"));
        }
        let inode = self.inner.read_inode_direct(inode_id)?;
        let xb = self.inner.load_xattr_block(&file, &mut sb, inode_id, &inode)?;
        Ok(xb.list_names())
    }

    /// Sets or updates an extended attribute at `path`.
    ///
    /// Supported `flags`: `0`, [`crate::XATTR_CREATE`], or [`crate::XATTR_REPLACE`].
    pub fn set_xattr(
        &self,
        path: &str,
        name: &str,
        value: &[u8],
        flags: u32,
    ) -> Result<(), DiskManagerError> {
        if self.inner.read_only {
            return Err(DiskManagerError::ReadOnly);
        }
        validate_xattr_name(name).map_err(DiskManagerError::Io)?;
        validate_xattr_flags(flags).map_err(DiskManagerError::Io)?;
        let inode_id = self.lookup(path)?;
        self.set_xattr_inode(inode_id, name, value, flags)
    }

    /// Sets or updates an extended attribute on `inode_id`.
    ///
    /// Supported `flags`: `0`, [`crate::XATTR_CREATE`], or [`crate::XATTR_REPLACE`].
    pub fn set_xattr_inode(
        &self,
        inode_id: u64,
        name: &str,
        value: &[u8],
        flags: u32,
    ) -> Result<(), DiskManagerError> {
        self.set_xattr_inode_inner(inode_id, name, value, flags, None)
            .map(|_| ())
    }

    /// Conditional xattr write (CAS) at `path`: sets `name` only if the inode's
    /// `generation` equals `expected_generation`, returning the new generation.
    pub fn set_xattr_if_unchanged(
        &self,
        path: &str,
        name: &str,
        value: &[u8],
        flags: u32,
        expected_generation: u64,
    ) -> Result<u64, DiskManagerError> {
        if self.inner.read_only {
            return Err(DiskManagerError::ReadOnly);
        }
        validate_xattr_name(name).map_err(DiskManagerError::Io)?;
        validate_xattr_flags(flags).map_err(DiskManagerError::Io)?;
        let inode_id = self.lookup(path)?;
        self.set_xattr_inode_if_unchanged(inode_id, name, value, flags, expected_generation)
    }

    /// Conditional xattr write (CAS) on `inode_id`: sets `name` only if the inode's
    /// `generation` equals `expected_generation`, returning the new generation.
    pub fn set_xattr_inode_if_unchanged(
        &self,
        inode_id: u64,
        name: &str,
        value: &[u8],
        flags: u32,
        expected_generation: u64,
    ) -> Result<u64, DiskManagerError> {
        self.set_xattr_inode_inner(inode_id, name, value, flags, Some(expected_generation))
    }

    fn set_xattr_inode_inner(
        &self,
        inode_id: u64,
        name: &str,
        value: &[u8],
        flags: u32,
        expected_generation: Option<u64>,
    ) -> Result<u64, DiskManagerError> {
        if self.inner.read_only {
            return Err(DiskManagerError::ReadOnly);
        }
        validate_xattr_name(name).map_err(DiskManagerError::Io)?;
        validate_xattr_flags(flags).map_err(DiskManagerError::Io)?;

        let mut sb_snap = self.superblock();
        if sb_snap.inode_record_version_for(inode_id) < INODE_FORMAT_V2 {
            return Err(io_invalid_input(
                "Extended attributes require format v2 or newer (run `oifs migrate` first)",
            ));
        }
        let range = inode_slot_lock_range(&sb_snap, inode_id)
            .ok_or_else(|| io_invalid_input("Inode ID out of bounds"))?;
        let _lease = self.inner.coord.acquire_inode_write(
            inode_id,
            range,
            self.inner.opts.open_write_behavior,
            self.inner.opts.lock_timeout,
        )?;

        let file = self.inner.coord.file_arc();
        if !self.inner.is_inode_allocated(&file, &sb_snap, inode_id)? {
            return Err(io_not_found("Inode not found"));
        }
        let mut inode = self.inner.read_inode_direct(inode_id)?;
        if let Some(exp) = expected_generation
            && inode.generation != exp
        {
            return Err(DiskManagerError::GenerationConflict {
                inode_id,
                expected: exp,
                found: inode.generation,
            });
        }

        // Encode outside the Level 2 alloc/WAL lock.
        let mut xb = self
            .inner
            .load_xattr_block(&file, &mut sb_snap, inode_id, &inode)?;
        xb.set(name, value, flags)?;
        let encoded_block = self.inner.encode_xattr_block(&sb_snap, inode_id, &xb)?;

        let _wal = self.inner.acquire_alloc_wal_timed()?;

        let mut hints = crate::lock_unpoisoned(&self.inner.alloc_hints);
        let mut sb = self.inner.sync_alloc_state_and_wal(&file, &mut hints)?;

        inode.modified_at = now_unix_secs();
        inode.generation = inode.generation.wrapping_add(1).max(1);
        let existing_xb = inode.xattr_block;

        if existing_xb == 0 {
            let mut db_buf = std::mem::take(&mut hints.db_scratch);
            load_data_bitmap_into(&file, &sb, &mut db_buf)?;
            let mut allocated =
                allocate_data_blocks_from_buf(&mut db_buf, &sb, 1, &mut hints.free_block_hint);
            for _ in 0..2 {
                if !allocated.is_empty() || !self.inner.try_grow_in_place(&file, &mut sb, 1)? {
                    break;
                }
                load_data_bitmap_into(&file, &sb, &mut db_buf)?;
                allocated =
                    allocate_data_blocks_from_buf(&mut db_buf, &sb, 1, &mut hints.free_block_hint);
            }
            let Some(&blk) = allocated.first() else {
                hints.db_scratch = db_buf;
                return Err(DiskManagerError::Allocator(
                    crate::allocator::AllocatorError::NoSpace,
                ));
            };
            inode.xattr_block = blk;

            let ops = vec![
                MetadataOp::SetDataBitmap {
                    block_id: blk,
                    allocated: true,
                },
                MetadataOp::WriteBlockSlice {
                    block_id: blk,
                    offset: 0,
                    data: encoded_block.to_vec(),
                },
                MetadataOp::WriteInode {
                    inode_id,
                    inode_bytes: Box::new(encode_v2(&inode)),
                },
            ];
            self.inner.flush_wal_and_checkpoint(
                &file,
                &sb,
                &mut hints,
                &ops,
                || {
                    file_write_all_at(&file, blk * BLOCK_SIZE as u64, &encoded_block)?;
                    self.inner.write_inode_direct(&file, &sb, inode_id, &inode)?;
                    write_dirty_data_bitmap_pages(&file, &sb, &db_buf, [blk])?;
                    Ok(())
                },
            )?;
            hints.db_scratch = db_buf;
        } else {
            let ops = vec![
                MetadataOp::WriteBlockSlice {
                    block_id: existing_xb,
                    offset: 0,
                    data: encoded_block.to_vec(),
                },
                MetadataOp::WriteInode {
                    inode_id,
                    inode_bytes: Box::new(encode_v2(&inode)),
                },
            ];
            self.inner.flush_wal_and_checkpoint(
                &file,
                &sb,
                &mut hints,
                &ops,
                || {
                    file_write_all_at(&file, existing_xb * BLOCK_SIZE as u64, &encoded_block)?;
                    self.inner.write_inode_direct(&file, &sb, inode_id, &inode)?;
                    Ok(())
                },
            )?;
        }

        self.inner.inode_cache.insert(inode_id, inode);
        Ok(inode.generation)
    }

    /// Removes an extended attribute at `path`, returning `Ok(true)` if removed or
    /// `Ok(false)` if it did not exist.
    pub fn remove_xattr(&self, path: &str, name: &str) -> Result<bool, DiskManagerError> {
        if self.inner.read_only {
            return Err(DiskManagerError::ReadOnly);
        }
        validate_xattr_name(name).map_err(DiskManagerError::Io)?;
        let inode_id = self.lookup(path)?;
        self.remove_xattr_inode(inode_id, name)
    }

    /// Removes an extended attribute from `inode_id`, returning `Ok(true)` if removed
    /// or `Ok(false)` if it did not exist.
    pub fn remove_xattr_inode(
        &self,
        inode_id: u64,
        name: &str,
    ) -> Result<bool, DiskManagerError> {
        if self.inner.read_only {
            return Err(DiskManagerError::ReadOnly);
        }
        validate_xattr_name(name).map_err(DiskManagerError::Io)?;

        let mut sb_snap = self.superblock();
        if sb_snap.inode_record_version_for(inode_id) < INODE_FORMAT_V2 {
            return Err(io_invalid_input(
                "Extended attributes require format v2 or newer (run `oifs migrate` first)",
            ));
        }
        let range = inode_slot_lock_range(&sb_snap, inode_id)
            .ok_or_else(|| io_invalid_input("Inode ID out of bounds"))?;
        let _lease = self.inner.coord.acquire_inode_write(
            inode_id,
            range,
            self.inner.opts.open_write_behavior,
            self.inner.opts.lock_timeout,
        )?;

        let file = self.inner.coord.file_arc();
        if !self.inner.is_inode_allocated(&file, &sb_snap, inode_id)? {
            return Err(io_not_found("Inode not found"));
        }
        let mut inode = self.inner.read_inode_direct(inode_id)?;
        if inode.xattr_block == 0 {
            return Ok(false);
        }
        let old_xb = inode.xattr_block;
        let mut xb = self
            .inner
            .load_xattr_block(&file, &mut sb_snap, inode_id, &inode)?;
        if !xb.remove(name)? {
            return Ok(false);
        }

        inode.modified_at = now_unix_secs();
        inode.generation = inode.generation.wrapping_add(1).max(1);

        if xb.is_empty() {
            inode.xattr_block = 0;
            let _wal = self.inner.acquire_alloc_wal_timed()?;

            let mut hints = crate::lock_unpoisoned(&self.inner.alloc_hints);
            let mut sb = self.inner.sync_alloc_state_and_wal(&file, &mut hints)?;
            let mut db_buf = std::mem::take(&mut hints.db_scratch);
            load_data_bitmap_into(&file, &sb, &mut db_buf)?;
            if self.inner.ensure_data_block(&file, &mut sb, old_xb)? {
                set_bitmap_bit(&mut db_buf, (old_xb - sb.data_block_start) as usize, false);
                let rel = old_xb - sb.data_block_start;
                if rel < hints.free_block_hint {
                    hints.free_block_hint = rel;
                }
            }
            let ops = vec![
                MetadataOp::WriteInode {
                    inode_id,
                    inode_bytes: Box::new(encode_v2(&inode)),
                },
                MetadataOp::SetDataBitmap {
                    block_id: old_xb,
                    allocated: false,
                },
            ];
            self.inner.flush_wal_and_checkpoint(
                &file,
                &sb,
                &mut hints,
                &ops,
                || {
                    self.inner.write_inode_direct(&file, &sb, inode_id, &inode)?;
                    write_dirty_data_bitmap_pages(&file, &sb, &db_buf, [old_xb])?;
                    Ok(())
                },
            )?;
            hints.db_scratch = db_buf;
        } else {
            let encoded_block = self.inner.encode_xattr_block(&sb_snap, inode_id, &xb)?;
            let _wal = self.inner.acquire_alloc_wal_timed()?;

            let mut hints = crate::lock_unpoisoned(&self.inner.alloc_hints);
            let sb = self.inner.sync_alloc_state_and_wal(&file, &mut hints)?;
            let ops = vec![
                MetadataOp::WriteBlockSlice {
                    block_id: old_xb,
                    offset: 0,
                    data: encoded_block.to_vec(),
                },
                MetadataOp::WriteInode {
                    inode_id,
                    inode_bytes: Box::new(encode_v2(&inode)),
                },
            ];
            self.inner.flush_wal_and_checkpoint(
                &file,
                &sb,
                &mut hints,
                &ops,
                || {
                    file_write_all_at(&file, old_xb * BLOCK_SIZE as u64, &encoded_block)?;
                    self.inner.write_inode_direct(&file, &sb, inode_id, &inode)?;
                    Ok(())
                },
            )?;
        }

        self.inner.inode_cache.insert(inode_id, inode);
        Ok(true)
    }

    // -------------------------------------------------------------------------
    // Sparse file SEEK_DATA / SEEK_HOLE
    // -------------------------------------------------------------------------

    /// Locates the next byte offset `>= offset` backed by allocated data (`SEEK_DATA`)
    /// for the file at `path`.
    pub fn seek_data(&self, path: &str, offset: u64) -> Result<Option<u64>, DiskManagerError> {
        let inode_id = self.lookup(path)?;
        self.seek_data_inode(inode_id, offset)
    }

    /// Locates the next byte offset `>= offset` inside a sparse hole (`SEEK_HOLE`),
    /// or `Some(file_size)` for the implicit EOF hole, for the file at `path`.
    pub fn seek_hole(&self, path: &str, offset: u64) -> Result<Option<u64>, DiskManagerError> {
        let inode_id = self.lookup(path)?;
        self.seek_hole_inode(inode_id, offset)
    }

    /// Locates the next byte offset `>= offset` backed by allocated data (`SEEK_DATA`)
    /// for `inode_id`.
    pub fn seek_data_inode(
        &self,
        inode_id: u64,
        offset: u64,
    ) -> Result<Option<u64>, DiskManagerError> {
        self.seek_inode_with_lease(inode_id, offset, SeekWhence::Data)
    }

    /// Locates the next byte offset `>= offset` inside a sparse hole (`SEEK_HOLE`),
    /// or `Some(file_size)` for the implicit EOF hole, for `inode_id`.
    pub fn seek_hole_inode(
        &self,
        inode_id: u64,
        offset: u64,
    ) -> Result<Option<u64>, DiskManagerError> {
        self.seek_inode_with_lease(inode_id, offset, SeekWhence::Hole)
    }

    fn seek_inode_with_lease(
        &self,
        inode_id: u64,
        offset: u64,
        whence: SeekWhence,
    ) -> Result<Option<u64>, DiskManagerError> {
        let sb = self.superblock();
        let range = inode_slot_lock_range(&sb, inode_id)
            .ok_or_else(|| io_invalid_input("Inode ID out of bounds"))?;
        let _lease =
            self.inner
                .coord
                .acquire_inode_read(inode_id, range, self.inner.opts.lock_timeout)?;
        let file = self.inner.coord.file_arc();
        if !self.inner.is_inode_allocated(&file, &sb, inode_id)? {
            return Err(io_not_found("Inode not found"));
        }
        let inode = self.inner.read_inode_direct(inode_id)?;
        if inode.mode != FileType::File {
            return Err(io_invalid_input("Is a directory"));
        }
        if self.inner.is_forged_unencrypted_file(&inode) {
            return Err(DiskManagerError::DecryptionFailed);
        }
        self.inner.seek_inode_data_or_hole(&inode, offset, whence)
    }
}

// -----------------------------------------------------------------------------
// SharedFileReader (Send + Sync, zero locks during reads)
// -----------------------------------------------------------------------------

impl SharedFileReader {
    #[inline]
    pub fn inode_id(&self) -> u64 {
        self.inode_id
    }

    #[inline]
    pub fn inode(&self) -> &Inode {
        &self.inode
    }

    #[inline]
    pub fn size(&self) -> u64 {
        self.inode.logical_size()
    }

    #[inline]
    pub fn generation(&self) -> u64 {
        self.inode.generation
    }

    /// Reads the entire logical contents of this pinned file.
    pub fn read_all(&self) -> Result<Vec<u8>, DiskManagerError> {
        if self.is_raw {
            let len = usize::try_from(self.inode.logical_size())
                .map_err(|_| io_invalid_input("File too large for memory"))?;
            if len > DiskManager::MAX_READ_DATA_BYTES {
                return Err(io_invalid_input("File exceeds MAX_READ_DATA_BYTES"));
            }
            let mut out = DiskManager::try_alloc_zeroed_vec(len)?;
            if len > 0 {
                self.vol.read_raw_range_cached(
                    self.inode_id,
                    &self.inode,
                    &self.ind_cache,
                    0,
                    &mut out,
                )?;
            }
            return Ok(out);
        }
        self.vol.read_file_data(self.inode_id, &self.inode)
    }

    /// Reads bytes starting at `file_offset` into `buf`, returning bytes copied.
    pub fn read_at(&self, file_offset: u64, buf: &mut [u8]) -> Result<usize, DiskManagerError> {
        let logical_size = self.inode.logical_size();
        if file_offset >= logical_size || buf.is_empty() {
            return Ok(0);
        }
        let avail = usize::try_from(logical_size - file_offset).unwrap_or(usize::MAX);
        let to_read = buf.len().min(avail);

        if self.is_raw {
            self.vol.read_raw_range_cached(
                self.inode_id,
                &self.inode,
                &self.ind_cache,
                file_offset,
                &mut buf[..to_read],
            )?;
            return Ok(to_read);
        }

        if (self.inode.flags & INODE_FLAG_SEEKABLE_64K) != 0 {
            return self.vol.read_seekable_64k_range_cached(
                self.inode_id,
                &self.inode,
                Some(&self.ind_cache),
                file_offset,
                &mut buf[..to_read],
            );
        }

        let start = file_offset as usize;
        let full = if let Some(cached) = self.vol.decoded_blob_cache.get(self.inode_id, &self.inode)
        {
            cached
        } else {
            let decoded = Arc::new(self.read_all()?);
            self.vol
                .decoded_blob_cache
                .insert(self.inode_id, &self.inode, decoded.clone());
            decoded
        };
        let end = (start + to_read).min(full.len());
        let n = end.saturating_sub(start);
        buf[..n].copy_from_slice(&full[start..end]);
        Ok(n)
    }

    /// Returns a stateful [`std::io::Read`] + [`std::io::Seek`] cursor over this reader.
    #[inline]
    pub fn cursor(&self) -> crate::io_adapters::SharedFileCursor<'_> {
        crate::io_adapters::SharedFileCursor::new(self)
    }

    /// Reads an extended attribute value for this pinned file with zero extra `fcntl` locks.
    pub fn get_xattr(&self, name: &str) -> Result<Option<Vec<u8>>, DiskManagerError> {
        validate_xattr_name(name).map_err(DiskManagerError::Io)?;
        let file = self.vol.coord.file_arc();
        let mut sb = self.vol.superblock_copy();
        let xb = self
            .vol
            .load_xattr_block(&file, &mut sb, self.inode_id, &self.inode)?;
        Ok(xb.get(name).map(<[u8]>::to_vec))
    }

    /// Lists all extended attribute names on this pinned file in sorted order with zero
    /// extra `fcntl` locks.
    pub fn list_xattrs(&self) -> Result<Vec<String>, DiskManagerError> {
        let file = self.vol.coord.file_arc();
        let mut sb = self.vol.superblock_copy();
        let xb = self
            .vol
            .load_xattr_block(&file, &mut sb, self.inode_id, &self.inode)?;
        Ok(xb.list_names())
    }

    /// Locates the next byte offset `>= offset` backed by allocated data (`SEEK_DATA`)
    /// with zero extra `fcntl` locks.
    pub fn seek_data(&self, offset: u64) -> Result<Option<u64>, DiskManagerError> {
        self.vol
            .seek_inode_data_or_hole(&self.inode, offset, SeekWhence::Data)
    }

    /// Locates the next byte offset `>= offset` inside a sparse hole (`SEEK_HOLE`),
    /// or `Some(file_size)` for the implicit EOF hole, with zero extra `fcntl` locks.
    pub fn seek_hole(&self, offset: u64) -> Result<Option<u64>, DiskManagerError> {
        self.vol
            .seek_inode_data_or_hole(&self.inode, offset, SeekWhence::Hole)
    }
}

// -----------------------------------------------------------------------------
// SharedFileWriter (Send + !Sync, single-thread exclusive)
// -----------------------------------------------------------------------------

impl SharedFileWriter {
    #[inline]
    pub fn inode_id(&self) -> u64 {
        self.inode_id
    }

    #[inline]
    pub fn base_generation(&self) -> u64 {
        self.base_inode.generation
    }

    #[inline]
    pub fn size(&self) -> u64 {
        if let Some(buf) = &self.staged {
            buf.len() as u64
        } else if let Some(sz) = self.staged_size {
            sz
        } else {
            self.base_inode.logical_size()
        }
    }

    #[inline]
    fn has_active_filters(&self) -> bool {
        self.filters.delta || self.filters.shuffle || self.filters.bitshuffle
    }

    #[inline]
    fn is_partial_seekable_active(&self) -> bool {
        self.staged.is_none()
            && matches!(self.compression, CompressionMode::Seekable { .. })
            && !self.has_active_filters()
            && ((self.base_inode.flags & INODE_FLAG_SEEKABLE_64K) != 0
                || self.base_inode.logical_size() == 0)
    }

    fn has_chunk_staging(&self) -> bool {
        !self.staged_chunks.is_empty() || self.staged_size.is_some()
    }

    fn materialize_from_chunks(&mut self) -> Result<(), DiskManagerError> {
        let cur = self.read_current()?;
        self.staged = Some(cur);
        self.staged_chunks.clear();
        self.staged_size = None;
        Ok(())
    }

    /// Reads the current view (staged buffer if modified, else on-disk committed data).
    pub fn read_current(&self) -> Result<Vec<u8>, DiskManagerError> {
        if let Some(buf) = &self.staged {
            return Ok(buf.clone());
        }
        if self.has_chunk_staging() {
            let total = usize::try_from(self.size())
                .map_err(|_| io_invalid_input("File too large for memory"))?;
            if total > DiskManager::MAX_READ_DATA_BYTES {
                return Err(io_invalid_input("File exceeds MAX_READ_DATA_BYTES"));
            }
            let mut out = DiskManager::try_alloc_zeroed_vec(total)?;
            let chunk_size = CHUNK_SIZE_64K;
            let n_chunks = total.div_ceil(chunk_size);
            for cidx in 0..n_chunks {
                let start = cidx * chunk_size;
                let take = (total - start).min(chunk_size);
                if let Some(dirty) = self.staged_chunks.get(&cidx) {
                    let copy_n = take.min(dirty.len());
                    out[start..start + copy_n].copy_from_slice(&dirty[..copy_n]);
                } else {
                    let chunk = self
                        .vol
                        .read_single_seekable_chunk(self.inode_id, &self.base_inode, cidx)?;
                    let copy_n = take.min(chunk.len());
                    out[start..start + copy_n].copy_from_slice(&chunk[..copy_n]);
                }
            }
            return Ok(out);
        }
        self.vol.read_file_data(self.inode_id, &self.base_inode)
    }

    /// Reads bytes starting at `file_offset` from the current view (staged buffer if
    /// modified, else on-disk committed data).
    pub fn read_at(&self, file_offset: u64, buf: &mut [u8]) -> Result<usize, DiskManagerError> {
        if buf.is_empty() {
            return Ok(0);
        }
        if let Some(staged) = &self.staged {
            let Ok(start) = usize::try_from(file_offset) else {
                return Ok(0);
            };
            if start >= staged.len() {
                return Ok(0);
            }
            let n = buf.len().min(staged.len() - start);
            buf[..n].copy_from_slice(&staged[start..start + n]);
            return Ok(n);
        }
        let logical_size = self.size();
        if file_offset >= logical_size {
            return Ok(0);
        }
        if self.has_chunk_staging() || (self.base_inode.flags & INODE_FLAG_SEEKABLE_64K) != 0 {
            let end_off = file_offset
                .saturating_add(buf.len() as u64)
                .min(logical_size);
            let mut cur_off = file_offset;
            let mut pos = 0usize;
            let chunk_size = CHUNK_SIZE_64K as u64;
            while cur_off < end_off {
                let cidx = (cur_off / chunk_size) as usize;
                let in_chunk = (cur_off % chunk_size) as usize;
                let chunk_logical_len = (logical_size - cidx as u64 * chunk_size).min(chunk_size) as usize;
                let take = (chunk_logical_len - in_chunk).min((end_off - cur_off) as usize);
                if let Some(dirty) = self.staged_chunks.get(&cidx) {
                    let copy_n = take.min(dirty.len().saturating_sub(in_chunk));
                    if copy_n > 0 {
                        buf[pos..pos + copy_n].copy_from_slice(&dirty[in_chunk..in_chunk + copy_n]);
                    }
                    if copy_n < take {
                        buf[pos + copy_n..pos + take].fill(0);
                    }
                } else {
                    let chunk = self
                        .vol
                        .read_single_seekable_chunk(self.inode_id, &self.base_inode, cidx)?;
                    let copy_n = take.min(chunk.len().saturating_sub(in_chunk));
                    if copy_n > 0 {
                        buf[pos..pos + copy_n].copy_from_slice(&chunk[in_chunk..in_chunk + copy_n]);
                    }
                    if copy_n < take {
                        buf[pos + copy_n..pos + take].fill(0);
                    }
                }
                pos += take;
                cur_off += take as u64;
            }
            return Ok(pos);
        }
        let full = self.vol.read_file_data(self.inode_id, &self.base_inode)?;
        let Ok(start) = usize::try_from(file_offset) else {
            return Ok(0);
        };
        if start >= full.len() {
            return Ok(0);
        }
        let n = buf.len().min(full.len() - start);
        buf[..n].copy_from_slice(&full[start..start + n]);
        Ok(n)
    }

    /// Returns a stateful [`std::io::Read`] + [`std::io::Write`] + [`std::io::Seek`]
    /// cursor over this writer's staged view.
    #[inline]
    pub fn cursor(&mut self) -> crate::io_adapters::SharedWriteCursor<'_> {
        crate::io_adapters::SharedWriteCursor::new(self)
    }

    /// Sets the compression mode applied on [`Self::commit`].
    pub fn set_compression(&mut self, mode: CompressionMode) -> &mut Self {
        self.compression = mode;
        self
    }

    /// Sets the numeric pre-compression filter pipeline applied on [`Self::commit`].
    pub fn set_filters(&mut self, filters: FilterConfig) -> &mut Self {
        self.filters = filters;
        self
    }

    /// Replaces the staged file contents in memory (no lock held).
    pub fn write_all(&mut self, data: &[u8]) -> Result<(), DiskManagerError> {
        if matches!(self.compression, CompressionMode::Seekable { .. })
            && !self.has_active_filters()
        {
            self.staged = None;
            self.staged_chunks.clear();
            for (cidx, chunk) in data.chunks(CHUNK_SIZE_64K).enumerate() {
                self.staged_chunks.insert(cidx, chunk.to_vec());
            }
            self.staged_size = Some(data.len() as u64);
            return Ok(());
        }
        self.staged_chunks.clear();
        self.staged_size = None;
        self.staged = Some(data.to_vec());
        Ok(())
    }

    /// Writes `data` at `offset` in the staged view.
    ///
    /// For Seekable 64K files (without filters), only unaligned boundary chunks are
    /// read from disk; full 64 KiB aligned overwrites perform zero disk reads and
    /// untouched chunks are never rebuilt on commit.
    pub fn write_at(&mut self, offset: u64, data: &[u8]) -> Result<(), DiskManagerError> {
        let off = usize::try_from(offset)
            .map_err(|_| io_invalid_input("Write offset exceeds platform address space"))?;
        let end = off
            .checked_add(data.len())
            .ok_or_else(|| io_invalid_input("Write offset + length overflow"))?;

        if self.is_partial_seekable_active() {
            let new_size = self.size().max(end as u64);
            let mut src_pos = 0usize;
            let mut cur_off = offset;
            let chunk_size = CHUNK_SIZE_64K as u64;
            while src_pos < data.len() {
                let cidx = (cur_off / chunk_size) as usize;
                let in_chunk = (cur_off % chunk_size) as usize;
                let take = (CHUNK_SIZE_64K - in_chunk).min(data.len() - src_pos);
                let target_len = (new_size - cidx as u64 * chunk_size).min(chunk_size) as usize;

                if !self.staged_chunks.contains_key(&cidx) {
                    let initial = if in_chunk == 0 && take == target_len {
                        vec![0u8; target_len]
                    } else {
                        let mut existing = self.vol.read_single_seekable_chunk(
                            self.inode_id,
                            &self.base_inode,
                            cidx,
                        )?;
                        existing.resize(target_len, 0);
                        existing
                    };
                    self.staged_chunks.insert(cidx, initial);
                }
                let chunk_buf = self
                    .staged_chunks
                    .get_mut(&cidx)
                    .expect("chunk buffer initialized");
                if chunk_buf.len() < in_chunk + take {
                    chunk_buf.resize(in_chunk + take, 0);
                }
                chunk_buf[in_chunk..in_chunk + take]
                    .copy_from_slice(&data[src_pos..src_pos + take]);
                src_pos += take;
                cur_off += take as u64;
            }
            self.staged_size = Some(new_size);
            return Ok(());
        }

        if self.has_chunk_staging() {
            self.materialize_from_chunks()?;
        }
        if self.staged.is_none() {
            let cur = self.vol.read_file_data(self.inode_id, &self.base_inode)?;
            self.staged = Some(cur);
        }
        let buf = self.staged.as_mut().expect("staged initialized");
        if end > buf.len() {
            buf.resize(end, 0);
        }
        buf[off..end].copy_from_slice(data);
        Ok(())
    }

    /// Resizes the staged file contents to `new_size`.
    pub fn truncate(&mut self, new_size: u64) -> Result<(), DiskManagerError> {
        let _ = usize::try_from(new_size)
            .map_err(|_| io_invalid_input("Truncate size exceeds platform address space"))?;
        if self.is_partial_seekable_active() {
            let keep_chunks = new_size.div_ceil(CHUNK_SIZE_64K as u64) as usize;
            self.staged_chunks.retain(|&idx, _| idx < keep_chunks);
            let tail_rem = (new_size % CHUNK_SIZE_64K as u64) as usize;
            if tail_rem > 0 && keep_chunks > 0 {
                let tail_idx = keep_chunks - 1;
                if let Some(tail) = self.staged_chunks.get_mut(&tail_idx) {
                    tail.truncate(tail_rem);
                } else if new_size < self.size() {
                    let mut existing = self.vol.read_single_seekable_chunk(
                        self.inode_id,
                        &self.base_inode,
                        tail_idx,
                    )?;
                    existing.resize(tail_rem, 0);
                    self.staged_chunks.insert(tail_idx, existing);
                }
            }
            self.staged_size = Some(new_size);
            return Ok(());
        }

        if self.has_chunk_staging() {
            self.materialize_from_chunks()?;
        }
        let len = new_size as usize;
        if self.staged.is_none() {
            let cur = self.vol.read_file_data(self.inode_id, &self.base_inode)?;
            self.staged = Some(cur);
        }
        self.staged
            .as_mut()
            .expect("staged initialized")
            .resize(len, 0);
        Ok(())
    }

    /// Atomically commits staged changes via CoW + ordered WAL v2, returning the new
    /// persistent `inode.generation`.
    pub fn commit(self) -> Result<u64, DiskManagerError> {
        self.commit_inner(None)
    }

    /// Conditionally commits only if `base_inode.generation == expected_generation`,
    /// returning [`DiskManagerError::GenerationConflict`] otherwise.
    pub fn commit_if_generation(self, expected_generation: u64) -> Result<u64, DiskManagerError> {
        self.commit_inner(Some(expected_generation))
    }

    fn commit_inner(mut self, expected_gen: Option<u64>) -> Result<u64, DiskManagerError> {
        if let Some(exp) = expected_gen
            && self.base_inode.generation != exp
        {
            return Err(DiskManagerError::GenerationConflict {
                inode_id: self.inode_id,
                expected: exp,
                found: self.base_inode.generation,
            });
        }

        let has_filters = self.has_active_filters();
        if let CompressionMode::Seekable { level, .. } = self.compression
            && !has_filters
        {
            if let Some(buf) = self.staged.take() {
                self.staged_chunks.clear();
                for (cidx, chunk) in buf.chunks(CHUNK_SIZE_64K).enumerate() {
                    self.staged_chunks.insert(cidx, chunk.to_vec());
                }
                self.staged_size = Some(buf.len() as u64);
            }
            if !self.has_chunk_staging() {
                return Ok(self.base_inode.generation);
            }
            let new_size = self.staged_size.unwrap_or(self.base_inode.logical_size());
            return self.vol.commit_seekable_64k_partial(
                self.inode_id,
                &self.base_inode,
                std::mem::take(&mut self.staged_chunks),
                new_size,
                level,
            );
        }

        if self.has_chunk_staging() {
            self.materialize_from_chunks()?;
        }
        let Some(mut plaintext) = self.staged.take() else {
            return Ok(self.base_inode.generation);
        };

        let sb = self.vol.superblock_copy();

        // Out-of-lock CPU pipeline: filter -> Zstd compress -> AEAD encrypt.
        let orig_len = plaintext.len();
        let is_enc_vol = self.vol.encryption_key.is_some();
        let mut filtered = if has_filters && !plaintext.is_empty() {
            let out = apply_filters_cow(&plaintext, &self.filters).into_owned();
            if is_enc_vol {
                zeroize::Zeroize::zeroize(&mut plaintext);
            }
            out
        } else {
            plaintext
        };

        let zstd_level: Option<i32> = match self.compression {
            CompressionMode::Never => None,
            CompressionMode::Always => Some(3),
            CompressionMode::Auto => (filtered.len() >= 8192).then_some(3),
            CompressionMode::Stream { level } | CompressionMode::Seekable { level, .. } => {
                Some(if level == 0 { 3 } else { level })
            }
        };
        let (mut payload_plain, is_compressed) = match zstd_level {
            None => (filtered, false),
            Some(level) => {
                let comp = compress_frame(&filtered, level).map_err(DiskManagerError::Io)?;
                if comp.len() < filtered.len() {
                    if is_enc_vol {
                        zeroize::Zeroize::zeroize(&mut filtered);
                    }
                    (comp, true)
                } else {
                    (filtered, false)
                }
            }
        };

        let (disk_bytes, enc_nonce, is_encrypted) = if let Some(ref key) = self.vol.encryption_key {
            let nonce = generate_nonce();
            let (aad_buf, aad_len) =
                file_aad_for_scheme_stack(self.inode_id, sb.encryption_version);
            let ct = encrypt_data_for_scheme(
                &payload_plain,
                key,
                &nonce,
                &aad_buf[..aad_len],
                sb.encryption_version,
            );
            zeroize::Zeroize::zeroize(&mut payload_plain);
            (ct?, nonce, true)
        } else {
            (payload_plain, [0u8; 24], false)
        };

        let mut new_inode = self.base_inode;
        new_inode.blocks = [0u64; 12];
        new_inode.triple_indirect = 0;
        new_inode.flags &= !INODE_FLAG_SEEKABLE_64K;
        new_inode.encrypted = is_encrypted;
        new_inode.encryption_nonce = enc_nonce;
        new_inode.filter_delta = has_filters && self.filters.delta && orig_len > 0;
        new_inode.filter_shuffle = has_filters && self.filters.shuffle && orig_len > 0;
        new_inode.filter_bitshuffle = has_filters && self.filters.bitshuffle && orig_len > 0;
        new_inode.filter_typesize = if has_filters && orig_len > 0 {
            self.filters.typesize
        } else {
            0
        };
        if is_compressed {
            new_inode.size = orig_len as u64;
            new_inode.compressed_size = disk_bytes.len() as u64;
        } else {
            new_inode.size = disk_bytes.len() as u64;
            new_inode.compressed_size = 0;
        }
        new_inode.modified_at = now_unix_secs();
        new_inode.generation = self.base_inode.generation.wrapping_add(1).max(1);

        let new_gen = self.vol.commit_cow_file_write(
            self.inode_id,
            &self.base_inode,
            new_inode,
            &disk_bytes,
        )?;
        Ok(new_gen)
    }
}

impl Drop for SharedFileWriter {
    fn drop(&mut self) {
        if self.vol.encryption_key.is_some() {
            if let Some(ref mut buf) = self.staged {
                zeroize::Zeroize::zeroize(buf);
            }
            for buf in self.staged_chunks.values_mut() {
                zeroize::Zeroize::zeroize(buf);
            }
        }
    }
}

// -----------------------------------------------------------------------------
// Internal SharedVolumeInner operations
// -----------------------------------------------------------------------------

impl SharedVolumeInner {
    #[inline]
    fn superblock_copy(&self) -> SuperBlock {
        *crate::read_unpoisoned(&self.sb)
    }

    #[inline]
    fn ptrs_per_block(&self) -> usize {
        if self.metadata_crc {
            PTRS_PER_BLOCK_CRC
        } else {
            PTRS_PER_BLOCK
        }
    }

    #[inline]
    fn is_data_block(sb: &SuperBlock, blk: u64) -> bool {
        blk >= sb.data_block_start && blk < sb.block_count
    }

    fn is_inode_allocated(
        &self,
        file: &File,
        sb: &SuperBlock,
        inode_id: u64,
    ) -> Result<bool, DiskManagerError> {
        if inode_id >= sb.usable_inode_count() {
            return Ok(false);
        }
        let off = sb.inode_bitmap_block * BLOCK_SIZE as u64 + inode_id / 8;
        let mut byte = [0u8; 1];
        file_read_exact_at(file, off, &mut byte)?;
        Ok((byte[0] & (1u8 << (inode_id % 8))) != 0)
    }

    #[inline]
    fn ensure_data_block_range(
        &self,
        file: &File,
        sb: &mut SuperBlock,
        start_blk: u64,
        count: u64,
    ) -> Result<bool, DiskManagerError> {
        if count == 0 || start_blk < sb.data_block_start {
            return Ok(false);
        }
        let Some(end) = start_blk.checked_add(count) else {
            return Ok(false);
        };
        if end <= sb.block_count {
            return Ok(true);
        }
        let latest = self.superblock_copy();
        if latest.block_count > sb.block_count {
            *sb = latest;
            if end <= sb.block_count {
                return Ok(true);
            }
        }
        if let Some(refreshed) = self.refresh_superblock_if_grown(file)? {
            *sb = refreshed;
        }
        Ok(start_blk >= sb.data_block_start && end <= sb.block_count)
    }

    #[inline]
    fn ensure_data_block(
        &self,
        file: &File,
        sb: &mut SuperBlock,
        blk: u64,
    ) -> Result<bool, DiskManagerError> {
        self.ensure_data_block_range(file, sb, blk, 1)
    }

    fn refresh_superblock_if_grown(
        &self,
        file: &File,
    ) -> Result<Option<SuperBlock>, DiskManagerError> {
        self.sb_fstat_probes.fetch_add(1, Ordering::Relaxed);
        let cur_file_len = file.metadata()?.len();
        if cur_file_len == self.file_len.load(Ordering::Acquire) {
            return Ok(None);
        }
        let mut b0 = [0u8; BLOCK_SIZE];
        file_read_exact_at(file, 0, &mut b0)?;
        let sb: SuperBlock = bincode::deserialize(&b0)?;
        let len_usize = usize::try_from(cur_file_len).map_err(|_| {
            DiskManagerError::CorruptedSuperblock("Image size exceeds platform address space")
        })?;
        sb.validate(len_usize)
            .map_err(DiskManagerError::CorruptedSuperblock)?;
        if let Some(ref key) = self.encryption_key
            && sb.has_header_mac()
            && !verify_superblock_mac(key, &sb)
        {
            return Err(DiskManagerError::DecryptionFailed);
        }
        let prev = self.superblock_copy();
        if sb.block_size != prev.block_size
            || sb.inode_bitmap_block != prev.inode_bitmap_block
            || sb.data_bitmap_block != prev.data_bitmap_block
            || sb.inode_table_block != prev.inode_table_block
            || sb.data_block_start != prev.data_block_start
            || sb.inode_count != prev.inode_count
            || sb.encrypted != prev.encrypted
            || sb.encryption_version != prev.encryption_version
            || sb.format_version != prev.format_version
        {
            return Err(DiskManagerError::CorruptedSuperblock(
                "SuperBlock geometry changed incompatibly while mounted",
            ));
        }
        *crate::write_unpoisoned(&self.sb) = sb;
        self.file_len.store(cur_file_len, Ordering::Release);
        Ok(Some(sb))
    }

    fn load_xattr_block(
        &self,
        file: &File,
        sb: &mut SuperBlock,
        inode_id: u64,
        inode: &Inode,
    ) -> Result<XattrBlock, DiskManagerError> {
        let xb_blk = inode.xattr_block;
        if xb_blk == 0 {
            return Ok(XattrBlock::new());
        }
        if !self.ensure_data_block(file, sb, xb_blk)? {
            return Err(DiskManagerError::Io(io::Error::new(
                io::ErrorKind::InvalidData,
                "Inode xattr block pointer outside data area",
            )));
        }
        let mut raw = [0u8; BLOCK_SIZE];
        file_read_exact_at(file, xb_blk * BLOCK_SIZE as u64, &mut raw)?;
        if sb.encrypted {
            let key = self
                .encryption_key
                .as_ref()
                .ok_or(DiskManagerError::DecryptionFailed)?;
            XattrBlock::decode_encrypted_block(&raw, key, sb.encryption_version, inode_id)
        } else {
            XattrBlock::decode_plain_block(&raw)
        }
    }

    fn encode_xattr_block(
        &self,
        sb: &SuperBlock,
        inode_id: u64,
        xb: &XattrBlock,
    ) -> Result<[u8; BLOCK_SIZE], DiskManagerError> {
        if sb.encrypted {
            let key = self
                .encryption_key
                .as_ref()
                .ok_or(DiskManagerError::DecryptionFailed)?;
            xb.encode_encrypted_block(key, sb.encryption_version, inode_id)
        } else {
            xb.encode_plain_block()
        }
    }

    fn seek_inode_data_or_hole(
        &self,
        inode: &Inode,
        offset: u64,
        whence: SeekWhence,
    ) -> Result<Option<u64>, DiskManagerError> {
        let file_size = inode.logical_size();
        if offset >= file_size {
            return Ok(None);
        }
        let is_seekable = (inode.flags & INODE_FLAG_SEEKABLE_64K) != 0;
        if !is_seekable
            && (inode.compressed_size > 0 || inode.encrypted || inode.filter_typesize > 0)
        {
            return Ok(match whence {
                SeekWhence::Data => Some(offset),
                SeekWhence::Hole => Some(file_size),
            });
        }

        let file = self.coord.file_arc();
        let mut sb = self.superblock_copy();
        let ptrs_fanout = self.ptrs_per_block();
        let max_logical = BlockPath::max_logical_blocks(ptrs_fanout) as u64;
        let unit_bytes = if is_seekable {
            CHUNK_SIZE_64K as u64
        } else {
            BLOCK_SIZE as u64
        };
        let want_present = matches!(whence, SeekWhence::Data);
        let total_units = file_size.div_ceil(unit_bytes).min(max_logical);
        let start_u = offset / unit_bytes;
        if start_u >= total_units {
            return Ok(if want_present { None } else { Some(file_size) });
        }

        #[inline]
        fn result_offset(u: u64, start_u: u64, offset: u64, unit_bytes: u64) -> u64 {
            if u == start_u {
                offset
            } else {
                u.saturating_mul(unit_bytes)
            }
        }

        let slot_is_present =
            |sb: &mut SuperBlock, raw: u64| -> Result<bool, DiskManagerError> {
                if raw == 0 {
                    return Ok(false);
                }
                if is_seekable {
                    let ce = ChunkEntry(raw);
                    if ce.is_empty() || ce.block_count() == 0 {
                        return Ok(false);
                    }
                    self.ensure_data_block_range(
                        &file,
                        sb,
                        ce.start_block() as u64,
                        ce.block_count() as u64,
                    )
                } else {
                    self.ensure_data_block(&file, sb, raw)
                }
            };

        let read_ptr_block = |blk: u64| -> Result<[u64; PTRS_PER_BLOCK], DiskManagerError> {
            let mut raw = [0u8; BLOCK_SIZE];
            file_read_exact_at(&file, blk * BLOCK_SIZE as u64, &mut raw)?;
            if self.metadata_crc && !verify_indirect_block(&raw) {
                return Err(DiskManagerError::Io(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "Indirect block CRC32C mismatch",
                )));
            }
            let mut ptrs = [0u64; PTRS_PER_BLOCK];
            let count = ptrs_fanout.min(BLOCK_SIZE / 8);
            for (dst, chunk) in ptrs[..count]
                .iter_mut()
                .zip(raw[..count * 8].as_chunks::<8>().0)
            {
                *dst = u64::from_le_bytes(*chunk);
            }
            Ok(ptrs)
        };

        const DIRECT_END: u64 = DIRECT_BLOCKS as u64;
        let single_span = ptrs_fanout as u64;
        let single_end = DIRECT_END + single_span;
        let double_sub = single_span * single_span;
        let double_end = single_end + double_sub;

        let mut u = start_u;

        // 1. Direct slots (0..10)
        while u < DIRECT_END && u < total_units {
            if slot_is_present(&mut sb, inode.blocks[u as usize])? == want_present {
                return Ok(Some(result_offset(u, start_u, offset, unit_bytes)));
            }
            u += 1;
        }

        // 2. Single Indirect (10..single_end)
        let s_limit = total_units.min(single_end);
        if u < s_limit {
            let sib = inode.blocks[10];
            if !self.ensure_data_block(&file, &mut sb, sib)? {
                if !want_present {
                    return Ok(Some(result_offset(u, start_u, offset, unit_bytes)));
                }
                u = s_limit;
            } else {
                let ptrs = read_ptr_block(sib)?;
                while u < s_limit {
                    let slot = (u - DIRECT_END) as usize;
                    if slot_is_present(&mut sb, ptrs[slot])? == want_present {
                        return Ok(Some(result_offset(u, start_u, offset, unit_bytes)));
                    }
                    u += 1;
                }
            }
        }

        // 3. Double Indirect (single_end..double_end)
        let d_limit = total_units.min(double_end);
        if u < d_limit {
            let dib = inode.blocks[11];
            if !self.ensure_data_block(&file, &mut sb, dib)? {
                if !want_present {
                    return Ok(Some(result_offset(u, start_u, offset, unit_bytes)));
                }
                u = d_limit;
            } else {
                let dib_ptrs = read_ptr_block(dib)?;
                while u < d_limit {
                    let rel = u - single_end;
                    let a = (rel / single_span) as usize;
                    let sib = dib_ptrs[a];
                    let sib_end = (single_end + ((a as u64) + 1) * single_span).min(d_limit);
                    if !self.ensure_data_block(&file, &mut sb, sib)? {
                        if !want_present {
                            return Ok(Some(result_offset(u, start_u, offset, unit_bytes)));
                        }
                        u = sib_end;
                    } else {
                        let sib_ptrs = read_ptr_block(sib)?;
                        while u < sib_end {
                            let b = ((u - single_end) % single_span) as usize;
                            if slot_is_present(&mut sb, sib_ptrs[b])? == want_present {
                                return Ok(Some(result_offset(u, start_u, offset, unit_bytes)));
                            }
                            u += 1;
                        }
                    }
                }
            }
        }

        // 4. Triple Indirect (double_end..max_logical)
        if u < total_units {
            let tib = inode.triple_indirect;
            if !self.ensure_data_block(&file, &mut sb, tib)? {
                if !want_present {
                    return Ok(Some(result_offset(u, start_u, offset, unit_bytes)));
                }
                return Ok(None);
            }
            let tib_ptrs = read_ptr_block(tib)?;
            while u < total_units {
                let rel = u - double_end;
                let a = (rel / double_sub) as usize;
                let dib = tib_ptrs[a];
                let dib_end = (double_end + ((a as u64) + 1) * double_sub).min(total_units);
                if !self.ensure_data_block(&file, &mut sb, dib)? {
                    if !want_present {
                        return Ok(Some(result_offset(u, start_u, offset, unit_bytes)));
                    }
                    u = dib_end;
                    continue;
                }
                let dib_ptrs = read_ptr_block(dib)?;
                while u < dib_end {
                    let sub_rel = (u - double_end) % double_sub;
                    let b = (sub_rel / single_span) as usize;
                    let sib = dib_ptrs[b];
                    let sib_start = double_end + (a as u64) * double_sub + (b as u64) * single_span;
                    let sib_end = (sib_start + single_span).min(dib_end);
                    if !self.ensure_data_block(&file, &mut sb, sib)? {
                        if !want_present {
                            return Ok(Some(result_offset(u, start_u, offset, unit_bytes)));
                        }
                        u = sib_end;
                    } else {
                        let sib_ptrs = read_ptr_block(sib)?;
                        while u < sib_end {
                            let c = ((u - double_end) % single_span) as usize;
                            if slot_is_present(&mut sb, sib_ptrs[c])? == want_present {
                                return Ok(Some(result_offset(u, start_u, offset, unit_bytes)));
                            }
                            u += 1;
                        }
                    }
                }
            }
        }

        if want_present {
            Ok(None)
        } else {
            Ok(Some(file_size))
        }
    }

    #[inline]
    fn is_forged_unencrypted_file(&self, inode: &Inode) -> bool {
        let has_payload = inode.size > 0
            || inode.compressed_size > 0
            || inode.triple_indirect != 0
            || inode.blocks.iter().any(|&b| b != 0);
        self.superblock_copy().encrypted
            && inode.mode == FileType::File
            && !inode.encrypted
            && has_payload
    }

    /// Reads exactly 256 bytes for `inode_id` directly from disk, bypassing
    /// the 4 KiB `MetadataBlockCache` to avoid false sharing with neighbor inodes.
    fn read_inode_direct(&self, inode_id: u64) -> Result<Inode, DiskManagerError> {
        let sb = self.superblock_copy();
        if inode_id >= sb.usable_inode_count() {
            return Err(io_invalid_input("Inode ID out of bounds"));
        }
        let off = sb
            .inode_table_block
            .checked_mul(BLOCK_SIZE as u64)
            .and_then(|t| t.checked_add(inode_id.checked_mul(INODE_SLOT_SIZE as u64)?))
            .ok_or(DiskManagerError::CorruptedSuperblock("Inode offset overflow"))?;
        let file = self.coord.file_arc();
        let mut slot = [0u8; INODE_SLOT_SIZE];
        file_read_exact_at(&file, off, &mut slot)?;
        let version = sb.inode_record_version_for(inode_id);
        decode_for(&slot, version).map_err(DiskManagerError::InodeFormat)
    }

    fn write_inode_direct(
        &self,
        file: &File,
        sb: &SuperBlock,
        inode_id: u64,
        inode: &Inode,
    ) -> Result<(), DiskManagerError> {
        let off = sb
            .inode_table_block
            .checked_mul(BLOCK_SIZE as u64)
            .and_then(|t| t.checked_add(inode_id.checked_mul(INODE_SLOT_SIZE as u64)?))
            .ok_or(DiskManagerError::CorruptedSuperblock("Inode offset overflow"))?;
        let slot = encode_v2(inode);
        file_write_all_at(file, off, &slot)?;
        Ok(())
    }

    fn dir_gen_get(&self, dir_id: u64) -> Option<u64> {
        let shard = &self.dir_gens[dir_gen_shard_idx(dir_id)];
        crate::read_unpoisoned(shard).get(&dir_id).copied()
    }

    fn dir_gen_set(&self, dir_id: u64, generation: u64) {
        let shard = &self.dir_gens[dir_gen_shard_idx(dir_id)];
        crate::write_unpoisoned(shard).insert(dir_id, generation);
    }

    fn encode_entry_name(
        &self,
        parent_id: u64,
        plain_name: &str,
    ) -> Result<String, DiskManagerError> {
        if let Some(ref key) = self.encryption_key {
            let scheme = self.superblock_copy().encryption_version;
            encrypt_filename_for_scheme(key, parent_id, plain_name, scheme)
                .map_err(DiskManagerError::Encryption)
        } else {
            Ok(plain_name.to_string())
        }
    }

    fn decode_entry_name(
        &self,
        parent_id: u64,
        stored_name: &str,
    ) -> Result<String, DiskManagerError> {
        if let Some(ref key) = self.encryption_key {
            let scheme = self.superblock_copy().encryption_version;
            decrypt_filename_authenticated(key, parent_id, stored_name, scheme)
                .map_err(DiskManagerError::Encryption)
        } else {
            Ok(stored_name.to_string())
        }
    }

    fn dir_lookup_component(
        &self,
        dir_id: u64,
        dir_inode: &Inode,
        plain_name: &str,
    ) -> Result<Option<u64>, DiskManagerError> {
        let stored_name = self.encode_entry_name(dir_id, plain_name)?;

        // Fast path: optimistic lock-free lookup validated by CRC32C-covered `generation`.
        if self.opts.path_walk_mode == PathWalkMode::OptimisticGeneration
            && dir_inode.generation > 0
            && self.dir_gen_get(dir_id) == Some(dir_inode.generation)
        {
            let cached = {
                let shard = self.dir_cache.read_shard(dir_id);
                shard.get(&dir_id).and_then(|idx| {
                    if let Some(&(id, _, _)) = idx.stored.get(&stored_name) {
                        Some(Some(id))
                    } else if idx.complete {
                        Some(None)
                    } else {
                        None
                    }
                })
            };
            if let Some(res) = cached {
                self.dir_cache.record_hit(dir_id);
                return Ok(res);
            }
        }
        self.dir_cache.record_miss(dir_id);

        // Slow path: acquire brief shared Level 1 lock on this directory, verify & scan `ODIR`.
        let sb = self.superblock_copy();
        let range = inode_slot_lock_range(&sb, dir_id)
            .ok_or_else(|| io_invalid_input("Directory inode ID out of bounds"))?;
        let _lease = self
            .coord
            .acquire_inode_read(dir_id, range, self.opts.lock_timeout)?;
        let fresh_dir = self.read_inode_direct(dir_id)?;
        let entries = self.read_raw_dir_entries(&fresh_dir)?;
        let mut found = None;
        let mut idx = DirIndex {
            complete: true,
            ..Default::default()
        };
        for e in entries {
            if e.name == stored_name {
                found = Some(e.inode);
            }
            let h = e.hash;
            idx.stored.insert(e.name, (e.inode, 0, h));
        }
        self.dir_cache.write_shard(dir_id).insert(dir_id, idx);
        self.dir_gen_set(dir_id, fresh_dir.generation);
        Ok(found)
    }

    fn find_stored_name_in_dir(
        &self,
        dir_inode: &Inode,
        stored_name: &str,
    ) -> Result<Option<u64>, DiskManagerError> {
        let h = hash_filename(stored_name);
        let file = self.coord.file_arc();
        let mut sb = self.superblock_copy();
        let n_blocks = dir_inode.size.div_ceil(BLOCK_SIZE as u64) as usize;
        let ind_cache = IndirectReadCache::default();
        let mut blk = [0u8; BLOCK_SIZE];
        for i in 0..n_blocks {
            let Some(phys) =
                self.resolve_block_cached(&file, &mut sb, dir_inode, &ind_cache, i)?
            else {
                continue;
            };
            if phys == 0 {
                continue;
            }
            if !self.ensure_data_block(&file, &mut sb, phys)? {
                return Err(DiskManagerError::CorruptedSuperblock(
                    "Directory block pointer out of bounds",
                ));
            }
            file_read_exact_at(&file, phys * BLOCK_SIZE as u64, &mut blk)?;
            let slice = dir_block_payload_slice_raw(&blk, self.metadata_crc).ok_or_else(|| {
                DiskManagerError::Io(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "Directory block CRC32C mismatch",
                ))
            })?;
            if let Some(id) = find_entry_in_block_with_hash(slice, stored_name, h) {
                return Ok(Some(id));
            }
        }
        Ok(None)
    }

    fn read_raw_dir_entries(
        &self,
        dir_inode: &Inode,
    ) -> Result<Vec<DirectoryEntry>, DiskManagerError> {
        let file = self.coord.file_arc();
        let mut sb = self.superblock_copy();
        let n_blocks = dir_inode.size.div_ceil(BLOCK_SIZE as u64) as usize;
        let ind_cache = IndirectReadCache::default();
        let mut out = Vec::new();
        let mut blk = [0u8; BLOCK_SIZE];
        for i in 0..n_blocks {
            let Some(phys) =
                self.resolve_block_cached(&file, &mut sb, dir_inode, &ind_cache, i)?
            else {
                continue;
            };
            if phys == 0 {
                continue;
            }
            if !self.ensure_data_block(&file, &mut sb, phys)? {
                return Err(DiskManagerError::CorruptedSuperblock(
                    "Directory block pointer out of bounds",
                ));
            }
            file_read_exact_at(&file, phys * BLOCK_SIZE as u64, &mut blk)?;
            let slice = dir_block_payload_slice_raw(&blk, self.metadata_crc).ok_or_else(|| {
                DiskManagerError::Io(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "Directory block CRC32C mismatch",
                ))
            })?;
            for entry_res in DirectoryIterator::new(slice) {
                let entry = entry_res.map_err(|e| {
                    DiskManagerError::Io(io::Error::new(io::ErrorKind::InvalidData, e.to_string()))
                })?;
                out.push(entry);
            }
        }
        Ok(out)
    }

    fn read_dir_entries(
        &self,
        dir_id: u64,
        dir_inode: &Inode,
    ) -> Result<Vec<DirectoryEntry>, DiskManagerError> {
        let mut entries = self.read_raw_dir_entries(dir_inode)?;
        for entry in &mut entries {
            entry.name = self.decode_entry_name(dir_id, &entry.name)?;
        }
        Ok(entries)
    }

    // -------------------------------------------------------------------------
    // Block pointer resolution (supports 512 / 511-slot OIND indirect blocks)
    // -------------------------------------------------------------------------

    fn resolve_block_read(
        &self,
        file: &File,
        sb: &mut SuperBlock,
        inode: &Inode,
        logical_idx: usize,
    ) -> Result<Option<u64>, DiskManagerError> {
        let ppb = self.ptrs_per_block();
        let Some(path) = BlockPath::from_logical_with_ptrs(logical_idx, ppb) else {
            return Ok(None);
        };
        let mut read_ptr = |blk_id: u64, slot: usize| -> Result<u64, DiskManagerError> {
            if !self.ensure_data_block(file, sb, blk_id)? {
                return Err(DiskManagerError::CorruptedSuperblock(
                    "Indirect block out of bounds",
                ));
            }
            let mut buf = [0u8; BLOCK_SIZE];
            file_read_exact_at(file, blk_id * BLOCK_SIZE as u64, &mut buf)?;
            if self.metadata_crc && !verify_indirect_block(&buf) {
                return Err(DiskManagerError::Io(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "Indirect block CRC32C mismatch",
                )));
            }
            let off = slot * 8;
            Ok(u64::from_le_bytes(buf[off..off + 8].try_into().unwrap()))
        };
        let phys = match path {
            BlockPath::Direct(i) => inode.blocks[i],
            BlockPath::Single(i) => {
                if inode.blocks[10] == 0 {
                    return Ok(None);
                }
                read_ptr(inode.blocks[10], i)?
            }
            BlockPath::Double(i1, i2) => {
                if inode.blocks[11] == 0 {
                    return Ok(None);
                }
                let sib = read_ptr(inode.blocks[11], i1)?;
                if sib == 0 {
                    return Ok(None);
                }
                read_ptr(sib, i2)?
            }
            BlockPath::Triple(i1, i2, i3) => {
                if inode.triple_indirect == 0 {
                    return Ok(None);
                }
                let dib = read_ptr(inode.triple_indirect, i1)?;
                if dib == 0 {
                    return Ok(None);
                }
                let sib = read_ptr(dib, i2)?;
                if sib == 0 {
                    return Ok(None);
                }
                read_ptr(sib, i3)?
            }
        };
        if phys == 0 {
            Ok(None)
        } else {
            Ok(Some(phys))
        }
    }

    fn collect_inode_all_blocks(
        &self,
        file: &File,
        sb: &mut SuperBlock,
        inode: &Inode,
    ) -> Result<Vec<u64>, DiskManagerError> {
        let mut out = Vec::new();
        let is_seekable = (inode.flags & INODE_FLAG_SEEKABLE_64K) != 0;
        let ppb = self.ptrs_per_block();
        let push_leaf =
            |sb: &mut SuperBlock, val: u64, dst: &mut Vec<u64>| -> Result<(), DiskManagerError> {
                if val == 0 {
                    return Ok(());
                }
                if is_seekable {
                    let entry = ChunkEntry(val);
                    let start = entry.start_block() as u64;
                    let count = entry.block_count() as u64;
                    if self.ensure_data_block_range(file, sb, start, count)? {
                        for b in start..start.saturating_add(count) {
                            dst.push(b);
                        }
                    } else {
                        for b in start..start.saturating_add(count) {
                            if self.ensure_data_block(file, sb, b)? {
                                dst.push(b);
                            }
                        }
                    }
                } else if self.ensure_data_block(file, sb, val)? {
                    dst.push(val);
                }
                Ok(())
            };
        let read_ptrs = |blk_id: u64| -> Result<Vec<u64>, DiskManagerError> {
            let mut buf = [0u8; BLOCK_SIZE];
            file_read_exact_at(file, blk_id * BLOCK_SIZE as u64, &mut buf)?;
            if self.metadata_crc && !verify_indirect_block(&buf) {
                return Err(DiskManagerError::Io(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "Indirect block CRC32C mismatch",
                )));
            }
            let mut ptrs = Vec::with_capacity(ppb);
            for i in 0..ppb {
                let v = u64::from_le_bytes(buf[i * 8..i * 8 + 8].try_into().unwrap());
                if v != 0 {
                    ptrs.push(v);
                }
            }
            Ok(ptrs)
        };

        for i in 0..DIRECT_BLOCKS {
            push_leaf(sb, inode.blocks[i], &mut out)?;
        }
        if self.ensure_data_block(file, sb, inode.blocks[10])? {
            let sib = inode.blocks[10];
            for p in read_ptrs(sib)? {
                push_leaf(sb, p, &mut out)?;
            }
            out.push(sib);
        }
        if self.ensure_data_block(file, sb, inode.blocks[11])? {
            let dib = inode.blocks[11];
            for sib in read_ptrs(dib)? {
                if self.ensure_data_block(file, sb, sib)? {
                    for p in read_ptrs(sib)? {
                        push_leaf(sb, p, &mut out)?;
                    }
                    out.push(sib);
                }
            }
            out.push(dib);
        }
        if self.ensure_data_block(file, sb, inode.triple_indirect)? {
            let tib = inode.triple_indirect;
            for dib in read_ptrs(tib)? {
                if self.ensure_data_block(file, sb, dib)? {
                    for sib in read_ptrs(dib)? {
                        if self.ensure_data_block(file, sb, sib)? {
                            for p in read_ptrs(sib)? {
                                push_leaf(sb, p, &mut out)?;
                            }
                            out.push(sib);
                        }
                    }
                    out.push(dib);
                }
            }
            out.push(tib);
        }
        Ok(out)
    }

    // -------------------------------------------------------------------------
    // Payload reading
    // -------------------------------------------------------------------------

    fn load_indirect_ptrs(
        &self,
        file: &File,
        sb: &mut SuperBlock,
        blk_id: u64,
    ) -> Result<Box<[u64; PTRS_PER_BLOCK]>, DiskManagerError> {
        if !self.ensure_data_block(file, sb, blk_id)? {
            return Err(DiskManagerError::CorruptedSuperblock(
                "Indirect block out of bounds",
            ));
        }
        let mut buf = [0u8; BLOCK_SIZE];
        file_read_exact_at(file, blk_id * BLOCK_SIZE as u64, &mut buf)?;
        if self.metadata_crc && !verify_indirect_block(&buf) {
            return Err(DiskManagerError::Io(io::Error::new(
                io::ErrorKind::InvalidData,
                "Indirect block CRC32C mismatch",
            )));
        }
        let mut ptrs = Box::new([0u64; PTRS_PER_BLOCK]);
        let count = self.ptrs_per_block().min(BLOCK_SIZE / 8);
        for (dst, chunk) in ptrs[..count]
            .iter_mut()
            .zip(buf[..count * 8].as_chunks::<8>().0)
        {
            *dst = u64::from_le_bytes(*chunk);
        }
        Ok(ptrs)
    }

    fn resolve_block_cached(
        &self,
        file: &File,
        sb: &mut SuperBlock,
        inode: &Inode,
        cache: &IndirectReadCache,
        logical_idx: usize,
    ) -> Result<Option<u64>, DiskManagerError> {
        let ppb = self.ptrs_per_block();
        let Some(path) = BlockPath::from_logical_with_ptrs(logical_idx, ppb) else {
            return Ok(None);
        };
        let get_sub =
            |sb: &mut SuperBlock, blk_id: u64, slot: usize| -> Result<u64, DiskManagerError> {
                if let Some(tbl) = crate::read_unpoisoned(&cache.sub_blocks).get(&blk_id) {
                    return Ok(tbl[slot]);
                }
                let loaded: Arc<[u64; PTRS_PER_BLOCK]> =
                    Arc::from(*self.load_indirect_ptrs(file, sb, blk_id)?);
                let val = loaded[slot];
                crate::write_unpoisoned(&cache.sub_blocks)
                    .entry(blk_id)
                    .or_insert(loaded);
                Ok(val)
            };
        let phys = match path {
            BlockPath::Direct(i) => inode.blocks[i],
            BlockPath::Single(i) => {
                if inode.blocks[10] == 0 {
                    return Ok(None);
                }
                let tbl = if let Some(p) = cache.sib.get() {
                    p
                } else {
                    let loaded = self.load_indirect_ptrs(file, sb, inode.blocks[10])?;
                    cache.sib.get_or_init(|| loaded)
                };
                tbl[i]
            }
            BlockPath::Double(i1, i2) => {
                if inode.blocks[11] == 0 {
                    return Ok(None);
                }
                let dib = if let Some(p) = cache.dib.get() {
                    p
                } else {
                    let loaded = self.load_indirect_ptrs(file, sb, inode.blocks[11])?;
                    cache.dib.get_or_init(|| loaded)
                };
                let sib = dib[i1];
                if sib == 0 {
                    return Ok(None);
                }
                get_sub(sb, sib, i2)?
            }
            BlockPath::Triple(i1, i2, i3) => {
                if inode.triple_indirect == 0 {
                    return Ok(None);
                }
                let tib = if let Some(p) = cache.tib.get() {
                    p
                } else {
                    let loaded = self.load_indirect_ptrs(file, sb, inode.triple_indirect)?;
                    cache.tib.get_or_init(|| loaded)
                };
                let dib = tib[i1];
                if dib == 0 {
                    return Ok(None);
                }
                let sib = get_sub(sb, dib, i2)?;
                if sib == 0 {
                    return Ok(None);
                }
                get_sub(sb, sib, i3)?
            }
        };
        if phys == 0 {
            Ok(None)
        } else {
            Ok(Some(phys))
        }
    }

    fn read_raw_range_cached(
        &self,
        inode_id: u64,
        inode: &Inode,
        cache: &IndirectReadCache,
        file_offset: u64,
        dst: &mut [u8],
    ) -> Result<(), DiskManagerError> {
        if dst.is_empty() {
            return Ok(());
        }

        // Fast path for non-streaming reads (`<= 64 KiB`) on generation-versioned inodes:
        // generation-keyed 64-shard page cache serves repeated hits with zero `sb` lock,
        // zero `file_arc` clone, zero indirect-block lookup, and zero `pread` syscall.
        if dst.len() <= SHARED_PAGE_CACHE_BYPASS_BYTES && inode.generation > 0 {
            let mut file_sb: Option<(Arc<File>, SuperBlock)> = None;
            let mut pos = 0usize;
            let mut cur_off = file_offset;
            while pos < dst.len() {
                let blk_idx = (cur_off / BLOCK_SIZE as u64) as usize;
                let in_blk = (cur_off % BLOCK_SIZE as u64) as usize;
                let take = (BLOCK_SIZE - in_blk).min(dst.len() - pos);
                if self.page_cache.get_into(
                    inode_id,
                    inode.generation,
                    blk_idx as u64,
                    in_blk,
                    &mut dst[pos..pos + take],
                ) {
                    pos += take;
                    cur_off += take as u64;
                    continue;
                }
                let (file, sb) =
                    file_sb.get_or_insert_with(|| (self.coord.file_arc(), self.superblock_copy()));
                match self.resolve_block_cached(file, sb, inode, cache, blk_idx)? {
                    Some(phys) => {
                        if !self.ensure_data_block(file, sb, phys)? {
                            return Err(DiskManagerError::CorruptedSuperblock(
                                "Data block pointer out of bounds",
                            ));
                        }
                        let mut page = Box::new([0u8; BLOCK_SIZE]);
                        file_read_exact_at(file, phys * BLOCK_SIZE as u64, &mut page[..])?;
                        dst[pos..pos + take].copy_from_slice(&page[in_blk..in_blk + take]);
                        self.page_cache
                            .insert(inode_id, inode.generation, blk_idx as u64, page);
                    }
                    None => {
                        dst[pos..pos + take].fill(0);
                    }
                }
                pos += take;
                cur_off += take as u64;
            }
            return Ok(());
        }

        // Streaming / unversioned path: coalesce contiguous physical blocks (up to 1 MiB)
        // into a single `pread` syscall, bypassing the page cache to prevent thrashing.
        let file = self.coord.file_arc();
        let mut sb = self.superblock_copy();
        let mut pos = 0usize;
        let mut cur_off = file_offset;
        let mut blk_buf = [0u8; BLOCK_SIZE];
        while pos < dst.len() {
            let blk_idx = (cur_off / BLOCK_SIZE as u64) as usize;
            let in_blk = (cur_off % BLOCK_SIZE as u64) as usize;
            let take = (BLOCK_SIZE - in_blk).min(dst.len() - pos);
            match self.resolve_block_cached(&file, &mut sb, inode, cache, blk_idx)? {
                Some(phys) => {
                    if !self.ensure_data_block(&file, &mut sb, phys)? {
                        return Err(DiskManagerError::CorruptedSuperblock(
                            "Data block pointer out of bounds",
                        ));
                    }
                    if in_blk == 0 && take == BLOCK_SIZE {
                        let mut run_blks = 1usize;
                        let mut next_pos = pos + BLOCK_SIZE;
                        while run_blks < MAX_COALESCED_EXTENT_BLOCKS
                            && dst.len() - next_pos >= BLOCK_SIZE
                        {
                            let next_idx = blk_idx + run_blks;
                            match self.resolve_block_cached(&file, &mut sb, inode, cache, next_idx)?
                            {
                                Some(next_phys)
                                    if next_phys == phys + run_blks as u64
                                        && next_phys >= sb.data_block_start
                                        && next_phys < sb.block_count =>
                                {
                                    run_blks += 1;
                                    next_pos += BLOCK_SIZE;
                                }
                                _ => break,
                            }
                        }
                        let run_bytes = run_blks * BLOCK_SIZE;
                        file_read_exact_at(
                            &file,
                            phys * BLOCK_SIZE as u64,
                            &mut dst[pos..pos + run_bytes],
                        )?;
                        pos += run_bytes;
                        cur_off += run_bytes as u64;
                        continue;
                    }
                    file_read_exact_at(&file, phys * BLOCK_SIZE as u64, &mut blk_buf)?;
                    dst[pos..pos + take].copy_from_slice(&blk_buf[in_blk..in_blk + take]);
                }
                None => {
                    if in_blk == 0 && take == BLOCK_SIZE {
                        let mut zero_bytes = take;
                        let mut next_idx = blk_idx + 1;
                        while pos + zero_bytes < dst.len() {
                            let rem = dst.len() - (pos + zero_bytes);
                            let next_take = BLOCK_SIZE.min(rem);
                            if self
                                .resolve_block_cached(&file, &mut sb, inode, cache, next_idx)?
                                .is_none()
                            {
                                zero_bytes += next_take;
                                next_idx += 1;
                            } else {
                                break;
                            }
                        }
                        dst[pos..pos + zero_bytes].fill(0);
                        pos += zero_bytes;
                        cur_off += zero_bytes as u64;
                        continue;
                    }
                    dst[pos..pos + take].fill(0);
                }
            }
            pos += take;
            cur_off += take as u64;
        }
        Ok(())
    }

    fn read_raw_range(
        &self,
        inode: &Inode,
        file_offset: u64,
        dst: &mut [u8],
    ) -> Result<(), DiskManagerError> {
        let file = self.coord.file_arc();
        let mut sb = self.superblock_copy();
        let mut pos = 0usize;
        let mut cur_off = file_offset;
        let mut blk_buf = [0u8; BLOCK_SIZE];
        while pos < dst.len() {
            let blk_idx = (cur_off / BLOCK_SIZE as u64) as usize;
            let in_blk = (cur_off % BLOCK_SIZE as u64) as usize;
            let take = (BLOCK_SIZE - in_blk).min(dst.len() - pos);
            match self.resolve_block_read(&file, &mut sb, inode, blk_idx)? {
                Some(phys) => {
                    if !self.ensure_data_block(&file, &mut sb, phys)? {
                        return Err(DiskManagerError::CorruptedSuperblock(
                            "Data block pointer out of bounds",
                        ));
                    }
                    if in_blk == 0 && take == BLOCK_SIZE {
                        file_read_exact_at(
                            &file,
                            phys * BLOCK_SIZE as u64,
                            &mut dst[pos..pos + take],
                        )?;
                    } else {
                        file_read_exact_at(&file, phys * BLOCK_SIZE as u64, &mut blk_buf)?;
                        dst[pos..pos + take].copy_from_slice(&blk_buf[in_blk..in_blk + take]);
                    }
                }
                None => {
                    dst[pos..pos + take].fill(0);
                }
            }
            pos += take;
            cur_off += take as u64;
        }
        Ok(())
    }

    fn read_file_data(&self, inode_id: u64, inode: &Inode) -> Result<Vec<u8>, DiskManagerError> {
        if self.is_forged_unencrypted_file(inode) {
            return Err(DiskManagerError::DecryptionFailed);
        }
        if (inode.flags & INODE_FLAG_SEEKABLE_64K) != 0 {
            let len = usize::try_from(inode.logical_size())
                .map_err(|_| io_invalid_input("File too large for memory"))?;
            if len > DiskManager::MAX_READ_DATA_BYTES {
                return Err(io_invalid_input("File exceeds MAX_READ_DATA_BYTES"));
            }
            let mut out = DiskManager::try_alloc_zeroed_vec(len)?;
            self.read_seekable_64k_range(inode_id, inode, 0, &mut out)?;
            return Ok(out);
        }

        let mut sb = self.superblock_copy();
        let on_disk_len = if inode.compressed_size > 0 {
            inode.compressed_size
        } else {
            inode.size
        };
        if on_disk_len > DiskManager::MAX_READ_DATA_BYTES as u64 {
            return Err(io_invalid_input("File exceeds MAX_READ_DATA_BYTES"));
        }
        if inode.compressed_size > 0 {
            let mut data_area_bytes = sb
                .block_count
                .saturating_sub(sb.data_block_start)
                .saturating_mul(BLOCK_SIZE as u64);
            if on_disk_len > data_area_bytes {
                let file = self.coord.file_arc();
                if let Some(refreshed) = self.refresh_superblock_if_grown(&file)? {
                    sb = refreshed;
                    data_area_bytes = sb
                        .block_count
                        .saturating_sub(sb.data_block_start)
                        .saturating_mul(BLOCK_SIZE as u64);
                }
            }
            if on_disk_len > data_area_bytes {
                return Err(DiskManagerError::Io(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "Compressed file size exceeds data area",
                )));
            }
            if inode.size > DiskManager::MAX_DECOMPRESSED_STREAM_BYTES as u64 {
                return Err(DiskManagerError::Io(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "Decompressed stream size exceeds MAX_DECOMPRESSED_STREAM_BYTES",
                )));
            }
        }
        let on_disk_usize = usize::try_from(on_disk_len)
            .map_err(|_| io_invalid_input("File payload exceeds platform memory"))?;
        let mut raw = DiskManager::try_alloc_zeroed_vec(on_disk_usize)?;
        self.read_raw_range(inode, 0, &mut raw)?;

        let mut decrypted = if inode.encrypted {
            let key = self
                .encryption_key
                .as_ref()
                .ok_or(DiskManagerError::PasswordRequired)?;
            let (aad_buf, aad_len) = file_aad_for_scheme_stack(inode_id, sb.encryption_version);
            decrypt_data_for_scheme(
                &raw,
                key,
                &inode.encryption_nonce,
                &aad_buf[..aad_len],
                sb.encryption_version,
            )?
        } else {
            raw
        };

        let mut decompressed = if inode.compressed_size > 0 && !decrypted.is_empty() {
            let expected = usize::try_from(inode.size)
                .map_err(|_| io_invalid_input("Decompressed size exceeds platform memory"))?;
            if decrypted.len() >= 4 && decrypted[..4] == [0x28, 0xB5, 0x2F, 0xFD] {
                let res = decompress_frame_to_vec(&decrypted, expected).map_err(DiskManagerError::Io);
                if inode.encrypted {
                    zeroize::Zeroize::zeroize(&mut decrypted);
                }
                res?
            } else {
                decrypted
            }
        } else {
            decrypted
        };

        let has_filters = inode.filter_delta || inode.filter_shuffle || inode.filter_bitshuffle;
        if has_filters && !decompressed.is_empty() {
            let cfg = FilterConfig {
                delta: inode.filter_delta,
                shuffle: inode.filter_shuffle,
                bitshuffle: inode.filter_bitshuffle,
                typesize: inode.filter_typesize.max(1),
            };
            unapply_filters_in_place(&mut decompressed, &cfg);
        }
        Ok(decompressed)
    }

    fn read_single_seekable_chunk(
        &self,
        inode_id: u64,
        inode: &Inode,
        chunk_idx: usize,
    ) -> Result<Vec<u8>, DiskManagerError> {
        self.read_single_seekable_chunk_cached(inode_id, inode, None, chunk_idx)
    }

    #[allow(clippy::too_many_arguments)]
    fn decode_seekable_chunk_entry(
        &self,
        file: &File,
        encryption_version: u8,
        inode_id: u64,
        inode: &Inode,
        chunk_idx: usize,
        chunk_logical_len: usize,
        entry_raw: u64,
    ) -> Result<Vec<u8>, DiskManagerError> {
        if entry_raw == 0 {
            return Ok(vec![0u8; chunk_logical_len]);
        }
        let entry = ChunkEntry(entry_raw);
        let blk_cnt = entry.block_count() as usize;
        if blk_cnt == 0 || blk_cnt > 17 {
            return Err(DiskManagerError::CorruptedSuperblock(
                "Seekable chunk block count out of bounds",
            ));
        }
        let phys_bytes = blk_cnt * BLOCK_SIZE;
        let start_blk = entry.start_block() as u64;
        let mut raw = DiskManager::try_alloc_zeroed_vec(phys_bytes)?;
        file_read_exact_at(file, start_blk * BLOCK_SIZE as u64, &mut raw)?;
        let valid_len = if entry.is_raw() {
            if inode.encrypted {
                let cl = entry.compressed_len() as usize;
                if (40..65535).contains(&cl) {
                    cl
                } else {
                    chunk_logical_len + 40
                }
            } else {
                chunk_logical_len
            }
        } else {
            entry.compressed_len() as usize
        };
        let slice = &raw[..valid_len.min(raw.len())];
        let mut dec = if inode.encrypted {
            let key = self
                .encryption_key
                .as_ref()
                .ok_or(DiskManagerError::PasswordRequired)?;
            if slice.len() < 40 {
                return Err(DiskManagerError::DecryptionFailed);
            }
            let mut nonce = [0u8; 24];
            nonce.copy_from_slice(&slice[..24]);
            let (aad_buf, aad_len) = crate::encryption::chunk_aad_for_scheme_stack(
                inode_id,
                chunk_idx as u64,
                entry.flags(),
                encryption_version,
            );
            decrypt_data_for_scheme(
                &slice[24..],
                key,
                &nonce,
                &aad_buf[..aad_len],
                encryption_version,
            )?
        } else {
            slice.to_vec()
        };
        let mut chunk_plain = if entry.is_compressed() {
            let res = decompress_frame_to_vec(&dec, chunk_logical_len).map_err(DiskManagerError::Io);
            if inode.encrypted {
                zeroize::Zeroize::zeroize(&mut dec);
            }
            res?
        } else {
            dec
        };
        if chunk_plain.len() < chunk_logical_len {
            chunk_plain.resize(chunk_logical_len, 0);
        }
        Ok(chunk_plain)
    }

    fn read_single_seekable_chunk_cached(
        &self,
        inode_id: u64,
        inode: &Inode,
        ind_cache: Option<&IndirectReadCache>,
        chunk_idx: usize,
    ) -> Result<Vec<u8>, DiskManagerError> {
        let logical_size = inode.logical_size();
        let chunk_size = CHUNK_SIZE_64K as u64;
        let chunk_logical_start = (chunk_idx as u64).saturating_mul(chunk_size);
        if chunk_logical_start >= logical_size || (inode.flags & INODE_FLAG_SEEKABLE_64K) == 0 {
            return Ok(vec![0u8; CHUNK_SIZE_64K]);
        }
        let chunk_logical_len = (logical_size - chunk_logical_start).min(chunk_size) as usize;
        let file = self.coord.file_arc();
        let mut sb = self.superblock_copy();
        let entry_raw = match ind_cache {
            Some(c) => self.resolve_block_cached(&file, &mut sb, inode, c, chunk_idx)?,
            None => self.resolve_block_read(&file, &mut sb, inode, chunk_idx)?,
        }
        .unwrap_or(0);
        if entry_raw != 0 {
            let entry = ChunkEntry(entry_raw);
            let blk_cnt = entry.block_count() as usize;
            if blk_cnt == 0 || blk_cnt > 17 {
                return Err(DiskManagerError::CorruptedSuperblock(
                    "Seekable chunk block count out of bounds",
                ));
            }
            let start_blk = entry.start_block() as u64;
            if !self.ensure_data_block_range(&file, &mut sb, start_blk, blk_cnt as u64)? {
                return Err(DiskManagerError::CorruptedSuperblock(
                    "Seekable chunk run out of bounds",
                ));
            }
        }
        self.decode_seekable_chunk_entry(
            &file,
            sb.encryption_version,
            inode_id,
            inode,
            chunk_idx,
            chunk_logical_len,
            entry_raw,
        )
    }

    fn read_seekable_64k_range(
        &self,
        inode_id: u64,
        inode: &Inode,
        file_offset: u64,
        dst: &mut [u8],
    ) -> Result<usize, DiskManagerError> {
        self.read_seekable_64k_range_cached(inode_id, inode, None, file_offset, dst)
    }

    fn read_seekable_64k_range_cached(
        &self,
        inode_id: u64,
        inode: &Inode,
        ind_cache: Option<&IndirectReadCache>,
        file_offset: u64,
        dst: &mut [u8],
    ) -> Result<usize, DiskManagerError> {
        const MAX_PAR_DECODE_BATCH: usize = 32;

        let logical_size = inode.logical_size();
        if file_offset >= logical_size || dst.is_empty() {
            return Ok(0);
        }
        let chunk_size = CHUNK_SIZE_64K as u64;
        let end_off = file_offset
            .saturating_add(dst.len() as u64)
            .min(logical_size);
        let total_len = (end_off - file_offset) as usize;
        let first_chunk = (file_offset / chunk_size) as usize;
        let last_chunk = ((end_off - 1) / chunk_size) as usize;
        let cache_ver = if inode.generation > 0 {
            inode.generation
        } else {
            inode.modified_at
        };
        let comp_sz = inode.compressed_size as usize;

        // Single-chunk fast path: zero extra Vec allocation for misses vec.
        if first_chunk == last_chunk {
            let in_chunk = (file_offset % chunk_size) as usize;
            let chunk_logical_start = first_chunk as u64 * chunk_size;
            let chunk_logical_len = (logical_size - chunk_logical_start).min(chunk_size) as usize;
            let take = (chunk_logical_len - in_chunk).min(total_len);
            if let Some(n) = self.chunk_read_cache.copy_slice_if_hit(
                inode_id,
                first_chunk,
                cache_ver,
                comp_sz,
                in_chunk,
                &mut dst[..take],
            ) {
                return Ok(n);
            }
            let chunk_plain =
                self.read_single_seekable_chunk_cached(inode_id, inode, ind_cache, first_chunk)?;
            let copy_n = take.min(chunk_plain.len().saturating_sub(in_chunk));
            dst[..copy_n].copy_from_slice(&chunk_plain[in_chunk..in_chunk + copy_n]);
            self.chunk_read_cache.insert(
                inode_id,
                first_chunk,
                cache_ver,
                comp_sz,
                Arc::new(chunk_plain),
            );
            return Ok(copy_n);
        }

        // Multi-chunk path: serve cached chunks immediately and batch-decode misses.
        let mut misses: Vec<(usize, usize, usize, usize, usize)> = Vec::new();
        let mut pos = 0usize;
        let mut cur_off = file_offset;
        while cur_off < end_off {
            let chunk_idx = (cur_off / chunk_size) as usize;
            let in_chunk = (cur_off % chunk_size) as usize;
            let chunk_logical_start = chunk_idx as u64 * chunk_size;
            let chunk_logical_len = (logical_size - chunk_logical_start).min(chunk_size) as usize;
            let take = (chunk_logical_len - in_chunk).min((end_off - cur_off) as usize);

            if self
                .chunk_read_cache
                .copy_slice_if_hit(
                    inode_id,
                    chunk_idx,
                    cache_ver,
                    comp_sz,
                    in_chunk,
                    &mut dst[pos..pos + take],
                )
                .is_none()
            {
                misses.push((chunk_idx, pos, in_chunk, take, chunk_logical_len));
            }
            pos += take;
            cur_off += take as u64;
        }

        if misses.is_empty() {
            return Ok(total_len);
        }

        if misses.len() == 1 {
            let (chunk_idx, dst_pos, in_chunk, take, _) = misses[0];
            let chunk_plain =
                self.read_single_seekable_chunk_cached(inode_id, inode, ind_cache, chunk_idx)?;
            let copy_n = take.min(chunk_plain.len().saturating_sub(in_chunk));
            dst[dst_pos..dst_pos + copy_n]
                .copy_from_slice(&chunk_plain[in_chunk..in_chunk + copy_n]);
            self.chunk_read_cache.insert(
                inode_id,
                chunk_idx,
                cache_ver,
                comp_sz,
                Arc::new(chunk_plain),
            );
            return Ok(total_len);
        }

        // Parallel decode >= 2 missed chunks in bounded waves (<= 2 MiB scratch per wave).
        let file = self.coord.file_arc();
        let mut sb = self.superblock_copy();
        for wave in misses.chunks(MAX_PAR_DECODE_BATCH) {
            let mut resolved: Vec<(usize, usize, usize, usize, usize, u64)> =
                Vec::with_capacity(wave.len());
            for &(chunk_idx, dst_pos, in_chunk, take, chunk_logical_len) in wave {
                let entry_raw = match ind_cache {
                    Some(c) => self.resolve_block_cached(&file, &mut sb, inode, c, chunk_idx)?,
                    None => self.resolve_block_read(&file, &mut sb, inode, chunk_idx)?,
                }
                .unwrap_or(0);
                if entry_raw != 0 {
                    let entry = ChunkEntry(entry_raw);
                    let blk_cnt = entry.block_count() as usize;
                    if blk_cnt == 0 || blk_cnt > 17 {
                        return Err(DiskManagerError::CorruptedSuperblock(
                            "Seekable chunk block count out of bounds",
                        ));
                    }
                    let start_blk = entry.start_block() as u64;
                    if !self.ensure_data_block_range(&file, &mut sb, start_blk, blk_cnt as u64)? {
                        return Err(DiskManagerError::CorruptedSuperblock(
                            "Seekable chunk run out of bounds",
                        ));
                    }
                }
                resolved.push((chunk_idx, dst_pos, in_chunk, take, chunk_logical_len, entry_raw));
            }
            let enc_ver = sb.encryption_version;
            type DecodeSlot = Mutex<Option<Result<Vec<u8>, DiskManagerError>>>;
            let slots: Vec<DecodeSlot> =
                (0..resolved.len()).map(|_| Mutex::new(None)).collect();
            let resolved_ref = &resolved;
            let slots_ref = &slots;
            let file_ref = &file;
            par_for_index(resolved.len(), |i| {
                let (chunk_idx, _, _, _, chunk_logical_len, entry_raw) = resolved_ref[i];
                let res = self.decode_seekable_chunk_entry(
                    file_ref,
                    enc_ver,
                    inode_id,
                    inode,
                    chunk_idx,
                    chunk_logical_len,
                    entry_raw,
                );
                *crate::lock_unpoisoned(&slots_ref[i]) = Some(res);
            });
            for ((chunk_idx, dst_pos, in_chunk, take, _, _), slot) in
                resolved.into_iter().zip(slots)
            {
                let chunk_plain = crate::lock_unpoisoned(&slot).take().unwrap()?;
                let copy_n = take.min(chunk_plain.len().saturating_sub(in_chunk));
                dst[dst_pos..dst_pos + copy_n]
                    .copy_from_slice(&chunk_plain[in_chunk..in_chunk + copy_n]);
                self.chunk_read_cache.insert(
                    inode_id,
                    chunk_idx,
                    cache_ver,
                    comp_sz,
                    Arc::new(chunk_plain),
                );
            }
        }
        Ok(total_len)
    }

    // -------------------------------------------------------------------------
    // WAL v2 recovery, bitmap allocation, and in-place auto-grow
    // -------------------------------------------------------------------------

    fn recover_wal_and_refresh(&self, file: &File) -> Result<(), DiskManagerError> {
        let len = file.metadata()?.len();
        let sb_read: SuperBlock = {
            let mut b0 = [0u8; BLOCK_SIZE];
            file_read_exact_at(file, 0, &mut b0)?;
            bincode::deserialize(&b0)?
        };
        let len_usize = usize::try_from(len).map_err(|_| {
            DiskManagerError::CorruptedSuperblock("Image size exceeds platform address space")
        })?;
        sb_read
            .validate(len_usize)
            .map_err(DiskManagerError::CorruptedSuperblock)?;

        let mut backing = ImageBacking::open(file, crate::storage::StorageMode::FileIo)?;
        backing.configure_regions(&sb_read)?;
        DiskManager::recover_journal_on_backing(&mut backing, &sb_read, 0)?;
        if let Some(state) = read_journal_state(file, &sb_read)? {
            crate::lock_unpoisoned(&self.alloc_hints).last_tx_seq = state.tx_seq;
        }
        *crate::write_unpoisoned(&self.sb) = sb_read;
        self.file_len.store(len, Ordering::Release);
        self.dir_cache.clear();
        self.page_cache.clear();
        for shard in self.dir_gens.iter() {
            crate::write_unpoisoned(shard).clear();
        }
        Ok(())
    }

    fn sync_alloc_state_and_wal(
        &self,
        file: &File,
        hints: &mut AllocHints,
    ) -> Result<SuperBlock, DiskManagerError> {
        let mut sb = self.superblock_copy();

        let j_off = sb.journal_header_block() * BLOCK_SIZE as u64;
        let j_len = (JOURNAL_RESERVED_BLOCKS as usize) * BLOCK_SIZE;
        if hints.wal_scratch.len() != j_len {
            hints.wal_scratch = vec![0u8; j_len];
        }

        // Fast path: read only the 64-byte WAL header instead of the full 132 KiB ring.
        file_read_exact_at(file, j_off, &mut hints.wal_scratch[..JOURNAL_HEADER_LEN])?;
        if let Some(state) = JournalState::decode(&hints.wal_scratch[..JOURNAL_HEADER_LEN]) {
            if !state.cleanly_unmounted || state.head != state.tail {
                if let Some(refreshed) = self.refresh_superblock_if_grown(file)? {
                    sb = refreshed;
                }
                let mut backing =
                    ImageBacking::open(file, crate::storage::StorageMode::FileIo)?;
                backing.configure_regions(&sb)?;
                DiskManager::recover_journal_on_backing(&mut backing, &sb, 0)?;
                hints.wal_scratch.fill(0);
                file_read_exact_at(file, j_off, &mut hints.wal_scratch[..JOURNAL_HEADER_LEN])?;
                if let Some(clean_state) =
                    JournalState::decode(&hints.wal_scratch[..JOURNAL_HEADER_LEN])
                {
                    hints.last_tx_seq = clean_state.tx_seq;
                }
            } else if state.head != 0 {
                // Non-zero clean cursor from an external/legacy writer: load full ring once.
                file_read_exact_at(file, j_off, &mut hints.wal_scratch)?;
                hints.last_tx_seq = state.tx_seq;
            } else {
                hints.last_tx_seq = state.tx_seq;
            }
        } else {
            file_read_exact_at(file, j_off, &mut hints.wal_scratch)?;
        }
        Ok(sb)
    }

    fn try_grow_in_place(
        &self,
        file: &File,
        sb: &mut SuperBlock,
        needed_extra_blocks: u64,
    ) -> Result<bool, DiskManagerError> {
        let old_block_count = sb.block_count;
        let latest_cached = self.superblock_copy();
        if latest_cached.block_count > old_block_count {
            *sb = latest_cached;
            return Ok(true);
        }
        if let Some(refreshed) = self.refresh_superblock_if_grown(file)? {
            *sb = refreshed;
            if sb.block_count > old_block_count {
                return Ok(true);
            }
        }
        let cfg = &self.opts.auto_grow;
        if !cfg.enabled {
            return Ok(false);
        }
        let (_, max_in_place_blocks) = sb.in_place_block_count_range();
        let min_target = sb.block_count.saturating_add(needed_extra_blocks);
        if min_target > max_in_place_blocks {
            return Ok(false);
        }
        let grown = (sb.block_count as f64 * cfg.growth_factor.max(1.5)).ceil() as u64;
        let max_cfg_blocks = if cfg.max_size_bytes > 0 {
            cfg.max_size_bytes / BLOCK_SIZE as u64
        } else {
            max_in_place_blocks
        };
        let target_blocks = grown
            .max(min_target)
            .min(max_in_place_blocks)
            .min(max_cfg_blocks);
        if target_blocks < min_target {
            return Ok(false);
        }
        let new_len = target_blocks
            .checked_mul(BLOCK_SIZE as u64)
            .ok_or_else(|| io_invalid_input("Grow target overflows u64"))?;
        let mut b0 = [0u8; BLOCK_SIZE];
        file_read_exact_at(file, 0, &mut b0)?;
        let feat_opt = FeatureFlagsHeader::decode_from_block0(&b0, sb.encrypted)
            .map_err(DiskManagerError::CorruptedSuperblock)?;
        let fence_opt = crate::superblock::MasterFencingSlot::decode_from_block0(&b0, sb.encrypted)
            .map_err(DiskManagerError::CorruptedSuperblock)?;
        let keyslots_opt = crate::keyslot::KeyslotTable::decode_from_block0(&b0)
            .map_err(DiskManagerError::CorruptedSuperblock)?;

        file.set_len(new_len)?;
        sb.block_count = target_blocks;
        if let Some(ref key) = self.encryption_key {
            if sb.has_header_mac() {
                sb.header_mac = compute_superblock_mac(key, sb);
            }
            if let Some((feat, _)) = feat_opt {
                let encoded = feat.encode_into_slice(sb, Some(key));
                let start = crate::superblock::FEATURE_FLAGS_OFFSET;
                let end = start + crate::superblock::FEATURE_FLAGS_LEN;
                b0[start..end].copy_from_slice(&encoded);
            }
            if let Some((fence, _)) = fence_opt {
                let encoded = fence.encode_into_slice(sb, Some(key));
                let start = crate::superblock::MASTER_FENCING_OFFSET;
                let end = start + crate::superblock::MASTER_FENCING_LEN;
                b0[start..end].copy_from_slice(&encoded);
            }
            if let Some(mut table) = keyslots_opt {
                table.recompute_mac(key, sb);
                let region = table
                    .encode_into_region()
                    .map_err(DiskManagerError::Encryption)?;
                b0[crate::keyslot::KEYSLOT_BLOCK_OFFSET..BLOCK_SIZE].copy_from_slice(&region);
            }
        }
        let sb_bytes = bincode::serialize(sb)?;
        b0[..sb_bytes.len()].copy_from_slice(&sb_bytes);
        file_write_all_at(file, 0, &b0)?;
        if self.coherence == EffectiveCoherence::NetworkStrict
            || self.opts.durability == DurabilityMode::Strict
        {
            file.sync_data()?;
        }
        *crate::write_unpoisoned(&self.sb) = *sb;
        self.file_len.store(new_len, Ordering::Release);
        Ok(true)
    }

    fn flush_wal_and_checkpoint(
        &self,
        file: &File,
        sb: &SuperBlock,
        hints: &mut AllocHints,
        ops: &[MetadataOp],
        apply_post: impl FnOnce() -> Result<(), DiskManagerError>,
    ) -> Result<(), DiskManagerError> {
        let j_off = sb.journal_header_block() * BLOCK_SIZE as u64;
        let bs = sb.block_size as u64;
        let bs_usize = bs as usize;
        let need_sync = self.coherence == EffectiveCoherence::NetworkStrict
            || self.opts.durability == DurabilityMode::Strict;

        let (new_tx_seq, last_write, wrap_pad) = {
            let mut ring =
                JournalRing::open(&mut hints.wal_scratch, bs).map_err(DiskManagerError::Journal)?;
            let seq = ring.append(ops).map_err(DiskManagerError::Journal)?;
            (seq, ring.last_write(), ring.last_wrap_pad())
        };

        // Coalesced minimal WAL write: when starting at ring offset 0 with no wrap pad
        // (the common case because every commit checkpoints to head=0), write only
        // header + frame + zeroed stop tombstone instead of the full 132 KiB ring.
        if wrap_pad.is_none()
            && let Some((0, frame_len)) = last_write
        {
            let frame_end = bs_usize + frame_len as usize;
            let write_end = (frame_end + TX_HEADER_LEN).min(hints.wal_scratch.len());
            if frame_end < write_end {
                hints.wal_scratch[frame_end..write_end].fill(0);
            }
            file_write_all_at(file, j_off, &hints.wal_scratch[..write_end])?;
        } else {
            file_write_all_at(file, j_off, &hints.wal_scratch)?;
        }
        if need_sync {
            file.sync_data()?;
        }

        // Apply post-image ops in caller's crash-safe order.
        apply_post()?;
        if need_sync {
            file.sync_data()?;
        }

        // Immediately checkpoint WAL (`tail = head = 0`, `cleanly_unmounted = true`) in
        // a single contiguous `pwrite` covering header block + ring tombstone.
        {
            let mut ring =
                JournalRing::open(&mut hints.wal_scratch, bs).map_err(DiskManagerError::Journal)?;
            ring.mark_clean_shutdown();
        }
        let tomb_len = TX_HEADER_LEN.min(hints.wal_scratch.len().saturating_sub(bs_usize));
        file_write_all_at(file, j_off, &hints.wal_scratch[..bs_usize + tomb_len])?;
        if need_sync {
            file.sync_data()?;
        }
        hints.last_tx_seq = new_tx_seq;
        Ok(())
    }

    // -------------------------------------------------------------------------
    // File CoW commit
    // -------------------------------------------------------------------------

    fn commit_cow_file_write(
        &self,
        inode_id: u64,
        old_inode: &Inode,
        new_inode: Inode,
        disk_bytes: &[u8],
    ) -> Result<u64, DiskManagerError> {
        if disk_bytes.len() > TWO_PHASE_COW_THRESHOLD_BYTES {
            self.commit_cow_two_phase(inode_id, old_inode, new_inode, disk_bytes)
        } else {
            self.commit_cow_single_phase(inode_id, old_inode, new_inode, disk_bytes)
        }
    }

    fn write_data_blocks_coalesced(
        file: &File,
        data_phys: &[u64],
        disk_bytes: &[u8],
    ) -> Result<(), DiskManagerError> {
        let mut tail_buf = [0u8; BLOCK_SIZE];
        let mut contiguous_buf = Vec::new();
        try_for_each_phys_run(data_phys, |run| {
            let log_start_byte = run.logical_start * BLOCK_SIZE;
            let run_end_blk = run.logical_start + run.count;
            let is_final_partial = run_end_blk == data_phys.len()
                && !disk_bytes.len().is_multiple_of(BLOCK_SIZE);
            if !is_final_partial {
                let run_bytes = run.count * BLOCK_SIZE;
                file_write_all_at(
                    file,
                    run.start_phys * BLOCK_SIZE as u64,
                    &disk_bytes[log_start_byte..log_start_byte + run_bytes],
                )?;
            } else if run.count == 1 {
                let rem = disk_bytes.len() - log_start_byte;
                tail_buf.fill(0);
                tail_buf[..rem].copy_from_slice(&disk_bytes[log_start_byte..]);
                file_write_all_at(file, run.start_phys * BLOCK_SIZE as u64, &tail_buf)?;
            } else {
                let full_bytes = (run.count - 1) * BLOCK_SIZE;
                contiguous_buf.clear();
                contiguous_buf.reserve(run.count * BLOCK_SIZE);
                contiguous_buf
                    .extend_from_slice(&disk_bytes[log_start_byte..log_start_byte + full_bytes]);
                contiguous_buf
                    .extend_from_slice(&disk_bytes[log_start_byte + full_bytes..]);
                contiguous_buf.resize(run.count * BLOCK_SIZE, 0);
                file_write_all_at(file, run.start_phys * BLOCK_SIZE as u64, &contiguous_buf)?;
            }
            Ok(())
        })
    }

    /// 2-Phase CoW for payloads `> 64 KiB`:
    /// - Phase 1: briefly hold Level 2 to reserve data + indirect blocks in bitmap.
    /// - Phase 2: release Level 2 and stream contiguous data runs + sealed `OIND` blocks
    ///   without blocking any other writer or allocator (optimal for Lustre OST stripes).
    /// - Phase 3: re-acquire Level 2, reload fresh bitmap, atomically commit WAL v2 + inode.
    pub(crate) fn acquire_alloc_wal_timed(
        &self,
    ) -> Result<crate::shared_lock::AllocWalLease<'_>, DiskManagerError> {
        let sb_snap = self.superblock_copy();
        let wal_range = alloc_wal_lock_range(&sb_snap)
            .ok_or(DiskManagerError::CorruptedSuperblock("Invalid alloc/WAL range"))?;
        let t0 = std::time::Instant::now();
        let wal = self
            .coord
            .acquire_alloc_wal(wal_range, self.opts.lock_timeout)?;
        self.lock_wait
            .record(t0.elapsed().as_nanos().min(u64::MAX as u128) as u64);
        Ok(wal)
    }

    #[inline]
    pub(crate) fn invalidate_inode_payload_caches(&self, inode_id: u64) {
        self.chunk_read_cache.invalidate_inode_shared(inode_id);
        self.decoded_blob_cache.invalidate_inode_shared(inode_id);
        self.page_cache.invalidate_inode(inode_id);
    }

    #[inline]
    pub(crate) fn evict_inode_caches(&self, inode_id: u64) {
        self.inode_cache.remove(inode_id);
        self.dir_cache.remove(inode_id);
        self.invalidate_inode_payload_caches(inode_id);
    }

    fn commit_cow_two_phase(
        &self,
        inode_id: u64,
        old_inode: &Inode,
        mut new_inode: Inode,
        disk_bytes: &[u8],
    ) -> Result<u64, DiskManagerError> {
        let data_blocks_needed = disk_bytes.len().div_ceil(BLOCK_SIZE);
        let ppb = self.ptrs_per_block();
        let indirect_upper_bound = estimate_indirect_blocks_needed(data_blocks_needed, ppb)
            .ok_or_else(|| io_invalid_input("File exceeds maximum inode addressing capacity"))?;
        let total_needed = data_blocks_needed
            .checked_add(indirect_upper_bound)
            .ok_or_else(|| io_invalid_input("File exceeds maximum inode addressing capacity"))?;
        let need_sync = self.coherence == EffectiveCoherence::NetworkStrict
            || self.opts.durability == DurabilityMode::Strict;

        // --- Phase 1: brief Level 2 reservation ---
        let (file, allocated) = {
            let _wal = self.acquire_alloc_wal_timed()?;

            let file = self.coord.file_arc();
            let mut hints = crate::lock_unpoisoned(&self.alloc_hints);
            let mut sb = self.sync_alloc_state_and_wal(&file, &mut hints)?;
            let mut db_buf = std::mem::take(&mut hints.db_scratch);
            load_data_bitmap_into(&file, &sb, &mut db_buf)?;
            let mut allocated = allocate_data_blocks_from_buf(
                &mut db_buf,
                &sb,
                total_needed,
                &mut hints.free_block_hint,
            );
            for _ in 0..2 {
                if allocated.len() >= total_needed {
                    break;
                }
                let missing = (total_needed - allocated.len()) as u64;
                if !self.try_grow_in_place(&file, &mut sb, missing)? {
                    break;
                }
                load_data_bitmap_into(&file, &sb, &mut db_buf)?;
                for &b in &allocated {
                    set_bitmap_bit(&mut db_buf, (b - sb.data_block_start) as usize, true);
                }
                let extra = allocate_data_blocks_from_buf(
                    &mut db_buf,
                    &sb,
                    total_needed - allocated.len(),
                    &mut hints.free_block_hint,
                );
                allocated.extend(extra);
            }
            if allocated.len() < total_needed {
                hints.db_scratch = db_buf;
                return Err(DiskManagerError::Allocator(
                    crate::allocator::AllocatorError::NoSpace,
                ));
            }
            write_dirty_data_bitmap_pages(&file, &sb, &db_buf, allocated.iter().copied())?;
            hints.db_scratch = db_buf;
            if need_sync {
                file.sync_data()?;
            }
            (file, allocated)
        };

        // --- Phase 2: lock-free contiguous data & indirect streaming ---
        let mut guard = ReservedResourcesGuard::blocks(self, allocated.clone(), true);
        let data_phys = &allocated[..data_blocks_needed];
        let mut ind_pool = allocated[data_blocks_needed..].to_vec();
        Self::write_data_blocks_coalesced(&file, data_phys, disk_bytes)?;

        let mut used_indirect = Vec::new();
        wire_block_pointers(
            &file,
            &mut new_inode,
            data_phys,
            &mut ind_pool,
            &mut used_indirect,
            ppb,
            self.metadata_crc,
        )?;
        if need_sync {
            file.sync_data()?;
        }

        let actually_allocated: Vec<u64> = data_phys
            .iter()
            .copied()
            .chain(used_indirect)
            .collect();

        // --- Phase 3: brief Level 2 atomic WAL v2 commit ---
        {
            let _wal = self.acquire_alloc_wal_timed()?;

            guard.disarm();
            let mut hints = crate::lock_unpoisoned(&self.alloc_hints);
            let mut sb = self.sync_alloc_state_and_wal(&file, &mut hints)?;
            let old_blocks = self.collect_inode_all_blocks(&file, &mut sb, old_inode)?;
            let mut db_buf = std::mem::take(&mut hints.db_scratch);
            load_data_bitmap_into(&file, &sb, &mut db_buf)?;

            for &b in &actually_allocated {
                set_bitmap_bit(&mut db_buf, (b - sb.data_block_start) as usize, true);
            }
            for &unused in &ind_pool {
                set_bitmap_bit(&mut db_buf, (unused - sb.data_block_start) as usize, false);
            }
            for &b in &old_blocks {
                set_bitmap_bit(&mut db_buf, (b - sb.data_block_start) as usize, false);
            }

            let new_slot = Box::new(encode_v2(&new_inode));
            let mut ops =
                Vec::with_capacity(1 + actually_allocated.len() + ind_pool.len() + old_blocks.len());
            for &b in &actually_allocated {
                ops.push(MetadataOp::SetDataBitmap {
                    block_id: b,
                    allocated: true,
                });
            }
            ops.push(MetadataOp::WriteInode {
                inode_id,
                inode_bytes: new_slot,
            });
            for &unused in &ind_pool {
                ops.push(MetadataOp::SetDataBitmap {
                    block_id: unused,
                    allocated: false,
                });
            }
            for &b in &old_blocks {
                ops.push(MetadataOp::SetDataBitmap {
                    block_id: b,
                    allocated: false,
                });
            }

            self.flush_wal_and_checkpoint(
                &file,
                &sb,
                &mut hints,
                &ops,
                || {
                    self.write_inode_direct(&file, &sb, inode_id, &new_inode)?;
                    write_dirty_data_bitmap_pages(
                        &file,
                        &sb,
                        &db_buf,
                        actually_allocated
                            .iter()
                            .copied()
                            .chain(ind_pool.iter().copied())
                            .chain(old_blocks.iter().copied()),
                    )?;
                    Ok(())
                },
            )?;
            hints.db_scratch = db_buf;
        }

        self.inode_cache.insert(inode_id, new_inode);
        self.invalidate_inode_payload_caches(inode_id);
        self.two_phase_cow_commits.fetch_add(1, Ordering::Relaxed);
        Ok(new_inode.generation)
    }

    fn commit_cow_single_phase(
        &self,
        inode_id: u64,
        old_inode: &Inode,
        mut new_inode: Inode,
        disk_bytes: &[u8],
    ) -> Result<u64, DiskManagerError> {
        let _wal = self.acquire_alloc_wal_timed()?;
        let file = self.coord.file_arc();
        let mut hints = crate::lock_unpoisoned(&self.alloc_hints);
        let mut sb = self.sync_alloc_state_and_wal(&file, &mut hints)?;

        let old_blocks = self.collect_inode_all_blocks(&file, &mut sb, old_inode)?;
        let data_blocks_needed = disk_bytes.len().div_ceil(BLOCK_SIZE);
        let ppb = self.ptrs_per_block();
        let indirect_upper_bound = estimate_indirect_blocks_needed(data_blocks_needed, ppb)
            .ok_or_else(|| io_invalid_input("File exceeds maximum inode addressing capacity"))?;
        let total_needed = data_blocks_needed
            .checked_add(indirect_upper_bound)
            .ok_or_else(|| io_invalid_input("File exceeds maximum inode addressing capacity"))?;

        let mut db_buf = std::mem::take(&mut hints.db_scratch);
        load_data_bitmap_into(&file, &sb, &mut db_buf)?;
        let mut allocated = allocate_data_blocks_from_buf(
            &mut db_buf,
            &sb,
            total_needed,
            &mut hints.free_block_hint,
        );
        for _ in 0..2 {
            if allocated.len() >= total_needed {
                break;
            }
            let missing = (total_needed - allocated.len()) as u64;
            if !self.try_grow_in_place(&file, &mut sb, missing)? {
                break;
            }
            load_data_bitmap_into(&file, &sb, &mut db_buf)?;
            for &b in &allocated {
                set_bitmap_bit(&mut db_buf, (b - sb.data_block_start) as usize, true);
            }
            let extra = allocate_data_blocks_from_buf(
                &mut db_buf,
                &sb,
                total_needed - allocated.len(),
                &mut hints.free_block_hint,
            );
            allocated.extend(extra);
        }
        if allocated.len() < total_needed {
            hints.db_scratch = db_buf;
            return Err(DiskManagerError::Allocator(
                crate::allocator::AllocatorError::NoSpace,
            ));
        }

        // Write fresh CoW data blocks (coalesced, zero-padded tail) before touching WAL or inode.
        let data_phys = &allocated[..data_blocks_needed];
        let mut ind_pool = allocated[data_blocks_needed..].to_vec();
        Self::write_data_blocks_coalesced(&file, data_phys, disk_bytes)?;

        // Wire direct + indirect pointers, writing sealed OIND blocks.
        let mut used_indirect = Vec::new();
        wire_block_pointers(
            &file,
            &mut new_inode,
            data_phys,
            &mut ind_pool,
            &mut used_indirect,
            ppb,
            self.metadata_crc,
        )?;
        let actually_allocated: Vec<u64> = data_phys
            .iter()
            .copied()
            .chain(used_indirect)
            .collect();

        // Free any unused pre-reserved indirect slots from `ind_pool`.
        for &unused in &ind_pool {
            set_bitmap_bit(&mut db_buf, (unused - sb.data_block_start) as usize, false);
        }

        let new_slot = Box::new(encode_v2(&new_inode));
        let mut ops = Vec::with_capacity(1 + actually_allocated.len() + old_blocks.len());
        for &b in &actually_allocated {
            ops.push(MetadataOp::SetDataBitmap {
                block_id: b,
                allocated: true,
            });
        }
        ops.push(MetadataOp::WriteInode {
            inode_id,
            inode_bytes: new_slot,
        });
        for &b in &old_blocks {
            ops.push(MetadataOp::SetDataBitmap {
                block_id: b,
                allocated: false,
            });
        }

        for &b in &old_blocks {
            set_bitmap_bit(&mut db_buf, (b - sb.data_block_start) as usize, false);
        }

        self.flush_wal_and_checkpoint(
            &file,
            &sb,
            &mut hints,
            &ops,
            || {
                // Switch 256-byte inode slot FIRST (atomic replacement of pointers),
                // then persist updated data bitmap.
                self.write_inode_direct(&file, &sb, inode_id, &new_inode)?;
                write_dirty_data_bitmap_pages(
                    &file,
                    &sb,
                    &db_buf,
                    actually_allocated
                        .iter()
                        .copied()
                        .chain(old_blocks.iter().copied()),
                )?;
                Ok(())
            },
        )?;
        hints.db_scratch = db_buf;

        self.inode_cache.insert(inode_id, new_inode);
        self.invalidate_inode_payload_caches(inode_id);
        self.single_phase_cow_commits.fetch_add(1, Ordering::Relaxed);
        Ok(new_inode.generation)
    }

    // -------------------------------------------------------------------------
    // Namespace mutations (create / remove / rename)
    // -------------------------------------------------------------------------

    fn create_entry_under_parent(
        &self,
        parent_id: u64,
        plain_name: &str,
        file_type: FileType,
    ) -> Result<(u64, Inode, Option<InodeWriteLease>), DiskManagerError> {
        let _wal = self.acquire_alloc_wal_timed()?;
        let file = self.coord.file_arc();
        let mut hints = crate::lock_unpoisoned(&self.alloc_hints);
        let mut sb = self.sync_alloc_state_and_wal(&file, &mut hints)?;

        let mut parent_inode = self.read_inode_direct(parent_id)?;
        if parent_inode.mode != FileType::Directory {
            return Err(io_invalid_input("Parent is not a directory"));
        }
        let stored_name = self.encode_entry_name(parent_id, plain_name)?;
        let cached_exists = if parent_inode.generation > 0
            && self.dir_gen_get(parent_id) == Some(parent_inode.generation)
        {
            let shard = self.dir_cache.read_shard(parent_id);
            shard.get(&parent_id).and_then(|idx| {
                if idx.stored.contains_key(&stored_name) {
                    Some(true)
                } else if idx.complete {
                    Some(false)
                } else {
                    None
                }
            })
        } else {
            None
        };
        let exists = match cached_exists {
            Some(b) => b,
            None => self
                .find_stored_name_in_dir(&parent_inode, &stored_name)?
                .is_some(),
        };
        if exists {
            return Err(DiskManagerError::Io(io::Error::new(
                io::ErrorKind::AlreadyExists,
                "Entry already exists",
            )));
        }

        let mut ib_buf = std::mem::take(&mut hints.ib_scratch);
        load_inode_bitmap_into(&file, &sb, &mut ib_buf)?;
        let Some(child_id) = allocate_inode_from_buf(&mut ib_buf, &sb, &mut hints.free_inode_hint)
        else {
            hints.ib_scratch = ib_buf;
            return Err(DiskManagerError::Allocator(
                crate::allocator::AllocatorError::NoSpace,
            ));
        };

        let mut child_inode = Inode::new(file_type);
        child_inode.encrypted = self.encryption_key.is_some();
        child_inode.generation = 1;

        // Acquire child's exclusive Level 1 write lease non-blockingly so even if
        // `child_id < parent_id` there is zero lock-order cycle risk.
        let child_lease = if file_type == FileType::File {
            let child_range = inode_slot_lock_range(&sb, child_id)
                .ok_or_else(|| io_invalid_input("Allocated inode out of bounds"))?;
            Some(self.coord.acquire_inode_write(
                child_id,
                child_range,
                OpenWriteBehavior::FailFastBusy,
                self.opts.lock_timeout,
            )?)
        } else {
            None
        };

        let mut db_buf = std::mem::take(&mut hints.db_scratch);
        let mut db_loaded = false;
        let plan = self.prepare_dir_insert(
            &file,
            &mut sb,
            &mut db_buf,
            &mut db_loaded,
            &mut parent_inode,
            child_id,
            &stored_name,
            &mut hints.free_block_hint,
            &[],
        )?;
        parent_inode.modified_at = now_unix_secs();
        parent_inode.generation = parent_inode.generation.wrapping_add(1).max(1);

        let db_dirty = !plan.newly_allocated.is_empty();
        let mut ops =
            Vec::with_capacity(4 + plan.newly_allocated.len() + plan.indirect_writes.len());
        ops.push(MetadataOp::SetInodeBitmap {
            inode_id: child_id,
            allocated: true,
        });
        for &b in &plan.newly_allocated {
            ops.push(MetadataOp::SetDataBitmap {
                block_id: b,
                allocated: true,
            });
        }
        ops.push(MetadataOp::WriteInode {
            inode_id: child_id,
            inode_bytes: Box::new(encode_v2(&child_inode)),
        });
        for (ind_blk, ind_bytes) in &plan.indirect_writes {
            ops.push(MetadataOp::WriteBlockSlice {
                block_id: *ind_blk,
                offset: 0,
                data: ind_bytes.to_vec(),
            });
        }
        ops.push(MetadataOp::WriteBlockSlice {
            block_id: plan.dir_blk_phys,
            offset: 0,
            data: plan.dir_blk_bytes.to_vec(),
        });
        ops.push(MetadataOp::WriteInode {
            inode_id: parent_id,
            inode_bytes: Box::new(encode_v2(&parent_inode)),
        });

        self.flush_wal_and_checkpoint(
            &file,
            &sb,
            &mut hints,
            &ops,
            || {
                // Crash-safe order: child inode & bitmaps FIRST, indirect & dir blocks SECOND, parent LAST.
                write_dirty_inode_bitmap_pages(&file, &sb, &ib_buf, [child_id])?;
                if db_dirty {
                    write_dirty_data_bitmap_pages(
                        &file,
                        &sb,
                        &db_buf,
                        plan.newly_allocated.iter().copied(),
                    )?;
                }
                self.write_inode_direct(&file, &sb, child_id, &child_inode)?;
                for (ind_blk, ind_bytes) in &plan.indirect_writes {
                    file_write_all_at(&file, *ind_blk * BLOCK_SIZE as u64, ind_bytes)?;
                }
                file_write_all_at(
                    &file,
                    plan.dir_blk_phys * BLOCK_SIZE as u64,
                    &plan.dir_blk_bytes,
                )?;
                self.write_inode_direct(&file, &sb, parent_id, &parent_inode)?;
                Ok(())
            },
        )?;
        hints.ib_scratch = ib_buf;
        hints.db_scratch = db_buf;

        self.inode_cache.insert(child_id, child_inode);
        self.inode_cache.insert(parent_id, parent_inode);
        self.dir_cache.remove(parent_id);
        self.dir_gen_set(parent_id, parent_inode.generation);
        Ok((child_id, child_inode, child_lease))
    }

    fn remove_entry_committed(
        &self,
        parent_id: u64,
        mut parent_inode: Inode,
        stored_name: &str,
        target_id: u64,
        target_inode: &Inode,
    ) -> Result<(), DiskManagerError> {
        let _wal = self.acquire_alloc_wal_timed()?;
        let file = self.coord.file_arc();
        let mut hints = crate::lock_unpoisoned(&self.alloc_hints);
        let mut sb = self.sync_alloc_state_and_wal(&file, &mut hints)?;

        let (dir_blk_phys, dir_blk_bytes) =
            self.prepare_dir_remove(&file, &mut sb, &parent_inode, stored_name)?;
        parent_inode.modified_at = now_unix_secs();
        parent_inode.generation = parent_inode.generation.wrapping_add(1).max(1);

        let mut freed_blocks = self.collect_inode_all_blocks(&file, &mut sb, target_inode)?;
        if self.ensure_data_block(&file, &mut sb, target_inode.xattr_block)? {
            freed_blocks.push(target_inode.xattr_block);
        }
        let mut ib_buf = std::mem::take(&mut hints.ib_scratch);
        load_inode_bitmap_into(&file, &sb, &mut ib_buf)?;
        set_bitmap_bit(&mut ib_buf, target_id as usize, false);
        let mut db_buf = std::mem::take(&mut hints.db_scratch);
        if !freed_blocks.is_empty() {
            load_data_bitmap_into(&file, &sb, &mut db_buf)?;
            for &b in &freed_blocks {
                set_bitmap_bit(&mut db_buf, (b - sb.data_block_start) as usize, false);
            }
        }
        let zeroed_target = Inode::new(FileType::File);

        let mut ops = Vec::with_capacity(4 + freed_blocks.len());
        ops.push(MetadataOp::WriteBlockSlice {
            block_id: dir_blk_phys,
            offset: 0,
            data: dir_blk_bytes.to_vec(),
        });
        ops.push(MetadataOp::WriteInode {
            inode_id: parent_id,
            inode_bytes: Box::new(encode_v2(&parent_inode)),
        });
        ops.push(MetadataOp::SetInodeBitmap {
            inode_id: target_id,
            allocated: false,
        });
        ops.push(MetadataOp::WriteInode {
            inode_id: target_id,
            inode_bytes: Box::new(encode_v2(&zeroed_target)),
        });
        for &b in &freed_blocks {
            ops.push(MetadataOp::SetDataBitmap {
                block_id: b,
                allocated: false,
            });
        }

        self.flush_wal_and_checkpoint(
            &file,
            &sb,
            &mut hints,
            &ops,
            || {
                // Crash-safe order: remove dir entry FIRST, clear inode bitmap & data bitmap LAST.
                file_write_all_at(&file, dir_blk_phys * BLOCK_SIZE as u64, &dir_blk_bytes)?;
                self.write_inode_direct(&file, &sb, parent_id, &parent_inode)?;
                self.write_inode_direct(&file, &sb, target_id, &zeroed_target)?;
                write_dirty_inode_bitmap_pages(&file, &sb, &ib_buf, [target_id])?;
                if !freed_blocks.is_empty() {
                    write_dirty_data_bitmap_pages(
                        &file,
                        &sb,
                        &db_buf,
                        freed_blocks.iter().copied(),
                    )?;
                }
                Ok(())
            },
        )?;
        hints.ib_scratch = ib_buf;
        hints.db_scratch = db_buf;

        self.inode_cache.insert(parent_id, parent_inode);
        self.dir_cache.remove(parent_id);
        self.dir_gen_set(parent_id, parent_inode.generation);
        self.evict_inode_caches(target_id);
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn rename_committed(
        &self,
        src_parent: u64,
        mut sp_inode: Inode,
        stored_src: &str,
        dst_parent: u64,
        mut dp_inode: Inode,
        stored_dst: &str,
        target_id: u64,
        _target_inode: Inode,
        victim: Option<u64>,
    ) -> Result<(), DiskManagerError> {
        let _wal = self.acquire_alloc_wal_timed()?;
        let file = self.coord.file_arc();
        let mut hints = crate::lock_unpoisoned(&self.alloc_hints);
        let mut sb = self.sync_alloc_state_and_wal(&file, &mut hints)?;

        let mut ops = Vec::new();
        let mut block_writes: Vec<(u64, [u8; BLOCK_SIZE])> = Vec::new();

        // Remove source entry.
        let (src_blk, src_bytes) =
            self.prepare_dir_remove(&file, &mut sb, &sp_inode, stored_src)?;
        ops.push(MetadataOp::WriteBlockSlice {
            block_id: src_blk,
            offset: 0,
            data: src_bytes.to_vec(),
        });
        block_writes.push((src_blk, src_bytes));
        let same_parent = src_parent == dst_parent;
        if !same_parent {
            sp_inode.modified_at = now_unix_secs();
            sp_inode.generation = sp_inode.generation.wrapping_add(1).max(1);
            ops.push(MetadataOp::WriteInode {
                inode_id: src_parent,
                inode_bytes: Box::new(encode_v2(&sp_inode)),
            });
        }
        let mut dst_parent_ref = if same_parent { sp_inode } else { dp_inode };

        // Remove victim entry if overwriting.
        let mut ib_buf = std::mem::take(&mut hints.ib_scratch);
        let mut victim_ib_id: Option<u64> = None;
        let mut db_buf = std::mem::take(&mut hints.db_scratch);
        let mut db_loaded = false;
        let mut dirty_db_blocks: Vec<u64> = Vec::new();
        let mut db_dirty = false;
        if let Some(vid) = victim {
            let (vb, vbytes) = if same_parent && src_blk != 0 {
                let mut tmp = src_bytes;
                let h = hash_filename(stored_dst);
                let limit = if self.metadata_crc {
                    DIR_BLOCK_DATA_LIMIT_CRC
                } else {
                    BLOCK_SIZE
                };
                if remove_entry_in_block_bytes(&mut tmp[..limit], stored_dst, h).is_some() {
                    if self.metadata_crc {
                        seal_dir_block(&mut tmp);
                    }
                    (src_blk, tmp)
                } else {
                    self.prepare_dir_remove(&file, &mut sb, &dst_parent_ref, stored_dst)?
                }
            } else {
                self.prepare_dir_remove(&file, &mut sb, &dst_parent_ref, stored_dst)?
            };
            ops.push(MetadataOp::WriteBlockSlice {
                block_id: vb,
                offset: 0,
                data: vbytes.to_vec(),
            });
            if let Some(slot) = block_writes.iter_mut().find(|(b, _)| *b == vb) {
                slot.1 = vbytes;
            } else {
                block_writes.push((vb, vbytes));
            }
            let v_inode = self.read_inode_direct(vid)?;
            let mut freed = self.collect_inode_all_blocks(&file, &mut sb, &v_inode)?;
            if self.ensure_data_block(&file, &mut sb, v_inode.xattr_block)? {
                freed.push(v_inode.xattr_block);
            }
            load_inode_bitmap_into(&file, &sb, &mut ib_buf)?;
            set_bitmap_bit(&mut ib_buf, vid as usize, false);
            victim_ib_id = Some(vid);
            if !freed.is_empty() {
                load_data_bitmap_into(&file, &sb, &mut db_buf)?;
                db_loaded = true;
                for &b in &freed {
                    set_bitmap_bit(&mut db_buf, (b - sb.data_block_start) as usize, false);
                    dirty_db_blocks.push(b);
                    db_dirty = true;
                    ops.push(MetadataOp::SetDataBitmap {
                        block_id: b,
                        allocated: false,
                    });
                }
            }
            ops.push(MetadataOp::SetInodeBitmap {
                inode_id: vid,
                allocated: false,
            });
            ops.push(MetadataOp::WriteInode {
                inode_id: vid,
                inode_bytes: Box::new(encode_v2(&Inode::new(FileType::File))),
            });
        }

        // Insert destination entry (reuse the mutated buffer only when it belongs to `dst_parent`).
        let reuse_dst_blk = if same_parent || victim.is_some() {
            block_writes.last().copied()
        } else {
            None
        };
        let plan = if let Some((blk_id, existing_blk)) = reuse_dst_blk
            && let Some(updated) = {
                let mut tmp = existing_blk;
                self.try_insert_into_block(&mut tmp, target_id, stored_dst)
                    .map(|()| tmp)
            }
        {
            DirInsertPlan {
                dir_blk_phys: blk_id,
                dir_blk_bytes: updated,
                indirect_writes: Vec::new(),
                newly_allocated: Vec::new(),
            }
        } else {
            self.prepare_dir_insert(
                &file,
                &mut sb,
                &mut db_buf,
                &mut db_loaded,
                &mut dst_parent_ref,
                target_id,
                stored_dst,
                &mut hints.free_block_hint,
                &block_writes,
            )?
        };
        for &b in &plan.newly_allocated {
            dirty_db_blocks.push(b);
            db_dirty = true;
            ops.push(MetadataOp::SetDataBitmap {
                block_id: b,
                allocated: true,
            });
        }
        for (ind_blk, ind_bytes) in plan.indirect_writes {
            ops.push(MetadataOp::WriteBlockSlice {
                block_id: ind_blk,
                offset: 0,
                data: ind_bytes.to_vec(),
            });
            if let Some(slot) = block_writes.iter_mut().find(|(b, _)| *b == ind_blk) {
                slot.1 = ind_bytes;
            } else {
                block_writes.push((ind_blk, ind_bytes));
            }
        }
        ops.push(MetadataOp::WriteBlockSlice {
            block_id: plan.dir_blk_phys,
            offset: 0,
            data: plan.dir_blk_bytes.to_vec(),
        });
        if let Some(slot) = block_writes
            .iter_mut()
            .find(|(b, _)| *b == plan.dir_blk_phys)
        {
            slot.1 = plan.dir_blk_bytes;
        } else {
            block_writes.push((plan.dir_blk_phys, plan.dir_blk_bytes));
        }

        if same_parent {
            sp_inode = dst_parent_ref;
            sp_inode.modified_at = now_unix_secs();
            sp_inode.generation = sp_inode.generation.wrapping_add(1).max(1);
            ops.push(MetadataOp::WriteInode {
                inode_id: src_parent,
                inode_bytes: Box::new(encode_v2(&sp_inode)),
            });
        } else {
            dp_inode = dst_parent_ref;
            dp_inode.modified_at = now_unix_secs();
            dp_inode.generation = dp_inode.generation.wrapping_add(1).max(1);
            ops.push(MetadataOp::WriteInode {
                inode_id: dst_parent,
                inode_bytes: Box::new(encode_v2(&dp_inode)),
            });
        }

        self.flush_wal_and_checkpoint(
            &file,
            &sb,
            &mut hints,
            &ops,
            || {
                for (blk, bytes) in &block_writes {
                    file_write_all_at(&file, *blk * BLOCK_SIZE as u64, bytes)?;
                }
                self.write_inode_direct(&file, &sb, src_parent, &sp_inode)?;
                if !same_parent {
                    self.write_inode_direct(&file, &sb, dst_parent, &dp_inode)?;
                }
                if let Some(vid) = victim_ib_id {
                    write_dirty_inode_bitmap_pages(&file, &sb, &ib_buf, [vid])?;
                }
                if db_dirty {
                    write_dirty_data_bitmap_pages(
                        &file,
                        &sb,
                        &db_buf,
                        dirty_db_blocks.iter().copied(),
                    )?;
                }
                if let Some(vid) = victim {
                    self.write_inode_direct(&file, &sb, vid, &Inode::new(FileType::File))?;
                }
                Ok(())
            },
        )?;
        hints.ib_scratch = ib_buf;
        hints.db_scratch = db_buf;

        self.inode_cache.insert(src_parent, sp_inode);
        self.dir_cache.remove(src_parent);
        self.dir_gen_set(src_parent, sp_inode.generation);
        if !same_parent {
            self.inode_cache.insert(dst_parent, dp_inode);
            self.dir_cache.remove(dst_parent);
            self.dir_gen_set(dst_parent, dp_inode.generation);
        }
        if let Some(vid) = victim {
            self.evict_inode_caches(vid);
        }
        Ok(())
    }

    fn try_insert_into_block(
        &self,
        blk: &mut [u8; BLOCK_SIZE],
        inode_id: u64,
        stored_name: &str,
    ) -> Option<()> {
        let limit = if self.metadata_crc {
            DIR_BLOCK_DATA_LIMIT_CRC
        } else {
            BLOCK_SIZE
        };
        let ins_off = find_insert_offset_in_block(&blk[..limit]);
        plan_dir_entry_insert(ins_off, stored_name.len(), DirectoryEntry::MAX_FILENAME_LEN, limit)?;
        validate_filename(stored_name).ok()?;
        let hash = hash_filename(stored_name);
        encode_dir_entry_at(blk, ins_off, limit, inode_id, hash, stored_name.as_bytes())?;
        if self.metadata_crc {
            seal_dir_block(blk);
        }
        Some(())
    }

    #[allow(clippy::too_many_arguments)]
    fn prepare_dir_insert(
        &self,
        file: &File,
        sb: &mut SuperBlock,
        db_buf: &mut Vec<u8>,
        db_loaded: &mut bool,
        dir_inode: &mut Inode,
        child_id: u64,
        stored_name: &str,
        block_hint: &mut u64,
        overlay_blocks: &[(u64, [u8; BLOCK_SIZE])],
    ) -> Result<DirInsertPlan, DiskManagerError> {
        let n_blocks = dir_inode.size.div_ceil(BLOCK_SIZE as u64) as usize;
        let ind_cache = IndirectReadCache::default();
        let mut blk = [0u8; BLOCK_SIZE];
        let load_checked = |this: &Self,
                            sb: &mut SuperBlock,
                            phys: u64,
                            dst: &mut [u8; BLOCK_SIZE]|
         -> Result<(), DiskManagerError> {
            if let Some((_, staged)) = overlay_blocks.iter().find(|(b, _)| *b == phys) {
                *dst = *staged;
                return Ok(());
            }
            if !this.ensure_data_block(file, sb, phys)? {
                return Err(DiskManagerError::CorruptedSuperblock(
                    "Directory block pointer out of bounds",
                ));
            }
            file_read_exact_at(file, phys * BLOCK_SIZE as u64, dst)?;
            if dir_block_payload_slice_raw(dst, this.metadata_crc).is_none() {
                return Err(DiskManagerError::Io(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "Directory block CRC32C mismatch",
                )));
            }
            Ok(())
        };

        // Probe tail block first (O(1) append fast path), then older blocks to reclaim slack.
        if n_blocks > 0 {
            let tail_idx = n_blocks - 1;
            if let Some(phys) =
                self.resolve_block_cached(file, sb, dir_inode, &ind_cache, tail_idx)?
                && phys != 0
            {
                load_checked(self, sb, phys, &mut blk)?;
                if self
                    .try_insert_into_block(&mut blk, child_id, stored_name)
                    .is_some()
                {
                    return Ok(DirInsertPlan {
                        dir_blk_phys: phys,
                        dir_blk_bytes: blk,
                        indirect_writes: Vec::new(),
                        newly_allocated: Vec::new(),
                    });
                }
            }
            for i in 0..tail_idx {
                if let Some(phys) =
                    self.resolve_block_cached(file, sb, dir_inode, &ind_cache, i)?
                    && phys != 0
                {
                    load_checked(self, sb, phys, &mut blk)?;
                    if self
                        .try_insert_into_block(&mut blk, child_id, stored_name)
                        .is_some()
                    {
                        return Ok(DirInsertPlan {
                            dir_blk_phys: phys,
                            dir_blk_bytes: blk,
                            indirect_writes: Vec::new(),
                            newly_allocated: Vec::new(),
                        });
                    }
                }
            }
        }

        let ppb = self.ptrs_per_block();
        if BlockPath::from_logical_with_ptrs(n_blocks, ppb).is_none() {
            return Err(io_invalid_input(
                "Directory exceeds maximum inode addressing capacity",
            ));
        }

        if !*db_loaded {
            load_data_bitmap_into(file, sb, db_buf)?;
            *db_loaded = true;
        }
        let mut allocated = allocate_data_blocks_from_buf(db_buf, sb, 1, block_hint);
        for _ in 0..2 {
            if !allocated.is_empty() {
                break;
            }
            let old_len = db_buf.len();
            let old_buf = db_buf.clone();
            if !self.try_grow_in_place(file, sb, 1)? {
                break;
            }
            let mut fresh = load_data_bitmap(file, sb)?;
            let copy_len = old_len.min(fresh.len());
            fresh[..copy_len].copy_from_slice(&old_buf[..copy_len]);
            *db_buf = fresh;
            allocated = allocate_data_blocks_from_buf(db_buf, sb, 1, block_hint);
        }
        let phys = *allocated.first().ok_or(DiskManagerError::Allocator(
            crate::allocator::AllocatorError::NoSpace,
        ))?;
        blk.fill(0);
        self.try_insert_into_block(&mut blk, child_id, stored_name)
            .ok_or_else(|| io_invalid_input("Directory entry too large for block"))?;

        let mut ind_overlay = chunked::IndirectOverlay::new(self, file, self.metadata_crc, ppb);
        ind_overlay.set_slot(sb, db_buf, block_hint, dir_inode, n_blocks, phys)?;
        dir_inode.size = ((n_blocks + 1) * BLOCK_SIZE) as u64;
        if n_blocks + 1 > crate::inode::LARGE_DIR_BLOCK_THRESHOLD {
            dir_inode.flags |= INODE_FLAG_LARGE_DIR;
        }
        let (indirect_writes, ind_new) = ind_overlay.take_dirty_blocks();
        let mut newly_allocated = Vec::with_capacity(1 + ind_new.len());
        newly_allocated.push(phys);
        newly_allocated.extend(ind_new);
        Ok(DirInsertPlan {
            dir_blk_phys: phys,
            dir_blk_bytes: blk,
            indirect_writes,
            newly_allocated,
        })
    }

    fn prepare_dir_remove(
        &self,
        file: &File,
        sb: &mut SuperBlock,
        dir_inode: &Inode,
        stored_name: &str,
    ) -> Result<(u64, [u8; BLOCK_SIZE]), DiskManagerError> {
        let h = hash_filename(stored_name);
        let limit = if self.metadata_crc {
            DIR_BLOCK_DATA_LIMIT_CRC
        } else {
            BLOCK_SIZE
        };
        let n_blocks = dir_inode.size.div_ceil(BLOCK_SIZE as u64) as usize;
        let ind_cache = IndirectReadCache::default();
        let mut blk = [0u8; BLOCK_SIZE];
        for i in 0..n_blocks {
            if let Some(phys) =
                self.resolve_block_cached(file, sb, dir_inode, &ind_cache, i)?
                && phys != 0
            {
                if !self.ensure_data_block(file, sb, phys)? {
                    return Err(DiskManagerError::CorruptedSuperblock(
                        "Directory block pointer out of bounds",
                    ));
                }
                file_read_exact_at(file, phys * BLOCK_SIZE as u64, &mut blk)?;
                if dir_block_payload_slice_raw(&blk, self.metadata_crc).is_none() {
                    return Err(DiskManagerError::Io(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "Directory block CRC32C mismatch",
                    )));
                }
                if remove_entry_in_block_bytes(&mut blk[..limit], stored_name, h).is_some() {
                    if self.metadata_crc {
                        seal_dir_block(&mut blk);
                    }
                    return Ok((phys, blk));
                }
            }
        }
        Err(io_not_found("Directory entry not found"))
    }
}

// -----------------------------------------------------------------------------
// Free helpers
// -----------------------------------------------------------------------------

fn validate_shared_options(opts: &SharedDiskOptions) -> Result<(), DiskManagerError> {
    if opts.durability == DurabilityMode::RangeAsync {
        return Err(io_invalid_input(
            "DurabilityMode::RangeAsync is not supported in SharedVolume mode",
        ));
    }
    Ok(())
}

fn parse_path_components(path: &str) -> Result<Vec<&str>, DiskManagerError> {
    let trimmed = path.trim_matches('/');
    if trimmed.is_empty() {
        return Ok(Vec::new());
    }
    let mut comps = Vec::new();
    for part in trimmed.split('/') {
        if part.is_empty() || part == "." {
            continue;
        }
        if part == ".." {
            return Err(io_invalid_input("Parent traversal ('..') is not supported"));
        }
        validate_filename(part).map_err(|e| io_invalid_input(&e.to_string()))?;
        comps.push(part);
        if comps.len() > MAX_DIR_DEPTH {
            return Err(io_invalid_input("Path exceeds maximum directory depth"));
        }
    }
    Ok(comps)
}

fn read_journal_state(
    file: &File,
    sb: &SuperBlock,
) -> Result<Option<JournalState>, DiskManagerError> {
    if !sb.has_journal_layout() {
        return Ok(None);
    }
    let mut hdr = [0u8; JOURNAL_HEADER_LEN];
    file_read_exact_at(file, sb.journal_header_block() * BLOCK_SIZE as u64, &mut hdr)?;
    Ok(JournalState::decode(&hdr))
}

pub(super) const BITS_PER_BITMAP_BLOCK: usize = BLOCK_SIZE * 8;

pub(super) fn load_inode_bitmap_into(
    file: &File,
    sb: &SuperBlock,
    buf: &mut Vec<u8>,
) -> Result<(), DiskManagerError> {
    let off = sb.inode_bitmap_block * BLOCK_SIZE as u64;
    let len = (sb.inode_bitmap_blocks() as usize) * BLOCK_SIZE;
    buf.resize(len, 0);
    file_read_exact_at(file, off, buf)?;
    Ok(())
}

pub(super) fn load_data_bitmap_into(
    file: &File,
    sb: &SuperBlock,
    buf: &mut Vec<u8>,
) -> Result<(), DiskManagerError> {
    let off = sb.data_bitmap_block * BLOCK_SIZE as u64;
    let len = (sb.data_bitmap_blocks() as usize) * BLOCK_SIZE;
    buf.resize(len, 0);
    file_read_exact_at(file, off, buf)?;
    Ok(())
}

pub(super) fn load_data_bitmap(file: &File, sb: &SuperBlock) -> Result<Vec<u8>, DiskManagerError> {
    let mut buf = Vec::new();
    load_data_bitmap_into(file, sb, &mut buf)?;
    Ok(buf)
}

#[inline]
fn insertion_sort_pages(pages: &mut [usize]) {
    for i in 1..pages.len() {
        let key = pages[i];
        let mut j = i;
        while j > 0 && pages[j - 1] > key {
            pages[j] = pages[j - 1];
            j -= 1;
        }
        pages[j] = key;
    }
}

fn try_for_each_sorted_bitmap_page_run<E>(
    pages: &[usize],
    mut f: impl FnMut(usize, usize) -> Result<(), E>,
) -> Result<(), E> {
    if pages.is_empty() {
        return Ok(());
    }
    let mut start = pages[0];
    let mut count = 1usize;
    for &p in &pages[1..] {
        if p < start + count {
            continue;
        }
        if p == start + count {
            count += 1;
        } else {
            f(start, count)?;
            start = p;
            count = 1;
        }
    }
    f(start, count)
}

/// Sorts, deduplicates, and yields contiguous `(start_page, count)` runs via callback
/// using insertion sort (zero heap allocation; verified directly in Kani without pulling
/// `core::slice::sort` into CBMC).
pub(super) fn try_for_each_dirty_bitmap_run_small<E>(
    pages: &mut [usize],
    f: impl FnMut(usize, usize) -> Result<(), E>,
) -> Result<(), E> {
    if pages.is_empty() {
        return Ok(());
    }
    insertion_sort_pages(pages);
    try_for_each_sorted_bitmap_page_run(pages, f)
}

/// Sorts, deduplicates, and yields contiguous `(start_page, count)` runs via callback.
pub(super) fn try_for_each_dirty_bitmap_run<E>(
    pages: &mut [usize],
    f: impl FnMut(usize, usize) -> Result<(), E>,
) -> Result<(), E> {
    if pages.len() <= 16 {
        try_for_each_dirty_bitmap_run_small(pages, f)
    } else {
        pages.sort_unstable();
        try_for_each_sorted_bitmap_page_run(pages, f)
    }
}

/// Writes only the 4 KiB bitmap pages touched by `dirty_bits`, coalescing adjacent
/// dirty pages into contiguous `pwrite` calls. Returns the total number of 4 KiB pages written.
pub(super) fn write_dirty_bitmap_pages_for_bits(
    file: &File,
    bitmap_start_blk: u64,
    buf: &[u8],
    dirty_bits: impl IntoIterator<Item = usize>,
) -> Result<usize, DiskManagerError> {
    let num_bm_blocks = buf.len() / BLOCK_SIZE;
    if num_bm_blocks == 0 {
        return Ok(0);
    }
    let mut first: Option<usize> = None;
    let mut multi: Option<Vec<usize>> = None;
    for bit in dirty_bits {
        let p = bit / BITS_PER_BITMAP_BLOCK;
        if p >= num_bm_blocks {
            continue;
        }
        match (&mut multi, first) {
            (Some(v), _) => v.push(p),
            (None, None) => first = Some(p),
            (None, Some(f)) if p == f => {}
            (None, Some(f)) => {
                multi = Some(vec![f, p]);
            }
        }
    }
    let Some(first_page) = first else {
        return Ok(0);
    };
    if let Some(mut pages) = multi {
        let mut written = 0usize;
        try_for_each_dirty_bitmap_run(&mut pages, |start_page, count| {
            let off = (bitmap_start_blk + start_page as u64) * BLOCK_SIZE as u64;
            let byte_start = start_page * BLOCK_SIZE;
            let byte_end = (start_page + count) * BLOCK_SIZE;
            file_write_all_at(file, off, &buf[byte_start..byte_end])?;
            written += count;
            Ok::<(), DiskManagerError>(())
        })?;
        Ok(written)
    } else {
        let off = (bitmap_start_blk + first_page as u64) * BLOCK_SIZE as u64;
        let byte_start = first_page * BLOCK_SIZE;
        file_write_all_at(file, off, &buf[byte_start..byte_start + BLOCK_SIZE])?;
        Ok(1)
    }
}

#[inline]
pub(super) fn write_dirty_inode_bitmap_pages(
    file: &File,
    sb: &SuperBlock,
    ib_buf: &[u8],
    inode_ids: impl IntoIterator<Item = u64>,
) -> Result<usize, DiskManagerError> {
    write_dirty_bitmap_pages_for_bits(
        file,
        sb.inode_bitmap_block,
        ib_buf,
        inode_ids.into_iter().filter_map(|id| usize::try_from(id).ok()),
    )
}

#[inline]
pub(super) fn write_dirty_data_bitmap_pages(
    file: &File,
    sb: &SuperBlock,
    db_buf: &[u8],
    block_ids: impl IntoIterator<Item = u64>,
) -> Result<usize, DiskManagerError> {
    let start = sb.data_block_start;
    write_dirty_bitmap_pages_for_bits(
        file,
        sb.data_bitmap_block,
        db_buf,
        block_ids
            .into_iter()
            .filter_map(|b| b.checked_sub(start).and_then(|rel| usize::try_from(rel).ok())),
    )
}

#[inline]
fn set_bitmap_bit(buf: &mut [u8], bit_idx: usize, val: bool) {
    let byte = bit_idx / 8;
    if byte >= buf.len() {
        return;
    }
    let mask = 1u8 << (bit_idx % 8);
    if val {
        buf[byte] |= mask;
    } else {
        buf[byte] &= !mask;
    }
}

fn allocate_inode_from_buf(buf: &mut [u8], sb: &SuperBlock, hint: &mut u64) -> Option<u64> {
    let limit = sb.usable_inode_count() as usize;
    let start = (*hint as usize).min(limit);
    let bm = crate::bitmap::BitmapRef::new(buf);
    let idx = bm.find_next_free_bounded(start, limit)?;
    set_bitmap_bit(buf, idx, true);
    *hint = ((idx + 1) % limit.max(1)) as u64;
    Some(idx as u64)
}

fn allocate_data_blocks_from_buf(
    buf: &mut [u8],
    sb: &SuperBlock,
    count: usize,
    hint: &mut u64,
) -> Vec<u64> {
    let mut out = Vec::with_capacity(count);
    let data_cap = sb.block_count.saturating_sub(sb.data_block_start) as usize;
    let mut start = (*hint as usize).min(data_cap);
    for _ in 0..count {
        let bm = crate::bitmap::BitmapRef::new(buf);
        let Some(rel) = bm.find_next_free_bounded(start, data_cap) else {
            break;
        };
        set_bitmap_bit(buf, rel, true);
        out.push(sb.data_block_start + rel as u64);
        start = (rel + 1) % data_cap.max(1);
    }
    *hint = start as u64;
    out
}

fn write_indirect_buf(
    file: &File,
    phys: u64,
    buf: &mut [u8; BLOCK_SIZE],
    metadata_crc: bool,
) -> Result<(), DiskManagerError> {
    if metadata_crc {
        seal_indirect_block(buf);
    }
    file_write_all_at(file, phys * BLOCK_SIZE as u64, buf)?;
    Ok(())
}

fn wire_block_pointers(
    file: &File,
    inode: &mut Inode,
    data_phys: &[u64],
    ind_pool: &mut Vec<u64>,
    used_indirect: &mut Vec<u64>,
    ppb: usize,
    metadata_crc: bool,
) -> Result<(), DiskManagerError> {
    let take_ind = |pool: &mut Vec<u64>, used: &mut Vec<u64>| -> Result<u64, DiskManagerError> {
        let b = pool.pop().ok_or(DiskManagerError::Allocator(
            crate::allocator::AllocatorError::NoSpace,
        ))?;
        used.push(b);
        Ok(b)
    };

    let n = data_phys.len();
    for (i, &p) in data_phys.iter().take(DIRECT_BLOCKS).enumerate() {
        inode.blocks[i] = p;
    }
    if n <= DIRECT_BLOCKS {
        return Ok(());
    }

    let mut rem = &data_phys[DIRECT_BLOCKS..];
    let sib = take_ind(ind_pool, used_indirect)?;
    let mut sib_buf = [0u8; BLOCK_SIZE];
    let s_take = rem.len().min(ppb);
    for (i, &p) in rem[..s_take].iter().enumerate() {
        sib_buf[i * 8..i * 8 + 8].copy_from_slice(&p.to_le_bytes());
    }
    write_indirect_buf(file, sib, &mut sib_buf, metadata_crc)?;
    inode.blocks[10] = sib;
    rem = &rem[s_take..];
    if rem.is_empty() {
        return Ok(());
    }

    let dib = take_ind(ind_pool, used_indirect)?;
    let mut dib_buf = [0u8; BLOCK_SIZE];
    let mut d_slot = 0usize;
    while !rem.is_empty() && d_slot < ppb {
        let l2 = take_ind(ind_pool, used_indirect)?;
        let mut l2_buf = [0u8; BLOCK_SIZE];
        let take = rem.len().min(ppb);
        for (i, &p) in rem[..take].iter().enumerate() {
            l2_buf[i * 8..i * 8 + 8].copy_from_slice(&p.to_le_bytes());
        }
        write_indirect_buf(file, l2, &mut l2_buf, metadata_crc)?;
        dib_buf[d_slot * 8..d_slot * 8 + 8].copy_from_slice(&l2.to_le_bytes());
        d_slot += 1;
        rem = &rem[take..];
    }
    write_indirect_buf(file, dib, &mut dib_buf, metadata_crc)?;
    inode.blocks[11] = dib;
    if rem.is_empty() {
        return Ok(());
    }

    let tib = take_ind(ind_pool, used_indirect)?;
    let mut tib_buf = [0u8; BLOCK_SIZE];
    let mut t_slot = 0usize;
    while !rem.is_empty() && t_slot < ppb {
        let l1 = take_ind(ind_pool, used_indirect)?;
        let mut l1_buf = [0u8; BLOCK_SIZE];
        let mut l1_slot = 0usize;
        while !rem.is_empty() && l1_slot < ppb {
            let l2 = take_ind(ind_pool, used_indirect)?;
            let mut l2_buf = [0u8; BLOCK_SIZE];
            let take = rem.len().min(ppb);
            for (i, &p) in rem[..take].iter().enumerate() {
                l2_buf[i * 8..i * 8 + 8].copy_from_slice(&p.to_le_bytes());
            }
            write_indirect_buf(file, l2, &mut l2_buf, metadata_crc)?;
            l1_buf[l1_slot * 8..l1_slot * 8 + 8].copy_from_slice(&l2.to_le_bytes());
            l1_slot += 1;
            rem = &rem[take..];
        }
        write_indirect_buf(file, l1, &mut l1_buf, metadata_crc)?;
        tib_buf[t_slot * 8..t_slot * 8 + 8].copy_from_slice(&l1.to_le_bytes());
        t_slot += 1;
    }
    write_indirect_buf(file, tib, &mut tib_buf, metadata_crc)?;
    inode.triple_indirect = tib;
    if !rem.is_empty() {
        return Err(io_invalid_input(
            "File exceeds maximum inode addressing capacity",
        ));
    }
    Ok(())
}

#[inline]
fn now_unix_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

#[inline]
fn io_invalid_input(msg: &str) -> DiskManagerError {
    DiskManagerError::Io(io::Error::new(io::ErrorKind::InvalidInput, msg))
}

#[inline]
fn io_not_found(msg: &str) -> DiskManagerError {
    DiskManagerError::Io(io::Error::new(io::ErrorKind::NotFound, msg))
}

#[cfg(test)]
mod pure_tests {
    use super::*;

    #[test]
    fn test_encode_dir_entry_at_odir_trailer_and_bounds() {
        // Plain 4096-byte block and ODIR CRC 4088-byte payload limit.
        let mut blk = [0u8; BLOCK_SIZE];
        let trailer_sentinel = *b"ODIR1234";
        blk[DIR_BLOCK_DATA_LIMIT_CRC..].copy_from_slice(&trailer_sentinel);

        // Empty and oversized names rejected.
        assert_eq!(encode_dir_entry_at(&mut blk, 0, DIR_BLOCK_DATA_LIMIT_CRC, 1, 2, b""), None);
        let too_long = vec![b'x'; DirectoryEntry::MAX_FILENAME_LEN + 1];
        assert_eq!(
            encode_dir_entry_at(&mut blk, 0, DIR_BLOCK_DATA_LIMIT_CRC, 1, 2, &too_long),
            None
        );

        // 1-byte overflow against ODIR trailer rejected and trailer untouched.
        assert_eq!(
            encode_dir_entry_at(&mut blk, DIR_BLOCK_DATA_LIMIT_CRC - 18, DIR_BLOCK_DATA_LIMIT_CRC, 9, 10, b"a"),
            None
        );
        assert_eq!(&blk[DIR_BLOCK_DATA_LIMIT_CRC..], &trailer_sentinel);

        // Exact fit against ODIR limit preserves trailer.
        let end = encode_dir_entry_at(
            &mut blk,
            DIR_BLOCK_DATA_LIMIT_CRC - 19,
            DIR_BLOCK_DATA_LIMIT_CRC,
            77,
            hash_filename("z"),
            b"z",
        )
        .unwrap();
        assert_eq!(end, DIR_BLOCK_DATA_LIMIT_CRC);
        assert_eq!(&blk[DIR_BLOCK_DATA_LIMIT_CRC..], &trailer_sentinel);

        // Round-trip decoding via DirectoryIterator on offset 0.
        let mut blk2 = [0u8; BLOCK_SIZE];
        blk2[DIR_BLOCK_DATA_LIMIT_CRC..].copy_from_slice(&trailer_sentinel);
        let end2 = encode_dir_entry_at(
            &mut blk2,
            0,
            DIR_BLOCK_DATA_LIMIT_CRC,
            42,
            hash_filename("alpha.txt"),
            b"alpha.txt",
        )
        .unwrap();
        assert_eq!(end2, 18 + 9);
        assert_eq!(&blk2[DIR_BLOCK_DATA_LIMIT_CRC..], &trailer_sentinel);
        let entries: Vec<_> = DirectoryIterator::new(&blk2[..DIR_BLOCK_DATA_LIMIT_CRC])
            .collect::<Result<_, _>>()
            .unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].inode, 42);
        assert_eq!(entries[0].name, "alpha.txt");

        // Plain 4096-byte limit accepts exact fit to end of block.
        let mut plain = [0u8; BLOCK_SIZE];
        assert_eq!(
            encode_dir_entry_at(&mut plain, BLOCK_SIZE - 20, BLOCK_SIZE, 5, 6, b"ab"),
            Some(BLOCK_SIZE)
        );
        assert_eq!(encode_dir_entry_at(&mut plain, 0, BLOCK_SIZE + 1, 5, 6, b"ab"), None);
    }

    #[test]
    fn test_orphan_inode_selection_and_wal_chunking() {
        assert!(!is_orphan_inode(true, false, 0, 0), "root_inode is never orphan");
        assert!(!is_orphan_inode(true, true, 5, 0));
        assert!(!is_orphan_inode(false, false, 5, 0));
        assert!(is_orphan_inode(true, false, 5, 0));

        for (total, expected_chunks) in [
            (0usize, 0usize),
            (1, 1),
            (2048, 1),
            (2049, 2),
            (5000, 3),
        ] {
            let mut covered = 0usize;
            let mut chunks = 0usize;
            try_for_each_chunk_range::<()>(total, 2048, |r| {
                assert_eq!(r.start, covered);
                let len = r.end - r.start;
                assert!((1..=2048).contains(&len));
                covered = r.end;
                chunks += 1;
                Ok(())
            })
            .unwrap();
            assert_eq!(covered, total);
            assert_eq!(chunks, expected_chunks);
        }
    }

    #[test]
    fn test_write_dirty_bitmap_pages_writes_only_touched_pages_and_coalesces() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("dirty_bm.bin");
        let num_blocks = 8usize;
        let sentinel = vec![0xAAu8; num_blocks * BLOCK_SIZE];
        std::fs::write(&path, &sentinel).unwrap();

        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&path)
            .unwrap();

        let mut buf = vec![0x55u8; num_blocks * BLOCK_SIZE];
        for blk in [1usize, 2, 6] {
            buf[blk * BLOCK_SIZE..(blk + 1) * BLOCK_SIZE].fill(0x11 * blk as u8);
        }
        // Flip bits in pages 1, 2 (contiguous), and 6 (disjoint), plus an out-of-bounds bit.
        let dirty_bits = [
            6 * BITS_PER_BITMAP_BLOCK + 9,
            BITS_PER_BITMAP_BLOCK + 3,
            2 * BITS_PER_BITMAP_BLOCK + 17,
            BITS_PER_BITMAP_BLOCK + 100,
            99 * BITS_PER_BITMAP_BLOCK,
        ];
        let written = write_dirty_bitmap_pages_for_bits(&file, 0, &buf, dirty_bits).unwrap();
        assert_eq!(written, 3);

        let disk = std::fs::read(&path).unwrap();
        for blk in 0..num_blocks {
            let slice = &disk[blk * BLOCK_SIZE..(blk + 1) * BLOCK_SIZE];
            if matches!(blk, 1 | 2 | 6) {
                assert!(
                    slice.iter().all(|&b| b == 0x11 * blk as u8),
                    "dirty bitmap page {blk} was not written"
                );
            } else {
                assert!(
                    slice.iter().all(|&b| b == 0xAA),
                    "untouched bitmap page {blk} was unexpectedly overwritten"
                );
            }
        }

        // Empty dirty set writes zero pages.
        assert_eq!(
            write_dirty_bitmap_pages_for_bits(&file, 0, &buf, std::iter::empty()).unwrap(),
            0
        );

        // Single dirty page fast path writes only page 4.
        buf[4 * BLOCK_SIZE..5 * BLOCK_SIZE].fill(0xCC);
        assert_eq!(
            write_dirty_bitmap_pages_for_bits(
                &file,
                0,
                &buf,
                [4 * BITS_PER_BITMAP_BLOCK, 4 * BITS_PER_BITMAP_BLOCK + 7]
            )
            .unwrap(),
            1
        );
        let disk_after = std::fs::read(&path).unwrap();
        assert!(disk_after[4 * BLOCK_SIZE..5 * BLOCK_SIZE].iter().all(|&b| b == 0xCC));
        assert!(disk_after[3 * BLOCK_SIZE..4 * BLOCK_SIZE].iter().all(|&b| b == 0xAA));
    }
}

#[cfg(kani)]
mod kani_proofs {
    use super::*;

    #[kani::proof]
    #[kani::unwind(6)]
    fn proof_coalesce_phys_runs_conservation_and_contiguity() {
        let len: usize = kani::any();
        kani::assume(len <= 4);
        let arr: [u64; 4] = [kani::any(), kani::any(), kani::any(), kani::any()];
        let slice = &arr[..len];

        let mut covered = 0usize;
        let mut run_count = 0usize;
        let res = try_for_each_phys_run::<()>(slice, |run| {
            assert!(run.count >= 1);
            assert_eq!(run.logical_start, covered);
            assert!(run.start_phys.checked_add((run.count - 1) as u64).is_some());
            for k in 0..run.count {
                assert_eq!(slice[run.logical_start + k], run.start_phys + (k as u64));
            }
            covered += run.count;
            run_count += 1;
            Ok(())
        });
        assert!(res.is_ok());
        assert_eq!(covered, len);
        kani::cover!(len > 1 && run_count < len, "adjacent blocks merged into run");
        kani::cover!(len > 1 && run_count == len, "disjoint blocks kept separate");
    }

    #[kani::proof]
    #[kani::unwind(38)]
    fn proof_encode_dir_entry_at_bounds_and_trailer_preserved() {
        let mut buf: [u8; 36] = kani::any();
        let len: usize = kani::any();
        kani::assume(len <= 36);
        let payload_limit: usize = kani::any();
        kani::assume(payload_limit <= len);
        let ins_off: usize = kani::any();
        kani::assume(ins_off <= payload_limit);
        let name_buf: [u8; 12] = kani::any();
        let name_len: usize = kani::any();
        kani::assume(name_len <= 12);
        let inode_id: u64 = kani::any();
        let hash: u64 = kani::any();

        let orig_trailer = buf;
        let res = encode_dir_entry_at(
            &mut buf[..len],
            ins_off,
            payload_limit,
            inode_id,
            hash,
            &name_buf[..name_len],
        );

        // ODIR trailer bytes `[payload_limit..len]` must NEVER be mutated.
        for i in payload_limit..len {
            assert_eq!(buf[i], orig_trailer[i]);
        }

        let expected_ok = name_len >= 1 && ins_off + 18 + name_len <= payload_limit;
        assert_eq!(res.is_some(), expected_ok);
        if let Some(end) = res {
            assert_eq!(end, ins_off + 18 + name_len);
            let got_ino = u64::from_le_bytes(buf[ins_off..ins_off + 8].try_into().unwrap());
            let got_hash = u64::from_le_bytes(buf[ins_off + 8..ins_off + 16].try_into().unwrap());
            let got_len = u16::from_le_bytes(buf[ins_off + 16..ins_off + 18].try_into().unwrap());
            assert_eq!(got_ino, inode_id);
            assert_eq!(got_hash, hash);
            assert_eq!(got_len as usize, name_len);
            for k in 0..name_len {
                assert_eq!(buf[ins_off + 18 + k], name_buf[k]);
            }
        }
    }

    #[kani::proof]
    #[kani::unwind(10)]
    fn proof_reclaim_orphan_selection_and_chunking() {
        let ib_byte: u8 = kani::any();
        let reachable: [bool; 8] = kani::any();
        let root_inode: u64 = kani::any();
        kani::assume(root_inode < 8);
        let max_ops: usize = kani::any();
        kani::assume((1..=4).contains(&max_ops));

        let mut orphans = [0u64; 8];
        let mut count = 0usize;
        for i in 0..8usize {
            let allocated = (ib_byte >> i) & 1 != 0;
            let is_orphan = is_orphan_inode(allocated, reachable[i], i as u64, root_inode);
            assert!(!(is_orphan && i as u64 == root_inode));
            if is_orphan {
                orphans[count] = i as u64;
                count += 1;
            }
        }

        for i in 0..8usize {
            let allocated = (ib_byte >> i) & 1 != 0;
            if allocated && !reachable[i] && i as u64 != root_inode {
                let mut found = 0usize;
                for j in 0..count {
                    if orphans[j] == i as u64 {
                        found += 1;
                    }
                }
                assert_eq!(found, 1);
            }
        }

        let mut covered = 0usize;
        let res = try_for_each_chunk_range::<()>(count, max_ops, |r| {
            assert_eq!(r.start, covered);
            assert!(r.end > r.start);
            assert!(r.end - r.start <= max_ops);
            covered = r.end;
            Ok(())
        });
        assert!(res.is_ok());
        assert_eq!(covered, count);
    }

    #[kani::proof]
    #[kani::unwind(6)]
    fn proof_coalesce_dirty_bitmap_page_list_soundness_and_bounds() {
        let num_bm_blocks: usize = kani::any();
        kani::assume((1..=5).contains(&num_bm_blocks));
        let len: usize = kani::any();
        kani::assume(len <= 4);

        let raw_bits: [usize; 4] = [kani::any(), kani::any(), kani::any(), kani::any()];
        let mut expected = [false; 5];
        let mut pages_buf = [0usize; 4];
        let mut n = 0usize;
        for &bit in &raw_bits[..len] {
            let p = bit / BITS_PER_BITMAP_BLOCK;
            if p < num_bm_blocks {
                expected[p] = true;
                pages_buf[n] = p;
                n += 1;
            }
        }

        let mut covered = [false; 5];
        let mut prev_end: Option<usize> = None;
        let mut run_count = 0usize;
        let mut has_merged = false;
        let res = try_for_each_dirty_bitmap_run_small::<()>(&mut pages_buf[..n], |start, count| {
            assert!(count >= 1);
            assert!(start + count <= num_bm_blocks);
            if let Some(pe) = prev_end {
                // Strictly sorted and non-adjacent (contiguous pages merged).
                assert!(pe < start);
            }
            for p in start..start + count {
                assert!(!covered[p]);
                covered[p] = true;
            }
            prev_end = Some(start + count);
            run_count += 1;
            if count >= 2 {
                has_merged = true;
            }
            Ok(())
        });
        assert!(res.is_ok());
        for p in 0..5 {
            assert_eq!(covered[p], expected[p]);
        }
        kani::cover!(run_count >= 2, "disjoint dirty bitmap pages stay split");
        kani::cover!(has_merged, "adjacent dirty bitmap pages coalesced");
    }
}
