use serde::{Deserialize, Serialize};
use std::io::{Cursor, Read, Write};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DirectoryEntry {
    pub inode: u64,
    pub hash: u64,
    pub name: String,
}

#[derive(Debug)]
pub enum DirectoryError {
    Io(std::io::Error),
    Utf8Error(std::string::FromUtf8Error),
    EntryTooLarge,
    InvalidFilename(String),
}

impl std::fmt::Display for DirectoryError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Io(e) => write!(f, "IO error: {e}"),
            Self::Utf8Error(_) => write!(f, "Encoding error"),
            Self::EntryTooLarge => write!(f, "Entry too large"),
            Self::InvalidFilename(s) => write!(f, "Invalid filename: {s}"),
        }
    }
}

impl std::error::Error for DirectoryError {}

impl From<std::io::Error> for DirectoryError {
    fn from(e: std::io::Error) -> Self {
        Self::Io(e)
    }
}

impl From<std::string::FromUtf8Error> for DirectoryError {
    fn from(e: std::string::FromUtf8Error) -> Self {
        Self::Utf8Error(e)
    }
}

/// Validates that a directory entry filename conforms to OIFS filesystem security rules.
///
/// Rejects:
/// - Empty filenames
/// - Path traversal components (`.` and `..`)
/// - Path separators (`/` and `\`)
/// - Null bytes (`\0`)
/// - Filenames exceeding `DirectoryEntry::MAX_FILENAME_LEN` (255 bytes)
pub fn validate_filename(name: &str) -> Result<(), DirectoryError> {
    if name.is_empty() {
        return Err(DirectoryError::InvalidFilename(
            "Filename cannot be empty".to_string(),
        ));
    }
    if name == "." || name == ".." {
        return Err(DirectoryError::InvalidFilename(format!(
            "Filename cannot be '{}' (path traversal prohibited)",
            name
        )));
    }
    if name.contains('/') || name.contains('\\') {
        return Err(DirectoryError::InvalidFilename(
            "Filename cannot contain path separators ('/' or '\\')".to_string(),
        ));
    }
    if name.contains('\0') {
        return Err(DirectoryError::InvalidFilename(
            "Filename cannot contain null bytes ('\\0')".to_string(),
        ));
    }
    if name.len() > DirectoryEntry::MAX_FILENAME_LEN {
        return Err(DirectoryError::EntryTooLarge);
    }
    Ok(())
}

impl DirectoryEntry {
    pub const MAX_FILENAME_LEN: usize = 255;

    pub fn serialize_into<W: Write>(&self, writer: &mut W) -> Result<(), DirectoryError> {
        validate_filename(&self.name)?;
        let name_bytes = self.name.as_bytes();

        writer.write_all(&self.inode.to_le_bytes())?;
        writer.write_all(&self.hash.to_le_bytes())?;
        writer.write_all(&(name_bytes.len() as u16).to_le_bytes())?;
        writer.write_all(name_bytes)?;

        Ok(())
    }

    pub fn deserialize_from<R: Read>(reader: &mut R) -> Result<Option<Self>, DirectoryError> {
        let mut inode_buf = [0u8; 8];
        if reader.read_exact(&mut inode_buf).is_err() {
            return Ok(None);
        }
        let inode = u64::from_le_bytes(inode_buf);

        let mut hash_buf = [0u8; 8];
        if reader.read_exact(&mut hash_buf).is_err() {
            return Ok(None);
        }
        let hash = u64::from_le_bytes(hash_buf);

        let mut len_buf = [0u8; 2];
        if reader.read_exact(&mut len_buf).is_err() {
            return Ok(None);
        }
        let len = u16::from_le_bytes(len_buf) as usize;

        if len == 0 {
            // Assume 0 length name means end of entries
            return Ok(None);
        }

        if len > Self::MAX_FILENAME_LEN {
            return Err(DirectoryError::EntryTooLarge);
        }

        let mut name_buf = vec![0u8; len];
        reader.read_exact(&mut name_buf)?;
        let name = String::from_utf8(name_buf)?;

        validate_filename(&name)?;

        Ok(Some(Self { inode, hash, name }))
    }
}

pub struct DirectoryIterator<'a> {
    cursor: Cursor<&'a [u8]>,
}

impl<'a> DirectoryIterator<'a> {
    pub fn new(data: &'a [u8]) -> Self {
        Self {
            cursor: Cursor::new(data),
        }
    }
}

impl<'a> Iterator for DirectoryIterator<'a> {
    type Item = Result<DirectoryEntry, DirectoryError>;

    fn next(&mut self) -> Option<Self::Item> {
        // If we are at end of position?
        if self.cursor.position() >= self.cursor.get_ref().len() as u64 {
            return None;
        }

        match DirectoryEntry::deserialize_from(&mut self.cursor) {
            Ok(Some(entry)) => Some(Ok(entry)),
            Ok(None) => None, // End of entries
            Err(e) => Some(Err(e)),
        }
    }
}

#[inline(always)]
fn sip_round(v0: &mut u64, v1: &mut u64, v2: &mut u64, v3: &mut u64) {
    *v0 = v0.wrapping_add(*v1);
    *v1 = v1.rotate_left(13) ^ *v0;
    *v0 = v0.rotate_left(32);

    *v2 = v2.wrapping_add(*v3);
    *v3 = v3.rotate_left(16) ^ *v2;

    *v0 = v0.wrapping_add(*v3);
    *v3 = v3.rotate_left(21) ^ *v0;

    *v2 = v2.wrapping_add(*v1);
    *v1 = v1.rotate_left(17) ^ *v2;
    *v2 = v2.rotate_left(32);
}

