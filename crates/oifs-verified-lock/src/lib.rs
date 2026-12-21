//! Unbounded Verus formal verification of OIFS's shared-disk byte-range lock
//! geometry and in-process inode lease refcount state machine (`#![no_std]`,
//! zero `alloc`, zero runtime dependencies).
//!
//! Used directly by `oifs::shared_lock` so there is zero Spec-Code Drift
//! between the verified implementation and production code.
//!
//! Every property here is verified for **arbitrary** `u64` block layouts,
//! inode IDs, and `u32` reader counts with **zero** `assume`, `admit`, or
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

/// Filesystem block size in bytes.
pub const BLOCK_SIZE: u64 = 4096;

/// On-disk fixed inode slot size in bytes.
pub const INODE_SLOT_SIZE: u64 = 256;

// ---------------------------------------------------------------------------
// 2. Byte-Range Lock Geometry
// ---------------------------------------------------------------------------

/// Non-empty physical byte range `[start, start + len)` within an image file.
#[cfg_attr(not(verus_keep_ghost), derive(Debug, Clone, Copy, PartialEq, Eq))]
pub struct ByteRange {
    pub start: u64,
    pub len: u64,
}

/// True iff `r` is non-empty and `r.start + r.len` does not overflow `u64`.
pub open spec fn range_wf(r: ByteRange) -> bool {
    r.len > 0 && (r.start as int) + (r.len as int) <= u64::MAX as int
}

/// True iff two well-formed half-open ranges do not share any byte offset.
pub open spec fn ranges_disjoint(a: ByteRange, b: ByteRange) -> bool {
    (a.start as int) + (a.len as int) <= (b.start as int)
        || (b.start as int) + (b.len as int) <= (a.start as int)
}

/// True iff `outer` completely covers `inner`.
pub open spec fn range_contains(outer: ByteRange, inner: ByteRange) -> bool {
    (outer.start as int) <= (inner.start as int)
        && (inner.start as int) + (inner.len as int) <= (outer.start as int) + (outer.len as int)
}

/// Spec-level inode slot byte range when parameters are valid and overflow-free.
pub open spec fn inode_slot_range_spec(
    inode_table_block: u64,
    data_block_start: u64,
    usable_inodes: u64,
    inode_id: u64,
) -> Option<ByteRange> {
    let table_off = (inode_table_block as int) * (BLOCK_SIZE as int);
    let slot_off = (inode_id as int) * (INODE_SLOT_SIZE as int);
    let start = table_off + slot_off;
    let end = start + (INODE_SLOT_SIZE as int);
    let data_off = (data_block_start as int) * (BLOCK_SIZE as int);
    if inode_id < usable_inodes
        && table_off <= u64::MAX as int
        && slot_off <= u64::MAX as int
        && start <= u64::MAX as int
        && end <= u64::MAX as int
        && data_off <= u64::MAX as int
        && end <= data_off
    {
        Some(ByteRange {
            start: start as u64,
            len: INODE_SLOT_SIZE,
        })
    } else {
        None
    }
}

/// Spec-level Level 2 bitmap + WAL byte range when parameters are valid and overflow-free.
pub open spec fn alloc_wal_range_spec(
    inode_bitmap_block: u64,
    inode_table_block: u64,
) -> Option<ByteRange> {
    let start = (inode_bitmap_block as int) * (BLOCK_SIZE as int);
    let end = (inode_table_block as int) * (BLOCK_SIZE as int);
    if inode_table_block > inode_bitmap_block
        && start <= u64::MAX as int
        && end <= u64::MAX as int
    {
        Some(ByteRange {
            start: start as u64,
            len: (end - start) as u64,
        })
    } else {
        None
    }
}

/// Spec-level full-metadata recovery lock range `[0, data_block_start * 4096)`.
pub open spec fn recovery_range_spec(data_block_start: u64) -> Option<ByteRange> {
    let len = (data_block_start as int) * (BLOCK_SIZE as int);
    if data_block_start > 0 && len <= u64::MAX as int {
        Some(ByteRange {
            start: 0,
            len: len as u64,
        })
    } else {
        None
    }
}

