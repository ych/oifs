//! 4 KiB block-aligned Sorted String Table (`OIFSSST1` & `OIFSSST2`) for OIFS KV.
//!
//! Layout of each `.sst` file:
//! ```text
//! +--------------------------------------------------------------+
//! | Data Block 0 (4096 B): sorted entries + offsets/restarts + tr|
//! | Data Block 1 (4096 B)                                        |
//! | ...                                                          |
//! | Data Block N-1 (4096 B)                                      |
//! +--------------------------------------------------------------+
//! | Bloom Filter bytes (bloom_len B)                             |
//! | Sparse Fence Table (fence_len B: block[0..N] first keys+max) |
//! | Footer (64 B): magic, counts, offsets, meta_crc, footer_crc  |
//! +--------------------------------------------------------------+
//! ```
//!
//! - `OIFSSST1` (v1): per-entry `u16` offset table + 8-byte trailer + full uncompressed keys.
//! - `OIFSSST2` (v2): MVCC `(user_key ASC, seq_no DESC)` internal keys + prefix compression
//!   with sparse `u16` restart offsets + 12-byte trailer (`crc32c` stays at `[4092..4096]`).
//!
//! Every data block is exactly 4096 bytes so OIFS [`crate::disk::FileReadHandle::pinned_slice`] can
//! hand out zero-copy `Mmap` or `DataPageCache` slices and binary search in place.

use super::bloom::{BloomFilter, MAX_BLOOM_SERIALIZED_BYTES};
use crate::journal::crc32c;

pub const SST_MAGIC: [u8; 8] = *b"OIFSSST1";
pub const SST_VERSION: u32 = 1;
pub const SST_MAGIC_V2: [u8; 8] = *b"OIFSSST2";
pub const SST_VERSION_V2: u32 = 2;
pub const SST_BLOCK_SIZE: usize = crate::BLOCK_SIZE;
pub const SST_BLOCK_TRAILER_SIZE: usize = 8;
pub const SST_V2_BLOCK_TRAILER_SIZE: usize = oifs_verified_sst::SST_V2_BLOCK_TRAILER_SIZE;
pub const SST_RECORD_HEADER_SIZE: usize = 5;
pub const SST_V2_RECORD_HEADER_SIZE: usize = oifs_verified_sst::SST_V2_RECORD_HEADER_SIZE;
pub const SST_FOOTER_SIZE: usize = 64;
pub const MAX_KEY_BYTES: usize = oifs_verified_sst::MAX_KEY_BYTES;
pub const BLOB_REF_ENCODED_SIZE: usize = 24;
pub const MAX_INLINE_RECORD_BYTES: usize = SST_BLOCK_SIZE - SST_BLOCK_TRAILER_SIZE - 2;
pub const MAX_V2_INLINE_RECORD_BYTES: usize = SST_BLOCK_SIZE - SST_V2_BLOCK_TRAILER_SIZE - 2;
pub const DEFAULT_RESTART_INTERVAL: u16 = 16;

const BLOCK_DATA_AND_OFFSETS_LIMIT: usize = SST_BLOCK_SIZE - SST_BLOCK_TRAILER_SIZE;
const V2_BLOCK_DATA_AND_RESTARTS_LIMIT: usize = SST_BLOCK_SIZE - SST_V2_BLOCK_TRAILER_SIZE;
const MAX_SST_FENCE_BYTES: usize = 128 * 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(kani, derive(kani::Arbitrary))]
pub(crate) enum SstFormat {
    V1,
    V2PrefixMvcc,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(kani, derive(kani::Arbitrary))]
pub(crate) enum SstFooterErr {
    UnsupportedV1Version,
    UnsupportedV2Version,
    InvalidMagic,
    CorruptChecksum,
    EmptyFooter,
    BloomOffsetOverflow,
    BloomOffsetMismatch,
    BloomExceedsBound,
    FenceOffsetOverflow,
    FenceOffsetMismatch,
    FenceExceedsBound,
    MetaLenOverflow,
    MetaLenUsizeOverflow,
    FileSizeOverflow,
    FileSizeMismatch,
}

impl SstFooterErr {
    const fn as_str(self) -> &'static str {
        match self {
            Self::UnsupportedV1Version => "Unsupported SST v1 version",
            Self::UnsupportedV2Version => "Unsupported SST v2 version",
            Self::InvalidMagic => "Invalid SST magic",
            Self::CorruptChecksum => "Corrupt SST footer CRC32C",
            Self::EmptyFooter => "Empty SST footer not allowed",
            Self::BloomOffsetOverflow => "SST bloom offset overflow",
            Self::BloomOffsetMismatch => "SST bloom offset mismatch",
            Self::BloomExceedsBound => "SST bloom filter exceeds sanity bound",
            Self::FenceOffsetOverflow => "SST fence offset overflow",
            Self::FenceOffsetMismatch => "SST fence offset mismatch",
            Self::FenceExceedsBound => "SST fence table exceeds sanity bound",
            Self::MetaLenOverflow => "SST metadata length overflow",
            Self::MetaLenUsizeOverflow => "SST metadata length overflows usize",
            Self::FileSizeOverflow => "SST total file size overflow",
            Self::FileSizeMismatch => "SST file size does not match footer metadata",
        }
    }
}

/// Internal MVCC comparator ordering keys by `(user_key ASC, seq_no DESC)`.
#[inline]
pub(crate) fn cmp_internal_key(
    a_key: &[u8],
    a_seq: u64,
    b_key: &[u8],
    b_seq: u64,
) -> std::cmp::Ordering {
    oifs_verified_sst::cmp_internal_key_ord(a_key, a_seq, b_key, b_seq)
}

#[inline]
fn common_prefix_len(a: &[u8], b: &[u8]) -> usize {
    let limit = a.len().min(b.len());
    let mut n = 0usize;
    while n < limit && a[n] == b[n] {
        n += 1;
    }
    n
}

pub(crate) use oifs_verified_sst::Fence as SstFence;

#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RecordKind {
    Inline = 0,
    BlobRef = 1,
    Tombstone = 2,
}

impl RecordKind {
    #[inline]
    fn from_u8(b: u8) -> Result<Self, &'static str> {
        match b {
            0 => Ok(Self::Inline),
            1 => Ok(Self::BlobRef),
            2 => Ok(Self::Tombstone),
            _ => Err("Unknown SST record kind"),
        }
    }
}

/// Pointer stored inline in an SST entry when a value is separated into `blobs/b_<id>`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct BlobRef {
    pub(crate) blob_id: u64,
    pub(crate) blob_inode_id: u64,
    pub(crate) value_len: u64,
}

impl BlobRef {
    #[inline]
    pub(crate) fn encode(self) -> [u8; BLOB_REF_ENCODED_SIZE] {
        let mut out = [0u8; BLOB_REF_ENCODED_SIZE];
        out[0..8].copy_from_slice(&self.blob_id.to_le_bytes());
        out[8..16].copy_from_slice(&self.blob_inode_id.to_le_bytes());
        out[16..24].copy_from_slice(&self.value_len.to_le_bytes());
        out
    }

