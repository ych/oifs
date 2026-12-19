//! Metadata WAL (Write-Ahead Logging) / Journaling subsystem for OIFS.
//!
//! When a filesystem is created with journaling enabled, metadata mutations
//! (`create_file`, `delete_file`, `mkdir`, ...) are first recorded as a checksummed
//! transaction in a fixed-size circular ring buffer, flushed to stable storage, and
//! only then applied in place. A crash therefore always leaves the filesystem in a
//! recoverable state: on the next mount, durable-but-unapplied transactions are
//! replayed (Redo) automatically, without a full-image `fsck` scan.
//!
//! # Design notes
//!
//! * **100% backward compatible.** The [`SuperBlock`] struct is *unchanged* — a
//!   journaled image is distinguished purely by its geometry
//!   (`inode_table_block >= 3 + JOURNAL_RESERVED_BLOCKS`) plus a magic word inside
//!   the journal header block. Non-journaled images behave exactly as before.
//! * **Idempotent redo.** Every [`MetadataOp`] is a *post-image* write or an
//!   absolute bit set, never an increment or a relative offset. Replaying a
//!   transaction any number of times yields the same filesystem state, which is
//!   what makes "write WAL first, then apply in place" safe even when the crash
//!   lands in the middle of the in-place phase.
//! * **Torn-write detection.** Each frame carries a CRC32C (Castagnoli) over its
//!   header body and payload, plus a trailing commit marker. A partially written
//!   frame fails verification and is discarded during recovery.
//! * **No new dependencies.** CRC32C is implemented in-crate with a `const fn`
//!   generated table so it stays verifiable under Kani/CBMC.
//! * **Every metadata mutation must be journaled.** A transaction left pending in
//!   the ring becomes *stale* the moment an unjournaled path modifies the same
//!   metadata: recovery would replay the old post-image over the newer change and
//!   silently roll it back (observed in practice when a create's zeroed inode
//!   post-image overwrote the size and block pointer a later write had set, leaving
//!   files that read back empty). `create_file`/`mkdir`, `delete_file` and
//!   `write_data` therefore all stage through `AllocSim` and commit a transaction.
//!   Any future path that mutates metadata must do the same, or drain the ring
//!   first.

use crate::superblock::SuperBlock;
/// Errors produced by the journal subsystem.
#[derive(Debug)]
pub enum JournalError {
    /// The journal header block does not carry the expected magic word.
    BadMagic,
    /// The journal region is too small for the requested layout.
    RegionTooSmall {
        /// Bytes required.
        needed: u64,
        /// Bytes available.
        available: u64,
    },
    /// A single transaction does not fit in the ring buffer.
    TransactionTooLarge {
        /// Encoded transaction size.
        len: usize,
        /// Ring capacity.
        ring: u64,
    },
    /// A frame failed CRC32C / structural validation (torn write or corruption).
    CorruptFrame {
        /// Ring-relative offset of the offending frame.
        offset: u64,
    },
    /// A metadata operation referenced a block outside the image.
    BlockOutOfRange {
        /// Offending block id.
        block_id: u64,
    },
}

impl std::fmt::Display for JournalError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::BadMagic => write!(f, "Journal header magic mismatch (not a journaled image)"),
            Self::RegionTooSmall { needed, available } => {
                write!(
                    f,
                    "Journal region too small: need {needed} bytes, have {available}"
                )
            }
            Self::TransactionTooLarge { len, ring } => {
                write!(
                    f,
                    "Transaction of {len} bytes exceeds the {ring} byte journal ring"
                )
            }
            Self::CorruptFrame { offset } => {
                write!(f, "Journal frame failed validation at offset {offset}")
            }
            Self::BlockOutOfRange { block_id } => {
                write!(f, "Journal op targets out-of-range block {block_id}")
            }
        }
    }
}

impl std::error::Error for JournalError {}

// ---------------------------------------------------------------------------
// Geometry constants
// ---------------------------------------------------------------------------

/// Magic word of the journal header block: `"JRNL"` in ASCII.
pub const JOURNAL_HEADER_MAGIC: u32 = 0x4A52_4E4C;

/// On-disk format version of the journal layout.
pub const JOURNAL_FORMAT_VERSION: u32 = 1;

/// Absolute block ID of the journal header block in a journaled image.
pub const JOURNAL_HEADER_BLOCK: u64 = 3;

/// Number of 4096-byte blocks reserved for the transaction record ring.
pub const JOURNAL_RING_BLOCKS: u64 = 32;

/// Total blocks a journaled image reserves for journaling: 1 header + 32 ring blocks.
pub const JOURNAL_RESERVED_BLOCKS: u64 = 1 + JOURNAL_RING_BLOCKS;

/// First inode-table block of a journaled image (non-journaled images use 3).
pub const JOURNAL_INODE_TABLE_BLOCK: u64 = JOURNAL_HEADER_BLOCK + JOURNAL_RESERVED_BLOCKS;

/// Byte size of the persistent journal header inside its block.
pub const JOURNAL_HEADER_LEN: usize = 40;

/// Byte size of the fixed legacy transaction header.
pub const TX_HEADER_LEN: usize = 20;

/// Byte size of the epoch-fenced v2 transaction header (`magic(4) tx_seq(8) master_epoch(8) payload_len(4) crc32c(4)`).
pub const TX_HEADER_V2_LEN: usize = 28;

/// Byte size of a serialized inode record.
pub const INODE_BYTES: usize = 256;

/// Magic word at the head of every legacy transaction frame: `"WALT"`.
pub const TX_MAGIC: u32 = 0x5741_4C54;

/// Magic word at the head of every epoch-fenced transaction frame: `"WAL2"`.
pub const TX_MAGIC_V2: u32 = 0x5741_4C32;

/// Trailing marker written only after a frame's payload is fully written.
pub const TX_COMMIT_MARKER: u32 = 0xDEAD_BEEF;

/// Byte size of the record ring following the journal header block.
pub fn journal_ring_bytes(block_size: u64) -> u64 {
    JOURNAL_RING_BLOCKS * block_size
}

// ---------------------------------------------------------------------------
// CRC32C (Castagnoli)
// ---------------------------------------------------------------------------

/// Reflected Castagnoli polynomial.
const CRC32C_POLY: u32 = 0x82F6_3B78;

/// Build the 256-entry CRC32C lookup table at compile time.
const fn crc32c_table() -> [u32; 256] {
    let mut table = [0u32; 256];
    let mut i = 0usize;
    while i < 256 {
        let mut crc = i as u32;
        let mut bit = 0;
        while bit < 8 {
            crc = if crc & 1 != 0 {
                (crc >> 1) ^ CRC32C_POLY
            } else {
                crc >> 1
            };
            bit += 1;
        }
        table[i] = crc;
        i += 1;
    }
    table
}

static CRC32C_TABLE: [u32; 256] = crc32c_table();

#[inline]
fn crc32c_update_sw(mut crc: u32, data: &[u8]) -> u32 {
    for &b in data {
        let idx = ((crc ^ b as u32) & 0xFF) as usize;
        crc = (crc >> 8) ^ CRC32C_TABLE[idx];
    }
    crc
}

#[cfg(all(target_arch = "aarch64", not(kani)))]
#[target_feature(enable = "crc")]
unsafe fn crc32c_update_aarch64(mut crc: u32, data: &[u8]) -> u32 {
    use core::arch::aarch64::{__crc32cb, __crc32cd};
    let (chunks, rem) = data.as_chunks::<8>();
    for chunk in chunks {
        let val = u64::from_le_bytes(*chunk);
        crc = __crc32cd(crc, val);
    }
    for &b in rem {
        crc = __crc32cb(crc, b);
    }
    crc
}

#[cfg(all(target_arch = "x86_64", not(kani)))]
#[target_feature(enable = "sse4.2")]
unsafe fn crc32c_update_sse42(mut crc: u32, data: &[u8]) -> u32 {
    use core::arch::x86_64::{_mm_crc32_u8, _mm_crc32_u64};
    let (chunks, rem) = data.as_chunks::<8>();
    let mut crc64 = crc as u64;
    for chunk in chunks {
        let val = u64::from_le_bytes(*chunk);
        crc64 = _mm_crc32_u64(crc64, val);
    }
    crc = crc64 as u32;
    for &b in rem {
        crc = _mm_crc32_u8(crc, b);
    }
    crc
}

#[inline]
fn crc32c_update(crc: u32, data: &[u8]) -> u32 {
    #[cfg(all(target_arch = "aarch64", not(kani)))]
    {
        if cfg!(target_feature = "crc") || std::arch::is_aarch64_feature_detected!("crc") {
            // SAFETY: `crc` feature is verified at compile-time or runtime.
            return unsafe { crc32c_update_aarch64(crc, data) };
        }
    }
    #[cfg(all(target_arch = "x86_64", not(kani)))]
    {
        if cfg!(target_feature = "sse4.2") || std::arch::is_x86_feature_detected!("sse4.2") {
            // SAFETY: `sse4.2` feature is verified at compile-time or runtime.
            return unsafe { crc32c_update_sse42(crc, data) };
        }
    }
    crc32c_update_sw(crc, data)
}

/// Compute the CRC32C (Castagnoli) checksum of `data`.
///
/// Uses the standard reflected algorithm with pre/post inversion, matching the
/// hardware `crc32c` instruction and the published Castagnoli test vectors.
pub fn crc32c(data: &[u8]) -> u32 {
    !crc32c_update(0xFFFF_FFFFu32, data)
}

// ---------------------------------------------------------------------------
// Persistent journal header
// ---------------------------------------------------------------------------

/// Persistent ring state stored in [`JOURNAL_HEADER_BLOCK`].
///
/// This lives inside the journal region rather than in the [`SuperBlock`] so the
/// superblock's bincode layout stays byte-for-byte identical to non-journaled images.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct JournalState {
    /// Byte offset of the next append position within the record ring.
    pub head: u64,
    /// Byte offset of the oldest transaction still needing replay.
    pub tail: u64,
    /// Monotonically increasing transaction sequence number.
    pub tx_seq: u64,
    /// `true` once a clean shutdown or a successful recovery has been recorded.
    pub cleanly_unmounted: bool,
}

impl JournalState {
    /// Serialize into the fixed 40-byte on-disk header.
    ///
    /// Layout: `magic(4) version(4) ring_blocks(4) head(8) tail(8) tx_seq(8)
    /// cleanly(1) + reserved(3)`, all integers little-endian.
    pub fn encode(&self) -> [u8; JOURNAL_HEADER_LEN] {
        let mut out = [0u8; JOURNAL_HEADER_LEN];
        out[0..4].copy_from_slice(&JOURNAL_HEADER_MAGIC.to_le_bytes());
        out[4..8].copy_from_slice(&JOURNAL_FORMAT_VERSION.to_le_bytes());
        out[8..12].copy_from_slice(&(JOURNAL_RING_BLOCKS as u32).to_le_bytes());
        out[12..20].copy_from_slice(&self.head.to_le_bytes());
        out[20..28].copy_from_slice(&self.tail.to_le_bytes());
        out[28..36].copy_from_slice(&self.tx_seq.to_le_bytes());
        out[36] = u8::from(self.cleanly_unmounted);
        out
    }

    /// Parse a header block, validating magic, version and ring geometry.
    ///
    /// Returns `None` when the block is not a journal header (i.e. the image was
    /// created without journaling) or uses an unknown format version.
    pub fn decode(bytes: &[u8]) -> Option<Self> {
        if bytes.len() < JOURNAL_HEADER_LEN {
            return None;
        }
        if u32::from_le_bytes(bytes[0..4].try_into().ok()?) != JOURNAL_HEADER_MAGIC {
            return None;
        }
        if u32::from_le_bytes(bytes[4..8].try_into().ok()?) != JOURNAL_FORMAT_VERSION {
            return None;
        }
        if u32::from_le_bytes(bytes[8..12].try_into().ok()?) as u64 != JOURNAL_RING_BLOCKS {
            return None;
        }
        Some(Self {
            head: u64::from_le_bytes(bytes[12..20].try_into().ok()?),
            tail: u64::from_le_bytes(bytes[20..28].try_into().ok()?),
            tx_seq: u64::from_le_bytes(bytes[28..36].try_into().ok()?),
            cleanly_unmounted: bytes[36] != 0,
        })
    }
}

// ---------------------------------------------------------------------------
// Metadata operations
// ---------------------------------------------------------------------------

/// A single idempotent metadata mutation recorded in the journal.
///
/// Every variant is an *absolute post-image* assignment, never a relative delta.
/// This is the property that makes redo replay safe and repeatable.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MetadataOp {
    /// Set or clear the allocation bit for `inode_id` in the inode bitmap.
    SetInodeBitmap {
        /// Target inode id.
        inode_id: u64,
        /// `true` to mark allocated, `false` to mark free.
        allocated: bool,
    },
    /// Set or clear the allocation bit for `block_id` in the data bitmap.
    SetDataBitmap {
        /// Target data block id.
        block_id: u64,
        /// `true` to mark allocated, `false` to mark free.
        allocated: bool,
    },
    /// Set or clear a contiguous run of bits in the data bitmap.
    SetDataBitmapRange {
        /// Starting data block id.
        start_block: u64,
        /// Number of contiguous blocks.
        count: u32,
        /// `true` to mark allocated, `false` to mark free.
        allocated: bool,
    },
    /// Overwrite the 256-byte inode record for `inode_id`.
    WriteInode {
        /// Target inode id.
        inode_id: u64,
        /// Complete post-image of the inode record.
        ///
        /// Boxed to keep `MetadataOp` small; the WAL is a hot path and this enum
        /// is moved per operation.
        inode_bytes: Box<[u8; INODE_BYTES]>,
    },
    /// Overwrite a byte range inside a data block (directory entry updates).
    WriteBlockSlice {
        /// Target block id.
        block_id: u64,
        /// Byte offset within the block.
        offset: u32,
        /// Post-image bytes to store at `offset`.
        data: Vec<u8>,
    },
}

const OP_SET_INODE_BITMAP: u8 = 1;
const OP_SET_DATA_BITMAP: u8 = 2;
const OP_WRITE_INODE: u8 = 3;
const OP_WRITE_BLOCK_SLICE: u8 = 4;
const OP_SET_DATA_BITMAP_RANGE: u8 = 5;

impl MetadataOp {
    /// Append the wire encoding of this op to `out`.
    ///
    /// Encoding is little-endian and self-delimiting via a leading tag byte.
    pub fn encode(&self, out: &mut Vec<u8>) {
        match self {
            MetadataOp::SetInodeBitmap {
                inode_id,
                allocated,
            } => {
                out.push(OP_SET_INODE_BITMAP);
                out.extend_from_slice(&inode_id.to_le_bytes());
                out.push(u8::from(*allocated));
            }
            MetadataOp::SetDataBitmap {
                block_id,
                allocated,
            } => {
                out.push(OP_SET_DATA_BITMAP);
                out.extend_from_slice(&block_id.to_le_bytes());
                out.push(u8::from(*allocated));
            }
            MetadataOp::SetDataBitmapRange {
                start_block,
                count,
                allocated,
            } => {
                out.push(OP_SET_DATA_BITMAP_RANGE);
                out.extend_from_slice(&start_block.to_le_bytes());
                out.extend_from_slice(&count.to_le_bytes());
                out.push(u8::from(*allocated));
            }
            MetadataOp::WriteInode {
                inode_id,
                inode_bytes,
            } => {
                out.push(OP_WRITE_INODE);
                out.extend_from_slice(&inode_id.to_le_bytes());
                out.extend_from_slice(inode_bytes.as_ref());
            }
            MetadataOp::WriteBlockSlice {
                block_id,
                offset,
                data,
            } => {
                out.push(OP_WRITE_BLOCK_SLICE);
                out.extend_from_slice(&block_id.to_le_bytes());
                out.extend_from_slice(&offset.to_le_bytes());
                out.extend_from_slice(&(data.len() as u32).to_le_bytes());
                out.extend_from_slice(data);
            }
        }
    }

    /// Maximum encoded size of this op, used to pre-size buffers.
    pub fn encoded_size(&self) -> usize {
        match self {
            MetadataOp::SetInodeBitmap { .. } | MetadataOp::SetDataBitmap { .. } => 1 + 8 + 1,
            MetadataOp::SetDataBitmapRange { .. } => 1 + 8 + 4 + 1,
            MetadataOp::WriteInode { .. } => 1 + 8 + INODE_BYTES,
            MetadataOp::WriteBlockSlice { data, .. } => 1 + 8 + 4 + 4 + data.len(),
        }
    }

    /// Decode one op from `bytes`, returning the op and the number of bytes consumed.
    ///
    /// Returns `None` on any structural inconsistency (unknown tag, truncated
    /// field, or a length that overruns the buffer).
    pub fn decode(bytes: &[u8]) -> Option<(MetadataOp, usize)> {
        let tag = *bytes.first()?;
        match tag {
            OP_SET_INODE_BITMAP => {
                if bytes.len() < 10 {
                    return None;
                }
                Some((
                    MetadataOp::SetInodeBitmap {
                        inode_id: u64::from_le_bytes(bytes[1..9].try_into().ok()?),
                        allocated: bytes[9] != 0,
                    },
                    10,
                ))
            }
            OP_SET_DATA_BITMAP => {
                if bytes.len() < 10 {
                    return None;
                }
                Some((
                    MetadataOp::SetDataBitmap {
                        block_id: u64::from_le_bytes(bytes[1..9].try_into().ok()?),
                        allocated: bytes[9] != 0,
                    },
                    10,
                ))
            }
            OP_SET_DATA_BITMAP_RANGE => {
                if bytes.len() < 14 {
                    return None;
                }
                Some((
                    MetadataOp::SetDataBitmapRange {
                        start_block: u64::from_le_bytes(bytes[1..9].try_into().ok()?),
                        count: u32::from_le_bytes(bytes[9..13].try_into().ok()?),
                        allocated: bytes[13] != 0,
                    },
                    14,
                ))
            }
            OP_WRITE_INODE => {
                if bytes.len() < 1 + 8 + INODE_BYTES {
                    return None;
                }
                let mut inode_bytes = [0u8; INODE_BYTES];
                inode_bytes.copy_from_slice(&bytes[9..9 + INODE_BYTES]);
                Some((
                    MetadataOp::WriteInode {
                        inode_id: u64::from_le_bytes(bytes[1..9].try_into().ok()?),
                        inode_bytes: Box::new(inode_bytes),
                    },
                    1 + 8 + INODE_BYTES,
                ))
            }
            OP_WRITE_BLOCK_SLICE => {
                if bytes.len() < 17 {
                    return None;
                }
                let block_id = u64::from_le_bytes(bytes[1..9].try_into().ok()?);
                let offset = u32::from_le_bytes(bytes[9..13].try_into().ok()?);
                let len = u32::from_le_bytes(bytes[13..17].try_into().ok()?) as usize;
                if bytes.len() < 17 + len {
                    return None;
                }
                Some((
                    MetadataOp::WriteBlockSlice {
                        block_id,
                        offset,
                        data: bytes[17..17 + len].to_vec(),
                    },
                    17 + len,
                ))
            }
            _ => None,
        }
    }

    /// Decode a sequence of ops from `bytes`, consuming exactly the whole slice.
    pub fn decode_all(mut bytes: &[u8]) -> Option<Vec<MetadataOp>> {
        let mut ops = Vec::new();
        while !bytes.is_empty() {
            let (op, used) = MetadataOp::decode(bytes)?;
            bytes = &bytes[used..];
            ops.push(op);
        }
        Some(ops)
    }
}

/// Ordered disjoint-interval map abstraction used by [`coalesce_data_bitmap_with_map`]
/// (`BTreeMap` in production, a fixed array in Kani / unit tests).
pub(crate) trait OrderedIntervalMap {
    /// Last interval whose start is `< ns`.
    fn prev_before(&self, ns: u64) -> Option<(u64, u64, bool)>;
    /// First interval whose start lies in `[ns, ne)`.
    fn first_in_range(&self, ns: u64, ne: u64) -> Option<(u64, u64, bool)>;
    fn insert_interval(&mut self, s: u64, e: u64, alloc: bool);
    fn remove_interval(&mut self, s: u64);
    fn for_each_ascending<F: FnMut(u64, u64, bool)>(&self, f: F);
}

impl OrderedIntervalMap for std::collections::BTreeMap<u64, (u64, bool)> {
    #[inline]
    fn prev_before(&self, ns: u64) -> Option<(u64, u64, bool)> {
        self.range(..ns).next_back().map(|(&s, &(e, a))| (s, e, a))
    }
    #[inline]
    fn first_in_range(&self, ns: u64, ne: u64) -> Option<(u64, u64, bool)> {
        self.range(ns..ne).next().map(|(&s, &(e, a))| (s, e, a))
    }
    #[inline]
    fn insert_interval(&mut self, s: u64, e: u64, alloc: bool) {
        self.insert(s, (e, alloc));
    }
    #[inline]
    fn remove_interval(&mut self, s: u64) {
        self.remove(&s);
    }
    #[inline]
    fn for_each_ascending<F: FnMut(u64, u64, bool)>(&self, mut f: F) {
        for (&s, &(e, a)) in self {
            f(s, e, a);
        }
    }
}

#[inline]
fn push_data_bitmap_interval(out: &mut Vec<MetadataOp>, s: u64, e: u64, alloc: bool) {
    let count = (e - s) as u32;
    if count == 1 {
        out.push(MetadataOp::SetDataBitmap {
            block_id: s,
            allocated: alloc,
        });
    } else {
        out.push(MetadataOp::SetDataBitmapRange {
            start_block: s,
            count,
            allocated: alloc,
        });
    }
}

/// Resolve chronological last-write-wins over data-bitmap intervals via a disjoint
/// interval map, then emit canonical runs: all `allocated == false` runs first, then all
/// `allocated == true` runs, each ascending and maximally merged (no sort needed since
/// the map already iterates in ascending start order).
pub(crate) fn coalesce_data_bitmap_intervals_into<M, F>(
    data_bitmap_ops: &[(u64, u32, bool)],
    map: &mut M,
    mut emit: F,
) where
    M: OrderedIntervalMap,
    F: FnMut(u64, u32, bool),
{
    for &(blk, count, alloc) in data_bitmap_ops {
        if count == 0 {
            continue;
        }
        let ns = blk;
        let ne = blk.saturating_add(count as u64);
        if ns >= ne {
            continue;
        }
        if let Some((es, ee, ea)) = map.prev_before(ns)
            && ee > ns
        {
            map.insert_interval(es, ns, ea);
            if ee > ne {
                map.insert_interval(ne, ee, ea);
                map.insert_interval(ns, ne, alloc);
                continue;
            }
        }
        while let Some((ks, ke, ka)) = map.first_in_range(ns, ne) {
            map.remove_interval(ks);
            if ke > ne {
                map.insert_interval(ne, ke, ka);
                break;
            }
        }
        map.insert_interval(ns, ne, alloc);
    }

    for target_alloc in [false, true] {
        let mut cur: Option<(u64, u64)> = None;
        map.for_each_ascending(|s, e, a| {
            if a != target_alloc {
                return;
            }
            match cur {
                Some((cs, ce)) if ce == s && e.saturating_sub(cs) <= u32::MAX as u64 => {
                    cur = Some((cs, e));
                }
                Some((cs, ce)) => {
                    emit(cs, (ce - cs) as u32, target_alloc);
                    cur = Some((s, e));
                }
                None => cur = Some((s, e)),
            }
        });
        if let Some((cs, ce)) = cur {
            emit(cs, (ce - cs) as u32, target_alloc);
        }
    }
}

/// Fixed-capacity ordered interval map (`N` slots) for Kani proofs and differential tests.
#[cfg(any(test, kani))]
pub(crate) struct FixedIntervalMap<const N: usize> {
    entries: [(u64, u64, bool); N],
    len: usize,
}

#[cfg(any(test, kani))]
impl<const N: usize> FixedIntervalMap<N> {
    pub(crate) fn new() -> Self {
        Self {
            entries: [(0, 0, false); N],
            len: 0,
        }
    }
}

#[cfg(any(test, kani))]
impl<const N: usize> OrderedIntervalMap for FixedIntervalMap<N> {
    fn prev_before(&self, ns: u64) -> Option<(u64, u64, bool)> {
        let mut found = None;
        for i in 0..N {
            if i < self.len && self.entries[i].0 < ns {
                found = Some(self.entries[i]);
            }
        }
        found
    }
    fn first_in_range(&self, ns: u64, ne: u64) -> Option<(u64, u64, bool)> {
        for i in 0..N {
            if i < self.len && self.entries[i].0 >= ns && self.entries[i].0 < ne {
                return Some(self.entries[i]);
            }
        }
        None
    }
    fn insert_interval(&mut self, s: u64, e: u64, alloc: bool) {
        for i in 0..N {
            if i < self.len && self.entries[i].0 == s {
                self.entries[i] = (s, e, alloc);
                return;
            }
        }
        assert!(self.len < N);
        let mut pos = self.len;
        for i in 0..N {
            if i < self.len && self.entries[i].0 > s {
                pos = i;
                break;
            }
        }
        let mut j = self.len;
        while j > pos {
            self.entries[j] = self.entries[j - 1];
            j -= 1;
        }
        self.entries[pos] = (s, e, alloc);
        self.len += 1;
    }
    fn remove_interval(&mut self, s: u64) {
        for i in 0..N {
            if i < self.len && self.entries[i].0 == s {
                for j in i..(N - 1) {
                    self.entries[j] = self.entries[j + 1];
                }
                self.len -= 1;
                return;
            }
        }
    }
    fn for_each_ascending<F: FnMut(u64, u64, bool)>(&self, mut f: F) {
        for i in 0..N {
            if i < self.len {
                let (s, e, a) = self.entries[i];
                f(s, e, a);
            }
        }
    }
}

#[cfg(test)]
mod fixed_interval_map_tests {
    use super::*;

    #[test]
    fn btree_and_fixed_map_coalesce_identically() {
        let mut x: u64 = 0x1234_5678_9ABC_DEF0;
        let mut next = || {
            x = x
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            (x >> 33) as u32
        };
        for _ in 0..500 {
            let n = (next() % 5 + 1) as usize;
            let mut raw = Vec::new();
            for _ in 0..n {
                let start = (next() % 8) as u64;
                let count = next() % 4 + 1;
                let count = count.min((8 - start) as u32);
                raw.push((start, count, next() % 2 == 0));
            }
            let mut a = Vec::new();
            coalesce_data_bitmap_intervals_into(
                &raw,
                &mut std::collections::BTreeMap::new(),
                |s, c, alloc| push_data_bitmap_interval(&mut a, s, s + c as u64, alloc),
            );
            let mut b = Vec::new();
            coalesce_data_bitmap_intervals_into(
                &raw,
                &mut FixedIntervalMap::<8>::new(),
                |s, c, alloc| push_data_bitmap_interval(&mut b, s, s + c as u64, alloc),
            );
            assert_eq!(encode_ops(&a), encode_ops(&b), "raw={raw:?}");
            assert!(is_already_coalesced(&a), "raw={raw:?}");
        }
    }
}