impl ByteRange {
    /// Returns `Some(start + len)` when it fits in `u64`, or `None` on overflow.
    #[inline]
    pub fn end(self) -> (res: Option<u64>)
        ensures
            match res {
                Some(e) => e as int == (self.start as int) + (self.len as int),
                None => (self.start as int) + (self.len as int) > u64::MAX as int,
            },
    {
        if self.len <= u64::MAX - self.start {
            Some(self.start + self.len)
        } else {
            None
        }
    }

    /// Returns `true` iff `self` and `other` share any byte (or overflow `u64`).
    #[inline]
    pub fn overlaps(self, other: Self) -> (res: bool)
        ensures
            (range_wf(self) && range_wf(other)) ==> (res == !ranges_disjoint(self, other)),
    {
        let a_start = self.start;
        let b_start = other.start;
        match (self.end(), other.end()) {
            (Some(a_end), Some(b_end)) => a_start < b_end && b_start < a_end,
            _ => true,
        }
    }
}

/// Overflow-free Level 1 lock range covering exactly one 256-byte inode slot.
#[inline]
pub fn inode_slot_lock_range_raw(
    inode_table_block: u64,
    data_block_start: u64,
    usable_inodes: u64,
    inode_id: u64,
) -> (res: Option<ByteRange>)
    ensures
        res == inode_slot_range_spec(inode_table_block, data_block_start, usable_inodes, inode_id),
        match res {
            Some(r) => range_wf(r) && r.len == INODE_SLOT_SIZE,
            None => true,
        },
{
    if inode_id >= usable_inodes {
        return None;
    }
    if inode_table_block > u64::MAX / BLOCK_SIZE {
        return None;
    }
    let table_off = inode_table_block * BLOCK_SIZE;
    if inode_id > u64::MAX / INODE_SLOT_SIZE {
        return None;
    }
    let slot_off = inode_id * INODE_SLOT_SIZE;
    if slot_off > u64::MAX - table_off {
        return None;
    }
    let start = table_off + slot_off;
    if INODE_SLOT_SIZE > u64::MAX - start {
        return None;
    }
    let end = start + INODE_SLOT_SIZE;
    if data_block_start > u64::MAX / BLOCK_SIZE {
        return None;
    }
    let data_off = data_block_start * BLOCK_SIZE;
    if end > data_off {
        return None;
    }
    Some(ByteRange {
        start,
        len: INODE_SLOT_SIZE,
    })
}

/// Overflow-free Level 2 lock range covering `[inode_bitmap_block * 4096, inode_table_block * 4096)`.
#[inline]
pub fn alloc_wal_lock_range_raw(
    inode_bitmap_block: u64,
    inode_table_block: u64,
) -> (res: Option<ByteRange>)
    ensures
        res == alloc_wal_range_spec(inode_bitmap_block, inode_table_block),
        match res {
            Some(r) => range_wf(r),
            None => true,
        },
{
    if inode_table_block <= inode_bitmap_block {
        return None;
    }
    if inode_bitmap_block > u64::MAX / BLOCK_SIZE || inode_table_block > u64::MAX / BLOCK_SIZE {
        return None;
    }
    let start = inode_bitmap_block * BLOCK_SIZE;
    let end = inode_table_block * BLOCK_SIZE;
    Some(ByteRange {
        start,
        len: end - start,
    })
}

/// Overflow-free full-metadata recovery lock range covering `[0, data_block_start * 4096)`.
#[inline]
pub fn recovery_lock_range_raw(data_block_start: u64) -> (res: Option<ByteRange>)
    ensures
        res == recovery_range_spec(data_block_start),
        match res {
            Some(r) => range_wf(r) && r.start == 0,
            None => true,
        },
{
    if data_block_start == 0 || data_block_start > u64::MAX / BLOCK_SIZE {
        return None;
    }
    Some(ByteRange {
        start: 0,
        len: data_block_start * BLOCK_SIZE,
    })
}

