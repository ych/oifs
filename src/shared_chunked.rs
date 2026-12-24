//! Seekable 64K chunked partial random write & truncation engine for [`SharedVolume`].
//!
//! Only dirty 64 KiB chunks are compressed, encrypted, allocated as contiguous runs,
//! and updated in the inode's direct/indirect `ChunkEntry` tree via WAL v2. Untouched
//! chunks keep their exact existing physical block runs (zero full-file rebuild).

use std::collections::{BTreeMap, BTreeSet};
use std::fs::File;
use std::io;
use std::sync::Mutex;
use std::sync::atomic::Ordering;

use crate::allocator::AllocatorError;
use crate::bitmap::BitmapRef;
use crate::disk::{DiskManagerError, DurabilityMode};
use crate::encryption::{
    EncryptionKey, chunk_aad_for_scheme_stack, encrypt_with_nonce_prefix_for_scheme, generate_nonce,
};
use crate::inode::{
    BlockPath, CHUNK_SIZE_64K, ChunkEntry, INODE_FLAG_SEEKABLE_64K, Inode,
    seal_indirect_block, verify_indirect_block,
};
use crate::inode_format::encode_v2;
use crate::journal::MetadataOp;
use crate::shared_lock::{EffectiveCoherence, alloc_wal_lock_range};
use crate::shared_volume::{
    SharedVolumeInner, io_invalid_input, load_data_bitmap, now_unix_secs, set_bitmap_bit,
};
use crate::storage::{file_read_exact_at, file_write_all_at};
use crate::superblock::SuperBlock;
use crate::zstd_pool::{compress_frame, par_for_index};
use crate::{BLOCK_SIZE, FxHashSet};

/// Dirty chunk writes larger than 16 blocks (64 KiB) use 2-Phase CoW (release Level 2
/// during chunk payload streaming); smaller single-chunk patches commit in one phase.
const CHUNKED_TWO_PHASE_THRESHOLD_BLOCKS: usize = 16;

struct PreparedChunk {
    chunk_idx: usize,
    payload: Vec<u8>,
    flags: u8,
    compressed_len: u16,
    blocks_needed: usize,
    stored_bytes: u64,
}

struct ReservedChunkBlocksGuard<'a> {
    vol: &'a SharedVolumeInner,
    reserved: Vec<u64>,
    armed: bool,
}

impl Drop for ReservedChunkBlocksGuard<'_> {
    fn drop(&mut self) {
        if !self.armed || self.reserved.is_empty() {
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
        let Ok(mut db_buf) = load_data_bitmap(&file, &sb_snap) else {
            return;
        };
        for &b in &self.reserved {
            if SharedVolumeInner::is_data_block(&sb_snap, b) {
                set_bitmap_bit(&mut db_buf, (b - sb_snap.data_block_start) as usize, false);
            }
        }
        let db_off = sb_snap.data_bitmap_block * BLOCK_SIZE as u64;
        let _ = file_write_all_at(&file, db_off, &db_buf);
        if self.vol.coherence == EffectiveCoherence::NetworkStrict {
            let _ = file.sync_data();
        }
    }
}

/// Scans `db_buf` for `run_len` contiguous free bits starting from `*hint` (wrapping once),
/// marks them allocated, and returns the physical start block (must fit in `u32`).
fn allocate_contiguous_run_from_buf(
    db_buf: &mut [u8],
    sb: &SuperBlock,
    run_len: usize,
    hint: &mut u64,
) -> Option<u64> {
    if run_len == 0 {
        return None;
    }
    let data_cap = sb.block_count.saturating_sub(sb.data_block_start) as usize;
    if run_len > data_cap {
        return None;
    }
    let max_start_rel = (u32::MAX as u64).checked_sub(sb.data_block_start)?;
    let u32_end_cap = max_start_rel
        .saturating_add(run_len as u64)
        .min(usize::MAX as u64) as usize;
    let effective_limit = data_cap.min(u32_end_cap);
    if run_len > effective_limit {
        return None;
    }
    let start_hint = (*hint as usize).min(effective_limit.saturating_sub(1));
    let bm = BitmapRef::new(db_buf);
    let rel = bm.find_contiguous_free_bounded(start_hint, run_len, effective_limit)?;
    for offset in 0..run_len {
        set_bitmap_bit(db_buf, rel + offset, true);
    }
    *hint = ((rel + run_len) % data_cap.max(1)) as u64;
    Some(sb.data_block_start + rel as u64)
}

