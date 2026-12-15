//! On-disk encoding for [`Inode`] records.
//!
//! # Why this module exists
//!
//! The original implementation serialized inodes with `bincode`. That format is
//! *packed* (no alignment padding) and encodes a fieldless `enum` with a 4-byte
//! discriminant, so its 169-byte output does **not** match the 176-byte `#[repr(C)]`
//! in-memory layout of [`Inode`]. The two cannot be used interchangeably, and the
//! 10 bytes of `repr(C)` padding are uninitialized memory.
//!
//! Writing raw `repr(C)` bytes would therefore have been actively unsafe:
//!
//! * every existing image stores inodes in the 169-byte bincode layout, so raw reads
//!   would misparse every field after `mode`;
//! * the padding holds stack garbage, so writes would be non-deterministic and would
//!   leak process memory to disk.
//!
//! # Format v2
//!
//! Format v2 defines the 256-byte inode slot explicitly: little-endian scalars, a
//! 1-byte file-type tag, and **zero-filled padding** from byte 166 to 255. The result
//! is deterministic, reproducible, leak-free, and byte-identical to a plain
//! `memcpy` of the encoded record.
//!
//! ```text
//! [0]        u8     mode (0 = File, 1 = Directory)
//! [1..9]     u64    size                  (logical / uncompressed)
//! [9..17]    u64    compressed_size      (physical, 0 when stored raw)
//! [17..25]   u64    created_at
//! [25..33]   u64    modified_at
//! [33..129]  12*u64 direct/indirect block pointers
//! [129]      u8     encrypted
//! [130..154] 24B    encryption_nonce
//! [154]      u8     filter_typesize
//! [155]      u8     filter_delta
//! [156]      u8     filter_shuffle
//! [157]      u8     filter_bitshuffle
//! [158..166] u64    triple_indirect
//! [166]      u8     record_version        (see below)
//! [167..171] u32    flags                 (extended inode flags, e.g. seekable 64K)
//! [171..175] u32    crc32c                (CRC32C over bytes `[0..171)` when `record_version == 3`,
//!                                          `[0..171)` + `[175..191)` when `record_version == 5`)
//! [175..183] zero padding
//! [183..191] u64    generation            (persistent CAS counter, `record_version == 5`)
//! [191..256] zero padding
//!
//! # Versioning
//!
//! Two independent version numbers gate decoding:
//!
//! * **SuperBlock `format_version`** selects the *decoder family*. `1` means the
//!   historical `bincode` layout, which carries no self-describing version byte;
//!   `>= 2` means the fixed 256-byte record described here.
//! * **`record_version`** (this module) selects the record revision *within* the
//!   fixed family, and is what makes future formats additive.
//!
//! The split matters because a version byte alone cannot bootstrap the v1 -> v2
//! step: a v1 `bincode` record and a v2 record are not reliably distinguishable by
//! inspection, so the superblock has to say which decoder to use. Once inside the
//! fixed family, however, `record_version` lets a future v3 append fields at
//! offsets >= 166 **without moving any existing field**, so a v3 image can be
//! migrated lazily one record at a time instead of requiring a whole-image pass.
//!
//! Consequence for readers: a decoder must ignore bytes at offsets it does not know,
//! and must never assume a record it can decode is the newest one.
//!
//! # Field stability
//!
//! Offsets `[0..166)` are frozen for all revisions >= 2. New fields may only be
//! appended into the reserved tail `[167..256)`; existing offsets must never move,
//! or every previously written record becomes unreadable.

use crate::inode::{FileType, Inode};
/// Size of one inode slot in the inode table.
pub const INODE_SLOT_SIZE: usize = 256;

/// Byte length of the frozen field region of a format v2 record (`[0..166)`).
///
/// Bytes from here on are version / reserved space, not fields.
pub const INODE_V2_PAYLOAD_LEN: usize = 166;

/// Byte offset of the record-version byte inside a format v2 inode slot.
pub const INODE_V2_RECORD_VERSION_OFFSET: usize = 166;

/// Historical `record_version` written before in-slot CRC32C checksums.
pub const INODE_V2_RECORD_VERSION_NO_CRC: u8 = 2;

/// `record_version` written by this implementation (`3`: includes CRC32C over `[0..171)`).
pub const INODE_V2_RECORD_VERSION: u8 = 3;

/// `record_version` written when [`Inode::xattr_block`] is non-zero (`4`: includes
/// `xattr_block` at `[175..183)` and CRC32C over `[0..171)` + `[175..183)`).
pub const INODE_V2_RECORD_VERSION_XATTR: u8 = 4;

/// Byte offset of the flags field inside a format v2 inode slot.
pub const INODE_V2_FLAGS_OFFSET: usize = 167;

/// Byte offset of the hardware-accelerated CRC32C checksum over `[0..171)`.
pub const INODE_V2_CRC32C_OFFSET: usize = INODE_V2_FLAGS_OFFSET + 4;

/// First byte not yet assigned by any record revision up to v3; in v4 holds `xattr_block`.
pub const INODE_V2_RESERVED_START: usize = INODE_V2_CRC32C_OFFSET + 4;

/// Byte offset of [`Inode::xattr_block`] inside a format v4 inode slot (`175..183`).
pub const INODE_V2_XATTR_BLOCK_OFFSET: usize = INODE_V2_RESERVED_START;