/// Proves that any two distinct valid inode IDs map to strictly disjoint 256-byte lock ranges.
pub proof fn lemma_distinct_inode_slots_disjoint(
    inode_table_block: u64,
    data_block_start: u64,
    usable_inodes: u64,
    i: u64,
    j: u64,
)
    requires
        i != j,
        inode_slot_range_spec(inode_table_block, data_block_start, usable_inodes, i) is Some,
        inode_slot_range_spec(inode_table_block, data_block_start, usable_inodes, j) is Some,
    ensures
        ranges_disjoint(
            inode_slot_range_spec(inode_table_block, data_block_start, usable_inodes, i)->Some_0,
            inode_slot_range_spec(inode_table_block, data_block_start, usable_inodes, j)->Some_0,
        ),
{
    if i < j {
        assert((i as int + 1) * 256 <= (j as int) * 256) by (nonlinear_arith)
            requires i < j;
    } else {
        assert((j as int + 1) * 256 <= (i as int) * 256) by (nonlinear_arith)
            requires j < i;
    }
}

/// Proves that every valid Level 1 inode slot lock range is strictly disjoint from
/// the Level 2 bitmap + WAL lock range.
pub proof fn lemma_inode_slot_disjoint_from_alloc_wal(
    inode_bitmap_block: u64,
    inode_table_block: u64,
    data_block_start: u64,
    usable_inodes: u64,
    inode_id: u64,
)
    requires
        alloc_wal_range_spec(inode_bitmap_block, inode_table_block) is Some,
        inode_slot_range_spec(inode_table_block, data_block_start, usable_inodes, inode_id) is Some,
    ensures
        ranges_disjoint(
            alloc_wal_range_spec(inode_bitmap_block, inode_table_block)->Some_0,
            inode_slot_range_spec(inode_table_block, data_block_start, usable_inodes, inode_id)->Some_0,
        ),
{
}

/// Proves that the full-metadata recovery lock completely covers both the Level 2
/// bitmap/WAL region and every valid Level 1 inode slot.
pub proof fn lemma_recovery_lock_contains_metadata(
    inode_bitmap_block: u64,
    inode_table_block: u64,
    data_block_start: u64,
    usable_inodes: u64,
    inode_id: u64,
)
    requires
        inode_bitmap_block < inode_table_block,
        inode_table_block <= data_block_start,
        recovery_range_spec(data_block_start) is Some,
        alloc_wal_range_spec(inode_bitmap_block, inode_table_block) is Some,
        inode_slot_range_spec(inode_table_block, data_block_start, usable_inodes, inode_id) is Some,
    ensures
        range_contains(
            recovery_range_spec(data_block_start)->Some_0,
            alloc_wal_range_spec(inode_bitmap_block, inode_table_block)->Some_0,
        ),
        range_contains(
            recovery_range_spec(data_block_start)->Some_0,
            inode_slot_range_spec(inode_table_block, data_block_start, usable_inodes, inode_id)->Some_0,
        ),
{
    assert((inode_table_block as int) * 4096 <= (data_block_start as int) * 4096)
        by (nonlinear_arith)
        requires inode_table_block <= data_block_start;
}

// ---------------------------------------------------------------------------
// 3. In-Process Inode Lease Refcount State Machine
// ---------------------------------------------------------------------------

/// Per-inode in-process lease state coordinating reader coalescing and exclusive writes.
#[cfg_attr(not(verus_keep_ghost), derive(Debug, Clone, Copy, PartialEq, Eq, Default))]
pub struct InodeLeaseState {
    pub readers: u32,
    pub has_writer: bool,
    pub kernel_busy: bool,
}

/// Next step after requesting a shared read lease.
#[cfg_attr(not(verus_keep_ghost), derive(Debug, Clone, Copy, PartialEq, Eq))]
pub enum ReadBeginStep {
    /// Another thread holds a writer or is performing a `0->1` / `1->0` kernel transition.
    Wait,
    /// Shared kernel lock is already held by another thread in this process (0 syscalls).
    Reused,
    /// Caller is the first reader and must acquire the kernel `F_RDLCK` outside the shard mutex.
    AcquireKernel,
}