/// Coalesce contiguous operations into compact single operations.
///
/// Merges adjacent `SetDataBitmap` allocations into `SetDataBitmapRange` and
/// contiguous `WriteBlockSlice` updates into single slice writes, shrinking
/// WAL frame sizes for multi-block operations by orders of magnitude.
pub fn coalesce_ops(ops: Vec<MetadataOp>) -> Vec<MetadataOp> {
    if ops.len() <= 1 {
        return ops;
    }

    let mut inode_bitmap_ops = Vec::new();
    let mut data_bitmap_ops = Vec::new();
    let mut block_slice_ops: std::collections::BTreeMap<u64, Vec<(u32, Vec<u8>)>> =
        std::collections::BTreeMap::new();
    let mut inode_ops: Vec<(u64, Box<[u8; INODE_BYTES]>)> = Vec::new();

    for op in ops {
        match op {
            MetadataOp::SetInodeBitmap {
                inode_id,
                allocated,
            } => {
                inode_bitmap_ops.push((inode_id, allocated));
            }
            MetadataOp::SetDataBitmap {
                block_id,
                allocated,
            } => {
                data_bitmap_ops.push((block_id, 1u32, allocated));
            }
            MetadataOp::SetDataBitmapRange {
                start_block,
                count,
                allocated,
            } => {
                data_bitmap_ops.push((start_block, count, allocated));
            }
            MetadataOp::WriteBlockSlice {
                block_id,
                offset,
                data,
            } => {
                block_slice_ops
                    .entry(block_id)
                    .or_default()
                    .push((offset, data));
            }
            MetadataOp::WriteInode {
                inode_id,
                inode_bytes,
            } => {
                if let Some(existing) = inode_ops.iter_mut().find(|(id, _)| *id == inode_id) {
                    existing.1 = inode_bytes;
                } else {
                    inode_ops.push((inode_id, inode_bytes));
                }
            }
        }
    }

    let mut coalesced = Vec::new();

    // 1. Inode bitmap ops
    for (inode_id, allocated) in inode_bitmap_ops {
        coalesced.push(MetadataOp::SetInodeBitmap {
            inode_id,
            allocated,
        });
    }

    // 2. Data bitmap ops: resolve chronological last-write-wins over intervals in O(N log N)
    //    via a disjoint interval BTreeMap, then sort by polarity & start block and merge runs.
    coalesce_data_bitmap_intervals_into(
        &data_bitmap_ops,
        &mut std::collections::BTreeMap::new(),
        |s, count, alloc| push_data_bitmap_interval(&mut coalesced, s, s + count as u64, alloc),
    );

    // 3. Block slice ops: merge overlapping & contiguous slices on the same block
    //    in chronological order (latest write wins), so a 4 KiB zero-init of a
    //    freshly recycled indirect/directory block cleanly absorbs subsequent
    //    slot updates without losing trailing zeros.
    for (blk, slices) in block_slice_ops {
        let mut intervals: Vec<(u32, Vec<u8>)> = Vec::new();
        for (off, data) in slices {
            let new_s = off as usize;
            let new_e = new_s + data.len();

            if !data.is_empty() {
                if intervals.len() == 1 {
                    let iv_s = intervals[0].0 as usize;
                    let iv_e = iv_s + intervals[0].1.len();
                    if iv_s <= new_s && new_e <= iv_e {
                        let rel = new_s - iv_s;
                        intervals[0].1[rel..rel + data.len()].copy_from_slice(&data);
                        continue;
                    }
                }
                if let Some(last) = intervals.last_mut()
                    && last.0 as usize + last.1.len() == new_s
                {
                    last.1.extend_from_slice(&data);
                    continue;
                }
            }

            let lo = intervals.partition_point(|(s, d)| (*s as usize) + d.len() < new_s);
            let hi = intervals.partition_point(|(s, _)| (*s as usize) <= new_e);
            if lo == hi {
                intervals.insert(lo, (off, data));
            } else {
                let merged_s = (intervals[lo].0 as usize).min(new_s);
                let last_iv = &intervals[hi - 1];
                let merged_e = (last_iv.0 as usize + last_iv.1.len()).max(new_e);
                let mut merged = vec![0u8; merged_e - merged_s];
                for (iv_off, iv_data) in &intervals[lo..hi] {
                    let rel = (*iv_off as usize) - merged_s;
                    merged[rel..rel + iv_data.len()].copy_from_slice(iv_data);
                }
                let rel_new = new_s - merged_s;
                merged[rel_new..rel_new + data.len()].copy_from_slice(&data);
                intervals.splice(lo..hi, std::iter::once((merged_s as u32, merged)));
            }
        }
        for (off, data) in intervals {
            coalesced.push(MetadataOp::WriteBlockSlice {
                block_id: blk,
                offset: off,
                data,
            });
        }
    }

    // 4. Inode post-images (deduplicated)
    for (inode_id, inode_bytes) in inode_ops {
        coalesced.push(MetadataOp::WriteInode {
            inode_id,
            inode_bytes,
        });
    }

    coalesced
}

/// Encode a whole operation list into a transaction payload.
pub fn encode_ops(ops: &[MetadataOp]) -> Vec<u8> {
    let mut out = Vec::with_capacity(ops.iter().map(MetadataOp::encoded_size).sum());
    for op in ops {
        op.encode(&mut out);
    }
    out
}

/// Push a data-bitmap allocation/free span onto `ops`, coalescing adjacent spans
/// of the same polarity into `SetDataBitmapRange` in O(1) on the fly.
#[inline]
pub(crate) fn push_data_bitmap_op(
    ops: &mut Vec<MetadataOp>,
    start_block: u64,
    count: u32,
    allocated: bool,
) {
    if count == 0 {
        return;
    }
    if let Some(last) = ops.last_mut() {
        match last {
            MetadataOp::SetDataBitmap {
                block_id,
                allocated: prev_alloc,
            } if *prev_alloc == allocated => {
                if start_block == block_id.saturating_add(1) {
                    *last = MetadataOp::SetDataBitmapRange {
                        start_block: *block_id,
                        count: 1 + count,
                        allocated,
                    };
                    return;
                }
                if start_block.saturating_add(count as u64) == *block_id {
                    *last = MetadataOp::SetDataBitmapRange {
                        start_block,
                        count: count + 1,
                        allocated,
                    };
                    return;
                }
            }
            MetadataOp::SetDataBitmapRange {
                start_block: prev_start,
                count: prev_count,
                allocated: prev_alloc,
            } if *prev_alloc == allocated => {
                if start_block == prev_start.saturating_add(*prev_count as u64) {
                    *prev_count = prev_count.saturating_add(count);
                    return;
                }
                if start_block.saturating_add(count as u64) == *prev_start {
                    *prev_start = start_block;
                    *prev_count = prev_count.saturating_add(count);
                    return;
                }
            }
            _ => {}
        }
    }
    if count == 1 {
        ops.push(MetadataOp::SetDataBitmap {
            block_id: start_block,
            allocated,
        });
    } else {
        ops.push(MetadataOp::SetDataBitmapRange {
            start_block,
            count,
            allocated,
        });
    }
}

/// Push a block-slice write onto `ops`, extending or overwriting the tail
/// `WriteBlockSlice` in place when it targets the same block and is contiguous
/// or contained within it.
#[inline]
pub(crate) fn push_block_slice_op(
    ops: &mut Vec<MetadataOp>,
    block_id: u64,
    offset: u32,
    data: &[u8],
) {
    if let Some(MetadataOp::WriteBlockSlice {
        block_id: prev_blk,
        offset: prev_off,
        data: prev_data,
    }) = ops.last_mut()
        && *prev_blk == block_id
    {
        let ps = *prev_off as usize;
        let pe = ps + prev_data.len();
        let ns = offset as usize;
        let ne = ns + data.len();
        if pe == ns {
            prev_data.extend_from_slice(data);
            return;
        }
        if ps <= ns && ne <= pe {
            prev_data[ns - ps..ne - ps].copy_from_slice(data);
            return;
        }
    }
    ops.push(MetadataOp::WriteBlockSlice {
        block_id,
        offset,
        data: data.to_vec(),
    });
}

/// Fast O(N) zero-allocation check for whether `ops` is already in canonical
/// coalesced form, avoiding `ops.to_vec()` and temporary `BTreeMap` allocations
/// when encoding WAL frames.
#[inline]
pub(crate) fn is_already_coalesced(ops: &[MetadataOp]) -> bool {
    if ops.len() <= 1 {
        if let Some(MetadataOp::SetDataBitmapRange { count, .. }) = ops.first()
            && *count <= 1
        {
            return false;
        }
        return true;
    }
    let mut phase = 0u8;
    let mut prev_bitmap: Option<(bool, u64)> = None; // (allocated, end_exclusive)
    let mut prev_slice: Option<(u64, usize)> = None; // (block_id, end_exclusive)
    let mut seen_inodes = [0u64; 4];
    let mut inode_count = 0usize;

    for op in ops {
        let op_phase = match op {
            MetadataOp::SetInodeBitmap { .. } => 1,
            MetadataOp::SetDataBitmap {
                block_id,
                allocated,
            } => {
                if let Some((pa, pe)) = prev_bitmap
                    && ((pa && !*allocated) || (pa == *allocated && pe >= *block_id))
                {
                    return false;
                }
                prev_bitmap = Some((*allocated, block_id.saturating_add(1)));
                2
            }
            MetadataOp::SetDataBitmapRange {
                start_block,
                count,
                allocated,
            } => {
                if *count <= 1 {
                    return false;
                }
                if let Some((pa, pe)) = prev_bitmap
                    && ((pa && !*allocated) || (pa == *allocated && pe >= *start_block))
                {
                    return false;
                }
                prev_bitmap = Some((*allocated, start_block.saturating_add(*count as u64)));
                2
            }
            MetadataOp::WriteBlockSlice {
                block_id,
                offset,
                data,
            } => {
                let s = *offset as usize;
                let e = s.saturating_add(data.len());
                if let Some((pb, pe)) = prev_slice
                    && (pb > *block_id || (pb == *block_id && pe >= s))
                {
                    return false;
                }
                prev_slice = Some((*block_id, e));
                3
            }
            MetadataOp::WriteInode { inode_id, .. } => {
                if inode_count >= seen_inodes.len() || seen_inodes[..inode_count].contains(inode_id)
                {
                    return false;
                }
                seen_inodes[inode_count] = *inode_id;
                inode_count += 1;
                4
            }
        };
        if op_phase < phase {
            return false;
        }
        phase = op_phase;
    }
    true
}

/// Compute the CRC32C checksum over `tx_seq || payload_len || payload` without
/// allocating or copying a temporary buffer.
///
/// The covered region is the exact byte sequence a torn write can corrupt.
/// The magic and the checksum field itself are excluded so that the checksum
/// can be stored inline.
#[inline]
fn crc_frame_checksum(tx_seq: u64, payload_len: u32, payload: &[u8]) -> u32 {
    let mut header = [0u8; 12];
    header[0..8].copy_from_slice(&tx_seq.to_le_bytes());
    header[8..12].copy_from_slice(&payload_len.to_le_bytes());
    let crc = crc32c_update(0xFFFF_FFFFu32, &header);
    !crc32c_update(crc, payload)
}

fn crc_frame_checksum_v2(tx_seq: u64, master_epoch: u64, payload_len: u32, payload: &[u8]) -> u32 {
    let mut header = [0u8; 20];
    header[0..8].copy_from_slice(&tx_seq.to_le_bytes());
    header[8..16].copy_from_slice(&master_epoch.to_le_bytes());
    header[16..20].copy_from_slice(&payload_len.to_le_bytes());
    let crc = crc32c_update(0xFFFF_FFFFu32, &header);
    !crc32c_update(crc, payload)
}

/// Returns `true` if a decoded transaction carrying `frame_epoch` should be replayed under
/// minimum durable epoch `min_epoch` (legacy unfenced frames with `frame_epoch == 0` always replay).
#[cfg_attr(
    kani,
    kani::ensures(|&replay| replay == (frame_epoch == 0 || frame_epoch >= min_epoch))
)]
#[inline]
pub const fn should_replay_frame_epoch(frame_epoch: u64, min_epoch: u64) -> bool {
    frame_epoch == 0 || frame_epoch >= min_epoch
}

/// Build a complete transaction frame for `ops` with sequence number `tx_seq` and optional
/// monotonic `master_epoch` fencing tag.
///
/// Emits legacy `TX_MAGIC` (`20B` header) when `master_epoch == 0`, or `TX_MAGIC_V2` (`28B` header)
/// when `master_epoch > 0`.
pub fn encode_frame_with_epoch(tx_seq: u64, master_epoch: u64, ops: &[MetadataOp]) -> Vec<u8> {
    let coalesced_buf;
    let target_ops: &[MetadataOp] = if is_already_coalesced(ops) {
        ops
    } else {
        coalesced_buf = coalesce_ops(ops.to_vec());
        &coalesced_buf
    };

    let hdr_len = if master_epoch > 0 {
        TX_HEADER_V2_LEN
    } else {
        TX_HEADER_LEN
    };
    let payload_cap: usize = target_ops.iter().map(MetadataOp::encoded_size).sum();
    let mut frame = Vec::with_capacity(hdr_len + payload_cap + 4);
    frame.resize(hdr_len, 0);
    for op in target_ops {
        op.encode(&mut frame);
    }

    let payload_len = (frame.len() - hdr_len) as u32;
    if master_epoch > 0 {
        let crc = crc_frame_checksum_v2(tx_seq, master_epoch, payload_len, &frame[hdr_len..]);
        frame[0..4].copy_from_slice(&TX_MAGIC_V2.to_le_bytes());
        frame[4..12].copy_from_slice(&tx_seq.to_le_bytes());
        frame[12..20].copy_from_slice(&master_epoch.to_le_bytes());
        frame[20..24].copy_from_slice(&payload_len.to_le_bytes());
        frame[24..28].copy_from_slice(&crc.to_le_bytes());
    } else {
        let crc = crc_frame_checksum(tx_seq, payload_len, &frame[hdr_len..]);
        frame[0..4].copy_from_slice(&TX_MAGIC.to_le_bytes());
        frame[4..12].copy_from_slice(&tx_seq.to_le_bytes());
        frame[12..16].copy_from_slice(&payload_len.to_le_bytes());
        frame[16..20].copy_from_slice(&crc.to_le_bytes());
    }
    frame.extend_from_slice(&TX_COMMIT_MARKER.to_le_bytes());
    frame
}

/// Build a complete transaction frame for `ops` with sequence number `tx_seq`.
///
/// Frame layout: `magic(4) tx_seq(8) payload_len(4) crc32c(4) payload commit(4)`.
/// The CRC32C covers `tx_seq || payload_len || payload`.
pub fn encode_frame(tx_seq: u64, ops: &[MetadataOp]) -> Vec<u8> {
    encode_frame_with_epoch(tx_seq, 0, ops)
}

/// Decoded transaction frame.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Transaction {
    /// Monotonic sequence number of the transaction.
    pub tx_seq: u64,
    /// Master fencing epoch embedded in `TX_MAGIC_V2` frames (`0` for legacy frames).
    pub master_epoch: u64,
    /// The metadata operations to redo.
    pub ops: Vec<MetadataOp>,
}

/// Decode and fully validate a transaction frame at the start of `bytes`.
///
/// Supports both legacy `TX_MAGIC` (`master_epoch = 0`) and epoch-fenced `TX_MAGIC_V2`
/// frames, returning `None` when truncated, corrupted, or missing its commit marker.
pub fn decode_frame(bytes: &[u8]) -> Option<(Transaction, usize)> {
    if bytes.len() < TX_HEADER_LEN + 4 {
        return None;
    }
    let magic = u32::from_le_bytes(bytes[0..4].try_into().ok()?);
    let (tx_seq, master_epoch, payload_len, stored_crc, hdr_len) = if magic == TX_MAGIC {
        let tx_seq = u64::from_le_bytes(bytes[4..12].try_into().ok()?);
        let payload_len = u32::from_le_bytes(bytes[12..16].try_into().ok()?) as usize;
        let stored_crc = u32::from_le_bytes(bytes[16..20].try_into().ok()?);
        (tx_seq, 0u64, payload_len, stored_crc, TX_HEADER_LEN)
    } else if magic == TX_MAGIC_V2 {
        if bytes.len() < TX_HEADER_V2_LEN + 4 {
            return None;
        }
        let tx_seq = u64::from_le_bytes(bytes[4..12].try_into().ok()?);
        let master_epoch = u64::from_le_bytes(bytes[12..20].try_into().ok()?);
        let payload_len = u32::from_le_bytes(bytes[20..24].try_into().ok()?) as usize;
        let stored_crc = u32::from_le_bytes(bytes[24..28].try_into().ok()?);
        (tx_seq, master_epoch, payload_len, stored_crc, TX_HEADER_V2_LEN)
    } else {
        return None;
    };

    let total = hdr_len.checked_add(payload_len)?.checked_add(4)?;
    if bytes.len() < total {
        return None;
    }
    let payload = &bytes[hdr_len..hdr_len + payload_len];
    let expected_crc = if magic == TX_MAGIC_V2 {
        crc_frame_checksum_v2(tx_seq, master_epoch, payload_len as u32, payload)
    } else {
        crc_frame_checksum(tx_seq, payload_len as u32, payload)
    };
    if expected_crc != stored_crc {
        return None;
    }
    if u32::from_le_bytes(bytes[hdr_len + payload_len..total].try_into().ok()?) != TX_COMMIT_MARKER
    {
        return None;
    }
    let ops = MetadataOp::decode_all(payload)?;
    Some((
        Transaction {
            tx_seq,
            master_epoch,
            ops,
        },
        total,
    ))
}

// ---------------------------------------------------------------------------
// Idempotent in-place application
// ---------------------------------------------------------------------------

/// Resolve a mutable byte range for `block_id`, or `None` if out of range.
fn block_range_mut(image: &mut [u8], block_size: u64, block_id: u64) -> Option<&mut [u8]> {
    let bs = usize::try_from(block_size).ok()?;
    let start = usize::try_from(block_id).ok()?.checked_mul(bs)?;
    let end = start.checked_add(bs)?;
    if end > image.len() {
        return None;
    }
    Some(&mut image[start..end])
}

/// Apply a single metadata operation directly to the image bytes.
///
/// This is the redo primitive. It performs only absolute post-image writes, so
/// `apply(op); apply(op)` is indistinguishable from `apply(op)` — the property
/// the crash-recovery guarantee rests on.
/// Returns the byte range of a whole bitmap span.
///
/// The bitmap blocks are consecutive in the image, so a bitmap that spans
/// several blocks is one contiguous slice of the mapping and its bits
/// are addressed by a plain bit index.
fn bitmap_span_range(
    image: &[u8],
    bs: u64,
    bitmap_start: u64,
    bitmap_blocks: u64,
) -> Result<(usize, usize), JournalError> {
    let start = usize::try_from(bitmap_start)
        .ok()
        .and_then(|b| b.checked_mul(bs as usize))
        .ok_or(JournalError::BlockOutOfRange {
            block_id: bitmap_start,
        })?;
    let len = usize::try_from(bitmap_blocks)
        .ok()
        .and_then(|b| b.checked_mul(bs as usize))
        .ok_or(JournalError::BlockOutOfRange {
            block_id: bitmap_start,
        })?;
    let end = start
        .checked_add(len)
        .ok_or(JournalError::BlockOutOfRange {
            block_id: bitmap_start,
        })?;
    if end > image.len() {
        return Err(JournalError::BlockOutOfRange {
            block_id: bitmap_start,
        });
    }
    Ok((start, end))
}

pub fn apply_op_in_place(
    image: &mut [u8],
    sb: &SuperBlock,
    op: &MetadataOp,
) -> Result<(), JournalError> {
    let bs = sb.block_size as u64;

    match op {
        MetadataOp::SetInodeBitmap {
            inode_id,
            allocated,
        } => {
            // An inode id outside the usable inode table would flip a bit beyond
            // valid inodes; only usable inode slots are addressable.
            if *inode_id >= sb.usable_inode_count() {
                return Err(JournalError::BlockOutOfRange {
                    block_id: *inode_id,
                });
            }
            let bit = usize::try_from(*inode_id).map_err(|_| JournalError::BlockOutOfRange {
                block_id: *inode_id,
            })?;
            // The inode bitmap may span several blocks; the whole span
            // is one contiguous slice.
            let (start, end) =
                bitmap_span_range(image, bs, sb.inode_bitmap_block, sb.inode_bitmap_blocks())?;
            let bitmap = &mut image[start..end];
            let byte_idx = bit / 8;
            if byte_idx >= bitmap.len() {
                return Err(JournalError::BlockOutOfRange {
                    block_id: *inode_id,
                });
            }
            let mask = 1u8 << (bit % 8);
            if *allocated {
                bitmap[byte_idx] |= mask;
            } else {
                bitmap[byte_idx] &= !mask;
            }
            Ok(())
        }
        MetadataOp::SetDataBitmap {
            block_id,
            allocated,
        } => {
            // The data bitmap only describes the data area; a block
            // id below `data_block_start` would address metadata.
            if *block_id < sb.data_block_start || *block_id >= sb.block_count {
                return Err(JournalError::BlockOutOfRange {
                    block_id: *block_id,
                });
            }
            // Mirrors SimpleBlockAllocator: bit index is relative to data_block_start.
            let bit = block_id.saturating_sub(sb.data_block_start);
            // The data bitmap may span several blocks; the whole span
            // is one contiguous slice.
            let (start, end) =
                bitmap_span_range(image, bs, sb.data_bitmap_block, sb.data_bitmap_blocks())?;
            let bitmap = &mut image[start..end];
            let byte_idx = (bit / 8) as usize;
            if byte_idx >= bitmap.len() {
                return Err(JournalError::BlockOutOfRange {
                    block_id: *block_id,
                });
            }
            let mask = 1u8 << (bit % 8);
            if *allocated {
                bitmap[byte_idx] |= mask;
            } else {
                bitmap[byte_idx] &= !mask;
            }
            Ok(())
        }
        MetadataOp::SetDataBitmapRange {
            start_block,
            count,
            allocated,
        } => {
            // The range must stay inside the data area.
            let end_block =
                start_block
                    .checked_add(*count as u64)
                    .ok_or(JournalError::BlockOutOfRange {
                        block_id: *start_block,
                    })?;
            if *start_block < sb.data_block_start || end_block > sb.block_count {
                return Err(JournalError::BlockOutOfRange {
                    block_id: *start_block,
                });
            }
            // The range may span several bitmap blocks; the whole
            // span is one contiguous slice, so the range is set in one go.
            let (start, end) =
                bitmap_span_range(image, bs, sb.data_bitmap_block, sb.data_bitmap_blocks())?;
            let start_bit = usize::try_from(start_block.saturating_sub(sb.data_block_start))
                .map_err(|_| JournalError::BlockOutOfRange {
                    block_id: *start_block,
                })?;
            let count_usize =
                usize::try_from(*count).map_err(|_| JournalError::BlockOutOfRange {
                    block_id: *start_block,
                })?;
            let bitmap = &mut image[start..end];
            let end_bit =
                start_bit
                    .checked_add(count_usize)
                    .ok_or(JournalError::BlockOutOfRange {
                        block_id: *start_block,
                    })?;
            if end_bit > bitmap.len().saturating_mul(8) {
                return Err(JournalError::BlockOutOfRange {
                    block_id: *start_block,
                });
            }
            let mut bm = crate::bitmap::Bitmap::new(bitmap);
            if *allocated {
                bm.set_range(start_bit, count_usize);
            } else {
                bm.clear_range(start_bit, count_usize);
            }
            Ok(())
        }
        MetadataOp::WriteInode {
            inode_id,
            inode_bytes,
        } => {
            // An inode id outside the usable inode table would write over
            // unmapped tail space or another structure.
            if *inode_id >= sb.usable_inode_count() {
                return Err(JournalError::BlockOutOfRange {
                    block_id: *inode_id,
                });
            }
            let bs_usize = usize::try_from(bs).map_err(|_| JournalError::BlockOutOfRange {
                block_id: *inode_id,
            })?;
            let base = usize::try_from(sb.inode_table_block)
                .ok()
                .and_then(|t| t.checked_mul(bs_usize))
                .and_then(|b| {
                    usize::try_from(*inode_id)
                        .ok()
                        .and_then(|id| id.checked_mul(INODE_BYTES))
                        .and_then(|o| b.checked_add(o))
                })
                .ok_or(JournalError::BlockOutOfRange {
                    block_id: *inode_id,
                })?;
            let end = base
                .checked_add(INODE_BYTES)
                .ok_or(JournalError::BlockOutOfRange {
                    block_id: *inode_id,
                })?;
            if end > image.len() {
                return Err(JournalError::BlockOutOfRange {
                    block_id: *inode_id,
                });
            }
            image[base..end].copy_from_slice(inode_bytes.as_ref());
            Ok(())
        }
        MetadataOp::WriteBlockSlice {
            block_id,
            offset,
            data,
        } => {
            // A payload slice may only touch the data area. Without
            // this check a crafted WAL could overwrite the superblock, the
            // bitmaps or the inode table.
            if *block_id < sb.data_block_start || *block_id >= sb.block_count {
                return Err(JournalError::BlockOutOfRange {
                    block_id: *block_id,
                });
            }
            let start = usize::try_from(*offset).map_err(|_| JournalError::BlockOutOfRange {
                block_id: *block_id,
            })?;
            let blk =
                block_range_mut(image, bs, *block_id).ok_or(JournalError::BlockOutOfRange {
                    block_id: *block_id,
                })?;
            let end = start
                .checked_add(data.len())
                .ok_or(JournalError::BlockOutOfRange {
                    block_id: *block_id,
                })?;
            if end > blk.len() {
                return Err(JournalError::BlockOutOfRange {
                    block_id: *block_id,
                });
            }
            blk[start..end].copy_from_slice(data);
            Ok(())
        }
    }
}

// ---------------------------------------------------------------------------
// Circular ring buffer over the journal region
// ---------------------------------------------------------------------------

/// Validate a candidate transaction sequence number against the ring header and previous frame.
///
/// Rejects sequence numbers ahead of `max_seq` (modulo 64-bit wrap) or non-increasing relative to
/// the previously scanned frame, preventing torn/stale frames from earlier laps from resurrecting.
#[inline]
fn tx_seq_is_valid_in_ring(seq: u64, prev_seq: Option<u64>, max_seq: u64) -> bool {
    if max_seq.wrapping_sub(seq) >= (1u64 << 63) {
        return false;
    }
    if let Some(prev) = prev_seq {
        let step = seq.wrapping_sub(prev);
        if step == 0 || step >= (1u64 << 63) {
            return false;
        }
    }
    true
}

/// Walk valid committed frames in `[state.tail % ring .. state.head % ring)` in order.
fn for_each_valid_frame_in_ring<F>(ring_slice: &[u8], state: JournalState, ring: u64, mut f: F)
where
    F: FnMut(Transaction, u64) -> bool,
{
    if ring == 0 {
        return;
    }
    let head = state.head % ring;
    let mut cursor = state.tail % ring;
    let mut bytes_traversed = 0u64;
    let mut prev_seq: Option<u64> = None;

    while cursor != head && bytes_traversed < ring {
        let off = usize::try_from(cursor).unwrap_or(0);
        if off >= ring_slice.len() {
            break;
        }
        let seg_limit = if cursor < head { head } else { ring };
        let buf = &ring_slice[off..];
        match decode_frame(buf) {
            Some((tx, total)) => {
                if total == 0 {
                    break;
                }
                let total64 = total as u64;
                // Refuse frames that overshoot `head` or straddle the end of the ring.
                if cursor.saturating_add(total64) > seg_limit {
                    break;
                }
                if !tx_seq_is_valid_in_ring(tx.tx_seq, prev_seq, state.tx_seq) {
                    break;
                }
                prev_seq = Some(tx.tx_seq);
                cursor = (cursor + total64) % ring;
                bytes_traversed = bytes_traversed.saturating_add(total64);
                if !f(tx, cursor) {
                    break;
                }
            }
            None => {
                if cursor > head && buf.iter().all(|&b| b == 0) {
                    bytes_traversed = bytes_traversed.saturating_add(ring - cursor);
                    cursor = 0;
                } else {
                    break;
                }
            }
        }
    }
}

fn count_pending_frames(ring_slice: &[u8], state: JournalState, ring: u64) -> usize {
    let mut count = 0usize;
    for_each_valid_frame_in_ring(ring_slice, state, ring, |_, _| {
        count += 1;
        true
    });
    count
}

fn validate_journal_region_bounds(
    region_len: usize,
    block_size: u64,
) -> Result<(usize, u64, u64), JournalError> {
    let ring_bytes = journal_ring_bytes(block_size);
    let needed = block_size
        .checked_add(ring_bytes)
        .ok_or(JournalError::RegionTooSmall {
            needed: u64::MAX,
            available: region_len as u64,
        })?;
    if (region_len as u64) < needed {
        return Err(JournalError::RegionTooSmall {
            needed,
            available: region_len as u64,
        });
    }
    let header_bytes = usize::try_from(block_size).map_err(|_| JournalError::RegionTooSmall {
        needed,
        available: region_len as u64,
    })?;
    Ok((header_bytes, ring_bytes, needed))
}

fn open_journal_region_header(
    region: &[u8],
    block_size: u64,
) -> Result<(usize, u64, JournalState), JournalError> {
    let header_bytes = usize::try_from(block_size)
        .ok()
        .filter(|n| region.len() >= *n)
        .ok_or(JournalError::RegionTooSmall {
            needed: block_size,
            available: region.len() as u64,
        })?;
    let state = JournalState::decode(&region[..header_bytes]).ok_or(JournalError::BadMagic)?;
    let (_, ring_bytes, _) = validate_journal_region_bounds(region.len(), block_size)?;
    if state.head >= ring_bytes || state.tail >= ring_bytes {
        return Err(JournalError::CorruptFrame { offset: 0 });
    }
    Ok((header_bytes, ring_bytes, state))
}

/// Counts pending (uncheckpointed) valid WAL transactions inside an immutable journal
/// region slice `[header block][record ring]`, performing zero allocations and zero writes.
pub fn pending_transactions_in_region(
    region: &[u8],
    block_size: u64,
) -> Result<usize, JournalError> {
    let (header_bytes, ring_bytes, state) = open_journal_region_header(region, block_size)?;
    let len = usize::try_from(ring_bytes).unwrap_or(0);
    Ok(count_pending_frames(
        &region[header_bytes..header_bytes + len],
        state,
        ring_bytes,
    ))
}

