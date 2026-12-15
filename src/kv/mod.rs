//! Embedded LSM-Lite / WiscKey Key-Value engine (`src/kv`) layered on OIFS.
//!
//! Each table lives inside a reserved namespace directory `/.oifs_kv/<table>/` in the
//! same `.img` container as POSIX files:
//!
//! - **Small values (`< inline_threshold`)**: stored **inline** inside 4 KiB block-aligned
//!   sorted `.sst` files (`OIFSSST2` with prefix compression, sparse restart points, and
//!   MVCC `(user_key ASC, seq_no DESC)` internal keys; `OIFSSST1` remains supported).
//! - **Large values (`>= inline_threshold`)**: stored as standalone OIFS file inodes under
//!   `/.oifs_kv/<table>/blobs/b_<id>` (inheriting zero-copy `mmap_slice`, partial `get_range`,
//!   Zstd + SIMD pre-compression filters, and `XAES-256-GCM` encryption without compaction
//!   write amplification).
//! - **MVCC Snapshots & CAS**: non-blocking point-in-time [`KvSnapshot`] isolation and
//!   linearizable [`KvTable::compare_and_swap`].
//! - **Durability**: batch mutations append a CRC32C-checksummed `KVW2` WAL frame (with
//!   `seq_no`; legacy `KVWL` remains supported) before updating the sorted in-memory
//!   `MemTable`, and `MANIFEST` (`OIFSKVM2` / `OIFSKVM1`) switches multi-level SST sets
//!   atomically via `MANIFEST.tmp` -> `DiskManager::rename`.

pub mod bloom;
pub mod sst;
pub mod wal;

use std::collections::BTreeMap;
use std::ops::Deref;
use std::sync::{Arc, Mutex, RwLock, RwLockReadGuard};
use std::time::Instant;

use crate::disk::CompressionMode;
use crate::filters::FilterConfig;
use crate::{DiskManager, DiskManagerError, FileReadHandle, PinnedReadSlice, ReadSession};

use sst::{
    BlobRef, BuiltSst, DEFAULT_RESTART_INTERVAL, DecodedBlockEntry, DecodedBlockValue,
    MAX_KEY_BYTES, MAX_V2_INLINE_RECORD_BYTES, RawBlockValue, SST_BLOCK_SIZE, SST_FOOTER_SIZE,
    SST_V2_RECORD_HEADER_SIZE, SstBuilder, SstFooter, SstFormat, SstMeta, cmp_internal_key,
    decode_all_block_entries_versioned, decode_block_entry_span, lower_bound_in_block,
    search_data_block_versioned, validate_block_header,
};
use wal::{
    MAX_KV_LEVELS, Manifest, ManifestSstEntry, OwnedWalOp, WalOp, decode_wal_stream_records,
    encode_wal_frame_with_seq,
};

const KV_ROOT_DIR: &str = ".oifs_kv";
const BLOBS_DIR_NAME: &str = "blobs";
const MANIFEST_NAME: &str = "MANIFEST";
const MANIFEST_TMP_NAME: &str = "MANIFEST.tmp";
const CHUNKED_BLOB_THRESHOLD: usize = 16 * 1024 * 1024;
const BLOB_WRITE_CHUNK_BYTES: usize = 8 * 1024 * 1024;

/// Key-value byte pair returned by range and prefix scans.
pub type KvEntry = (Vec<u8>, Vec<u8>);

/// Errors returned by OIFS Key-Value operations.
#[derive(Debug)]
pub enum KvError {
    /// Underlying OIFS container error.
    Disk(DiskManagerError),
    /// Mutation attempted on a read-only mount.
    ReadOnly,
    /// Invalid KV table name.
    InvalidTableName(String),
    /// Requested table does not exist (e.g., opening a non-existent table read-only).
    TableNotFound(String),
    /// Key exceeds `MAX_KEY_BYTES` (2048 bytes).
    KeyTooLarge { len: usize, max: usize },
    /// Corrupted KV WAL, MANIFEST, or SST structure.
    CorruptData(String),
}

impl std::fmt::Display for KvError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Disk(e) => write!(f, "OIFS disk error: {e}"),
            Self::ReadOnly => write!(f, "KV table is mounted read-only"),
            Self::InvalidTableName(name) => write!(f, "Invalid KV table name '{name}'"),
            Self::TableNotFound(name) => write!(f, "KV table '{name}' does not exist"),
            Self::KeyTooLarge { len, max } => {
                write!(f, "KV key length {len} exceeds maximum {max} bytes")
            }
            Self::CorruptData(msg) => write!(f, "Corrupt KV metadata or SST: {msg}"),
        }
    }
}

impl std::error::Error for KvError {}

impl From<DiskManagerError> for KvError {
    fn from(e: DiskManagerError) -> Self {
        match e {
            DiskManagerError::ReadOnly => Self::ReadOnly,
            other => Self::Disk(other),
        }
    }
}

/// Configuration options for opening and tuning a [`KvTable`].
#[derive(Debug, Clone)]
pub struct KvOptions {
    /// Values strictly smaller than this (and fitting in a 4 KiB SST block) are stored
    /// inline inside SST blocks; values `>= inline_threshold` use separated OIFS blob inodes.
    pub inline_threshold: usize,
    /// Approximate MemTable size in bytes before flushing an immutable L0 SST.
    pub memtable_flush_bytes: usize,
    /// Target byte size per SST during leveled flush/compaction splits.
    pub target_sst_bytes: usize,
    /// Number of L0 SSTs that automatically triggers compaction into L1+.
    pub l0_compaction_trigger: usize,
    /// Bits per key for per-SST Bloom filters (`0` disables Bloom filters).
    pub bloom_bits_per_key: usize,
    /// Whether point lookups and scans verify each 4 KiB SST block's CRC32C checksum.
    pub verify_block_checksums: bool,
    /// Compression policy applied to external (`>= inline_threshold`) blob inodes.
    pub blob_compression: CompressionMode,
    /// Pre-compression filter pipeline applied to external blob inodes.
    pub blob_filters: FilterConfig,
    /// Enables key prefix compression inside `OIFSSST2` blocks (with periodic restart points).
    pub enable_prefix_compression: bool,
    /// Number of entries between full-key restart points in `OIFSSST2` blocks.
    pub restart_interval: u16,
    /// Maximum LSM levels (`2..=7`, default `4`: L0..L3).
    pub max_levels: usize,
    /// Byte budget for L1 (`0` = automatic `4 * target_sst_bytes.max(8 MiB)`).
    pub level1_max_bytes: usize,
    /// Size growth multiplier between consecutive sorted levels `L1 -> L2 -> ...`.
    pub level_size_multiplier: usize,
}

impl Default for KvOptions {
    fn default() -> Self {
        Self {
            inline_threshold: crate::BLOCK_SIZE,
            memtable_flush_bytes: 2 * 1024 * 1024,
            target_sst_bytes: 8 * 1024 * 1024,
            l0_compaction_trigger: 4,
            bloom_bits_per_key: 10,
            verify_block_checksums: false,
            blob_compression: CompressionMode::Never,
            blob_filters: FilterConfig::none(),
            enable_prefix_compression: true,
            restart_interval: DEFAULT_RESTART_INTERVAL,
            max_levels: 4,
            level1_max_bytes: 0,
            level_size_multiplier: 10,
        }
    }
}

/// Runtime statistics for a [`KvTable`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct KvStats {
    pub memtable_entries: usize,
    pub memtable_bytes: usize,
    pub l0_sst_count: usize,
    pub l1_sst_count: usize,
    pub l2_plus_sst_count: usize,
    pub level_sst_counts: [usize; MAX_KV_LEVELS],
    pub total_sst_entries: u64,
    pub total_sst_bytes: u64,
    pub active_wal_bytes: u64,
    pub active_snapshots: usize,
    pub oldest_snapshot_age_ms: u64,
    pub current_seq: u64,
    pub compaction_read_bytes: u64,
    pub compaction_written_bytes: u64,
}

/// Statistics returned by [`KvTable::compact`] and [`KvTable::compact_leveled`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct KvCompactStats {
    pub input_sst_count: usize,
    pub output_sst_count: usize,
    pub keys_written: u64,
    pub tombstones_dropped: u64,
    pub dead_blobs_deleted: u64,
    pub bytes_read: u64,
    pub bytes_written: u64,
    pub skipped_sst_count: usize,
}

/// Zero-copy or owned value handle returned by [`KvReadSession::get_pinned`] and [`KvPinnedRangeIter`].
#[derive(Debug, Clone)]
pub enum KvValue<'s> {
    /// Directly borrows `Mmap` or pins an `Arc<[u8; 4096]>` from `FileIo`'s `DataPageCache`.
    Pinned(PinnedReadSlice<'s>),
    /// Directly borrows an in-memory `MemTable` byte slice with zero copy.
    Borrowed(&'s [u8]),
    /// Owned byte buffer (e.g., decrypted/decompressed blob).
    Owned(Vec<u8>),
}

impl<'s> KvValue<'s> {
    #[inline]
    pub fn as_slice(&self) -> &[u8] {
        match self {
            Self::Pinned(p) => p.as_slice(),
            Self::Borrowed(s) => s,
            Self::Owned(v) => v.as_slice(),
        }
    }

    #[inline]
    pub fn len(&self) -> usize {
        self.as_slice().len()
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.as_slice().is_empty()
    }

    /// Returns `true` if backed directly by `Mmap`, `FileIo`'s `DataPageCache`, or `MemTable` without copy.
    #[inline]
    pub fn is_zero_copy(&self) -> bool {
        matches!(self, Self::Pinned(_) | Self::Borrowed(_))
    }

    #[inline]
    pub fn into_vec(self) -> Vec<u8> {
        match self {
            Self::Pinned(p) => p.as_slice().to_vec(),
            Self::Borrowed(s) => s.to_vec(),
            Self::Owned(v) => v,
        }
    }
}

impl Deref for KvValue<'_> {
    type Target = [u8];

    #[inline]
    fn deref(&self) -> &Self::Target {
        self.as_slice()
    }
}

impl AsRef<[u8]> for KvValue<'_> {
    #[inline]
    fn as_ref(&self) -> &[u8] {
        self.as_slice()
    }
}

#[derive(Debug, Clone)]
enum BatchMutation {
    Put { key: Vec<u8>, value: Vec<u8> },
    Delete { key: Vec<u8> },
}

/// Explicit batch of `put` / `delete` mutations committed atomically in a single WAL frame
/// (or direct-flushed straight into a sorted L0 SST when large).
#[derive(Debug, Clone, Default)]
pub struct KvWriteBatch {
    ops: Vec<BatchMutation>,
}

impl KvWriteBatch {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_capacity(capacity: usize) -> Self {
        Self {
            ops: Vec::with_capacity(capacity),
        }
    }

    pub fn put(&mut self, key: impl AsRef<[u8]>, value: impl AsRef<[u8]>) -> &mut Self {
        self.ops.push(BatchMutation::Put {
            key: key.as_ref().to_vec(),
            value: value.as_ref().to_vec(),
        });
        self
    }

    pub fn delete(&mut self, key: impl AsRef<[u8]>) -> &mut Self {
        self.ops.push(BatchMutation::Delete {
            key: key.as_ref().to_vec(),
        });
        self
    }

    #[inline]
    pub fn len(&self) -> usize {
        self.ops.len()
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.ops.is_empty()
    }

    pub fn clear(&mut self) {
        self.ops.clear();
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct InternalKey {
    user_key: Vec<u8>,
    seq_no: u64,
}

impl Ord for InternalKey {
    #[inline]
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        cmp_internal_key(&self.user_key, self.seq_no, &other.user_key, other.seq_no)
    }
}

impl PartialOrd for InternalKey {
    #[inline]
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

/// Maps `seq` into its snapshot visibility stripe against sorted ascending snapshot sequence
/// numbers `sorted_snaps`. Versions in the same stripe have identical visibility across all
/// open snapshots (and current latest readers), so older versions in the same stripe can be
/// safely garbage collected.
#[inline]
pub(crate) fn snapshot_stripe(seq: u64, sorted_snaps: &[u64]) -> usize {
    sorted_snaps.partition_point(|&s| s < seq)
}

/// Selects the contiguous range `start..end` of sorted non-overlapping intervals
/// `(min_k, max_k)` that overlap `[target_min, target_max]` (inclusive).
pub(crate) fn select_overlapping_range(
    intervals: &[(&[u8], &[u8])],
    target_min: &[u8],
    target_max: &[u8],
) -> std::ops::Range<usize> {
    if intervals.is_empty() || target_min > target_max {
        return 0..0;
    }
    let start = intervals.partition_point(|(_, max_k)| *max_k < target_min);
    let mut end = start;
    while end < intervals.len() && intervals[end].0 <= target_max {
        end += 1;
    }
    start..end
}

/// Evaluates whether the newest-to-oldest stream of versions for a single key should keep
/// an entry with `(seq_no, is_tombstone)` given `last_kept_stripe`, `sorted_snaps`, and
/// whether any lower LSM level could contain older entries for this key.
/// Used by MemTable pruning, SST compaction, and Kani formal proofs.
#[inline]
pub(crate) fn retain_version_step(
    seq_no: u64,
    sorted_snaps: &[u64],
    last_kept_stripe: &mut Option<usize>,
) -> bool {
    let stripe = snapshot_stripe(seq_no, sorted_snaps);
    if *last_kept_stripe == Some(stripe) {
        return false;
    }
    *last_kept_stripe = Some(stripe);
    true
}

#[derive(Debug, Clone)]
enum MemValue {
    Inline(Vec<u8>),
    Blob(BlobRef),
    Tombstone,
}

impl MemValue {
    #[inline]
    fn approx_bytes(&self) -> usize {
        match self {
            Self::Inline(v) => v.len() + 24,
            Self::Blob(_) => 32,
            Self::Tombstone => 8,
        }
    }

    #[inline]
    fn blob_ref(&self) -> Option<BlobRef> {
        match self {
            Self::Blob(b) => Some(*b),
            _ => None,
        }
    }
}

#[derive(Debug, Default)]
struct MemTable {
    entries: BTreeMap<InternalKey, MemValue>,
    approx_bytes: usize,
}

impl MemTable {
    fn get_at(&self, user_key: &[u8], read_seq: u64) -> Option<&MemValue> {
        let seek = InternalKey {
            user_key: user_key.to_vec(),
            seq_no: read_seq,
        };
        let (ik, mv) = self.entries.range(seek..).next()?;
        if ik.user_key.as_slice() == user_key {
            Some(mv)
        } else {
            None
        }
    }

    fn apply_versioned(
        &mut self,
        key: Vec<u8>,
        seq_no: u64,
        val: MemValue,
        sorted_snaps: &[u64],
        dead_blobs: &mut Vec<BlobRef>,
    ) {
        let new_val_bytes = val.approx_bytes();
        let key_len = key.len();
        let ik = InternalKey {
            user_key: key.clone(),
            seq_no,
        };
        if let Some(old) = self.entries.insert(ik, val) {
            if let Some(b) = old.blob_ref() {
                dead_blobs.push(b);
            }
            self.approx_bytes = self
                .approx_bytes
                .saturating_sub(old.approx_bytes())
                .saturating_add(new_val_bytes);
        } else {
            self.approx_bytes = self
                .approx_bytes
                .saturating_add(key_len + 40 + new_val_bytes);
        }

        // Prune older shadowed versions of `key` within the same snapshot stripe.
        let lower = InternalKey {
            user_key: key.clone(),
            seq_no: u64::MAX,
        };
        let upper = InternalKey {
            user_key: key,
            seq_no: 0,
        };
        let mut to_remove = Vec::new();
        let mut last_stripe = None;
        for (existing_ik, _) in self.entries.range(lower..=upper) {
            if !retain_version_step(existing_ik.seq_no, sorted_snaps, &mut last_stripe) {
                to_remove.push(existing_ik.clone());
            }
        }
        for rem in to_remove {
            if let Some(old) = self.entries.remove(&rem) {
                if let Some(b) = old.blob_ref() {
                    dead_blobs.push(b);
                }
                self.approx_bytes = self
                    .approx_bytes
                    .saturating_sub(rem.user_key.len() + 40 + old.approx_bytes());
            }
        }
    }
}

struct MergedSstOutput {
    out_ssts: Vec<SstMeta>,
    next_sst_id: u64,
    keys_written: u64,
    tombstones_dropped: u64,
    dead_blobs: Vec<BlobRef>,
}

struct KvState {
    memtable: MemTable,
    pending_mem_dead_blobs: Vec<BlobRef>,
    /// Authoritative `blob_id -> blob_inode_id` mapping sourced from `blobs_dir_inode`.
    known_blobs: crate::FxHashMap<u64, u64>,
    /// LSM levels:
    /// - `levels[0]` = L0 SSTs ordered oldest -> newest (lookups search in reverse).
    /// - `levels[1..]` = non-overlapping SST runs sorted by ascending `min_key`.
    levels: Vec<Vec<SstMeta>>,
    next_sst_id: u64,
    next_blob_id: u64,
    active_wal_id: u64,
    wal_inode: Option<u64>,
    wal_offset: u64,
    last_seq: u64,
    next_snap_id: u64,
    active_snapshots: BTreeMap<u64, (u64, Instant)>,
    compaction_read_bytes: u64,
    compaction_written_bytes: u64,
}

impl KvState {
    fn sorted_snap_seqs(&self) -> Vec<u64> {
        let mut seqs: Vec<u64> = self
            .active_snapshots
            .values()
            .map(|&(seq, _)| seq)
            .collect();
        seqs.sort_unstable();
        seqs.dedup();
        seqs
    }