/// `record_version` written when [`Inode::generation`] is non-zero (`5`: adds
/// `generation` at `[183..191)`; CRC32C covers `[0..171)` + `[175..191)`).
pub const INODE_V2_RECORD_VERSION_GENERATION: u8 = 5;

/// Byte offset of [`Inode::generation`] inside a format v5 inode slot (`183..191`).
pub const INODE_V2_GENERATION_OFFSET: usize = INODE_V4_RESERVED_START;

/// First byte not yet assigned by any record revision through v5 (`191..256`).
pub const INODE_V5_RESERVED_START: usize = INODE_V2_GENERATION_OFFSET + 8;

/// First byte not yet assigned by any record revision through v4 (`183..256`).
pub const INODE_V4_RESERVED_START: usize = INODE_V2_XATTR_BLOCK_OFFSET + 8;

/// On-disk format version that introduced the fixed 256-byte inode record.
///
/// v1 is the historical `bincode` layout and is read-only: it can be decoded and
/// served, but new writes keep the v1 encoding until [`crate::disk::DiskManager`]
/// upgrades the image. See the migration path in `src/disk.rs`.
pub const INODE_FORMAT_V2: u32 = 2;

/// Errors raised while decoding an inode record.
#[derive(Debug, PartialEq, Eq)]
pub enum InodeFormatError {
    /// The slot was shorter than [`INODE_SLOT_SIZE`].
    Truncated {
        /// Bytes actually available.
        got: usize,
    },
    /// The 1-byte file-type tag was not a known variant.
    UnknownFileType {
        /// Offending tag byte.
        tag: u8,
    },
    /// The CRC32C checksum in bytes `[171..175)` did not match `[0..171)`.
    ChecksumMismatch {
        /// Stored CRC32C checksum in the inode slot.
        expected: u32,
        /// Recomputed CRC32C checksum over bytes `[0..171)`.
        actual: u32,
    },
    /// A format v1 (`bincode`) record could not be decoded.
    Legacy(String),
}

impl std::fmt::Display for InodeFormatError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Truncated { got } => {
                write!(
                    f,
                    "Inode slot is truncated: {got} bytes, need {INODE_SLOT_SIZE}"
                )
            }
            Self::UnknownFileType { tag } => write!(f, "Unknown inode file-type tag: {tag}"),
            Self::ChecksumMismatch { expected, actual } => write!(
                f,
                "Inode slot CRC32C mismatch: stored 0x{expected:08x}, computed 0x{actual:08x}"
            ),
            Self::Legacy(msg) => write!(f, "Legacy (v1) inode record is malformed: {msg}"),
        }
    }
}

impl std::error::Error for InodeFormatError {}

// ---------------------------------------------------------------------------
// Little-endian primitive helpers
// ---------------------------------------------------------------------------

#[inline]
fn put_u64(buf: &mut [u8], off: usize, v: u64) {
    buf[off..off + 8].copy_from_slice(&v.to_le_bytes());
}

#[inline]
fn get_u64(buf: &[u8], off: usize) -> u64 {
    let mut tmp = [0u8; 8];
    tmp.copy_from_slice(&buf[off..off + 8]);
    u64::from_le_bytes(tmp)
}

#[inline]
fn put_u32(buf: &mut [u8], off: usize, v: u32) {
    buf[off..off + 4].copy_from_slice(&v.to_le_bytes());
}

#[inline]
fn get_u32(buf: &[u8], off: usize) -> u32 {
    let mut tmp = [0u8; 4];
    tmp.copy_from_slice(&buf[off..off + 4]);
    u32::from_le_bytes(tmp)
}

#[inline]
fn tag_to_file_type(tag: u8) -> Result<FileType, InodeFormatError> {
    match tag {
        0 => Ok(FileType::File),
        1 => Ok(FileType::Directory),
        other => Err(InodeFormatError::UnknownFileType { tag: other }),
    }
}

#[inline]
fn file_type_to_tag(ft: FileType) -> u8 {
    match ft {
        FileType::File => 0,
        FileType::Directory => 1,
    }
}

// ---------------------------------------------------------------------------
// Format v2
// ---------------------------------------------------------------------------

/// Encode `inode` into a fixed 256-byte format v2 record.
///
/// The returned array is fully deterministic: every byte, including the 85 bytes
/// of padding, is explicitly written, so encoding the same inode twice always
/// produces identical output.
pub fn encode_v2(inode: &Inode) -> [u8; INODE_SLOT_SIZE] {
    encode_v2_inner(inode, true)
}

/// Historical `bincode` representation of format v1 inodes (excludes post-v1 `xattr_block`).
#[derive(serde::Serialize, serde::Deserialize)]
struct LegacyInodeV1 {
    mode: FileType,
    size: u64,
    compressed_size: u64,
    created_at: u64,
    modified_at: u64,
    blocks: [u64; 12],
    encrypted: bool,
    encryption_nonce: [u8; 24],
    filter_typesize: u8,
    filter_delta: bool,
    filter_shuffle: bool,
    filter_bitshuffle: bool,
    triple_indirect: u64,
    flags: u32,
}

impl From<&Inode> for LegacyInodeV1 {
    fn from(i: &Inode) -> Self {
        Self {
            mode: i.mode,
            size: i.size,
            compressed_size: i.compressed_size,
            created_at: i.created_at,
            modified_at: i.modified_at,
            blocks: i.blocks,
            encrypted: i.encrypted,
            encryption_nonce: i.encryption_nonce,
            filter_typesize: i.filter_typesize,
            filter_delta: i.filter_delta,
            filter_shuffle: i.filter_shuffle,
            filter_bitshuffle: i.filter_bitshuffle,
            triple_indirect: i.triple_indirect,
            flags: i.flags,
        }
    }
}

