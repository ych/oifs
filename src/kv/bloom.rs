//! Compact double-hashed Bloom filter for OIFS KV SSTables.
//!
//! Uses a deterministic 128-bit hash split into two 64-bit lanes `(h1, h2)` with
//! `h2 |= 1` (ensuring `h2` is odd and coprime to powers of two). Serializes cleanly
//! into a bounds-checked byte slice so malformed SST metadata can never panic.

const BLOOM_HEADER_BYTES: usize = 8;
const MAX_BLOOM_BITS: usize = 64 * 1024 * 1024;
const MIN_BLOOM_BITS: usize = 64;
/// Maximum serialized byte length of an SST Bloom filter (`8 MiB + 8 B`).
pub(crate) const MAX_BLOOM_SERIALIZED_BYTES: usize = MAX_BLOOM_BITS / 8 + BLOOM_HEADER_BYTES;

/// Computes an independent `(h1, h2)` hash pair over `key` with `h2` forced odd.
#[inline]
pub(crate) fn bloom_hash_pair(key: &[u8]) -> (u64, u64) {
    let mut h1: u64 = 0xCBF2_9CE4_8422_2325 ^ (key.len() as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15);
    let mut h2: u64 = 0xD6E8_FEB8_6659_FD93 ^ (key.len() as u64).wrapping_mul(0xBF58_476D_1CE4_E5B9);

    let (chunks, rem) = key.as_chunks::<8>();
    for chunk in chunks {
        let w = u64::from_le_bytes(*chunk);
        h1 = (h1 ^ w).wrapping_mul(0x100_0000_01B3);
        h1 = h1.rotate_left(27).wrapping_add(0x9E37_79B9_7F4A_7C15);

        h2 = (h2 ^ w.wrapping_mul(0x94D0_49BB_1331_11EB)).rotate_left(31);
        h2 = h2.wrapping_mul(0xBF58_476D_1CE4_E5B9);
    }
    for &b in rem {
        h1 = (h1 ^ (b as u64)).wrapping_mul(0x100_0000_01B3);
        h2 = (h2.wrapping_mul(0x94D0_49BB_1331_11EB)) ^ (b as u64);
    }

    (splitmix64(h1), splitmix64(h2) | 1)
}

