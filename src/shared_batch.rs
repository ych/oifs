//! Explicit multi-operation write batch ([`SharedWriteBatch`]) for [`SharedVolume`].
//!
//! Coalesces multiple `CreateFileWithData`, `Mkdir`, `Delete`, and `Rename` operations into:
//! - Out-of-lock CPU filtering and Zstd compression (no shared lock held);
//! - Deterministic ascending Level 1 `fcntl` byte-range locking (zero deadlocks);
//! - Full upfront in-memory overlay validation (zero partial commits on logical errors);
//! - Ordered-mode payload & sealed `OIND` writes before any metadata WAL commits;
//! - Coalesced, chunked WAL v2 commits capped at [`BATCH_WAL_BUDGET`] per transaction.

use std::collections::BTreeMap;
use std::fs::File;
use std::io;
use std::sync::atomic::Ordering;

use crate::allocator::AllocatorError;
use crate::directory::{
    DIR_BLOCK_DATA_LIMIT_CRC, DirectoryIterator, dir_block_payload_slice_raw,
    find_insert_offset_in_block, hash_filename, remove_entry_in_block_bytes, seal_dir_block,
    validate_filename,
};
use crate::disk::{BatchCommitResult, BatchOp, CompressionMode, DiskManagerError, DurabilityMode};
use crate::encryption::{encrypt_data_for_scheme, file_aad_for_scheme_stack, generate_nonce};
use crate::filters::{FilterConfig, apply_filters_cow};
use crate::inode::{
    BlockPath, DIRECT_BLOCKS, FileType, INODE_FLAG_LARGE_DIR, Inode, seal_indirect_block,
};
use crate::inode_format::{INODE_SLOT_SIZE, encode_v2};
use crate::journal::MetadataOp;
use crate::shared_lock::{
    EffectiveCoherence, OpenWriteBehavior, alloc_wal_lock_range, inode_slot_lock_range,
};
use crate::shared_volume::{
    MAX_DIR_DEPTH, SharedVolume, SharedVolumeInner, allocate_data_blocks_from_buf,
    allocate_inode_from_buf, estimate_indirect_blocks_needed, io_invalid_input, io_not_found,
    load_data_bitmap, load_inode_bitmap, now_unix_secs, set_bitmap_bit,
};
use crate::storage::{file_read_exact_at, file_write_all_at};
use crate::superblock::SuperBlock;
use crate::zstd_pool::compress_frame;
use crate::{BLOCK_SIZE, FxHashMap, FxHashSet};

/// Target worst-case metadata byte budget per WAL v2 transaction chunk (leaves generous
/// headroom below the 128 KiB circular WAL ring capacity).
const BATCH_WAL_BUDGET: usize = 96 * 1024;
/// Maximum optimistic pre-scan retries when a concurrent writer swaps a directory entry.
const MAX_LOCK_RETRIES: usize = 3;

/// Builder for batching multiple namespace and file-creation mutations on a [`SharedVolume`].
pub struct SharedWriteBatch<'a> {
    vol: &'a SharedVolume,
    ops: Vec<BatchOp>,
}

impl<'a> SharedWriteBatch<'a> {
    pub(super) fn new(vol: &'a SharedVolume) -> Self {
        Self {
            vol,
            ops: Vec::new(),
        }
    }

    /// Queues a `CreateFileWithData` operation with default (`FilterConfig::none()`) filters.
    pub fn create_file_with_data(
        &mut self,
        parent_inode_id: u64,
        name: impl Into<String>,
        data: impl Into<Vec<u8>>,
        compression_mode: CompressionMode,
    ) -> &mut Self {
        self.create_file_with_data_with_filters(
            parent_inode_id,
            name,
            data,
            compression_mode,
            FilterConfig::none(),
        )
    }

    /// Queues a `CreateFileWithData` operation with explicit pre-compression filters.
    pub fn create_file_with_data_with_filters(
        &mut self,
        parent_inode_id: u64,
        name: impl Into<String>,
        data: impl Into<Vec<u8>>,
        compression_mode: CompressionMode,
        filter_config: FilterConfig,
    ) -> &mut Self {
        self.ops.push(BatchOp::CreateFileWithData {
            parent_inode_id,
            name: name.into(),
            data: data.into(),
            compression_mode,
            filter_config,
        });
        self
    }

    /// Queues a `Mkdir` operation.
    pub fn mkdir(&mut self, parent_inode_id: u64, name: impl Into<String>) -> &mut Self {
        self.ops.push(BatchOp::Mkdir {
            parent_inode_id,
            name: name.into(),
        });
        self
    }

    /// Queues a `Delete` operation for a file or empty directory.
    pub fn delete(&mut self, parent_inode_id: u64, name: impl Into<String>) -> &mut Self {
        self.ops.push(BatchOp::Delete {
            parent_inode_id,
            name: name.into(),
        });
        self
    }

    /// Queues a POSIX `Rename` operation (supporting overwrite of matching file/empty dir).
    pub fn rename(
        &mut self,
        old_parent_inode_id: u64,
        old_name: impl Into<String>,
        new_parent_inode_id: u64,
        new_name: impl Into<String>,
    ) -> &mut Self {
        self.ops.push(BatchOp::Rename {
            old_parent_inode_id,
            old_name: old_name.into(),
            new_parent_inode_id,
            new_name: new_name.into(),
        });
        self
    }

    /// Appends a raw [`BatchOp`] to this batch.
    pub fn push(&mut self, op: BatchOp) -> &mut Self {
        self.ops.push(op);
        self
    }

    /// Returns the number of queued operations in this batch.
    #[inline]
    pub fn len(&self) -> usize {
        self.ops.len()
    }

    /// Returns `true` if no operations are currently queued.
    #[inline]
    pub fn is_empty(&self) -> bool {
        self.ops.is_empty()
    }

