//! Batch Write-Ahead Log (`KVWL` / `KVW2`) and atomic binary `MANIFEST`
//! (`OIFSKVM1` / `OIFSKVM2`) for OIFS KV.

use super::sst::{BLOB_REF_ENCODED_SIZE, BlobRef, MAX_KEY_BYTES, RecordKind};
use crate::journal::crc32c;

pub const WAL_MAGIC: [u8; 4] = *b"KVWL";
pub const WAL_MAGIC_V2: [u8; 4] = *b"KVW2";
pub const WAL_FRAME_HEADER_SIZE: usize = 16;
pub const WAL_V2_FRAME_HEADER_SIZE: usize = 24;

pub const MANIFEST_MAGIC: [u8; 8] = *b"OIFSKVM1";
pub const MANIFEST_VERSION: u32 = 1;
pub const MANIFEST_MAGIC_V2: [u8; 8] = *b"OIFSKVM2";
pub const MANIFEST_VERSION_V2: u32 = 2;
pub const MAX_KV_LEVELS: usize = 7;
const MANIFEST_HEADER_SIZE: usize = 48;
const MANIFEST_V2_HEADER_SIZE: usize = 52;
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

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct OwnedWalRecord {
    pub(crate) seq_no: u64,
    pub(crate) op: OwnedWalOp,
}

