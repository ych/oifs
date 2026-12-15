//! Explicit multi-operation write batch (`WriteBatch`) for `DiskManager`.
//!
//! Coalesces multiple `CreateFileWithData`, `Mkdir`, `Delete`, and `Rename` operations into:
//! - One or a small number of chunked WAL transactions (capped at [`BATCH_WAL_BUDGET`] per
//!   commit so large batches safely span multiple transactions without overflowing the
//!   128 KiB circular WAL ring); or
//! - A single exclusive write lock acquisition with one coalesced range-sync pass on
//!   non-journaled images.

use super::*;
use crate::directory::{
    DirectoryEntry, find_insert_offset_in_block, hash_filename, remove_entry_in_block_bytes,
};
use crate::inode::{CHUNK_SIZE_64K, ChunkEntry, FileType, INODE_FLAG_SEEKABLE_64K};
use crate::journal::{
    AllocSim, MetadataOp, push_data_bitmap_op, sim_get_or_alloc_block,
    sim_set_logical_chunk_entry, stage_payload_write,
};
use std::collections::BTreeMap;

/// Target metadata byte budget per WAL commit chunk (leaves generous headroom below the
/// 128 KiB journal ring capacity even after worst-case coalesced header/slice expansion).
const BATCH_WAL_BUDGET: usize = 96 * 1024;

/// A single namespace/data mutation staged in a [`WriteBatch`].
#[derive(Debug, Clone)]
pub enum BatchOp {
    /// Create a regular file in `parent_inode_id` and write its initial payload.
    CreateFileWithData {
        parent_inode_id: u64,
        name: String,
        data: Vec<u8>,
        compression_mode: CompressionMode,
        filter_config: crate::filters::FilterConfig,
    },
    /// Create a sub-directory inside `parent_inode_id`.
    Mkdir { parent_inode_id: u64, name: String },
    /// Remove a file or empty directory from `parent_inode_id`.
    Delete { parent_inode_id: u64, name: String },
    /// Atomically rename or move an entry between directories (supporting POSIX overwrite).
    Rename {
        old_parent_inode_id: u64,
        old_name: String,
        new_parent_inode_id: u64,
        new_name: String,
    },
}

/// Summary statistics returned by [`WriteBatch::commit`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BatchCommitResult {
    /// Inode IDs allocated for `CreateFileWithData` and `Mkdir` ops, in batch order.
    pub created_inodes: Vec<u64>,
    /// Total number of operations executed from the batch.
    pub ops_executed: usize,
    /// Number of WAL transactions committed (`0` when journaling is disabled).
    pub wal_transactions: usize,
}

/// Builder for batching multiple filesystem mutations before committing.
pub struct WriteBatch<'a> {
    dm: &'a DiskManager,
    ops: Vec<BatchOp>,
}

impl DiskManager {
    /// Begins a new explicit multi-operation write batch against this mount.
    pub fn begin_write_batch(&self) -> WriteBatch<'_> {
        WriteBatch {
            dm: self,
            ops: Vec::new(),
        }
    }
}

impl<'a> WriteBatch<'a> {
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
            crate::filters::FilterConfig::none(),
        )
    }

    /// Queues a `CreateFileWithData` operation with explicit pre-compression filters.
    pub fn create_file_with_data_with_filters(
        &mut self,
        parent_inode_id: u64,
        name: impl Into<String>,
        data: impl Into<Vec<u8>>,
        compression_mode: CompressionMode,
        filter_config: crate::filters::FilterConfig,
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

    /// Queues a POSIX `Rename` operation.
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
    pub fn len(&self) -> usize {
        self.ops.len()
    }

    /// Returns `true` if no operations are currently queued.
    pub fn is_empty(&self) -> bool {
        self.ops.is_empty()
    }

    /// Executes and durably commits all queued operations.
    ///
    /// - Rejects read-only mounts with [`DiskManagerError::ReadOnly`].
    /// - Performs CPU-bound pre-compression completely outside write locks.
    /// - Validates every operation cleanly before committing any transaction, guaranteeing
    ///   zero partial commits on logical errors (missing target, collision, non-empty dir,
    ///   directory cycle, type mismatch).
    pub fn commit(self) -> Result<BatchCommitResult, DiskManagerError> {
        if self.dm.is_read_only() {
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

        // Validate basic syntactic filenames before acquiring locks or compressing payloads.
        for op in &self.ops {
            match op {
                BatchOp::CreateFileWithData { name, .. }
                | BatchOp::Mkdir { name, .. }
                | BatchOp::Delete { name, .. } => validate_filename_arg(name)?,
                BatchOp::Rename {
                    old_name, new_name, ..
                } => {
                    validate_filename_arg(old_name)?;
                    validate_filename_arg(new_name)?;
                }
            }
        }

        // --- STAGE 1 + STAGE 2: Lock-Free Compression ---
        let (dicts, has_encryption) = {
            let guard = self.dm.inner.read().unwrap();
            guard.ensure_writable()?;
            (
                Arc::clone(&guard.zstd_dicts),
                guard.encryption_key.is_some(),
            )
        };

        let mut prepared_ops = Vec::with_capacity(self.ops.len());
        let mut est_data_blocks: u64 = 0;
        let mut est_new_inodes: u64 = 0;
        for op in self.ops {
            let prep = prepare_op_stage2(op, &dicts, has_encryption)?;
            match &prep {
                PreparedBatchOp::CreateFileWithData { payload, .. } => {
                    est_new_inodes += 1;
                    let pay_blks = match payload {
                        PreparedPayload::Standard { bytes, .. } => {
                            (bytes.len() + 16).div_ceil(BLOCK_SIZE) as u64
                        }
                        PreparedPayload::Seekable { orig_data, chunks } => {
                            if orig_data.is_empty() {
                                0
                            } else {
                                (orig_data.len() + chunks.len() * 64).div_ceil(BLOCK_SIZE) as u64
                            }
                        }
                    };
                    est_data_blocks += pay_blks + pay_blks.div_ceil(512) + 2;
                }
                PreparedBatchOp::Mkdir { .. } => {
                    est_new_inodes += 1;
                    est_data_blocks += 2;
                }
                PreparedBatchOp::Rename { .. } => {
                    est_data_blocks += 2;
                }
                PreparedBatchOp::Delete { .. } => {}
            }
            prepared_ops.push(prep);
        }

        if est_data_blocks > 0 || est_new_inodes > 0 {
            self.dm
                .ensure_capacity_for(est_data_blocks + 4, est_new_inodes)?;
        }

        // --- STAGE 3: Exclusive Write Lock, Atomic Pre-Validation, & Commit ---
        let mut guard = self.dm.inner.write().unwrap();
        guard.ensure_writable()?;

        validate_batch_semantics(&guard, &mut prepared_ops)?;

        let (created_inodes, wal_transactions) = if guard.superblock.has_journal_layout() {
            let overlay = JournalBatchOverlay::new(&guard)?;
            execute_batch_with(&mut guard, prepared_ops, overlay)?
        } else {
            let track_ranges = guard.durability_mode().is_range_based();
            execute_batch_with(
                &mut guard,
                prepared_ops,
                InPlaceBatchState::new(track_ranges),
            )?
        };

        drop(guard);
        self.dm.maybe_drain_async_ranges();
        Ok(BatchCommitResult {
            created_inodes,
            ops_executed,
            wal_transactions,
        })
    }
}

enum PreparedSeekableChunk {
    /// Compressed chunk bytes (encryption deferred until real `inode_id` is allocated).
    Compressed(Vec<u8>),
    /// Uncompressed slice range `[start..start + valid_len)` within `BatchOp` original `data`.
    Raw { start: usize, valid_len: usize },
}

enum PreparedPayload {
    Standard {
        bytes: Vec<u8>,
        is_compressed: bool,
        orig_len: u64,
        filter_config: crate::filters::FilterConfig,
    },
    Seekable {
        orig_data: Vec<u8>,
        chunks: Vec<PreparedSeekableChunk>,
    },
}

enum PreparedBatchOp {
    CreateFileWithData {
        parent_inode_id: u64,
        name: String,
        stored_name: String,
        stored_hash: u64,
        payload: PreparedPayload,
    },
    Mkdir {
        parent_inode_id: u64,
        name: String,
        stored_name: String,
        stored_hash: u64,
    },
    Delete {
        parent_inode_id: u64,
        name: String,
        stored_name: String,
        stored_hash: u64,
    },
    Rename {
        old_parent_inode_id: u64,
        old_name: String,
        old_stored_name: String,
        old_stored_hash: u64,
        new_parent_inode_id: u64,
        new_name: String,
        new_stored_name: String,
        new_stored_hash: u64,
    },
}

fn prepare_op_stage2(
    op: BatchOp,
    dicts: &crate::zstd_pool::ZstdDictRegistry,
    has_encryption: bool,
) -> Result<PreparedBatchOp, DiskManagerError> {
    match op {
        BatchOp::CreateFileWithData {
            parent_inode_id,
            name,
            data,
            compression_mode,
            filter_config,
        } => {
            if let CompressionMode::Seekable { level, .. } = compression_mode {
                let eff_level = if level <= 0 { 1 } else { level };
                let cdict = dicts.default_cdict(eff_level);
                let total_chunks = if data.is_empty() {
                    0
                } else {
                    data.len().div_ceil(CHUNK_SIZE_64K)
                };
                let chunks = if total_chunks > 1 {
                    let sync_slots = SyncSlots::new(total_chunks);
                    let data_ref = &data;
                    let cd_ref = cdict.as_deref();
                    crate::zstd_pool::par_for_index(total_chunks, |c_idx| {
                        let start = c_idx * CHUNK_SIZE_64K;
                        let valid_len = (data_ref.len() - start).min(CHUNK_SIZE_64K);
                        let res = prepare_single_seekable_stage2(
                            &data_ref[start..start + valid_len],
                            start,
                            valid_len,
                            eff_level,
                            cd_ref,
                            has_encryption,
                        );
                        // SAFETY: index `c_idx` is exclusively written by this invocation.
                        unsafe {
                            sync_slots.set(c_idx, res);
                        }
                    });
                    sync_slots
                        .into_vec("every chunk slot populated")
                        .into_iter()
                        .collect::<Result<Vec<_>, _>>()?
                } else if total_chunks == 1 {
                    let valid_len = data.len();
                    vec![prepare_single_seekable_stage2(
                        &data,
                        0,
                        valid_len,
                        eff_level,
                        cdict.as_deref(),
                        has_encryption,
                    )?]
                } else {
                    Vec::new()
                };

                Ok(PreparedBatchOp::CreateFileWithData {
                    parent_inode_id,
                    name,
                    stored_name: String::new(),
                    stored_hash: 0,
                    payload: PreparedPayload::Seekable {
                        orig_data: data,
                        chunks,
                    },
                })
            } else {
                let cdict = DiskManager::resolve_default_cdict(dicts, compression_mode);
                let orig_len = data.len() as u64;
                let prep = DiskManager::build_full_overwrite_buffer_pure_with_dict(
                    &data,
                    compression_mode,
                    &filter_config,
                    None,
                    &[],
                    cdict.as_deref(),
                )?;
                let is_compressed = prep.is_compressed;
                let bytes = match prep.buffer {
                    std::borrow::Cow::Owned(v) => v,
                    std::borrow::Cow::Borrowed(_) => data,
                };
                Ok(PreparedBatchOp::CreateFileWithData {
                    parent_inode_id,
                    name,
                    stored_name: String::new(),
                    stored_hash: 0,
                    payload: PreparedPayload::Standard {
                        bytes,
                        is_compressed,
                        orig_len,
                        filter_config,
                    },
                })
            }
        }
        BatchOp::Mkdir {
            parent_inode_id,
            name,
        } => Ok(PreparedBatchOp::Mkdir {
            parent_inode_id,
            name,
            stored_name: String::new(),
            stored_hash: 0,
        }),
        BatchOp::Delete {
            parent_inode_id,
            name,
        } => Ok(PreparedBatchOp::Delete {
            parent_inode_id,
            name,
            stored_name: String::new(),
            stored_hash: 0,
        }),
        BatchOp::Rename {
            old_parent_inode_id,
            old_name,
            new_parent_inode_id,
            new_name,
        } => Ok(PreparedBatchOp::Rename {
            old_parent_inode_id,
            old_name,
            old_stored_name: String::new(),
            old_stored_hash: 0,
            new_parent_inode_id,
            new_name,
            new_stored_name: String::new(),
            new_stored_hash: 0,
        }),
    }
}

fn prepare_single_seekable_stage2(
    slice: &[u8],
    start: usize,
    valid_len: usize,
    level: i32,
    cdict: Option<&zstd::zstd_safe::CDict<'_>>,
    has_encryption: bool,
) -> Result<PreparedSeekableChunk, DiskManagerError> {
    let compressed = if let Some(cd) = cdict {
        crate::zstd_pool::compress_frame_with_cdict(slice, cd).map_err(DiskManagerError::Io)?
    } else {
        crate::zstd_pool::compress_frame(slice, level).map_err(DiskManagerError::Io)?
    };
    let fits = if has_encryption {
        let total_enc_len = 24 + compressed.len() + 16;
        total_enc_len < valid_len && total_enc_len <= 65535
    } else {
        compressed.len() < valid_len && compressed.len() < 65536
    };
    if fits {
        Ok(PreparedSeekableChunk::Compressed(compressed))
    } else {
        Ok(PreparedSeekableChunk::Raw { start, valid_len })
    }
}

// ---------------------------------------------------------------------------
// Pre-Validation Pass (Atomic All-or-Nothing Logical Checks)
// ---------------------------------------------------------------------------

struct SimDirState {
    is_synthetic_dir: bool,
    dir_inode: Option<Inode>,
    /// Uncommitted entries created or moved into this directory during the batch.
    added: FxHashMap<String, (u64, FileType)>,
    /// Entry names removed or moved out of this directory during the batch.
    removed: FxHashSet<String>,
    /// Lazy per-name lookup memo backed by `DiskManager::dir_lookup`.
    lookup_cache: FxHashMap<String, Option<(u64, FileType)>>,
}

impl SimDirState {
    fn synthetic() -> Self {
        Self {
            is_synthetic_dir: true,
            dir_inode: None,
            added: FxHashMap::default(),
            removed: FxHashSet::default(),
            lookup_cache: FxHashMap::default(),
        }
    }

    fn from_disk(dir_inode: Inode) -> Self {
        Self {
            is_synthetic_dir: false,
            dir_inode: Some(dir_inode),
            added: FxHashMap::default(),
            removed: FxHashSet::default(),
            lookup_cache: FxHashMap::default(),
        }
    }
}

struct SimNamespace<'a> {
    guard: &'a DiskManagerInner,
    dirs: FxHashMap<u64, SimDirState>,
    deleted_inodes: FxHashSet<u64>,
    parent_override: FxHashMap<u64, u64>,
    next_synth_id: u64,
}