/// Next step after requesting release of a shared read lease.
#[cfg_attr(not(verus_keep_ghost), derive(Debug, Clone, Copy, PartialEq, Eq))]
pub enum ReadReleaseStep {
    /// Caller must wait for an in-flight kernel transition before releasing.
    Wait,
    /// Other readers remain active in this process (0 syscalls).
    ReleasedLocal,
    /// Caller is the last reader and must drop the kernel `F_RDLCK` outside the shard mutex.
    ReleaseKernel,
}

/// Next step after requesting an exclusive write lease.
#[cfg_attr(not(verus_keep_ghost), derive(Debug, Clone, Copy, PartialEq, Eq))]
pub enum WriteBeginStep {
    /// Another writer, reader, or kernel transition is active.
    Busy,
    /// Caller reserved the in-process writer slot and must acquire kernel `F_WRLCK`.
    AcquireKernel,
}

/// Mutual-exclusion invariant for [`InodeLeaseState`].
pub open spec fn lease_wf(s: InodeLeaseState) -> bool {
    !(s.has_writer && s.readers > 0)
        && !(s.has_writer && s.kernel_busy)
        && !(s.kernel_busy && s.readers > 0)
}

impl InodeLeaseState {
    /// Creates an idle lease state.
    #[inline]
    pub fn new() -> (s: Self)
        ensures
            lease_wf(s),
            s.readers == 0 && !s.has_writer && !s.kernel_busy,
    {
        Self {
            readers: 0,
            has_writer: false,
            kernel_busy: false,
        }
    }

    /// Returns `true` iff no reader, writer, or kernel transition is active.
    #[inline]
    pub fn is_idle(self) -> (idle: bool)
        ensures
            idle <==> (self.readers == 0 && !self.has_writer && !self.kernel_busy),
    {
        self.readers == 0 && !self.has_writer && !self.kernel_busy
    }

    /// Attempts to enter a shared read lease, acquiring the kernel lock only on the `0 -> 1` edge.
    #[inline]
    pub fn try_begin_read(&mut self) -> (step: ReadBeginStep)
        requires
            lease_wf(*old(self)),
        ensures
            lease_wf(*final(self)),
            match step {
                ReadBeginStep::Wait => *final(self) == *old(self),
                ReadBeginStep::Reused => {
                    old(self).readers > 0
                    && old(self).readers < u32::MAX
                    && final(self).readers == old(self).readers + 1
                    && !final(self).has_writer
                    && !final(self).kernel_busy
                }
                ReadBeginStep::AcquireKernel => {
                    old(self).readers == 0
                    && !old(self).has_writer
                    && !old(self).kernel_busy
                    && final(self).readers == 0
                    && !final(self).has_writer
                    && final(self).kernel_busy
                }
            },
    {
        if self.has_writer || self.kernel_busy {
            return ReadBeginStep::Wait;
        }
        if self.readers > 0 {
            if self.readers < u32::MAX {
                self.readers += 1;
                return ReadBeginStep::Reused;
            }
            return ReadBeginStep::Wait;
        }
        self.kernel_busy = true;
        ReadBeginStep::AcquireKernel
    }

    /// Completes an in-flight `0 -> 1` kernel reader lock acquisition.
    #[inline]
    pub fn finish_begin_read(&mut self, ok: bool)
        requires
            lease_wf(*old(self)),
            old(self).kernel_busy,
        ensures
            lease_wf(*final(self)),
            !final(self).kernel_busy,
            !final(self).has_writer,
            ok ==> final(self).readers == 1,
            !ok ==> final(self).readers == 0,
    {
        self.kernel_busy = false;
        if ok {
            self.readers = 1;
        }
    }