    #[inline]
    pub(crate) fn decode(bytes: &[u8]) -> Option<Self> {
        if bytes.len() != BLOB_REF_ENCODED_SIZE {
            return None;
        }
        Some(Self {
            blob_id: u64::from_le_bytes(bytes[0..8].try_into().ok()?),
            blob_inode_id: u64::from_le_bytes(bytes[8..16].try_into().ok()?),
            value_len: u64::from_le_bytes(bytes[16..24].try_into().ok()?),
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RawBlockValue<'a> {
    Inline(&'a [u8]),
    Blob(BlobRef),
    Tombstone,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct RawBlockEntry<'a> {
    pub(crate) key: &'a [u8],
    pub(crate) value: RawBlockValue<'a>,
    /// Byte offset of inline value payload relative to the start of the 4 KiB block.
    pub(crate) val_offset: usize,
    /// Byte length of inline value payload (0 for non-inline).
    pub(crate) val_len: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum DecodedBlockValue {
    Inline(Vec<u8>),
    Blob(BlobRef),
    Tombstone,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DecodedBlockEntry {
    pub(crate) key: Vec<u8>,
    pub(crate) seq_no: u64,
    pub(crate) value: DecodedBlockValue,
    /// Byte offset of inline value payload relative to the start of the 4 KiB block.
    pub(crate) val_offset: usize,
    /// Byte length of inline value payload (0 for non-inline).
    pub(crate) val_len: usize,
    /// If `Some(off)`, the full uncompressed key resides verbatim at `block[off..off+key.len()]`
    /// (`shared_len == 0` restart point or V1 entry) and is zero-copy sliceable.
    pub(crate) inline_key_offset: Option<usize>,
}

pub(crate) struct BuiltSst {
    pub(crate) format: SstFormat,
    pub(crate) bytes: Vec<u8>,
    pub(crate) num_blocks: u32,
    pub(crate) entry_count: u64,
    pub(crate) max_seq: u64,
    pub(crate) fences: Vec<SstFence>,
    pub(crate) max_key: Vec<u8>,
    pub(crate) bloom: BloomFilter,
}

/// Builds a 4 KiB block-aligned SST from sorted entries (`OIFSSST1` or `OIFSSST2`).
pub(crate) struct SstBuilder {
    format: SstFormat,
    bloom_bits_per_key: usize,
    prefix_compression: bool,
    restart_interval: u16,
    data_blocks: Vec<u8>,
    cur_block: [u8; SST_BLOCK_SIZE],
    cur_cursor: usize,
    cur_offsets: Vec<u16>,
    cur_restarts: Vec<u16>,
    cur_entry_in_block: u16,
    cur_prev_key: Vec<u8>,
    fences: Vec<SstFence>,
    all_keys: Vec<Vec<u8>>,
    last_key: Option<Vec<u8>>,
    last_seq: u64,
    max_seq: u64,
    entry_count: u64,
}

impl SstBuilder {
    #[allow(dead_code)]
    pub(crate) fn new(bloom_bits_per_key: usize) -> Self {
        Self::with_options(SstFormat::V1, bloom_bits_per_key, false, 1)
    }

    pub(crate) fn new_v2(
        bloom_bits_per_key: usize,
        enable_prefix_compression: bool,
        restart_interval: u16,
    ) -> Self {
        let effective_interval = if enable_prefix_compression {
            restart_interval.max(1)
        } else {
            1
        };
        Self::with_options(
            SstFormat::V2PrefixMvcc,
            bloom_bits_per_key,
            enable_prefix_compression,
            effective_interval,
        )
    }

    fn with_options(
        format: SstFormat,
        bloom_bits_per_key: usize,
        prefix_compression: bool,
        restart_interval: u16,
    ) -> Self {
        Self {
            format,
            bloom_bits_per_key,
            prefix_compression,
            restart_interval: restart_interval.max(1),
            data_blocks: Vec::new(),
            cur_block: [0u8; SST_BLOCK_SIZE],
            cur_cursor: 0,
            cur_offsets: Vec::with_capacity(64),
            cur_restarts: Vec::with_capacity(16),
            cur_entry_in_block: 0,
            cur_prev_key: Vec::new(),
            fences: Vec::new(),
            all_keys: Vec::new(),
            last_key: None,
            last_seq: 0,
            max_seq: 0,
            entry_count: 0,
        }
    }

    #[inline]
    pub(crate) fn is_empty(&self) -> bool {
        self.entry_count == 0
    }

    #[inline]
    pub(crate) fn estimated_size(&self) -> usize {
        let trailer_entries = match self.format {
            SstFormat::V1 => self.cur_offsets.len() * 2,
            SstFormat::V2PrefixMvcc => self.cur_restarts.len() * 2,
        };
        self.data_blocks.len() + self.cur_cursor + trailer_entries
    }

    /// Appends a sorted `(key, value)` entry with `seq_no = 0`.
    #[allow(dead_code)]
    pub(crate) fn add(&mut self, key: &[u8], value: RawBlockValue<'_>) -> Result<(), &'static str> {
        self.add_versioned(key, 0, value)
    }

    /// Appends an entry sorted strictly ascending by `(user_key ASC, seq_no DESC)`.
    pub(crate) fn add_versioned(
        &mut self,
        key: &[u8],
        seq_no: u64,
        value: RawBlockValue<'_>,
    ) -> Result<(), &'static str> {
        if key.len() > MAX_KEY_BYTES {
            return Err("KV key exceeds MAX_KEY_BYTES");
        }
        match self.format {
            SstFormat::V1 => {
                if let Some(prev) = &self.last_key
                    && prev.as_slice() >= key
                {
                    return Err("SST v1 keys must be strictly ascending");
                }
            }
            SstFormat::V2PrefixMvcc => {
                if let Some(prev) = &self.last_key
                    && cmp_internal_key(prev.as_slice(), self.last_seq, key, seq_no)
                        != std::cmp::Ordering::Less
                {
                    return Err("SST v2 internal keys must be strictly ascending");
                }
            }
        }

        let (kind, encoded_blob, val_slice): (u8, [u8; BLOB_REF_ENCODED_SIZE], &[u8]) =
            match value {
                RawBlockValue::Inline(v) => (RecordKind::Inline as u8, [0u8; 24], v),
                RawBlockValue::Blob(b) => {
                    let enc = b.encode();
                    (RecordKind::BlobRef as u8, enc, &[])
                }
                RawBlockValue::Tombstone => (RecordKind::Tombstone as u8, [0u8; 24], &[]),
            };
        let payload_bytes: &[u8] = match value {
            RawBlockValue::Inline(_) => val_slice,
            RawBlockValue::Blob(_) => &encoded_blob,
            RawBlockValue::Tombstone => &[],
        };

        let same_user_key = self.last_key.as_deref() == Some(key);

        match self.format {
            SstFormat::V1 => {
                let record_bytes = SST_RECORD_HEADER_SIZE
                    .checked_add(key.len())
                    .and_then(|s| s.checked_add(payload_bytes.len()))
                    .ok_or("SST record size overflow")?;
                if record_bytes > MAX_INLINE_RECORD_BYTES {
                    return Err("SST inline record exceeds single 4 KiB block limit");
                }
                let used_with_new = self.cur_cursor
                    + record_bytes
                    + (self.cur_offsets.len() + 1) * std::mem::size_of::<u16>();
                if used_with_new > BLOCK_DATA_AND_OFFSETS_LIMIT {
                    self.seal_current_block();
                }
                if self.cur_offsets.is_empty() {
                    self.fences.push(SstFence {
                        user_key: key.to_vec(),
                        seq_no: 0,
                        continues_prev_key: false,
                    });
                }
                let rec_off = self.cur_cursor;
                self.cur_block[rec_off] = kind;
                self.cur_block[rec_off + 1..rec_off + 3]
                    .copy_from_slice(&(key.len() as u16).to_le_bytes());
                self.cur_block[rec_off + 3..rec_off + 5]
                    .copy_from_slice(&(payload_bytes.len() as u16).to_le_bytes());
                let key_start = rec_off + SST_RECORD_HEADER_SIZE;
                self.cur_block[key_start..key_start + key.len()].copy_from_slice(key);
                let val_start = key_start + key.len();
                if !payload_bytes.is_empty() {
                    self.cur_block[val_start..val_start + payload_bytes.len()]
                        .copy_from_slice(payload_bytes);
                }
                self.cur_cursor = val_start + payload_bytes.len();
                self.cur_offsets.push(rec_off as u16);
            }
            SstFormat::V2PrefixMvcc => {
                let unshared_record_bytes = SST_V2_RECORD_HEADER_SIZE
                    .checked_add(key.len())
                    .and_then(|s| s.checked_add(payload_bytes.len()))
                    .ok_or("SST v2 record size overflow")?;
                if unshared_record_bytes > MAX_V2_INLINE_RECORD_BYTES {
                    return Err("SST v2 inline record exceeds single 4 KiB block limit");
                }

                let mut is_restart = !self.prefix_compression
                    || self.cur_entry_in_block.is_multiple_of(self.restart_interval);
                let mut shared_len = if is_restart {
                    0usize
                } else {
                    common_prefix_len(&self.cur_prev_key, key)
                };
                let mut unshared_len = key.len() - shared_len;
                let mut rec_bytes = SST_V2_RECORD_HEADER_SIZE + unshared_len + payload_bytes.len();
                let mut restarts_len =
                    (self.cur_restarts.len() + usize::from(is_restart)) * std::mem::size_of::<u16>();

                if self.cur_cursor + rec_bytes + restarts_len > V2_BLOCK_DATA_AND_RESTARTS_LIMIT {
                    self.seal_current_block();
                    // First entry of the new block MUST be a full-key restart point.
                    is_restart = true;
                    shared_len = 0;
                    unshared_len = key.len();
                    rec_bytes = unshared_record_bytes;
                    restarts_len = std::mem::size_of::<u16>();
                    debug_assert!(
                        self.cur_cursor + rec_bytes + restarts_len
                            <= V2_BLOCK_DATA_AND_RESTARTS_LIMIT
                    );
                }

                if self.cur_entry_in_block == 0 {
                    self.fences.push(SstFence {
                        user_key: key.to_vec(),
                        seq_no,
                        continues_prev_key: same_user_key,
                    });
                }

                let rec_off = self.cur_cursor;
                if is_restart {
                    self.cur_restarts.push(rec_off as u16);
                }
                self.cur_block[rec_off] = kind;
                self.cur_block[rec_off + 1..rec_off + 9].copy_from_slice(&seq_no.to_le_bytes());
                self.cur_block[rec_off + 9..rec_off + 11]
                    .copy_from_slice(&(shared_len as u16).to_le_bytes());
                self.cur_block[rec_off + 11..rec_off + 13]
                    .copy_from_slice(&(unshared_len as u16).to_le_bytes());
                self.cur_block[rec_off + 13..rec_off + 15]
                    .copy_from_slice(&(payload_bytes.len() as u16).to_le_bytes());
                let key_start = rec_off + SST_V2_RECORD_HEADER_SIZE;
                if unshared_len > 0 {
                    self.cur_block[key_start..key_start + unshared_len]
                        .copy_from_slice(&key[shared_len..]);
                }
                let val_start = key_start + unshared_len;
                if !payload_bytes.is_empty() {
                    self.cur_block[val_start..val_start + payload_bytes.len()]
                        .copy_from_slice(payload_bytes);
                }
                self.cur_cursor = val_start + payload_bytes.len();
                self.cur_entry_in_block += 1;
                self.cur_prev_key.clear();
                self.cur_prev_key.extend_from_slice(key);
            }
        }

        if !same_user_key {
            self.all_keys.push(key.to_vec());
        }
        self.last_key = Some(key.to_vec());
        self.last_seq = seq_no;
        if seq_no > self.max_seq {
            self.max_seq = seq_no;
        }
        self.entry_count += 1;
        Ok(())
    }

    fn seal_current_block(&mut self) {
        match self.format {
            SstFormat::V1 => {
                if self.cur_offsets.is_empty() {
                    return;
                }
                let count = self.cur_offsets.len();
                let offsets_start = BLOCK_DATA_AND_OFFSETS_LIMIT - count * 2;
                debug_assert!(self.cur_cursor <= offsets_start);
                self.cur_block[self.cur_cursor..offsets_start].fill(0);
                for (i, &off) in self.cur_offsets.iter().enumerate() {
                    let slot = offsets_start + i * 2;
                    self.cur_block[slot..slot + 2].copy_from_slice(&off.to_le_bytes());
                }
                self.cur_block[BLOCK_DATA_AND_OFFSETS_LIMIT..BLOCK_DATA_AND_OFFSETS_LIMIT + 2]
                    .copy_from_slice(&(count as u16).to_le_bytes());
                self.cur_block
                    [BLOCK_DATA_AND_OFFSETS_LIMIT + 2..BLOCK_DATA_AND_OFFSETS_LIMIT + 4]
                    .copy_from_slice(&0u16.to_le_bytes());
                let crc = crc32c(&self.cur_block[..SST_BLOCK_SIZE - 4]);
                self.cur_block[SST_BLOCK_SIZE - 4..SST_BLOCK_SIZE]
                    .copy_from_slice(&crc.to_le_bytes());

                self.data_blocks.extend_from_slice(&self.cur_block);
                self.cur_cursor = 0;
                self.cur_offsets.clear();
            }
            SstFormat::V2PrefixMvcc => {
                if self.cur_entry_in_block == 0 {
                    return;
                }
                let restarts_start = self.write_v2_restarts_and_trailer();
                self.cur_block[self.cur_cursor..restarts_start].fill(0);
                let crc = crc32c(&self.cur_block[..SST_BLOCK_SIZE - 4]);
                self.cur_block[SST_BLOCK_SIZE - 4..SST_BLOCK_SIZE]
                    .copy_from_slice(&crc.to_le_bytes());

                self.data_blocks.extend_from_slice(&self.cur_block);
                self.cur_cursor = 0;
                self.cur_restarts.clear();
                self.cur_entry_in_block = 0;
                self.cur_prev_key.clear();
            }
        }
    }

    fn write_v2_restarts_and_trailer(&mut self) -> usize {
        let num_restarts = self.cur_restarts.len();
        let restarts_start = V2_BLOCK_DATA_AND_RESTARTS_LIMIT - num_restarts * 2;
        debug_assert!(self.cur_cursor <= restarts_start);
        for (i, &off) in self.cur_restarts.iter().enumerate() {
            let slot = restarts_start + i * 2;
            self.cur_block[slot..slot + 2].copy_from_slice(&off.to_le_bytes());
        }
        self.cur_block[V2_BLOCK_DATA_AND_RESTARTS_LIMIT..V2_BLOCK_DATA_AND_RESTARTS_LIMIT + 2]
            .copy_from_slice(&self.cur_entry_in_block.to_le_bytes());
        self.cur_block[V2_BLOCK_DATA_AND_RESTARTS_LIMIT + 2..V2_BLOCK_DATA_AND_RESTARTS_LIMIT + 4]
            .copy_from_slice(&(num_restarts as u16).to_le_bytes());
        self.cur_block[V2_BLOCK_DATA_AND_RESTARTS_LIMIT + 4..V2_BLOCK_DATA_AND_RESTARTS_LIMIT + 6]
            .copy_from_slice(&self.restart_interval.to_le_bytes());
        self.cur_block[V2_BLOCK_DATA_AND_RESTARTS_LIMIT + 6..V2_BLOCK_DATA_AND_RESTARTS_LIMIT + 8]
            .copy_from_slice(&1u16.to_le_bytes());
        restarts_start
    }

    /// Finalizes the SST byte image, sparse fence table, Bloom filter, and 64-byte footer.
    pub(crate) fn finish(mut self) -> Result<BuiltSst, &'static str> {
        if self.entry_count == 0 {
            return Err("Cannot build empty SST");
        }
        self.seal_current_block();
        let max_key = self.last_key.take().ok_or("Missing max_key")?;
        let num_blocks = u32::try_from(self.data_blocks.len() / SST_BLOCK_SIZE)
            .map_err(|_| "SST block count overflow")?;
        if num_blocks as usize != self.fences.len() {
            return Err("SST fence count mismatch");
        }

        let bloom = BloomFilter::build(
            self.all_keys.iter().map(Vec::as_slice),
            self.all_keys.len(),
            self.bloom_bits_per_key,
        );

        let bloom_offset = self.data_blocks.len() as u64;
        let mut bytes = self.data_blocks;
        bloom.encode(&mut bytes);
        let bloom_len = u32::try_from(bytes.len() as u64 - bloom_offset)
            .map_err(|_| "Bloom filter size overflow")?;

        let fence_offset = bytes.len() as u64;
        bytes.extend_from_slice(&num_blocks.to_le_bytes());
        match self.format {
            SstFormat::V1 => {
                for f in &self.fences {
                    bytes.extend_from_slice(&(f.user_key.len() as u16).to_le_bytes());
                    bytes.extend_from_slice(&f.user_key);
                }
                bytes.extend_from_slice(&(max_key.len() as u16).to_le_bytes());
                bytes.extend_from_slice(&max_key);
            }
            SstFormat::V2PrefixMvcc => {
                for f in &self.fences {
                    bytes.extend_from_slice(&(f.user_key.len() as u16).to_le_bytes());
                    bytes.extend_from_slice(&f.user_key);
                    bytes.extend_from_slice(&f.seq_no.to_le_bytes());
                    bytes.push(u8::from(f.continues_prev_key));
                }
                bytes.extend_from_slice(&(max_key.len() as u16).to_le_bytes());
                bytes.extend_from_slice(&max_key);
            }
        }
        let fence_len = u32::try_from(bytes.len() as u64 - fence_offset)
            .map_err(|_| "Fence table size overflow")?;

        let meta_crc32c = crc32c(&bytes[bloom_offset as usize..]);

        let mut footer = [0u8; SST_FOOTER_SIZE];
        match self.format {
            SstFormat::V1 => {
                footer[0..8].copy_from_slice(&SST_MAGIC);
                footer[8..12].copy_from_slice(&SST_VERSION.to_le_bytes());
            }
            SstFormat::V2PrefixMvcc => {
                footer[0..8].copy_from_slice(&SST_MAGIC_V2);
                footer[8..12].copy_from_slice(&SST_VERSION_V2.to_le_bytes());
                footer[52..60].copy_from_slice(&self.max_seq.to_le_bytes());
            }
        }
        footer[12..16].copy_from_slice(&num_blocks.to_le_bytes());
        footer[16..24].copy_from_slice(&self.entry_count.to_le_bytes());
        footer[24..32].copy_from_slice(&bloom_offset.to_le_bytes());
        footer[32..36].copy_from_slice(&bloom_len.to_le_bytes());
        footer[36..44].copy_from_slice(&fence_offset.to_le_bytes());
        footer[44..48].copy_from_slice(&fence_len.to_le_bytes());
        footer[48..52].copy_from_slice(&meta_crc32c.to_le_bytes());
        let footer_crc32c = crc32c(&footer[0..60]);
        footer[60..64].copy_from_slice(&footer_crc32c.to_le_bytes());
        bytes.extend_from_slice(&footer);

        Ok(BuiltSst {
            format: self.format,
            bytes,
            num_blocks,
            entry_count: self.entry_count,
            max_seq: self.max_seq,
            fences: self.fences,
            max_key,
            bloom,
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(kani, derive(kani::Arbitrary))]
pub(crate) struct SstFooter {
    pub(crate) format: SstFormat,
    pub(crate) num_blocks: u32,
    pub(crate) entry_count: u64,
    pub(crate) max_seq: u64,
    pub(crate) bloom_offset: u64,
    pub(crate) bloom_len: u32,
    pub(crate) fence_offset: u64,
    pub(crate) fence_len: u32,
    pub(crate) meta_crc32c: u32,
}

impl SstFooter {
    #[cfg_attr(
        kani,
        kani::ensures(|res: &Result<Self, SstFooterErr>| match *res {
            Ok(f) => {
                f.num_blocks > 0
                    && f.entry_count > 0
                    && (f.bloom_len as usize) <= MAX_BLOOM_SERIALIZED_BYTES
                    && (f.fence_len as usize) <= MAX_SST_FENCE_BYTES
                    && (f.num_blocks as u64).checked_mul(SST_BLOCK_SIZE as u64)
                        == Some(f.bloom_offset)
                    && f.bloom_offset.checked_add(f.bloom_len as u64) == Some(f.fence_offset)
                    && f.fence_offset
                        .checked_add(f.fence_len as u64)
                        .and_then(|x| x.checked_add(SST_FOOTER_SIZE as u64))
                        == Some(file_size)
            }
            Err(_) => true,
        })
    )]
    pub(crate) fn decode_raw(
        footer: &[u8; SST_FOOTER_SIZE],
        file_size: u64,
    ) -> Result<Self, SstFooterErr> {
        let magic = &footer[0..8];
        let version = u32::from_le_bytes(footer[8..12].try_into().unwrap());
        let format = if magic == SST_MAGIC {
            if version != SST_VERSION {
                return Err(SstFooterErr::UnsupportedV1Version);
            }
            SstFormat::V1
        } else if magic == SST_MAGIC_V2 {
            if version != SST_VERSION_V2 {
                return Err(SstFooterErr::UnsupportedV2Version);
            }
            SstFormat::V2PrefixMvcc
        } else {
            return Err(SstFooterErr::InvalidMagic);
        };

        let expected_crc = u32::from_le_bytes(footer[60..64].try_into().unwrap());
        if crc32c(&footer[0..60]) != expected_crc {
            return Err(SstFooterErr::CorruptChecksum);
        }

        let num_blocks = u32::from_le_bytes(footer[12..16].try_into().unwrap());
        let entry_count = u64::from_le_bytes(footer[16..24].try_into().unwrap());
        let bloom_offset = u64::from_le_bytes(footer[24..32].try_into().unwrap());
        let bloom_len = u32::from_le_bytes(footer[32..36].try_into().unwrap());
        let fence_offset = u64::from_le_bytes(footer[36..44].try_into().unwrap());
        let fence_len = u32::from_le_bytes(footer[44..48].try_into().unwrap());
        let meta_crc32c = u32::from_le_bytes(footer[48..52].try_into().unwrap());
        let max_seq = match format {
            SstFormat::V1 => 0,
            SstFormat::V2PrefixMvcc => u64::from_le_bytes(footer[52..60].try_into().unwrap()),
        };

        if num_blocks == 0 || entry_count == 0 {
            return Err(SstFooterErr::EmptyFooter);
        }
        let expected_bloom_off = (num_blocks as u64)
            .checked_mul(SST_BLOCK_SIZE as u64)
            .ok_or(SstFooterErr::BloomOffsetOverflow)?;
        if bloom_offset != expected_bloom_off {
            return Err(SstFooterErr::BloomOffsetMismatch);
        }
        if (bloom_len as usize) > MAX_BLOOM_SERIALIZED_BYTES {
            return Err(SstFooterErr::BloomExceedsBound);
        }
        let expected_fence_off = bloom_offset
            .checked_add(bloom_len as u64)
            .ok_or(SstFooterErr::FenceOffsetOverflow)?;
        if fence_offset != expected_fence_off {
            return Err(SstFooterErr::FenceOffsetMismatch);
        }
        if (fence_len as usize) > MAX_SST_FENCE_BYTES {
            return Err(SstFooterErr::FenceExceedsBound);
        }
        let total_meta_u32 = bloom_len
            .checked_add(fence_len)
            .ok_or(SstFooterErr::MetaLenOverflow)?;
        if usize::try_from(total_meta_u32).is_err() {
            return Err(SstFooterErr::MetaLenUsizeOverflow);
        }
        let expected_file_size = fence_offset
            .checked_add(fence_len as u64)
            .and_then(|x| x.checked_add(SST_FOOTER_SIZE as u64))
            .ok_or(SstFooterErr::FileSizeOverflow)?;
        if expected_file_size != file_size {
            return Err(SstFooterErr::FileSizeMismatch);
        }

        Ok(Self {
            format,
            num_blocks,
            entry_count,
            max_seq,
            bloom_offset,
            bloom_len,
            fence_offset,
            fence_len,
            meta_crc32c,
        })
    }

    pub(crate) fn decode(footer: &[u8; SST_FOOTER_SIZE], file_size: u64) -> Result<Self, &'static str> {
        Self::decode_raw(footer, file_size).map_err(SstFooterErr::as_str)
    }

    #[inline]
    pub(crate) fn meta_len(&self) -> usize {
        (self.bloom_len as usize).saturating_add(self.fence_len as usize)
    }
}

/// Verifies the footer CRC32C, metadata (Bloom + fence) CRC32C, and every 4 KiB data block's
/// CRC32C trailer across a complete SST (`OIFSSST1` / `OIFSSST2`) image.
///
/// Returns the number of verified 4 KiB data blocks on success.
pub(crate) fn verify_sst_all_blocks_crc(bytes: &[u8]) -> Result<u64, String> {
    if bytes.len() < SST_FOOTER_SIZE {
        return Err(format!(
            "Truncated SST file ({} bytes < {} footer bytes)",
            bytes.len(),
            SST_FOOTER_SIZE
        ));
    }
    let footer_off = bytes.len() - SST_FOOTER_SIZE;
    let footer_arr: &[u8; SST_FOOTER_SIZE] = bytes[footer_off..]
        .try_into()
        .map_err(|_| "Invalid SST footer slice")?;
    let footer = SstFooter::decode(footer_arr, bytes.len() as u64).map_err(|s| s.to_string())?;

    let meta_start = footer.bloom_offset as usize;
    let meta_end = meta_start.saturating_add(footer.meta_len());
    if meta_end != footer_off {
        return Err("SST metadata region does not end at footer offset".to_string());
    }
    if crc32c(&bytes[meta_start..meta_end]) != footer.meta_crc32c {
        return Err("Corrupt SST metadata CRC32C".to_string());
    }

    for blk_idx in 0..footer.num_blocks as usize {
        let start = blk_idx * SST_BLOCK_SIZE;
        let end = start + SST_BLOCK_SIZE;
        if end > meta_start {
            return Err(format!("SST data block {blk_idx} extends past metadata offset"));
        }
        let blk = &bytes[start..end];
        let expected = u32::from_le_bytes(blk[SST_BLOCK_SIZE - 4..SST_BLOCK_SIZE].try_into().unwrap());
        let actual = crc32c(&blk[..SST_BLOCK_SIZE - 4]);
        if actual != expected {
            return Err(format!(
                "SST data block {blk_idx} CRC32C mismatch (expected 0x{expected:08x}, got 0x{actual:08x})"
            ));
        }
    }

    Ok(footer.num_blocks as u64)
}

/// In-memory metadata handle for an immutable on-disk SST file.
///
/// Only holds sparse fence pointers (one entry per 4 KiB block) and an optional
/// Bloom filter, keeping RAM overhead < 1% of indexed key volume.
#[derive(Debug, Clone)]
pub(crate) struct SstMeta {
    pub(crate) format: SstFormat,
    pub(crate) sst_id: u64,
    pub(crate) inode_id: u64,
    pub(crate) file_size: u64,
    pub(crate) num_blocks: u32,
    pub(crate) entry_count: u64,
    pub(crate) max_seq: u64,
    pub(crate) fences: Vec<SstFence>,
    pub(crate) max_key: Vec<u8>,
    pub(crate) bloom: BloomFilter,
}

impl SstMeta {
    pub(crate) fn from_built(sst_id: u64, inode_id: u64, built: BuiltSst) -> Self {
        Self {
            format: built.format,
            sst_id,
            inode_id,
            file_size: built.bytes.len() as u64,
            num_blocks: built.num_blocks,
            entry_count: built.entry_count,
            max_seq: built.max_seq,
            fences: built.fences,
            max_key: built.max_key,
            bloom: built.bloom,
        }
    }

    pub(crate) fn decode_meta(
        sst_id: u64,
        inode_id: u64,
        file_size: u64,
        footer: &SstFooter,
        meta_bytes: &[u8],
    ) -> Result<Self, &'static str> {
        if meta_bytes.len() != footer.meta_len() {
            return Err("SST metadata byte length mismatch");
        }
        if crc32c(meta_bytes) != footer.meta_crc32c {
            return Err("Corrupt SST metadata CRC32C");
        }
        let bloom_end = footer.bloom_len as usize;
        let bloom = BloomFilter::decode(&meta_bytes[..bloom_end])?;
        let fence_bytes = &meta_bytes[bloom_end..];
        if fence_bytes.len() < 4 {
            return Err("Truncated SST fence table");
        }
        let count = u32::from_le_bytes(fence_bytes[0..4].try_into().unwrap());
        if count != footer.num_blocks {
            return Err("SST fence count != num_blocks");
        }
        let mut cur = 4usize;
        let mut fences: Vec<SstFence> = Vec::with_capacity((count as usize).min(16_384));
        for i in 0..count as usize {
            if cur + 2 > fence_bytes.len() {
                return Err("Truncated fence key length");
            }
            let klen = u16::from_le_bytes(fence_bytes[cur..cur + 2].try_into().unwrap()) as usize;
            cur += 2;
            if klen > MAX_KEY_BYTES || cur + klen > fence_bytes.len() {
                return Err("Corrupt or truncated fence key");
            }
            let user_key = fence_bytes[cur..cur + klen].to_vec();
            cur += klen;

            let (seq_no, continues_prev_key) = match footer.format {
                SstFormat::V1 => (0u64, false),
                SstFormat::V2PrefixMvcc => {
                    if cur + 9 > fence_bytes.len() {
                        return Err("Truncated SST v2 fence metadata");
                    }
                    let seq = u64::from_le_bytes(fence_bytes[cur..cur + 8].try_into().unwrap());
                    let cont = fence_bytes[cur + 8];
                    if cont > 1 {
                        return Err("Invalid SST v2 fence continuation flag");
                    }
                    cur += 9;
                    (seq, cont == 1)
                }
            };

            if i > 0 {
                let prev = &fences[i - 1];
                let ok = match footer.format {
                    SstFormat::V1 => prev.user_key.as_slice() < user_key.as_slice(),
                    SstFormat::V2PrefixMvcc => {
                        cmp_internal_key(&prev.user_key, prev.seq_no, &user_key, seq_no)
                            == std::cmp::Ordering::Less
                    }
                };
                if !ok {
                    return Err("SST fence keys are not strictly ascending");
                }
            }
            fences.push(SstFence {
                user_key,
                seq_no,
                continues_prev_key,
            });
        }
        if cur + 2 > fence_bytes.len() {
            return Err("Truncated SST max_key length");
        }
        let max_len = u16::from_le_bytes(fence_bytes[cur..cur + 2].try_into().unwrap()) as usize;
        cur += 2;
        if max_len > MAX_KEY_BYTES || cur + max_len != fence_bytes.len() {
            return Err("Corrupt or truncated SST max_key");
        }
        let max_key = fence_bytes[cur..cur + max_len].to_vec();
        if let Some(last_fence) = fences.last()
            && last_fence.user_key.as_slice() > max_key.as_slice()
        {
            return Err("SST last fence exceeds max_key");
        }

        Ok(Self {
            format: footer.format,
            sst_id,
            inode_id,
            file_size,
            num_blocks: footer.num_blocks,
            entry_count: footer.entry_count,
            max_seq: footer.max_seq,
            fences,
            max_key,
            bloom,
        })
    }

    #[inline]
    pub(crate) fn min_key(&self) -> &[u8] {
        self.fences
            .first()
            .map(|f| f.user_key.as_slice())
            .unwrap_or(&[])
    }

    #[inline]
    pub(crate) fn max_key(&self) -> &[u8] {
        &self.max_key
    }

    /// Fast key-range + Bloom filter negative-lookup short-circuit.
    #[inline]
    pub(crate) fn may_contain_key(&self, key: &[u8]) -> bool {
        if self.fences.is_empty() {
            return false;
        }
        key >= self.min_key() && key <= self.max_key.as_slice() && self.bloom.may_contain(key)
    }

    /// Returns the 0-based 4 KiB block index that could contain `key` (latest version),
    /// or `None` if outside range.
    #[inline]
    pub(crate) fn find_block(&self, key: &[u8]) -> Option<usize> {
        if self.fences.is_empty() || key < self.min_key() || key > self.max_key.as_slice() {
            return None;
        }
        let pp = self
            .fences
            .partition_point(|f| f.user_key.as_slice() <= key);
        if pp == 0 {
            None
        } else {
            Some(pp - 1)
        }
    }

    /// Returns the inclusive block index range `[start_blk..=end_blk]` that could
    /// contain `(key, <= read_seq)` in MVCC `(user_key ASC, seq_no DESC)` order.
    #[inline]
    pub(crate) fn find_block_mvcc(&self, key: &[u8], read_seq: u64) -> Option<(usize, usize)> {
        if self.format == SstFormat::V1 {
            let b = self.find_block(key)?;
            return Some((b, b));
        }
        oifs_verified_sst::find_block_mvcc(&self.fences, &self.max_key, key, read_seq)
    }

    /// Returns the first block index whose entries may intersect `user_key >= start`.
    #[inline]
    pub(crate) fn find_first_block_for_lower_bound(&self, start: &[u8]) -> usize {
        if start.is_empty() {
            return 0;
        }
        let pp = self
            .fences
            .partition_point(|f| f.user_key.as_slice() < start);
        pp.saturating_sub(1)
    }

    /// Returns the last block index (inclusive) whose entries may intersect `user_key < end`
    /// (or `num_blocks - 1` if `end` is `None`).
    #[inline]
    pub(crate) fn find_last_block_before_end(&self, end: Option<&[u8]>) -> usize {
        let max_blk = self.num_blocks.saturating_sub(1) as usize;
        match end {
            None => max_blk,
            Some(e) => {
                let pp = self.fences.partition_point(|f| f.user_key.as_slice() < e);
                pp.saturating_sub(1).min(max_blk)
            }
        }
    }
}

/// Validates a 4 KiB SST data block trailer and returns `(entry_count, offsets_start)`.
#[inline]
pub(crate) fn validate_block_header(
    block: &[u8],
    verify_crc: bool,
) -> Result<(usize, usize), &'static str> {
    if block.len() != SST_BLOCK_SIZE {
        return Err("Invalid SST data block size");
    }
    if verify_crc {
        let stored_crc = u32::from_le_bytes(block[SST_BLOCK_SIZE - 4..SST_BLOCK_SIZE].try_into().unwrap());
        if crc32c(&block[..SST_BLOCK_SIZE - 4]) != stored_crc {
            return Err("Corrupt SST data block CRC32C");
        }
    }
    let entry_count = u16::from_le_bytes(
        block[BLOCK_DATA_AND_OFFSETS_LIMIT..BLOCK_DATA_AND_OFFSETS_LIMIT + 2]
            .try_into()
            .unwrap(),
    ) as usize;
    if entry_count == 0 {
        return Err("SST data block has zero entries");
    }
    let offsets_bytes = entry_count * 2;
    let offsets_start = BLOCK_DATA_AND_OFFSETS_LIMIT
        .checked_sub(offsets_bytes)
        .ok_or("SST entry_count exceeds block capacity")?;
    if offsets_start < SST_RECORD_HEADER_SIZE {
        return Err("SST offset table overlaps records");
    }
    Ok((entry_count, offsets_start))
}

/// Lifetime-free byte span descriptor for a decoded entry inside a 4 KiB SST block.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct BlockEntrySpan {
    pub(crate) kind: RecordKind,
    pub(crate) key_off: usize,
    pub(crate) key_len: usize,
    pub(crate) val_off: usize,
    pub(crate) val_len: usize,
    pub(crate) blob: Option<BlobRef>,
}

/// Decodes entry `idx`'s validated byte spans from a 4 KiB SST data block without borrowing `block`.
#[inline]
pub(crate) fn decode_block_entry_span(
    block: &[u8],
    offsets_start: usize,
    idx: usize,
) -> Result<BlockEntrySpan, &'static str> {
    let slot_off = offsets_start + idx * 2;
    if slot_off + 2 > BLOCK_DATA_AND_OFFSETS_LIMIT {
        return Err("SST offset index out of bounds");
    }
    let rec_off = u16::from_le_bytes([block[slot_off], block[slot_off + 1]]) as usize;
    let header_end = rec_off
        .checked_add(SST_RECORD_HEADER_SIZE)
        .ok_or("SST record header overflow")?;
    if header_end > offsets_start {
        return Err("SST record header out of bounds");
    }
    let kind = RecordKind::from_u8(block[rec_off])?;
    let key_len = u16::from_le_bytes([block[rec_off + 1], block[rec_off + 2]]) as usize;
    let val_len = u16::from_le_bytes([block[rec_off + 3], block[rec_off + 4]]) as usize;
    if key_len > MAX_KEY_BYTES {
        return Err("SST record key exceeds MAX_KEY_BYTES");
    }
    let key_end = header_end
        .checked_add(key_len)
        .ok_or("SST record key end overflow")?;
    let val_end = key_end
        .checked_add(val_len)
        .ok_or("SST record value end overflow")?;
    if val_end > offsets_start {
        return Err("SST record payload overlaps offset table");
    }

    match kind {
        RecordKind::Inline => Ok(BlockEntrySpan {
            kind,
            key_off: header_end,
            key_len,
            val_off: key_end,
            val_len,
            blob: None,
        }),
        RecordKind::BlobRef => {
            let blob = BlobRef::decode(&block[key_end..val_end]).ok_or("Corrupt BlobRef payload")?;
            Ok(BlockEntrySpan {
                kind,
                key_off: header_end,
                key_len,
                val_off: 0,
                val_len: 0,
                blob: Some(blob),
            })
        }
        RecordKind::Tombstone => {
            if val_len != 0 {
                return Err("Tombstone record must have zero val_len");
            }
            Ok(BlockEntrySpan {
                kind,
                key_off: header_end,
                key_len,
                val_off: 0,
                val_len: 0,
                blob: None,
            })
        }
    }
}

/// Decodes entry `idx` from a validated 4 KiB SST data block with full bounds checking.
#[inline]
pub(crate) fn decode_block_entry_at(
    block: &[u8],
    offsets_start: usize,
    idx: usize,
) -> Result<RawBlockEntry<'_>, &'static str> {
    let span = decode_block_entry_span(block, offsets_start, idx)?;
    let key = &block[span.key_off..span.key_off + span.key_len];
    match span.kind {
        RecordKind::Inline => Ok(RawBlockEntry {
            key,
            value: RawBlockValue::Inline(&block[span.val_off..span.val_off + span.val_len]),
            val_offset: span.val_off,
            val_len: span.val_len,
        }),
        RecordKind::BlobRef => Ok(RawBlockEntry {
            key,
            value: RawBlockValue::Blob(span.blob.unwrap()),
            val_offset: 0,
            val_len: 0,
        }),
        RecordKind::Tombstone => Ok(RawBlockEntry {
            key,
            value: RawBlockValue::Tombstone,
            val_offset: 0,
            val_len: 0,
        }),
    }
}

/// Binary searches a validated 4 KiB SST data block returning the smallest index whose key
/// is `>= target` (or `entry_count` if all keys in the block are strictly less than `target`).
#[inline]
pub(crate) fn lower_bound_in_block(
    block: &[u8],
    offsets_start: usize,
    entry_count: usize,
    target: &[u8],
) -> Result<usize, &'static str> {
    if target.is_empty() {
        return Ok(0);
    }
    let mut lo = 0usize;
    let mut hi = entry_count;
    while lo < hi {
        let mid = lo + (hi - lo) / 2;
        let span = decode_block_entry_span(block, offsets_start, mid)?;
        if &block[span.key_off..span.key_off + span.key_len] < target {
            lo = mid + 1;
        } else {
            hi = mid;
        }
    }
    Ok(lo)
}