/// Deterministic 64-bit SipHash-2-4 for fast directory hash indexing from raw bytes.
pub fn hash_filename_bytes(bytes: &[u8]) -> u64 {
    let k0 = 0x0706050403020100u64;
    let k1 = 0x0f0e0d0c0b0a0908u64;

    let mut v0 = k0 ^ 0x736f6d6570736575u64;
    let mut v1 = k1 ^ 0x646f72616e646f6du64;
    let mut v2 = k0 ^ 0x6c7967656e657261u64;
    let mut v3 = k1 ^ 0x7465646279746573u64;

    let (chunks, remainder) = bytes.as_chunks::<8>();

    for chunk in chunks {
        let m = u64::from_le_bytes(*chunk);
        v3 ^= m;
        sip_round(&mut v0, &mut v1, &mut v2, &mut v3);
        sip_round(&mut v0, &mut v1, &mut v2, &mut v3);
        v0 ^= m;
    }

    let mut last = (bytes.len() as u64) << 56;
    for (i, &b) in remainder.iter().enumerate() {
        last |= (b as u64) << (i * 8);
    }

    v3 ^= last;
    sip_round(&mut v0, &mut v1, &mut v2, &mut v3);
    sip_round(&mut v0, &mut v1, &mut v2, &mut v3);
    v0 ^= last;

    v2 ^= 0xff;
    sip_round(&mut v0, &mut v1, &mut v2, &mut v3);
    sip_round(&mut v0, &mut v1, &mut v2, &mut v3);
    sip_round(&mut v0, &mut v1, &mut v2, &mut v3);
    sip_round(&mut v0, &mut v1, &mut v2, &mut v3);

    v0 ^ v1 ^ v2 ^ v3
}

/// Deterministic 64-bit SipHash-2-4 for fast directory hash indexing.
#[inline]
pub fn hash_filename(name: &str) -> u64 {
    hash_filename_bytes(name.as_bytes())
}

/// Zero-allocation fast lookup for a directory entry with 64-bit SipHash filter.
/// Avoids string comparison for mismatched entries when hash != 0.
#[inline]
pub fn find_entry_in_block_with_hash(
    slice: &[u8],
    target_name: &str,
    target_hash: u64,
) -> Option<u64> {
    let target_bytes = target_name.as_bytes();
    let mut offset = 0;
    while offset + 18 <= slice.len() {
        let len = u16::from_le_bytes([slice[offset + 16], slice[offset + 17]]) as usize;
        if len == 0 {
            break;
        }
        let name_start = offset + 18;
        let name_end = name_start + len;
        if name_end > slice.len() {
            break;
        }
        let entry_hash = u64::from_le_bytes(slice[offset + 8..offset + 16].try_into().unwrap());
        if (entry_hash == 0 || target_hash == 0 || entry_hash == target_hash)
            && len == target_bytes.len()
            && &slice[name_start..name_end] == target_bytes
        {
            let inode = u64::from_le_bytes(slice[offset..offset + 8].try_into().unwrap());
            return Some(inode);
        }
        offset = name_end;
    }
    None
}

/// Zero-allocation fast lookup for a directory entry in a raw directory block slice.
/// Returns Some(inode_id) if found, None otherwise.
#[inline]
pub fn find_entry_in_block(slice: &[u8], target_name: &str) -> Option<u64> {
    let target_bytes = target_name.as_bytes();
    let mut offset = 0;
    while offset + 18 <= slice.len() {
        let len = u16::from_le_bytes([slice[offset + 16], slice[offset + 17]]) as usize;
        if len == 0 {
            break;
        }
        let name_start = offset + 18;
        let name_end = name_start + len;
        if name_end > slice.len() {
            break;
        }
        if len == target_bytes.len() && &slice[name_start..name_end] == target_bytes {
            let inode = u64::from_le_bytes(slice[offset..offset + 8].try_into().unwrap());
            return Some(inode);
        }
        offset = name_end;
    }
    None
}

/// Zero-allocation fast scan for finding the append offset in a directory block.
#[inline]
pub fn find_insert_offset_in_block(slice: &[u8]) -> usize {
    let mut offset = 0;
    while offset + 18 <= slice.len() {
        let len = u16::from_le_bytes([slice[offset + 16], slice[offset + 17]]) as usize;
        if len == 0 {
            break;
        }
        let name_end = offset + 18 + len;
        if name_end > slice.len() {
            break;
        }
        offset = name_end;
    }
    offset
}

/// Zero-allocation iterator over inode IDs stored in a raw directory block slice.
///
/// Walks the 18-byte entry headers without allocating filename `String`s and stops
/// early when `f` returns [`std::ops::ControlFlow::Break`], or upon encountering a
/// zero-length terminator, oversized filename length, or truncated record.
#[inline]
pub fn for_each_inode_in_block<T>(
    slice: &[u8],
    mut f: impl FnMut(u64) -> std::ops::ControlFlow<T>,
) -> Option<T> {
    let mut offset = 0;
    while offset + 18 <= slice.len() {
        let len = u16::from_le_bytes([slice[offset + 16], slice[offset + 17]]) as usize;
        if len == 0 || len > DirectoryEntry::MAX_FILENAME_LEN {
            break;
        }
        let name_end = offset + 18 + len;
        if name_end > slice.len() {
            break;
        }
        let inode = u64::from_le_bytes(slice[offset..offset + 8].try_into().unwrap());
        if let std::ops::ControlFlow::Break(val) = f(inode) {
            return Some(val);
        }
        offset = name_end;
    }
    None
}

/// Removes all entries matching `(target_name, target_hash)` from a directory block in place
/// with **zero heap allocations**, compacting remaining entries forward and zeroing
/// the trailing tail identically to a full block rewrite.
///
/// Returns `Some(inode_id)` of the first matched entry, or `None` if not present.
#[inline]
pub fn remove_entry_in_block_bytes(
    slice: &mut [u8],
    target_name: &str,
    target_hash: u64,
) -> Option<u64> {
    let target_bytes = target_name.as_bytes();
    let mut read_pos = 0usize;
    let mut write_pos = 0usize;
    let mut matched_inode = None;

    while read_pos + 18 <= slice.len() {
        let len = u16::from_le_bytes([slice[read_pos + 16], slice[read_pos + 17]]) as usize;
        if len == 0 {
            break;
        }
        let name_start = read_pos + 18;
        let name_end = name_start + len;
        if name_end > slice.len() {
            break;
        }
        let entry_hash = u64::from_le_bytes(slice[read_pos + 8..read_pos + 16].try_into().unwrap());
        let is_match = (entry_hash == 0 || target_hash == 0 || entry_hash == target_hash)
            && len == target_bytes.len()
            && &slice[name_start..name_end] == target_bytes;

        if is_match {
            if matched_inode.is_none() {
                let inode = u64::from_le_bytes(slice[read_pos..read_pos + 8].try_into().unwrap());
                matched_inode = Some(inode);
            }
        } else {
            let entry_len = name_end - read_pos;
            if write_pos != read_pos {
                slice.copy_within(read_pos..name_end, write_pos);
            }
            write_pos += entry_len;
        }
        read_pos = name_end;
    }

    if matched_inode.is_some() {
        slice[write_pos..].fill(0);
    }
    matched_inode
}

