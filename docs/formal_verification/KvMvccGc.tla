--------------------------- MODULE KvMvccGc ---------------------------
(*
 * TLA+ Formal Specification for OIFS Embedded KV (`src/kv/mod.rs`) MVCC
 * Snapshot Isolation, `direct_flush` Transient Watermark Pinning, and
 * Background Compaction External-Blob Garbage Collection.
 *
 * Models concurrent `KvSnapshot` creation/drop racing against two-phase
 * `direct_flush` (which pins `prev_last_seq` before releasing the state lock)
 * and two-phase SST compaction using `snapshot_stripe`-based retention.
 *
 * Safety invariants:
 * 1. TypeOK: All state variables remain well-typed within bounds.
 * 2. SnapshotVisibilityPreserved: Every active snapshot always observes the
 *    exact version it pinned at creation time.
 * 3. NoPrematureBlobGc: External blobs referenced by active snapshots are never
 *    deleted before all snapshots referencing them are dropped.
 * 4. NoDanglingStoredBlob: Every stored version in MemTable or SSTs points to a
 *    live blob.
 * 5. LatestVersionPreserved: The newest committed version is always readable
 *    and its blob remains live.
 *)

EXTENDS Naturals, Sequences, FiniteSets

CONSTANTS
    SnapIds,  \* Set of concurrent snapshot handle IDs
    MaxSeq    \* Upper bound on committed MVCC sequence numbers

VARIABLES
    lastSeq,             \* Highest committed MVCC sequence number (0..MaxSeq)
    memVersions,         \* Subset of 1..MaxSeq stored in active MemTable
    sstVersions,         \* Subset of 1..MaxSeq stored in durable SSTs
    liveBlobs,           \* Subset of 1..MaxSeq whose external blob files exist
    activeSnaps,         \* [sid \in SnapIds] -> pinned read_seq (0 = inactive)
    snapExpected,        \* [sid \in SnapIds] -> expected visible version at snapshot time
    flushPhase,          \* "IDLE" | "FLUSHING"
    flushCommitSeq,      \* Commit seq chosen for in-flight direct_flush (0 when IDLE)
    flushPinnedSnaps,    \* Snapshot seq set (incl. prev_last_seq) pinned by direct_flush
    flushInputVersions,  \* Version set captured for in-flight direct_flush
    compactPhase,        \* "IDLE" | "COMPACTING"
    compactSnaps,        \* Active snapshot seq set captured when compaction starts
    compactInput         \* SST version set captured when compaction starts

vars == <<
    lastSeq, memVersions, sstVersions, liveBlobs,
    activeSnaps, snapExpected,
    flushPhase, flushCommitSeq, flushPinnedSnaps, flushInputVersions,
    compactPhase, compactSnaps, compactInput
>>

-----------------------------------------------------------------------------
(* Helper Operators mirroring `src/kv/mod.rs` *)

AllStoredVersions == memVersions \cup sstVersions

ActiveSnapSeqs ==
    { activeSnaps[sid] : sid \in { id \in SnapIds : activeSnaps[id] > 0 } }

SnapshotStripe(seq, snapSeqs) ==
    Cardinality({ s \in snapSeqs : s < seq })

\* Keeps the single newest version in each snapshot visibility stripe.
RetainedVersions(versions, snapSeqs) ==
    { v \in versions :
        ~(\E u \in versions : u > v /\ SnapshotStripe(u, snapSeqs) = SnapshotStripe(v, snapSeqs)) }

NewestVisible(versions, readSeq) ==
    LET vis == { v \in versions : v <= readSeq }
    IN IF vis = {}
       THEN 0
       ELSE CHOOSE m \in vis : \A x \in vis : m >= x

-----------------------------------------------------------------------------
(* Type Invariant *)

