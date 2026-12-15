//! Online maintenance, migration, defragmentation, and integrity verification (`fsck`) for `DiskManager`:
//! - Inode format migration (`needs_migration`, `migration_in_progress`, `migrate`)
//! - Data-bitmap fragmentation analysis (`analyze_fragmentation`)
//! - Safe copy-on-write and WAL-atomic in-place defragmentation (`defragment`, `defragment_inplace_journaled_cow`)
//! - Full-image consistency checker (`verify_integrity`)

use super::*;

/// Category of corruption or inconsistency surfaced by [`DiskManager::scrub`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ScrubIssueKind {
    Block0Header,
    FsckViolation,
    InodeChecksum,
    IndirectBlockChecksum,
    DirectoryBlockChecksum,
    XattrBlockChecksum,
    KvManifestCorrupt,
    KvSstCorrupt,
}

/// Single diagnostic issue recorded by [`DiskManager::scrub`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScrubIssue {
    pub kind: ScrubIssueKind,
    pub inode_id: Option<u64>,
    pub block_id: Option<u64>,
    pub path: Option<String>,
    pub detail: String,
}

/// Detailed report produced by [`DiskManager::scrub`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScrubReport {
    pub is_clean: bool,
    pub metadata_crc_enabled: bool,
    pub fsck: FsckReport,
    pub inodes_checked: u64,
    pub indirect_blocks_checked: u64,
    pub directory_blocks_checked: u64,
    pub xattr_blocks_checked: u64,
    pub kv_manifests_checked: u64,
    pub kv_sst_files_checked: u64,
    pub kv_sst_blocks_checked: u64,
    pub issues: Vec<ScrubIssue>,
}

impl DiskManager {
    /// `true` when this image still stores inodes in the legacy format and would
    /// benefit from [`Self::migrate`].
    pub fn needs_migration(&self) -> bool {
        self.inner
            .read()
            .unwrap()
            .superblock
            .is_legacy_inode_format()
    }

    /// `true` when a previous migration was interrupted and is resumable.
    pub fn migration_in_progress(&self) -> bool {
        self.inner
            .read()
            .unwrap()
            .superblock
            .is_migration_in_progress()
    }

    /// Upgrade a legacy (v1) image to the current inode format, in place.
    ///
    /// # Crash safety
    ///
    /// Inodes are rewritten one at a time, so a crash can leave an image holding
    /// both encodings. That intermediate state is *recorded* rather than ambiguous:
    /// the superblock keeps advertising the legacy version while
    /// [`SuperBlock::migration_cursor`] marks how far the rewrite has progressed,
    /// and readers decode each slot according to its position (see
    /// [`SuperBlock::inode_record_version_for`]). A crash therefore leaves a
    /// readable, resumable image rather than a corrupt one.
    ///
    /// The journal is checkpointed first: a pending `WriteInode` op encoded in the
    /// outgoing format would otherwise be replayed into a rewritten slot and destroy
    /// the record.
    ///
    /// Idempotent — safe to call on an already-current image (returns zero work) and
    /// safe to call again after an interrupted migration.
    pub fn migrate(&self) -> Result<MigrationStats, DiskManagerError> {
        let mut guard = self.inner.write().unwrap();
        guard.ensure_writable()?;
        let from_version = guard.superblock.inode_record_version();
        if !guard.superblock.is_legacy_inode_format() {
            return Ok(MigrationStats {
                from_version,
                to_version: from_version,
                inodes_rewritten: 0,
                already_current: true,
            });
        }

        // Must precede any rewrite: see the doc comment.
        let sb = guard.superblock;
        Self::checkpoint_journal(&mut guard.backing, &sb)?;

        // Snapshot the allocation bitmap so we know which slots are in use.
        let inode_bitmap = guard
            .inode_bitmap_slice()
            .ok_or_else(|| DiskManagerError::Io(std::io::Error::other("inode bitmap not found")))?
            .to_vec();

        let mut cursor = guard.superblock.migration_cursor;
        let mut rewritten = 0u64;

        while cursor < sb.inode_count {
            let inode_id = cursor;
            let bit = inode_id as usize;
            let byte_idx = bit / 8;
            let allocated =
                byte_idx < inode_bitmap.len() && (inode_bitmap[byte_idx] & (1 << (bit % 8)) != 0);

            if allocated {
                // Decode with the *outgoing* format regardless of the cursor: a slot
                // at the cursor has not been rewritten yet.
                let (start, end) = Self::inode_slot_range(&guard, inode_id)?;
                let mut raw = [0u8; crate::inode_format::INODE_SLOT_SIZE];
                guard
                    .backing
                    .read_exact_at(start as u64, &mut raw[..end - start])?;
                let inode = crate::inode_format::decode_v1(&raw[..end - start])?;
                let slot = crate::inode_format::encode_v2(&inode);
                guard.backing.write_all_at(start as u64, &slot)?;
                // Flush the rewritten slot before advancing the durable cursor so a
                // crash never leaves `migration_cursor` pointing past an un-flushed v1 slot.
                guard.backing.flush_range(start, end - start)?;
                rewritten += 1;

                guard.superblock.migration_cursor = inode_id + 1;
                Self::persist_superblock(&mut guard)?;
                guard.backing.flush_range(0, BLOCK_SIZE)?;
            }

            cursor += 1;
        }

        // All slots rewritten: advertise the new format and clear the cursor.
        guard.superblock.migration_cursor = 0;
        guard.superblock.format_version = SuperBlock::FORMAT_VERSION_FIXED_INODE;
        Self::persist_superblock(&mut guard)?;
        guard.backing.flush()?;
        guard.inode_cache.clear();
        guard.bump_all_inode_gens();
        guard.clear_payload_caches();

        Ok(MigrationStats {
            from_version,
            to_version: SuperBlock::FORMAT_VERSION_FIXED_INODE,
            inodes_rewritten: rewritten,
            already_current: false,
        })
    }

    /// Write the in-memory superblock (and `KeyslotTable` header MAC when present) within Block 0
    /// Sector 0 (`<= 512` bytes), committing in-memory MAC updates only after the write succeeds.
    pub(super) fn persist_superblock(guard: &mut DiskManagerInner) -> Result<(), DiskManagerError> {
        guard.ensure_writable()?;
        let mut next_sb = guard.superblock;
        let mut next_keyslots = guard.keyslots.clone();
        if next_sb.encrypted
            && let Some(key) = guard.encryption_key.as_ref()
        {
            if next_sb.has_header_mac()
                || next_sb.encryption_version
                    >= crate::encryption::ENCRYPTION_SCHEME_CONTEXT_BOUND
            {
                next_sb.header_mac =
                    crate::encryption::compute_superblock_mac(key, &next_sb);
            }
            if let Some(ref mut table) = next_keyslots {
                table.recompute_mac(key, &next_sb);
            }
        }
        let (blk0, next_fencing_raw) =
            Self::build_block0_bytes_from_guard(guard, &next_sb, next_keyslots.as_ref())?;
        // Keep `persist_superblock` strictly within Sector 0 (`<= 512` bytes) so `grow`,
        // `shrink`, and `migrate` remain atomic against 512-byte torn-sector power loss:
        // - SuperBlock lives in `[0..126)` and Block 0 extensions live in `[128..256)`.
        // - KeyslotTable header + `table_mac` lives in `[256..304)` (`KEYSLOT_BLOCK_OFFSET + KEYSLOT_HEADER_LEN`).
        // - Unchanged TLV keyslot payloads & zero padding in `[304..4096)` are never rewritten here
        //   (full zero-padded 4 KiB Block 0 rewrites happen in `commit_keyslot_update` on slot mutation).
        let write_len = if next_keyslots.is_some() {
            crate::keyslot::KEYSLOT_BLOCK_OFFSET + crate::keyslot::KEYSLOT_HEADER_LEN
        } else {
            crate::keyslot::KEYSLOT_BLOCK_OFFSET
        };
        debug_assert!(write_len <= 512);
        guard.backing.write_all_at(0, &blk0[..write_len])?;
        guard.superblock = next_sb;
        guard.fencing_slot_raw = next_fencing_raw;
        guard.keyslots = next_keyslots;
        Ok(())
    }

    /// Analyzes disk fragmentation and returns statistics
    ///
    /// Scans the data block bitmap to calculate fragmentation metrics.
    ///
    /// # Returns
    /// `FragmentationStats` containing detailed fragmentation information
    /// Analyzes disk fragmentation and returns statistics
    ///
    /// Scans the data block bitmap to calculate fragmentation metrics.
    ///
    /// # Returns
    /// `FragmentationStats` containing detailed fragmentation information
    pub fn analyze_fragmentation(&self) -> Result<FragmentationStats, DiskManagerError> {
        let guard = self.inner.read().unwrap();
        Self::analyze_fragmentation_internal(&guard)
    }

    /// Fragmentation analysis driven by an `Arc<InnerLock>`.
    pub(crate) fn analyze_fragmentation_on(
        inner: &Arc<InnerLock>,
    ) -> Result<FragmentationStats, DiskManagerError> {
        let guard = inner.read().unwrap();
        Self::analyze_fragmentation_internal(&guard)
    }
}

/// Streaming 64-bit word scanner for computing [`FragmentationStats`] across either a single
/// contiguous bitmap slice (`Mmap`) or 4 KiB bitmap pages (`FileIo` lazy/paged mode).
pub(crate) struct FragmentationScanState {
    used_blocks: usize,
    free_runs: usize,
    current_run_len: usize,
    largest_free_run: usize,
    total_gap_size: usize,
    in_free_run: bool,
}

impl FragmentationScanState {
    #[inline]
    pub(crate) fn new() -> Self {
        Self {
            used_blocks: 0,
            free_runs: 0,
            current_run_len: 0,
            largest_free_run: 0,
            total_gap_size: 0,
            in_free_run: false,
        }
    }

    pub(crate) fn feed_slice(&mut self, bitmap_slice: &[u8], bits: usize) {
        let bits = bits.min(bitmap_slice.len().saturating_mul(8));
        if bits == 0 {
            return;
        }
        let num_words = bits / 64;
        let rem_bits = bits % 64;
        let (chunks, _) = bitmap_slice.as_chunks::<8>();

        for chunk in chunks.iter().take(num_words) {
            let word = u64::from_le_bytes(*chunk);
            if word == 0 {
                if !self.in_free_run {
                    self.free_runs += 1;
                    self.in_free_run = true;
                }
                self.current_run_len += 64;
            } else if word == u64::MAX {
                self.used_blocks += 64;
                if self.in_free_run {
                    self.total_gap_size += self.current_run_len;
                    self.largest_free_run = self.largest_free_run.max(self.current_run_len);
                    self.in_free_run = false;
                    self.current_run_len = 0;
                }
            } else {
                self.used_blocks += word.count_ones() as usize;
                for bit in 0..64 {
                    let is_free = (word & (1u64 << bit)) == 0;
                    if is_free {
                        if !self.in_free_run {
                            self.free_runs += 1;
                            self.in_free_run = true;
                        }
                        self.current_run_len += 1;
                    } else if self.in_free_run {
                        self.total_gap_size += self.current_run_len;
                        self.largest_free_run = self.largest_free_run.max(self.current_run_len);
                        self.in_free_run = false;
                        self.current_run_len = 0;
                    }
                }
            }
        }

        if rem_bits > 0 {
            let bitmap = crate::bitmap::BitmapRef::new(bitmap_slice);
            let base_idx = num_words * 64;
            for i in base_idx..bits {
                let is_free = !bitmap.get(i);
                if is_free {
                    if !self.in_free_run {
                        self.free_runs += 1;
                        self.in_free_run = true;
                    }
                    self.current_run_len += 1;
                } else {
                    self.used_blocks += 1;
                    if self.in_free_run {
                        self.total_gap_size += self.current_run_len;
                        self.largest_free_run = self.largest_free_run.max(self.current_run_len);
                        self.in_free_run = false;
                        self.current_run_len = 0;
                    }
                }
            }
        }
    }

    /// Returns `(used_blocks, free_blocks, free_runs, largest_free_run, total_gap_size)`
    /// without invoking floating-point arithmetic.
    pub(crate) fn counts(&self, total_blocks: usize) -> (usize, usize, usize, usize, usize) {
        let mut free_runs = self.free_runs;
        let mut largest_free_run = self.largest_free_run;
        let mut total_gap_size = self.total_gap_size;
        if self.in_free_run {
            total_gap_size += self.current_run_len;
            largest_free_run = largest_free_run.max(self.current_run_len);
            let _ = &mut free_runs;
        }
        let free_blocks = total_blocks.saturating_sub(self.used_blocks);
        (
            self.used_blocks,
            free_blocks,
            free_runs,
            largest_free_run,
            total_gap_size,
        )
    }

    pub(crate) fn finish(self, total_blocks: usize) -> FragmentationStats {
        let (used_blocks, free_blocks, free_runs, largest_free_run, total_gap_size) =
            self.counts(total_blocks);

        let avg_gap_size = if free_runs > 0 {
            total_gap_size as f64 / free_runs as f64
        } else {
            0.0
        };

        let fragmentation_ratio = if free_blocks > 0 && free_runs > 1 {
            (free_runs - 1) as f64 / (free_blocks - 1).max(1) as f64
        } else {
            0.0
        };

        FragmentationStats {
            total_blocks,
            used_blocks,
            free_blocks,
            free_runs,
            largest_free_run,
            avg_gap_size,
            fragmentation_ratio,
        }
    }
}