    /// Validates, stages, and commits all queued operations.
    ///
    /// - Rejects read-only mounts with [`DiskManagerError::ReadOnly`].
    /// - Performs CPU-bound filtering and Zstd compression completely outside all locks.
    /// - Validates every operation against an in-memory overlay before writing any payload
    ///   or committing any WAL transaction, guaranteeing zero partial commits on logical errors.
    pub fn commit(self) -> Result<BatchCommitResult, DiskManagerError> {
        let inner: &SharedVolumeInner = &self.vol.inner;
        if inner.read_only {
            return Err(DiskManagerError::ReadOnly);
        }
        let ops_executed = self.ops.len();
        if ops_executed == 0 {
            return Ok(BatchCommitResult {
                created_inodes: Vec::new(),
                ops_executed: 0,
                wal_transactions: 0,
            });
        }

        // Stage 0: syntactic filename validation.
        for op in &self.ops {
            match op {
                BatchOp::CreateFileWithData { name, .. }
                | BatchOp::Mkdir { name, .. }
                | BatchOp::Delete { name, .. } => {
                    validate_filename(name).map_err(|e| io_invalid_input(&e.to_string()))?;
                }
                BatchOp::Rename {
                    old_name, new_name, ..
                } => {
                    validate_filename(old_name).map_err(|e| io_invalid_input(&e.to_string()))?;
                    validate_filename(new_name).map_err(|e| io_invalid_input(&e.to_string()))?;
                }
            }
        }

        // Stage 1: Out-of-lock CPU filtering + Zstd compression.
        let mut prepared = Vec::with_capacity(ops_executed);
        for op in self.ops {
            prepared.push(prepare_op_cpu(op)?);
        }

        // Collect all referenced parent IDs and validate bounds.
        let sb_snap = self.vol.superblock();
        let inode_limit = sb_snap.usable_inode_count();
        let mut parent_set = FxHashSet::default();
        for op in &prepared {
            match op {
                PreparedOp::CreateFile { parent_id, .. }
                | PreparedOp::Mkdir { parent_id, .. }
                | PreparedOp::Delete { parent_id, .. } => {
                    if *parent_id >= inode_limit {
                        return Err(io_invalid_input("Parent inode ID out of bounds"));
                    }
                    parent_set.insert(*parent_id);
                }
                PreparedOp::Rename {
                    old_parent_id,
                    new_parent_id,
                    ..
                } => {
                    if *old_parent_id >= inode_limit || *new_parent_id >= inode_limit {
                        return Err(io_invalid_input("Parent inode ID out of bounds"));
                    }
                    parent_set.insert(*old_parent_id);
                    parent_set.insert(*new_parent_id);
                }
            }
        }

        // Stage 2: Deterministic ascending Level 1 locking with bounded race retry.
        let file = inner.coord.file_arc();
        let (_leases, locked_set) = acquire_batch_level1_leases(
            inner,
            &file,
            &sb_snap,
            &prepared,
            &parent_set,
        )?;

        // Stage 3: Single Level 2 lock + overlay validation + ordered payload write + chunked WAL.
        let wal_range = alloc_wal_lock_range(&sb_snap)
            .ok_or(DiskManagerError::CorruptedSuperblock("Invalid alloc/WAL range"))?;
        let t0 = std::time::Instant::now();
        let _wal = inner
            .coord
            .acquire_alloc_wal(wal_range, inner.opts.lock_timeout)?;
        inner
            .lock_wait
            .record(t0.elapsed().as_nanos().min(u64::MAX as u128) as u64);

        let mut hints = crate::lock_unpoisoned(&inner.alloc_hints);
        let sb = inner.sync_alloc_state_and_wal(&file, &mut hints)?;
        let disk_ib_buf = load_inode_bitmap(&file, &sb)?;
        let disk_db_buf = load_data_bitmap(&file, &sb)?;

        let mut overlay = BatchOverlay::new(
            inner,
            &file,
            sb,
            disk_ib_buf,
            disk_db_buf,
            locked_set,
            hints.free_inode_hint,
            hints.free_block_hint,
        );

        let mut created_inodes = Vec::new();
        for op in prepared {
            if let Some(id) = overlay.apply_op(op)? {
                created_inodes.push(id);
            }
        }

        // Persist updated allocation hints once validation passed.
        hints.free_inode_hint = overlay.free_inode_hint;
        hints.free_block_hint = overlay.free_block_hint;

        let need_sync = inner.coherence == EffectiveCoherence::NetworkStrict
            || inner.opts.durability == DurabilityMode::Strict;
        let total_staged_payload_bytes: usize = overlay
            .staged_payloads
            .values()
            .map(|s| s.disk_bytes.len() + s.indirect_bufs.len() * BLOCK_SIZE)
            .sum();
        let use_two_phase =
            total_staged_payload_bytes > crate::shared_volume::TWO_PHASE_COW_THRESHOLD_BYTES;

        // Phase 1 -> 2 handoff: for batches > 64 KiB, persist reserved inode/data bits and
        // release Level 2 so payload streaming runs concurrently across processes.
        let mut guard = BatchReservedGuard {
            vol: inner,
            reserved_inodes: Vec::new(),
            reserved_blocks: Vec::new(),
            armed: false,
        };
        let single_phase_hold = if use_two_phase {
            let reserved_inodes: Vec<u64> = overlay.newly_created.iter().copied().collect();
            let mut reserved_blocks: Vec<u64> = overlay
                .op_deltas
                .iter()
                .flat_map(|d| d.db_changes.iter())
                .filter_map(|&(b, alloc)| alloc.then_some(b))
                .collect();
            reserved_blocks.sort_unstable();
            reserved_blocks.dedup();

            if !reserved_inodes.is_empty() {
                let ib_off = overlay.sb.inode_bitmap_block * BLOCK_SIZE as u64;
                file_write_all_at(&file, ib_off, &overlay.alloc_ib_buf)?;
            }
            if !reserved_blocks.is_empty() {
                let db_off = overlay.sb.data_bitmap_block * BLOCK_SIZE as u64;
                file_write_all_at(&file, db_off, &overlay.alloc_db_buf)?;
            }
            if (!reserved_inodes.is_empty() || !reserved_blocks.is_empty()) && need_sync {
                file.sync_data()?;
            }
            guard.reserved_inodes = reserved_inodes;
            guard.reserved_blocks = reserved_blocks;
            guard.armed = true;
            drop(hints);
            drop(_wal);
            None
        } else {
            Some((_wal, hints))
        };

        // Phase B: Ordered payload & sealed OIND indirect writes (lock-free when 2-Phase).
        let mut wrote_payload = false;
        for staged in overlay.staged_payloads.values() {
            if !staged.data_phys.is_empty() {
                SharedVolumeInner::write_data_blocks_coalesced(
                    &file,
                    &staged.data_phys,
                    &staged.disk_bytes,
                )?;
                wrote_payload = true;
            }
            for (ind_blk, ind_buf) in &staged.indirect_bufs {
                file_write_all_at(&file, *ind_blk * BLOCK_SIZE as u64, ind_buf)?;
                wrote_payload = true;
            }
        }
        if wrote_payload && need_sync {
            file.sync_data()?;
        }

        // Phase C: Coalesced, chunked WAL v2 commits capped at BATCH_WAL_BUDGET.
        let (_wal_owned, mut hints, sb_final, mut disk_ib, mut disk_db) = match single_phase_hold {
            Some((w, h)) => (w, h, overlay.sb, overlay.disk_ib_buf, overlay.disk_db_buf),
            None => {
                let t0 = std::time::Instant::now();
                let w = inner
                    .coord
                    .acquire_alloc_wal(wal_range, inner.opts.lock_timeout)?;
                inner
                    .lock_wait
                    .record(t0.elapsed().as_nanos().min(u64::MAX as u128) as u64);
                guard.armed = false;
                let mut h = crate::lock_unpoisoned(&inner.alloc_hints);
                let sb_fresh = inner.sync_alloc_state_and_wal(&file, &mut h)?;
                let ib_fresh = load_inode_bitmap(&file, &sb_fresh)?;
                let db_fresh = load_data_bitmap(&file, &sb_fresh)?;
                (w, h, sb_fresh, ib_fresh, db_fresh)
            }
        };
        let mut wal_transactions = 0usize;
        let mut current = WalChunk::default();
        for delta in overlay.op_deltas {
            if !current.is_empty() && current.estimated_merged_bytes(&delta) > BATCH_WAL_BUDGET {
                flush_wal_chunk(
                    inner,
                    &file,
                    &sb_final,
                    &mut hints,
                    &mut disk_ib,
                    &mut disk_db,
                    &mut current,
                )?;
                wal_transactions += 1;
            }
            current.merge(delta);
        }
        if !current.is_empty() {
            flush_wal_chunk(
                inner,
                &file,
                &sb_final,
                &mut hints,
                &mut disk_ib,
                &mut disk_db,
                &mut current,
            )?;
            wal_transactions += 1;
        }
        drop(hints);
        drop(_wal_owned);

        // Phase D: Cache synchronization.
        for (&id, inode) in &overlay.inodes {
            if overlay.freed_inodes.contains(&id) {
                inner.inode_cache.remove(id);
                inner.dir_cache.remove(id);
                inner.chunk_read_cache.invalidate_inode_shared(id);
                inner.decoded_blob_cache.invalidate_inode_shared(id);
                inner.page_cache.invalidate_inode(id);
            } else {
                inner.inode_cache.insert(id, *inode);
                if overlay.modified_dirs.contains(&id) {
                    inner.dir_cache.remove(id);
                    inner.dir_gen_set(id, inode.generation);
                }
            }
        }
        if !overlay.staged_payloads.is_empty() {
            if use_two_phase {
                inner
                    .two_phase_cow_commits
                    .fetch_add(overlay.staged_payloads.len() as u64, Ordering::Relaxed);
            } else {
                inner
                    .single_phase_cow_commits
                    .fetch_add(overlay.staged_payloads.len() as u64, Ordering::Relaxed);
            }
        }

        Ok(BatchCommitResult {
            created_inodes,
            ops_executed,
            wal_transactions,
        })
    }
}

struct BatchReservedGuard<'a> {
    vol: &'a SharedVolumeInner,
    reserved_inodes: Vec<u64>,
    reserved_blocks: Vec<u64>,
    armed: bool,
}