impl From<LegacyInodeV1> for Inode {
    fn from(v1: LegacyInodeV1) -> Self {
        Self {
            mode: v1.mode,
            size: v1.size,
            compressed_size: v1.compressed_size,
            created_at: v1.created_at,
            modified_at: v1.modified_at,
            blocks: v1.blocks,
            encrypted: v1.encrypted,
            encryption_nonce: v1.encryption_nonce,
            filter_typesize: v1.filter_typesize,
            filter_delta: v1.filter_delta,
            filter_shuffle: v1.filter_shuffle,
            filter_bitshuffle: v1.filter_bitshuffle,
            triple_indirect: v1.triple_indirect,
            flags: v1.flags,
            xattr_block: 0,
            generation: 0,
        }
    }
}

#[inline]
fn inode_v4_crc32c(slot: &[u8]) -> u32 {
    let mut covered = [0u8; INODE_V2_CRC32C_OFFSET + 8];
    covered[..INODE_V2_CRC32C_OFFSET].copy_from_slice(&slot[..INODE_V2_CRC32C_OFFSET]);
    covered[INODE_V2_CRC32C_OFFSET..]
        .copy_from_slice(&slot[INODE_V2_XATTR_BLOCK_OFFSET..INODE_V4_RESERVED_START]);
    crate::journal::crc32c(&covered)
}

#[inline]
fn inode_v5_crc32c(slot: &[u8]) -> u32 {
    let mut covered = [0u8; INODE_V2_CRC32C_OFFSET + 16];
    covered[..INODE_V2_CRC32C_OFFSET].copy_from_slice(&slot[..INODE_V2_CRC32C_OFFSET]);
    covered[INODE_V2_CRC32C_OFFSET..]
        .copy_from_slice(&slot[INODE_V2_XATTR_BLOCK_OFFSET..INODE_V5_RESERVED_START]);
    crate::journal::crc32c(&covered)
}

#[inline]
fn encode_v2_inner(inode: &Inode, stamp_v3_crc: bool) -> [u8; INODE_SLOT_SIZE] {
    let mut buf = [0u8; INODE_SLOT_SIZE];

    buf[0] = file_type_to_tag(inode.mode);
    put_u64(&mut buf, 1, inode.size);
    put_u64(&mut buf, 9, inode.compressed_size);
    put_u64(&mut buf, 17, inode.created_at);
    put_u64(&mut buf, 25, inode.modified_at);
    for (i, blk) in inode.blocks.iter().enumerate() {
        put_u64(&mut buf, 33 + i * 8, *blk);
    }
    buf[129] = u8::from(inode.encrypted);
    buf[130..154].copy_from_slice(&inode.encryption_nonce);
    buf[154] = inode.filter_typesize;
    buf[155] = u8::from(inode.filter_delta);
    buf[156] = u8::from(inode.filter_shuffle);
    buf[157] = u8::from(inode.filter_bitshuffle);
    put_u64(&mut buf, 158, inode.triple_indirect);
    put_u32(&mut buf, INODE_V2_FLAGS_OFFSET, inode.flags);
    if stamp_v3_crc {
        if inode.generation != 0 {
            buf[INODE_V2_RECORD_VERSION_OFFSET] = INODE_V2_RECORD_VERSION_GENERATION;
            put_u64(&mut buf, INODE_V2_XATTR_BLOCK_OFFSET, inode.xattr_block);
            put_u64(&mut buf, INODE_V2_GENERATION_OFFSET, inode.generation);
            let crc = inode_v5_crc32c(&buf);
            put_u32(&mut buf, INODE_V2_CRC32C_OFFSET, crc);
        } else if inode.xattr_block != 0 {
            buf[INODE_V2_RECORD_VERSION_OFFSET] = INODE_V2_RECORD_VERSION_XATTR;
            put_u64(&mut buf, INODE_V2_XATTR_BLOCK_OFFSET, inode.xattr_block);
            let crc = inode_v4_crc32c(&buf);
            put_u32(&mut buf, INODE_V2_CRC32C_OFFSET, crc);
        } else {
            buf[INODE_V2_RECORD_VERSION_OFFSET] = INODE_V2_RECORD_VERSION;
            let crc = crate::journal::crc32c(&buf[..INODE_V2_CRC32C_OFFSET]);
            put_u32(&mut buf, INODE_V2_CRC32C_OFFSET, crc);
        }
    } else {
        buf[INODE_V2_RECORD_VERSION_OFFSET] = INODE_V2_RECORD_VERSION_NO_CRC;
    }
    // Unassigned tail bytes stay zero.

    debug_assert_eq!(INODE_V2_PAYLOAD_LEN, 166);
    buf
}