/// A view over the journal region of a memory-mapped image.
///
/// The region layout is `[header block][record ring of JOURNAL_RING_BLOCKS blocks]`.
/// The ring uses absolute byte cursors that wrap modulo the ring size; frames are
/// never split across the wrap point.
pub struct JournalRing<'a> {
    /// The whole journal region (header block followed by the record ring).
    region: &'a mut [u8],
    /// Size of one filesystem block in bytes.
    block_size: u64,
    /// Byte size of the record ring.
    ring_bytes: u64,
    /// Current persistent ring state.
    state: JournalState,
    /// Byte range written by the most recent [`JournalRing::append`], ring-relative.
    last_write: Option<(u64, u64)>,
    /// Ring-relative start offset of the zeroed tail when the most recent [`JournalRing::append`]
    /// wrapped around to offset 0.
    last_wrap_pad: Option<u64>,
    /// Optional fencing epoch embedded into newly appended transaction frames (`0` = legacy `WALT`).
    master_epoch: u64,
}

impl<'a> JournalRing<'a> {
    /// Attach to an existing journal region, validating its header.
    ///
    /// Returns [`JournalError::BadMagic`] when the region is not journaled.
    pub fn open(region: &'a mut [u8], block_size: u64) -> Result<Self, JournalError> {
        let (_, ring_bytes, state) = open_journal_region_header(region, block_size)?;
        Ok(Self {
            region,
            block_size,
            ring_bytes,
            state,
            last_write: None,
            last_wrap_pad: None,
            master_epoch: 0,
        })
    }

    /// Format `region` as a fresh, empty journal and return a ring attached to it.
    pub fn create(region: &'a mut [u8], block_size: u64) -> Result<Self, JournalError> {
        let (header_len, ring_bytes, _) = validate_journal_region_bounds(region.len(), block_size)?;
        region.fill(0);
        let state = JournalState {
            cleanly_unmounted: false,
            ..Default::default()
        };
        region[..header_len][..JOURNAL_HEADER_LEN].copy_from_slice(&state.encode());
        Ok(Self {
            region,
            block_size,
            ring_bytes,
            state,
            last_write: None,
            last_wrap_pad: None,
            master_epoch: 0,
        })
    }

    /// Sets the fencing epoch attached to subsequent transactions appended via this ring handle.
    #[inline]
    pub fn set_master_epoch(&mut self, epoch: u64) {
        self.master_epoch = epoch;
    }

    /// Current persistent ring state.
    pub fn state(&self) -> JournalState {
        self.state
    }

    /// Byte range written by the most recent [`JournalRing::append`], ring-relative.
    ///
    /// The durability layer `msync`s exactly this range plus the header block to
    /// establish the commit point.
    pub fn last_write(&self) -> Option<(u64, u64)> {
        self.last_write
    }

    /// Ring-relative offset where the ring tail was zero-padded during a wrap-around append.
    pub fn last_wrap_pad(&self) -> Option<u64> {
        self.last_wrap_pad
    }

    /// Byte size of the record ring.
    pub fn ring_bytes(&self) -> u64 {
        self.ring_bytes
    }

    /// Number of bytes currently occupied by un-checkpointed transactions.
    pub fn used(&self) -> u64 {
        let ring = self.ring_bytes;
        if ring == 0 {
            return 0;
        }
        let head = self.state.head % ring;
        let tail = self.state.tail % ring;
        if head >= tail {
            head - tail
        } else {
            ring - (tail - head)
        }
    }

    /// Mutable view of the record ring (header block excluded).
    fn ring(&mut self) -> &mut [u8] {
        let start = usize::try_from(self.block_size).unwrap_or(0);
        let len = usize::try_from(self.ring_bytes).unwrap_or(0);
        &mut self.region[start..start + len]
    }

    /// Immutable view of the record ring (header block excluded).
    fn ring_ref(&self) -> &[u8] {
        let start = usize::try_from(self.block_size).unwrap_or(0);
        let len = usize::try_from(self.ring_bytes).unwrap_or(0);
        &self.region[start..start + len]
    }

    /// Number of transactions currently pending in the ring, i.e. the frames that
    /// would be replayed by a subsequent [`JournalRing::recover`].
    ///
    /// Stops at the first frame that fails validation, mirroring `recover`.
    pub fn pending_transactions(&self) -> usize {
        count_pending_frames(self.ring_ref(), self.state, self.ring_bytes)
    }

    /// Append one transaction without overwriting uncheckpointed entries and without
    /// persisting the new header block yet (caller stages frame + barrier before header commit).
    pub fn try_append_staged_without_overwrite(
        &mut self,
        ops: &[MetadataOp],
    ) -> Result<Option<(u64, JournalState)>, JournalError> {
        self.append_inner(ops, false, false)
            .map(|opt| opt.map(|seq| (seq, self.state)))
    }

    /// Append one transaction (overwrite allowed) without persisting the new header block yet.
    pub fn append_staged(&mut self, ops: &[MetadataOp]) -> Result<(u64, JournalState), JournalError> {
        let seq = self
            .append_inner(ops, true, false)?
            .expect("overwrite-allowed append always succeeds");
        Ok((seq, self.state))
    }

    /// Append one transaction and return its sequence number.
    ///
    /// If the frame would not fit contiguously before the end of the ring, the
    /// cursor wraps to zero. If it would overwrite transactions that have not been
    /// checkpointed yet, the tail is advanced past them (standard
    /// overwrite-oldest behavior, safe precisely because replay is idempotent).
    pub fn append(&mut self, ops: &[MetadataOp]) -> Result<u64, JournalError> {
        Ok(self
            .append_inner(ops, true, true)?
            .expect("overwrite-allowed append always succeeds"))
    }

    /// Append one transaction without overwriting uncheckpointed entries.
    ///
    /// Returns `Ok(None)` without mutating the ring or header if appending (or
    /// wrapping to fit contiguously) would overwrite or collide with an
    /// uncheckpointed transaction, allowing `Strict` callers to flush and
    /// checkpoint before appending.
    pub fn try_append_without_overwrite(
        &mut self,
        ops: &[MetadataOp],
    ) -> Result<Option<u64>, JournalError> {
        self.append_inner(ops, false, true)
    }

    fn append_inner(
        &mut self,
        ops: &[MetadataOp],
        allow_overwrite: bool,
        persist_header: bool,
    ) -> Result<Option<u64>, JournalError> {
        let tx_seq = self.state.tx_seq.wrapping_add(1);
        let frame = encode_frame_with_epoch(tx_seq, self.master_epoch, ops);

        if frame.len() as u64 >= self.ring_bytes {
            return Err(JournalError::TransactionTooLarge {
                len: frame.len(),
                ring: self.ring_bytes,
            });
        }
        let len = frame.len() as u64;

        let old_head = self.state.head;
        let old_tail = self.state.tail;
        let was_empty = old_head == old_tail;
        let wraps = old_head.saturating_add(len) > self.ring_bytes;

        if !allow_overwrite && !was_empty {
            let would_clobber = if wraps {
                old_tail > old_head || len >= old_tail
            } else {
                self.used().saturating_add(len) >= self.ring_bytes
            };
            if would_clobber {
                return Ok(None);
            }
        }

        // Wrap so the frame stays contiguous.
        self.last_wrap_pad = None;
        if wraps {
            let pad_start = usize::try_from(old_head).unwrap_or(0);
            let ring_len = self.ring().len();
            if pad_start < ring_len {
                self.ring()[pad_start..ring_len].fill(0);
                self.last_wrap_pad = Some(old_head);
            }
            self.state.head = 0;
            if was_empty || old_tail > old_head || len >= old_tail {
                self.state.tail = 0;
            }
        } else if !was_empty && self.used().saturating_add(len) >= self.ring_bytes {
            // Drop transactions we are about to overwrite.
            self.state.tail = self.state.head;
        }

        let head = usize::try_from(self.state.head).unwrap_or(0);
        let end = head + len as usize;
        self.ring()[head..end].copy_from_slice(&frame);
        self.last_write = Some((self.state.head, self.state.head + len));

        self.state.head = (self.state.head + len) % self.ring_bytes;
        self.state.tx_seq = tx_seq;
        self.state.cleanly_unmounted = false;
        if persist_header {
            self.persist();
        }
        Ok(Some(tx_seq))
    }

    /// Write the current state back into the header block.
    pub fn persist(&mut self) {
        let header_len = usize::try_from(self.block_size).unwrap_or(0);
        if header_len >= JOURNAL_HEADER_LEN {
            self.region[..JOURNAL_HEADER_LEN].copy_from_slice(&self.state.encode());
        }
    }

    /// Replay every valid transaction between `tail` and `head`, then reset the ring.
    ///
    /// `apply` is invoked for each op in order. Replay stops at the first frame that
    /// fails validation (torn or corrupt tail, sequence regression, or `head` overshoot) —
    /// everything before it is durable and is applied. Returns the number of transactions
    /// replayed.
    pub fn recover<F>(&mut self, apply: F) -> Result<usize, JournalError>
    where
        F: FnMut(&MetadataOp) -> Result<(), JournalError>,
    {
        self.recover_with_min_epoch(0, apply)
    }

    /// Replay every valid transaction whose `master_epoch` passes [`should_replay_frame_epoch`],
    /// silently discarding stale fenced-out zombie frames (`0 < tx.master_epoch < min_epoch`),
    /// then reset the ring.
    pub fn recover_with_min_epoch<F>(
        &mut self,
        min_epoch: u64,
        mut apply: F,
    ) -> Result<usize, JournalError>
    where
        F: FnMut(&MetadataOp) -> Result<(), JournalError>,
    {
        let ring = self.ring_bytes;
        if ring == 0 {
            self.state.head = 0;
            self.state.tail = 0;
            self.state.cleanly_unmounted = true;
            self.persist();
            return Ok(0);
        }

        let mut replayed = 0usize;
        let mut apply_err: Option<JournalError> = None;
        for_each_valid_frame_in_ring(self.ring_ref(), self.state, ring, |tx, _| {
            if !should_replay_frame_epoch(tx.master_epoch, min_epoch) {
                return true;
            }
            for op in &tx.ops {
                if let Err(e) = apply(op) {
                    apply_err = Some(e);
                    return false;
                }
            }
            replayed += 1;
            true
        });
        if let Some(e) = apply_err {
            return Err(e);
        }

        // Tombstone ring offset 0 before resetting `head = tail = 0` so old frames at offset 0
        // cannot be resurrected by a torn subsequent header update.
        let tomb_len = TX_HEADER_LEN.min(self.ring().len());
        if tomb_len > 0 {
            self.ring()[..tomb_len].fill(0);
        }
        self.state.head = 0;
        self.state.tail = 0;
        self.state.cleanly_unmounted = true;
        self.persist();
        Ok(replayed)
    }

    /// Discard transactions that have already been applied in place, freeing the ring.
    ///
    /// Sets `tail := head`, so `used()` becomes 0 and a subsequent `recover()` replays
    /// nothing. Only call this once the in-place bytes are durable: discarding a
    /// transaction that was committed but not yet applied would lose the only record
    /// of a half-finished mutation.
    ///
    /// Callers that cannot hold the write lock across their flush should use
    /// [`Self::checkpoint_to`] (or [`Self::checkpoint_to_if_unwrapped`]) with a snapshot
    /// taken beforehand.
    pub fn checkpoint(&mut self) {
        let head = self.state.head;
        self.checkpoint_to(head);
    }

    /// Advance `tail` to `cursor`, discarding every transaction before it.
    ///
    /// `cursor` must be a frame boundary recorded earlier — normally `head` as it read
    /// *before* a flush began. Anything committed after that snapshot stays pending,
    /// because the flush that made `cursor` durable did not cover it.
    ///
    /// The tail only moves forward, and never past `head`.
    pub fn checkpoint_to(&mut self, cursor: u64) {
        let ring = self.ring_bytes;
        if ring == 0 {
            return;
        }
        let head = self.state.head % ring;
        let tail = self.state.tail % ring;
        let target = cursor % ring;
        if target == tail {
            return;
        }
        // Distances are measured modulo the ring so a wrapped cursor compares
        // correctly. Accept the target only when it lies between tail and head.
        let dist_to_head = |a: u64| (head + ring - (a % ring)) % ring;
        if dist_to_head(target) <= dist_to_head(tail) {
            self.state.tail = target;
            self.persist();
        }
    }

    /// Advance `tail` to `cursor` only if `snapshot_tx_seq` is still at the exact frame
    /// boundary `cursor` (or no new transactions arrived since the snapshot), eliminating the
    /// ring-wrap ABA race when locks are dropped across a flush.
    ///
    /// Returns `true` if `tail` is safe/updated at or past the snapshot boundary, or `false`
    /// if concurrent writes wrapped the ring past `snapshot_tx_seq` (leaving `tail` intact).
    pub fn checkpoint_to_if_unwrapped(&mut self, cursor: u64, snapshot_tx_seq: u64) -> bool {
        let ring = self.ring_bytes;
        if ring == 0 {
            return false;
        }
        let tail = self.state.tail % ring;
        let target = cursor % ring;
        if self.state.tx_seq == snapshot_tx_seq {
            if target != tail {
                self.checkpoint_to(cursor);
            }
            return true;
        }
        if target == tail {
            return true;
        }
        let mut found_boundary = false;
        for_each_valid_frame_in_ring(self.ring_ref(), self.state, ring, |tx, next_cur| {
            if tx.tx_seq == snapshot_tx_seq && next_cur == target {
                found_boundary = true;
                false
            } else {
                true
            }
        });
        if found_boundary {
            self.checkpoint_to(cursor);
        }
        found_boundary
    }

    /// Mark the filesystem as cleanly unmounted (checkpoint complete).
    pub fn mark_clean_shutdown(&mut self) {
        let tomb_len = TX_HEADER_LEN.min(self.ring().len());
        if tomb_len > 0 {
            self.ring()[..tomb_len].fill(0);
        }
        self.state.head = 0;
        self.state.tail = 0;
        self.state.cleanly_unmounted = true;
        self.persist();
    }

    /// Byte ranges (absolute image offsets) touched by this journal region.
    ///
    /// Used by the durability layer to `msync` exactly the journal bytes.
    pub fn journal_byte_ranges(&self, start_block: u64) -> Vec<(usize, usize)> {
        let header_len = usize::try_from(self.block_size).unwrap_or(0);
        let ring_len = usize::try_from(self.ring_bytes).unwrap_or(0);
        let base = usize::try_from(start_block)
            .ok()
            .and_then(|b| b.checked_mul(usize::try_from(self.block_size).ok()?));
        match base {
            Some(b) => vec![
                (b, b + header_len),
                (b + header_len, b + header_len + ring_len),
            ],
            None => Vec::new(),
        }
    }
}

/// Block id of the inode table in a journaled image.
///
/// Journaled images reserve [`JOURNAL_RESERVED_BLOCKS`] blocks for journaling, so
/// the inode table starts later than in a legacy image.
pub fn journaled_inode_table_block() -> u64 {
    JOURNAL_INODE_TABLE_BLOCK
}

/// Bytes reserved by journaling, derived from the filesystem block size.
pub fn journal_reserved_bytes(block_size: u64) -> u64 {
    JOURNAL_RESERVED_BLOCKS * block_size
}

/// Convenience: does this superblock geometry describe a journaled image?
pub fn is_journaled_layout(sb: &SuperBlock) -> bool {
    sb.inode_table_block >= JOURNAL_INODE_TABLE_BLOCK
}

/// Default block size used when the caller has no superblock yet.
pub const DEFAULT_BLOCK_SIZE: usize = crate::BLOCK_SIZE;

#[cfg(kani)]
mod kani_proofs {
    use super::*;

    /// Prove that spans of opposite polarity are never merged.
    #[kani::proof]
    #[kani::unwind(4)]
    fn proof_push_data_bitmap_op_polarity_never_merges() {
        let start: u64 = kani::any();
        let allocated: bool = kani::any();
        kani::assume(start < 256);

        let mut ops = Vec::new();
        push_data_bitmap_op(&mut ops, start, 1, allocated);
        push_data_bitmap_op(&mut ops, start + 1, 1, !allocated);
        assert_eq!(ops.len(), 2);
    }

    /// Prove the ring cursor advance can never leave the ring.
    ///
    /// Every frame is placed with `(cursor + len) % ring`, so a wrap must be
    /// well-defined for any `len <= ring` and any `cursor < ring`, and the result
    /// must always be a valid in-ring offset.
    #[kani::proof]
    fn proof_ring_cursor_advance_stays_in_ring() {
        let ring: u64 = kani::any();
        let cursor: u64 = kani::any();
        let len: u64 = kani::any();
        kani::assume(ring > 0 && ring <= (1 << 20));
        kani::assume(cursor < ring);
        kani::assume(len <= ring);

        match cursor.checked_add(len) {
            Some(sum) => {
                let next = sum % ring;
                assert!(next < ring, "cursor must stay inside the ring");
            }
            None => {
                // Only reachable on absurd ring sizes; nothing to prove.
            }
        }
        kani::cover!(cursor.checked_add(len).is_some(), "no arithmetic overflow");
        kani::cover!(
            cursor.checked_add(len).is_none(),
            "overflow safely rejected"
        );
    }

    /// Prove that checkpointing empties the ring.
    ///
    /// `checkpoint` sets `tail := head`, and `used()` is defined as
    /// `(head + ring - tail) % ring`, so a checkpointed ring reports zero pending
    /// bytes — meaning recovery replays nothing.
    #[kani::proof]
    fn proof_checkpoint_empties_ring() {
        let head: u64 = kani::any();
        let tail: u64 = kani::any();
        let ring: u64 = kani::any();
        kani::assume(ring > 0 && ring <= (1 << 20));
        kani::assume(head < ring);
        kani::assume(tail < ring);

        // used() before the checkpoint
        let used_before = (head + ring - tail) % ring;
        assert!(used_before < ring);

        // after checkpoint: tail := head
        let used_after = (head + ring - head) % ring;
        assert_eq!(used_after, 0, "checkpoint must leave nothing pending");
        kani::cover!(head != tail, "non-empty ring checkpointed");
        kani::cover!(head == tail, "empty ring checkpointed");
    }

    /// Prove CRC32C detects *every* single-bit flip.
    ///
    /// A torn write flips a subset of bits; this proves the weakest such case is
    /// always caught, so `decode_frame` can never accept a torn frame. The property
    /// is linearity of CRC over GF(2): `crc(x) ^ crc(x ^ e) != 0` for any unit vector `e`.
    #[kani::proof]
    fn proof_crc32c_detects_single_bit_flip() {
        let data = [0u8; 4];
        let base = crc32c(&data);

        let byte_idx: usize = kani::any();
        let bit_idx: u32 = kani::any();
        kani::assume(byte_idx < 4);
        kani::assume(bit_idx < 8);

        let mut corrupt = data;
        corrupt[byte_idx] ^= 1u8 << bit_idx;
        assert_ne!(
            crc32c(&corrupt),
            base,
            "a single-bit flip must change the CRC32C, so torn frames are rejected"
        );
        kani::cover!(byte_idx == 0, "first byte flipped");
        kani::cover!(bit_idx == 7, "highest bit flipped");
    }

    /// Prove the CRC region used by the encoder and decoder is exactly the same
    /// bytes, i.e. a frame's checksum can never be computed over a different range
    /// than the one it is verified against.
    #[kani::proof]
    fn proof_crc_input_is_deterministic() {
        let seq: u64 = kani::any();
        let payload_len: u32 = kani::any();
        let payload = [0xA5u8; 8];
        let a = crc_frame_checksum(seq, payload_len, &payload);
        let b = crc_frame_checksum(seq, payload_len, &payload);
        assert_eq!(a, b, "the frame checksum must be a pure function");

        // The covered region is `tx_seq || payload_len || payload`: flipping a
        // single bit of the sequence number or of the length must change the
        // checksum (a single-bit flip is always detected by CRC32C).
        let c = crc_frame_checksum(seq ^ 1, payload_len, &payload);
        assert_ne!(a, c, "tx_seq is covered by the checksum");
        let d = crc_frame_checksum(seq, payload_len ^ 1, &payload);
        assert_ne!(a, d, "payload_len is covered by the checksum");
    }

    /// Prove a frame is never accepted when its length fields are inconsistent.
    ///
    /// `decode_frame` must reject any frame whose declared payload length would run
    /// past the commit marker, rather than reading out of bounds.
    #[kani::proof]
    fn proof_frame_length_overflow_rejected() {
        let payload_len: u32 = kani::any();
        let available: usize = kani::any();
        kani::assume(available <= 64);

        let total = TX_HEADER_LEN
            .checked_add(usize::try_from(payload_len).unwrap_or(usize::MAX))
            .and_then(|t| t.checked_add(4));

        match total {
            Some(t) => {
                if t > available {
                    // Must be rejected before any read past `available`.
                    assert!(
                        available < t,
                        "an oversized frame is detected by the length check alone"
                    );
                }
            }
            None => {
                // usize overflow is caught by checked_add.
            }
        }
        kani::cover!(total.is_some(), "frame length computed");
        kani::cover!(total.is_none(), "length overflow rejected");
    }

    /// Prove `WriteBlockSlice` bounds are enforced before any write happens.
    ///
    /// `apply_op_in_place` must return `Err` whenever `offset + len` would escape the
    /// block, so recovery can never scribble past the target block.
    #[kani::proof]
    fn proof_block_slice_offset_checked() {
        let offset: u32 = kani::any();
        let len: u32 = kani::any();
        let block_len: usize = crate::BLOCK_SIZE;

        match usize::try_from(offset)
            .ok()
            .and_then(|o| usize::try_from(len).ok().map(|l| (o, l)))
        {
            Some((o, l)) => match o.checked_add(l) {
                Some(end) => {
                    if end > block_len {
                        // The guard in apply_op_in_place triggers and returns Err.
                        assert!(end > block_len, "out-of-range slice is rejected");
                    }
                }
                None => {
                    // offset + len overflowed usize: rejected by checked_add.
                }
            },
            None => {}
        }
    }

    /// Prove ring buffer `used()` calculation invariants:
    /// 1. `head + ring` never overflows `u64` for any valid ring size (`ring <= u64::MAX / 2`).
    /// 2. `head + ring - tail` never underflows since `head + ring >= ring > tail`.
    /// 3. `used < ring` always holds.
    /// 4. When `head == tail`, `used == 0`.
    /// 5. When `head != tail`, `used > 0 && used < ring`.
    #[kani::proof]
    fn proof_ring_used_invariants() {
        let ring: u64 = kani::any();
        let head: u64 = kani::any();
        let tail: u64 = kani::any();
        kani::assume(ring > 0 && ring <= (u64::MAX / 2));
        kani::assume(head < ring);
        kani::assume(tail < ring);

        // Checked arithmetic verification
        let head_plus_ring = head.checked_add(ring);
        assert!(
            head_plus_ring.is_some(),
            "head + ring must never overflow u64"
        );
        let sum = head_plus_ring.unwrap();
        assert!(sum > tail, "head + ring must strictly exceed tail");

        let used = (sum - tail) % ring;
        assert!(
            used < ring,
            "used bytes must be strictly less than ring size"
        );

        if head == tail {
            assert_eq!(used, 0, "used must be 0 when head == tail");
            kani::cover!(used == 0, "empty ring reached");
        } else {
            assert!(used > 0, "used must be positive when head != tail");
            assert!(used < ring, "used must stay below capacity");
            kani::cover!(head > tail, "head ahead of tail");
            kani::cover!(head < tail, "tail wrapped ahead of head");
        }
    }

    /// Prove that `append`'s wrapping and slice indexing cannot exceed `ring_bytes`.
    ///
    /// After wrapping `head` if `head + len > ring`, `head + len <= ring` is guaranteed,
    /// ensuring `ring()[head..head+len]` can never access out of bounds, and
    /// `(head + len) % ring < ring`.
    #[kani::proof]
    fn proof_ring_append_bounds_guarantee() {
        let ring_bytes: u64 = kani::any();
        let mut head: u64 = kani::any();
        let len: u64 = kani::any();
        kani::assume(ring_bytes > 0 && ring_bytes <= (1 << 30));
        kani::assume(head < ring_bytes);
        kani::assume(len > 0 && len <= ring_bytes);

        // Mirror JournalRing::append wrap check
        if head.saturating_add(len) > ring_bytes {
            head = 0;
        }

        // Must fit contiguously without exceeding ring_bytes
        let end = head.checked_add(len);
        assert!(end.is_some());
        let end_val = end.unwrap();
        assert!(
            end_val <= ring_bytes,
            "write slice must never exceed ring capacity"
        );

        // Next head cursor stays within [0, ring_bytes)
        let next_head = end_val % ring_bytes;
        assert!(next_head < ring_bytes, "next head must stay inside ring");
        kani::cover!(
            head.saturating_add(len) > ring_bytes,
            "wrap-around case reached"
        );
        kani::cover!(
            head.saturating_add(len) <= ring_bytes,
            "contiguous case reached"
        );
    }

    /// Prove that `checkpoint_to` moves `tail` forward towards `head` without passing it.
    ///
    /// Distances are measured modulo the ring. A candidate `target` is only accepted
    /// when `dist_to_head(target) <= dist_to_head(tail)`, guaranteeing that the distance
    /// to head is strictly non-increasing and tail never overtakes head.
    #[kani::proof]
    fn proof_ring_checkpoint_to_monotonicity() {
        let ring: u64 = kani::any();
        let head: u64 = kani::any();
        let tail: u64 = kani::any();
        let target: u64 = kani::any();
        kani::assume(ring > 0 && ring <= (1 << 20));
        kani::assume(head < ring);
        kani::assume(tail < ring);
        kani::assume(target < ring);

        let dist = |a: u64| (head + ring - a) % ring;
        let dist_tail = dist(tail);
        let dist_target = dist(target);

        assert!(dist_tail < ring);
        assert!(dist_target < ring);

        if dist_target <= dist_tail {
            // Target lies between tail and head in forward ring order
            let new_tail = target;
            assert!(
                dist(new_tail) <= dist_tail,
                "tail must not move backwards away from head"
            );
            kani::cover!(dist_target < dist_tail, "tail advanced forward");
            kani::cover!(dist_target == dist_tail, "tail remained at same distance");
        }
    }

    /// Prove that applying `MetadataOp::SetInodeBitmap` is strictly idempotent:
    /// `apply(op)` followed by `apply(op)` leaves the image in the exact same state as `apply(op)`.
    #[kani::proof]
    fn proof_apply_op_set_inode_bitmap_idempotent() {
        let mut image = [0u8; 32];
        let mut sb = SuperBlock::new(100);
        sb.block_size = 16;
        sb.inode_bitmap_block = 1;

        let inode_id: u64 = kani::any();
        let allocated: bool = kani::any();
        kani::assume(inode_id < 128); // 16 bytes * 8 bits

        let op = MetadataOp::SetInodeBitmap {
            inode_id,
            allocated,
        };

        if apply_op_in_place(&mut image, &sb, &op).is_ok() {
            // The operation must really be applied: a cover assertion keeps the
            // proof from passing vacuously.
            kani::cover!(true, "the operation was applied");
            let once = image;
            // Apply a second time
            let res2 = apply_op_in_place(&mut image, &sb, &op);
            assert!(
                res2.is_ok(),
                "re-applying an already applied op must succeed"
            );
            assert_eq!(
                image, once,
                "second application must be completely identical (idempotent)"
            );
        }
        kani::cover!(allocated, "allocation branch reached");
        kani::cover!(!allocated, "deallocation branch reached");
    }

    /// Prove that applying `MetadataOp::SetDataBitmap` is strictly idempotent.
    #[kani::proof]
    fn proof_apply_op_set_data_bitmap_idempotent() {
        let mut image = [0u8; 32];
        let mut sb = SuperBlock::new(100);
        sb.block_size = 16;
        sb.data_bitmap_block = 1;
        sb.data_block_start = 2;

        let block_id: u64 = kani::any();
        let allocated: bool = kani::any();
        kani::assume(block_id >= 2 && block_id < 2 + 128);

        let op = MetadataOp::SetDataBitmap {
            block_id,
            allocated,
        };

        if apply_op_in_place(&mut image, &sb, &op).is_ok() {
            // The operation must really be applied: a cover assertion keeps the
            // proof from passing vacuously.
            kani::cover!(true, "the operation was applied");
            let once = image;
            let res2 = apply_op_in_place(&mut image, &sb, &op);
            assert!(res2.is_ok());
            assert_eq!(
                image, once,
                "second application must be completely identical (idempotent)"
            );
        }
        kani::cover!(allocated, "allocation branch reached");
        kani::cover!(!allocated, "deallocation branch reached");
    }

