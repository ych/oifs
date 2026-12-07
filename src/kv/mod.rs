//! Embedded LSM-Lite / WiscKey Key-Value engine (`src/kv`) layered on OIFS.
//!
//! Each table lives inside a reserved namespace directory `/.oifs_kv/<table>/` in the
//! same `.img` container as POSIX files:
//!
//! - **Small values (`< inline_threshold`)**: stored **inline** inside 4 KiB block-aligned
//!   sorted `.sst` files (`OIFSSST1`) with sparse fence pointers and Bloom filters.
//! - **Large values (`>= inline_threshold`)**: stored as standalone OIFS file inodes under
//!   `/.oifs_kv/<table>/blobs/b_<id>` (inheriting zero-copy `mmap_slice`, partial `get_range`,
//!   Zstd + SIMD pre-compression filters, and `XAES-256-GCM` encryption without compaction
//!   write amplification).
//! - **Durability**: batch mutations append a CRC32C-checksummed `KVWL` WAL frame before
//!   updating the sorted in-memory `MemTable`, and `MANIFEST` switches SST sets atomically
//!   via `MANIFEST.tmp` -> `DiskManager::rename`.

pub mod bloom;
pub mod sst;
pub mod wal;

use std::collections::BTreeMap;
use std::ops::Deref;
use std::sync::{Arc, Mutex, RwLock, RwLockReadGuard};

use crate::disk::CompressionMode;
use crate::filters::FilterConfig;
use crate::{DiskManager, DiskManagerError, FileReadHandle, PinnedReadSlice, ReadSession};

use sst::{
    BlobRef, BlockEntrySpan, BuiltSst, MAX_INLINE_RECORD_BYTES, MAX_KEY_BYTES, RawBlockValue,
    RecordKind, SST_BLOCK_SIZE, SST_FOOTER_SIZE, SST_RECORD_HEADER_SIZE, SstBuilder, SstFooter,
    SstMeta, decode_all_block_entries, decode_block_entry_span, lower_bound_in_block,
    search_data_block, validate_block_header,
};
use wal::{Manifest, ManifestSstEntry, OwnedWalOp, WalOp, decode_wal_stream, encode_wal_frame};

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
    /// Target byte size per L1 SST during compaction splits.
    pub target_sst_bytes: usize,
    /// Number of L0 SSTs that automatically triggers compaction into non-overlapping L1.
    pub l0_compaction_trigger: usize,
    /// Bits per key for per-SST Bloom filters (`0` disables Bloom filters).
    pub bloom_bits_per_key: usize,
    /// Whether point lookups and scans verify each 4 KiB SST block's CRC32C checksum.
    pub verify_block_checksums: bool,
    /// Compression policy applied to external (`>= inline_threshold`) blob inodes.
    pub blob_compression: CompressionMode,
    /// Pre-compression filter pipeline applied to external blob inodes.
    pub blob_filters: FilterConfig,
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
    pub total_sst_entries: u64,
    pub total_sst_bytes: u64,
    pub active_wal_bytes: u64,
}

/// Statistics returned by [`KvTable::compact`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct KvCompactStats {
    pub input_sst_count: usize,
    pub output_sst_count: usize,
    pub keys_written: u64,
    pub tombstones_dropped: u64,
    pub dead_blobs_deleted: u64,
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
    entries: BTreeMap<Vec<u8>, MemValue>,
    approx_bytes: usize,
}

impl MemTable {
    fn apply(&mut self, key: Vec<u8>, val: MemValue, dead_blobs: &mut Vec<BlobRef>) {
        let new_val_bytes = val.approx_bytes();
        let key_len = key.len();
        if let Some(old) = self.entries.insert(key, val) {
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
                .saturating_add(key_len + 32 + new_val_bytes);
        }
    }
}

struct KvState {
    memtable: MemTable,
    pending_mem_dead_blobs: Vec<BlobRef>,
    /// Authoritative `blob_id -> blob_inode_id` mapping sourced from `blobs_dir_inode`.
    known_blobs: crate::FxHashMap<u64, u64>,
    /// L0 SSTs ordered oldest -> newest (lookups search in reverse!).
    l0: Vec<SstMeta>,
    /// L1 SSTs ordered by ascending non-overlapping `min_key`.
    l1: Vec<SstMeta>,
    next_sst_id: u64,
    next_blob_id: u64,
    active_wal_id: u64,
    wal_inode: Option<u64>,
    wal_offset: u64,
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
        && SST_RECORD_HEADER_SIZE + key_len + val_len <= MAX_INLINE_RECORD_BYTES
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

        let mut manifest = match dm.lookup(table_dir_inode, MANIFEST_NAME) {
            Ok(m_ino) => {
                let bytes = dm.read_data(m_ino)?;
                Manifest::decode(&bytes).map_err(|msg| KvError::CorruptData(msg.to_string()))?
            }
            Err(e) if is_not_found(&e) => {
                if ro {
                    return Err(KvError::TableNotFound(name.to_string()));
                }
                let init = Manifest::initial();
                write_manifest_atomic(dm, table_dir_inode, &init)?;
                init
            }
            Err(e) => return Err(e.into()),
        };

