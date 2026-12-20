----------------------- MODULE MasterEpochFencing -----------------------
(*
 * TLA+ Formal Specification for OIFS Block 0 Master Fencing (`OFEN`) and
 * WAL v2 (`WAL2`) `master_epoch` Split-Brain / Zombie-Replay Protection.
 *
 * Models multiple writer processes mounting, pausing (GC/scheduling freeze or
 * network partition), resuming with stale epochs, emitting delayed zombie WAL2
 * frames, fencing out permanently, and crashing/recovering via
 * `JournalRing::recover_with_min_epoch(durableEpoch)`.
 *
 * Safety invariants:
 * 1. TypeOK: All state variables remain well-typed within bounds.
 * 2. NoZombieReplayInvariant: Recovery never replays stale WAL2 frames with
 *    `0 < epoch < recoveryMinEpoch`.
 * 3. UniqueActiveEpochOwner: No two non-fenced writers ever hold the same epoch.
 * 4. FencedWritersStayStale: A permanently fenced writer strictly lags `durableEpoch`.
 * 5. AppliedEpochBounded: Applied metadata epoch never exceeds `durableEpoch`.
 *)

EXTENDS Naturals, Sequences, FiniteSets

CONSTANTS
    Writers,        \* Set of candidate master writer IDs
    MaxEpoch,       \* Upper bound on monotonic durable epoch for finite model checking
    MaxDataVersion  \* Upper bound on logical versions / WAL frames

VARIABLES
    durableEpoch,     \* Monotonic Block 0 OFEN master_epoch (0..MaxEpoch)
    writerPhase,      \* [w \in Writers] -> "DOWN" | "MOUNTED" | "PAUSED" | "FENCED"
    writerEpoch,      \* [w \in Writers] -> 0..MaxEpoch
    wal,              \* Sequence of [epoch, ver, writer] records in WAL ring
    appliedVer,       \* Highest version applied to durable metadata state
    appliedEpoch,     \* Epoch associated with most recent applied write/recovery
    nextVer,          \* Next logical version number to allocate
    replayedEpochs,   \* Set of frame epochs replayed in the most recent recovery
    recoveryMinEpoch  \* `durableEpoch` fence enforced during the most recent recovery

vars == <<
    durableEpoch, writerPhase, writerEpoch, wal,
    appliedVer, appliedEpoch, nextVer, replayedEpochs, recoveryMinEpoch
>>

-----------------------------------------------------------------------------
(* Helper Operators *)

MaxOfSet(S) == CHOOSE x \in S : \A y \in S : x >= y

-----------------------------------------------------------------------------
(* Type Invariant *)

TypeOK ==
    /\ durableEpoch \in 0..MaxEpoch
    /\ \A w \in Writers : writerPhase[w] \in {"DOWN", "MOUNTED", "PAUSED", "FENCED"}
    /\ \A w \in Writers : writerEpoch[w] \in 0..MaxEpoch
    /\ Len(wal) <= MaxDataVersion
    /\ \A i \in 1..Len(wal) :
        /\ wal[i].epoch \in 0..MaxEpoch
        /\ wal[i].ver \in 1..MaxDataVersion
        /\ wal[i].writer \in Writers
    /\ appliedVer \in 0..MaxDataVersion
    /\ appliedEpoch \in 0..MaxEpoch
    /\ nextVer \in 1..(MaxDataVersion + 1)
    /\ replayedEpochs \subseteq (0..MaxEpoch)
    /\ recoveryMinEpoch \in 0..MaxEpoch

(* Initial State *)

Init ==
    /\ durableEpoch = 0
    /\ writerPhase = [w \in Writers |-> "DOWN"]
    /\ writerEpoch = [w \in Writers |-> 0]
    /\ wal = <<>>
    /\ appliedVer = 0
    /\ appliedEpoch = 0
    /\ nextVer = 1
    /\ replayedEpochs = {}
    /\ recoveryMinEpoch = 0

-----------------------------------------------------------------------------
(* Writer & Recovery Actions *)

\* A downed process acquires master ownership by advancing Block 0 OFEN epoch.
MountMaster(w) ==
    /\ writerPhase[w] = "DOWN"
    /\ durableEpoch < MaxEpoch
    /\ durableEpoch' = durableEpoch + 1
    /\ writerPhase' = [writerPhase EXCEPT ![w] = "MOUNTED"]
    /\ writerEpoch' = [writerEpoch EXCEPT ![w] = durableEpoch + 1]
    /\ UNCHANGED <<wal, appliedVer, appliedEpoch, nextVer, replayedEpochs, recoveryMinEpoch>>

\* A mounted writer freezes (e.g., process pause, I/O stall, or network partition).
PauseWriter(w) ==
    /\ writerPhase[w] = "MOUNTED"
    /\ writerPhase' = [writerPhase EXCEPT ![w] = "PAUSED"]
    /\ UNCHANGED <<durableEpoch, writerEpoch, wal, appliedVer, appliedEpoch, nextVer, replayedEpochs, recoveryMinEpoch>>

