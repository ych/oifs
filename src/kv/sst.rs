//! 4 KiB block-aligned Sorted String Table (`OIFSSST1`) for OIFS KV.
//!
//! Layout of each `.sst` file:
//! ```text
//! +--------------------------------------------------------------+
//! | Data Block 0 (4096 B): sorted entries + u16 offsets + trailer |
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
//! Every data block is exactly 4096 bytes so OIFS [`FileReadHandle::pinned_slice`] can
//! hand out zero-copy `Mmap` or `DataPageCache` slices and binary search in place.

use super::bloom::{BloomFilter, MAX_BLOOM_SERIALIZED_BYTES};
use crate::journal::crc32c;

pub const SST_MAGIC: [u8; 8] = *b"OIFSSST1";
pub const SST_VERSION: u32 = 1;
pub const SST_BLOCK_SIZE: usize = crate::BLOCK_SIZE;
pub const SST_BLOCK_TRAILER_SIZE: usize = 8;
pub const SST_RECORD_HEADER_SIZE: usize = 5;
pub const SST_FOOTER_SIZE: usize = 64;
pub const MAX_KEY_BYTES: usize = 2048;
pub const BLOB_REF_ENCODED_SIZE: usize = 24;
pub const MAX_INLINE_RECORD_BYTES: usize = SST_BLOCK_SIZE - SST_BLOCK_TRAILER_SIZE - 2;

const BLOCK_DATA_AND_OFFSETS_LIMIT: usize = SST_BLOCK_SIZE - SST_BLOCK_TRAILER_SIZE;
const MAX_SST_FENCE_BYTES: usize = 128 * 1024 * 1024;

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

pub(crate) struct BuiltSst {
    pub(crate) bytes: Vec<u8>,
    pub(crate) num_blocks: u32,
    pub(crate) entry_count: u64,
    pub(crate) fences: Vec<Vec<u8>>,
    pub(crate) max_key: Vec<u8>,
    pub(crate) bloom: BloomFilter,
}

/// Builds a 4 KiB block-aligned SST from strictly sorted keys.
pub(crate) struct SstBuilder {
    bloom_bits_per_key: usize,
    data_blocks: Vec<u8>,
    cur_block: [u8; SST_BLOCK_SIZE],
    cur_cursor: usize,
    cur_offsets: Vec<u16>,
    fences: Vec<Vec<u8>>,
    all_keys: Vec<Vec<u8>>,
    last_key: Option<Vec<u8>>,
    entry_count: u64,
}

impl SstBuilder {
    pub(crate) fn new(bloom_bits_per_key: usize) -> Self {
        Self {
            bloom_bits_per_key,
            data_blocks: Vec::new(),
            cur_block: [0u8; SST_BLOCK_SIZE],
            cur_cursor: 0,
            cur_offsets: Vec::with_capacity(64),
            fences: Vec::new(),
            all_keys: Vec::new(),
            last_key: None,
            entry_count: 0,
        }
    }

    #[inline]
    pub(crate) fn is_empty(&self) -> bool {
        self.entry_count == 0
    }

    #[inline]
    pub(crate) fn estimated_size(&self) -> usize {
        self.data_blocks.len() + self.cur_cursor + self.cur_offsets.len() * 2
    }