impl<'a> SimNamespace<'a> {
    fn new(guard: &'a DiskManagerInner) -> Self {
        Self {
            guard,
            dirs: FxHashMap::default(),
            deleted_inodes: FxHashSet::default(),
            parent_override: FxHashMap::default(),
            next_synth_id: u64::MAX - 1,
        }
    }

    fn alloc_synth_id(&mut self) -> u64 {
        let id = self.next_synth_id;
        self.next_synth_id -= 1;
        id
    }

    fn is_synthetic(inode_id: u64) -> bool {
        inode_id > u64::MAX / 2
    }

    fn ensure_dir_valid(&mut self, dir_id: u64) -> Result<(), DiskManagerError> {
        if self.deleted_inodes.contains(&dir_id) {
            return Err(DiskManagerError::Io(std::io::Error::new(
                std::io::ErrorKind::NotFound,
                "Directory not found",
            )));
        }
        if self.dirs.contains_key(&dir_id) {
            return Ok(());
        }
        if Self::is_synthetic(dir_id) {
            return Err(DiskManagerError::Io(std::io::Error::other(
                "Not a directory",
            )));
        }
        if !self.guard.is_inode_allocated(dir_id) {
            return Err(DiskManagerError::Io(std::io::Error::new(
                std::io::ErrorKind::NotFound,
                "Directory not found",
            )));
        }
        let dir_inode = DiskManager::read_inode_internal(self.guard, dir_id)?;
        if dir_inode.mode != FileType::Directory {
            return Err(DiskManagerError::Io(std::io::Error::other(
                "Not a directory",
            )));
        }
        self.dirs.insert(dir_id, SimDirState::from_disk(dir_inode));
        Ok(())
    }

    fn lookup_entry(
        &mut self,
        dir_id: u64,
        name: &str,
    ) -> Result<Option<(u64, FileType)>, DiskManagerError> {
        self.ensure_dir_valid(dir_id)?;
        {
            let st = &self.dirs[&dir_id];
            if let Some(&v) = st.added.get(name) {
                return Ok(Some(v));
            }
            if st.removed.contains(name) || st.is_synthetic_dir {
                return Ok(None);
            }
            if let Some(&cached) = st.lookup_cache.get(name) {
                return Ok(cached);
            }
        }
        let found = match DiskManager::dir_lookup(self.guard, dir_id, name)? {
            Some(child_id) => match DiskManager::read_inode_internal(self.guard, child_id) {
                Ok(child_inode) => Some((child_id, child_inode.mode)),
                Err(_) => None,
            },
            None => None,
        };
        if let Some(st) = self.dirs.get_mut(&dir_id) {
            st.lookup_cache.insert(name.to_string(), found);
        }
        Ok(found)
    }

    fn insert_entry(&mut self, dir_id: u64, name: String, inode_id: u64, mode: FileType) {
        if let Some(st) = self.dirs.get_mut(&dir_id) {
            st.removed.remove(&name);
            st.added.insert(name, (inode_id, mode));
        }
    }

    fn remove_entry(&mut self, dir_id: u64, name: &str) {
        if let Some(st) = self.dirs.get_mut(&dir_id) {
            st.added.remove(name);
            st.removed.insert(name.to_string());
        }
    }

    fn is_dir_empty_sim(&mut self, dir_id: u64) -> Result<bool, DiskManagerError> {
        self.ensure_dir_valid(dir_id)?;
        let (has_added, is_synth, no_removed, dir_inode_opt) = {
            let st = &self.dirs[&dir_id];
            (
                !st.added.is_empty(),
                st.is_synthetic_dir,
                st.removed.is_empty(),
                st.dir_inode.as_ref().cloned(),
            )
        };
        if has_added {
            return Ok(false);
        }
        if is_synth {
            return Ok(true);
        }
        if no_removed {
            return DiskManager::is_dir_empty(self.guard, dir_inode_opt.as_ref().unwrap());
        }
        let list = DiskManager::list_dir_with_guard(self.guard, dir_id)?;
        let st = &self.dirs[&dir_id];
        Ok(!list.into_iter().any(|e| !st.removed.contains(&e.name)))
    }

    fn check_cycle(&self, src_dir_id: u64, new_parent_id: u64) -> Result<bool, DiskManagerError> {
        if src_dir_id == new_parent_id {
            return Ok(true);
        }
        // Walk simulated parent overrides first if `new_parent_id` or its ancestors were
        // created/moved inside this batch.
        let mut cur = new_parent_id;
        let mut seen = FxHashSet::default();
        while seen.insert(cur) {
            if cur == src_dir_id {
                return Ok(true);
            }
            if let Some(&p) = self.parent_override.get(&cur) {
                cur = p;
                continue;
            }
            if Self::is_synthetic(cur) || Self::is_synthetic(src_dir_id) {
                return Ok(false);
            }
            return DiskManager::is_ancestor_dir(self.guard, src_dir_id, cur);
        }
        Ok(false)
    }
}