/// Zero-allocation check for whether a directory block contains at least one valid entry.
#[inline]
pub fn has_valid_entry_in_block(slice: &[u8]) -> bool {
    let mut offset = 0usize;
    while offset + 18 <= slice.len() {
        let len = u16::from_le_bytes([slice[offset + 16], slice[offset + 17]]) as usize;
        if len == 0 {
            return false;
        }
        let name_start = offset + 18;
        let name_end = name_start + len;
        if name_end > slice.len() || len > DirectoryEntry::MAX_FILENAME_LEN {
            return false;
        }
        if let Ok(name) = std::str::from_utf8(&slice[name_start..name_end])
            && validate_filename(name).is_ok()
        {
            return true;
        }
        offset = name_end;
    }
    false
}

/// Zero-allocation visitor over valid entry inode IDs in a directory block (`fsck`).
#[inline]
pub fn for_each_valid_inode_in_block(slice: &[u8], mut f: impl FnMut(u64)) {
    let mut offset = 0usize;
    while offset + 18 <= slice.len() {
        let len = u16::from_le_bytes([slice[offset + 16], slice[offset + 17]]) as usize;
        if len == 0 {
            break;
        }
        let name_start = offset + 18;
        let name_end = name_start + len;
        if name_end > slice.len() || len > DirectoryEntry::MAX_FILENAME_LEN {
            break;
        }
        if let Ok(name) = std::str::from_utf8(&slice[name_start..name_end])
            && validate_filename(name).is_ok()
        {
            let inode = u64::from_le_bytes(slice[offset..offset + 8].try_into().unwrap());
            f(inode);
        } else {
            break;
        }
        offset = name_end;
    }
}

/// Maximum payload bytes per 4 KiB directory block when `FEATURE_INCOMPAT_METADATA_CRC` is enabled.
/// The trailing 8 bytes `[4088..4096)` store the `ODIR` + CRC32C trailer.
pub const DIR_BLOCK_DATA_LIMIT_CRC: usize = 4088;
/// Byte offset of the 8-byte directory block trailer (`[4088..4096)`).
pub const DIR_TRAILER_OFFSET: usize = DIR_BLOCK_DATA_LIMIT_CRC;
/// Byte length of the directory block trailer (`magic[4] + crc32c[4]`).
pub const DIR_TRAILER_LEN: usize = 8;
/// ASCII magic tag identifying a checksummed directory block (`"ODIR"`).
pub const DIR_BLOCK_MAGIC: [u8; 4] = *b"ODIR";

/// Seals the `ODIR` + CRC32C trailer at the end of a directory block.
#[inline]
pub fn seal_dir_block(block: &mut [u8]) {
    crate::inode::seal_block_trailer(block, DIR_BLOCK_MAGIC);
}

/// Verifies the `ODIR` + CRC32C trailer at the end of a directory block.
#[inline]
pub fn verify_dir_block(block: &[u8]) -> bool {
    crate::inode::verify_block_trailer(block, DIR_BLOCK_MAGIC)
}

/// Pure zero-heap helper behind [`dir_block_payload_slice`].
#[inline]
pub(crate) fn dir_block_payload_slice_raw(block: &[u8], metadata_crc: bool) -> Option<&[u8]> {
    if !metadata_crc {
        return Some(block);
    }
    if block.len() < DIR_TRAILER_LEN || !verify_dir_block(block) {
        return None;
    }
    Some(&block[..block.len() - DIR_TRAILER_LEN])
}

/// Returns the valid directory-entry byte window of a directory block, verifying its `ODIR`
/// trailer when `metadata_crc` is enabled.
#[inline]
pub fn dir_block_payload_slice(block: &[u8], metadata_crc: bool) -> std::io::Result<&[u8]> {
    dir_block_payload_slice_raw(block, metadata_crc).ok_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "Directory block CRC32C checksum mismatch",
        )
    })
}

/// Returns the canonical 8-byte trailer of a fresh all-zero 4 KiB directory block.
pub fn sealed_empty_dir_trailer() -> [u8; DIR_TRAILER_LEN] {
    static TRAILER: std::sync::OnceLock<[u8; DIR_TRAILER_LEN]> = std::sync::OnceLock::new();
    *TRAILER.get_or_init(|| {
        let mut blk = [0u8; crate::BLOCK_SIZE];
        seal_dir_block(&mut blk);
        blk[DIR_TRAILER_OFFSET..crate::BLOCK_SIZE]
            .try_into()
            .expect("8-byte dir trailer")
    })
}

/// Maximum physical blocks an individual directory can span.
/// 65,536 blocks * 4KB = 256 MB directory table (supports millions of files).
pub const MAX_DIR_BLOCKS: usize = 65536;

/// Number of directory data blocks implied by a directory inode's `size` and first block pointer.
///
/// Legacy (v1) single-block directories always used exactly `blocks[0]` and stored `size == 0`,
/// so `size == 0 && first_block != 0` means one block.
#[inline]
pub fn dir_block_count(size: u64, first_block: u64, block_size: u64) -> usize {
    if block_size == 0 {
        return 0;
    }
    if size == 0 {
        usize::from(first_block != 0)
    } else {
        (size.div_ceil(block_size) as usize).min(MAX_DIR_BLOCKS)
    }
}

/// Writes one raw entry record at `offset` (test/proof helper; mirrors `serialize_into`).
#[cfg(any(test, kani))]
fn put_raw_entry(block: &mut [u8], offset: usize, inode: u64, hash: u64, name: &[u8]) -> usize {
    block[offset..offset + 8].copy_from_slice(&inode.to_le_bytes());
    block[offset + 8..offset + 16].copy_from_slice(&hash.to_le_bytes());
    block[offset + 16..offset + 18].copy_from_slice(&(name.len() as u16).to_le_bytes());
    block[offset + 18..offset + 18 + name.len()].copy_from_slice(name);
    offset + 18 + name.len()
}