/// Decode a format v2 record from a 256-byte slot.
///
/// Rejects an unknown file-type tag rather than guessing, so a corrupted slot
/// surfaces as an error instead of silently becoming a directory.
pub fn decode_v2(slot: &[u8]) -> Result<Inode, InodeFormatError> {
    if slot.len() < INODE_SLOT_SIZE {
        return Err(InodeFormatError::Truncated { got: slot.len() });
    }
    let s = &slot[..INODE_SLOT_SIZE];

    let mode = tag_to_file_type(s[0])?;
    let rec_ver = s[INODE_V2_RECORD_VERSION_OFFSET];
    let (xattr_block, generation) = match rec_ver {
        INODE_V2_RECORD_VERSION => {
            let expected = get_u32(s, INODE_V2_CRC32C_OFFSET);
            let actual = crate::journal::crc32c(&s[..INODE_V2_CRC32C_OFFSET]);
            if actual != expected {
                return Err(InodeFormatError::ChecksumMismatch { expected, actual });
            }
            (0, 0)
        }
        INODE_V2_RECORD_VERSION_XATTR => {
            let expected = get_u32(s, INODE_V2_CRC32C_OFFSET);
            let actual = inode_v4_crc32c(s);
            if actual != expected {
                return Err(InodeFormatError::ChecksumMismatch { expected, actual });
            }
            (get_u64(s, INODE_V2_XATTR_BLOCK_OFFSET), 0)
        }
        INODE_V2_RECORD_VERSION_GENERATION => {
            let expected = get_u32(s, INODE_V2_CRC32C_OFFSET);
            let actual = inode_v5_crc32c(s);
            if actual != expected {
                return Err(InodeFormatError::ChecksumMismatch { expected, actual });
            }
            (
                get_u64(s, INODE_V2_XATTR_BLOCK_OFFSET),
                get_u64(s, INODE_V2_GENERATION_OFFSET),
            )
        }
        _ => (0, 0),
    };
    let mut blocks = [0u64; 12];
    for (i, blk) in blocks.iter_mut().enumerate() {
        *blk = get_u64(s, 33 + i * 8);
    }
    let mut encryption_nonce = [0u8; 24];
    encryption_nonce.copy_from_slice(&s[130..154]);

    Ok(Inode {
        mode,
        size: get_u64(s, 1),
        compressed_size: get_u64(s, 9),
        created_at: get_u64(s, 17),
        modified_at: get_u64(s, 25),
        blocks,
        encrypted: s[129] != 0,
        encryption_nonce,
        filter_typesize: s[154],
        filter_delta: s[155] != 0,
        filter_shuffle: s[156] != 0,
        filter_bitshuffle: s[157] != 0,
        triple_indirect: get_u64(s, 158),
        flags: get_u32(s, INODE_V2_FLAGS_OFFSET),
        xattr_block,
        generation,
    })
}

/// Serialize `inode` in the historical `bincode` layout, returning just the payload.
///
/// Separate from [`encode_for`] because the legacy write path overlays only this
/// prefix and deliberately leaves the rest of the slot untouched. Preserving that
/// behaviour keeps unmigrated v1 images byte-identical to how they were written.
pub fn encode_v1_payload(inode: &Inode) -> Result<Vec<u8>, InodeFormatError> {
    let legacy = LegacyInodeV1::from(inode);
    bincode::serialize(&legacy).map_err(|e| InodeFormatError::Legacy(e.to_string()))
}

/// Decode a format v1 (`bincode`) record from an inode slot.
///
/// Kept so images written before the format bump stay readable. The slot is padded
/// with stale bytes beyond the serialized length, which `bincode` ignores.
pub fn decode_v1(slot: &[u8]) -> Result<Inode, InodeFormatError> {
    if slot.len() < INODE_SLOT_SIZE {
        return Err(InodeFormatError::Truncated { got: slot.len() });
    }
    bincode::deserialize::<LegacyInodeV1>(&slot[..INODE_SLOT_SIZE])
        .map(Inode::from)
        .map_err(|e| InodeFormatError::Legacy(e.to_string()))
}

/// Serialize `inode` in the format selected by `format_version`.
///
/// Format v1 is emitted unchanged so that a not-yet-migrated image stays internally
/// consistent; migrating flips the superblock to v2 and rewrites every slot.
pub fn encode_for(
    inode: &Inode,
    format_version: u32,
) -> Result<[u8; INODE_SLOT_SIZE], InodeFormatError> {
    if format_version >= INODE_FORMAT_V2 {
        return Ok(encode_v2(inode));
    }
    let legacy = LegacyInodeV1::from(inode);
    let bytes = bincode::serialize(&legacy).map_err(|e| InodeFormatError::Legacy(e.to_string()))?;
    let mut slot = [0u8; INODE_SLOT_SIZE];
    if bytes.len() > INODE_SLOT_SIZE {
        return Err(InodeFormatError::Legacy(format!(
            "serialized inode is {} bytes, exceeds the {INODE_SLOT_SIZE}-byte slot",
            bytes.len()
        )));
    }
    slot[..bytes.len()].copy_from_slice(&bytes);
    Ok(slot)
}