    fn manifest_levels(&self) -> Vec<Vec<ManifestSstEntry>> {
        self.levels
            .iter()
            .map(|lvl| {
                lvl.iter()
                    .map(|s| ManifestSstEntry {
                        sst_id: s.sst_id,
                        inode_id: s.inode_id,
                        file_size: s.file_size,
                    })
                    .collect()
            })
            .collect()
    }
}

fn manifest_entries_from_ssts(levels: &[Vec<SstMeta>]) -> Vec<Vec<ManifestSstEntry>> {
    levels
        .iter()
        .map(|lvl| {
            lvl.iter()
                .map(|s| ManifestSstEntry {
                    sst_id: s.sst_id,
                    inode_id: s.inode_id,
                    file_size: s.file_size,
                })
                .collect()
        })
        .collect()
}

struct KvTableInner {
    dm: DiskManager,
    name: String,
    table_dir_inode: u64,
    blobs_dir_inode: u64,
    opts: KvOptions,
    write_mu: Mutex<()>,
    state: RwLock<KvState>,
}

/// High-performance sorted Key-Value table hosted inside an OIFS `.img` container.
#[derive(Clone)]
pub struct KvTable {
    inner: Arc<KvTableInner>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BlobSpec<'a> {
    Data(&'a [u8]),
}

fn validate_table_name(name: &str) -> Result<(), KvError> {
    if name.is_empty() || name.len() > 64 || name == "." || name == ".." || name.starts_with("_e_")
    {
        return Err(KvError::InvalidTableName(name.to_string()));
    }
    if !name
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'))
    {
        return Err(KvError::InvalidTableName(name.to_string()));
    }
    Ok(())
}

#[inline]
fn validate_key(key: &[u8]) -> Result<(), KvError> {
    if key.len() > MAX_KEY_BYTES {
        return Err(KvError::KeyTooLarge {
            len: key.len(),
            max: MAX_KEY_BYTES,
        });
    }
    Ok(())
}

#[inline]
fn should_inline(key_len: usize, val_len: usize, opts: &KvOptions) -> bool {
    val_len < opts.inline_threshold
        && SST_V2_RECORD_HEADER_SIZE + key_len + val_len <= MAX_V2_INLINE_RECORD_BYTES
}

#[inline]
fn sst_filename(sst_id: u64) -> String {
    format!("sst_{sst_id:016x}.sst")
}

#[inline]
fn wal_filename(wal_id: u64) -> String {
    format!("wal_{wal_id:016x}.log")
}

#[inline]
fn blob_filename(blob_id: u64) -> String {
    format!("b_{blob_id:016x}")
}

fn parse_prefixed_hex(name: &str, prefix: &str, suffix: &str) -> Option<u64> {
    let rest = name.strip_prefix(prefix)?.strip_suffix(suffix)?;
    if rest.is_empty() {
        return None;
    }
    u64::from_str_radix(rest, 16).ok()
}

fn is_not_found(err: &DiskManagerError) -> bool {
    matches!(err, DiskManagerError::Io(io) if io.kind() == std::io::ErrorKind::NotFound)
}

fn is_already_exists(err: &DiskManagerError) -> bool {
    matches!(err, DiskManagerError::Io(io) if io.kind() == std::io::ErrorKind::AlreadyExists)
}

fn ensure_dir(dm: &DiskManager, parent_inode_id: u64, name: &str) -> Result<u64, KvError> {
    match dm.lookup(parent_inode_id, name) {
        Ok(id) => Ok(id),
        Err(e) if is_not_found(&e) => match dm.create_directory(parent_inode_id, name) {
            Ok(id) => Ok(id),
            Err(e2) if is_already_exists(&e2) => Ok(dm.lookup(parent_inode_id, name)?),
            Err(e2) => Err(e2.into()),
        },
        Err(e) => Err(e.into()),
    }
}

fn load_sst_meta(dm: &DiskManager, entry: ManifestSstEntry) -> Result<SstMeta, KvError> {
    let inode = dm.read_allocated_inode(entry.inode_id)?;
    let actual_size = inode.size;
    if actual_size < SST_FOOTER_SIZE as u64 {
        return Err(KvError::CorruptData(format!(
            "SST {} size {actual_size} smaller than 64B footer",
            entry.sst_id
        )));
    }
    if actual_size != entry.file_size {
        return Err(KvError::CorruptData(format!(
            "SST {} size mismatch: manifest={}, inode={actual_size}",
            entry.sst_id, entry.file_size
        )));
    }
    let mut footer_buf = [0u8; SST_FOOTER_SIZE];
    let n = dm.read_at(
        entry.inode_id,
        actual_size - SST_FOOTER_SIZE as u64,
        &mut footer_buf,
    )?;
    if n != SST_FOOTER_SIZE {
        return Err(KvError::CorruptData(format!(
            "Short read on SST {} footer",
            entry.sst_id
        )));
    }
    let footer = SstFooter::decode(&footer_buf, actual_size)
        .map_err(|msg| KvError::CorruptData(format!("SST {}: {msg}", entry.sst_id)))?;
    let meta_len = footer.meta_len();
    let mut meta_buf = DiskManager::try_alloc_zeroed_vec(meta_len)?;
    let mn = dm.read_at(entry.inode_id, footer.bloom_offset, &mut meta_buf)?;
    if mn != meta_len {
        return Err(KvError::CorruptData(format!(
            "Short read on SST {} metadata",
            entry.sst_id
        )));
    }
    SstMeta::decode_meta(entry.sst_id, entry.inode_id, actual_size, &footer, &meta_buf)
        .map_err(|msg| KvError::CorruptData(format!("SST {}: {msg}", entry.sst_id)))
}

fn write_blob_file(
    dm: &DiskManager,
    blobs_dir_inode: u64,
    name: &str,
    data: &[u8],
    opts: &KvOptions,
) -> Result<u64, KvError> {
    let use_chunked = data.len() > CHUNKED_BLOB_THRESHOLD
        && !matches!(opts.blob_compression, CompressionMode::Seekable { .. });
    if !use_chunked {
        return Ok(dm.create_file_with_data_with_filters(
            blobs_dir_inode,
            name,
            data,
            opts.blob_compression,
            opts.blob_filters,
        )?);
    }

    let ino = dm.create_file(blobs_dir_inode, name)?;
    let res = (|| -> Result<(), DiskManagerError> {
        let mut off = 0usize;
        while off < data.len() {
            let end = (off + BLOB_WRITE_CHUNK_BYTES).min(data.len());
            dm.write_data_with_filters(
                ino,
                off as u64,
                &data[off..end],
                opts.blob_compression,
                opts.blob_filters,
            )?;
            off = end;
        }
        Ok(())
    })();
    if let Err(e) = res {
        let _ = dm.delete_file(blobs_dir_inode, name);
        return Err(e.into());
    }
    Ok(ino)
}

fn write_manifest_atomic(
    dm: &DiskManager,
    table_dir_inode: u64,
    manifest: &Manifest,
) -> Result<(), KvError> {
    let bytes = manifest.encode();
    let _ = dm.delete_file(table_dir_inode, MANIFEST_TMP_NAME);
    dm.create_file_with_data(
        table_dir_inode,
        MANIFEST_TMP_NAME,
        &bytes,
        CompressionMode::Never,
    )?;
    dm.rename(
        table_dir_inode,
        MANIFEST_TMP_NAME,
        table_dir_inode,
        MANIFEST_NAME,
    )?;
    Ok(())
}

impl KvTable {
    fn open_internal(dm: &DiskManager, name: &str, opts: KvOptions) -> Result<Self, KvError> {
        validate_table_name(name)?;
        let ro = dm.is_read_only();
        let root_ino = dm.read_inode(0).map(|_| 0u64)?;

        let kv_root_inode = if ro {
            match dm.lookup(root_ino, KV_ROOT_DIR) {
                Ok(id) => id,
                Err(e) if is_not_found(&e) => return Err(KvError::TableNotFound(name.to_string())),
                Err(e) => return Err(e.into()),
            }
        } else {
            ensure_dir(dm, root_ino, KV_ROOT_DIR)?
        };

        let table_dir_inode = if ro {
            match dm.lookup(kv_root_inode, name) {
                Ok(id) => id,
                Err(e) if is_not_found(&e) => return Err(KvError::TableNotFound(name.to_string())),
                Err(e) => return Err(e.into()),
            }
        } else {
            ensure_dir(dm, kv_root_inode, name)?
        };

        let blobs_dir_inode = if ro {
            match dm.lookup(table_dir_inode, BLOBS_DIR_NAME) {
                Ok(id) => id,
                Err(e) if is_not_found(&e) => return Err(KvError::TableNotFound(name.to_string())),
                Err(e) => return Err(e.into()),
            }
        } else {
            ensure_dir(dm, table_dir_inode, BLOBS_DIR_NAME)?
        };

        let num_levels = opts.max_levels.clamp(2, MAX_KV_LEVELS);
        let mut manifest = match dm.lookup(table_dir_inode, MANIFEST_NAME) {
            Ok(m_ino) => {
                let bytes = dm.read_data(m_ino)?;
                let mut m =
                    Manifest::decode(&bytes).map_err(|msg| KvError::CorruptData(msg.to_string()))?;
                m.ensure_levels(num_levels);
                m
            }
            Err(e) if is_not_found(&e) => {
                if ro {
                    return Err(KvError::TableNotFound(name.to_string()));
                }
                let init = Manifest::initial(num_levels);
                write_manifest_atomic(dm, table_dir_inode, &init)?;
                init
            }
            Err(e) => return Err(e.into()),
        };

        // Load sparse metadata (footer + bloom + fences) across all levels -> O(1) open.
        let mut levels: Vec<Vec<SstMeta>> = Vec::with_capacity(manifest.levels.len());
        let mut max_sst_seq = 0u64;
        for lvl_entries in &manifest.levels {
            let mut lvl_metas = Vec::with_capacity(lvl_entries.len());
            for entry in lvl_entries {
                let meta = load_sst_meta(dm, *entry)?;
                max_sst_seq = max_sst_seq.max(meta.max_seq);
                lvl_metas.push(meta);
            }
            levels.push(lvl_metas);
        }

        // Replay active WAL (`KVW2` or legacy `KVWL`) into MemTable.
        let mut memtable = MemTable::default();
        let mut dead_from_replay = Vec::new();
        let mut max_replayed_blob_id = 0u64;
        let mut max_seq = manifest.last_seq.max(max_sst_seq);
        let wal_name = wal_filename(manifest.active_wal_id);
        let (wal_inode, wal_offset) = match dm.lookup(table_dir_inode, &wal_name) {
            Ok(w_ino) => {
                let wal_bytes = dm.read_data(w_ino)?;
                let (records, valid_len) = decode_wal_stream_records(&wal_bytes);
                let mut prev_wal_seq = None;
                let mut assigned_seq = max_seq;
                for rec in records {
                    let rec_seq = if rec.seq_no > 0 {
                        prev_wal_seq = Some(rec.seq_no);
                        max_seq = max_seq.max(rec.seq_no);
                        rec.seq_no
                    } else {
                        // Legacy `KVWL` frame without seq_no: synthesize monotonic sequence.
                        if prev_wal_seq != Some(0) || assigned_seq == 0 {
                            assigned_seq = assigned_seq.max(max_seq).saturating_add(1);
                            prev_wal_seq = Some(0);
                        }
                        max_seq = max_seq.max(assigned_seq);
                        assigned_seq
                    };
                    match rec.op {
                        OwnedWalOp::Inline { key, value } => {
                            memtable.apply_versioned(
                                key,
                                rec_seq,
                                MemValue::Inline(value),
                                &[],
                                &mut dead_from_replay,
                            );
                        }
                        OwnedWalOp::BlobRef { key, blob } => {
                            max_replayed_blob_id = max_replayed_blob_id.max(blob.blob_id);
                            memtable.apply_versioned(
                                key,
                                rec_seq,
                                MemValue::Blob(blob),
                                &[],
                                &mut dead_from_replay,
                            );
                        }
                        OwnedWalOp::Tombstone { key } => {
                            memtable.apply_versioned(
                                key,
                                rec_seq,
                                MemValue::Tombstone,
                                &[],
                                &mut dead_from_replay,
                            );
                        }
                    }
                }
                if !ro && valid_len < wal_bytes.len() {
                    let _ = dm.write_data_truncated(
                        w_ino,
                        &wal_bytes[..valid_len],
                        CompressionMode::Never,
                    );
                }
                (Some(w_ino), valid_len as u64)
            }
            Err(e) if is_not_found(&e) => (None, 0),
            Err(e) => return Err(e.into()),
        };

        // Advance IDs past any existing objects & clean orphan tmp/SST/stale WAL files on RW mount.
        let mut known_blobs = crate::FxHashMap::default();
        if !ro {
            let entries = dm.list_dir(table_dir_inode)?;
            for de in entries {
                if de.name == MANIFEST_TMP_NAME {
                    let _ = dm.delete_file(table_dir_inode, &de.name);
                } else if let Some(sst_id) = parse_prefixed_hex(&de.name, "sst_", ".sst") {
                    let live = manifest.all_entries().any(|s| s.sst_id == sst_id);
                    if !live {
                        let _ = dm.delete_file(table_dir_inode, &de.name);
                    }
                } else if let Some(wid) = parse_prefixed_hex(&de.name, "wal_", ".log")
                    && wid != manifest.active_wal_id
                {
                    let _ = dm.delete_file(table_dir_inode, &de.name);
                }
            }
            let blob_entries = dm.list_dir(blobs_dir_inode)?;
            for be in blob_entries {
                if let Some(bid) = parse_prefixed_hex(&be.name, "b_", "") {
                    known_blobs.insert(bid, be.inode);
                    manifest.next_blob_id = manifest.next_blob_id.max(bid + 1);
                }
            }
            manifest.next_blob_id = manifest.next_blob_id.max(max_replayed_blob_id + 1);
        }

        let next_sst_id = manifest.next_sst_id.max(
            levels
                .iter()
                .flat_map(|lvl| lvl.iter())
                .map(|s| s.sst_id + 1)
                .max()
                .unwrap_or(1),
        );

        Ok(Self {
            inner: Arc::new(KvTableInner {
                dm: dm.clone(),
                name: name.to_string(),
                table_dir_inode,
                blobs_dir_inode,
                opts,
                write_mu: Mutex::new(()),
                state: RwLock::new(KvState {
                    memtable,
                    pending_mem_dead_blobs: dead_from_replay,
                    known_blobs,
                    levels,
                    next_sst_id,
                    next_blob_id: manifest.next_blob_id,
                    active_wal_id: manifest.active_wal_id,
                    wal_inode,
                    wal_offset,
                    last_seq: max_seq,
                    next_snap_id: 1,
                    active_snapshots: BTreeMap::new(),
                    compaction_read_bytes: 0,
                    compaction_written_bytes: 0,
                }),
            }),
        })
    }

    #[inline]
    fn new_sst_builder(&self) -> SstBuilder {
        SstBuilder::new_v2(
            self.inner.opts.bloom_bits_per_key,
            self.inner.opts.enable_prefix_compression,
            self.inner.opts.restart_interval,
        )
    }

    #[inline]
    fn effective_target_sst_bytes(&self) -> usize {
        self.inner.opts.target_sst_bytes.max(SST_BLOCK_SIZE)
    }

    #[inline]
    fn level_budget_bytes(&self, level: usize) -> usize {
        let l1_base = if self.inner.opts.level1_max_bytes > 0 {
            self.inner.opts.level1_max_bytes
        } else {
            self.inner
                .opts
                .target_sst_bytes
                .max(8 * 1024 * 1024)
                .saturating_mul(4)
        };
        let mult = self.inner.opts.level_size_multiplier.max(2);
        let mut budget = l1_base;
        for _ in 1..level {
            budget = budget.saturating_mul(mult);
        }
        budget
    }

    /// Returns this table's name.
    pub fn name(&self) -> &str {
        &self.inner.name
    }

    /// Returns a point-in-time read session pinning the table state and OIFS `ReadSession`.
    #[inline]
    pub fn read_session(&self) -> KvReadSession<'_> {
        let state = self.inner.state.read().unwrap();
        let dm_session = self.inner.dm.begin_read();
        KvReadSession {
            table: self,
            state,
            dm_session,
            read_seq: u64::MAX,
        }
    }