    /// Attempts to release one shared read lease, dropping the kernel lock only on the `1 -> 0` edge.
    #[inline]
    pub fn try_begin_read_release(&mut self) -> (step: ReadReleaseStep)
        requires
            lease_wf(*old(self)),
            old(self).kernel_busy || old(self).readers > 0,
        ensures
            lease_wf(*final(self)),
            match step {
                ReadReleaseStep::Wait => old(self).kernel_busy && *final(self) == *old(self),
                ReadReleaseStep::ReleasedLocal => {
                    old(self).readers > 1
                    && final(self).readers == old(self).readers - 1
                    && !final(self).has_writer
                    && !final(self).kernel_busy
                }
                ReadReleaseStep::ReleaseKernel => {
                    old(self).readers == 1
                    && final(self).readers == 0
                    && !final(self).has_writer
                    && final(self).kernel_busy
                }
            },
    {
        if self.kernel_busy {
            return ReadReleaseStep::Wait;
        }
        if self.readers > 1 {
            self.readers -= 1;
            return ReadReleaseStep::ReleasedLocal;
        }
        self.readers = 0;
        self.kernel_busy = true;
        ReadReleaseStep::ReleaseKernel
    }

    /// Completes an in-flight `1 -> 0` kernel reader lock release.
    #[inline]
    pub fn finish_read_release(&mut self)
        requires
            lease_wf(*old(self)),
            old(self).kernel_busy,
        ensures
            lease_wf(*final(self)),
            final(self).readers == 0 && !final(self).has_writer && !final(self).kernel_busy,
    {
        self.kernel_busy = false;
    }

    /// Attempts to reserve an exclusive write lease (succeeds iff completely idle).
    #[inline]
    pub fn try_begin_write(&mut self) -> (step: WriteBeginStep)
        requires
            lease_wf(*old(self)),
        ensures
            lease_wf(*final(self)),
            match step {
                WriteBeginStep::Busy => *final(self) == *old(self) && !(old(self).readers == 0 && !old(self).has_writer && !old(self).kernel_busy),
                WriteBeginStep::AcquireKernel => {
                    old(self).readers == 0
                    && !old(self).has_writer
                    && !old(self).kernel_busy
                    && final(self).readers == 0
                    && final(self).has_writer
                    && !final(self).kernel_busy
                }
            },
    {
        if self.has_writer || self.readers > 0 || self.kernel_busy {
            return WriteBeginStep::Busy;
        }
        self.has_writer = true;
        WriteBeginStep::AcquireKernel
    }

    /// Releases an active exclusive write lease.
    #[inline]
    pub fn finish_write_release(&mut self)
        requires
            lease_wf(*old(self)),
            old(self).has_writer,
        ensures
            lease_wf(*final(self)),
            final(self).readers == 0 && !final(self).has_writer && !final(self).kernel_busy,
    {
        self.has_writer = false;
    }
}

// ---------------------------------------------------------------------------
// 4. SharedImagePool Second-Chance Clock Eviction Safety & Liveness
// ---------------------------------------------------------------------------

/// Single-step eviction decision for the `SharedImagePool` Second-Chance Clock ring.
#[cfg_attr(not(verus_keep_ghost), derive(Debug, Clone, Copy, PartialEq, Eq))]
pub enum EvictDecision {
    /// Entry holds active caller references or OS leases and must never be evicted.
    SkipBusy,
    /// Entry is idle but recently referenced; clear its bit and grant a second chance.
    ClearAndRequeue,
    /// Entry is idle and unreferenced; safe to evict outside shard locks.
    Evict,
}

/// Pure Second-Chance Clock eviction step shared with `oifs::shared_pool`.
#[inline]
pub fn second_chance_decision(is_idle: bool, referenced: bool) -> (d: EvictDecision)
    ensures
        !is_idle ==> d == EvictDecision::SkipBusy,
        (is_idle && referenced) ==> d == EvictDecision::ClearAndRequeue,
        (is_idle && !referenced) ==> d == EvictDecision::Evict,
{
    if !is_idle {
        EvictDecision::SkipBusy
    } else if referenced {
        EvictDecision::ClearAndRequeue
    } else {
        EvictDecision::Evict
    }
}

/// Snapshot of a single pool ring slot for Second-Chance Clock victim selection.
#[cfg_attr(not(verus_keep_ghost), derive(Debug, Clone, Copy, PartialEq, Eq))]
pub struct ClockSlot {
    pub idle: bool,
    pub referenced: bool,
}