/// Binary searches a 4 KiB SST data block for `key` using its `u16` offset table.
#[inline]
pub(crate) fn search_data_block<'a>(
    block: &'a [u8],
    key: &[u8],
    verify_crc: bool,
) -> Result<Option<RawBlockEntry<'a>>, &'static str> {
    let (entry_count, offsets_start) = validate_block_header(block, verify_crc)?;
    let mut lo = 0usize;
    let mut hi = entry_count;
    while lo < hi {
        let mid = lo + (hi - lo) / 2;
        let entry = decode_block_entry_at(block, offsets_start, mid)?;
        match entry.key.cmp(key) {
            std::cmp::Ordering::Less => lo = mid + 1,
            std::cmp::Ordering::Greater => hi = mid,
            std::cmp::Ordering::Equal => return Ok(Some(entry)),
        }
    }
    Ok(None)
}

/// Decodes all entries in a 4 KiB V1 SST data block in ascending key order.
#[allow(dead_code)]
pub(crate) fn decode_all_block_entries<'a>(
    block: &'a [u8],
    verify_crc: bool,
) -> Result<Vec<RawBlockEntry<'a>>, &'static str> {
    let (entry_count, offsets_start) = validate_block_header(block, verify_crc)?;
    let mut out = Vec::with_capacity(entry_count);
    let mut prev_key: Option<&[u8]> = None;
    for i in 0..entry_count {
        let entry = decode_block_entry_at(block, offsets_start, i)?;
        if let Some(prev) = prev_key
            && prev >= entry.key
        {
            return Err("SST block entries are not strictly sorted");
        }
        prev_key = Some(entry.key);
        out.push(entry);
    }
    Ok(out)
}