fn validate_batch_semantics(
    guard: &DiskManagerInner,
    ops: &mut [PreparedBatchOp],
) -> Result<(), DiskManagerError> {
    let mut sim = SimNamespace::new(guard);
    let mut delta_inodes: i64 = 0;

    for op in ops.iter_mut() {
        match op {
            PreparedBatchOp::CreateFileWithData {
                parent_inode_id,
                name,
                stored_name,
                stored_hash,
                ..
            } => {
                if sim.lookup_entry(*parent_inode_id, name)?.is_some() {
                    return Err(DiskManagerError::Io(std::io::Error::new(
                        std::io::ErrorKind::AlreadyExists,
                        format!("File '{}' already exists", name),
                    )));
                }
                let stored =
                    DiskManager::stored_filename(guard, *parent_inode_id, name)?.into_owned();
                validate_filename_arg(&stored)?;
                *stored_hash = hash_filename(&stored);
                *stored_name = stored;
                let sid = sim.alloc_synth_id();
                sim.insert_entry(*parent_inode_id, name.clone(), sid, FileType::File);
                sim.parent_override.insert(sid, *parent_inode_id);
                delta_inodes += 1;
            }
            PreparedBatchOp::Mkdir {
                parent_inode_id,
                name,
                stored_name,
                stored_hash,
            } => {
                if sim.lookup_entry(*parent_inode_id, name)?.is_some() {
                    return Err(DiskManagerError::Io(std::io::Error::new(
                        std::io::ErrorKind::AlreadyExists,
                        format!("File '{}' already exists", name),
                    )));
                }
                let stored =
                    DiskManager::stored_filename(guard, *parent_inode_id, name)?.into_owned();
                validate_filename_arg(&stored)?;
                *stored_hash = hash_filename(&stored);
                *stored_name = stored;
                let sid = sim.alloc_synth_id();
                sim.insert_entry(*parent_inode_id, name.clone(), sid, FileType::Directory);
                sim.dirs.insert(sid, SimDirState::synthetic());
                sim.parent_override.insert(sid, *parent_inode_id);
                delta_inodes += 1;
            }
            PreparedBatchOp::Delete {
                parent_inode_id,
                name,
                stored_name,
                stored_hash,
            } => {
                let Some((target_id, mode)) = sim.lookup_entry(*parent_inode_id, name)? else {
                    return Err(DiskManagerError::Io(std::io::Error::new(
                        std::io::ErrorKind::NotFound,
                        "File not found",
                    )));
                };
                if mode == FileType::Directory && !sim.is_dir_empty_sim(target_id)? {
                    return Err(DiskManagerError::Io(std::io::Error::other(
                        "Directory is not empty",
                    )));
                }
                let stored =
                    DiskManager::stored_filename(guard, *parent_inode_id, name)?.into_owned();
                *stored_hash = hash_filename(&stored);
                *stored_name = stored;
                sim.remove_entry(*parent_inode_id, name);
                sim.deleted_inodes.insert(target_id);
                delta_inodes -= 1;
            }
            PreparedBatchOp::Rename {
                old_parent_inode_id,
                old_name,
                old_stored_name,
                old_stored_hash,
                new_parent_inode_id,
                new_name,
                new_stored_name,
                new_stored_hash,
            } => {
                let Some((src_id, src_mode)) = sim.lookup_entry(*old_parent_inode_id, old_name)?
                else {
                    return Err(DiskManagerError::Io(std::io::Error::new(
                        std::io::ErrorKind::NotFound,
                        "File not found",
                    )));
                };
                if *old_parent_inode_id == *new_parent_inode_id && old_name == new_name {
                    continue;
                }
                let old_stored =
                    DiskManager::stored_filename(guard, *old_parent_inode_id, old_name)?
                        .into_owned();
                let new_stored =
                    DiskManager::stored_filename(guard, *new_parent_inode_id, new_name)?
                        .into_owned();
                validate_filename_arg(&new_stored)?;
                *old_stored_hash = hash_filename(&old_stored);
                *old_stored_name = old_stored;
                *new_stored_hash = hash_filename(&new_stored);
                *new_stored_name = new_stored;

                if src_mode == FileType::Directory
                    && sim.check_cycle(src_id, *new_parent_inode_id)?
                {
                    return Err(DiskManagerError::Io(std::io::Error::new(
                        std::io::ErrorKind::InvalidInput,
                        "Cannot move a directory into itself or its subdirectory",
                    )));
                }
                if let Some((dst_id, dst_mode)) =
                    sim.lookup_entry(*new_parent_inode_id, new_name)?
                {
                    if dst_id == src_id {
                        continue;
                    }
                    match (src_mode, dst_mode) {
                        (FileType::Directory, m) if m != FileType::Directory => {
                            return Err(DiskManagerError::Io(std::io::Error::other(
                                "Not a directory",
                            )));
                        }
                        (m, FileType::Directory) if m != FileType::Directory => {
                            return Err(DiskManagerError::Io(std::io::Error::other(
                                "Is a directory",
                            )));
                        }
                        (FileType::Directory, FileType::Directory)
                            if !sim.is_dir_empty_sim(dst_id)? =>
                        {
                            return Err(DiskManagerError::Io(std::io::Error::other(
                                "Directory is not empty",
                            )));
                        }
                        _ => {}
                    }
                    sim.deleted_inodes.insert(dst_id);
                    delta_inodes -= 1;
                }
                sim.remove_entry(*old_parent_inode_id, old_name);
                sim.insert_entry(*new_parent_inode_id, new_name.clone(), src_id, src_mode);
                sim.parent_override.insert(src_id, *new_parent_inode_id);
            }
        }
    }

    // Coarse net inode headroom verification so multi-chunk batches fail up front if full.
    if delta_inodes > 0 {
        let ib_slice = guard
            .inode_bitmap_slice()
            .ok_or_else(|| DiskManagerError::Io(std::io::Error::other("inode bitmap not found")))?;
        let usable = guard.superblock.usable_inode_count() as usize;
        let allocated_cnt =
            crate::bitmap::BitmapRef::new(ib_slice).count_ones_bounded(usable) as usize;
        let free_inodes = usable.saturating_sub(allocated_cnt);
        if (delta_inodes as usize) > free_inodes {
            return Err(DiskManagerError::Allocator(
                crate::allocator::AllocatorError::NoSpace,
            ));
        }
    }

    Ok(())
}

// ---------------------------------------------------------------------------
// Journaled Chunked Execution (`JournalBatchOverlay`)
// ---------------------------------------------------------------------------

struct StagedDirBlock {
    bytes: Vec<u8>,
    dirty_start: usize,
    dirty_end: usize,
}

impl StagedDirBlock {
    #[inline]
    fn clean(bytes: Vec<u8>) -> Self {
        Self {
            bytes,
            dirty_start: BLOCK_SIZE,
            dirty_end: 0,
        }
    }

    #[inline]
    fn full_dirty(bytes: Vec<u8>) -> Self {
        Self {
            bytes,
            dirty_start: 0,
            dirty_end: BLOCK_SIZE,
        }
    }

    #[inline]
    fn encoded_wal_len(&self) -> usize {
        if self.dirty_start >= self.dirty_end {
            0
        } else {
            17 + (self.dirty_end - self.dirty_start)
        }
    }

    #[inline]
    fn mark_dirty(&mut self, start: usize, end: usize) -> usize {
        if start >= end {
            return 0;
        }
        let prev = self.encoded_wal_len();
        if self.dirty_start >= self.dirty_end {
            self.dirty_start = start;
            self.dirty_end = end;
        } else {
            self.dirty_start = self.dirty_start.min(start);
            self.dirty_end = self.dirty_end.max(end);
        }
        self.encoded_wal_len().saturating_sub(prev)
    }
}

struct JournalBatchOverlay {
    sim: AllocSim,
    inodes: FxHashMap<u64, Inode>,
    dir_blocks: BTreeMap<u64, StagedDirBlock>,
    pending_io_run: Option<(u64, Vec<u8>)>,
    ops: Vec<MetadataOp>,
    payload_ranges: Vec<(usize, usize)>,
    freed_inodes: FxHashSet<u64>,
    touched_dirs: FxHashSet<u64>,
    est_wal_bytes: usize,
    wal_transactions: usize,
}

impl JournalBatchOverlay {
    const MAX_COALESCED_IO_RUN_BYTES: usize = 1024 * 1024;

    fn new(guard: &DiskManagerInner) -> Result<Self, DiskManagerError> {
        let sim = AllocSim::new(guard, guard.free_inode_hint, guard.free_block_hint)?;
        Ok(Self {
            sim,
            inodes: FxHashMap::default(),
            dir_blocks: BTreeMap::new(),
            pending_io_run: None,
            ops: Vec::new(),
            payload_ranges: Vec::new(),
            freed_inodes: FxHashSet::default(),
            touched_dirs: FxHashSet::default(),
            est_wal_bytes: 0,
            wal_transactions: 0,
        })
    }

    fn flush_pending_io_run(&mut self, guard: &mut DiskManagerInner) -> Result<(), DiskManagerError> {
        if let Some((abs_off, buf)) = self.pending_io_run.take()
            && !buf.is_empty()
        {
            guard.backing.write_all_at(abs_off, &buf)?;
        }
        Ok(())
    }

    fn read_inode(&self, guard: &DiskManagerInner, id: u64) -> Result<Inode, DiskManagerError> {
        if let Some(inode) = self.inodes.get(&id) {
            return Ok(*inode);
        }
        DiskManager::read_inode_internal(guard, id)
    }

    fn write_inode(&mut self, id: u64, inode: Inode) {
        self.freed_inodes.remove(&id);
        let is_new = !self.inodes.contains_key(&id);
        self.inodes.insert(id, inode);
        if is_new {
            self.est_wal_bytes += 280;
        }
    }

    #[inline]
    fn resolve_block(&self, backing: &ImageBacking, inode: &Inode, blk_idx: usize) -> u64 {
        let ptrs = backing.ptrs_per_block();
        DiskManager::walk_block_path_with(inode, blk_idx, ptrs, |parent, slot| {
            Some(
                self.sim
                    .pointers
                    .get(&(parent, slot))
                    .copied()
                    .unwrap_or_else(|| backing.read_block_ptr(parent, slot)),
            )
        })
        .unwrap_or(0)
    }

    fn load_dir_block_mut(
        &mut self,
        backing: &ImageBacking,
        blk: u64,
    ) -> Result<&mut StagedDirBlock, DiskManagerError> {
        match self.dir_blocks.entry(blk) {
            std::collections::btree_map::Entry::Occupied(e) => Ok(e.into_mut()),
            std::collections::btree_map::Entry::Vacant(e) => {
                let bytes = backing.with_block(blk, |s| s.to_vec()).map_err(|_| {
                    DiskManagerError::Io(std::io::Error::other("Directory block not found"))
                })?;
                if backing.metadata_crc() && !crate::directory::verify_dir_block(&bytes) {
                    return Err(DiskManagerError::Io(std::io::Error::new(
                        std::io::ErrorKind::InvalidData,
                        format!("Directory block {blk} CRC32C checksum mismatch in batch"),
                    )));
                }
                Ok(e.insert(StagedDirBlock::clean(bytes)))
            }
        }
    }

    fn locate_entry(
        &self,
        backing: &ImageBacking,
        dir_inode: &Inode,
        stored_name: &str,
        stored_hash: u64,
    ) -> Result<Option<(u64, u64)>, DiskManagerError> {
        let num_blocks = DiskManager::dir_num_blocks(dir_inode);
        let data_limit = backing.dir_block_data_limit();
        for blk_idx in 0..num_blocks {
            let phys_blk = self.resolve_block(backing, dir_inode, blk_idx);
            if phys_blk == 0 {
                continue;
            }
            if let Some(staged) = self.dir_blocks.get(&phys_blk) {
                if let Some(id) = crate::directory::find_entry_in_block_with_hash(
                    &staged.bytes[..data_limit],
                    stored_name,
                    stored_hash,
                ) {
                    return Ok(Some((id, phys_blk)));
                }
            } else if let Some(id) = backing.with_dir_block(phys_blk, |s| {
                crate::directory::find_entry_in_block_with_hash(s, stored_name, stored_hash)
            })? {
                return Ok(Some((id, phys_blk)));
            }
        }
        Ok(None)
    }

