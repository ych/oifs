//! Batch Write-Ahead Log (`KVWL`) and atomic binary `MANIFEST` (`OIFSKVM1`) for OIFS KV.

use super::sst::{BLOB_REF_ENCODED_SIZE, BlobRef, MAX_KEY_BYTES, RecordKind};
use crate::journal::crc32c;

pub const WAL_MAGIC: [u8; 4] = *b"KVWL";
pub const WAL_FRAME_HEADER_SIZE: usize = 16;

pub const MANIFEST_MAGIC: [u8; 8] = *b"OIFSKVM1";
pub const MANIFEST_VERSION: u32 = 1;
const MANIFEST_HEADER_SIZE: usize = 48;
const MANIFEST_ENTRY_SIZE: usize = 24;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum WalOp<'a> {
    Inline { key: &'a [u8], value: &'a [u8] },
    BlobRef { key: &'a [u8], blob: BlobRef },
    Tombstone { key: &'a [u8] },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum OwnedWalOp {
    Inline { key: Vec<u8>, value: Vec<u8> },
    BlobRef { key: Vec<u8>, blob: BlobRef },
    Tombstone { key: Vec<u8> },
}

/// Encodes one or more KV mutations into a single CRC32C-checksummed `KVWL` frame.
pub(crate) fn encode_wal_frame(ops: &[WalOp<'_>]) -> Result<Vec<u8>, &'static str> {
    let op_count = u32::try_from(ops.len()).map_err(|_| "WAL frame op count overflow")?;
    let mut payload_len: usize = 0;
    for op in ops {
        let (klen, vlen) = match op {
            WalOp::Inline { key, value } => (key.len(), value.len()),
            WalOp::BlobRef { key, .. } => (key.len(), BLOB_REF_ENCODED_SIZE),
            WalOp::Tombstone { key } => (key.len(), 0),
        };
        if klen > MAX_KEY_BYTES {
            return Err("KV key exceeds MAX_KEY_BYTES");
        }
        payload_len = payload_len
            .checked_add(7)
            .and_then(|s| s.checked_add(klen))
            .and_then(|s| s.checked_add(vlen))
            .ok_or("WAL frame size overflow")?;
    }
    let payload_len_u32 = u32::try_from(payload_len).map_err(|_| "WAL frame exceeds u32 max")?;

    let mut out = Vec::with_capacity(WAL_FRAME_HEADER_SIZE + payload_len);
    out.extend_from_slice(&0u32.to_le_bytes()); // CRC placeholder [0..4]
    out.extend_from_slice(&WAL_MAGIC);
    out.extend_from_slice(&payload_len_u32.to_le_bytes());
    out.extend_from_slice(&op_count.to_le_bytes());

    for op in ops {
        match op {
            WalOp::Inline { key, value } => {
                out.push(RecordKind::Inline as u8);
                out.extend_from_slice(&(key.len() as u16).to_le_bytes());
                out.extend_from_slice(&(value.len() as u32).to_le_bytes());
                out.extend_from_slice(key);
                out.extend_from_slice(value);
            }
            WalOp::BlobRef { key, blob } => {
                out.push(RecordKind::BlobRef as u8);
                out.extend_from_slice(&(key.len() as u16).to_le_bytes());
                out.extend_from_slice(&(BLOB_REF_ENCODED_SIZE as u32).to_le_bytes());
                out.extend_from_slice(key);
                out.extend_from_slice(&blob.encode());
            }
            WalOp::Tombstone { key } => {
                out.push(RecordKind::Tombstone as u8);
                out.extend_from_slice(&(key.len() as u16).to_le_bytes());
                out.extend_from_slice(&0u32.to_le_bytes());
                out.extend_from_slice(key);
            }
        }
    }

    let crc = crc32c(&out[4..]);
    out[0..4].copy_from_slice(&crc.to_le_bytes());
    Ok(out)
}

/// Replays valid committed `KVWL` frames sequentially, stopping cleanly at any
/// trailing torn or CRC-invalid frame and returning `(ops, valid_byte_len)`.
pub(crate) fn decode_wal_stream(bytes: &[u8]) -> (Vec<OwnedWalOp>, usize) {
    let mut ops = Vec::new();
    let mut cur = 0usize;

    while cur + WAL_FRAME_HEADER_SIZE <= bytes.len() {
        let stored_crc = u32::from_le_bytes(bytes[cur..cur + 4].try_into().unwrap());
        if bytes[cur + 4..cur + 8] != WAL_MAGIC {
            break;
        }
        let payload_len = u32::from_le_bytes(bytes[cur + 8..cur + 12].try_into().unwrap()) as usize;
        let op_count = u32::from_le_bytes(bytes[cur + 12..cur + 16].try_into().unwrap()) as usize;
        let Some(frame_end) = cur
            .checked_add(WAL_FRAME_HEADER_SIZE)
            .and_then(|x| x.checked_add(payload_len))
        else {
            break;
        };
        if frame_end > bytes.len() {
            break;
        }
        if crc32c(&bytes[cur + 4..frame_end]) != stored_crc {
            break;
        }

        let payload = &bytes[cur + WAL_FRAME_HEADER_SIZE..frame_end];
        let mut frame_ops = Vec::with_capacity(op_count.min(4096));
        let mut p = 0usize;
        let mut ok = true;
        for _ in 0..op_count {
            if p + 7 > payload.len() {
                ok = false;
                break;
            }
            let kind = payload[p];
            let klen = u16::from_le_bytes([payload[p + 1], payload[p + 2]]) as usize;
            let vlen = u32::from_le_bytes(payload[p + 3..p + 7].try_into().unwrap()) as usize;
            p += 7;
            if klen > MAX_KEY_BYTES {
                ok = false;
                break;
            }
            let Some(val_end) = p.checked_add(klen).and_then(|x| x.checked_add(vlen)) else {
                ok = false;
                break;
            };
            if val_end > payload.len() {
                ok = false;
                break;
            }
            let key = payload[p..p + klen].to_vec();
            let val = &payload[p + klen..val_end];
            p = val_end;
            match kind {
                0 => frame_ops.push(OwnedWalOp::Inline {
                    key,
                    value: val.to_vec(),
                }),
                1 => {
                    let Some(blob) = BlobRef::decode(val) else {
                        ok = false;
                        break;
                    };
                    frame_ops.push(OwnedWalOp::BlobRef { key, blob });
                }
                2 => {
                    if vlen != 0 {
                        ok = false;
                        break;
                    }
                    frame_ops.push(OwnedWalOp::Tombstone { key });
                }
                _ => {
                    ok = false;
                    break;
                }
            }
        }
        if !ok || p != payload.len() {
            break;
        }
        ops.extend(frame_ops);
        cur = frame_end;
    }

    (ops, cur)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ManifestSstEntry {
    pub(crate) sst_id: u64,
    pub(crate) inode_id: u64,
    pub(crate) file_size: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Manifest {
    pub(crate) next_sst_id: u64,
    pub(crate) next_blob_id: u64,
    pub(crate) active_wal_id: u64,
    pub(crate) l0: Vec<ManifestSstEntry>,
    pub(crate) l1: Vec<ManifestSstEntry>,
}

impl Manifest {
    pub(crate) fn initial() -> Self {
        Self {
            next_sst_id: 1,
            next_blob_id: 1,
            active_wal_id: 1,
            l0: Vec::new(),
            l1: Vec::new(),
        }
    }

    pub(crate) fn encode(&self) -> Vec<u8> {
        let total = MANIFEST_HEADER_SIZE + (self.l0.len() + self.l1.len()) * MANIFEST_ENTRY_SIZE;
        let mut out = Vec::with_capacity(total);
        out.extend_from_slice(&0u32.to_le_bytes()); // crc placeholder
        out.extend_from_slice(&MANIFEST_MAGIC);
        out.extend_from_slice(&MANIFEST_VERSION.to_le_bytes());
        out.extend_from_slice(&self.next_sst_id.to_le_bytes());
        out.extend_from_slice(&self.next_blob_id.to_le_bytes());
        out.extend_from_slice(&self.active_wal_id.to_le_bytes());
        out.extend_from_slice(&(self.l0.len() as u32).to_le_bytes());
        out.extend_from_slice(&(self.l1.len() as u32).to_le_bytes());

        for e in self.l0.iter().chain(self.l1.iter()) {
            out.extend_from_slice(&e.sst_id.to_le_bytes());
            out.extend_from_slice(&e.inode_id.to_le_bytes());
            out.extend_from_slice(&e.file_size.to_le_bytes());
        }

        let crc = crc32c(&out[4..]);
        out[0..4].copy_from_slice(&crc.to_le_bytes());
        out
    }

    pub(crate) fn decode(bytes: &[u8]) -> Result<Self, &'static str> {
        if bytes.len() < MANIFEST_HEADER_SIZE {
            return Err("Manifest shorter than 48-byte header");
        }
        let stored_crc = u32::from_le_bytes(bytes[0..4].try_into().unwrap());
        if crc32c(&bytes[4..]) != stored_crc {
            return Err("Corrupt KV MANIFEST CRC32C");
        }
        if bytes[4..12] != MANIFEST_MAGIC {
            return Err("Invalid KV MANIFEST magic");
        }
        let version = u32::from_le_bytes(bytes[12..16].try_into().unwrap());
        if version != MANIFEST_VERSION {
            return Err("Unsupported KV MANIFEST version");
        }
        let next_sst_id = u64::from_le_bytes(bytes[16..24].try_into().unwrap());
        let next_blob_id = u64::from_le_bytes(bytes[24..32].try_into().unwrap());
        let active_wal_id = u64::from_le_bytes(bytes[32..40].try_into().unwrap());
        let l0_count = u32::from_le_bytes(bytes[40..44].try_into().unwrap()) as usize;
        let l1_count = u32::from_le_bytes(bytes[44..48].try_into().unwrap()) as usize;

        let total_entries = l0_count
            .checked_add(l1_count)
            .ok_or("MANIFEST SST count overflow")?;
        let expected_len = total_entries
            .checked_mul(MANIFEST_ENTRY_SIZE)
            .and_then(|x| x.checked_add(MANIFEST_HEADER_SIZE))
            .ok_or("MANIFEST byte length overflow")?;
        if expected_len != bytes.len() {
            return Err("MANIFEST byte length mismatch");
        }

        let mut cur = MANIFEST_HEADER_SIZE;
        let mut decode_entries = |n: usize| -> Vec<ManifestSstEntry> {
            let mut v = Vec::with_capacity(n);
            for _ in 0..n {
                let sst_id = u64::from_le_bytes(bytes[cur..cur + 8].try_into().unwrap());
                let inode_id = u64::from_le_bytes(bytes[cur + 8..cur + 16].try_into().unwrap());
                let file_size = u64::from_le_bytes(bytes[cur + 16..cur + 24].try_into().unwrap());
                cur += MANIFEST_ENTRY_SIZE;
                v.push(ManifestSstEntry {
                    sst_id,
                    inode_id,
                    file_size,
                });
            }
            v
        };
        let l0 = decode_entries(l0_count);
        let l1 = decode_entries(l1_count);

        Ok(Self {
            next_sst_id,
            next_blob_id,
            active_wal_id,
            l0,
            l1,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_wal_roundtrip_and_torn_frame_recovery() {
        let f1 = encode_wal_frame(&[
            WalOp::Inline {
                key: b"k1",
                value: b"v1",
            },
            WalOp::BlobRef {
                key: b"k2",
                blob: BlobRef {
                    blob_id: 9,
                    blob_inode_id: 77,
                    value_len: 16_384,
                },
            },
        ])
        .unwrap();
        let f2 = encode_wal_frame(&[WalOp::Tombstone { key: b"k1" }]).unwrap();

        let mut stream = Vec::new();
        stream.extend_from_slice(&f1);
        stream.extend_from_slice(&f2);
        // Append partial torn third frame
        stream.extend_from_slice(&f1[..f1.len() - 3]);

        let (ops, valid_len) = decode_wal_stream(&stream);
        assert_eq!(valid_len, f1.len() + f2.len());
        assert_eq!(ops.len(), 3);
        assert_eq!(
            ops[0],
            OwnedWalOp::Inline {
                key: b"k1".to_vec(),
                value: b"v1".to_vec()
            }
        );
        assert_eq!(
            ops[2],
            OwnedWalOp::Tombstone {
                key: b"k1".to_vec()
            }
        );

        // Corrupting a byte inside frame 2 preserves frame 1 only
        let mut corrupt = Vec::new();
        corrupt.extend_from_slice(&f1);
        corrupt.extend_from_slice(&f2);
        let last = corrupt.len() - 1;
        corrupt[last] ^= 0x55;
        let (ops2, valid_len2) = decode_wal_stream(&corrupt);
        assert_eq!(valid_len2, f1.len());
        assert_eq!(ops2.len(), 2);
    }

    #[test]
    fn test_manifest_roundtrip_and_corruption_rejection() {
        let m = Manifest {
            next_sst_id: 12,
            next_blob_id: 99,
            active_wal_id: 5,
            l0: vec![ManifestSstEntry {
                sst_id: 10,
                inode_id: 20,
                file_size: 4096 + 128,
            }],
            l1: vec![ManifestSstEntry {
                sst_id: 3,
                inode_id: 7,
                file_size: 16384 + 256,
            }],
        };
        let mut bytes = m.encode();
        assert_eq!(Manifest::decode(&bytes).unwrap(), m);

        bytes[20] ^= 0x01;
        assert!(Manifest::decode(&bytes).is_err());
    }
}

#[cfg(kani)]
mod kani_proofs {
    use super::*;

    #[kani::proof]
    fn verify_wal_and_manifest_decode_panic_free() {
        let len: usize = kani::any();
        kani::assume(len <= 64);
        let mut buf = [0u8; 64];
        for i in 0..64 {
            buf[i] = kani::any();
        }
        let (ops, valid) = decode_wal_stream(&buf[..len]);
        assert!(valid <= len);
        let _ = ops.len();
        let _ = Manifest::decode(&buf[..len]);
    }
}
