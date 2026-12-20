//! POSIX Extended Attributes (`xattr`) per-inode block codec (`OXAT` / `OXAE`).
//!
//! Each inode with one or more extended attributes points [`crate::inode::Inode::xattr_block`]
//! to a single 4 KiB data block:
//! - **Plaintext (`OXAT`)**: 16-byte header (`magic[4] + version[2] + count[2] +
//!   payload_len[4] + crc32c[4]`) followed by sorted TLV `(key, value)` entries.
//! - **Encrypted (`OXAE`)**: 32-byte header (`magic[4] + version[2] +
//!   ciphertext_len[2] + nonce[24]`) followed by AEAD ciphertext (bound to
//!   `xattr_aad_stack(inode_id)`) enclosing the same TLV payload.

use crate::BLOCK_SIZE;
use crate::allocator::AllocatorError;
use crate::disk::DiskManagerError;
use crate::encryption::{
    EncryptionKey, decrypt_data_for_scheme, encrypt_data_for_scheme, xattr_aad_stack,
};
use chacha20poly1305::aead::{OsRng, rand_core::RngCore};
use std::collections::BTreeMap;
use std::io;

/// Fail with `AlreadyExists` if the attribute already exists.
pub const XATTR_CREATE: u32 = 1;
/// Fail with `NotFound` if the attribute does not already exist.
pub const XATTR_REPLACE: u32 = 2;

/// Maximum UTF-8 byte length of an extended attribute name (Linux `XATTR_NAME_MAX`).
pub const XATTR_NAME_MAX: usize = 255;
/// Hard bound on distinct extended attribute entries per inode block.
pub const XATTR_MAX_ENTRIES: usize = 128;

/// 4-byte magic identifying a plaintext extended-attribute block (`"OXAT"`).
pub const XATTR_MAGIC_PLAIN: [u8; 4] = *b"OXAT";
/// 4-byte magic identifying an AEAD-encrypted extended-attribute block (`"OXAE"`).
pub const XATTR_MAGIC_ENCRYPTED: [u8; 4] = *b"OXAE";
/// Wire format version for `OXAT` / `OXAE`.
pub const XATTR_VERSION: u16 = 1;

/// Byte length of the plaintext `OXAT` block header.
pub const XATTR_PLAIN_HEADER_LEN: usize = 16;
/// Byte length of the encrypted `OXAE` block header (before AEAD ciphertext + 16B tag).
pub const XATTR_ENC_HEADER_LEN: usize = 32;
/// Maximum TLV payload bytes in a plaintext `OXAT` block.
pub const XATTR_MAX_PLAIN_PAYLOAD: usize = BLOCK_SIZE - XATTR_PLAIN_HEADER_LEN;
/// Maximum AEAD ciphertext bytes (including 16B tag) in an `OXAE` block.
pub const XATTR_MAX_CIPHERTEXT: usize = BLOCK_SIZE - XATTR_ENC_HEADER_LEN;
/// Maximum TLV payload bytes in an encrypted `OXAE` block.
pub const XATTR_MAX_ENCRYPTED_PAYLOAD: usize = XATTR_MAX_CIPHERTEXT - 16;

/// Validates an extended attribute name (non-empty UTF-8, `<= 255` bytes, no NUL).
pub fn validate_xattr_name(name: &str) -> io::Result<()> {
    if name.is_empty() || name.len() > XATTR_NAME_MAX || name.contains('\0') {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Invalid extended attribute name",
        ));
    }
    Ok(())
}

/// Validates canonical `set_xattr` flags (`0`, `XATTR_CREATE`, or `XATTR_REPLACE`).
#[inline]
pub fn validate_xattr_flags(flags: u32) -> io::Result<()> {
    if flags & !(XATTR_CREATE | XATTR_REPLACE) != 0
        || (flags & (XATTR_CREATE | XATTR_REPLACE)) == (XATTR_CREATE | XATTR_REPLACE)
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Invalid xattr flags",
        ));
    }
    Ok(())
}