fn validate_wal_ops_len(ops: &[WalOp<'_>]) -> Result<(u32, usize), &'static str> {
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
    Ok((op_count, payload_len))
}

fn write_wal_ops_payload(ops: &[WalOp<'_>], out: &mut Vec<u8>) {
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
}

/// Encodes one or more KV mutations into a legacy CRC32C-checksummed `KVWL` frame.
#[allow(dead_code)]
pub(crate) fn encode_wal_frame(ops: &[WalOp<'_>]) -> Result<Vec<u8>, &'static str> {
    let (op_count, payload_len) = validate_wal_ops_len(ops)?;
    let payload_len_u32 = u32::try_from(payload_len).map_err(|_| "WAL frame exceeds u32 max")?;

    let mut out = Vec::with_capacity(WAL_FRAME_HEADER_SIZE + payload_len);
    out.extend_from_slice(&0u32.to_le_bytes()); // CRC placeholder [0..4]
    out.extend_from_slice(&WAL_MAGIC);
    out.extend_from_slice(&payload_len_u32.to_le_bytes());
    out.extend_from_slice(&op_count.to_le_bytes());
    write_wal_ops_payload(ops, &mut out);

    let crc = crc32c(&out[4..]);
    out[0..4].copy_from_slice(&crc.to_le_bytes());
    Ok(out)
}

/// Encodes one or more KV mutations with an explicit MVCC `seq_no` into a
/// CRC32C-checksummed `KVW2` frame.
pub(crate) fn encode_wal_frame_with_seq(
    seq_no: u64,
    ops: &[WalOp<'_>],
) -> Result<Vec<u8>, &'static str> {
    let (op_count, payload_len) = validate_wal_ops_len(ops)?;
    let payload_len_u32 = u32::try_from(payload_len).map_err(|_| "WAL frame exceeds u32 max")?;

    let mut out = Vec::with_capacity(WAL_V2_FRAME_HEADER_SIZE + payload_len);
    out.extend_from_slice(&0u32.to_le_bytes()); // CRC placeholder [0..4]
    out.extend_from_slice(&WAL_MAGIC_V2);
    out.extend_from_slice(&payload_len_u32.to_le_bytes());
    out.extend_from_slice(&op_count.to_le_bytes());
    out.extend_from_slice(&seq_no.to_le_bytes());
    write_wal_ops_payload(ops, &mut out);

    let crc = crc32c(&out[4..]);
    out[0..4].copy_from_slice(&crc.to_le_bytes());
    Ok(out)
}

fn validate_wal_ops_payload(payload: &[u8], op_count: usize) -> bool {
    let mut p = 0usize;
    for _ in 0..op_count {
        if p + 7 > payload.len() {
            return false;
        }
        let kind = payload[p];
        let klen = u16::from_le_bytes([payload[p + 1], payload[p + 2]]) as usize;
        let vlen = u32::from_le_bytes(payload[p + 3..p + 7].try_into().unwrap()) as usize;
        p += 7;
        if klen > MAX_KEY_BYTES {
            return false;
        }
        let Some(val_end) = p.checked_add(klen).and_then(|x| x.checked_add(vlen)) else {
            return false;
        };
        if val_end > payload.len() {
            return false;
        }
        let val = &payload[p + klen..val_end];
        p = val_end;
        match kind {
            0 => {}
            1 => {
                if BlobRef::decode(val).is_none() {
                    return false;
                }
            }
            2 => {
                if vlen != 0 {
                    return false;
                }
            }
            _ => return false,
        }
    }
    p == payload.len()
}

fn parse_wal_frame_header(
    bytes: &[u8],
    cur: usize,
    verify_crc: bool,
) -> Option<(u64, usize, usize, usize)> {
    if cur + WAL_FRAME_HEADER_SIZE > bytes.len() {
        return None;
    }
    let stored_crc = u32::from_le_bytes(bytes[cur..cur + 4].try_into().unwrap());
    let magic = &bytes[cur + 4..cur + 8];
    let (header_len, seq_no) = if magic == WAL_MAGIC {
        (WAL_FRAME_HEADER_SIZE, 0u64)
    } else if magic == WAL_MAGIC_V2 {
        if cur + WAL_V2_FRAME_HEADER_SIZE > bytes.len() {
            return None;
        }
        let seq = u64::from_le_bytes(bytes[cur + 16..cur + 24].try_into().unwrap());
        (WAL_V2_FRAME_HEADER_SIZE, seq)
    } else {
        return None;
    };

    let payload_len = u32::from_le_bytes(bytes[cur + 8..cur + 12].try_into().unwrap()) as usize;
    let op_count = u32::from_le_bytes(bytes[cur + 12..cur + 16].try_into().unwrap()) as usize;
    let frame_end = cur
        .checked_add(header_len)
        .and_then(|x| x.checked_add(payload_len))?;
    if frame_end > bytes.len() {
        return None;
    }
    if verify_crc && crc32c(&bytes[cur + 4..frame_end]) != stored_crc {
        return None;
    }
    let payload = &bytes[cur + header_len..frame_end];
    if !validate_wal_ops_payload(payload, op_count) {
        return None;
    }
    Some((seq_no, header_len, frame_end, op_count))
}

#[allow(dead_code)]
fn validate_wal_stream_bounds(bytes: &[u8], verify_crc: bool) -> usize {
    let mut cur = 0usize;
    while let Some((_, _, frame_end, _)) = parse_wal_frame_header(bytes, cur, verify_crc) {
        cur = frame_end;
    }
    cur
}

fn decode_wal_ops_payload(payload: &[u8], op_count: usize) -> Option<Vec<OwnedWalOp>> {
    if !validate_wal_ops_payload(payload, op_count) {
        return None;
    }
    let mut frame_ops = Vec::with_capacity(op_count.min(4096));
    let mut p = 0usize;
    for _ in 0..op_count {
        let kind = payload[p];
        let klen = u16::from_le_bytes([payload[p + 1], payload[p + 2]]) as usize;
        let vlen = u32::from_le_bytes(payload[p + 3..p + 7].try_into().unwrap()) as usize;
        p += 7;
        let val_end = p + klen + vlen;
        let key = payload[p..p + klen].to_vec();
        let val = &payload[p + klen..val_end];
        p = val_end;
        match kind {
            0 => frame_ops.push(OwnedWalOp::Inline {
                key,
                value: val.to_vec(),
            }),
            1 => {
                let blob = BlobRef::decode(val)?;
                frame_ops.push(OwnedWalOp::BlobRef { key, blob });
            }
            2 => frame_ops.push(OwnedWalOp::Tombstone { key }),
            _ => return None,
        }
    }
    Some(frame_ops)
}

/// Replays valid committed `KVWL` and `KVW2` frames sequentially, stopping cleanly
/// at any trailing torn or CRC-invalid frame and returning `(records, valid_byte_len)`.
/// Legacy `KVWL` frames decode with `seq_no = 0`.
pub(crate) fn decode_wal_stream_records(bytes: &[u8]) -> (Vec<OwnedWalRecord>, usize) {
    let mut records = Vec::new();
    let mut cur = 0usize;

    while let Some((seq_no, header_len, frame_end, op_count)) =
        parse_wal_frame_header(bytes, cur, true)
    {
        let payload = &bytes[cur + header_len..frame_end];
        let Some(frame_ops) = decode_wal_ops_payload(payload, op_count) else {
            break;
        };
        for op in frame_ops {
            records.push(OwnedWalRecord { seq_no, op });
        }
        cur = frame_end;
    }

    (records, cur)
}

/// Replays valid committed `KVWL` and `KVW2` frames and returns `(ops, valid_byte_len)`.
#[allow(dead_code)]
pub(crate) fn decode_wal_stream(bytes: &[u8]) -> (Vec<OwnedWalOp>, usize) {
    let (records, valid) = decode_wal_stream_records(bytes);
    (records.into_iter().map(|r| r.op).collect(), valid)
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
    pub(crate) last_seq: u64,
    pub(crate) levels: Vec<Vec<ManifestSstEntry>>,
}

impl Manifest {
    pub(crate) fn initial(max_levels: usize) -> Self {
        let n = max_levels.clamp(2, MAX_KV_LEVELS);
        Self {
            next_sst_id: 1,
            next_blob_id: 1,
            active_wal_id: 1,
            last_seq: 0,
            levels: vec![Vec::new(); n],
        }
    }

    pub(crate) fn ensure_levels(&mut self, max_levels: usize) {
        let target = max_levels.clamp(2, MAX_KV_LEVELS);
        if self.levels.len() < target {
            self.levels.resize_with(target, Vec::new);
        }
    }

    pub(crate) fn level(&self, lvl: usize) -> &[ManifestSstEntry] {
        self.levels.get(lvl).map(Vec::as_slice).unwrap_or(&[])
    }

    pub(crate) fn all_entries(&self) -> impl Iterator<Item = &ManifestSstEntry> {
        self.levels.iter().flat_map(|v| v.iter())
    }

    /// Encodes as `OIFSKVM2` multi-level MANIFEST (v2) with `last_seq` and up to 7 levels.
    pub(crate) fn encode(&self) -> Vec<u8> {
        let num_levels = self.levels.len().clamp(2, MAX_KV_LEVELS);
        let total_entries: usize = self.levels.iter().take(num_levels).map(Vec::len).sum();
        let total =
            MANIFEST_V2_HEADER_SIZE + num_levels * 4 + total_entries * MANIFEST_ENTRY_SIZE;
        let mut out = Vec::with_capacity(total);
        out.extend_from_slice(&0u32.to_le_bytes()); // crc placeholder [0..4]
        out.extend_from_slice(&MANIFEST_MAGIC_V2);
        out.extend_from_slice(&MANIFEST_VERSION_V2.to_le_bytes());
        out.extend_from_slice(&self.next_sst_id.to_le_bytes());
        out.extend_from_slice(&self.next_blob_id.to_le_bytes());
        out.extend_from_slice(&self.active_wal_id.to_le_bytes());
        out.extend_from_slice(&self.last_seq.to_le_bytes());
        out.extend_from_slice(&(num_levels as u32).to_le_bytes());

        for lvl in 0..num_levels {
            let count = self.levels.get(lvl).map(Vec::len).unwrap_or(0) as u32;
            out.extend_from_slice(&count.to_le_bytes());
        }
        for lvl in 0..num_levels {
            if let Some(entries) = self.levels.get(lvl) {
                for e in entries {
                    out.extend_from_slice(&e.sst_id.to_le_bytes());
                    out.extend_from_slice(&e.inode_id.to_le_bytes());
                    out.extend_from_slice(&e.file_size.to_le_bytes());
                }
            }
        }

        let crc = crc32c(&out[4..]);
        out[0..4].copy_from_slice(&crc.to_le_bytes());
        out
    }

    /// Encodes as legacy `OIFSKVM1` (L0 + L1) for backward compatibility tests.
    #[allow(dead_code)]
    pub(crate) fn encode_v1(&self) -> Vec<u8> {
        let l0 = self.level(0);
        let l1 = self.level(1);
        let total = MANIFEST_HEADER_SIZE + (l0.len() + l1.len()) * MANIFEST_ENTRY_SIZE;
        let mut out = Vec::with_capacity(total);
        out.extend_from_slice(&0u32.to_le_bytes()); // crc placeholder
        out.extend_from_slice(&MANIFEST_MAGIC);
        out.extend_from_slice(&MANIFEST_VERSION.to_le_bytes());
        out.extend_from_slice(&self.next_sst_id.to_le_bytes());
        out.extend_from_slice(&self.next_blob_id.to_le_bytes());
        out.extend_from_slice(&self.active_wal_id.to_le_bytes());
        out.extend_from_slice(&(l0.len() as u32).to_le_bytes());
        out.extend_from_slice(&(l1.len() as u32).to_le_bytes());

        for e in l0.iter().chain(l1.iter()) {
            out.extend_from_slice(&e.sst_id.to_le_bytes());
            out.extend_from_slice(&e.inode_id.to_le_bytes());
            out.extend_from_slice(&e.file_size.to_le_bytes());
        }

        let crc = crc32c(&out[4..]);
        out[0..4].copy_from_slice(&crc.to_le_bytes());
        out
    }

    pub(crate) fn decode(bytes: &[u8]) -> Result<Self, &'static str> {
        let (num_levels, entries_start, last_seq, counts) =
            validate_manifest_frame(bytes, true)?;
        let next_sst_id = u64::from_le_bytes(bytes[16..24].try_into().unwrap());
        let next_blob_id = u64::from_le_bytes(bytes[24..32].try_into().unwrap());
        let active_wal_id = u64::from_le_bytes(bytes[32..40].try_into().unwrap());

        let mut cur = entries_start;
        let mut levels = Vec::with_capacity(num_levels);
        for &cnt in counts.iter().take(num_levels) {
            levels.push(decode_manifest_entries(bytes, &mut cur, cnt));
        }
        Ok(Self {
            next_sst_id,
            next_blob_id,
            active_wal_id,
            last_seq,
            levels,
        })
    }
}

fn validate_manifest_frame(
    bytes: &[u8],
    verify_crc: bool,
) -> Result<(usize, usize, u64, [usize; MAX_KV_LEVELS]), &'static str> {
    if bytes.len() < MANIFEST_HEADER_SIZE {
        return Err("Manifest shorter than 48-byte header");
    }
    let stored_crc = u32::from_le_bytes(bytes[0..4].try_into().unwrap());
    if verify_crc && crc32c(&bytes[4..]) != stored_crc {
        return Err("Corrupt KV MANIFEST CRC32C");
    }
    let magic = &bytes[4..12];
    let version = u32::from_le_bytes(bytes[12..16].try_into().unwrap());
    let mut counts = [0usize; MAX_KV_LEVELS];

    if magic == MANIFEST_MAGIC {
        if version != MANIFEST_VERSION {
            return Err("Unsupported KV MANIFEST v1 version");
        }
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
        counts[0] = l0_count;
        counts[1] = l1_count;
        return Ok((2, MANIFEST_HEADER_SIZE, 0, counts));
    }

    if magic == MANIFEST_MAGIC_V2 {
        if bytes.len() < MANIFEST_V2_HEADER_SIZE {
            return Err("Manifest v2 shorter than 52-byte header");
        }
        if version != MANIFEST_VERSION_V2 {
            return Err("Unsupported KV MANIFEST v2 version");
        }
        let last_seq = u64::from_le_bytes(bytes[40..48].try_into().unwrap());
        let num_levels = u32::from_le_bytes(bytes[48..52].try_into().unwrap()) as usize;
        if !(2..=MAX_KV_LEVELS).contains(&num_levels) {
            return Err("Invalid KV MANIFEST v2 level count");
        }
        let counts_end = MANIFEST_V2_HEADER_SIZE
            .checked_add(num_levels * 4)
            .ok_or("MANIFEST v2 counts overflow")?;
        if bytes.len() < counts_end {
            return Err("Manifest v2 truncated level counts");
        }
        let mut total_entries = 0usize;
        for (lvl, slot) in counts.iter_mut().enumerate().take(num_levels) {
            let off = MANIFEST_V2_HEADER_SIZE + lvl * 4;
            let cnt = u32::from_le_bytes(bytes[off..off + 4].try_into().unwrap()) as usize;
            total_entries = total_entries
                .checked_add(cnt)
                .ok_or("MANIFEST v2 entry count overflow")?;
            *slot = cnt;
        }
        let expected_len = total_entries
            .checked_mul(MANIFEST_ENTRY_SIZE)
            .and_then(|x| x.checked_add(counts_end))
            .ok_or("MANIFEST v2 byte length overflow")?;
        if expected_len != bytes.len() {
            return Err("MANIFEST v2 byte length mismatch");
        }
        return Ok((num_levels, counts_end, last_seq, counts));
    }

    Err("Invalid KV MANIFEST magic")
}

fn decode_manifest_entries(
    bytes: &[u8],
    cur: &mut usize,
    n: usize,
) -> Vec<ManifestSstEntry> {
    let mut v = Vec::with_capacity(n);
    for _ in 0..n {
        let sst_id = u64::from_le_bytes(bytes[*cur..*cur + 8].try_into().unwrap());
        let inode_id = u64::from_le_bytes(bytes[*cur + 8..*cur + 16].try_into().unwrap());
        let file_size = u64::from_le_bytes(bytes[*cur + 16..*cur + 24].try_into().unwrap());
        *cur += MANIFEST_ENTRY_SIZE;
        v.push(ManifestSstEntry {
            sst_id,
            inode_id,
            file_size,
        });
    }
    v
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
    fn test_wal_v2_with_seq_and_mixed_stream() {
        let f_v1 = encode_wal_frame(&[WalOp::Inline {
            key: b"legacy",
            value: b"val0",
        }])
        .unwrap();
        let f_v2 = encode_wal_frame_with_seq(
            42,
            &[
                WalOp::Inline {
                    key: b"k1",
                    value: b"v1",
                },
                WalOp::Tombstone { key: b"k2" },
            ],
        )
        .unwrap();
        let mut stream = Vec::new();
        stream.extend_from_slice(&f_v1);
        stream.extend_from_slice(&f_v2);
        // Append partial torn KVW2 header
        stream.extend_from_slice(&f_v2[..20]);

        let (records, valid) = decode_wal_stream_records(&stream);
        assert_eq!(valid, f_v1.len() + f_v2.len());
        assert_eq!(records.len(), 3);
        assert_eq!(records[0].seq_no, 0);
        assert_eq!(records[1].seq_no, 42);
        assert_eq!(records[2].seq_no, 42);
    }

    #[test]
    fn test_manifest_roundtrip_and_corruption_rejection() {
        let m = Manifest {
            next_sst_id: 12,
            next_blob_id: 99,
            active_wal_id: 5,
            last_seq: 1024,
            levels: vec![
                vec![ManifestSstEntry {
                    sst_id: 10,
                    inode_id: 20,
                    file_size: 4096 + 128,
                }],
                vec![ManifestSstEntry {
                    sst_id: 3,
                    inode_id: 7,
                    file_size: 16384 + 256,
                }],
                vec![ManifestSstEntry {
                    sst_id: 1,
                    inode_id: 4,
                    file_size: 8192 + 64,
                }],
            ],
        };
        let mut bytes = m.encode();
        assert_eq!(Manifest::decode(&bytes).unwrap(), m);

        bytes[20] ^= 0x01;
        assert!(Manifest::decode(&bytes).is_err());

        // Legacy V1 MANIFEST must decode cleanly into 2 levels with last_seq = 0.
        let v1_bytes = m.encode_v1();
        let v1_decoded = Manifest::decode(&v1_bytes).unwrap();
        assert_eq!(v1_decoded.last_seq, 0);
        assert_eq!(v1_decoded.levels.len(), 2);
        assert_eq!(v1_decoded.level(0), m.level(0));
        assert_eq!(v1_decoded.level(1), m.level(1));
    }
}

#[cfg(kani)]
mod kani_proofs {
    use super::*;

    #[kani::proof]
    #[kani::unwind(9)]
    fn verify_wal_and_manifest_decode_panic_free() {
        let wlen: usize = kani::any();
        kani::assume(wlen <= 32);
        let wbuf: [u8; 32] = kani::any();
        let valid = validate_wal_stream_bounds(&wbuf[..wlen], false);
        assert!(valid <= wlen);

        let mlen: usize = kani::any();
        kani::assume(mlen <= 64);
        let mbuf: [u8; 64] = kani::any();
        let _ = validate_manifest_frame(&mbuf[..mlen], false);
    }
}