impl DiskManager {
    pub(super) fn analyze_fragmentation_parts(
        backing: &crate::storage::ImageBacking,
        sb: &SuperBlock,
    ) -> Result<FragmentationStats, DiskManagerError> {
        let total_blocks = sb.block_count.saturating_sub(sb.data_block_start) as usize;
        let mut rem = total_blocks;
        let mut scanner = FragmentationScanState::new();
        backing
            .for_each_data_bitmap_chunk(sb, |chunk| {
                if rem == 0 {
                    return;
                }
                let take_bits = rem.min(chunk.len().saturating_mul(8));
                scanner.feed_slice(chunk, take_bits);
                rem -= take_bits;
            })
            .map_err(DiskManagerError::Io)?;
        Ok(scanner.finish(total_blocks))
    }

    pub(crate) fn analyze_fragmentation_internal(
        guard: &DiskManagerInner,
    ) -> Result<FragmentationStats, DiskManagerError> {
        Self::analyze_fragmentation_parts(&guard.backing, &guard.superblock)
    }

    #[inline]
    fn corrupt_defrag_err(msg: &'static str) -> DiskManagerError {
        DiskManagerError::Io(std::io::Error::new(std::io::ErrorKind::InvalidData, msg))
    }

    /// Collects all physical block IDs for an inode split into:
    /// 1. `payload_blocks`: data/directory blocks in logical order
    /// 2. `indirect_blocks`: pointer table blocks (SIB, DIB, TIB)
    ///
    /// Validates every leaf/span and indirect pointer stays inside the data area and breaks
    /// cyclic or duplicated indirect references on corrupted images.
    fn collect_inode_block_layout(
        guard: &DiskManagerInner,
        inode: &Inode,
    ) -> Result<(Vec<u64>, Vec<u64>), DiskManagerError> {
        let mut payload_blocks = Vec::new();
        let mut indirect_blocks = Vec::new();
        let max_blocks = guard
            .superblock
            .block_count
            .saturating_sub(guard.superblock.data_block_start) as usize;
        let mut visited_indirects = FxHashSet::default();

        // A seekable 64K file does not store raw block ids in its
        // pointer slots but packed `ChunkEntry` values, whose payload is a
        // *run* of contiguous blocks. Treating the packed value as a block id
        // would relocate the wrong blocks (or none at all) and destroy the
        // file.
        let is_seekable = inode.flags & crate::inode::INODE_FLAG_SEEKABLE_64K != 0;

        // Expands a pointer slot into the blocks it addresses after validating boundaries.
        let push_leaf = |raw: u64, payload_blocks: &mut Vec<u64>| -> Result<(), DiskManagerError> {
            if raw == 0 {
                return Ok(());
            }
            if is_seekable {
                let entry = crate::inode::ChunkEntry(raw);
                if entry.is_empty() {
                    return Ok(());
                }
                let start = entry.start_block() as u64;
                let count = entry.block_count() as u64;
                if count == 0
                    || start.checked_add(count).is_none()
                    || !guard.is_data_block(start)
                    || !guard.is_data_block(start + count - 1)
                    || payload_blocks.len().saturating_add(count as usize) > max_blocks
                {
                    return Err(Self::corrupt_defrag_err(
                        "Seekable chunk span outside data area during defragmentation",
                    ));
                }
                for i in 0..count {
                    payload_blocks.push(start + i);
                }
            } else {
                if !guard.is_data_block(raw) || payload_blocks.len() >= max_blocks {
                    return Err(Self::corrupt_defrag_err(
                        "Block pointer outside data area during defragmentation",
                    ));
                }
                payload_blocks.push(raw);
            }
            Ok(())
        };

        let mut visit_indirect = |blk: u64| -> Result<(), DiskManagerError> {
            if !guard.is_data_block(blk)
                || !visited_indirects.insert(blk)
                || indirect_blocks.len() >= max_blocks
            {
                return Err(Self::corrupt_defrag_err(
                    "Invalid or cyclic indirect block pointer during defragmentation",
                ));
            }
            indirect_blocks.push(blk);
            Ok(())
        };

        let ptrs_fanout = guard.backing.ptrs_per_block();
        let read_ptrs = |blk: u64| -> Result<[u64; 512], DiskManagerError> {
            guard
                .backing
                .with_indirect_block(blk, |slice| {
                    let mut out = [0u64; 512];
                    let count = ptrs_fanout.min(slice.len() / 8);
                    for (dst, chunk) in out[..count]
                        .iter_mut()
                        .zip(slice[..count * 8].as_chunks::<8>().0.iter())
                    {
                        *dst = u64::from_le_bytes(*chunk);
                    }
                    out
                })
                .map_err(|_| Self::corrupt_defrag_err("Unreadable or corrupt indirect block"))
        };

        // 1. Direct blocks (0..10)
        for i in 0..10 {
            push_leaf(inode.blocks[i], &mut payload_blocks)?;
        }

        // 2. Single Indirect block (10)
        let sib_id = inode.blocks[10];
        if sib_id != 0 {
            visit_indirect(sib_id)?;
            for &blk in &read_ptrs(sib_id)?[..ptrs_fanout] {
                push_leaf(blk, &mut payload_blocks)?;
            }
        }

        // 3. Double Indirect block (11)
        let dib_id = inode.blocks[11];
        if dib_id != 0 {
            visit_indirect(dib_id)?;
            for &sib in &read_ptrs(dib_id)?[..ptrs_fanout] {
                if sib == 0 {
                    continue;
                }
                visit_indirect(sib)?;
                for &blk in &read_ptrs(sib)?[..ptrs_fanout] {
                    push_leaf(blk, &mut payload_blocks)?;
                }
            }
        }

        // 4. Triple Indirect block
        let tib_id = inode.triple_indirect;
        if tib_id != 0 {
            visit_indirect(tib_id)?;
            for &dib in &read_ptrs(tib_id)?[..ptrs_fanout] {
                if dib == 0 {
                    continue;
                }
                visit_indirect(dib)?;
                for &sib in &read_ptrs(dib)?[..ptrs_fanout] {
                    if sib == 0 {
                        continue;
                    }
                    visit_indirect(sib)?;
                    for &blk in &read_ptrs(sib)?[..ptrs_fanout] {
                        push_leaf(blk, &mut payload_blocks)?;
                    }
                }
            }
        }

        if inode.xattr_block != 0 {
            if !guard.is_data_block(inode.xattr_block) {
                return Err(Self::corrupt_defrag_err(
                    "xattr block pointer outside data area during defragmentation",
                ));
            }
            payload_blocks.push(inode.xattr_block);
        }

        Ok((payload_blocks, indirect_blocks))
    }

    /// Defragments the filesystem by reorganizing files contiguously
    ///
    /// # Arguments
    /// * `source_path` - Path to the source image file
    /// * `mode` - Defragmentation mode (Safe or InPlace)
    /// * `output_path` - Optional output path for safe mode (defaults to source_path.defrag.tmp)
    ///
    /// # Returns
    /// Statistics about the defragmentation operation
    pub fn defragment(
        &self,
        source_path: &str,
        mode: DefragMode,
        output_path: Option<&str>,
    ) -> Result<DefragStats, DiskManagerError> {
        if self.is_read_only() {
            return Err(DiskManagerError::ReadOnly);
        }
        let backing = self.backing_path();
        let canonical_source = std::fs::canonicalize(source_path).map_err(DiskManagerError::Io)?;
        if canonical_source != backing {
            return Err(DiskManagerError::Io(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                format!(
                    "Defragment source path ({:?}) does not match opened disk image ({:?})",
                    canonical_source, backing
                ),
            )));
        }