    /// Opens a read session pinned to `read_seq` for MVCC snapshot isolation.
    #[inline]
    fn read_session_at(&self, read_seq: u64) -> KvReadSession<'_> {
        let state = self.inner.state.read().unwrap();
        let dm_session = self.inner.dm.begin_read();
        KvReadSession {
            table: self,
            state,
            dm_session,
            read_seq,
        }
    }

    /// Alias for [`Self::read_session`].
    #[inline]
    pub fn begin_read(&self) -> KvReadSession<'_> {
        self.read_session()
    }

    /// Creates a non-blocking MVCC point-in-time snapshot pinned at the current committed
    /// sequence number. Writers and readers continue without blocking; old overwritten
    /// versions and blobs visible to the snapshot are preserved until [`KvSnapshot::drop`].
    pub fn snapshot(&self) -> KvSnapshot {
        let mut st = self.inner.state.write().unwrap();
        let snap_id = st.next_snap_id;
        st.next_snap_id += 1;
        let seq_no = st.last_seq;
        st.active_snapshots.insert(snap_id, (seq_no, Instant::now()));
        KvSnapshot {
            table: self.clone(),
            snap_id,
            seq_no,
        }
    }

    /// Atomically compares `key`'s current value against `expected` (`None` = absent) and,
    /// if equal, replaces it with `new_value` (`None` = delete). Returns `Ok(true)` if the swap
    /// succeeded or `Ok(false)` if the current value did not match `expected`.
    pub fn compare_and_swap(
        &self,
        key: impl AsRef<[u8]>,
        expected: Option<&[u8]>,
        new_value: Option<&[u8]>,
    ) -> Result<bool, KvError> {
        if self.inner.dm.is_read_only() {
            return Err(KvError::ReadOnly);
        }
        let k = key.as_ref();
        validate_key(k)?;
        let _wlock = self.inner.write_mu.lock().unwrap();
        let current = self.read_session().get(k)?;
        if current.as_deref() != expected {
            return Ok(false);
        }
        let mut batch = KvWriteBatch::with_capacity(1);
        match new_value {
            Some(v) => {
                batch.put(k, v);
            }
            None => {
                batch.delete(k);
            }
        }
        self.write_batch_locked(batch)?;
        Ok(true)
    }

    /// Inserts or overwrites `(key, value)` durably via the KV WAL.
    pub fn put(&self, key: impl AsRef<[u8]>, value: impl AsRef<[u8]>) -> Result<(), KvError> {
        let mut batch = KvWriteBatch::with_capacity(1);
        batch.put(key, value);
        self.write_batch(batch)
    }

    /// Deletes `key` durably via the KV WAL (inserts a tombstone).
    pub fn delete(&self, key: impl AsRef<[u8]>) -> Result<(), KvError> {
        let mut batch = KvWriteBatch::with_capacity(1);
        batch.delete(key);
        self.write_batch(batch)
    }

    /// Commits all operations in `batch` atomically, either via WAL append or Direct-Flush SST.
    pub fn write_batch(&self, batch: KvWriteBatch) -> Result<(), KvError> {
        if self.inner.dm.is_read_only() {
            return Err(KvError::ReadOnly);
        }
        if batch.is_empty() {
            return Ok(());
        }
        let _wlock = self.inner.write_mu.lock().unwrap();
        self.write_batch_locked(batch)
    }