/// Validates an `OIFSSST2` data block trailer against `expected_len` and returns
/// `(entry_count, num_restarts, restart_interval, restarts_start)`.
#[inline]
fn validate_v2_block_header_with_size(
    block: &[u8],
    expected_len: usize,
    verify_crc: bool,
) -> Result<(usize, usize, usize, usize), &'static str> {
    if block.len() != expected_len || expected_len <= SST_V2_BLOCK_TRAILER_SIZE {
        return Err("Invalid SST v2 data block size");
    }
    if verify_crc {
        let stored_crc =
            u32::from_le_bytes(block[expected_len - 4..expected_len].try_into().unwrap());
        if crc32c(&block[..expected_len - 4]) != stored_crc {
            return Err("Corrupt SST v2 data block CRC32C");
        }
    }
    oifs_verified_sst::validate_v2_block_header_with_size(block, expected_len).map_err(|code| {
        match code {
            1 => "Invalid SST v2 data block size",
            2 => "Invalid zero count in SST v2 block trailer",
            3 => "Unsupported SST v2 block flags",
            4 => "SST v2 num_restarts exceeds entry_count",
            5 => "SST v2 restart array exceeds block capacity",
            6 => "SST v2 restart array overlaps records",
            _ => "SST v2 entry_count exceeds block record capacity",
        }
    })
}