/// Property: the hash filter never causes a false negative. If an entry with the target name
/// is stored with either the correct hash or the legacy `0` hash, it is found; an entry whose
/// non-zero hash differs from a non-zero target hash is skipped.
#[cfg(any(test, kani))]
fn check_hash_filter_soundness(inode: u64, stored_hash: u64, target_hash: u64) {
    let mut block = [0u8; 48];
    put_raw_entry(&mut block, 0, inode, stored_hash, b"ab");
    let res = find_entry_in_block_with_hash(&block, "ab", target_hash);
    let filter_passes = stored_hash == 0 || target_hash == 0 || stored_hash == target_hash;
    if filter_passes {
        assert_eq!(res, Some(inode));
    } else {
        assert_eq!(res, None);
    }
    // A different name is never matched regardless of hashes.
    assert_eq!(
        find_entry_in_block_with_hash(&block, "zz", target_hash),
        None
    );
}

/// Property: the hash-filtered lookup agrees with the plain lookup whenever the target hash
/// equals the stored hash (i.e. it is a pure optimization), for a two-entry block.
#[cfg(any(test, kani))]
fn check_hash_lookup_matches_plain(h1: u64, h2: u64, pick_second: bool) {
    let mut block = [0u8; 64];
    let off = put_raw_entry(&mut block, 0, 11, h1, b"aa");
    put_raw_entry(&mut block, off, 22, h2, b"bb");
    let (name, h) = if pick_second { ("bb", h2) } else { ("aa", h1) };
    assert_eq!(
        find_entry_in_block_with_hash(&block, name, h),
        find_entry_in_block(&block, name)
    );
}

/// Property: `dir_block_count` honours the legacy rule and is the exact ceiling otherwise.
#[cfg(any(test, kani))]
fn check_dir_block_count(size: u64, first_block: u64) {
    const BS: u64 = 4096;
    let n = dir_block_count(size, first_block, BS) as u128;
    if size == 0 {
        assert_eq!(n, u128::from(first_block != 0));
    } else {
        let (size, bs) = (size as u128, BS as u128);
        if (size.div_ceil(bs) as usize) <= MAX_DIR_BLOCKS {
            assert!(n * bs >= size, "must cover every byte");
            assert!((n - 1) * bs < size, "must not over-count");
        } else {
            assert_eq!(n, MAX_DIR_BLOCKS as u128);
        }
    }
}

/// Default direct-mapped fast parent cache slot count (power of two).
pub(crate) const DEFAULT_FAST_PARENT_SLOTS: usize = 1024;

/// Packs a `(child, parent)` directory inode pair into a single 64-bit atomic word
/// when `child > 0` and both IDs fit in `u32`.
#[inline]
pub(crate) const fn pack_parent_pair(child: u64, parent: u64) -> Option<u64> {
    if child > 0 && child <= u32::MAX as u64 && parent <= u32::MAX as u64 {
        Some((child << 32) | parent)
    } else {
        None
    }
}

/// Extracts the parent inode ID from a packed `fast_parents` word iff `packed` belongs to `inode_id`.
#[inline]
pub(crate) const fn fast_slot_parent_if_match(packed: u64, inode_id: u64) -> Option<u64> {
    if inode_id > 0 && inode_id <= u32::MAX as u64 && packed != 0 && (packed >> 32) == inode_id {
        Some(packed & 0xFFFF_FFFF)
    } else {
        None
    }
}

/// Returns `true` iff a `fast_parents` slot word `cur` currently belongs to `child`
/// and may be cleared on deletion without clobbering a slot-colliding sibling directory.
#[inline]
pub(crate) const fn fast_slot_should_clear(cur: u64, child: u64) -> bool {
    child > 0 && child <= u32::MAX as u64 && cur != 0 && (cur >> 32) == child
}

/// Returns `true` iff an observation captured at `obs_epoch` is still current at `cur_epoch`.
#[inline]
pub(crate) const fn should_commit_observed_epoch(cur_epoch: u64, obs_epoch: u64) -> bool {
    cur_epoch == obs_epoch
}

/// Race-free reverse parent directory index shared by the FUSE and NFSv3 VFS front-ends.
///
/// Combines a direct-mapped wait-free `AtomicU64` slot array (`fast_parents`) with an
/// authoritative fallback `RwLock<FxHashMap<u64, u64>>` (`parent_map`) and a monotonic
/// `mutation_epoch` counter so concurrent `lookup`/`readdir` observations can never
/// overwrite an interleaved `mkdir`/`rmdir`/`rename`, and hash-colliding deletions never
/// clobber another directory's fast slot.
pub(crate) struct ParentIndex<const SLOTS: usize> {
    parent_map: std::sync::RwLock<crate::FxHashMap<u64, u64>>,
    fast_parents: Box<[std::sync::atomic::AtomicU64; SLOTS]>,
    mutation_epoch: crate::CachePadded<std::sync::atomic::AtomicU64>,
}

impl<const SLOTS: usize> Default for ParentIndex<SLOTS> {
    fn default() -> Self {
        Self::new()
    }
}

impl<const SLOTS: usize> ParentIndex<SLOTS> {
    pub(crate) fn new() -> Self {
        assert!(
            SLOTS.is_power_of_two(),
            "ParentIndex SLOTS must be a power of two"
        );
        let mut parents = crate::FxHashMap::default();
        parents.insert(0, 0);
        let fast_vec: Vec<std::sync::atomic::AtomicU64> = (0..SLOTS)
            .map(|_| std::sync::atomic::AtomicU64::new(0))
            .collect();
        let fast_parents: Box<[std::sync::atomic::AtomicU64; SLOTS]> = fast_vec
            .try_into()
            .unwrap_or_else(|_| unreachable!("fixed parent slot count"));
        Self {
            parent_map: std::sync::RwLock::new(parents),
            fast_parents,
            mutation_epoch: crate::CachePadded::new(std::sync::atomic::AtomicU64::new(0)),
        }
    }

    #[inline]
    pub(crate) fn current_epoch(&self) -> u64 {
        self.mutation_epoch
            .load(std::sync::atomic::Ordering::Acquire)
    }

    #[inline]
    pub(crate) fn begin_mutation(&self) {
        self.mutation_epoch
            .fetch_add(1, std::sync::atomic::Ordering::AcqRel);
    }

    #[inline]
    fn fast_slot_idx(child: u64) -> usize {
        (child as usize) & (SLOTS - 1)
    }