    fn collect_inode_blocks_with_sim(&self, backing: &ImageBacking, inode: &Inode) -> Vec<u64> {
        let mut blks = Vec::new();
        let sim = &self.sim;
        let ptrs_fanout = backing.ptrs_per_block();
        DiskManager::for_each_inode_block_with_reader(
            backing,
            inode,
            |bk, blk_id, max_entries, out| {
                let capped = max_entries.min(ptrs_fanout);
                let n = if sim.fresh_set.contains(&blk_id) {
                    0
                } else {
                    bk.with_indirect_block(blk_id, |slice| {
                        let count = capped.min(slice.len() / 8);
                        for (dst, chunk) in out[..count]
                            .iter_mut()
                            .zip(slice[..count * 8].as_chunks::<8>().0)
                        {
                            *dst = u64::from_le_bytes(*chunk);
                        }
                        count
                    })
                    .unwrap_or(0)
                };
                let count = n.max(if sim.pointers.is_empty() { 0 } else { capped });
                if n < count {
                    out[n..count].fill(0);
                }
                if !sim.pointers.is_empty() {
                    for (slot, item) in out.iter_mut().enumerate().take(count) {
                        if let Some(&v) = sim.pointers.get(&(blk_id, slot)) {
                            *item = v;
                        }
                    }
                }
                count
            },
            |ind_blk| sim.is_data_block(ind_blk),
            |start, count| {
                sim.is_data_block(start)
                    && start
                        .checked_add(count)
                        .is_some_and(|e| e == start || sim.is_data_block(e - 1))
            },
            |blk| blks.push(blk),
        );
        if inode.xattr_block != 0 && sim.is_data_block(inode.xattr_block) {
            blks.push(inode.xattr_block);
        }
        blks
    }

    fn purge_freed_blocks(
        &mut self,
        guard: &DiskManagerInner,
        blocks_to_free: &[u64],
    ) {
        if blocks_to_free.is_empty() {
            return;
        }
        let mut freed_set = FxHashSet::default();
        for &blk in blocks_to_free {
            let _ = self.sim.free_contiguous(&guard.backing, blk, 1);
            push_data_bitmap_op(&mut self.ops, blk, 1, false);
            self.dir_blocks.remove(&blk);
            self.sim.clear_block_pointers(blk);
            freed_set.insert(blk);
        }
        self.ops.retain(|op| {
            !matches!(
                op,
                MetadataOp::WriteBlockSlice { block_id, .. } if freed_set.contains(block_id)
            )
        });
    }

    fn flush_chunk(&mut self, guard: &mut DiskManagerInner) -> Result<(), DiskManagerError> {
        self.flush_pending_io_run(guard)?;
        if self.ops.is_empty() && self.inodes.is_empty() && self.dir_blocks.is_empty() {
            return Ok(());
        }

        let mut ops = std::mem::take(&mut self.ops);
        let dir_blocks = std::mem::take(&mut self.dir_blocks);
        let metadata_crc = guard.backing.metadata_crc();
        for (block_id, mut blk) in dir_blocks {
            if blk.dirty_start < blk.dirty_end {
                if metadata_crc {
                    crate::directory::seal_dir_block(&mut blk.bytes);
                    if blk.dirty_end >= crate::directory::DIR_TRAILER_OFFSET {
                        ops.push(MetadataOp::WriteBlockSlice {
                            block_id,
                            offset: blk.dirty_start as u32,
                            data: blk.bytes[blk.dirty_start..BLOCK_SIZE].to_vec(),
                        });
                    } else {
                        ops.push(MetadataOp::WriteBlockSlice {
                            block_id,
                            offset: blk.dirty_start as u32,
                            data: blk.bytes[blk.dirty_start..blk.dirty_end].to_vec(),
                        });
                        ops.push(MetadataOp::WriteBlockSlice {
                            block_id,
                            offset: crate::directory::DIR_TRAILER_OFFSET as u32,
                            data: blk.bytes[crate::directory::DIR_TRAILER_OFFSET..BLOCK_SIZE]
                                .to_vec(),
                        });
                    }
                } else {
                    ops.push(MetadataOp::WriteBlockSlice {
                        block_id,
                        offset: blk.dirty_start as u32,
                        data: blk.bytes[blk.dirty_start..blk.dirty_end].to_vec(),
                    });
                }
            }
        }
        crate::journal::seal_sim_indirect_blocks(&guard.backing, &mut self.sim, &mut ops)?;

        let updated_inodes = std::mem::take(&mut self.inodes);
        let mut updated_inode_records = Vec::with_capacity(updated_inodes.len());
        let mut sync_inode_ids = Vec::with_capacity(updated_inodes.len());
        for (inode_id, inode) in updated_inodes {
            let img = DiskManager::build_inode_post_image(guard, inode_id, &inode)?;
            ops.push(MetadataOp::WriteInode {
                inode_id,
                inode_bytes: Box::new(img),
            });
            sync_inode_ids.push(inode_id);
            updated_inode_records.push((inode_id, inode));
        }

        let next_free_inode_hint = self.sim.free_inode_hint;
        let next_free_block_hint = self.sim.free_block_hint;
        let freed = std::mem::take(&mut self.freed_inodes);
        let touched_dirs: Vec<u64> = self.touched_dirs.drain().collect();
        let payload_ranges = std::mem::take(&mut self.payload_ranges);

        DiskManager::commit_and_sync_journal_tx(
            guard,
            ops,
            JournalTxSync {
                sync_inode_bitmap: true,
                sync_data_bitmap: true,
                inode_ids: &sync_inode_ids,
                payload_ranges: &payload_ranges,
                flush_strict_payloads: true,
                sync_range_async: true,
                sync_legacy_whole_mmap: true,
            },
            |guard| {
                guard.free_inode_hint = next_free_inode_hint;
                guard.free_block_hint = next_free_block_hint;

                for id in &freed {
                    guard.inode_cache.remove(*id);
                    guard.dir_cache.remove(*id);
                    guard.invalidate_payload_caches(*id);
                    guard.bump_inode_gen(*id);
                }
                for (id, inode) in updated_inode_records {
                    if !freed.contains(&id) {
                        guard.cache_inode(id, inode);
                        guard.invalidate_payload_caches(id);
                        guard.bump_inode_gen(id);
                    }
                }
                for dir_id in touched_dirs {
                    guard.dir_cache.remove(dir_id);
                }
            },
        )?;

        self.wal_transactions += 1;
        self.est_wal_bytes = 0;
        self.sim = AllocSim::new(guard, guard.free_inode_hint, guard.free_block_hint)?;
        Ok(())
    }
}

#[inline]
pub(crate) const fn should_flush_wal_chunk(cur_est: usize, next_est: usize) -> bool {
    cur_est > 0 && cur_est.saturating_add(next_est) > BATCH_WAL_BUDGET
}

#[inline]
pub(crate) const fn estimate_standard_create_wal_bytes(payload_len: usize) -> usize {
    let blks = payload_len.div_ceil(BLOCK_SIZE);
    let bitmap_bytes = blks.div_ceil(8);
    let indirect_blks = blks.saturating_sub(10);
    let leaf_tables = indirect_blks.div_ceil(511);
    let extra_roots = if indirect_blks > 511 {
        1 + indirect_blks.saturating_sub(511).div_ceil(511 * 511)
    } else {
        0
    };
    let indirect_bytes = leaf_tables
        .saturating_add(extra_roots)
        .saturating_mul(BLOCK_SIZE + 64);
    360usize
        .saturating_add(bitmap_bytes)
        .saturating_add(indirect_bytes)
}

#[inline]
pub(crate) const fn estimate_seekable_create_wal_bytes(num_chunks: usize) -> usize {
    360usize.saturating_add(num_chunks.saturating_mul(48))
}

fn estimate_op_wal_bytes(op: &PreparedBatchOp) -> usize {
    match op {
        PreparedBatchOp::CreateFileWithData { payload, .. } => match payload {
            PreparedPayload::Standard { bytes, .. } => {
                estimate_standard_create_wal_bytes(bytes.len())
            }
            PreparedPayload::Seekable { chunks, .. } => {
                estimate_seekable_create_wal_bytes(chunks.len())
            }
        },
        PreparedBatchOp::Mkdir { .. } => 4600,
        PreparedBatchOp::Delete { .. } => 4500,
        PreparedBatchOp::Rename { .. } => 8900,
    }
}

trait BatchBackend {
    fn pre_op(
        &mut self,
        _guard: &mut DiskManagerInner,
        _est_wal_bytes: usize,
    ) -> Result<(), DiskManagerError> {
        Ok(())
    }
    fn read_inode(&self, guard: &DiskManagerInner, id: u64) -> Result<Inode, DiskManagerError>;
    fn write_inode(
        &mut self,
        guard: &mut DiskManagerInner,
        id: u64,
        inode: Inode,
    ) -> Result<(), DiskManagerError>;
    fn alloc_inode(&mut self, guard: &mut DiskManagerInner) -> Result<u64, DiskManagerError>;
    fn free_deleted_inode(
        &mut self,
        guard: &mut DiskManagerInner,
        id: u64,
        blocks: &[u64],
    ) -> Result<(), DiskManagerError>;
    fn alloc_empty_dir_block(
        &mut self,
        guard: &mut DiskManagerInner,
    ) -> Result<u64, DiskManagerError>;
    fn write_standard_payload(
        &mut self,
        guard: &mut DiskManagerInner,
        inode: &mut Inode,
        bytes: &[u8],
    ) -> Result<(), DiskManagerError>;
    #[allow(clippy::too_many_arguments)]
    fn write_seekable_chunk(
        &mut self,
        guard: &mut DiskManagerInner,
        inode: &mut Inode,
        chunk_idx: usize,
        payload: &[u8],
        flag: u8,
        comp_len: u16,
        blocks_needed: usize,
    ) -> Result<(), DiskManagerError>;
    fn locate_entry(
        &self,
        guard: &DiskManagerInner,
        dir_inode: &Inode,
        stored_name: &str,
        stored_hash: u64,
    ) -> Result<Option<(u64, u64)>, DiskManagerError>;
    fn collect_inode_blocks(&self, guard: &DiskManagerInner, inode: &Inode) -> Vec<u64>;
    fn remove_dir_entry(
        &mut self,
        guard: &mut DiskManagerInner,
        phys_blk: u64,
        stored_name: &str,
        stored_hash: u64,
    ) -> Result<(), DiskManagerError>;
    fn resolve_dir_block(&self, guard: &DiskManagerInner, inode: &Inode, blk_idx: usize) -> u64;
    fn is_valid_dir_block(&self, guard: &DiskManagerInner, phys_blk: u64) -> bool;
    fn dir_block_insert_offset(
        &self,
        guard: &DiskManagerInner,
        phys_blk: u64,
    ) -> Result<usize, DiskManagerError>;
    fn splice_dir_entry_in_block(
        &mut self,
        guard: &mut DiskManagerInner,
        phys_blk: u64,
        insert_off: usize,
        entry_bytes: &[u8],
    ) -> Result<(), DiskManagerError>;
    fn append_dir_block_with_entry(
        &mut self,
        guard: &mut DiskManagerInner,
        parent_inode: &mut Inode,
        new_blk_idx: usize,
        entry_bytes: &[u8],
    ) -> Result<(), DiskManagerError>;
    fn touch_dir(&mut self, dir_id: u64);
    fn rollback_unlinked_inode(
        &mut self,
        _guard: &mut DiskManagerInner,
        _inode_id: u64,
        _inode: &Inode,
    ) {
    }
    fn on_error(self, _guard: &mut DiskManagerInner)
    where
        Self: Sized,
    {
    }
    fn finalize(self, guard: &mut DiskManagerInner) -> Result<usize, DiskManagerError>;
}