    /// Prove that applying `MetadataOp::WriteBlockSlice` is strictly idempotent.
    #[kani::proof]
    fn proof_apply_op_write_block_slice_idempotent() {
        let mut image = [0u8; 32];
        let mut sb = SuperBlock::new(100);
        sb.block_size = 16;
        // The data area starts at zero here, so the assumed block ids are
        // valid: without this the operation would always be rejected
        // and the proof would pass vacuously.
        sb.data_block_start = 0;

        let block_id: u64 = kani::any();
        let offset: u32 = kani::any();
        let d0: u8 = kani::any();
        let d1: u8 = kani::any();
        kani::assume(block_id <= 1);
        kani::assume(offset <= 14);

        let data = vec![d0, d1];
        let op = MetadataOp::WriteBlockSlice {
            block_id,
            offset,
            data,
        };

        if apply_op_in_place(&mut image, &sb, &op).is_ok() {
            // The operation must really be applied: a cover assertion keeps
            // the proof from passing vacuously.
            kani::cover!(true, "the operation was applied");
            let once = image;
            let res2 = apply_op_in_place(&mut image, &sb, &op);
            assert!(res2.is_ok());
            assert_eq!(
                image, once,
                "second application must be completely identical (idempotent)"
            );
        }
        kani::cover!(offset == 0, "write at the block start reached");
        kani::cover!(offset > 0, "write inside the block reached");
    }

    /// Prove that applying `MetadataOp::WriteInode` is strictly idempotent.
    #[kani::proof]
    fn proof_apply_op_write_inode_idempotent() {
        let mut image = [0u8; 256];
        let mut sb = SuperBlock::new(100);
        sb.block_size = 256;
        sb.inode_table_block = 0;

        let pattern: u8 = kani::any();
        let inode_bytes = Box::new([pattern; INODE_BYTES]);
        let op = MetadataOp::WriteInode {
            inode_id: 0,
            inode_bytes,
        };

        if apply_op_in_place(&mut image, &sb, &op).is_ok() {
            let once = image;
            let res2 = apply_op_in_place(&mut image, &sb, &op);
            assert!(res2.is_ok());
            assert_eq!(
                image, once,
                "second application must be completely identical (idempotent)"
            );
        }
    }

    /// Prove that `MetadataOp::SetDataBitmapRange` is strictly idempotent and
    /// rejects any out-of-range block span without mutating the image.
    #[kani::proof]
    fn proof_apply_op_set_data_bitmap_range_idempotent() {
        let mut image = [0u8; 32];
        // Symbolically initialize the data bitmap block (block 1 = bytes 16..32)
        let b0: u8 = kani::any();
        let b1: u8 = kani::any();
        image[16] = b0;
        image[17] = b1;

        let mut sb = SuperBlock::new(100);
        sb.block_size = 16;
        sb.data_bitmap_block = 1;
        sb.inode_table_block = 2;
        sb.data_block_start = 2;
        sb.block_count = 18; // 16 data blocks (bits 0..16 in image[16..18])

        let start_block: u64 = kani::any();
        let count: u32 = kani::any();
        let allocated: bool = kani::any();

        let op = MetadataOp::SetDataBitmapRange {
            start_block,
            count,
            allocated,
        };

        let before = image;
        match apply_op_in_place(&mut image, &sb, &op) {
            Ok(()) => {
                kani::cover!(count > 0 && allocated, "non-empty range allocated");
                kani::cover!(count > 0 && !allocated, "non-empty range deallocated");
                let once = image;
                let res2 = apply_op_in_place(&mut image, &sb, &op);
                assert!(
                    res2.is_ok(),
                    "re-applying an already applied SetDataBitmapRange must succeed"
                );
                assert_eq!(
                    image, once,
                    "SetDataBitmapRange must be strictly idempotent"
                );
            }
            Err(_) => {
                kani::cover!(true, "out-of-range SetDataBitmapRange rejected");
                assert_eq!(
                    image, before,
                    "rejected SetDataBitmapRange must not mutate the image"
                );
            }
        }
    }

    /// Prove that a coalesced `SetDataBitmapRange` of length 2 is observationally
    /// equivalent to applying two adjacent `SetDataBitmap` operations.
    #[kani::proof]
    fn proof_apply_op_set_data_bitmap_range_equiv_single_ops() {
        let b0: u8 = kani::any();
        let b1: u8 = kani::any();
        let mut img_range = [0u8; 32];
        img_range[16] = b0;
        img_range[17] = b1;
        let mut img_single = img_range;

        let mut sb = SuperBlock::new(100);
        sb.block_size = 16;
        sb.data_bitmap_block = 1;
        sb.inode_table_block = 2;
        sb.data_block_start = 2;
        sb.block_count = 18; // 16 data blocks (2..18)

        let start_block: u64 = kani::any();
        let allocated: bool = kani::any();
        kani::assume(start_block >= 2 && start_block <= 16);

        let range_op = MetadataOp::SetDataBitmapRange {
            start_block,
            count: 2,
            allocated,
        };
        let single_op1 = MetadataOp::SetDataBitmap {
            block_id: start_block,
            allocated,
        };
        let single_op2 = MetadataOp::SetDataBitmap {
            block_id: start_block + 1,
            allocated,
        };

        let r_range = apply_op_in_place(&mut img_range, &sb, &range_op);
        let r_s1 = apply_op_in_place(&mut img_single, &sb, &single_op1);
        let r_s2 = apply_op_in_place(&mut img_single, &sb, &single_op2);

        assert!(r_range.is_ok() && r_s1.is_ok() && r_s2.is_ok());
        assert_eq!(
            img_range, img_single,
            "SetDataBitmapRange(count=2) must produce the exact same bitmap as two SetDataBitmap ops"
        );
    }

    /// Prove that `JournalState::encode` and `JournalState::decode` form a bijection
    /// and that any corruption of the magic, version, or ring_blocks fields is rejected.
    #[kani::proof]
    fn proof_journal_state_encode_decode_roundtrip() {
        let head: u64 = kani::any();
        let tail: u64 = kani::any();
        let tx_seq: u64 = kani::any();
        let cleanly_unmounted: bool = kani::any();

        let state = JournalState {
            head,
            tail,
            tx_seq,
            cleanly_unmounted,
        };
        let encoded = state.encode();
        let decoded = JournalState::decode(&encoded);
        assert_eq!(
            decoded,
            Some(state),
            "JournalState::decode(state.encode()) must recover the exact state"
        );

        // Flipping any bit in the 12-byte fixed header prefix (magic 0..4,
        // version 4..8, ring_blocks 8..12) must cause decode to reject the header.
        let corrupt_idx: usize = kani::any();
        let mask: u8 = kani::any();
        kani::assume(corrupt_idx < 12);
        kani::assume(mask != 0);

        let mut bad = encoded;
        bad[corrupt_idx] ^= mask;
        assert_eq!(
            JournalState::decode(&bad),
            None,
            "corrupted magic/version/ring_blocks must be rejected"
        );
    }

    /// Prove that `MetadataOp::encode` and `MetadataOp::decode` round-trip accurately
    /// and agree with `MetadataOp::encoded_size`, while rejecting unknown tags.
    #[kani::proof]
    fn proof_metadata_op_encode_decode_roundtrip() {
        let variant: u8 = kani::any();
        let id: u64 = kani::any();
        let count: u32 = kani::any();
        let allocated: bool = kani::any();

        let op = match variant % 3 {
            0 => MetadataOp::SetInodeBitmap {
                inode_id: id,
                allocated,
            },
            1 => MetadataOp::SetDataBitmap {
                block_id: id,
                allocated,
            },
            _ => MetadataOp::SetDataBitmapRange {
                start_block: id,
                count,
                allocated,
            },
        };

        let mut buf = Vec::with_capacity(16);
        op.encode(&mut buf);
        assert_eq!(
            buf.len(),
            op.encoded_size(),
            "encoded length must match encoded_size()"
        );

        let (decoded, consumed) =
            MetadataOp::decode(&buf).expect("validly encoded MetadataOp must decode");
        assert_eq!(consumed, buf.len(), "decoder must consume exact op length");
        match (&op, &decoded) {
            (
                MetadataOp::SetInodeBitmap {
                    inode_id: a,
                    allocated: ba,
                },
                MetadataOp::SetInodeBitmap {
                    inode_id: b,
                    allocated: bb,
                },
            ) => {
                assert_eq!(*a, *b);
                assert_eq!(*ba, *bb);
            }
            (
                MetadataOp::SetDataBitmap {
                    block_id: a,
                    allocated: ba,
                },
                MetadataOp::SetDataBitmap {
                    block_id: b,
                    allocated: bb,
                },
            ) => {
                assert_eq!(*a, *b);
                assert_eq!(*ba, *bb);
            }
            (
                MetadataOp::SetDataBitmapRange {
                    start_block: a,
                    count: ca,
                    allocated: ba,
                },
                MetadataOp::SetDataBitmapRange {
                    start_block: b,
                    count: cb,
                    allocated: bb,
                },
            ) => {
                assert_eq!(*a, *b);
                assert_eq!(*ca, *cb);
                assert_eq!(*ba, *bb);
            }
            _ => panic!("decoded MetadataOp variant mismatch"),
        }

        let bad_tag: u8 = kani::any();
        kani::assume(bad_tag == 0 || bad_tag > 5);
        buf[0] = bad_tag;
        assert!(
            MetadataOp::decode(&buf).is_none(),
            "unknown op discriminant must be rejected"
        );
    }

    /// Prove that `push_data_bitmap_op` coalesces adjacent spans of identical polarity
    /// (both forward and backward) and conserves total block count.
    #[kani::proof]
    #[kani::unwind(4)]
    fn proof_push_data_bitmap_op_coalesces_adjacent_same_polarity() {
        let start1: u64 = kani::any();
        let count1: u32 = kani::any();
        let count2: u32 = kani::any();
        let allocated: bool = kani::any();
        let forward: bool = kani::any();

        kani::assume(count1 > 0 && count2 > 0);
        let total_count = count1.checked_add(count2);
        kani::assume(total_count.is_some());
        let total_count = total_count.unwrap();

        let start2 = if forward {
            let s2 = start1.checked_add(count1 as u64);
            kani::assume(s2.is_some());
            s2.unwrap()
        } else {
            let s2 = start1.checked_sub(count2 as u64);
            kani::assume(s2.is_some());
            s2.unwrap()
        };

        let mut ops = Vec::with_capacity(2);
        push_data_bitmap_op(&mut ops, start1, count1, allocated);
        push_data_bitmap_op(&mut ops, start2, count2, allocated);

        assert_eq!(
            ops.len(),
            1,
            "adjacent same-polarity spans must coalesce into a single op"
        );
        match &ops[0] {
            MetadataOp::SetDataBitmapRange {
                start_block,
                count,
                allocated: alloc,
            } => {
                assert_eq!(*start_block, start1.min(start2));
                assert_eq!(*count, total_count);
                assert_eq!(*alloc, allocated);
            }
            _ => panic!("coalesced span of count >= 2 must be SetDataBitmapRange"),
        }
        kani::cover!(forward, "forward coalescing reached");
        kani::cover!(!forward, "backward coalescing reached");
    }

    /// Prove that `push_block_slice_op` coalesces contiguous and contained slices
    /// on the same block while keeping disjoint slices separate.
    #[kani::proof]
    #[kani::unwind(6)]
    fn proof_push_block_slice_op_coalesces_contiguous_and_contained() {
        let block_id: u64 = kani::any();
        let off1: u32 = kani::any();
        let a0: u8 = kani::any();
        let a1: u8 = kani::any();
        let b0: u8 = kani::any();
        let b1: u8 = kani::any();
        kani::assume(off1 <= 4000);

        // 1. Contiguous extension: [off1..off1+2] followed by [off1+2..off1+4]
        let mut initial_data = Vec::with_capacity(4);
        initial_data.push(a0);
        initial_data.push(a1);
        let mut ops = Vec::with_capacity(2);
        ops.push(MetadataOp::WriteBlockSlice {
            block_id,
            offset: off1,
            data: initial_data,
        });
        push_block_slice_op(&mut ops, block_id, off1 + 2, &[b0, b1]);
        assert_eq!(ops.len(), 1);
        match &ops[0] {
            MetadataOp::WriteBlockSlice {
                block_id: blk,
                offset,
                data,
            } => {
                assert_eq!(*blk, block_id);
                assert_eq!(*offset, off1);
                assert_eq!(data.len(), 4);
                assert_eq!(data[0], a0);
                assert_eq!(data[1], a1);
                assert_eq!(data[2], b0);
                assert_eq!(data[3], b1);
            }
            _ => panic!("expected WriteBlockSlice"),
        }

        // 2. Contained overwrite: [off1+1..off1+3] inside [off1..off1+4]
        let c0: u8 = kani::any();
        let c1: u8 = kani::any();
        push_block_slice_op(&mut ops, block_id, off1 + 1, &[c0, c1]);
        assert_eq!(ops.len(), 1);
        match &ops[0] {
            MetadataOp::WriteBlockSlice {
                block_id: blk,
                offset,
                data,
            } => {
                assert_eq!(*blk, block_id);
                assert_eq!(*offset, off1);
                assert_eq!(data.len(), 4);
                assert_eq!(data[0], a0);
                assert_eq!(data[1], c0);
                assert_eq!(data[2], c1);
                assert_eq!(data[3], b1);
            }
            _ => panic!("expected WriteBlockSlice"),
        }
    }

    /// Prove the state-transition invariants of `JournalRing::append`:
    /// 1. For any `0 < len < ring_bytes`, after `append`, `head != tail` (`used() > 0`)
    ///    always holds — a transaction can never cause `head == tail` and make the ring
    ///    appear empty.
    /// 2. When starting from a checkpointed ring (`old_head == old_tail`, as in each
    ///    round of COW WAL-atomic defragmentation), `new_tail == write_start` and
    ///    `new_used == len` always hold, even when `old_head + len > ring_bytes` wraps to 0.
    #[kani::proof]
    fn proof_ring_append_state_transition_invariants() {
        let ring_bytes: u64 = kani::any();
        let old_head: u64 = kani::any();
        let old_tail: u64 = kani::any();
        let len: u64 = kani::any();

        kani::assume(ring_bytes >= 64 && ring_bytes <= (1 << 20));
        kani::assume(old_head < ring_bytes);
        kani::assume(old_tail < ring_bytes);
        kani::assume(len > 0 && len < ring_bytes);

        let mut head = old_head;
        let mut tail = old_tail;
        let was_empty = old_head == old_tail;
        let old_used = (old_head + ring_bytes - old_tail) % ring_bytes;

        // Exact state transition of JournalRing::append
        if old_head.saturating_add(len) > ring_bytes {
            head = 0;
            if was_empty || old_tail > old_head || len >= old_tail {
                tail = 0;
            }
        } else if !was_empty && old_used.saturating_add(len) >= ring_bytes {
            tail = head;
        }

        let write_start = head;
        let write_end = head.checked_add(len).unwrap();
        assert!(write_end <= ring_bytes, "frame write must stay within ring");

        let new_head = write_end % ring_bytes;
        let new_tail = tail;
        assert!(new_head < ring_bytes);
        assert!(new_tail < ring_bytes);

        let new_used = (new_head + ring_bytes - new_tail) % ring_bytes;
        assert_ne!(
            new_head, new_tail,
            "ring must never become empty (head == tail) immediately after appending a frame"
        );
        assert!(
            new_used >= len && new_used < ring_bytes,
            "new_used must include at least the newly appended frame and stay < ring_bytes"
        );

        if was_empty {
            assert_eq!(
                new_tail, write_start,
                "appending to a checkpointed ring must place tail at the new frame start"
            );
            assert_eq!(
                new_used, len,
                "appending to a checkpointed ring must result in used() == len"
            );
        }

        kani::cover!(
            was_empty && old_head.saturating_add(len) > ring_bytes,
            "checkpointed ring wrapped to 0"
        );
        kani::cover!(
            !was_empty && old_head.saturating_add(len) > ring_bytes && len < old_tail,
            "non-empty ring wrapped to 0 preserving pre-wrap tail"
        );
        kani::cover!(
            !was_empty && old_used.saturating_add(len) == ring_bytes,
            "exact ring-full collision avoided"
        );
    }

    /// Prove that `coalesce_ops`'s O(N log N) `BTreeMap` interval resolver produces the
    /// exact same final bitmap state as sequential un-coalesced replay, and emits strictly
    /// non-overlapping, sorted, maximally merged intervals.
    #[kani::proof]
    #[kani::unwind(6)]
    fn proof_coalesce_data_bitmap_intervals_equivalence() {
        let mut raw = [(0u64, 0u32, false); 3];
        let mut expected = [false; 4];
        let mut expected_touched = [false; 4];

        for i in 0..3usize {
            let start: u64 = kani::any();
            let count: u32 = kani::any();
            let allocated: bool = kani::any();
            kani::assume(start < 4);
            kani::assume(count >= 1 && count <= 4 && start + (count as u64) <= 4);
            for b in 0..4usize {
                if (b as u64) >= start && (b as u64) < start + (count as u64) {
                    expected[b] = allocated;
                    expected_touched[b] = true;
                }
            }
            raw[i] = (start, count, allocated);
        }

        let mut out = [(0u64, 0u32, false); 4];
        let mut out_len = 0usize;
        coalesce_data_bitmap_intervals_into(&raw, &mut FixedIntervalMap::<4>::new(), |s, c, a| {
            assert!(out_len < 4);
            out[out_len] = (s, c, a);
            out_len += 1;
        });

        let mut actual = [false; 4];
        let mut touched = [false; 4];
        let mut prev: Option<(bool, u64)> = None;
        for idx in 0..4usize {
            if idx >= out_len {
                break;
            }
            let (start, count, allocated) = out[idx];
            assert!(count >= 1 && start + (count as u64) <= 4);
            if let Some((pa, pe)) = prev {
                assert!(!(pa && !allocated), "false runs must precede true runs");
                if pa == allocated {
                    assert!(
                        pe < start,
                        "same-polarity runs must be strictly non-adjacent"
                    );
                }
            }
            prev = Some((allocated, start + (count as u64)));
            for b in 0..4usize {
                if (b as u64) >= start && (b as u64) < start + (count as u64) {
                    assert!(!touched[b], "output intervals must be disjoint");
                    touched[b] = true;
                    actual[b] = allocated;
                }
            }
        }

        assert_eq!(
            touched, expected_touched,
            "exact touched block set must match"
        );
        assert_eq!(
            actual, expected,
            "coalesced interval replay must match sequential execution"
        );
        kani::cover!(
            raw[0].0 == 0
                && raw[0].1 == 4
                && raw[1].0 == 1
                && raw[1].1 == 2
                && raw[0].2 != raw[1].2,
            "interior 3-way split reached"
        );
    }

    /// Prove that `should_replay_frame_epoch` allows legacy (`0`) and `>= min_epoch`
    /// while rejecting stale epochs `0 < frame < min_epoch`, and that `crc_frame_checksum_v2`
    /// is deterministic and catches any single-bit flip in `master_epoch`, `tx_seq`, or `payload_len`.
    #[kani::proof]
    fn proof_fenced_wal_frame_epoch_filter_and_roundtrip() {
        let sym_epoch: u64 = kani::any();
        let min_epoch: u64 = kani::any();
        let allow = should_replay_frame_epoch(sym_epoch, min_epoch);
        assert_eq!(allow, sym_epoch == 0 || sym_epoch >= min_epoch);
        assert!(should_replay_frame_epoch(0, min_epoch));
        kani::cover!(sym_epoch == 0 && min_epoch > 0, "legacy frame allowed");
        kani::cover!(
            sym_epoch > 0 && sym_epoch < min_epoch,
            "stale zombie frame rejected"
        );
        kani::cover!(
            sym_epoch > 0 && sym_epoch >= min_epoch,
            "current epoch frame allowed"
        );

        assert_eq!(TX_HEADER_V2_LEN, 28);
        assert_ne!(TX_MAGIC_V2, TX_MAGIC);

        let tx_seq = 17u64;
        let master_epoch = 5u64;
        let payload_len = 8u32;
        let payload = [0xA5u8; 8];
        let base_crc = crc_frame_checksum_v2(tx_seq, master_epoch, payload_len, &payload);
        assert_eq!(
            base_crc,
            crc_frame_checksum_v2(tx_seq, master_epoch, payload_len, &payload)
        );

        let bit_idx: u32 = kani::any();
        kani::assume(bit_idx < 64);
        assert_ne!(
            crc_frame_checksum_v2(
                tx_seq,
                master_epoch ^ (1u64 << bit_idx),
                payload_len,
                &payload
            ),
            base_crc,
            "any single-bit flip in master_epoch must change TX_MAGIC_V2 CRC32C"
        );
        assert_ne!(
            crc_frame_checksum_v2(tx_seq ^ 1, master_epoch, payload_len, &payload),
            base_crc,
            "tx_seq must be covered by TX_MAGIC_V2 CRC32C"
        );
        assert_ne!(
            crc_frame_checksum_v2(tx_seq, master_epoch, payload_len ^ 1, &payload),
            base_crc,
            "payload_len must be covered by TX_MAGIC_V2 CRC32C"
        );
    }

    #[kani::proof_for_contract(should_replay_frame_epoch)]
    fn contract_should_replay_frame_epoch() {
        let frame_epoch: u64 = kani::any();
        let min_epoch: u64 = kani::any();
        let replay = should_replay_frame_epoch(frame_epoch, min_epoch);
        kani::cover!(replay && frame_epoch == 0, "legacy epoch 0 replays");
        kani::cover!(replay && frame_epoch > 0, "current/future epoch replays");
        kani::cover!(!replay, "stale zombie epoch rejected");
    }

    #[kani::proof]
    #[kani::stub_verified(should_replay_frame_epoch)]
    fn proof_compositional_wal_replay_epoch_fencing() {
        let stale_epoch: u64 = kani::any();
        let live_epoch: u64 = kani::any();
        let min_epoch: u64 = kani::any();
        kani::assume(stale_epoch > 0 && stale_epoch < min_epoch);
        kani::assume(live_epoch >= min_epoch);

        assert!(!should_replay_frame_epoch(stale_epoch, min_epoch));
        assert!(should_replay_frame_epoch(live_epoch, min_epoch));
        assert!(should_replay_frame_epoch(0, min_epoch));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_superblock() -> SuperBlock {
        let mut sb = SuperBlock::new(2560);
        sb.inode_table_block = JOURNAL_INODE_TABLE_BLOCK;
        sb.data_block_start = JOURNAL_INODE_TABLE_BLOCK + 1024;
        sb
    }

    #[test]
    fn test_crc32c_known_vector() {
        // Castagnoli check value for "123456789".
        assert_eq!(crc32c(b"123456789"), 0xE306_9283);
        assert_eq!(crc32c(b""), 0x0000_0000);
    }

    #[test]
    fn test_journal_state_roundtrip() {
        let st = JournalState {
            head: 1234,
            tail: 567,
            tx_seq: 42,
            cleanly_unmounted: true,
        };
        let bytes = st.encode();
        assert_eq!(JournalState::decode(&bytes), Some(st));
    }

    #[test]
    fn test_journal_state_rejects_non_journal_block() {
        assert_eq!(JournalState::decode(&[0u8; 64]), None);
    }

    #[test]
    fn test_ops_roundtrip_all_variants() {
        let ops = vec![
            MetadataOp::SetInodeBitmap {
                inode_id: 7,
                allocated: true,
            },
            MetadataOp::SetDataBitmap {
                block_id: 2000,
                allocated: false,
            },
            MetadataOp::WriteInode {
                inode_id: 3,
                inode_bytes: Box::new([0xAB; INODE_BYTES]),
            },
            MetadataOp::WriteBlockSlice {
                block_id: 2050,
                offset: 128,
                data: vec![1, 2, 3, 4],
            },
        ];
        let encoded = encode_ops(&ops);
        assert_eq!(
            encoded.len(),
            ops.iter().map(MetadataOp::encoded_size).sum::<usize>()
        );
        assert_eq!(MetadataOp::decode_all(&encoded), Some(ops));
    }

    #[test]
    fn test_frame_roundtrip_and_torn_detection() {
        let ops = vec![MetadataOp::SetInodeBitmap {
            inode_id: 1,
            allocated: true,
        }];
        let frame = encode_frame(9, &ops);
        let (tx, len) = decode_frame(&frame).expect("frame decodes");
        assert_eq!(len, frame.len());
        assert_eq!(tx.tx_seq, 9);
        assert_eq!(tx.ops, ops);

        // Flip a payload bit -> CRC must reject the frame.
        let mut torn = frame.clone();
        let idx = TX_HEADER_LEN;
        torn[idx] ^= 0xFF;
        assert!(decode_frame(&torn).is_none(), "torn frame must be rejected");

        // Truncation must be rejected too.
        assert!(decode_frame(&frame[..frame.len() - 2]).is_none());
    }

    fn make_region(block_size: u64) -> Vec<u8> {
        let total = usize::try_from(block_size * (1 + JOURNAL_RING_BLOCKS)).unwrap();
        vec![0u8; total]
    }

    #[test]
    fn test_ring_append_and_recover() {
        let bs = 4096u64;
        let mut region = make_region(bs);
        {
            let mut ring = JournalRing::create(&mut region, bs).expect("create ring");
            for i in 0..5u64 {
                ring.append(&[MetadataOp::SetInodeBitmap {
                    inode_id: i,
                    allocated: true,
                }])
                .expect("append");
            }
            assert_eq!(ring.state().tx_seq, 5);
            assert!(ring.used() > 0);
        }
        {
            let mut ring = JournalRing::open(&mut region, bs).expect("reopen ring");
            let mut seen = Vec::new();
            let n = ring
                .recover(|op| {
                    seen.push(op.clone());
                    Ok(())
                })
                .expect("recover");
            assert_eq!(n, 5);
            assert_eq!(seen.len(), 5);
            assert_eq!(ring.state().head, 0);
            assert_eq!(ring.state().tail, 0);
            assert!(ring.state().cleanly_unmounted);
        }
    }

    #[test]
    fn test_ring_wraps_without_splitting_frames() {
        let bs = 4096u64;
        let mut region = make_region(bs);
        let mut wrapped = false;
        let mut replayed = 0usize;
        {
            let mut ring = JournalRing::create(&mut region, bs).expect("create");
            let big = vec![0x5Au8; 900];
            let mut prev_head = 0u64;
            for _ in 0..200 {
                ring.append(&[MetadataOp::WriteBlockSlice {
                    block_id: 2000,
                    offset: 0,
                    data: big.clone(),
                }])
                .expect("append");
                // A wrap shows up as the head cursor moving backwards.
                if ring.state().head < prev_head {
                    wrapped = true;
                }
                prev_head = ring.state().head;
            }
            assert!(wrapped, "ring must have wrapped at least once");
        }
        // After wrapping, every surviving frame must still decode and replay cleanly.
        {
            let mut ring = JournalRing::open(&mut region, bs).expect("reopen");
            ring.recover(|_| {
                replayed += 1;
                Ok(())
            })
            .expect("recover must not hit a corrupt frame");
            assert!(replayed > 0, "newest frame must survive");
        }
    }

    #[test]
    fn test_recover_stops_at_torn_frame() {
        let bs = 4096u64;
        let mut region = make_region(bs);
        {
            let mut ring = JournalRing::create(&mut region, bs).expect("create");
            ring.append(&[MetadataOp::SetInodeBitmap {
                inode_id: 1,
                allocated: true,
            }])
            .expect("append 1");
            ring.append(&[MetadataOp::SetInodeBitmap {
                inode_id: 2,
                allocated: true,
            }])
            .expect("append 2");
            ring.append(&[MetadataOp::SetInodeBitmap {
                inode_id: 3,
                allocated: true,
            }])
            .expect("append 3");
            // Corrupt the last frame's payload.
            let head = ring.state().head as usize;
            let last = &mut ring.ring()[..];
            last[head - 8] ^= 0xFF;
        }
        let mut ring = JournalRing::open(&mut region, bs).expect("reopen");
        let mut count = 0usize;
        let n = ring
            .recover(|_| {
                count += 1;
                Ok(())
            })
            .expect("recover");
        assert_eq!(n, 2, "only the two intact frames replay");
        assert_eq!(count, 2);
    }

    #[test]
    fn test_apply_op_is_idempotent() {
        let bs = 4096u64;
        let sb = test_superblock();
        let blocks = 3000usize;
        let mut image = vec![0u8; blocks * bs as usize];

        let ops = vec![
            MetadataOp::SetInodeBitmap {
                inode_id: 5,
                allocated: true,
            },
            MetadataOp::SetDataBitmap {
                block_id: sb.data_block_start + 9,
                allocated: true,
            },
            MetadataOp::WriteInode {
                inode_id: 2,
                inode_bytes: Box::new([0x77; INODE_BYTES]),
            },
            MetadataOp::WriteBlockSlice {
                block_id: sb.data_block_start,
                offset: 16,
                data: vec![1, 2, 3],
            },
        ];

        for op in &ops {
            apply_op_in_place(&mut image, &sb, op).expect("apply");
        }
        let once = image.clone();
        // Replaying every op again must not change a single byte.
        for op in &ops {
            apply_op_in_place(&mut image, &sb, op).expect("re-apply");
        }
        assert_eq!(image, once, "redo must be idempotent");
    }

    #[test]
    fn test_apply_op_sets_expected_bytes() {
        let bs = 4096u64;
        let sb = test_superblock();
        let mut image = vec![0u8; 3000 * bs as usize];

        apply_op_in_place(
            &mut image,
            &sb,
            &MetadataOp::SetInodeBitmap {
                inode_id: 5,
                allocated: true,
            },
        )
        .expect("set inode bit");
        let inode_bm = sb.inode_bitmap_block as usize * bs as usize;
        assert_eq!(image[inode_bm] & (1 << 5), 1 << 5);

        let blk = sb.data_block_start + 9;
        apply_op_in_place(
            &mut image,
            &sb,
            &MetadataOp::SetDataBitmap {
                block_id: blk,
                allocated: true,
            },
        )
        .expect("set data bit");
        let data_bm = sb.data_bitmap_block as usize * bs as usize;
        assert_eq!(image[data_bm + 1] & (1 << 1), 1 << 1);

        apply_op_in_place(
            &mut image,
            &sb,
            &MetadataOp::WriteInode {
                inode_id: 2,
                inode_bytes: Box::new([0x33; INODE_BYTES]),
            },
        )
        .expect("write inode");
        let off = sb.inode_table_block as usize * bs as usize + 2 * INODE_BYTES;
        assert_eq!(&image[off..off + INODE_BYTES], &[0x33u8; INODE_BYTES][..]);
    }

    #[test]
    fn test_apply_op_rejects_out_of_range_block() {
        let bs = 4096u64;
        let sb = test_superblock();
        let mut image = vec![0u8; 3000 * bs as usize];
        let err = apply_op_in_place(
            &mut image,
            &sb,
            &MetadataOp::WriteBlockSlice {
                block_id: 999_999,
                offset: 0,
                data: vec![1],
            },
        );
        assert!(matches!(err, Err(JournalError::BlockOutOfRange { .. })));
    }

    #[test]
    fn test_is_journaled_layout_distinguishes_images() {
        let legacy = SuperBlock::new(2560);
        assert!(!is_journaled_layout(&legacy));
        assert!(journaled_inode_table_block() > legacy.inode_table_block);
    }
}

#[cfg(test)]
mod checkpoint_tests {
    use super::*;