    pub(crate) fn record_authoritative(&self, child: u64, parent: u64) {
        use std::sync::atomic::Ordering;
        let mut map = crate::write_unpoisoned(&self.parent_map);
        if child > 0 {
            map.insert(child, parent);
            if let Some(packed) = pack_parent_pair(child, parent) {
                self.fast_parents[Self::fast_slot_idx(child)].store(packed, Ordering::Release);
            }
        }
        self.mutation_epoch.fetch_add(1, Ordering::AcqRel);
    }

    pub(crate) fn forget_authoritative(&self, child: u64) {
        use std::sync::atomic::Ordering;
        let mut map = crate::write_unpoisoned(&self.parent_map);
        if child > 0 {
            map.remove(&child);
            if child <= u32::MAX as u64 {
                let slot = &self.fast_parents[Self::fast_slot_idx(child)];
                let cur = slot.load(Ordering::Relaxed);
                if fast_slot_should_clear(cur, child) {
                    slot.store(0, Ordering::Release);
                }
            }
        }
        self.mutation_epoch.fetch_add(1, Ordering::AcqRel);
    }

    pub(crate) fn record_observed(&self, child: u64, parent: u64, obs_epoch: u64) {
        use std::sync::atomic::Ordering;
        if child == 0 {
            return;
        }
        // Wait-free fast path: slot already holds this exact `(child, parent)` pair.
        if let Some(packed) = pack_parent_pair(child, parent)
            && self.fast_parents[Self::fast_slot_idx(child)].load(Ordering::Acquire) == packed
            && should_commit_observed_epoch(self.mutation_epoch.load(Ordering::Acquire), obs_epoch)
        {
            return;
        }
        // Shared read-lock bypass: avoid write lock when a slot collision fell back to `parent_map`.
        if should_commit_observed_epoch(self.mutation_epoch.load(Ordering::Acquire), obs_epoch)
            && crate::read_unpoisoned(&self.parent_map)
                .get(&child)
                .copied()
                == Some(parent)
        {
            return;
        }
        let mut map = crate::write_unpoisoned(&self.parent_map);
        if !should_commit_observed_epoch(self.mutation_epoch.load(Ordering::Acquire), obs_epoch) {
            return;
        }
        map.insert(child, parent);
        if let Some(packed) = pack_parent_pair(child, parent) {
            self.fast_parents[Self::fast_slot_idx(child)].store(packed, Ordering::Release);
        }
    }