    fn write_batch_locked(&self, batch: KvWriteBatch) -> Result<(), KvError> {
        if batch.is_empty() {
            return Ok(());
        }
        // Deduplicate last-write-wins before allocating any blobs so shadowed writes in the
        // same batch never create orphan blob files.
        let mut dedup: BTreeMap<Vec<u8>, Option<Vec<u8>>> = BTreeMap::new();
        for op in batch.ops {
            match op {
                BatchMutation::Put { key, value } => {
                    validate_key(&key)?;
                    dedup.insert(key, Some(value));
                }
                BatchMutation::Delete { key } => {
                    validate_key(&key)?;
                    dedup.insert(key, None);
                }
            }
        }
        let mut approx_delta = 0usize;
        let mut user_bytes = 0u64;
        for (k, v_opt) in &dedup {
            approx_delta += k.len() + 40;
            user_bytes = user_bytes.saturating_add(k.len() as u64);
            if let Some(v) = v_opt {
                user_bytes = user_bytes.saturating_add(v.len() as u64);
                if should_inline(k.len(), v.len(), &self.inner.opts) {
                    approx_delta += v.len() + 24;
                } else {
                    approx_delta += 32;
                }
            } else {
                approx_delta += 8;
            }
        }

        let (cur_mem_bytes, base_blob_id, commit_seq) = {
            let st = self.inner.state.read().unwrap();
            (
                st.memtable.approx_bytes,
                st.next_blob_id,
                st.last_seq.saturating_add(1),
            )
        };

        let mut next_blob_id = base_blob_id;
        let mut blob_specs: Vec<(&[u8], u64, BlobSpec<'_>)> = Vec::new();
        for (k, v_opt) in &dedup {
            if let Some(v) = v_opt
                && !should_inline(k.len(), v.len(), &self.inner.opts)
            {
                let bid = next_blob_id;
                next_blob_id += 1;
                blob_specs.push((k.as_slice(), bid, BlobSpec::Data(v.as_slice())));
            }
        }

        // Create external blobs first (batching <= 16 MiB blobs via one `WriteBatch`).
        let created_blobs = self.create_blobs_batch(&blob_specs)?;
        let mut blob_iter = created_blobs.into_iter();
        let mut resolved_entries: Vec<(Vec<u8>, MemValue)> = Vec::with_capacity(dedup.len());
        for (k, v_opt) in dedup {
            match v_opt {
                Some(v) if should_inline(k.len(), v.len(), &self.inner.opts) => {
                    resolved_entries.push((k, MemValue::Inline(v)));
                }
                Some(_) => {
                    let b = blob_iter.next().expect("blob count matches");
                    resolved_entries.push((k, MemValue::Blob(b)));
                }
                None => {
                    resolved_entries.push((k, MemValue::Tombstone));
                }
            }
        }

        let use_direct_flush = cur_mem_bytes.saturating_add(approx_delta)
            >= self.inner.opts.memtable_flush_bytes;

        let res = if use_direct_flush {
            self.direct_flush_locked(resolved_entries, next_blob_id, commit_seq)
        } else {
            self.append_wal_locked(resolved_entries, next_blob_id, commit_seq)
        };
        if res.is_ok() {
            self.inner.dm.record_kv_user_written_bytes(user_bytes);
        }
        res
    }

    fn create_blobs_batch(
        &self,
        specs: &[(&[u8], u64, BlobSpec<'_>)],
    ) -> Result<Vec<BlobRef>, KvError> {
        if specs.is_empty() {
            return Ok(Vec::new());
        }
        let dm = &self.inner.dm;
        let opts = &self.inner.opts;
        let mut result = vec![
            BlobRef {
                blob_id: 0,
                blob_inode_id: 0,
                value_len: 0,
            };
            specs.len()
        ];

        let mut small_indices = Vec::new();
        let mut large_indices = Vec::new();
        for (idx, (_, _, BlobSpec::Data(bytes))) in specs.iter().enumerate() {
            if bytes.len() <= CHUNKED_BLOB_THRESHOLD
                || matches!(opts.blob_compression, CompressionMode::Seekable { .. })
            {
                small_indices.push(idx);
            } else {
                large_indices.push(idx);
            }
        }

        if small_indices.len() == 1 {
            let i = small_indices[0];
            let (_, bid, BlobSpec::Data(bytes)) = specs[i];
            let name = blob_filename(bid);
            let ino = dm.create_file_with_data_with_filters(
                self.inner.blobs_dir_inode,
                &name,
                bytes,
                opts.blob_compression,
                opts.blob_filters,
            )?;
            result[i] = BlobRef {
                blob_id: bid,
                blob_inode_id: ino,
                value_len: bytes.len() as u64,
            };
        } else if !small_indices.is_empty() {
            let mut wb = dm.begin_write_batch();
            for &i in &small_indices {
                let (_, bid, BlobSpec::Data(bytes)) = specs[i];
                wb.create_file_with_data_with_filters(
                    self.inner.blobs_dir_inode,
                    blob_filename(bid),
                    bytes.to_vec(),
                    opts.blob_compression,
                    opts.blob_filters,
                );
            }
            let commit_res = wb.commit()?;
            for (&i, &ino) in small_indices.iter().zip(commit_res.created_inodes.iter()) {
                let (_, bid, BlobSpec::Data(bytes)) = specs[i];
                result[i] = BlobRef {
                    blob_id: bid,
                    blob_inode_id: ino,
                    value_len: bytes.len() as u64,
                };
            }
        }

        for i in large_indices {
            let (_, bid, BlobSpec::Data(bytes)) = specs[i];
            let ino = write_blob_file(
                dm,
                self.inner.blobs_dir_inode,
                &blob_filename(bid),
                bytes,
                opts,
            )?;
            result[i] = BlobRef {
                blob_id: bid,
                blob_inode_id: ino,
                value_len: bytes.len() as u64,
            };
        }

        Ok(result)
    }

    fn append_wal_locked(
        &self,
        resolved: Vec<(Vec<u8>, MemValue)>,
        next_blob_id: u64,
        commit_seq: u64,
    ) -> Result<(), KvError> {
        let mut wal_ops = Vec::with_capacity(resolved.len());
        for (k, mv) in &resolved {
            match mv {
                MemValue::Inline(v) => wal_ops.push(WalOp::Inline { key: k, value: v }),
                MemValue::Blob(b) => wal_ops.push(WalOp::BlobRef { key: k, blob: *b }),
                MemValue::Tombstone => wal_ops.push(WalOp::Tombstone { key: k }),
            }
        }
        let frame = encode_wal_frame_with_seq(commit_seq, &wal_ops)
            .map_err(|m| KvError::CorruptData(m.to_string()))?;

        let (active_wal_id, existing_wal_inode, wal_offset) = {
            let st = self.inner.state.read().unwrap();
            (st.active_wal_id, st.wal_inode, st.wal_offset)
        };

        let dm = &self.inner.dm;
        let new_wal_inode = if let Some(w_ino) = existing_wal_inode {
            dm.write_data(w_ino, wal_offset, &frame, CompressionMode::Never)?;
            w_ino
        } else {
            dm.create_file_with_data(
                self.inner.table_dir_inode,
                &wal_filename(active_wal_id),
                &frame,
                CompressionMode::Never,
            )?
        };

        let mut st = self.inner.state.write().unwrap();
        st.wal_inode = Some(new_wal_inode);
        st.wal_offset = wal_offset + frame.len() as u64;
        st.next_blob_id = st.next_blob_id.max(next_blob_id);
        st.last_seq = st.last_seq.max(commit_seq);
        let active_snaps = st.sorted_snap_seqs();
        let mut dead = std::mem::take(&mut st.pending_mem_dead_blobs);
        for (k, mv) in resolved {
            if let MemValue::Blob(b) = &mv {
                st.known_blobs.insert(b.blob_id, b.blob_inode_id);
            }
            st.memtable
                .apply_versioned(k, commit_seq, mv, &active_snaps, &mut dead);
        }
        st.pending_mem_dead_blobs = dead;
        Ok(())
    }

    fn sst_compression_mode(&self) -> CompressionMode {
        if self.inner.dm.is_encrypted() {
            CompressionMode::Seekable {
                chunk_size: 65536,
                level: 1,
            }
        } else {
            CompressionMode::Never
        }
    }

    fn persist_built_sst(&self, sst_id: u64, built: BuiltSst) -> Result<SstMeta, KvError> {
        let sst_name = sst_filename(sst_id);
        let inode_id = self.inner.dm.create_file_with_data(
            self.inner.table_dir_inode,
            &sst_name,
            &built.bytes,
            self.sst_compression_mode(),
        )?;
        Ok(SstMeta::from_built(sst_id, inode_id, built))
    }

    fn direct_flush_locked(
        &self,
        resolved: Vec<(Vec<u8>, MemValue)>,
        next_blob_id: u64,
        commit_seq: u64,
    ) -> Result<(), KvError> {
        let mut dead_blobs = Vec::new();
        let mut merged: BTreeMap<InternalKey, MemValue> = BTreeMap::new();

        let (
            old_wal_id,
            old_wal_exists,
            base_sst_id,
            prev_last_seq,
            mut flush_snaps,
            manifest_levels,
        ) = {
            let st = self.inner.state.read().unwrap();
            dead_blobs.extend_from_slice(&st.pending_mem_dead_blobs);
            for (k, v) in &st.memtable.entries {
                merged.insert(k.clone(), v.clone());
            }
            (
                st.active_wal_id,
                st.wal_inode.is_some(),
                st.next_sst_id,
                st.last_seq,
                st.sorted_snap_seqs(),
                st.manifest_levels(),
            )
        };

        let new_last_seq = if resolved.is_empty() {
            prev_last_seq
        } else {
            // Pin `prev_last_seq` as a transient watermark so a concurrent `snapshot()`
            // taken while direct_flush runs (before `st.last_seq` advances) never loses
            // older versions it is entitled to read.
            if prev_last_seq > 0 && !flush_snaps.contains(&prev_last_seq) {
                flush_snaps.push(prev_last_seq);
                flush_snaps.sort_unstable();
            }
            prev_last_seq.max(commit_seq)
        };

        let mut created_blobs = Vec::new();
        for (k, v) in resolved {
            if let MemValue::Blob(b) = &v {
                created_blobs.push((b.blob_id, b.blob_inode_id));
            }
            let ik = InternalKey {
                user_key: k,
                seq_no: commit_seq,
            };
            if let Some(prev) = merged.insert(ik, v)
                && let Some(b) = prev.blob_ref()
            {
                dead_blobs.push(b);
            }
        }

        let split_target = self.inner.opts.target_sst_bytes.max(8 * 1024 * 1024);
        let mut new_ssts: Vec<SstMeta> = Vec::new();
        let mut next_sst_id = base_sst_id;
        let mut builder = self.new_sst_builder();

        // Group consecutive entries by `user_key` (descending `seq_no`), keeping one newest
        // entry per open snapshot stripe and only rolling to a new SST at distinct `user_key`
        // boundaries so all versions of a key remain together.
        let mut iter = merged.into_iter().peekable();
        while let Some((first_ik, first_mv)) = iter.next() {
            let ukey = first_ik.user_key;
            let mut key_versions = vec![(first_ik.seq_no, first_mv)];
            while let Some(next_ik) = iter.peek().map(|(ik, _)| ik) {
                if next_ik.user_key != ukey {
                    break;
                }
                let (ik, mv) = iter.next().unwrap();
                key_versions.push((ik.seq_no, mv));
            }

            let mut retained = Vec::with_capacity(key_versions.len());
            let mut last_stripe = None;
            for (seq, mv) in key_versions {
                if retain_version_step(seq, &flush_snaps, &mut last_stripe) {
                    retained.push((seq, mv));
                } else if let Some(b) = mv.blob_ref() {
                    dead_blobs.push(b);
                }
            }

            if !retained.is_empty() && !builder.is_empty() && builder.estimated_size() >= split_target
            {
                let built = std::mem::replace(&mut builder, self.new_sst_builder())
                    .finish()
                    .map_err(|m| KvError::CorruptData(m.to_string()))?;
                let meta = self.persist_built_sst(next_sst_id, built)?;
                next_sst_id += 1;
                new_ssts.push(meta);
            }

            for (seq, mv) in retained {
                let rv = match mv {
                    MemValue::Inline(ref bytes) => RawBlockValue::Inline(bytes.as_slice()),
                    MemValue::Blob(b) => RawBlockValue::Blob(b),
                    MemValue::Tombstone => RawBlockValue::Tombstone,
                };
                builder
                    .add_versioned(&ukey, seq, rv)
                    .map_err(|m| KvError::CorruptData(m.to_string()))?;
            }
        }
        if !builder.is_empty() {
            let built = builder
                .finish()
                .map_err(|m| KvError::CorruptData(m.to_string()))?;
            let meta = self.persist_built_sst(next_sst_id, built)?;
            next_sst_id += 1;
            new_ssts.push(meta);
        }

        let new_wal_id = old_wal_id + 1;
        let mut updated_levels = manifest_levels;
        if updated_levels.is_empty() {
            updated_levels.resize_with(2, Vec::new);
        }
        for s in &new_ssts {
            updated_levels[0].push(ManifestSstEntry {
                sst_id: s.sst_id,
                inode_id: s.inode_id,
                file_size: s.file_size,
            });
        }
        let manifest = Manifest {
            next_sst_id,
            next_blob_id,
            active_wal_id: new_wal_id,
            last_seq: new_last_seq,
            levels: updated_levels,
        };
        write_manifest_atomic(&self.inner.dm, self.inner.table_dir_inode, &manifest)?;

        let need_compact = {
            let mut st = self.inner.state.write().unwrap();
            st.memtable.entries.clear();
            st.memtable.approx_bytes = 0;
            st.pending_mem_dead_blobs.clear();
            for (bid, bino) in created_blobs {
                st.known_blobs.insert(bid, bino);
            }
            for b in &dead_blobs {
                st.known_blobs.remove(&b.blob_id);
            }
            st.levels[0].extend(new_ssts);
            st.next_sst_id = next_sst_id;
            st.next_blob_id = st.next_blob_id.max(next_blob_id);
            st.active_wal_id = new_wal_id;
            st.wal_inode = None;
            st.wal_offset = 0;
            st.last_seq = st.last_seq.max(new_last_seq);
            st.levels[0].len() >= self.inner.opts.l0_compaction_trigger
        };

        if old_wal_exists {
            let _ = self
                .inner
                .dm
                .delete_file(self.inner.table_dir_inode, &wal_filename(old_wal_id));
        }
        for b in dead_blobs {
            let _ = self
                .inner
                .dm
                .delete_file(self.inner.blobs_dir_inode, &blob_filename(b.blob_id));
        }

        if need_compact {
            let _ = self.compact_leveled_locked()?;
        }
        Ok(())
    }

    /// Flushes the in-memory `MemTable` into an immutable 4 KiB-aligned L0 SST and resets the WAL.
    pub fn flush(&self) -> Result<(), KvError> {
        if self.inner.dm.is_read_only() {
            return Err(KvError::ReadOnly);
        }
        let _wlock = self.inner.write_mu.lock().unwrap();
        let (next_blob_id, last_seq) = {
            let st = self.inner.state.read().unwrap();
            if st.memtable.entries.is_empty() && st.wal_inode.is_none() {
                return Ok(());
            }
            (st.next_blob_id, st.last_seq)
        };
        self.direct_flush_locked(Vec::new(), next_blob_id, last_seq)
    }

    /// Performs full bottom-most compaction across all populated LSM levels into sorted
    /// non-overlapping L1 SSTs, dropping unneeded tombstones and expired MVCC versions.
    pub fn compact(&self) -> Result<KvCompactStats, KvError> {
        if self.inner.dm.is_read_only() {
            return Err(KvError::ReadOnly);
        }
        let _wlock = self.inner.write_mu.lock().unwrap();
        let mem_flush = {
            let st = self.inner.state.read().unwrap();
            if !st.memtable.entries.is_empty() || st.wal_inode.is_some() {
                Some((st.next_blob_id, st.last_seq))
            } else {
                None
            }
        };
        if let Some((nbid, lseq)) = mem_flush {
            self.direct_flush_locked(Vec::new(), nbid, lseq)?;
        }
        self.compact_locked_full()
    }

    /// Performs incremental partial-overlap leveled compaction (`L0 -> L1 -> L2+`), skipping
    /// SSTs in deeper levels whose key ranges do not overlap the incoming compacted range.
    pub fn compact_leveled(&self) -> Result<KvCompactStats, KvError> {
        if self.inner.dm.is_read_only() {
            return Err(KvError::ReadOnly);
        }
        let _wlock = self.inner.write_mu.lock().unwrap();
        let mem_flush = {
            let st = self.inner.state.read().unwrap();
            if !st.memtable.entries.is_empty() || st.wal_inode.is_some() {
                Some((st.next_blob_id, st.last_seq))
            } else {
                None
            }
        };
        if let Some((nbid, lseq)) = mem_flush {
            self.direct_flush_locked(Vec::new(), nbid, lseq)?;
        }
        self.compact_leveled_locked()
    }

    fn compact_leveled_locked(&self) -> Result<KvCompactStats, KvError> {
        let mut total = KvCompactStats::default();
        let max_levels = self.inner.opts.max_levels.clamp(2, MAX_KV_LEVELS);

        // 1. Drain L0 -> L1 via partial-overlap compaction.
        let l0_len = self.inner.state.read().unwrap().levels[0].len();
        if l0_len > 0 {
            let indices: Vec<usize> = (0..l0_len).collect();
            let s = self.compact_level_step_locked(0, &indices, 1)?;
            accumulate_compact_stats(&mut total, s);
        }

        // 2. Cascade L1 -> L2 -> ... whenever a level exceeds its byte budget.
        for lvl in 1..(max_levels - 1) {
            let budget = self.level_budget_bytes(lvl);
            loop {
                let pick = {
                    let st = self.inner.state.read().unwrap();
                    let cur_lvl = st.levels.get(lvl).map(Vec::as_slice).unwrap_or(&[]);
                    let cur_bytes: u64 = cur_lvl.iter().map(|s| s.file_size).sum();
                    if cur_bytes as usize <= budget || cur_lvl.is_empty() {
                        None
                    } else {
                        let next_lvl = st.levels.get(lvl + 1).map(Vec::as_slice).unwrap_or(&[]);
                        let next_intervals: Vec<(&[u8], &[u8])> =
                            next_lvl.iter().map(|s| (s.min_key(), s.max_key())).collect();
                        // Pick the SST in `lvl` with the fewest overlapping SSTs in `lvl + 1`.
                        let mut best_idx = 0usize;
                        let mut best_overlap = usize::MAX;
                        for (idx, s) in cur_lvl.iter().enumerate() {
                            let ov = select_overlapping_range(
                                &next_intervals,
                                s.min_key(),
                                s.max_key(),
                            )
                            .len();
                            if ov < best_overlap {
                                best_overlap = ov;
                                best_idx = idx;
                                if ov == 0 {
                                    break;
                                }
                            }
                        }
                        Some(best_idx)
                    }
                };
                let Some(idx) = pick else {
                    break;
                };
                let s = self.compact_level_step_locked(lvl, &[idx], lvl + 1)?;
                accumulate_compact_stats(&mut total, s);
            }
        }

        Ok(total)
    }

    fn compact_level_step_locked(
        &self,
        src_level: usize,
        src_indices: &[usize],
        dst_level: usize,
    ) -> Result<KvCompactStats, KvError> {
        if src_indices.is_empty() {
            return Ok(KvCompactStats::default());
        }
        let (
            src_ssts,
            left_dst,
            overlap_dst,
            right_dst,
            lower_levels,
            active_snaps,
            base_sst_id,
            next_blob_id,
            active_wal_id,
            last_seq,
        ) = {
            let st = self.inner.state.read().unwrap();
            let src_all = &st.levels[src_level];
            let mut src_picked = Vec::with_capacity(src_indices.len());
            for &idx in src_indices {
                if let Some(s) = src_all.get(idx) {
                    src_picked.push(s.clone());
                }
            }
            if src_picked.is_empty() {
                return Ok(KvCompactStats::default());
            }
            let target_min = src_picked
                .iter()
                .map(|s| s.min_key().to_vec())
                .min()
                .unwrap();
            let target_max = src_picked
                .iter()
                .map(|s| s.max_key().to_vec())
                .max()
                .unwrap();

            let dst_all = st.levels.get(dst_level).map(Vec::as_slice).unwrap_or(&[]);
            let dst_intervals: Vec<(&[u8], &[u8])> =
                dst_all.iter().map(|s| (s.min_key(), s.max_key())).collect();
            let ov = select_overlapping_range(&dst_intervals, &target_min, &target_max);

            let (left, overlap, right) = if ov.is_empty() {
                let split_at = dst_all.partition_point(|s| s.max_key() < target_min.as_slice());
                (
                    dst_all[..split_at].to_vec(),
                    Vec::new(),
                    dst_all[split_at..].to_vec(),
                )
            } else {
                (
                    dst_all[..ov.start].to_vec(),
                    dst_all[ov.start..ov.end].to_vec(),
                    dst_all[ov.end..].to_vec(),
                )
            };

            let lower = if dst_level + 1 < st.levels.len() {
                st.levels[dst_level + 1..].to_vec()
            } else {
                Vec::new()
            };

            (
                src_picked,
                left,
                overlap,
                right,
                lower,
                st.sorted_snap_seqs(),
                st.next_sst_id,
                st.next_blob_id,
                st.active_wal_id,
                st.last_seq,
            )
        };

        let skipped_sst_count = left_dst.len() + right_dst.len();
        let input_sst_count = src_ssts.len() + overlap_dst.len();
        let bytes_read: u64 = src_ssts
            .iter()
            .chain(overlap_dst.iter())
            .map(|s| s.file_size)
            .sum();

        let mut sources: Vec<(usize, Vec<SstMeta>)> = Vec::new();
        if src_level == 0 {
            for (rank, sst) in src_ssts.iter().rev().cloned().enumerate() {
                sources.push((rank, vec![sst]));
            }
        } else {
            // `src_ssts` from sorted L>=1 do not overlap internally, or if multi-picked, sort by min_key.
            let mut sorted_src = src_ssts.clone();
            sorted_src.sort_by(|a, b| a.min_key().cmp(b.min_key()));
            sources.push((0, sorted_src));
        }
        let dst_rank = sources.len();
        if !overlap_dst.is_empty() {
            sources.push((dst_rank, overlap_dst.clone()));
        }

        let merged_out =
            self.merge_sources_into_ssts(sources, &lower_levels, &active_snaps, base_sst_id)?;
        let out_ssts = merged_out.out_ssts;
        let next_sst_id = merged_out.next_sst_id;
        let keys_written = merged_out.keys_written;
        let tombstones_dropped = merged_out.tombstones_dropped;
        let dead_blobs = merged_out.dead_blobs;

        let bytes_written: u64 = out_ssts.iter().map(|s| s.file_size).sum();
        let output_sst_count = out_ssts.len();

        let new_levels_snapshot = {
            let st = self.inner.state.read().unwrap();
            let mut lvls = st.manifest_levels();
            let mut src_remove = vec![false; lvls[src_level].len()];
            for &idx in src_indices {
                if idx < src_remove.len() {
                    src_remove[idx] = true;
                }
            }
            let mut i = 0usize;
            lvls[src_level].retain(|_| {
                let keep = !src_remove[i];
                i += 1;
                keep
            });
            while lvls.len() <= dst_level {
                lvls.push(Vec::new());
            }
            let mut new_dst_entries =
                Vec::with_capacity(left_dst.len() + out_ssts.len() + right_dst.len());
            for s in left_dst.iter().chain(out_ssts.iter()).chain(right_dst.iter()) {
                new_dst_entries.push(ManifestSstEntry {
                    sst_id: s.sst_id,
                    inode_id: s.inode_id,
                    file_size: s.file_size,
                });
            }
            lvls[dst_level] = new_dst_entries;
            lvls
        };

        let manifest = Manifest {
            next_sst_id,
            next_blob_id,
            active_wal_id,
            last_seq,
            levels: new_levels_snapshot,
        };
        write_manifest_atomic(&self.inner.dm, self.inner.table_dir_inode, &manifest)?;

        {
            let mut st = self.inner.state.write().unwrap();
            let mut src_remove = vec![false; st.levels[src_level].len()];
            for &idx in src_indices {
                if idx < src_remove.len() {
                    src_remove[idx] = true;
                }
            }
            let mut i = 0usize;
            st.levels[src_level].retain(|_| {
                let keep = !src_remove[i];
                i += 1;
                keep
            });
            while st.levels.len() <= dst_level {
                st.levels.push(Vec::new());
            }
            let mut new_dst =
                Vec::with_capacity(left_dst.len() + out_ssts.len() + right_dst.len());
            new_dst.extend(left_dst);
            new_dst.extend(out_ssts);
            new_dst.extend(right_dst);
            st.levels[dst_level] = new_dst;
            st.next_sst_id = st.next_sst_id.max(next_sst_id);
            for b in &dead_blobs {
                st.known_blobs.remove(&b.blob_id);
            }
            st.compaction_read_bytes = st.compaction_read_bytes.saturating_add(bytes_read);
            st.compaction_written_bytes = st.compaction_written_bytes.saturating_add(bytes_written);
        }
        self.inner
            .dm
            .record_kv_compaction_bytes(bytes_read, bytes_written);

        for old_sst in src_ssts.iter().chain(overlap_dst.iter()) {
            let _ = self
                .inner
                .dm
                .delete_file(self.inner.table_dir_inode, &sst_filename(old_sst.sst_id));
        }
        let mut dead_blobs_deleted = 0u64;
        for b in dead_blobs {
            if self
                .inner
                .dm
                .delete_file(self.inner.blobs_dir_inode, &blob_filename(b.blob_id))
                .is_ok()
            {
                dead_blobs_deleted += 1;
            }
        }

        Ok(KvCompactStats {
            input_sst_count,
            output_sst_count,
            keys_written,
            tombstones_dropped,
            dead_blobs_deleted,
            bytes_read,
            bytes_written,
            skipped_sst_count,
        })
    }

    fn compact_locked_full(&self) -> Result<KvCompactStats, KvError> {
        let (levels_snap, active_snaps, base_sst_id, next_blob_id, active_wal_id, last_seq) = {
            let st = self.inner.state.read().unwrap();
            let total_ssts: usize = st.levels.iter().map(Vec::len).sum();
            if total_ssts == 0 {
                return Ok(KvCompactStats::default());
            }
            (
                st.levels.clone(),
                st.sorted_snap_seqs(),
                st.next_sst_id,
                st.next_blob_id,
                st.active_wal_id,
                st.last_seq,
            )
        };

        let mut sources: Vec<(usize, Vec<SstMeta>)> = Vec::new();
        let mut rank = 0usize;
        for sst in levels_snap[0].iter().rev().cloned() {
            sources.push((rank, vec![sst]));
            rank += 1;
        }
        for lvl in levels_snap.iter().skip(1) {
            if !lvl.is_empty() {
                sources.push((rank, lvl.clone()));
                rank += 1;
            }
        }
        let input_sst_count: usize = levels_snap.iter().map(Vec::len).sum();
        let bytes_read: u64 = levels_snap.iter().flatten().map(|s| s.file_size).sum();

        let merged_out = self.merge_sources_into_ssts(sources, &[], &active_snaps, base_sst_id)?;
        let new_l1 = merged_out.out_ssts;
        let next_sst_id = merged_out.next_sst_id;
        let keys_written = merged_out.keys_written;
        let tombstones_dropped = merged_out.tombstones_dropped;
        let dead_blobs = merged_out.dead_blobs;

        let bytes_written: u64 = new_l1.iter().map(|s| s.file_size).sum();
        let output_sst_count = new_l1.len();

        let mut new_levels = vec![Vec::new(); levels_snap.len().max(2)];
        new_levels[1] = new_l1;
        let manifest = Manifest {
            next_sst_id,
            next_blob_id,
            active_wal_id,
            last_seq,
            levels: manifest_entries_from_ssts(&new_levels),
        };
        write_manifest_atomic(&self.inner.dm, self.inner.table_dir_inode, &manifest)?;

        {
            let mut st = self.inner.state.write().unwrap();
            for b in &dead_blobs {
                st.known_blobs.remove(&b.blob_id);
            }
            st.levels = new_levels;
            st.next_sst_id = st.next_sst_id.max(next_sst_id);
            st.compaction_read_bytes = st.compaction_read_bytes.saturating_add(bytes_read);
            st.compaction_written_bytes = st.compaction_written_bytes.saturating_add(bytes_written);
        }
        self.inner
            .dm
            .record_kv_compaction_bytes(bytes_read, bytes_written);

        for old_sst in levels_snap.iter().flatten() {
            let _ = self
                .inner
                .dm
                .delete_file(self.inner.table_dir_inode, &sst_filename(old_sst.sst_id));
        }
        let mut dead_blobs_deleted = 0u64;
        for b in dead_blobs {
            if self
                .inner
                .dm
                .delete_file(self.inner.blobs_dir_inode, &blob_filename(b.blob_id))
                .is_ok()
            {
                dead_blobs_deleted += 1;
            }
        }

        Ok(KvCompactStats {
            input_sst_count,
            output_sst_count,
            keys_written,
            tombstones_dropped,
            dead_blobs_deleted,
            bytes_read,
            bytes_written,
            skipped_sst_count: 0,
        })
    }

    fn merge_sources_into_ssts(
        &self,
        sources: Vec<(usize, Vec<SstMeta>)>,
        lower_levels: &[Vec<SstMeta>],
        active_snaps: &[u64],
        mut next_sst_id: u64,
    ) -> Result<MergedSstOutput, KvError> {
        enum CompactVal {
            Inline(Vec<u8>),
            Blob(BlobRef),
            Tombstone,
        }
        struct OwnedEntry {
            key: Vec<u8>,
            seq_no: u64,
            val: CompactVal,
        }
        struct CompactionCursor {
            source_rank: usize,
            ssts: Vec<SstMeta>,
            sst_idx: usize,
            block_idx: usize,
            entries: Vec<OwnedEntry>,
            entry_pos: usize,
        }

        impl CompactionCursor {
            fn load_next_non_empty(&mut self, dm: &DiskManager) -> Result<(), KvError> {
                self.entries.clear();
                self.entry_pos = 0;
                while self.sst_idx < self.ssts.len() {
                    let sst = &self.ssts[self.sst_idx];
                    while self.block_idx < sst.num_blocks as usize {
                        let mut blk = [0u8; SST_BLOCK_SIZE];
                        let n = dm.read_at(
                            sst.inode_id,
                            (self.block_idx as u64) * (SST_BLOCK_SIZE as u64),
                            &mut blk,
                        )?;
                        if n != SST_BLOCK_SIZE {
                            return Err(KvError::CorruptData(format!(
                                "Truncated SST {} block {}",
                                sst.sst_id, self.block_idx
                            )));
                        }
                        self.block_idx += 1;
                        let decoded =
                            decode_all_block_entries_versioned(&blk, sst.format, true).map_err(
                                |m| KvError::CorruptData(format!("SST {}: {m}", sst.sst_id)),
                            )?;
                        if !decoded.is_empty() {
                            self.entries.reserve(decoded.len());
                            for e in decoded {
                                let val = match e.value {
                                    DecodedBlockValue::Inline(v) => CompactVal::Inline(v),
                                    DecodedBlockValue::Blob(b) => CompactVal::Blob(b),
                                    DecodedBlockValue::Tombstone => CompactVal::Tombstone,
                                };
                                self.entries.push(OwnedEntry {
                                    key: e.key,
                                    seq_no: e.seq_no,
                                    val,
                                });
                            }
                            return Ok(());
                        }
                    }
                    self.sst_idx += 1;
                    self.block_idx = 0;
                }
                Ok(())
            }

            #[inline]
            fn current_key(&self) -> Option<&[u8]> {
                self.entries.get(self.entry_pos).map(|e| e.key.as_slice())
            }

            fn pop_current(&mut self, dm: &DiskManager) -> Result<OwnedEntry, KvError> {
                let item = std::mem::replace(
                    &mut self.entries[self.entry_pos],
                    OwnedEntry {
                        key: Vec::new(),
                        seq_no: 0,
                        val: CompactVal::Tombstone,
                    },
                );
                self.entry_pos += 1;
                if self.entry_pos >= self.entries.len() {
                    self.load_next_non_empty(dm)?;
                }
                Ok(item)
            }
        }

        let mut cursors = Vec::with_capacity(sources.len());
        for (source_rank, ssts) in sources {
            let mut c = CompactionCursor {
                source_rank,
                ssts,
                sst_idx: 0,
                block_idx: 0,
                entries: Vec::new(),
                entry_pos: 0,
            };
            c.load_next_non_empty(&self.inner.dm)?;
            if c.current_key().is_some() {
                cursors.push(c);
            }
        }

        let mut out_ssts: Vec<SstMeta> = Vec::new();
        let mut builder = self.new_sst_builder();
        let split_target = self.effective_target_sst_bytes();

        let mut keys_written = 0u64;
        let mut tombstones_dropped = 0u64;
        let mut dead_blobs: Vec<BlobRef> = Vec::new();

        loop {
            let mut min_key_opt: Option<&[u8]> = None;
            for c in &cursors {
                let Some(k) = c.current_key() else {
                    continue;
                };
                if min_key_opt.is_none_or(|mk| k < mk) {
                    min_key_opt = Some(k);
                }
            }
            let Some(ukey_slice) = min_key_opt else {
                break;
            };
            let ukey = ukey_slice.to_vec();

            let mut key_versions: Vec<(u64, usize, CompactVal)> = Vec::new();
            for c in &mut cursors {
                while c.current_key() == Some(ukey.as_slice()) {
                    let rank = c.source_rank;
                    let ent = c.pop_current(&self.inner.dm)?;
                    key_versions.push((ent.seq_no, rank, ent.val));
                }
            }
            key_versions.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));

            let mut retained: Vec<(u64, CompactVal)> = Vec::with_capacity(key_versions.len());
            let mut last_seq_seen: Option<u64> = None;
            let mut last_stripe: Option<usize> = None;
            for (seq_no, _rank, val) in key_versions {
                if last_seq_seen == Some(seq_no) {
                    if let CompactVal::Blob(b) = val {
                        dead_blobs.push(b);
                    }
                    continue;
                }
                last_seq_seen = Some(seq_no);
                if retain_version_step(seq_no, active_snaps, &mut last_stripe) {
                    retained.push((seq_no, val));
                } else if let CompactVal::Blob(b) = val {
                    dead_blobs.push(b);
                }
            }

            if !key_may_exist_in_levels(lower_levels, &ukey) {
                while matches!(retained.last(), Some((_, CompactVal::Tombstone))) {
                    retained.pop();
                    tombstones_dropped += 1;
                }
            }

            // Never split between versions of the same user_key so output SSTs stay disjoint.
            if !retained.is_empty() && !builder.is_empty() && builder.estimated_size() >= split_target
            {
                let built = std::mem::replace(&mut builder, self.new_sst_builder())
                    .finish()
                    .map_err(|m| KvError::CorruptData(m.to_string()))?;
                let meta = self.persist_built_sst(next_sst_id, built)?;
                next_sst_id += 1;
                out_ssts.push(meta);
            }

            for (seq_no, val) in retained {
                match val {
                    CompactVal::Tombstone => {
                        builder.add_versioned(&ukey, seq_no, RawBlockValue::Tombstone)
                    }
                    CompactVal::Inline(v) => {
                        builder.add_versioned(&ukey, seq_no, RawBlockValue::Inline(&v))
                    }
                    CompactVal::Blob(b) => {
                        builder.add_versioned(&ukey, seq_no, RawBlockValue::Blob(b))
                    }
                }
                .map_err(|m| KvError::CorruptData(m.to_string()))?;
                keys_written += 1;
            }
        }

        if !builder.is_empty() {
            let built = builder
                .finish()
                .map_err(|m| KvError::CorruptData(m.to_string()))?;
            let meta = self.persist_built_sst(next_sst_id, built)?;
            next_sst_id += 1;
            out_ssts.push(meta);
        }

        Ok(MergedSstOutput {
            out_ssts,
            next_sst_id,
            keys_written,
            tombstones_dropped,
            dead_blobs,
        })
    }

    /// Reads the owned value associated with `key`, if present.
    pub fn get(&self, key: impl AsRef<[u8]>) -> Result<Option<Vec<u8>>, KvError> {
        self.read_session().get(key.as_ref())
    }

    /// Reads `[offset .. offset + len)` of the value stored for `key`.
    pub fn get_range(
        &self,
        key: impl AsRef<[u8]>,
        offset: u64,
        len: usize,
    ) -> Result<Option<Vec<u8>>, KvError> {
        self.read_session().get_range(key.as_ref(), offset, len)
    }

    /// Returns `true` if `key` is currently present and not deleted.
    pub fn contains_key(&self, key: impl AsRef<[u8]>) -> Result<bool, KvError> {
        self.read_session().contains_key(key.as_ref())
    }

    /// Collects all live `(key, value)` pairs inside `[start, end)`.
    pub fn scan_range(&self, start: &[u8], end: &[u8]) -> Result<Vec<KvEntry>, KvError> {
        self.read_session().scan_range(start, end)
    }

    /// Collects all live `(key, value)` pairs sharing `prefix`.
    pub fn scan_prefix(&self, prefix: &[u8]) -> Result<Vec<KvEntry>, KvError> {
        self.read_session().scan_prefix(prefix)
    }

    /// Returns runtime statistics for this table.
    pub fn stats(&self) -> KvStats {
        let st = self.inner.state.read().unwrap();
        let mut total_sst_entries = 0u64;
        let mut total_sst_bytes = 0u64;
        let mut level_sst_counts = [0usize; MAX_KV_LEVELS];
        let mut l2_plus_sst_count = 0usize;
        for (lvl_idx, lvl) in st.levels.iter().enumerate() {
            if lvl_idx < MAX_KV_LEVELS {
                level_sst_counts[lvl_idx] = lvl.len();
            }
            if lvl_idx >= 2 {
                l2_plus_sst_count += lvl.len();
            }
            for s in lvl {
                total_sst_entries += s.entry_count;
                total_sst_bytes += s.file_size;
            }
        }
        let now = Instant::now();
        let oldest_snapshot_age_ms = st
            .active_snapshots
            .values()
            .map(|(_, created)| now.saturating_duration_since(*created).as_millis() as u64)
            .max()
            .unwrap_or(0);
        KvStats {
            memtable_entries: st.memtable.entries.len(),
            memtable_bytes: st.memtable.approx_bytes,
            l0_sst_count: level_sst_counts[0],
            l1_sst_count: level_sst_counts[1],
            l2_plus_sst_count,
            level_sst_counts,
            total_sst_entries,
            total_sst_bytes,
            active_wal_bytes: st.wal_offset,
            active_snapshots: st.active_snapshots.len(),
            oldest_snapshot_age_ms,
            current_seq: st.last_seq,
            compaction_read_bytes: st.compaction_read_bytes,
            compaction_written_bytes: st.compaction_written_bytes,
        }
    }

    /// Verifies `MANIFEST`, every SST across all levels (footer, fences, Bloom, per-block
    /// CRC32C, MVCC internal-key ordering, L1+ non-overlap invariant), and existence of all
    /// referenced blob inodes.
    pub fn verify(&self) -> Result<KvStats, KvError> {
        let rs = self.read_session();
        let dm = &self.inner.dm;
        let m_ino = dm.lookup(self.inner.table_dir_inode, MANIFEST_NAME)?;
        let m_bytes = dm.read_data(m_ino)?;
        let _manifest =
            Manifest::decode(&m_bytes).map_err(|m| KvError::CorruptData(m.to_string()))?;

        let verify_sst = |sst: &SstMeta| -> Result<(), KvError> {
            let reloaded = load_sst_meta(
                dm,
                ManifestSstEntry {
                    sst_id: sst.sst_id,
                    inode_id: sst.inode_id,
                    file_size: sst.file_size,
                },
            )?;
            let mut prev_global: Option<(Vec<u8>, u64)> = None;
            for b_idx in 0..reloaded.num_blocks as usize {
                let mut blk = [0u8; SST_BLOCK_SIZE];
                let n = dm.read_at(
                    reloaded.inode_id,
                    (b_idx as u64) * (SST_BLOCK_SIZE as u64),
                    &mut blk,
                )?;
                if n != SST_BLOCK_SIZE {
                    return Err(KvError::CorruptData(format!(
                        "SST {} truncated at block {b_idx}",
                        reloaded.sst_id
                    )));
                }
                let entries = decode_all_block_entries_versioned(&blk, reloaded.format, true)
                    .map_err(|m| KvError::CorruptData(format!("SST {}: {m}", reloaded.sst_id)))?;
                let fence = &reloaded.fences[b_idx];
                if entries[0].key != fence.user_key
                    || (reloaded.format == SstFormat::V2PrefixMvcc
                        && entries[0].seq_no != fence.seq_no)
                {
                    return Err(KvError::CorruptData(format!(
                        "SST {} fence mismatch at block {b_idx}",
                        reloaded.sst_id
                    )));
                }
                if let Some((prev_k, prev_seq)) = &prev_global {
                    let ord = match reloaded.format {
                        SstFormat::V1 => prev_k.as_slice().cmp(entries[0].key.as_slice()),
                        SstFormat::V2PrefixMvcc => cmp_internal_key(
                            prev_k.as_slice(),
                            *prev_seq,
                            entries[0].key.as_slice(),
                            entries[0].seq_no,
                        ),
                    };
                    if ord != std::cmp::Ordering::Less {
                        return Err(KvError::CorruptData(format!(
                            "SST {} keys not strictly sorted across blocks",
                            reloaded.sst_id
                        )));
                    }
                }
                for e in &entries {
                    if let DecodedBlockValue::Blob(b) = e.value {
                        let verified_ino = rs.verify_blob_inode(b)?;
                        let inode = dm.read_allocated_inode(verified_ino)?;
                        let expected_size = if inode.encrypted
                            && inode.compressed_size == 0
                            && (inode.flags & crate::inode::INODE_FLAG_SEEKABLE_64K) == 0
                        {
                            b.value_len + 16
                        } else {
                            b.value_len
                        };
                        if inode.size != expected_size {
                            return Err(KvError::CorruptData(format!(
                                "Blob {} length mismatch: ref={}, inode={}",
                                b.blob_id, b.value_len, inode.size
                            )));
                        }
                    }
                }
                let last = entries.last().unwrap();
                prev_global = Some((last.key.clone(), last.seq_no));
            }
            if prev_global.as_ref().map(|(k, _)| k.as_slice()) != Some(reloaded.max_key.as_slice())
            {
                return Err(KvError::CorruptData(format!(
                    "SST {} max_key mismatch",
                    reloaded.sst_id
                )));
            }
            Ok(())
        };

        for (lvl_idx, lvl) in rs.state.levels.iter().enumerate() {
            for (idx, sst) in lvl.iter().enumerate() {
                verify_sst(sst)?;
                if lvl_idx >= 1 && idx > 0 && lvl[idx - 1].max_key() >= sst.min_key() {
                    return Err(KvError::CorruptData(format!(
                        "L{lvl_idx} SST {} overlaps predecessor {}",
                        sst.sst_id,
                        lvl[idx - 1].sst_id
                    )));
                }
            }
        }
        for v in rs.state.memtable.entries.values() {
            if let MemValue::Blob(b) = v {
                let verified_ino = rs.verify_blob_inode(*b)?;
                let inode = dm.read_allocated_inode(verified_ino)?;
                let expected_size = if inode.encrypted
                    && inode.compressed_size == 0
                    && (inode.flags & crate::inode::INODE_FLAG_SEEKABLE_64K) == 0
                {
                    b.value_len + 16
                } else {
                    b.value_len
                };
                if inode.size != expected_size {
                    return Err(KvError::CorruptData(format!(
                        "MemTable blob {} size mismatch",
                        b.blob_id
                    )));
                }
            }
        }
        drop(rs);
        Ok(self.stats())
    }
}

#[inline]
fn accumulate_compact_stats(total: &mut KvCompactStats, step: KvCompactStats) {
    total.input_sst_count += step.input_sst_count;
    total.output_sst_count += step.output_sst_count;
    total.keys_written += step.keys_written;
    total.tombstones_dropped += step.tombstones_dropped;
    total.dead_blobs_deleted += step.dead_blobs_deleted;
    total.bytes_read = total.bytes_read.saturating_add(step.bytes_read);
    total.bytes_written = total.bytes_written.saturating_add(step.bytes_written);
    total.skipped_sst_count += step.skipped_sst_count;
}

#[inline]
fn key_may_exist_in_levels(levels: &[Vec<SstMeta>], user_key: &[u8]) -> bool {
    for lvl in levels {
        let pp = lvl.partition_point(|s| s.min_key() <= user_key);
        if pp > 0 && lvl[pp - 1].max_key() >= user_key {
            return true;
        }
    }
    false
}

/// Non-blocking point-in-time MVCC snapshot of a [`KvTable`].
///
/// Holding a `KvSnapshot` does not block writers (`put`, `delete`, `write_batch`, `compact`).
/// Any versions and blobs visible at `seq_no` are protected from compaction garbage collection
/// until the snapshot is dropped.
pub struct KvSnapshot {
    table: KvTable,
    snap_id: u64,
    seq_no: u64,
}

impl KvSnapshot {
    /// Returns the committed MVCC sequence number pinned by this snapshot.
    #[inline]
    pub fn seq_no(&self) -> u64 {
        self.seq_no
    }