#[inline]
const fn splitmix64(mut x: u64) -> u64 {
    x = x.wrapping_add(0x9E37_79B9_7F4A_7C15);
    x = (x ^ (x >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    x = (x ^ (x >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    x ^ (x >> 31)
}

/// Compact double-hashed Bloom filter stored per SSTable.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct BloomFilter {
    num_bits: u32,
    num_probes: u8,
    bits: Vec<u8>,
}

impl BloomFilter {
    /// Returns a disabled/empty filter whose [`Self::may_contain`] always returns `true`.
    pub(crate) const fn empty() -> Self {
        Self {
            num_bits: 0,
            num_probes: 0,
            bits: Vec::new(),
        }
    }

    /// Builds a Bloom filter sized at `bits_per_key` for `count` keys.
    pub(crate) fn build<'a, I>(keys: I, count: usize, bits_per_key: usize) -> Self
    where
        I: Iterator<Item = &'a [u8]>,
    {
        if count == 0 || bits_per_key == 0 {
            return Self::empty();
        }
        let raw_bits = count
            .saturating_mul(bits_per_key)
            .clamp(MIN_BLOOM_BITS, MAX_BLOOM_BITS);
        let num_bytes = raw_bits.div_ceil(8);
        let num_bits = (num_bytes * 8) as u32;
        // k = ln(2) * (m / n) ≈ 0.693147 * bits_per_key
        let num_probes = ((bits_per_key as f64 * std::f64::consts::LN_2) as usize).clamp(1, 30) as u8;
        let mut bits = vec![0u8; num_bytes];

        let m = num_bits as u64;
        for key in keys {
            let (mut h1, h2) = bloom_hash_pair(key);
            for _ in 0..num_probes {
                let idx = (h1 % m) as usize;
                bits[idx >> 3] |= 1u8 << (idx & 7);
                h1 = h1.wrapping_add(h2);
            }
        }

        Self {
            num_bits,
            num_probes,
            bits,
        }
    }

    /// Returns `false` if `key` is definitely absent; `true` if it may be present.
    #[inline]
    pub(crate) fn may_contain(&self, key: &[u8]) -> bool {
        if self.num_bits == 0 || self.num_probes == 0 || self.bits.is_empty() {
            return true;
        }
        let m = self.num_bits as u64;
        if (self.bits.len() as u64) * 8 < m {
            return true;
        }
        let (mut h1, h2) = bloom_hash_pair(key);
        for _ in 0..self.num_probes {
            let idx = (h1 % m) as usize;
            if (self.bits[idx >> 3] & (1u8 << (idx & 7))) == 0 {
                return false;
            }
            h1 = h1.wrapping_add(h2);
        }
        true
    }

    /// Encodes `[num_bits: u32 LE][num_probes: u8][reserved: 3B][bits...]`.
    pub(crate) fn encode(&self, out: &mut Vec<u8>) {
        out.extend_from_slice(&self.num_bits.to_le_bytes());
        out.push(self.num_probes);
        out.extend_from_slice(&[0u8; 3]);
        out.extend_from_slice(&self.bits);
    }

    /// Decodes a serialized [`BloomFilter`] with strict bounds verification.
    pub(crate) fn decode(bytes: &[u8]) -> Result<Self, &'static str> {
        if bytes.len() < BLOOM_HEADER_BYTES {
            return Err("Bloom filter truncated header");
        }
        let num_bits = u32::from_le_bytes(bytes[0..4].try_into().unwrap());
        let num_probes = bytes[4];
        if num_bits == 0 {
            if bytes.len() != BLOOM_HEADER_BYTES {
                return Err("Empty Bloom filter has unexpected trailing bytes");
            }
            return Ok(Self::empty());
        }
        if (num_bits as usize) > MAX_BLOOM_BITS || num_probes == 0 || num_probes > 32 {
            return Err("Bloom filter parameters out of range");
        }
        let expected_bytes = (num_bits as usize).div_ceil(8);
        let payload = &bytes[BLOOM_HEADER_BYTES..];
        if payload.len() != expected_bytes {
            return Err("Bloom filter byte length mismatch");
        }
        Ok(Self {
            num_bits,
            num_probes,
            bits: payload.to_vec(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_bloom_no_false_negatives_and_low_fpr() {
        let keys: Vec<Vec<u8>> = (0..5_000u32)
            .map(|i| format!("user:account:{i:08}").into_bytes())
            .collect();
        let bf = BloomFilter::build(keys.iter().map(Vec::as_slice), keys.len(), 10);

        for k in &keys {
            assert!(bf.may_contain(k), "Bloom filter had false negative");
        }

        let mut fp = 0usize;
        let probe_total = 10_000u32;
        for i in 100_000..(100_000 + probe_total) {
            let k = format!("user:account:{i:08}").into_bytes();
            if bf.may_contain(&k) {
                fp += 1;
            }
        }
        assert!(
            fp < 200,
            "Expected false positive rate < 2% at 10 bits/key, got {fp}/{probe_total}"
        );

        let mut encoded = Vec::new();
        bf.encode(&mut encoded);
        let decoded = BloomFilter::decode(&encoded).unwrap();
        assert_eq!(decoded, bf);
    }

    #[test]
    fn test_bloom_decode_rejects_malformed_inputs() {
        assert!(BloomFilter::decode(&[]).is_err());
        assert!(BloomFilter::decode(&[0u8; 7]).is_err());
        // num_bits = 64, num_probes = 7, truncated payload
        let mut buf = Vec::new();
        buf.extend_from_slice(&64u32.to_le_bytes());
        buf.push(7);
        buf.extend_from_slice(&[0u8; 3]);
        buf.extend_from_slice(&[0u8; 7]); // needs 8
        assert!(BloomFilter::decode(&buf).is_err());

        // Empty filter is allowed and returns true for queries.
        let empty = BloomFilter::empty();
        let mut enc = Vec::new();
        empty.encode(&mut enc);
        let dec = BloomFilter::decode(&enc).unwrap();
        assert!(dec.may_contain(b"anything"));
    }
}

#[cfg(kani)]
mod kani_proofs {
    use super::*;

    #[kani::proof]
    fn verify_bloom_no_false_negatives() {
        let len1: usize = kani::any();
        let len2: usize = kani::any();
        kani::assume(len1 <= 16 && len2 <= 16);
        let mut b1 = [0u8; 16];
        let mut b2 = [0u8; 16];
        for i in 0..16 {
            b1[i] = kani::any();
            b2[i] = kani::any();
        }
        let k1 = &b1[..len1];
        let k2 = &b2[..len2];
        let bf = BloomFilter::build([k1, k2].into_iter(), 2, 10);
        assert!(bf.may_contain(k1));
        assert!(bf.may_contain(k2));
    }

    #[kani::proof]
    fn verify_bloom_decode_panic_free() {
        let len: usize = kani::any();
        kani::assume(len <= 32);
        let mut raw = [0u8; 32];
        for i in 0..32 {
            raw[i] = kani::any();
        }
        if let Ok(bf) = BloomFilter::decode(&raw[..len]) {
            let _ = bf.may_contain(b"test");
        }
    }
}