fn prepare_seekable_chunk_payload(
    chunk_idx: usize,
    chunk_plain: Vec<u8>,
    inode_id: u64,
    zstd_level: i32,
    encryption_key: Option<&EncryptionKey>,
    scheme: u8,
) -> Result<PreparedChunk, DiskManagerError> {
    let valid_len = chunk_plain.len();
    let compressed_opt = if valid_len > 0 {
        let level = if zstd_level <= 0 { 3 } else { zstd_level };
        let compressed = compress_frame(&chunk_plain, level).map_err(DiskManagerError::Io)?;
        let fits = if encryption_key.is_some() {
            let total_enc_len = 24 + compressed.len() + 16;
            total_enc_len < valid_len && total_enc_len <= 65535
        } else {
            compressed.len() < valid_len && compressed.len() < 65536
        };
        fits.then_some(compressed)
    } else {
        None
    };

    let (payload, flags, compressed_len) = if let Some(key) = encryption_key {
        let (pt, flag) = if let Some(ref c) = compressed_opt {
            (c.as_slice(), ChunkEntry::FLAG_COMPRESSED)
        } else {
            (chunk_plain.as_slice(), ChunkEntry::FLAG_RAW)
        };
        let nonce = generate_nonce();
        let (aad_buf, aad_len) = chunk_aad_for_scheme_stack(inode_id, chunk_idx as u64, flag, scheme);
        let enc = encrypt_with_nonce_prefix_for_scheme(pt, key, &nonce, &aad_buf[..aad_len], scheme)?;
        let comp_len = enc.len().min(65535) as u16;
        (enc, flag, comp_len)
    } else if let Some(comp) = compressed_opt {
        let comp_len = comp.len() as u16;
        (comp, ChunkEntry::FLAG_COMPRESSED, comp_len)
    } else {
        let comp_len = valid_len as u16;
        (chunk_plain, ChunkEntry::FLAG_RAW, comp_len)
    };

    let stored_bytes = payload.len() as u64;
    let blocks_needed = payload.len().div_ceil(BLOCK_SIZE).max(1);
    if blocks_needed > u8::MAX as usize {
        return Err(io_invalid_input("Seekable chunk exceeds 255 blocks"));
    }
    Ok(PreparedChunk {
        chunk_idx,
        payload,
        flags,
        compressed_len,
        blocks_needed,
        stored_bytes,
    })
}

/// Computes exact on-disk stored bytes (pre-padding) for an existing `ChunkEntry`.
pub(super) fn chunk_entry_stored_bytes(
    entry: ChunkEntry,
    logical_size: u64,
    chunk_idx: usize,
    encrypted: bool,
) -> u64 {
    if entry.is_empty() {
        return 0;
    }
    let chunk_start = (chunk_idx as u64).saturating_mul(CHUNK_SIZE_64K as u64);
    let chunk_logical_len = logical_size
        .saturating_sub(chunk_start)
        .min(CHUNK_SIZE_64K as u64);
    if entry.is_raw() {
        if encrypted {
            let cl = entry.compressed_len() as u64;
            if (40..65535).contains(&cl) {
                cl
            } else {
                chunk_logical_len.saturating_add(40)
            }
        } else {
            chunk_logical_len
        }
    } else {
        entry.compressed_len() as u64
    }
}

/// Lazy indirect-block overlay used during atomic WAL v2 commits.
pub(super) struct IndirectOverlay<'a> {
    inner: &'a SharedVolumeInner,
    file: &'a File,
    metadata_crc: bool,
    ppb: usize,
    blocks: BTreeMap<u64, [u8; BLOCK_SIZE]>,
    dirty: BTreeSet<u64>,
    new_blocks: Vec<u64>,
}

impl<'a> IndirectOverlay<'a> {
    pub(super) fn new(
        inner: &'a SharedVolumeInner,
        file: &'a File,
        metadata_crc: bool,
        ppb: usize,
    ) -> Self {
        Self {
            inner,
            file,
            metadata_crc,
            ppb,
            blocks: BTreeMap::new(),
            dirty: BTreeSet::new(),
            new_blocks: Vec::new(),
        }
    }

    /// Drains pending dirty indirect block buffers and newly allocated indirect block IDs
    /// while keeping all loaded blocks cached for subsequent lookups.
    pub(super) fn take_dirty_blocks(&mut self) -> (Vec<(u64, [u8; BLOCK_SIZE])>, Vec<u64>) {
        let dirty_bufs = std::mem::take(&mut self.dirty)
            .into_iter()
            .filter_map(|blk| self.blocks.get(&blk).copied().map(|buf| (blk, buf)))
            .collect();
        let new_blks = std::mem::take(&mut self.new_blocks);
        (dirty_bufs, new_blks)
    }

    fn load_indirect_ptrs_vec(
        &mut self,
        sb: &mut SuperBlock,
        blk_id: u64,
    ) -> Result<Vec<u64>, DiskManagerError> {
        let buf = self.load_block(sb, blk_id)?;
        let mut ptrs = Vec::with_capacity(self.ppb);
        for i in 0..self.ppb {
            let v = u64::from_le_bytes(buf[i * 8..i * 8 + 8].try_into().unwrap());
            if v != 0 {
                ptrs.push(v);
            }
        }
        Ok(ptrs)
    }