#[inline]
fn invalid_xattr_data(msg: &str) -> DiskManagerError {
    DiskManagerError::Io(io::Error::new(io::ErrorKind::InvalidData, msg))
}

/// Validates `set` request semantics (flags, CREATE/REPLACE vs. existence, entry-count
/// headroom, payload bound) without touching the entry container. Kept container-free
/// so formal proofs reason over plain scalars instead of `BTreeMap` heap models.
pub(crate) fn check_set_request(
    exists: bool,
    entries_len: usize,
    value_len: usize,
    flags: u32,
) -> Result<(), DiskManagerError> {
    validate_xattr_flags(flags).map_err(DiskManagerError::Io)?;
    if (flags & XATTR_CREATE) != 0 && exists {
        return Err(DiskManagerError::Io(io::Error::new(
            io::ErrorKind::AlreadyExists,
            "Extended attribute already exists",
        )));
    }
    if (flags & XATTR_REPLACE) != 0 && !exists {
        return Err(DiskManagerError::Io(io::Error::new(
            io::ErrorKind::NotFound,
            "Extended attribute does not exist",
        )));
    }
    if !exists && entries_len >= XATTR_MAX_ENTRIES {
        return Err(DiskManagerError::Allocator(AllocatorError::NoSpace));
    }
    if value_len > XATTR_MAX_PLAIN_PAYLOAD {
        return Err(DiskManagerError::Allocator(AllocatorError::NoSpace));
    }
    Ok(())
}

/// Borrowed `(key, value)` view of one parsed TLV entry.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct TlvEntryView<'a> {
    pub key: &'a str,
    pub value: &'a [u8],
}

/// Parses and validates a bounded TLV buffer into borrowed views, rejecting
/// truncation, invalid UTF-8, invalid names, duplicate keys, or trailing
/// unconsumed bytes, without building any owned containers.
pub(crate) fn parse_tlv_entries(bytes: &[u8]) -> Result<Vec<TlvEntryView<'_>>, DiskManagerError> {
    if bytes.len() < 2 {
        return Err(invalid_xattr_data("Truncated xattr TLV count"));
    }
    let count = u16::from_le_bytes([bytes[0], bytes[1]]) as usize;
    if count > XATTR_MAX_ENTRIES {
        return Err(invalid_xattr_data("xattr entry count exceeds limit"));
    }
    let mut pos = 2usize;
    let mut out = Vec::new();
    for _ in 0..count {
        let hdr_end = pos
            .checked_add(4)
            .ok_or_else(|| invalid_xattr_data("xattr TLV overflow"))?;
        if hdr_end > bytes.len() {
            return Err(invalid_xattr_data("Truncated xattr entry header"));
        }
        let klen = u16::from_le_bytes([bytes[pos], bytes[pos + 1]]) as usize;
        let vlen = u16::from_le_bytes([bytes[pos + 2], bytes[pos + 3]]) as usize;
        pos = hdr_end;

        let key_end = pos
            .checked_add(klen)
            .ok_or_else(|| invalid_xattr_data("xattr key length overflow"))?;
        let val_end = key_end
            .checked_add(vlen)
            .ok_or_else(|| invalid_xattr_data("xattr value length overflow"))?;
        if val_end > bytes.len() {
            return Err(invalid_xattr_data("Truncated xattr entry payload"));
        }

        let key = std::str::from_utf8(&bytes[pos..key_end])
            .map_err(|_| invalid_xattr_data("Invalid UTF-8 xattr key"))?;
        validate_xattr_name(key).map_err(|_| invalid_xattr_data("Invalid xattr key in block"))?;
        if out.iter().any(|e: &TlvEntryView<'_>| e.key == key) {
            return Err(invalid_xattr_data("Duplicate xattr key in block"));
        }
        out.push(TlvEntryView {
            key,
            value: &bytes[key_end..val_end],
        });
        pos = val_end;
    }
    if pos != bytes.len() {
        return Err(invalid_xattr_data("Trailing garbage in xattr TLV payload"));
    }
    Ok(out)
}