        if let Some(out) = output_path {
            let out_path = Path::new(out);
            if out.is_empty()
                || out_path
                    .components()
                    .any(|c| c == std::path::Component::ParentDir)
            {
                return Err(DiskManagerError::Io(std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    "Invalid defragment output path",
                )));
            }
            let out_parent = match out_path.parent() {
                Some(p) if !p.as_os_str().is_empty() => p,
                _ => Path::new("."),
            };
            let canonical_out_parent =
                std::fs::canonicalize(out_parent).map_err(DiskManagerError::Io)?;
            let backing_parent = match backing.parent() {
                Some(p) if !p.as_os_str().is_empty() => p,
                _ => Path::new("."),
            };
            let canonical_backing_parent = std::fs::canonicalize(backing_parent)
                .unwrap_or_else(|_| backing_parent.to_path_buf());
            if canonical_out_parent != canonical_backing_parent {
                return Err(DiskManagerError::Io(std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    "Defragment output path must reside in the same directory as the disk image",
                )));
            }
            if let Ok(canon_out) = std::fs::canonicalize(out_path)
                && canon_out == backing
            {
                return Err(DiskManagerError::Io(std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    "Defragment output path cannot overwrite the source image directly",
                )));
            }
        }

        match mode {
            DefragMode::Safe => self.defragment_safe(source_path, output_path),
            DefragMode::InPlace => self.defragment_inplace(),
        }
    }

    /// Safe defragmentation: plans physical block/chunk compaction across live allocated inodes,
    /// streams data runs into a locked sibling image with bounded 1 MiB scratch (preserving sparse
    /// holes, timestamps, and pre-encoded compressed/encrypted frames), verifies integrity, and
    /// atomically swaps the live handle.
    fn defragment_safe(
        &self,
        _source_path: &str,
        output_path: Option<&str>,
    ) -> Result<DefragStats, DiskManagerError> {
        use std::os::unix::fs::OpenOptionsExt;

        struct DefragTempPathGuard(Option<PathBuf>);
        impl Drop for DefragTempPathGuard {
            fn drop(&mut self) {
                if let Some(ref p) = self.0 {
                    let _ = std::fs::remove_file(p);
                }
            }
        }

        static DEFRAG_TMP_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

        let mut guard = self.inner.write().unwrap();
        guard.ensure_writable()?;

        // Quiesce dirty ranges, backing pages, and pending WAL transactions before snapshotting.
        guard.drain_pending_async_ranges_internal();
        guard.backing.flush()?;
        let sb = guard.superblock;
        if sb.has_journal_layout() {
            let bs = sb.block_size as u64;
            {
                let mut region = guard.backing.journal_region_mut(&sb)?;
                let mut ring = crate::journal::JournalRing::open(&mut region, bs)?;
                ring.checkpoint();
                ring.persist();
                region.mark_header_only();
                region.flush_writeback()?;
            }
            Self::sync_journal_region(&guard)?;
        }

        let stats_before = Self::analyze_fragmentation_internal(&guard)?;
        let storage_mode = guard.backing.mode();
        let total_len = guard.backing.len();

        // Collect all currently allocated inode IDs and plan contiguous physical compaction.
        let mut allocated_ids = Vec::new();
        if let Some(ib_slice) = guard.inode_bitmap_slice() {
            let bm = crate::bitmap::BitmapRef::new(ib_slice);
            bm.for_each_set_bit(sb.usable_inode_count() as usize, |idx| {
                allocated_ids.push(idx as u64);
            });
        }
        let plan =
            Self::plan_physical_relayout(&guard, &allocated_ids, sb.data_block_start, sb.block_count)?;
        let files_processed = plan.files_processed;
        let bytes_moved = plan.blocks_relocated.saturating_mul(BLOCK_SIZE as u64);

        let temp_path: PathBuf = if let Some(out) = output_path {
            PathBuf::from(out)
        } else {
            let seq = DEFRAG_TMP_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let name = guard
                .backing_path
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("oifs.img");
            let tmp_name = format!(".{name}.defrag.{}.{seq}.tmp", std::process::id());
            match guard.backing_path.parent() {
                Some(dir) if !dir.as_os_str().is_empty() => dir.join(tmp_name),
                _ => PathBuf::from(tmp_name),
            }
        };

        // Atomically create a private temp file (refusing existing files and symlinks) and lock it
        // continuously until atomic rename so no external process can mount an unlocked swap target.
        let mut create_opts = OpenOptions::new();
        create_opts.read(true).write(true).create_new(true);
        #[cfg(unix)]
        create_opts
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW);
        let tmp_file = create_opts.open(&temp_path)?;
        let mut tmp_guard = DefragTempPathGuard(Some(temp_path.clone()));
        tmp_file.set_len(total_len as u64)?;
        let tmp_file = super::HeldFileLock::acquire_exclusive(tmp_file)?;

        // Step 1: Copy Block 0 verbatim (preserving SuperBlock, header_mac, and KeyslotTable).
        let mut blk0 = [0u8; BLOCK_SIZE];
        guard.backing.read_exact_at(0, &mut blk0)?;
        crate::storage::file_write_all_at(&tmp_file, 0, &blk0)?;

        // Step 2: Stream coalesced physical data/directory/chunk runs via bounded 1 MiB scratch.
        super::resize::copy_relayout_runs(&guard.backing, &tmp_file, &plan.copy_runs)?;

        // Step 3: Write rewritten indirect pointer blocks.
        for (new_ind_blk, buf) in &plan.ind_blocks {
            crate::storage::file_write_all_at(&tmp_file, new_ind_blk * BLOCK_SIZE as u64, buf)?;
        }

        // Step 4: Write all allocated inode slots (supporting v1, v2, v3, and mid-migration) and
        // build compacted inode/data bitmaps.
        let inode_tbl_off = sb.inode_table_block * BLOCK_SIZE as u64;
        let mut new_ib = vec![0u8; sb.inode_bitmap_blocks() as usize * BLOCK_SIZE];
        for (inode_id, inode) in &plan.updated_inodes {
            let slot = Self::build_inode_post_image(&guard, *inode_id, inode)?;
            let off = inode_tbl_off + inode_id * crate::inode_format::INODE_SLOT_SIZE as u64;
            crate::storage::file_write_all_at(&tmp_file, off, &slot)?;
            let mut bm = crate::bitmap::Bitmap::new(&mut new_ib);
            bm.set(*inode_id as usize);
        }
        crate::storage::file_write_all_at(
            &tmp_file,
            sb.inode_bitmap_block * BLOCK_SIZE as u64,
            &new_ib,
        )?;

        let mut new_db = vec![0u8; sb.data_bitmap_blocks() as usize * BLOCK_SIZE];
        let total_used_data = plan.next_target.saturating_sub(sb.data_block_start) as usize;
        if total_used_data > 0 {
            let mut bm = crate::bitmap::Bitmap::new(&mut new_db);
            bm.set_range(0, total_used_data);
        }
        crate::storage::file_write_all_at(
            &tmp_file,
            sb.data_bitmap_block * BLOCK_SIZE as u64,
            &new_db,
        )?;

        // Step 5: Write clean WAL region if journaled.
        if sb.has_journal_layout() {
            let mut j_buf =
                vec![0u8; crate::journal::JOURNAL_RESERVED_BLOCKS as usize * BLOCK_SIZE];
            {
                let mut ring = crate::journal::JournalRing::create(&mut j_buf, BLOCK_SIZE as u64)
                    .map_err(DiskManagerError::Journal)?;
                ring.mark_clean_shutdown();
            }
            crate::storage::file_write_all_at(
                &tmp_file,
                sb.journal_header_block() * BLOCK_SIZE as u64,
                &j_buf,
            )?;
        }
        crate::retry_eintr(|| tmp_file.sync_all())?;

        // Step 6: Open new backing, validate geometry, run structural fsck BEFORE atomic swap.
        let mut new_backing = crate::storage::ImageBacking::open(&tmp_file, storage_mode)?;
        let mut sb_buf = [0u8; BLOCK_SIZE];
        new_backing.read_exact_at(0, &mut sb_buf)?;
        let new_sb: SuperBlock = bincode::deserialize(&sb_buf)?;
        new_sb
            .validate(new_backing.len())
            .map_err(DiskManagerError::CorruptedSuperblock)?;
        let new_keyslots = crate::keyslot::KeyslotTable::decode_from_block0(&sb_buf)
            .map_err(DiskManagerError::CorruptedSuperblock)?;
        new_backing.set_metadata_crc(guard.backing.metadata_crc());
        new_backing.configure_regions(&new_sb)?;

        let fsck = Self::verify_integrity_parts(&new_backing, &new_sb)?;
        if !fsck.is_clean {
            return Err(DiskManagerError::Io(std::io::Error::other(format!(
                "Safe defragmentation integrity check failed: {:?}",
                fsck
            ))));
        }
        let stats_after = Self::analyze_fragmentation_parts(&new_backing, &new_sb)?;

        std::fs::rename(&temp_path, &guard.backing_path)?;
        tmp_guard.0 = None;
        if let Some(parent) = guard.backing_path.parent()
            && !parent.as_os_str().is_empty()
            && let Ok(dir_f) = File::open(parent)
        {
            let _ = dir_f.sync_all();
        }

        let old_file = std::mem::replace(&mut guard.file, tmp_file.into_file());
        Self::unlock_whole_file(&old_file);
        new_backing.set_metrics(Arc::clone(&guard.metrics));
        guard.backing = new_backing;
        guard.superblock = new_sb;
        guard.keyslots = new_keyslots;
        guard.free_block_hint = if plan.next_target >= new_sb.block_count {
            new_sb.data_block_start
        } else {
            plan.next_target
        };
        guard.free_inode_hint = 0;
        guard.inode_cache = BoundedInodeCache::with_capacity(INODE_CACHE_CAPACITY);
        guard.dir_cache.clear();
        guard.clear_payload_caches();
        guard.bump_all_inode_gens();

        Ok(DefragStats {
            files_processed,
            bytes_moved,
            blocks_freed: stats_before
                .free_runs
                .saturating_sub(stats_after.free_runs),
            frag_before: stats_before.fragmentation_ratio,
            frag_after: stats_after.fragmentation_ratio,
        })
    }

    /// In-place defragmentation: directly compacts and reorganizes physical data blocks
    /// within the existing image without allocating duplicate temporary files.
    fn defragment_inplace(&self) -> Result<DefragStats, DiskManagerError> {
        Self::defragment_inplace_on(&self.inner)
    }

    /// In-place defragmentation driven by an `Arc<InnerLock>`.
    ///
    /// Exposed separately from [`Self::defragment_inplace`] so the background
    /// auto-defrag coordinator can run a pass without owning a `DiskManager`.
    pub(crate) fn defragment_inplace_on(
        inner: &Arc<InnerLock>,
    ) -> Result<DefragStats, DiskManagerError> {
        let mut guard = inner.write().unwrap();
        guard.ensure_writable()?;
        let stats_before = Self::analyze_fragmentation_internal(&guard)?;

        // Exact zero-fragmentation short-circuit when all allocated blocks occupy
        // `[0..used_blocks)` and all free blocks occupy `[used_blocks..total_blocks)`.
        let already_compacted = stats_before.used_blocks == 0
            || stats_before.used_blocks == stats_before.total_blocks
            || (stats_before.free_runs == 1 && {
                guard.data_bitmap_slice().is_some_and(|s| {
                    !crate::bitmap::BitmapRef::new(s).get(stats_before.total_blocks - 1)
                })
            });
        if already_compacted {
            return Ok(DefragStats {
                files_processed: 0,
                bytes_moved: 0,
                blocks_freed: 0,
                frag_before: stats_before.fragmentation_ratio,
                frag_after: stats_before.fragmentation_ratio,
            });
        }

        let sb = guard.superblock;
        let is_journaled = sb.has_journal_layout();
        let bs = sb.block_size as u64;

        // Phase 0: If journaled, pre-defrag quiesce:
        // 1. Drain pending async ranges (RangeAsync durability mode).
        // 2. Flush dirty pages to disk so in-place data matches previous WAL commits.
        // 3. Checkpoint WAL to head so the WAL ring is clean (used() == 0).
        if is_journaled {
            guard.drain_pending_async_ranges_internal();
            guard.backing.flush()?;
            {
                let mut region = guard.backing.journal_region_mut(&sb)?;
                let mut ring = crate::journal::JournalRing::open(&mut region, bs)?;
                ring.checkpoint();
                ring.persist();
                region.mark_header_only();
                region.flush_writeback()?;
            }
            Self::sync_journal_region(&guard)?;
        }

        // 1. Collect and decode all active allocated inodes in a single pass without
        //    thrashing `inode_cache`.
        let mut allocated_ids = Vec::new();
        if let Some(bitmap_slice) = guard.inode_bitmap_slice() {
            let bitmap = crate::bitmap::BitmapRef::new(bitmap_slice);
            bitmap.for_each_set_bit(sb.inode_count as usize, |idx| {
                allocated_ids.push(idx as u64);
            });
        }

        let mut dir_inodes: Vec<(u64, Inode)> = Vec::new();
        let mut file_inodes: Vec<(u64, Inode)> = Vec::new();
        let mut other_inodes: Vec<(u64, Inode)> = Vec::new();
        for inode_id in allocated_ids {
            let inode = Self::read_inode_uncached(&guard, inode_id)?;
            if inode.mode == crate::inode::FileType::Directory {
                dir_inodes.push((inode_id, inode));
            } else if inode.mode == crate::inode::FileType::File
                && (inode.size > 0
                    || inode.compressed_size > 0
                    || inode.blocks.iter().any(|&b| b != 0)
                    || inode.triple_indirect != 0
                    || inode.xattr_block != 0)
            {
                file_inodes.push((inode_id, inode));
            } else {
                other_inodes.push((inode_id, inode));
            }
        }
        let files_processed = file_inodes.len();

        let res = if is_journaled {
            Self::defragment_inplace_journaled_cow(&mut guard, dir_inodes, file_inodes)
        } else {
            Self::defragment_inplace_legacy(
                &mut guard,
                &stats_before,
                dir_inodes,
                file_inodes,
                other_inodes,
            )
        };
        let bytes_moved = match res {
            Ok(n) => n,
            Err(e) => {
                guard.dir_cache.clear();
                guard.clear_payload_caches();
                guard.bump_all_inode_gens();
                guard.free_block_hint = guard.superblock.data_block_start;
                return Err(e);
            }
        };

        // Fragmentation after
        let stats_after = Self::analyze_fragmentation_internal(&guard)?;
        drop(guard);

        // Verify filesystem consistency
        let fsck = Self::verify_integrity_on(inner)?;
        if !fsck.is_clean {
            return Err(DiskManagerError::Io(std::io::Error::other(format!(
                "In-place defragmentation integrity check failed: {:?}",
                fsck
            ))));
        }

        Ok(DefragStats {
            files_processed,
            bytes_moved,
            blocks_freed: stats_before.free_runs.saturating_sub(stats_after.free_runs),
            frag_before: stats_before.fragmentation_ratio,
            frag_after: stats_after.fragmentation_ratio,
        })
    }

    /// Legacy non-journaled in-place defragmentation using cycle-aware permutation.
    fn defragment_inplace_legacy(
        guard: &mut DiskManagerInner,
        stats_before: &FragmentationStats,
        mut dir_inodes: Vec<(u64, Inode)>,
        mut file_inodes: Vec<(u64, Inode)>,
        mut other_inodes: Vec<(u64, Inode)>,
    ) -> Result<u64, DiskManagerError> {
        // 2. Compute contiguous target locations for all blocks
        let max_target = guard.superblock.block_count;
        let mut next_target = guard.superblock.data_block_start;
        let mut old_to_new: FxHashMap<u64, u64> =
            FxHashMap::with_capacity_and_hasher(stats_before.used_blocks, Default::default());
        let mut all_indirect_blocks: FxHashSet<u64> = FxHashSet::default();

        // Place directory blocks first
        for (_, inode) in &dir_inodes {
            let (payloads, indirects) = Self::collect_inode_block_layout(guard, inode)?;
            for blk in payloads {
                if old_to_new.contains_key(&blk) || next_target >= max_target {
                    return Err(Self::corrupt_defrag_err(
                        "Cross-linked or out-of-bounds payload block during defragmentation",
                    ));
                }
                old_to_new.insert(blk, next_target);
                next_target += 1;
            }
            for ind in indirects {
                if old_to_new.contains_key(&ind) || next_target >= max_target {
                    return Err(Self::corrupt_defrag_err(
                        "Cross-linked or out-of-bounds indirect block during defragmentation",
                    ));
                }
                all_indirect_blocks.insert(ind);
                old_to_new.insert(ind, next_target);
                next_target += 1;
            }
        }

        // Place regular file blocks next (including seekable 64K ChunkEntry runs)
        let mut chunk_entries: Vec<(u64, crate::inode::ChunkEntry)> = Vec::new();
        for (_, inode) in &file_inodes {
            let (payloads, indirects) = Self::collect_inode_block_layout(guard, inode)?;
            for blk in payloads {
                if old_to_new.contains_key(&blk) || next_target >= max_target {
                    return Err(Self::corrupt_defrag_err(
                        "Cross-linked or out-of-bounds payload block during defragmentation",
                    ));
                }
                old_to_new.insert(blk, next_target);
                next_target += 1;
            }
            for ind in indirects {
                if old_to_new.contains_key(&ind) || next_target >= max_target {
                    return Err(Self::corrupt_defrag_err(
                        "Cross-linked or out-of-bounds indirect block during defragmentation",
                    ));
                }
                all_indirect_blocks.insert(ind);
                old_to_new.insert(ind, next_target);
                next_target += 1;
            }
            chunk_entries.extend(Self::collect_chunk_entries(guard, inode)?);
        }

        let mut old_entry_to_new: FxHashMap<u64, u64> = FxHashMap::default();
        for (packed, entry) in &chunk_entries {
            let Some(&new_start) = old_to_new.get(&(entry.start_block() as u64)) else {
                continue;
            };
            old_entry_to_new.insert(
                *packed,
                crate::inode::ChunkEntry::new(
                    Self::chunk_start_u32(new_start)?,
                    entry.block_count(),
                    entry.flags(),
                    entry.compressed_len(),
                )
                .0,
            );
        }

        // 3. Filter blocks that need to move
        let mut pending: FxHashMap<u64, u64> = old_to_new
            .iter()
            .filter_map(|(&s, &d)| if s != d { Some((s, d)) } else { None })
            .collect();

        let num_moves = pending.len();
        let bytes_moved = num_moves as u64 * BLOCK_SIZE as u64;

        if pending.is_empty() {
            return Ok(0);
        }

        // 4. Cycle-aware block permutation
        let mut occupied: FxHashSet<u64> = pending.keys().copied().collect();
        let mut incoming: FxHashMap<u64, u64> = pending.iter().map(|(&s, &d)| (d, s)).collect();
        let mut free_targets: Vec<u64> = pending
            .iter()
            .filter_map(|(&s, &d)| {
                if !occupied.contains(&d) {
                    Some(s)
                } else {
                    None
                }
            })
            .collect();

        while !pending.is_empty() {
            if let Some(src) = free_targets.pop() {
                if let Some(dst) = pending.remove(&src) {
                    guard.backing.copy_block(src, dst)?;
                    occupied.remove(&src);
                    incoming.remove(&dst);

                    if let Some(&prev_src) = incoming.get(&src) {
                        free_targets.push(prev_src);
                    }
                }
            } else {
                let (&leader_src, _) = pending.iter().next().unwrap();
                let mut scratch = [0u8; BLOCK_SIZE];
                let leader_off = leader_src * BLOCK_SIZE as u64;
                guard.backing.read_exact_at(leader_off, &mut scratch)?;
                occupied.remove(&leader_src);

                let mut curr_dest = leader_src;
                while let Some(&curr_src) = incoming.get(&curr_dest) {
                    if curr_src == leader_src {
                        break;
                    }
                    guard.backing.copy_block(curr_src, curr_dest)?;

                    pending.remove(&curr_src);
                    occupied.remove(&curr_src);
                    incoming.remove(&curr_dest);

                    curr_dest = curr_src;
                }

                let final_off = curr_dest * BLOCK_SIZE as u64;
                guard.backing.write_all_at(final_off, &scratch)?;
                pending.remove(&leader_src);
                incoming.remove(&curr_dest);
            }
        }

        // 5. Update inode block pointers
        let lookup_new = |value: u64| -> Option<u64> {
            old_to_new
                .get(&value)
                .copied()
                .or_else(|| old_entry_to_new.get(&value).copied())
        };
        for (inode_id, inode) in dir_inodes
            .iter_mut()
            .chain(file_inodes.iter_mut())
            .chain(other_inodes.iter_mut())
        {
            let mut modified = false;
            for i in 0..10 {
                if inode.blocks[i] != 0
                    && let Some(new_blk) = lookup_new(inode.blocks[i])
                {
                    inode.blocks[i] = new_blk;
                    modified = true;
                }
            }
            if inode.blocks[10] != 0
                && let Some(&new_sib) = old_to_new.get(&inode.blocks[10])
            {
                inode.blocks[10] = new_sib;
                modified = true;
            }
            if inode.blocks[11] != 0
                && let Some(&new_dib) = old_to_new.get(&inode.blocks[11])
            {
                inode.blocks[11] = new_dib;
                modified = true;
            }
            if inode.triple_indirect != 0
                && let Some(&new_tib) = old_to_new.get(&inode.triple_indirect)
            {
                inode.triple_indirect = new_tib;
                modified = true;
            }
            if inode.xattr_block != 0
                && let Some(&new_xb) = old_to_new.get(&inode.xattr_block)
            {
                inode.xattr_block = new_xb;
                modified = true;
            }
            if modified {
                Self::write_inode_internal(guard, *inode_id, inode)?;
            }
        }

        // 6. Update indirect block pointers
        let ptrs_fanout = guard.backing.ptrs_per_block();
        let metadata_crc = guard.backing.metadata_crc();
        for &old_ind_blk in &all_indirect_blocks {
            let new_ind_blk = *old_to_new.get(&old_ind_blk).unwrap_or(&old_ind_blk);
            let _ = guard.backing.with_block_mut(new_ind_blk, |slice| {
                for chunk in slice[..ptrs_fanout * 8].as_chunks_mut::<8>().0 {
                    let ptr = u64::from_le_bytes(*chunk);
                    if ptr != 0
                        && let Some(new_ptr) = lookup_new(ptr)
                    {
                        *chunk = new_ptr.to_le_bytes();
                    }
                }
                if metadata_crc {
                    crate::inode::seal_indirect_block(slice);
                }
            });
        }

        // 7. Update data bitmap via word-aligned `set_range`
        let total_used = (next_target - guard.superblock.data_block_start) as usize;
        if let Some(mut bitmap_slice) = guard.data_bitmap_slice_mut() {
            bitmap_slice.fill(0);
            let mut bitmap = crate::bitmap::Bitmap::new(&mut bitmap_slice);
            bitmap.set_range(0, total_used);
            bitmap_slice.set_dirty_full();
            bitmap_slice.flush_writeback()?;
        }

        // 8. Update hints & remap cached directory block IDs in place
        guard.free_block_hint = next_target;
        Self::remap_dir_cache_and_clear_payloads(guard, &old_to_new);
        match guard.durability_mode() {
            DurabilityMode::Lazy => {}
            DurabilityMode::Strict => {
                guard.backing.flush()?;
            }
            DurabilityMode::RangeAsync | DurabilityMode::LegacyWholeMmapAsync => {
                let _ = guard.backing.flush_async();
            }
        }
        Ok(bytes_moved)
    }

    /// WAL-atomic round-based copy-on-write in-place defragmentation.
    ///
    /// Every round copies blocks exclusively into currently free blocks, flushes
    /// those destination blocks, commits a single bounded WAL transaction (never
    /// overflowing the ring), applies the metadata updates via `apply_journal_ops`,
    /// flushes metadata, and checkpoints the WAL before the next round reuses the
    /// freed source blocks.
    fn defragment_inplace_journaled_cow(
        guard: &mut DiskManagerInner,
        dir_inodes: Vec<(u64, Inode)>,
        file_inodes: Vec<(u64, Inode)>,
    ) -> Result<u64, DiskManagerError> {
        #[derive(Clone, Copy)]
        enum UnitOwner {
            InodeDirect {
                inode_idx: usize,
                slot: usize,
            },
            InodeSib {
                inode_idx: usize,
            },
            InodeDib {
                inode_idx: usize,
            },
            InodeTib {
                inode_idx: usize,
            },
            InodeXattr {
                inode_idx: usize,
            },
            IndirectSlot {
                parent_ind_idx: usize,
                slot_idx: usize,
            },
        }

        struct RelocUnit {
            curr_start: u64,
            block_count: u64,
            target_start: u64,
            owner: UnitOwner,
            chunk_entry: Option<crate::inode::ChunkEntry>,
            self_ind_idx: Option<usize>,
        }

        let sb = guard.superblock;
        let bs = sb.block_size as u64;
        let db_start = sb.data_block_start;
        let max_target = sb.block_count;
        let total_data = sb.block_count.saturating_sub(db_start) as usize;

        let mut inodes: Vec<(u64, Inode)> = dir_inodes;
        inodes.extend(file_inodes);

        let mut units: Vec<RelocUnit> = Vec::new();
        let mut indirect_blocks: Vec<u64> = Vec::new();
        let mut old_to_new: FxHashMap<u64, u64> = FxHashMap::default();
        let mut visited_indirects: FxHashSet<u64> = FxHashSet::default();
        let mut next_target = db_start;

        let ptrs_fanout = guard.backing.ptrs_per_block();
        let read_slots =
            |backing: &crate::storage::ImageBacking, blk: u64| -> Result<[u64; 512], DiskManagerError> {
                Ok(backing.with_indirect_block(blk, |s| {
                    let mut out = [0u64; 512];
                    let count = ptrs_fanout.min(s.len() / 8);
                    for (dst, chunk) in out[..count]
                        .iter_mut()
                        .zip(s[..count * 8].as_chunks::<8>().0.iter())
                    {
                        *dst = u64::from_le_bytes(*chunk);
                    }
                    out
                })?)
            };

        for (inode_idx, (_, inode)) in inodes.iter().enumerate() {
            let is_seekable = inode.flags & crate::inode::INODE_FLAG_SEEKABLE_64K != 0;
            let mut deferred_inds: Vec<(u64, UnitOwner, usize)> = Vec::new();

            let mut push_leaf = |raw: u64,
                                 owner: UnitOwner,
                                 next_t: &mut u64,
                                 units: &mut Vec<RelocUnit>|
             -> Result<(), DiskManagerError> {
                if raw == 0 {
                    return Ok(());
                }
                if is_seekable {
                    let entry = crate::inode::ChunkEntry(raw);
                    if entry.is_empty() {
                        return Ok(());
                    }
                    let start = entry.start_block() as u64;
                    let count = entry.block_count() as u64;
                    if count == 0
                        || start.checked_add(count).is_none()
                        || !guard.is_data_block(start)
                        || !guard.is_data_block(start + count - 1)
                    {
                        return Err(Self::corrupt_defrag_err(
                            "Seekable chunk span outside data area during journaled defragmentation",
                        ));
                    }
                    let Some(end_target) = next_t.checked_add(count) else {
                        return Err(Self::corrupt_defrag_err("Target block overflow"));
                    };
                    if end_target > max_target {
                        return Err(Self::corrupt_defrag_err(
                            "Relocated blocks exceed filesystem capacity",
                        ));
                    }
                    let target = *next_t;
                    *next_t = end_target;
                    for k in 0..count {
                        if old_to_new.insert(start + k, target + k).is_some() {
                            return Err(Self::corrupt_defrag_err(
                                "Duplicate data block ownership during journaled defragmentation",
                            ));
                        }
                    }
                    units.push(RelocUnit {
                        curr_start: start,
                        block_count: count,
                        target_start: target,
                        owner,
                        chunk_entry: Some(entry),
                        self_ind_idx: None,
                    });
                } else {
                    if !guard.is_data_block(raw) {
                        return Err(Self::corrupt_defrag_err(
                            "Block pointer outside data area during journaled defragmentation",
                        ));
                    }
                    let Some(end_target) = next_t.checked_add(1) else {
                        return Err(Self::corrupt_defrag_err("Target block overflow"));
                    };
                    if end_target > max_target {
                        return Err(Self::corrupt_defrag_err(
                            "Relocated blocks exceed filesystem capacity",
                        ));
                    }
                    let target = *next_t;
                    *next_t = end_target;
                    if old_to_new.insert(raw, target).is_some() {
                        return Err(Self::corrupt_defrag_err(
                            "Duplicate data block ownership during journaled defragmentation",
                        ));
                    }
                    units.push(RelocUnit {
                        curr_start: raw,
                        block_count: 1,
                        target_start: target,
                        owner,
                        chunk_entry: None,
                        self_ind_idx: None,
                    });
                }
                Ok(())
            };

            let mut claim_indirect =
                |ind: u64,
                 owner: UnitOwner,
                 deferred: &mut Vec<(u64, UnitOwner, usize)>|
                 -> Result<usize, DiskManagerError> {
                    if !guard.is_data_block(ind) || !visited_indirects.insert(ind) {
                        return Err(Self::corrupt_defrag_err(
                            "Invalid or cyclic indirect block during journaled defragmentation",
                        ));
                    }
                    let idx = indirect_blocks.len();
                    indirect_blocks.push(ind);
                    deferred.push((ind, owner, idx));
                    Ok(idx)
                };

            for slot in 0..10 {
                push_leaf(
                    inode.blocks[slot],
                    UnitOwner::InodeDirect { inode_idx, slot },
                    &mut next_target,
                    &mut units,
                )?;
            }

            if inode.blocks[10] != 0 {
                let sib = inode.blocks[10];
                let sib_idx = claim_indirect(
                    sib,
                    UnitOwner::InodeSib { inode_idx },
                    &mut deferred_inds,
                )?;
                for (slot_idx, raw) in read_slots(&guard.backing, sib)?[..ptrs_fanout]
                    .iter()
                    .copied()
                    .enumerate()
                {
                    push_leaf(
                        raw,
                        UnitOwner::IndirectSlot {
                            parent_ind_idx: sib_idx,
                            slot_idx,
                        },
                        &mut next_target,
                        &mut units,
                    )?;
                }
            }

            if inode.blocks[11] != 0 {
                let dib = inode.blocks[11];
                let dib_idx = claim_indirect(
                    dib,
                    UnitOwner::InodeDib { inode_idx },
                    &mut deferred_inds,
                )?;
                for (dib_slot, sib) in read_slots(&guard.backing, dib)?[..ptrs_fanout]
                    .iter()
                    .copied()
                    .enumerate()
                {
                    if sib != 0 {
                        let sib_idx = claim_indirect(
                            sib,
                            UnitOwner::IndirectSlot {
                                parent_ind_idx: dib_idx,
                                slot_idx: dib_slot,
                            },
                            &mut deferred_inds,
                        )?;
                        for (slot_idx, raw) in
                            read_slots(&guard.backing, sib)?[..ptrs_fanout]
                                .iter()
                                .copied()
                                .enumerate()
                        {
                            push_leaf(
                                raw,
                                UnitOwner::IndirectSlot {
                                    parent_ind_idx: sib_idx,
                                    slot_idx,
                                },
                                &mut next_target,
                                &mut units,
                            )?;
                        }
                    }
                }
            }

            if inode.triple_indirect != 0 {
                let tib = inode.triple_indirect;
                let tib_idx = claim_indirect(
                    tib,
                    UnitOwner::InodeTib { inode_idx },
                    &mut deferred_inds,
                )?;
                for (tib_slot, dib) in read_slots(&guard.backing, tib)?[..ptrs_fanout]
                    .iter()
                    .copied()
                    .enumerate()
                {
                    if dib != 0 {
                        let dib_idx = claim_indirect(
                            dib,
                            UnitOwner::IndirectSlot {
                                parent_ind_idx: tib_idx,
                                slot_idx: tib_slot,
                            },
                            &mut deferred_inds,
                        )?;
                        for (dib_slot, sib) in
                            read_slots(&guard.backing, dib)?[..ptrs_fanout]
                                .iter()
                                .copied()
                                .enumerate()
                        {
                            if sib != 0 {
                                let sib_idx = claim_indirect(
                                    sib,
                                    UnitOwner::IndirectSlot {
                                        parent_ind_idx: dib_idx,
                                        slot_idx: dib_slot,
                                    },
                                    &mut deferred_inds,
                                )?;
                                for (slot_idx, raw) in
                                    read_slots(&guard.backing, sib)?[..ptrs_fanout]
                                        .iter()
                                        .copied()
                                        .enumerate()
                                {
                                    push_leaf(
                                        raw,
                                        UnitOwner::IndirectSlot {
                                            parent_ind_idx: sib_idx,
                                            slot_idx,
                                        },
                                        &mut next_target,
                                        &mut units,
                                    )?;
                                }
                            }
                        }
                    }
                }
            }

            for (ind_blk, owner, ind_idx) in deferred_inds {
                let Some(end_target) = next_target.checked_add(1) else {
                    return Err(Self::corrupt_defrag_err("Target block overflow"));
                };
                if end_target > max_target {
                    return Err(Self::corrupt_defrag_err(
                        "Relocated blocks exceed filesystem capacity",
                    ));
                }
                let target = next_target;
                next_target = end_target;
                if old_to_new.insert(ind_blk, target).is_some() {
                    return Err(Self::corrupt_defrag_err(
                        "Duplicate indirect block ownership during journaled defragmentation",
                    ));
                }
                units.push(RelocUnit {
                    curr_start: ind_blk,
                    block_count: 1,
                    target_start: target,
                    owner,
                    chunk_entry: None,
                    self_ind_idx: Some(ind_idx),
                });
            }

            if inode.xattr_block != 0 {
                let xb = inode.xattr_block;
                if !guard.is_data_block(xb) {
                    return Err(Self::corrupt_defrag_err(
                        "xattr block pointer outside data area during journaled defragmentation",
                    ));
                }
                let Some(end_target) = next_target.checked_add(1) else {
                    return Err(Self::corrupt_defrag_err("Target block overflow"));
                };
                if end_target > max_target {
                    return Err(Self::corrupt_defrag_err(
                        "Relocated blocks exceed filesystem capacity",
                    ));
                }
                let target = next_target;
                next_target = end_target;
                if old_to_new.insert(xb, target).is_some() {
                    return Err(Self::corrupt_defrag_err(
                        "Duplicate xattr block ownership during journaled defragmentation",
                    ));
                }
                units.push(RelocUnit {
                    curr_start: xb,
                    block_count: 1,
                    target_start: target,
                    owner: UnitOwner::InodeXattr { inode_idx },
                    chunk_entry: None,
                    self_ind_idx: None,
                });
            }
        }

        let mut pending: Vec<usize> = units
            .iter()
            .enumerate()
            .filter_map(|(idx, u)| (u.curr_start != u.target_start).then_some(idx))
            .collect();

        if pending.is_empty() {
            return Ok(0);
        }

        // Initialize compact in-memory mirror of data bitmap allocation state.
        let mut alloc_bm_bytes = guard
            .data_bitmap_slice()
            .map(|s| s.to_vec())
            .unwrap_or_else(|| vec![0u8; total_data.div_ceil(8)]);

        let is_range_free = |bm_bytes: &[u8], start: u64, count: u64| -> bool {
            let Some(rel) = start.checked_sub(db_start).map(|r| r as usize) else {
                return false;
            };
            let cnt = count as usize;
            let Some(end) = rel.checked_add(cnt) else {
                return false;
            };
            if end > total_data {
                return false;
            }
            let bm = crate::bitmap::BitmapRef::new(bm_bytes);
            (rel..end).all(|i| !bm.get(i))
        };

        let next_target_rel = next_target.saturating_sub(db_start) as usize;
        let find_free_run_avoiding =
            |bm_bytes: &[u8], count: u64, avoid_start: u64, avoid_end: u64| -> Option<u64> {
                let cnt = count as usize;
                if cnt == 0 || cnt > total_data {
                    return None;
                }
                let bm = crate::bitmap::BitmapRef::new(bm_bytes);
                let avoid_rel_s = avoid_start.saturating_sub(db_start) as usize;
                let avoid_rel_e = avoid_end.saturating_sub(db_start) as usize;

                // Pass 1: prefer free runs strictly >= next_target (never blocks any target range).
                let mut run = 0usize;
                for idx in (next_target_rel..total_data).rev() {
                    if !bm.get(idx) {
                        run += 1;
                        if run == cnt {
                            return Some(db_start + idx as u64);
                        }
                    } else {
                        run = 0;
                    }
                }

                // Pass 2: any free run disjoint from `[avoid_rel_s, avoid_rel_e)`.
                run = 0;
                for idx in (0..total_data).rev() {
                    let overlaps_avoid = idx >= avoid_rel_s && idx < avoid_rel_e;
                    if !bm.get(idx) && !overlaps_avoid {
                        run += 1;
                        if run == cnt {
                            return Some(db_start + idx as u64);
                        }
                    } else {
                        run = 0;
                    }
                }
                None
            };

        let ring_bytes = {
            let region = guard.backing.journal_region_ref(&sb)?;
            crate::journal::pending_transactions_in_region(region, bs)?;
            crate::journal::journal_ring_bytes(bs) as usize
        };
        let max_payload_per_tx = (ring_bytes.saturating_sub(128)) / 2;

        let mut bytes_moved = 0u64;
        let is_range_based = guard.durability_mode().is_range_based();
        let is_strict = guard.durability_mode() == DurabilityMode::Strict;
        let mut pinned_goal: Option<usize> = None;

        while !pending.is_empty() {
            if let Some(g) = pinned_goal
                && units[g].curr_start == units[g].target_start
            {
                pinned_goal = None;
            }

            // Step A: Select a COW batch whose targets are currently free and whose
            // WAL transaction fits comfortably within half the journal ring.
            let mut round_moves: Vec<(usize, u64)> = Vec::new();
            let mut est_tx_bytes = crate::journal::TX_HEADER_LEN + 4;
            let mut touched_inode_set: FxHashSet<usize> = FxHashSet::default();

            for &u_idx in &pending {
                let u = &units[u_idx];
                if !is_range_free(&alloc_bm_bytes, u.target_start, u.block_count) {
                    continue;
                }
                let mut delta = 28usize; // alloc + free SetDataBitmapRange
                match u.owner {
                    UnitOwner::InodeDirect { inode_idx, .. }
                    | UnitOwner::InodeSib { inode_idx }
                    | UnitOwner::InodeDib { inode_idx }
                    | UnitOwner::InodeTib { inode_idx }
                    | UnitOwner::InodeXattr { inode_idx } => {
                        if !touched_inode_set.contains(&inode_idx) {
                            delta += 1 + 8 + crate::journal::INODE_BYTES;
                        }
                    }
                    UnitOwner::IndirectSlot { .. } => {
                        delta += 1 + 8 + 4 + 4 + 8 + 25;
                    }
                }
                if u.self_ind_idx.is_some() {
                    delta += 1 + 8 + 4 + 4 + BLOCK_SIZE;
                }
                if est_tx_bytes + delta > max_payload_per_tx && !round_moves.is_empty() {
                    break;
                }
                if let UnitOwner::InodeDirect { inode_idx, .. }
                | UnitOwner::InodeSib { inode_idx }
                | UnitOwner::InodeDib { inode_idx }
                | UnitOwner::InodeTib { inode_idx }
                | UnitOwner::InodeXattr { inode_idx } = u.owner
                {
                    touched_inode_set.insert(inode_idx);
                }
                est_tx_bytes += delta;
                round_moves.push((u_idx, u.target_start));
            }

            // Cycle breaker: evacuate a blocker overlapping a pinned goal's target range to scratch
            // space disjoint from that goal's target so multi-block units always converge.
            if round_moves.is_empty() {
                let mut goal_candidates: Vec<(usize, usize, u64)> = pending
                    .iter()
                    .copied()
                    .filter(|&g| Some(g) != pinned_goal)
                    .map(|g| {
                        let g_t_s = units[g].target_start;
                        let g_t_e = g_t_s + units[g].block_count;
                        let blocker_cnt = pending
                            .iter()
                            .filter(|&&b| {
                                let b_c_s = units[b].curr_start;
                                let b_c_e = b_c_s + units[b].block_count;
                                b_c_s < g_t_e && g_t_s < b_c_e
                            })
                            .count();
                        (g, blocker_cnt, units[g].block_count)
                    })
                    .collect();
                goal_candidates.sort_by_key(|&(_, cnt, blks)| (cnt, blks));

                let mut ordered_goals: Vec<usize> = Vec::with_capacity(pending.len());
                if let Some(g) = pinned_goal {
                    ordered_goals.push(g);
                }
                ordered_goals.extend(goal_candidates.into_iter().map(|(g, _, _)| g));

                'goal_search: for g in ordered_goals {
                    let g_t_s = units[g].target_start;
                    let g_t_e = g_t_s + units[g].block_count;
                    let mut blockers: Vec<usize> = pending
                        .iter()
                        .copied()
                        .filter(|&b| {
                            let b_c_s = units[b].curr_start;
                            let b_c_e = b_c_s + units[b].block_count;
                            b_c_s < g_t_e && g_t_s < b_c_e
                        })
                        .collect();
                    blockers.sort_by_key(|&b| units[b].block_count);

                    for b in blockers {
                        if let Some(scratch_start) = find_free_run_avoiding(
                            &alloc_bm_bytes,
                            units[b].block_count,
                            g_t_s,
                            g_t_e,
                        ) {
                            pinned_goal = Some(g);
                            round_moves.push((b, scratch_start));
                            break 'goal_search;
                        }
                    }
                }

                if round_moves.is_empty() {
                    return Err(DiskManagerError::Allocator(AllocatorError::NoSpace));
                }
            }

            // Step B: Copy payload blocks to free destinations and flush them before WAL commit (Strict mode).
            let mut dst_ranges: Vec<(usize, usize)> = if is_range_based {
                Vec::with_capacity(round_moves.len())
            } else {
                Vec::new()
            };
            for &(u_idx, dst_start) in &round_moves {
                let u = &units[u_idx];
                let dst_off = dst_start as usize * BLOCK_SIZE;
                let len = u.block_count as usize * BLOCK_SIZE;
                for b in 0..u.block_count {
                    guard.backing.copy_block(u.curr_start + b, dst_start + b)?;
                }
                if is_range_based {
                    dst_ranges.push((dst_off, len));
                }
                bytes_moved += len as u64;
            }
            if is_strict {
                for (off, len) in
                    DiskManagerInner::coalesce_ranges(&dst_ranges, guard.backing.len())
                {
                    guard.backing.flush_range(off, len)?;
                }
            }

            // Step C: Stage WAL metadata ops without modifying live metadata yet.
            let mut round_ind_new_block: FxHashMap<usize, u64> = FxHashMap::default();
            for &(u_idx, dst_start) in &round_moves {
                if let Some(ind_idx) = units[u_idx].self_ind_idx {
                    round_ind_new_block.insert(ind_idx, dst_start);
                }
            }

            let mut touched_inodes: FxHashMap<usize, Inode> = FxHashMap::default();
            let mut touched_target_inds: FxHashSet<u64> = FxHashSet::default();
            let mut wal_ops: Vec<crate::journal::MetadataOp> = Vec::new();

            for &(u_idx, dst_start) in &round_moves {
                let u = &units[u_idx];
                let new_slot_val = match u.chunk_entry {
                    Some(entry) => {
                        crate::inode::ChunkEntry::new(
                            Self::chunk_start_u32(dst_start)?,
                            entry.block_count(),
                            entry.flags(),
                            entry.compressed_len(),
                        )
                        .0
                    }
                    None => dst_start,
                };

                match u.owner {
                    UnitOwner::InodeDirect { inode_idx, slot } => {
                        let inode = touched_inodes
                            .entry(inode_idx)
                            .or_insert_with(|| inodes[inode_idx].1);
                        inode.blocks[slot] = new_slot_val;
                    }
                    UnitOwner::InodeSib { inode_idx } => {
                        let inode = touched_inodes
                            .entry(inode_idx)
                            .or_insert_with(|| inodes[inode_idx].1);
                        inode.blocks[10] = new_slot_val;
                    }
                    UnitOwner::InodeDib { inode_idx } => {
                        let inode = touched_inodes
                            .entry(inode_idx)
                            .or_insert_with(|| inodes[inode_idx].1);
                        inode.blocks[11] = new_slot_val;
                    }
                    UnitOwner::InodeTib { inode_idx } => {
                        let inode = touched_inodes
                            .entry(inode_idx)
                            .or_insert_with(|| inodes[inode_idx].1);
                        inode.triple_indirect = new_slot_val;
                    }
                    UnitOwner::InodeXattr { inode_idx } => {
                        let inode = touched_inodes
                            .entry(inode_idx)
                            .or_insert_with(|| inodes[inode_idx].1);
                        inode.xattr_block = new_slot_val;
                    }
                    UnitOwner::IndirectSlot {
                        parent_ind_idx,
                        slot_idx,
                    } => {
                        let target_ind_blk = round_ind_new_block
                            .get(&parent_ind_idx)
                            .copied()
                            .unwrap_or(indirect_blocks[parent_ind_idx]);
                        touched_target_inds.insert(target_ind_blk);
                        crate::journal::push_block_slice_op(
                            &mut wal_ops,
                            target_ind_blk,
                            (slot_idx * 8) as u32,
                            &new_slot_val.to_le_bytes(),
                        );
                    }
                }

                crate::journal::push_data_bitmap_op(
                    &mut wal_ops,
                    dst_start,
                    u.block_count as u32,
                    true,
                );
                crate::journal::push_data_bitmap_op(
                    &mut wal_ops,
                    u.curr_start,
                    u.block_count as u32,
                    false,
                );
            }

            crate::journal::seal_indirect_blocks_in_ops(
                &guard.backing,
                touched_target_inds,
                &FxHashSet::default(),
                &mut wal_ops,
            )?;

            for (&inode_idx, inode) in &touched_inodes {
                let inode_id = inodes[inode_idx].0;
                let slot = Self::encode_inode_slot(guard, inode_id, inode)?;
                wal_ops.push(crate::journal::MetadataOp::WriteInode {
                    inode_id,
                    inode_bytes: Box::new(slot),
                });
            }

            let wal_ops = if crate::journal::is_already_coalesced(&wal_ops) {
                wal_ops
            } else {
                crate::journal::coalesce_ops(wal_ops)
            };

            // Step D: Commit single bounded WAL transaction governed by DurabilityMode.
            Self::commit_journal_tx(guard, &wal_ops)?;

            // Step E: Apply metadata updates in-place via the exact same WAL op applier.
            Self::apply_journal_ops(guard, &wal_ops)?;

            for (&inode_idx, new_inode) in &touched_inodes {
                let inode_id = inodes[inode_idx].0;
                inodes[inode_idx].1 = *new_inode;
                guard.cache_inode(inode_id, *new_inode);
            }

            {
                let mut bm = crate::bitmap::Bitmap::new(&mut alloc_bm_bytes);
                for &(u_idx, dst_start) in &round_moves {
                    let u = &mut units[u_idx];
                    let old_rel = (u.curr_start - db_start) as usize;
                    let new_rel = (dst_start - db_start) as usize;
                    let cnt = u.block_count as usize;
                    bm.clear_range(old_rel, cnt);
                    bm.set_range(new_rel, cnt);

                    u.curr_start = dst_start;
                    if let Some(entry) = u.chunk_entry {
                        u.chunk_entry = Some(crate::inode::ChunkEntry::new(
                            Self::chunk_start_u32(dst_start)?,
                            entry.block_count(),
                            entry.flags(),
                            entry.compressed_len(),
                        ));
                    }
                    if let Some(ind_idx) = u.self_ind_idx {
                        indirect_blocks[ind_idx] = dst_start;
                    }
                }
            }

            pending.retain(|&idx| units[idx].curr_start != units[idx].target_start);

            // Step F: Sync metadata ranges according to DurabilityMode and retire WAL ring before next round.
            if is_range_based {
                let mut meta_ranges: Vec<(usize, usize)> = vec![guard.data_bitmap_byte_range()];
                if !is_strict {
                    meta_ranges.extend(dst_ranges);
                }
                for &inode_idx in touched_inodes.keys() {
                    meta_ranges.push(guard.inode_byte_range(inodes[inode_idx].0));
                }
                for op in &wal_ops {
                    if let crate::journal::MetadataOp::WriteBlockSlice { block_id, .. } = op {
                        meta_ranges.push(guard.block_byte_range(*block_id));
                    }
                }
                guard.sync_mutation_ranges(&meta_ranges)?;
            }
            if is_strict {
                Self::checkpoint_journal(&mut guard.backing, &sb)?;
            } else {
                let mut region = guard.backing.journal_region_mut(&sb)?;
                let mut ring = crate::journal::JournalRing::open(&mut region, bs)?;
                ring.checkpoint();
                region.mark_header_only();
                region.flush_writeback()?;
            }
        }

        guard.free_block_hint = next_target;
        Self::remap_dir_cache_and_clear_payloads(guard, &old_to_new);
        Ok(bytes_moved)
    }

    fn remap_dir_cache_and_clear_payloads(
        guard: &mut DiskManagerInner,
        old_to_new: &FxHashMap<u64, u64>,
    ) {
        guard.dir_cache.for_each_mut(|ix| {
            for (_, blk, _) in ix.stored.values_mut() {
                if let Some(&new_blk) = old_to_new.get(blk) {
                    *blk = new_blk;
                }
            }
            if let Some((tb, off)) = ix.tail_offset
                && let Some(&new_tb) = old_to_new.get(&tb)
            {
                ix.tail_offset = Some((new_tb, off));
            }
        });
        guard.clear_payload_caches();
        guard.bump_all_inode_gens();
    }

    /// Structural consistency check (fsck) for OIFS filesystem
    pub fn verify_integrity(&self) -> Result<FsckReport, DiskManagerError> {
        Self::verify_integrity_on(&self.inner)
    }

    /// Structural consistency check driven by an `Arc<InnerLock>`.
    ///
    /// Performs a single-pass directory & block-tree traversal using compact `u64` bitsets,
    /// `read_inode_uncached` (zero `inode_cache` pollution), and zero-allocation directory
    /// and block-pointer visitors (`for_each_valid_inode_in_block`, `for_each_inode_block`).
    pub(crate) fn verify_integrity_on(
        inner: &Arc<InnerLock>,
    ) -> Result<FsckReport, DiskManagerError> {
        let guard = inner.read().unwrap();
        Self::verify_integrity_parts(&guard.backing, &guard.superblock)
    }

    /// Structural consistency check directly over `(backing, sb)` (used by both live `fsck`
    /// and pre-rename `defragment_safe` verification).
    pub(super) fn verify_integrity_parts(
        backing: &crate::storage::ImageBacking,
        sb: &SuperBlock,
    ) -> Result<FsckReport, DiskManagerError> {
        let max_inodes = sb.inode_count as usize;
        let db_start = sb.data_block_start;
        let max_data_blocks = sb.block_count.saturating_sub(db_start) as usize;

        let inode_words = max_inodes.div_ceil(64);
        let data_words = max_data_blocks.div_ceil(64);

        let mut ref_inodes = vec![0u64; inode_words];
        let mut seen_data = vec![0u64; data_words];
        let mut cross_linked_data = vec![0u64; data_words];
        let mut out_of_range_ref_inodes: FxHashSet<u64> = FxHashSet::default();
        let mut out_of_range_seen_blocks: FxHashSet<u64> = FxHashSet::default();
        let mut out_of_range_cross_linked: FxHashSet<u64> = FxHashSet::default();

        let mut mark_inode_referenced = |inode_id: u64| -> bool {
            if let Ok(idx) = usize::try_from(inode_id)
                && idx < max_inodes
            {
                let mask = 1u64 << (idx % 64);
                let word = &mut ref_inodes[idx / 64];
                let is_new = (*word & mask) == 0;
                *word |= mask;
                is_new
            } else {
                out_of_range_ref_inodes.insert(inode_id)
            }
        };

        let mut corrupted_inodes: Vec<u64> = Vec::new();
        let mut corrupted_inode_set: FxHashSet<u64> = FxHashSet::default();
        let mut record_inode_blocks = |inode_id: u64,
                                       inode: &Inode,
                                       corrupted_inode_set: &mut FxHashSet<u64>,
                                       corrupted_inodes: &mut Vec<u64>| {
            let mut record_blk = |blk: u64| {
                if blk >= db_start && (blk - db_start) < max_data_blocks as u64 {
                    let idx = (blk - db_start) as usize;
                    let mask = 1u64 << (idx % 64);
                    let sw = &mut seen_data[idx / 64];
                    if (*sw & mask) != 0 {
                        cross_linked_data[idx / 64] |= mask;
                    } else {
                        *sw |= mask;
                    }
                } else if !out_of_range_seen_blocks.insert(blk) {
                    out_of_range_cross_linked.insert(blk);
                }
            };
            let mut indirect_crc_failed = false;
            Self::for_each_inode_block_with_reader(
                backing,
                inode,
                |bk, blk_id, max_entries, out| {
                    let cap = max_entries.min(bk.ptrs_per_block());
                    match bk.with_indirect_block(blk_id, |slice| {
                        let count = cap.min(slice.len() / 8);
                        for (dst, chunk) in out[..count]
                            .iter_mut()
                            .zip(slice[..count * 8].as_chunks::<8>().0)
                        {
                            *dst = u64::from_le_bytes(*chunk);
                        }
                        count
                    }) {
                        Ok(cnt) => cnt,
                        Err(_) => {
                            indirect_crc_failed = true;
                            0
                        }
                    }
                },
                |_| true,
                |_, _| true,
                &mut record_blk,
            );
            if indirect_crc_failed && corrupted_inode_set.insert(inode_id) {
                corrupted_inodes.push(inode_id);
            }
            if inode.xattr_block != 0 {
                record_blk(inode.xattr_block);
            }
        };

        // Single-pass reachable tree walk starting from root_inode
        let mut dir_queue: Vec<(u64, Inode)> = Vec::new();
        mark_inode_referenced(sb.root_inode);
        match Self::read_inode_uncached_parts(backing, sb, sb.root_inode) {
            Ok(root_inode) => {
                record_inode_blocks(
                    sb.root_inode,
                    &root_inode,
                    &mut corrupted_inode_set,
                    &mut corrupted_inodes,
                );
                if root_inode.mode == crate::inode::FileType::Directory {
                    dir_queue.push((sb.root_inode, root_inode));
                }
            }
            Err(_) => {
                if corrupted_inode_set.insert(sb.root_inode) {
                    corrupted_inodes.push(sb.root_inode);
                }
            }
        }

        while let Some((dir_inode_id, dir_inode)) = dir_queue.pop() {
            let num_blocks = Self::dir_num_blocks(&dir_inode);
            for blk_idx in 0..num_blocks {
                let phys_blk = match Self::try_resolve_logical_block_id(backing, &dir_inode, blk_idx)
                {
                    Ok(blk) => blk,
                    Err(_) => {
                        if corrupted_inode_set.insert(dir_inode_id) {
                            corrupted_inodes.push(dir_inode_id);
                        }
                        break;
                    }
                };
                if phys_blk == 0 {
                    continue;
                }
                if backing
                    .with_dir_block(phys_blk, |block_data| {
                        crate::directory::for_each_valid_inode_in_block(block_data, |child_id| {
                            if mark_inode_referenced(child_id) {
                                match Self::read_inode_uncached_parts(backing, sb, child_id) {
                                    Ok(child_inode) => {
                                        record_inode_blocks(
                                            child_id,
                                            &child_inode,
                                            &mut corrupted_inode_set,
                                            &mut corrupted_inodes,
                                        );
                                        if child_inode.mode == crate::inode::FileType::Directory {
                                            dir_queue.push((child_id, child_inode));
                                        }
                                    }
                                    Err(_) => {
                                        if corrupted_inode_set.insert(child_id) {
                                            corrupted_inodes.push(child_id);
                                        }
                                    }
                                }
                            }
                        });
                    })
                    .is_err()
                    && corrupted_inode_set.insert(dir_inode_id)
                {
                    corrupted_inodes.push(dir_inode_id);
                }
            }
        }

        let read_bitmap_word = |slice: &[u8], word_idx: usize, max_bits: usize| -> u64 {
            let byte_start = word_idx * 8;
            if byte_start >= slice.len() {
                return 0;
            }
            let mut buf = [0u8; 8];
            let avail = (slice.len() - byte_start).min(8);
            buf[..avail].copy_from_slice(&slice[byte_start..byte_start + avail]);
            let mut word = u64::from_le_bytes(buf);
            let base_bit = word_idx * 64;
            if max_bits < base_bit + 64 {
                let rem = max_bits.saturating_sub(base_bit);
                word &= if rem == 0 { 0 } else { (1u64 << rem) - 1 };
            }
            word
        };

        // A. Orphan Inodes: allocated in inode bitmap (`1`) & unreferenced (`0`)
        let mut orphan_inodes = Vec::new();
        if let Some(ib_slice) = backing.inode_bitmap_slice(sb) {
            for (w_idx, &ref_w) in ref_inodes.iter().enumerate() {
                let alloc_w = read_bitmap_word(ib_slice, w_idx, max_inodes);
                let mut diff = alloc_w & !ref_w;
                while diff != 0 {
                    let bit = diff.trailing_zeros() as usize;
                    orphan_inodes.push((w_idx * 64 + bit) as u64);
                    diff &= diff - 1;
                }
            }
        }

        // B & C & D. Leaked (`alloc & !seen`), Missing (`seen & !alloc`), and Cross-Linked blocks
        let mut leaked_blocks = Vec::new();
        let mut missing_blocks = Vec::new();
        let mut cross_linked_blocks = Vec::new();
        let db_slice = backing.data_bitmap_slice(sb).unwrap_or(&[]);

        for w_idx in 0..data_words {
            let alloc_w = read_bitmap_word(db_slice, w_idx, max_data_blocks);
            let seen_w = seen_data[w_idx];
            let base_blk = db_start + (w_idx * 64) as u64;

            let mut leaked = alloc_w & !seen_w;
            while leaked != 0 {
                let bit = leaked.trailing_zeros() as u64;
                leaked_blocks.push(base_blk + bit);
                leaked &= leaked - 1;
            }

            let mut missing = seen_w & !alloc_w;
            while missing != 0 {
                let bit = missing.trailing_zeros() as u64;
                missing_blocks.push(base_blk + bit);
                missing &= missing - 1;
            }

            let mut cross = cross_linked_data[w_idx];
            while cross != 0 {
                let bit = cross.trailing_zeros() as u64;
                cross_linked_blocks.push(base_blk + bit);
                cross &= cross - 1;
            }
        }

        if !out_of_range_seen_blocks.is_empty() {
            missing_blocks.extend(out_of_range_seen_blocks);
            missing_blocks.sort_unstable();
        }
        if !out_of_range_cross_linked.is_empty() {
            cross_linked_blocks.extend(out_of_range_cross_linked);
            cross_linked_blocks.sort_unstable();
        }

        // Also verify integrity of allocated orphan inodes so silent corruption is surfaced.
        for &oid in &orphan_inodes {
            if Self::read_inode_uncached_parts(backing, sb, oid).is_err() {
                corrupted_inodes.push(oid);
            }
        }
        corrupted_inodes.sort_unstable();
        corrupted_inodes.dedup();

        let is_clean = orphan_inodes.is_empty()
            && leaked_blocks.is_empty()
            && missing_blocks.is_empty()
            && cross_linked_blocks.is_empty()
            && corrupted_inodes.is_empty();

        Ok(FsckReport {
            is_clean,
            orphan_inodes,
            leaked_blocks,
            missing_blocks,
            cross_linked_blocks,
            corrupted_inodes,
        })
    }

    /// Performs a read-only online scrub across Block 0 headers, filesystem structure (`fsck`),
    /// all allocated inodes, indirect pointer blocks (`OIND`), directory blocks (`ODIR`), xattr
    /// blocks (`OXAT`/`OXAE`), and embedded KV `MANIFEST` + `*.sst` containers.
    pub fn scrub(&self) -> Result<ScrubReport, DiskManagerError> {
        let guard = self.inner.read().unwrap();
        let sb = &guard.superblock;
        let backing = &guard.backing;
        let metadata_crc_enabled = backing.metadata_crc();
        let mut issues: Vec<ScrubIssue> = Vec::new();

        // 1. Structural integrity (`fsck`)
        let fsck = Self::verify_integrity_parts(backing, sb)?;
        if !fsck.is_clean {
            issues.push(ScrubIssue {
                kind: ScrubIssueKind::FsckViolation,
                inode_id: None,
                block_id: None,
                path: None,
                detail: format!(
                    "fsck violation: orphan_inodes={}, leaked_blocks={}, missing_blocks={}, cross_linked_blocks={}, corrupted_inodes={}",
                    fsck.orphan_inodes.len(),
                    fsck.leaked_blocks.len(),
                    fsck.missing_blocks.len(),
                    fsck.cross_linked_blocks.len(),
                    fsck.corrupted_inodes.len()
                ),
            });
        }

        // 2. Block 0 header extensions (FeatureFlagsHeader + MasterFencingSlot)
        let mut blk0 = [0u8; BLOCK_SIZE];
        if let Err(e) = backing.read_exact_at(0, &mut blk0) {
            issues.push(ScrubIssue {
                kind: ScrubIssueKind::Block0Header,
                inode_id: None,
                block_id: Some(0),
                path: None,
                detail: format!("Failed to read Block 0: {e}"),
            });
        } else {
            match crate::superblock::FeatureFlagsHeader::decode_from_block0(&blk0, sb.encrypted) {
                Ok(Some(_)) => {
                    if sb.encrypted
                        && let Some(key) = guard.encryption_key.as_ref()
                    {
                        let ff_raw: &[u8; crate::superblock::FEATURE_FLAGS_LEN] = blk0
                            [crate::superblock::FEATURE_FLAGS_OFFSET
                                ..crate::superblock::FEATURE_FLAGS_OFFSET
                                    + crate::superblock::FEATURE_FLAGS_LEN]
                            .try_into()
                            .unwrap();
                        if !crate::superblock::FeatureFlagsHeader::verify_mac(ff_raw, sb, key) {
                            issues.push(ScrubIssue {
                                kind: ScrubIssueKind::Block0Header,
                                inode_id: None,
                                block_id: Some(0),
                                path: None,
                                detail: "FeatureFlagsHeader keyed MAC verification failed"
                                    .to_string(),
                            });
                        }
                    }
                }
                Ok(None) => {}
                Err(msg) => {
                    issues.push(ScrubIssue {
                        kind: ScrubIssueKind::Block0Header,
                        inode_id: None,
                        block_id: Some(0),
                        path: None,
                        detail: format!("FeatureFlagsHeader decode failed: {msg}"),
                    });
                }
            }

            match crate::superblock::MasterFencingSlot::decode_from_block0(&blk0, sb.encrypted) {
                Ok(Some(_)) => {
                    if sb.encrypted
                        && let Some(key) = guard.encryption_key.as_ref()
                    {
                        let slot_raw: &[u8; crate::superblock::MASTER_FENCING_LEN] = blk0
                            [crate::superblock::MASTER_FENCING_OFFSET
                                ..crate::superblock::MASTER_FENCING_OFFSET
                                    + crate::superblock::MASTER_FENCING_LEN]
                            .try_into()
                            .unwrap();
                        if !crate::superblock::MasterFencingSlot::verify_mac(slot_raw, sb, key) {
                            issues.push(ScrubIssue {
                                kind: ScrubIssueKind::Block0Header,
                                inode_id: None,
                                block_id: Some(0),
                                path: None,
                                detail: "MasterFencingSlot keyed MAC verification failed"
                                    .to_string(),
                            });
                        }
                    }
                }
                Ok(None) => {}
                Err(msg) => {
                    issues.push(ScrubIssue {
                        kind: ScrubIssueKind::Block0Header,
                        inode_id: None,
                        block_id: Some(0),
                        path: None,
                        detail: format!("MasterFencingSlot decode failed: {msg}"),
                    });
                }
            }
        }

        // 3. Allocated inodes, indirect `OIND` blocks, directory `ODIR` blocks, and xattr blocks
        let mut inodes_checked = 0u64;
        let mut indirect_blocks_checked = 0u64;
        let mut directory_blocks_checked = 0u64;
        let mut xattr_blocks_checked = 0u64;

        let usable_inodes = sb.usable_inode_count() as usize;
        let ptrs_fanout = backing.ptrs_per_block();
        let mut visited_indirects: FxHashSet<u64> = FxHashSet::default();
        let mut broken_indirects: FxHashSet<u64> = FxHashSet::default();

        let check_indirect_block =
            |guard: &DiskManagerInner,
             ind_blk: u64,
             owner_inode: u64,
             visited_indirects: &mut FxHashSet<u64>,
             broken_indirects: &mut FxHashSet<u64>,
             indirect_blocks_checked: &mut u64,
             issues: &mut Vec<ScrubIssue>|
             -> Option<[u64; 512]> {
                if !guard.is_data_block(ind_blk) {
                    return None;
                }
                if !visited_indirects.insert(ind_blk) {
                    if broken_indirects.contains(&ind_blk) {
                        return None;
                    }
                    // Already validated; read unchecked slice so we can still verify children if needed.
                    let mut ptrs = [0u64; 512];
                    let _ = guard.backing.with_block(ind_blk, |s| {
                        let count = ptrs_fanout.min(s.len() / 8);
                        for (dst, chunk) in ptrs[..count]
                            .iter_mut()
                            .zip(s[..count * 8].as_chunks::<8>().0.iter())
                        {
                            *dst = u64::from_le_bytes(*chunk);
                        }
                    });
                    return Some(ptrs);
                }
                *indirect_blocks_checked += 1;
                let mut ptrs = [0u64; 512];
                match guard.backing.with_indirect_block(ind_blk, |s| {
                    let count = ptrs_fanout.min(s.len() / 8);
                    for (dst, chunk) in ptrs[..count]
                        .iter_mut()
                        .zip(s[..count * 8].as_chunks::<8>().0.iter())
                    {
                        *dst = u64::from_le_bytes(*chunk);
                    }
                }) {
                    Ok(()) => Some(ptrs),
                    Err(e) => {
                        broken_indirects.insert(ind_blk);
                        issues.push(ScrubIssue {
                            kind: ScrubIssueKind::IndirectBlockChecksum,
                            inode_id: Some(owner_inode),
                            block_id: Some(ind_blk),
                            path: None,
                            detail: format!("Indirect block {ind_blk} verification failed: {e}"),
                        });
                        None
                    }
                }
            };

        if let Some(ib_slice) = backing.inode_bitmap_slice(sb) {
            let ib = crate::bitmap::BitmapRef::new(ib_slice);
            ib.for_each_set_bit(usable_inodes, |id_usize| {
                let id = id_usize as u64;
                inodes_checked += 1;
                let inode = match Self::read_inode_uncached_parts(backing, sb, id) {
                    Ok(ino) => ino,
                    Err(e) => {
                        issues.push(ScrubIssue {
                            kind: ScrubIssueKind::InodeChecksum,
                            inode_id: Some(id),
                            block_id: None,
                            path: None,
                            detail: format!("Inode {id} decode/CRC failed: {e}"),
                        });
                        return;
                    }
                };

                // Check SIB / DIB / TIB indirect pointer blocks
                if inode.blocks[10] != 0 {
                    let _ = check_indirect_block(
                        &guard,
                        inode.blocks[10],
                        id,
                        &mut visited_indirects,
                        &mut broken_indirects,
                        &mut indirect_blocks_checked,
                        &mut issues,
                    );
                }
                if inode.blocks[11] != 0
                    && let Some(dib_ptrs) = check_indirect_block(
                        &guard,
                        inode.blocks[11],
                        id,
                        &mut visited_indirects,
                        &mut broken_indirects,
                        &mut indirect_blocks_checked,
                        &mut issues,
                    )
                {
                    for &sib in &dib_ptrs[..ptrs_fanout] {
                        if sib != 0 {
                            let _ = check_indirect_block(
                                &guard,
                                sib,
                                id,
                                &mut visited_indirects,
                                &mut broken_indirects,
                                &mut indirect_blocks_checked,
                                &mut issues,
                            );
                        }
                    }
                }
                if inode.triple_indirect != 0
                    && let Some(tib_ptrs) = check_indirect_block(
                        &guard,
                        inode.triple_indirect,
                        id,
                        &mut visited_indirects,
                        &mut broken_indirects,
                        &mut indirect_blocks_checked,
                        &mut issues,
                    )
                {
                    for &dib in &tib_ptrs[..ptrs_fanout] {
                        if dib != 0
                            && let Some(dib_ptrs) = check_indirect_block(
                                &guard,
                                dib,
                                id,
                                &mut visited_indirects,
                                &mut broken_indirects,
                                &mut indirect_blocks_checked,
                                &mut issues,
                            )
                        {
                            for &sib in &dib_ptrs[..ptrs_fanout] {
                                if sib != 0 {
                                    let _ = check_indirect_block(
                                        &guard,
                                        sib,
                                        id,
                                        &mut visited_indirects,
                                        &mut broken_indirects,
                                        &mut indirect_blocks_checked,
                                        &mut issues,
                                    );
                                }
                            }
                        }
                    }
                }

                // Check directory payload blocks (`ODIR`)
                if inode.mode == crate::inode::FileType::Directory {
                    let num_blocks = Self::dir_num_blocks(&inode);
                    for blk_idx in 0..num_blocks {
                        let Ok(phys_blk) =
                            Self::try_resolve_logical_block_id(backing, &inode, blk_idx)
                        else {
                            // Failing indirect block was already reported above.
                            break;
                        };
                        if !guard.is_data_block(phys_blk) {
                            continue;
                        }
                        directory_blocks_checked += 1;
                        if let Err(e) = backing.with_dir_block(phys_blk, |_| ()) {
                            issues.push(ScrubIssue {
                                kind: ScrubIssueKind::DirectoryBlockChecksum,
                                inode_id: Some(id),
                                block_id: Some(phys_blk),
                                path: None,
                                detail: format!(
                                    "Directory block {phys_blk} (inode {id}) verification failed: {e}"
                                ),
                            });
                        }
                    }
                }

                // Check xattr block (`OXAT` / `OXAE`)
                if inode.xattr_block != 0 {
                    xattr_blocks_checked += 1;
                    if let Err(e) = Self::load_xattr_block_internal(&guard, id, &inode) {
                        issues.push(ScrubIssue {
                            kind: ScrubIssueKind::XattrBlockChecksum,
                            inode_id: Some(id),
                            block_id: Some(inode.xattr_block),
                            path: None,
                            detail: format!(
                                "Xattr block {} (inode {id}) verification failed: {e}",
                                inode.xattr_block
                            ),
                        });
                    }
                }
            });
        }

        // 4. Embedded KV stores (`MANIFEST` + `sst_*.sst` data/meta/footer CRCs)
        let mut kv_manifests_checked = 0u64;
        let mut kv_sst_files_checked = 0u64;
        let mut kv_sst_blocks_checked = 0u64;
        let mut visited_dirs: FxHashSet<u64> = FxHashSet::default();
        let mut dir_bfs: Vec<(String, u64)> = vec![("/".to_string(), sb.root_inode)];

        while let Some((dir_path, dir_id)) = dir_bfs.pop() {
            if !visited_dirs.insert(dir_id) {
                continue;
            }
            let Ok(entries) = Self::list_dir_with_guard(&guard, dir_id) else {
                continue;
            };

            let manifest_entry = entries.iter().find(|e| e.name == "MANIFEST");
            let has_sst_sibling = entries
                .iter()
                .any(|e| e.name.starts_with("sst_") && e.name.ends_with(".sst"));

            let mut is_kv_dir = false;
            let mut manifest_bytes_opt: Option<Result<Vec<u8>, DiskManagerError>> = None;
            if let Some(m_entry) = manifest_entry {
                let m_res = Self::read_allocated_inode_internal(&guard, m_entry.inode)
                    .and_then(|m_ino| Self::read_data_internal(&guard, m_entry.inode, &m_ino));
                match &m_res {
                    Ok(bytes)
                        if bytes.len() >= 12
                            && (&bytes[4..12] == b"OIFSKVM1" || &bytes[4..12] == b"OIFSKVM2") =>
                    {
                        is_kv_dir = true;
                    }
                    Err(_) if has_sst_sibling => {
                        is_kv_dir = true;
                    }
                    _ => {}
                }
                manifest_bytes_opt = Some(m_res);
            }

            if is_kv_dir {
                if let Some(m_entry) = manifest_entry
                    && let Some(m_res) = manifest_bytes_opt
                {
                    let m_path = if dir_path == "/" {
                        format!("/{}", m_entry.name)
                    } else {
                        format!("{dir_path}/{}", m_entry.name)
                    };
                    kv_manifests_checked += 1;
                    match m_res {
                        Ok(bytes) => {
                            if let Err(msg) = crate::kv::wal::Manifest::decode(&bytes) {
                                issues.push(ScrubIssue {
                                    kind: ScrubIssueKind::KvManifestCorrupt,
                                    inode_id: Some(m_entry.inode),
                                    block_id: None,
                                    path: Some(m_path),
                                    detail: format!("KV MANIFEST decode failed: {msg}"),
                                });
                            }
                        }
                        Err(e) => {
                            issues.push(ScrubIssue {
                                kind: ScrubIssueKind::KvManifestCorrupt,
                                inode_id: Some(m_entry.inode),
                                block_id: None,
                                path: Some(m_path),
                                detail: format!("Failed to read KV MANIFEST: {e}"),
                            });
                        }
                    }
                }

                for entry in &entries {
                    if entry.name.starts_with("sst_") && entry.name.ends_with(".sst") {
                        let sst_path = if dir_path == "/" {
                            format!("/{}", entry.name)
                        } else {
                            format!("{dir_path}/{}", entry.name)
                        };
                        kv_sst_files_checked += 1;
                        let sst_res = Self::read_allocated_inode_internal(&guard, entry.inode)
                            .and_then(|s_ino| {
                                Self::read_data_internal(&guard, entry.inode, &s_ino)
                            });
                        match sst_res {
                            Ok(sst_bytes) => {
                                match crate::kv::sst::verify_sst_all_blocks_crc(&sst_bytes) {
                                    Ok(n) => {
                                        kv_sst_blocks_checked += n;
                                    }
                                    Err(msg) => {
                                        issues.push(ScrubIssue {
                                            kind: ScrubIssueKind::KvSstCorrupt,
                                            inode_id: Some(entry.inode),
                                            block_id: None,
                                            path: Some(sst_path),
                                            detail: msg,
                                        });
                                    }
                                }
                            }
                            Err(e) => {
                                issues.push(ScrubIssue {
                                    kind: ScrubIssueKind::KvSstCorrupt,
                                    inode_id: Some(entry.inode),
                                    block_id: None,
                                    path: Some(sst_path),
                                    detail: format!("Failed to read KV SST: {e}"),
                                });
                            }
                        }
                    }
                }
            }

            for entry in entries {
                if let Ok(child_ino) = Self::read_allocated_inode_internal(&guard, entry.inode)
                    && child_ino.mode == crate::inode::FileType::Directory
                {
                    let child_path = if dir_path == "/" {
                        format!("/{}", entry.name)
                    } else {
                        format!("{dir_path}/{}", entry.name)
                    };
                    dir_bfs.push((child_path, entry.inode));
                }
            }
        }

        let is_clean = issues.is_empty();
        Ok(ScrubReport {
            is_clean,
            metadata_crc_enabled,
            fsck,
            inodes_checked,
            indirect_blocks_checked,
            directory_blocks_checked,
            xattr_blocks_checked,
            kv_manifests_checked,
            kv_sst_files_checked,
            kv_sst_blocks_checked,
            issues,
        })
    }
}

