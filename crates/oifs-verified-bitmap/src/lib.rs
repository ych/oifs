//! Unbounded Verus formal verification of OIFS's core bitmap free-bit and
//! contiguous-range scanners (`#![no_std]`).
//!
//! Used directly by `oifs::bitmap::BitmapRef` so there is zero Spec-Code Drift
//! between the verified implementation and production code.
//!
//! Every function here is proven by induction for **arbitrary slice lengths**
//! (`data.len() <= usize::MAX / 8`) with **zero** `assume`, `admit`, or
//! `#[verifier::external_body]`.
//!
//! Run via: `./scripts/verus_check.sh`

#![no_std]

#[cfg(verus_keep_ghost)]
use vstd::prelude::*;
#[cfg(not(verus_keep_ghost))]
use verus_builtin_macros::verus;

verus! {

/// Mathematical definition of whether bit `idx` is set in byte sequence `data`.
pub open spec fn bit_is_set(data: Seq<u8>, idx: int) -> bool {
    let byte_idx = idx / 8;
    let bit_idx = idx % 8;
    0 <= byte_idx < data.len() && ((data[byte_idx] >> (bit_idx as u8)) & 1u8) != 0
}

/// True iff every bit in `[lo, hi)` is set (`1`).
pub open spec fn all_set_in(data: Seq<u8>, lo: int, hi: int) -> bool {
    forall|k: int| lo <= k < hi ==> bit_is_set(data, k)
}

/// True iff every bit in `[lo, hi)` is clear (`0`).
pub open spec fn all_free_in(data: Seq<u8>, lo: int, hi: int) -> bool {
    forall|k: int| lo <= k < hi ==> !bit_is_set(data, k)
}

/// True iff at least one bit in `[lo, hi)` is set (`1`).
pub open spec fn has_set_bit_in(data: Seq<u8>, lo: int, hi: int) -> bool {
    exists|k: int| lo <= k < hi && bit_is_set(data, k)
}

/// Reconstruct a little-endian `u64` from 8 bytes of `data` starting at `byte_off`.
pub open spec fn word_le_at(data: Seq<u8>, byte_off: int) -> u64 {
    (data[byte_off] as u64)
        | ((data[byte_off + 1] as u64) << 8u64)
        | ((data[byte_off + 2] as u64) << 16u64)
        | ((data[byte_off + 3] as u64) << 24u64)
        | ((data[byte_off + 4] as u64) << 32u64)
        | ((data[byte_off + 5] as u64) << 40u64)
        | ((data[byte_off + 6] as u64) << 48u64)
        | ((data[byte_off + 7] as u64) << 56u64)
}

/// Exact bit equivalence between byte-array indexing and the packed LE `u64` word.
proof fn lemma_le_word_bit(
    b0: u8, b1: u8, b2: u8, b3: u8, b4: u8, b5: u8, b6: u8, b7: u8, bit: u64
)
    requires
        bit < 64,
    ensures
        ({
            let w: u64 = (b0 as u64)
                | ((b1 as u64) << 8u64)
                | ((b2 as u64) << 16u64)
                | ((b3 as u64) << 24u64)
                | ((b4 as u64) << 32u64)
                | ((b5 as u64) << 40u64)
                | ((b6 as u64) << 48u64)
                | ((b7 as u64) << 56u64);
            let byte_sel = if bit < 8 { b0 }
                else if bit < 16 { b1 }
                else if bit < 24 { b2 }
                else if bit < 32 { b3 }
                else if bit < 40 { b4 }
                else if bit < 48 { b5 }
                else if bit < 56 { b6 }
                else { b7 };
            let sub = (bit % 8) as u8;
            (((w >> bit) & 1u64) != 0) == (((byte_sel >> sub) & 1u8) != 0)
        }),
{
    assert({
        let w: u64 = (b0 as u64)
            | ((b1 as u64) << 8u64)
            | ((b2 as u64) << 16u64)
            | ((b3 as u64) << 24u64)
            | ((b4 as u64) << 32u64)
            | ((b5 as u64) << 40u64)
            | ((b6 as u64) << 48u64)
            | ((b7 as u64) << 56u64);
        let byte_sel = if bit < 8 { b0 }
            else if bit < 16 { b1 }
            else if bit < 24 { b2 }
            else if bit < 32 { b3 }
            else if bit < 40 { b4 }
            else if bit < 48 { b5 }
            else if bit < 56 { b6 }
            else { b7 };
        let sub = (bit % 8) as u8;
        (((w >> bit) & 1u64) != 0) == (((byte_sel >> sub) & 1u8) != 0)
    }) by (bit_vector)
        requires bit < 64;
}

/// Connects `word_le_at(data, chunk_idx * 8)` bit `bit` directly to `bit_is_set`.
proof fn lemma_word_le_at_bit(data: Seq<u8>, chunk_idx: int, bit: int)
    requires
        0 <= chunk_idx,
        chunk_idx * 8 + 8 <= data.len(),
        0 <= bit < 64,
    ensures
        (((word_le_at(data, chunk_idx * 8) >> (bit as u64)) & 1u64) != 0)
            == bit_is_set(data, chunk_idx * 64 + bit),
{
    let off = chunk_idx * 8;
    lemma_le_word_bit(
        data[off], data[off + 1], data[off + 2], data[off + 3],
        data[off + 4], data[off + 5], data[off + 6], data[off + 7],
        bit as u64,
    );
}

/// Matches `((byte & (1u8 << bit_idx)) != 0)` with `bit_is_set`.
proof fn lemma_byte_mask_eq_shift(byte: u8, bit_idx: u8)
    requires
        bit_idx < 8,
    ensures
        ((byte & (1u8 << bit_idx)) != 0) == (((byte >> bit_idx) & 1u8) != 0),
{
    assert(((byte & (1u8 << bit_idx)) != 0) == (((byte >> bit_idx) & 1u8) != 0))
        by (bit_vector)
        requires bit_idx < 8;
}

proof fn lemma_low_mask_u64(raw: u64, lo: u64, b: u64)
    requires
        lo < 64,
        b < 64,
    ensures
        ({
            let mask: u64 = sub(1u64 << lo, 1u64);
            let masked: u64 = raw | mask;
            ((masked >> b) & 1u64) == (if b < lo { 1u64 } else { (raw >> b) & 1u64 })
        }),
{
    assert({
        let mask: u64 = sub(1u64 << lo, 1u64);
        let masked: u64 = raw | mask;
        ((masked >> b) & 1u64) == (if b < lo { 1u64 } else { (raw >> b) & 1u64 })
    }) by (bit_vector)
        requires lo < 64 && b < 64;
}

proof fn lemma_low_mask_u8(raw: u8, lo: u8, b: u8)
    requires
        lo < 8,
        b < 8,
    ensures
        ({
            let mask: u8 = sub(1u8 << lo, 1u8);
            let masked: u8 = raw | mask;
            ((masked >> b) & 1u8) == (if b < lo { 1u8 } else { (raw >> b) & 1u8 })
        }),
{
    assert({
        let mask: u8 = sub(1u8 << lo, 1u8);
        let masked: u8 = raw | mask;
        ((masked >> b) & 1u8) == (if b < lo { 1u8 } else { (raw >> b) & 1u8 })
    }) by (bit_vector)
        requires lo < 8 && b < 8;
}

proof fn lemma_range_mask_u64(raw: u64, lo: u64, hi: u64, b: u64)
    requires
        lo < 64,
        1 <= hi <= 64,
        b < 64,
    ensures
        ({
            let low_clear: u64 = !sub(1u64 << lo, 1u64);
            let high_keep: u64 = if hi == 64 { u64::MAX } else { sub(1u64 << hi, 1u64) };
            let masked: u64 = raw & low_clear & high_keep;
            (((masked >> b) & 1u64) != 0) == (lo <= b && b < hi && ((raw >> b) & 1u64) != 0)
        }),
{
    assert({
        let low_clear: u64 = !sub(1u64 << lo, 1u64);
        let high_keep: u64 = if hi == 64 { 0xffff_ffff_ffff_ffffu64 } else { sub(1u64 << hi, 1u64) };
        let masked: u64 = raw & low_clear & high_keep;
        (((masked >> b) & 1u64) != 0) == (lo <= b && b < hi && ((raw >> b) & 1u64) != 0)
    }) by (bit_vector)
        requires lo < 64 && 1 <= hi && hi <= 64 && b < 64;
}

proof fn lemma_range_mask_u8(raw: u8, lo: u8, hi: u8, b: u8)
    requires
        lo < 8,
        1 <= hi <= 8,
        b < 8,
    ensures
        ({
            let low_clear: u8 = !sub(1u8 << lo, 1u8);
            let high_keep: u8 = if hi == 8 { u8::MAX } else { sub(1u8 << hi, 1u8) };
            let masked: u8 = raw & low_clear & high_keep;
            (((masked >> b) & 1u8) != 0) == (lo <= b && b < hi && ((raw >> b) & 1u8) != 0)
        }),
{
    assert({
        let low_clear: u8 = !sub(1u8 << lo, 1u8);
        let high_keep: u8 = if hi == 8 { 0xffu8 } else { sub(1u8 << hi, 1u8) };
        let masked: u8 = raw & low_clear & high_keep;
        (((masked >> b) & 1u8) != 0) == (lo <= b && b < hi && ((raw >> b) & 1u8) != 0)
    }) by (bit_vector)
        requires lo < 8 && 1 <= hi && hi <= 8 && b < 8;
}

proof fn lemma_all_bits_one_u64(w: u64)
    ensures
        (w == u64::MAX) == (forall|b: u64| b < 64 ==> #[trigger] ((w >> b) & 1u64) == 1u64),
{
    if w == u64::MAX {
        assert(forall|b: u64| b < 64 ==> #[trigger] ((w >> b) & 1u64) == 1u64) by (bit_vector)
            requires w == 0xffff_ffff_ffff_ffffu64;
    } else {
        assert(exists|b: u64| b < 64 && #[trigger] ((w >> b) & 1u64) != 1u64) by (bit_vector)
            requires w != 0xffff_ffff_ffff_ffffu64;
    }
}

proof fn lemma_all_bits_one_u8(w: u8)
    ensures
        (w == u8::MAX) == (forall|b: u8| b < 8 ==> #[trigger] ((w >> b) & 1u8) == 1u8),
{
    if w == u8::MAX {
        assert(forall|b: u8| b < 8 ==> #[trigger] ((w >> b) & 1u8) == 1u8) by (bit_vector)
            requires w == 0xffu8;
    } else {
        assert(exists|b: u8| b < 8 && #[trigger] ((w >> b) & 1u8) != 1u8) by (bit_vector)
            requires w != 0xffu8;
    }
}

proof fn lemma_zero_u64_bits(w: u64)
    ensures
        (w == 0u64) == (forall|b: u64| b < 64 ==> #[trigger] ((w >> b) & 1u64) == 0u64),
{
    if w == 0u64 {
        assert(forall|b: u64| b < 64 ==> #[trigger] ((w >> b) & 1u64) == 0u64) by (bit_vector)
            requires w == 0u64;
    } else {
        assert(exists|b: u64| b < 64 && #[trigger] ((w >> b) & 1u64) != 0u64) by (bit_vector)
            requires w != 0u64;
    }
}

proof fn lemma_zero_u8_bits(w: u8)
    ensures
        (w == 0u8) == (forall|b: u8| b < 8 ==> #[trigger] ((w >> b) & 1u8) == 0u8),
{
    if w == 0u8 {
        assert(forall|b: u8| b < 8 ==> #[trigger] ((w >> b) & 1u8) == 0u8) by (bit_vector)
            requires w == 0u8;
    } else {
        assert(exists|b: u8| b < 8 && #[trigger] ((w >> b) & 1u8) != 0u8) by (bit_vector)
            requires w != 0u8;
    }
}

proof fn lemma_pow2_pos_u64(k: u64)
    requires
        k < 64,
    ensures
        (1u64 << k) >= 1u64,
{
    assert((1u64 << k) >= 1u64) by (bit_vector)
        requires k < 64;
}

proof fn lemma_pow2_pos_u8(k: u8)
    requires
        k < 8,
    ensures
        (1u8 << k) >= 1u8,
{
    assert((1u8 << k) >= 1u8) by (bit_vector)
        requires k < 8;
}

proof fn lemma_shift_add_u64(x: u64, a: u64, b: u64)
    requires
        a < 64,
        b < 64,
        a + b < 64,
    ensures
        ((x >> a) >> b) == (x >> (a + b)),
{
    assert(((x >> a) >> b) == (x >> (a + b))) by (bit_vector)
        requires a < 64 && b < 64 && a + b < 64;
}

proof fn lemma_bit_bool_u64(x: u64, k: u64)
    requires
        k < 64,
    ensures
        (((x >> k) & 1u64) != 0u64) == (((x >> k) & 1u64) == 1u64),
{
    assert((((x >> k) & 1u64) != 0u64) == (((x >> k) & 1u64) == 1u64)) by (bit_vector)
        requires k < 64;
}

proof fn lemma_bit_bool_u8(x: u8, k: u8)
    requires
        k < 8,
    ensures
        (((x >> k) & 1u8) != 0u8) == (((x >> k) & 1u8) == 1u8),
{
    assert((((x >> k) & 1u8) != 0u8) == (((x >> k) & 1u8) == 1u8)) by (bit_vector)
        requires k < 8;
}

/// Verified branchless `trailing_zeros` on a non-zero `u64` (no `external_body`).
#[allow(unused_assignments)]
fn tz_u64(x: u64) -> (bit: usize)
    requires
        x != 0,
    ensures
        bit < 64,
        ((x >> (bit as u64)) & 1u64) == 1u64,
        forall|k: int| 0 <= k < bit ==> #[trigger] ((x >> (k as u64)) & 1u64) == 0u64,
{
    let mut v: u64 = x;
    let mut n: usize = 0;
    proof {
        assert(v == (x >> 0u64)) by (bit_vector)
            requires v == x;
    }
    if (v & 0x0000_0000_ffff_ffffu64) == 0 {
        proof {
            assert(forall|k: u64| 0 <= k < 32 ==> #[trigger] ((x >> k) & 1u64) == 0u64) by (bit_vector)
                requires (x & 0xffff_ffffu64) == 0u64;
            assert((x >> 32u64) != 0u64) by (bit_vector)
                requires x != 0u64 && (x & 0xffff_ffffu64) == 0u64;
            assert(((v >> 32u64) & 0xffff_ffffu64) != 0u64) by (bit_vector)
                requires v != 0u64 && (v & 0xffff_ffffu64) == 0u64;
            lemma_shift_add_u64(x, 0u64, 32u64);
        }
        n += 32;
        v >>= 32;
    }
    proof { assert((v & 0x0000_0000_ffff_ffffu64) != 0u64); }
    if (v & 0x0000_0000_0000_ffffu64) == 0 {
        proof {
            let n0 = n as u64;
            assert(forall|k: u64| n0 <= k < n0 + 16 ==> #[trigger] ((x >> k) & 1u64) == 0u64) by (bit_vector)
                requires n0 <= 32u64 && ((x >> n0) & 0xffffu64) == 0u64;
            assert((v >> 16u64) != 0u64) by (bit_vector)
                requires v != 0u64 && (v & 0xffffu64) == 0u64;
            assert(((v >> 16u64) & 0xffffu64) != 0u64) by (bit_vector)
                requires (v & 0xffff_ffffu64) != 0u64 && (v & 0xffffu64) == 0u64;
            lemma_shift_add_u64(x, n0, 16u64);
        }
        n += 16;
        v >>= 16;
    }
    proof { assert((v & 0x0000_0000_0000_ffffu64) != 0u64); }
    if (v & 0x0000_0000_0000_00ffu64) == 0 {
        proof {
            let n0 = n as u64;
            assert(forall|k: u64| n0 <= k < n0 + 8 ==> #[trigger] ((x >> k) & 1u64) == 0u64) by (bit_vector)
                requires n0 <= 48u64 && ((x >> n0) & 0xffu64) == 0u64;
            assert((v >> 8u64) != 0u64) by (bit_vector)
                requires v != 0u64 && (v & 0xffu64) == 0u64;
            assert(((v >> 8u64) & 0xffu64) != 0u64) by (bit_vector)
                requires (v & 0xffffu64) != 0u64 && (v & 0xffu64) == 0u64;
            lemma_shift_add_u64(x, n0, 8u64);
        }
        n += 8;
        v >>= 8;
    }
    proof { assert((v & 0x0000_0000_0000_00ffu64) != 0u64); }
    if (v & 0x0000_0000_0000_000fu64) == 0 {
        proof {
            let n0 = n as u64;
            assert(forall|k: u64| n0 <= k < n0 + 4 ==> #[trigger] ((x >> k) & 1u64) == 0u64) by (bit_vector)
                requires n0 <= 56u64 && ((x >> n0) & 0xfu64) == 0u64;
            assert((v >> 4u64) != 0u64) by (bit_vector)
                requires v != 0u64 && (v & 0xfu64) == 0u64;
            assert(((v >> 4u64) & 0xfu64) != 0u64) by (bit_vector)
                requires (v & 0xffu64) != 0u64 && (v & 0xfu64) == 0u64;
            lemma_shift_add_u64(x, n0, 4u64);
        }
        n += 4;
        v >>= 4;
    }
    proof { assert((v & 0x0000_0000_0000_000fu64) != 0u64); }
    if (v & 0x0000_0000_0000_0003u64) == 0 {
        proof {
            let n0 = n as u64;
            assert(forall|k: u64| n0 <= k < n0 + 2 ==> #[trigger] ((x >> k) & 1u64) == 0u64) by (bit_vector)
                requires n0 <= 60u64 && ((x >> n0) & 0x3u64) == 0u64;
            assert((v >> 2u64) != 0u64) by (bit_vector)
                requires v != 0u64 && (v & 0x3u64) == 0u64;
            assert(((v >> 2u64) & 0x3u64) != 0u64) by (bit_vector)
                requires (v & 0xfu64) != 0u64 && (v & 0x3u64) == 0u64;
            lemma_shift_add_u64(x, n0, 2u64);
        }
        n += 2;
        v >>= 2;
    }
    proof { assert((v & 0x0000_0000_0000_0003u64) != 0u64); }
    if (v & 0x0000_0000_0000_0001u64) == 0 {
        proof {
            let n0 = n as u64;
            assert(((x >> n0) & 1u64) == 0u64) by (bit_vector)
                requires n0 <= 62u64 && ((x >> n0) & 1u64) == 0u64;
            assert(((v >> 1u64) & 1u64) == 1u64) by (bit_vector)
                requires v != 0u64 && (v & 0x3u64) != 0u64 && (v & 0x1u64) == 0u64;
            lemma_shift_add_u64(x, n0, 1u64);
        }
        n += 1;
        v >>= 1;
    }
    proof {
        let n0 = n as u64;
        assert(n0 < 64u64);
        assert((v & 1u64) == 1u64) by (bit_vector)
            requires (v & 1u64) != 0u64;
        assert(((x >> n0) & 1u64) == 1u64) by (bit_vector)
            requires n0 < 64u64 && v == (x >> n0) && (v & 1u64) == 1u64;
    }
    n
}

proof fn lemma_hs_step(x: u64, n: u64, s: u64)
    requires
        n < 64,
        s < 64,
        n + s < 64,
        2 * s < 64,
        (x >> n) != 0u64,
        ((x >> n) >> (2u64 * s)) == 0u64,
        ((x >> n) >> s) != 0u64,
    ensures
        ((x >> (n + s)) >> s) == 0u64,
{
    assert(((x >> n) >> s) == (x >> (n + s))) by (bit_vector)
        requires n < 64 && s < 64 && n + s < 64;
    assert((((x >> n) >> s) >> s) == ((x >> n) >> (2u64 * s))) by (bit_vector)
        requires n < 64 && s < 64 && 2 * s < 64;
}

/// Verified branchless highest-set-bit index (`63 - leading_zeros`) on a non-zero `u64`.
#[allow(unused_assignments)]
fn highest_set_u64(x: u64) -> (bit: usize)
    requires
        x != 0,
    ensures
        bit < 64,
        ((x >> (bit as u64)) & 1u64) == 1u64,
        forall|k: int| bit < k < 64 ==> #[trigger] ((x >> (k as u64)) & 1u64) == 0u64,
{
    let mut v: u64 = x;
    let mut n: usize = 0;
    proof {
        assert(v == (x >> 0u64)) by (bit_vector)
            requires v == x;
    }
    if (v >> 32) != 0 {
        proof {
            lemma_shift_add_u64(x, 0u64, 32u64);
            assert(((x >> 32u64) >> 32u64) == 0u64) by (bit_vector);
        }
        n += 32;
        v >>= 32;
    } else {
        proof {
            assert(forall|k: u64| 32 <= k < 64 ==> #[trigger] ((x >> k) & 1u64) == 0u64) by (bit_vector)
                requires (x >> 32u64) == 0u64;
        }
    }
    if (v >> 16) != 0 {
        proof {
            let n0 = n as u64;
            lemma_hs_step(x, n0, 16u64);
            lemma_shift_add_u64(x, n0, 16u64);
        }
        n += 16;
        v >>= 16;
    } else {
        proof {
            let n0 = n as u64;
            assert(forall|k: u64| n0 + 16 <= k < 64 ==> #[trigger] ((x >> k) & 1u64) == 0u64) by (bit_vector)
                requires n0 <= 32u64 && ((x >> n0) >> 16u64) == 0u64;
        }
    }
    if (v >> 8) != 0 {
        proof {
            let n0 = n as u64;
            lemma_hs_step(x, n0, 8u64);
            lemma_shift_add_u64(x, n0, 8u64);
        }
        n += 8;
        v >>= 8;
    } else {
        proof {
            let n0 = n as u64;
            assert(forall|k: u64| n0 + 8 <= k < 64 ==> #[trigger] ((x >> k) & 1u64) == 0u64) by (bit_vector)
                requires n0 <= 48u64 && ((x >> n0) >> 8u64) == 0u64;
        }
    }
    if (v >> 4) != 0 {
        proof {
            let n0 = n as u64;
            lemma_hs_step(x, n0, 4u64);
            lemma_shift_add_u64(x, n0, 4u64);
        }
        n += 4;
        v >>= 4;
    } else {
        proof {
            let n0 = n as u64;
            assert(forall|k: u64| n0 + 4 <= k < 64 ==> #[trigger] ((x >> k) & 1u64) == 0u64) by (bit_vector)
                requires n0 <= 56u64 && ((x >> n0) >> 4u64) == 0u64;
        }
    }
    if (v >> 2) != 0 {
        proof {
            let n0 = n as u64;
            lemma_hs_step(x, n0, 2u64);
            lemma_shift_add_u64(x, n0, 2u64);
        }
        n += 2;
        v >>= 2;
    } else {
        proof {
            let n0 = n as u64;
            assert(forall|k: u64| n0 + 2 <= k < 64 ==> #[trigger] ((x >> k) & 1u64) == 0u64) by (bit_vector)
                requires n0 <= 60u64 && ((x >> n0) >> 2u64) == 0u64;
        }
    }
    if (v >> 1) != 0 {
        proof {
            let n0 = n as u64;
            lemma_hs_step(x, n0, 1u64);
            lemma_shift_add_u64(x, n0, 1u64);
        }
        n += 1;
        v >>= 1;
    } else {
        proof {
            let n0 = n as u64;
            assert(forall|k: u64| n0 + 1 <= k < 64 ==> #[trigger] ((x >> k) & 1u64) == 0u64) by (bit_vector)
                requires n0 <= 62u64 && ((x >> n0) >> 1u64) == 0u64;
        }
    }
    proof {
        let n0 = n as u64;
        assert(n0 < 64u64);
        assert((v & 1u64) == 1u64) by (bit_vector)
            requires v != 0u64 && (v >> 1u64) == 0u64;
        assert(((x >> n0) & 1u64) == 1u64) by (bit_vector)
            requires n0 < 64u64 && v == (x >> n0) && (v & 1u64) == 1u64;
    }
    n
}

/// Verified lowest-zero-bit index (`(!word).trailing_zeros()`) on a non-full `u64`.
fn first_zero_u64(word: u64) -> (bit: usize)
    requires
        word != u64::MAX,
    ensures
        bit < 64,
        ((word >> (bit as u64)) & 1u64) == 0u64,
        forall|k: int| 0 <= k < bit ==> #[trigger] ((word >> (k as u64)) & 1u64) == 1u64,
{
    let inv: u64 = !word;
    proof {
        assert(inv != 0u64) by (bit_vector)
            requires word != 0xffff_ffff_ffff_ffffu64 && inv == !word;
    }
    let bit = tz_u64(inv);
    proof {
        assert(((word >> (bit as u64)) & 1u64) == 0u64) by (bit_vector)
            requires inv == !word && (bit as u64) < 64 && ((inv >> (bit as u64)) & 1u64) == 1u64;
        assert forall|k: int| 0 <= k < bit implies #[trigger] ((word >> (k as u64)) & 1u64) == 1u64 by {
            let ku = k as u64;
            assert(((inv >> ku) & 1u64) == 0u64);
            assert(((word >> ku) & 1u64) == 1u64) by (bit_vector)
                requires inv == !word && ku < 64 && ((inv >> ku) & 1u64) == 0u64;
        }
    }
    bit
}

/// Verified lowest-zero-bit index on a non-full `u8`.
fn first_zero_u8(byte: u8) -> (bit: usize)
    requires
        byte != u8::MAX,
    ensures
        bit < 8,
        ((byte >> (bit as u8)) & 1u8) == 0u8,
        forall|k: int| 0 <= k < bit ==> #[trigger] ((byte >> (k as u8)) & 1u8) == 1u8,
{
    let mut b: usize = 0;
    while ((byte >> (b as u8)) & 1u8) != 0
        invariant
            b < 8,
            byte != u8::MAX,
            forall|k: int| 0 <= k < b ==> #[trigger] ((byte >> (k as u8)) & 1u8) == 1u8,
        decreases 8 - b,
    {
        proof {
            lemma_bit_bool_u8(byte, b as u8);
            if b == 7 {
                lemma_all_bits_one_u8(byte);
                assert forall|k: u8| k < 8 implies #[trigger] ((byte >> k) & 1u8) == 1u8 by {
                    if k < 7 {
                        assert(((byte >> ((k as int) as u8)) & 1u8) == 1u8);
                    }
                }
                assert(false);
            }
        }
        b = b + 1;
    }
    b
}

/// Verified highest-set-bit index (`7 - leading_zeros`) on a non-zero `u8`.
fn highest_set_u8(byte: u8) -> (bit: usize)
    requires
        byte != 0,
    ensures
        bit < 8,
        ((byte >> (bit as u8)) & 1u8) == 1u8,
        forall|k: int| bit < k < 8 ==> #[trigger] ((byte >> (k as u8)) & 1u8) == 0u8,
{
    let mut b: usize = 7;
    while ((byte >> (b as u8)) & 1u8) == 0
        invariant
            b < 8,
            byte != 0,
            forall|k: int| b < k < 8 ==> #[trigger] ((byte >> (k as u8)) & 1u8) == 0u8,
        decreases b,
    {
        proof {
            if b == 0 {
                lemma_zero_u8_bits(byte);
                assert forall|k: u8| k < 8 implies #[trigger] ((byte >> k) & 1u8) == 0u8 by {
                    if k > 0 {
                        assert(((byte >> ((k as int) as u8)) & 1u8) == 0u8);
                    }
                }
                assert(false);
            }
        }
        b = b - 1;
    }
    proof { lemma_bit_bool_u8(byte, b as u8); }
    b
}

/// Load a little-endian `u64` from `data[byte_off..byte_off + 8]`.
fn load_le_u64(data: &[u8], byte_off: usize) -> (w: u64)
    requires
        byte_off + 8 <= data.len(),
    ensures
        w == word_le_at(data@, byte_off as int),
{
    let b0 = data[byte_off] as u64;
    let b1 = data[byte_off + 1] as u64;
    let b2 = data[byte_off + 2] as u64;
    let b3 = data[byte_off + 3] as u64;
    let b4 = data[byte_off + 4] as u64;
    let b5 = data[byte_off + 5] as u64;
    let b6 = data[byte_off + 6] as u64;
    let b7 = data[byte_off + 7] as u64;
    b0 | (b1 << 8) | (b2 << 16) | (b3 << 24) | (b4 << 32) | (b5 << 40) | (b6 << 48) | (b7 << 56)
}

/// Mirrors `BitmapRef::get`.
pub fn get(data: &[u8], index: usize) -> (res: bool)
    ensures
        res == bit_is_set(data@, index as int),
{
    let byte_index = index / 8;
    let bit_index = index % 8;
    if byte_index < data.len() {
        let byte = data[byte_index];
        proof { lemma_byte_mask_eq_shift(byte, bit_index as u8); }
        (byte & (1u8 << (bit_index as u8))) != 0
    } else {
        false
    }
}

/// Mirrors `BitmapRef::find_first_free_from`:
/// 64-bit little-endian word scan followed by remainder-byte scan.
/// Proven sound, minimal, and complete for **any** bitmap length `<= usize::MAX / 8`.
pub fn find_first_free_from(data: &[u8], start_bit: usize) -> (res: Option<usize>)
    requires
        data.len() <= usize::MAX / 8,
    ensures
        match res {
            Some(b) => start_bit <= b < data.len() * 8
                && !bit_is_set(data@, b as int)
                && all_set_in(data@, start_bit as int, b as int),
            None => all_set_in(data@, start_bit as int, (data.len() * 8) as int),
        },
{
    let total_bits = data.len() * 8;
    if start_bit >= total_bits {
        return None;
    }

    let chunk_count = data.len() / 8;
    let chunk_bits = chunk_count * 64;
    let start_chunk = start_bit / 64;
    let bit_in_chunk = start_bit % 64;

    if start_chunk < chunk_count {
        // First chunk: mask out bits strictly below `start_bit`.
        let raw_word = load_le_u64(data, start_chunk * 8);
        proof { lemma_pow2_pos_u64(bit_in_chunk as u64); }
        let mask = (1u64 << (bit_in_chunk as u64)) - 1;
        let masked_word = raw_word | mask;
        if masked_word != u64::MAX {
            let bit = first_zero_u64(masked_word);
            proof {
                lemma_low_mask_u64(raw_word, bit_in_chunk as u64, bit as u64);
                lemma_word_le_at_bit(data@, start_chunk as int, bit as int);
                assert forall|k: int| start_bit <= k < (start_chunk * 64 + bit) implies bit_is_set(data@, k) by {
                    let off = (k - start_chunk * 64) as u64;
                    lemma_low_mask_u64(raw_word, bit_in_chunk as u64, off);
                    lemma_word_le_at_bit(data@, start_chunk as int, off as int);
                }
            }
            return Some(start_chunk * 64 + bit);
        }

        proof {
            lemma_all_bits_one_u64(masked_word);
            assert forall|k: int| start_bit <= k < (start_chunk + 1) * 64 implies bit_is_set(data@, k) by {
                let off = (k - start_chunk * 64) as u64;
                lemma_low_mask_u64(raw_word, bit_in_chunk as u64, off);
                lemma_word_le_at_bit(data@, start_chunk as int, off as int);
            }
        }

        // Subsequent 64-bit chunks.
        let mut c_idx = start_chunk + 1;
        while c_idx < chunk_count
            invariant
                chunk_count == data.len() / 8,
                chunk_bits == chunk_count * 64,
                data.len() <= usize::MAX / 8,
                start_chunk == start_bit / 64,
                start_chunk < c_idx <= chunk_count,
                all_set_in(data@, start_bit as int, (c_idx * 64) as int),
            decreases chunk_count - c_idx,
        {
            let word = load_le_u64(data, c_idx * 8);
            if word != u64::MAX {
                let bit = first_zero_u64(word);
                proof {
                    lemma_word_le_at_bit(data@, c_idx as int, bit as int);
                    assert forall|k: int| start_bit <= k < (c_idx * 64 + bit) implies bit_is_set(data@, k) by {
                        if k < c_idx * 64 {
                            assert(bit_is_set(data@, k));
                        } else {
                            let off = (k - c_idx * 64) as u64;
                            lemma_word_le_at_bit(data@, c_idx as int, off as int);
                        }
                    }
                }
                return Some(c_idx * 64 + bit);
            }
            proof {
                lemma_all_bits_one_u64(word);
                assert forall|k: int| start_bit <= k < (c_idx + 1) * 64 implies bit_is_set(data@, k) by {
                    if k < c_idx * 64 {
                        assert(bit_is_set(data@, k));
                    } else {
                        let off = (k - c_idx * 64) as u64;
                        lemma_word_le_at_bit(data@, c_idx as int, off as int);
                    }
                }
            }
            c_idx = c_idx + 1;
        }
    }

    // Remainder bytes `[chunk_count * 8 .. data.len())`.
    let rem_start_byte = if start_bit > chunk_bits {
        (start_bit - chunk_bits) / 8
    } else {
        0
    };
    let rem_len = data.len() - chunk_count * 8;
    let mut i = rem_start_byte;
    while i < rem_len
        invariant
            chunk_count == data.len() / 8,
            chunk_bits == chunk_count * 64,
            rem_len == data.len() - chunk_count * 8,
            total_bits == data.len() * 8,
            data.len() <= usize::MAX / 8,
            rem_start_byte <= i <= rem_len,
            start_bit < total_bits,
            i == rem_start_byte ==> (
                (chunk_bits + i * 8 <= start_bit && start_bit < chunk_bits + (i + 1) * 8)
                || start_bit <= chunk_bits
            ),
            i > rem_start_byte ==> start_bit <= chunk_bits + i * 8,
            all_set_in(data@, start_bit as int, (chunk_bits + i * 8) as int),
        decreases rem_len - i,
    {
        let byte_bit_offset = chunk_bits + i * 8;
        let byte = data[chunk_count * 8 + i];
        let mask: u8 = if start_bit > byte_bit_offset {
            proof {
                assert(start_bit - byte_bit_offset < 8);
                lemma_pow2_pos_u8((start_bit - byte_bit_offset) as u8);
            }
            (1u8 << ((start_bit - byte_bit_offset) as u8)) - 1
        } else {
            0u8
        };
        let masked_byte = byte | mask;
        let ghost lo: u8 = if start_bit > byte_bit_offset { (start_bit - byte_bit_offset) as u8 } else { 0u8 };
        proof {
            assert(mask == sub(1u8 << lo, 1u8)) by (bit_vector)
                requires
                    lo < 8u8,
                    (lo == 0u8 && mask == 0u8) || (lo > 0u8 && mask == sub(1u8 << lo, 1u8));
            assert(masked_byte == (byte | sub(1u8 << lo, 1u8)));
        }
        if masked_byte != 0xFFu8 {
            let bit = first_zero_u8(masked_byte);
            proof {
                lemma_low_mask_u8(byte, lo, bit as u8);
                assert(lo <= bit) by {
                    if bit < lo {
                        assert(((masked_byte >> (bit as u8)) & 1u8) == 1u8);
                    }
                }
                assert(byte_bit_offset + bit >= start_bit);
                assert(byte_bit_offset + bit < total_bits);
                assert((byte_bit_offset + bit) / 8 == chunk_count * 8 + i);
                assert((byte_bit_offset + bit) % 8 == bit);
                assert(((byte >> (bit as u8)) & 1u8) == 0u8);
                assert(data@[((byte_bit_offset + bit) as int) / 8] == byte);
                assert(!bit_is_set(data@, (byte_bit_offset + bit) as int));
                assert forall|k: int| start_bit <= k < (byte_bit_offset + bit) implies bit_is_set(data@, k) by {
                    if k < byte_bit_offset {
                        assert(bit_is_set(data@, k));
                    } else {
                        let off = (k - byte_bit_offset) as u8;
                        lemma_low_mask_u8(byte, lo, off);
                        assert(k / 8 == chunk_count * 8 + i);
                        assert(k % 8 == off);
                        assert(data@[k / 8] == byte);
                    }
                }
            }
            return Some(byte_bit_offset + bit);
        }
        proof {
            lemma_all_bits_one_u8(masked_byte);
            assert forall|k: int| start_bit <= k < (byte_bit_offset + 8) implies bit_is_set(data@, k) by {
                if k < byte_bit_offset {
                    assert(bit_is_set(data@, k));
                } else {
                    let off = (k - byte_bit_offset) as u8;
                    lemma_low_mask_u8(byte, lo, off);
                    assert(k / 8 == chunk_count * 8 + i);
                    assert(k % 8 == off);
                    assert(data@[k / 8] == byte);
                }
            }
        }
        i = i + 1;
    }

    None
}

/// Mirrors `BitmapRef::find_next_free_bounded`:
/// searches `[min(start, limit), min(limit, total_bits))` first, then wraps to
/// `[0, min(start, limit, total_bits))`.
pub fn find_next_free_bounded(data: &[u8], start: usize, limit: usize) -> (res: Option<usize>)
    requires
        data.len() <= usize::MAX / 8,
    ensures
        ({
            let bound = if limit < data.len() * 8 { limit as int } else { (data.len() * 8) as int };
            let eff_start = if start < limit { start as int } else { limit as int };
            match res {
                Some(b) => {
                    b < bound && !bit_is_set(data@, b as int)
                    && (if eff_start <= b {
                            all_set_in(data@, eff_start, b as int)
                        } else {
                            all_set_in(data@, eff_start, bound)
                                && all_set_in(data@, 0, b as int)
                        })
                }
                None => all_set_in(data@, 0, bound),
            }
        }),
{
    if limit == 0 {
        return None;
    }
    let start = if start < limit { start } else { limit };
    if let Some(bit) = find_first_free_from(data, start) {
        if bit < limit {
            return Some(bit);
        }
    }
    if start > 0 {
        match find_first_free_from(data, 0) {
            Some(bit) if bit < start => Some(bit),
            _ => None,
        }
    } else {
        None
    }
}

/// Mirrors `BitmapRef::find_last_set_in_range`:
/// reverse remainder-byte scan followed by reverse 64-bit LE word scan.
/// Proven sound, maximal, and complete for **any** bitmap length `<= usize::MAX / 8`.
pub fn find_last_set_in_range(data: &[u8], start_bit: usize, end_bit: usize) -> (res: Option<usize>)
    requires
        data.len() <= usize::MAX / 8,
    ensures
        ({
            let end = if end_bit < data.len() * 8 { end_bit as int } else { (data.len() * 8) as int };
            match res {
                Some(b) => start_bit <= b < end
                    && bit_is_set(data@, b as int)
                    && all_free_in(data@, (b + 1) as int, end),
                None => all_free_in(data@, start_bit as int, end),
            }
        }),
{
    let total_bits = data.len() * 8;
    let end = if end_bit < total_bits { end_bit } else { total_bits };
    if start_bit >= end {
        return None;
    }

    let chunk_count = data.len() / 8;
    let chunk_bits = chunk_count * 64;

    // 1. Remainder bytes `[chunk_bits..total_bits)` in reverse.
    if end > chunk_bits {
        let rem_start_bit = if start_bit > chunk_bits { start_bit } else { chunk_bits };
        let first_rem_byte = (rem_start_bit - chunk_bits) / 8;
        let last_rem_byte = (end - 1 - chunk_bits) / 8;
        let mut idx_plus1 = last_rem_byte + 1;
        while idx_plus1 > first_rem_byte
            invariant
                chunk_count == data.len() / 8,
                chunk_bits == chunk_count * 64,
                total_bits == data.len() * 8,
                data.len() <= usize::MAX / 8,
                end > chunk_bits,
                end == (if end_bit < total_bits { end_bit } else { total_bits }),
                end <= total_bits,
                start_bit < end,
                rem_start_bit == (if start_bit > chunk_bits { start_bit } else { chunk_bits }),
                first_rem_byte == (rem_start_bit - chunk_bits) / 8,
                last_rem_byte == (end - 1 - chunk_bits) / 8,
                first_rem_byte <= idx_plus1 <= last_rem_byte + 1,
                all_free_in(
                    data@,
                    if rem_start_bit > chunk_bits + idx_plus1 * 8 {
                        rem_start_bit as int
                    } else {
                        (chunk_bits + idx_plus1 * 8) as int
                    },
                    end as int,
                ),
            decreases idx_plus1,
        {
            let rem_byte_idx = idx_plus1 - 1;
            let byte_base = chunk_bits + rem_byte_idx * 8;
            let lo: u8 = if rem_start_bit > byte_base { (rem_start_bit - byte_base) as u8 } else { 0u8 };
            let hi: u8 = if end - byte_base < 8 { (end - byte_base) as u8 } else { 8u8 };
            proof {
                assert(lo < 8);
                lemma_pow2_pos_u8(lo);
                if hi < 8 {
                    lemma_pow2_pos_u8(hi);
                }
            }
            let low_clear_mask: u8 = !((1u8 << lo) - 1);
            let high_keep_mask: u8 = if hi == 8 { u8::MAX } else { (1u8 << hi) - 1 };
            let byte = data[chunk_count * 8 + rem_byte_idx];
            let masked = byte & low_clear_mask & high_keep_mask;
            if masked != 0 {
                let bit = highest_set_u8(masked);
                proof {
                    lemma_range_mask_u8(byte, lo, hi, bit as u8);
                    let pos = byte_base + bit;
                    assert(pos >= rem_start_bit >= start_bit);
                    assert(pos < end);
                    assert(pos / 8 == chunk_count * 8 + rem_byte_idx);
                    assert(pos % 8 == bit);
                    assert(data@[(pos as int) / 8] == byte);
                    assert(bit_is_set(data@, pos as int));
                    assert forall|k: int| (pos + 1) <= k < end implies !bit_is_set(data@, k) by {
                        if k >= byte_base + 8 {
                            assert(!bit_is_set(data@, k));
                        } else {
                            let off = (k - byte_base) as u8;
                            lemma_range_mask_u8(byte, lo, hi, off);
                            assert(k / 8 == chunk_count * 8 + rem_byte_idx);
                            assert(k % 8 == off);
                            assert(data@[k / 8] == byte);
                        }
                    }
                    assert(all_free_in(data@, (pos + 1) as int, end as int));
                    assert(start_bit <= pos);
                    assert(pos < end);
                    assert(pos + 1 == ((pos as int) + 1));
                }
                return Some(byte_base + bit);
            }
            proof {
                lemma_zero_u8_bits(masked);
                assert forall|k: int|
                    (if rem_start_bit > byte_base { rem_start_bit as int } else { byte_base as int }) <= k < end
                    implies !bit_is_set(data@, k)
                by {
                    if k >= byte_base + 8 {
                        assert(!bit_is_set(data@, k));
                    } else {
                        let off = (k - byte_base) as u8;
                        lemma_range_mask_u8(byte, lo, hi, off);
                        assert(k / 8 == chunk_count * 8 + rem_byte_idx);
                        assert(k % 8 == off);
                        assert(data@[k / 8] == byte);
                    }
                }
            }
            idx_plus1 = rem_byte_idx;
        }
    }

    // 2. 64-bit little-endian words `[0..chunk_bits)` in reverse.
    let chunk_end = if end < chunk_bits { end } else { chunk_bits };
    if start_bit < chunk_end {
        proof {
            assert(all_free_in(data@, chunk_end as int, end as int));
        }
        let first_chunk = start_bit / 64;
        let last_chunk = (chunk_end - 1) / 64;
        let mut c_plus1 = last_chunk + 1;
        while c_plus1 > first_chunk
            invariant
                chunk_count == data.len() / 8,
                chunk_bits == chunk_count * 64,
                total_bits == data.len() * 8,
                data.len() <= usize::MAX / 8,
                end <= total_bits,
                end == (if end_bit < total_bits { end_bit } else { total_bits }),
                chunk_end == (if end < chunk_bits { end } else { chunk_bits }),
                start_bit < chunk_end,
                first_chunk == start_bit / 64,
                last_chunk == (chunk_end - 1) / 64,
                first_chunk <= c_plus1 <= last_chunk + 1,
                all_free_in(
                    data@,
                    if start_bit > c_plus1 * 64 {
                        start_bit as int
                    } else {
                        (c_plus1 * 64) as int
                    },
                    end as int,
                ),
            decreases c_plus1,
        {
            let c_idx = c_plus1 - 1;
            let word_base = c_idx * 64;
            let lo: u64 = if start_bit > word_base { (start_bit - word_base) as u64 } else { 0u64 };
            let hi: u64 = if chunk_end - word_base < 64 { (chunk_end - word_base) as u64 } else { 64u64 };
            proof {
                assert(lo < 64);
                lemma_pow2_pos_u64(lo);
                if hi < 64 {
                    lemma_pow2_pos_u64(hi);
                }
            }
            let low_clear_mask: u64 = !((1u64 << lo) - 1);
            let high_keep_mask: u64 = if hi == 64 { u64::MAX } else { (1u64 << hi) - 1 };
            let word = load_le_u64(data, c_idx * 8);
            let masked = word & low_clear_mask & high_keep_mask;
            if masked != 0 {
                let bit = highest_set_u64(masked);
                proof {
                    lemma_range_mask_u64(word, lo, hi, bit as u64);
                    lemma_word_le_at_bit(data@, c_idx as int, bit as int);
                    let pos = word_base + bit;
                    assert(pos >= start_bit);
                    assert(pos < chunk_end <= end);
                    assert(bit_is_set(data@, pos as int));
                    assert forall|k: int| (pos + 1) <= k < end implies !bit_is_set(data@, k) by {
                        if k >= word_base + 64 {
                            assert(!bit_is_set(data@, k));
                        } else {
                            let off = (k - word_base) as u64;
                            lemma_range_mask_u64(word, lo, hi, off);
                            lemma_word_le_at_bit(data@, c_idx as int, off as int);
                        }
                    }
                    assert(all_free_in(data@, (pos + 1) as int, end as int));
                    assert(start_bit <= pos);
                    assert(pos < end);
                    assert(pos + 1 == ((pos as int) + 1));
                }
                return Some(word_base + bit);
            }
            proof {
                lemma_zero_u64_bits(masked);
                assert forall|k: int|
                    (if start_bit > word_base { start_bit as int } else { word_base as int }) <= k < end
                    implies !bit_is_set(data@, k)
                by {
                    if k >= word_base + 64 {
                        assert(!bit_is_set(data@, k));
                    } else {
                        let off = (k - word_base) as u64;
                        lemma_range_mask_u64(word, lo, hi, off);
                        lemma_word_le_at_bit(data@, c_idx as int, off as int);
                    }
                }
            }
            c_plus1 = c_idx;
        }
    }

    None
}

/// Mirrors `BitmapRef::find_contiguous_free_in_range`:
/// proves termination, soundness (returns a completely free run of length `count`),
/// AND completeness (the `bad_bit + 1` skip-ahead never misses any valid run of ANY
/// length on ANY bitmap size `<= usize::MAX / 8`).
pub fn find_contiguous_free_in_range(
    data: &[u8],
    start_bit_orig: usize,
    count: usize,
    limit: usize,
) -> (res: Option<usize>)
    requires
        data.len() <= usize::MAX / 8,
    ensures
        ({
            let total_bits = if limit < data.len() * 8 { limit as int } else { (data.len() * 8) as int };
            match res {
                Some(c) => start_bit_orig <= c
                    && (c as int) + (count as int) <= total_bits
                    && all_free_in(data@, c as int, (c as int) + (count as int)),
                None => forall|c: int|
                    start_bit_orig <= c && c + (count as int) <= total_bits
                    ==> #[trigger] has_set_bit_in(data@, c, c + (count as int)),
            }
        }),
{
    let raw_total = data.len() * 8;
    let total_bits = if limit < raw_total { limit } else { raw_total };
    if count == 0 {
        return if start_bit_orig <= total_bits {
            Some(start_bit_orig)
        } else {
            None
        };
    }
    if count > total_bits || start_bit_orig >= total_bits {
        return None;
    }
    if count == 1 {
        let res = match find_first_free_from(data, start_bit_orig) {
            Some(b) if b < total_bits => Some(b),
            _ => None,
        };
        proof {
            if res.is_none() {
                assert forall|c: int|
                    start_bit_orig <= c && c + 1 <= total_bits
                    implies #[trigger] has_set_bit_in(data@, c, c + 1)
                by {
                    assert(bit_is_set(data@, c));
                }
            }
        }
        return res;
    }

    let mut start_bit = start_bit_orig;
    while start_bit <= total_bits - count
        invariant
            data.len() <= usize::MAX / 8,
            total_bits == (if limit < data.len() * 8 { limit as int } else { (data.len() * 8) as int }),
            count >= 2,
            count <= total_bits,
            start_bit_orig <= start_bit,
            forall|c: int|
                start_bit_orig <= c && c < (start_bit as int) && c + (count as int) <= total_bits
                ==> #[trigger] has_set_bit_in(data@, c, c + (count as int)),
        decreases (total_bits - start_bit),
    {
        let candidate = match find_first_free_from(data, start_bit) {
            Some(c) => c,
            None => {
                proof {
                    assert forall|c: int|
                        start_bit_orig <= c && c + (count as int) <= total_bits
                        implies #[trigger] has_set_bit_in(data@, c, c + (count as int))
                    by {
                        if c < start_bit {
                            assert(has_set_bit_in(data@, c, c + (count as int)));
                        } else {
                            assert(bit_is_set(data@, c));
                        }
                    }
                }
                return None;
            }
        };
        if candidate > total_bits - count {
            proof {
                assert forall|c: int|
                    start_bit_orig <= c && c + (count as int) <= total_bits
                    implies #[trigger] has_set_bit_in(data@, c, c + (count as int))
                by {
                    if c < start_bit {
                        assert(has_set_bit_in(data@, c, c + (count as int)));
                    } else {
                        assert(c < candidate);
                        assert(bit_is_set(data@, c));
                    }
                }
            }
            return None;
        }

        match find_last_set_in_range(data, candidate + 1, candidate + count) {
            Some(bad_bit) => {
                proof {
                    assert forall|c: int|
                        start_bit_orig <= c && c < (bad_bit as int) + 1 && c + (count as int) <= total_bits
                        implies #[trigger] has_set_bit_in(data@, c, c + (count as int))
                    by {
                        if c < start_bit {
                            assert(has_set_bit_in(data@, c, c + (count as int)));
                        } else if c < candidate {
                            assert(bit_is_set(data@, c));
                        } else {
                            assert(c <= (bad_bit as int) && (bad_bit as int) < c + (count as int));
                            assert(bit_is_set(data@, bad_bit as int));
                        }
                    }
                }
                start_bit = bad_bit + 1;
            }
            None => {
                return Some(candidate);
            }
        }
    }

    None
}

} // verus!

#[cfg(test)]
mod tests {
    extern crate alloc;
    use alloc::{vec, vec::Vec};
    use super::*;

    fn next_u64(state: &mut u64) -> u64 {
        let mut x = *state;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        *state = x;
        x
    }

    fn oracle_get(data: &[u8], index: usize) -> bool {
        let byte_index = index / 8;
        let bit_index = index % 8;
        if byte_index < data.len() {
            (data[byte_index] & (1u8 << bit_index)) != 0
        } else {
            false
        }
    }

    fn oracle_find_first_free_from(data: &[u8], start_bit: usize) -> Option<usize> {
        let total_bits = data.len() * 8;
        if start_bit >= total_bits {
            return None;
        }
        (start_bit..total_bits).find(|&b| !oracle_get(data, b))
    }

    fn oracle_find_next_free_bounded(data: &[u8], start: usize, limit: usize) -> Option<usize> {
        let bound = limit.min(data.len() * 8);
        let eff_start = start.min(limit);
        if eff_start < bound {
            if let Some(b) = (eff_start..bound).find(|&b| !oracle_get(data, b)) {
                return Some(b);
            }
        }
        let wrap_end = eff_start.min(bound);
        (0..wrap_end).find(|&b| !oracle_get(data, b))
    }

    fn oracle_find_last_set_in_range(data: &[u8], start_bit: usize, end_bit: usize) -> Option<usize> {
        let end = end_bit.min(data.len() * 8);
        if start_bit >= end {
            return None;
        }
        (start_bit..end).rev().find(|&b| oracle_get(data, b))
    }

    fn oracle_find_contiguous_free_in_range(
        data: &[u8],
        start_bit: usize,
        count: usize,
        limit: usize,
    ) -> Option<usize> {
        let total_bits = limit.min(data.len() * 8);
        if count == 0 {
            return (start_bit <= total_bits).then_some(start_bit);
        }
        if count > total_bits || start_bit >= total_bits {
            return None;
        }
        (start_bit..=total_bits - count).find(|&c| (c..c + count).all(|b| !oracle_get(data, b)))
    }

    #[test]
    fn test_4k_odd_and_skip_ahead() {
        // 4 KiB bitmap (32,768 bits).
        let mut full = vec![0xFFu8; 4096];
        assert_eq!(find_next_free_bounded(&full, 0, 32768), None);
        full[10] &= !(1u8 << 3); // bit 83 free
        assert_eq!(find_first_free_from(&full, 0), Some(83));
        assert_eq!(find_next_free_bounded(&full, 100, 32768), Some(83));
        assert_eq!(find_next_free_bounded(&full, 100, 83), None);

        // Odd-length (11-byte = 88-bit) bitmap covering 64-bit word + remainder bytes.
        let mut odd = [0xFFu8; 11];
        assert_eq!(find_first_free_from(&odd, 0), None);
        odd[10] = 0b1111_0000; // bits 80..84 free
        assert_eq!(find_first_free_from(&odd, 60), Some(80));
        assert_eq!(find_contiguous_free_in_range(&odd, 0, 4, 88), Some(80));
        assert_eq!(find_contiguous_free_in_range(&odd, 0, 5, 88), None);
        assert_eq!(find_last_set_in_range(&odd, 79, 84), Some(79));
        assert_eq!(find_last_set_in_range(&odd, 80, 84), None);

        // Contiguous skip-ahead across multiple 64-bit word boundaries.
        let mut sparse = [0u8; 32];
        sparse[0] |= 1u8 << 2; // bit 2 set
        sparse[8] |= 1u8 << 5; // bit 69 set
        assert_eq!(find_contiguous_free_in_range(&sparse, 0, 70, 256), Some(70));
        assert_eq!(find_contiguous_free_in_range(&sparse, 0, 66, 256), Some(3));
        assert!(get(&sparse, 69));
        assert!(!get(&sparse, 70));
    }

    #[test]
    fn test_highest_set_and_tz_u64() {
        for bit in 0..64usize {
            let x = 1u64 << bit;
            assert_eq!(tz_u64(x), bit);
            assert_eq!(highest_set_u64(x), bit);
        }
        assert_eq!(tz_u64(0x0010_0000_0000_0000), 52);
        assert_eq!(highest_set_u64(0x0010_0000_0000_0001), 52);
    }

    #[test]
    fn test_empty_and_zero_limit_edge_cases() {
        let empty: &[u8] = &[];
        assert!(!get(empty, 0));
        assert!(!get(empty, usize::MAX));
        for start in [0usize, 1, 64, 1000] {
            assert_eq!(find_first_free_from(empty, start), None);
            for limit in [0usize, 1, 64, 100] {
                assert_eq!(find_next_free_bounded(empty, start, limit), None);
                assert_eq!(find_last_set_in_range(empty, start, limit), None);
                for count in [0usize, 1, 2, 65] {
                    assert_eq!(
                        find_contiguous_free_in_range(empty, start, count, limit),
                        oracle_find_contiguous_free_in_range(empty, start, count, limit)
                    );
                }
            }
        }

        let buf = [0u8; 16];
        let total = buf.len() * 8;
        assert_eq!(find_first_free_from(&buf, total), None);
        assert_eq!(find_first_free_from(&buf, total + 100), None);
        assert_eq!(find_next_free_bounded(&buf, 0, 0), None);
        assert_eq!(find_next_free_bounded(&buf, 5, 0), None);
        assert_eq!(find_contiguous_free_in_range(&buf, 0, 0, 0), Some(0));
        assert_eq!(find_contiguous_free_in_range(&buf, 1, 0, 0), None);
        assert_eq!(find_contiguous_free_in_range(&buf, 0, 1, 0), None);
        assert_eq!(find_contiguous_free_in_range(&buf, total, 0, total), Some(total));
        assert_eq!(find_contiguous_free_in_range(&buf, total, 1, total), None);
        assert_eq!(find_contiguous_free_in_range(&buf, 0, total + 1, total), None);

        let ones = [0xFFu8; 16];
        assert_eq!(find_last_set_in_range(&ones, 5, 5), None);
        assert_eq!(find_last_set_in_range(&ones, 10, 5), None);
        assert_eq!(find_last_set_in_range(&ones, 0, total + 50), Some(total - 1));
        assert_eq!(find_last_set_in_range(&ones, total, total + 50), None);
    }

    #[test]
    fn test_single_free_bit_sweep_across_word_and_tail_boundaries() {
        let lengths: &[usize] = if cfg!(miri) {
            &[1, 8, 9, 17]
        } else {
            &[1, 7, 8, 9, 15, 16, 17, 24]
        };
        for &len in lengths {
            let total = len * 8;
            for b in 0..total {
                let mut buf = vec![0xFFu8; len];
                buf[b / 8] &= !(1u8 << (b % 8));
                assert!(!get(&buf, b));
                assert_eq!(find_first_free_from(&buf, 0), Some(b));
                assert_eq!(find_first_free_from(&buf, b), Some(b));
                assert_eq!(find_first_free_from(&buf, b + 1), None);
                assert_eq!(find_next_free_bounded(&buf, b + 1, total), Some(b));
                assert_eq!(find_next_free_bounded(&buf, 0, b), None);
                assert_eq!(find_next_free_bounded(&buf, 0, b + 1), Some(b));
                assert_eq!(find_contiguous_free_in_range(&buf, 0, 1, total), Some(b));
                assert_eq!(find_contiguous_free_in_range(&buf, 0, 2, total), None);
            }
        }
    }

    #[test]
    fn test_find_last_set_in_range_against_oracle() {
        let offsets: &[usize] = &[0, 1, 7, 8, 15, 16, 62, 63, 64, 65, 71, 72, 127, 128, 129];
        for &len in &[1usize, 7, 8, 9, 16, 19] {
            let total = len * 8;
            let mut cases: Vec<Vec<u8>> = vec![
                vec![0x00u8; len],
                vec![0xFFu8; len],
                (0..len).map(|i| if i % 2 == 0 { 0xAA } else { 0x55 }).collect(),
            ];
            for &pos in &[0usize, 7, 8, 63, 64, 65, 127, 128, total - 1] {
                if pos < total {
                    let mut single = vec![0u8; len];
                    single[pos / 8] |= 1u8 << (pos % 8);
                    cases.push(single);
                }
            }
            for buf in &cases {
                let mut bounds: Vec<usize> = offsets
                    .iter()
                    .copied()
                    .filter(|&o| o <= total)
                    .collect();
                if total > 0 && !bounds.contains(&(total - 1)) {
                    bounds.push(total - 1);
                }
                if !bounds.contains(&total) {
                    bounds.push(total);
                }
                bounds.push(total + 5);
                for &lo in &bounds {
                    for &hi in &bounds {
                        assert_eq!(
                            find_last_set_in_range(buf, lo, hi),
                            oracle_find_last_set_in_range(buf, lo, hi),
                            "len={len} lo={lo} hi={hi}"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn test_differential_randomized_against_naive_oracle() {
        let mut rng: u64 = 0x9E37_79B9_7F4A_7C15;
        let num_cases: usize = if cfg!(miri) { 24 } else { 160 };
        let counts: &[usize] = &[0, 1, 2, 7, 8, 17, 64, 65, 129];

        for case in 0..num_cases {
            let len = match case {
                0 => 0,
                1 => 512,
                2 if !cfg!(miri) => 4096,
                _ => (next_u64(&mut rng) as usize) % 41,
            };
            let total = len * 8;
            let mode = case % 4;
            let mut buf = vec![0u8; len];
            match mode {
                0 => {
                    // Sparse (~10% set)
                    for b in &mut buf {
                        *b = (next_u64(&mut rng) & next_u64(&mut rng) & next_u64(&mut rng)) as u8;
                    }
                }
                1 => {
                    // ~50% set
                    for b in &mut buf {
                        *b = next_u64(&mut rng) as u8;
                    }
                }
                2 => {
                    // Dense (~95% set)
                    for b in &mut buf {
                        *b = (next_u64(&mut rng) | next_u64(&mut rng) | next_u64(&mut rng)) as u8;
                    }
                }
                _ => {
                    // Skip-ahead trap: sparse single set bits separated by long free runs.
                    if total > 0 {
                        let traps = if len > 64 { 6 } else { 3 };
                        for _ in 0..traps {
                            let bit = (next_u64(&mut rng) as usize) % total;
                            buf[bit / 8] |= 1u8 << (bit % 8);
                        }
                    }
                }
            }

            let queries = if cfg!(miri) { 6 } else { 16 };
            for q in 0..queries {
                let start = if total == 0 {
                    q
                } else {
                    (next_u64(&mut rng) as usize) % (total + 8)
                };
                let limit = if total == 0 {
                    q
                } else {
                    (next_u64(&mut rng) as usize) % (total + 16)
                };
                let hi = if total == 0 {
                    q + 1
                } else {
                    (next_u64(&mut rng) as usize) % (total + 8)
                };
                assert_eq!(
                    find_first_free_from(&buf, start),
                    oracle_find_first_free_from(&buf, start),
                    "first_free case={case} len={len} start={start}"
                );
                assert_eq!(
                    find_next_free_bounded(&buf, start, limit),
                    oracle_find_next_free_bounded(&buf, start, limit),
                    "next_free_bounded case={case} len={len} start={start} limit={limit}"
                );
                assert_eq!(
                    find_last_set_in_range(&buf, start, hi),
                    oracle_find_last_set_in_range(&buf, start, hi),
                    "last_set case={case} len={len} start={start} hi={hi}"
                );
                let count = counts[(next_u64(&mut rng) as usize) % counts.len()];
                assert_eq!(
                    find_contiguous_free_in_range(&buf, start, count, limit),
                    oracle_find_contiguous_free_in_range(&buf, start, count, limit),
                    "contiguous case={case} len={len} start={start} count={count} limit={limit}"
                );
            }
        }
    }

    #[test]
    fn test_tz_and_highest_set_u64_multi_bit_patterns() {
        assert_eq!(tz_u64(u64::MAX), 0);
        assert_eq!(highest_set_u64(u64::MAX), 63);
        for k in 1..=64u32 {
            let x = if k == 64 { u64::MAX } else { (1u64 << k) - 1 };
            assert_eq!(tz_u64(x), x.trailing_zeros() as usize);
            assert_eq!(highest_set_u64(x), (63 - x.leading_zeros()) as usize);
        }
        for a in 0..64usize {
            for b in (a + 1)..64usize {
                let x = (1u64 << a) | (1u64 << b);
                assert_eq!(tz_u64(x), a);
                assert_eq!(highest_set_u64(x), b);
            }
        }
        let mut rng: u64 = 0xD1B5_4A32_D192_ED03;
        let samples = if cfg!(miri) { 256 } else { 10_000 };
        for _ in 0..samples {
            let x = next_u64(&mut rng);
            if x != 0 {
                assert_eq!(tz_u64(x), x.trailing_zeros() as usize);
                assert_eq!(highest_set_u64(x), (63 - x.leading_zeros()) as usize);
            }
        }
    }
}