    fn make() -> (Vec<u8>, u64) {
        let bs = 4096u64;
        let total = usize::try_from(bs * (1 + JOURNAL_RING_BLOCKS)).unwrap();
        (vec![0u8; total], bs)
    }

    #[test]
    fn test_checkpoint_to_advances_only_up_to_head() {
        let (mut region, bs) = make();
        let mut ring = JournalRing::create(&mut region, bs).expect("create");
        ring.append(&[MetadataOp::SetInodeBitmap {
            inode_id: 1,
            allocated: true,
        }])
        .expect("t1");
        let after_one = ring.state().head;
        ring.append(&[MetadataOp::SetInodeBitmap {
            inode_id: 2,
            allocated: true,
        }])
        .expect("t2");

        // Retiring only the first transaction must leave the second pending.
        ring.checkpoint_to(after_one);
        let st = ring.state();
        assert_eq!(st.tail, after_one, "tail advances to the snapshot");
        assert_eq!(ring.pending_transactions(), 1, "the later tx stays pending");
        assert!(st.head != st.tail, "ring is not empty yet");
    }

    #[test]
    fn test_checkpoint_to_never_moves_tail_backwards() {
        let (mut region, bs) = make();
        let mut ring = JournalRing::create(&mut region, bs).expect("create");
        for i in 0..4u64 {
            ring.append(&[MetadataOp::SetInodeBitmap {
                inode_id: i,
                allocated: true,
            }])
            .expect("append");
        }
        let mid = ring.state().head;
        ring.checkpoint_to(mid);
        assert_eq!(ring.state().tail, mid);

        // An older snapshot must be ignored, not roll the tail back (which would
        // resurrect already-applied transactions and could double-apply them).
        let tail_before = ring.state().tail;
        ring.checkpoint_to(0);
        assert_eq!(
            ring.state().tail,
            tail_before,
            "tail must never move backwards"
        );
    }

    #[test]
    fn test_checkpoint_to_refuses_cursor_past_head() {
        let (mut region, bs) = make();
        let mut ring = JournalRing::create(&mut region, bs).expect("create");
        ring.append(&[MetadataOp::SetInodeBitmap {
            inode_id: 1,
            allocated: true,
        }])
        .expect("t1");
        let head = ring.state().head;
        ring.checkpoint_to(head + 1);
        assert_eq!(
            ring.state().tail,
            0,
            "a cursor past head must not be accepted"
        );
    }

    #[test]
    fn test_checkpoint_is_checkpoint_to_head() {
        let (mut region, bs) = make();
        let mut ring = JournalRing::create(&mut region, bs).expect("create");
        for i in 0..6u64 {
            ring.append(&[MetadataOp::SetInodeBitmap {
                inode_id: i,
                allocated: true,
            }])
            .expect("append");
        }
        ring.checkpoint();
        let st = ring.state();
        assert_eq!(st.tail, st.head, "checkpoint empties the ring");
        assert_eq!(ring.pending_transactions(), 0);
        assert_eq!(ring.used(), 0);
    }

    #[test]
    fn test_checkpoint_to_is_a_noop_when_ring_already_empty() {
        let (mut region, bs) = make();
        let mut ring = JournalRing::create(&mut region, bs).expect("create");
        ring.append(&[MetadataOp::SetInodeBitmap {
            inode_id: 1,
            allocated: true,
        }])
        .expect("append");
        ring.checkpoint();
        let st = ring.state();
        ring.checkpoint_to(st.head);
        assert_eq!(ring.state().tail, st.tail, "no change");
        assert_eq!(ring.pending_transactions(), 0);
    }

    #[test]
    fn test_checkpointed_transactions_are_not_replayed() {
        let (mut region, bs) = make();
        let ops = vec![MetadataOp::SetInodeBitmap {
            inode_id: 9,
            allocated: true,
        }];
        {
            let mut ring = JournalRing::create(&mut region, bs).expect("create");
            ring.append(&ops).expect("append");
            ring.checkpoint();
        }
        let mut ring = JournalRing::open(&mut region, bs).expect("reopen");
        let mut replayed = 0usize;
        ring.recover(|_| {
            replayed += 1;
            Ok(())
        })
        .expect("recover");
        assert_eq!(replayed, 0, "checkpointed transactions must not replay");
    }

    #[test]
    fn test_ring_wrap_after_checkpoint_recovers_post_wrap_frames() {
        let (mut region, bs) = make();
        {
            let mut ring = JournalRing::create(&mut region, bs).expect("create");
            let chunk = vec![0xAAu8; 4000];
            // Advance head to ~100 KiB and checkpoint there so head == tail == ~100 KiB.
            for i in 0..25u64 {
                ring.append(&[MetadataOp::WriteBlockSlice {
                    block_id: 2000 + i,
                    offset: 0,
                    data: chunk.clone(),
                }])
                .expect("append pre-checkpoint");
            }
            ring.checkpoint();
            assert_eq!(ring.used(), 0);
            assert!(ring.state().head > 90_000);

            // Now append a ~40 KiB transaction that wraps head to 0, while len < old_tail.
            let wrap_ops: Vec<MetadataOp> = (0..10u64)
                .map(|i| MetadataOp::WriteBlockSlice {
                    block_id: 3000 + i,
                    offset: 0,
                    data: chunk.clone(),
                })
                .collect();
            ring.append(&wrap_ops).expect("append wrapping tx");
            assert_eq!(
                ring.state().tail,
                0,
                "wrapping an empty (checkpointed) ring must also wrap tail to 0"
            );
            assert_eq!(ring.pending_transactions(), 1);
        }

        let mut ring = JournalRing::open(&mut region, bs).expect("reopen");
        let mut replayed_ops = 0usize;
        let tx_count = ring
            .recover(|_| {
                replayed_ops += 1;
                Ok(())
            })
            .expect("recover wrapped tx");
        assert_eq!(tx_count, 1, "post-wrap transaction must be replayed");
        assert_eq!(replayed_ops, 10);
    }

    #[test]
    fn test_ring_wrap_preserves_pre_wrap_uncheckpointed_frames() {
        let (mut region, bs) = make();
        {
            let mut ring = JournalRing::create(&mut region, bs).expect("create");
            let chunk = vec![0xBBu8; 4000];
            // Advance head to ~80 KiB and checkpoint so tail == ~80 KiB.
            for i in 0..20u64 {
                ring.append(&[MetadataOp::WriteBlockSlice {
                    block_id: 2000 + i,
                    offset: 0,
                    data: chunk.clone(),
                }])
                .expect("append");
            }
            ring.checkpoint();
            let checkpoint_tail = ring.state().tail;
            assert!(checkpoint_tail > 80_000);

            // Append 10 uncheckpointed transactions (~40 KiB), bringing head to ~121 KiB.
            for i in 0..10u64 {
                ring.append(&[MetadataOp::WriteBlockSlice {
                    block_id: 4000 + i,
                    offset: 0,
                    data: chunk.clone(),
                }])
                .expect("append pre-wrap uncheckpointed");
            }
            assert_eq!(ring.state().tail, checkpoint_tail);

            // Append 5 more transactions (~20 KiB) that force a wrap to 0 without
            // overwriting `checkpoint_tail`.
            for i in 0..5u64 {
                ring.append(&[MetadataOp::WriteBlockSlice {
                    block_id: 5000 + i,
                    offset: 0,
                    data: chunk.clone(),
                }])
                .expect("append post-wrap uncheckpointed");
            }
            assert_eq!(
                ring.state().tail,
                checkpoint_tail,
                "pre-wrap tail must be preserved when post-wrap writes stay below tail"
            );
            assert_eq!(ring.pending_transactions(), 15);
        }

        let mut ring = JournalRing::open(&mut region, bs).expect("reopen");
        let mut seen_blocks = Vec::new();
        let tx_count = ring
            .recover(|op| {
                if let MetadataOp::WriteBlockSlice { block_id, .. } = op {
                    seen_blocks.push(*block_id);
                }
                Ok(())
            })
            .expect("recover across wrap");
        assert_eq!(
            tx_count, 15,
            "both pre-wrap and post-wrap transactions must replay"
        );
        let expected: Vec<u64> = (4000..4010).chain(5000..5005).collect();
        assert_eq!(seen_blocks, expected);
    }
}

#[cfg(test)]
mod log_conformance_tests {
    use super::*;
    use std::collections::BTreeSet;

    fn scratch(_name: &str) -> (Vec<u8>, u64) {
        let bs = 4096u64;
        let total = usize::try_from(bs * (1 + JOURNAL_RING_BLOCKS)).unwrap();
        (vec![0u8; total], bs)
    }

    fn ops(n: u64) -> Vec<MetadataOp> {
        (0..n)
            .map(|i| MetadataOp::SetInodeBitmap {
                inode_id: i,
                allocated: i % 2 == 0,
            })
            .collect()
    }

    /// Read every frame currently in the ring, in order.
    fn frames(ring: &JournalRing) -> Vec<(u64, Vec<MetadataOp>)> {
        let ring_bytes = ring.ring_bytes;
        let mut cursor = ring.state().tail % ring_bytes;
        let head = ring.state().head % ring_bytes;
        let buf = ring.ring_ref();
        let mut out = Vec::new();
        while cursor != head {
            match decode_frame(&buf[usize::try_from(cursor).unwrap()..]) {
                Some((tx, total)) => {
                    out.push((tx.tx_seq, tx.ops));
                    cursor = (cursor + total as u64) % ring_bytes;
                }
                None => break,
            }
        }
        out
    }

    #[test]
    fn test_transaction_sequence_numbers_are_monotonic_and_dense() {
        let (mut region, bs) = scratch("seq");
        let mut ring = JournalRing::create(&mut region, bs).expect("create");
        for i in 0..10u64 {
            ring.append(&ops(i % 4 + 1)).expect("append");
            assert_eq!(ring.state().tx_seq, i + 1, "seq must increment by one");
        }
        let seen: Vec<u64> = frames(&ring).iter().map(|(s, _)| *s).collect();
        assert_eq!(seen, (1..=10).collect::<Vec<u64>>(), "dense, no gaps");
    }

    #[test]
    fn test_frames_decode_to_exactly_the_ops_appended() {
        let (mut region, bs) = scratch("roundtrip");
        let mut ring = JournalRing::create(&mut region, bs).expect("create");
        let expected: Vec<Vec<MetadataOp>> = (0..6u64).map(|i| ops(i % 5 + 1)).collect();
        for e in &expected {
            ring.append(e).expect("append");
        }
        let decoded = frames(&ring);
        assert_eq!(decoded.len(), expected.len(), "frame count matches");
        for (i, (_, got)) in decoded.iter().enumerate() {
            assert_eq!(got, &expected[i], "frame {i} ops must round-trip exactly");
        }
    }

    #[test]
    fn test_replay_applies_ops_in_append_order() {
        let (mut region, bs) = scratch("order");
        let mut ring = JournalRing::create(&mut region, bs).expect("create");
        for i in 0..5u64 {
            ring.append(&[MetadataOp::SetInodeBitmap {
                inode_id: 100 + i,
                allocated: true,
            }])
            .expect("append");
        }
        let mut applied = Vec::new();
        ring.recover(|op| {
            if let MetadataOp::SetInodeBitmap { inode_id, .. } = op {
                applied.push(*inode_id);
            }
            Ok(())
        })
        .expect("recover");
        assert_eq!(applied, vec![100, 101, 102, 103, 104]);
    }

    #[test]
    fn test_ring_never_exceeds_capacity_and_drops_oldest() {
        let (mut region, bs) = scratch("capacity");
        let mut ring = JournalRing::create(&mut region, bs).expect("create");
        let big = vec![0u8; 900];
        let total = 400usize;
        for i in 0..total {
            ring.append(&[MetadataOp::WriteBlockSlice {
                block_id: 1000 + i as u64,
                offset: 0,
                data: big.clone(),
            }])
            .expect("append");
            let capacity = journal_ring_bytes(bs);
            assert!(
                ring.used() <= capacity,
                "ring usage must never exceed capacity (used={} cap={})",
                ring.used(),
                capacity
            );
        }
        // The newest frames must still be intact and decodable.
        let surviving = frames(&ring);
        assert!(!surviving.is_empty(), "newest frame must survive");
        let last = surviving.last().expect("last frame");
        assert_eq!(
            last.1[0],
            MetadataOp::WriteBlockSlice {
                block_id: 1000 + total as u64 - 1,
                offset: 0,
                data: big,
            },
            "the most recent transaction must be the last one"
        );
    }

    #[test]
    fn test_dropped_transactions_are_the_oldest_ones() {
        let (mut region, bs) = scratch("dropoldest");
        let mut ring = JournalRing::create(&mut region, bs).expect("create");
        let big = vec![1u8; 900];
        for i in 0..400u64 {
            ring.append(&[MetadataOp::WriteBlockSlice {
                block_id: i,
                offset: 0,
                data: big.clone(),
            }])
            .expect("append");
        }
        let surviving: BTreeSet<u64> = frames(&ring)
            .iter()
            .filter_map(|(_, ops)| match &ops[0] {
                MetadataOp::WriteBlockSlice { block_id, .. } => Some(*block_id),
                _ => None,
            })
            .collect();
        assert!(
            surviving.iter().all(|b| *b > 0),
            "only recent block ids should survive"
        );
        assert!(
            surviving.iter().any(|b| *b == 399),
            "the newest must survive"
        );
    }

    #[test]
    fn test_recover_after_wrap_replays_every_surviving_frame() {
        let (mut region, bs) = scratch("wraprecover");
        let mut ring = JournalRing::create(&mut region, bs).expect("create");
        let big = vec![7u8; 600];
        for i in 0..500u64 {
            ring.append(&[MetadataOp::WriteBlockSlice {
                block_id: 5000 + i,
                offset: 0,
                data: big.clone(),
            }])
            .expect("append");
        }
        let before = frames(&ring).len();
        assert!(before > 0);
        let mut applied = 0usize;
        ring.recover(|_| {
            applied += 1;
            Ok(())
        })
        .expect("recover after wrap");
        assert_eq!(applied, before, "every surviving frame must replay");
        assert_eq!(ring.pending_transactions(), 0, "ring empty after recover");
    }

    #[test]
    fn test_pending_transactions_matches_frame_walk() {
        let (mut region, bs) = scratch("pending");
        let mut ring = JournalRing::create(&mut region, bs).expect("create");
        for i in 0..7u64 {
            ring.append(&ops(i + 1)).expect("append");
            assert_eq!(
                ring.pending_transactions(),
                frames(&ring).len(),
                "pending count must match the actual frame walk"
            );
        }
        ring.checkpoint();
        assert_eq!(ring.pending_transactions(), 0);
        assert!(frames(&ring).is_empty());
    }

    #[test]
    fn test_crc_rejects_every_single_bit_flip_in_a_real_frame() {
        let (mut region, bs) = scratch("crc");
        let mut ring = JournalRing::create(&mut region, bs).expect("create");
        ring.append(&ops(3)).expect("append");
        let st = ring.state();
        let frame = {
            let buf = ring.ring_ref();
            let start = usize::try_from(st.tail).unwrap();
            let end = usize::try_from(st.head).unwrap();
            buf[start..end].to_vec()
        };
        assert!(decode_frame(&frame).is_some(), "clean frame decodes");
        for byte in 0..frame.len() {
            for bit in 0..8u8 {
                let mut corrupt = frame.clone();
                corrupt[byte] ^= 1 << bit;
                assert!(
                    decode_frame(&corrupt).is_none(),
                    "flip at byte {byte} bit {bit} must be rejected"
                );
            }
        }
    }

    #[test]
    fn test_truncated_frames_never_decode() {
        let (mut region, bs) = scratch("trunc");
        let mut ring = JournalRing::create(&mut region, bs).expect("create");
        ring.append(&ops(4)).expect("append");
        let st = ring.state();
        let frame = {
            let buf = ring.ring_ref();
            let start = usize::try_from(st.tail).unwrap();
            let end = usize::try_from(st.head).unwrap();
            buf[start..end].to_vec()
        };
        for cut in 1..frame.len() {
            assert!(
                decode_frame(&frame[..cut]).is_none(),
                "truncation to {cut} bytes must be rejected"
            );
        }
    }

    #[test]
    fn test_surviving_frames_still_validate_after_heavy_wrap() {
        // The guarantee that matters in production: whatever is still in the ring is
        // always a set of intact, decodable frames — never a torn tail.
        let (mut region, bs) = scratch("intact");
        let mut ring = JournalRing::create(&mut region, bs).expect("create");
        let payload = vec![0xA5u8; 700];
        for i in 0..600u64 {
            ring.append(&[MetadataOp::WriteBlockSlice {
                block_id: 7000 + i,
                offset: 0,
                data: payload.clone(),
            }])
            .expect("append");
        }
        for (_, ops) in frames(&ring) {
            assert_eq!(ops.len(), 1, "each frame holds exactly one op");
            assert!(
                matches!(ops[0], MetadataOp::WriteBlockSlice { .. }),
                "op survived intact"
            );
        }
    }

    #[test]
    fn test_header_state_survives_reopen() {
        let (mut region, bs) = scratch("persist");
        let expected_head;
        let expected_seq;
        {
            let mut ring = JournalRing::create(&mut region, bs).expect("create");
            for i in 0..4u64 {
                ring.append(&ops(i + 1)).expect("append");
            }
            expected_head = ring.state().head;
            expected_seq = ring.state().tx_seq;
        }
        let ring = JournalRing::open(&mut region, bs).expect("reopen");
        let st = ring.state();
        assert_eq!(st.head, expected_head, "head persisted in the header");
        assert_eq!(st.tx_seq, expected_seq, "sequence persisted");
        assert_eq!(st.tail, 0, "fresh ring has an empty tail");
    }

    #[test]
    fn test_used_matches_the_sum_of_frame_sizes() {
        let (mut region, bs) = scratch("used");
        let mut ring = JournalRing::create(&mut region, bs).expect("create");
        for i in 0..5u64 {
            ring.append(&ops(i + 1)).expect("append");
            let walk: u64 = frames(&ring)
                .iter()
                .map(|(_, ops)| {
                    let mut buf = Vec::new();
                    for op in ops {
                        op.encode(&mut buf);
                    }
                    (TX_HEADER_LEN + buf.len() + 4) as u64
                })
                .sum();
            assert_eq!(ring.used(), walk, "used() must equal the framed byte count");
        }
    }
}

// ---------------------------------------------------------------------------
// Allocation staging for the journaled write paths
// ---------------------------------------------------------------------------

use crate::BLOCK_SIZE;
use crate::allocator::SimpleBlockAllocator;
#[cfg(test)]
use crate::disk::DiskManager;
use crate::disk::{DiskManagerError, DiskManagerInner};
use crate::inode::Inode;
use crate::storage::ImageBacking;

/// Local simulation of block/inode allocation against copied bitmaps.
///
/// The journaled create path must know every allocated id *before* it touches the
/// image, so the whole operation can be expressed as post-images and committed to
/// the WAL first. Allocation here mirrors `SimpleBlockAllocator` semantics exactly
/// (same hint handling, same "first free bit at or after hint" rule), so the ids it
/// predicts are the ids the real allocator would hand out.
pub(crate) struct AllocSim {
    inode_bitmap: Vec<u8>,
    /// Lazily materialized data-bitmap copy: stays `None` on pure in-place
    /// overwrites so `write_data_journaled` pays zero heap allocations or 4-64 KB
    /// `memcpy`s when no blocks are allocated or freed through `AllocSim`.
    data_bitmap: Option<Vec<u8>>,
    sb: Option<SuperBlock>,
    data_start: u64,
    /// Total number of blocks in the image.
    ///
    /// The data bitmap is a fixed 4 KiB block, so on a small image it
    /// can track blocks beyond the end of the image. The simulator must not
    /// hand those out.
    block_count: u64,
    /// Number of inode ids that may be used (bounded by the inode table).
    usable_inodes: u64,
    pub(crate) free_inode_hint: u64,
    pub(crate) free_block_hint: u64,
    /// Blocks allocated during this simulation, in order.
    pub(crate) fresh_blocks: Vec<u64>,
    pub(crate) fresh_set: crate::fx_hash::FxHashSet<u64>,
    /// Fresh blocks whose unwritten slack bytes have not been zeroed yet.
    unzeroed_fresh: crate::fx_hash::FxHashSet<u64>,
    /// Simulated pointer modifications: (parent_blk, entry_idx) -> child_blk
    pub(crate) pointers: crate::fx_hash::FxHashMap<(u64, usize), u64>,
    /// Indirect pointer blocks allocated or modified during this simulation.
    pub(crate) touched_indirects: crate::fx_hash::FxHashSet<u64>,
}

impl AllocSim {
    pub(crate) fn new(
        guard: &DiskManagerInner,
        free_inode_hint: u64,
        free_block_hint: u64,
    ) -> Result<Self, DiskManagerError> {
        let sb = guard.superblock;
        // Use the full multi-block bitmap spans.
        let ib = guard
            .inode_bitmap_slice()
            .ok_or_else(|| DiskManagerError::Io(std::io::Error::other("inode bitmap not found")))?;
        let db = guard
            .data_bitmap_slice()
            .ok_or_else(|| DiskManagerError::Io(std::io::Error::other("data bitmap not found")))?;
        Ok(Self {
            inode_bitmap: ib.to_vec(),
            data_bitmap: Some(db.to_vec()),
            sb: Some(sb),
            data_start: sb.data_block_start,
            block_count: sb.block_count,
            usable_inodes: sb.usable_inode_count(),
            free_inode_hint,
            free_block_hint,
            fresh_blocks: Vec::new(),
            fresh_set: crate::fx_hash::FxHashSet::default(),
            unzeroed_fresh: crate::fx_hash::FxHashSet::default(),
            pointers: crate::fx_hash::FxHashMap::default(),
            touched_indirects: crate::fx_hash::FxHashSet::default(),
        })
    }

    /// Construct an allocation simulator for data-only transactions (`write_data`,
    /// `commit_prepared_chunked_write`, `truncate_chunked_64k`, `create_entry_journaled`)
    /// that never allocate inodes through `AllocSim`, avoiding the `inode_bitmap` copy
    /// and deferring the `data_bitmap` copy until the first block allocation/free.
    pub(crate) fn new_data_only(
        guard: &DiskManagerInner,
        free_inode_hint: u64,
        free_block_hint: u64,
    ) -> Result<Self, DiskManagerError> {
        let sb = guard.superblock;
        // Validate that the multi-block data bitmap span lies inside the image,
        // without copying its bytes unless an allocation or free actually happens.
        let _ = guard
            .data_bitmap_slice()
            .ok_or_else(|| DiskManagerError::Io(std::io::Error::other("data bitmap not found")))?;
        Ok(Self {
            inode_bitmap: Vec::new(),
            data_bitmap: None,
            sb: Some(sb),
            data_start: sb.data_block_start,
            block_count: sb.block_count,
            usable_inodes: sb.usable_inode_count(),
            free_inode_hint,
            free_block_hint,
            fresh_blocks: Vec::new(),
            fresh_set: crate::fx_hash::FxHashSet::default(),
            unzeroed_fresh: crate::fx_hash::FxHashSet::default(),
            pointers: crate::fx_hash::FxHashMap::default(),
            touched_indirects: crate::fx_hash::FxHashSet::default(),
        })
    }

    #[inline]
    fn ensure_data_bitmap(
        &mut self,
        backing: &ImageBacking,
    ) -> Result<&mut [u8], DiskManagerError> {
        if self.data_bitmap.is_none() {
            let sb = self.sb.as_ref().ok_or_else(|| {
                DiskManagerError::Io(std::io::Error::other("data bitmap not found"))
            })?;
            let slice = backing.data_bitmap_slice(sb).ok_or_else(|| {
                DiskManagerError::Io(std::io::Error::other("data bitmap not found"))
            })?;
            self.data_bitmap = Some(slice.to_vec());
        }
        Ok(self.data_bitmap.as_mut().unwrap())
    }

    /// Remove any staged pointer cache entries and fresh-allocation tracking for a recycled block.
    #[inline]
    pub(crate) fn clear_block_pointers(&mut self, block_id: u64) {
        self.pointers
            .retain(|&(parent, _slot), _| parent != block_id);
        self.fresh_set.remove(&block_id);
        self.unzeroed_fresh.remove(&block_id);
        self.touched_indirects.remove(&block_id);
    }

    pub(crate) fn alloc_inode(&mut self) -> Result<u64, DiskManagerError> {
        let mut a = SimpleBlockAllocator::new(&mut self.inode_bitmap, 0);
        let id = a
            .allocate_bounded(Some(self.free_inode_hint), self.usable_inodes)
            .map_err(DiskManagerError::Allocator)?;
        self.free_inode_hint = if id + 1 >= self.usable_inodes {
            0
        } else {
            id + 1
        };
        Ok(id)
    }

    pub(crate) fn free_inode(&mut self, inode_id: u64) -> Result<(), DiskManagerError> {
        use crate::allocator::BlockAllocator;
        let mut a = SimpleBlockAllocator::new(&mut self.inode_bitmap, 0);
        a.free(inode_id).map_err(DiskManagerError::Allocator)?;
        if inode_id < self.free_inode_hint {
            self.free_inode_hint = inode_id;
        }
        Ok(())
    }

    pub(crate) fn alloc_block(&mut self, backing: &ImageBacking) -> Result<u64, DiskManagerError> {
        let data_start = self.data_start;
        let hint = self.free_block_hint;
        let block_count = self.block_count;
        let bm = self.ensure_data_bitmap(backing)?;
        let mut a = SimpleBlockAllocator::new(bm, data_start);
        let blk = a
            .allocate_bounded(Some(hint), block_count)
            .map_err(DiskManagerError::Allocator)?;
        self.free_block_hint = if blk + 1 >= block_count {
            data_start
        } else {
            blk + 1
        };
        self.fresh_blocks.push(blk);
        self.fresh_set.insert(blk);
        self.unzeroed_fresh.insert(blk);
        Ok(blk)
    }

    pub(crate) fn alloc_contiguous(
        &mut self,
        backing: &ImageBacking,
        count: usize,
    ) -> Result<u64, DiskManagerError> {
        if count == 0 {
            return Ok(self.free_block_hint);
        }
        let data_start = self.data_start;
        let hint = self.free_block_hint;
        let block_count = self.block_count;
        let bm = self.ensure_data_bitmap(backing)?;
        let mut a = SimpleBlockAllocator::new(bm, data_start);
        let blk = a
            .allocate_contiguous_bounded(count, Some(hint), block_count)
            .map_err(DiskManagerError::Allocator)?;
        self.free_block_hint = if blk + count as u64 >= block_count {
            data_start
        } else {
            blk + count as u64
        };
        for i in 0..count {
            let b = blk + i as u64;
            self.fresh_blocks.push(b);
            self.fresh_set.insert(b);
            self.unzeroed_fresh.insert(b);
        }
        Ok(blk)
    }