/// True iff at least one slot in `slots` is idle and eligible for eviction.
pub open spec fn has_idle_slot(slots: Seq<ClockSlot>) -> bool {
    exists|i: int| 0 <= i < slots.len() && (#[trigger] slots[i]).idle
}

/// True iff at least one slot in `slots` is both idle and cold (`!referenced`).
pub open spec fn has_cold_idle_slot(slots: Seq<ClockSlot>) -> bool {
    exists|i: int| 0 <= i < slots.len() && (#[trigger] slots[i]).idle && !slots[i].referenced
}

/// Two-pass Second-Chance Clock victim search over an arbitrary-length ring slice.
///
/// Proves unboundedly for all `slots.len()`:
/// - **Termination** in at most `2 * slots.len()` steps;
/// - **Safety**: never selects a busy slot (`!idle`);
/// - **Liveness**: selects a victim iff at least one idle slot exists;
/// - **Cold-before-hot priority**: picks the earliest cold idle slot in pass 0 if
///   one exists, otherwise the earliest idle slot in pass 1 (after clearing bits).
pub fn find_second_chance_victim(slots: &[ClockSlot]) -> (res: Option<usize>)
    ensures
        has_idle_slot(slots@) <==> res is Some,
        match res {
            Some(idx) => idx < slots.len() && slots@[idx as int].idle,
            None => true,
        },
        has_cold_idle_slot(slots@) ==> match res {
            Some(idx) =>
                !slots@[idx as int].referenced
                && (forall|j: int| 0 <= j < idx ==>
                    !((#[trigger] slots@[j]).idle && !slots@[j].referenced)),
            None => false,
        },
        (!has_cold_idle_slot(slots@) && has_idle_slot(slots@)) ==> match res {
            Some(idx) =>
                slots@[idx as int].idle
                && (forall|j: int| 0 <= j < idx ==> !(#[trigger] slots@[j]).idle),
            None => false,
        },
{
    let n = slots.len();
    // Pass 0: evict the earliest cold idle slot (hot idle slots get a second chance).
    let mut i: usize = 0;
    while i < n
        invariant
            0 <= i <= n,
            n == slots.len(),
            forall|j: int| 0 <= j < i ==> !((#[trigger] slots@[j]).idle && !slots@[j].referenced),
        decreases n - i,
    {
        match second_chance_decision(slots[i].idle, slots[i].referenced) {
            EvictDecision::Evict => {
                proof {
                    assert(slots@[i as int].idle && !slots@[i as int].referenced);
                }
                return Some(i);
            }
            EvictDecision::SkipBusy | EvictDecision::ClearAndRequeue => {
                i += 1;
            }
        }
    }

    proof {
        assert(!has_cold_idle_slot(slots@));
    }

    // Pass 1: all reference bits from pass 0 have been cleared; evict earliest idle slot.
    let mut k: usize = 0;
    while k < n
        invariant
            0 <= k <= n,
            n == slots.len(),
            !has_cold_idle_slot(slots@),
            forall|j: int| 0 <= j < k ==> !(#[trigger] slots@[j]).idle,
        decreases n - k,
    {
        match second_chance_decision(slots[k].idle, false) {
            EvictDecision::Evict => {
                proof {
                    assert(slots@[k as int].idle);
                }
                return Some(k);
            }
            EvictDecision::SkipBusy | EvictDecision::ClearAndRequeue => {
                k += 1;
            }
        }
    }

    None
}

} // verus!

#[cfg(all(test, not(verus_keep_ghost)))]
mod tests {
    use super::*;

    #[test]
    fn test_lock_range_geometry_disjoint_and_contained() {
        let ib = 1;
        let it = 35; // e.g., 1 inode bm + 1 data bm + 33 WAL
        let data_start = 99;
        let usable = (data_start - it) * (BLOCK_SIZE / INODE_SLOT_SIZE);

        let wal = alloc_wal_lock_range_raw(ib, it).unwrap();
        let rec = recovery_lock_range_raw(data_start).unwrap();
        assert_eq!(rec.start, 0);
        assert!(wal.start >= rec.start && wal.end().unwrap() <= rec.end().unwrap());

        let s0 = inode_slot_lock_range_raw(it, data_start, usable, 0).unwrap();
        let s1 = inode_slot_lock_range_raw(it, data_start, usable, 1).unwrap();
        let last = inode_slot_lock_range_raw(it, data_start, usable, usable - 1).unwrap();
        assert!(!s0.overlaps(s1));
        assert!(!s0.overlaps(wal));
        assert!(!last.overlaps(wal));
        assert!(last.end().unwrap() <= rec.end().unwrap());
        assert_eq!(inode_slot_lock_range_raw(it, data_start, usable, usable), None);
        assert_eq!(alloc_wal_lock_range_raw(10, 10), None);
        assert_eq!(recovery_lock_range_raw(0), None);
        // Overflow guards.
        assert_eq!(recovery_lock_range_raw(u64::MAX), None);
        assert_eq!(
            ByteRange {
                start: u64::MAX,
                len: 2,
            }
            .end(),
            None
        );
    }

    #[test]
    fn test_inode_lease_state_machine_transitions() {
        let mut s = InodeLeaseState::new();
        assert!(s.is_idle());

        // First reader triggers kernel acquire; second reuses locally.
        assert_eq!(s.try_begin_read(), ReadBeginStep::AcquireKernel);
        assert_eq!(s.try_begin_read(), ReadBeginStep::Wait);
        assert_eq!(s.try_begin_write(), WriteBeginStep::Busy);
        s.finish_begin_read(true);
        assert_eq!(s.try_begin_read(), ReadBeginStep::Reused);
        assert_eq!(s.readers, 2);

        // Writer rejected while readers hold lease.
        assert_eq!(s.try_begin_write(), WriteBeginStep::Busy);

        // Only last reader drops kernel lock.
        assert_eq!(s.try_begin_read_release(), ReadReleaseStep::ReleasedLocal);
        assert_eq!(s.readers, 1);
        assert_eq!(s.try_begin_read_release(), ReadReleaseStep::ReleaseKernel);
        s.finish_read_release();
        assert!(s.is_idle());

        // Failed 0->1 returns cleanly to idle.
        assert_eq!(s.try_begin_read(), ReadBeginStep::AcquireKernel);
        s.finish_begin_read(false);
        assert!(s.is_idle());

        // Exclusive write roundtrip.
        assert_eq!(s.try_begin_write(), WriteBeginStep::AcquireKernel);
        assert_eq!(s.try_begin_read(), ReadBeginStep::Wait);
        assert_eq!(s.try_begin_write(), WriteBeginStep::Busy);
        s.finish_write_release();
        assert!(s.is_idle());
    }

    #[test]
    fn test_second_chance_clock_sweep_safety_and_priority() {
        assert_eq!(find_second_chance_victim(&[]), None);
        let all_busy = [
            ClockSlot {
                idle: false,
                referenced: false,
            },
            ClockSlot {
                idle: false,
                referenced: true,
            },
        ];
        assert_eq!(find_second_chance_victim(&all_busy), None);

        // Cold idle slot (index 2) wins over earlier hot idle slot (index 1).
        let mixed = [
            ClockSlot {
                idle: false,
                referenced: false,
            },
            ClockSlot {
                idle: true,
                referenced: true,
            },
            ClockSlot {
                idle: true,
                referenced: false,
            },
        ];
        assert_eq!(find_second_chance_victim(&mixed), Some(2));

        // When all idle slots are hot, pass 1 picks the earliest idle slot (index 1).
        let all_hot_idle = [
            ClockSlot {
                idle: false,
                referenced: false,
            },
            ClockSlot {
                idle: true,
                referenced: true,
            },
            ClockSlot {
                idle: true,
                referenced: true,
            },
        ];
        assert_eq!(find_second_chance_victim(&all_hot_idle), Some(1));
    }
}