impl Drop for BatchReservedGuard<'_> {
    fn drop(&mut self) {
        if !self.armed || (self.reserved_inodes.is_empty() && self.reserved_blocks.is_empty()) {
            return;
        }
        let sb_snap = self.vol.superblock_copy();
        let Some(wal_range) = alloc_wal_lock_range(&sb_snap) else {
            return;
        };
        let Ok(_wal) = self
            .vol
            .coord
            .acquire_alloc_wal(wal_range, self.vol.opts.lock_timeout)
        else {
            return;
        };
        let file = self.vol.coord.file_arc();
        let mut hints = crate::lock_unpoisoned(&self.vol.alloc_hints);
        let Ok(sb_snap) = self.vol.sync_alloc_state_and_wal(&file, &mut hints) else {
            return;
        };
        if !self.reserved_inodes.is_empty()
            && let Ok(mut ib_buf) = load_inode_bitmap(&file, &sb_snap)
        {
            for &id in &self.reserved_inodes {
                set_bitmap_bit(&mut ib_buf, id as usize, false);
            }
            let ib_off = sb_snap.inode_bitmap_block * BLOCK_SIZE as u64;
            let _ = file_write_all_at(&file, ib_off, &ib_buf);
        }
        if !self.reserved_blocks.is_empty()
            && let Ok(mut db_buf) = load_data_bitmap(&file, &sb_snap)
        {
            for &b in &self.reserved_blocks {
                if SharedVolumeInner::is_data_block(&sb_snap, b) {
                    set_bitmap_bit(&mut db_buf, (b - sb_snap.data_block_start) as usize, false);
                }
            }
            let db_off = sb_snap.data_bitmap_block * BLOCK_SIZE as u64;
            let _ = file_write_all_at(&file, db_off, &db_buf);
        }
        if self.vol.coherence == EffectiveCoherence::NetworkStrict {
            let _ = file.sync_data();
        }
    }
}

// -----------------------------------------------------------------------------
// Stage 1: Out-of-lock CPU preparation
// -----------------------------------------------------------------------------

enum PreparedOp {
    CreateFile {
        parent_id: u64,
        name: String,
        orig_len: usize,
        payload_plain: Vec<u8>,
        is_compressed: bool,
        filters: FilterConfig,
    },
    Mkdir {
        parent_id: u64,
        name: String,
    },
    Delete {
        parent_id: u64,
        name: String,
    },
    Rename {
        old_parent_id: u64,
        old_name: String,
        new_parent_id: u64,
        new_name: String,
    },
}

fn prepare_op_cpu(op: BatchOp) -> Result<PreparedOp, DiskManagerError> {
    match op {
        BatchOp::CreateFileWithData {
            parent_inode_id,
            name,
            data,
            compression_mode,
            filter_config,
        } => {
            let orig_len = data.len();
            let has_filters =
                filter_config.delta || filter_config.shuffle || filter_config.bitshuffle;
            let filtered = if has_filters && !data.is_empty() {
                apply_filters_cow(&data, &filter_config).into_owned()
            } else {
                data
            };
            let zstd_level: Option<i32> = match compression_mode {
                CompressionMode::Never => None,
                CompressionMode::Always => Some(3),
                CompressionMode::Auto => (filtered.len() >= 8192).then_some(3),
                CompressionMode::Stream { level } | CompressionMode::Seekable { level, .. } => {
                    Some(if level == 0 { 3 } else { level })
                }
            };
            let (payload_plain, is_compressed) = match zstd_level {
                None => (filtered, false),
                Some(level) => {
                    let comp = compress_frame(&filtered, level).map_err(DiskManagerError::Io)?;
                    if comp.len() < filtered.len() {
                        (comp, true)
                    } else {
                        (filtered, false)
                    }
                }
            };
            Ok(PreparedOp::CreateFile {
                parent_id: parent_inode_id,
                name,
                orig_len,
                payload_plain,
                is_compressed,
                filters: filter_config,
            })
        }
        BatchOp::Mkdir {
            parent_inode_id,
            name,
        } => Ok(PreparedOp::Mkdir {
            parent_id: parent_inode_id,
            name,
        }),
        BatchOp::Delete {
            parent_inode_id,
            name,
        } => Ok(PreparedOp::Delete {
            parent_id: parent_inode_id,
            name,
        }),
        BatchOp::Rename {
            old_parent_inode_id,
            old_name,
            new_parent_inode_id,
            new_name,
        } => Ok(PreparedOp::Rename {
            old_parent_id: old_parent_inode_id,
            old_name,
            new_parent_id: new_parent_inode_id,
            new_name,
        }),
    }
}

// -----------------------------------------------------------------------------
// Stage 2: Deterministic ascending Level 1 locking
// -----------------------------------------------------------------------------

fn collect_referenced_targets(
    inner: &SharedVolumeInner,
    file: &File,
    sb: &SuperBlock,
    prepared: &[PreparedOp],
) -> Result<Vec<u64>, DiskManagerError> {
    let mut ids = Vec::new();
    for op in prepared {
        match op {
            PreparedOp::Delete { parent_id, name } => {
                if inner.is_inode_allocated(file, sb, *parent_id)? {
                    let p_inode = inner.read_inode_direct(*parent_id)?;
                    if p_inode.mode == FileType::Directory {
                        let stored = inner.encode_entry_name(*parent_id, name)?;
                        if let Some(tid) = inner.find_stored_name_in_dir(&p_inode, &stored)? {
                            ids.push(tid);
                        }
                    }
                }
            }
            PreparedOp::Rename {
                old_parent_id,
                old_name,
                new_parent_id,
                new_name,
            } => {
                if inner.is_inode_allocated(file, sb, *old_parent_id)? {
                    let sp = inner.read_inode_direct(*old_parent_id)?;
                    if sp.mode == FileType::Directory {
                        let stored = inner.encode_entry_name(*old_parent_id, old_name)?;
                        if let Some(tid) = inner.find_stored_name_in_dir(&sp, &stored)? {
                            ids.push(tid);
                        }
                    }
                }
                if inner.is_inode_allocated(file, sb, *new_parent_id)? {
                    let dp = inner.read_inode_direct(*new_parent_id)?;
                    if dp.mode == FileType::Directory {
                        let stored = inner.encode_entry_name(*new_parent_id, new_name)?;
                        if let Some(vid) = inner.find_stored_name_in_dir(&dp, &stored)? {
                            ids.push(vid);
                        }
                    }
                }
            }
            PreparedOp::CreateFile { .. } | PreparedOp::Mkdir { .. } => {}
        }
    }
    Ok(ids)
}

fn acquire_batch_level1_leases(
    inner: &SharedVolumeInner,
    file: &File,
    sb: &SuperBlock,
    prepared: &[PreparedOp],
    parent_set: &FxHashSet<u64>,
) -> Result<(Vec<crate::shared_lock::InodeWriteLease>, FxHashSet<u64>), DiskManagerError> {
    for _attempt in 0..MAX_LOCK_RETRIES {
        let mut lock_ids: Vec<u64> = parent_set.iter().copied().collect();
        lock_ids.extend(collect_referenced_targets(inner, file, sb, prepared)?);
        lock_ids.sort_unstable();
        lock_ids.dedup();

        let mut leases = Vec::with_capacity(lock_ids.len());
        for &id in &lock_ids {
            let range = inode_slot_lock_range(sb, id)
                .ok_or_else(|| io_invalid_input("Inode ID out of bounds"))?;
            let behavior = if parent_set.contains(&id) {
                OpenWriteBehavior::WaitTimeout
            } else {
                inner.opts.open_write_behavior
            };
            leases.push(
                inner
                    .coord
                    .acquire_inode_write(id, range, behavior, inner.opts.lock_timeout)?,
            );
        }

        let locked_set: FxHashSet<u64> = lock_ids.into_iter().collect();
        // Re-verify under held parent leases that no directory entry swapped to an unlocked inode.
        let verified = collect_referenced_targets(inner, file, sb, prepared)?;
        if verified.iter().all(|id| locked_set.contains(id)) {
            return Ok((leases, locked_set));
        }
        drop(leases);
    }
    Err(DiskManagerError::Io(io::Error::new(
        io::ErrorKind::Interrupted,
        "Directory entries changed concurrently; retry write batch",
    )))
}

// -----------------------------------------------------------------------------
// Stage 3: In-memory overlay validation & simulation
// -----------------------------------------------------------------------------

struct StagedPayload {
    data_phys: Vec<u64>,
    disk_bytes: Vec<u8>,
    indirect_bufs: Vec<(u64, [u8; BLOCK_SIZE])>,
}

