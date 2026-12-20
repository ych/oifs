//! Unbounded Verus formal verification of OIFS's `JournalRing` wrap-around,
//! overflow-free checkpointing, recovery scan state transitions, 64-bit `tx_seq`
//! window validation, and `master_epoch` fencing state machine (`#![no_std]`,
//! zero `alloc`, zero runtime dependencies).
//!
//! Used directly by `oifs::journal` so there is zero Spec-Code Drift between
//! the verified implementation and production code.
//!
//! Every function here is verified for **arbitrary** `u64` cursors, ring sizes,
//! frame lengths, sequence numbers, and epochs with **zero** `assume`, `admit`,
//! or `#[verifier::external_body]`.
//!
//! Run via: `./scripts/verus_check.sh`

#![no_std]

#[cfg(verus_keep_ghost)]
use vstd::prelude::*;
#[cfg(verus_keep_ghost)]
use vstd::arithmetic::div_mod::{lemma_mod_self_0, lemma_small_mod};
#[cfg(not(verus_keep_ghost))]
use verus_builtin_macros::verus;

verus! {

// ---------------------------------------------------------------------------
// 1. Spec Predicates
// ---------------------------------------------------------------------------

/// Spec-level occupied bytes in a circular ring `[tail % ring .. head % ring)`.
pub open spec fn ring_used_spec(head: int, tail: int, ring: int) -> int {
    if ring <= 0 {
        0
    } else {
        let h = head % ring;
        let t = tail % ring;
        if h >= t { h - t } else { ring - (t - h) }
    }
}

/// True iff byte offset `pos` lies in the circular half-open arc `[tail .. head)` mod `ring`.
/// Both `tail` and `head` are expected to be normalized in `[0, ring)`.
pub open spec fn in_live_arc(tail: int, head: int, ring: int, pos: int) -> bool {
    0 <= pos < ring
        && (if tail <= head {
            tail <= pos < head
        } else {
            pos >= tail || pos < head
        })
}

/// True iff byte offset `pos` lies in the contiguous half-open interval `[start .. end)`.
pub open spec fn in_half_open(start: int, end: int, pos: int) -> bool {
    start <= pos < end
}

/// Spec-level 64-bit wrapping subtraction `(a - b) mod 2^64`.
pub open spec fn wrapping_sub_u64_spec(a: u64, b: u64) -> u64 {
    if a >= b {
        (a - b) as u64
    } else {
        ((a as int) - (b as int) + 0x1_0000_0000_0000_0000int) as u64
    }
}

/// Spec-level validity check for a transaction sequence number in the ring.
pub open spec fn tx_seq_valid_spec(seq: u64, prev_seq: Option<u64>, max_seq: u64) -> bool {
    wrapping_sub_u64_spec(max_seq, seq) < (1u64 << 63)
        && match prev_seq {
            None => true,
            Some(prev) => {
                let step = wrapping_sub_u64_spec(seq, prev);
                step > 0 && step < (1u64 << 63)
            }
        }
}

/// Spec-level epoch-fencing replay predicate.
pub open spec fn should_replay_epoch_spec(frame_epoch: u64, min_epoch: u64) -> bool {
    frame_epoch == 0 || frame_epoch >= min_epoch
}

// ---------------------------------------------------------------------------
// 2. Ring Occupancy & Overflow-Free Checkpointing
// ---------------------------------------------------------------------------

/// Number of bytes currently occupied by un-checkpointed transactions.
#[inline]
pub fn ring_used(head: u64, tail: u64, ring: u64) -> (used: u64)
    ensures
        used as int == ring_used_spec(head as int, tail as int, ring as int),
        ring > 0 ==> used < ring,
        ring > 0 ==> ((used == 0) <==> (head % ring == tail % ring)),
{
    if ring == 0 {
        return 0;
    }
    let h = head % ring;
    let t = tail % ring;
    if h >= t {
        h - t
    } else {
        ring - (t - h)
    }
}

/// Overflow-free forward modular distance from `pos % ring` to `head % ring`.
/// Never computes `head + ring`, avoiding `u64` overflow for large rings.
#[inline]
pub fn ring_dist_to_head(head: u64, pos: u64, ring: u64) -> (dist: u64)
    ensures
        ring == 0 ==> dist == 0,
        ring > 0 ==> dist as int == ring_used_spec(head as int, pos as int, ring as int),
        ring > 0 ==> dist < ring,
{
    ring_used(head, pos, ring)
}

/// Validates and normalizes a checkpoint target cursor.
///
/// Returns `Some(new_tail)` iff `ring > 0`, `target % ring != tail % ring`, and
/// `target % ring` lies strictly closer to (or equal to) `head % ring` along the
/// live arc — ensuring `tail` only moves forward and never advances past `head`.
/// Returns `None` if no update should be performed (including when the ring is empty).
#[inline]
pub fn ring_checkpoint_tail(head: u64, tail: u64, target: u64, ring: u64) -> (res: Option<u64>)
    ensures
        match res {
            None => ring == 0
                || target % ring == tail % ring
                || ring_used_spec(head as int, target as int, ring as int)
                    > ring_used_spec(head as int, tail as int, ring as int),
            Some(new_tail) => {
                ring > 0
                && new_tail == target % ring
                && new_tail < ring
                && new_tail != tail % ring
                && ring_used_spec(head as int, new_tail as int, ring as int)
                    < ring_used_spec(head as int, tail as int, ring as int)
                && (forall|pos: int|
                    #[trigger] in_live_arc(new_tail as int, (head % ring) as int, ring as int, pos)
                    ==> in_live_arc((tail % ring) as int, (head % ring) as int, ring as int, pos))
            }
        },
        (ring > 0 && head % ring == tail % ring) ==> res is None,
{
    if ring == 0 {
        return None;
    }
    let h = head % ring;
    let t = tail % ring;
    let nt = target % ring;
    if nt == t {
        return None;
    }
    let d_target = ring_dist_to_head(h, nt, ring);
    let d_tail = ring_dist_to_head(h, t, ring);
    if d_target <= d_tail {
        proof {
            lemma_small_mod(h as nat, ring as nat);
            lemma_small_mod(t as nat, ring as nat);
            lemma_small_mod(nt as nat, ring as nat);
            assert(h % ring == h && t % ring == t && nt % ring == nt);
            assert(d_target < d_tail);
            assert forall|pos: int|
                #[trigger] in_live_arc(nt as int, h as int, ring as int, pos)
                implies in_live_arc(t as int, h as int, ring as int, pos)
            by {};
        }
        Some(nt)
    } else {
        proof {
            lemma_small_mod(h as nat, ring as nat);
            lemma_small_mod(t as nat, ring as nat);
            lemma_small_mod(nt as nat, ring as nat);
            assert(ring_used_spec(head as int, target as int, ring as int) == d_target as int);
            assert(ring_used_spec(head as int, tail as int, ring as int) == d_tail as int);
        }
        None
    }
}

// ---------------------------------------------------------------------------
// 3. Contiguous Ring Append & Wrap-Around Planner
// ---------------------------------------------------------------------------

/// Verified execution plan for appending a single contiguous frame to the ring.
#[cfg_attr(not(verus_keep_ghost), derive(Debug, Clone, Copy, PartialEq, Eq))]
pub struct RingAppendPlan {
    /// Ring-relative byte offset where the frame payload must be written.
    pub write_off: u64,
    /// If the append wrapped to offset 0, the ring-relative offset from which the
    /// unused tail `[pad..ring)` must be zero-padded before writing the frame.
    pub wrap_pad_start: Option<u64>,
    /// New normalized `head` cursor (`< ring`).
    pub new_head: u64,
    /// New normalized `tail` cursor (`< ring`).
    pub new_tail: u64,
    /// True iff existing un-checkpointed frames were dropped to make room.
    pub dropped_oldest: bool,
}

/// Computes a verified contiguous append plan for `JournalRing::append_inner`.
///
/// Returns:
/// - `Err(1)` if geometry is invalid (`ring == 0`, cursor out of bounds, `frame_len == 0`, or
///   `frame_len >= ring`).
/// - `Ok(None)` if `!allow_overwrite` and appending would overwrite or collide with an
///   un-checkpointed transaction (leaves the ring untouched).
/// - `Ok(Some(plan))` with proven in-bounds write offsets, exact wrap zero-padding,
///   strict non-empty cursors, and no-clobber disjointness when `!allow_overwrite`.
#[inline]
pub fn plan_ring_append(
    head: u64,
    tail: u64,
    ring: u64,
    frame_len: u64,
    allow_overwrite: bool,
) -> (res: Result<Option<RingAppendPlan>, u8>)
    ensures
        match res {
            Err(code) => code == 1
                && (ring == 0 || head >= ring || tail >= ring || frame_len == 0 || frame_len >= ring),
            Ok(None) => ring > 0 && head < ring && tail < ring
                && frame_len > 0 && frame_len < ring
                && !allow_overwrite && head != tail,
            Ok(Some(plan)) => {
                ring > 0 && head < ring && tail < ring && frame_len > 0 && frame_len < ring
                // 1. Contiguous in-bounds write.
                && (plan.write_off as int) + (frame_len as int) <= ring as int
                // 2. Valid non-empty cursors.
                && plan.new_head < ring && plan.new_tail < ring && plan.new_head != plan.new_tail
                && plan.new_head as int == ((plan.write_off as int) + (frame_len as int)) % (ring as int)
                // 3. Wrap-pad exactness.
                && (if frame_len > ring - head {
                    plan.wrap_pad_start == Some(head)
                        && plan.write_off == 0
                        && plan.new_head == frame_len
                } else {
                    plan.wrap_pad_start is None
                        && plan.write_off == head
                })
                // 4. No-clobber disjointness theorem for non-overwriting appends on non-empty rings.
                && ((!allow_overwrite && head != tail) ==> (
                    !plan.dropped_oldest
                    && plan.new_tail == tail
                    && (forall|pos: int|
                        #[trigger] in_live_arc(tail as int, head as int, ring as int, pos)
                        ==> !in_half_open(plan.write_off as int, (plan.write_off as int) + (frame_len as int), pos))
                    && (match plan.wrap_pad_start {
                        None => true,
                        Some(pad) =>
                            plan.new_head < plan.new_tail
                            && plan.new_tail <= pad
                            && pad < ring
                            && (forall|pos: int|
                                #[trigger] in_live_arc(tail as int, head as int, ring as int, pos)
                                ==> !in_half_open(pad as int, ring as int, pos)),
                    })
                    && (forall|pos: int|
                        #[trigger] in_live_arc(tail as int, head as int, ring as int, pos)
                        ==> in_live_arc(plan.new_tail as int, plan.new_head as int, ring as int, pos))
                    && (forall|pos: int|
                        #[trigger] in_half_open(plan.write_off as int, (plan.write_off as int) + (frame_len as int), pos)
                        ==> in_live_arc(plan.new_tail as int, plan.new_head as int, ring as int, pos))
                ))
                // 5. Overwrite cleanliness.
                && (plan.dropped_oldest ==> (
                    allow_overwrite
                    && plan.new_tail == plan.write_off
                    && ring_used_spec(plan.new_head as int, plan.new_tail as int, ring as int)
                        == frame_len as int
                ))
            }
        },
{
    if ring == 0 || head >= ring || tail >= ring || frame_len == 0 || frame_len >= ring {
        return Err(1);
    }

    let was_empty = head == tail;
    let wraps = frame_len > ring - head;
    let used = ring_used(head, tail, ring);
    let no_wrap_overflow = frame_len >= ring - used;

    if !allow_overwrite && !was_empty {
        let would_clobber = if wraps {
            tail > head || frame_len >= tail
        } else {
            no_wrap_overflow
        };
        if would_clobber {
            return Ok(None);
        }
    }

    if wraps {
        let drop_old = !was_empty && (tail > head || frame_len >= tail);
        let new_tail = if was_empty || drop_old { 0 } else { tail };
        let new_head = frame_len;
        proof {
            lemma_small_mod(frame_len as nat, ring as nat);
            assert((0 as int + frame_len as int) % (ring as int) == frame_len as int);
            if !allow_overwrite && !was_empty {
                assert(tail < head);
                assert(frame_len < tail);
                assert(!drop_old);
                assert(new_tail == tail);
                assert(new_head < new_tail && new_tail <= head && head < ring);
                assert forall|pos: int|
                    #[trigger] in_live_arc(tail as int, head as int, ring as int, pos)
                    implies !in_half_open(0, frame_len as int, pos)
                        && !in_half_open(head as int, ring as int, pos)
                        && in_live_arc(new_tail as int, new_head as int, ring as int, pos)
                by {};
                assert forall|pos: int|
                    #[trigger] in_half_open(0, frame_len as int, pos)
                    implies in_live_arc(new_tail as int, new_head as int, ring as int, pos)
                by {};
            }
            if drop_old {
                assert(allow_overwrite);
                assert(new_tail == 0);
                lemma_small_mod(0nat, ring as nat);
                assert(ring_used_spec(new_head as int, 0, ring as int) == frame_len as int);
            }
        }
        Ok(Some(RingAppendPlan {
            write_off: 0,
            wrap_pad_start: Some(head),
            new_head,
            new_tail,
            dropped_oldest: drop_old,
        }))
    } else {
        let drop_old = !was_empty && no_wrap_overflow;
        let new_tail = if drop_old { head } else { tail };
        let raw_end = head + frame_len;
        let new_head = if raw_end == ring { 0 } else { raw_end };
        proof {
            lemma_small_mod(head as nat, ring as nat);
            lemma_small_mod(tail as nat, ring as nat);
            if raw_end == ring {
                lemma_mod_self_0(ring as int);
                assert((raw_end as int) % (ring as int) == 0);
            } else {
                assert(raw_end < ring);
                lemma_small_mod(raw_end as nat, ring as nat);
                assert((raw_end as int) % (ring as int) == raw_end as int);
            }
            if !allow_overwrite && !was_empty {
                assert(!drop_old);
                assert(new_tail == tail);
                if head > tail {
                    assert(used == head - tail);
                    assert(frame_len < ring - (head - tail));
                    assert(raw_end < ring + tail);
                    if raw_end == ring {
                        assert(tail > 0);
                        assert(new_head == 0 && new_head != new_tail);
                    }
                } else {
                    assert(head < tail);
                    assert(used == ring - (tail - head));
                    assert(frame_len < tail - head);
                    assert(raw_end < tail && raw_end < ring);
                    assert(new_head == raw_end && new_head < new_tail);
                }
                assert forall|pos: int|
                    #[trigger] in_live_arc(tail as int, head as int, ring as int, pos)
                    implies !in_half_open(head as int, (head as int) + (frame_len as int), pos)
                        && in_live_arc(new_tail as int, new_head as int, ring as int, pos)
                by {};
                assert forall|pos: int|
                    #[trigger] in_half_open(head as int, (head as int) + (frame_len as int), pos)
                    implies in_live_arc(new_tail as int, new_head as int, ring as int, pos)
                by {};
            }
            if drop_old {
                assert(allow_overwrite);
                assert(new_tail == head);
                lemma_small_mod(new_head as nat, ring as nat);
                if raw_end == ring {
                    assert(new_head == 0 && head > 0);
                    assert(ring_used_spec(0, head as int, ring as int) == (ring - head) as int);
                } else {
                    assert(new_head == head + frame_len);
                    assert(ring_used_spec(new_head as int, head as int, ring as int) == frame_len as int);
                }
            }
        }
        Ok(Some(RingAppendPlan {
            write_off: head,
            wrap_pad_start: None,
            new_head,
            new_tail,
            dropped_oldest: drop_old,
        }))
    }
}

// ---------------------------------------------------------------------------
// 4. Recovery Scan Step Transitions
// ---------------------------------------------------------------------------

pub open spec fn ring_scan_segment_limit_spec(cursor: u64, head: u64, ring: u64) -> u64 {
    if cursor < head { head } else { ring }
}

/// Upper bound (exclusive) for the contiguous frame segment starting at `cursor`.
#[inline]
pub fn ring_scan_segment_limit(cursor: u64, head: u64, ring: u64) -> (limit: u64)
    requires
        ring > 0 && cursor < ring && head < ring && cursor != head,
    ensures
        limit == ring_scan_segment_limit_spec(cursor, head, ring),
        cursor < limit && limit <= ring,
        cursor < head ==> limit == head,
        cursor > head ==> limit == ring,
{
    if cursor < head { head } else { ring }
}

/// Validates and advances the recovery scan cursor by one frame of length `frame_len`.
///
/// Rejects zero-length frames and frames that overshoot `seg_limit` (preventing
/// straddling the wrap boundary or reading past `head`). Guarantees strictly
/// increasing `bytes_traversed` for bounded loop termination.
#[inline]
pub fn ring_scan_advance(
    cursor: u64,
    head: u64,
    ring: u64,
    frame_len: u64,
    bytes_traversed: u64,
) -> (res: Option<(u64, u64)>)
    requires
        ring > 0 && cursor < ring && head < ring && cursor != head && bytes_traversed < ring,
    ensures
        match res {
            None => frame_len == 0
                || frame_len > ring_scan_segment_limit_spec(cursor, head, ring) - cursor,
            Some((next_cursor, next_traversed)) => {
                let seg_limit = ring_scan_segment_limit_spec(cursor, head, ring);
                frame_len > 0
                && frame_len <= seg_limit - cursor
                && next_cursor < ring
                && next_cursor as int == ((cursor as int) + (frame_len as int)) % (ring as int)
                && next_traversed > bytes_traversed
            }
        },
{
    let seg_limit = ring_scan_segment_limit(cursor, head, ring);
    if frame_len == 0 || frame_len > seg_limit - cursor {
        return None;
    }
    let end = cursor + frame_len;
    let next_cursor = if end == ring { 0 } else { end };
    let next_traversed = bytes_traversed.saturating_add(frame_len);
    proof {
        if end == ring {
            lemma_mod_self_0(ring as int);
            assert((end as int) % (ring as int) == 0);
        } else {
            assert(end < ring);
            lemma_small_mod(end as nat, ring as nat);
            assert((end as int) % (ring as int) == end as int);
        }
        // `bytes_traversed < ring <= u64::MAX`, so saturating_add by `frame_len >= 1` strictly increases.
        assert(bytes_traversed < u64::MAX);
        assert(next_traversed > bytes_traversed);
    }
    Some((next_cursor, next_traversed))
}

/// Wraps the recovery scan cursor to `0` after encountering zero-padded tail bytes
/// when `cursor > head`. Guarantees strictly increasing `bytes_traversed`.
#[inline]
pub fn ring_scan_wrap_zero(
    cursor: u64,
    head: u64,
    ring: u64,
    bytes_traversed: u64,
) -> (res: Option<(u64, u64)>)
    requires
        ring > 0 && cursor < ring && head < ring && cursor != head && bytes_traversed < ring,
    ensures
        match res {
            None => cursor < head,
            Some((next_cursor, next_traversed)) => {
                cursor > head
                && next_cursor == 0
                && next_traversed > bytes_traversed
            }
        },
{
    if cursor > head {
        let step = ring - cursor;
        let next_traversed = bytes_traversed.saturating_add(step);
        proof {
            assert(step >= 1);
            assert(bytes_traversed < u64::MAX);
            assert(next_traversed > bytes_traversed);
        }
        Some((0, next_traversed))
    } else {
        None
    }
}

// ---------------------------------------------------------------------------
// 5. Transaction Sequence Modulo-64-Bit Window
// ---------------------------------------------------------------------------

#[inline]
fn wrapping_sub_u64(a: u64, b: u64) -> (res: u64)
    ensures
        res == wrapping_sub_u64_spec(a, b),
{
    a.wrapping_sub(b)
}

/// Validates a candidate transaction sequence number against the ring header and
/// previous scanned frame, rejecting future sequences and non-increasing steps
/// modulo 64-bit wrap-around.
#[inline]
pub fn tx_seq_is_valid_in_ring(seq: u64, prev_seq: Option<u64>, max_seq: u64) -> (ok: bool)
    ensures
        ok == tx_seq_valid_spec(seq, prev_seq, max_seq),
{
    if wrapping_sub_u64(max_seq, seq) >= (1u64 << 63) {
        return false;
    }
    if let Some(prev) = prev_seq {
        let step = wrapping_sub_u64(seq, prev);
        if step == 0 || step >= (1u64 << 63) {
            return false;
        }
    }
    true
}

/// Proves self-acceptance, duplicate rejection, and strict antisymmetry of the
/// 64-bit wrapping sequence order (no 2-cycles / wrap-around replay loops).
pub proof fn lemma_tx_seq_window_properties(a: u64, b: u64, max_seq: u64)
    ensures
        tx_seq_valid_spec(max_seq, None, max_seq),
        !tx_seq_valid_spec(a, Some(a), max_seq),
        tx_seq_valid_spec(b, Some(a), max_seq) ==> !tx_seq_valid_spec(a, Some(b), max_seq),
{
    assert(wrapping_sub_u64_spec(max_seq, max_seq) == 0);
    assert(wrapping_sub_u64_spec(a, a) == 0);
    assert(1u64 << 63 == 0x8000_0000_0000_0000u64) by (bit_vector);
}

// ---------------------------------------------------------------------------
// 6. Master-Epoch Fencing State Machine
// ---------------------------------------------------------------------------

/// Returns `true` if a decoded transaction carrying `frame_epoch` should be replayed
/// under minimum durable epoch `min_epoch` (legacy unfenced frames with `frame_epoch == 0`
/// always replay).
#[inline]
pub fn should_replay_frame_epoch(frame_epoch: u64, min_epoch: u64) -> (replay: bool)
    ensures
        replay == should_replay_epoch_spec(frame_epoch, min_epoch),
{
    frame_epoch == 0 || frame_epoch >= min_epoch
}

/// Computes the next strictly greater monotonic master epoch, returning `None` on overflow.
#[inline]
pub fn next_master_epoch(durable_epoch: u64) -> (res: Option<u64>)
    ensures
        match res {
            None => durable_epoch == u64::MAX,
            Some(next) => next > durable_epoch && next >= 1 && next == durable_epoch + 1,
        },
{
    durable_epoch.checked_add(1)
}

/// In-memory fencing state held by an active writer instance.
#[cfg_attr(not(verus_keep_ghost), derive(Debug, Clone, Copy, PartialEq, Eq))]
pub struct MasterFencingState {
    /// Expected epoch (`0` means legacy unfenced writer).
    pub expected_epoch: u64,
    /// Sticky latch set permanently once a conflicting durable epoch is observed.
    pub fenced_out: bool,
    /// Most recently observed conflicting durable epoch.
    pub observed_epoch: u64,
}

/// Verifies writer fencing against the currently durable Block 0 epoch.
///
/// Once `fenced_out` is latched, every subsequent call continues returning
/// `Err(observed_epoch)` even if `durable_epoch` were later reverted.
#[inline]
pub fn check_writer_fencing(
    state: MasterFencingState,
    durable_epoch: u64,
) -> (res: (MasterFencingState, Result<u64, u64>))
    ensures
        state.fenced_out ==> (res.0 == state && res.1 == Err::<u64, u64>(state.observed_epoch)),
        (!state.fenced_out && state.expected_epoch == 0)
            ==> (res.0 == state && res.1 == Ok::<u64, u64>(0)),
        (!state.fenced_out && state.expected_epoch > 0 && durable_epoch == state.expected_epoch)
            ==> (res.0 == state && res.1 == Ok::<u64, u64>(state.expected_epoch)),
        (!state.fenced_out && state.expected_epoch > 0 && durable_epoch != state.expected_epoch)
            ==> (res.0.fenced_out
                && res.0.expected_epoch == state.expected_epoch
                && res.0.observed_epoch == durable_epoch
                && res.1 == Err::<u64, u64>(durable_epoch)),
{
    if state.fenced_out {
        let obs = state.observed_epoch;
        return (state, Err(obs));
    }
    if state.expected_epoch == 0 {
        return (state, Ok(0));
    }
    if durable_epoch == state.expected_epoch {
        let exp = state.expected_epoch;
        return (state, Ok(exp));
    }
    let next_state = MasterFencingState {
        expected_epoch: state.expected_epoch,
        fenced_out: true,
        observed_epoch: durable_epoch,
    };
    (next_state, Err(durable_epoch))
}

/// Proves that once Writer B advances the durable epoch past Writer A's epoch:
/// 1. Writer A permanently latches `fenced_out = true` on its next fencing check.
/// 2. Any WAL2 frame tagged with Writer A's stale epoch is rejected on recovery.
/// 3. Writer B's frames and legacy epoch-0 frames continue to replay.
pub proof fn lemma_fencing_blocks_zombie_split_brain(
    state_a: MasterFencingState,
    epoch_a: u64,
    epoch_b: u64,
)
    requires
        state_a.expected_epoch == epoch_a,
        epoch_a >= 1,
        epoch_b > epoch_a,
    ensures
        !should_replay_epoch_spec(epoch_a, epoch_b),
        should_replay_epoch_spec(epoch_b, epoch_b),
        should_replay_epoch_spec(0, epoch_b),
        state_a.expected_epoch != epoch_b,
{
}

} // verus!

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_ring_used_and_checkpoint_tail_wrap_and_u64_max() {
        assert_eq!(ring_used(0, 0, 0), 0);
        assert_eq!(ring_used(10, 10, 100), 0);
        assert_eq!(ring_used(40, 10, 100), 30);
        assert_eq!(ring_used(10, 80, 100), 30);
        assert_eq!(ring_used(110, 10, 100), 0);

        // Empty ring rejects all checkpoint targets.
        assert_eq!(ring_checkpoint_tail(20, 20, 25, 100), None);
        assert_eq!(ring_checkpoint_tail(20, 20, 20, 100), None);
        assert_eq!(ring_checkpoint_tail(0, 0, 10, 0), None);

        // Normal arc [10 .. 50).
        assert_eq!(ring_checkpoint_tail(50, 10, 10, 100), None);
        assert_eq!(ring_checkpoint_tail(50, 10, 5, 100), None);
        assert_eq!(ring_checkpoint_tail(50, 10, 60, 100), None);
        assert_eq!(ring_checkpoint_tail(50, 10, 30, 100), Some(30));
        assert_eq!(ring_checkpoint_tail(50, 10, 50, 100), Some(50));

        // Wrapped arc [80 .. 20) mod 100.
        assert_eq!(ring_checkpoint_tail(20, 80, 70, 100), None);
        assert_eq!(ring_checkpoint_tail(20, 80, 30, 100), None);
        assert_eq!(ring_checkpoint_tail(20, 80, 90, 100), Some(90));
        assert_eq!(ring_checkpoint_tail(20, 80, 0, 100), Some(0));
        assert_eq!(ring_checkpoint_tail(20, 80, 10, 100), Some(10));
        assert_eq!(ring_checkpoint_tail(20, 80, 20, 100), Some(20));

        // Regression test for overflow-free distance calculation (`head + ring` would overflow u64).
        let big_ring = u64::MAX;
        let big_head = u64::MAX - 5;
        let big_tail = u64::MAX - 20;
        assert_eq!(ring_dist_to_head(big_head, big_tail, big_ring), 15);
        assert_eq!(
            ring_checkpoint_tail(big_head, big_tail, u64::MAX - 10, big_ring),
            Some(u64::MAX - 10)
        );
        assert_eq!(
            ring_checkpoint_tail(big_head, big_tail, u64::MAX - 2, big_ring),
            None
        );
    }

    #[test]
    fn test_plan_ring_append_no_clobber_and_overwrite_oracle() {
        // Invalid geometries.
        assert_eq!(plan_ring_append(0, 0, 0, 1, true), Err(1));
        assert_eq!(plan_ring_append(10, 0, 10, 1, true), Err(1));
        assert_eq!(plan_ring_append(0, 10, 10, 1, true), Err(1));
        assert_eq!(plan_ring_append(0, 0, 10, 0, true), Err(1));
        assert_eq!(plan_ring_append(0, 0, 10, 10, true), Err(1));

        for &ring in &[16u64, 32] {
            for head in 0..ring {
                for tail in 0..ring {
                    let mut live = [false; 32];
                    for (pos, slot) in live.iter_mut().take(ring as usize).enumerate() {
                        let p = pos as u64;
                        *slot = if tail <= head {
                            p >= tail && p < head
                        } else {
                            p >= tail || p < head
                        };
                    }
                    for frame_len in 1..ring {
                        // Non-overwrite mode.
                        let res = plan_ring_append(head, tail, ring, frame_len, false).unwrap();
                        if let Some(plan) = res {
                            assert!(!plan.dropped_oldest);
                            assert!(plan.write_off + frame_len <= ring);
                            assert_eq!(plan.new_head, (plan.write_off + frame_len) % ring);
                            assert_ne!(plan.new_head, plan.new_tail);

                            // No live byte may be written or zero-padded.
                            if head != tail {
                                assert_eq!(plan.new_tail, tail);
                                for p in plan.write_off..plan.write_off + frame_len {
                                    assert!(
                                        !live[p as usize],
                                        "clobbered live byte {p} (ring={ring} h={head} t={tail} len={frame_len})"
                                    );
                                }
                                if let Some(pad) = plan.wrap_pad_start {
                                    assert_eq!(pad, head);
                                    assert!(plan.new_head < plan.new_tail);
                                    for p in pad..ring {
                                        assert!(!live[p as usize]);
                                    }
                                }
                            }
                        } else {
                            assert_ne!(head, tail);
                        }

                        // Overwrite mode always succeeds.
                        let plan = plan_ring_append(head, tail, ring, frame_len, true)
                            .unwrap()
                            .unwrap();
                        assert!(plan.write_off + frame_len <= ring);
                        assert_eq!(plan.new_head, (plan.write_off + frame_len) % ring);
                        assert_ne!(plan.new_head, plan.new_tail);
                        if plan.dropped_oldest {
                            assert_eq!(plan.new_tail, plan.write_off);
                            assert_eq!(ring_used(plan.new_head, plan.new_tail, ring), frame_len);
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn test_ring_scan_transitions_and_termination() {
        // Non-wrapped: tail=4, head=28, frames=[8, 10, 6]
        let ring = 64u64;
        assert_eq!(ring_scan_segment_limit(4, 28, ring), 28);
        assert_eq!(ring_scan_advance(4, 28, ring, 0, 0), None);
        assert_eq!(ring_scan_advance(4, 28, ring, 25, 0), None);
        assert_eq!(ring_scan_wrap_zero(4, 28, ring, 0), None);
        let (c1, t1) = ring_scan_advance(4, 28, ring, 8, 0).unwrap();
        assert_eq!((c1, t1), (12, 8));
        let (c2, t2) = ring_scan_advance(c1, 28, ring, 10, t1).unwrap();
        assert_eq!((c2, t2), (22, 18));
        let (c3, t3) = ring_scan_advance(c2, 28, ring, 6, t2).unwrap();
        assert_eq!((c3, t3), (28, 24));

        // Wrapped: tail=40, head=18, frame at 40 (len=16 -> 56), zero pad [56..64), frame at 0 (len=18)
        assert_eq!(ring_scan_segment_limit(40, 18, ring), 64);
        let (c1, t1) = ring_scan_advance(40, 18, ring, 16, 0).unwrap();
        assert_eq!((c1, t1), (56, 16));
        assert_eq!(ring_scan_advance(56, 18, ring, 9, t1), None);
        let (c2, t2) = ring_scan_wrap_zero(56, 18, ring, t1).unwrap();
        assert_eq!((c2, t2), (0, 24));
        let (c3, t3) = ring_scan_advance(c2, 18, ring, 18, t2).unwrap();
        assert_eq!((c3, t3), (18, 42));
    }

    #[test]
    fn test_tx_seq_wrap_around_u64_max() {
        let s0 = u64::MAX - 2;
        let s1 = u64::MAX - 1;
        let s2 = u64::MAX;
        let s3 = 0u64;
        let s4 = 1u64;

        assert!(tx_seq_is_valid_in_ring(s0, None, s4));
        assert!(tx_seq_is_valid_in_ring(s1, Some(s0), s4));
        assert!(tx_seq_is_valid_in_ring(s2, Some(s1), s4));
        assert!(tx_seq_is_valid_in_ring(s3, Some(s2), s4));
        assert!(tx_seq_is_valid_in_ring(s4, Some(s3), s4));

        // Reject duplicates, regressions, and sequences ahead of max_seq.
        assert!(!tx_seq_is_valid_in_ring(s2, Some(s2), s4));
        assert!(!tx_seq_is_valid_in_ring(s1, Some(s2), s4));
        assert!(!tx_seq_is_valid_in_ring(s3, Some(s4), s4));
        assert!(!tx_seq_is_valid_in_ring(2, Some(s4), s4));
        assert!(!tx_seq_is_valid_in_ring(s4.wrapping_add(1u64 << 62), None, s4));
    }

    #[test]
    fn test_master_epoch_fencing_state_machine() {
        assert_eq!(next_master_epoch(0), Some(1));
        assert_eq!(next_master_epoch(41), Some(42));
        assert_eq!(next_master_epoch(u64::MAX), None);

        assert!(should_replay_frame_epoch(0, 10));
        assert!(!should_replay_frame_epoch(9, 10));
        assert!(should_replay_frame_epoch(10, 10));
        assert!(should_replay_frame_epoch(11, 10));

        // Unfenced legacy writer.
        let legacy = MasterFencingState {
            expected_epoch: 0,
            fenced_out: false,
            observed_epoch: 0,
        };
        assert_eq!(check_writer_fencing(legacy, 99), (legacy, Ok(0)));

        // Active writer epoch 5 -> ok, then epoch 6 observed -> permanently fenced.
        let s0 = MasterFencingState {
            expected_epoch: 5,
            fenced_out: false,
            observed_epoch: 0,
        };
        assert_eq!(check_writer_fencing(s0, 5), (s0, Ok(5)));
        let (s1, r1) = check_writer_fencing(s0, 6);
        assert_eq!(r1, Err(6));
        assert!(s1.fenced_out);
        assert_eq!(s1.observed_epoch, 6);

        // Sticky latch stays tripped even if durable epoch reverted to 5.
        let (s2, r2) = check_writer_fencing(s1, 5);
        assert_eq!(s2, s1);
        assert_eq!(r2, Err(6));
    }
}