impl BatchBackend for JournalBatchOverlay {
    fn pre_op(
        &mut self,
        guard: &mut DiskManagerInner,
        est_wal_bytes: usize,
    ) -> Result<(), DiskManagerError> {
        if should_flush_wal_chunk(self.est_wal_bytes, est_wal_bytes) {
            self.flush_chunk(guard)?;
        }
        Ok(())
    }

    fn read_inode(&self, guard: &DiskManagerInner, id: u64) -> Result<Inode, DiskManagerError> {
        JournalBatchOverlay::read_inode(self, guard, id)
    }

    fn write_inode(
        &mut self,
        _guard: &mut DiskManagerInner,
        id: u64,
        inode: Inode,
    ) -> Result<(), DiskManagerError> {
        JournalBatchOverlay::write_inode(self, id, inode);
        Ok(())
    }

    fn alloc_inode(&mut self, _guard: &mut DiskManagerInner) -> Result<u64, DiskManagerError> {
        let id = self.sim.alloc_inode()?;
        self.ops.push(MetadataOp::SetInodeBitmap {
            inode_id: id,
            allocated: true,
        });
        self.est_wal_bytes += 24;
        Ok(id)
    }

    fn free_deleted_inode(
        &mut self,
        guard: &mut DiskManagerInner,
        id: u64,
        blocks: &[u64],
    ) -> Result<(), DiskManagerError> {
        self.sim.free_inode(id)?;
        self.ops.push(MetadataOp::SetInodeBitmap {
            inode_id: id,
            allocated: false,
        });
        self.purge_freed_blocks(guard, blocks);
        self.freed_inodes.insert(id);
        self.inodes.remove(&id);
        self.touched_dirs.insert(id);
        self.est_wal_bytes += 128;
        Ok(())
    }

    fn alloc_empty_dir_block(
        &mut self,
        guard: &mut DiskManagerInner,
    ) -> Result<u64, DiskManagerError> {
        let dir_blk = self.sim.alloc_block(&guard.backing)?;
        push_data_bitmap_op(&mut self.ops, dir_blk, 1, true);
        let mut bytes = vec![0u8; BLOCK_SIZE];
        if guard.backing.metadata_crc() {
            crate::directory::seal_dir_block(&mut bytes);
        }
        self.dir_blocks
            .insert(dir_blk, StagedDirBlock::full_dirty(bytes));
        self.est_wal_bytes += BLOCK_SIZE + 32;
        Ok(dir_blk)
    }

    fn write_standard_payload(
        &mut self,
        guard: &mut DiskManagerInner,
        inode: &mut Inode,
        bytes: &[u8],
    ) -> Result<(), DiskManagerError> {
        if guard.backing.as_mmap_slice().is_none()
            && !bytes.is_empty()
            && bytes.len() <= BLOCK_SIZE
            && inode.blocks[0] == 0
        {
            let phys = self.sim.alloc_block(&guard.backing)?;
            let _ = self.sim.take_unzeroed_fresh(phys);
            inode.blocks[0] = phys;
            let pre_ops = self.ops.len();
            push_data_bitmap_op(&mut self.ops, phys, 1, true);
            self.est_wal_bytes = self.est_wal_bytes.saturating_add(
                self.ops[pre_ops..]
                    .iter()
                    .map(MetadataOp::encoded_size)
                    .sum::<usize>(),
            );
            self.payload_ranges.push(guard.block_byte_range(phys));

            let abs_off = phys.checked_mul(BLOCK_SIZE as u64).ok_or_else(|| {
                DiskManagerError::Io(std::io::Error::other("block offset overflow"))
            })?;
            let can_append = matches!(
                &self.pending_io_run,
                Some((start, run_buf))
                    if start + run_buf.len() as u64 == abs_off
                        && run_buf.len() < Self::MAX_COALESCED_IO_RUN_BYTES
            );
            if can_append {
                if let Some((_, run_buf)) = &mut self.pending_io_run {
                    run_buf.extend_from_slice(bytes);
                    run_buf.resize(run_buf.len() + (BLOCK_SIZE - bytes.len()), 0);
                }
            } else {
                self.flush_pending_io_run(guard)?;
                let mut run_buf = Vec::with_capacity(64 * 1024);
                run_buf.extend_from_slice(bytes);
                run_buf.resize(BLOCK_SIZE, 0);
                self.pending_io_run = Some((abs_off, run_buf));
            }
            return Ok(());
        }

        self.flush_pending_io_run(guard)?;
        let mut used = Vec::new();
        let pre_ops = self.ops.len();
        stage_payload_write(
            guard,
            inode,
            0,
            bytes,
            &mut self.sim,
            &mut self.ops,
            &mut used,
        )?;
        self.est_wal_bytes = self.est_wal_bytes.saturating_add(
            self.ops[pre_ops..]
                .iter()
                .map(MetadataOp::encoded_size)
                .sum::<usize>(),
        );
        for blk in used {
            self.payload_ranges.push(guard.block_byte_range(blk));
        }
        Ok(())
    }

    fn write_seekable_chunk(
        &mut self,
        guard: &mut DiskManagerInner,
        inode: &mut Inode,
        chunk_idx: usize,
        payload: &[u8],
        flag: u8,
        comp_len: u16,
        blocks_needed: usize,
    ) -> Result<(), DiskManagerError> {
        self.flush_pending_io_run(guard)?;
        let pre_ops = self.ops.len();
        let start_blk = self.sim.alloc_contiguous(&guard.backing, blocks_needed)?;
        push_data_bitmap_op(&mut self.ops, start_blk, blocks_needed as u32, true);
        DiskManager::write_chunk_blocks(&mut guard.backing, start_blk, blocks_needed, payload)?;
        for b_off in 0..blocks_needed {
            self.payload_ranges
                .push(guard.block_byte_range(start_blk + b_off as u64));
        }
        let entry = ChunkEntry::new(
            DiskManager::chunk_start_u32(start_blk)?,
            blocks_needed as u8,
            flag,
            comp_len,
        );
        sim_set_logical_chunk_entry(
            &guard.backing,
            inode,
            chunk_idx,
            entry,
            &mut self.sim,
            &mut self.ops,
        )?;
        self.est_wal_bytes = self.est_wal_bytes.saturating_add(
            self.ops[pre_ops..]
                .iter()
                .map(MetadataOp::encoded_size)
                .sum::<usize>(),
        );
        Ok(())
    }

    fn locate_entry(
        &self,
        guard: &DiskManagerInner,
        dir_inode: &Inode,
        stored_name: &str,
        stored_hash: u64,
    ) -> Result<Option<(u64, u64)>, DiskManagerError> {
        JournalBatchOverlay::locate_entry(self, &guard.backing, dir_inode, stored_name, stored_hash)
    }

    fn collect_inode_blocks(&self, guard: &DiskManagerInner, inode: &Inode) -> Vec<u64> {
        self.collect_inode_blocks_with_sim(&guard.backing, inode)
    }

    fn remove_dir_entry(
        &mut self,
        guard: &mut DiskManagerInner,
        phys_blk: u64,
        stored_name: &str,
        stored_hash: u64,
    ) -> Result<(), DiskManagerError> {
        let data_limit = guard.backing.dir_block_data_limit();
        let blk = self.load_dir_block_mut(&guard.backing, phys_blk)?;
        remove_entry_in_block_bytes(&mut blk.bytes[..data_limit], stored_name, stored_hash);
        let delta = blk.mark_dirty(0, data_limit);
        self.est_wal_bytes = self.est_wal_bytes.saturating_add(delta);
        Ok(())
    }

    fn resolve_dir_block(&self, guard: &DiskManagerInner, inode: &Inode, blk_idx: usize) -> u64 {
        self.resolve_block(&guard.backing, inode, blk_idx)
    }

    fn is_valid_dir_block(&self, _guard: &DiskManagerInner, phys_blk: u64) -> bool {
        self.sim.is_data_block(phys_blk)
    }

    fn dir_block_insert_offset(
        &self,
        guard: &DiskManagerInner,
        phys_blk: u64,
    ) -> Result<usize, DiskManagerError> {
        let data_limit = guard.backing.dir_block_data_limit();
        if let Some(staged) = self.dir_blocks.get(&phys_blk) {
            Ok(find_insert_offset_in_block(&staged.bytes[..data_limit]))
        } else {
            Ok(guard
                .backing
                .with_dir_block(phys_blk, find_insert_offset_in_block)?)
        }
    }

    fn splice_dir_entry_in_block(
        &mut self,
        guard: &mut DiskManagerInner,
        phys_blk: u64,
        insert_off: usize,
        entry_bytes: &[u8],
    ) -> Result<(), DiskManagerError> {
        let data_limit = guard.backing.dir_block_data_limit();
        let blk = self.load_dir_block_mut(&guard.backing, phys_blk)?;
        let end = insert_off + entry_bytes.len();
        blk.bytes[insert_off..end].copy_from_slice(entry_bytes);
        let dirty_end = if end < data_limit {
            let z_end = (end + 18).min(data_limit);
            blk.bytes[end..z_end].fill(0);
            z_end
        } else {
            end
        };
        let delta = blk.mark_dirty(insert_off, dirty_end);
        self.est_wal_bytes = self.est_wal_bytes.saturating_add(delta);
        Ok(())
    }