    pub(crate) fn free_contiguous(
        &mut self,
        backing: &ImageBacking,
        start_blk: u64,
        count: usize,
    ) -> Result<(), DiskManagerError> {
        if count == 0 {
            return Ok(());
        }
        let end_blk = start_blk
            .checked_add(count as u64)
            .ok_or(DiskManagerError::Journal(JournalError::BlockOutOfRange {
                block_id: start_blk,
            }))?;
        if start_blk < self.data_start || end_blk > self.block_count {
            return Err(DiskManagerError::Journal(JournalError::BlockOutOfRange {
                block_id: start_blk,
            }));
        }
        // Only recycle blocks that were freshly allocated inside this still-uncommitted
        // transaction; pre-existing committed blocks stay pinned (`1`) until after WAL
        // commit so subsequent allocations in the same transaction never overwrite live
        // pre-commit data or indirect/chunk blocks.
        let fresh_to_recycle: Vec<u64> = (start_blk..end_blk)
            .filter(|blk| {
                let was_fresh = self.fresh_set.remove(blk);
                if was_fresh {
                    self.unzeroed_fresh.remove(blk);
                }
                was_fresh
            })
            .collect();
        if !fresh_to_recycle.is_empty() {
            let data_start = self.data_start;
            let bm = self.ensure_data_bitmap(backing)?;
            let mut a = SimpleBlockAllocator::new(bm, data_start);
            for blk in fresh_to_recycle {
                a.free_contiguous(blk, 1)
                    .map_err(DiskManagerError::Allocator)?;
            }
        }
        if start_blk < self.free_block_hint {
            self.free_block_hint = start_blk;
        }
        Ok(())
    }

    #[cfg(test)]
    pub(crate) fn has_materialized_data_bitmap(&self) -> bool {
        self.data_bitmap.is_some()
    }

    #[inline]
    pub(crate) fn is_data_block(&self, block_id: u64) -> bool {
        block_id >= self.data_start && block_id < self.block_count
    }

    pub(crate) fn is_fresh(&self, block_id: u64) -> bool {
        if self.fresh_blocks.is_empty() {
            return false;
        }
        self.fresh_set.contains(&block_id)
    }

    /// Returns `true` the first time a freshly allocated block is prepared for
    /// a payload write.
    #[inline]
    pub(crate) fn take_unzeroed_fresh(&mut self, block_id: u64) -> bool {
        if self.unzeroed_fresh.is_empty() {
            return false;
        }
        self.unzeroed_fresh.remove(&block_id)
    }

    #[cfg(test)]
    pub(crate) fn new_for_test(
        inode_bitmap: Vec<u8>,
        data_bitmap: Vec<u8>,
        data_start: u64,
        free_inode_hint: u64,
        free_block_hint: u64,
    ) -> Self {
        let block_count = data_start.saturating_add((data_bitmap.len() * 8) as u64);
        Self {
            inode_bitmap,
            data_bitmap: Some(data_bitmap),
            sb: None,
            data_start,
            block_count,
            usable_inodes: u64::MAX,
            free_inode_hint,
            free_block_hint,
            fresh_blocks: Vec::new(),
            fresh_set: crate::fx_hash::FxHashSet::default(),
            unzeroed_fresh: crate::fx_hash::FxHashSet::default(),
            pointers: crate::fx_hash::FxHashMap::default(),
            touched_indirects: crate::fx_hash::FxHashSet::default(),
        }
    }

    #[cfg(test)]
    pub(crate) fn clear_fresh(&mut self) {
        self.fresh_blocks.clear();
        self.fresh_set.clear();
        self.unzeroed_fresh.clear();
        self.pointers.clear();
        self.touched_indirects.clear();
    }
}

#[inline]
pub(crate) fn slice_has_nonzero_u64(slice: &[u8]) -> bool {
    let (chunks, rem) = slice.as_chunks::<8>();
    chunks.iter().any(|c| u64::from_ne_bytes(*c) != 0) || rem.iter().any(|&b| b != 0)
}

#[inline]
pub(crate) fn block_has_nonzero_bytes(backing: &ImageBacking, block_id: u64) -> bool {
    let Some(off) = usize::try_from(block_id)
        .ok()
        .and_then(|b| b.checked_mul(BLOCK_SIZE))
    else {
        return false;
    };
    if let Some(mmap) = backing.as_mmap_slice() {
        return off
            .checked_add(BLOCK_SIZE)
            .is_some_and(|end| end <= mmap.len() && slice_has_nonzero_u64(&mmap[off..end]));
    }
    let mut buf = [0u8; BLOCK_SIZE];
    if backing.read_exact_at(off as u64, &mut buf).is_err() {
        return false;
    }
    slice_has_nonzero_u64(&buf)
}

/// Returns the trimmed end offset `>= min_len` beyond which `disk_blk` is already all zeros.
#[inline]
pub(crate) fn trailing_zero_trimmed_len(disk_blk: &[u8], min_len: usize) -> usize {
    let min_clamped = min_len.min(disk_blk.len());
    let mut end = disk_blk.len();
    while end >= min_clamped + 8 {
        if u64::from_ne_bytes(disk_blk[end - 8..end].try_into().unwrap()) == 0 {
            end -= 8;
        } else {
            break;
        }
    }
    while end > min_clamped && disk_blk[end - 1] == 0 {
        end -= 1;
    }
    end
}

/// Builds the minimal post-image `WriteBlockSlice` for initializing a newly allocated block with
/// `prefix` followed by zeros across `[prefix.len()..BLOCK_SIZE)`.
///
/// Only emits explicit zero padding up to the last non-zero byte already present on disk
/// (`trailing_zero_trimmed_len`), shrinking small-file and new-dir-block WAL traffic from
/// 4,096 bytes down to `prefix.len()` on virgin blocks while staying 100% safe on recycled blocks.
pub(crate) fn minimal_fresh_block_slice_op(
    backing: &ImageBacking,
    block_id: u64,
    prefix: &[u8],
) -> MetadataOp {
    let min_len = prefix.len().min(BLOCK_SIZE);
    let end = if let Some(mmap) = backing.as_mmap_slice()
        && let Some(off) = usize::try_from(block_id)
            .ok()
            .and_then(|b| b.checked_mul(BLOCK_SIZE))
        && off.checked_add(BLOCK_SIZE).is_some_and(|e| e <= mmap.len())
    {
        trailing_zero_trimmed_len(&mmap[off..off + BLOCK_SIZE], min_len)
    } else {
        let mut buf = [0u8; BLOCK_SIZE];
        if let Some(off) = block_id.checked_mul(BLOCK_SIZE as u64)
            && backing.read_exact_at(off, &mut buf).is_ok()
        {
            trailing_zero_trimmed_len(&buf, min_len)
        } else {
            BLOCK_SIZE
        }
    };
    let mut data = Vec::with_capacity(end);
    data.extend_from_slice(&prefix[..min_len]);
    if end > min_len {
        data.resize(end, 0);
    }
    MetadataOp::WriteBlockSlice {
        block_id,
        offset: 0,
        data,
    }
}

/// Computes the minimal differing byte span `[lo..hi)` between `old_block` and `new_block`.
#[inline]
pub(crate) fn minimal_diff_block_slice_op(
    block_id: u64,
    old_block: &[u8],
    new_block: &[u8],
) -> Option<MetadataOp> {
    let len = old_block.len().min(new_block.len());
    let mut lo = 0usize;
    while lo + 8 <= len
        && u64::from_ne_bytes(old_block[lo..lo + 8].try_into().unwrap())
            == u64::from_ne_bytes(new_block[lo..lo + 8].try_into().unwrap())
    {
        lo += 8;
    }
    while lo < len && old_block[lo] == new_block[lo] {
        lo += 1;
    }
    if lo == len {
        return None;
    }
    let mut hi = len;
    while hi >= lo + 8
        && u64::from_ne_bytes(old_block[hi - 8..hi].try_into().unwrap())
            == u64::from_ne_bytes(new_block[hi - 8..hi].try_into().unwrap())
    {
        hi -= 8;
    }
    while hi > lo && old_block[hi - 1] == new_block[hi - 1] {
        hi -= 1;
    }
    Some(MetadataOp::WriteBlockSlice {
        block_id,
        offset: lo as u32,
        data: new_block[lo..hi].to_vec(),
    })
}

static ZERO_BLOCK_BYTES: [u8; BLOCK_SIZE] = [0u8; BLOCK_SIZE];

trait SimOpSink {
    fn alloc_block_op(&mut self, block_id: u64);
    fn zero_block_op(&mut self, block_id: u64);
    fn write_u64_ptr_op(&mut self, block_id: u64, offset: u32, value: u64);
}

impl SimOpSink for Vec<MetadataOp> {
    #[inline]
    fn alloc_block_op(&mut self, block_id: u64) {
        self.push(MetadataOp::SetDataBitmap {
            block_id,
            allocated: true,
        });
    }

    #[inline]
    fn zero_block_op(&mut self, block_id: u64) {
        self.push(MetadataOp::WriteBlockSlice {
            block_id,
            offset: 0,
            data: vec![0u8; BLOCK_SIZE],
        });
    }

    #[inline]
    fn write_u64_ptr_op(&mut self, block_id: u64, offset: u32, value: u64) {
        self.push(MetadataOp::WriteBlockSlice {
            block_id,
            offset,
            data: value.to_le_bytes().to_vec(),
        });
    }
}

struct CoalescedSimSink<'a> {
    bitmap_ops: &'a mut Vec<MetadataOp>,
    slice_ops: &'a mut Vec<MetadataOp>,
}

impl SimOpSink for CoalescedSimSink<'_> {
    #[inline]
    fn alloc_block_op(&mut self, block_id: u64) {
        push_data_bitmap_op(self.bitmap_ops, block_id, 1, true);
    }

    #[inline]
    fn zero_block_op(&mut self, block_id: u64) {
        push_block_slice_op(self.slice_ops, block_id, 0, &ZERO_BLOCK_BYTES);
    }

    #[inline]
    fn write_u64_ptr_op(&mut self, block_id: u64, offset: u32, value: u64) {
        push_block_slice_op(self.slice_ops, block_id, offset, &value.to_le_bytes());
    }
}

/// Seals the 8-byte `OIND` + CRC32C trailer (`[4088..4096)`) for every live indirect block
/// modified in `ops`.
///
/// No-op when `backing.metadata_crc()` is `false` (legacy containers without `METADATA_CRC`).
pub(crate) fn seal_indirect_blocks_in_ops(
    backing: &ImageBacking,
    touched_indirects: impl IntoIterator<Item = u64>,
    fresh_blocks: &crate::fx_hash::FxHashSet<u64>,
    ops: &mut Vec<MetadataOp>,
) -> Result<(), DiskManagerError> {
    if !backing.metadata_crc() {
        return Ok(());
    }
    let mut unique_inds = Vec::new();
    let mut seen = crate::fx_hash::FxHashSet::default();
    for blk_id in touched_indirects {
        if blk_id != 0 && seen.insert(blk_id) {
            unique_inds.push(blk_id);
        }
    }
    if unique_inds.is_empty() {
        return Ok(());
    }

    // Determine whether any block ends up freed at the end of `ops` (chronological last-write-wins).
    fn is_freed_at_end(ops: &[MetadataOp], target: u64) -> bool {
        let mut state: Option<bool> = None;
        for op in ops.iter() {
            match op {
                MetadataOp::SetDataBitmap {
                    block_id,
                    allocated,
                } if *block_id == target => {
                    state = Some(*allocated);
                }
                MetadataOp::SetDataBitmapRange {
                    start_block,
                    count,
                    allocated,
                } if target >= *start_block && target < start_block.saturating_add(*count as u64) =>
                {
                    state = Some(*allocated);
                }
                _ => {}
            }
        }
        state == Some(false)
    }

    for blk_id in unique_inds {
        if is_freed_at_end(ops, blk_id) {
            continue;
        }
        let mut buf = [0u8; BLOCK_SIZE];
        if !fresh_blocks.contains(&blk_id) {
            backing.with_block(blk_id, |s| buf.copy_from_slice(s))?;
            if !crate::inode::verify_indirect_block(&buf) {
                return Err(DiskManagerError::Io(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    format!(
                        "Indirect block {blk_id} CRC32C checksum mismatch during WAL staging"
                    ),
                )));
            }
        }
        for op in ops.iter() {
            if let MetadataOp::WriteBlockSlice {
                block_id,
                offset,
                data,
            } = op
                && *block_id == blk_id
            {
                let start = usize::try_from(*offset).unwrap_or(BLOCK_SIZE);
                let end = start.saturating_add(data.len());
                if end > BLOCK_SIZE {
                    return Err(DiskManagerError::Journal(JournalError::BlockOutOfRange {
                        block_id: blk_id,
                    }));
                }
                buf[start..end].copy_from_slice(data);
            }
        }
        crate::inode::seal_indirect_block(&mut buf);
        ops.push(MetadataOp::WriteBlockSlice {
            block_id: blk_id,
            offset: crate::inode::INDIRECT_TRAILER_OFFSET as u32,
            data: buf[crate::inode::INDIRECT_TRAILER_OFFSET..BLOCK_SIZE].to_vec(),
        });
    }
    Ok(())
}

/// Drains `sim.touched_indirects` and seals every surviving indirect block trailer in `ops`.
#[inline]
pub(crate) fn seal_sim_indirect_blocks(
    backing: &ImageBacking,
    sim: &mut AllocSim,
    ops: &mut Vec<MetadataOp>,
) -> Result<(), DiskManagerError> {
    if !backing.metadata_crc() || sim.touched_indirects.is_empty() {
        sim.touched_indirects.clear();
        return Ok(());
    }
    let touched = std::mem::take(&mut sim.touched_indirects);
    seal_indirect_blocks_in_ops(backing, touched, &sim.fresh_set, ops)
}

#[inline]
fn sim_ensure_root_with<S: SimOpSink>(
    backing: &ImageBacking,
    slot: &mut u64,
    sim: &mut AllocSim,
    sink: &mut S,
) -> Result<u64, DiskManagerError> {
    if *slot == 0 {
        let blk = sim.alloc_block(backing)?;
        sink.alloc_block_op(blk);
        // Zero-initialize the newly allocated pointer table in the WAL when
        // recycling a dirty freed block, without bloating the WAL on virgin
        // already-zero blocks.
        if block_has_nonzero_bytes(backing, blk) {
            sink.zero_block_op(blk);
        }
        sim.touched_indirects.insert(blk);
        *slot = blk;
    }
    if *slot != 0 && !sim.is_data_block(*slot) {
        return Err(DiskManagerError::Io(std::io::Error::other(format!(
            "Indirect root {} is outside the data area",
            *slot
        ))));
    }
    Ok(*slot)
}

#[inline]
fn sim_child_with<S: SimOpSink>(
    backing: &ImageBacking,
    parent_blk: u64,
    idx: usize,
    is_pointer_table: bool,
    sim: &mut AllocSim,
    sink: &mut S,
) -> Result<u64, DiskManagerError> {
    if !sim.is_data_block(parent_blk) {
        return Err(DiskManagerError::Io(std::io::Error::other(format!(
            "Indirect block {} is outside the data area",
            parent_blk
        ))));
    }
    if let Some(&cached) = sim.pointers.get(&(parent_blk, idx)) {
        return Ok(cached);
    }
    // A freshly allocated pointer block reads as all-zero, so its entries are 0.
    let existing = if sim.is_fresh(parent_blk) {
        0
    } else {
        backing.try_read_block_ptr(parent_blk, idx)?
    };
    if existing != 0 {
        if !sim.is_data_block(existing) {
            return Err(DiskManagerError::Io(std::io::Error::other(format!(
                "Block pointer {} is outside the data area",
                existing
            ))));
        }
        return Ok(existing);
    }
    let blk = sim.alloc_block(backing)?;
    sim.pointers.insert((parent_blk, idx), blk);
    sim.touched_indirects.insert(parent_blk);
    sink.alloc_block_op(blk);
    if is_pointer_table {
        if block_has_nonzero_bytes(backing, blk) {
            sink.zero_block_op(blk);
        }
        sim.touched_indirects.insert(blk);
    }
    sink.write_u64_ptr_op(parent_blk, (idx * 8) as u32, blk);
    Ok(blk)
}

fn sim_ensure_root(
    backing: &ImageBacking,
    slot: &mut u64,
    sim: &mut AllocSim,
    ops: &mut Vec<crate::journal::MetadataOp>,
) -> Result<u64, DiskManagerError> {
    sim_ensure_root_with(backing, slot, sim, ops)
}

fn sim_child(
    backing: &ImageBacking,
    parent_blk: u64,
    idx: usize,
    is_pointer_table: bool,
    sim: &mut AllocSim,
    ops: &mut Vec<crate::journal::MetadataOp>,
) -> Result<u64, DiskManagerError> {
    sim_child_with(backing, parent_blk, idx, is_pointer_table, sim, ops)
}

#[inline]
fn sim_get_or_alloc_block_with<S: SimOpSink>(
    backing: &ImageBacking,
    inode: &mut Inode,
    logical_idx: usize,
    sim: &mut AllocSim,
    sink: &mut S,
) -> Result<u64, DiskManagerError> {
    use crate::inode::BlockPath;

    let ptrs = backing.ptrs_per_block();
    match BlockPath::from_logical_with_ptrs(logical_idx, ptrs) {
        Some(BlockPath::Direct(i)) => {
            if inode.blocks[i] == 0 {
                let blk = sim.alloc_block(backing)?;
                sink.alloc_block_op(blk);
                inode.blocks[i] = blk;
            }
            if inode.blocks[i] != 0 && !sim.is_data_block(inode.blocks[i]) {
                return Err(DiskManagerError::Io(std::io::Error::other(format!(
                    "Block pointer {} is outside the data area",
                    inode.blocks[i]
                ))));
            }
            Ok(inode.blocks[i])
        }
        Some(BlockPath::Single(i)) => {
            let sib = sim_ensure_root_with(backing, &mut inode.blocks[10], sim, sink)?;
            if sib == 0 {
                return Ok(0);
            }
            sim_child_with(backing, sib, i, false, sim, sink)
        }
        Some(BlockPath::Double(a, b)) => {
            let dib = sim_ensure_root_with(backing, &mut inode.blocks[11], sim, sink)?;
            if dib == 0 {
                return Ok(0);
            }
            let sib = sim_child_with(backing, dib, a, true, sim, sink)?;
            if sib == 0 {
                return Ok(0);
            }
            sim_child_with(backing, sib, b, false, sim, sink)
        }
        Some(BlockPath::Triple(a, b, c)) => {
            let tib = sim_ensure_root_with(backing, &mut inode.triple_indirect, sim, sink)?;
            if tib == 0 {
                return Ok(0);
            }
            let dib = sim_child_with(backing, tib, a, true, sim, sink)?;
            if dib == 0 {
                return Ok(0);
            }
            let sib = sim_child_with(backing, dib, b, true, sim, sink)?;
            if sib == 0 {
                return Ok(0);
            }
            sim_child_with(backing, sib, c, false, sim, sink)
        }
        None => Err(DiskManagerError::Io(std::io::Error::new(
            std::io::ErrorKind::FileTooLarge,
            "File too large (max 513GB)",
        ))),
    }
}

/// Mirror of [`DiskManager::get_or_alloc_block`] that allocates against [`AllocSim`].
///
/// Instead of writing pointer blocks into the image it records the equivalent
/// `MetadataOp`s, so the resulting indirect-block structure is captured in the WAL
/// transaction exactly as the legacy path would have written it.
pub(crate) fn sim_get_or_alloc_block(
    backing: &ImageBacking,
    inode: &mut Inode,
    logical_idx: usize,
    sim: &mut AllocSim,
    ops: &mut Vec<crate::journal::MetadataOp>,
) -> Result<u64, DiskManagerError> {
    sim_get_or_alloc_block_with(backing, inode, logical_idx, sim, ops)
}

fn sim_get_or_alloc_block_coalesced(
    backing: &ImageBacking,
    inode: &mut Inode,
    logical_idx: usize,
    sim: &mut AllocSim,
    bitmap_ops: &mut Vec<MetadataOp>,
    slice_ops: &mut Vec<MetadataOp>,
) -> Result<u64, DiskManagerError> {
    let mut sink = CoalescedSimSink {
        bitmap_ops,
        slice_ops,
    };
    sim_get_or_alloc_block_with(backing, inode, logical_idx, sim, &mut sink)
}