        // Load sparse metadata (footer + bloom + fences) for L0 & L1 SSTs -> O(1) open.
        let mut l0 = Vec::with_capacity(manifest.l0.len());
        for entry in &manifest.l0 {
            l0.push(load_sst_meta(dm, *entry)?);
        }
        let mut l1 = Vec::with_capacity(manifest.l1.len());
        for entry in &manifest.l1 {
            l1.push(load_sst_meta(dm, *entry)?);
        }

        // Replay active WAL (if present) into memtable.
        let mut memtable = MemTable::default();
        let mut dead_from_replay = Vec::new();
        let mut max_replayed_blob_id = 0u64;
        let wal_name = wal_filename(manifest.active_wal_id);
        let (wal_inode, wal_offset) = match dm.lookup(table_dir_inode, &wal_name) {
            Ok(w_ino) => {
                let wal_bytes = dm.read_data(w_ino)?;
                let (ops, valid_len) = decode_wal_stream(&wal_bytes);
                for op in ops {
                    match op {
                        OwnedWalOp::Inline { key, value } => {
                            memtable.apply(key, MemValue::Inline(value), &mut dead_from_replay);
                        }
                        OwnedWalOp::BlobRef { key, blob } => {
                            max_replayed_blob_id = max_replayed_blob_id.max(blob.blob_id);
                            memtable.apply(key, MemValue::Blob(blob), &mut dead_from_replay);
                        }
                        OwnedWalOp::Tombstone { key } => {
                            memtable.apply(key, MemValue::Tombstone, &mut dead_from_replay);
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
                    let live = manifest.l0.iter().any(|s| s.sst_id == sst_id)
                        || manifest.l1.iter().any(|s| s.sst_id == sst_id);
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
            l0.iter()
                .chain(l1.iter())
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
                    l0,
                    l1,
                    next_sst_id,
                    next_blob_id: manifest.next_blob_id,
                    active_wal_id: manifest.active_wal_id,
                    wal_inode,
                    wal_offset,
                }),
            }),
        })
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
        }
    }

    /// Alias for [`Self::read_session`].
    #[inline]
    pub fn begin_read(&self) -> KvReadSession<'_> {
        self.read_session()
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
        for (k, v_opt) in &dedup {
            approx_delta += k.len() + 32;
            if let Some(v) = v_opt {
                if should_inline(k.len(), v.len(), &self.inner.opts) {
                    approx_delta += v.len() + 24;
                } else {
                    approx_delta += 32;
                }
            } else {
                approx_delta += 8;
            }
        }

        let _wlock = self.inner.write_mu.lock().unwrap();
        let (cur_mem_bytes, base_blob_id) = {
            let st = self.inner.state.read().unwrap();
            (st.memtable.approx_bytes, st.next_blob_id)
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

        if use_direct_flush {
            self.direct_flush_locked(resolved_entries, next_blob_id)
        } else {
            self.append_wal_locked(resolved_entries, next_blob_id)
        }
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
    ) -> Result<(), KvError> {
        let mut wal_ops = Vec::with_capacity(resolved.len());
        for (k, mv) in &resolved {
            match mv {
                MemValue::Inline(v) => wal_ops.push(WalOp::Inline { key: k, value: v }),
                MemValue::Blob(b) => wal_ops.push(WalOp::BlobRef { key: k, blob: *b }),
                MemValue::Tombstone => wal_ops.push(WalOp::Tombstone { key: k }),
            }
        }
        let frame = encode_wal_frame(&wal_ops).map_err(|m| KvError::CorruptData(m.to_string()))?;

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
        let mut dead = std::mem::take(&mut st.pending_mem_dead_blobs);
        for (k, mv) in resolved {
            if let MemValue::Blob(b) = &mv {
                st.known_blobs.insert(b.blob_id, b.blob_inode_id);
            }
            st.memtable.apply(k, mv, &mut dead);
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
    ) -> Result<(), KvError> {
        let mut dead_blobs = Vec::new();
        let mut merged: BTreeMap<Vec<u8>, MemValue> = BTreeMap::new();

        let (old_wal_id, old_wal_exists, base_sst_id, l0_manifest, l1_manifest) = {
            let st = self.inner.state.read().unwrap();
            dead_blobs.extend_from_slice(&st.pending_mem_dead_blobs);
            for (k, v) in &st.memtable.entries {
                merged.insert(k.clone(), v.clone());
            }
            (
                st.active_wal_id,
                st.wal_inode.is_some(),
                st.next_sst_id,
                st.l0
                    .iter()
                    .map(|s| ManifestSstEntry {
                        sst_id: s.sst_id,
                        inode_id: s.inode_id,
                        file_size: s.file_size,
                    })
                    .collect::<Vec<_>>(),
                st.l1
                    .iter()
                    .map(|s| ManifestSstEntry {
                        sst_id: s.sst_id,
                        inode_id: s.inode_id,
                        file_size: s.file_size,
                    })
                    .collect::<Vec<_>>(),
            )
        };

        let mut created_blobs = Vec::new();
        for (k, v) in resolved {
            if let MemValue::Blob(b) = &v {
                created_blobs.push((b.blob_id, b.blob_inode_id));
            }
            if let Some(prev) = merged.insert(k, v)
                && let Some(b) = prev.blob_ref()
            {
                dead_blobs.push(b);
            }
        }

        let split_target = self.inner.opts.target_sst_bytes.max(8 * 1024 * 1024);
        let mut new_ssts: Vec<SstMeta> = Vec::new();
        let mut next_sst_id = base_sst_id;
        let mut builder = SstBuilder::new(self.inner.opts.bloom_bits_per_key);

        for (k, v) in &merged {
            let rv = match v {
                MemValue::Inline(bytes) => RawBlockValue::Inline(bytes.as_slice()),
                MemValue::Blob(b) => RawBlockValue::Blob(*b),
                MemValue::Tombstone => RawBlockValue::Tombstone,
            };
            builder
                .add(k, rv)
                .map_err(|m| KvError::CorruptData(m.to_string()))?;
            if builder.estimated_size() >= split_target {
                let built = std::mem::replace(
                    &mut builder,
                    SstBuilder::new(self.inner.opts.bloom_bits_per_key),
                )
                .finish()
                .map_err(|m| KvError::CorruptData(m.to_string()))?;
                let meta = self.persist_built_sst(next_sst_id, built)?;
                next_sst_id += 1;
                new_ssts.push(meta);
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
        let mut updated_l0_manifest = l0_manifest;
        for s in &new_ssts {
            updated_l0_manifest.push(ManifestSstEntry {
                sst_id: s.sst_id,
                inode_id: s.inode_id,
                file_size: s.file_size,
            });
        }
        let manifest = Manifest {
            next_sst_id,
            next_blob_id,
            active_wal_id: new_wal_id,
            l0: updated_l0_manifest,
            l1: l1_manifest,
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
            st.l0.extend(new_ssts);
            st.next_sst_id = next_sst_id;
            st.next_blob_id = st.next_blob_id.max(next_blob_id);
            st.active_wal_id = new_wal_id;
            st.wal_inode = None;
            st.wal_offset = 0;
            st.l0.len() >= self.inner.opts.l0_compaction_trigger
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
            let _ = self.compact_locked(false)?;
        }
        Ok(())
    }

    /// Flushes the in-memory `MemTable` into an immutable 4 KiB-aligned L0 SST and resets the WAL.
    pub fn flush(&self) -> Result<(), KvError> {
        if self.inner.dm.is_read_only() {
            return Err(KvError::ReadOnly);
        }
        let _wlock = self.inner.write_mu.lock().unwrap();
        let next_blob_id = {
            let st = self.inner.state.read().unwrap();
            if st.memtable.entries.is_empty() && st.wal_inode.is_none() {
                return Ok(());
            }
            st.next_blob_id
        };
        self.direct_flush_locked(Vec::new(), next_blob_id)
    }

    /// Merges L0 and L1 SSTs into non-overlapping sorted L1 SSTs, dropping tombstones and
    /// deleting unreferenced blobs and superseded SSTs.
    pub fn compact(&self) -> Result<KvCompactStats, KvError> {
        if self.inner.dm.is_read_only() {
            return Err(KvError::ReadOnly);
        }
        let _wlock = self.inner.write_mu.lock().unwrap();
        let next_blob_id = {
            let st = self.inner.state.read().unwrap();
            if !st.memtable.entries.is_empty() || st.wal_inode.is_some() {
                Some(st.next_blob_id)
            } else {
                None
            }
        };
        if let Some(nbid) = next_blob_id {
            self.direct_flush_locked(Vec::new(), nbid)?;
        }
        self.compact_locked(true)
    }

    fn compact_locked(&self, explicit: bool) -> Result<KvCompactStats, KvError> {
        let (l0_snap, l1_snap, base_sst_id, next_blob_id, active_wal_id) = {
            let st = self.inner.state.read().unwrap();
            if st.l0.is_empty() && (!explicit || st.l1.is_empty()) {
                return Ok(KvCompactStats::default());
            }
            (
                st.l0.clone(),
                st.l1.clone(),
                st.next_sst_id,
                st.next_blob_id,
                st.active_wal_id,
            )
        };

        // Order sources newest -> oldest: L0 reversed first, then L1 in sorted key order.
        enum CompactVal {
            Inline(Vec<u8>),
            Blob(BlobRef),
            Tombstone,
        }
        struct OwnedEntry {
            key: Vec<u8>,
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
                        let decoded = decode_all_block_entries(&blk, true).map_err(|m| {
                            KvError::CorruptData(format!("SST {}: {m}", sst.sst_id))
                        })?;
                        if !decoded.is_empty() {
                            self.entries.reserve(decoded.len());
                            for e in decoded {
                                let val = match e.value {
                                    RawBlockValue::Inline(v) => CompactVal::Inline(v.to_vec()),
                                    RawBlockValue::Blob(b) => CompactVal::Blob(b),
                                    RawBlockValue::Tombstone => CompactVal::Tombstone,
                                };
                                self.entries.push(OwnedEntry {
                                    key: e.key.to_vec(),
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

        let mut cursors: Vec<CompactionCursor> = Vec::with_capacity(l0_snap.len() + 1);
        for (rank, sst) in l0_snap.iter().rev().cloned().enumerate() {
            let mut c = CompactionCursor {
                source_rank: rank,
                ssts: vec![sst],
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
        if !l1_snap.is_empty() {
            let mut c = CompactionCursor {
                source_rank: l0_snap.len(),
                ssts: l1_snap.clone(),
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

        let input_sst_count = l0_snap.len() + l1_snap.len();
        let mut next_sst_id = base_sst_id;
        let mut new_l1: Vec<SstMeta> = Vec::new();
        let mut builder = SstBuilder::new(self.inner.opts.bloom_bits_per_key);
        let split_target = self.inner.opts.target_sst_bytes.max(SST_BLOCK_SIZE);

        let mut keys_written = 0u64;
        let mut tombstones_dropped = 0u64;
        let mut dead_blobs: Vec<BlobRef> = Vec::new();

        loop {
            // Find smallest current key across active cursors (tie-broken by smallest source_rank = newest).
            let mut best_idx: Option<usize> = None;
            for (i, c) in cursors.iter().enumerate() {
                let Some(k) = c.current_key() else {
                    continue;
                };
                match best_idx {
                    None => best_idx = Some(i),
                    Some(bi) => {
                        let bk = cursors[bi].current_key().unwrap();
                        if k < bk || (k == bk && c.source_rank < cursors[bi].source_rank) {
                            best_idx = Some(i);
                        }
                    }
                }
            }
            let Some(winner_i) = best_idx else {
                break;
            };
            let winner = cursors[winner_i].pop_current(&self.inner.dm)?;

            // Discard older duplicates across all other cursors matching `winner.key`.
            for c in &mut cursors {
                while c.current_key() == Some(winner.key.as_slice()) {
                    let older = c.pop_current(&self.inner.dm)?;
                    if let CompactVal::Blob(b) = older.val {
                        dead_blobs.push(b);
                    }
                }
            }

            match winner.val {
                CompactVal::Tombstone => {
                    tombstones_dropped += 1;
                }
                CompactVal::Inline(v) => {
                    builder
                        .add(&winner.key, RawBlockValue::Inline(&v))
                        .map_err(|m| KvError::CorruptData(m.to_string()))?;
                    keys_written += 1;
                }
                CompactVal::Blob(b) => {
                    builder
                        .add(&winner.key, RawBlockValue::Blob(b))
                        .map_err(|m| KvError::CorruptData(m.to_string()))?;
                    keys_written += 1;
                }
            }

            if builder.estimated_size() >= split_target {
                let built = std::mem::replace(
                    &mut builder,
                    SstBuilder::new(self.inner.opts.bloom_bits_per_key),
                )
                .finish()
                .map_err(|m| KvError::CorruptData(m.to_string()))?;
                let meta = self.persist_built_sst(next_sst_id, built)?;
                next_sst_id += 1;
                new_l1.push(meta);
            }
        }

        if !builder.is_empty() {
            let built = builder
                .finish()
                .map_err(|m| KvError::CorruptData(m.to_string()))?;
            let meta = self.persist_built_sst(next_sst_id, built)?;
            next_sst_id += 1;
            new_l1.push(meta);
        }

        let output_sst_count = new_l1.len();
        let manifest = Manifest {
            next_sst_id,
            next_blob_id,
            active_wal_id,
            l0: Vec::new(),
            l1: new_l1
                .iter()
                .map(|s| ManifestSstEntry {
                    sst_id: s.sst_id,
                    inode_id: s.inode_id,
                    file_size: s.file_size,
                })
                .collect(),
        };
        write_manifest_atomic(&self.inner.dm, self.inner.table_dir_inode, &manifest)?;

        {
            let mut st = self.inner.state.write().unwrap();
            for b in &dead_blobs {
                st.known_blobs.remove(&b.blob_id);
            }
            st.l0.clear();
            st.l1 = new_l1;
            st.next_sst_id = next_sst_id;
        }

        for old_sst in l0_snap.iter().chain(l1_snap.iter()) {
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
        for s in st.l0.iter().chain(st.l1.iter()) {
            total_sst_entries += s.entry_count;
            total_sst_bytes += s.file_size;
        }
        KvStats {
            memtable_entries: st.memtable.entries.len(),
            memtable_bytes: st.memtable.approx_bytes,
            l0_sst_count: st.l0.len(),
            l1_sst_count: st.l1.len(),
            total_sst_entries,
            total_sst_bytes,
            active_wal_bytes: st.wal_offset,
        }
    }

    /// Verifies `MANIFEST`, every L0/L1 SST (footer, fences, Bloom, per-block CRC32C, key
    /// ordering, L1 non-overlap invariant), and existence of all referenced blob inodes.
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
            let mut prev_global: Option<Vec<u8>> = None;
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
                let entries = decode_all_block_entries(&blk, true)
                    .map_err(|m| KvError::CorruptData(format!("SST {}: {m}", reloaded.sst_id)))?;
                if entries[0].key != reloaded.fences[b_idx].as_slice() {
                    return Err(KvError::CorruptData(format!(
                        "SST {} fence mismatch at block {b_idx}",
                        reloaded.sst_id
                    )));
                }
                if let Some(prev) = &prev_global
                    && prev.as_slice() >= entries[0].key
                {
                    return Err(KvError::CorruptData(format!(
                        "SST {} keys not strictly sorted across blocks",
                        reloaded.sst_id
                    )));
                }
                for e in &entries {
                    if let RawBlockValue::Blob(b) = e.value {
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
                prev_global = Some(entries.last().unwrap().key.to_vec());
            }
            if prev_global.as_deref() != Some(reloaded.max_key.as_slice()) {
                return Err(KvError::CorruptData(format!(
                    "SST {} max_key mismatch",
                    reloaded.sst_id
                )));
            }
            Ok(())
        };

        for sst in &rs.state.l0 {
            verify_sst(sst)?;
        }
        for (idx, sst) in rs.state.l1.iter().enumerate() {
            verify_sst(sst)?;
            if idx > 0 && rs.state.l1[idx - 1].max_key() >= sst.min_key() {
                return Err(KvError::CorruptData(format!(
                    "L1 SST {} overlaps predecessor {}",
                    sst.sst_id,
                    rs.state.l1[idx - 1].sst_id
                )));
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
        let Some(blk_idx) = sst.find_block(key) else {
            return Ok(LookupOutcome::NotFound);
        };
        let fh = self.dm_session.open_file(sst.inode_id)?;
        let block_off = (blk_idx as u64) * (SST_BLOCK_SIZE as u64);
        let verify_crc = self.table.inner.opts.verify_block_checksums;

        if let Some(pinned) = fh.pinned_slice(block_off, SST_BLOCK_SIZE)? {
            let (found_kind, val_off, val_len, blob_opt) = {
                let found = search_data_block(pinned.as_slice(), key, verify_crc)
                    .map_err(|m| KvError::CorruptData(format!("SST {}: {m}", sst.sst_id)))?;
                match found {
                    None => (0u8, 0usize, 0usize, None),
                    Some(entry) => match entry.value {
                        RawBlockValue::Inline(_) => (1u8, entry.val_offset, entry.val_len, None),
                        RawBlockValue::Blob(b) => (2u8, 0usize, 0usize, Some(b)),
                        RawBlockValue::Tombstone => (3u8, 0usize, 0usize, None),
                    },
                }
            };
            return Ok(match found_kind {
                1 => LookupOutcome::FoundInline(slice_pinned_inline(pinned, val_off, val_len)),
                2 => LookupOutcome::FoundBlob(blob_opt.unwrap()),
                3 => LookupOutcome::Tombstone,
                _ => LookupOutcome::NotFound,
            });
        }

        let mut buf = [0u8; SST_BLOCK_SIZE];
        let n = fh.read_at(block_off, &mut buf)?;
        if n != SST_BLOCK_SIZE {
            return Err(KvError::CorruptData(format!(
                "Truncated SST {} block {blk_idx}",
                sst.sst_id
            )));
        }
        let found = search_data_block(&buf, key, verify_crc)
            .map_err(|m| KvError::CorruptData(format!("SST {}: {m}", sst.sst_id)))?;
        Ok(match found {
            None => LookupOutcome::NotFound,
            Some(entry) => match entry.value {
                RawBlockValue::Inline(v) => LookupOutcome::FoundInline(KvValue::Owned(v.to_vec())),
                RawBlockValue::Blob(b) => LookupOutcome::FoundBlob(b),
                RawBlockValue::Tombstone => LookupOutcome::Tombstone,
            },
        })
    }

    /// Looks up `key` returning a zero-copy [`KvValue::Pinned`] whenever backed by `Mmap` or
    /// single-block `FileIo` `DataPageCache`.
    #[inline]
    pub fn get_pinned(&self, key: &[u8]) -> Result<Option<KvValue<'_>>, KvError> {
        validate_key(key)?;

        if !self.state.memtable.entries.is_empty()
            && let Some(mv) = self.state.memtable.entries.get(key)
        {
            return match mv {
                MemValue::Inline(v) => Ok(Some(KvValue::Borrowed(v.as_slice()))),
                MemValue::Blob(b) => Ok(Some(pin_or_read_blob(self, *b)?)),
                MemValue::Tombstone => Ok(None),
            };
        }

        for sst in self.state.l0.iter().rev() {
            match self.lookup_sst(sst, key)? {
                LookupOutcome::FoundInline(v) => return Ok(Some(v)),
                LookupOutcome::FoundBlob(b) => {
                    return Ok(Some(pin_or_read_blob(self, b)?));
                }
                LookupOutcome::Tombstone => return Ok(None),
                LookupOutcome::NotFound => continue,
            }
        }

        if !self.state.l1.is_empty() {
            let pp = self.state.l1.partition_point(|s| s.min_key() <= key);
            if pp > 0 {
                match self.lookup_sst(&self.state.l1[pp - 1], key)? {
                    LookupOutcome::FoundInline(v) => return Ok(Some(v)),
                    LookupOutcome::FoundBlob(b) => {
                        return Ok(Some(pin_or_read_blob(self, b)?));
                    }
                    LookupOutcome::Tombstone | LookupOutcome::NotFound => return Ok(None),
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
            && let Some(mv) = self.state.memtable.entries.get(key)
        {
            match mv {
                MemValue::Inline(v) => return Ok(Some(slice_borrowed_range(v.as_slice(), offset, len))),
                MemValue::Blob(b) => *b,
                MemValue::Tombstone => return Ok(None),
            }
        } else {
            let mut found_blob = None;
            for sst in self.state.l0.iter().rev() {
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
            if let Some(b) = found_blob {
                b
            } else if !self.state.l1.is_empty() {
                let pp = self.state.l1.partition_point(|s| s.min_key() <= key);
                if pp == 0 {
                    return Ok(None);
                }
                match self.lookup_sst(&self.state.l1[pp - 1], key)? {
                    LookupOutcome::FoundInline(v) => {
                        return Ok(Some(slice_kv_range(v, offset, len)));
                    }
                    LookupOutcome::FoundBlob(b) => b,
                    LookupOutcome::Tombstone | LookupOutcome::NotFound => return Ok(None),
                }
            } else {
                return Ok(None);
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
            && let Some(mv) = self.state.memtable.entries.get(key)
        {
            return Ok(!matches!(mv, MemValue::Tombstone));
        }
        for sst in self.state.l0.iter().rev() {
            match self.lookup_sst_exists(sst, key)? {
                Some(exists) => return Ok(exists),
                None => continue,
            }
        }
        if !self.state.l1.is_empty() {
            let pp = self.state.l1.partition_point(|s| s.min_key() <= key);
            if pp > 0 {
                return Ok(self.lookup_sst_exists(&self.state.l1[pp - 1], key)?.unwrap_or(false));
            }
        }
        Ok(false)
    }

    fn lookup_sst_exists(&self, sst: &SstMeta, key: &[u8]) -> Result<Option<bool>, KvError> {
        if !sst.may_contain_key(key) {
            return Ok(None);
        }
        let Some(blk_idx) = sst.find_block(key) else {
            return Ok(None);
        };
        let fh = self.dm_session.open_file(sst.inode_id)?;
        let block_off = (blk_idx as u64) * (SST_BLOCK_SIZE as u64);
        let verify_crc = self.table.inner.opts.verify_block_checksums;
        if let Some(pinned) = fh.pinned_slice(block_off, SST_BLOCK_SIZE)? {
            let found = search_data_block(pinned.as_slice(), key, verify_crc)
                .map_err(|m| KvError::CorruptData(format!("SST {}: {m}", sst.sst_id)))?;
            return Ok(found.map(|e| !matches!(e.value, RawBlockValue::Tombstone)));
        }
        let mut buf = [0u8; SST_BLOCK_SIZE];
        let n = fh.read_at(block_off, &mut buf)?;
        if n != SST_BLOCK_SIZE {
            return Err(KvError::CorruptData(format!(
                "Truncated SST {} block {blk_idx}",
                sst.sst_id
            )));
        }
        let found = search_data_block(&buf, key, verify_crc)
            .map_err(|m| KvError::CorruptData(format!("SST {}: {m}", sst.sst_id)))?;
        Ok(found.map(|e| !matches!(e.value, RawBlockValue::Tombstone)))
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

        // Fast path: no active MemTable and at most one non-overlapping SST chain
        // (either L1-only or a single L0 with empty L1) — bypasses K-way merge and
        // invokes `f(key, value)` directly on contiguous `Mmap` or `CachedPage` slices.
        if self.state.memtable.entries.is_empty()
            && (self.state.l0.is_empty() || (self.state.l0.len() == 1 && self.state.l1.is_empty()))
        {
            let slice_ref: &[SstMeta] = if self.state.l0.is_empty() {
                &self.state.l1
            } else {
                &self.state.l0
            };
            return self.for_each_non_overlapping_ssts(slice_ref, start_slice, end, &mut f);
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
            let last_blk = match end {
                Some(e) => sst
                    .fences
                    .partition_point(|fence| fence.as_slice() < e)
                    .saturating_sub(1),
                None => sst.num_blocks as usize - 1,
            };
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

                let (entry_count, offsets_start) = validate_block_header(blk_slice, verify_crc)
                    .map_err(|m| KvError::CorruptData(format!("SST {}: {m}", sst.sst_id)))?;
                let i_start = if is_first_block && !start.is_empty() {
                    is_first_block = false;
                    lower_bound_in_block(blk_slice, offsets_start, entry_count, start)
                        .map_err(|m| KvError::CorruptData(format!("SST {}: {m}", sst.sst_id)))?
                } else {
                    is_first_block = false;
                    0
                };
                let check_end = end.filter(|_| blk_idx == last_blk);

                for idx in i_start..entry_count {
                    let span = decode_block_entry_span(blk_slice, offsets_start, idx)
                        .map_err(|m| KvError::CorruptData(format!("SST {}: {m}", sst.sst_id)))?;
                    let key = &blk_slice[span.key_off..span.key_off + span.key_len];
                    if let Some(e) = check_end
                        && key >= e
                    {
                        return Ok(());
                    }
                    match span.kind {
                        RecordKind::Inline => {
                            let val = &blk_slice[span.val_off..span.val_off + span.val_len];
                            if !f(key, val) {
                                return Ok(());
                            }
                        }
                        RecordKind::BlobRef => {
                            let kv = pin_or_read_blob(self, span.blob.unwrap())?;
                            if !f(key, kv.as_slice()) {
                                return Ok(());
                            }
                        }
                        RecordKind::Tombstone => {}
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
        iter: std::collections::btree_map::Range<'s, Vec<u8>, MemValue>,
        cur: Option<(&'s [u8], &'s MemValue)>,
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
        offsets_start: usize,
        entry_count: usize,
        entry_pos: usize,
        cur_span: Option<BlockEntrySpan>,
        end_bound: Option<Vec<u8>>,
        verify_crc: bool,
    },
}

impl<'s, 't> ZeroCopyCursor<'s, 't> {
    fn new_sst_chain(
        ssts: Vec<&'s SstMeta>,
        handles: Vec<FileReadHandle<'s, 't>>,
        start_bound: &[u8],
        end_bound: Option<Vec<u8>>,
        verify_crc: bool,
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
            offsets_start: 0,
            entry_count: 0,
            entry_pos: 0,
            cur_span: None,
            end_bound,
            verify_crc,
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
            offsets_start,
            entry_count,
            entry_pos,
            cur_span,
            end_bound,
            verify_crc,
        } = self
        else {
            return Ok(());
        };

        let mut start_opt = initial_start.filter(|s| !s.is_empty());
        loop {
            if *sst_idx >= ssts.len() {
                *cur_span = None;
                *cur_block = BlockBacking::Empty;
                return Ok(());
            }
            let sst = ssts[*sst_idx];
            if !*sst_initialized {
                let first_blk = match start_opt {
                    Some(s) => sst.find_first_block_for_lower_bound(s),
                    None => 0,
                };
                let last_blk = match end_bound {
                    Some(e) => sst
                        .fences
                        .partition_point(|f| f.as_slice() < e.as_slice())
                        .saturating_sub(1),
                    None => sst.num_blocks as usize - 1,
                };
                if first_blk > last_blk {
                    *sst_idx += 1;
                    *sst_initialized = false;
                    *mmap_run = None;
                    start_opt = None;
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
            let (cnt, offs) = validate_block_header(blk_bytes, *verify_crc)
                .map_err(|m| KvError::CorruptData(format!("SST {}: {m}", sst.sst_id)))?;
            let start_i = if let Some(s) = start_opt.take() {
                lower_bound_in_block(blk_bytes, offs, cnt, s)
                    .map_err(|m| KvError::CorruptData(format!("SST {}: {m}", sst.sst_id)))?
            } else {
                0
            };
            if start_i >= cnt {
                continue;
            }
            let span = decode_block_entry_span(blk_bytes, offs, start_i)
                .map_err(|m| KvError::CorruptData(format!("SST {}: {m}", sst.sst_id)))?;
            if let Some(end) = end_bound
                && &blk_bytes[span.key_off..span.key_off + span.key_len] >= end.as_slice()
            {
                *sst_idx = ssts.len();
                *cur_span = None;
                *cur_block = BlockBacking::Empty;
                return Ok(());
            }
            *cur_block = backing;
            *offsets_start = offs;
            *entry_count = cnt;
            *entry_pos = start_i;
            *cur_span = Some(span);
            return Ok(());
        }
    }

    #[inline]
    fn current_key(&self) -> Option<&[u8]> {
        match self {
            Self::MemTable { cur, .. } => cur.map(|(k, _)| k),
            Self::SstChain {
                cur_block,
                cur_span,
                ..
            } => cur_span.map(|sp| &cur_block.as_slice()[sp.key_off..sp.key_off + sp.key_len]),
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
                cur_span,
                ..
            } => {
                let Some(sp) = *cur_span else {
                    return Ok(None);
                };
                match sp.kind {
                    RecordKind::Tombstone => Ok(None),
                    RecordKind::Inline => Ok(Some((
                        cur_block.slice_kv(sp.key_off, sp.key_len),
                        cur_block.slice_kv(sp.val_off, sp.val_len),
                    ))),
                    RecordKind::BlobRef => {
                        let blob_val = pin_or_read_blob(session, sp.blob.unwrap())?;
                        Ok(Some((cur_block.slice_kv(sp.key_off, sp.key_len), blob_val)))
                    }
                }
            }
        }
    }

    #[inline]
    fn advance(&mut self) -> Result<(), KvError> {
        match self {
            Self::MemTable { iter, cur } => {
                *cur = iter.next().map(|(k, v)| (k.as_slice(), v));
                Ok(())
            }
            Self::SstChain {
                ssts,
                sst_idx,
                cur_block,
                offsets_start,
                entry_count,
                entry_pos,
                cur_span,
                end_bound,
                ..
            } => {
                *entry_pos += 1;
                if *entry_pos < *entry_count {
                    let blk_bytes = cur_block.as_slice();
                    let sst_id = ssts[*sst_idx].sst_id;
                    let span = decode_block_entry_span(blk_bytes, *offsets_start, *entry_pos)
                        .map_err(|m| KvError::CorruptData(format!("SST {sst_id}: {m}")))?;
                    if let Some(end) = end_bound
                        && &blk_bytes[span.key_off..span.key_off + span.key_len] >= end.as_slice()
                    {
                        *sst_idx = ssts.len();
                        *cur_span = None;
                        *cur_block = BlockBacking::Empty;
                        return Ok(());
                    }
                    *cur_span = Some(span);
                    return Ok(());
                }
                self.init_sst_and_seek(None)
            }
        }
    }
}

/// Zero-copy K-way merged range iterator spanning `MemTable`, `L0`, and `L1` SSTs.
///
/// Entries backed by unencrypted `Mmap` or `FileIo` `DataPageCache` SST blocks or
/// in-memory `MemTable` values are returned as [`KvValue::Pinned`] / [`KvValue::Borrowed`]
/// with zero heap allocation or payload copy.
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

        // Order sources strictly newest -> oldest so lower index always wins ties.
        let mut sources: Vec<ZeroCopyCursor<'s, 't>> =
            Vec::with_capacity(1 + session.state.l0.len() + 1);

        // 1. MemTable
        if !session.state.memtable.entries.is_empty() {
            let mut mem_iter = match (start, &end_vec) {
                (Some(s), Some(e)) => session.state.memtable.entries.range::<[u8], _>((
                    std::ops::Bound::Included(s),
                    std::ops::Bound::Excluded(e.as_slice()),
                )),
                (Some(s), None) => session
                    .state
                    .memtable
                    .entries
                    .range::<[u8], _>((std::ops::Bound::Included(s), std::ops::Bound::Unbounded)),
                (None, Some(e)) => session.state.memtable.entries.range::<[u8], _>((
                    std::ops::Bound::Unbounded,
                    std::ops::Bound::Excluded(e.as_slice()),
                )),
                (None, None) => session.state.memtable.entries.range::<[u8], _>(..),
            };
            let cur = mem_iter.next().map(|(k, v)| (k.as_slice(), v));
            if cur.is_some() {
                sources.push(ZeroCopyCursor::MemTable { iter: mem_iter, cur });
            }
        }

        let verify_crc = session.table.inner.opts.verify_block_checksums;

        // 2. L0 SSTs newest -> oldest
        for sst in session.state.l0.iter().rev() {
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
            )?;
            if cursor.current_key().is_some() {
                sources.push(cursor);
            }
        }

        // 3. L1 non-overlapping SST chain
        if !session.state.l1.is_empty() {
            let first_l1 = if start_slice.is_empty() {
                0
            } else {
                session
                    .state
                    .l1
                    .partition_point(|s| s.max_key() < start_slice)
            };
            let mut l1_ssts = Vec::new();
            let mut l1_handles = Vec::new();
            for sst in &session.state.l1[first_l1..] {
                if !sst_overlaps_range(sst, start_slice, end_vec.as_deref()) {
                    if let Some(ref e) = end_vec
                        && sst.min_key() >= e.as_slice()
                    {
                        break;
                    }
                    continue;
                }
                l1_handles.push(session.dm_session.open_file(sst.inode_id)?);
                l1_ssts.push(sst);
            }
            if !l1_ssts.is_empty() {
                let cursor = ZeroCopyCursor::new_sst_chain(
                    l1_ssts,
                    l1_handles,
                    start_slice,
                    end_vec,
                    verify_crc,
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