/// Validates a 4 KiB `OIFSSST2` data block trailer and returns
/// `(entry_count, num_restarts, restart_interval, restarts_start)`.
#[inline]
pub(crate) fn validate_v2_block_header(
    block: &[u8],
    verify_crc: bool,
) -> Result<(usize, usize, usize, usize), &'static str> {
    validate_v2_block_header_with_size(block, SST_BLOCK_SIZE, verify_crc)
}

struct V2RecordHeader {
    kind: RecordKind,
    seq_no: u64,
    shared_len: usize,
    key_off: usize,
    key_end: usize,
    val_end: usize,
}

#[inline]
fn decode_v2_record_header(
    block: &[u8],
    off: usize,
    limit: usize,
) -> Result<V2RecordHeader, &'static str> {
    let (shared_len, _unshared_len, key_off, key_end, val_end) =
        oifs_verified_sst::decode_v2_record_header_bounds(block, off, limit).map_err(|code| {
            match code {
                1 => "SST v2 record header overflow",
                2 => "SST v2 record header out of bounds",
                3 => "SST v2 key exceeds MAX_KEY_BYTES",
                4 => "SST v2 unshared key end overflow",
                5 => "SST v2 value end overflow",
                _ => "SST v2 record payload overlaps restart table",
            }
        })?;
    let kind = RecordKind::from_u8(block[off])?;
    let seq_no = u64::from_le_bytes(block[off + 1..off + 9].try_into().unwrap());
    Ok(V2RecordHeader {
        kind,
        seq_no,
        shared_len,
        key_off,
        key_end,
        val_end,
    })
}

#[inline]
fn build_decoded_v2_entry(
    block: &[u8],
    hdr: &V2RecordHeader,
    key: Vec<u8>,
) -> Result<DecodedBlockEntry, &'static str> {
    let inline_key_offset = if hdr.shared_len == 0 {
        Some(hdr.key_off)
    } else {
        None
    };
    let val_off = hdr.key_end;
    let val_len = hdr.val_end - val_off;
    match hdr.kind {
        RecordKind::Inline => Ok(DecodedBlockEntry {
            key,
            seq_no: hdr.seq_no,
            value: DecodedBlockValue::Inline(block[val_off..hdr.val_end].to_vec()),
            val_offset: val_off,
            val_len,
            inline_key_offset,
        }),
        RecordKind::BlobRef => {
            let blob = BlobRef::decode(&block[val_off..hdr.val_end])
                .ok_or("Corrupt SST v2 BlobRef payload")?;
            Ok(DecodedBlockEntry {
                key,
                seq_no: hdr.seq_no,
                value: DecodedBlockValue::Blob(blob),
                val_offset: 0,
                val_len: 0,
                inline_key_offset,
            })
        }
        RecordKind::Tombstone => {
            if val_len != 0 {
                return Err("SST v2 tombstone must have zero val_len");
            }
            Ok(DecodedBlockEntry {
                key,
                seq_no: hdr.seq_no,
                value: DecodedBlockValue::Tombstone,
                val_offset: 0,
                val_len: 0,
                inline_key_offset,
            })
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct V2SearchHit {
    kind: RecordKind,
    seq_no: u64,
    shared_len: usize,
    key_off: usize,
    val_off: usize,
    val_len: usize,
    blob: Option<BlobRef>,
}

fn search_v2_block_inner<const KEY_CAP: usize>(
    block: &[u8],
    expected_len: usize,
    key: &[u8],
    read_seq: u64,
    verify_crc: bool,
) -> Result<Option<V2SearchHit>, &'static str> {
    let (entry_count, num_restarts, restart_interval, restarts_start) =
        validate_v2_block_header_with_size(block, expected_len, verify_crc)?;

    // Binary search over restart points (`shared_len == 0` full keys).
    let mut lo = 0usize;
    let mut hi = num_restarts;
    while lo < hi {
        let mid = lo + (hi - lo) / 2;
        let slot = restarts_start + mid * 2;
        let rec_off = u16::from_le_bytes([block[slot], block[slot + 1]]) as usize;
        let hdr = decode_v2_record_header(block, rec_off, restarts_start)?;
        if hdr.shared_len != 0 {
            return Err("SST v2 restart point has non-zero shared_len");
        }
        let rkey = &block[hdr.key_off..hdr.key_end];
        if cmp_internal_key(rkey, hdr.seq_no, key, read_seq) != std::cmp::Ordering::Greater {
            lo = mid + 1;
        } else {
            hi = mid;
        }
    }

    let r_start = lo.saturating_sub(1);
    let slot = restarts_start + r_start * 2;
    let mut cur = u16::from_le_bytes([block[slot], block[slot + 1]]) as usize;
    let start_entry_idx = r_start.saturating_mul(restart_interval);
    if start_entry_idx >= entry_count {
        return Err("SST v2 restart index exceeds entry_count");
    }

    let mut cur_key = [0u8; KEY_CAP];
    let mut cur_key_len = 0usize;
    for _ in start_entry_idx..entry_count {
        let hdr = decode_v2_record_header(block, cur, restarts_start)?;
        if hdr.shared_len > cur_key_len {
            return Err("SST v2 shared_len exceeds previous key length");
        }
        let unshared = &block[hdr.key_off..hdr.key_end];
        let total_len = hdr.shared_len + unshared.len();
        if total_len > KEY_CAP {
            return Err("SST v2 key exceeds buffer capacity");
        }
        cur_key[hdr.shared_len..total_len].copy_from_slice(unshared);
        cur_key_len = total_len;

        match cur_key[..cur_key_len].cmp(key) {
            std::cmp::Ordering::Less => {}
            std::cmp::Ordering::Equal => {
                if hdr.seq_no <= read_seq {
                    let val_off = hdr.key_end;
                    let val_len = hdr.val_end - val_off;
                    let blob = match hdr.kind {
                        RecordKind::Inline => None,
                        RecordKind::BlobRef => Some(
                            BlobRef::decode(&block[val_off..hdr.val_end])
                                .ok_or("Corrupt SST v2 BlobRef payload")?,
                        ),
                        RecordKind::Tombstone => {
                            if val_len != 0 {
                                return Err("SST v2 tombstone must have zero val_len");
                            }
                            None
                        }
                    };
                    return Ok(Some(V2SearchHit {
                        kind: hdr.kind,
                        seq_no: hdr.seq_no,
                        shared_len: hdr.shared_len,
                        key_off: hdr.key_off,
                        val_off,
                        val_len,
                        blob,
                    }));
                }
            }
            std::cmp::Ordering::Greater => return Ok(None),
        }
        cur = hdr.val_end;
    }

    Ok(None)
}

/// Binary searches an `OIFSSST2` block over its sparse restart array and linearly scans
/// within the matching restart bucket to locate the newest visible version of `key`
/// with `seq_no <= read_seq`.
pub(crate) fn search_data_block_v2(
    block: &[u8],
    key: &[u8],
    read_seq: u64,
    verify_crc: bool,
) -> Result<Option<DecodedBlockEntry>, &'static str> {
    let Some(hit) =
        search_v2_block_inner::<MAX_KEY_BYTES>(block, SST_BLOCK_SIZE, key, read_seq, verify_crc)?
    else {
        return Ok(None);
    };
    let inline_key_offset = if hit.shared_len == 0 {
        Some(hit.key_off)
    } else {
        None
    };
    let value = match hit.kind {
        RecordKind::Inline => DecodedBlockValue::Inline(block[hit.val_off..hit.val_off + hit.val_len].to_vec()),
        RecordKind::BlobRef => DecodedBlockValue::Blob(hit.blob.ok_or("Missing BlobRef")?),
        RecordKind::Tombstone => DecodedBlockValue::Tombstone,
    };
    Ok(Some(DecodedBlockEntry {
        key: key.to_vec(),
        seq_no: hit.seq_no,
        value,
        val_offset: if hit.kind == RecordKind::Inline {
            hit.val_off
        } else {
            0
        },
        val_len: if hit.kind == RecordKind::Inline {
            hit.val_len
        } else {
            0
        },
        inline_key_offset,
    }))
}

/// Decodes all entries in a validated 4 KiB `OIFSSST2` block in ascending
/// `(user_key ASC, seq_no DESC)` internal-key order.
pub(crate) fn decode_all_block_entries_v2(
    block: &[u8],
    verify_crc: bool,
) -> Result<Vec<DecodedBlockEntry>, &'static str> {
    let (entry_count, num_restarts, restart_interval, restarts_start) =
        validate_v2_block_header(block, verify_crc)?;
    let mut out = Vec::with_capacity(entry_count.min(512));
    let mut cur = 0usize;
    let mut prev_key: Vec<u8> = Vec::new();
    let mut prev_seq = 0u64;

    for idx in 0..entry_count {
        if idx.is_multiple_of(restart_interval) {
            let r_idx = idx / restart_interval;
            if r_idx >= num_restarts {
                return Err("SST v2 missing restart offset");
            }
            let slot = restarts_start + r_idx * 2;
            let expected_off = u16::from_le_bytes([block[slot], block[slot + 1]]) as usize;
            if cur != expected_off {
                return Err("SST v2 restart offset mismatch");
            }
        }
        let hdr = decode_v2_record_header(block, cur, restarts_start)?;
        if idx.is_multiple_of(restart_interval) && hdr.shared_len != 0 {
            return Err("SST v2 restart entry must have shared_len == 0");
        }
        if hdr.shared_len > prev_key.len() {
            return Err("SST v2 shared_len exceeds previous key length");
        }
        let mut key = Vec::with_capacity(hdr.shared_len + (hdr.key_end - hdr.key_off));
        key.extend_from_slice(&prev_key[..hdr.shared_len]);
        key.extend_from_slice(&block[hdr.key_off..hdr.key_end]);

        if idx > 0
            && cmp_internal_key(&prev_key, prev_seq, &key, hdr.seq_no) != std::cmp::Ordering::Less
        {
            return Err("SST v2 block entries are not strictly sorted");
        }

        let seq_no = hdr.seq_no;
        let next_cur = hdr.val_end;
        let entry = build_decoded_v2_entry(block, &hdr, key.clone())?;
        prev_key = key;
        prev_seq = seq_no;
        out.push(entry);
        cur = next_cur;
    }

    Ok(out)
}

/// Format-dispatched point lookup inside a 4 KiB SST block.
pub(crate) fn search_data_block_versioned(
    block: &[u8],
    format: SstFormat,
    key: &[u8],
    read_seq: u64,
    verify_crc: bool,
) -> Result<Option<DecodedBlockEntry>, &'static str> {
    match format {
        SstFormat::V1 => {
            let found = search_data_block(block, key, verify_crc)?;
            Ok(found.map(|e| {
                let value = match e.value {
                    RawBlockValue::Inline(v) => DecodedBlockValue::Inline(v.to_vec()),
                    RawBlockValue::Blob(b) => DecodedBlockValue::Blob(b),
                    RawBlockValue::Tombstone => DecodedBlockValue::Tombstone,
                };
                // Compute full key offset within `block` by pointer arithmetic.
                let key_off = e.key.as_ptr() as usize - block.as_ptr() as usize;
                DecodedBlockEntry {
                    key: e.key.to_vec(),
                    seq_no: 0,
                    value,
                    val_offset: e.val_offset,
                    val_len: e.val_len,
                    inline_key_offset: Some(key_off),
                }
            }))
        }
        SstFormat::V2PrefixMvcc => search_data_block_v2(block, key, read_seq, verify_crc),
    }
}