/// Validates plaintext `OXAT` block header fields (`magic`, `version`, `payload_len`)
/// without allocating or touching the full 4 KiB block buffer.
pub(crate) fn validate_plain_xattr_header(
    magic: [u8; 4],
    version: u16,
    payload_len: u32,
) -> Result<usize, DiskManagerError> {
    if magic != XATTR_MAGIC_PLAIN {
        return Err(invalid_xattr_data("Invalid plaintext xattr block magic"));
    }
    if version != XATTR_VERSION {
        return Err(invalid_xattr_data("Unsupported xattr block version"));
    }
    let payload_len = payload_len as usize;
    if payload_len > XATTR_MAX_PLAIN_PAYLOAD {
        return Err(invalid_xattr_data("Plaintext xattr payload exceeds block"));
    }
    Ok(payload_len)
}

#[inline]
fn plain_xattr_crc32c(block: &[u8; BLOCK_SIZE], payload_len: usize) -> u32 {
    let mut crc_input = [0u8; BLOCK_SIZE - 4];
    crc_input[..12].copy_from_slice(&block[..12]);
    crc_input[12..12 + payload_len]
        .copy_from_slice(&block[XATTR_PLAIN_HEADER_LEN..XATTR_PLAIN_HEADER_LEN + payload_len]);
    crate::journal::crc32c(&crc_input[..12 + payload_len])
}

/// In-memory view of one inode's extended attributes stored in lexicographic key order.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct XattrBlock {
    pub entries: BTreeMap<String, Vec<u8>>,
}