    /// Opens a short-lived [`KvReadSession`] pinned to this snapshot's `seq_no`.
    #[inline]
    pub fn read_session(&self) -> KvReadSession<'_> {
        self.table.read_session_at(self.seq_no)
    }

    pub fn get(&self, key: impl AsRef<[u8]>) -> Result<Option<Vec<u8>>, KvError> {
        self.read_session().get(key.as_ref())
    }

    pub fn get_range(
        &self,
        key: impl AsRef<[u8]>,
        offset: u64,
        len: usize,
    ) -> Result<Option<Vec<u8>>, KvError> {
        self.read_session().get_range(key.as_ref(), offset, len)
    }

    pub fn contains_key(&self, key: impl AsRef<[u8]>) -> Result<bool, KvError> {
        self.read_session().contains_key(key.as_ref())
    }

    pub fn scan_range(&self, start: &[u8], end: &[u8]) -> Result<Vec<KvEntry>, KvError> {
        self.read_session().scan_range(start, end)
    }

    pub fn scan_prefix(&self, prefix: &[u8]) -> Result<Vec<KvEntry>, KvError> {
        self.read_session().scan_prefix(prefix)
    }

    pub fn for_each_range<F>(
        &self,
        start: Option<&[u8]>,
        end: Option<&[u8]>,
        f: F,
    ) -> Result<(), KvError>
    where
        F: FnMut(&[u8], &[u8]) -> bool,
    {
        self.read_session().for_each_range(start, end, f)
    }