    #[inline]
    pub(crate) fn parent_of(&self, inode_id: u64) -> u64 {
        use std::sync::atomic::Ordering;
        if inode_id == 0 {
            return 0;
        }
        if inode_id <= u32::MAX as u64 {
            let packed = self.fast_parents[Self::fast_slot_idx(inode_id)].load(Ordering::Acquire);
            if let Some(parent) = fast_slot_parent_if_match(packed, inode_id) {
                return parent;
            }
        }
        crate::read_unpoisoned(&self.parent_map)
            .get(&inode_id)
            .copied()
            .unwrap_or(0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_directory_entry_serialization_roundtrip() {
        let entry = DirectoryEntry {
            inode: 42,
            hash: 1337,
            name: "hello_world.txt".to_string(),
        };

        let mut buf = Vec::new();
        entry.serialize_into(&mut buf).expect("serialize");

        let mut cursor = Cursor::new(&buf);
        let deserialized = DirectoryEntry::deserialize_from(&mut cursor)
            .expect("deserialize")
            .expect("some entry");

        assert_eq!(deserialized, entry);
    }

    #[test]
    fn test_directory_entry_reject_slash_in_name() {
        let entry = DirectoryEntry {
            inode: 1,
            hash: 0,
            name: "invalid/path.txt".to_string(),
        };

        let mut buf = Vec::new();
        let err = entry.serialize_into(&mut buf).unwrap_err();
        assert!(matches!(err, DirectoryError::InvalidFilename(_)));
    }

    #[test]
    fn test_validate_filename_traversal_and_invalid_chars() {
        // Traversal and reserved components
        assert!(validate_filename("").is_err());
        assert!(validate_filename(".").is_err());
        assert!(validate_filename("..").is_err());
        assert!(validate_filename("a/b").is_err());
        assert!(validate_filename("a\\b").is_err());
        assert!(validate_filename("file\0name").is_err());
        assert!(validate_filename(&"a".repeat(256)).is_err());

        // Valid names
        assert!(validate_filename("hello.txt").is_ok());
        assert!(validate_filename(".hidden").is_ok());
        assert!(validate_filename("..extra").is_ok());
        assert!(validate_filename("_e_validBase64Token").is_ok());
        assert!(validate_filename(&"a".repeat(255)).is_ok());
    }

    #[test]
    fn test_deserialize_rejects_traversal_and_corrupt_entry() {
        // Construct entry with ".." name manually
        let mut buf = Vec::new();
        buf.extend_from_slice(&1u64.to_le_bytes()); // inode
        buf.extend_from_slice(&0u64.to_le_bytes()); // hash
        buf.extend_from_slice(&2u16.to_le_bytes()); // len = 2
        buf.extend_from_slice(b"..");

        let mut cursor = Cursor::new(&buf);
        let err = DirectoryEntry::deserialize_from(&mut cursor).unwrap_err();
        assert!(matches!(err, DirectoryError::InvalidFilename(_)));

        // Construct entry with slash manually
        let mut buf2 = Vec::new();
        buf2.extend_from_slice(&1u64.to_le_bytes());
        buf2.extend_from_slice(&0u64.to_le_bytes());
        buf2.extend_from_slice(&3u16.to_le_bytes());
        buf2.extend_from_slice(b"a/b");

        let mut cursor2 = Cursor::new(&buf2);
        let err2 = DirectoryEntry::deserialize_from(&mut cursor2).unwrap_err();
        assert!(matches!(err2, DirectoryError::InvalidFilename(_)));

        // Construct entry with length > 255
        let mut buf3 = Vec::new();
        buf3.extend_from_slice(&1u64.to_le_bytes());
        buf3.extend_from_slice(&0u64.to_le_bytes());
        buf3.extend_from_slice(&300u16.to_le_bytes()); // len = 300 > 255

        let mut cursor3 = Cursor::new(&buf3);
        let err3 = DirectoryEntry::deserialize_from(&mut cursor3).unwrap_err();
        assert!(matches!(err3, DirectoryError::EntryTooLarge));
    }

    #[test]
    fn test_directory_entry_max_name_limit() {
        let long_name = "a".repeat(256);
        let entry = DirectoryEntry {
            inode: 1,
            hash: 0,
            name: long_name,
        };

        let mut buf = Vec::new();
        let err = entry.serialize_into(&mut buf).unwrap_err();
        assert!(matches!(err, DirectoryError::EntryTooLarge));
    }

    #[test]
    fn test_directory_iterator_multiple_entries() {
        let entries = vec![
            DirectoryEntry {
                inode: 1,
                hash: 0,
                name: "file1.txt".to_string(),
            },
            DirectoryEntry {
                inode: 2,
                hash: 0,
                name: "file2.txt".to_string(),
            },
            DirectoryEntry {
                inode: 3,
                hash: 0,
                name: "dir1".to_string(),
            },
        ];

        let mut buf = vec![0u8; 4096];
        let mut cursor = Cursor::new(&mut buf[..]);
        for entry in &entries {
            entry.serialize_into(&mut cursor).expect("serialize");
        }

        let iter = DirectoryIterator::new(&buf);
        let collected: Result<Vec<_>, _> = iter.collect();
        let collected = collected.expect("collect entries");

        assert_eq!(collected, entries);
    }

    #[test]
    fn test_directory_corrupt_utf8_name() {
        // Construct invalid UTF-8 entry manually
        let mut buf = Vec::new();
        buf.extend_from_slice(&1u64.to_le_bytes()); // inode
        buf.extend_from_slice(&0u64.to_le_bytes()); // hash
        buf.extend_from_slice(&2u16.to_le_bytes()); // len = 2
        buf.extend_from_slice(&[0xFF, 0xFE]); // invalid UTF-8 bytes

        let mut cursor = Cursor::new(&buf);
        let err = DirectoryEntry::deserialize_from(&mut cursor).unwrap_err();
        assert!(matches!(err, DirectoryError::Utf8Error(_)));
    }

    #[test]
    fn test_hash_filename_deterministic() {
        let h1 = hash_filename("test_file.txt");
        let h2 = hash_filename("test_file.txt");
        assert_eq!(h1, h2);
        assert_ne!(h1, 0);

        let h3 = hash_filename("different_file.txt");
        assert_ne!(h1, h3);
    }

    #[test]
    fn test_find_entry_in_block_with_hash() {
        let mut block = [0u8; 128];
        let name = "hello.txt";
        let h = hash_filename(name);
        let entry = DirectoryEntry {
            inode: 12345,
            hash: h,
            name: name.to_string(),
        };
        let mut cursor = Cursor::new(&mut block[..]);
        entry.serialize_into(&mut cursor).unwrap();

        // Exact match
        assert_eq!(find_entry_in_block_with_hash(&block, name, h), Some(12345));

        // Mismatched hash
        assert_eq!(find_entry_in_block_with_hash(&block, name, h + 1), None);

        // Mismatched name
        assert_eq!(
            find_entry_in_block_with_hash(&block, "other.txt", hash_filename("other.txt")),
            None
        );

        // Legacy entry with hash == 0 should still match
        let mut legacy_block = [0u8; 128];
        let legacy_entry = DirectoryEntry {
            inode: 67890,
            hash: 0,
            name: "legacy.txt".to_string(),
        };
        let mut cursor2 = Cursor::new(&mut legacy_block[..]);
        legacy_entry.serialize_into(&mut cursor2).unwrap();

        assert_eq!(
            find_entry_in_block_with_hash(&legacy_block, "legacy.txt", hash_filename("legacy.txt")),
            Some(67890)
        );
    }

    /// Tiny deterministic xorshift PRNG so tests stay dependency-free and reproducible.
    fn xorshift(state: &mut u64) -> u64 {
        *state ^= *state << 13;
        *state ^= *state >> 7;
        *state ^= *state << 17;
        *state
    }

    #[test]
    fn test_property_mirrors_hash_filter_and_block_count() {
        let edge = [0u64, 1, 2, 4095, 4096, 4097, u64::MAX - 1, u64::MAX];
        for &a in &edge {
            check_dir_block_count(a, 0);
            check_dir_block_count(a, 7);
            for &b in &edge {
                check_hash_filter_soundness(42, a, b);
                check_hash_lookup_matches_plain(a, b, false);
                check_hash_lookup_matches_plain(a, b, true);
            }
        }
        let mut s = 0x9E37_79B9_7F4A_7C15u64;
        for _ in 0..20_000 {
            let (a, b) = (xorshift(&mut s), xorshift(&mut s));
            check_dir_block_count(a, b);
            check_hash_filter_soundness(b, a, if a & 1 == 0 { a } else { b });
            check_hash_lookup_matches_plain(a, b, a & 2 == 0);
        }
    }

    #[test]
    fn test_lookups_never_panic_on_random_corrupt_blocks() {
        let mut s = 0xDEAD_BEEF_CAFE_F00Du64;
        let mut block = [0u8; 4096];
        for round in 0..2_000 {
            for chunk in block.chunks_mut(8) {
                let v = xorshift(&mut s).to_le_bytes();
                chunk.copy_from_slice(&v[..chunk.len()]);
            }
            // Make some lengths small so scans traverse several records.
            if round % 2 == 0 {
                let mut off = 0;
                while off + 18 <= block.len() {
                    let len = (xorshift(&mut s) % 40) as u16 + 1;
                    block[off + 16..off + 18].copy_from_slice(&len.to_le_bytes());
                    off += 18 + len as usize;
                }
            }
            let _ = find_entry_in_block(&block, "ab");
            let _ = find_entry_in_block_with_hash(&block, "ab", xorshift(&mut s));
            assert!(find_insert_offset_in_block(&block) <= block.len());
        }
    }

    #[test]
    fn test_for_each_inode_in_block_matches_iterator_and_early_breaks() {
        let mut block = Vec::new();
        let expected_inodes = [7u64, 42, 999, 12345];
        for (i, &inode) in expected_inodes.iter().enumerate() {
            let entry = DirectoryEntry {
                inode,
                hash: hash_filename(&format!("entry_{i}")),
                name: format!("entry_{i}"),
            };
            entry.serialize_into(&mut block).unwrap();
        }
        block.resize(4096, 0);

        let via_iter: Vec<u64> = DirectoryIterator::new(&block)
            .map(|r| r.unwrap().inode)
            .collect();
        let mut via_zero_alloc = Vec::new();
        let brk = for_each_inode_in_block(&block, |ino| {
            via_zero_alloc.push(ino);
            std::ops::ControlFlow::<()>::Continue(())
        });
        assert_eq!(brk, None);
        assert_eq!(via_zero_alloc, expected_inodes);
        assert_eq!(via_zero_alloc, via_iter);

        // Early break stops immediately after matching inode.
        let mut seen = Vec::new();
        let found = for_each_inode_in_block(&block, |ino| {
            seen.push(ino);
            if ino == 42 {
                std::ops::ControlFlow::Break(ino)
            } else {
                std::ops::ControlFlow::Continue(())
            }
        });
        assert_eq!(found, Some(42));
        assert_eq!(seen, [7, 42]);

        // Oversized length terminates cleanly without panicking.
        let mut bad = [0u8; 64];
        bad[0..8].copy_from_slice(&5u64.to_le_bytes());
        bad[16..18].copy_from_slice(&((DirectoryEntry::MAX_FILENAME_LEN as u16) + 1).to_le_bytes());
        let mut bad_seen = 0usize;
        assert_eq!(
            for_each_inode_in_block(&bad, |_| {
                bad_seen += 1;
                std::ops::ControlFlow::<()>::Continue(())
            }),
            None
        );
        assert_eq!(bad_seen, 0);
    }
}

#[cfg(kani)]
mod kani_proofs {
    use super::*;

    /// Prove that find_entry_in_block strictly finds a serialized entry with matching name.
    #[kani::proof]
    #[kani::unwind(6)]
    fn proof_find_entry_in_block_soundness() {
        let inode: u64 = kani::any();
        let hash: u64 = kani::any();
        let name_len: u16 = 4;
        let name_bytes: [u8; 4] = [b't', b'e', b's', b't'];

        let mut block = [0u8; 64];
        block[0..8].copy_from_slice(&inode.to_le_bytes());
        block[8..16].copy_from_slice(&hash.to_le_bytes());
        block[16..18].copy_from_slice(&name_len.to_le_bytes());
        block[18..22].copy_from_slice(&name_bytes);
        // Sentinel 0 at 22..24
        block[22..24].copy_from_slice(&0u16.to_le_bytes());

        let res = find_entry_in_block(&block, "test");
        assert_eq!(res, Some(inode));
    }

    /// Prove that find_entry_in_block returns None on mismatched name.
    #[kani::proof]
    #[kani::unwind(6)]
    fn proof_find_entry_in_block_mismatch() {
        let inode: u64 = kani::any();
        let hash: u64 = kani::any();
        let name_len: u16 = 4;
        let name_bytes: [u8; 4] = [b't', b'e', b's', b't'];

        let mut block = [0u8; 64];
        block[0..8].copy_from_slice(&inode.to_le_bytes());
        block[8..16].copy_from_slice(&hash.to_le_bytes());
        block[16..18].copy_from_slice(&name_len.to_le_bytes());
        block[18..22].copy_from_slice(&name_bytes);
        block[22..24].copy_from_slice(&0u16.to_le_bytes());

        let res = find_entry_in_block(&block, "diff");
        assert_eq!(res, None);
    }

    /// Prove that find_insert_offset_in_block correctly identifies the offset following an entry.
    #[kani::proof]
    #[kani::unwind(3)]
    fn proof_find_insert_offset_in_block() {
        let mut block = [0u8; 64];
        let name_len: u16 = 4;
        block[16..18].copy_from_slice(&name_len.to_le_bytes());
        // Sentinel 0 at 18 + 4 = 22
        block[22..24].copy_from_slice(&0u16.to_le_bytes());

        let offset = find_insert_offset_in_block(&block);
        assert_eq!(offset, 22);
    }

    /// Prove that find_insert_offset_in_block never exceeds slice bounds.
    #[kani::proof]
    #[kani::unwind(3)]
    fn proof_find_insert_offset_bounds() {
        let block: [u8; 32] = kani::any();
        let offset = find_insert_offset_in_block(&block);
        assert!(offset <= block.len());
    }

    /// Memory safety on corrupt/adversarial on-disk data: neither lookup may panic or read
    /// out of bounds for ANY byte content (covers bogus `name_len` values pointing past the end).
    #[kani::proof]
    #[kani::unwind(6)]
    fn proof_lookups_never_panic_on_arbitrary_block() {
        let block: [u8; 40] = kani::any();
        let target_hash: u64 = kani::any();
        let _ = find_entry_in_block(&block, "ab");
        let _ = find_entry_in_block_with_hash(&block, "ab", target_hash);
    }

    /// The hash filter never introduces a false negative for correct or legacy (0) hashes.
    #[kani::proof]
    #[kani::unwind(4)]
    fn proof_hash_filter_soundness() {
        check_hash_filter_soundness(kani::any(), kani::any(), kani::any());
    }

    /// With matching hashes, the filtered lookup is observationally equal to the plain lookup.
    #[kani::proof]
    #[kani::unwind(4)]
    fn proof_hash_lookup_equivalent_to_plain() {
        check_hash_lookup_matches_plain(kani::any(), kani::any(), kani::any());
    }

    /// Directory sizing is legacy-compatible and an exact ceiling for every possible size.
    #[kani::proof]
    fn proof_dir_block_count() {
        check_dir_block_count(kani::any(), kani::any());
    }

    /// SipHash implementation is panic-free for empty, short and multi-chunk inputs.
    #[kani::proof]
    #[kani::unwind(9)]
    fn proof_hash_filename_panic_free() {
        let _ = hash_filename_bytes(&[]);
        let b4: [u8; 4] = kani::any();
        let _ = hash_filename_bytes(&b4);
        let b9: [u8; 9] = kani::any();
        let _ = hash_filename_bytes(&b9);
    }

    /// Proves `ParentIndex` fast-slot packing/matching, owner-checked deletion without clobbering
    /// slot-colliding sibling directories, fallback preservation, and epoch-gated stale-observation rejection.
    #[kani::proof]
    #[kani::unwind(6)]
    fn proof_parent_index_collision_and_stale_epoch_safety() {
        let child: u64 = kani::any();
        let parent: u64 = kani::any();
        assert_eq!(pack_parent_pair(0, parent), None);
        if child > 0 && child <= u32::MAX as u64 && parent <= u32::MAX as u64 {
            let packed = pack_parent_pair(child, parent).expect("32-bit ids must pack");
            assert_eq!(packed >> 32, child);
            assert_eq!(packed & 0xFFFF_FFFF, parent);
            assert_eq!(fast_slot_parent_if_match(packed, child), Some(parent));
            assert!(fast_slot_should_clear(packed, child));
            let other: u64 = kani::any();
            kani::assume(other != child);
            assert_eq!(fast_slot_parent_if_match(packed, other), None);
            assert!(!fast_slot_should_clear(packed, other));
        } else if child > u32::MAX as u64 || parent > u32::MAX as u64 {
            assert_eq!(pack_parent_pair(child, parent), None);
        }

        // State-machine model over pure scalars (`fast_slot` + two fallback slots + `epoch`).
        let c1: u64 = 1;
        let c2: u64 = 5; // collides with c1 in a power-of-two slot table (1 & 3 == 5 & 3)
        let p1: u64 = kani::any();
        let p2: u64 = kani::any();
        let new_p1: u64 = kani::any();
        let stale_p1: u64 = kani::any();
        kani::assume(p1 <= u32::MAX as u64 && p2 <= u32::MAX as u64 && new_p1 <= u32::MAX as u64);

        let mut fast_slot: u64 = 0;
        let mut map_p1: Option<u64> = None;
        let mut map_p2: Option<u64> = None;
        let mut epoch: u64 = 0;

        let lookup = |fast: u64, m1: Option<u64>, m2: Option<u64>, id: u64| -> u64 {
            if let Some(p) = fast_slot_parent_if_match(fast, id) {
                p
            } else if id == c1 {
                m1.unwrap_or(0)
            } else if id == c2 {
                m2.unwrap_or(0)
            } else {
                0
            }
        };

        // 1. Authoritative record c1 then c2 (c2 overwrites fast_slot).
        map_p1 = Some(p1);
        fast_slot = pack_parent_pair(c1, p1).unwrap();
        epoch = epoch.wrapping_add(1);

        map_p2 = Some(p2);
        fast_slot = pack_parent_pair(c2, p2).unwrap();
        epoch = epoch.wrapping_add(1);

        // Forgetting c1 must NOT clobber c2's fast_slot.
        map_p1 = None;
        if fast_slot_should_clear(fast_slot, c1) {
            fast_slot = 0;
        }
        epoch = epoch.wrapping_add(1);
        assert_eq!(lookup(fast_slot, map_p1, map_p2, c2), p2);
        assert_eq!(lookup(fast_slot, map_p1, map_p2, c1), 0);

        // Re-record c1, overwrite slot with c2, then forget c2: c1 still resolves via fallback.
        map_p1 = Some(p1);
        fast_slot = pack_parent_pair(c1, p1).unwrap();
        epoch = epoch.wrapping_add(1);
        map_p2 = Some(p2);
        fast_slot = pack_parent_pair(c2, p2).unwrap();
        epoch = epoch.wrapping_add(1);
        map_p2 = None;
        if fast_slot_should_clear(fast_slot, c2) {
            fast_slot = 0;
        }
        epoch = epoch.wrapping_add(1);
        assert_eq!(lookup(fast_slot, map_p1, map_p2, c1), p1);

        // 2. Stale observation captured before begin_mutation + record_authoritative/forget is rejected.
        let obs_epoch = epoch;
        epoch = epoch.wrapping_add(1); // begin_mutation
        map_p1 = Some(new_p1);
        fast_slot = pack_parent_pair(c1, new_p1).unwrap();
        epoch = epoch.wrapping_add(1);
        if should_commit_observed_epoch(epoch, obs_epoch) {
            map_p1 = Some(stale_p1);
            if let Some(p) = pack_parent_pair(c1, stale_p1) {
                fast_slot = p;
            }
        }
        assert_eq!(lookup(fast_slot, map_p1, map_p2, c1), new_p1);

        let obs_epoch2 = epoch;
        epoch = epoch.wrapping_add(1); // begin_mutation
        map_p1 = None;
        if fast_slot_should_clear(fast_slot, c1) {
            fast_slot = 0;
        }
        epoch = epoch.wrapping_add(1);
        if should_commit_observed_epoch(epoch, obs_epoch2) {
            map_p1 = Some(stale_p1);
            if let Some(p) = pack_parent_pair(c1, stale_p1) {
                fast_slot = p;
            }
        }
        assert_eq!(lookup(fast_slot, map_p1, map_p2, c1), 0);
    }

    /// Proves that `ODIR` directory-block trailer sealing isolates directory payload bytes from
    /// the `[len-8..len)` trailer, rejects all-zero blocks, cross-magic `OIND` trailers, and
    /// detects every single-bit flip across the entire block.
    #[kani::proof]
    #[kani::unwind(61)]
    fn proof_dir_block_trailer_isolation_and_bitflip() {
        let zeros = [0u8; 64];
        assert!(!verify_dir_block(&zeros));
        assert!(dir_block_payload_slice_raw(&zeros, true).is_none());

        let mut blk = [0u8; 64];
        let name = *b"file";
        let inode: u64 = 77;
        let hash: u64 = 0x1122_3344_5566_7788;
        blk[0..8].copy_from_slice(&inode.to_le_bytes());
        blk[8..16].copy_from_slice(&hash.to_le_bytes());
        blk[16..18].copy_from_slice(&4u16.to_le_bytes());
        blk[18..22].copy_from_slice(&name);
        seal_dir_block(&mut blk);

        let payload = dir_block_payload_slice_raw(&blk, true).expect("valid dir trailer");
        assert_eq!(payload.len(), 56);
        assert_eq!(find_entry_in_block_with_hash(payload, "file", hash), Some(inode));
        assert_eq!(find_insert_offset_in_block(payload), 22);
        assert!(!crate::inode::verify_indirect_block(&blk));

        let flip_byte: usize = kani::any();
        let flip_bit: u8 = kani::any();
        kani::assume(flip_byte < 64 && flip_bit < 8);
        let mut bad = blk;
        bad[flip_byte] ^= 1u8 << flip_bit;
        assert!(!verify_dir_block(&bad));
        assert!(dir_block_payload_slice_raw(&bad, true).is_none());
    }
}