#[cfg(test)]
mod maintenance_tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn repro_journaled_defrag_seekable_self_overlap_no_livelock() {
        let dir = tempdir().unwrap();
        let img_path = dir.path().join("defrag_self_overlap.img");
        let dm = DiskManager::open_journaled(&img_path, 4 * 1024 * 1024).unwrap();
        dm.set_durability_mode(DurabilityMode::Strict);
        let root = dm.superblock().root_inode;

        // Allocate leading 1-block files, then a multi-block Seekable 64K file, then tail 1-block files.
        let lead = dm
            .create_file_with_data(root, "lead.bin", &[0x11u8; 2048], CompressionMode::Never)
            .unwrap();
        let _ = lead;
        let seek_payload: Vec<u8> = (0..(140 * 1024)).map(|i| (i % 199) as u8).collect();
        let seek_id = dm
            .create_file_with_data(
                root,
                "seek64k.bin",
                &seek_payload,
                CompressionMode::Seekable {
                    chunk_size: 65536,
                    level: 1,
                },
            )
            .unwrap();
        let tail_id = dm
            .create_file_with_data(root, "tail.bin", &[0x22u8; 2048], CompressionMode::Never)
            .unwrap();

        // Deleting lead.bin frees block(s) ahead of seek64k.bin so its target overlaps its own
        // multi-block run while smaller tail_id sits behind it.
        dm.delete_file(root, "lead.bin").unwrap();
        let p = dm.backing_path().to_str().unwrap().to_string();
        dm.defragment(&p, DefragMode::InPlace, None).unwrap();