    fn append_dir_block_with_entry(
        &mut self,
        guard: &mut DiskManagerInner,
        parent_inode: &mut Inode,
        new_blk_idx: usize,
        entry_bytes: &[u8],
    ) -> Result<(), DiskManagerError> {
        let pre_len = self.ops.len();
        let phys_blk = sim_get_or_alloc_block(
            &guard.backing,
            parent_inode,
            new_blk_idx,
            &mut self.sim,
            &mut self.ops,
        )?;
        self.est_wal_bytes = self.est_wal_bytes.saturating_add(
            self.ops[pre_len..]
                .iter()
                .map(MetadataOp::encoded_size)
                .sum::<usize>(),
        );
        let mut block_image = vec![0u8; BLOCK_SIZE];
        block_image[..entry_bytes.len()].copy_from_slice(entry_bytes);
        if guard.backing.metadata_crc() {
            crate::directory::seal_dir_block(&mut block_image);
        }
        self.dir_blocks
            .insert(phys_blk, StagedDirBlock::full_dirty(block_image));
        self.est_wal_bytes += BLOCK_SIZE + 17;
        Ok(())
    }

    fn touch_dir(&mut self, dir_id: u64) {
        self.touched_dirs.insert(dir_id);
    }

    fn finalize(mut self, guard: &mut DiskManagerInner) -> Result<usize, DiskManagerError> {
        self.flush_chunk(guard)?;
        Ok(self.wal_transactions)
    }
}

struct InPlaceBatchState {
    dirty_ranges: Vec<(usize, usize)>,
    touched_inode_bm: bool,
    touched_data_bm: bool,
    touched_dirs: FxHashSet<u64>,
    track_ranges: bool,
}

impl InPlaceBatchState {
    fn new(track_ranges: bool) -> Self {
        Self {
            dirty_ranges: Vec::new(),
            touched_inode_bm: false,
            touched_data_bm: false,
            touched_dirs: FxHashSet::default(),
            track_ranges,
        }
    }

    #[inline]
    fn record_block_dirty(&mut self, guard: &DiskManagerInner, blk: u64) {
        if self.track_ranges {
            self.dirty_ranges.push(guard.block_byte_range(blk));
        }
    }
}

impl BatchBackend for InPlaceBatchState {
    fn read_inode(&self, guard: &DiskManagerInner, id: u64) -> Result<Inode, DiskManagerError> {
        DiskManager::read_inode_internal(guard, id)
    }

    fn write_inode(
        &mut self,
        guard: &mut DiskManagerInner,
        id: u64,
        inode: Inode,
    ) -> Result<(), DiskManagerError> {
        DiskManager::write_inode_internal(guard, id, &inode)?;
        if self.track_ranges {
            self.dirty_ranges.push(guard.inode_byte_range(id));
        }
        Ok(())
    }

    fn alloc_inode(&mut self, guard: &mut DiskManagerInner) -> Result<u64, DiskManagerError> {
        let id = DiskManager::allocate_inode_internal(guard)?;
        self.touched_inode_bm = true;
        Ok(id)
    }

    fn free_deleted_inode(
        &mut self,
        guard: &mut DiskManagerInner,
        id: u64,
        blocks: &[u64],
    ) -> Result<(), DiskManagerError> {
        DiskManager::free_inode_internal(guard, id, false)?;
        self.touched_inode_bm = true;
        if !blocks.is_empty() {
            DiskManager::free_data_blocks_internal(guard, blocks, false)?;
            self.touched_data_bm = true;
        }
        guard.inode_cache.remove(id);
        guard.dir_cache.remove(id);
        guard.invalidate_payload_caches(id);
        guard.bump_inode_gen(id);
        self.touched_dirs.insert(id);
        Ok(())
    }

    fn alloc_empty_dir_block(
        &mut self,
        guard: &mut DiskManagerInner,
    ) -> Result<u64, DiskManagerError> {
        let dir_blk = DiskManager::allocate_block_unzeroed(guard)?;
        self.touched_data_bm = true;
        guard.backing.init_empty_dir_block(dir_blk)?;
        self.record_block_dirty(guard, dir_blk);
        Ok(dir_blk)
    }

    fn write_standard_payload(
        &mut self,
        guard: &mut DiskManagerInner,
        inode: &mut Inode,
        bytes: &[u8],
    ) -> Result<(), DiskManagerError> {
        self.touched_data_bm = true;
        let mut touched_blks = if self.track_ranges {
            Some(Vec::new())
        } else {
            None
        };
        DiskManager::write_buffer_at_offset(guard, inode, 0, bytes, touched_blks.as_mut())?;
        if let Some(blks) = touched_blks {
            for blk in blks {
                self.dirty_ranges.push(guard.block_byte_range(blk));
            }
        }
        Ok(())
    }

    fn write_seekable_chunk(
        &mut self,
        guard: &mut DiskManagerInner,
        inode: &mut Inode,
        chunk_idx: usize,
        payload: &[u8],
        flag: u8,
        comp_len: u16,
        blocks_needed: usize,
    ) -> Result<(), DiskManagerError> {
        self.touched_data_bm = true;
        let start_blk = DiskManager::allocate_contiguous_blocks_internal(guard, blocks_needed)?;
        let res = (|| -> Result<(), DiskManagerError> {
            DiskManager::write_chunk_blocks(&mut guard.backing, start_blk, blocks_needed, payload)?;
            if self.track_ranges {
                for off in 0..blocks_needed {
                    self.dirty_ranges
                        .push(guard.block_byte_range(start_blk + off as u64));
                }
            }
            let entry = ChunkEntry::new(
                DiskManager::chunk_start_u32(start_blk)?,
                blocks_needed as u8,
                flag,
                comp_len,
            );
            DiskManager::set_logical_chunk_entry(guard, inode, chunk_idx, entry, None)?;
            Ok(())
        })();
        if let Err(e) = res {
            let _ = DiskManager::free_contiguous_blocks_internal(guard, start_blk, blocks_needed);
            return Err(e);
        }
        Ok(())
    }

    fn locate_entry(
        &self,
        guard: &DiskManagerInner,
        dir_inode: &Inode,
        stored_name: &str,
        stored_hash: u64,
    ) -> Result<Option<(u64, u64)>, DiskManagerError> {
        DiskManager::locate_entry_in_dir(&guard.backing, dir_inode, stored_name, stored_hash)
    }

    fn collect_inode_blocks(&self, guard: &DiskManagerInner, inode: &Inode) -> Vec<u64> {
        DiskManager::collect_all_inode_blocks_including_xattr(
            &guard.backing,
            &guard.superblock,
            inode,
        )
    }

    fn remove_dir_entry(
        &mut self,
        guard: &mut DiskManagerInner,
        phys_blk: u64,
        stored_name: &str,
        stored_hash: u64,
    ) -> Result<(), DiskManagerError> {
        let metadata_crc = guard.backing.metadata_crc();
        let data_limit = guard.backing.dir_block_data_limit();
        let mut blk_buf = guard
            .backing
            .with_block(phys_blk, |s| s.to_vec())
            .map_err(|_| {
                DiskManagerError::Io(std::io::Error::other("Directory block not found"))
            })?;
        if metadata_crc && !crate::directory::verify_dir_block(&blk_buf) {
            return Err(DiskManagerError::Io(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!("Directory block {phys_blk} CRC32C checksum mismatch in batch"),
            )));
        }
        remove_entry_in_block_bytes(&mut blk_buf[..data_limit], stored_name, stored_hash);
        if metadata_crc {
            crate::directory::seal_dir_block(&mut blk_buf);
        }
        guard
            .backing
            .write_all_at(phys_blk * BLOCK_SIZE as u64, &blk_buf)?;
        self.record_block_dirty(guard, phys_blk);
        Ok(())
    }

    fn resolve_dir_block(&self, guard: &DiskManagerInner, inode: &Inode, blk_idx: usize) -> u64 {
        DiskManager::resolve_logical_block_id(&guard.backing, inode, blk_idx)
    }

    fn is_valid_dir_block(&self, guard: &DiskManagerInner, phys_blk: u64) -> bool {
        guard.is_data_block(phys_blk)
    }

    fn dir_block_insert_offset(
        &self,
        guard: &DiskManagerInner,
        phys_blk: u64,
    ) -> Result<usize, DiskManagerError> {
        Ok(guard
            .backing
            .with_dir_block(phys_blk, find_insert_offset_in_block)?)
    }

    fn splice_dir_entry_in_block(
        &mut self,
        guard: &mut DiskManagerInner,
        phys_blk: u64,
        insert_off: usize,
        entry_bytes: &[u8],
    ) -> Result<(), DiskManagerError> {
        let metadata_crc = guard.backing.metadata_crc();
        let data_limit = guard.backing.dir_block_data_limit();
        let mut blk_buf = guard
            .backing
            .with_block(phys_blk, |s| s.to_vec())
            .map_err(|_| {
                DiskManagerError::Io(std::io::Error::other("Directory block not found"))
            })?;
        if metadata_crc && !crate::directory::verify_dir_block(&blk_buf) {
            return Err(DiskManagerError::Io(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!("Directory block {phys_blk} CRC32C checksum mismatch in batch"),
            )));
        }
        blk_buf[insert_off..insert_off + entry_bytes.len()].copy_from_slice(entry_bytes);
        let end = insert_off + entry_bytes.len();
        if end < data_limit {
            let z_end = (end + 18).min(data_limit);
            blk_buf[end..z_end].fill(0);
        }
        if metadata_crc {
            crate::directory::seal_dir_block(&mut blk_buf);
        }
        guard
            .backing
            .write_all_at(phys_blk * BLOCK_SIZE as u64, &blk_buf)?;
        self.record_block_dirty(guard, phys_blk);
        Ok(())
    }

    fn append_dir_block_with_entry(
        &mut self,
        guard: &mut DiskManagerInner,
        parent_inode: &mut Inode,
        new_blk_idx: usize,
        entry_bytes: &[u8],
    ) -> Result<(), DiskManagerError> {
        let phys_blk = DiskManager::get_or_alloc_block(guard, parent_inode, new_blk_idx, true)?;
        self.touched_data_bm = true;
        let mut blk_img = vec![0u8; BLOCK_SIZE];
        blk_img[..entry_bytes.len()].copy_from_slice(entry_bytes);
        if guard.backing.metadata_crc() {
            crate::directory::seal_dir_block(&mut blk_img);
        }
        guard
            .backing
            .write_all_at(phys_blk * BLOCK_SIZE as u64, &blk_img)?;
        self.record_block_dirty(guard, phys_blk);
        Ok(())
    }

    fn touch_dir(&mut self, dir_id: u64) {
        self.touched_dirs.insert(dir_id);
    }

    fn rollback_unlinked_inode(
        &mut self,
        guard: &mut DiskManagerInner,
        inode_id: u64,
        inode: &Inode,
    ) {
        DiskManager::rollback_unlinked_file(guard, inode_id, inode);
    }

    fn on_error(mut self, guard: &mut DiskManagerInner) {
        for dir_id in self.touched_dirs {
            guard.dir_cache.remove(dir_id);
        }
        if self.track_ranges {
            if self.touched_inode_bm {
                self.dirty_ranges.push(guard.inode_bitmap_byte_range());
            }
            if self.touched_data_bm {
                self.dirty_ranges.push(guard.data_bitmap_byte_range());
            }
            let _ = guard.sync_mutation_ranges(&self.dirty_ranges);
        } else if guard.durability_mode() == DurabilityMode::LegacyWholeMmapAsync {
            let _ = guard.sync_mutation_ranges(&[]);
        }
    }

    fn finalize(mut self, guard: &mut DiskManagerInner) -> Result<usize, DiskManagerError> {
        for dir_id in self.touched_dirs {
            guard.dir_cache.remove(dir_id);
        }
        if self.track_ranges {
            if self.touched_inode_bm {
                self.dirty_ranges.push(guard.inode_bitmap_byte_range());
            }
            if self.touched_data_bm {
                self.dirty_ranges.push(guard.data_bitmap_byte_range());
            }
            guard.sync_mutation_ranges(&self.dirty_ranges)?;
        } else if guard.durability_mode() == DurabilityMode::LegacyWholeMmapAsync {
            guard.sync_mutation_ranges(&[])?;
        }
        Ok(0)
    }
}