#[derive(Default)]
struct OpDelta {
    dir_blocks: Vec<(u64, [u8; BLOCK_SIZE])>,
    inodes: Vec<(u64, Inode)>,
    ib_changes: Vec<(u64, bool)>,
    db_changes: Vec<(u64, bool)>,
}

struct BatchOverlay<'a> {
    inner: &'a SharedVolumeInner,
    file: &'a File,
    sb: SuperBlock,
    disk_ib_buf: Vec<u8>,
    disk_db_buf: Vec<u8>,
    alloc_ib_buf: Vec<u8>,
    alloc_db_buf: Vec<u8>,
    locked_set: FxHashSet<u64>,
    newly_created: FxHashSet<u64>,
    freed_inodes: FxHashSet<u64>,
    modified_dirs: FxHashSet<u64>,
    inodes: BTreeMap<u64, Inode>,
    dir_blocks: BTreeMap<u64, [u8; BLOCK_SIZE]>,
    ind_overlay: super::chunked::IndirectOverlay<'a>,
    dir_names: FxHashMap<u64, FxHashMap<String, (u64, u64)>>,
    dir_blk_rem: FxHashMap<u64, usize>,
    staged_payloads: FxHashMap<u64, StagedPayload>,
    op_deltas: Vec<OpDelta>,
    free_inode_hint: u64,
    free_block_hint: u64,
}

impl<'a> BatchOverlay<'a> {
    #[allow(clippy::too_many_arguments)]
    fn new(
        inner: &'a SharedVolumeInner,
        file: &'a File,
        sb: SuperBlock,
        disk_ib_buf: Vec<u8>,
        disk_db_buf: Vec<u8>,
        locked_set: FxHashSet<u64>,
        free_inode_hint: u64,
        free_block_hint: u64,
    ) -> Self {
        let alloc_ib_buf = disk_ib_buf.clone();
        let alloc_db_buf = disk_db_buf.clone();
        let ppb = inner.ptrs_per_block();
        Self {
            inner,
            file,
            sb,
            disk_ib_buf,
            disk_db_buf,
            alloc_ib_buf,
            alloc_db_buf,
            locked_set,
            newly_created: FxHashSet::default(),
            freed_inodes: FxHashSet::default(),
            modified_dirs: FxHashSet::default(),
            inodes: BTreeMap::new(),
            dir_blocks: BTreeMap::new(),
            ind_overlay: super::chunked::IndirectOverlay::new(
                inner,
                file,
                inner.metadata_crc,
                ppb,
            ),
            dir_names: FxHashMap::default(),
            dir_blk_rem: FxHashMap::default(),
            staged_payloads: FxHashMap::default(),
            op_deltas: Vec::new(),
            free_inode_hint,
            free_block_hint,
        }
    }

    fn load_inode(&mut self, inode_id: u64) -> Result<Inode, DiskManagerError> {
        if self.freed_inodes.contains(&inode_id) {
            return Err(io_not_found("Inode not found"));
        }
        if let Some(&inode) = self.inodes.get(&inode_id) {
            return Ok(inode);
        }
        if !self.inner.is_inode_allocated(self.file, &self.sb, inode_id)? {
            return Err(io_not_found("Inode not found"));
        }
        let inode = self.inner.read_inode_direct(inode_id)?;
        self.inodes.insert(inode_id, inode);
        Ok(inode)
    }

    fn load_dir_block(&mut self, phys: u64) -> Result<[u8; BLOCK_SIZE], DiskManagerError> {
        if let Some(&blk) = self.dir_blocks.get(&phys) {
            return Ok(blk);
        }
        if !self.inner.ensure_data_block(self.file, &mut self.sb, phys)? {
            return Err(DiskManagerError::CorruptedSuperblock(
                "Directory block pointer out of bounds",
            ));
        }
        let mut blk = [0u8; BLOCK_SIZE];
        file_read_exact_at(self.file, phys * BLOCK_SIZE as u64, &mut blk)?;
        if dir_block_payload_slice_raw(&blk, self.inner.metadata_crc).is_none() {
            return Err(DiskManagerError::Io(io::Error::new(
                io::ErrorKind::InvalidData,
                "Directory block CRC32C mismatch",
            )));
        }
        self.dir_blocks.insert(phys, blk);
        Ok(blk)
    }

    fn resolve_dir_block(
        &mut self,
        dir_inode: &Inode,
        logical_idx: usize,
    ) -> Result<Option<u64>, DiskManagerError> {
        let phys = self
            .ind_overlay
            .get_slot(&mut self.sb, dir_inode, logical_idx)?;
        Ok((phys != 0).then_some(phys))
    }