TypeOK ==
    /\ lastSeq \in 0..MaxSeq
    /\ memVersions \subseteq (1..MaxSeq)
    /\ sstVersions \subseteq (1..MaxSeq)
    /\ liveBlobs \subseteq (1..MaxSeq)
    /\ \A sid \in SnapIds : activeSnaps[sid] \in 0..MaxSeq
    /\ \A sid \in SnapIds : snapExpected[sid] \in 0..MaxSeq
    /\ flushPhase \in {"IDLE", "FLUSHING"}
    /\ flushCommitSeq \in 0..MaxSeq
    /\ flushPinnedSnaps \subseteq (1..MaxSeq)
    /\ flushInputVersions \subseteq (1..MaxSeq)
    /\ compactPhase \in {"IDLE", "COMPACTING"}
    /\ compactSnaps \subseteq (1..MaxSeq)
    /\ compactInput \subseteq (1..MaxSeq)

(* Initial State *)

Init ==
    /\ lastSeq = 0
    /\ memVersions = {}
    /\ sstVersions = {}
    /\ liveBlobs = {}
    /\ activeSnaps = [sid \in SnapIds |-> 0]
    /\ snapExpected = [sid \in SnapIds |-> 0]
    /\ flushPhase = "IDLE"
    /\ flushCommitSeq = 0
    /\ flushPinnedSnaps = {}
    /\ flushInputVersions = {}
    /\ compactPhase = "IDLE"
    /\ compactSnaps = {}
    /\ compactInput = {}

-----------------------------------------------------------------------------
(* KV Write, Flush, Compaction & Snapshot Actions *)

\* Standard write into MemTable creating a new blob for `lastSeq + 1`.
PutMem ==
    /\ flushPhase = "IDLE"
    /\ compactPhase = "IDLE"
    /\ lastSeq < MaxSeq
    /\ LET seq == lastSeq + 1
       IN /\ memVersions' = memVersions \cup {seq}
          /\ liveBlobs' = liveBlobs \cup {seq}
          /\ lastSeq' = seq
    /\ UNCHANGED <<
        sstVersions, activeSnaps, snapExpected,
        flushPhase, flushCommitSeq, flushPinnedSnaps, flushInputVersions,
        compactPhase, compactSnaps, compactInput
    >>

\* Phase 1 of `direct_flush`: pin `ActiveSnapSeqs \cup {prev_last_seq}` before releasing lock.
BeginDirectFlush ==
    /\ flushPhase = "IDLE"
    /\ compactPhase = "IDLE"
    /\ lastSeq < MaxSeq
    /\ LET commitSeq == lastSeq + 1
       IN /\ flushPinnedSnaps' =
                IF lastSeq > 0
                THEN ActiveSnapSeqs \cup {lastSeq}
                ELSE ActiveSnapSeqs
          /\ flushInputVersions' = memVersions \cup {commitSeq}
          /\ flushCommitSeq' = commitSeq
          /\ liveBlobs' = liveBlobs \cup {commitSeq}
          /\ flushPhase' = "FLUSHING"
    /\ UNCHANGED <<
        lastSeq, memVersions, sstVersions, activeSnaps, snapExpected,
        compactPhase, compactSnaps, compactInput
    >>

\* Phase 2 of `direct_flush`: prune shadowed versions per pinned stripe, install SST, delete dead blobs.
FinishDirectFlush ==
    /\ flushPhase = "FLUSHING"
    /\ LET kept == RetainedVersions(flushInputVersions, flushPinnedSnaps)
           dead == flushInputVersions \ kept
       IN /\ memVersions' = {}
          /\ sstVersions' = sstVersions \cup kept
          /\ liveBlobs' = liveBlobs \ dead
          /\ lastSeq' = flushCommitSeq
    /\ flushPhase' = "IDLE"
    /\ flushCommitSeq' = 0
    /\ flushPinnedSnaps' = {}
    /\ flushInputVersions' = {}
    /\ UNCHANGED <<activeSnaps, snapExpected, compactPhase, compactSnaps, compactInput>>