        assert!(dm.verify_integrity().unwrap().is_clean);
        assert_eq!(dm.read_data(seek_id).unwrap(), seek_payload);
        assert_eq!(dm.read_data(tail_id).unwrap(), &[0x22u8; 2048]);
    }

    #[test]
    fn repro_inplace_defrag_handles_zero_byte_compressed_file() {
        let dir = tempdir().unwrap();
        for (name, journaled) in [("plain.img", false), ("journaled.img", true)] {
            let img_path = dir.path().join(name);
            let dm = DiskManager::open_with_options(
                &img_path,
                4 * 1024 * 1024,
                None,
                journaled,
                crate::storage::StorageMode::Mmap,
            )
            .unwrap();
            let root = dm.superblock().root_inode;

            let _lead = dm
                .create_file_with_data(root, "lead.bin", &[0xAAu8; 4096], CompressionMode::Never)
                .unwrap();
            let zf = dm
                .create_file_with_data(
                    root,
                    "empty_compressed.bin",
                    b"compressible payload before truncate",
                    CompressionMode::Always,
                )
                .unwrap();
            dm.truncate(zf, 0).unwrap();
            let ino = dm.read_inode(zf).unwrap();
            assert_eq!(ino.size, 0);
            assert!(ino.compressed_size > 0);
            assert_ne!(ino.blocks[0], 0);

            let tail = dm
                .create_file_with_data(root, "tail.bin", &[0xBBu8; 4096], CompressionMode::Never)
                .unwrap();
            dm.delete_file(root, "lead.bin").unwrap();

            let p = dm.backing_path().to_str().unwrap().to_string();
            dm.defragment(&p, DefragMode::InPlace, None).unwrap();

            assert!(dm.verify_integrity().unwrap().is_clean);
            assert!(dm.read_data(zf).unwrap().is_empty());
            assert_eq!(dm.read_data(tail).unwrap(), &[0xBBu8; 4096]);
        }
    }

    #[test]
    fn repro_m2_defrag_inplace_bumps_inode_gen_and_clears_cache_on_error() {
        let dir = tempfile::tempdir().unwrap();
        let img = dir.path().join("repro_m2_defrag.img");
        let dm = DiskManager::open_journaled(&img, 4 * 1024 * 1024).unwrap();
        let root = dm.superblock().root_inode;

        let lead = dm
            .create_file_with_data(root, "lead.bin", &[0x11u8; 4096], CompressionMode::Never)
            .unwrap();
        let big = dm
            .create_file_with_data(root, "big.bin", &[0x22u8; 48 * 1024], CompressionMode::Never)
            .unwrap();
        dm.delete_file(root, "lead.bin").unwrap();
        let _ = lead;

        let gen_before = dm.inner.read().unwrap().inode_gen(big);
        let p = dm.backing_path().to_str().unwrap().to_string();
        dm.defragment(&p, DefragMode::InPlace, None).unwrap();
        let gen_after = dm.inner.read().unwrap().inode_gen(big);
        assert_ne!(
            gen_after, gen_before,
            "defragment_inplace must bump inode_gen for indirect-leaf moves"
        );
        assert_eq!(dm.read_data(big).unwrap(), vec![0x22u8; 48 * 1024]);
        assert!(dm.verify_integrity().unwrap().is_clean);
    }
}