    fn ensure_dir_index_loaded(
        &mut self,
        dir_id: u64,
        dir_inode: &Inode,
    ) -> Result<(), DiskManagerError> {
        if self.dir_names.contains_key(&dir_id) {
            return Ok(());
        }
        let mut idx = FxHashMap::default();
        let n_blocks = dir_inode.size.div_ceil(BLOCK_SIZE as u64) as usize;
        for i in 0..n_blocks {
            let Some(phys) = self.resolve_dir_block(dir_inode, i)? else {
                continue;
            };
            let blk = self.load_dir_block(phys)?;
            let slice = dir_block_payload_slice_raw(&blk, self.inner.metadata_crc).ok_or_else(
                || {
                    DiskManagerError::Io(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "Directory block CRC32C mismatch",
                    ))
                },
            )?;
            for entry_res in DirectoryIterator::new(slice) {
                let entry = entry_res.map_err(|e| {
                    DiskManagerError::Io(io::Error::new(io::ErrorKind::InvalidData, e.to_string()))
                })?;
                idx.insert(entry.name, (entry.inode, phys));
            }
        }
        self.dir_names.insert(dir_id, idx);
        Ok(())
    }

    fn ensure_dir_block_lookup(
        &mut self,
        dir_id: u64,
        dir_inode: &Inode,
        stored_name: &str,
    ) -> Result<Option<u64>, DiskManagerError> {
        self.ensure_dir_index_loaded(dir_id, dir_inode)?;
        Ok(self
            .dir_names
            .get(&dir_id)
            .and_then(|m| m.get(stored_name).map(|&(id, _)| id)))
    }

    fn read_dir_child_inodes(
        &mut self,
        dir_id: u64,
        dir_inode: &Inode,
    ) -> Result<Vec<u64>, DiskManagerError> {
        self.ensure_dir_index_loaded(dir_id, dir_inode)?;
        Ok(self
            .dir_names
            .get(&dir_id)
            .map(|m| m.values().map(|&(id, _)| id).collect())
            .unwrap_or_default())
    }

    fn is_dir_empty(
        &mut self,
        dir_id: u64,
        dir_inode: &Inode,
    ) -> Result<bool, DiskManagerError> {
        self.ensure_dir_index_loaded(dir_id, dir_inode)?;
        Ok(self.dir_names.get(&dir_id).is_none_or(FxHashMap::is_empty))
    }

    fn has_dir_cycle(
        &mut self,
        src_dir_id: u64,
        new_parent_id: u64,
    ) -> Result<bool, DiskManagerError> {
        if src_dir_id == new_parent_id {
            return Ok(true);
        }
        let mut stack = vec![(src_dir_id, 0usize)];
        let mut visited = FxHashSet::default();
        while let Some((cur_id, depth)) = stack.pop() {
            if !visited.insert(cur_id) {
                continue;
            }
            if depth > MAX_DIR_DEPTH {
                return Err(io_invalid_input("Directory tree exceeds maximum depth"));
            }
            let cur_inode = self.load_inode(cur_id)?;
            if cur_inode.mode != FileType::Directory {
                continue;
            }
            for child_id in self.read_dir_child_inodes(cur_id, &cur_inode)? {
                if child_id == new_parent_id {
                    return Ok(true);
                }
                let child = self.load_inode(child_id)?;
                if child.mode == FileType::Directory {
                    stack.push((child_id, depth + 1));
                }
            }
        }
        Ok(false)
    }

    fn alloc_blocks_with_grow(&mut self, needed: usize) -> Result<Vec<u64>, DiskManagerError> {
        if needed == 0 {
            return Ok(Vec::new());
        }
        let mut allocated = allocate_data_blocks_from_buf(
            &mut self.alloc_db_buf,
            &self.sb,
            needed,
            &mut self.free_block_hint,
        );
        for _ in 0..2 {
            if allocated.len() >= needed {
                break;
            }
            let missing = (needed - allocated.len()) as u64;
            let old_len = self.alloc_db_buf.len();
            let old_alloc = self.alloc_db_buf.clone();
            if !self
                .inner
                .try_grow_in_place(self.file, &mut self.sb, missing)?
            {
                break;
            }
            let mut fresh = load_data_bitmap(self.file, &self.sb)?;
            let copy_len = old_len.min(fresh.len());
            fresh[..copy_len].copy_from_slice(&old_alloc[..copy_len]);
            self.alloc_db_buf = fresh;
            if self.disk_db_buf.len() < self.alloc_db_buf.len() {
                self.disk_db_buf.resize(self.alloc_db_buf.len(), 0);
            }
            let extra = allocate_data_blocks_from_buf(
                &mut self.alloc_db_buf,
                &self.sb,
                needed - allocated.len(),
                &mut self.free_block_hint,
            );
            allocated.extend(extra);
        }
        if allocated.len() < needed {
            return Err(DiskManagerError::Allocator(AllocatorError::NoSpace));
        }
        Ok(allocated)
    }

    fn dir_insert(
        &mut self,
        dir_id: u64,
        dir_inode: &mut Inode,
        child_id: u64,
        stored_name: &str,
    ) -> Result<super::DirInsertPlan, DiskManagerError> {
        let n_blocks = dir_inode.size.div_ceil(BLOCK_SIZE as u64) as usize;
        let limit = if self.inner.metadata_crc {
            DIR_BLOCK_DATA_LIMIT_CRC
        } else {
            BLOCK_SIZE
        };
        let needed = 18usize.saturating_add(stored_name.len());

        // Probe tail block first (O(1) append fast path), then older blocks with tracked slack.
        if n_blocks > 0 {
            let tail_idx = n_blocks - 1;
            if let Some(phys) = self.resolve_dir_block(dir_inode, tail_idx)?
                && self.dir_blk_rem.get(&phys).is_none_or(|&rem| rem >= needed)
            {
                let mut blk = self.load_dir_block(phys)?;
                if self
                    .inner
                    .try_insert_into_block(&mut blk, child_id, stored_name)
                    .is_some()
                {
                    let rem = limit.saturating_sub(find_insert_offset_in_block(&blk[..limit]));
                    self.dir_blk_rem.insert(phys, rem);
                    self.dir_blocks.insert(phys, blk);
                    if let Some(idx) = self.dir_names.get_mut(&dir_id) {
                        idx.insert(stored_name.to_string(), (child_id, phys));
                    }
                    return Ok(super::DirInsertPlan {
                        dir_blk_phys: phys,
                        dir_blk_bytes: blk,
                        indirect_writes: Vec::new(),
                        newly_allocated: Vec::new(),
                    });
                }
                let rem = limit.saturating_sub(find_insert_offset_in_block(&blk[..limit]));
                self.dir_blk_rem.insert(phys, rem);
            }
            for i in 0..tail_idx {
                if let Some(phys) = self.resolve_dir_block(dir_inode, i)?
                    && self.dir_blk_rem.get(&phys).is_none_or(|&rem| rem >= needed)
                {
                    let mut blk = self.load_dir_block(phys)?;
                    if self
                        .inner
                        .try_insert_into_block(&mut blk, child_id, stored_name)
                        .is_some()
                    {
                        let rem = limit.saturating_sub(find_insert_offset_in_block(&blk[..limit]));
                        self.dir_blk_rem.insert(phys, rem);
                        self.dir_blocks.insert(phys, blk);
                        if let Some(idx) = self.dir_names.get_mut(&dir_id) {
                            idx.insert(stored_name.to_string(), (child_id, phys));
                        }
                        return Ok(super::DirInsertPlan {
                            dir_blk_phys: phys,
                            dir_blk_bytes: blk,
                            indirect_writes: Vec::new(),
                            newly_allocated: Vec::new(),
                        });
                    }
                    let rem = limit.saturating_sub(find_insert_offset_in_block(&blk[..limit]));
                    self.dir_blk_rem.insert(phys, rem);
                }
            }
        }

        let ppb = self.inner.ptrs_per_block();
        if BlockPath::from_logical_with_ptrs(n_blocks, ppb).is_none() {
            return Err(io_invalid_input(
                "Directory exceeds maximum inode addressing capacity",
            ));
        }
        let phys = self.alloc_blocks_with_grow(1)?[0];
        let mut blk = [0u8; BLOCK_SIZE];
        self.inner
            .try_insert_into_block(&mut blk, child_id, stored_name)
            .ok_or_else(|| io_invalid_input("Directory entry too large for block"))?;
        let rem = limit.saturating_sub(find_insert_offset_in_block(&blk[..limit]));
        self.dir_blk_rem.insert(phys, rem);
        self.dir_blocks.insert(phys, blk);
        self.ind_overlay.set_slot(
            &mut self.sb,
            &mut self.alloc_db_buf,
            &mut self.free_block_hint,
            dir_inode,
            n_blocks,
            phys,
        )?;
        if self.disk_db_buf.len() < self.alloc_db_buf.len() {
            self.disk_db_buf.resize(self.alloc_db_buf.len(), 0);
        }
        dir_inode.size = ((n_blocks + 1) * BLOCK_SIZE) as u64;
        if n_blocks + 1 > crate::inode::LARGE_DIR_BLOCK_THRESHOLD {
            dir_inode.flags |= INODE_FLAG_LARGE_DIR;
        }
        let (indirect_writes, ind_new) = self.ind_overlay.take_dirty_blocks();
        let mut newly_allocated = Vec::with_capacity(1 + ind_new.len());
        newly_allocated.push(phys);
        newly_allocated.extend(ind_new);
        if let Some(idx) = self.dir_names.get_mut(&dir_id) {
            idx.insert(stored_name.to_string(), (child_id, phys));
        }
        Ok(super::DirInsertPlan {
            dir_blk_phys: phys,
            dir_blk_bytes: blk,
            indirect_writes,
            newly_allocated,
        })
    }

    fn dir_remove(
        &mut self,
        dir_id: u64,
        dir_inode: &Inode,
        stored_name: &str,
    ) -> Result<(u64, [u8; BLOCK_SIZE]), DiskManagerError> {
        let h = hash_filename(stored_name);
        let limit = if self.inner.metadata_crc {
            DIR_BLOCK_DATA_LIMIT_CRC
        } else {
            BLOCK_SIZE
        };
        if let Some(&(_, phys)) = self.dir_names.get(&dir_id).and_then(|m| m.get(stored_name)) {
            let mut blk = self.load_dir_block(phys)?;
            if remove_entry_in_block_bytes(&mut blk[..limit], stored_name, h).is_some() {
                if self.inner.metadata_crc {
                    seal_dir_block(&mut blk);
                }
                self.dir_blk_rem.remove(&phys);
                self.dir_blocks.insert(phys, blk);
                if let Some(idx) = self.dir_names.get_mut(&dir_id) {
                    idx.remove(stored_name);
                }
                return Ok((phys, blk));
            }
        }
        let n_blocks = dir_inode.size.div_ceil(BLOCK_SIZE as u64) as usize;
        for i in 0..n_blocks {
            if let Some(phys) = self.resolve_dir_block(dir_inode, i)? {
                let mut blk = self.load_dir_block(phys)?;
                if remove_entry_in_block_bytes(&mut blk[..limit], stored_name, h).is_some() {
                    if self.inner.metadata_crc {
                        seal_dir_block(&mut blk);
                    }
                    self.dir_blk_rem.remove(&phys);
                    self.dir_blocks.insert(phys, blk);
                    if let Some(idx) = self.dir_names.get_mut(&dir_id) {
                        idx.remove(stored_name);
                    }
                    return Ok((phys, blk));
                }
            }
        }
        Err(io_not_found("Directory entry not found"))
    }

    fn collect_freed_blocks_for_inode(
        &mut self,
        inode_id: u64,
        inode: &Inode,
    ) -> Result<Vec<u64>, DiskManagerError> {
        if let Some(staged) = self.staged_payloads.remove(&inode_id) {
            let mut freed = staged.data_phys;
            for (ind_blk, _) in staged.indirect_bufs {
                freed.push(ind_blk);
            }
            if self
                .inner
                .ensure_data_block(self.file, &mut self.sb, inode.xattr_block)?
            {
                freed.push(inode.xattr_block);
            }
            return Ok(freed);
        }
        let mut freed = self.ind_overlay.collect_all_blocks(&mut self.sb, inode)?;
        if self
            .inner
            .ensure_data_block(self.file, &mut self.sb, inode.xattr_block)?
        {
            freed.push(inode.xattr_block);
        }
        Ok(freed)
    }

    fn apply_op(&mut self, op: PreparedOp) -> Result<Option<u64>, DiskManagerError> {
        match op {
            PreparedOp::CreateFile {
                parent_id,
                name,
                orig_len,
                payload_plain,
                is_compressed,
                filters,
            } => {
                let mut parent_inode = self.load_inode(parent_id)?;
                if parent_inode.mode != FileType::Directory {
                    return Err(io_invalid_input("Parent is not a directory"));
                }
                let stored_name = self.inner.encode_entry_name(parent_id, &name)?;
                if self
                    .ensure_dir_block_lookup(parent_id, &parent_inode, &stored_name)?
                    .is_some()
                {
                    return Err(DiskManagerError::Io(io::Error::new(
                        io::ErrorKind::AlreadyExists,
                        "Entry already exists",
                    )));
                }

                let child_id = allocate_inode_from_buf(
                    &mut self.alloc_ib_buf,
                    &self.sb,
                    &mut self.free_inode_hint,
                )
                .ok_or(DiskManagerError::Allocator(AllocatorError::NoSpace))?;
                let (disk_bytes, enc_nonce, is_encrypted) =
                    if let Some(ref key) = self.inner.encryption_key {
                        let nonce = generate_nonce();
                        let (aad_buf, aad_len) =
                            file_aad_for_scheme_stack(child_id, self.sb.encryption_version);
                        let ct = encrypt_data_for_scheme(
                            &payload_plain,
                            key,
                            &nonce,
                            &aad_buf[..aad_len],
                            self.sb.encryption_version,
                        )?;
                        (ct, nonce, true)
                    } else {
                        (payload_plain, [0u8; 24], false)
                    };

                let has_filters = filters.delta || filters.shuffle || filters.bitshuffle;
                let mut child_inode = Inode::new(FileType::File);
                child_inode.encrypted = is_encrypted;
                child_inode.encryption_nonce = enc_nonce;
                child_inode.filter_delta = has_filters && filters.delta && orig_len > 0;
                child_inode.filter_shuffle = has_filters && filters.shuffle && orig_len > 0;
                child_inode.filter_bitshuffle = has_filters && filters.bitshuffle && orig_len > 0;
                child_inode.filter_typesize = if has_filters && orig_len > 0 {
                    filters.typesize
                } else {
                    0
                };
                if is_compressed {
                    child_inode.size = orig_len as u64;
                    child_inode.compressed_size = disk_bytes.len() as u64;
                } else {
                    child_inode.size = disk_bytes.len() as u64;
                    child_inode.compressed_size = 0;
                }
                child_inode.modified_at = now_unix_secs();
                child_inode.generation = 1;

                let data_blocks_needed = disk_bytes.len().div_ceil(BLOCK_SIZE);
                let ppb = self.inner.ptrs_per_block();
                let ind_upper = estimate_indirect_blocks_needed(data_blocks_needed, ppb)
                    .ok_or_else(|| {
                        io_invalid_input("File exceeds maximum inode addressing capacity")
                    })?;
                let total_needed = data_blocks_needed
                    .checked_add(ind_upper)
                    .ok_or_else(|| {
                        io_invalid_input("File exceeds maximum inode addressing capacity")
                    })?;
                let allocated = self.alloc_blocks_with_grow(total_needed)?;
                let data_phys = allocated[..data_blocks_needed].to_vec();
                let mut ind_pool = allocated[data_blocks_needed..].to_vec();
                let mut indirect_bufs = Vec::new();
                wire_block_pointers_in_memory(
                    &mut child_inode,
                    &data_phys,
                    &mut ind_pool,
                    &mut indirect_bufs,
                    ppb,
                    self.inner.metadata_crc,
                )?;
                // Return unused pre-reserved indirect slots back to the allocation bitmap.
                for &unused in &ind_pool {
                    set_bitmap_bit(
                        &mut self.alloc_db_buf,
                        (unused - self.sb.data_block_start) as usize,
                        false,
                    );
                }

                let mut delta = OpDelta::default();
                delta.ib_changes.push((child_id, true));
                for &b in &data_phys {
                    delta.db_changes.push((b, true));
                }
                for (b, _) in &indirect_bufs {
                    delta.db_changes.push((*b, true));
                }

                let plan = self.dir_insert(parent_id, &mut parent_inode, child_id, &stored_name)?;
                for b in plan.newly_allocated {
                    delta.db_changes.push((b, true));
                }
                parent_inode.modified_at = now_unix_secs();
                parent_inode.generation = parent_inode.generation.wrapping_add(1).max(1);

                self.newly_created.insert(child_id);
                self.freed_inodes.remove(&child_id);
                self.inodes.insert(child_id, child_inode);
                self.inodes.insert(parent_id, parent_inode);
                self.modified_dirs.insert(parent_id);
                if !data_phys.is_empty() || !indirect_bufs.is_empty() {
                    self.staged_payloads.insert(
                        child_id,
                        StagedPayload {
                            data_phys,
                            disk_bytes,
                            indirect_bufs,
                        },
                    );
                }

                delta.dir_blocks.extend(plan.indirect_writes);
                delta
                    .dir_blocks
                    .push((plan.dir_blk_phys, plan.dir_blk_bytes));
                delta.inodes.push((child_id, child_inode));
                delta.inodes.push((parent_id, parent_inode));
                self.op_deltas.push(delta);
                Ok(Some(child_id))
            }
            PreparedOp::Mkdir { parent_id, name } => {
                let mut parent_inode = self.load_inode(parent_id)?;
                if parent_inode.mode != FileType::Directory {
                    return Err(io_invalid_input("Parent is not a directory"));
                }
                let stored_name = self.inner.encode_entry_name(parent_id, &name)?;
                if self
                    .ensure_dir_block_lookup(parent_id, &parent_inode, &stored_name)?
                    .is_some()
                {
                    return Err(DiskManagerError::Io(io::Error::new(
                        io::ErrorKind::AlreadyExists,
                        "Entry already exists",
                    )));
                }

                let child_id = allocate_inode_from_buf(
                    &mut self.alloc_ib_buf,
                    &self.sb,
                    &mut self.free_inode_hint,
                )
                .ok_or(DiskManagerError::Allocator(AllocatorError::NoSpace))?;
                let mut child_inode = Inode::new(FileType::Directory);
                child_inode.encrypted = self.inner.encryption_key.is_some();
                child_inode.modified_at = now_unix_secs();
                child_inode.generation = 1;

                let mut delta = OpDelta::default();
                delta.ib_changes.push((child_id, true));
                let plan = self.dir_insert(parent_id, &mut parent_inode, child_id, &stored_name)?;
                for b in plan.newly_allocated {
                    delta.db_changes.push((b, true));
                }
                parent_inode.modified_at = now_unix_secs();
                parent_inode.generation = parent_inode.generation.wrapping_add(1).max(1);

                self.newly_created.insert(child_id);
                self.freed_inodes.remove(&child_id);
                self.inodes.insert(child_id, child_inode);
                self.inodes.insert(parent_id, parent_inode);
                self.modified_dirs.insert(parent_id);
                self.dir_names.insert(child_id, FxHashMap::default());

                delta.dir_blocks.extend(plan.indirect_writes);
                delta
                    .dir_blocks
                    .push((plan.dir_blk_phys, plan.dir_blk_bytes));
                delta.inodes.push((child_id, child_inode));
                delta.inodes.push((parent_id, parent_inode));
                self.op_deltas.push(delta);
                Ok(Some(child_id))
            }
            PreparedOp::Delete { parent_id, name } => {
                let mut parent_inode = self.load_inode(parent_id)?;
                if parent_inode.mode != FileType::Directory {
                    return Err(io_invalid_input("Parent is not a directory"));
                }
                let stored_name = self.inner.encode_entry_name(parent_id, &name)?;
                let target_id = self
                    .ensure_dir_block_lookup(parent_id, &parent_inode, &stored_name)?
                    .ok_or_else(|| io_not_found("Target not found"))?;
                if target_id == self.sb.root_inode {
                    return Err(io_invalid_input("Cannot remove root directory"));
                }
                if !self.locked_set.contains(&target_id)
                    && !self.newly_created.contains(&target_id)
                {
                    return Err(DiskManagerError::Io(io::Error::new(
                        io::ErrorKind::Interrupted,
                        "Directory entry changed concurrently; retry write batch",
                    )));
                }
                let target_inode = self.load_inode(target_id)?;
                if target_inode.mode == FileType::Directory
                    && !self.is_dir_empty(target_id, &target_inode)?
                {
                    return Err(io_invalid_input("Directory not empty"));
                }

                let (dir_blk_phys, dir_blk_bytes) =
                    self.dir_remove(parent_id, &parent_inode, &stored_name)?;
                parent_inode.modified_at = now_unix_secs();
                parent_inode.generation = parent_inode.generation.wrapping_add(1).max(1);

                // NOTE: Do NOT clear freed bits in `alloc_ib_buf` / `alloc_db_buf` here so
                // Phase B payloads can never overwrite live pre-existing blocks before Phase C.
                let freed_blocks = self.collect_freed_blocks_for_inode(target_id, &target_inode)?;
                let zeroed = Inode::new(FileType::File);

                self.freed_inodes.insert(target_id);
                self.dir_names.remove(&target_id);
                self.inodes.insert(target_id, zeroed);
                self.inodes.insert(parent_id, parent_inode);
                self.modified_dirs.insert(parent_id);

                let mut delta = OpDelta::default();
                delta.dir_blocks.push((dir_blk_phys, dir_blk_bytes));
                delta.inodes.push((parent_id, parent_inode));
                delta.inodes.push((target_id, zeroed));
                delta.ib_changes.push((target_id, false));
                for b in freed_blocks {
                    delta.db_changes.push((b, false));
                }
                self.op_deltas.push(delta);
                Ok(None)
            }
            PreparedOp::Rename {
                old_parent_id,
                old_name,
                new_parent_id,
                new_name,
            } => {
                if old_parent_id == new_parent_id && old_name == new_name {
                    return Ok(None);
                }
                let mut sp_inode = self.load_inode(old_parent_id)?;
                if sp_inode.mode != FileType::Directory {
                    return Err(io_invalid_input("Source parent is not a directory"));
                }
                let mut dp_inode = self.load_inode(new_parent_id)?;
                if dp_inode.mode != FileType::Directory {
                    return Err(io_invalid_input("Destination parent is not a directory"));
                }

                let stored_src = self.inner.encode_entry_name(old_parent_id, &old_name)?;
                let stored_dst = self.inner.encode_entry_name(new_parent_id, &new_name)?;
                let target_id = self
                    .ensure_dir_block_lookup(old_parent_id, &sp_inode, &stored_src)?
                    .ok_or_else(|| io_not_found("Source path not found"))?;
                if !self.locked_set.contains(&target_id)
                    && !self.newly_created.contains(&target_id)
                {
                    return Err(DiskManagerError::Io(io::Error::new(
                        io::ErrorKind::Interrupted,
                        "Source entry changed concurrently; retry write batch",
                    )));
                }
                let victim = self.ensure_dir_block_lookup(new_parent_id, &dp_inode, &stored_dst)?;
                if let Some(vid) = victim
                    && !self.locked_set.contains(&vid)
                    && !self.newly_created.contains(&vid)
                {
                    return Err(DiskManagerError::Io(io::Error::new(
                        io::ErrorKind::Interrupted,
                        "Destination entry changed concurrently; retry write batch",
                    )));
                }

                let target_inode = self.load_inode(target_id)?;
                if victim == Some(target_id) {
                    return Ok(None);
                }
                if let Some(vid) = victim {
                    let v_inode = self.load_inode(vid)?;
                    if target_inode.mode == FileType::Directory
                        && v_inode.mode != FileType::Directory
                    {
                        return Err(io_invalid_input("Cannot overwrite file with directory"));
                    }
                    if target_inode.mode != FileType::Directory
                        && v_inode.mode == FileType::Directory
                    {
                        return Err(io_invalid_input("Cannot overwrite directory with file"));
                    }
                    if v_inode.mode == FileType::Directory && !self.is_dir_empty(vid, &v_inode)? {
                        return Err(io_invalid_input("Destination directory not empty"));
                    }
                }
                if target_inode.mode == FileType::Directory
                    && self.has_dir_cycle(target_id, new_parent_id)?
                {
                    return Err(io_invalid_input(
                        "Cannot move a directory into itself or its subdirectory",
                    ));
                }

                let mut delta = OpDelta::default();
                let (src_blk, src_bytes) =
                    self.dir_remove(old_parent_id, &sp_inode, &stored_src)?;
                delta.dir_blocks.push((src_blk, src_bytes));

                let same_parent = old_parent_id == new_parent_id;
                let mut dst_parent_ref = if same_parent { sp_inode } else { dp_inode };

                if let Some(vid) = victim {
                    let (vb, vbytes) =
                        self.dir_remove(new_parent_id, &dst_parent_ref, &stored_dst)?;
                    delta.dir_blocks.push((vb, vbytes));
                    let v_inode = self.load_inode(vid)?;
                    let freed = self.collect_freed_blocks_for_inode(vid, &v_inode)?;
                    let zeroed = Inode::new(FileType::File);
                    self.freed_inodes.insert(vid);
                    self.dir_names.remove(&vid);
                    self.inodes.insert(vid, zeroed);
                    delta.ib_changes.push((vid, false));
                    delta.inodes.push((vid, zeroed));
                    for b in freed {
                        delta.db_changes.push((b, false));
                    }
                }

                let plan =
                    self.dir_insert(new_parent_id, &mut dst_parent_ref, target_id, &stored_dst)?;
                for b in plan.newly_allocated {
                    delta.db_changes.push((b, true));
                }
                delta.dir_blocks.extend(plan.indirect_writes);
                delta
                    .dir_blocks
                    .push((plan.dir_blk_phys, plan.dir_blk_bytes));

                let now = now_unix_secs();
                if same_parent {
                    sp_inode = dst_parent_ref;
                    sp_inode.modified_at = now;
                    sp_inode.generation = sp_inode.generation.wrapping_add(1).max(1);
                    self.inodes.insert(old_parent_id, sp_inode);
                    self.modified_dirs.insert(old_parent_id);
                    delta.inodes.push((old_parent_id, sp_inode));
                } else {
                    sp_inode.modified_at = now;
                    sp_inode.generation = sp_inode.generation.wrapping_add(1).max(1);
                    dp_inode = dst_parent_ref;
                    dp_inode.modified_at = now;
                    dp_inode.generation = dp_inode.generation.wrapping_add(1).max(1);
                    self.inodes.insert(old_parent_id, sp_inode);
                    self.inodes.insert(new_parent_id, dp_inode);
                    self.modified_dirs.insert(old_parent_id);
                    self.modified_dirs.insert(new_parent_id);
                    delta.inodes.push((old_parent_id, sp_inode));
                    delta.inodes.push((new_parent_id, dp_inode));
                }

                self.op_deltas.push(delta);
                Ok(None)
            }
        }
    }
}

