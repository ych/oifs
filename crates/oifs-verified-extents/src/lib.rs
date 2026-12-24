//! Unbounded Verus formal verification of OIFS's contiguous physical block
//! run coalescer and 3-tier indirect block planner (`#![no_std]`, zero `alloc`,
//! zero runtime dependencies).
//!
//! Used directly by `oifs::shared_volume` so there is zero Spec-Code Drift
//! between the verified implementation and production code.
//!
//! Every property here is verified for **arbitrary** slice lengths, physical
//! block IDs (including `u64::MAX`), block counts, and pointers-per-block
//! values (`1..=MAX_VERIFIED_PPB`, covering `ppb = 511` OIND CRC and
//! `ppb = 512` raw 4 KiB blocks) with **zero** `assume`, `admit`, or
//! `#[verifier::external_body]`.
//!
//! Run via: `./scripts/verus_check.sh`

#![no_std]

#[cfg(verus_keep_ghost)]
use vstd::prelude::*;
#[cfg(not(verus_keep_ghost))]
use verus_builtin_macros::verus;

verus! {

// ---------------------------------------------------------------------------
// 1. Constants
// ---------------------------------------------------------------------------

/// Number of direct block pointers stored inline in every OIFS inode.
pub const DIRECT_BLOCKS: u64 = 10;

/// Maximum verified pointers-per-block value (`4096^3 = 68,719,476,736` fits
/// comfortably in `u64` without overflow, covering `ppb = 511` OIND CRC,
/// `ppb = 512` raw 4 KiB blocks, and up to 32 KiB block sizes).
pub const MAX_VERIFIED_PPB: u64 = 4096;

// ---------------------------------------------------------------------------
// 2. Part A — Contiguous Physical Block Run Coalescer
// ---------------------------------------------------------------------------

/// Contiguous run of physical blocks written with a single positional `pwrite`.
#[cfg_attr(not(verus_keep_ghost), derive(Debug, Clone, Copy, PartialEq, Eq))]
pub struct PhysWriteRun {
    pub start_phys: u64,
    pub logical_start: usize,
    pub count: usize,
}

/// True iff `blocks[logical_start .. logical_start + count]` consists of
/// strictly consecutive physical block IDs starting at `start_phys` without
/// overflowing `u64`.
pub open spec fn is_contiguous_phys_run(
    blocks: Seq<u64>,
    logical_start: int,
    count: int,
    start_phys: u64,
) -> bool {
    0 <= logical_start
        && count >= 1
        && logical_start + count <= blocks.len()
        && (start_phys as int) + (count - 1) <= u64::MAX as int
        && (forall|k: int| 0 <= k < count ==> (#[trigger] blocks[logical_start + k]) as int == (start_phys as int) + k)
}

/// True iff `run` is a valid contiguous physical run AND cannot be extended by
/// including the element immediately after it.
pub open spec fn is_maximal_phys_run(blocks: Seq<u64>, run: PhysWriteRun) -> bool {
    is_contiguous_phys_run(blocks, run.logical_start as int, run.count as int, run.start_phys)
        && ((run.logical_start as int) + (run.count as int) == blocks.len()
            || (run.start_phys as int) + (run.count as int)
                != blocks[(run.logical_start as int) + (run.count as int)] as int)
}

/// Returns the maximal contiguous physical run starting at `cursor`, or `None`
/// if `cursor >= blocks.len()`.
#[inline]
pub fn next_phys_run(blocks: &[u64], cursor: usize) -> (res: Option<PhysWriteRun>)
    ensures
        cursor >= blocks.len() ==> res is None,
        cursor < blocks.len() ==> match res {
            Some(run) =>
                run.logical_start == cursor
                && run.start_phys == blocks@[cursor as int]
                && is_maximal_phys_run(blocks@, run),
            None => false,
        },
{
    if cursor >= blocks.len() {
        return None;
    }
    let first = blocks[cursor];
    let mut count: usize = 1;
    let len = blocks.len();

    while count < len - cursor
        invariant
            cursor < len,
            len == blocks.len(),
            first == blocks@[cursor as int],
            1 <= count <= len - cursor,
            (first as int) + (count - 1) <= u64::MAX as int,
            forall|k: int| 0 <= k < count ==> (#[trigger] blocks@[cursor as int + k]) as int == (first as int) + k,
        decreases len - cursor - count,
    {
        let next_phys = blocks[cursor + count];
        if (count as u64) <= u64::MAX - first && first + (count as u64) == next_phys {
            count += 1;
        } else {
            return Some(PhysWriteRun {
                start_phys: first,
                logical_start: cursor,
                count,
            });
        }
    }

    Some(PhysWriteRun {
        start_phys: first,
        logical_start: cursor,
        count,
    })
}

/// Counts the exact number of maximal contiguous physical runs partitioning `blocks`.
///
/// Proves termination, exact partition conservation over `[0, blocks.len())`,
/// bounds (`1 <= n <= blocks.len()` for non-empty slices), and single-run
/// optimality when the entire slice is contiguous.
#[verifier::rlimit(25)]
pub fn count_phys_runs(blocks: &[u64]) -> (n: usize)
    ensures
        (n == 0) <==> (blocks.len() == 0),
        blocks.len() > 0 ==> 1 <= n <= blocks.len(),
        (blocks.len() > 0 && is_contiguous_phys_run(blocks@, 0, blocks.len() as int, blocks@[0]))
            ==> n == 1,
{
    let mut cursor: usize = 0;
    let mut runs_count: usize = 0;
    let ghost mut seen: Seq<PhysWriteRun> = Seq::empty();

    while cursor < blocks.len()
        invariant
            0 <= cursor <= blocks.len(),
            runs_count <= cursor,
            seen.len() == runs_count,
            (runs_count == 0) <==> (cursor == 0),
            forall|i: int| 0 <= i < seen.len() ==> is_maximal_phys_run(blocks@, #[trigger] seen[i]),
            seen.len() > 0 ==> seen[0].logical_start == 0,
            seen.len() > 0 ==>
                (seen[seen.len() - 1].logical_start as int) + (seen[seen.len() - 1].count as int)
                    == cursor as int,
            forall|i: int| 0 <= i && i + 1 < seen.len() ==>
                ((#[trigger] seen[i]).logical_start as int) + (seen[i].count as int)
                    == seen[i + 1].logical_start as int,
            (blocks.len() > 0
                && is_contiguous_phys_run(blocks@, 0, blocks.len() as int, blocks@[0]))
                ==> (cursor == 0 || (cursor == blocks.len() && runs_count == 1)),
        decreases blocks.len() - cursor,
    {
        if let Some(run) = next_phys_run(blocks, cursor) {
            proof {
                if blocks.len() > 0
                    && is_contiguous_phys_run(blocks@, 0, blocks.len() as int, blocks@[0])
                {
                    assert(cursor == 0);
                    let end = run.logical_start as int + run.count as int;
                    if end < blocks.len() as int {
                        assert(blocks@[0 + end] as int == (blocks@[0] as int) + end);
                        assert(false);
                    }
                }
                seen = seen.push(run);
            }
            cursor += run.count;
            runs_count += 1;
        }
    }

    runs_count
}

// ---------------------------------------------------------------------------
// 3. Part B — 3-Tier Indirect Block Planner & Wire-Loop Equivalence
// ---------------------------------------------------------------------------

/// Spec-level ceiling division `ceil(a / b)` (returns `0` when `a <= 0` or `b <= 0`).
pub open spec fn div_ceil_spec(a: int, b: int) -> int {
    if b <= 0 || a <= 0 {
        0
    } else {
        (a + b - 1) / b
    }
}

/// Number of data blocks addressable by a double-indirect subtree.
pub open spec fn double_cap_spec(ppb: int) -> int {
    ppb * ppb
}

/// Number of data blocks addressable by a triple-indirect subtree.
pub open spec fn triple_cap_spec(ppb: int) -> int {
    ppb * ppb * ppb
}

/// Maximum number of data blocks addressable by an OIFS inode for a given `ppb`.
pub open spec fn max_data_blocks_spec(ppb: int) -> int {
    (DIRECT_BLOCKS as int) + ppb + double_cap_spec(ppb) + triple_cap_spec(ppb)
}

/// Exact number of indirect pointer blocks required to address `data_blocks`
/// data blocks when each indirect block holds `ppb` pointers.
pub open spec fn exact_indirect_blocks_spec(data_blocks: int, ppb: int) -> int {
    if data_blocks <= DIRECT_BLOCKS as int {
        0
    } else {
        let rem1 = data_blocks - (DIRECT_BLOCKS as int);
        if rem1 <= ppb {
            1
        } else {
            let rem2 = rem1 - ppb;
            let dcap = double_cap_spec(ppb);
            if rem2 <= dcap {
                2 + div_ceil_spec(rem2, ppb)
            } else {
                let rem3 = rem2 - dcap;
                3 + ppb + div_ceil_spec(rem3, dcap) + div_ceil_spec(rem3, ppb)
            }
        }
    }
}

proof fn lemma_div_ceil_bounds(a: int, b: int)
    requires
        a >= 0,
        b >= 1,
    ensures
        div_ceil_spec(a, b) >= 0,
        div_ceil_spec(a, b) <= a,
        a == 0 <==> div_ceil_spec(a, b) == 0,
{
    if a > 0 {
        assert((a + b - 1) / b >= 1) by (nonlinear_arith)
            requires a >= 1, b >= 1;
        assert((a + b - 1) / b <= a) by (nonlinear_arith)
            requires a >= 1, b >= 1;
    }
}

pub proof fn lemma_div_ceil_monotone(a1: int, a2: int, b: int)
    requires
        0 <= a1 <= a2,
        b >= 1,
    ensures
        div_ceil_spec(a1, b) <= div_ceil_spec(a2, b),
{
    if a1 == 0 {
        lemma_div_ceil_bounds(a2, b);
    } else {
        assert((a1 + b - 1) / b <= (a2 + b - 1) / b) by (nonlinear_arith)
            requires 1 <= a1 <= a2, b >= 1;
    }
}

proof fn lemma_div_ceil_step(rem: int, cap: int)
    requires
        rem >= 1,
        cap >= 1,
    ensures
        rem <= cap ==> div_ceil_spec(rem, cap) == 1,
        rem > cap ==> div_ceil_spec(rem, cap) == 1 + div_ceil_spec(rem - cap, cap),
{
    if rem <= cap {
        assert((rem + cap - 1) / cap == 1) by (nonlinear_arith)
            requires 1 <= rem <= cap, cap >= 1;
    } else {
        assert((rem + cap - 1) / cap == 1 + ((rem - cap) + cap - 1) / cap) by (nonlinear_arith)
            requires rem > cap, cap >= 1;
    }
}

proof fn lemma_div_ceil_l1_step(rem: int, ppb: int)
    requires
        ppb >= 1,
        rem > ppb * ppb,
    ensures
        div_ceil_spec(rem, ppb) == ppb + div_ceil_spec(rem - ppb * ppb, ppb),
{
    assert((rem + ppb - 1) / ppb == ppb + ((rem - ppb * ppb) + ppb - 1) / ppb) by (nonlinear_arith)
        requires ppb >= 1, rem > ppb * ppb;
}

proof fn lemma_div_ceil_upper_mul(a: int, b: int, m: int)
    requires
        0 <= a,
        b >= 1,
        m >= 0,
        a <= m * b,
    ensures
        div_ceil_spec(a, b) <= m,
{
    if a > 0 {
        assert((a + b - 1) / b <= m) by (nonlinear_arith)
            requires 1 <= a <= m * b, b >= 1, m >= 0;
    }
}

proof fn lemma_double_cap_pos(ppb: int)
    requires
        1 <= ppb <= MAX_VERIFIED_PPB as int,
    ensures
        1 <= double_cap_spec(ppb) <= (MAX_VERIFIED_PPB as int) * (MAX_VERIFIED_PPB as int),
        ppb <= double_cap_spec(ppb),
{
    assert(ppb * ppb >= ppb && ppb * ppb <= 4096 * 4096) by (nonlinear_arith)
        requires 1 <= ppb <= 4096;
}

proof fn lemma_triple_cap_bounds(ppb: int)
    requires
        1 <= ppb <= MAX_VERIFIED_PPB as int,
    ensures
        1 <= triple_cap_spec(ppb),
        triple_cap_spec(ppb) == ppb * double_cap_spec(ppb),
        max_data_blocks_spec(ppb) <= u64::MAX as int,
{
    assert(ppb * ppb * ppb == ppb * (ppb * ppb) && ppb * ppb * ppb >= 1) by (nonlinear_arith)
        requires 1 <= ppb <= 4096;
    assert(10 + ppb + ppb * ppb + ppb * ppb * ppb <= 0xFFFF_FFFF_FFFF_FFFFint) by (nonlinear_arith)
        requires 1 <= ppb <= 4096;
}

proof fn lemma_indirect_blocks_le_data_blocks(data_blocks: int, ppb: int)
    requires
        1 <= ppb <= MAX_VERIFIED_PPB as int,
        0 <= data_blocks <= max_data_blocks_spec(ppb),
    ensures
        0 <= exact_indirect_blocks_spec(data_blocks, ppb) <= data_blocks,
{
    if data_blocks <= DIRECT_BLOCKS as int {
        // 0 <= data_blocks
    } else {
        let rem1 = data_blocks - (DIRECT_BLOCKS as int);
        if rem1 <= ppb {
            // 1 <= 11 <= data_blocks
        } else {
            let rem2 = rem1 - ppb;
            let dcap = double_cap_spec(ppb);
            if rem2 <= dcap {
                lemma_div_ceil_bounds(rem2, ppb);
                // 2 + div_ceil(rem2, ppb) <= 2 + rem2 <= 10 + ppb + rem2 == data_blocks
            } else {
                let rem3 = rem2 - dcap;
                lemma_double_cap_pos(ppb);
                lemma_div_ceil_bounds(rem3, dcap);
                lemma_div_ceil_bounds(rem3, ppb);
                // rem3 <= ppb * dcap ==> div_ceil(rem3, dcap) <= ppb
                // 3 + ppb + div_ceil(rem3, dcap) + div_ceil(rem3, ppb)
                //   <= 3 + ppb + ppb + rem3
                //   <= 10 + ppb + ppb * ppb + rem3 == data_blocks (since ppb <= ppb*ppb when ppb >= 1)
                lemma_triple_cap_bounds(ppb);
                lemma_div_ceil_upper_mul(rem3, dcap, ppb);
            }
        }
    }
}

/// Proves that `exact_indirect_blocks_spec` is monotonically non-decreasing in
/// `data_blocks` across the entire addressable range for any valid `ppb`.
pub proof fn lemma_indirect_blocks_monotone(n1: int, n2: int, ppb: int)
    requires
        1 <= ppb <= MAX_VERIFIED_PPB as int,
        0 <= n1 <= n2,
        n2 <= max_data_blocks_spec(ppb),
    ensures
        exact_indirect_blocks_spec(n1, ppb) <= exact_indirect_blocks_spec(n2, ppb),
{
    let dcap = double_cap_spec(ppb);
    lemma_double_cap_pos(ppb);
    if n1 <= DIRECT_BLOCKS as int {
        lemma_indirect_blocks_le_data_blocks(n2, ppb);
    } else if n1 - (DIRECT_BLOCKS as int) <= ppb {
        if n2 - (DIRECT_BLOCKS as int) <= ppb {
        } else {
            let rem2 = n2 - (DIRECT_BLOCKS as int) - ppb;
            if rem2 <= dcap {
                lemma_div_ceil_bounds(rem2, ppb);
            } else {
                let rem3 = rem2 - dcap;
                lemma_div_ceil_bounds(rem3, dcap);
                lemma_div_ceil_bounds(rem3, ppb);
            }
        }
    } else {
        let r2_1 = n1 - (DIRECT_BLOCKS as int) - ppb;
        let r2_2 = n2 - (DIRECT_BLOCKS as int) - ppb;
        if r2_1 <= dcap {
            if r2_2 <= dcap {
                lemma_div_ceil_monotone(r2_1, r2_2, ppb);
            } else {
                let r3_2 = r2_2 - dcap;
                lemma_div_ceil_upper_mul(r2_1, ppb, ppb);
                lemma_div_ceil_bounds(r3_2, dcap);
                lemma_div_ceil_bounds(r3_2, ppb);
            }
        } else {
            let r3_1 = r2_1 - dcap;
            let r3_2 = r2_2 - dcap;
            lemma_div_ceil_monotone(r3_1, r3_2, dcap);
            lemma_div_ceil_monotone(r3_1, r3_2, ppb);
        }
    }
}

/// Exact breakdown of indirect pointer blocks required by an inode.
#[cfg_attr(not(verus_keep_ghost), derive(Debug, Clone, Copy, PartialEq, Eq))]
pub struct IndirectBlockPlan {
    pub single_root: u64,
    pub double_root: u64,
    pub double_l2: u64,
    pub triple_root: u64,
    pub triple_l1: u64,
    pub triple_l2: u64,
    pub total: u64,
}

/// Overflow-free `ceil(a / b)` for arbitrary `u64` inputs with `b >= 1`.
#[inline]
fn div_ceil_u64(a: u64, b: u64) -> (q: u64)
    requires
        b >= 1,
    ensures
        q as int == div_ceil_spec(a as int, b as int),
{
    if a == 0 {
        0
    } else {
        assert((((a as int) - 1) / (b as int)) + 1 == ((a as int) + (b as int) - 1) / (b as int))
            by (nonlinear_arith)
            requires 1 <= a <= u64::MAX, 1 <= b <= u64::MAX;
        (a - 1) / b + 1
    }
}

/// Returns the maximum number of data blocks addressable for `ppb`, or `None`
/// if `ppb == 0 || ppb > MAX_VERIFIED_PPB`.
#[inline]
pub fn max_addressable_data_blocks(ppb: u64) -> (cap: Option<u64>)
    ensures
        (ppb == 0 || ppb > MAX_VERIFIED_PPB) ==> cap is None,
        (1 <= ppb <= MAX_VERIFIED_PPB) ==> cap == Some(max_data_blocks_spec(ppb as int) as u64),
{
    if ppb == 0 || ppb > MAX_VERIFIED_PPB {
        return None;
    }
    proof {
        lemma_double_cap_pos(ppb as int);
        lemma_triple_cap_bounds(ppb as int);
    }
    let dcap = ppb * ppb;
    let tcap = ppb * dcap;
    Some(DIRECT_BLOCKS + ppb + dcap + tcap)
}

/// Computes the exact 3-tier indirect block allocation plan for `data_blocks`
/// data blocks and `ppb` pointers per indirect block.
///
/// Returns `None` iff `ppb == 0`, `ppb > MAX_VERIFIED_PPB`, or `data_blocks`
/// exceeds the inode's maximum addressable capacity.
pub fn plan_indirect_blocks(data_blocks: u64, ppb: u64) -> (res: Option<IndirectBlockPlan>)
    ensures
        (ppb == 0 || ppb > MAX_VERIFIED_PPB || data_blocks as int > max_data_blocks_spec(ppb as int))
            ==> res is None,
        (1 <= ppb <= MAX_VERIFIED_PPB && data_blocks as int <= max_data_blocks_spec(ppb as int))
            ==> match res {
                Some(p) =>
                    p.total as int == exact_indirect_blocks_spec(data_blocks as int, ppb as int)
                    && p.total as int
                        == (p.single_root as int)
                            + (p.double_root as int)
                            + (p.double_l2 as int)
                            + (p.triple_root as int)
                            + (p.triple_l1 as int)
                            + (p.triple_l2 as int)
                    && p.total <= data_blocks
                    && p.double_l2 <= ppb
                    && p.triple_l1 <= ppb
                    && (p.triple_l2 as int) <= double_cap_spec(ppb as int),
                None => false,
            },
{
    if ppb == 0 || ppb > MAX_VERIFIED_PPB {
        return None;
    }
    proof {
        lemma_double_cap_pos(ppb as int);
        lemma_triple_cap_bounds(ppb as int);
    }
    let dcap = ppb * ppb;
    let tcap = ppb * dcap;
    let max_cap = DIRECT_BLOCKS + ppb + dcap + tcap;
    if data_blocks > max_cap {
        return None;
    }

    if data_blocks <= DIRECT_BLOCKS {
        return Some(IndirectBlockPlan {
            single_root: 0,
            double_root: 0,
            double_l2: 0,
            triple_root: 0,
            triple_l1: 0,
            triple_l2: 0,
            total: 0,
        });
    }

    let rem1 = data_blocks - DIRECT_BLOCKS;
    if rem1 <= ppb {
        return Some(IndirectBlockPlan {
            single_root: 1,
            double_root: 0,
            double_l2: 0,
            triple_root: 0,
            triple_l1: 0,
            triple_l2: 0,
            total: 1,
        });
    }

    let rem2 = rem1 - ppb;
    if rem2 <= dcap {
        let double_l2 = div_ceil_u64(rem2, ppb);
        proof {
            lemma_div_ceil_upper_mul(rem2 as int, ppb as int, ppb as int);
            lemma_indirect_blocks_le_data_blocks(data_blocks as int, ppb as int);
        }
        return Some(IndirectBlockPlan {
            single_root: 1,
            double_root: 1,
            double_l2,
            triple_root: 0,
            triple_l1: 0,
            triple_l2: 0,
            total: 2 + double_l2,
        });
    }

    let rem3 = rem2 - dcap;
    let triple_l1 = div_ceil_u64(rem3, dcap);
    let triple_l2 = div_ceil_u64(rem3, ppb);
    proof {
        lemma_div_ceil_upper_mul(rem3 as int, dcap as int, ppb as int);
        lemma_div_ceil_upper_mul(rem3 as int, ppb as int, dcap as int);
        lemma_indirect_blocks_le_data_blocks(data_blocks as int, ppb as int);
    }
    let total = 3 + ppb + triple_l1 + triple_l2;
    Some(IndirectBlockPlan {
        single_root: 1,
        double_root: 1,
        double_l2: ppb,
        triple_root: 1,
        triple_l1,
        triple_l2,
        total,
    })
}

/// Returns the exact number of indirect pointer blocks required for
/// `data_blocks` data blocks and `ppb` pointers per indirect block, or `None`
/// if `ppb` is invalid or `data_blocks` exceeds the maximum addressable capacity.
///
/// The cast from `u64` to `usize` is proven lossless because
/// `total <= data_blocks <= usize::MAX`.
#[inline]
pub fn estimate_indirect_blocks_needed(data_blocks: usize, ppb: usize) -> (res: Option<usize>)
    ensures
        (ppb == 0
            || ppb as u64 > MAX_VERIFIED_PPB
            || data_blocks as int > max_data_blocks_spec(ppb as int))
            ==> res is None,
        (1 <= ppb as u64
            && ppb as u64 <= MAX_VERIFIED_PPB
            && data_blocks as int <= max_data_blocks_spec(ppb as int))
            ==> match res {
                Some(total) =>
                    total as int == exact_indirect_blocks_spec(data_blocks as int, ppb as int)
                    && total <= data_blocks,
                None => false,
            },
{
    match plan_indirect_blocks(data_blocks as u64, ppb as u64) {
        Some(plan) => Some(plan.total as usize),
        None => None,
    }
}

/// Exact line-for-line control-flow mirror of `shared_volume::wire_block_pointers`.
///
/// Proves unbounded equivalence between the O(1) formula in
/// [`plan_indirect_blocks`] / [`estimate_indirect_blocks_needed`] and the
/// 3-tier nested wiring loop across all valid `ppb` (including `511` and `512`)
/// and all `data_blocks`.
pub fn simulate_wire_indirect_count(data_blocks: u64, ppb: u64) -> (res: Option<u64>)
    ensures
        (ppb == 0 || ppb > MAX_VERIFIED_PPB || data_blocks as int > max_data_blocks_spec(ppb as int))
            ==> res is None,
        (1 <= ppb <= MAX_VERIFIED_PPB && data_blocks as int <= max_data_blocks_spec(ppb as int))
            ==> res == Some(exact_indirect_blocks_spec(data_blocks as int, ppb as int) as u64),
{
    if ppb == 0 || ppb > MAX_VERIFIED_PPB {
        return None;
    }
    proof {
        lemma_double_cap_pos(ppb as int);
        lemma_triple_cap_bounds(ppb as int);
    }
    let ghost dcap: int = (ppb as int) * (ppb as int);
    let ghost tcap: int = (ppb as int) * dcap;

    // Direct tier
    if data_blocks <= DIRECT_BLOCKS {
        return Some(0);
    }

    let mut rem: u64 = data_blocks - DIRECT_BLOCKS;

    // Single-indirect tier
    let mut used: u64 = 1;
    let s_take = if rem < ppb { rem } else { ppb };
    rem = rem - s_take;
    if rem == 0 {
        return Some(used);
    }

    let ghost rem_d_start = rem;
    // Double-indirect tier
    used = 2;
    let mut d_slot: u64 = 0;
    while rem > 0 && d_slot < ppb
        invariant
            1 <= ppb <= MAX_VERIFIED_PPB,
            dcap == ppb * ppb,
            rem_d_start >= 1,
            d_slot <= ppb,
            used == 2 + d_slot,
            (d_slot as int) + div_ceil_spec(rem as int, ppb as int)
                == div_ceil_spec(rem_d_start as int, ppb as int),
            rem > 0 ==> (rem as int) + (d_slot as int) * (ppb as int) == rem_d_start as int,
            rem == 0 ==> rem_d_start as int <= (d_slot as int) * (ppb as int),
        decreases ppb - d_slot,
    {
        let ghost prev_rem = rem;
        let ghost prev_slot = d_slot;
        let take = if rem < ppb { rem } else { ppb };
        rem = rem - take;
        used = used + 1;
        d_slot = d_slot + 1;
        proof {
            lemma_div_ceil_step(prev_rem as int, ppb as int);
            assert((d_slot as int) * (ppb as int) == (prev_slot as int) * (ppb as int) + (ppb as int))
                by (nonlinear_arith)
                requires d_slot == prev_slot + 1;
        }
    }
    if rem == 0 {
        proof {
            assert(rem_d_start as int <= (d_slot as int) * (ppb as int));
            assert((d_slot as int) * (ppb as int) <= (ppb as int) * (ppb as int))
                by (nonlinear_arith)
                requires 0 <= d_slot <= ppb;
        }
        return Some(used);
    }

    proof {
        assert(d_slot == ppb);
        assert(rem_d_start as int == (rem as int) + dcap as int);
    }
    let ghost rem_t_start = rem;

    // Triple-indirect tier
    used = 3 + ppb;
    let mut t_slot: u64 = 0;
    let mut l2_total: u64 = 0;
    while rem > 0 && t_slot < ppb
        invariant
            1 <= ppb <= MAX_VERIFIED_PPB,
            dcap == ppb * ppb,
            tcap == ppb * dcap,
            rem_t_start >= 1,
            t_slot <= ppb,
            (l2_total as int) <= (t_slot as int) * (ppb as int),
            (l2_total as int) <= dcap as int,
            used == 3 + ppb + t_slot + l2_total,
            (t_slot as int) + div_ceil_spec(rem as int, dcap as int)
                == div_ceil_spec(rem_t_start as int, dcap as int),
            (l2_total as int) + div_ceil_spec(rem as int, ppb as int)
                == div_ceil_spec(rem_t_start as int, ppb as int),
            rem > 0 ==> (rem as int) + (t_slot as int) * (dcap as int) == rem_t_start as int,
            rem == 0 ==> rem_t_start as int <= (t_slot as int) * (dcap as int),
        decreases ppb - t_slot,
    {
        let ghost rem_l1_start = rem;
        let ghost prev_t_slot = t_slot;
        let ghost l2_before = l2_total;
        let mut l1_slot: u64 = 0;
        proof {
            assert((t_slot as int) * (ppb as int) <= (t_slot as int + 1) * (ppb as int))
                by (nonlinear_arith)
                requires 0 <= t_slot < ppb, ppb >= 1;
        }
        while rem > 0 && l1_slot < ppb
            invariant
                1 <= ppb <= MAX_VERIFIED_PPB,
                dcap == ppb * ppb,
                rem_l1_start >= 1,
                t_slot < ppb,
                l1_slot <= ppb,
                l2_total == l2_before + l1_slot,
                (l2_before as int) <= (t_slot as int) * (ppb as int),
                (l2_total as int) <= (t_slot as int + 1) * (ppb as int),
                (l2_total as int) <= dcap as int,
                (l1_slot as int) + div_ceil_spec(rem as int, ppb as int)
                    == div_ceil_spec(rem_l1_start as int, ppb as int),
                rem > 0 ==> (rem as int) + (l1_slot as int) * (ppb as int) == rem_l1_start as int,
                rem == 0 ==> rem_l1_start as int <= (l1_slot as int) * (ppb as int),
            decreases ppb - l1_slot,
        {
            let ghost prev_rem = rem;
            let ghost prev_l1 = l1_slot;
            let take = if rem < ppb { rem } else { ppb };
            rem = rem - take;
            l1_slot = l1_slot + 1;
            proof {
                assert((t_slot as int + 1) * (ppb as int)
                    == (t_slot as int) * (ppb as int) + (ppb as int))
                    by (nonlinear_arith);
                assert((t_slot as int + 1) * (ppb as int) <= (ppb as int) * (ppb as int))
                    by (nonlinear_arith)
                    requires 0 <= t_slot < ppb;
                assert((l2_before as int) + (prev_l1 as int) + 1
                    <= (t_slot as int) * (ppb as int) + (ppb as int));
                assert(dcap <= 4096 * 4096) by (nonlinear_arith)
                    requires dcap == (ppb as int) * (ppb as int), 1 <= ppb <= 4096;
            }
            l2_total = l2_total + 1;
            proof {
                lemma_div_ceil_step(prev_rem as int, ppb as int);
                assert((l1_slot as int) * (ppb as int) == (prev_l1 as int) * (ppb as int) + (ppb as int))
                    by (nonlinear_arith)
                    requires l1_slot == prev_l1 + 1;
            }
        }
        proof {
            lemma_div_ceil_step(rem_l1_start as int, dcap as int);
            if rem == 0 {
                assert((l1_slot as int) * (ppb as int) <= (ppb as int) * (ppb as int))
                    by (nonlinear_arith)
                    requires 0 <= l1_slot <= ppb;
                assert(rem_l1_start as int <= dcap as int);
            } else {
                assert(l1_slot == ppb);
                assert(rem_l1_start as int == (rem as int) + dcap as int);
                lemma_div_ceil_l1_step(rem_l1_start as int, ppb as int);
            }
            assert(((prev_t_slot as int) + 1) * (dcap as int)
                == (prev_t_slot as int) * (dcap as int) + (dcap as int))
                by (nonlinear_arith);
            assert(dcap <= 4096 * 4096) by (nonlinear_arith)
                requires dcap == ppb * ppb, 1 <= ppb <= 4096;
            assert((used as int) + (l1_slot as int) + 1 <= u64::MAX as int);
        }
        used = used + l1_slot + 1;
        t_slot = t_slot + 1;
    }

    if rem > 0 {
        proof {
            assert(t_slot == ppb);
            assert(rem_t_start as int == (rem as int) + (ppb as int) * (dcap as int));
            assert(data_blocks as int > max_data_blocks_spec(ppb as int));
        }
        return None;
    }

    proof {
        assert(rem_t_start as int <= (t_slot as int) * (dcap as int));
        assert((t_slot as int) * (dcap as int) <= (ppb as int) * (dcap as int))
            by (nonlinear_arith)
            requires 0 <= t_slot <= ppb, dcap >= 1;
    }
    Some(used)
}

// ---------------------------------------------------------------------------
// 4. Part C — Directory Entry In-Place Insert Planner
// ---------------------------------------------------------------------------

/// Fixed on-disk header size for a directory entry (`8B inode + 8B hash + 2B name_len`).
pub const DIR_ENTRY_HEADER_LEN: usize = 18;

/// Verified byte span `[start, end)` for writing a directory entry into a block
/// payload without overflowing `usize` or overwriting any trailing CRC trailer.
#[cfg_attr(not(verus_keep_ghost), derive(Debug, Clone, Copy, PartialEq, Eq))]
pub struct DirEntryInsertSpan {
    pub start: usize,
    pub end: usize,
    pub remaining_after: usize,
}

/// Validates and computes the exact byte span for inserting a directory entry
/// of `name_len` bytes at `ins_off` within `[0, payload_limit)`.
#[inline]
pub fn plan_dir_entry_insert(
    ins_off: usize,
    name_len: usize,
    max_name_len: usize,
    payload_limit: usize,
) -> (res: Option<DirEntryInsertSpan>)
    ensures
        match res {
            Some(span) =>
                1 <= name_len
                && name_len <= max_name_len
                && ins_off <= payload_limit
                && (ins_off as int) + (DIR_ENTRY_HEADER_LEN as int) + (name_len as int) <= payload_limit as int
                && span.start == ins_off
                && (span.end as int) == (ins_off as int) + (DIR_ENTRY_HEADER_LEN as int) + (name_len as int)
                && span.end <= payload_limit
                && (span.remaining_after as int) == (payload_limit as int) - (span.end as int),
            None =>
                name_len == 0
                || name_len > max_name_len
                || ins_off > payload_limit
                || (ins_off as int) + (DIR_ENTRY_HEADER_LEN as int) + (name_len as int) > payload_limit as int,
        },
{
    if name_len == 0 || name_len > max_name_len || ins_off > payload_limit {
        return None;
    }
    let rem = payload_limit - ins_off;
    if rem < DIR_ENTRY_HEADER_LEN || name_len > rem - DIR_ENTRY_HEADER_LEN {
        return None;
    }
    let end = ins_off + DIR_ENTRY_HEADER_LEN + name_len;
    Some(DirEntryInsertSpan {
        start: ins_off,
        end,
        remaining_after: payload_limit - end,
    })
}

// ---------------------------------------------------------------------------
// 5. Part D — Bounded WAL Chunk Range Partitioner
// ---------------------------------------------------------------------------

/// Half-open contiguous range `[start, end)` yielded by chunking `0..total`.
#[cfg_attr(not(verus_keep_ghost), derive(Debug, Clone, Copy, PartialEq, Eq))]
pub struct ChunkRange {
    pub start: usize,
    pub end: usize,
}

/// Returns the next bounded range starting at `cursor` with length at most
/// `max_chunk`, or `None` when `max_chunk == 0` or `cursor >= total`.
#[inline]
pub fn next_chunk_range(
    total: usize,
    cursor: usize,
    max_chunk: usize,
) -> (res: Option<ChunkRange>)
    ensures
        (max_chunk == 0 || cursor >= total) ==> res is None,
        (max_chunk > 0 && cursor < total) ==> match res {
            Some(r) =>
                r.start == cursor
                && cursor < r.end
                && r.end <= total
                && (r.end - r.start) <= max_chunk
                && (r.end == total || r.end - r.start == max_chunk),
            None => false,
        },
{
    if max_chunk == 0 || cursor >= total {
        return None;
    }
    let rem = total - cursor;
    let step = if rem <= max_chunk { rem } else { max_chunk };
    Some(ChunkRange {
        start: cursor,
        end: cursor + step,
    })
}

/// Counts the exact number of bounded chunks produced by partitioning `0..total`
/// into ranges of length at most `max_chunk`.
///
/// Proves termination, exact contiguous partition conservation over `[0, total)`,
/// and exact equivalence with `ceil(total / max_chunk)`.
pub fn count_chunk_ranges(total: usize, max_chunk: usize) -> (n: usize)
    requires
        max_chunk > 0,
    ensures
        (n == 0) <==> (total == 0),
        n as int == div_ceil_spec(total as int, max_chunk as int),
        n <= total,
{
    let mut cursor: usize = 0;
    let mut chunks: usize = 0;
    let ghost mut seen: Seq<ChunkRange> = Seq::empty();

    while cursor < total
        invariant
            max_chunk > 0,
            0 <= cursor <= total,
            chunks <= cursor,
            seen.len() == chunks,
            (chunks == 0) <==> (cursor == 0),
            cursor < total ==> (chunks as int) * (max_chunk as int) == cursor as int,
            chunks as int == div_ceil_spec(cursor as int, max_chunk as int),
            forall|i: int| 0 <= i < seen.len() ==>
                (#[trigger] seen[i]).start < seen[i].end
                && seen[i].end <= total
                && (seen[i].end - seen[i].start) <= max_chunk
                && (seen[i].end == total || seen[i].end - seen[i].start == max_chunk),
            seen.len() > 0 ==> seen[0].start == 0,
            seen.len() > 0 ==> seen[seen.len() - 1].end == cursor,
            forall|i: int| 0 <= i && i + 1 < seen.len() ==>
                (#[trigger] seen[i]).end == seen[i + 1].start,
        decreases total - cursor,
    {
        if let Some(range) = next_chunk_range(total, cursor, max_chunk) {
            proof {
                let prev_cursor = cursor as int;
                let prev_chunks = chunks as int;
                let mc = max_chunk as int;
                let step = (range.end - range.start) as int;
                assert(prev_chunks * mc == prev_cursor);
                assert(1 <= step <= mc);
                if range.end < total {
                    assert(step == mc);
                    assert(((prev_chunks + 1) * mc) == prev_cursor + mc) by (nonlinear_arith)
                        requires prev_chunks * mc == prev_cursor;
                }
                assert((prev_cursor + step + mc - 1) / mc == prev_chunks + 1) by (nonlinear_arith)
                    requires
                        mc > 0,
                        prev_chunks >= 0,
                        prev_chunks * mc == prev_cursor,
                        1 <= step <= mc;
                seen = seen.push(range);
            }
            cursor = range.end;
            chunks = chunks + 1;
        }
    }

    chunks
}

} // verus!

#[cfg(verus_keep_ghost)]
pub mod cow_protocol {
    use vstd::prelude::*;

    verus! {

// ---------------------------------------------------------------------------
// 4. Part C — 2-Phase CoW & Orphan Block Reclamation Set Invariants
// ---------------------------------------------------------------------------

/// Abstract ghost state of a shared-disk volume across concurrent 2-Phase CoW
/// writers and exclusive orphan block reclamation.
///
/// Ghost-only (`Set`/`Map` are completely erased outside `verus_keep_ghost`),
/// preserving `#![no_std]` and zero `alloc`.
pub ghost struct CowVolumeState {
    pub allocated: Set<u64>,
    pub live_inodes: Map<u64, Set<u64>>,
    pub inflight_reserved: Map<u64, Set<u64>>,
}

/// True iff physical block `b` is referenced by at least one live inode.
pub open spec fn is_reachable_block(live_inodes: Map<u64, Set<u64>>, b: u64) -> bool {
    exists|id: u64| live_inodes.dom().contains(id) && (#[trigger] live_inodes[id]).contains(b)
}

/// Filters `allocated` down to the exact set of blocks reachable from `live_inodes`.
pub open spec fn reachable_within(allocated: Set<u64>, live_inodes: Map<u64, Set<u64>>) -> Set<u64> {
    allocated.filter(|b: u64| is_reachable_block(live_inodes, b))
}

/// Core 2-Phase CoW safety invariant:
/// 1. Every live inode's blocks are allocated (`NoDanglingBlockPointer`).
/// 2. Every in-flight writer's reserved blocks are allocated.
/// 3. In-flight reservations are disjoint from all live inode blocks.
/// 4. Distinct in-flight writers hold mutually disjoint reservations.
/// 5. Distinct live inodes hold mutually disjoint block sets.
pub open spec fn cow_state_wf(s: CowVolumeState) -> bool {
    (forall|id: u64| s.live_inodes.dom().contains(id) ==>
        (#[trigger] s.live_inodes[id]).subset_of(s.allocated))
    && (forall|wid: u64| s.inflight_reserved.dom().contains(wid) ==>
        (#[trigger] s.inflight_reserved[wid]).subset_of(s.allocated))
    && (forall|wid: u64, id: u64|
        s.inflight_reserved.dom().contains(wid) && s.live_inodes.dom().contains(id) ==>
        (#[trigger] s.inflight_reserved[wid]).disjoint(#[trigger] s.live_inodes[id]))
    && (forall|w1: u64, w2: u64|
        w1 != w2 && s.inflight_reserved.dom().contains(w1) && s.inflight_reserved.dom().contains(w2) ==>
        (#[trigger] s.inflight_reserved[w1]).disjoint(#[trigger] s.inflight_reserved[w2]))
    && (forall|i1: u64, i2: u64|
        i1 != i2 && s.live_inodes.dom().contains(i1) && s.live_inodes.dom().contains(i2) ==>
        (#[trigger] s.live_inodes[i1]).disjoint(#[trigger] s.live_inodes[i2]))
}

/// Phase 1 (Reserve): reserving fresh blocks disjoint from `allocated` for a
/// new writer `wid` preserves all safety invariants.
pub proof fn lemma_cow_phase1_reserve_preserves_wf(
    s: CowVolumeState,
    wid: u64,
    new_blocks: Set<u64>,
) -> (s2: CowVolumeState)
    requires
        cow_state_wf(s),
        !s.inflight_reserved.dom().contains(wid),
        new_blocks.disjoint(s.allocated),
    ensures
        s2 == (CowVolumeState {
            allocated: s.allocated.union(new_blocks),
            live_inodes: s.live_inodes,
            inflight_reserved: s.inflight_reserved.insert(wid, new_blocks),
        }),
        cow_state_wf(s2),
{
    let s2 = CowVolumeState {
        allocated: s.allocated.union(new_blocks),
        live_inodes: s.live_inodes,
        inflight_reserved: s.inflight_reserved.insert(wid, new_blocks),
    };
    assert forall|id: u64| s2.live_inodes.dom().contains(id) implies
        (#[trigger] s2.live_inodes[id]).subset_of(s2.allocated) by {
        assert(s.live_inodes[id].subset_of(s.allocated));
    };
    assert forall|w: u64| s2.inflight_reserved.dom().contains(w) implies
        (#[trigger] s2.inflight_reserved[w]).subset_of(s2.allocated) by {
        if w == wid {
            assert(new_blocks.subset_of(s2.allocated));
        } else {
            assert(s.inflight_reserved[w].subset_of(s.allocated));
        }
    };
    assert forall|w: u64, id: u64|
        s2.inflight_reserved.dom().contains(w) && s2.live_inodes.dom().contains(id) implies
        (#[trigger] s2.inflight_reserved[w]).disjoint(#[trigger] s2.live_inodes[id]) by {
        if w == wid {
            assert forall|b: u64| !(#[trigger] new_blocks.contains(b) && s.live_inodes[id].contains(b)) by {
                if s.live_inodes[id].contains(b) {
                    assert(s.allocated.contains(b));
                }
            };
        } else {
            assert(s.inflight_reserved[w].disjoint(s.live_inodes[id]));
        }
    };
    assert forall|w1: u64, w2: u64|
        w1 != w2 && s2.inflight_reserved.dom().contains(w1) && s2.inflight_reserved.dom().contains(w2) implies
        (#[trigger] s2.inflight_reserved[w1]).disjoint(#[trigger] s2.inflight_reserved[w2]) by {
        if w1 == wid {
            assert forall|b: u64| !(#[trigger] new_blocks.contains(b) && s.inflight_reserved[w2].contains(b)) by {
                if s.inflight_reserved[w2].contains(b) {
                    assert(s.allocated.contains(b));
                }
            };
        } else if w2 == wid {
            assert forall|b: u64| !(s.inflight_reserved[w1].contains(b) && #[trigger] new_blocks.contains(b)) by {
                if s.inflight_reserved[w1].contains(b) {
                    assert(s.allocated.contains(b));
                }
            };
        } else {
            assert(s.inflight_reserved[w1].disjoint(s.inflight_reserved[w2]));
        }
    };
    s2
}

/// Phase 2 error rollback (`ReservedBlocksGuard::drop`): releasing only `wid`'s
/// exclusive reservation leaves every live inode and every other concurrent
/// writer completely intact.
pub proof fn lemma_cow_phase2_rollback_preserves_wf(
    s: CowVolumeState,
    wid: u64,
) -> (s2: CowVolumeState)
    requires
        cow_state_wf(s),
        s.inflight_reserved.dom().contains(wid),
    ensures
        s2 == (CowVolumeState {
            allocated: s.allocated.difference(s.inflight_reserved[wid]),
            live_inodes: s.live_inodes,
            inflight_reserved: s.inflight_reserved.remove(wid),
        }),
        cow_state_wf(s2),
        forall|b: u64| is_reachable_block(s2.live_inodes, b) <==> is_reachable_block(s.live_inodes, b),
{
    let dropped = s.inflight_reserved[wid];
    let s2 = CowVolumeState {
        allocated: s.allocated.difference(dropped),
        live_inodes: s.live_inodes,
        inflight_reserved: s.inflight_reserved.remove(wid),
    };
    assert forall|id: u64| s2.live_inodes.dom().contains(id) implies
        (#[trigger] s2.live_inodes[id]).subset_of(s2.allocated) by {
        assert(s.inflight_reserved[wid].disjoint(s.live_inodes[id]));
    };
    assert forall|w: u64| s2.inflight_reserved.dom().contains(w) implies
        (#[trigger] s2.inflight_reserved[w]).subset_of(s2.allocated) by {
        assert(w != wid);
        assert(s.inflight_reserved[w].disjoint(s.inflight_reserved[wid]));
    };
    s2
}

/// Phase 2 crash (`SIGKILL` before Phase 3 commit): dropping writer state while
/// leaving reserved bits set in `allocated` preserves safety (orphans cannot
/// dangle or collide with live data).
pub proof fn lemma_cow_phase2_crash_preserves_wf(
    s: CowVolumeState,
    wid: u64,
) -> (s2: CowVolumeState)
    requires
        cow_state_wf(s),
        s.inflight_reserved.dom().contains(wid),
    ensures
        s2 == (CowVolumeState {
            allocated: s.allocated,
            live_inodes: s.live_inodes,
            inflight_reserved: s.inflight_reserved.remove(wid),
        }),
        cow_state_wf(s2),
        forall|b: u64| is_reachable_block(s2.live_inodes, b) <==> is_reachable_block(s.live_inodes, b),
{
    CowVolumeState {
        allocated: s.allocated,
        live_inodes: s.live_inodes,
        inflight_reserved: s.inflight_reserved.remove(wid),
    }
}

/// Phase 3 (Atomic Commit): switching `target_inode` to `used_blocks`
/// (a subset of `wid`'s reservation) while freeing `target_inode`'s previous
/// blocks and any unused pre-reserved indirect blocks preserves all invariants.
pub proof fn lemma_cow_phase3_commit_preserves_wf(
    s: CowVolumeState,
    wid: u64,
    target_inode: u64,
    used_blocks: Set<u64>,
) -> (s2: CowVolumeState)
    requires
        cow_state_wf(s),
        s.inflight_reserved.dom().contains(wid),
        used_blocks.subset_of(s.inflight_reserved[wid]),
    ensures
        s2 == (CowVolumeState {
            allocated: s.allocated
                .difference(
                    if s.live_inodes.dom().contains(target_inode) {
                        s.live_inodes[target_inode]
                    } else {
                        Set::empty()
                    }
                )
                .difference(s.inflight_reserved[wid].difference(used_blocks)),
            live_inodes: s.live_inodes.insert(target_inode, used_blocks),
            inflight_reserved: s.inflight_reserved.remove(wid),
        }),
        cow_state_wf(s2),
{
    let reserved = s.inflight_reserved[wid];
    let old_blocks = if s.live_inodes.dom().contains(target_inode) {
        s.live_inodes[target_inode]
    } else {
        Set::empty()
    };
    let unused = reserved.difference(used_blocks);
    let s2 = CowVolumeState {
        allocated: s.allocated.difference(old_blocks).difference(unused),
        live_inodes: s.live_inodes.insert(target_inode, used_blocks),
        inflight_reserved: s.inflight_reserved.remove(wid),
    };
    assert forall|id: u64| s2.live_inodes.dom().contains(id) implies
        (#[trigger] s2.live_inodes[id]).subset_of(s2.allocated) by {
        assert forall|b: u64| s2.live_inodes[id].contains(b) implies #[trigger] s2.allocated.contains(b) by {
            if id == target_inode {
                assert(used_blocks.contains(b));
                assert(reserved.contains(b));
                assert(!unused.contains(b));
                if s.live_inodes.dom().contains(target_inode) {
                    assert(s.inflight_reserved[wid].disjoint(s.live_inodes[target_inode]));
                    assert(!old_blocks.contains(b));
                }
            } else {
                assert(s.live_inodes[id].contains(b));
                assert(s.inflight_reserved[wid].disjoint(s.live_inodes[id]));
                assert(!reserved.contains(b));
                assert(!unused.contains(b));
                if s.live_inodes.dom().contains(target_inode) {
                    assert(s.live_inodes[target_inode].disjoint(s.live_inodes[id]));
                    assert(!old_blocks.contains(b));
                }
            }
        };
    };
    assert forall|w: u64| s2.inflight_reserved.dom().contains(w) implies
        (#[trigger] s2.inflight_reserved[w]).subset_of(s2.allocated) by {
        assert(w != wid);
        assert(s.inflight_reserved[w].disjoint(s.inflight_reserved[wid]));
        if s.live_inodes.dom().contains(target_inode) {
            assert(s.inflight_reserved[w].disjoint(s.live_inodes[target_inode]));
        }
    };
    assert forall|w: u64, id: u64|
        s2.inflight_reserved.dom().contains(w) && s2.live_inodes.dom().contains(id) implies
        (#[trigger] s2.inflight_reserved[w]).disjoint(#[trigger] s2.live_inodes[id]) by {
        assert(w != wid);
        if id == target_inode {
            assert(s.inflight_reserved[w].disjoint(s.inflight_reserved[wid]));
        } else {
            assert(s.inflight_reserved[w].disjoint(s.live_inodes[id]));
        }
    };
    assert forall|i1: u64, i2: u64|
        i1 != i2 && s2.live_inodes.dom().contains(i1) && s2.live_inodes.dom().contains(i2) implies
        (#[trigger] s2.live_inodes[i1]).disjoint(#[trigger] s2.live_inodes[i2]) by {
        if i1 == target_inode {
            assert(s.inflight_reserved[wid].disjoint(s.live_inodes[i2]));
        } else if i2 == target_inode {
            assert(s.inflight_reserved[wid].disjoint(s.live_inodes[i1]));
        } else {
            assert(s.live_inodes[i1].disjoint(s.live_inodes[i2]));
        }
    };
    s2
}

/// Exclusive orphan reclamation (`SharedVolume::reclaim_orphan_blocks`): with
/// no in-flight writers under the exclusive full-metadata recovery lock,
/// replacing `allocated` with `reachable_blocks(live_inodes)` is both sound
/// (zero live blocks dropped, `cow_state_wf` preserved) and complete (zero
/// orphan blocks remain).
pub proof fn lemma_reclaim_orphan_blocks_sound_and_complete(
    s: CowVolumeState,
) -> (s2: CowVolumeState)
    requires
        cow_state_wf(s),
        s.inflight_reserved.dom().is_empty(),
    ensures
        s2 == (CowVolumeState {
            allocated: reachable_within(s.allocated, s.live_inodes),
            live_inodes: s.live_inodes,
            inflight_reserved: s.inflight_reserved,
        }),
        cow_state_wf(s2),
        s2.allocated.subset_of(s.allocated),
        forall|b: u64| s2.allocated.contains(b) <==> #[trigger] is_reachable_block(s2.live_inodes, b),
{
    let reach = reachable_within(s.allocated, s.live_inodes);
    let s2 = CowVolumeState {
        allocated: reach,
        live_inodes: s.live_inodes,
        inflight_reserved: s.inflight_reserved,
    };
    assert forall|b: u64| #[trigger] is_reachable_block(s.live_inodes, b) implies s.allocated.contains(b) by {
        let id = choose|id: u64|
            s.live_inodes.dom().contains(id) && (#[trigger] s.live_inodes[id]).contains(b);
        assert(s.live_inodes[id].subset_of(s.allocated));
    };
    assert forall|id: u64| s2.live_inodes.dom().contains(id) implies
        (#[trigger] s2.live_inodes[id]).subset_of(reach) by {
        assert forall|b: u64| s2.live_inodes[id].contains(b) implies #[trigger] reach.contains(b) by {
            assert(s.live_inodes[id].subset_of(s.allocated));
            assert(s.live_inodes.dom().contains(id) && s.live_inodes[id].contains(b));
        };
    };
    s2
}

/// Exclusive orphan inode + block reclamation (`SharedVolume::reclaim_orphan_blocks`):
/// with no in-flight writers under the exclusive full-metadata recovery lock,
/// restricting `live_inodes` to `reachable_inodes` (which always contains `root_inode`)
/// and `allocated` to `reachable_within(s.allocated, restricted)` preserves
/// `cow_state_wf`, retains `root_inode`, and leaves zero orphan blocks.
pub proof fn lemma_reclaim_orphan_inodes_and_blocks_sound_and_complete(
    s: CowVolumeState,
    root_inode: u64,
    reachable_inodes: Set<u64>,
) -> (s2: CowVolumeState)
    requires
        cow_state_wf(s),
        s.inflight_reserved.dom().is_empty(),
        reachable_inodes.contains(root_inode),
        reachable_inodes.subset_of(s.live_inodes.dom()),
    ensures
        cow_state_wf(s2),
        s2.live_inodes.dom() =~= reachable_inodes,
        s2.live_inodes.dom().contains(root_inode),
        s2.allocated.subset_of(s.allocated),
        forall|b: u64| s2.allocated.contains(b) <==> #[trigger] is_reachable_block(s2.live_inodes, b),
{
    let restricted = s.live_inodes.restrict(reachable_inodes);
    let reach = reachable_within(s.allocated, restricted);
    let s1 = CowVolumeState {
        allocated: s.allocated,
        live_inodes: restricted,
        inflight_reserved: s.inflight_reserved,
    };
    assert forall|id: u64| s1.live_inodes.dom().contains(id) implies
        (#[trigger] s1.live_inodes[id]).subset_of(s1.allocated) by {
        assert(s.live_inodes.dom().contains(id));
        assert(s.live_inodes[id].subset_of(s.allocated));
    };
    assert forall|i1: u64, i2: u64|
        i1 != i2 && s1.live_inodes.dom().contains(i1) && s1.live_inodes.dom().contains(i2) implies
        (#[trigger] s1.live_inodes[i1]).disjoint(#[trigger] s1.live_inodes[i2]) by {
        assert(s.live_inodes.dom().contains(i1) && s.live_inodes.dom().contains(i2));
        assert(s.live_inodes[i1].disjoint(s.live_inodes[i2]));
    };
    let s2 = lemma_reclaim_orphan_blocks_sound_and_complete(s1);
    assert(s2.live_inodes.dom() =~= reachable_inodes);
    assert(s2.allocated == reach);
    s2
}

    } // verus!
} // mod cow_protocol

/// Iterates maximal contiguous runs of adjacent physical block IDs
/// (`blocks[i] == prev + 1`) with zero heap allocation so Phase 2 CoW streams
/// large extents per `pwrite` (optimal for Lustre OST stripes and NFS write
/// coalescing).
///
/// Delegates every step to the Verus-verified [`next_phys_run`].
#[inline]
pub fn try_for_each_phys_run<E>(
    blocks: &[u64],
    mut visit: impl FnMut(PhysWriteRun) -> Result<(), E>,
) -> Result<(), E> {
    let mut cursor: usize = 0;
    while let Some(run) = next_phys_run(blocks, cursor) {
        cursor += run.count;
        visit(run)?;
    }
    Ok(())
}

/// Iterates half-open contiguous ranges `[start, end)` partitioning `0..total`
/// into chunks of length at most `max_chunk` with zero heap allocation.
///
/// Delegates every step to the Verus-verified [`next_chunk_range`].
#[inline]
pub fn try_for_each_chunk_range<E>(
    total: usize,
    max_chunk: usize,
    mut visit: impl FnMut(ChunkRange) -> Result<(), E>,
) -> Result<(), E> {
    let mut cursor: usize = 0;
    while let Some(range) = next_chunk_range(total, cursor, max_chunk) {
        cursor = range.end;
        visit(range)?;
    }
    Ok(())
}

#[cfg(all(test, not(verus_keep_ghost)))]
mod tests {
    extern crate std;
    use std::vec;
    use std::vec::Vec;
    use super::*;

    fn collect_runs(blocks: &[u64]) -> Vec<PhysWriteRun> {
        let mut runs = Vec::new();
        try_for_each_phys_run::<()>(blocks, |run| {
            runs.push(run);
            Ok(())
        })
        .unwrap();
        assert_eq!(runs.len(), count_phys_runs(blocks));
        runs
    }

    #[test]
    fn test_run_coalescing_cases_and_u64_max_boundary() {
        assert_eq!(collect_runs(&[]), vec![]);
        assert_eq!(
            collect_runs(&[42]),
            vec![PhysWriteRun {
                start_phys: 42,
                logical_start: 0,
                count: 1,
            }]
        );
        assert_eq!(
            collect_runs(&[10, 11, 12, 13]),
            vec![PhysWriteRun {
                start_phys: 10,
                logical_start: 0,
                count: 4,
            }]
        );
        assert_eq!(
            collect_runs(&[10, 12, 14]),
            vec![
                PhysWriteRun {
                    start_phys: 10,
                    logical_start: 0,
                    count: 1,
                },
                PhysWriteRun {
                    start_phys: 12,
                    logical_start: 1,
                    count: 1,
                },
                PhysWriteRun {
                    start_phys: 14,
                    logical_start: 2,
                    count: 1,
                },
            ]
        );
        assert_eq!(
            collect_runs(&[5, 6, 9, 10, 11, 3, 4]),
            vec![
                PhysWriteRun {
                    start_phys: 5,
                    logical_start: 0,
                    count: 2,
                },
                PhysWriteRun {
                    start_phys: 9,
                    logical_start: 2,
                    count: 3,
                },
                PhysWriteRun {
                    start_phys: 3,
                    logical_start: 5,
                    count: 2,
                },
            ]
        );
        // Must never wrap across u64::MAX -> 0.
        assert_eq!(
            collect_runs(&[u64::MAX - 1, u64::MAX, 0]),
            vec![
                PhysWriteRun {
                    start_phys: u64::MAX - 1,
                    logical_start: 0,
                    count: 2,
                },
                PhysWriteRun {
                    start_phys: 0,
                    logical_start: 2,
                    count: 1,
                },
            ]
        );
    }

    #[test]
    fn test_try_for_each_phys_run_short_circuits_on_err() {
        let blocks = [1, 2, 5, 6, 9, 10];
        let mut seen = Vec::new();
        let res = try_for_each_phys_run(&blocks, |run| {
            seen.push(run.start_phys);
            if run.start_phys == 5 {
                return Err("stop");
            }
            Ok(())
        });
        assert_eq!(res, Err("stop"));
        assert_eq!(seen, vec![1, 5]);
    }

    #[test]
    fn test_indirect_block_planner_boundaries_and_wire_equivalence() {
        assert_eq!(max_addressable_data_blocks(0), None);
        assert_eq!(max_addressable_data_blocks(MAX_VERIFIED_PPB + 1), None);
        assert_eq!(plan_indirect_blocks(0, 0), None);
        assert_eq!(plan_indirect_blocks(0, MAX_VERIFIED_PPB + 1), None);
        assert_eq!(simulate_wire_indirect_count(0, 0), None);
        assert_eq!(simulate_wire_indirect_count(0, MAX_VERIFIED_PPB + 1), None);

        for ppb in [1u64, 2, 4] {
            let max_cap = max_addressable_data_blocks(ppb).unwrap();
            for data_blocks in 0..=(max_cap + 2) {
                let plan = plan_indirect_blocks(data_blocks, ppb);
                let sim = simulate_wire_indirect_count(data_blocks, ppb);
                assert_eq!(
                    plan.map(|p| p.total),
                    sim,
                    "mismatch for ppb={ppb}, data_blocks={data_blocks}"
                );
                if data_blocks <= max_cap {
                    let est = estimate_indirect_blocks_needed(data_blocks as usize, ppb as usize);
                    assert_eq!(est, plan.map(|p| p.total as usize));
                } else {
                    assert!(plan.is_none());
                    assert_eq!(
                        estimate_indirect_blocks_needed(data_blocks as usize, ppb as usize),
                        None
                    );
                }
            }
        }

        for ppb in [511u64, 512u64] {
            let dcap = ppb * ppb;
            let max_cap = max_addressable_data_blocks(ppb).unwrap();
            let points = [
                0,
                1,
                9,
                10,
                11,
                10 + ppb - 1,
                10 + ppb,
                10 + ppb + 1,
                10 + ppb + ppb,
                10 + ppb + ppb + 1,
                10 + ppb + dcap - 1,
                10 + ppb + dcap,
                10 + ppb + dcap + 1,
                10 + ppb + dcap + dcap,
                10 + ppb + dcap + dcap + 1,
                max_cap - 1,
                max_cap,
                max_cap + 1,
            ];
            for data_blocks in points {
                let plan = plan_indirect_blocks(data_blocks, ppb);
                let sim = simulate_wire_indirect_count(data_blocks, ppb);
                assert_eq!(
                    plan.map(|p| p.total),
                    sim,
                    "mismatch for ppb={ppb}, data_blocks={data_blocks}"
                );
                assert_eq!(
                    estimate_indirect_blocks_needed(data_blocks as usize, ppb as usize),
                    plan.map(|p| p.total as usize)
                );
            }
        }
    }

    #[test]
    fn test_plan_dir_entry_insert_boundaries() {
        const CRC_LIMIT: usize = 4088;
        assert_eq!(plan_dir_entry_insert(0, 0, 255, CRC_LIMIT), None);
        assert_eq!(plan_dir_entry_insert(0, 256, 255, CRC_LIMIT), None);
        assert_eq!(plan_dir_entry_insert(usize::MAX, 1, 255, CRC_LIMIT), None);
        assert_eq!(plan_dir_entry_insert(CRC_LIMIT + 1, 1, 255, CRC_LIMIT), None);
        assert_eq!(plan_dir_entry_insert(CRC_LIMIT - 18, 1, 255, CRC_LIMIT), None);
        assert_eq!(
            plan_dir_entry_insert(CRC_LIMIT - 19, 1, 255, CRC_LIMIT),
            Some(DirEntryInsertSpan {
                start: CRC_LIMIT - 19,
                end: CRC_LIMIT,
                remaining_after: 0,
            })
        );
        assert_eq!(
            plan_dir_entry_insert(100, 10, 255, CRC_LIMIT),
            Some(DirEntryInsertSpan {
                start: 100,
                end: 128,
                remaining_after: CRC_LIMIT - 128,
            })
        );
        // Overflow check near usize::MAX
        assert_eq!(
            plan_dir_entry_insert(usize::MAX - 20, 10, 255, usize::MAX),
            None
        );
        assert_eq!(
            plan_dir_entry_insert(usize::MAX - 20, 2, 255, usize::MAX),
            Some(DirEntryInsertSpan {
                start: usize::MAX - 20,
                end: usize::MAX,
                remaining_after: 0,
            })
        );
    }

    #[test]
    fn test_chunk_range_partitioner_and_short_circuit() {
        assert_eq!(next_chunk_range(10, 0, 0), None);
        assert_eq!(next_chunk_range(0, 0, 4), None);
        assert_eq!(count_chunk_ranges(0, 4), 0);
        assert_eq!(count_chunk_ranges(1, 4), 1);
        assert_eq!(count_chunk_ranges(4, 4), 1);
        assert_eq!(count_chunk_ranges(5, 4), 2);
        assert_eq!(count_chunk_ranges(8, 4), 2);
        assert_eq!(count_chunk_ranges(9, 4), 3);

        // Near usize::MAX without overflow
        let r = next_chunk_range(usize::MAX, usize::MAX - 3, 10);
        assert_eq!(
            r,
            Some(ChunkRange {
                start: usize::MAX - 3,
                end: usize::MAX,
            })
        );

        let mut seen = Vec::new();
        try_for_each_chunk_range::<()>(9, 4, |range| {
            seen.push(range);
            Ok(())
        })
        .unwrap();
        assert_eq!(
            seen,
            vec![
                ChunkRange { start: 0, end: 4 },
                ChunkRange { start: 4, end: 8 },
                ChunkRange { start: 8, end: 9 },
            ]
        );

        let mut visited = 0usize;
        let err = try_for_each_chunk_range(9, 4, |range| {
            visited += 1;
            if range.start == 4 {
                return Err("boom");
            }
            Ok(())
        });
        assert_eq!(err, Err("boom"));
        assert_eq!(visited, 2);
    }
}