\* Writer runs `verify_master_fencing()` before committing a metadata write.
VerifyAndWrite(w) ==
    /\ writerPhase[w] \in {"MOUNTED", "PAUSED"}
    /\ IF writerEpoch[w] = durableEpoch
       THEN /\ nextVer <= MaxDataVersion
            /\ Len(wal) < MaxDataVersion
            /\ wal' = Append(wal, [epoch |-> writerEpoch[w], ver |-> nextVer, writer |-> w])
            /\ appliedVer' = nextVer
            /\ appliedEpoch' = writerEpoch[w]
            /\ nextVer' = nextVer + 1
            /\ writerPhase' = [writerPhase EXCEPT ![w] = "MOUNTED"]
            /\ UNCHANGED <<durableEpoch, writerEpoch, replayedEpochs, recoveryMinEpoch>>
       ELSE /\ writerPhase' = [writerPhase EXCEPT ![w] = "FENCED"]
            /\ UNCHANGED <<durableEpoch, writerEpoch, wal, appliedVer, appliedEpoch, nextVer, replayedEpochs, recoveryMinEpoch>>

\* A paused zombie writer emits a delayed stale WAL2 frame after another master took over.
ZombieEmitStaleWal(w) ==
    /\ writerPhase[w] = "PAUSED"
    /\ writerEpoch[w] > 0
    /\ writerEpoch[w] < durableEpoch
    /\ nextVer <= MaxDataVersion
    /\ Len(wal) < MaxDataVersion
    /\ wal' = Append(wal, [epoch |-> writerEpoch[w], ver |-> nextVer, writer |-> w])
    /\ nextVer' = nextVer + 1
    /\ UNCHANGED <<durableEpoch, writerPhase, writerEpoch, appliedVer, appliedEpoch, replayedEpochs, recoveryMinEpoch>>

\* A permanently fenced writer drops its handle and exits.
FencedShutdown(w) ==
    /\ writerPhase[w] = "FENCED"
    /\ writerPhase' = [writerPhase EXCEPT ![w] = "DOWN"]
    /\ writerEpoch' = [writerEpoch EXCEPT ![w] = 0]
    /\ UNCHANGED <<durableEpoch, wal, appliedVer, appliedEpoch, nextVer, replayedEpochs, recoveryMinEpoch>>

\* Process crash followed by `JournalRing::recover_with_min_epoch(durableEpoch)`.
CrashAndRecover ==
    /\ LET ValidIdx == { i \in 1..Len(wal) : wal[i].epoch = 0 \/ wal[i].epoch >= durableEpoch }
           ValidVers == { wal[i].ver : i \in ValidIdx }
       IN /\ replayedEpochs' = { wal[i].epoch : i \in ValidIdx }
          /\ recoveryMinEpoch' = durableEpoch
          /\ appliedVer' =
                IF ValidIdx = {}
                THEN appliedVer
                ELSE LET mv == MaxOfSet(ValidVers)
                     IN IF mv > appliedVer THEN mv ELSE appliedVer
          /\ appliedEpoch' =
                IF ValidIdx = {}
                THEN appliedEpoch
                ELSE durableEpoch
    /\ wal' = <<>>
    /\ writerPhase' = [w \in Writers |-> "DOWN"]
    /\ writerEpoch' = [w \in Writers |-> 0]
    /\ UNCHANGED <<durableEpoch, nextVer>>

-----------------------------------------------------------------------------
(* Next State Relation *)

Next ==
    \/ (\E w \in Writers :
            \/ MountMaster(w)
            \/ PauseWriter(w)
            \/ VerifyAndWrite(w)
            \/ ZombieEmitStaleWal(w)
            \/ FencedShutdown(w))
    \/ CrashAndRecover

Spec == Init /\ [][Next]_vars

-----------------------------------------------------------------------------
(* Safety Properties / Formal Invariants *)

\* INVARIANT 1: Recovery never replays a stale fenced-out WAL2 frame.
NoZombieReplayInvariant ==
    \A e \in replayedEpochs : e = 0 \/ e >= recoveryMinEpoch

\* INVARIANT 2: At most one non-fenced writer owns any given epoch.
UniqueActiveEpochOwner ==
    \A w1, w2 \in Writers :
        (writerPhase[w1] \in {"MOUNTED", "PAUSED"}
            /\ writerPhase[w2] \in {"MOUNTED", "PAUSED"}
            /\ writerEpoch[w1] = writerEpoch[w2])
        => w1 = w2

\* INVARIANT 3: Permanently fenced writers strictly lag the durable epoch.
FencedWritersStayStale ==
    \A w \in Writers :
        writerPhase[w] = "FENCED" => writerEpoch[w] < durableEpoch

\* INVARIANT 4: Applied metadata epoch never runs ahead of durable Block 0 epoch.
AppliedEpochBounded ==
    appliedEpoch <= durableEpoch

=============================================================================