fn wire_block_pointers_in_memory(
    inode: &mut Inode,
    data_phys: &[u64],
    ind_pool: &mut Vec<u64>,
    indirect_bufs: &mut Vec<(u64, [u8; BLOCK_SIZE])>,
    ppb: usize,
    metadata_crc: bool,
) -> Result<(), DiskManagerError> {
    let take_ind = |pool: &mut Vec<u64>| -> Result<u64, DiskManagerError> {
        pool.pop()
            .ok_or(DiskManagerError::Allocator(AllocatorError::NoSpace))
    };
    let push_ind = |blk: u64,
                    buf: &mut [u8; BLOCK_SIZE],
                    out: &mut Vec<(u64, [u8; BLOCK_SIZE])>| {
        if metadata_crc {
            seal_indirect_block(buf);
        }
        out.push((blk, *buf));
    };

    let n = data_phys.len();
    for (i, &p) in data_phys.iter().take(DIRECT_BLOCKS).enumerate() {
        inode.blocks[i] = p;
    }
    if n <= DIRECT_BLOCKS {
        return Ok(());
    }

    let mut rem = &data_phys[DIRECT_BLOCKS..];
    let sib = take_ind(ind_pool)?;
    let mut sib_buf = [0u8; BLOCK_SIZE];
    let s_take = rem.len().min(ppb);
    for (i, &p) in rem[..s_take].iter().enumerate() {
        sib_buf[i * 8..i * 8 + 8].copy_from_slice(&p.to_le_bytes());
    }
    push_ind(sib, &mut sib_buf, indirect_bufs);
    inode.blocks[10] = sib;
    rem = &rem[s_take..];
    if rem.is_empty() {
        return Ok(());
    }

    let dib = take_ind(ind_pool)?;
    let mut dib_buf = [0u8; BLOCK_SIZE];
    let mut d_slot = 0usize;
    while !rem.is_empty() && d_slot < ppb {
        let l2 = take_ind(ind_pool)?;
        let mut l2_buf = [0u8; BLOCK_SIZE];
        let take = rem.len().min(ppb);
        for (i, &p) in rem[..take].iter().enumerate() {
            l2_buf[i * 8..i * 8 + 8].copy_from_slice(&p.to_le_bytes());
        }
        push_ind(l2, &mut l2_buf, indirect_bufs);
        dib_buf[d_slot * 8..d_slot * 8 + 8].copy_from_slice(&l2.to_le_bytes());
        d_slot += 1;
        rem = &rem[take..];
    }
    push_ind(dib, &mut dib_buf, indirect_bufs);
    inode.blocks[11] = dib;
    if rem.is_empty() {
        return Ok(());
    }

    let tib = take_ind(ind_pool)?;
    let mut tib_buf = [0u8; BLOCK_SIZE];
    let mut t_slot = 0usize;
    while !rem.is_empty() && t_slot < ppb {
        let l1 = take_ind(ind_pool)?;
        let mut l1_buf = [0u8; BLOCK_SIZE];
        let mut l1_slot = 0usize;
        while !rem.is_empty() && l1_slot < ppb {
            let l2 = take_ind(ind_pool)?;
            let mut l2_buf = [0u8; BLOCK_SIZE];
            let take = rem.len().min(ppb);
            for (i, &p) in rem[..take].iter().enumerate() {
                l2_buf[i * 8..i * 8 + 8].copy_from_slice(&p.to_le_bytes());
            }
            push_ind(l2, &mut l2_buf, indirect_bufs);
            l1_buf[l1_slot * 8..l1_slot * 8 + 8].copy_from_slice(&l2.to_le_bytes());
            l1_slot += 1;
            rem = &rem[take..];
        }
        push_ind(l1, &mut l1_buf, indirect_bufs);
        tib_buf[t_slot * 8..t_slot * 8 + 8].copy_from_slice(&l1.to_le_bytes());
        t_slot += 1;
    }
    push_ind(tib, &mut tib_buf, indirect_bufs);
    inode.triple_indirect = tib;
    if !rem.is_empty() {
        return Err(io_invalid_input(
            "File exceeds maximum inode addressing capacity",
        ));
    }
    Ok(())
}

