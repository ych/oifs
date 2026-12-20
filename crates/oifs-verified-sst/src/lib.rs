//! Unbounded Verus formal verification of OIFS's `OIFSSST2` header/record parser,
//! prefix-restart binary search, MVCC newest-visible semantics, and cross-block
//! fence lookup (`#![no_std]`).
//!
//! Used directly by `oifs::kv::sst` so there is zero Spec-Code Drift between the
//! verified implementation and production code for the linked paths.
//!
//! Every property here is verified for **arbitrary** block lengths, entry counts,
//! restart intervals, key lengths, and block counts with **zero** `assume`, `admit`,
//! or `#[verifier::external_body]`.
//!
//! Run via: `./scripts/verus_check.sh`

#![no_std]

extern crate alloc;

use alloc::vec::Vec;
#[cfg(verus_keep_ghost)]
use vstd::prelude::*;
#[cfg(verus_keep_ghost)]
use vstd::arithmetic::div_mod::lemma_mod_multiples_basic;
#[cfg(not(verus_keep_ghost))]
use verus_builtin_macros::verus;

verus! {

// ---------------------------------------------------------------------------
// 1. Constants shared with `src/kv/sst.rs`
// ---------------------------------------------------------------------------

pub const SST_V2_BLOCK_TRAILER_SIZE: usize = 12;
pub const SST_V2_RECORD_HEADER_SIZE: usize = 15;
pub const MAX_KEY_BYTES: usize = 2048;

// ---------------------------------------------------------------------------
// 2. Lexicographic byte ordering & MVCC internal key ordering
//    `(user_key ASC, seq_no DESC)`
// ---------------------------------------------------------------------------

/// `Ordering` encoded as `-1` (Less), `0` (Equal), `1` (Greater).
pub open spec fn cmp_bytes_spec(a: Seq<u8>, b: Seq<u8>) -> int
    decreases a.len() + b.len(),
{
    if a.len() == 0 && b.len() == 0 {
        0
    } else if a.len() == 0 {
        -1
    } else if b.len() == 0 {
        1
    } else if a[0] < b[0] {
        -1
    } else if a[0] > b[0] {
        1
    } else {
        cmp_bytes_spec(a.skip(1), b.skip(1))
    }
}

/// MVCC internal-key comparator: `(user_key ASC, seq_no DESC)`.
pub open spec fn cmp_internal_key_spec(
    a_key: Seq<u8>, a_seq: u64,
    b_key: Seq<u8>, b_seq: u64,
) -> int {
    let kc = cmp_bytes_spec(a_key, b_key);
    if kc != 0 {
        kc
    } else if b_seq < a_seq {
        -1
    } else if b_seq > a_seq {
        1
    } else {
        0
    }
}

proof fn lemma_cmp_bytes_bounds(a: Seq<u8>, b: Seq<u8>)
    ensures
        cmp_bytes_spec(a, b) == -1 || cmp_bytes_spec(a, b) == 0 || cmp_bytes_spec(a, b) == 1,
    decreases a.len() + b.len(),
{
    if a.len() > 0 && b.len() > 0 && a[0] == b[0] {
        lemma_cmp_bytes_bounds(a.skip(1), b.skip(1));
    }
}

proof fn lemma_cmp_bytes_eq_iff(a: Seq<u8>, b: Seq<u8>)
    ensures
        (cmp_bytes_spec(a, b) == 0) <==> (a =~= b),
    decreases a.len() + b.len(),
{
    if a.len() == 0 && b.len() == 0 {
        assert(a =~= b);
    } else if a.len() == 0 || b.len() == 0 {
        assert(!(a =~= b));
    } else if a[0] != b[0] {
        assert(!(a =~= b));
    } else {
        lemma_cmp_bytes_eq_iff(a.skip(1), b.skip(1));
        if a.skip(1) =~= b.skip(1) {
            assert forall|i: int| 0 <= i < a.len() implies a[i] == b[i] by {
                if i > 0 {
                    assert(a.skip(1)[i - 1] == b.skip(1)[i - 1]);
                }
            }
            assert(a =~= b);
        }
    }
}

proof fn lemma_cmp_bytes_antisym(a: Seq<u8>, b: Seq<u8>)
    ensures
        cmp_bytes_spec(a, b) == -cmp_bytes_spec(b, a),
    decreases a.len() + b.len(),
{
    if a.len() > 0 && b.len() > 0 && a[0] == b[0] {
        lemma_cmp_bytes_antisym(a.skip(1), b.skip(1));
    }
}

proof fn lemma_cmp_bytes_trans(a: Seq<u8>, b: Seq<u8>, c: Seq<u8>)
    ensures
        (cmp_bytes_spec(a, b) <= 0 && cmp_bytes_spec(b, c) <= 0) ==> cmp_bytes_spec(a, c) <= 0,
        (cmp_bytes_spec(a, b) < 0 && cmp_bytes_spec(b, c) <= 0) ==> cmp_bytes_spec(a, c) < 0,
        (cmp_bytes_spec(a, b) <= 0 && cmp_bytes_spec(b, c) < 0) ==> cmp_bytes_spec(a, c) < 0,
    decreases a.len() + b.len() + c.len(),
{
    if a.len() > 0 && b.len() > 0 && c.len() > 0 && a[0] == b[0] && b[0] == c[0] {
        lemma_cmp_bytes_trans(a.skip(1), b.skip(1), c.skip(1));
    }
}

proof fn lemma_cmp_internal_key_trans(
    ak: Seq<u8>, aseq: u64,
    bk: Seq<u8>, bseq: u64,
    ck: Seq<u8>, cseq: u64,
)
    ensures
        (cmp_internal_key_spec(ak, aseq, bk, bseq) < 0
            && cmp_internal_key_spec(bk, bseq, ck, cseq) < 0)
            ==> cmp_internal_key_spec(ak, aseq, ck, cseq) < 0,
        (cmp_internal_key_spec(ak, aseq, bk, bseq) <= 0
            && cmp_internal_key_spec(bk, bseq, ck, cseq) <= 0)
            ==> cmp_internal_key_spec(ak, aseq, ck, cseq) <= 0,
        (cmp_internal_key_spec(ak, aseq, bk, bseq) <= 0
            && cmp_internal_key_spec(bk, bseq, ck, cseq) < 0)
            ==> cmp_internal_key_spec(ak, aseq, ck, cseq) < 0,
        (cmp_internal_key_spec(ak, aseq, bk, bseq) < 0
            && cmp_internal_key_spec(bk, bseq, ck, cseq) <= 0)
            ==> cmp_internal_key_spec(ak, aseq, ck, cseq) < 0,
{
    lemma_cmp_bytes_trans(ak, bk, ck);
    lemma_cmp_bytes_eq_iff(ak, bk);
    lemma_cmp_bytes_eq_iff(bk, ck);
    lemma_cmp_bytes_eq_iff(ak, ck);
    lemma_cmp_bytes_bounds(ak, bk);
    lemma_cmp_bytes_bounds(bk, ck);
}

proof fn lemma_cmp_internal_key_antisym(
    ak: Seq<u8>, aseq: u64,
    bk: Seq<u8>, bseq: u64,
)
    ensures
        cmp_internal_key_spec(ak, aseq, bk, bseq) == -cmp_internal_key_spec(bk, bseq, ak, aseq),
{
    lemma_cmp_bytes_antisym(ak, bk);
}

/// Executive lexicographic byte comparison matching Rust's `[u8]::cmp`.
#[inline]
pub fn cmp_bytes(a: &[u8], b: &[u8]) -> (ord: i8)
    ensures
        ord as int == cmp_bytes_spec(a@, b@),
{
    let limit = if a.len() < b.len() { a.len() } else { b.len() };
    let mut i: usize = 0;
    proof {
        assert(a@.skip(0) =~= a@);
        assert(b@.skip(0) =~= b@);
    }
    while i < limit
        invariant
            0 <= i <= limit,
            limit == (if a.len() < b.len() { a.len() } else { b.len() }),
            forall|k: int| 0 <= k < i ==> a@[k] == b@[k],
            cmp_bytes_spec(a@, b@) == cmp_bytes_spec(a@.skip(i as int), b@.skip(i as int)),
        decreases limit - i,
    {
        if a[i] < b[i] {
            proof {
                assert(a@.skip(i as int)[0] == a@[i as int]);
                assert(b@.skip(i as int)[0] == b@[i as int]);
            }
            return -1;
        }
        if a[i] > b[i] {
            proof {
                assert(a@.skip(i as int)[0] == a@[i as int]);
                assert(b@.skip(i as int)[0] == b@[i as int]);
            }
            return 1;
        }
        proof {
            assert(a@.skip(i as int)[0] == a@[i as int]);
            assert(b@.skip(i as int)[0] == b@[i as int]);
            assert(a@.skip(i as int).skip(1) =~= a@.skip((i + 1) as int));
            assert(b@.skip(i as int).skip(1) =~= b@.skip((i + 1) as int));
        }
        i = i + 1;
    }
    proof {
        if a.len() == b.len() {
            assert(a@.skip(i as int).len() == 0);
            assert(b@.skip(i as int).len() == 0);
        } else if a.len() < b.len() {
            assert(a@.skip(i as int).len() == 0);
            assert(b@.skip(i as int).len() > 0);
        } else {
            assert(a@.skip(i as int).len() > 0);
            assert(b@.skip(i as int).len() == 0);
        }
    }
    if a.len() < b.len() { -1 } else if a.len() > b.len() { 1 } else { 0 }
}

/// Executive MVCC comparator `(user_key ASC, seq_no DESC)`.
#[inline]
pub fn cmp_internal_key(a_key: &[u8], a_seq: u64, b_key: &[u8], b_seq: u64) -> (ord: i8)
    ensures
        ord as int == cmp_internal_key_spec(a_key@, a_seq, b_key@, b_seq),
{
    let kc = cmp_bytes(a_key, b_key);
    if kc != 0 {
        kc
    } else if b_seq < a_seq {
        -1
    } else if b_seq > a_seq {
        1
    } else {
        0
    }
}

// ---------------------------------------------------------------------------
// 3. Raw `OIFSSST2` header & record-header parsing (overflow/bounds safety)
// ---------------------------------------------------------------------------

#[inline]
pub fn u16_le(b0: u8, b1: u8) -> u16 {
    (b0 as u16) | ((b1 as u16) << 8)
}

/// Validates an `OIFSSST2` data block trailer against `expected_len` (without CRC check)
/// and returns `(entry_count, num_restarts, restart_interval, restarts_start)`.
#[inline]
pub fn validate_v2_block_header_with_size(
    block: &[u8],
    expected_len: usize,
) -> (res: Result<(usize, usize, usize, usize), u8>)
    ensures
        match res {
            Ok((entry_count, num_restarts, restart_interval, restarts_start)) => {
                block.len() == expected_len
                    && expected_len > SST_V2_BLOCK_TRAILER_SIZE
                    && entry_count >= 1
                    && num_restarts >= 1
                    && restart_interval >= 1
                    && num_restarts <= entry_count
                    && restarts_start >= SST_V2_RECORD_HEADER_SIZE
                    && restarts_start + num_restarts * 2 == expected_len - SST_V2_BLOCK_TRAILER_SIZE
                    && restarts_start + num_restarts * 2 <= block.len()
                    && entry_count * SST_V2_RECORD_HEADER_SIZE <= restarts_start
            }
            Err(_) => true,
        },
{
    if block.len() != expected_len || expected_len <= SST_V2_BLOCK_TRAILER_SIZE {
        return Err(1);
    }
    let tr = expected_len - SST_V2_BLOCK_TRAILER_SIZE;
    let entry_count = u16_le(block[tr], block[tr + 1]) as usize;
    let num_restarts = u16_le(block[tr + 2], block[tr + 3]) as usize;
    let restart_interval = u16_le(block[tr + 4], block[tr + 5]) as usize;
    let block_flags = u16_le(block[tr + 6], block[tr + 7]);
    if entry_count == 0 || num_restarts == 0 || restart_interval == 0 {
        return Err(2);
    }
    if block_flags != 1 {
        return Err(3);
    }
    if num_restarts > entry_count {
        return Err(4);
    }
    // Note: num_restarts <= u16::MAX (65535), so `num_restarts * 2` never overflows `usize`.
    let restarts_bytes = num_restarts * 2;
    if tr < restarts_bytes {
        return Err(5);
    }
    let restarts_start = tr - restarts_bytes;
    if restarts_start < SST_V2_RECORD_HEADER_SIZE {
        return Err(6);
    }
    // Note: entry_count <= u16::MAX, SST_V2_RECORD_HEADER_SIZE == 15 -> product <= 983,025.
    if entry_count * SST_V2_RECORD_HEADER_SIZE > restarts_start {
        return Err(7);
    }
    Ok((entry_count, num_restarts, restart_interval, restarts_start))
}

/// Validates and decodes the bounds of an `OIFSSST2` record header at `off` within `limit`.
/// Returns `(shared_len, unshared_len, key_off, key_end, val_end)`.
#[inline]
pub fn decode_v2_record_header_bounds(
    block: &[u8],
    off: usize,
    limit: usize,
) -> (res: Result<(usize, usize, usize, usize, usize), u8>)
    requires
        limit <= block.len(),
    ensures
        match res {
            Ok((shared_len, unshared_len, key_off, key_end, val_end)) => {
                off + SST_V2_RECORD_HEADER_SIZE == key_off
                    && key_off + unshared_len == key_end
                    && key_end <= val_end
                    && val_end <= limit
                    && limit <= block.len()
                    && shared_len + unshared_len <= MAX_KEY_BYTES
            }
            Err(_) => true,
        },
{
    if off > usize::MAX - SST_V2_RECORD_HEADER_SIZE {
        return Err(1);
    }
    let hdr_end = off + SST_V2_RECORD_HEADER_SIZE;
    if hdr_end > limit {
        return Err(2);
    }
    let shared_len = u16_le(block[off + 9], block[off + 10]) as usize;
    let unshared_len = u16_le(block[off + 11], block[off + 12]) as usize;
    let val_len = u16_le(block[off + 13], block[off + 14]) as usize;
    let total_klen = shared_len + unshared_len;
    if total_klen > MAX_KEY_BYTES {
        return Err(3);
    }
    if hdr_end > usize::MAX - unshared_len {
        return Err(4);
    }
    let key_end = hdr_end + unshared_len;
    if key_end > usize::MAX - val_len {
        return Err(5);
    }
    let val_end = key_end + val_len;
    if val_end > limit {
        return Err(6);
    }
    Ok((shared_len, unshared_len, hdr_end, key_end, val_end))
}

// ---------------------------------------------------------------------------
// 4. Intra-block `OIFSSST2` Prefix-Restart Binary Search + MVCC Scan
// ---------------------------------------------------------------------------

/// A decoded prefix-compressed record in a block.
#[cfg_attr(not(verus_keep_ghost), derive(Debug, Clone, PartialEq, Eq))]
pub struct EncodedEntry {
    pub seq_no: u64,
    pub shared_len: usize,
    pub unshared: Vec<u8>,
}

/// Spec-level prefix-key decoder reconstructing entry `idx`'s full user key.
pub open spec fn decode_entry_key(entries: Seq<EncodedEntry>, idx: int) -> Seq<u8>
    decreases idx,
{
    if idx <= 0 || idx >= entries.len() {
        if entries.len() > 0 { entries[0].unshared@ } else { Seq::empty() }
    } else if entries[idx].shared_len == 0 {
        entries[idx].unshared@
    } else {
        decode_entry_key(entries, idx - 1).take(entries[idx].shared_len as int)
            + entries[idx].unshared@
    }
}

/// Spec-level decoding of a prefix-compressed block into `(user_key, seq_no)` pairs.
#[verifier::opaque]
pub open spec fn decode_entries(entries: Seq<EncodedEntry>) -> Seq<(Seq<u8>, u64)> {
    Seq::new(entries.len(), |i: int| (decode_entry_key(entries, i), entries[i].seq_no))
}

/// True iff `enc[i]` encodes `full[i]` via prefix compression relative to `full[i - 1]`,
/// and every restart point `r * restart_interval` has `shared_len == 0`.
pub open spec fn valid_prefix_block(
    enc: Seq<EncodedEntry>,
    full: Seq<(Seq<u8>, u64)>,
    restart_interval: int,
    num_restarts: int,
) -> bool {
    enc.len() >= 1
        && enc.len() == full.len()
        && restart_interval >= 1
        && num_restarts >= 1
        && num_restarts == (enc.len() + restart_interval - 1) / restart_interval
        // Strictly ascending by MVCC internal key `(user_key ASC, seq_no DESC)`.
        && (forall|i: int, j: int|
            0 <= i < j < full.len()
            ==> #[trigger] cmp_internal_key_spec(full[i].0, full[i].1, full[j].0, full[j].1) < 0)
        // Prefix-compression fidelity for every entry.
        && (forall|i: int| 0 <= i < enc.len() ==> {
            let e = #[trigger] enc[i];
            e.seq_no == full[i].1
            && (if i % restart_interval == 0 {
                    e.shared_len == 0 && e.unshared@ =~= full[i].0
                } else {
                    e.shared_len <= full[i - 1].0.len()
                    && full[i].0 =~= full[i - 1].0.take(e.shared_len as int) + e.unshared@
                })
        })
}

/// Helper: `sorted` sequence implies `cmp(a, b) <= 0` for `i <= j`.
proof fn lemma_sorted_le(full: Seq<(Seq<u8>, u64)>, i: int, j: int)
    requires
        0 <= i <= j < full.len(),
        forall|a: int, b: int|
            0 <= a < b < full.len()
            ==> #[trigger] cmp_internal_key_spec(full[a].0, full[a].1, full[b].0, full[b].1) < 0,
    ensures
        cmp_internal_key_spec(full[i].0, full[i].1, full[j].0, full[j].1) <= 0,
{
    if i == j {
        lemma_cmp_bytes_eq_iff(full[i].0, full[i].0);
    } else {
        assert(cmp_internal_key_spec(full[i].0, full[i].1, full[j].0, full[j].1) < 0);
    }
}

/// True iff `idx` is the newest visible entry for `target_key` at snapshot `read_seq`.
pub open spec fn is_newest_visible(
    full: Seq<(Seq<u8>, u64)>,
    idx: int,
    target_key: Seq<u8>,
    read_seq: u64,
) -> bool {
    0 <= idx < full.len()
        && full[idx].0 =~= target_key
        && full[idx].1 <= read_seq
        && (forall|j: int| 0 <= j < full.len() && full[j].0 =~= target_key && full[j].1 <= read_seq
            ==> #[trigger] full[j].1 <= full[idx].1)
}

/// Reconstructs `full[i].0` from previous key `prev` and `enc[i]`.
pub fn reconstruct_key(prev: &[u8], entry: &EncodedEntry) -> (next: Vec<u8>)
    requires
        entry.shared_len <= prev.len(),
    ensures
        next@ =~= prev@.take(entry.shared_len as int) + entry.unshared@,
{
    let mut out: Vec<u8> = Vec::new();
    let mut i: usize = 0;
    while i < entry.shared_len
        invariant
            0 <= i <= entry.shared_len,
            entry.shared_len <= prev.len(),
            out@ =~= prev@.take(i as int),
        decreases entry.shared_len - i,
    {
        out.push(prev[i]);
        i = i + 1;
    }
    let mut j: usize = 0;
    while j < entry.unshared.len()
        invariant
            0 <= j <= entry.unshared.len(),
            out@ =~= prev@.take(entry.shared_len as int) + entry.unshared@.take(j as int),
        decreases entry.unshared.len() - j,
    {
        out.push(entry.unshared[j]);
        j = j + 1;
    }
    proof {
        assert(entry.unshared@.take(entry.unshared.len() as int) =~= entry.unshared@);
    }
    out
}

/// Binary search over restart points + linear prefix reconstruction & MVCC scan.
/// Proven sound, newest-visible-maximal, and complete for **unbounded** entry counts,
/// restart intervals, and key lengths.
pub fn search_v2_block(
    enc: &[EncodedEntry],
    restart_interval: usize,
    num_restarts: usize,
    target_key: &[u8],
    read_seq: u64,
) -> (res: Option<usize>)
    requires
        valid_prefix_block(enc@, decode_entries(enc@), restart_interval as int, num_restarts as int),
    ensures
        ({
            let full = decode_entries(enc@);
            match res {
                Some(idx) => is_newest_visible(full, idx as int, target_key@, read_seq),
                None => forall|j: int| 0 <= j < full.len()
                    ==> !(#[trigger] full[j].0 =~= target_key@ && full[j].1 <= read_seq),
            }
        }),
{
    let ghost full = decode_entries(enc@);

    // Phase 1: Binary search over restart points (`r * restart_interval`, `shared_len == 0`).
    let mut lo: usize = 0;
    let mut hi: usize = num_restarts;
    proof {
        assert forall|r: int| 0 <= r < num_restarts implies
            0 <= #[trigger] (r * (restart_interval as int)) < enc.len()
            && (r * (restart_interval as int)) % (restart_interval as int) == 0
        by {
            assert(0 <= r * (restart_interval as int) < enc.len()) by (nonlinear_arith)
                requires
                    restart_interval >= 1,
                    num_restarts == (enc.len() + restart_interval - 1) / (restart_interval as int),
                    0 <= r < num_restarts;
            lemma_mod_multiples_basic(r, restart_interval as int);
        }
    }
    while lo < hi
        invariant
            valid_prefix_block(enc@, full, restart_interval as int, num_restarts as int),
            0 <= lo <= hi <= num_restarts,
            // Every restart strictly below `lo` is `<= (target_key, read_seq)`.
            forall|r: int| 0 <= r < lo ==>
                #[trigger] cmp_internal_key_spec(
                    full[r * (restart_interval as int)].0,
                    full[r * (restart_interval as int)].1,
                    target_key@,
                    read_seq,
                ) <= 0,
            // Every restart at or above `hi` is `> (target_key, read_seq)`.
            forall|r: int| hi <= r < num_restarts ==>
                #[trigger] cmp_internal_key_spec(
                    full[r * (restart_interval as int)].0,
                    full[r * (restart_interval as int)].1,
                    target_key@,
                    read_seq,
                ) > 0,
        decreases hi - lo,
    {
        let mid = lo + (hi - lo) / 2;
        proof {
            assert(0 <= (mid as int) * (restart_interval as int) < enc.len()) by (nonlinear_arith)
                requires
                    restart_interval >= 1,
                    num_restarts == (enc.len() + restart_interval - 1) / (restart_interval as int),
                    0 <= mid < num_restarts;
            lemma_mod_multiples_basic(mid as int, restart_interval as int);
        }
        let rec_idx = mid * restart_interval;
        proof {
            let e = enc@[rec_idx as int];
            assert(e.shared_len == 0);
            assert(e.unshared@ =~= full[rec_idx as int].0);
        }
        let ord = cmp_internal_key(&enc[rec_idx].unshared, enc[rec_idx].seq_no, target_key, read_seq);
        if ord <= 0 {
            proof {
                assert forall|r: int| 0 <= r < mid + 1 implies
                    #[trigger] cmp_internal_key_spec(
                        full[r * (restart_interval as int)].0,
                        full[r * (restart_interval as int)].1,
                        target_key@,
                        read_seq,
                    ) <= 0
                by {
                    if r < lo {
                        // from invariant
                    } else if r == mid {
                        // from ord <= 0
                    } else {
                        let ri = r * (restart_interval as int);
                        let mi = (mid as int) * (restart_interval as int);
                        assert(0 <= r * (restart_interval as int) && r * (restart_interval as int) < (mid as int) * (restart_interval as int)) by (nonlinear_arith)
                            requires restart_interval >= 1 && 0 <= r < mid;
                        lemma_sorted_le(full, ri, mi);
                        lemma_cmp_internal_key_trans(full[ri].0, full[ri].1, full[mi].0, full[mi].1, target_key@, read_seq);
                    }
                }
            }
            lo = mid + 1;
        } else {
            proof {
                assert forall|r: int| mid <= r < num_restarts implies
                    #[trigger] cmp_internal_key_spec(
                        full[r * (restart_interval as int)].0,
                        full[r * (restart_interval as int)].1,
                        target_key@,
                        read_seq,
                    ) > 0
                by {
                    if r >= hi {
                        // from invariant
                    } else if r == mid {
                        // from ord > 0
                    } else {
                        let mi = (mid as int) * (restart_interval as int);
                        let ri = r * (restart_interval as int);
                        assert(0 <= (mid as int) * (restart_interval as int) && (mid as int) * (restart_interval as int) < r * (restart_interval as int) && r * (restart_interval as int) < enc.len()) by (nonlinear_arith)
                            requires
                                restart_interval >= 1,
                                num_restarts == (enc.len() + restart_interval - 1) / (restart_interval as int),
                                mid < r < num_restarts;
                        lemma_sorted_le(full, mi, ri);
                        lemma_cmp_internal_key_antisym(full[mi].0, full[mi].1, target_key@, read_seq);
                        lemma_cmp_internal_key_antisym(full[ri].0, full[ri].1, target_key@, read_seq);
                        lemma_cmp_internal_key_trans(target_key@, read_seq, full[mi].0, full[mi].1, full[ri].0, full[ri].1);
                    }
                }
            }
            hi = mid;
        }
    }

    let r_start: usize = if lo == 0 { 0 } else { lo - 1 };
    proof {
        assert(0 <= (r_start as int) * (restart_interval as int) < enc.len()) by (nonlinear_arith)
            requires
                restart_interval >= 1,
                num_restarts == (enc.len() + restart_interval - 1) / (restart_interval as int),
                0 <= r_start < num_restarts;
        lemma_mod_multiples_basic(r_start as int, restart_interval as int);
    }
    let start_entry_idx: usize = r_start * restart_interval;
    proof {
        assert(r_start < num_restarts);
        assert(start_entry_idx < enc.len());
        assert forall|j: int| 0 <= j < start_entry_idx
            implies !(#[trigger] full[j].0 =~= target_key@ && full[j].1 <= read_seq)
        by {
            assert(lo > 0);
            let st = start_entry_idx as int;
            assert(cmp_internal_key_spec(full[st].0, full[st].1, target_key@, read_seq) <= 0);
            assert(cmp_internal_key_spec(full[j].0, full[j].1, full[st].0, full[st].1) < 0);
            lemma_cmp_internal_key_trans(full[j].0, full[j].1, full[st].0, full[st].1, target_key@, read_seq);
            assert(cmp_internal_key_spec(full[j].0, full[j].1, target_key@, read_seq) < 0);
            if full[j].0 =~= target_key@ {
                lemma_cmp_bytes_eq_iff(full[j].0, target_key@);
                assert(full[j].1 > read_seq);
            }
        }
    }

    // Phase 2: Linear prefix reconstruction + MVCC scan starting at `start_entry_idx`.
    let mut cur_key: Vec<u8> = Vec::new();
    let mut idx: usize = start_entry_idx;
    while idx < enc.len()
        invariant
            full == decode_entries(enc@),
            valid_prefix_block(enc@, full, restart_interval as int, num_restarts as int),
            start_entry_idx <= idx <= enc.len(),
            idx == start_entry_idx ==> (idx as int) % (restart_interval as int) == 0,
            idx > start_entry_idx ==> cur_key@ =~= full[idx - 1].0,
            forall|j: int| 0 <= j < idx ==> !(#[trigger] full[j].0 =~= target_key@ && full[j].1 <= read_seq),
        decreases enc.len() - idx,
    {
        proof {
            let e = enc@[idx as int];
            if (idx as int) % (restart_interval as int) == 0 {
                assert(e.shared_len == 0);
            } else {
                assert(idx > start_entry_idx);
                assert(e.shared_len <= full[idx - 1].0.len());
                assert(cur_key@ =~= full[idx - 1].0);
            }
        }
        let next_key = reconstruct_key(&cur_key, &enc[idx]);
        proof {
            let e = enc@[idx as int];
            if (idx as int) % (restart_interval as int) == 0 {
                assert(cur_key@.take(0) =~= Seq::<u8>::empty());
                assert(next_key@ =~= e.unshared@);
                assert(next_key@ =~= full[idx as int].0);
            } else {
                assert(next_key@ =~= full[idx as int].0);
            }
        }
        let kc = cmp_bytes(&next_key, target_key);
        if kc == 0 {
            proof { lemma_cmp_bytes_eq_iff(full[idx as int].0, target_key@); }
            if enc[idx].seq_no <= read_seq {
                proof {
                    assert forall|j: int|
                        0 <= j < full.len() && full[j].0 =~= target_key@ && full[j].1 <= read_seq
                        implies #[trigger] full[j].1 <= full[idx as int].1
                    by {
                        if j < idx {
                            assert(false);
                        } else if j == idx {
                            assert(full[j].1 == full[idx as int].1);
                        } else {
                            assert(cmp_internal_key_spec(
                                full[idx as int].0, full[idx as int].1,
                                full[j].0, full[j].1
                            ) < 0);
                            lemma_cmp_bytes_eq_iff(full[idx as int].0, full[j].0);
                            assert(full[j].1 < full[idx as int].1);
                        }
                    }
                }
                return Some(idx);
            }
        } else if kc > 0 {
            proof {
                assert forall|j: int| 0 <= j < full.len()
                    implies !(#[trigger] full[j].0 =~= target_key@ && full[j].1 <= read_seq)
                by {
                    if j >= idx {
                        lemma_sorted_le(full, idx as int, j);
                        lemma_cmp_bytes_bounds(full[idx as int].0, full[j].0);
                        lemma_cmp_bytes_trans(target_key@, full[idx as int].0, full[j].0);
                        lemma_cmp_bytes_antisym(full[idx as int].0, target_key@);
                        assert(cmp_bytes_spec(target_key@, full[j].0) < 0);
                        lemma_cmp_bytes_eq_iff(full[j].0, target_key@);
                        if full[j].0 =~= target_key@ {
                            lemma_cmp_bytes_antisym(target_key@, full[j].0);
                            assert(false);
                        }
                    }
                }
            }
            return None;
        }
        proof {
            if kc < 0 {
                lemma_cmp_bytes_eq_iff(full[idx as int].0, target_key@);
                assert(!(full[idx as int].0 =~= target_key@));
            } else {
                assert(full[idx as int].1 > read_seq);
            }
        }
        cur_key = next_key;
        idx = idx + 1;
    }

    None
}

// ---------------------------------------------------------------------------
// 5. Cross-block MVCC Fence-Table Search (shared directly with `src/kv/sst.rs`)
// ---------------------------------------------------------------------------

/// Fence entry describing the first MVCC internal key of an SSTable data block.
#[cfg_attr(not(verus_keep_ghost), derive(Debug, Clone, PartialEq, Eq))]
pub struct Fence {
    pub user_key: Vec<u8>,
    pub seq_no: u64,
    pub continues_prev_key: bool,
}

pub open spec fn entry_lt(entries: Seq<(Seq<u8>, u64)>, i: int, j: int) -> bool {
    cmp_internal_key_spec(entries[i].0, entries[i].1, entries[j].0, entries[j].1) < 0
}

pub open spec fn strict_step(block_start: Seq<int>, b: int) -> bool {
    block_start[b] < block_start[b + 1]
}

pub open spec fn fence_cmp(f: Fence, k: Seq<u8>, s: u64) -> int {
    cmp_internal_key_spec(f.user_key@, f.seq_no, k, s)
}

pub open spec fn fences_sorted(fences: Seq<Fence>) -> bool {
    forall|a: int, b: int|
        0 <= a < b < fences.len()
        ==> cmp_internal_key_spec(
            (#[trigger] fences[a]).user_key@, fences[a].seq_no,
            (#[trigger] fences[b]).user_key@, fences[b].seq_no,
        ) < 0
}

/// Models an SSTable of `B >= 1` non-empty blocks flattened into `all_entries`.
/// `block_start[b]` is the starting index in `all_entries` of block `b`,
/// and `fences[b] == all_entries[block_start[b]]`.
pub open spec fn valid_fence_table(
    fences: Seq<Fence>,
    max_key: Seq<u8>,
    block_start: Seq<int>,
    all_entries: Seq<(Seq<u8>, u64)>,
) -> bool {
    fences.len() >= 1
        && block_start.len() == fences.len() + 1
        && block_start[0] == 0
        && block_start[fences.len() as int] == all_entries.len()
        && all_entries.len() >= 1
        && max_key =~= all_entries[all_entries.len() - 1].0
        && (forall|b: int| 0 <= b < fences.len() ==> #[trigger] strict_step(block_start, b))
        && (forall|b: int| 0 <= b < fences.len() ==> {
            let f = #[trigger] fences[b];
            f.user_key@ == all_entries[block_start[b]].0
            && f.seq_no == all_entries[block_start[b]].1
        })
        && (forall|i: int, j: int|
            0 <= i < j < all_entries.len()
            ==> #[trigger] entry_lt(all_entries, i, j))
}

pub open spec fn find_block_mvcc_post(
    fences: Seq<Fence>,
    max_key: Seq<u8>,
    target_key: Seq<u8>,
    read_seq: u64,
    res: Option<(usize, usize)>,
) -> bool {
    if fences.len() == 0
        || cmp_bytes_spec(target_key, fences[0].user_key@) < 0
        || cmp_bytes_spec(target_key, max_key) > 0
    {
        res is None
    } else {
        match res {
            None => false,
            Some((start, end)) => {
                start <= end && end < fences.len() && end <= start + 1
                    && (if fence_cmp(fences[0], target_key, read_seq) > 0 {
                        start == 0 && end == 0
                    } else {
                        (forall|r: int| 0 <= r <= start ==> #[trigger] fence_cmp(fences[r], target_key, read_seq) <= 0)
                        && (forall|r: int| start < r < fences.len() ==> #[trigger] fence_cmp(fences[r], target_key, read_seq) > 0)
                        && end == (if start + 1 < fences.len()
                            && cmp_bytes_spec(fences[start + 1].user_key@, target_key) == 0
                        {
                            start + 1
                        } else {
                            start as int
                        })
                    })
            }
        }
    }
}

proof fn lemma_entry_le(all_entries: Seq<(Seq<u8>, u64)>, i: int, j: int)
    requires
        0 <= i <= j < all_entries.len(),
        forall|a: int, b: int| 0 <= a < b < all_entries.len() ==> #[trigger] entry_lt(all_entries, a, b),
    ensures
        cmp_internal_key_spec(all_entries[i].0, all_entries[i].1, all_entries[j].0, all_entries[j].1) <= 0,
        i < j ==> cmp_internal_key_spec(all_entries[i].0, all_entries[i].1, all_entries[j].0, all_entries[j].1) < 0,
{
    if i == j {
        lemma_cmp_bytes_eq_iff(all_entries[i].0, all_entries[i].0);
    } else {
        assert(entry_lt(all_entries, i, j));
    }
}

proof fn lemma_fences_sorted(
    fences: Seq<Fence>,
    max_key: Seq<u8>,
    block_start: Seq<int>,
    all_entries: Seq<(Seq<u8>, u64)>,
)
    requires
        valid_fence_table(fences, max_key, block_start, all_entries),
    ensures
        fences_sorted(fences),
{
    assert forall|a: int, b: int|
        0 <= a < b < fences.len()
        implies cmp_internal_key_spec(
            (#[trigger] fences[a]).user_key@, fences[a].seq_no,
            (#[trigger] fences[b]).user_key@, fences[b].seq_no,
        ) < 0
    by {
        let ba = block_start[a];
        let bb = block_start[b];
        lemma_block_start_mono(block_start, 0, a);
        lemma_block_start_mono(block_start, a, b);
        lemma_block_start_mono(block_start, b, fences.len() as int);
        assert(0 <= ba < bb < all_entries.len());
        lemma_entry_le(all_entries, ba, bb);
    }
}

proof fn lemma_block_start_mono(block_start: Seq<int>, i: int, j: int)
    requires
        0 <= i <= j < block_start.len(),
        forall|b: int| 0 <= b < block_start.len() - 1 ==> #[trigger] strict_step(block_start, b),
    ensures
        i == j ==> block_start[i] == block_start[j],
        i < j ==> block_start[i] < block_start[j],
    decreases j - i,
{
    if i < j {
        lemma_block_start_mono(block_start, i, j - 1);
        assert(strict_step(block_start, j - 1));
    }
}

proof fn lemma_find_block_containing(block_start: Seq<int>, idx: int)
    requires
        block_start.len() >= 2,
        block_start[0] == 0,
        0 <= idx < block_start[block_start.len() - 1],
        forall|b: int| 0 <= b < block_start.len() - 1 ==> #[trigger] strict_step(block_start, b),
    ensures
        exists|b: int| 0 <= b < block_start.len() - 1 && #[trigger] block_start[b] <= idx < block_start[b + 1],
    decreases block_start.len(),
{
    let last = block_start.len() - 2;
    if idx >= block_start[last] {
        assert(block_start[last] <= idx < block_start[last + 1]);
    } else {
        assert forall|b: int| 0 <= b < block_start.len() - 2 implies #[trigger] strict_step(block_start.take(block_start.len() - 1), b) by {
            assert(strict_step(block_start, b));
        }
        lemma_find_block_containing(block_start.take(block_start.len() - 1), idx);
    }
}

/// Binary searches sorted MVCC fences for the first fence strictly greater than
/// `(target_key, read_seq)`.
pub fn partition_fences(fences: &[Fence], target_key: &[u8], read_seq: u64) -> (lo: usize)
    requires
        fences_sorted(fences@),
    ensures
        lo <= fences.len(),
        forall|r: int| 0 <= r < lo ==> #[trigger] fence_cmp(fences@[r], target_key@, read_seq) <= 0,
        forall|r: int| lo <= r < fences.len() ==> #[trigger] fence_cmp(fences@[r], target_key@, read_seq) > 0,
{
    let mut lo: usize = 0;
    let mut hi: usize = fences.len();
    while lo < hi
        invariant
            0 <= lo <= hi <= fences.len(),
            fences_sorted(fences@),
            forall|r: int| 0 <= r < lo ==> #[trigger] fence_cmp(fences@[r], target_key@, read_seq) <= 0,
            forall|r: int| hi <= r < fences.len() ==> #[trigger] fence_cmp(fences@[r], target_key@, read_seq) > 0,
        decreases hi - lo,
    {
        let mid = lo + (hi - lo) / 2;
        if cmp_internal_key(&fences[mid].user_key, fences[mid].seq_no, target_key, read_seq) <= 0 {
            proof {
                assert forall|r: int| 0 <= r < mid + 1 implies
                    #[trigger] fence_cmp(fences@[r], target_key@, read_seq) <= 0
                by {
                    if r < lo {
                    } else if r == mid {
                    } else {
                        assert(cmp_internal_key_spec(
                            fences@[r].user_key@, fences@[r].seq_no,
                            fences@[mid as int].user_key@, fences@[mid as int].seq_no,
                        ) < 0);
                        lemma_cmp_internal_key_trans(
                            fences@[r].user_key@, fences@[r].seq_no,
                            fences@[mid as int].user_key@, fences@[mid as int].seq_no,
                            target_key@, read_seq,
                        );
                    }
                }
            }
            lo = mid + 1;
        } else {
            proof {
                assert forall|r: int| mid <= r < fences.len() implies
                    #[trigger] fence_cmp(fences@[r], target_key@, read_seq) > 0
                by {
                    if r >= hi {
                    } else if r == mid {
                    } else {
                        assert(cmp_internal_key_spec(
                            fences@[mid as int].user_key@, fences@[mid as int].seq_no,
                            fences@[r].user_key@, fences@[r].seq_no,
                        ) < 0);
                        lemma_cmp_internal_key_antisym(fences@[mid as int].user_key@, fences@[mid as int].seq_no, target_key@, read_seq);
                        lemma_cmp_internal_key_antisym(fences@[r].user_key@, fences@[r].seq_no, target_key@, read_seq);
                        lemma_cmp_internal_key_trans(
                            target_key@, read_seq,
                            fences@[mid as int].user_key@, fences@[mid as int].seq_no,
                            fences@[r].user_key@, fences@[r].seq_no,
                        );
                    }
                }
            }
            hi = mid;
        }
    }
    lo
}

/// Returns the inclusive O(1) block index range `[start..=end]` (at most 2 blocks)
/// that can contain the newest visible entry for `(target_key, <= read_seq)` in
/// MVCC `(user_key ASC, seq_no DESC)` order, or `None` if outside `[min_key, max_key]`.
#[inline]
pub fn find_block_mvcc(
    fences: &[Fence],
    max_key: &[u8],
    target_key: &[u8],
    read_seq: u64,
) -> (res: Option<(usize, usize)>)
    requires
        fences_sorted(fences@),
    ensures
        find_block_mvcc_post(fences@, max_key@, target_key@, read_seq, res),
{
    if fences.len() == 0
        || cmp_bytes(target_key, &fences[0].user_key) < 0
        || cmp_bytes(target_key, max_key) > 0
    {
        return None;
    }

    let lo = partition_fences(fences, target_key, read_seq);

    // When `lo == 0`, `fences[0] > (target_key, read_seq)` while `target_key >= fences[0].user_key`,
    // so `fences[0]` already has `user_key == target_key && seq_no < read_seq` and is strictly
    // the newest visible entry (block 0 alone).
    if lo == 0 {
        return Some((0, 0));
    }

    let start: usize = lo - 1;
    // Block `start` starts `<= (target_key, read_seq)`. If the next block `lo` also starts with
    // `user_key == target_key`, its fence is `> (target_key, read_seq)` (i.e. `seq_no < read_seq`),
    // so block `lo` may hold the newest visible entry if block `start` only had `seq_no > read_seq`,
    // and no later block `> lo` can hold a newer visible version.
    let end: usize = if lo < fences.len() && cmp_bytes(&fences[lo].user_key, target_key) == 0 {
        lo
    } else {
        start
    };
    Some((start, end))
}

/// Proves that `find_block_mvcc`'s contract implies full MVCC soundness and
/// newest-visible completeness over any valid flattened SSTable.
pub proof fn lemma_find_block_mvcc_sound_and_complete(
    fences: Seq<Fence>,
    max_key: Seq<u8>,
    block_start: Seq<int>,
    all_entries: Seq<(Seq<u8>, u64)>,
    target_key: Seq<u8>,
    read_seq: u64,
    res: Option<(usize, usize)>,
)
    requires
        valid_fence_table(fences, max_key, block_start, all_entries),
        find_block_mvcc_post(fences, max_key, target_key, read_seq, res),
    ensures
        match res {
            None => forall|j: int| 0 <= j < all_entries.len()
                ==> !(#[trigger] all_entries[j].0 =~= target_key && all_entries[j].1 <= read_seq),
            Some((start, end)) => {
                start <= end && end < fences.len()
                && (forall|idx: int|
                    is_newest_visible(all_entries, idx, target_key, read_seq)
                    ==> exists|b: int|
                        (start as int) <= b <= (end as int)
                        && #[trigger] block_start[b] <= idx < block_start[b + 1])
            }
        },
{
    lemma_fences_sorted(fences, max_key, block_start, all_entries);
    if cmp_bytes_spec(target_key, fences[0].user_key@) < 0
        || cmp_bytes_spec(target_key, max_key) > 0
    {
        assert forall|j: int| 0 <= j < all_entries.len()
            implies !(#[trigger] all_entries[j].0 =~= target_key && all_entries[j].1 <= read_seq)
        by {
            if cmp_bytes_spec(target_key, fences[0].user_key@) < 0 {
                lemma_entry_le(all_entries, 0, j);
                lemma_cmp_bytes_bounds(all_entries[0].0, all_entries[j].0);
                lemma_cmp_bytes_trans(target_key, all_entries[0].0, all_entries[j].0);
                lemma_cmp_bytes_eq_iff(all_entries[j].0, target_key);
                if all_entries[j].0 =~= target_key {
                    lemma_cmp_bytes_antisym(target_key, all_entries[j].0);
                    assert(false);
                }
            } else {
                lemma_entry_le(all_entries, j, all_entries.len() - 1);
                lemma_cmp_bytes_bounds(all_entries[j].0, all_entries[all_entries.len() - 1].0);
                lemma_cmp_bytes_trans(all_entries[j].0, max_key, target_key);
                lemma_cmp_bytes_antisym(target_key, max_key);
                if all_entries[j].0 =~= target_key {
                    lemma_cmp_bytes_eq_iff(all_entries[j].0, target_key);
                    assert(false);
                }
            }
        }
        return;
    }

    let (start, end) = res.unwrap();
    if fence_cmp(fences[0], target_key, read_seq) > 0 {
        assert(all_entries[0].0 == fences[0].user_key@ && all_entries[0].1 == fences[0].seq_no);
        lemma_cmp_bytes_bounds(all_entries[0].0, target_key);
        lemma_cmp_bytes_antisym(target_key, all_entries[0].0);
        lemma_cmp_bytes_eq_iff(all_entries[0].0, target_key);
        assert(all_entries[0].0 =~= target_key);
        assert(all_entries[0].1 < read_seq);
        assert(strict_step(block_start, 0));
        assert forall|idx: int|
            is_newest_visible(all_entries, idx, target_key, read_seq)
            implies exists|b: int|
                0 <= b <= 0
                && #[trigger] block_start[b] <= idx < block_start[b + 1]
        by {
            if idx > 0 {
                lemma_entry_le(all_entries, 0, idx);
                assert(cmp_internal_key_spec(
                    all_entries[0].0, all_entries[0].1,
                    all_entries[idx].0, all_entries[idx].1,
                ) < 0);
                lemma_cmp_bytes_eq_iff(all_entries[idx].0, target_key);
                assert(all_entries[idx].1 < all_entries[0].1);
                assert(false);
            }
            assert(idx == 0);
            assert(block_start[0] <= idx < block_start[1]);
        }
        return;
    }

    assert forall|idx: int|
        is_newest_visible(all_entries, idx, target_key, read_seq)
        implies exists|b: int|
            (start as int) <= b <= (end as int)
            && #[trigger] block_start[b] <= idx < block_start[b + 1]
    by {
        lemma_find_block_containing(block_start, idx);
        let b = choose|b: int| 0 <= b < fences.len() && #[trigger] block_start[b] <= idx < block_start[b + 1];
        if b < start {
            assert(b + 1 <= start);
            let nxt = block_start[b + 1];
            lemma_block_start_mono(block_start, 0, b);
            lemma_block_start_mono(block_start, b + 1, fences.len() as int);
            assert(0 <= idx < nxt < all_entries.len());
            assert(fence_cmp(fences[b + 1], target_key, read_seq) <= 0);
            lemma_entry_le(all_entries, idx, nxt);
            assert(cmp_internal_key_spec(all_entries[idx].0, all_entries[idx].1, all_entries[nxt].0, all_entries[nxt].1) < 0);
            lemma_cmp_internal_key_trans(all_entries[idx].0, all_entries[idx].1, all_entries[nxt].0, all_entries[nxt].1, target_key, read_seq);
            lemma_cmp_bytes_eq_iff(all_entries[idx].0, target_key);
            lemma_cmp_bytes_trans(target_key, all_entries[nxt].0, target_key);
            lemma_cmp_bytes_eq_iff(all_entries[nxt].0, target_key);
            if !(all_entries[nxt].0 =~= target_key) {
                lemma_cmp_bytes_bounds(target_key, all_entries[nxt].0);
                lemma_cmp_bytes_bounds(all_entries[nxt].0, target_key);
                assert(false);
            }
            assert(all_entries[nxt].1 <= read_seq);
            assert(all_entries[idx].1 < all_entries[nxt].1);
            assert(false);
        }
        if b > start {
            let mid_b = block_start[start + 1];
            lemma_block_start_mono(block_start, 0, start + 1);
            lemma_block_start_mono(block_start, start + 1, b);
            lemma_block_start_mono(block_start, b + 1, fences.len() as int);
            assert(0 <= mid_b <= idx < all_entries.len());
            lemma_entry_le(all_entries, mid_b, idx);
            assert(fence_cmp(fences[start + 1], target_key, read_seq) > 0);
            lemma_cmp_bytes_bounds(all_entries[mid_b].0, target_key);
            lemma_cmp_bytes_eq_iff(all_entries[mid_b].0, target_key);
            lemma_cmp_bytes_eq_iff(all_entries[idx].0, target_key);
            assert(all_entries[mid_b].0 =~= target_key);
            if b > start + 1 {
                assert(mid_b < idx);
                assert(cmp_internal_key_spec(all_entries[mid_b].0, all_entries[mid_b].1, all_entries[idx].0, all_entries[idx].1) < 0);
                assert(all_entries[mid_b].1 < read_seq);
                assert(all_entries[idx].1 < all_entries[mid_b].1);
                assert(false);
            }
            assert(b == start + 1);
            assert(end == start + 1);
        }
        assert(start <= b && b <= end);
    }
}

} // verus!

/// Thin `core::cmp::Ordering` adapter over the verified [`cmp_internal_key`].
#[inline]
pub fn cmp_internal_key_ord(
    a_key: &[u8],
    a_seq: u64,
    b_key: &[u8],
    b_seq: u64,
) -> core::cmp::Ordering {
    match cmp_internal_key(a_key, a_seq, b_key, b_seq) {
        -1 => core::cmp::Ordering::Less,
        0 => core::cmp::Ordering::Equal,
        _ => core::cmp::Ordering::Greater,
    }
}

#[cfg(test)]
mod tests {
    extern crate alloc;
    use alloc::{vec, vec::Vec};
    use core::cmp::Ordering;
    use super::*;

    fn fence(k: &[u8], seq_no: u64) -> Fence {
        Fence {
            user_key: k.to_vec(),
            seq_no,
            continues_prev_key: false,
        }
    }

    #[test]
    fn test_cmp_bytes_and_internal_key() {
        assert_eq!(cmp_bytes(b"", b""), 0);
        assert_eq!(cmp_bytes(b"", b"a"), -1);
        assert_eq!(cmp_bytes(b"a", b""), 1);
        assert_eq!(cmp_bytes(b"ab", b"abc"), -1);
        assert_eq!(cmp_bytes(b"abc", b"ab"), 1);
        assert_eq!(cmp_bytes(b"ab", b"ac"), -1);

        assert_eq!(cmp_internal_key_ord(b"k", 20, b"k", 10), Ordering::Less);
        assert_eq!(cmp_internal_key_ord(b"k", 10, b"k", 20), Ordering::Greater);
        assert_eq!(cmp_internal_key_ord(b"k", 10, b"k", 10), Ordering::Equal);
        assert_eq!(cmp_internal_key_ord(b"a", 1, b"b", 999), Ordering::Less);
        assert_eq!(cmp_internal_key_ord(b"b", 999, b"a", 1), Ordering::Greater);
    }

    #[test]
    fn test_validate_v2_block_header_codes() {
        let mut blk = vec![0u8; 64];
        // Trailer at offset 52 (64 - 12): entry_count=2, num_restarts=1, restart_interval=2, flags=1.
        blk[52] = 2;
        blk[54] = 1;
        blk[56] = 2;
        blk[58] = 1;
        assert_eq!(validate_v2_block_header_with_size(&blk, 64), Ok((2, 1, 2, 50)));
        assert_eq!(validate_v2_block_header_with_size(&blk, 32), Err(1));
        assert_eq!(validate_v2_block_header_with_size(&blk[..12], 12), Err(1));

        blk[52] = 0;
        assert_eq!(validate_v2_block_header_with_size(&blk, 64), Err(2));
        blk[52] = 2;

        blk[54] = 0;
        assert_eq!(validate_v2_block_header_with_size(&blk, 64), Err(2));
        blk[54] = 1;

        blk[56] = 0;
        assert_eq!(validate_v2_block_header_with_size(&blk, 64), Err(2));
        blk[56] = 2;

        blk[58] = 2;
        assert_eq!(validate_v2_block_header_with_size(&blk, 64), Err(3));
        blk[58] = 1;

        blk[54] = 3;
        assert_eq!(validate_v2_block_header_with_size(&blk, 64), Err(4));

        // restarts_bytes = 60 > tr = 52
        blk[52] = 30;
        blk[54] = 30;
        assert_eq!(validate_v2_block_header_with_size(&blk, 64), Err(5));

        // restarts_start < SST_V2_RECORD_HEADER_SIZE (52 - 40 = 12 < 15)
        blk[52] = 20;
        blk[54] = 20;
        assert_eq!(validate_v2_block_header_with_size(&blk, 64), Err(6));

        // entry_count * 15 > restarts_start (4 * 15 = 60 > 50)
        blk[52] = 4;
        blk[54] = 1;
        assert_eq!(validate_v2_block_header_with_size(&blk, 64), Err(7));
    }

    #[test]
    fn test_decode_v2_record_header_bounds_codes() {
        let mut blk = vec![0u8; 64];
        // Valid record at off=0: shared=0, unshared=4, val=5 -> key_off=15, key_end=19, val_end=24 <= 50.
        blk[9..11].copy_from_slice(&0u16.to_le_bytes());
        blk[11..13].copy_from_slice(&4u16.to_le_bytes());
        blk[13..15].copy_from_slice(&5u16.to_le_bytes());
        assert_eq!(decode_v2_record_header_bounds(&blk, 0, 50), Ok((0, 4, 15, 19, 24)));
        assert_eq!(decode_v2_record_header_bounds(&blk, usize::MAX - 5, 50), Err(1));
        assert_eq!(decode_v2_record_header_bounds(&blk, 40, 50), Err(2));

        // shared + unshared > MAX_KEY_BYTES (2048): 2045 + 4 = 2049
        blk[9..11].copy_from_slice(&2045u16.to_le_bytes());
        assert_eq!(decode_v2_record_header_bounds(&blk, 0, 50), Err(3));

        // val_end = 59 > limit = 50
        blk[9..11].copy_from_slice(&0u16.to_le_bytes());
        blk[13..15].copy_from_slice(&40u16.to_le_bytes());
        assert_eq!(decode_v2_record_header_bounds(&blk, 0, 50), Err(6));
    }

    #[test]
    fn test_reconstruct_key_and_search_v2_block() {
        let enc: Vec<EncodedEntry> = vec![
            EncodedEntry { seq_no: 20, shared_len: 0, unshared: b"p/a".to_vec() },
            EncodedEntry { seq_no: 15, shared_len: 3, unshared: Vec::new() },
            EncodedEntry { seq_no: 10, shared_len: 0, unshared: b"p/a".to_vec() },
            EncodedEntry { seq_no: 5, shared_len: 3, unshared: Vec::new() },
            EncodedEntry { seq_no: 30, shared_len: 0, unshared: b"p/b".to_vec() },
            EncodedEntry { seq_no: 12, shared_len: 3, unshared: b"c".to_vec() },
        ];
        assert_eq!(reconstruct_key(b"p/a", &enc[1]), b"p/a");
        assert_eq!(reconstruct_key(b"p/b", &enc[5]), b"p/bc");

        assert_eq!(search_v2_block(&enc, 2, 3, b"p/a", 100), Some(0));
        assert_eq!(search_v2_block(&enc, 2, 3, b"p/a", 18), Some(1));
        assert_eq!(search_v2_block(&enc, 2, 3, b"p/a", 12), Some(2));
        assert_eq!(search_v2_block(&enc, 2, 3, b"p/a", 6), Some(3));
        assert_eq!(search_v2_block(&enc, 2, 3, b"p/a", 4), None);
        assert_eq!(search_v2_block(&enc, 2, 3, b"p/b", 30), Some(4));
        assert_eq!(search_v2_block(&enc, 2, 3, b"p/b", 29), None);
        assert_eq!(search_v2_block(&enc, 2, 3, b"p/bc", 20), Some(5));
        assert_eq!(search_v2_block(&enc, 2, 3, b"p/b0", 100), None);
        assert_eq!(search_v2_block(&enc, 2, 3, b"a", 100), None);
        assert_eq!(search_v2_block(&enc, 2, 3, b"z", 100), None);

        // Strict-prefix keys ("a", "ab", "b").
        let pref: Vec<EncodedEntry> = vec![
            EncodedEntry { seq_no: 10, shared_len: 0, unshared: b"a".to_vec() },
            EncodedEntry { seq_no: 10, shared_len: 1, unshared: b"b".to_vec() },
            EncodedEntry { seq_no: 10, shared_len: 0, unshared: b"b".to_vec() },
        ];
        assert_eq!(search_v2_block(&pref, 2, 2, b"a", 10), Some(0));
        assert_eq!(search_v2_block(&pref, 2, 2, b"ab", 10), Some(1));
        assert_eq!(search_v2_block(&pref, 2, 2, b"b", 10), Some(2));
        assert_eq!(search_v2_block(&pref, 2, 2, b"aa", 10), None);
    }

    #[test]
    fn test_find_block_mvcc_cases() {
        let empty: &[Fence] = &[];
        assert_eq!(find_block_mvcc(empty, b"z", b"a", 10), None);

        let fences = vec![
            fence(b"p/a", 50),
            fence(b"p/a", 30),
            fence(b"p/a", 10),
            fence(b"p/b", 40),
        ];
        // Outside [min_key, max_key].
        assert_eq!(find_block_mvcc(&fences, b"p/z", b"o", 100), None);
        assert_eq!(find_block_mvcc(&fences, b"p/z", b"q", 100), None);

        // `lo == 0` -> block 0 alone.
        assert_eq!(find_block_mvcc(&fences, b"p/z", b"p/a", 55), Some((0, 0)));

        // Cross-block same-key (`start = 0, lo = 1`, `fences[1].user_key == "p/a"`).
        assert_eq!(find_block_mvcc(&fences, b"p/z", b"p/a", 40), Some((0, 1)));
        assert_eq!(find_block_mvcc(&fences, b"p/z", b"p/a", 25), Some((1, 2)));

        // Next fence has a different user_key -> single block `[2..=2]`.
        assert_eq!(find_block_mvcc(&fences, b"p/z", b"p/a", 5), Some((2, 2)));

        // Cross-block boundary into last block: block 2 may hold `("p/b", 50..=100)`,
        // block 3 starts at `("p/b", 40)` > `("p/b", 100)`.
        assert_eq!(find_block_mvcc(&fences, b"p/z", b"p/b", 100), Some((2, 3)));
        // Tail key (`lo == fences.len()`): block 3 alone.
        assert_eq!(find_block_mvcc(&fences, b"p/z", b"p/b", 20), Some((3, 3)));
        assert_eq!(find_block_mvcc(&fences, b"p/z", b"p/z", 100), Some((3, 3)));
    }
}