    /// Collects every data and indirect block referenced by `inode`, reading uncommitted
    /// indirect blocks from this overlay before falling back to disk.
    pub(super) fn collect_all_blocks(
        &mut self,
        sb: &mut SuperBlock,
        inode: &Inode,
    ) -> Result<Vec<u64>, DiskManagerError> {
        let mut out = Vec::new();
        let is_seekable = (inode.flags & INODE_FLAG_SEEKABLE_64K) != 0;

        let push_leaf = |this: &Self,
                         sb: &mut SuperBlock,
                         val: u64,
                         dst: &mut Vec<u64>|
         -> Result<(), DiskManagerError> {
            if val == 0 {
                return Ok(());
            }
            if is_seekable {
                let entry = ChunkEntry(val);
                let start = entry.start_block() as u64;
                let count = entry.block_count() as u64;
                if this.inner.ensure_data_block_range(this.file, sb, start, count)? {
                    for b in start..start.saturating_add(count) {
                        dst.push(b);
                    }
                } else {
                    for b in start..start.saturating_add(count) {
                        if this.inner.ensure_data_block(this.file, sb, b)? {
                            dst.push(b);
                        }
                    }
                }
            } else if this.inner.ensure_data_block(this.file, sb, val)? {
                dst.push(val);
            }
            Ok(())
        };

        for i in 0..crate::inode::DIRECT_BLOCKS {
            push_leaf(self, sb, inode.blocks[i], &mut out)?;
        }
        if self.inner.ensure_data_block(self.file, sb, inode.blocks[10])? {
            let sib = inode.blocks[10];
            for p in self.load_indirect_ptrs_vec(sb, sib)? {
                push_leaf(self, sb, p, &mut out)?;
            }
            out.push(sib);
        }
        if self.inner.ensure_data_block(self.file, sb, inode.blocks[11])? {
            let dib = inode.blocks[11];
            for sib in self.load_indirect_ptrs_vec(sb, dib)? {
                if self.inner.ensure_data_block(self.file, sb, sib)? {
                    for p in self.load_indirect_ptrs_vec(sb, sib)? {
                        push_leaf(self, sb, p, &mut out)?;
                    }
                    out.push(sib);
                }
            }
            out.push(dib);
        }
        if self
            .inner
            .ensure_data_block(self.file, sb, inode.triple_indirect)?
        {
            let tib = inode.triple_indirect;
            for dib in self.load_indirect_ptrs_vec(sb, tib)? {
                if self.inner.ensure_data_block(self.file, sb, dib)? {
                    for sib in self.load_indirect_ptrs_vec(sb, dib)? {
                        if self.inner.ensure_data_block(self.file, sb, sib)? {
                            for p in self.load_indirect_ptrs_vec(sb, sib)? {
                                push_leaf(self, sb, p, &mut out)?;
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

    fn load_block(
        &mut self,
        sb: &mut SuperBlock,
        blk: u64,
    ) -> Result<[u8; BLOCK_SIZE], DiskManagerError> {
        if let Some(&b) = self.blocks.get(&blk) {
            return Ok(b);
        }
        if !self.inner.ensure_data_block(self.file, sb, blk)? {
            return Err(DiskManagerError::CorruptedSuperblock(
                "Indirect block out of bounds",
            ));
        }
        let mut buf = [0u8; BLOCK_SIZE];
        file_read_exact_at(self.file, blk * BLOCK_SIZE as u64, &mut buf)?;
        if self.metadata_crc && !verify_indirect_block(&buf) {
            return Err(DiskManagerError::Io(io::Error::new(
                io::ErrorKind::InvalidData,
                "Indirect block CRC32C mismatch",
            )));
        }
        self.blocks.insert(blk, buf);
        Ok(buf)
    }

    fn read_ptr(
        &mut self,
        sb: &mut SuperBlock,
        blk: u64,
        slot: usize,
    ) -> Result<u64, DiskManagerError> {
        let buf = self.load_block(sb, blk)?;
        let off = slot * 8;
        Ok(u64::from_le_bytes(buf[off..off + 8].try_into().unwrap()))
    }

    fn write_ptr(
        &mut self,
        sb: &mut SuperBlock,
        blk: u64,
        slot: usize,
        val: u64,
    ) -> Result<(), DiskManagerError> {
        let mut buf = self.load_block(sb, blk)?;
        let off = slot * 8;
        buf[off..off + 8].copy_from_slice(&val.to_le_bytes());
        if self.metadata_crc {
            seal_indirect_block(&mut buf);
        }
        self.blocks.insert(blk, buf);
        self.dirty.insert(blk);
        Ok(())
    }

    fn alloc_indirect_block(
        &mut self,
        sb: &mut SuperBlock,
        db_buf: &mut Vec<u8>,
        block_hint: &mut u64,
    ) -> Result<u64, DiskManagerError> {
        let mut allocated = allocate_contiguous_run_from_buf(db_buf, sb, 1, block_hint);
        for _ in 0..2 {
            if allocated.is_some() {
                break;
            }
            let old_len = db_buf.len();
            let old_buf = db_buf.clone();
            if !self.inner.try_grow_in_place(self.file, sb, 1)? {
                break;
            }
            let mut fresh = load_data_bitmap(self.file, sb)?;
            let copy_len = old_len.min(fresh.len());
            fresh[..copy_len].copy_from_slice(&old_buf[..copy_len]);
            *db_buf = fresh;
            allocated = allocate_contiguous_run_from_buf(db_buf, sb, 1, block_hint);
        }
        let blk = allocated.ok_or(DiskManagerError::Allocator(AllocatorError::NoSpace))?;
        let mut buf = [0u8; BLOCK_SIZE];
        if self.metadata_crc {
            seal_indirect_block(&mut buf);
        }
        self.blocks.insert(blk, buf);
        self.dirty.insert(blk);
        self.new_blocks.push(blk);
        Ok(blk)
    }

    pub(super) fn get_slot(
        &mut self,
        sb: &mut SuperBlock,
        inode: &Inode,
        logical_idx: usize,
    ) -> Result<u64, DiskManagerError> {
        let Some(path) = BlockPath::from_logical_with_ptrs(logical_idx, self.ppb) else {
            return Ok(0);
        };
        match path {
            BlockPath::Direct(i) => Ok(inode.blocks[i]),
            BlockPath::Single(i) => {
                if inode.blocks[10] == 0 {
                    return Ok(0);
                }
                self.read_ptr(sb, inode.blocks[10], i)
            }
            BlockPath::Double(a, b) => {
                if inode.blocks[11] == 0 {
                    return Ok(0);
                }
                let sib = self.read_ptr(sb, inode.blocks[11], a)?;
                if sib == 0 {
                    return Ok(0);
                }
                self.read_ptr(sb, sib, b)
            }
            BlockPath::Triple(a, b, c) => {
                if inode.triple_indirect == 0 {
                    return Ok(0);
                }
                let dib = self.read_ptr(sb, inode.triple_indirect, a)?;
                if dib == 0 {
                    return Ok(0);
                }
                let sib = self.read_ptr(sb, dib, b)?;
                if sib == 0 {
                    return Ok(0);
                }
                self.read_ptr(sb, sib, c)
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn set_slot(
        &mut self,
        sb: &mut SuperBlock,
        db_buf: &mut Vec<u8>,
        block_hint: &mut u64,
        inode: &mut Inode,
        logical_idx: usize,
        val: u64,
    ) -> Result<(), DiskManagerError> {
        let path = BlockPath::from_logical_with_ptrs(logical_idx, self.ppb)
            .ok_or_else(|| io_invalid_input("Seekable chunk index exceeds inode capacity"))?;
        if val == 0 {
            match path {
                BlockPath::Direct(i) => inode.blocks[i] = 0,
                BlockPath::Single(i) => {
                    if self.inner.ensure_data_block(self.file, sb, inode.blocks[10])? {
                        self.write_ptr(sb, inode.blocks[10], i, 0)?;
                    }
                }
                BlockPath::Double(a, b) => {
                    if self.inner.ensure_data_block(self.file, sb, inode.blocks[11])? {
                        let sib = self.read_ptr(sb, inode.blocks[11], a)?;
                        if self.inner.ensure_data_block(self.file, sb, sib)? {
                            self.write_ptr(sb, sib, b, 0)?;
                        }
                    }
                }
                BlockPath::Triple(a, b, c) => {
                    if self
                        .inner
                        .ensure_data_block(self.file, sb, inode.triple_indirect)?
                    {
                        let dib = self.read_ptr(sb, inode.triple_indirect, a)?;
                        if self.inner.ensure_data_block(self.file, sb, dib)? {
                            let sib = self.read_ptr(sb, dib, b)?;
                            if self.inner.ensure_data_block(self.file, sb, sib)? {
                                self.write_ptr(sb, sib, c, 0)?;
                            }
                        }
                    }
                }
            }
            return Ok(());
        }

        match path {
            BlockPath::Direct(i) => inode.blocks[i] = val,
            BlockPath::Single(i) => {
                if inode.blocks[10] == 0 {
                    inode.blocks[10] = self.alloc_indirect_block(sb, db_buf, block_hint)?;
                }
                self.write_ptr(sb, inode.blocks[10], i, val)?;
            }
            BlockPath::Double(a, b) => {
                if inode.blocks[11] == 0 {
                    inode.blocks[11] = self.alloc_indirect_block(sb, db_buf, block_hint)?;
                }
                let mut sib = self.read_ptr(sb, inode.blocks[11], a)?;
                if sib == 0 {
                    sib = self.alloc_indirect_block(sb, db_buf, block_hint)?;
                    self.write_ptr(sb, inode.blocks[11], a, sib)?;
                }
                self.write_ptr(sb, sib, b, val)?;
            }
            BlockPath::Triple(a, b, c) => {
                if inode.triple_indirect == 0 {
                    inode.triple_indirect = self.alloc_indirect_block(sb, db_buf, block_hint)?;
                }
                let mut dib = self.read_ptr(sb, inode.triple_indirect, a)?;
                if dib == 0 {
                    dib = self.alloc_indirect_block(sb, db_buf, block_hint)?;
                    self.write_ptr(sb, inode.triple_indirect, a, dib)?;
                }
                let mut sib = self.read_ptr(sb, dib, b)?;
                if sib == 0 {
                    sib = self.alloc_indirect_block(sb, db_buf, block_hint)?;
                    self.write_ptr(sb, dib, b, sib)?;
                }
                self.write_ptr(sb, sib, c, val)?;
            }
        }
        Ok(())
    }
}

fn push_chunk_run_blocks(
    inner: &SharedVolumeInner,
    file: &File,
    sb: &mut SuperBlock,
    entry: ChunkEntry,
    dst: &mut Vec<u64>,
) -> Result<(), DiskManagerError> {
    if entry.is_empty() {
        return Ok(());
    }
    let start = entry.start_block() as u64;
    let count = entry.block_count() as u64;
    if inner.ensure_data_block_range(file, sb, start, count)? {
        for b in start..start.saturating_add(count) {
            dst.push(b);
        }
    } else {
        for b in start..start.saturating_add(count) {
            if inner.ensure_data_block(file, sb, b)? {
                dst.push(b);
            }
        }
    }
    Ok(())
}

fn grow_db_buf_preserving_reserved(
    inner: &SharedVolumeInner,
    file: &File,
    sb: &mut SuperBlock,
    db_buf: &mut Vec<u8>,
    missing: u64,
) -> Result<bool, DiskManagerError> {
    let old_len = db_buf.len();
    let old_buf = db_buf.clone();
    if inner.try_grow_in_place(file, sb, missing)? {
        let mut fresh = load_data_bitmap(file, sb)?;
        let copy_len = old_len.min(fresh.len());
        fresh[..copy_len].copy_from_slice(&old_buf[..copy_len]);
        *db_buf = fresh;
        return Ok(true);
    }
    Ok(false)
}

impl SharedVolumeInner {
    /// Commits dirty 64 KiB chunks (and optional truncation) for a Seekable 64K file.
    ///
    /// - Existing Seekable 64K inodes keep every untouched chunk's physical block run intact.
    /// - Small patches (`<= 16` blocks) commit in a single Level 2 acquisition; larger
    ///   multi-chunk writes use 2-Phase CoW (release Level 2 while streaming chunk payloads).
    pub(super) fn commit_seekable_64k_partial(
        &self,
        inode_id: u64,
        base_inode: &Inode,
        dirty_chunks: BTreeMap<usize, Vec<u8>>,
        new_size: u64,
        zstd_level: i32,
    ) -> Result<u64, DiskManagerError> {
        let sb_snap = self.superblock_copy();
        let scheme = sb_snap.encryption_version;
        let enc_key = self.encryption_key.as_ref();
        let new_chunk_count = new_size.div_ceil(CHUNK_SIZE_64K as u64) as usize;
        let max_chunks = BlockPath::max_logical_blocks(self.ptrs_per_block());
        if new_chunk_count > max_chunks {
            return Err(io_invalid_input(
                "Seekable file exceeds maximum inode addressing capacity",
            ));
        }

        // Out-of-lock CPU pipeline: compress + encrypt only dirty chunks within `new_size`.
        let mut items: Vec<(usize, Vec<u8>)> = Vec::with_capacity(dirty_chunks.len());
        for (chunk_idx, mut buf) in dirty_chunks {
            if chunk_idx >= new_chunk_count {
                continue;
            }
            let chunk_start = (chunk_idx as u64).saturating_mul(CHUNK_SIZE_64K as u64);
            let max_valid = new_size
                .saturating_sub(chunk_start)
                .min(CHUNK_SIZE_64K as u64) as usize;
            if buf.len() > max_valid {
                buf.truncate(max_valid);
            } else if buf.len() < max_valid {
                buf.resize(max_valid, 0);
            }
            items.push((chunk_idx, buf));
        }

        let mut prepared: Vec<PreparedChunk> = if items.len() >= 4 {
            let slots: Vec<Mutex<Option<Result<PreparedChunk, DiskManagerError>>>> =
                (0..items.len()).map(|_| Mutex::new(None)).collect();
            let items_ref = &items;
            let slots_ref = &slots;
            par_for_index(items.len(), |idx| {
                let (cidx, ref plain) = items_ref[idx];
                let res = prepare_seekable_chunk_payload(
                    cidx,
                    plain.clone(),
                    inode_id,
                    zstd_level,
                    enc_key,
                    scheme,
                );
                *crate::lock_unpoisoned(&slots_ref[idx]) = Some(res);
            });
            let mut out = Vec::with_capacity(items.len());
            for slot in slots {
                out.push(crate::lock_unpoisoned(&slot).take().unwrap()?);
            }
            out
        } else {
            let mut out = Vec::with_capacity(items.len());
            for (cidx, plain) in items {
                out.push(prepare_seekable_chunk_payload(
                    cidx,
                    plain,
                    inode_id,
                    zstd_level,
                    enc_key,
                    scheme,
                )?);
            }
            out
        };

        let total_dirty_blocks: usize = prepared.iter().map(|c| c.blocks_needed).sum();
        let use_two_phase = total_dirty_blocks > CHUNKED_TWO_PHASE_THRESHOLD_BLOCKS;
        let need_sync = self.coherence == EffectiveCoherence::NetworkStrict
            || self.opts.durability == DurabilityMode::Strict;
        let was_seekable = (base_inode.flags & INODE_FLAG_SEEKABLE_64K) != 0;

        let file = self.coord.file_arc();
        let wal_range = alloc_wal_lock_range(&sb_snap)
            .ok_or(DiskManagerError::CorruptedSuperblock("Invalid alloc/WAL range"))?;

        // Phase 1: allocate contiguous block runs for every dirty chunk.
        let (chunk_starts, all_reserved, single_phase_wal) = if use_two_phase {
            let t0 = std::time::Instant::now();
            let _wal = self.coord.acquire_alloc_wal(wal_range, self.opts.lock_timeout)?;
            self.lock_wait
                .record(t0.elapsed().as_nanos().min(u64::MAX as u128) as u64);

            let mut hints = crate::lock_unpoisoned(&self.alloc_hints);
            let mut sb = self.sync_alloc_state_and_wal(&file, &mut hints)?;
            let mut db_buf = load_data_bitmap(&file, &sb)?;
            let (starts, reserved) =
                self.alloc_chunk_runs(&file, &mut sb, &mut db_buf, &prepared, &mut hints.free_block_hint)?;
            if !reserved.is_empty() {
                let db_off = sb.data_bitmap_block * BLOCK_SIZE as u64;
                file_write_all_at(&file, db_off, &db_buf)?;
                if need_sync {
                    file.sync_data()?;
                }
            }
            (starts, reserved, None)
        } else {
            let t0 = std::time::Instant::now();
            let wal = self.coord.acquire_alloc_wal(wal_range, self.opts.lock_timeout)?;
            self.lock_wait
                .record(t0.elapsed().as_nanos().min(u64::MAX as u128) as u64);

            let mut hints = crate::lock_unpoisoned(&self.alloc_hints);
            let mut sb = self.sync_alloc_state_and_wal(&file, &mut hints)?;
            let mut db_buf = load_data_bitmap(&file, &sb)?;
            let (starts, reserved) =
                self.alloc_chunk_runs(&file, &mut sb, &mut db_buf, &prepared, &mut hints.free_block_hint)?;
            drop(hints);
            (starts, reserved, Some((wal, sb, db_buf)))
        };

        // Guard frees Phase 1 reservations if Phase 2 fails on 2-Phase CoW.
        let mut guard = ReservedChunkBlocksGuard {
            vol: self,
            reserved: all_reserved.clone(),
            armed: use_two_phase && !all_reserved.is_empty(),
        };

        // Phase 2: write each chunk's zero-padded contiguous payload (in-place, zero clone).
        for (chunk, &start_blk) in prepared.iter_mut().zip(&chunk_starts) {
            let total_bytes = chunk.blocks_needed * BLOCK_SIZE;
            if chunk.payload.len() < total_bytes {
                chunk.payload.resize(total_bytes, 0);
            }
            file_write_all_at(&file, start_blk * BLOCK_SIZE as u64, &chunk.payload)?;
        }
        if use_two_phase && !prepared.is_empty() && need_sync {
            file.sync_data()?;
        }

        // Phase 3: atomic WAL v2 commit updating ONLY dirty/truncated slots + indirect blocks.
        let new_gen = {
            let (_wal_owned, mut sb, mut db_buf) = match single_phase_wal {
                Some((w, sb, db)) => (w, sb, db),
                None => {
                    let t0 = std::time::Instant::now();
                    let w = self.coord.acquire_alloc_wal(wal_range, self.opts.lock_timeout)?;
                    self.lock_wait
                        .record(t0.elapsed().as_nanos().min(u64::MAX as u128) as u64);
                    guard.armed = false;
                    let mut hints = crate::lock_unpoisoned(&self.alloc_hints);
                    let sb = self.sync_alloc_state_and_wal(&file, &mut hints)?;
                    let db_buf = load_data_bitmap(&file, &sb)?;
                    (w, sb, db_buf)
                }
            };
            guard.armed = false;
            let mut hints = crate::lock_unpoisoned(&self.alloc_hints);

            let mut new_inode = *base_inode;
            let mut freed_blocks = Vec::new();
            let mut old_stored_removed = 0u64;
            let mut new_stored_added = 0u64;
            let ppb = self.ptrs_per_block();
            let mut ind_overlay = IndirectOverlay::new(self, &file, self.metadata_crc, ppb);

            if !was_seekable {
                // Convert non-seekable inode -> Seekable 64K: collect all old blocks & reset tree.
                freed_blocks.extend(self.collect_inode_all_blocks(&file, &mut sb, base_inode)?);
                new_inode.blocks = [0u64; 12];
                new_inode.triple_indirect = 0;
                new_inode.compressed_size = 0;
            }

            // Re-ensure reserved bits are set (in case single-phase or fresh reload).
            for &b in &all_reserved {
                if self.ensure_data_block(&file, &mut sb, b)? {
                    set_bitmap_bit(&mut db_buf, (b - sb.data_block_start) as usize, true);
                }
            }

            let old_logical_size = base_inode.logical_size();
            let old_chunk_count = if was_seekable {
                old_logical_size.div_ceil(CHUNK_SIZE_64K as u64) as usize
            } else {
                0
            };

            // Update dirty chunks (only modifying touched slots).
            for (chunk, &start_blk) in prepared.iter().zip(&chunk_starts) {
                if was_seekable {
                    let old_raw = ind_overlay.get_slot(&mut sb, &new_inode, chunk.chunk_idx)?;
                    if old_raw != 0 {
                        let old_entry = ChunkEntry(old_raw);
                        old_stored_removed = old_stored_removed.saturating_add(
                            chunk_entry_stored_bytes(
                                old_entry,
                                old_logical_size,
                                chunk.chunk_idx,
                                base_inode.encrypted,
                            ),
                        );
                        push_chunk_run_blocks(self, &file, &mut sb, old_entry, &mut freed_blocks)?;
                    }
                }
                let start_u32 = u32::try_from(start_blk).map_err(|_| {
                    io_invalid_input("Seekable chunk physical block exceeds u32 capacity")
                })?;
                let entry = ChunkEntry::new(
                    start_u32,
                    chunk.blocks_needed as u8,
                    chunk.flags,
                    chunk.compressed_len,
                );
                ind_overlay.set_slot(
                    &mut sb,
                    &mut db_buf,
                    &mut hints.free_block_hint,
                    &mut new_inode,
                    chunk.chunk_idx,
                    entry.0,
                )?;
                new_stored_added = new_stored_added.saturating_add(chunk.stored_bytes);
            }

            // Clear & free any truncated tail chunks beyond `new_chunk_count`.
            if was_seekable && new_chunk_count < old_chunk_count {
                for cidx in new_chunk_count..old_chunk_count {
                    let old_raw = ind_overlay.get_slot(&mut sb, &new_inode, cidx)?;
                    if old_raw != 0 {
                        let old_entry = ChunkEntry(old_raw);
                        old_stored_removed = old_stored_removed.saturating_add(
                            chunk_entry_stored_bytes(
                                old_entry,
                                old_logical_size,
                                cidx,
                                base_inode.encrypted,
                            ),
                        );
                        push_chunk_run_blocks(self, &file, &mut sb, old_entry, &mut freed_blocks)?;
                        ind_overlay.set_slot(
                            &mut sb,
                            &mut db_buf,
                            &mut hints.free_block_hint,
                            &mut new_inode,
                            cidx,
                            0,
                        )?;
                    }
                }
            }

            // Avoid freeing any block that was freshly allocated in this commit (belt-and-braces).
            let reserved_set: FxHashSet<u64> = all_reserved
                .iter()
                .copied()
                .chain(ind_overlay.new_blocks.iter().copied())
                .collect();
            freed_blocks.retain(|b| !reserved_set.contains(b));
            freed_blocks.sort_unstable();
            freed_blocks.dedup();
            for &b in &freed_blocks {
                set_bitmap_bit(&mut db_buf, (b - sb.data_block_start) as usize, false);
            }

            new_inode.flags |= INODE_FLAG_SEEKABLE_64K;
            new_inode.size = new_size;
            new_inode.compressed_size = if was_seekable {
                base_inode
                    .compressed_size
                    .saturating_sub(old_stored_removed)
                    .saturating_add(new_stored_added)
            } else {
                new_stored_added
            };
            new_inode.encrypted = self.encryption_key.is_some();
            new_inode.encryption_nonce = [0u8; 24];
            new_inode.filter_delta = false;
            new_inode.filter_shuffle = false;
            new_inode.filter_bitshuffle = false;
            new_inode.filter_typesize = 0;
            new_inode.modified_at = now_unix_secs();
            new_inode.generation = base_inode.generation.wrapping_add(1).max(1);

            let mut ops = Vec::with_capacity(
                1 + all_reserved.len()
                    + ind_overlay.new_blocks.len()
                    + ind_overlay.dirty.len()
                    + freed_blocks.len(),
            );
            for &b in &all_reserved {
                ops.push(MetadataOp::SetDataBitmap {
                    block_id: b,
                    allocated: true,
                });
            }
            for &b in &ind_overlay.new_blocks {
                ops.push(MetadataOp::SetDataBitmap {
                    block_id: b,
                    allocated: true,
                });
            }
            for &ind_blk in &ind_overlay.dirty {
                if let Some(ind_buf) = ind_overlay.blocks.get(&ind_blk) {
                    ops.push(MetadataOp::WriteBlockSlice {
                        block_id: ind_blk,
                        offset: 0,
                        data: ind_buf.to_vec(),
                    });
                }
            }
            ops.push(MetadataOp::WriteInode {
                inode_id,
                inode_bytes: Box::new(encode_v2(&new_inode)),
            });
            for &b in &freed_blocks {
                ops.push(MetadataOp::SetDataBitmap {
                    block_id: b,
                    allocated: false,
                });
            }

            let db_off = sb.data_bitmap_block * BLOCK_SIZE as u64;
            self.flush_wal_and_checkpoint(
                &file,
                &sb,
                &mut hints,
                &ops,
                || {
                    for &ind_blk in &ind_overlay.dirty {
                        if let Some(ind_buf) = ind_overlay.blocks.get(&ind_blk) {
                            file_write_all_at(&file, ind_blk * BLOCK_SIZE as u64, ind_buf)?;
                        }
                    }
                    self.write_inode_direct(&file, &sb, inode_id, &new_inode)?;
                    file_write_all_at(&file, db_off, &db_buf)?;
                    Ok(())
                },
            )?;

            self.inode_cache.insert(inode_id, new_inode);
            self.chunk_read_cache.invalidate_inode_shared(inode_id);
            self.decoded_blob_cache.invalidate_inode_shared(inode_id);
            self.page_cache.invalidate_inode(inode_id);
            if use_two_phase {
                self.two_phase_cow_commits.fetch_add(1, Ordering::Relaxed);
            } else {
                self.single_phase_cow_commits.fetch_add(1, Ordering::Relaxed);
            }
            new_inode.generation
        };

        Ok(new_gen)
    }

    fn alloc_chunk_runs(
        &self,
        file: &File,
        sb: &mut SuperBlock,
        db_buf: &mut Vec<u8>,
        prepared: &[PreparedChunk],
        hint: &mut u64,
    ) -> Result<(Vec<u64>, Vec<u64>), DiskManagerError> {
        let mut starts = Vec::with_capacity(prepared.len());
        let mut reserved = Vec::new();
        for chunk in prepared {
            let mut start_opt =
                allocate_contiguous_run_from_buf(db_buf, sb, chunk.blocks_needed, hint);
            for _ in 0..2 {
                if start_opt.is_some()
                    || !grow_db_buf_preserving_reserved(
                        self,
                        file,
                        sb,
                        db_buf,
                        chunk.blocks_needed as u64,
                    )?
                {
                    break;
                }
                start_opt =
                    allocate_contiguous_run_from_buf(db_buf, sb, chunk.blocks_needed, hint);
            }
            let start = start_opt.ok_or(DiskManagerError::Allocator(AllocatorError::NoSpace))?;
            starts.push(start);
            for offset in 0..chunk.blocks_needed {
                reserved.push(start + offset as u64);
            }
        }
        Ok((starts, reserved))
    }
}

#[cfg(test)]
mod pure_tests {
    use super::*;

    fn test_sb(data_block_start: u64, data_cap: u64) -> SuperBlock {
        let mut sb = SuperBlock::new(1024);
        sb.data_block_start = data_block_start;
        sb.block_count = data_block_start + data_cap;
        sb
    }

    #[test]
    fn test_allocate_contiguous_run_wrap_and_u32_cap() {
        let sb = test_sb(10, 16);
        let mut db = [0u8; 2];
        let mut hint = 0u64;
        assert_eq!(allocate_contiguous_run_from_buf(&mut db, &sb, 0, &mut hint), None);

        // Fragmented bitmap forcing wrap-around from hint=12 to index 0..3.
        db = [0b1111_1000, 0b1111_1111];
        hint = 12;
        assert_eq!(allocate_contiguous_run_from_buf(&mut db, &sb, 3, &mut hint), Some(10));
        assert_eq!(db, [0b1111_1111, 0b1111_1111]);
        assert_eq!(hint, 3);
        // Full bitmap returns None without mutation.
        assert_eq!(allocate_contiguous_run_from_buf(&mut db, &sb, 1, &mut hint), None);

        // Exact u32::MAX boundary: accepts start == u32::MAX, rejects u32::MAX + 1.
        let sb_edge = test_sb(u32::MAX as u64 - 1, 4);
        let mut db_edge = [0b0000_0001u8]; // rel 0 busy, rel 1 == u32::MAX free, rel 2 == u32::MAX+1 free
        let mut hint_edge = 0u64;
        assert_eq!(
            allocate_contiguous_run_from_buf(&mut db_edge, &sb_edge, 2, &mut hint_edge),
            Some(u32::MAX as u64)
        );
        assert_eq!(db_edge, [0b0000_0111u8]);
        assert_eq!(
            allocate_contiguous_run_from_buf(&mut db_edge, &sb_edge, 1, &mut hint_edge),
            None
        );
    }
}

#[cfg(kani)]
mod kani_proofs {
    use super::*;

    /// Sound abstraction matching the unbounded Verus postcondition of
    /// `oifs_verified_bitmap::find_contiguous_free_in_range`.
    fn stub_find_contiguous_free_in_range(
        data: &[u8],
        start_bit_orig: usize,
        count: usize,
        limit: usize,
    ) -> Option<usize> {
        let total_bits = limit.min(data.len() * 8);
        if count == 0 {
            return (start_bit_orig <= total_bits).then_some(start_bit_orig);
        }
        if count > total_bits || start_bit_orig >= total_bits {
            return None;
        }
        let found: bool = kani::any();
        if !found {
            return None;
        }
        let c: usize = kani::any();
        kani::assume(c >= start_bit_orig && c <= total_bits && count <= total_bits - c);
        for k in 0..count {
            let bit = c + k;
            kani::assume(((data[bit / 8] >> (bit % 8)) & 1) == 0);
        }
        Some(c)
    }

    #[kani::proof]
    #[kani::stub(
        oifs_verified_bitmap::find_contiguous_free_in_range,
        stub_find_contiguous_free_in_range
    )]
    #[kani::unwind(18)]
    fn proof_allocate_contiguous_run_bounds_and_u32_cap() {
        let mut db_buf: [u8; 2] = kani::any();
        let data_cap: usize = kani::any();
        kani::assume(data_cap <= 16);
        let near_u32_max: bool = kani::any();
        let data_block_start: u64 = kani::any();
        if near_u32_max {
            kani::assume(
                data_block_start >= (u32::MAX as u64) - 6
                    && data_block_start <= (u32::MAX as u64) + 2,
            );
        } else {
            kani::assume((10..=100).contains(&data_block_start));
        }
        let run_len: usize = kani::any();
        kani::assume(run_len <= 6);
        let mut hint: u64 = kani::any();
        kani::assume(hint <= 20);

        let mut sb = SuperBlock::new(1024);
        sb.data_block_start = data_block_start;
        sb.block_count = data_block_start + data_cap as u64;

        let orig_buf = db_buf;
        let res = allocate_contiguous_run_from_buf(&mut db_buf, &sb, run_len, &mut hint);
        if let Some(phys) = res {
            assert!(run_len >= 1);
            assert!(u32::try_from(phys).is_ok());
            assert!(phys >= data_block_start);
            let rel = (phys - data_block_start) as usize;
            assert!(rel + run_len <= data_cap);
            for bit in 0..16usize {
                let before = ((orig_buf[bit / 8] >> (bit % 8)) & 1) != 0;
                let after = ((db_buf[bit / 8] >> (bit % 8)) & 1) != 0;
                if bit >= rel && bit < rel + run_len {
                    assert!(!before);
                    assert!(after);
                } else {
                    assert_eq!(before, after);
                }
            }
            assert!(hint < data_cap as u64);
        } else {
            assert_eq!(db_buf, orig_buf);
        }
    }
}