// -----------------------------------------------------------------------------
// Phase C: Coalesced, chunked WAL v2 commit
// -----------------------------------------------------------------------------

#[derive(Default)]
struct WalChunk {
    dir_blocks: BTreeMap<u64, [u8; BLOCK_SIZE]>,
    inodes: BTreeMap<u64, Inode>,
    ib_ops: BTreeMap<u64, bool>,
    db_ops: BTreeMap<u64, bool>,
}

impl WalChunk {
    #[inline]
    fn is_empty(&self) -> bool {
        self.dir_blocks.is_empty()
            && self.inodes.is_empty()
            && self.ib_ops.is_empty()
            && self.db_ops.is_empty()
    }

    fn estimated_merged_bytes(&self, delta: &OpDelta) -> usize {
        let dir_count = self.dir_blocks.len() + delta.dir_blocks.len();
        let inode_count = self.inodes.len() + delta.inodes.len();
        let bm_count =
            self.ib_ops.len() + self.db_ops.len() + delta.ib_changes.len() + delta.db_changes.len();
        dir_count * (BLOCK_SIZE + 24) + inode_count * (INODE_SLOT_SIZE + 20) + bm_count * 20 + 128
    }

    fn merge(&mut self, delta: OpDelta) {
        for (blk, bytes) in delta.dir_blocks {
            self.dir_blocks.insert(blk, bytes);
        }
        for (id, inode) in delta.inodes {
            self.inodes.insert(id, inode);
        }
        for (id, alloc) in delta.ib_changes {
            self.ib_ops.insert(id, alloc);
        }
        for (blk, alloc) in delta.db_changes {
            self.db_ops.insert(blk, alloc);
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn flush_wal_chunk(
    inner: &SharedVolumeInner,
    file: &File,
    sb: &SuperBlock,
    hints: &mut crate::shared_volume::AllocHints,
    disk_ib: &mut [u8],
    disk_db: &mut [u8],
    chunk: &mut WalChunk,
) -> Result<(), DiskManagerError> {
    let mut ops = Vec::with_capacity(
        chunk.dir_blocks.len() + chunk.inodes.len() + chunk.ib_ops.len() + chunk.db_ops.len(),
    );

    for (&id, &allocated) in &chunk.ib_ops {
        if allocated {
            ops.push(MetadataOp::SetInodeBitmap {
                inode_id: id,
                allocated: true,
            });
        }
        set_bitmap_bit(disk_ib, id as usize, allocated);
    }
    for (&blk, &allocated) in &chunk.db_ops {
        if allocated {
            ops.push(MetadataOp::SetDataBitmap {
                block_id: blk,
                allocated: true,
            });
        }
        if SharedVolumeInner::is_data_block(sb, blk) {
            set_bitmap_bit(disk_db, (blk - sb.data_block_start) as usize, allocated);
        }
    }
    for (&blk, bytes) in &chunk.dir_blocks {
        ops.push(MetadataOp::WriteBlockSlice {
            block_id: blk,
            offset: 0,
            data: bytes.to_vec(),
        });
    }
    for (&id, inode) in &chunk.inodes {
        ops.push(MetadataOp::WriteInode {
            inode_id: id,
            inode_bytes: Box::new(encode_v2(inode)),
        });
    }
    for (&id, &allocated) in &chunk.ib_ops {
        if !allocated {
            ops.push(MetadataOp::SetInodeBitmap {
                inode_id: id,
                allocated: false,
            });
        }
    }
    for (&blk, &allocated) in &chunk.db_ops {
        if !allocated {
            ops.push(MetadataOp::SetDataBitmap {
                block_id: blk,
                allocated: false,
            });
        }
    }

    let ib_dirty = !chunk.ib_ops.is_empty();
    let db_dirty = !chunk.db_ops.is_empty();
    let ib_off = sb.inode_bitmap_block * BLOCK_SIZE as u64;
    let db_off = sb.data_bitmap_block * BLOCK_SIZE as u64;

    inner.flush_wal_and_checkpoint(
        file,
        sb,
        hints,
        &ops,
        || {
            for (&blk, bytes) in &chunk.dir_blocks {
                file_write_all_at(file, blk * BLOCK_SIZE as u64, bytes)?;
            }
            for (&id, inode) in &chunk.inodes {
                inner.write_inode_direct(file, sb, id, inode)?;
            }
            if ib_dirty {
                file_write_all_at(file, ib_off, disk_ib)?;
            }
            if db_dirty {
                file_write_all_at(file, db_off, disk_db)?;
            }
            Ok(())
        },
    )?;

    chunk.dir_blocks.clear();
    chunk.inodes.clear();
    chunk.ib_ops.clear();
    chunk.db_ops.clear();
    Ok(())
}