/// Format-dispatched full-block entry decoder.
pub(crate) fn decode_all_block_entries_versioned(
    block: &[u8],
    format: SstFormat,
    verify_crc: bool,
) -> Result<Vec<DecodedBlockEntry>, &'static str> {
    match format {
        SstFormat::V1 => {
            let entries = decode_all_block_entries(block, verify_crc)?;
            let base = block.as_ptr() as usize;
            Ok(entries
                .into_iter()
                .map(|e| {
                    let value = match e.value {
                        RawBlockValue::Inline(v) => DecodedBlockValue::Inline(v.to_vec()),
                        RawBlockValue::Blob(b) => DecodedBlockValue::Blob(b),
                        RawBlockValue::Tombstone => DecodedBlockValue::Tombstone,
                    };
                    let key_off = e.key.as_ptr() as usize - base;
                    DecodedBlockEntry {
                        key: e.key.to_vec(),
                        seq_no: 0,
                        value,
                        val_offset: e.val_offset,
                        val_len: e.val_len,
                        inline_key_offset: Some(key_off),
                    }
                })
                .collect())
        }
        SstFormat::V2PrefixMvcc => decode_all_block_entries_v2(block, verify_crc),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_sst_multi_block_build_decode_and_binary_search() {
        let mut builder = SstBuilder::new(10);
        let n = 400u32;
        for i in 0..n {
            let k = format!("key:{i:06}").into_bytes();
            let v = format!("value-payload-{i:06}-{}", "x".repeat(48)).into_bytes();
            match i % 5 {
                0 => builder.add(&k, RawBlockValue::Inline(&v)).unwrap(),
                1 => builder
                    .add(
                        &k,
                        RawBlockValue::Blob(BlobRef {
                            blob_id: i as u64 + 1,
                            blob_inode_id: i as u64 + 100,
                            value_len: 8192,
                        }),
                    )
                    .unwrap(),
                2 => builder.add(&k, RawBlockValue::Tombstone).unwrap(),
                _ => builder.add(&k, RawBlockValue::Inline(&v)).unwrap(),
            }
        }

        let built = builder.finish().unwrap();
        assert!(built.num_blocks >= 5);
        assert_eq!(built.entry_count, n as u64);

        let f_start = built.bytes.len() - SST_FOOTER_SIZE;
        let footer_arr: &[u8; SST_FOOTER_SIZE] = built.bytes[f_start..].try_into().unwrap();
        let footer = SstFooter::decode(footer_arr, built.bytes.len() as u64).unwrap();
        let meta = SstMeta::decode_meta(
            1,
            42,
            built.bytes.len() as u64,
            &footer,
            &built.bytes[footer.bloom_offset as usize..f_start],
        )
        .unwrap();

        for i in 0..n {
            let k = format!("key:{i:06}").into_bytes();
            assert!(meta.may_contain_key(&k));
            let blk = meta.find_block(&k).unwrap();
            let block_slice = &built.bytes[blk * SST_BLOCK_SIZE..(blk + 1) * SST_BLOCK_SIZE];
            let found = search_data_block(block_slice, &k, true).unwrap().unwrap();
            assert_eq!(found.key, k.as_slice());
            match i % 5 {
                1 => assert_eq!(
                    found.value,
                    RawBlockValue::Blob(BlobRef {
                        blob_id: i as u64 + 1,
                        blob_inode_id: i as u64 + 100,
                        value_len: 8192,
                    })
                ),
                2 => assert_eq!(found.value, RawBlockValue::Tombstone),
                _ => {
                    let expected = format!("value-payload-{i:06}-{}", "x".repeat(48)).into_bytes();
                    assert_eq!(found.value, RawBlockValue::Inline(&expected));
                    assert_eq!(
                        &block_slice[found.val_offset..found.val_offset + found.val_len],
                        expected.as_slice()
                    );
                }
            }
        }

        // Absent keys before min, between gaps, and after max.
        assert_eq!(meta.find_block(b"aaa"), None);
        assert_eq!(meta.find_block(b"zzz"), None);
        let blk = meta.find_block(b"key:000010z").unwrap();
        let block_slice = &built.bytes[blk * SST_BLOCK_SIZE..(blk + 1) * SST_BLOCK_SIZE];
        assert!(search_data_block(block_slice, b"key:000010z", true).unwrap().is_none());
    }

    #[test]
    fn test_sst_block_crc_corruption_detected() {
        let mut builder = SstBuilder::new(10);
        builder.add(b"alpha", RawBlockValue::Inline(b"one")).unwrap();
        builder.add(b"beta", RawBlockValue::Inline(b"two")).unwrap();
        let mut built = builder.finish().unwrap();
        built.bytes[6] ^= 0xFF;
        assert!(search_data_block(&built.bytes[..SST_BLOCK_SIZE], b"alpha", true).is_err());
    }

    #[test]
    fn test_lower_bound_in_block_and_span_decode() {
        let mut builder = SstBuilder::new(10);
        builder.add(b"b", RawBlockValue::Inline(b"vb")).unwrap();
        builder.add(b"d", RawBlockValue::Inline(b"vd")).unwrap();
        builder.add(b"f", RawBlockValue::Tombstone).unwrap();
        builder
            .add(
                b"h",
                RawBlockValue::Blob(BlobRef {
                    blob_id: 9,
                    blob_inode_id: 42,
                    value_len: 8192,
                }),
            )
            .unwrap();
        let built = builder.finish().unwrap();
        let blk = &built.bytes[..SST_BLOCK_SIZE];
        let (cnt, offs) = validate_block_header(blk, true).unwrap();
        assert_eq!(cnt, 4);

        assert_eq!(lower_bound_in_block(blk, offs, cnt, b"").unwrap(), 0);
        assert_eq!(lower_bound_in_block(blk, offs, cnt, b"a").unwrap(), 0);
        assert_eq!(lower_bound_in_block(blk, offs, cnt, b"b").unwrap(), 0);
        assert_eq!(lower_bound_in_block(blk, offs, cnt, b"c").unwrap(), 1);
        assert_eq!(lower_bound_in_block(blk, offs, cnt, b"d").unwrap(), 1);
        assert_eq!(lower_bound_in_block(blk, offs, cnt, b"g").unwrap(), 3);
        assert_eq!(lower_bound_in_block(blk, offs, cnt, b"h").unwrap(), 3);
        assert_eq!(lower_bound_in_block(blk, offs, cnt, b"z").unwrap(), 4);

        let sp0 = decode_block_entry_span(blk, offs, 0).unwrap();
        assert_eq!(&blk[sp0.key_off..sp0.key_off + sp0.key_len], b"b");
        assert_eq!(&blk[sp0.val_off..sp0.val_off + sp0.val_len], b"vb");

        let sp2 = decode_block_entry_span(blk, offs, 2).unwrap();
        assert_eq!(sp2.kind, RecordKind::Tombstone);

        let sp3 = decode_block_entry_span(blk, offs, 3).unwrap();
        assert_eq!(sp3.kind, RecordKind::BlobRef);
        assert_eq!(sp3.blob.unwrap().blob_id, 9);
    }

    #[test]
    fn test_w2_sst_footer_rejects_oversized_bloom_len() {
        let num_blocks = 1u32;
        let bloom_offset = SST_BLOCK_SIZE as u64;
        let oversized_bloom_len = (super::super::bloom::MAX_BLOOM_SERIALIZED_BYTES + 1) as u32;
        let fence_offset = bloom_offset + oversized_bloom_len as u64;
        let fence_len = 8u32;
        let total_size = fence_offset + fence_len as u64 + SST_FOOTER_SIZE as u64;

        let mut footer = [0u8; SST_FOOTER_SIZE];
        footer[0..8].copy_from_slice(&SST_MAGIC);
        footer[8..12].copy_from_slice(&SST_VERSION.to_le_bytes());
        footer[12..16].copy_from_slice(&num_blocks.to_le_bytes());
        footer[16..24].copy_from_slice(&1u64.to_le_bytes());
        footer[24..32].copy_from_slice(&bloom_offset.to_le_bytes());
        footer[32..36].copy_from_slice(&oversized_bloom_len.to_le_bytes());
        footer[36..44].copy_from_slice(&fence_offset.to_le_bytes());
        footer[44..48].copy_from_slice(&fence_len.to_le_bytes());
        let crc = crc32c(&footer[0..60]);
        footer[60..64].copy_from_slice(&crc.to_le_bytes());

        let err = SstFooter::decode(&footer, total_size).unwrap_err();
        assert!(err.contains("bloom"), "unexpected error: {err}");
    }

    #[test]
    fn test_sst_v2_prefix_compression_restarts_and_mvcc() {
        let mut builder = SstBuilder::new_v2(10, true, 4);
        // Same prefix keys + multiple MVCC versions of same key sorted (user_key ASC, seq_no DESC)
        for i in 0..120u32 {
            let k = format!("tenant/default/table/orders/row:{i:06}").into_bytes();
            if i == 50 {
                builder
                    .add_versioned(&k, 30, RawBlockValue::Inline(b"v30"))
                    .unwrap();
                builder
                    .add_versioned(&k, 20, RawBlockValue::Tombstone)
                    .unwrap();
                builder
                    .add_versioned(&k, 10, RawBlockValue::Inline(b"v10"))
                    .unwrap();
            } else {
                let v = format!("payload-{i:06}").into_bytes();
                builder
                    .add_versioned(&k, (i as u64) + 1, RawBlockValue::Inline(&v))
                    .unwrap();
            }
        }
        let built = builder.finish().unwrap();
        assert_eq!(built.format, SstFormat::V2PrefixMvcc);
        assert_eq!(built.entry_count, 122);
        assert_eq!(built.max_seq, 120);

        let f_start = built.bytes.len() - SST_FOOTER_SIZE;
        let footer_arr: &[u8; SST_FOOTER_SIZE] = built.bytes[f_start..].try_into().unwrap();
        let footer = SstFooter::decode(footer_arr, built.bytes.len() as u64).unwrap();
        assert_eq!(footer.format, SstFormat::V2PrefixMvcc);
        assert_eq!(footer.max_seq, 120);
        let meta = SstMeta::decode_meta(
            7,
            77,
            built.bytes.len() as u64,
            &footer,
            &built.bytes[footer.bloom_offset as usize..f_start],
        )
        .unwrap();

        let k50 = b"tenant/default/table/orders/row:000050";
        let blk = meta.find_block_mvcc(k50, 15).unwrap();
        let mut found_15 = None;
        for b in blk.0..=blk.1 {
            let slice = &built.bytes[b * SST_BLOCK_SIZE..(b + 1) * SST_BLOCK_SIZE];
            if let Some(e) = search_data_block_v2(slice, k50, 15, true).unwrap() {
                found_15 = Some(e);
                break;
            }
        }
        let e15 = found_15.unwrap();
        assert_eq!(e15.seq_no, 10);
        assert_eq!(e15.value, DecodedBlockValue::Inline(b"v10".to_vec()));

        let blk20 = meta.find_block_mvcc(k50, 25).unwrap();
        let mut found_25 = None;
        for b in blk20.0..=blk20.1 {
            let slice = &built.bytes[b * SST_BLOCK_SIZE..(b + 1) * SST_BLOCK_SIZE];
            if let Some(e) = search_data_block_v2(slice, k50, 25, true).unwrap() {
                found_25 = Some(e);
                break;
            }
        }
        let e25 = found_25.unwrap();
        assert_eq!(e25.seq_no, 20);
        assert_eq!(e25.value, DecodedBlockValue::Tombstone);

        // Decode every block and verify full entry preservation
        let mut decoded_total = 0usize;
        for b in 0..meta.num_blocks as usize {
            let slice = &built.bytes[b * SST_BLOCK_SIZE..(b + 1) * SST_BLOCK_SIZE];
            let entries =
                decode_all_block_entries_versioned(slice, meta.format, true).unwrap();
            decoded_total += entries.len();
        }
        assert_eq!(decoded_total, 122);
    }

    #[test]
    fn test_find_block_mvcc_multi_block_same_key_bounds() {
        let mut builder = SstBuilder::new_v2(10, true, 4);
        let key = b"aaa/hot-key";
        let payload = vec![b'x'; 200];
        // Write enough MVCC versions of the smallest key to span at least 2 full 4 KiB blocks.
        let total_versions: u64 = 60;
        for i in 0..total_versions {
            let seq = (total_versions - i) * 10; // 600, 590, ..., 10
            builder
                .add_versioned(key, seq, RawBlockValue::Inline(&payload))
                .unwrap();
        }
        let built = builder.finish().unwrap();
        let f_start = built.bytes.len() - SST_FOOTER_SIZE;
        let footer_arr: &[u8; SST_FOOTER_SIZE] = built.bytes[f_start..].try_into().unwrap();
        let footer = SstFooter::decode(footer_arr, built.bytes.len() as u64).unwrap();
        let meta = SstMeta::decode_meta(
            9,
            99,
            built.bytes.len() as u64,
            &footer,
            &built.bytes[footer.bloom_offset as usize..f_start],
        )
        .unwrap();
        assert!(
            meta.fences.len() >= 2 && meta.fences[1].user_key.as_slice() == key,
            "expected same key to span >= 2 blocks, got {} fences",
            meta.fences.len()
        );
        let f0_seq = meta.fences[0].seq_no;
        let f1_seq = meta.fences[1].seq_no;
        assert!(f0_seq > f1_seq);

        // `pp == 0` (`read_seq > fences[0].seq_no`): only block 0 needs to be scanned.
        assert_eq!(meta.find_block_mvcc(key, f0_seq + 1), Some((0, 0)));
        let b0 = &built.bytes[0..SST_BLOCK_SIZE];
        let hit0 = search_data_block_v2(b0, key, f0_seq + 1, true)
            .unwrap()
            .unwrap();
        assert_eq!(hit0.seq_no, f0_seq);

        // Between block 0's tail and block 1's fence (`read_seq == f1_seq + 5`):
        // searches `[0..=1]` and finds block 1's fence version.
        assert_eq!(meta.find_block_mvcc(key, f1_seq + 5), Some((0, 1)));
        let mut found = None;
        for b in 0..=1 {
            let slice = &built.bytes[b * SST_BLOCK_SIZE..(b + 1) * SST_BLOCK_SIZE];
            if let Some(e) = search_data_block_v2(slice, key, f1_seq + 5, true).unwrap() {
                found = Some(e);
                break;
            }
        }
        assert_eq!(found.unwrap().seq_no, f1_seq);

        // Smaller than all versions: returns a bounded range and finds `None`.
        let (s, e) = meta.find_block_mvcc(key, 5).unwrap();
        assert!(s <= e && e < meta.fences.len());
        for b in s..=e {
            let slice = &built.bytes[b * SST_BLOCK_SIZE..(b + 1) * SST_BLOCK_SIZE];
            assert!(search_data_block_v2(slice, key, 5, true).unwrap().is_none());
        }
    }

    fn decode_v2_test_oracle(
        built: &BuiltSst,
        meta: &SstMeta,
    ) -> Vec<DecodedBlockEntry> {
        let mut all = Vec::new();
        for b in 0..meta.num_blocks as usize {
            let slice = &built.bytes[b * SST_BLOCK_SIZE..(b + 1) * SST_BLOCK_SIZE];
            let entries = decode_all_block_entries_versioned(slice, meta.format, true).unwrap();
            all.extend(entries);
        }
        all
    }

    fn oracle_mvcc_lookup<'a>(
        all: &'a [DecodedBlockEntry],
        key: &[u8],
        read_seq: u64,
    ) -> Option<&'a DecodedBlockEntry> {
        all.iter()
            .filter(|e| e.key.as_slice() == key && e.seq_no <= read_seq)
            .max_by_key(|e| e.seq_no)
    }

    fn reseal_v2_crc(blk: &mut [u8]) {
        let n = blk.len();
        let crc = crc32c(&blk[..n - 4]);
        blk[n - 4..n].copy_from_slice(&crc.to_le_bytes());
    }

    #[test]
    fn test_find_block_mvcc_differential_oracle_mixed_keys_and_versions() {
        let mut builder = SstBuilder::new_v2(10, true, 4);
        let payload = vec![b'p'; 240];

        // Minimum key spanning >= 3 blocks (`seq_no`: 1500 down to 20 step 20).
        for i in 0..75u64 {
            let seq = (75 - i) * 20;
            let val = match i % 3 {
                0 => RawBlockValue::Inline(&payload),
                1 => RawBlockValue::Tombstone,
                _ => RawBlockValue::Blob(BlobRef {
                    blob_id: 100 + i,
                    blob_inode_id: 200 + i,
                    value_len: 4096 + i,
                }),
            };
            builder.add_versioned(b"a/min", seq, val).unwrap();
        }

        // Middle single-version keys + a middle hot key spanning >= 2 blocks.
        for i in 0..13u64 {
            let k = format!("m/a{i:03}");
            builder
                .add_versioned(k.as_bytes(), 500 + i, RawBlockValue::Inline(b"mid-low"))
                .unwrap();
        }
        for i in 0..45u64 {
            let seq = (45 - i) * 20;
            let val = if i % 4 == 0 {
                RawBlockValue::Tombstone
            } else {
                RawBlockValue::Inline(&payload)
            };
            builder.add_versioned(b"m/hot", seq, val).unwrap();
        }
        for i in 13..26u64 {
            let k = format!("m/k{i:03}");
            builder
                .add_versioned(k.as_bytes(), 500 + i, RawBlockValue::Inline(b"mid-high"))
                .unwrap();
        }

        // Maximum key spanning >= 2 blocks at the tail (`pp == fences.len()`).
        for i in 0..45u64 {
            let seq = (45 - i) * 20;
            builder
                .add_versioned(b"z/max", seq, RawBlockValue::Inline(&payload))
                .unwrap();
        }

        let built = builder.finish().unwrap();
        let f_start = built.bytes.len() - SST_FOOTER_SIZE;
        let footer_arr: &[u8; SST_FOOTER_SIZE] = built.bytes[f_start..].try_into().unwrap();
        let footer = SstFooter::decode(footer_arr, built.bytes.len() as u64).unwrap();
        let meta = SstMeta::decode_meta(
            11,
            111,
            built.bytes.len() as u64,
            &footer,
            &built.bytes[footer.bloom_offset as usize..f_start],
        )
        .unwrap();
        assert!(meta.fences.len() >= 7, "expected >= 7 blocks, got {}", meta.fences.len());

        let all = decode_v2_test_oracle(&built, &meta);
        let mut seqs: Vec<u64> = vec![0, 1, 19, 20, 21, 500, 525, built.max_seq, built.max_seq + 1, u64::MAX];
        for f in &meta.fences {
            if f.seq_no > 0 {
                seqs.push(f.seq_no - 1);
            }
            seqs.push(f.seq_no);
            if f.seq_no < u64::MAX {
                seqs.push(f.seq_no + 1);
            }
        }
        seqs.sort_unstable();
        seqs.dedup();

        let query_keys: &[&[u8]] = &[
            b"",
            b"a/",
            b"a/min",
            b"a/min0",
            b"m/a000",
            b"m/hot",
            b"m/k025",
            b"z/max",
            b"z/max~",
        ];

        for &key in query_keys {
            for &read_seq in &seqs {
                let expected = oracle_mvcc_lookup(&all, key, read_seq);
                let actual = match meta.find_block_mvcc(key, read_seq) {
                    None => None,
                    Some((s, e)) => {
                        assert!(s <= e && e < meta.fences.len());
                        assert!(
                            e - s <= 1,
                            "O(1) find_block_mvcc must span at most 2 blocks, got ({s}, {e})"
                        );
                        if key == b"a/min" && read_seq > meta.fences[0].seq_no {
                            assert_eq!((s, e), (0, 0));
                        }
                        let mut found = None;
                        for b in s..=e {
                            let slice = &built.bytes[b * SST_BLOCK_SIZE..(b + 1) * SST_BLOCK_SIZE];
                            if let Some(hit) =
                                search_data_block_v2(slice, key, read_seq, true).unwrap()
                            {
                                found = Some(hit);
                                break;
                            }
                        }
                        found
                    }
                };
                match (actual, expected) {
                    (None, None) => {}
                    (Some(a), Some(ex)) => {
                        assert_eq!(a.key, ex.key, "key mismatch for read_seq={read_seq}");
                        assert_eq!(
                            a.seq_no, ex.seq_no,
                            "seq mismatch for key={key:?} read_seq={read_seq}"
                        );
                        assert_eq!(
                            a.value, ex.value,
                            "value mismatch for key={key:?} read_seq={read_seq}"
                        );
                    }
                    (a, ex) => panic!(
                        "mismatch for key={key:?} read_seq={read_seq}: actual={a:?} expected={ex:?}"
                    ),
                }
            }
        }
    }

    #[test]
    fn test_sst_v2_restart_intervals_and_prefix_tiebreaking() {
        let prefix_keys: &[&[u8]] = &[b"", b"a", b"ab", b"abc", b"abd", b"b"];
        let shared_prefix = vec![b'p'; 128];
        let mut long_keys: Vec<Vec<u8>> = Vec::new();
        for i in 0..40u8 {
            let mut k = shared_prefix.clone();
            k.push(b'0' + i);
            long_keys.push(k);
        }
        let missing_keys: &[&[u8]] = &[b"aa", b"abcd", b"c"];

        for &ri in &[1u16, 2, 4, 16] {
            let mut builder = SstBuilder::new_v2(10, true, ri);
            for &k in prefix_keys {
                for &seq in &[50u64, 30, 10] {
                    let val = if seq == 30 {
                        RawBlockValue::Tombstone
                    } else {
                        RawBlockValue::Inline(k)
                    };
                    builder.add_versioned(k, seq, val).unwrap();
                }
            }
            for (idx, k) in long_keys.iter().enumerate() {
                let seq = 100 + (idx as u64);
                builder
                    .add_versioned(k, seq, RawBlockValue::Inline(&[idx as u8]))
                    .unwrap();
            }

            let built = builder.finish().unwrap();
            let f_start = built.bytes.len() - SST_FOOTER_SIZE;
            let footer_arr: &[u8; SST_FOOTER_SIZE] = built.bytes[f_start..].try_into().unwrap();
            let footer = SstFooter::decode(footer_arr, built.bytes.len() as u64).unwrap();
            let meta = SstMeta::decode_meta(
                12,
                122,
                built.bytes.len() as u64,
                &footer,
                &built.bytes[footer.bloom_offset as usize..f_start],
            )
            .unwrap();
            let all = decode_v2_test_oracle(&built, &meta);

            let mut all_query_keys: Vec<&[u8]> = prefix_keys.to_vec();
            all_query_keys.extend(missing_keys.iter().copied());
            for k in &long_keys {
                all_query_keys.push(k.as_slice());
            }

            for &key in &all_query_keys {
                for &read_seq in &[0u64, 9, 10, 11, 29, 30, 31, 49, 50, 51, 100, 120, 200] {
                    let expected = oracle_mvcc_lookup(&all, key, read_seq);
                    let actual = match meta.find_block_mvcc(key, read_seq) {
                        None => None,
                        Some((s, e)) => {
                            let mut found = None;
                            for b in s..=e {
                                let slice =
                                    &built.bytes[b * SST_BLOCK_SIZE..(b + 1) * SST_BLOCK_SIZE];
                                if let Some(hit) =
                                    search_data_block_v2(slice, key, read_seq, true).unwrap()
                                {
                                    found = Some(hit);
                                    break;
                                }
                            }
                            found
                        }
                    };
                    match (actual, expected) {
                        (None, None) => {}
                        (Some(a), Some(ex)) => {
                            assert_eq!(a.seq_no, ex.seq_no, "ri={ri} key={key:?} seq={read_seq}");
                            assert_eq!(a.value, ex.value, "ri={ri} key={key:?} seq={read_seq}");
                        }
                        (a, ex) => {
                            panic!("ri={ri} key={key:?} seq={read_seq}: actual={a:?} exp={ex:?}")
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn test_sst_v2_malformed_blocks_rejected_without_panic() {
        let mut builder = SstBuilder::new_v2(10, true, 2);
        for (k, seq, v) in [
            (b"key/alpha".as_slice(), 40u64, b"val-alpha".as_slice()),
            (b"key/beta".as_slice(), 30u64, b"val-beta".as_slice()),
            (b"key/delta".as_slice(), 20u64, b"val-delta".as_slice()),
            (b"key/gamma".as_slice(), 10u64, b"val-gamma".as_slice()),
        ] {
            builder
                .add_versioned(k, seq, RawBlockValue::Inline(v))
                .unwrap();
        }
        let built = builder.finish().unwrap();
        let base = built.bytes[..SST_BLOCK_SIZE].to_vec();
        let (_, num_restarts, _, restarts_start) =
            validate_v2_block_header(&base, true).unwrap();
        assert!(num_restarts >= 2);
        let tr = SST_BLOCK_SIZE - SST_V2_BLOCK_TRAILER_SIZE;

        // 1. Truncated slice.
        assert!(search_data_block_v2(&base[..128], b"key/alpha", 50, true).is_err());

        // 2. Single bit-flip in payload without resealing CRC.
        let mut bad_crc = base.clone();
        bad_crc[10] ^= 0x01;
        assert!(search_data_block_v2(&bad_crc, b"key/alpha", 50, true).is_err());

        // 3. entry_count = 0 (resealed).
        let mut b = base.clone();
        b[tr..tr + 2].copy_from_slice(&0u16.to_le_bytes());
        reseal_v2_crc(&mut b);
        assert!(search_data_block_v2(&b, b"key/alpha", 50, true).is_err());

        // 4. num_restarts = 0 (resealed).
        let mut b = base.clone();
        b[tr + 2..tr + 4].copy_from_slice(&0u16.to_le_bytes());
        reseal_v2_crc(&mut b);
        assert!(search_data_block_v2(&b, b"key/alpha", 50, true).is_err());

        // 5. restart_interval = 0 (resealed).
        let mut b = base.clone();
        b[tr + 4..tr + 6].copy_from_slice(&0u16.to_le_bytes());
        reseal_v2_crc(&mut b);
        assert!(search_data_block_v2(&b, b"key/alpha", 50, true).is_err());

        // 6. block_flags = 2 (unsupported flags, resealed).
        let mut b = base.clone();
        b[tr + 6..tr + 8].copy_from_slice(&2u16.to_le_bytes());
        reseal_v2_crc(&mut b);
        assert!(search_data_block_v2(&b, b"key/alpha", 50, true).is_err());

        // 7. num_restarts > entry_count (resealed).
        let mut b = base.clone();
        let entry_count = u16::from_le_bytes([b[tr], b[tr + 1]]);
        b[tr + 2..tr + 4].copy_from_slice(&(entry_count + 1).to_le_bytes());
        reseal_v2_crc(&mut b);
        assert!(search_data_block_v2(&b, b"key/alpha", 50, true).is_err());

        // 8. Out-of-bounds restart offset (0xFFFF at restart slot 0, resealed).
        let mut b = base.clone();
        b[restarts_start..restarts_start + 2].copy_from_slice(&0xFFFFu16.to_le_bytes());
        reseal_v2_crc(&mut b);
        assert!(search_data_block_v2(&b, b"key/alpha", 50, true).is_err());

        // 9. Non-zero shared_len at restart slot 0 (resealed).
        let mut b = base.clone();
        let r0_off = u16::from_le_bytes([b[restarts_start], b[restarts_start + 1]]) as usize;
        b[r0_off + 9..r0_off + 11].copy_from_slice(&1u16.to_le_bytes());
        reseal_v2_crc(&mut b);
        assert!(search_data_block_v2(&b, b"key/alpha", 50, true).is_err());

        // 10. shared_len > prev_key_len at entry 1 (resealed).
        let mut b = base.clone();
        let h0 = decode_v2_record_header(&b, r0_off, restarts_start).unwrap();
        let e1_off = h0.val_end;
        b[e1_off + 9..e1_off + 11].copy_from_slice(&100u16.to_le_bytes());
        reseal_v2_crc(&mut b);
        assert!(search_data_block_v2(&b, b"key/beta", 50, true).is_err());

        // 11. Tombstone with non-zero val_len (resealed).
        let mut b = base.clone();
        assert!(h0.val_end > h0.key_end);
        b[r0_off] = RecordKind::Tombstone as u8;
        reseal_v2_crc(&mut b);
        assert!(search_data_block_v2(&b, b"key/alpha", 50, true).is_err());
    }
}

#[cfg(kani)]
mod kani_proofs {
    use super::*;

    #[kani::proof]
    fn verify_sst_block_roundtrip_and_search() {
        let k1_len: usize = kani::any();
        let v1_len: usize = kani::any();
        kani::assume(k1_len <= 16 && v1_len <= 32);
        let k1 = [b'a'; 16];
        let v1 = [b'v'; 32];
        let k2 = b"z_key";

        let mut builder = SstBuilder::new(0);
        builder
            .add(&k1[..k1_len], RawBlockValue::Inline(&v1[..v1_len]))
            .unwrap();
        if k1[..k1_len] < k2[..] {
            builder.add(k2, RawBlockValue::Tombstone).unwrap();
        }
        let built = builder.finish().unwrap();
        let block = &built.bytes[..SST_BLOCK_SIZE];
        let found = search_data_block(block, &k1[..k1_len], false).unwrap().unwrap();
        assert_eq!(found.val_len, v1_len);
        assert_eq!(&block[found.val_offset..found.val_offset + found.val_len], &v1[..v1_len]);
    }

    #[kani::proof]
    fn verify_sst_block_parser_panic_free() {
        let mut block = [0u8; SST_BLOCK_SIZE];
        let count: u16 = kani::any();
        let off0: u16 = kani::any();
        block[BLOCK_DATA_AND_OFFSETS_LIMIT..BLOCK_DATA_AND_OFFSETS_LIMIT + 2]
            .copy_from_slice(&count.to_le_bytes());
        block[BLOCK_DATA_AND_OFFSETS_LIMIT - 2..BLOCK_DATA_AND_OFFSETS_LIMIT]
            .copy_from_slice(&off0.to_le_bytes());
        let _ = search_data_block(&block, b"k", false);
    }

    #[kani::proof]
    #[kani::unwind(8)]
    fn verify_fence_binary_search_soundness() {
        let f0 = SstFence {
            user_key: vec![10u8],
            seq_no: 0,
            continues_prev_key: false,
        };
        let f1 = SstFence {
            user_key: vec![20u8],
            seq_no: 0,
            continues_prev_key: false,
        };
        let f2 = SstFence {
            user_key: vec![30u8],
            seq_no: 0,
            continues_prev_key: false,
        };
        let max_k = [40u8];
        let meta = SstMeta {
            format: SstFormat::V1,
            sst_id: 1,
            inode_id: 1,
            file_size: 4096,
            num_blocks: 3,
            entry_count: 3,
            max_seq: 0,
            fences: vec![f0, f1, f2],
            max_key: max_k.to_vec(),
            bloom: BloomFilter::empty(),
        };
        let q: u8 = kani::any();
        let res = meta.find_block(&[q]);
        if q < 10 || q > 40 {
            assert!(res.is_none());
        } else if q < 20 {
            assert_eq!(res, Some(0));
        } else if q < 30 {
            assert_eq!(res, Some(1));
        } else {
            assert_eq!(res, Some(2));
        }
    }

    #[kani::proof]
    #[kani::unwind(4)]
    fn proof_sst_v2_header_and_parser_panic_free() {
        const RAW_BLK: usize = 64;
        const RAW_TR: usize = RAW_BLK - SST_V2_BLOCK_TRAILER_SIZE; // 52

        let mut raw_blk = [0u8; RAW_BLK];
        let count: u16 = kani::any();
        let num_restarts: u16 = kani::any();
        let restart_interval: u16 = kani::any();
        let block_flags: u16 = kani::any();
        let restart0: u16 = kani::any();
        raw_blk[RAW_TR..RAW_TR + 2].copy_from_slice(&count.to_le_bytes());
        raw_blk[RAW_TR + 2..RAW_TR + 4].copy_from_slice(&num_restarts.to_le_bytes());
        raw_blk[RAW_TR + 4..RAW_TR + 6].copy_from_slice(&restart_interval.to_le_bytes());
        raw_blk[RAW_TR + 6..RAW_TR + 8].copy_from_slice(&block_flags.to_le_bytes());
        raw_blk[RAW_TR - 2..RAW_TR].copy_from_slice(&restart0.to_le_bytes());
        let kind: u8 = kani::any();
        let shared_len: u16 = kani::any();
        let unshared_len: u16 = kani::any();
        let val_len: u16 = kani::any();
        raw_blk[0] = kind;
        raw_blk[9..11].copy_from_slice(&shared_len.to_le_bytes());
        raw_blk[11..13].copy_from_slice(&unshared_len.to_le_bytes());
        raw_blk[13..15].copy_from_slice(&val_len.to_le_bytes());

        let _ = validate_v2_block_header_with_size(&raw_blk, RAW_BLK, false);
        let _ = decode_v2_record_header(&raw_blk, restart0 as usize, RAW_TR);
        kani::assume(count <= 2 && num_restarts <= 2);
        let _ = search_v2_block_inner::<8>(&raw_blk, RAW_BLK, b"k", 10, false);
    }

    #[kani::proof]
    #[kani::unwind(5)]
    fn proof_sst_v2_prefix_restart_roundtrip_and_panic_free() {
        const TINY_BLK: usize = 96;

        // Exact prefix-compressed + restart-point + MVCC roundtrip on `[0u8; 96]`.
        let suffix1: u8 = kani::any();
        let suffix2: u8 = kani::any();
        kani::assume(suffix1 < suffix2);
        let k1 = [b'p', b'/', suffix1];
        let k2 = [b'p', b'/', suffix2];

        let mut blk = [0u8; TINY_BLK];
        // rec0 @ 0 (restart 0): k1@20, shared=0, unshared=3, Inline(b"new") -> 21 bytes
        blk[0] = RecordKind::Inline as u8;
        blk[1..9].copy_from_slice(&20u64.to_le_bytes());
        blk[9..11].copy_from_slice(&0u16.to_le_bytes());
        blk[11..13].copy_from_slice(&3u16.to_le_bytes());
        blk[13..15].copy_from_slice(&3u16.to_le_bytes());
        blk[15..18].copy_from_slice(&k1);
        blk[18..21].copy_from_slice(b"new");

        // rec1 @ 21: k1@10, shared=3, unshared=0, Inline(b"old") -> 18 bytes
        blk[21] = RecordKind::Inline as u8;
        blk[22..30].copy_from_slice(&10u64.to_le_bytes());
        blk[30..32].copy_from_slice(&3u16.to_le_bytes());
        blk[32..34].copy_from_slice(&0u16.to_le_bytes());
        blk[34..36].copy_from_slice(&3u16.to_le_bytes());
        blk[36..39].copy_from_slice(b"old");

        // rec2 @ 39 (restart 1): k2@15, shared=0, unshared=3, Tombstone -> 18 bytes
        blk[39] = RecordKind::Tombstone as u8;
        blk[40..48].copy_from_slice(&15u64.to_le_bytes());
        blk[48..50].copy_from_slice(&0u16.to_le_bytes());
        blk[50..52].copy_from_slice(&3u16.to_le_bytes());
        blk[52..54].copy_from_slice(&0u16.to_le_bytes());
        blk[54..57].copy_from_slice(&k2);

        // Restarts [0, 39] at [80..84], trailer at [84..96]
        blk[80..82].copy_from_slice(&0u16.to_le_bytes());
        blk[82..84].copy_from_slice(&39u16.to_le_bytes());
        blk[84..86].copy_from_slice(&3u16.to_le_bytes()); // entry_count
        blk[86..88].copy_from_slice(&2u16.to_le_bytes()); // num_restarts
        blk[88..90].copy_from_slice(&2u16.to_le_bytes()); // restart_interval
        blk[90..92].copy_from_slice(&1u16.to_le_bytes()); // block_flags

        let query_k2: bool = kani::any();
        let read_seq: u64 = kani::any();
        let qkey = if query_k2 { &k2 } else { &k1 };
        let hit = search_v2_block_inner::<16>(&blk, TINY_BLK, qkey, read_seq, false).unwrap();

        if !query_k2 {
            if read_seq < 10 {
                assert!(hit.is_none());
            } else if read_seq < 20 {
                let h = hit.unwrap();
                assert_eq!(h.seq_no, 10);
                assert_eq!(h.kind, RecordKind::Inline);
                assert_eq!(&blk[h.val_off..h.val_off + h.val_len], b"old");
            } else {
                let h = hit.unwrap();
                assert_eq!(h.seq_no, 20);
                assert_eq!(h.kind, RecordKind::Inline);
                assert_eq!(&blk[h.val_off..h.val_off + h.val_len], b"new");
            }
        } else if read_seq < 15 {
            assert!(hit.is_none());
        } else {
            let h = hit.unwrap();
            assert_eq!(h.seq_no, 15);
            assert_eq!(h.kind, RecordKind::Tombstone);
            assert_eq!(h.val_len, 0);
        }
    }

    #[kani::proof_for_contract(SstFooter::decode_raw)]
    fn contract_sst_footer_decode() {
        let footer: [u8; SST_FOOTER_SIZE] = kani::any();
        let file_size: u64 = kani::any();
        let res = SstFooter::decode_raw(&footer, file_size);
        kani::cover!(res.is_ok(), "valid SST footer contract branch reachable");
        kani::cover!(res.is_err(), "invalid SST footer contract branch reachable");
    }

    #[kani::proof]
    #[kani::stub_verified(SstFooter::decode_raw)]
    fn proof_compositional_sst_footer_layout_bounds() {
        let footer: [u8; SST_FOOTER_SIZE] = kani::any();
        let file_size: u64 = kani::any();
        if let Ok(f) = SstFooter::decode_raw(&footer, file_size) {
            let bloom_end = f.bloom_offset + (f.bloom_len as u64);
            let fence_end = f.fence_offset + (f.fence_len as u64);
            assert_eq!(bloom_end, f.fence_offset);
            assert_eq!(fence_end + (SST_FOOTER_SIZE as u64), file_size);
            kani::cover!(f.bloom_len > 0 && f.fence_len > 0, "disjoint non-empty bloom & fence tables");
        }
    }
}