fn prepare_standard_file_inode_and_buf(
    guard: &DiskManagerInner,
    new_inode_id: u64,
    new_inode: &mut Inode,
    bytes: Vec<u8>,
    is_compressed: bool,
    orig_len: u64,
    filter_config: &crate::filters::FilterConfig,
) -> Result<Vec<u8>, DiskManagerError> {
    new_inode.filter_typesize = filter_config.typesize;
    new_inode.filter_delta = filter_config.delta;
    new_inode.filter_shuffle = filter_config.shuffle;
    new_inode.filter_bitshuffle = filter_config.bitshuffle;

    let final_buf = if let Some(key) = guard.encryption_key.as_ref() {
        let enc_scheme = guard.superblock.encryption_version;
        let (aad_buf, aad_len) =
            crate::encryption::file_aad_for_scheme_stack(new_inode_id, enc_scheme);
        let nonce = crate::encryption::generate_nonce();
        let mut enc = bytes;
        enc.reserve(16);
        crate::encryption::encrypt_data_in_place_for_scheme(
            &mut enc,
            key,
            &nonce,
            &aad_buf[..aad_len],
            enc_scheme,
        )?;
        new_inode.encrypted = true;
        new_inode.encryption_nonce = nonce;
        enc
    } else {
        bytes
    };

    new_inode.size = if is_compressed {
        orig_len
    } else {
        final_buf.len() as u64
    };
    new_inode.compressed_size = if is_compressed {
        final_buf.len() as u64
    } else {
        0
    };
    Ok(final_buf)
}

#[allow(clippy::too_many_arguments)]
fn insert_dir_entry_via_backend<B: BatchBackend>(
    backend: &mut B,
    guard: &mut DiskManagerInner,
    parent_inode_id: u64,
    parent_inode: &mut Inode,
    child_inode_id: u64,
    stored_name: &str,
    stored_hash: u64,
) -> Result<(), DiskManagerError> {
    let entry = DirectoryEntry {
        inode: child_inode_id,
        hash: stored_hash,
        name: stored_name.to_string(),
    };
    let (stack_buf, entry_len) = serialize_dir_entry_stack(&entry)?;
    let entry_bytes = &stack_buf[..entry_len];
    let needed_space = 20 + entry.name.len();
    let num_blocks = DiskManager::dir_num_blocks(parent_inode);

    let mut slot: Option<(u64, usize)> = None;
    let data_limit = guard.backing.dir_block_data_limit();
    for blk_idx in 0..num_blocks {
        let phys_blk = backend.resolve_dir_block(guard, parent_inode, blk_idx);
        if !backend.is_valid_dir_block(guard, phys_blk) {
            continue;
        }
        let insert_off = backend.dir_block_insert_offset(guard, phys_blk)?;
        if insert_off + needed_space <= data_limit {
            slot = Some((phys_blk, insert_off));
            break;
        }
    }

    if let Some((phys_blk, insert_off)) = slot {
        backend.splice_dir_entry_in_block(guard, phys_blk, insert_off, entry_bytes)?;
    } else {
        backend.append_dir_block_with_entry(guard, parent_inode, num_blocks, entry_bytes)?;
        parent_inode.size = (num_blocks + 1) as u64 * BLOCK_SIZE as u64;
    }
    backend.touch_dir(parent_inode_id);
    Ok(())
}

fn execute_batch_with<B: BatchBackend>(
    guard: &mut DiskManagerInner,
    ops: Vec<PreparedBatchOp>,
    mut backend: B,
) -> Result<(Vec<u64>, usize), DiskManagerError> {
    let res = execute_batch_loop(guard, ops, &mut backend);
    match res {
        Ok(created_inodes) => {
            let wal_transactions = backend.finalize(guard)?;
            Ok((created_inodes, wal_transactions))
        }
        Err(e) => {
            backend.on_error(guard);
            Err(e)
        }
    }
}

fn execute_batch_loop<B: BatchBackend>(
    guard: &mut DiskManagerInner,
    ops: Vec<PreparedBatchOp>,
    backend: &mut B,
) -> Result<Vec<u64>, DiskManagerError> {
    let mut created_inodes = Vec::new();
    let now = unix_now_secs();

    for op in ops {
        let est = estimate_op_wal_bytes(&op);
        backend.pre_op(guard, est)?;

        match op {
            PreparedBatchOp::CreateFileWithData {
                parent_inode_id,
                name: _,
                stored_name,
                stored_hash,
                payload,
            } => {
                let mut parent_inode = backend.read_inode(guard, parent_inode_id)?;
                let new_inode_id = backend.alloc_inode(guard)?;

                let mut new_inode = Inode::new(FileType::File);
                new_inode.created_at = now;
                new_inode.modified_at = now;
                new_inode.bump_generation();

                let step_res = (|| -> Result<(), DiskManagerError> {
                    match payload {
                        PreparedPayload::Standard {
                            bytes,
                            is_compressed,
                            orig_len,
                            filter_config,
                        } => {
                            let final_buf = prepare_standard_file_inode_and_buf(
                                guard,
                                new_inode_id,
                                &mut new_inode,
                                bytes,
                                is_compressed,
                                orig_len,
                                &filter_config,
                            )?;
                            if !final_buf.is_empty() {
                                backend.write_standard_payload(guard, &mut new_inode, &final_buf)?;
                            }
                        }
                        PreparedPayload::Seekable { orig_data, chunks } => {
                            new_inode.flags |= INODE_FLAG_SEEKABLE_64K;
                            new_inode.size = orig_data.len() as u64;
                            let enc_scheme = guard.superblock.encryption_version;
                            if guard.encryption_key.is_some() {
                                new_inode.encrypted = true;
                                new_inode.encryption_nonce = crate::encryption::generate_nonce();
                            }

                            let mut total_comp_bytes: u64 = 0;
                            for (chunk_idx, chunk_stage) in chunks.into_iter().enumerate() {
                                let (payload, flag, comp_len, blocks_needed) =
                                    finalize_seekable_chunk_stage3(
                                        chunk_stage,
                                        &orig_data,
                                        guard.encryption_key.as_ref(),
                                        new_inode_id,
                                        chunk_idx as u64,
                                        enc_scheme,
                                    )?;
                                total_comp_bytes = total_comp_bytes.saturating_add(comp_len as u64);
                                backend.write_seekable_chunk(
                                    guard,
                                    &mut new_inode,
                                    chunk_idx,
                                    &payload,
                                    flag,
                                    comp_len,
                                    blocks_needed,
                                )?;
                            }
                            new_inode.compressed_size = total_comp_bytes;
                        }
                    }

                    insert_dir_entry_via_backend(
                        backend,
                        guard,
                        parent_inode_id,
                        &mut parent_inode,
                        new_inode_id,
                        &stored_name,
                        stored_hash,
                    )?;
                    parent_inode.modified_at = now;
                    parent_inode.bump_generation();
                    backend.write_inode(guard, new_inode_id, new_inode)?;
                    backend.write_inode(guard, parent_inode_id, parent_inode)?;
                    Ok(())
                })();
                if let Err(e) = step_res {
                    backend.rollback_unlinked_inode(guard, new_inode_id, &new_inode);
                    return Err(e);
                }
                created_inodes.push(new_inode_id);
            }
            PreparedBatchOp::Mkdir {
                parent_inode_id,
                name: _,
                stored_name,
                stored_hash,
            } => {
                let mut parent_inode = backend.read_inode(guard, parent_inode_id)?;
                let new_inode_id = backend.alloc_inode(guard)?;
                let mut new_dir = Inode::new(FileType::Directory);
                new_dir.created_at = now;
                new_dir.modified_at = now;
                new_dir.bump_generation();

                let step_res = (|| -> Result<(), DiskManagerError> {
                    let dir_blk = backend.alloc_empty_dir_block(guard)?;
                    new_dir.blocks[0] = dir_blk;
                    new_dir.size = BLOCK_SIZE as u64;

                    insert_dir_entry_via_backend(
                        backend,
                        guard,
                        parent_inode_id,
                        &mut parent_inode,
                        new_inode_id,
                        &stored_name,
                        stored_hash,
                    )?;
                    parent_inode.modified_at = now;
                    parent_inode.bump_generation();
                    backend.write_inode(guard, new_inode_id, new_dir)?;
                    backend.write_inode(guard, parent_inode_id, parent_inode)?;
                    backend.touch_dir(new_inode_id);
                    Ok(())
                })();
                if let Err(e) = step_res {
                    backend.rollback_unlinked_inode(guard, new_inode_id, &new_dir);
                    return Err(e);
                }
                created_inodes.push(new_inode_id);
            }
            PreparedBatchOp::Delete {
                parent_inode_id,
                name: _,
                stored_name,
                stored_hash,
            } => {
                let mut parent_inode = backend.read_inode(guard, parent_inode_id)?;
                let (target_id, phys_blk) = backend
                    .locate_entry(guard, &parent_inode, &stored_name, stored_hash)?
                    .ok_or_else(|| {
                        DiskManagerError::Io(std::io::Error::new(
                            std::io::ErrorKind::NotFound,
                            "File not found",
                        ))
                    })?;

                let target_inode = backend.read_inode(guard, target_id)?;
                let blocks_to_free = backend.collect_inode_blocks(guard, &target_inode);

                backend.remove_dir_entry(guard, phys_blk, &stored_name, stored_hash)?;
                backend.free_deleted_inode(guard, target_id, &blocks_to_free)?;
                backend.touch_dir(parent_inode_id);

                parent_inode.modified_at = now;
                parent_inode.bump_generation();
                backend.write_inode(guard, parent_inode_id, parent_inode)?;
            }
            PreparedBatchOp::Rename {
                old_parent_inode_id,
                old_name,
                old_stored_name: old_stored,
                old_stored_hash: old_hash,
                new_parent_inode_id,
                new_name,
                new_stored_name: new_stored,
                new_stored_hash: new_hash,
            } => {
                if old_parent_inode_id == new_parent_inode_id && old_name == new_name {
                    continue;
                }
                let mut old_parent = backend.read_inode(guard, old_parent_inode_id)?;
                let same_parent = old_parent_inode_id == new_parent_inode_id;
                let mut new_parent_opt = if same_parent {
                    None
                } else {
                    Some(backend.read_inode(guard, new_parent_inode_id)?)
                };

                let (src_id, src_phys_blk) = backend
                    .locate_entry(guard, &old_parent, &old_stored, old_hash)?
                    .ok_or_else(|| {
                        DiskManagerError::Io(std::io::Error::new(
                            std::io::ErrorKind::NotFound,
                            "File not found",
                        ))
                    })?;

                let dst_loc = {
                    let np_ref = new_parent_opt.as_ref().unwrap_or(&old_parent);
                    backend.locate_entry(guard, np_ref, &new_stored, new_hash)?
                };
                if let Some((dst_id, _)) = dst_loc
                    && dst_id == src_id
                {
                    continue;
                }

                // When moving across distinct directories without overwriting a target, insert into
                // the destination directory FIRST so ENOSPC allocating a new dir block cannot
                // orphan `src_id`.
                let inserted_first = !same_parent && dst_loc.is_none();
                if inserted_first {
                    let np_mut = new_parent_opt.as_mut().unwrap();
                    insert_dir_entry_via_backend(
                        backend,
                        guard,
                        new_parent_inode_id,
                        np_mut,
                        src_id,
                        &new_stored,
                        new_hash,
                    )?;
                }

                backend.remove_dir_entry(guard, src_phys_blk, &old_stored, old_hash)?;

                if let Some((dst_id, dst_phys_blk)) = dst_loc {
                    let dst_inode = backend.read_inode(guard, dst_id)?;
                    let dst_blocks = backend.collect_inode_blocks(guard, &dst_inode);
                    backend.remove_dir_entry(guard, dst_phys_blk, &new_stored, new_hash)?;
                    backend.free_deleted_inode(guard, dst_id, &dst_blocks)?;
                }

                if !inserted_first {
                    let np_mut = new_parent_opt.as_mut().unwrap_or(&mut old_parent);
                    insert_dir_entry_via_backend(
                        backend,
                        guard,
                        new_parent_inode_id,
                        np_mut,
                        src_id,
                        &new_stored,
                        new_hash,
                    )?;
                }

                old_parent.modified_at = now;
                old_parent.bump_generation();
                backend.write_inode(guard, old_parent_inode_id, old_parent)?;
                if let Some(mut np) = new_parent_opt {
                    np.modified_at = now;
                    np.bump_generation();
                    backend.write_inode(guard, new_parent_inode_id, np)?;
                }
                backend.touch_dir(old_parent_inode_id);
                backend.touch_dir(new_parent_inode_id);
            }
        }
    }

    Ok(created_inodes)
}