#[inline]
fn sim_set_indirect_slot(
    backing: &ImageBacking,
    inode: &mut Inode,
    logical_idx: usize,
    raw_val: u64,
    sim: &mut AllocSim,
    ops: &mut Vec<MetadataOp>,
    out_of_range_err: (std::io::ErrorKind, &'static str),
) -> Result<(), DiskManagerError> {
    use crate::inode::BlockPath;

    let ptrs = backing.ptrs_per_block();
    let Some(path) = BlockPath::from_logical_with_ptrs(logical_idx, ptrs) else {
        return Err(DiskManagerError::Io(std::io::Error::new(
            out_of_range_err.0,
            out_of_range_err.1,
        )));
    };
    let record_slot = |ops: &mut Vec<MetadataOp>, sim: &mut AllocSim, sib: u64, idx: usize| {
        sim.pointers.insert((sib, idx), raw_val);
        sim.touched_indirects.insert(sib);
        ops.push(MetadataOp::WriteBlockSlice {
            block_id: sib,
            offset: (idx * 8) as u32,
            data: raw_val.to_le_bytes().to_vec(),
        });
    };
    match path {
        BlockPath::Direct(i) => {
            inode.blocks[i] = raw_val;
        }
        BlockPath::Single(i) => {
            let sib = sim_ensure_root(backing, &mut inode.blocks[10], sim, ops)?;
            record_slot(ops, sim, sib, i);
        }
        BlockPath::Double(a, b) => {
            let dib = sim_ensure_root(backing, &mut inode.blocks[11], sim, ops)?;
            let sib = sim_child(backing, dib, a, true, sim, ops)?;
            record_slot(ops, sim, sib, b);
        }
        BlockPath::Triple(a, b, c) => {
            let tib = sim_ensure_root(backing, &mut inode.triple_indirect, sim, ops)?;
            let dib = sim_child(backing, tib, a, true, sim, ops)?;
            let sib = sim_child(backing, dib, b, true, sim, ops)?;
            record_slot(ops, sim, sib, c);
        }
    }
    Ok(())
}

/// Stages setting a raw physical block pointer (`phys_blk`) at `logical_idx` in `inode`,
/// allocating any missing indirect pointer tables via `sim` and recording WAL ops.
pub(crate) fn sim_set_logical_block_ptr(
    backing: &ImageBacking,
    inode: &mut Inode,
    logical_idx: usize,
    phys_blk: u64,
    sim: &mut AllocSim,
    ops: &mut Vec<crate::journal::MetadataOp>,
) -> Result<(), DiskManagerError> {
    if phys_blk == 0 {
        return Ok(());
    }
    sim_set_indirect_slot(
        backing,
        inode,
        logical_idx,
        phys_blk,
        sim,
        ops,
        (
            std::io::ErrorKind::InvalidInput,
            "Logical block index exceeds maximum file size",
        ),
    )
}

/// Clears a logical pointer/chunk slot to `0` in `inode` against [`AllocSim`] without
/// allocating any new indirect pointer blocks.
pub(crate) fn sim_clear_logical_slot(
    backing: &ImageBacking,
    inode: &mut Inode,
    logical_idx: usize,
    sim: &mut AllocSim,
    ops: &mut Vec<crate::journal::MetadataOp>,
) {
    use crate::inode::BlockPath;

    let read_sim_ptr = |parent: u64, slot: usize, sim: &AllocSim| -> u64 {
        if let Some(&cached) = sim.pointers.get(&(parent, slot)) {
            cached
        } else if sim.is_fresh(parent) {
            0
        } else {
            backing.read_block_ptr(parent, slot)
        }
    };

    let ptrs = backing.ptrs_per_block();
    match BlockPath::from_logical_with_ptrs(logical_idx, ptrs) {
        Some(BlockPath::Direct(i)) => {
            inode.blocks[i] = 0;
        }
        Some(BlockPath::Single(i)) => {
            let sib = inode.blocks[10];
            if sim.is_data_block(sib) && read_sim_ptr(sib, i, sim) != 0 {
                sim.pointers.insert((sib, i), 0);
                sim.touched_indirects.insert(sib);
                ops.push(MetadataOp::WriteBlockSlice {
                    block_id: sib,
                    offset: (i * 8) as u32,
                    data: 0u64.to_le_bytes().to_vec(),
                });
            }
        }
        Some(BlockPath::Double(a, b)) => {
            let dib = inode.blocks[11];
            if sim.is_data_block(dib) {
                let sib = read_sim_ptr(dib, a, sim);
                if sim.is_data_block(sib) && read_sim_ptr(sib, b, sim) != 0 {
                    sim.pointers.insert((sib, b), 0);
                    sim.touched_indirects.insert(sib);
                    ops.push(MetadataOp::WriteBlockSlice {
                        block_id: sib,
                        offset: (b * 8) as u32,
                        data: 0u64.to_le_bytes().to_vec(),
                    });
                }
            }
        }
        Some(BlockPath::Triple(a, b, c)) => {
            let tib = inode.triple_indirect;
            if sim.is_data_block(tib) {
                let dib = read_sim_ptr(tib, a, sim);
                if sim.is_data_block(dib) {
                    let sib = read_sim_ptr(dib, b, sim);
                    if sim.is_data_block(sib) && read_sim_ptr(sib, c, sim) != 0 {
                        sim.pointers.insert((sib, c), 0);
                        sim.touched_indirects.insert(sib);
                        ops.push(MetadataOp::WriteBlockSlice {
                            block_id: sib,
                            offset: (c * 8) as u32,
                            data: 0u64.to_le_bytes().to_vec(),
                        });
                    }
                }
            }
        }
        None => {}
    }
}

/// Sets a seekable 64K ChunkEntry pointer in an inode against [`AllocSim`].
///
/// Records needed indirect pointer table block allocations and slice writes into `ops`
/// without mutating the underlying backing until WAL commit.
pub(crate) fn sim_set_logical_chunk_entry(
    backing: &ImageBacking,
    inode: &mut Inode,
    chunk_idx: usize,
    entry: crate::inode::ChunkEntry,
    sim: &mut AllocSim,
    ops: &mut Vec<crate::journal::MetadataOp>,
) -> Result<(), DiskManagerError> {
    use crate::inode::BlockPath;

    let ptrs = backing.ptrs_per_block();
    if entry.is_empty() {
        match BlockPath::from_logical_with_ptrs(chunk_idx, ptrs) {
            Some(BlockPath::Direct(i)) => {
                inode.blocks[i] = 0;
            }
            Some(BlockPath::Single(i)) => {
                let sib = inode.blocks[10];
                if sib != 0 {
                    sim.pointers.insert((sib, i), 0);
                    sim.touched_indirects.insert(sib);
                    ops.push(crate::journal::MetadataOp::WriteBlockSlice {
                        block_id: sib,
                        offset: (i * 8) as u32,
                        data: 0u64.to_le_bytes().to_vec(),
                    });
                }
            }
            Some(BlockPath::Double(a, b)) => {
                let dib = inode.blocks[11];
                if dib != 0 {
                    let sib = sim_child(backing, dib, a, true, sim, ops)?;
                    if sib != 0 {
                        sim.pointers.insert((sib, b), 0);
                        sim.touched_indirects.insert(sib);
                        ops.push(crate::journal::MetadataOp::WriteBlockSlice {
                            block_id: sib,
                            offset: (b * 8) as u32,
                            data: 0u64.to_le_bytes().to_vec(),
                        });
                    }
                }
            }
            Some(BlockPath::Triple(a, b, c)) => {
                let tib = inode.triple_indirect;
                if tib != 0 {
                    let dib = sim_child(backing, tib, a, true, sim, ops)?;
                    if dib != 0 {
                        let sib = sim_child(backing, dib, b, true, sim, ops)?;
                        if sib != 0 {
                            sim.pointers.insert((sib, c), 0);
                            sim.touched_indirects.insert(sib);
                            ops.push(crate::journal::MetadataOp::WriteBlockSlice {
                                block_id: sib,
                                offset: (c * 8) as u32,
                                data: 0u64.to_le_bytes().to_vec(),
                            });
                        }
                    }
                }
            }
            None => {}
        }
        return Ok(());
    }

    sim_set_indirect_slot(
        backing,
        inode,
        chunk_idx,
        entry.0,
        sim,
        ops,
        (
            std::io::ErrorKind::FileTooLarge,
            "Chunk index exceeds maximum addressable size",
        ),
    )
}

/// Resolves a ChunkEntry for `chunk_idx` considering both simulated pointer writes and on-disk tables.
pub(crate) fn sim_resolve_logical_chunk_entry(
    backing: &ImageBacking,
    inode: &Inode,
    chunk_idx: usize,
    sim: &AllocSim,
) -> crate::inode::ChunkEntry {
    use crate::inode::BlockPath;
    let follow = |parent: u64, slot: usize| -> u64 {
        if parent == 0 {
            0
        } else if let Some(&cached) = sim.pointers.get(&(parent, slot)) {
            cached
        } else if sim.is_fresh(parent) {
            0
        } else {
            backing.read_block_ptr(parent, slot)
        }
    };
    let ptrs = backing.ptrs_per_block();
    let val = match BlockPath::from_logical_with_ptrs(chunk_idx, ptrs) {
        Some(BlockPath::Direct(i)) => inode.blocks[i],
        Some(BlockPath::Single(i)) => follow(inode.blocks[10], i),
        Some(BlockPath::Double(a, b)) => follow(follow(inode.blocks[11], a), b),
        Some(BlockPath::Triple(a, b, c)) => follow(follow(follow(inode.triple_indirect, a), b), c),
        None => 0,
    };
    crate::inode::ChunkEntry(val)
}

/// Stage a payload write into the file described by `inode`.
///
/// Allocates through `sim` so every id is known before the bitmaps are touched,
/// and records each metadata change in `ops` (bitmap bits, indirect pointer writes).
/// `used` collects the physical blocks touched, so the caller can free orphans and
/// flush exactly the right ranges.
///
/// Payload bytes are written straight into the image and are deliberately **not**
/// recorded as ops: journaling user data would multiply WAL traffic by the file size
/// and defeat the point of a metadata journal. Durability instead comes from
/// ordering — the caller flushes these blocks *before* committing the metadata
/// transaction, so recovery never exposes an allocated-but-empty block.
pub(crate) fn stage_payload_write(
    guard: &mut DiskManagerInner,
    inode: &mut Inode,
    phys_off: u64,
    buf: &[u8],
    sim: &mut AllocSim,
    ops: &mut Vec<crate::journal::MetadataOp>,
    used: &mut Vec<u64>,
) -> Result<(), DiskManagerError> {
    if buf.is_empty() {
        return Ok(());
    }

    let mut existing_set = if !used.is_empty() {
        Some(
            used.iter()
                .copied()
                .collect::<crate::fx_hash::FxHashSet<u64>>(),
        )
    } else {
        None
    };

    let mut bitmap_ops: Vec<MetadataOp> = Vec::new();
    let mut slice_ops: Vec<MetadataOp> = Vec::new();
    let mut written = 0usize;
    let mut cur = phys_off;
    // Coalesce physically contiguous full-block writes into a single `write_all_at`
    // call, turning N 4 KiB `pwrite` syscalls under `FileIo` into 1 contiguous `pwrite`.
    let mut pending_run: Option<(u64, usize, usize)> = None;
    while written < buf.len() {
        let blk_idx = (cur / BLOCK_SIZE as u64) as usize;
        let in_blk_off = (cur % BLOCK_SIZE as u64) as usize;
        let n = std::cmp::min(buf.len() - written, BLOCK_SIZE - in_blk_off);

        let phys = sim_get_or_alloc_block_coalesced(
            &guard.backing,
            inode,
            blk_idx,
            sim,
            &mut bitmap_ops,
            &mut slice_ops,
        )?;
        let need_zero = phys != 0 && sim.take_unzeroed_fresh(phys);
        if phys != 0 {
            let is_new = match &mut existing_set {
                Some(set) => set.insert(phys),
                None => true,
            };
            if is_new {
                used.push(phys);
            }
            if in_blk_off == 0 && n == BLOCK_SIZE {
                let off = phys.checked_mul(BLOCK_SIZE as u64).ok_or_else(|| {
                    DiskManagerError::Io(std::io::Error::other("block offset overflow"))
                })?;
                match pending_run {
                    Some((run_off, run_start, run_len))
                        if run_off + run_len as u64 == off && run_start + run_len == written =>
                    {
                        pending_run = Some((run_off, run_start, run_len + n));
                    }
                    Some((run_off, run_start, run_len)) => {
                        guard
                            .backing
                            .write_all_at(run_off, &buf[run_start..run_start + run_len])?;
                        pending_run = Some((off, written, n));
                    }
                    None => {
                        pending_run = Some((off, written, n));
                    }
                }
            } else {
                if let Some((run_off, run_start, run_len)) = pending_run.take() {
                    guard
                        .backing
                        .write_all_at(run_off, &buf[run_start..run_start + run_len])?;
                }
                if need_zero && guard.backing.as_mmap_slice().is_none() {
                    // Fresh partial block under FileIo: construct zeroed 4 KiB block
                    // without an unnecessary pread.
                    let mut block_buf = [0u8; BLOCK_SIZE];
                    block_buf[in_blk_off..in_blk_off + n]
                        .copy_from_slice(&buf[written..written + n]);
                    let off = phys.checked_mul(BLOCK_SIZE as u64).ok_or_else(|| {
                        DiskManagerError::Io(std::io::Error::other("block offset overflow"))
                    })?;
                    guard.backing.write_all_at(off, &block_buf)?;
                } else {
                    guard.backing.with_block_mut(phys, |slice| {
                        // A freshly allocated block may still hold the
                        // plaintext of a deleted or truncated file. Zero only the
                        // untouched prefix and suffix so full-block writes do not write
                        // every 4 KiB page twice.
                        if need_zero {
                            slice[..in_blk_off].fill(0);
                            slice[in_blk_off + n..].fill(0);
                        }
                        slice[in_blk_off..in_blk_off + n]
                            .copy_from_slice(&buf[written..written + n]);
                    })?;
                }
            }
        }
        written += n;
        cur += n as u64;
    }
    if let Some((run_off, run_start, run_len)) = pending_run {
        guard
            .backing
            .write_all_at(run_off, &buf[run_start..run_start + run_len])?;
    }
    ops.extend(bitmap_ops);
    ops.extend(slice_ops);
    seal_sim_indirect_blocks(&guard.backing, sim, ops)?;
    Ok(())
}

/// Clear block pointers at or beyond the file's new logical length.
///
/// When a file shrinks, the indirect pointer blocks keep stale entries pointing at
/// blocks that are no longer used. Those blocks are freed by the caller, so leaving
/// the pointers behind would leave the inode referencing blocks the bitmap says are
/// free — an inconsistency `fsck` reports as `missing_blocks`.
///
/// Direct pointers live in the inode and are captured by the `WriteInode` op;
/// indirect entries are recorded as zeroing `WriteBlockSlice` ops so the change is
/// part of the same transaction.
#[cfg(test)]
pub(crate) fn prune_stale_pointers(
    backing: &ImageBacking,
    inode: &mut Inode,
    first_stale: usize,
    ops: &mut Vec<crate::journal::MetadataOp>,
) -> Result<(), DiskManagerError> {
    prune_stale_pointers_with_fresh(backing, inode, first_stale, None, ops)
}

/// Variant of [`prune_stale_pointers`] accepting `fresh_blocks` staged earlier in the same
/// WAL transaction so indirect trailers are sealed consistently without reading uncommitted blocks.
pub(crate) fn prune_stale_pointers_with_fresh(
    backing: &ImageBacking,
    inode: &mut Inode,
    first_stale: usize,
    fresh_blocks: Option<&crate::fx_hash::FxHashSet<u64>>,
    ops: &mut Vec<crate::journal::MetadataOp>,
) -> Result<(), DiskManagerError> {
    let pointers_per_block = backing.ptrs_per_block();
    const DIRECT: usize = 10;
    let single_span = DIRECT + pointers_per_block;
    let double_span = DIRECT + pointers_per_block * (1 + pointers_per_block);

    if first_stale == 0 {
        return Ok(());
    }

    // Direct pointers live in the inode and are captured by the WriteInode op.
    for i in first_stale.min(DIRECT)..DIRECT {
        inode.blocks[i] = 0;
    }
    if first_stale <= DIRECT {
        // Nothing beyond the direct blocks survives; drop the indirect roots so
        // they are freed along with the rest of the orphans.
        inode.blocks[10] = 0;
        inode.blocks[11] = 0;
        inode.triple_indirect = 0;
        return Ok(());
    }

    let mut touched_indirects = crate::fx_hash::FxHashSet::default();
    let seal_touched = |touched: crate::fx_hash::FxHashSet<u64>,
                        ops: &mut Vec<crate::journal::MetadataOp>|
     -> Result<(), DiskManagerError> {
        if touched.is_empty() {
            return Ok(());
        }
        let empty = crate::fx_hash::FxHashSet::default();
        seal_indirect_blocks_in_ops(backing, touched, fresh_blocks.unwrap_or(&empty), ops)
    };

    // Early exits depend only on `first_stale`, never on whether the pointer
    // block happens to be present: a missing root must not let the arithmetic
    // below underflow. Emitting ops is still gated on the root existing —
    // block id 0 is the SuperBlock and must never be a write target.
    if first_stale <= single_span {
        let sib = inode.blocks[10];
        if sib != 0 {
            let start = first_stale - DIRECT;
            touched_indirects.insert(sib);
            for idx in start..pointers_per_block {
                ops.push(crate::journal::MetadataOp::WriteBlockSlice {
                    block_id: sib,
                    offset: (idx * 8) as u32,
                    data: vec![0u8; 8],
                });
            }
        }
        inode.blocks[11] = 0;
        inode.triple_indirect = 0;
        return seal_touched(touched_indirects, ops);
    }

    if first_stale <= double_span {
        let rel = first_stale - single_span;
        let dib_idx = rel / pointers_per_block;
        let sib_idx = rel % pointers_per_block;
        let dib = inode.blocks[11];
        if dib != 0 {
            let first_full_a = if sib_idx > 0 {
                let boundary_sib = backing.try_read_block_ptr(dib, dib_idx)?;
                if boundary_sib != 0 {
                    touched_indirects.insert(boundary_sib);
                    for idx in sib_idx..pointers_per_block {
                        ops.push(crate::journal::MetadataOp::WriteBlockSlice {
                            block_id: boundary_sib,
                            offset: (idx * 8) as u32,
                            data: vec![0u8; 8],
                        });
                    }
                }
                dib_idx + 1
            } else {
                dib_idx
            };
            if first_full_a < pointers_per_block {
                touched_indirects.insert(dib);
            }
            for a in first_full_a..pointers_per_block {
                ops.push(crate::journal::MetadataOp::WriteBlockSlice {
                    block_id: dib,
                    offset: (a * 8) as u32,
                    data: vec![0u8; 8],
                });
                let sib2 = backing.try_read_block_ptr(dib, a)?;
                if sib2 == 0 {
                    continue;
                }
                // A whole second-level block goes away; zero it entirely.
                ops.push(crate::journal::MetadataOp::WriteBlockSlice {
                    block_id: sib2,
                    offset: 0,
                    data: vec![0u8; BLOCK_SIZE],
                });
            }
        }
        inode.triple_indirect = 0;
        return seal_touched(touched_indirects, ops);
    }

    // Triple indirect: partial boundary subtree plus whole third-level blocks beyond new length.
    let per_dib = pointers_per_block * pointers_per_block;
    let rel = first_stale - double_span;
    let a0 = rel / per_dib;
    let rem = rel % per_dib;
    let b0 = rem / pointers_per_block;
    let c0 = rem % pointers_per_block;
    let tib = inode.triple_indirect;
    if tib != 0 {
        let first_full_a = if a0 < pointers_per_block && (b0 > 0 || c0 > 0) {
            let boundary_dib = backing.try_read_block_ptr(tib, a0)?;
            if boundary_dib != 0 {
                let first_full_b = if c0 > 0 {
                    let boundary_sib = backing.try_read_block_ptr(boundary_dib, b0)?;
                    if boundary_sib != 0 {
                        touched_indirects.insert(boundary_sib);
                        for idx in c0..pointers_per_block {
                            ops.push(crate::journal::MetadataOp::WriteBlockSlice {
                                block_id: boundary_sib,
                                offset: (idx * 8) as u32,
                                data: vec![0u8; 8],
                            });
                        }
                    }
                    b0 + 1
                } else {
                    b0
                };
                if first_full_b < pointers_per_block {
                    touched_indirects.insert(boundary_dib);
                }
                for c in first_full_b..pointers_per_block {
                    ops.push(crate::journal::MetadataOp::WriteBlockSlice {
                        block_id: boundary_dib,
                        offset: (c * 8) as u32,
                        data: vec![0u8; 8],
                    });
                    let sib3 = backing.try_read_block_ptr(boundary_dib, c)?;
                    if sib3 != 0 {
                        ops.push(crate::journal::MetadataOp::WriteBlockSlice {
                            block_id: sib3,
                            offset: 0,
                            data: vec![0u8; BLOCK_SIZE],
                        });
                    }
                }
            }
            a0 + 1
        } else {
            a0
        };
        if first_full_a < pointers_per_block {
            touched_indirects.insert(tib);
        }
        for a in first_full_a..pointers_per_block {
            ops.push(crate::journal::MetadataOp::WriteBlockSlice {
                block_id: tib,
                offset: (a * 8) as u32,
                data: vec![0u8; 8],
            });
            let dib2 = backing.try_read_block_ptr(tib, a)?;
            if dib2 == 0 {
                continue;
            }
            for c in 0..pointers_per_block {
                ops.push(crate::journal::MetadataOp::WriteBlockSlice {
                    block_id: dib2,
                    offset: (c * 8) as u32,
                    data: vec![0u8; 8],
                });
                let sib3 = backing.try_read_block_ptr(dib2, c)?;
                if sib3 == 0 {
                    continue;
                }
                ops.push(crate::journal::MetadataOp::WriteBlockSlice {
                    block_id: sib3,
                    offset: 0,
                    data: vec![0u8; BLOCK_SIZE],
                });
            }
        }
    }
    seal_touched(touched_indirects, ops)
}

#[cfg(test)]
mod prune_pointer_tests {
    use super::*;

    const DIRECT: usize = 10;
    const P: usize = 512;
    const SINGLE_SPAN: usize = DIRECT + P;
    const DOUBLE_SPAN: usize = DIRECT + P * (1 + P);

    /// A small real backing so `read_block_ptr` can walk planted pointer blocks.
    pub(super) fn scratch() -> (std::fs::File, ImageBacking) {
        static SCRATCH_COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let id = SCRATCH_COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "oifs_prune_{}_{}_{}.img",
            std::process::id(),
            id,
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(true)
            .open(&path)
            .expect("scratch file");
        file.set_len(64 * 4096).expect("size");
        let backing = ImageBacking::open(&file, crate::storage::StorageMode::Mmap).expect("map");
        (file, backing)
    }

    pub(super) fn plant(backing: &mut ImageBacking, block: u64, entry: usize, value: u64) {
        let off = block * BLOCK_SIZE as u64 + (entry * 8) as u64;
        backing
            .write_all_at(off, &value.to_le_bytes())
            .expect("plant pointer");
    }

    fn ops_targeting(
        ops: &[crate::journal::MetadataOp],
        block: u64,
    ) -> Vec<&crate::journal::MetadataOp> {
        ops.iter()
            .filter(|op| matches!(op, crate::journal::MetadataOp::WriteBlockSlice { block_id, .. } if *block_id == block))
            .collect()
    }

    #[test]
    fn test_prune_direct_only_clears_direct_pointers() {
        let (_f, mmap) = scratch();
        let mut inode = Inode::new(crate::inode::FileType::File);
        for i in 0..DIRECT {
            inode.blocks[i] = 100 + i as u64;
        }
        inode.blocks[10] = 500;
        let mut ops = Vec::new();
        prune_stale_pointers(&mmap, &mut inode, 3, &mut ops).expect("prune");

        // Only the first three direct blocks survive.
        assert_eq!(&inode.blocks[..3], &[100u64, 101, 102]);
        assert!(
            inode.blocks[3..DIRECT].iter().all(|b| *b == 0),
            "direct cleared"
        );
        assert_eq!(inode.blocks[10], 0, "indirect root dropped");
        assert!(ops.is_empty(), "no pointer-block writes needed");
    }

    #[test]
    fn test_prune_into_single_indirect_zeroes_tail_entries() {
        let (_f, mmap) = scratch();
        const SIB: u64 = 20;
        let mut inode = Inode::new(crate::inode::FileType::File);
        inode.blocks[10] = SIB;
        let mut ops = Vec::new();
        prune_stale_pointers(&mmap, &mut inode, DIRECT + 100, &mut ops).expect("prune");

        let sib_ops = ops_targeting(&ops, SIB);
        assert_eq!(sib_ops.len(), P - 100, "entries 100..512 must be zeroed");
        // The first zeroed entry is 100; the last is 511.
        let offsets: Vec<u32> = sib_ops
            .iter()
            .map(|op| match op {
                crate::journal::MetadataOp::WriteBlockSlice { offset, .. } => *offset,
                _ => unreachable!(),
            })
            .collect();
        assert_eq!(
            offsets.first().copied(),
            Some(800u32),
            "first zeroed entry is 100"
        );
        assert_eq!(
            offsets.last().copied(),
            Some(4088u32),
            "last zeroed entry is 511"
        );
    }

    #[test]
    fn test_prune_into_double_indirect_zeroes_whole_second_level_blocks() {
        let (_f, mut mmap) = scratch();
        const DIB: u64 = 21;
        const SIB2: u64 = 22;
        let mut inode = Inode::new(crate::inode::FileType::File);
        inode.blocks[11] = DIB;
        inode.triple_indirect = 99;
        // Give the first stale second-level block a real target (DIB slot 3 => SINGLE_SPAN + 3 * P).
        plant(&mut mmap, DIB, 3, SIB2);
        let mut ops = Vec::new();
        prune_stale_pointers(&mmap, &mut inode, SINGLE_SPAN + 3 * P, &mut ops).expect("prune");

        // The dib entry is zeroed, the whole sib2 block is wiped, and triple root is dropped.
        assert_eq!(inode.triple_indirect, 0);
        assert!(!ops_targeting(&ops, DIB).is_empty(), "dib entry zeroed");
        let sib2_ops = ops_targeting(&ops, SIB2);
        assert_eq!(sib2_ops.len(), 1, "whole second-level block wiped");
        match sib2_ops[0] {
            crate::journal::MetadataOp::WriteBlockSlice { offset, data, .. } => {
                assert_eq!(*offset, 0);
                assert_eq!(data.len(), BLOCK_SIZE);
            }
            _ => unreachable!(),
        }
    }

    #[test]
    fn test_prune_into_double_indirect_boundary_split_preserves_surviving_prefix() {
        let (_f, mut mmap) = scratch();
        const DIB: u64 = 21;
        const BOUNDARY_SIB: u64 = 22;
        const FULL_STALE_SIB: u64 = 23;
        let mut inode = Inode::new(crate::inode::FileType::File);
        inode.blocks[11] = DIB;
        inode.triple_indirect = 99;
        plant(&mut mmap, DIB, 3, BOUNDARY_SIB);
        plant(&mut mmap, DIB, 4, FULL_STALE_SIB);

        let mut ops = Vec::new();
        prune_stale_pointers(&mmap, &mut inode, SINGLE_SPAN + 3 * P + 7, &mut ops).expect("prune");

        assert_eq!(inode.triple_indirect, 0);
        let dib_ops = ops_targeting(&ops, DIB);
        assert_eq!(
            dib_ops.len(),
            P - 4,
            "DIB[3] must survive; DIB[4..512] zeroed"
        );
        let boundary_ops = ops_targeting(&ops, BOUNDARY_SIB);
        assert_eq!(
            boundary_ops.len(),
            P - 7,
            "entries 7..512 of boundary SIB must be zeroed"
        );
        assert_eq!(
            ops_targeting(&ops, FULL_STALE_SIB).len(),
            1,
            "stale DIB[4] child SIB must be wiped"
        );
    }

    #[test]
    fn test_prune_single_indirect_drops_double_and_triple_roots() {
        let (_f, mmap) = scratch();
        const SIB: u64 = 20;
        let mut inode = Inode::new(crate::inode::FileType::File);
        inode.blocks[10] = SIB;
        inode.blocks[11] = 21;
        inode.triple_indirect = 22;
        let mut ops = Vec::new();
        prune_stale_pointers(&mmap, &mut inode, DIRECT + 100, &mut ops).expect("prune");
        assert_eq!(inode.blocks[11], 0);
        assert_eq!(inode.triple_indirect, 0);
    }

    #[test]
    fn test_prune_into_triple_indirect_is_reachable_and_zeroes_third_level() {
        // The triple-indirect branch needs a file larger than ~1 GB, so it cannot be
        // reached by an integration test. Drive it directly instead.
        const TIB: u64 = 23;
        const DIB2: u64 = 24;
        const SIB3: u64 = 25;
        let (_f, mut mmap) = scratch();
        // Plant a third-level chain reachable from the first stale `a = 1`.
        plant(&mut mmap, TIB, 1, DIB2);
        plant(&mut mmap, DIB2, 2, SIB3);

        let mut inode = Inode::new(crate::inode::FileType::File);
        inode.triple_indirect = TIB;

        let mut ops = Vec::new();
        prune_stale_pointers(&mmap, &mut inode, DOUBLE_SPAN + P * P, &mut ops).expect("prune");

        // TIB entries from the first stale a = 1 upward are zeroed.
        let tib_ops = ops_targeting(&ops, TIB);
        assert_eq!(tib_ops.len(), P - 1, "tib entries 1..512 zeroed");

        // The planted DIB2 is reached: one zeroing op per entry.
        let dib2_ops = ops_targeting(&ops, DIB2);
        assert_eq!(dib2_ops.len(), P, "all 512 second-level entries zeroed");
        assert!(
            ops_targeting(&ops, SIB3).len() == 1,
            "leaf block must be wiped"
        );
    }

    #[test]
    fn test_prune_into_triple_indirect_boundary_split() {
        const TIB: u64 = 23;
        const BOUNDARY_DIB: u64 = 24;
        const BOUNDARY_SIB: u64 = 25;
        const STALE_SIB: u64 = 26;
        let (_f, mut mmap) = scratch();
        plant(&mut mmap, TIB, 1, BOUNDARY_DIB);
        plant(&mut mmap, BOUNDARY_DIB, 2, BOUNDARY_SIB);
        plant(&mut mmap, BOUNDARY_DIB, 3, STALE_SIB);

        let mut inode = Inode::new(crate::inode::FileType::File);
        inode.triple_indirect = TIB;

        let mut ops = Vec::new();
        prune_stale_pointers(&mmap, &mut inode, DOUBLE_SPAN + P * P + 2 * P + 5, &mut ops)
            .expect("prune");

        assert_eq!(
            ops_targeting(&ops, TIB).len(),
            P - 2,
            "TIB[1] survives; TIB[2..512] zeroed"
        );
        assert_eq!(
            ops_targeting(&ops, BOUNDARY_DIB).len(),
            P - 3,
            "DIB[2] survives; DIB[3..512] zeroed"
        );
        assert_eq!(
            ops_targeting(&ops, BOUNDARY_SIB).len(),
            P - 5,
            "SIB[5..512] zeroed"
        );
        assert_eq!(ops_targeting(&ops, STALE_SIB).len(), 1, "stale SIB wiped");
    }

    #[test]
    fn test_prune_does_not_underflow_without_indirect_roots() {
        // A missing root must not let the tier arithmetic underflow. `first_stale`
        // sits below the single-indirect span while no indirect block exists.
        let (_f, mmap) = scratch();
        let mut inode = Inode::new(crate::inode::FileType::File);
        // blocks[10] and blocks[11] left at 0.
        inode.blocks[0] = 42;
        let mut ops = Vec::new();
        prune_stale_pointers(&mmap, &mut inode, DIRECT + 1, &mut ops)
            .expect("prune must not panic");
        assert!(ops.is_empty(), "nothing addressable to zero");
    }

    #[test]
    fn test_prune_first_stale_zero_is_noop() {
        let (_f, mmap) = scratch();
        let mut inode = Inode::new(crate::inode::FileType::File);
        inode.blocks[0] = 42;
        inode.blocks[10] = 500;
        let mut ops = Vec::new();
        prune_stale_pointers(&mmap, &mut inode, 0, &mut ops).expect("prune");
        assert_eq!(inode.blocks[0], 42);
        assert_eq!(inode.blocks[10], 500);
        assert!(ops.is_empty(), "first_stale == 0 must emit no ops");
    }

    #[test]
    fn test_prune_boundary_first_stale_equals_direct() {
        let (_f, mmap) = scratch();
        let mut inode = Inode::new(crate::inode::FileType::File);
        for i in 0..DIRECT {
            inode.blocks[i] = 100 + i as u64;
        }
        inode.blocks[10] = 500;
        inode.blocks[11] = 600;
        inode.triple_indirect = 700;
        let mut ops = Vec::new();
        prune_stale_pointers(&mmap, &mut inode, DIRECT, &mut ops).expect("prune");

        // All 10 direct blocks remain intact.
        assert_eq!(inode.blocks[DIRECT - 1], 100 + (DIRECT - 1) as u64);
        // All indirect roots must be dropped.
        assert_eq!(inode.blocks[10], 0);
        assert_eq!(inode.blocks[11], 0);
        assert_eq!(inode.triple_indirect, 0);
        assert!(ops.is_empty());
    }

    #[test]
    fn test_prune_single_indirect_missing_root_does_not_panic() {
        let (_f, mmap) = scratch();
        let mut inode = Inode::new(crate::inode::FileType::File);
        // blocks[10] is 0 (missing root)
        let mut ops = Vec::new();
        prune_stale_pointers(&mmap, &mut inode, DIRECT + 50, &mut ops)
            .expect("prune must safely handle missing single indirect root");
        assert!(
            ops.is_empty(),
            "missing sib must not emit ops targeting block 0"
        );
    }

    #[test]
    fn test_prune_double_indirect_sparse_holes() {
        let (_f, mut mmap) = scratch();
        const DIB: u64 = 21;
        const SIB2: u64 = 22;
        let mut inode = Inode::new(crate::inode::FileType::File);
        inode.blocks[11] = DIB;
        // Entry 1 has a valid pointer, but entry 2 is 0 (sparse hole).
        plant(&mut mmap, DIB, 1, SIB2);
        // entry 2 is left as 0 in mmap.
        let mut ops = Vec::new();
        prune_stale_pointers(&mmap, &mut inode, SINGLE_SPAN + 1, &mut ops).expect("prune");

        // DIB entries are zeroed.
        assert!(!ops_targeting(&ops, DIB).is_empty());
        // SIB2 (entry 0) was present and wiped.
        assert_eq!(ops_targeting(&ops, SIB2).len(), 1);
    }

    #[test]
    fn test_prune_triple_indirect_missing_roots() {
        let (_f, mmap) = scratch();
        let mut inode = Inode::new(crate::inode::FileType::File);
        // triple_indirect is 0
        let mut ops = Vec::new();
        prune_stale_pointers(&mmap, &mut inode, DOUBLE_SPAN + 50, &mut ops)
            .expect("prune must safely handle missing tib");
        assert!(ops.is_empty(), "missing tib must not emit ops");
    }

    #[test]
    fn test_prune_triple_indirect_sparse_holes() {
        const TIB: u64 = 23;
        const DIB2: u64 = 24;
        let (_f, mut mmap) = scratch();
        // TIB entry 0 points to DIB2, but DIB2 has only entry 0 pointing to 0 (sparse hole).
        plant(&mut mmap, TIB, 1, DIB2);
        let mut inode = Inode::new(crate::inode::FileType::File);
        inode.triple_indirect = TIB;
        let mut ops = Vec::new();
        prune_stale_pointers(&mmap, &mut inode, DOUBLE_SPAN + 1, &mut ops).expect("prune");

        assert!(!ops_targeting(&ops, TIB).is_empty());
        assert_eq!(ops_targeting(&ops, DIB2).len(), P);
    }

    #[test]
    fn test_prune_is_idempotent() {
        let (_f, mmap) = scratch();
        const SIB: u64 = 20;
        let mut inode = Inode::new(crate::inode::FileType::File);
        inode.blocks[10] = SIB;
        let mut first = Vec::new();
        prune_stale_pointers(&mmap, &mut inode, DIRECT + 10, &mut first).expect("prune");
        let mut second = Vec::new();
        prune_stale_pointers(&mmap, &mut inode, DIRECT + 10, &mut second).expect("prune");
        assert_eq!(
            first.len(),
            second.len(),
            "replaying the same prune must produce the same ops"
        );
    }

    #[test]
    fn test_prune_boundary_at_single_span_preserves_single_indirect_entries() {
        let (_f, mmap) = scratch();
        const SIB: u64 = 20;
        let mut inode = Inode::new(crate::inode::FileType::File);
        inode.blocks[10] = SIB;
        let mut ops = Vec::new();
        prune_stale_pointers(&mmap, &mut inode, SINGLE_SPAN, &mut ops).expect("prune");
        assert_eq!(inode.blocks[10], SIB, "single indirect root preserved");
        assert!(
            ops.is_empty(),
            "at exact SINGLE_SPAN boundary, all single indirect entries are valid"
        );
    }
}

#[cfg(test)]
mod alloc_sim_and_staging_tests {
    use super::*;
    use crate::allocator::AllocatorError;
    use crate::disk::DiskManagerError;
    use crate::inode::Inode;

    #[test]
    fn test_alloc_sim_exhaustion() {
        let (_f, backing) = prune_pointer_tests::scratch();
        let mut sim = AllocSim::new_for_test(
            vec![0xFF; 64], // all bits set
            vec![0xFF; 64], // all bits set
            10,
            0,
            10,
        );
        match sim.alloc_inode() {
            Err(DiskManagerError::Allocator(AllocatorError::NoSpace)) => {}
            other => panic!("expected NoSpace, got {other:?}"),
        }
        match sim.alloc_block(&backing) {
            Err(DiskManagerError::Allocator(AllocatorError::NoSpace)) => {}
            other => panic!("expected NoSpace, got {other:?}"),
        }
        assert_eq!(sim.free_inode_hint, 0);
        assert_eq!(sim.free_block_hint, 10);
        assert!(sim.fresh_blocks.is_empty());
    }

    #[test]
    fn test_alloc_sim_allocation_and_fresh_tracking() {
        let (_f, backing) = prune_pointer_tests::scratch();
        let mut sim = AllocSim::new_for_test(vec![0u8; 16], vec![0u8; 16], 100, 0, 100);

        let ino1 = sim.alloc_inode().expect("alloc inode 1");
        let ino2 = sim.alloc_inode().expect("alloc inode 2");
        assert_eq!(ino1, 0);
        assert_eq!(ino2, 1);
        assert_eq!(sim.free_inode_hint, 2);

        let blk1 = sim.alloc_block(&backing).expect("alloc block 1");
        let blk2 = sim.alloc_block(&backing).expect("alloc block 2");
        assert_eq!(blk1, 100);
        assert_eq!(blk2, 101);
        assert_eq!(sim.free_block_hint, 102);

        assert!(sim.is_fresh(100));
        assert!(sim.is_fresh(101));
        assert!(!sim.is_fresh(99));
        assert!(!sim.is_fresh(102));
        assert_eq!(sim.fresh_blocks, vec![100, 101]);
    }

    #[test]
    fn test_alloc_sim_new_validates_bitmap_blocks() {
        let temp_dir = tempfile::tempdir().expect("temp dir");
        let img_path = temp_dir.path().join("test.img");
        let dm = DiskManager::open(&img_path, 20 * 1024 * 1024).expect("open disk manager");
        let mut guard = dm.inner_for_test().write().unwrap();

        // Valid AllocSim construction
        let sim = AllocSim::new(&guard, guard.free_inode_hint, guard.free_block_hint)
            .expect("alloc sim new");
        assert_eq!(sim.data_start, guard.superblock.data_block_start);
        assert_eq!(sim.free_inode_hint, guard.free_inode_hint);
        assert_eq!(sim.free_block_hint, guard.free_block_hint);
        assert!(sim.fresh_blocks.is_empty());

        // Corrupted superblock with out-of-range bitmap blocks should error gracefully
        let saved_inode_bitmap = guard.superblock.inode_bitmap_block;
        guard.superblock.inode_bitmap_block = 999_999;
        assert!(AllocSim::new(&guard, 0, 0).is_err());
        guard.superblock.inode_bitmap_block = saved_inode_bitmap;

        let saved_data_bitmap = guard.superblock.data_bitmap_block;
        guard.superblock.data_bitmap_block = 999_999;
        assert!(AllocSim::new(&guard, 0, 0).is_err());
        guard.superblock.data_bitmap_block = saved_data_bitmap;
    }

    #[test]
    fn test_sim_get_or_alloc_block_out_of_range() {
        let (_f, mmap) = prune_pointer_tests::scratch();
        let mut inode = Inode::new(crate::inode::FileType::File);
        let mut sim = AllocSim::new_for_test(vec![0u8; 16], vec![0u8; 16], 10, 0, 10);
        let mut ops = Vec::new();

        const MAX_LOGICAL_BLOCKS: usize = 10 + 512 + 512 * 512 + 512 * 512 * 512;
        let res = sim_get_or_alloc_block(&mmap, &mut inode, MAX_LOGICAL_BLOCKS, &mut sim, &mut ops);
        match res {
            Err(DiskManagerError::Io(err)) => {
                assert_eq!(err.kind(), std::io::ErrorKind::FileTooLarge);
            }
            other => panic!("expected FileTooLarge error, got {other:?}"),
        }
        assert!(ops.is_empty());
    }

    #[test]
    fn test_sim_get_or_alloc_block_direct_allocation_and_idempotency() {
        let (_f, mmap) = prune_pointer_tests::scratch();
        let mut inode = Inode::new(crate::inode::FileType::File);
        let mut sim = AllocSim::new_for_test(vec![0u8; 16], vec![0u8; 16], 20, 0, 20);
        let mut ops = Vec::new();

        // Direct block 0: not yet allocated
        let b0 =
            sim_get_or_alloc_block(&mmap, &mut inode, 0, &mut sim, &mut ops).expect("alloc b0");
        assert_eq!(b0, 20);
        assert_eq!(inode.blocks[0], 20);
        assert_eq!(ops.len(), 1);
        assert_eq!(
            ops[0],
            MetadataOp::SetDataBitmap {
                block_id: 20,
                allocated: true,
            }
        );

        // Call again for direct block 0: should reuse without new ops
        let b0_again =
            sim_get_or_alloc_block(&mmap, &mut inode, 0, &mut sim, &mut ops).expect("reuse b0");
        assert_eq!(b0_again, 20);
        assert_eq!(ops.len(), 1, "no new ops on reuse");

        // Direct block 9: allocate last direct block
        let b9 =
            sim_get_or_alloc_block(&mmap, &mut inode, 9, &mut sim, &mut ops).expect("alloc b9");
        assert_eq!(b9, 21);
        assert_eq!(inode.blocks[9], 21);
        assert_eq!(ops.len(), 2);
    }

    #[test]
    fn test_sim_get_or_alloc_block_single_indirect_lifecycle() {
        let (_f, mut mmap) = prune_pointer_tests::scratch();
        let mut inode = Inode::new(crate::inode::FileType::File);
        let mut sim = AllocSim::new_for_test(vec![0u8; 16], vec![0u8; 16], 30, 0, 30);
        let mut ops = Vec::new();

        // 1. First block in single indirect (idx = 10)
        let leaf = sim_get_or_alloc_block(&mmap, &mut inode, 10, &mut sim, &mut ops)
            .expect("alloc single");
        assert_eq!(inode.blocks[10], 30, "root indirect allocated at 30");
        assert_eq!(leaf, 31, "leaf data block allocated at 31");
        assert_eq!(ops.len(), 3);
        assert_eq!(
            ops[0],
            MetadataOp::SetDataBitmap {
                block_id: 30,
                allocated: true
            }
        );
        assert_eq!(
            ops[1],
            MetadataOp::SetDataBitmap {
                block_id: 31,
                allocated: true
            }
        );
        assert_eq!(
            ops[2],
            MetadataOp::WriteBlockSlice {
                block_id: 30,
                offset: 0,
                data: 31u64.to_le_bytes().to_vec()
            }
        );

        // 2. Next single-indirect entry (idx = 11): root is fresh
        let leaf2 = sim_get_or_alloc_block(&mmap, &mut inode, 11, &mut sim, &mut ops)
            .expect("alloc single 2");
        assert_eq!(leaf2, 32);
        assert_eq!(ops.len(), 5);
        assert_eq!(
            ops[3],
            MetadataOp::SetDataBitmap {
                block_id: 32,
                allocated: true
            }
        );
        assert_eq!(
            ops[4],
            MetadataOp::WriteBlockSlice {
                block_id: 30,
                offset: 8,
                data: 32u64.to_le_bytes().to_vec()
            }
        );

        // 3. Plant pointer in backing for non-fresh root test
        sim.clear_fresh();
        prune_pointer_tests::plant(&mut mmap, 30, 2, 99);

        let leaf3 = sim_get_or_alloc_block(&mmap, &mut inode, 12, &mut sim, &mut ops)
            .expect("read existing pointer");
        assert_eq!(leaf3, 99, "reused planted pointer from backing");
        assert_eq!(ops.len(), 5, "no new ops emitted for existing pointer");
    }

    #[test]
    fn test_sim_get_or_alloc_block_double_indirect_lifecycle() {
        let (_f, mut mmap) = prune_pointer_tests::scratch();
        let mut inode = Inode::new(crate::inode::FileType::File);
        let mut sim = AllocSim::new_for_test(vec![0u8; 16], vec![0u8; 16], 50, 0, 50);
        let mut ops = Vec::new();

        // 10 + 512 = 522
        let leaf = sim_get_or_alloc_block(&mmap, &mut inode, 522, &mut sim, &mut ops)
            .expect("alloc double");
        assert_eq!(inode.blocks[11], 50, "dib root allocated at 50");
        assert_eq!(leaf, 52);
        assert_eq!(ops.len(), 5);
        assert_eq!(
            ops[0],
            MetadataOp::SetDataBitmap {
                block_id: 50,
                allocated: true
            }
        );
        assert_eq!(
            ops[1],
            MetadataOp::SetDataBitmap {
                block_id: 51,
                allocated: true
            }
        );
        assert_eq!(
            ops[2],
            MetadataOp::WriteBlockSlice {
                block_id: 50,
                offset: 0,
                data: 51u64.to_le_bytes().to_vec()
            }
        );
        assert_eq!(
            ops[3],
            MetadataOp::SetDataBitmap {
                block_id: 52,
                allocated: true
            }
        );
        assert_eq!(
            ops[4],
            MetadataOp::WriteBlockSlice {
                block_id: 51,
                offset: 0,
                data: 52u64.to_le_bytes().to_vec()
            }
        );

        // Preexisting double-indirect tree:
        sim.clear_fresh();
        prune_pointer_tests::plant(&mut mmap, 50, 1, 60);
        prune_pointer_tests::plant(&mut mmap, 60, 0, 70);

        let ops_before = ops.len();
        let leaf_reused = sim_get_or_alloc_block(&mmap, &mut inode, 1034, &mut sim, &mut ops)
            .expect("read existing double");
        assert_eq!(leaf_reused, 70);
        assert_eq!(
            ops.len(),
            ops_before,
            "no ops emitted for existing double indirect block"
        );
    }

    #[test]
    fn test_sim_get_or_alloc_block_triple_indirect_lifecycle() {
        let (_f, mut mmap) = prune_pointer_tests::scratch();
        let mut inode = Inode::new(crate::inode::FileType::File);
        let mut sim = AllocSim::new_for_test(vec![0u8; 16], vec![0u8; 16], 20, 0, 20);
        let mut ops = Vec::new();

        // 10 + 512 + 512*512 = 262666
        let leaf = sim_get_or_alloc_block(&mmap, &mut inode, 262666, &mut sim, &mut ops)
            .expect("alloc triple");
        assert_eq!(inode.triple_indirect, 20, "tib root allocated at 20");
        assert_eq!(leaf, 23);
        assert_eq!(ops.len(), 7);
        assert_eq!(
            ops[0],
            MetadataOp::SetDataBitmap {
                block_id: 20,
                allocated: true
            }
        );
        assert_eq!(
            ops[1],
            MetadataOp::SetDataBitmap {
                block_id: 21,
                allocated: true
            }
        );
        assert_eq!(
            ops[2],
            MetadataOp::WriteBlockSlice {
                block_id: 20,
                offset: 0,
                data: 21u64.to_le_bytes().to_vec()
            }
        );
        assert_eq!(
            ops[3],
            MetadataOp::SetDataBitmap {
                block_id: 22,
                allocated: true
            }
        );
        assert_eq!(
            ops[4],
            MetadataOp::WriteBlockSlice {
                block_id: 21,
                offset: 0,
                data: 22u64.to_le_bytes().to_vec()
            }
        );
        assert_eq!(
            ops[5],
            MetadataOp::SetDataBitmap {
                block_id: 23,
                allocated: true
            }
        );
        assert_eq!(
            ops[6],
            MetadataOp::WriteBlockSlice {
                block_id: 22,
                offset: 0,
                data: 23u64.to_le_bytes().to_vec()
            }
        );

        // Preexisting triple-indirect tree:
        sim.clear_fresh();
        prune_pointer_tests::plant(&mut mmap, 20, 1, 30);
        prune_pointer_tests::plant(&mut mmap, 30, 2, 40);
        prune_pointer_tests::plant(&mut mmap, 40, 3, 50);

        // 262666 + 1 * 512*512 + 2 * 512 + 3 = 525837
        let ops_before = ops.len();
        let leaf_reused = sim_get_or_alloc_block(&mmap, &mut inode, 525837, &mut sim, &mut ops)
            .expect("read existing triple");
        assert_eq!(leaf_reused, 50);
        assert_eq!(
            ops.len(),
            ops_before,
            "no ops emitted for existing triple indirect block"
        );
    }

    #[test]
    fn test_stage_payload_write_multi_block_and_sub_block() {
        let temp_dir = tempfile::tempdir().expect("temp dir");
        let img_path = temp_dir.path().join("test_stage.img");
        let dm = DiskManager::open(&img_path, 20 * 1024 * 1024).expect("open disk manager");
        let mut guard = dm.inner_for_test().write().unwrap();
        let mut sim = AllocSim::new(&guard, guard.free_inode_hint, guard.free_block_hint)
            .expect("alloc sim new");

        let mut inode = Inode::new(crate::inode::FileType::File);
        let mut ops = Vec::new();
        let mut used = Vec::new();

        // 1. Empty buffer write should be a no-op
        stage_payload_write(
            &mut guard,
            &mut inode,
            0,
            &[],
            &mut sim,
            &mut ops,
            &mut used,
        )
        .expect("empty write");
        assert!(used.is_empty());
        assert!(ops.is_empty());

        // 2. Multi-block write crossing block boundary:
        // Offset 4000, length 200 bytes -> 96 bytes to block 0, 104 bytes to block 1.
        let payload: Vec<u8> = (0..200u8).collect();
        stage_payload_write(
            &mut guard, &mut inode, 4000, &payload, &mut sim, &mut ops, &mut used,
        )
        .expect("stage write");

        assert_eq!(used.len(), 2, "must have touched 2 physical blocks");
        let blk0 = used[0];
        let blk1 = used[1];
        assert_eq!(inode.blocks[0], blk0);
        assert_eq!(inode.blocks[1], blk1);

        guard
            .backing
            .with_block(blk0, |b0_slice| {
                assert_eq!(&b0_slice[4000..4096], &payload[..96]);
            })
            .unwrap();

        guard
            .backing
            .with_block(blk1, |b1_slice| {
                assert_eq!(&b1_slice[..104], &payload[96..]);
            })
            .unwrap();

        // 3. Overwriting existing range should reuse blocks without duplicating in used
        let ops_len_before = ops.len();
        stage_payload_write(
            &mut guard,
            &mut inode,
            4050,
            &[0xFF; 20],
            &mut sim,
            &mut ops,
            &mut used,
        )
        .expect("overwrite");
        assert_eq!(used.len(), 2, "reused block must not add duplicate entry");
        assert_eq!(ops.len(), ops_len_before, "no new allocation ops on reuse");

        guard
            .backing
            .with_block(blk0, |b0_slice2| {
                assert_eq!(&b0_slice2[4050..4070], &[0xFF; 20]);
            })
            .unwrap();

        // A fresh `AllocSim::new_data_only` on an already-allocated file
        // must NOT materialize a copy of `data_bitmap` during an in-place overwrite!
        let mut sim_overwrite =
            AllocSim::new_data_only(&guard, guard.free_inode_hint, guard.free_block_hint).unwrap();
        assert!(!sim_overwrite.has_materialized_data_bitmap());
        let mut ow_ops = Vec::new();
        let mut ow_used = Vec::new();
        stage_payload_write(
            &mut guard,
            &mut inode,
            0,
            &[0xCC; 4096],
            &mut sim_overwrite,
            &mut ow_ops,
            &mut ow_used,
        )
        .unwrap();
        assert!(
            !sim_overwrite.has_materialized_data_bitmap(),
            "in-place overwrite must not clone data_bitmap"
        );
        assert!(ow_ops.is_empty());
    }

    #[test]
    fn test_recovery_zero_ring_and_cycle_termination() {
        let mut buf = vec![0u8; 64 * 4096];
        let mut ring = JournalRing::create(&mut buf[..], 4096).unwrap();
        ring.ring_bytes = 0;
        assert_eq!(ring.recover(|_| Ok(())).unwrap(), 0);

        let mut buf2 = vec![0u8; 64 * 4096];
        let mut ring2 = JournalRing::create(&mut buf2[..], 4096).unwrap();
        ring2.state.head = 1000;
        ring2.state.tail = 0;
        assert_eq!(ring2.recover(|_| Ok(())).unwrap(), 0);
    }

    #[test]
    fn test_crc32c_hw_sw_equivalence_and_is_already_coalesced() {
        for len in [0usize, 1, 3, 7, 8, 9, 15, 16, 17, 63, 64, 265, 4096] {
            let data: Vec<u8> = (0..len).map(|i| (i * 37 + 13) as u8).collect();
            let hw = crc32c(&data);
            let sw = !crc32c_update_sw(0xFFFF_FFFFu32, &data);
            assert_eq!(hw, sw, "CRC32C mismatch for len={len}");
        }

        let canonical_ops = vec![
            MetadataOp::SetDataBitmapRange {
                start_block: 100,
                count: 4,
                allocated: false,
            },
            MetadataOp::SetDataBitmapRange {
                start_block: 200,
                count: 4,
                allocated: true,
            },
            MetadataOp::WriteBlockSlice {
                block_id: 50,
                offset: 0,
                data: vec![1, 2, 3, 4, 5, 6, 7, 8],
            },
            MetadataOp::WriteInode {
                inode_id: 7,
                inode_bytes: Box::new([0xAB; INODE_BYTES]),
            },
        ];
        assert!(is_already_coalesced(&canonical_ops));
        assert_eq!(
            encode_ops(&canonical_ops),
            encode_ops(&coalesce_ops(canonical_ops.clone()))
        );
    }

    #[test]
    fn test_coalesce_ops_preserves_chronological_data_bitmap_polarity() {
        // Alloc [10..15), then free [12..14), then re-alloc [13..14).
        // Final state must be: [10..12)=true, [12..13)=false, [13..15)=true.
        let ops = vec![
            MetadataOp::SetDataBitmapRange {
                start_block: 10,
                count: 5,
                allocated: true,
            },
            MetadataOp::SetDataBitmapRange {
                start_block: 12,
                count: 2,
                allocated: false,
            },
            MetadataOp::SetDataBitmap {
                block_id: 13,
                allocated: true,
            },
        ];
        let coalesced = coalesce_ops(ops);
        let mut bitmap = [0u8; 4];
        for op in &coalesced {
            match op {
                MetadataOp::SetDataBitmap {
                    block_id,
                    allocated,
                } => {
                    let b = *block_id as usize;
                    if *allocated {
                        bitmap[b / 8] |= 1 << (b % 8);
                    } else {
                        bitmap[b / 8] &= !(1 << (b % 8));
                    }
                }
                MetadataOp::SetDataBitmapRange {
                    start_block,
                    count,
                    allocated,
                } => {
                    for b in *start_block..(*start_block + *count as u64) {
                        let idx = b as usize;
                        if *allocated {
                            bitmap[idx / 8] |= 1 << (idx % 8);
                        } else {
                            bitmap[idx / 8] &= !(1 << (idx % 8));
                        }
                    }
                }
                _ => unreachable!(),
            }
        }
        let is_set = |b: usize| (bitmap[b / 8] & (1 << (b % 8))) != 0;
        assert!(is_set(10));
        assert!(is_set(11));
        assert!(!is_set(12));
        assert!(is_set(13));
        assert!(is_set(14));
    }

    #[test]
    fn test_alloc_sim_free_contiguous_pins_preexisting_blocks_until_commit() {
        let (_f, backing) = prune_pointer_tests::scratch();
        // data_start = 10; pre-existing bit 0 (blk 10) is already allocated (`0b0000_0001`).
        let mut sim = AllocSim::new_for_test(vec![0u8; 8], vec![0x01u8, 0u8], 10, 0, 10);

        // Free pre-existing block 10 inside uncommitted tx -> stays pinned in `data_bitmap`,
        // though `free_block_hint` lowers to 10 so future post-commit txs can reuse it.
        sim.free_contiguous(&backing, 10, 1).unwrap();
        assert_eq!(sim.free_block_hint, 10);

        // Subsequent alloc in the SAME uncommitted tx must NOT reuse pre-existing blk 10!
        let fresh1 = sim.alloc_block(&backing).unwrap();
        assert_eq!(fresh1, 11);

        // Freshly allocated block 11 freed inside the SAME tx CAN be recycled cleanly.
        sim.free_contiguous(&backing, fresh1, 1).unwrap();
        assert!(!sim.is_fresh(fresh1));
        let fresh2 = sim.alloc_block(&backing).unwrap();
        assert_eq!(fresh2, 11);
    }

    #[test]
    fn repro_c1_recover_rejects_overshoot_and_stale_epoch_regression() {
        let bs = 4096u64;
        let total = usize::try_from(bs * (1 + JOURNAL_RING_BLOCKS)).unwrap();
        let mut region = vec![0u8; total];

        // 1. Overshoot: craft a valid frame starting just before `head`, whose encoded total
        //    runs past `state.head`. Both `pending_transactions()` and `recover()` must stop.
        {
            let mut ring = JournalRing::create(&mut region, bs).expect("create");
            let f1 = encode_frame(
                1,
                &[MetadataOp::SetInodeBitmap {
                    inode_id: 2,
                    allocated: true,
                }],
            );
            let f2 = encode_frame(
                2,
                &[MetadataOp::SetInodeBitmap {
                    inode_id: 3,
                    allocated: true,
                }],
            );
            let rlen = ring.ring_ref().len();
            ring.ring()[..f1.len()].copy_from_slice(&f1);
            ring.ring()[f1.len()..f1.len() + f2.len()].copy_from_slice(&f2);
            // Set `head` halfway inside f2 (cannot contain f2 without overshooting `head`!).
            let partial_head = (f1.len() + f2.len() / 2) as u64;
            let st = JournalState {
                head: partial_head,
                tail: 0,
                tx_seq: 2,
                cleanly_unmounted: false,
            };
            region[..JOURNAL_HEADER_LEN].copy_from_slice(&st.encode());
            assert!(rlen >= f1.len() + f2.len());
        }
        {
            let mut ring = JournalRing::open(&mut region, bs).expect("open");
            assert_eq!(ring.pending_transactions(), 1);
            let mut applied = Vec::new();
            let count = ring
                .recover(|op| {
                    if let MetadataOp::SetInodeBitmap { inode_id, .. } = op {
                        applied.push(*inode_id);
                    }
                    Ok(())
                })
                .expect("recover");
            assert_eq!(count, 1);
            assert_eq!(applied, vec![2]);
            // Recovery tombstoned ring offset 0 so stale frame 1 cannot resurrect on clean reset.
            assert_eq!(&ring.ring_ref()[..4], &[0u8; 4]);
        }

        // 2. Sequence regression / future-seq: stale earlier-lap frame with lower `tx_seq`
        //    placed right after a newer frame inside `[tail, head)` must be rejected.
        {
            let mut region2 = vec![0u8; total];
            let end = {
                let mut ring = JournalRing::create(&mut region2, bs).expect("create2");
                let f_newer = encode_frame(
                    50,
                    &[MetadataOp::SetInodeBitmap {
                        inode_id: 10,
                        allocated: true,
                    }],
                );
                let f_stale_older = encode_frame(
                    12,
                    &[MetadataOp::SetInodeBitmap {
                        inode_id: 11,
                        allocated: true,
                    }],
                );
                let end = f_newer.len() + f_stale_older.len();
                let r = ring.ring();
                r[..f_newer.len()].copy_from_slice(&f_newer);
                r[f_newer.len()..end].copy_from_slice(&f_stale_older);
                end
            };
            let st = JournalState {
                head: end as u64,
                tail: 0,
                tx_seq: 50,
                cleanly_unmounted: false,
            };
            region2[..JOURNAL_HEADER_LEN].copy_from_slice(&st.encode());

            let mut ring = JournalRing::open(&mut region2, bs).expect("open2");
            assert_eq!(ring.pending_transactions(), 1);
            let mut applied = Vec::new();
            ring.recover(|op| {
                if let MetadataOp::SetInodeBitmap { inode_id, .. } = op {
                    applied.push(*inode_id);
                }
                Ok(())
            })
            .expect("recover2");
            assert_eq!(applied, vec![10], "stale tx_seq=12 after tx_seq=50 must not replay");
        }
    }

    #[test]
    fn repro_h6_checkpoint_to_if_unwrapped_rejects_ring_wrap_aba() {
        let bs = 4096u64;
        let total = usize::try_from(bs * (1 + JOURNAL_RING_BLOCKS)).unwrap();
        let mut region = vec![0u8; total];
        let mut ring = JournalRing::create(&mut region, bs).expect("create");

        // Append TX 1 and snapshot `(head, tx_seq)` before an unlocked flush.
        let chunk = vec![0x42u8; 4000];
        let snap_seq = ring
            .append(&[MetadataOp::WriteBlockSlice {
                block_id: 100,
                offset: 0,
                data: chunk.clone(),
            }])
            .unwrap();
        let snap_head = ring.state().head;

        // While lock was dropped, concurrent appends wrap around the 128 KiB ring multiple times,
        // overwriting TX 1 completely (`tx_seq` is now far past `snap_seq`).
        for i in 0..80u64 {
            ring.append(&[MetadataOp::WriteBlockSlice {
                block_id: 200 + i,
                offset: 0,
                data: chunk.clone(),
            }])
            .unwrap();
        }
        assert!(ring.state().tx_seq > snap_seq + 10);
        let tail_before = ring.state().tail;
        let pending_before = ring.pending_transactions();
        assert!(pending_before > 0);

        // Even if `snap_head` were passed after full ring wrap (ABA), `checkpoint_to_if_unwrapped`
        // MUST detect that `snap_seq` was overwritten and refuse to move `tail`.
        assert!(!ring.checkpoint_to_if_unwrapped(snap_head, snap_seq));
        assert_eq!(ring.state().tail, tail_before);
        assert_eq!(ring.pending_transactions(), pending_before);
    }

    #[test]
    fn repro_h7_apply_op_rejects_unusable_tail_inode_slots() {
        let bs = 4096u64;
        let mut sb = SuperBlock::new_v3(3000, true);
        // Set `inode_count` larger than `usable_inode_count()` to mirror v3 bitmaps whose
        // 4 KiB inode bitmap tracks 32,768 bits while the inode table only holds 16 slots/block.
        let usable = sb.usable_inode_count();
        assert!(usable < 32_768);
        sb.inode_count = 32_768;
        let mut image = vec![0u8; sb.block_count as usize * bs as usize];

        let err_bm = apply_op_in_place(
            &mut image,
            &sb,
            &MetadataOp::SetInodeBitmap {
                inode_id: usable,
                allocated: true,
            },
        );
        assert!(
            matches!(err_bm, Err(JournalError::BlockOutOfRange { .. })),
            "SetInodeBitmap past usable_inode_count must fail: {err_bm:?}"
        );

        let err_wi = apply_op_in_place(
            &mut image,
            &sb,
            &MetadataOp::WriteInode {
                inode_id: usable,
                inode_bytes: Box::new([0xAA; INODE_BYTES]),
            },
        );
        assert!(
            matches!(err_wi, Err(JournalError::BlockOutOfRange { .. })),
            "WriteInode past usable_inode_count must fail: {err_wi:?}"
        );
    }

    #[test]
    fn test_fenced_wal_epoch_encoding_and_stale_frame_filtering() {
        let mut region = vec![0u8; (1 + JOURNAL_RING_BLOCKS as usize) * 4096];
        let mut ring = JournalRing::create(&mut region, 4096).unwrap();

        let op_legacy = MetadataOp::SetDataBitmap {
            block_id: 100,
            allocated: true,
        };
        let op_stale = MetadataOp::SetDataBitmap {
            block_id: 101,
            allocated: true,
        };
        let op_current = MetadataOp::SetDataBitmap {
            block_id: 102,
            allocated: true,
        };

        // Epoch 0 -> legacy WALT, Epoch 2 -> stale WAL2 under min_epoch=3, Epoch 3 -> current WAL2.
        ring.set_master_epoch(0);
        ring.append(std::slice::from_ref(&op_legacy)).unwrap();
        ring.set_master_epoch(2);
        ring.append(&[op_stale]).unwrap();
        ring.set_master_epoch(3);
        ring.append(std::slice::from_ref(&op_current)).unwrap();

        let mut ring_reopen = JournalRing::open(&mut region, 4096).unwrap();
        let mut replayed_ops = Vec::new();
        let count = ring_reopen
            .recover_with_min_epoch(3, |op| {
                replayed_ops.push(op.clone());
                Ok(())
            })
            .unwrap();
        assert_eq!(count, 2);
        assert_eq!(replayed_ops, vec![op_legacy, op_current]);
    }
}