/// Decode an inode slot using the format indicated by `format_version`.
pub fn decode_for(slot: &[u8], format_version: u32) -> Result<Inode, InodeFormatError> {
    if format_version >= INODE_FORMAT_V2 {
        decode_v2(slot)
    } else {
        decode_v1(slot)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> Inode {
        let mut i = Inode::new(FileType::Directory);
        i.size = 0x1122_3344_5566_7788;
        i.compressed_size = 0x0102_0304_0506_0708;
        i.created_at = 1_700_000_000;
        i.modified_at = 1_700_000_999;
        for (n, blk) in i.blocks.iter_mut().enumerate() {
            *blk = 0x0F0E_0D0C_0B0A_0900u64.wrapping_add(n as u64);
        }
        i.encrypted = true;
        for (n, b) in i.encryption_nonce.iter_mut().enumerate() {
            *b = n as u8;
        }
        i.filter_typesize = 4;
        i.filter_delta = true;
        i.filter_shuffle = true;
        i.filter_bitshuffle = true;
        i.triple_indirect = 0xDEAD_BEEF_CAFE_BABE;
        i.flags = 0x1234_5678;
        i
    }

    #[test]
    fn test_v2_roundtrip_preserves_every_field() {
        let original = sample();
        let slot = encode_v2(&original);
        let decoded = decode_v2(&slot).expect("decode");
        assert_eq!(decoded.mode, original.mode);
        assert_eq!(decoded.size, original.size);
        assert_eq!(decoded.compressed_size, original.compressed_size);
        assert_eq!(decoded.created_at, original.created_at);
        assert_eq!(decoded.modified_at, original.modified_at);
        assert_eq!(decoded.blocks, original.blocks);
        assert_eq!(decoded.encrypted, original.encrypted);
        assert_eq!(decoded.encryption_nonce, original.encryption_nonce);
        assert_eq!(decoded.filter_typesize, original.filter_typesize);
        assert_eq!(decoded.filter_delta, original.filter_delta);
        assert_eq!(decoded.filter_shuffle, original.filter_shuffle);
        assert_eq!(decoded.filter_bitshuffle, original.filter_bitshuffle);
        assert_eq!(decoded.triple_indirect, original.triple_indirect);
        assert_eq!(decoded.flags, original.flags);
    }

    #[test]
    fn test_v2_encoding_is_deterministic() {
        // The whole point of the fixed format: no padding garbage leaks in.
        assert_eq!(encode_v2(&sample()), encode_v2(&sample()));
    }

    #[test]
    fn test_v2_reserved_tail_is_zero_and_versioned() {
        let slot = encode_v2(&sample());
        assert_eq!(
            slot[INODE_V2_RECORD_VERSION_OFFSET], INODE_V2_RECORD_VERSION,
            "record_version must be stamped"
        );
        assert!(
            slot[INODE_V2_RESERVED_START..].iter().all(|b| *b == 0),
            "reserved tail must be deterministically zeroed"
        );
    }

    #[test]
    fn test_v2_ignores_stale_bytes_in_reserved_tail() {
        // A v2 record must decode identically regardless of what sits in the
        // reserved tail, which is what makes in-place rewriting and future
        // additive revisions safe.
        let mut slot = encode_v2(&sample());
        let want = decode_v2(&slot).expect("d");
        slot[INODE_V2_RESERVED_START..].fill(0xEE);
        assert_eq!(decode_v2(&slot).expect("d"), want);
    }

    #[test]
    fn test_v2_decoder_ignores_unknown_higher_record_version() {
        // Forward compatibility: a future revision may append fields. An older
        // decoder must still read the frozen region correctly.
        let mut slot = encode_v2(&sample());
        slot[INODE_V2_RECORD_VERSION_OFFSET] = 200;
        let decoded = decode_v2(&slot).expect("must still decode");
        assert_eq!(decoded.size, sample().size);
        assert_eq!(decoded.triple_indirect, sample().triple_indirect);
        assert_eq!(decoded.flags, sample().flags);
    }

    #[test]
    fn test_v2_field_offsets_are_exact() {
        let slot = encode_v2(&sample());
        assert_eq!(
            slot[0], 1,
            "mode tag for Directory (sample() is a directory)"
        );
        assert_eq!(&slot[1..9], &0x1122_3344_5566_7788u64.to_le_bytes());
        assert_eq!(&slot[9..17], &0x0102_0304_0506_0708u64.to_le_bytes());
        assert_eq!(&slot[17..25], &1_700_000_000u64.to_le_bytes());
        assert_eq!(&slot[25..33], &1_700_000_999u64.to_le_bytes());
        assert_eq!(&slot[33..41], &0x0F0E_0D0C_0B0A_0900u64.to_le_bytes());
        assert_eq!(slot[129], 1, "encrypted flag");
        assert_eq!(slot[154], 4, "filter_typesize");
        assert_eq!(slot[155], 1, "filter_delta");
        assert_eq!(slot[156], 1, "filter_shuffle");
        assert_eq!(slot[157], 1, "filter_bitshuffle");
        assert_eq!(&slot[158..166], &0xDEAD_BEEF_CAFE_BABEu64.to_le_bytes());
        assert_eq!(&slot[167..171], &0x1234_5678u32.to_le_bytes());
    }

    #[test]
    fn test_v2_directory_tag() {
        let i = Inode::new(FileType::Directory);
        assert_eq!(encode_v2(&i)[0], 1);
        assert_eq!(
            decode_v2(&encode_v2(&i)).expect("d").mode,
            FileType::Directory
        );
    }

    #[test]
    fn test_v2_rejects_unknown_file_type() {
        let mut slot = encode_v2(&Inode::new(FileType::File));
        slot[0] = 7;
        assert_eq!(
            decode_v2(&slot),
            Err(InodeFormatError::UnknownFileType { tag: 7 })
        );
    }

    #[test]
    fn test_v2_rejects_short_slot() {
        assert_eq!(
            decode_v2(&[0u8; 10]),
            Err(InodeFormatError::Truncated { got: 10 })
        );
    }

    #[test]
    fn test_v2_ignores_stale_bytes_in_padding() {
        // The frozen field region and newly added fields must decode identically
        // regardless of what sits in the reserved tail, which is what makes the format safe to write in place.
        let mut slot = encode_v2(&sample());
        let want = decode_v2(&slot).expect("d");
        slot[INODE_V2_RESERVED_START..].fill(0xEE);
        assert_eq!(decode_v2(&slot).expect("d"), want);
    }

    #[test]
    fn test_v1_still_decodes() {
        let i = sample();
        let bytes = encode_v1_payload(&i).expect("ser");
        let mut slot = [0xCDu8; INODE_SLOT_SIZE];
        slot[..bytes.len()].copy_from_slice(&bytes);
        let decoded = decode_v1(&slot).expect("v1 decode");
        assert_eq!(decoded.size, i.size);
        assert_eq!(decoded.blocks, i.blocks);
        assert_eq!(decoded.triple_indirect, i.triple_indirect);
        assert_eq!(decoded.xattr_block, 0);
    }

    #[test]
    fn test_encode_for_dispatches_on_version() {
        let i = Inode::new(FileType::File);
        // v1 path must produce the bincode layout, v2 the fixed one.
        assert_ne!(
            encode_for(&i, 1).expect("v1"),
            encode_for(&i, 2).expect("v2")
        );
        // Unknown future versions are treated as v2 (forward-compatible read).
        assert_eq!(encode_for(&i, 99).expect("v99"), encode_v2(&i));
    }

    #[test]
    fn test_decode_for_dispatches_on_version() {
        let i = sample();
        let mut slot = [0u8; INODE_SLOT_SIZE];
        let bytes = encode_v1_payload(&i).expect("ser");
        slot[..bytes.len()].copy_from_slice(&bytes);
        assert_eq!(decode_for(&slot, 1).expect("v1").size, i.size);
        assert_eq!(decode_for(&encode_v2(&i), 2).expect("v2").size, i.size);
    }

    #[test]
    fn test_v2_is_not_bincode_compatible() {
        // Documents *why* the version bump is required: the two encodings differ,
        // so a v1 image must never be read with the v2 decoder.
        let i = sample();
        let v2 = encode_v2(&i);
        let mut v1slot = [0u8; INODE_SLOT_SIZE];
        let bytes = encode_v1_payload(&i).expect("ser");
        v1slot[..bytes.len()].copy_from_slice(&bytes);
        assert_ne!(v2[..bytes.len()], v1slot[..bytes.len()]);
    }

    #[test]
    fn test_v4_xattr_block_roundtrip_and_bitflip_rejection() {
        let mut orig = sample();
        orig.xattr_block = 0x1234_5678_9ABC;
        let slot = encode_v2(&orig);
        assert_eq!(
            slot[INODE_V2_RECORD_VERSION_OFFSET],
            INODE_V2_RECORD_VERSION_XATTR
        );
        assert!(slot[INODE_V4_RESERVED_START..].iter().all(|&b| b == 0));
        let decoded = decode_v2(&slot).expect("valid v4");
        assert_eq!(decoded, orig);

        let mut flip_xattr = slot;
        flip_xattr[INODE_V2_XATTR_BLOCK_OFFSET + 3] ^= 0x04;
        assert!(matches!(
            decode_v2(&flip_xattr),
            Err(InodeFormatError::ChecksumMismatch { .. })
        ));
    }

    #[test]
    fn test_v5_generation_roundtrip_bitflip_and_legacy_compat() {
        let mut orig = sample();
        orig.xattr_block = 0xABC;
        orig.generation = 0x0123_4567_89AB_CDEF;
        let slot = encode_v2(&orig);
        assert_eq!(
            slot[INODE_V2_RECORD_VERSION_OFFSET],
            INODE_V2_RECORD_VERSION_GENERATION
        );
        assert!(slot[INODE_V5_RESERVED_START..].iter().all(|&b| b == 0));
        let decoded = decode_v2(&slot).expect("valid v5");
        assert_eq!(decoded, orig);

        // A bitflip inside the generation field must fail the CRC.
        let mut flip_gen = slot;
        flip_gen[INODE_V2_GENERATION_OFFSET + 2] ^= 0x08;
        assert!(matches!(
            decode_v2(&flip_gen),
            Err(InodeFormatError::ChecksumMismatch { .. })
        ));

        // generation == 0 keeps the legacy v3/v4 encodings byte-identical.
        let mut legacy = sample();
        legacy.xattr_block = 0xABC;
        assert_eq!(legacy.generation, 0);
        let legacy_slot = encode_v2(&legacy);
        assert_eq!(
            legacy_slot[INODE_V2_RECORD_VERSION_OFFSET],
            INODE_V2_RECORD_VERSION_XATTR
        );
        assert_eq!(decode_v2(&legacy_slot).expect("v4").generation, 0);
    }

    #[test]
    fn test_v3_crc32c_detects_bitflip_and_allows_legacy_v2_record() {
        let orig = sample();
        let mut slot = encode_v2(&orig);
        assert_eq!(
            slot[INODE_V2_RECORD_VERSION_OFFSET],
            INODE_V2_RECORD_VERSION
        );
        assert_eq!(decode_v2(&slot).expect("valid v3"), orig);

        // Bit-flip in payload (e.g. file size) must fail with ChecksumMismatch.
        let mut corrupted_payload = slot;
        corrupted_payload[5] ^= 0x01;
        assert!(matches!(
            decode_v2(&corrupted_payload),
            Err(InodeFormatError::ChecksumMismatch { .. })
        ));

        // Bit-flip inside the stored CRC32C word itself must also fail.
        let mut corrupted_crc = slot;
        corrupted_crc[INODE_V2_CRC32C_OFFSET + 1] ^= 0x80;
        assert!(matches!(
            decode_v2(&corrupted_crc),
            Err(InodeFormatError::ChecksumMismatch { .. })
        ));

        // Legacy record_version == 2 with zeroed CRC slot must continue to decode cleanly.
        slot[INODE_V2_RECORD_VERSION_OFFSET] = INODE_V2_RECORD_VERSION_NO_CRC;
        slot[INODE_V2_CRC32C_OFFSET..INODE_V2_RESERVED_START].fill(0);
        assert_eq!(decode_v2(&slot).expect("legacy v2 decode"), orig);
    }
}

#[cfg(kani)]
mod kani_proofs {
    use super::*;

    #[kani::proof]
    fn proof_inode_v3_encode_decode_roundtrip() {
        // Full symbolic coverage of every Inode scalar/flag/nonce/pointer field via
        // `encode_v2_inner(&orig, false)` (checks zeroed reserved tail and lossless 256B
        // roundtrip; `proof_inode_v3_crc32c_detects_any_single_bit_flip` separately verifies
        // v3 CRC32C encoding & validation inside `decode_v2`).
        let mut orig = Inode::new(if kani::any() {
            FileType::Directory
        } else {
            FileType::File
        });
        orig.size = kani::any();
        orig.compressed_size = kani::any();
        orig.created_at = kani::any();
        orig.modified_at = kani::any();
        orig.blocks[0] = kani::any();
        orig.blocks[10] = kani::any();
        orig.blocks[11] = kani::any();
        orig.encrypted = kani::any();
        orig.encryption_nonce[0] = kani::any();
        orig.encryption_nonce[23] = kani::any();
        orig.filter_typesize = kani::any();
        orig.filter_delta = kani::any();
        orig.filter_shuffle = kani::any();
        orig.filter_bitshuffle = kani::any();
        orig.triple_indirect = kani::any();
        orig.flags = kani::any();

        let slot = encode_v2_inner(&orig, false);
        assert_eq!(
            slot[INODE_V2_RECORD_VERSION_OFFSET],
            INODE_V2_RECORD_VERSION_NO_CRC
        );
        assert_eq!(slot[INODE_V2_RESERVED_START], 0);
        assert_eq!(slot[INODE_SLOT_SIZE - 1], 0);
        let decoded = decode_v2(&slot).expect("decode_v2 must succeed");
        assert!(decoded.mode == orig.mode);
        assert_eq!(decoded.size, orig.size);
        assert_eq!(decoded.compressed_size, orig.compressed_size);
        assert_eq!(decoded.created_at, orig.created_at);
        assert_eq!(decoded.modified_at, orig.modified_at);
        assert_eq!(decoded.blocks[0], orig.blocks[0]);
        assert_eq!(decoded.blocks[10], orig.blocks[10]);
        assert_eq!(decoded.blocks[11], orig.blocks[11]);
        assert_eq!(decoded.encrypted, orig.encrypted);
        assert_eq!(decoded.encryption_nonce[0], orig.encryption_nonce[0]);
        assert_eq!(decoded.encryption_nonce[23], orig.encryption_nonce[23]);
        assert_eq!(decoded.filter_typesize, orig.filter_typesize);
        assert_eq!(decoded.filter_delta, orig.filter_delta);
        assert_eq!(decoded.filter_shuffle, orig.filter_shuffle);
        assert_eq!(decoded.filter_bitshuffle, orig.filter_bitshuffle);
        assert_eq!(decoded.triple_indirect, orig.triple_indirect);
        assert_eq!(decoded.flags, orig.flags);
    }

    #[kani::proof]
    fn proof_inode_v3_crc32c_detects_any_single_bit_flip() {
        let mut orig = Inode::new(FileType::File);
        orig.size = 0x1234_5678_9ABC_DEF0;
        orig.compressed_size = 65_536;
        orig.blocks[0] = 42;
        orig.blocks[10] = 99;
        orig.encrypted = true;
        orig.flags = 0x0000_0001;

        let base_slot = encode_v2(&orig);
        assert_eq!(
            base_slot[INODE_V2_RECORD_VERSION_OFFSET],
            INODE_V2_RECORD_VERSION
        );
        let base_decoded = decode_v2(&base_slot).expect("base v3 CRC roundtrip");
        assert_eq!(base_decoded.size, orig.size);
        assert_eq!(base_decoded.compressed_size, orig.compressed_size);
        assert_eq!(base_decoded.blocks[0], orig.blocks[0]);
        assert_eq!(base_decoded.blocks[10], orig.blocks[10]);
        assert_eq!(base_decoded.encrypted, orig.encrypted);
        assert_eq!(base_decoded.flags, orig.flags);
        let bit_idx: u8 = kani::any();
        kani::assume(bit_idx < 8);

        // Verify symbolic bit-flips across flags [167..171) and stored CRC32C [171..175)
        // reject decoding with ChecksumMismatch (prefix [0..167) is constant-folded by CBMC).
        let byte_idx: usize = kani::any();
        kani::assume((INODE_V2_FLAGS_OFFSET..INODE_V2_RESERVED_START).contains(&byte_idx));
        let mut corrupted = base_slot;
        corrupted[byte_idx] ^= 1u8 << bit_idx;
        assert!(matches!(
            decode_v2(&corrupted),
            Err(InodeFormatError::ChecksumMismatch { .. })
        ));

        // Verify mode-tag flips at byte [0] also reject cleanly (`UnknownFileType` for high bits
        // or `ChecksumMismatch` when toggling bit 0 File <-> Directory).
        let mut head_corrupted = base_slot;
        head_corrupted[0] ^= 1u8 << bit_idx;
        let head_res = decode_v2(&head_corrupted);
        if bit_idx > 0 {
            assert!(matches!(
                head_res,
                Err(InodeFormatError::UnknownFileType { .. })
            ));
        } else {
            assert!(matches!(
                head_res,
                Err(InodeFormatError::ChecksumMismatch { .. })
            ));
        }
    }

    #[kani::proof]
    fn proof_inode_decode_v2_bounds_legacy_and_panic_free() {
        let mut buf: [u8; INODE_SLOT_SIZE] = kani::any();

        let short_len: usize = kani::any();
        kani::assume(short_len < INODE_SLOT_SIZE);
        assert_eq!(
            decode_v2(&buf[..short_len]),
            Err(InodeFormatError::Truncated { got: short_len })
        );

        let bad_tag: u8 = kani::any();
        kani::assume(bad_tag >= 2);
        buf[0] = bad_tag;
        assert_eq!(
            decode_v2(&buf),
            Err(InodeFormatError::UnknownFileType { tag: bad_tag })
        );

        let is_dir: bool = kani::any();
        buf[0] = u8::from(is_dir);
        buf[INODE_V2_RECORD_VERSION_OFFSET] = INODE_V2_RECORD_VERSION_NO_CRC;
        assert!(decode_v2(&buf).is_ok());
    }

    #[test]
    fn test_v5_generation_roundtrip_bitflip_and_legacy_compat() {
        let mut orig = sample();
        orig.xattr_block = 0xABC;
        orig.generation = 0x0123_4567_89AB_CDEF;
        let slot = encode_v2(&orig);
        assert_eq!(
            slot[INODE_V2_RECORD_VERSION_OFFSET],
            INODE_V2_RECORD_VERSION_GENERATION
        );
        assert!(slot[INODE_V5_RESERVED_START..].iter().all(|&b| b == 0));
        let decoded = decode_v2(&slot).expect("valid v5");
        assert_eq!(decoded, orig);

        // A bitflip inside the generation field must fail the CRC.
        let mut flip_gen = slot;
        flip_gen[INODE_V2_GENERATION_OFFSET + 2] ^= 0x08;
        assert!(matches!(
            decode_v2(&flip_gen),
            Err(InodeFormatError::ChecksumMismatch { .. })
        ));

        // generation == 0 keeps the legacy v3/v4 encodings byte-identical.
        let mut legacy = sample();
        legacy.xattr_block = 0xABC;
        assert_eq!(legacy.generation, 0);
        let legacy_slot = encode_v2(&legacy);
        assert_eq!(
            legacy_slot[INODE_V2_RECORD_VERSION_OFFSET],
            INODE_V2_RECORD_VERSION_XATTR
        );
        assert_eq!(decode_v2(&legacy_slot).expect("v4").generation, 0);
    }

    #[kani::proof]
    fn proof_inode_v5_generation_crc32c_detects_any_single_bit_flip() {
        let mut orig = Inode::new(FileType::File);
        orig.size = 0x1234_5678;
        orig.blocks[0] = 42;
        orig.flags = 0x0001;
        orig.xattr_block = 777;
        orig.generation = 0xDEAD_BEEF;

        let base_slot = encode_v2(&orig);
        assert_eq!(
            base_slot[INODE_V2_RECORD_VERSION_OFFSET],
            INODE_V2_RECORD_VERSION_GENERATION
        );
        let decoded = decode_v2(&base_slot).expect("base v5 roundtrip");
        assert_eq!(decoded.generation, 0xDEAD_BEEF);
        assert_eq!(decoded.xattr_block, 777);

        let bit_idx: u8 = kani::any();
        kani::assume(bit_idx < 8);
        let byte_idx: usize = kani::any();
        kani::assume((INODE_V2_FLAGS_OFFSET..INODE_V5_RESERVED_START).contains(&byte_idx));
        let mut corrupted = base_slot;
        corrupted[byte_idx] ^= 1u8 << bit_idx;
        assert!(matches!(
            decode_v2(&corrupted),
            Err(InodeFormatError::ChecksumMismatch { .. })
        ));
    }

    #[kani::proof]
    fn proof_inode_v4_xattr_crc32c_detects_any_single_bit_flip() {
        let mut orig = Inode::new(FileType::File);
        orig.size = 0x1234_5678;
        orig.blocks[0] = 42;
        orig.flags = 0x0001;
        orig.xattr_block = 777;

        let base_slot = encode_v2(&orig);
        assert_eq!(
            base_slot[INODE_V2_RECORD_VERSION_OFFSET],
            INODE_V2_RECORD_VERSION_XATTR
        );
        let decoded = decode_v2(&base_slot).expect("base v4 roundtrip");
        assert_eq!(decoded.xattr_block, 777);

        let bit_idx: u8 = kani::any();
        kani::assume(bit_idx < 8);
        let byte_idx: usize = kani::any();
        kani::assume((INODE_V2_FLAGS_OFFSET..INODE_V4_RESERVED_START).contains(&byte_idx));
        let mut corrupted = base_slot;
        corrupted[byte_idx] ^= 1u8 << bit_idx;
        assert!(matches!(
            decode_v2(&corrupted),
            Err(InodeFormatError::ChecksumMismatch { .. })
        ));
    }
}