\* Phase 1 of background compaction: capture current active snapshots and SST versions.
BeginCompact ==
    /\ flushPhase = "IDLE"
    /\ compactPhase = "IDLE"
    /\ sstVersions /= {}
    /\ compactSnaps' = ActiveSnapSeqs
    /\ compactInput' = sstVersions
    /\ compactPhase' = "COMPACTING"
    /\ UNCHANGED <<
        lastSeq, memVersions, sstVersions, liveBlobs, activeSnaps, snapExpected,
        flushPhase, flushCommitSeq, flushPinnedSnaps, flushInputVersions
    >>

\* Phase 2 of background compaction: install compacted SSTs and GC dead external blobs.
FinishCompact ==
    /\ compactPhase = "COMPACTING"
    /\ LET kept == RetainedVersions(compactInput, compactSnaps)
           dead == compactInput \ kept
       IN /\ sstVersions' = kept
          /\ liveBlobs' = liveBlobs \ dead
    /\ compactPhase' = "IDLE"
    /\ compactSnaps' = {}
    /\ compactInput' = {}
    /\ UNCHANGED <<
        lastSeq, memVersions, activeSnaps, snapExpected,
        flushPhase, flushCommitSeq, flushPinnedSnaps, flushInputVersions
    >>

\* Non-blocking snapshot creation — allowed concurrently during flush and compaction!
TakeSnapshot(sid) ==
    /\ activeSnaps[sid] = 0
    /\ lastSeq > 0
    /\ activeSnaps' = [activeSnaps EXCEPT ![sid] = lastSeq]
    /\ snapExpected' = [snapExpected EXCEPT ![sid] = NewestVisible(AllStoredVersions, lastSeq)]
    /\ UNCHANGED <<
        lastSeq, memVersions, sstVersions, liveBlobs,
        flushPhase, flushCommitSeq, flushPinnedSnaps, flushInputVersions,
        compactPhase, compactSnaps, compactInput
    >>

\* Snapshot handle dropped, releasing its visibility pin.
DropSnapshot(sid) ==
    /\ activeSnaps[sid] > 0
    /\ activeSnaps' = [activeSnaps EXCEPT ![sid] = 0]
    /\ snapExpected' = [snapExpected EXCEPT ![sid] = 0]
    /\ UNCHANGED <<
        lastSeq, memVersions, sstVersions, liveBlobs,
        flushPhase, flushCommitSeq, flushPinnedSnaps, flushInputVersions,
        compactPhase, compactSnaps, compactInput
    >>

-----------------------------------------------------------------------------
(* Next State Relation *)

Next ==
    \/ PutMem
    \/ BeginDirectFlush
    \/ FinishDirectFlush
    \/ BeginCompact
    \/ FinishCompact
    \/ (\E sid \in SnapIds : TakeSnapshot(sid) \/ DropSnapshot(sid))

Spec == Init /\ [][Next]_vars

-----------------------------------------------------------------------------
(* Safety Properties / Formal Invariants *)

\* INVARIANT 1: Every active snapshot observes the exact version it pinned at creation time.
SnapshotVisibilityPreserved ==
    \A sid \in SnapIds :
        activeSnaps[sid] > 0 =>
            NewestVisible(AllStoredVersions, activeSnaps[sid]) = snapExpected[sid]

\* INVARIANT 2: External blobs visible to active snapshots are never prematurely garbage-collected.
NoPrematureBlobGc ==
    \A sid \in SnapIds :
        (activeSnaps[sid] > 0 /\ snapExpected[sid] > 0) =>
            snapExpected[sid] \in liveBlobs

\* INVARIANT 3: No stored entry in MemTable or SSTs references a deleted blob.
NoDanglingStoredBlob ==
    AllStoredVersions \subseteq liveBlobs

\* INVARIANT 4: Latest committed version is always readable and backed by a live blob.
LatestVersionPreserved ==
    lastSeq > 0 =>
        (NewestVisible(AllStoredVersions, lastSeq) = lastSeq /\ lastSeq \in liveBlobs)

=============================================================================