    pub fn for_each_prefix<F>(&self, prefix: &[u8], f: F) -> Result<(), KvError>
    where
        F: FnMut(&[u8], &[u8]) -> bool,
    {
        self.read_session().for_each_prefix(prefix, f)
    }
}

impl Drop for KvSnapshot {
    fn drop(&mut self) {
        if let Ok(mut st) = self.table.inner.state.write() {
            st.active_snapshots.remove(&self.snap_id);
        }
    }
}

enum LookupOutcome<'s> {
    FoundInline(KvValue<'s>),
    FoundBlob(BlobRef),
    Tombstone,
    NotFound,
}

fn pin_or_read_blob<'s, 't>(
    session: &'s KvReadSession<'t>,
    blob: BlobRef,
) -> Result<KvValue<'s>, KvError> {
    let verified_ino = session.verify_blob_inode(blob)?;
    if blob.value_len == 0 {
        return Ok(KvValue::Pinned(PinnedReadSlice::Mmap(&[])));
    }
    let fh = session.dm_session.open_file(verified_ino)?;
    let effective_len = blob.value_len.min(fh.size());
    if let Ok(len) = usize::try_from(effective_len)
        && let Some(pinned) = fh.pinned_slice(0, len)?
    {
        return Ok(KvValue::Pinned(pinned));
    }
    Ok(KvValue::Owned(fh.read_all()?))
}

fn slice_pinned_inline<'a>(
    pinned: PinnedReadSlice<'a>,
    val_offset: usize,
    val_len: usize,
) -> KvValue<'a> {
    match pinned {
        PinnedReadSlice::Mmap(s) => {
            KvValue::Pinned(PinnedReadSlice::Mmap(&s[val_offset..val_offset + val_len]))
        }
        PinnedReadSlice::CachedPage { page, offset, .. } => {
            KvValue::Pinned(PinnedReadSlice::CachedPage {
                page,
                offset: offset + val_offset,
                len: val_len,
            })
        }
    }
}

/// Pinned read session holding a consistent snapshot of [`KvTable`] metadata and an OIFS [`ReadSession`].
pub struct KvReadSession<'t> {
    table: &'t KvTable,
    state: RwLockReadGuard<'t, KvState>,
    dm_session: ReadSession<'t>,
    read_seq: u64,
}

impl<'t> KvReadSession<'t> {
    /// Verifies that `blob.blob_inode_id` is the authentic inode for `blobs/b_<blob_id>`
    /// inside this KV table's `blobs/` namespace, preventing confused-deputy arbitrary inode reads.
    fn verify_blob_inode(&self, blob: BlobRef) -> Result<u64, KvError> {
        if let Some(&expected_ino) = self.state.known_blobs.get(&blob.blob_id) {
            if expected_ino == blob.blob_inode_id {
                return Ok(expected_ino);
            }
            return Err(KvError::CorruptData(format!(
                "Blob {} inode mismatch: ref={}, expected={expected_ino}",
                blob.blob_id, blob.blob_inode_id
            )));
        }
        let actual_ino = self
            .dm_session
            .lookup(self.table.inner.blobs_dir_inode, &blob_filename(blob.blob_id))
            .map_err(|_| {
                KvError::CorruptData(format!(
                    "Blob {} missing from table blobs namespace",
                    blob.blob_id
                ))
            })?;
        if actual_ino != blob.blob_inode_id {
            return Err(KvError::CorruptData(format!(
                "Blob {} inode mismatch: ref={}, directory={actual_ino}",
                blob.blob_id, blob.blob_inode_id
            )));
        }
        Ok(actual_ino)
    }

    fn lookup_sst(&self, sst: &SstMeta, key: &[u8]) -> Result<LookupOutcome<'_>, KvError> {
        if !sst.may_contain_key(key) {
            return Ok(LookupOutcome::NotFound);
        }
        let Some((start_blk, end_blk)) = sst.find_block_mvcc(key, self.read_seq) else {
            return Ok(LookupOutcome::NotFound);
        };
        let fh = self.dm_session.open_file(sst.inode_id)?;
        let verify_crc = self.table.inner.opts.verify_block_checksums;
        let mut buf = [0u8; SST_BLOCK_SIZE];