#[cfg(kani)]
mod verification {
    use super::*;

    /// Formally prove that:
    /// 1. `should_preload_bitmap_eagerly` never eagerly preloads read-only mounts and respects
    ///    the `threshold_bytes` ceiling for read-write mounts.
    /// 2. Splitting a data bitmap into smaller chunks fed sequentially through
    ///    `FragmentationScanState` yields exact equivalence with scanning one contiguous bitmap
    ///    across free runs spanning chunk boundaries (both sub-word tails and full 64-bit words).
    #[kani::proof]
    #[kani::unwind(66)]
    fn proof_paged_bitmap_policy_and_frag_scan_equivalence() {
        let read_only: bool = kani::any();
        let bitmap_len: usize = kani::any();
        let threshold_bytes: usize = kani::any();
        let eager = crate::storage::should_preload_bitmap_eagerly(
            read_only,
            bitmap_len,
            threshold_bytes,
        );
        if read_only || bitmap_len > threshold_bytes {
            assert!(!eager);
        } else {
            assert!(eager);
        }

        // Case A: Sub-word cross-chunk equivalence over arbitrary 16-bit bitmaps split at byte 1.
        let small: [u8; 2] = kani::any();
        let small_bits: usize = kani::any();
        kani::assume(small_bits > 0 && small_bits <= 16);

        let mut single_small = FragmentationScanState::new();
        single_small.feed_slice(&small, small_bits);
        let full_small = single_small.counts(small_bits);

        let first_bits = 8usize.min(small_bits);
        let mut chunked_small = FragmentationScanState::new();
        chunked_small.feed_slice(&small[..1], first_bits);
        if small_bits > 8 {
            chunked_small.feed_slice(&small[1..], small_bits - 8);
        }
        assert_eq!(chunked_small.counts(small_bits), full_small);

        // Case B: Full 64-bit word + remainder cross-chunk equivalence (all-0 / all-1 / mixed).
        let boundary_byte: u8 = kani::any();
        let tail_byte: u8 = kani::any();
        let mut word_buf = [0u8; 9];
        word_buf[7] = boundary_byte;
        word_buf[8] = tail_byte;
        let total_word_bits = 72usize;

        let mut single_word = FragmentationScanState::new();
        single_word.feed_slice(&word_buf, total_word_bits);
        let full_word = single_word.counts(total_word_bits);

        let mut chunked_word = FragmentationScanState::new();
        chunked_word.feed_slice(&word_buf[..8], 64);
        chunked_word.feed_slice(&word_buf[8..], 8);
        assert_eq!(chunked_word.counts(total_word_bits), full_word);

        kani::cover!(
            small_bits > 8 && full_small.2 >= 1,
            "Cross-chunk free run conserved identically"
        );
    }
}