    /// Appends a sorted `(key, value)` entry into the SST.
    pub(crate) fn add(&mut self, key: &[u8], value: RawBlockValue<'_>) -> Result<(), &'static str> {
        if key.len() > MAX_KEY_BYTES {
            return Err("KV key exceeds MAX_KEY_BYTES");
        }
        if let Some(prev) = &self.last_key
            && prev.as_slice() >= key
        {
            return Err("SST keys must be strictly ascending");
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
            self.fences.push(key.to_vec());
        }

        let rec_off = self.cur_cursor;
        self.cur_block[rec_off] = kind;
        self.cur_block[rec_off + 1..rec_off + 3].copy_from_slice(&(key.len() as u16).to_le_bytes());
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

        let key_owned = key.to_vec();
        self.all_keys.push(key_owned.clone());
        self.last_key = Some(key_owned);
        self.entry_count += 1;
        Ok(())
    }

    fn seal_current_block(&mut self) {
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
        self.cur_block[BLOCK_DATA_AND_OFFSETS_LIMIT + 2..BLOCK_DATA_AND_OFFSETS_LIMIT + 4]
            .copy_from_slice(&0u16.to_le_bytes());
        let crc = crc32c(&self.cur_block[..SST_BLOCK_SIZE - 4]);
        self.cur_block[SST_BLOCK_SIZE - 4..SST_BLOCK_SIZE].copy_from_slice(&crc.to_le_bytes());

        self.data_blocks.extend_from_slice(&self.cur_block);
        self.cur_cursor = 0;
        self.cur_offsets.clear();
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
        for f in &self.fences {
            bytes.extend_from_slice(&(f.len() as u16).to_le_bytes());
            bytes.extend_from_slice(f);
        }
        bytes.extend_from_slice(&(max_key.len() as u16).to_le_bytes());
        bytes.extend_from_slice(&max_key);
        let fence_len = u32::try_from(bytes.len() as u64 - fence_offset)
            .map_err(|_| "Fence table size overflow")?;

        let meta_crc32c = crc32c(&bytes[bloom_offset as usize..]);

        let mut footer = [0u8; SST_FOOTER_SIZE];
        footer[0..8].copy_from_slice(&SST_MAGIC);
        footer[8..12].copy_from_slice(&SST_VERSION.to_le_bytes());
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
            bytes,
            num_blocks,
            entry_count: self.entry_count,
            fences: self.fences,
            max_key,
            bloom,
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct SstFooter {
    pub(crate) num_blocks: u32,
    pub(crate) entry_count: u64,
    pub(crate) bloom_offset: u64,
    pub(crate) bloom_len: u32,
    pub(crate) fence_offset: u64,
    pub(crate) fence_len: u32,
    pub(crate) meta_crc32c: u32,
}

impl SstFooter {
    pub(crate) fn decode(footer: &[u8; SST_FOOTER_SIZE], file_size: u64) -> Result<Self, &'static str> {
        if footer[0..8] != SST_MAGIC {
            return Err("Invalid SST magic");
        }
        let version = u32::from_le_bytes(footer[8..12].try_into().unwrap());
        if version != SST_VERSION {
            return Err("Unsupported SST version");
        }
        let expected_crc = u32::from_le_bytes(footer[60..64].try_into().unwrap());
        if crc32c(&footer[0..60]) != expected_crc {
            return Err("Corrupt SST footer CRC32C");
        }

        let num_blocks = u32::from_le_bytes(footer[12..16].try_into().unwrap());
        let entry_count = u64::from_le_bytes(footer[16..24].try_into().unwrap());
        let bloom_offset = u64::from_le_bytes(footer[24..32].try_into().unwrap());
        let bloom_len = u32::from_le_bytes(footer[32..36].try_into().unwrap());
        let fence_offset = u64::from_le_bytes(footer[36..44].try_into().unwrap());
        let fence_len = u32::from_le_bytes(footer[44..48].try_into().unwrap());
        let meta_crc32c = u32::from_le_bytes(footer[48..52].try_into().unwrap());

        if num_blocks == 0 || entry_count == 0 {
            return Err("Empty SST footer not allowed");
        }
        let expected_bloom_off = (num_blocks as u64)
            .checked_mul(SST_BLOCK_SIZE as u64)
            .ok_or("SST bloom offset overflow")?;
        if bloom_offset != expected_bloom_off {
            return Err("SST bloom offset mismatch");
        }
        if (bloom_len as usize) > MAX_BLOOM_SERIALIZED_BYTES {
            return Err("SST bloom filter exceeds sanity bound");
        }
        let expected_fence_off = bloom_offset
            .checked_add(bloom_len as u64)
            .ok_or("SST fence offset overflow")?;
        if fence_offset != expected_fence_off {
            return Err("SST fence offset mismatch");
        }
        if (fence_len as usize) > MAX_SST_FENCE_BYTES {
            return Err("SST fence table exceeds sanity bound");
        }
        let total_meta_u32 = bloom_len
            .checked_add(fence_len)
            .ok_or("SST metadata length overflow")?;
        if usize::try_from(total_meta_u32).is_err() {
            return Err("SST metadata length overflows usize");
        }
        let expected_file_size = fence_offset
            .checked_add(fence_len as u64)
            .and_then(|x| x.checked_add(SST_FOOTER_SIZE as u64))
            .ok_or("SST total file size overflow")?;
        if expected_file_size != file_size {
            return Err("SST file size does not match footer metadata");
        }

        Ok(Self {
            num_blocks,
            entry_count,
            bloom_offset,
            bloom_len,
            fence_offset,
            fence_len,
            meta_crc32c,
        })
    }

    #[inline]
    pub(crate) fn meta_len(&self) -> usize {
        (self.bloom_len as usize).saturating_add(self.fence_len as usize)
    }
}

/// In-memory metadata handle for an immutable on-disk SST file.
///
/// Only holds sparse fence pointers (one key per 4 KiB block) and an optional
/// Bloom filter, keeping RAM overhead < 1% of indexed key volume.
#[derive(Debug, Clone)]
pub(crate) struct SstMeta {
    pub(crate) sst_id: u64,
    pub(crate) inode_id: u64,
    pub(crate) file_size: u64,
    pub(crate) num_blocks: u32,
    pub(crate) entry_count: u64,
    pub(crate) fences: Vec<Vec<u8>>,
    pub(crate) max_key: Vec<u8>,
    pub(crate) bloom: BloomFilter,
}

impl SstMeta {
    pub(crate) fn from_built(
        sst_id: u64,
        inode_id: u64,
        built: BuiltSst,
    ) -> Self {
        Self {
            sst_id,
            inode_id,
            file_size: built.bytes.len() as u64,
            num_blocks: built.num_blocks,
            entry_count: built.entry_count,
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
        let mut fences: Vec<Vec<u8>> = Vec::with_capacity((count as usize).min(16_384));
        for i in 0..count as usize {
            if cur + 2 > fence_bytes.len() {
                return Err("Truncated fence key length");
            }
            let klen = u16::from_le_bytes(fence_bytes[cur..cur + 2].try_into().unwrap()) as usize;
            cur += 2;
            if klen > MAX_KEY_BYTES || cur + klen > fence_bytes.len() {
                return Err("Corrupt or truncated fence key");
            }
            let key = fence_bytes[cur..cur + klen].to_vec();
            cur += klen;
            if i > 0 && fences[i - 1].as_slice() >= key.as_slice() {
                return Err("SST fence keys are not strictly ascending");
            }
            fences.push(key);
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
            && last_fence.as_slice() > max_key.as_slice()
        {
            return Err("SST last fence exceeds max_key");
        }

        Ok(Self {
            sst_id,
            inode_id,
            file_size,
            num_blocks: footer.num_blocks,
            entry_count: footer.entry_count,
            fences,
            max_key,
            bloom,
        })
    }

    #[inline]
    pub(crate) fn min_key(&self) -> &[u8] {
        self.fences.first().map(Vec::as_slice).unwrap_or(&[])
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

    /// Returns the 0-based 4 KiB block index that could contain `key`, or `None` if outside range.
    #[inline]
    pub(crate) fn find_block(&self, key: &[u8]) -> Option<usize> {
        if self.fences.is_empty() || key < self.min_key() || key > self.max_key.as_slice() {
            return None;
        }
        let pp = self.fences.partition_point(|f| f.as_slice() <= key);
        if pp == 0 {
            None
        } else {
            Some(pp - 1)
        }
    }

    /// Returns the first block index whose entries may intersect keys `>= start`.
    #[inline]
    pub(crate) fn find_first_block_for_lower_bound(&self, start: &[u8]) -> usize {
        let pp = self.fences.partition_point(|f| f.as_slice() <= start);
        pp.saturating_sub(1)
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

/// Decodes all entries in a 4 KiB SST data block in ascending key order.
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
    fn verify_fence_binary_search_soundness() {
        let f0 = [10u8];
        let f1 = [20u8];
        let f2 = [30u8];
        let max_k = [40u8];
        let meta = SstMeta {
            sst_id: 1,
            inode_id: 1,
            file_size: 4096,
            num_blocks: 3,
            entry_count: 3,
            fences: vec![f0.to_vec(), f1.to_vec(), f2.to_vec()],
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
}