        for blk_idx in start_blk..=end_blk {
            let block_off = (blk_idx as u64) * (SST_BLOCK_SIZE as u64);
            if let Some(pinned) = fh.pinned_slice(block_off, SST_BLOCK_SIZE)? {
                let (found_kind, val_off, val_len, blob_opt) = {
                    let found = search_data_block_versioned(
                        pinned.as_slice(),
                        sst.format,
                        key,
                        self.read_seq,
                        verify_crc,
                    )
                    .map_err(|m| KvError::CorruptData(format!("SST {}: {m}", sst.sst_id)))?;
                    match found {
                        None => (0u8, 0usize, 0usize, None),
                        Some(entry) => match entry.value {
                            DecodedBlockValue::Inline(_) => {
                                (1u8, entry.val_offset, entry.val_len, None)
                            }
                            DecodedBlockValue::Blob(b) => (2u8, 0usize, 0usize, Some(b)),
                            DecodedBlockValue::Tombstone => (3u8, 0usize, 0usize, None),
                        },
                    }
                };
                match found_kind {
                    1 => {
                        return Ok(LookupOutcome::FoundInline(slice_pinned_inline(
                            pinned, val_off, val_len,
                        )));
                    }
                    2 => return Ok(LookupOutcome::FoundBlob(blob_opt.unwrap())),
                    3 => return Ok(LookupOutcome::Tombstone),
                    _ => continue,
                }
            }

            let n = fh.read_at(block_off, &mut buf)?;
            if n != SST_BLOCK_SIZE {
                return Err(KvError::CorruptData(format!(
                    "Truncated SST {} block {blk_idx}",
                    sst.sst_id
                )));
            }
            let found = search_data_block_versioned(
                &buf,
                sst.format,
                key,
                self.read_seq,
                verify_crc,
            )
            .map_err(|m| KvError::CorruptData(format!("SST {}: {m}", sst.sst_id)))?;
            if let Some(entry) = found {
                return Ok(match entry.value {
                    DecodedBlockValue::Inline(v) => LookupOutcome::FoundInline(KvValue::Owned(v)),
                    DecodedBlockValue::Blob(b) => LookupOutcome::FoundBlob(b),
                    DecodedBlockValue::Tombstone => LookupOutcome::Tombstone,
                });
            }
        }
        Ok(LookupOutcome::NotFound)
    }

    /// Looks up `key` returning a zero-copy [`KvValue::Pinned`] whenever backed by `Mmap` or
    /// single-block `FileIo` `DataPageCache`.
    #[inline]
    pub fn get_pinned(&self, key: &[u8]) -> Result<Option<KvValue<'_>>, KvError> {
        validate_key(key)?;

        if !self.state.memtable.entries.is_empty()
            && let Some(mv) = self.state.memtable.get_at(key, self.read_seq)
        {
            return match mv {
                MemValue::Inline(v) => Ok(Some(KvValue::Borrowed(v.as_slice()))),
                MemValue::Blob(b) => Ok(Some(pin_or_read_blob(self, *b)?)),
                MemValue::Tombstone => Ok(None),
            };
        }

        for sst in self.state.levels[0].iter().rev() {
            match self.lookup_sst(sst, key)? {
                LookupOutcome::FoundInline(v) => return Ok(Some(v)),
                LookupOutcome::FoundBlob(b) => {
                    return Ok(Some(pin_or_read_blob(self, b)?));
                }
                LookupOutcome::Tombstone => return Ok(None),
                LookupOutcome::NotFound => continue,
            }
        }

        for lvl in self.state.levels.iter().skip(1) {
            if lvl.is_empty() {
                continue;
            }
            let pp = lvl.partition_point(|s| s.min_key() <= key);
            if pp > 0 {
                match self.lookup_sst(&lvl[pp - 1], key)? {
                    LookupOutcome::FoundInline(v) => return Ok(Some(v)),
                    LookupOutcome::FoundBlob(b) => {
                        return Ok(Some(pin_or_read_blob(self, b)?));
                    }
                    LookupOutcome::Tombstone => return Ok(None),
                    LookupOutcome::NotFound => continue,
                }
            }
        }
        Ok(None)
    }

    /// Reads the owned byte value for `key`.
    #[inline]
    pub fn get(&self, key: &[u8]) -> Result<Option<Vec<u8>>, KvError> {
        Ok(self.get_pinned(key)?.map(KvValue::into_vec))
    }

    /// Reads `[offset .. offset + len)` of `key`'s value with zero-copy pinning when applicable.
    pub fn get_range_pinned(
        &self,
        key: &[u8],
        offset: u64,
        len: usize,
    ) -> Result<Option<KvValue<'_>>, KvError> {
        validate_key(key)?;
        let blob = if !self.state.memtable.entries.is_empty()
            && let Some(mv) = self.state.memtable.get_at(key, self.read_seq)
        {
            match mv {
                MemValue::Inline(v) => return Ok(Some(slice_borrowed_range(v.as_slice(), offset, len))),
                MemValue::Blob(b) => *b,
                MemValue::Tombstone => return Ok(None),
            }
        } else {
            let mut found_blob = None;
            for sst in self.state.levels[0].iter().rev() {
                match self.lookup_sst(sst, key)? {
                    LookupOutcome::FoundInline(v) => {
                        return Ok(Some(slice_kv_range(v, offset, len)));
                    }
                    LookupOutcome::FoundBlob(b) => {
                        found_blob = Some(b);
                        break;
                    }
                    LookupOutcome::Tombstone => return Ok(None),
                    LookupOutcome::NotFound => continue,
                }
            }
            if found_blob.is_none() {
                for lvl in self.state.levels.iter().skip(1) {
                    if lvl.is_empty() {
                        continue;
                    }
                    let pp = lvl.partition_point(|s| s.min_key() <= key);
                    if pp > 0 {
                        match self.lookup_sst(&lvl[pp - 1], key)? {
                            LookupOutcome::FoundInline(v) => {
                                return Ok(Some(slice_kv_range(v, offset, len)));
                            }
                            LookupOutcome::FoundBlob(b) => {
                                found_blob = Some(b);
                                break;
                            }
                            LookupOutcome::Tombstone => return Ok(None),
                            LookupOutcome::NotFound => continue,
                        }
                    }
                }
            }
            match found_blob {
                Some(b) => b,
                None => return Ok(None),
            }
        };

        let verified_ino = self.verify_blob_inode(blob)?;
        let fh = self.dm_session.open_file(verified_ino)?;
        let effective_len = blob.value_len.min(fh.size());
        if offset >= effective_len || len == 0 {
            return Ok(Some(KvValue::Pinned(PinnedReadSlice::Mmap(&[]))));
        }
        if let Some(pinned) = fh.pinned_slice(offset, len)? {
            return Ok(Some(KvValue::Pinned(pinned)));
        }
        let avail = usize::try_from(effective_len - offset).unwrap_or(usize::MAX);
        let to_read = len.min(avail);
        if to_read > DiskManager::MAX_READ_DATA_BYTES {
            return Err(KvError::CorruptData(format!(
                "Requested blob slice {to_read} exceeds maximum read size"
            )));
        }
        let mut buf = DiskManager::try_alloc_zeroed_vec(to_read)?;
        let n = fh.read_at(offset, &mut buf)?;
        buf.truncate(n);
        Ok(Some(KvValue::Owned(buf)))
    }

    /// Reads `[offset .. offset + len)` of `key`'s value into an owned buffer.
    pub fn get_range(
        &self,
        key: &[u8],
        offset: u64,
        len: usize,
    ) -> Result<Option<Vec<u8>>, KvError> {
        Ok(self
            .get_range_pinned(key, offset, len)?
            .map(KvValue::into_vec))
    }

    /// Returns `true` if `key` exists and is not tombstoned.
    pub fn contains_key(&self, key: &[u8]) -> Result<bool, KvError> {
        validate_key(key)?;
        if !self.state.memtable.entries.is_empty()
            && let Some(mv) = self.state.memtable.get_at(key, self.read_seq)
        {
            return Ok(!matches!(mv, MemValue::Tombstone));
        }
        for sst in self.state.levels[0].iter().rev() {
            match self.lookup_sst_exists(sst, key)? {
                Some(exists) => return Ok(exists),
                None => continue,
            }
        }
        for lvl in self.state.levels.iter().skip(1) {
            if lvl.is_empty() {
                continue;
            }
            let pp = lvl.partition_point(|s| s.min_key() <= key);
            if pp > 0
                && let Some(exists) = self.lookup_sst_exists(&lvl[pp - 1], key)?
            {
                return Ok(exists);
            }
        }
        Ok(false)
    }

    fn lookup_sst_exists(&self, sst: &SstMeta, key: &[u8]) -> Result<Option<bool>, KvError> {
        if !sst.may_contain_key(key) {
            return Ok(None);
        }
        let Some((start_blk, end_blk)) = sst.find_block_mvcc(key, self.read_seq) else {
            return Ok(None);
        };
        let fh = self.dm_session.open_file(sst.inode_id)?;
        let verify_crc = self.table.inner.opts.verify_block_checksums;
        let mut buf = [0u8; SST_BLOCK_SIZE];
        for blk_idx in start_blk..=end_blk {
            let block_off = (blk_idx as u64) * (SST_BLOCK_SIZE as u64);
            if let Some(pinned) = fh.pinned_slice(block_off, SST_BLOCK_SIZE)? {
                let found = search_data_block_versioned(
                    pinned.as_slice(),
                    sst.format,
                    key,
                    self.read_seq,
                    verify_crc,
                )
                .map_err(|m| KvError::CorruptData(format!("SST {}: {m}", sst.sst_id)))?;
                if let Some(e) = found {
                    return Ok(Some(!matches!(e.value, DecodedBlockValue::Tombstone)));
                }
                continue;
            }
            let n = fh.read_at(block_off, &mut buf)?;
            if n != SST_BLOCK_SIZE {
                return Err(KvError::CorruptData(format!(
                    "Truncated SST {} block {blk_idx}",
                    sst.sst_id
                )));
            }
            let found = search_data_block_versioned(
                &buf,
                sst.format,
                key,
                self.read_seq,
                verify_crc,
            )
            .map_err(|m| KvError::CorruptData(format!("SST {}: {m}", sst.sst_id)))?;
            if let Some(e) = found {
                return Ok(Some(!matches!(e.value, DecodedBlockValue::Tombstone)));
            }
        }
        Ok(None)
    }

    /// Returns a zero-copy K-way merged range iterator over keys in `[start, end)`.
    pub fn iter_range_pinned<'s>(
        &'s self,
        start: Option<&[u8]>,
        end: Option<&[u8]>,
    ) -> Result<KvPinnedRangeIter<'s, 't>, KvError> {
        KvPinnedRangeIter::new(self, start, end)
    }

    /// Returns a zero-copy K-way merged iterator over all keys starting with `prefix`.
    pub fn iter_prefix_pinned<'s>(&'s self, prefix: &[u8]) -> Result<KvPinnedRangeIter<'s, 't>, KvError> {
        let end = next_prefix_upper_bound(prefix);
        KvPinnedRangeIter::new(self, Some(prefix), end.as_deref())
    }

    /// Returns a streaming K-way merged range iterator over keys in `[start, end)`.
    pub fn iter_range<'s>(
        &'s self,
        start: Option<&[u8]>,
        end: Option<&[u8]>,
    ) -> Result<KvRangeIter<'s, 't>, KvError> {
        Ok(KvRangeIter {
            inner: KvPinnedRangeIter::new(self, start, end)?,
        })
    }

    /// Returns a streaming K-way merged iterator over all keys starting with `prefix`.
    pub fn iter_prefix<'s>(&'s self, prefix: &[u8]) -> Result<KvRangeIter<'s, 't>, KvError> {
        let end = next_prefix_upper_bound(prefix);
        Ok(KvRangeIter {
            inner: KvPinnedRangeIter::new(self, Some(prefix), end.as_deref())?,
        })
    }

    /// Visits all live `(key, value)` pairs inside `[start, end)` in ascending key order
    /// with zero allocation when reading SST inline blocks (`Mmap` & `FileIo`) and `MemTable`.
    /// Returning `false` from `f` stops iteration early.
    pub fn for_each_range<F>(
        &self,
        start: Option<&[u8]>,
        end: Option<&[u8]>,
        mut f: F,
    ) -> Result<(), KvError>
    where
        F: FnMut(&[u8], &[u8]) -> bool,
    {
        let start_slice = start.unwrap_or(&[]);
        if let Some(e) = end
            && start_slice >= e
        {
            return Ok(());
        }

        // Fast path: no active MemTable and at most one non-overlapping SST level chain.
        let mut single_chain: Option<&[SstMeta]> = None;
        let mut multi_chain = false;
        if self.state.memtable.entries.is_empty() {
            for (lvl_idx, lvl) in self.state.levels.iter().enumerate() {
                if lvl.is_empty() {
                    continue;
                }
                if single_chain.is_some() || (lvl_idx == 0 && lvl.len() > 1) {
                    multi_chain = true;
                    break;
                }
                single_chain = Some(lvl.as_slice());
            }
            if !multi_chain {
                match single_chain {
                    None => return Ok(()),
                    Some(slice_ref) => {
                        return self.for_each_non_overlapping_ssts(
                            slice_ref,
                            start_slice,
                            end,
                            &mut f,
                        );
                    }
                }
            }
        }

        for res in KvPinnedRangeIter::new(self, start, end)? {
            let (k, v) = res?;
            if !f(k.as_slice(), v.as_slice()) {
                break;
            }
        }
        Ok(())
    }

    /// Visits all live `(key, value)` pairs sharing `prefix` in ascending key order.
    /// Returning `false` from `f` stops iteration early.
    pub fn for_each_prefix<F>(&self, prefix: &[u8], f: F) -> Result<(), KvError>
    where
        F: FnMut(&[u8], &[u8]) -> bool,
    {
        let end = next_prefix_upper_bound(prefix);
        self.for_each_range(Some(prefix), end.as_deref(), f)
    }

    fn for_each_non_overlapping_ssts<F>(
        &self,
        ssts: &[SstMeta],
        start: &[u8],
        end: Option<&[u8]>,
        f: &mut F,
    ) -> Result<(), KvError>
    where
        F: FnMut(&[u8], &[u8]) -> bool,
    {
        let verify_crc = self.table.inner.opts.verify_block_checksums;
        let first_sst = if start.is_empty() {
            0
        } else {
            ssts.partition_point(|s| s.max_key() < start)
        };

        let mut is_first_block = true;
        let mut fallback_buf = [0u8; SST_BLOCK_SIZE];
        let mut prev_emitted_key: Vec<u8> = Vec::new();
        let mut has_emitted_key = false;

        for sst in &ssts[first_sst..] {
            if sst.fences.is_empty() {
                continue;
            }
            if let Some(e) = end
                && sst.min_key() >= e
            {
                break;
            }
            let first_blk = if is_first_block && !start.is_empty() {
                sst.find_first_block_for_lower_bound(start)
            } else {
                0
            };
            let last_blk = sst.find_last_block_before_end(end);
            if first_blk > last_blk {
                is_first_block = false;
                continue;
            }

            let fh = self.dm_session.open_file(sst.inode_id)?;
            let run_bytes = (last_blk - first_blk + 1) * SST_BLOCK_SIZE;
            let mmap_run = fh.mmap_slice((first_blk as u64) * (SST_BLOCK_SIZE as u64), run_bytes)?;

            for blk_idx in first_blk..=last_blk {
                let page_holder;
                let blk_slice: &[u8] = if let Some(run) = mmap_run {
                    let rel = (blk_idx - first_blk) * SST_BLOCK_SIZE;
                    &run[rel..rel + SST_BLOCK_SIZE]
                } else {
                    let blk_off = (blk_idx as u64) * (SST_BLOCK_SIZE as u64);
                    match fh.pinned_slice(blk_off, SST_BLOCK_SIZE)? {
                        Some(PinnedReadSlice::Mmap(s)) => s,
                        Some(PinnedReadSlice::CachedPage { page, .. }) => {
                            page_holder = page;
                            page_holder.as_slice()
                        }
                        None => {
                            let n = fh.read_at(blk_off, &mut fallback_buf)?;
                            if n != SST_BLOCK_SIZE {
                                return Err(KvError::CorruptData(format!(
                                    "Truncated SST {} block {blk_idx}",
                                    sst.sst_id
                                )));
                            }
                            &fallback_buf
                        }
                    }
                };

                let check_end = end.filter(|_| blk_idx == last_blk);

                match sst.format {
                    SstFormat::V1 => {
                        let (entry_count, offsets_start) =
                            validate_block_header(blk_slice, verify_crc).map_err(|m| {
                                KvError::CorruptData(format!("SST {}: {m}", sst.sst_id))
                            })?;
                        let i_start = if is_first_block && !start.is_empty() {
                            is_first_block = false;
                            lower_bound_in_block(blk_slice, offsets_start, entry_count, start)
                                .map_err(|m| {
                                    KvError::CorruptData(format!("SST {}: {m}", sst.sst_id))
                                })?
                        } else {
                            is_first_block = false;
                            0
                        };
                        for idx in i_start..entry_count {
                            let span = decode_block_entry_span(blk_slice, offsets_start, idx)
                                .map_err(|m| {
                                    KvError::CorruptData(format!("SST {}: {m}", sst.sst_id))
                                })?;
                            let key = &blk_slice[span.key_off..span.key_off + span.key_len];
                            if let Some(e) = check_end
                                && key >= e
                            {
                                return Ok(());
                            }
                            match span.kind {
                                sst::RecordKind::Inline => {
                                    let val = &blk_slice[span.val_off..span.val_off + span.val_len];
                                    if !f(key, val) {
                                        return Ok(());
                                    }
                                }
                                sst::RecordKind::BlobRef => {
                                    let kv = pin_or_read_blob(self, span.blob.unwrap())?;
                                    if !f(key, kv.as_slice()) {
                                        return Ok(());
                                    }
                                }
                                sst::RecordKind::Tombstone => {}
                            }
                        }
                    }
                    SstFormat::V2PrefixMvcc => {
                        is_first_block = false;
                        let entries = decode_all_block_entries_versioned(
                            blk_slice,
                            sst.format,
                            verify_crc,
                        )
                        .map_err(|m| KvError::CorruptData(format!("SST {}: {m}", sst.sst_id)))?;
                        for e in entries {
                            if e.key.as_slice() < start {
                                continue;
                            }
                            if let Some(end_b) = check_end
                                && e.key.as_slice() >= end_b
                            {
                                return Ok(());
                            }
                            if e.seq_no > self.read_seq {
                                continue;
                            }
                            if has_emitted_key && prev_emitted_key == e.key {
                                continue;
                            }
                            prev_emitted_key.clear();
                            prev_emitted_key.extend_from_slice(&e.key);
                            has_emitted_key = true;
                            match e.value {
                                DecodedBlockValue::Tombstone => {}
                                DecodedBlockValue::Inline(_) => {
                                    let val = &blk_slice[e.val_offset..e.val_offset + e.val_len];
                                    if !f(&e.key, val) {
                                        return Ok(());
                                    }
                                }
                                DecodedBlockValue::Blob(b) => {
                                    let kv = pin_or_read_blob(self, b)?;
                                    if !f(&e.key, kv.as_slice()) {
                                        return Ok(());
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
        Ok(())
    }

    /// Collects all live `(key, value)` pairs inside `[start, end)`.
    pub fn scan_range(&self, start: &[u8], end: &[u8]) -> Result<Vec<KvEntry>, KvError> {
        if start >= end {
            return Ok(Vec::new());
        }
        self.iter_range(Some(start), Some(end))?.collect()
    }

    /// Collects all live `(key, value)` pairs sharing `prefix`.
    pub fn scan_prefix(&self, prefix: &[u8]) -> Result<Vec<KvEntry>, KvError> {
        self.iter_prefix(prefix)?.collect()
    }
}

fn slice_borrowed_range<'s>(v: &'s [u8], offset: u64, len: usize) -> KvValue<'s> {
    let Ok(start) = usize::try_from(offset) else {
        return KvValue::Pinned(PinnedReadSlice::Mmap(&[]));
    };
    if start >= v.len() || len == 0 {
        return KvValue::Pinned(PinnedReadSlice::Mmap(&[]));
    }
    let end = start.saturating_add(len).min(v.len());
    KvValue::Borrowed(&v[start..end])
}

fn slice_kv_range(val: KvValue<'_>, offset: u64, len: usize) -> KvValue<'_> {
    let Ok(start) = usize::try_from(offset) else {
        return KvValue::Pinned(PinnedReadSlice::Mmap(&[]));
    };
    match val {
        KvValue::Borrowed(s) => slice_borrowed_range(s, offset, len),
        KvValue::Owned(v) => {
            if start >= v.len() || len == 0 {
                return KvValue::Pinned(PinnedReadSlice::Mmap(&[]));
            }
            let end = start.saturating_add(len).min(v.len());
            KvValue::Owned(v[start..end].to_vec())
        }
        KvValue::Pinned(PinnedReadSlice::Mmap(s)) => {
            if start >= s.len() || len == 0 {
                return KvValue::Pinned(PinnedReadSlice::Mmap(&[]));
            }
            let end = start.saturating_add(len).min(s.len());
            KvValue::Pinned(PinnedReadSlice::Mmap(&s[start..end]))
        }
        KvValue::Pinned(PinnedReadSlice::CachedPage {
            page,
            offset: base,
            len: total,
        }) => {
            if start >= total || len == 0 {
                return KvValue::Pinned(PinnedReadSlice::Mmap(&[]));
            }
            let sub_len = len.min(total - start);
            KvValue::Pinned(PinnedReadSlice::CachedPage {
                page,
                offset: base + start,
                len: sub_len,
            })
        }
    }
}

fn next_prefix_upper_bound(prefix: &[u8]) -> Option<Vec<u8>> {
    let mut upper = prefix.to_vec();
    while let Some(&last) = upper.last() {
        if last < u8::MAX {
            *upper.last_mut().unwrap() = last + 1;
            return Some(upper);
        }
        upper.pop();
    }
    None
}

enum BlockBacking<'s> {
    Empty,
    Mmap(&'s [u8]),
    Cached(Arc<[u8; SST_BLOCK_SIZE]>),
    Owned(Box<[u8; SST_BLOCK_SIZE]>),
}

impl<'s> BlockBacking<'s> {
    #[inline]
    fn as_slice(&self) -> &[u8] {
        match self {
            Self::Empty => &[],
            Self::Mmap(s) => s,
            Self::Cached(p) => p.as_slice(),
            Self::Owned(b) => b.as_slice(),
        }
    }

    #[inline]
    fn slice_kv(&self, off: usize, len: usize) -> KvValue<'s> {
        match self {
            Self::Empty => KvValue::Pinned(PinnedReadSlice::Mmap(&[])),
            Self::Mmap(s) => KvValue::Pinned(PinnedReadSlice::Mmap(&s[off..off + len])),
            Self::Cached(page) => KvValue::Pinned(PinnedReadSlice::CachedPage {
                page: Arc::clone(page),
                offset: off,
                len,
            }),
            Self::Owned(buf) => KvValue::Owned(buf[off..off + len].to_vec()),
        }
    }
}

enum ZeroCopyCursor<'s, 't> {
    MemTable {
        iter: std::collections::btree_map::Range<'s, InternalKey, MemValue>,
        cur: Option<(&'s [u8], &'s MemValue)>,
        last_emitted_key: Vec<u8>,
        has_emitted: bool,
        read_seq: u64,
    },
    SstChain {
        ssts: Vec<&'s SstMeta>,
        handles: Vec<FileReadHandle<'s, 't>>,
        sst_idx: usize,
        sst_initialized: bool,
        block_idx: usize,
        last_block_idx: usize,
        mmap_run: Option<(&'s [u8], usize)>,
        cur_block: BlockBacking<'s>,
        decoded: Vec<DecodedBlockEntry>,
        decoded_pos: usize,
        last_emitted_key: Vec<u8>,
        has_emitted: bool,
        end_bound: Option<Vec<u8>>,
        verify_crc: bool,
        read_seq: u64,
    },
}

impl<'s, 't> ZeroCopyCursor<'s, 't> {
    fn new_sst_chain(
        ssts: Vec<&'s SstMeta>,
        handles: Vec<FileReadHandle<'s, 't>>,
        start_bound: &[u8],
        end_bound: Option<Vec<u8>>,
        verify_crc: bool,
        read_seq: u64,
    ) -> Result<Self, KvError> {
        let mut cursor = Self::SstChain {
            ssts,
            handles,
            sst_idx: 0,
            sst_initialized: false,
            block_idx: 0,
            last_block_idx: 0,
            mmap_run: None,
            cur_block: BlockBacking::Empty,
            decoded: Vec::new(),
            decoded_pos: 0,
            last_emitted_key: Vec::new(),
            has_emitted: false,
            end_bound,
            verify_crc,
            read_seq,
        };
        cursor.init_sst_and_seek(Some(start_bound))?;
        Ok(cursor)
    }

    fn init_sst_and_seek(&mut self, initial_start: Option<&[u8]>) -> Result<(), KvError> {
        let Self::SstChain {
            ssts,
            handles,
            sst_idx,
            sst_initialized,
            block_idx,
            last_block_idx,
            mmap_run,
            cur_block,
            decoded,
            decoded_pos,
            last_emitted_key,
            has_emitted,
            end_bound,
            verify_crc,
            read_seq,
        } = self
        else {
            return Ok(());
        };

        let mut start_opt = initial_start.filter(|s| !s.is_empty());
        loop {
            if *sst_idx >= ssts.len() {
                decoded.clear();
                *decoded_pos = 0;
                *cur_block = BlockBacking::Empty;
                return Ok(());
            }
            let sst = ssts[*sst_idx];
            if !*sst_initialized {
                let first_blk = match start_opt {
                    Some(s) => sst.find_first_block_for_lower_bound(s),
                    None => 0,
                };
                let last_blk = sst.find_last_block_before_end(end_bound.as_deref());
                if first_blk > last_blk {
                    *sst_idx += 1;
                    *sst_initialized = false;
                    *mmap_run = None;
                    start_opt = None;
                    *has_emitted = false;
                    continue;
                }
                *sst_initialized = true;
                *block_idx = first_blk;
                *last_block_idx = last_blk;
                let fh = &handles[*sst_idx];
                let run_bytes = (last_blk - first_blk + 1) * SST_BLOCK_SIZE;
                if let Some(run) =
                    fh.mmap_slice((first_blk as u64) * (SST_BLOCK_SIZE as u64), run_bytes)?
                {
                    *mmap_run = Some((run, first_blk));
                }
            }

            if *block_idx > *last_block_idx {
                *sst_idx += 1;
                *sst_initialized = false;
                *mmap_run = None;
                start_opt = None;
                *has_emitted = false;
                continue;
            }

            let cur_blk_idx = *block_idx;
            *block_idx += 1;
            let backing = if let Some((run, base_blk)) = *mmap_run {
                let rel = (cur_blk_idx - base_blk) * SST_BLOCK_SIZE;
                BlockBacking::Mmap(&run[rel..rel + SST_BLOCK_SIZE])
            } else {
                let blk_off = (cur_blk_idx as u64) * (SST_BLOCK_SIZE as u64);
                let fh = &handles[*sst_idx];
                match fh.pinned_slice(blk_off, SST_BLOCK_SIZE)? {
                    Some(PinnedReadSlice::Mmap(s)) => BlockBacking::Mmap(s),
                    Some(PinnedReadSlice::CachedPage { page, .. }) => BlockBacking::Cached(page),
                    None => {
                        let mut buf = Box::new([0u8; SST_BLOCK_SIZE]);
                        let n = fh.read_at(blk_off, buf.as_mut_slice())?;
                        if n != SST_BLOCK_SIZE {
                            return Err(KvError::CorruptData(format!(
                                "Truncated SST {} block {cur_blk_idx}",
                                sst.sst_id
                            )));
                        }
                        BlockBacking::Owned(buf)
                    }
                }
            };

            let blk_bytes = backing.as_slice();
            let entries = decode_all_block_entries_versioned(blk_bytes, sst.format, *verify_crc)
                .map_err(|m| KvError::CorruptData(format!("SST {}: {m}", sst.sst_id)))?;
            let seek_key = start_opt.take();
            let mut pos = 0usize;
            while pos < entries.len() {
                let e = &entries[pos];
                if let Some(sk) = seek_key
                    && e.key.as_slice() < sk
                {
                    pos += 1;
                    continue;
                }
                if e.seq_no > *read_seq {
                    pos += 1;
                    continue;
                }
                if *has_emitted && last_emitted_key == &e.key {
                    pos += 1;
                    continue;
                }
                break;
            }
            if pos >= entries.len() {
                continue;
            }
            if let Some(end) = end_bound
                && entries[pos].key.as_slice() >= end.as_slice()
            {
                *sst_idx = ssts.len();
                decoded.clear();
                *decoded_pos = 0;
                *cur_block = BlockBacking::Empty;
                return Ok(());
            }
            *cur_block = backing;
            *decoded = entries;
            *decoded_pos = pos;
            return Ok(());
        }
    }

    #[inline]
    fn current_key(&self) -> Option<&[u8]> {
        match self {
            Self::MemTable { cur, .. } => cur.map(|(k, _)| k),
            Self::SstChain {
                decoded,
                decoded_pos,
                ..
            } => decoded.get(*decoded_pos).map(|e| e.key.as_slice()),
        }
    }

    #[inline]
    fn take_current_pinned(
        &self,
        session: &'s KvReadSession<'t>,
    ) -> Result<Option<(KvValue<'s>, KvValue<'s>)>, KvError> {
        match self {
            Self::MemTable { cur, .. } => {
                let Some((k, v)) = *cur else {
                    return Ok(None);
                };
                match v {
                    MemValue::Inline(val) => {
                        Ok(Some((KvValue::Borrowed(k), KvValue::Borrowed(val.as_slice()))))
                    }
                    MemValue::Blob(b) => {
                        let blob_val = pin_or_read_blob(session, *b)?;
                        Ok(Some((KvValue::Borrowed(k), blob_val)))
                    }
                    MemValue::Tombstone => Ok(None),
                }
            }
            Self::SstChain {
                cur_block,
                decoded,
                decoded_pos,
                ..
            } => {
                let Some(e) = decoded.get(*decoded_pos) else {
                    return Ok(None);
                };
                let key_kv = match e.inline_key_offset {
                    Some(koff) => cur_block.slice_kv(koff, e.key.len()),
                    None => KvValue::Owned(e.key.clone()),
                };
                match e.value {
                    DecodedBlockValue::Tombstone => Ok(None),
                    DecodedBlockValue::Inline(_) => Ok(Some((
                        key_kv,
                        cur_block.slice_kv(e.val_offset, e.val_len),
                    ))),
                    DecodedBlockValue::Blob(b) => {
                        let blob_val = pin_or_read_blob(session, b)?;
                        Ok(Some((key_kv, blob_val)))
                    }
                }
            }
        }
    }

    #[inline]
    fn advance(&mut self) -> Result<(), KvError> {
        match self {
            Self::MemTable {
                iter,
                cur,
                last_emitted_key,
                has_emitted,
                read_seq,
            } => {
                if let Some((k, _)) = *cur {
                    last_emitted_key.clear();
                    last_emitted_key.extend_from_slice(k);
                    *has_emitted = true;
                }
                *cur = None;
                for (ik, mv) in iter {
                    if ik.seq_no > *read_seq {
                        continue;
                    }
                    if *has_emitted && last_emitted_key.as_slice() == ik.user_key.as_slice() {
                        continue;
                    }
                    *cur = Some((ik.user_key.as_slice(), mv));
                    break;
                }
                Ok(())
            }
            Self::SstChain {
                ssts,
                sst_idx,
                cur_block,
                decoded,
                decoded_pos,
                last_emitted_key,
                has_emitted,
                end_bound,
                read_seq,
                ..
            } => {
                if let Some(cur_entry) = decoded.get(*decoded_pos) {
                    last_emitted_key.clear();
                    last_emitted_key.extend_from_slice(&cur_entry.key);
                    *has_emitted = true;
                }
                *decoded_pos += 1;
                while *decoded_pos < decoded.len() {
                    let e = &decoded[*decoded_pos];
                    if e.seq_no > *read_seq || (*has_emitted && last_emitted_key == &e.key) {
                        *decoded_pos += 1;
                        continue;
                    }
                    if let Some(end) = end_bound
                        && e.key.as_slice() >= end.as_slice()
                    {
                        *sst_idx = ssts.len();
                        decoded.clear();
                        *decoded_pos = 0;
                        *cur_block = BlockBacking::Empty;
                        return Ok(());
                    }
                    return Ok(());
                }
                self.init_sst_and_seek(None)
            }
        }
    }
}

/// Zero-copy K-way merged range iterator spanning `MemTable` and `L0..Ln` SSTs.
///
/// Entries backed by unencrypted `Mmap` or `FileIo` `DataPageCache` SST blocks or
/// in-memory `MemTable` values are returned as [`KvValue::Pinned`] / [`KvValue::Borrowed`]
/// with zero value payload copy (and zero key copy when `enable_prefix_compression` is false
/// or at block restart points).
pub struct KvPinnedRangeIter<'s, 't> {
    session: &'s KvReadSession<'t>,
    sources: Vec<ZeroCopyCursor<'s, 't>>,
}

impl<'s, 't> KvPinnedRangeIter<'s, 't> {
    fn new(
        session: &'s KvReadSession<'t>,
        start: Option<&[u8]>,
        end: Option<&[u8]>,
    ) -> Result<Self, KvError> {
        let start_slice = start.unwrap_or(&[]);
        let end_vec = end.map(|e| e.to_vec());
        if let Some(ref e) = end_vec
            && start_slice >= e.as_slice()
        {
            return Ok(Self {
                session,
                sources: Vec::new(),
            });
        }

        let read_seq = session.read_seq;
        // Order sources strictly newest -> oldest so lower index always wins ties.
        let mut sources: Vec<ZeroCopyCursor<'s, 't>> =
            Vec::with_capacity(1 + session.state.levels[0].len() + session.state.levels.len());

        // 1. MemTable
        if !session.state.memtable.entries.is_empty() {
            let mut mem_iter = match (start, &end_vec) {
                (Some(s), Some(e)) => {
                    let lo = InternalKey {
                        user_key: s.to_vec(),
                        seq_no: u64::MAX,
                    };
                    let hi = InternalKey {
                        user_key: e.clone(),
                        seq_no: u64::MAX,
                    };
                    session.state.memtable.entries.range((
                        std::ops::Bound::Included(lo),
                        std::ops::Bound::Excluded(hi),
                    ))
                }
                (Some(s), None) => {
                    let lo = InternalKey {
                        user_key: s.to_vec(),
                        seq_no: u64::MAX,
                    };
                    session
                        .state
                        .memtable
                        .entries
                        .range((std::ops::Bound::Included(lo), std::ops::Bound::Unbounded))
                }
                (None, Some(e)) => {
                    let hi = InternalKey {
                        user_key: e.clone(),
                        seq_no: u64::MAX,
                    };
                    session
                        .state
                        .memtable
                        .entries
                        .range((std::ops::Bound::Unbounded, std::ops::Bound::Excluded(hi)))
                }
                (None, None) => session.state.memtable.entries.range(..),
            };
            let mut cur = None;
            for (ik, mv) in &mut mem_iter {
                if ik.seq_no <= read_seq {
                    cur = Some((ik.user_key.as_slice(), mv));
                    break;
                }
            }
            if cur.is_some() {
                sources.push(ZeroCopyCursor::MemTable {
                    iter: mem_iter,
                    cur,
                    last_emitted_key: Vec::new(),
                    has_emitted: false,
                    read_seq,
                });
            }
        }

        let verify_crc = session.table.inner.opts.verify_block_checksums;

        // 2. L0 SSTs newest -> oldest
        for sst in session.state.levels[0].iter().rev() {
            if !sst_overlaps_range(sst, start_slice, end_vec.as_deref()) {
                continue;
            }
            let fh = session.dm_session.open_file(sst.inode_id)?;
            let cursor = ZeroCopyCursor::new_sst_chain(
                vec![sst],
                vec![fh],
                start_slice,
                end_vec.clone(),
                verify_crc,
                read_seq,
            )?;
            if cursor.current_key().is_some() {
                sources.push(cursor);
            }
        }

        // 3. Sorted non-overlapping SST chains L1, L2, ..., Ln
        for lvl in session.state.levels.iter().skip(1) {
            if lvl.is_empty() {
                continue;
            }
            let first_idx = if start_slice.is_empty() {
                0
            } else {
                lvl.partition_point(|s| s.max_key() < start_slice)
            };
            let mut lvl_ssts = Vec::new();
            let mut lvl_handles = Vec::new();
            for sst in &lvl[first_idx..] {
                if !sst_overlaps_range(sst, start_slice, end_vec.as_deref()) {
                    if let Some(ref e) = end_vec
                        && sst.min_key() >= e.as_slice()
                    {
                        break;
                    }
                    continue;
                }
                lvl_handles.push(session.dm_session.open_file(sst.inode_id)?);
                lvl_ssts.push(sst);
            }
            if !lvl_ssts.is_empty() {
                let cursor = ZeroCopyCursor::new_sst_chain(
                    lvl_ssts,
                    lvl_handles,
                    start_slice,
                    end_vec.clone(),
                    verify_crc,
                    read_seq,
                )?;
                if cursor.current_key().is_some() {
                    sources.push(cursor);
                }
            }
        }

        Ok(Self { session, sources })
    }
}

#[inline]
fn sst_overlaps_range(sst: &SstMeta, start: &[u8], end: Option<&[u8]>) -> bool {
    if sst.fences.is_empty() || sst.max_key() < start {
        return false;
    }
    if let Some(e) = end
        && sst.min_key() >= e
    {
        return false;
    }
    true
}

impl<'s, 't> Iterator for KvPinnedRangeIter<'s, 't> {
    type Item = Result<(KvValue<'s>, KvValue<'s>), KvError>;

    #[inline]
    fn next(&mut self) -> Option<Self::Item> {
        if self.sources.is_empty() {
            return None;
        }
        if self.sources.len() == 1 {
            let src = &mut self.sources[0];
            loop {
                src.current_key()?;
                match src.take_current_pinned(self.session) {
                    Ok(Some(pair)) => {
                        if let Err(e) = src.advance() {
                            return Some(Err(e));
                        }
                        return Some(Ok(pair));
                    }
                    Ok(None) => {
                        if let Err(e) = src.advance() {
                            return Some(Err(e));
                        }
                    }
                    Err(e) => return Some(Err(e)),
                }
            }
        }

        loop {
            let mut best_idx: Option<usize> = None;
            for (i, src) in self.sources.iter().enumerate() {
                let Some(k) = src.current_key() else {
                    continue;
                };
                match best_idx {
                    None => best_idx = Some(i),
                    Some(bi) => {
                        if k < self.sources[bi].current_key().unwrap() {
                            best_idx = Some(i);
                        }
                    }
                }
            }
            let winner_idx = best_idx?;

            let (left, right) = self.sources.split_at_mut(winner_idx + 1);
            let winner = &mut left[winner_idx];
            let pair_opt = match winner.take_current_pinned(self.session) {
                Ok(p) => p,
                Err(e) => return Some(Err(e)),
            };
            let winner_key = winner.current_key().unwrap();
            for other in right {
                while other.current_key() == Some(winner_key) {
                    if let Err(e) = other.advance() {
                        return Some(Err(e));
                    }
                }
            }
            if let Err(e) = winner.advance() {
                return Some(Err(e));
            }
            if let Some(pair) = pair_opt {
                return Some(Ok(pair));
            }
        }
    }
}

/// K-way merged owned range iterator spanning `MemTable`, `L0`, and `L1` SSTs.
pub struct KvRangeIter<'s, 't> {
    inner: KvPinnedRangeIter<'s, 't>,
}

impl Iterator for KvRangeIter<'_, '_> {
    type Item = Result<KvEntry, KvError>;

    #[inline]
    fn next(&mut self) -> Option<Self::Item> {
        self.inner
            .next()
            .map(|r| r.map(|(k, v)| (k.into_vec(), v.into_vec())))
    }
}

impl DiskManager {
    /// Opens (or creates if writable) an embedded [`KvTable`] using default [`KvOptions`].
    pub fn kv_open_table(&self, name: &str) -> Result<KvTable, KvError> {
        KvTable::open_internal(self, name, KvOptions::default())
    }

    /// Opens (or creates if writable) an embedded [`KvTable`] with explicit [`KvOptions`].
    pub fn kv_open_table_with_options(
        &self,
        name: &str,
        opts: KvOptions,
    ) -> Result<KvTable, KvError> {
        KvTable::open_internal(self, name, opts)
    }

    /// Lists all KV table names currently present in `/.oifs_kv/`.
    pub fn kv_list_tables(&self) -> Result<Vec<String>, KvError> {
        let kv_root = match self.lookup(0, KV_ROOT_DIR) {
            Ok(id) => id,
            Err(e) if is_not_found(&e) => return Ok(Vec::new()),
            Err(e) => return Err(e.into()),
        };
        let mut names: Vec<String> = self
            .list_dir(kv_root)?
            .into_iter()
            .filter(|e| e.inode != kv_root)
            .map(|e| e.name)
            .collect();
        names.sort();
        Ok(names)
    }

    /// Deletes a KV table and all of its SST, WAL, MANIFEST, and blob files.
    pub fn kv_drop_table(&self, name: &str) -> Result<(), KvError> {
        if self.is_read_only() {
            return Err(KvError::ReadOnly);
        }
        validate_table_name(name)?;
        let kv_root = match self.lookup(0, KV_ROOT_DIR) {
            Ok(id) => id,
            Err(e) if is_not_found(&e) => return Err(KvError::TableNotFound(name.to_string())),
            Err(e) => return Err(e.into()),
        };
        let table_dir = match self.lookup(kv_root, name) {
            Ok(id) => id,
            Err(e) if is_not_found(&e) => return Err(KvError::TableNotFound(name.to_string())),
            Err(e) => return Err(e.into()),
        };
        if let Ok(blobs_dir) = self.lookup(table_dir, BLOBS_DIR_NAME) {
            for be in self.list_dir(blobs_dir)? {
                let _ = self.delete_file(blobs_dir, &be.name);
            }
            let _ = self.delete_file(table_dir, BLOBS_DIR_NAME);
        }
        for te in self.list_dir(table_dir)? {
            let _ = self.delete_file(table_dir, &te.name);
        }
        self.delete_file(kv_root, name)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::NamedTempFile;

    #[test]
    fn test_kv_table_name_validation_and_helpers() {
        let tmp = NamedTempFile::new().unwrap();
        let dm = DiskManager::open_journaled(tmp.path(), 32 * 1024 * 1024).unwrap();
        assert!(matches!(
            dm.kv_open_table("../evil"),
            Err(KvError::InvalidTableName(_))
        ));
        assert!(matches!(
            dm.kv_open_table("_e_reserved"),
            Err(KvError::InvalidTableName(_))
        ));
        let t = dm.kv_open_table("users_v1").unwrap();
        t.put(b"alice", b"hello").unwrap();
        assert_eq!(t.get(b"alice").unwrap().as_deref(), Some(b"hello".as_slice()));
        t.flush().unwrap();
        assert_eq!(t.get(b"alice").unwrap().as_deref(), Some(b"hello".as_slice()));
        t.verify().unwrap();
    }
}

#[cfg(kani)]
mod kani_proofs {
    use super::*;

    #[kani::proof]
    #[kani::unwind(8)]
    fn proof_mvcc_snapshot_stripe_retention_and_overlap_selection() {
        // 1. Snapshot stripe retention exact equivalence across all snapshots & latest reads.
        let s0: u64 = kani::any();
        let s1: u64 = kani::any();
        kani::assume(s0 <= s1 && s1 < u64::MAX);
        let snaps = [s0, s1];

        let v2: u64 = kani::any();
        let v1: u64 = kani::any();
        let v0: u64 = kani::any();
        kani::assume(v2 > v1 && v1 > v0 && v0 >= 1);
        let versions = [v2, v1, v0];

        let mut last_stripe: Option<usize> = None;
        let mut kept = [0u64; 3];
        let mut kept_cnt = 0usize;
        for &v in &versions {
            if retain_version_step(v, &snaps, &mut last_stripe) {
                kept[kept_cnt] = v;
                kept_cnt += 1;
            }
        }
        assert!(kept_cnt >= 1);

        let newest_visible = |arr: &[u64; 3], len: usize, read_seq: u64| -> Option<u64> {
            for i in 0..3 {
                if i < len && arr[i] <= read_seq {
                    return Some(arr[i]);
                }
            }
            None
        };
        for &probe in &[s0, s1, u64::MAX] {
            assert_eq!(
                newest_visible(&versions, 3, probe),
                newest_visible(&kept, kept_cnt, probe)
            );
        }

        // 2. Partial-overlap interval selection exact equivalence on 3 sorted disjoint intervals.
        let a0: u8 = kani::any();
        let b0: u8 = kani::any();
        let a1: u8 = kani::any();
        let b1: u8 = kani::any();
        let a2: u8 = kani::any();
        let b2: u8 = kani::any();
        kani::assume(a0 <= b0 && b0 < a1 && a1 <= b1 && b1 < a2 && a2 <= b2);

        let q_min: u8 = kani::any();
        let q_max: u8 = kani::any();
        kani::assume(q_min <= q_max);

        let r0 = ([a0], [b0]);
        let r1 = ([a1], [b1]);
        let r2 = ([a2], [b2]);
        let intervals: [(&[u8], &[u8]); 3] = [(&r0.0, &r0.1), (&r1.0, &r1.1), (&r2.0, &r2.1)];
        let selected = select_overlapping_range(&intervals, &[q_min], &[q_max]);

        for idx in 0..3 {
            let expected_overlap = intervals[idx].1[0] >= q_min && intervals[idx].0[0] <= q_max;
            assert_eq!(selected.contains(&idx), expected_overlap);
        }
    }
}