impl XattrBlock {
    pub fn new() -> Self {
        Self::default()
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    #[inline]
    pub fn get(&self, name: &str) -> Option<&[u8]> {
        self.entries.get(name).map(Vec::as_slice)
    }

    pub fn list_names(&self) -> Vec<String> {
        self.entries.keys().cloned().collect()
    }

    /// Encodes a `\0`-delimited list matching POSIX `listxattr(2)` wire payloads.
    pub fn encode_nul_list(&self) -> Vec<u8> {
        let cap: usize = self.entries.keys().map(|k| k.len() + 1).sum();
        let mut out = Vec::with_capacity(cap);
        for k in self.entries.keys() {
            out.extend_from_slice(k.as_bytes());
            out.push(0);
        }
        out
    }

    /// Inserts or replaces `name`, enforcing `XATTR_CREATE` / `XATTR_REPLACE` and limits.
    pub fn set(&mut self, name: &str, value: &[u8], flags: u32) -> Result<(), DiskManagerError> {
        validate_xattr_name(name).map_err(DiskManagerError::Io)?;
        let exists = self.entries.contains_key(name);
        check_set_request(exists, self.entries.len(), value.len(), flags)?;
        self.entries.insert(name.to_string(), value.to_vec());
        Ok(())
    }

    #[inline]
    pub fn remove(&mut self, name: &str) -> Result<bool, DiskManagerError> {
        validate_xattr_name(name).map_err(DiskManagerError::Io)?;
        Ok(self.entries.remove(name).is_some())
    }

    /// Encodes all entries into `[count: u16][k_len: u16][v_len: u16][k][v]...` TLV format.
    pub fn encode_entries_tlv(&self) -> Result<Vec<u8>, DiskManagerError> {
        let count = u16::try_from(self.entries.len())
            .map_err(|_| DiskManagerError::Allocator(AllocatorError::NoSpace))?;
        let total = self.entries.iter().try_fold(2usize, |acc, (k, v)| {
            acc.checked_add(4)
                .and_then(|x| x.checked_add(k.len()))
                .and_then(|x| x.checked_add(v.len()))
        });
        let Some(total_len) = total else {
            return Err(DiskManagerError::Allocator(AllocatorError::NoSpace));
        };
        if total_len > XATTR_MAX_PLAIN_PAYLOAD {
            return Err(DiskManagerError::Allocator(AllocatorError::NoSpace));
        }

        let mut buf = Vec::with_capacity(total_len);
        buf.extend_from_slice(&count.to_le_bytes());
        for (k, v) in &self.entries {
            let klen = u16::try_from(k.len())
                .map_err(|_| DiskManagerError::Allocator(AllocatorError::NoSpace))?;
            let vlen = u16::try_from(v.len())
                .map_err(|_| DiskManagerError::Allocator(AllocatorError::NoSpace))?;
            buf.extend_from_slice(&klen.to_le_bytes());
            buf.extend_from_slice(&vlen.to_le_bytes());
            buf.extend_from_slice(k.as_bytes());
            buf.extend_from_slice(v);
        }
        Ok(buf)
    }

    /// Decodes a bounded TLV buffer, rejecting truncation, invalid UTF-8, duplicate keys,
    /// invalid names, or trailing unconsumed bytes.
    pub fn decode_entries_tlv(bytes: &[u8]) -> Result<Self, DiskManagerError> {
        let views = parse_tlv_entries(bytes)?;
        let mut entries = BTreeMap::new();
        for view in views {
            // `parse_tlv_entries` already rejected duplicate keys.
            debug_assert!(entries.insert(view.key.to_string(), view.value.to_vec()).is_none());
        }
        Ok(Self { entries })
    }

    /// Serializes into a 4 KiB plaintext `OXAT` block with CRC32C checksum and zeroed tail.
    pub fn encode_plain_block(&self) -> Result<[u8; BLOCK_SIZE], DiskManagerError> {
        let tlv = self.encode_entries_tlv()?;
        if tlv.len() > XATTR_MAX_PLAIN_PAYLOAD {
            return Err(DiskManagerError::Allocator(AllocatorError::NoSpace));
        }
        let mut block = [0u8; BLOCK_SIZE];
        block[0..4].copy_from_slice(&XATTR_MAGIC_PLAIN);
        block[4..6].copy_from_slice(&XATTR_VERSION.to_le_bytes());
        block[6..8].copy_from_slice(&(self.entries.len() as u16).to_le_bytes());
        block[8..12].copy_from_slice(&(tlv.len() as u32).to_le_bytes());
        block[XATTR_PLAIN_HEADER_LEN..XATTR_PLAIN_HEADER_LEN + tlv.len()].copy_from_slice(&tlv);
        let crc = plain_xattr_crc32c(&block, tlv.len());
        block[12..16].copy_from_slice(&crc.to_le_bytes());
        Ok(block)
    }

    /// Decodes and checksum-verifies a 4 KiB plaintext `OXAT` block.
    pub fn decode_plain_block(block: &[u8; BLOCK_SIZE]) -> Result<Self, DiskManagerError> {
        let payload_len = validate_plain_xattr_header(
            [block[0], block[1], block[2], block[3]],
            u16::from_le_bytes([block[4], block[5]]),
            u32::from_le_bytes([block[8], block[9], block[10], block[11]]),
        )?;
        let hdr_count = u16::from_le_bytes([block[6], block[7]]) as usize;
        let expected_crc = u32::from_le_bytes([block[12], block[13], block[14], block[15]]);
        let actual_crc = plain_xattr_crc32c(block, payload_len);
        if expected_crc != actual_crc {
            return Err(invalid_xattr_data("Plaintext xattr CRC32C mismatch"));
        }
        let decoded = Self::decode_entries_tlv(
            &block[XATTR_PLAIN_HEADER_LEN..XATTR_PLAIN_HEADER_LEN + payload_len],
        )?;
        if decoded.entries.len() != hdr_count {
            return Err(invalid_xattr_data("xattr header count mismatch"));
        }
        Ok(decoded)
    }

    /// Serializes into a 4 KiB encrypted `OXAE` block bound to `inode_id`.
    pub fn encode_encrypted_block(
        &self,
        key: &EncryptionKey,
        scheme: u8,
        inode_id: u64,
    ) -> Result<[u8; BLOCK_SIZE], DiskManagerError> {
        let tlv = self.encode_entries_tlv()?;
        if tlv.len() > XATTR_MAX_ENCRYPTED_PAYLOAD {
            return Err(DiskManagerError::Allocator(AllocatorError::NoSpace));
        }
        let mut nonce = [0u8; 24];
        OsRng.fill_bytes(&mut nonce);
        let aad = xattr_aad_stack(inode_id);
        let ct = encrypt_data_for_scheme(&tlv, key, &nonce, &aad, scheme)
            .map_err(DiskManagerError::Encryption)?;
        if ct.len() > XATTR_MAX_CIPHERTEXT {
            return Err(DiskManagerError::Allocator(AllocatorError::NoSpace));
        }

        let mut block = [0u8; BLOCK_SIZE];
        block[0..4].copy_from_slice(&XATTR_MAGIC_ENCRYPTED);
        block[4..6].copy_from_slice(&XATTR_VERSION.to_le_bytes());
        block[6..8].copy_from_slice(&(ct.len() as u16).to_le_bytes());
        block[8..32].copy_from_slice(&nonce);
        block[XATTR_ENC_HEADER_LEN..XATTR_ENC_HEADER_LEN + ct.len()].copy_from_slice(&ct);
        Ok(block)
    }

    /// Authenticates and decrypts a 4 KiB encrypted `OXAE` block, explicitly rejecting
    /// plaintext `OXAT` blocks or wrong-inode ciphertext transplants with `DecryptionFailed`.
    pub fn decode_encrypted_block(
        block: &[u8; BLOCK_SIZE],
        key: &EncryptionKey,
        scheme: u8,
        inode_id: u64,
    ) -> Result<Self, DiskManagerError> {
        if block[0..4] != XATTR_MAGIC_ENCRYPTED {
            return Err(DiskManagerError::DecryptionFailed);
        }
        let version = u16::from_le_bytes([block[4], block[5]]);
        if version != XATTR_VERSION {
            return Err(DiskManagerError::DecryptionFailed);
        }
        let ct_len = u16::from_le_bytes([block[6], block[7]]) as usize;
        if !(16..=XATTR_MAX_CIPHERTEXT).contains(&ct_len) {
            return Err(DiskManagerError::DecryptionFailed);
        }
        let mut nonce = [0u8; 24];
        nonce.copy_from_slice(&block[8..32]);
        let aad = xattr_aad_stack(inode_id);
        let pt = decrypt_data_for_scheme(
            &block[XATTR_ENC_HEADER_LEN..XATTR_ENC_HEADER_LEN + ct_len],
            key,
            &nonce,
            &aad,
            scheme,
        )
        .map_err(|_| DiskManagerError::DecryptionFailed)?;
        Self::decode_entries_tlv(&pt)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::encryption::ENCRYPTION_SCHEME_AES256_GCM_V3;

    #[test]
    fn test_xattr_plain_and_encrypted_roundtrip_and_security() {
        let mut xb = XattrBlock::new();
        xb.set("user.alpha", b"hello", 0).unwrap();
        xb.set("user.beta", b"", XATTR_CREATE).unwrap();
        assert!(xb.set("user.alpha", b"dup", XATTR_CREATE).is_err());
        assert!(xb.set("user.missing", b"x", XATTR_REPLACE).is_err());
        xb.set("user.alpha", b"updated", XATTR_REPLACE).unwrap();

        let plain_blk = xb.encode_plain_block().unwrap();
        let decoded_plain = XattrBlock::decode_plain_block(&plain_blk).unwrap();
        assert_eq!(decoded_plain, xb);

        // Bitflip in plain block must fail CRC check.
        let mut flipped = plain_blk;
        flipped[XATTR_PLAIN_HEADER_LEN + 4] ^= 0x01;
        assert!(XattrBlock::decode_plain_block(&flipped).is_err());

        // Encrypted block must bind inode_id and reject plaintext `OXAT` blocks.
        let key = EncryptionKey::from_bytes([0x5A; 32]);
        let enc_blk = xb
            .encode_encrypted_block(&key, ENCRYPTION_SCHEME_AES256_GCM_V3, 42)
            .unwrap();
        assert_eq!(
            XattrBlock::decode_encrypted_block(&enc_blk, &key, ENCRYPTION_SCHEME_AES256_GCM_V3, 42)
                .unwrap(),
            xb
        );
        assert!(matches!(
            XattrBlock::decode_encrypted_block(
                &enc_blk,
                &key,
                ENCRYPTION_SCHEME_AES256_GCM_V3,
                43
            ),
            Err(DiskManagerError::DecryptionFailed)
        ));
        assert!(matches!(
            XattrBlock::decode_encrypted_block(
                &plain_blk,
                &key,
                ENCRYPTION_SCHEME_AES256_GCM_V3,
                42
            ),
            Err(DiskManagerError::DecryptionFailed)
        ));
    }
}

#[cfg(kani)]
mod kani_proofs {
    use super::*;

    /// Prove that `validate_plain_xattr_header` enforces magic, version, and
    /// `payload_len <= XATTR_MAX_PLAIN_PAYLOAD` over symbolic header scalars
    /// without allocating 4 KiB buffers or heap containers.
    #[kani::proof]
    #[kani::unwind(6)]
    fn proof_xattr_plain_payload_len_bound_check() {
        let magic: [u8; 4] = kani::any();
        let version: u16 = kani::any();
        let payload_len: u32 = kani::any();

        let expected_ok = magic == XATTR_MAGIC_PLAIN
            && version == XATTR_VERSION
            && (payload_len as usize) <= XATTR_MAX_PLAIN_PAYLOAD;

        let res = validate_plain_xattr_header(magic, version, payload_len);
        assert_eq!(res.is_ok(), expected_ok);
        if let Ok(len) = res {
            assert_eq!(len, payload_len as usize);
            assert!(XATTR_PLAIN_HEADER_LEN + len <= BLOCK_SIZE);
        }
    }

    /// Prove the container-free set-request semantics (flags, CREATE/REPLACE
    /// vs. existence, entry-count headroom, payload bound) without touching
    /// any heap containers. This replaces the original BTreeMap-based proof
    /// that caused CBMC memory exhaustion.
    #[kani::proof]
    #[kani::unwind(4)]
    fn proof_xattr_set_request_semantics() {
        let exists = kani::any();
        let entries_len: usize = kani::any();
        kani::assume(entries_len <= XATTR_MAX_ENTRIES);
        let value_len: usize = kani::any();
        kani::assume(value_len <= XATTR_MAX_PLAIN_PAYLOAD + 1);
        let flags: u32 = kani::any();

        let create_bit = (flags & XATTR_CREATE) != 0;
        let replace_bit = (flags & XATTR_REPLACE) != 0;
        let unknown_bits = flags & !(XATTR_CREATE | XATTR_REPLACE) != 0;

        // Acceptance is exactly: valid flags, coherent CREATE/REPLACE vs. existence,
        // entry-count headroom for new entries, and in-bound payload size.
        let expected_ok = !unknown_bits
            && !(create_bit && replace_bit)
            && !(create_bit && exists)
            && !(replace_bit && !exists)
            && (exists || entries_len < XATTR_MAX_ENTRIES)
            && value_len <= XATTR_MAX_PLAIN_PAYLOAD;

        let res = check_set_request(exists, entries_len, value_len, flags);
        assert_eq!(res.is_ok(), expected_ok);
        // Every rejection must carry one of the four canonical error kinds.
        if let Err(err) = res {
            let canonical = match &err {
                DiskManagerError::Io(e) => matches!(
                    e.kind(),
                    io::ErrorKind::InvalidInput | io::ErrorKind::AlreadyExists | io::ErrorKind::NotFound
                ),
                DiskManagerError::Allocator(AllocatorError::NoSpace) => true,
                _ => false,
            };
            assert!(canonical, "non-canonical xattr set rejection: {err:?}");
            if replace_bit && !exists && !unknown_bits && !(create_bit && replace_bit) {
                assert!(matches!(
                    &err,
                    DiskManagerError::Io(e) if e.kind() == io::ErrorKind::NotFound
                ));
            }
        }
    }
}