fn finalize_seekable_chunk_stage3(
    stage: PreparedSeekableChunk,
    orig_data: &[u8],
    encryption_key: Option<&crate::encryption::EncryptionKey>,
    inode_id: u64,
    chunk_idx: u64,
    scheme: u8,
) -> Result<(Vec<u8>, u8, u16, usize), DiskManagerError> {
    let (raw_bytes, flag): (std::borrow::Cow<'_, [u8]>, u8) = match stage {
        PreparedSeekableChunk::Compressed(compressed) => {
            (std::borrow::Cow::Owned(compressed), ChunkEntry::FLAG_COMPRESSED)
        }
        PreparedSeekableChunk::Raw { start, valid_len } => (
            std::borrow::Cow::Borrowed(&orig_data[start..start + valid_len]),
            ChunkEntry::FLAG_RAW,
        ),
    };
    let payload = if let Some(key) = encryption_key {
        let nonce = crate::encryption::generate_nonce();
        let (aad_buf, aad_len) =
            crate::encryption::chunk_aad_for_scheme_stack(inode_id, chunk_idx, flag, scheme);
        crate::encryption::encrypt_with_nonce_prefix_for_scheme(
            raw_bytes.as_ref(),
            key,
            &nonce,
            &aad_buf[..aad_len],
            scheme,
        )?
    } else {
        raw_bytes.into_owned()
    };
    let blks = payload.len().div_ceil(BLOCK_SIZE);
    let comp_len = if flag == ChunkEntry::FLAG_RAW && encryption_key.is_some() {
        payload.len().min(u16::MAX as usize) as u16
    } else {
        payload.len() as u16
    };
    Ok((payload, flag, comp_len, blks))
}

#[cfg(kani)]
mod kani_proofs {
    use super::*;

    #[kani::proof]
    #[kani::unwind(8)]
    fn proof_batch_wal_chunking_bounds_and_conservation() {
        let n: usize = kani::any();
        kani::assume((1..=6).contains(&n));

        let mut ops_committed = 0usize;
        let mut chunks_flushed = 0usize;
        let mut cur_est = 0usize;
        let mut cur_ops = 0usize;

        for _ in 0..n {
            // Every real WAL batch op estimates at least 360 bytes (see `estimate_op_wal_bytes`).
            let next_est: usize = kani::any();
            kani::assume((360..=BATCH_WAL_BUDGET * 2).contains(&next_est));
            if should_flush_wal_chunk(cur_est, next_est) {
                assert!(cur_ops > 0);
                if cur_ops > 1 {
                    assert!(cur_est <= BATCH_WAL_BUDGET);
                }
                ops_committed += cur_ops;
                chunks_flushed += 1;
                cur_est = 0;
                cur_ops = 0;
            }
            cur_est = cur_est.saturating_add(next_est);
            cur_ops += 1;
        }

        if cur_ops > 0 {
            if cur_ops > 1 {
                assert!(cur_est <= BATCH_WAL_BUDGET);
            }
            ops_committed += cur_ops;
            chunks_flushed += 1;
        }

        assert_eq!(ops_committed, n);
        assert!(chunks_flushed >= 1 && chunks_flushed <= n);
    }

    #[kani::proof]
    fn proof_batch_wal_byte_estimate_monotone_and_no_overflow() {
        let a: usize = kani::any();
        let b: usize = kani::any();
        kani::assume(a <= b);
        let ea = estimate_standard_create_wal_bytes(a);
        let eb = estimate_standard_create_wal_bytes(b);
        assert!(ea >= 360);
        assert!(ea <= eb);

        let c: usize = kani::any();
        let d: usize = kani::any();
        kani::assume(c <= d);
        let ec = estimate_seekable_create_wal_bytes(c);
        let ed = estimate_seekable_create_wal_bytes(d);
        assert!(ec >= 360);
        assert!(ec <= ed);
    }
}

#[cfg(test)]
mod repro_tests {
    use super::*;
    use crate::disk::CompressionMode;

    #[test]
    fn repro_c4_journaled_batch_recycles_indirect_block_without_dead_slice_replay() {
        let dir = tempfile::tempdir().unwrap();
        let img = dir.path().join("repro_c4_batch.img");
        let dm = DiskManager::open_journaled(&img, 4 * 1024 * 1024).unwrap();
        let root = dm.superblock().root_inode;

        // Allocate a > 48 KiB file (`big_a.bin` -> 10 direct + single indirect block + 3 data blocks),
        // delete it inside the SAME WAL batch chunk (recycling its freshly allocated indirect block
        // in `AllocSim::fresh_set`), then write `payload_b.bin` to occupy the recycled blocks.
        let big_payload = vec![0x11u8; 56 * 1024];
        let pattern_payload: Vec<u8> = (0..60 * 1024).map(|i| ((i * 31 + 7) & 0xFF) as u8).collect();

        let mut batch = dm.begin_write_batch();
        batch.create_file_with_data(root, "big_a.bin", big_payload, CompressionMode::Never);
        batch.delete(root, "big_a.bin");
        batch.create_file_with_data(
            root,
            "payload_b.bin",
            pattern_payload.clone(),
            CompressionMode::Never,
        );
        let stats = batch.commit().unwrap();
        assert_eq!(stats.wal_transactions, 1, "test requires single-chunk batch execution");

        let b_ino = dm.lookup(root, "payload_b.bin").unwrap();
        assert_eq!(
            dm.read_data(b_ino).unwrap(),
            pattern_payload,
            "dead WriteBlockSlice from recycled indirect block corrupted payload_b.bin in same WAL chunk!"
        );
        let report = dm.verify_integrity().unwrap();
        assert!(report.is_clean, "verify_integrity failed: {report:?}");
    }

    #[test]
    fn repro_m7_inplace_batch_partial_failure_no_leak_and_cache_coherent() {
        let dir = tempfile::tempdir().unwrap();
        let img = dir.path().join("repro_m7_inplace_batch.img");
        let dm = DiskManager::open(&img, 256 * 1024).unwrap();
        dm.set_auto_grow(AutoGrowConfig::disabled());
        let root = dm.superblock().root_inode;

        // Prime root `dir_cache` before the batch runs.
        assert!(dm.list_dir(root).unwrap().is_empty());

        let small_payload = vec![0xA5u8; 4096];
        let huge_payload = vec![0x5Au8; 512 * 1024];

        let mut batch = dm.begin_write_batch();
        batch.create_file_with_data(root, "small.txt", small_payload.clone(), CompressionMode::Never);
        batch.create_file_with_data(root, "huge.bin", huge_payload, CompressionMode::Never);
        let err = batch.commit().unwrap_err();
        assert!(
            matches!(err, DiskManagerError::Allocator(crate::allocator::AllocatorError::NoSpace)),
            "expected NoSpace, got {err:?}"
        );

        let report = dm.verify_integrity().unwrap();
        assert!(report.is_clean, "partial failure leaked blocks/inodes: {report:?}");

        // `small.txt` was committed before `huge.bin` failed; `dir_cache` must reflect it.
        let small_ino = dm.lookup(root, "small.txt").unwrap();
        assert_eq!(dm.read_data(small_ino).unwrap(), small_payload);
        assert!(dm.lookup(root, "huge.bin").is_err());

        // Subsequent file creation must not reuse `small.txt`'s dir slot.
        let second_ino = dm.create_file_with_data(root, "after.txt", b"ok", CompressionMode::Never).unwrap();
        assert_eq!(dm.read_data(small_ino).unwrap(), small_payload);
        assert_eq!(dm.read_data(second_ino).unwrap(), b"ok");
    }
}
