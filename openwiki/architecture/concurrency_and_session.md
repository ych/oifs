---
type: "Reference"
title: "Concurrency & Session Model"
description: "Explains the sharded cache architecture (ChunkReadCache, DecodedBlobCache, ShardedDirCache, BoundedInodeCache), ReadSession/FileReadHandle isolation, multi-process session locking, and Master-Proxy epoch fencing."
tags: ["concurrency", "session", "ipc", "master-election", "failover", "caches", "locking", "ffi"]
verified:
  - by: openwiki/0.9.0
    at: 2026-12-22T15:22:16.334Z
sources:
  - id: openwiki-source-466dba2e8868026185b26560
    resource: repo://src/auto_defrag.rs
  - id: openwiki-source-577ab4c8720ea065ae15ce27
    resource: repo://src/directory.rs
  - id: openwiki-source-f9183fa58bb2f10bacc5bd4c
    resource: repo://src/disk.rs
  - id: openwiki-source-fd65460dcd62d8e13b82908b
    resource: repo://src/disk/caches.rs
  - id: openwiki-source-c9e5b32aad7cafdb095c81a4
    resource: repo://src/ffi.rs
  - id: openwiki-source-062270e1dcd4de6ec5011c98
    resource: repo://src/fuse.rs
  - id: openwiki-source-ef0afc6eaf5c925c9975314d
    resource: repo://src/ipc.rs
  - id: openwiki-source-ed8bf05e307c6278442542c2
    resource: repo://src/lib.rs
  - id: openwiki-source-c1e8d5f8bb6497980a6b4166
    resource: repo://src/session.rs
generated: { by: "openwiki/0.9.0", at: "2026-12-22T15:22:16.334Z" }
---

## Responsibility and ownership

The session layer owns the process coordination contract while the IPC layer owns the transport. `OifsSession` ([src/session.rs#L60-L98](repo://src/session.rs#L60-L98)) decides whether a given process runs in **Direct (Master)** or **Remote (Proxy)** mode and forwards every operation to the right place. `src/ipc.rs` provides the `bind_or_connect` master election, the `IpcServer` request dispatcher, and the length-prefixed framing used on every hop. The actual mutation of the image happens inside a single Master's `DiskManager` (`Arc<RwLock<DiskManagerInner>>`), which provides shared parallel reader access and exclusive writer serialization with a dedicated `sync_mutex` for physical durability flushes.

The in-memory caching layer (`src/disk/caches.rs`) is designed for **concurrent read scalability**:
- **ChunkReadCache**: 16-shard lock-free empty-bypass chunk decompression cache for seekable 64 KiB files
- **DecodedBlobCache**: 16-shard lock-free empty-bypass decoded-payload cache for positional `read_at` on non-seekable compressed/encrypted files
- **ShardedDirCache**: 32-shard lock-striped directory name index (`DirIndex`) built on-demand
- **BoundedInodeCache**: Lock-free SeqLock front-end over 32-shard Second-Chance (Clock) inode cache

## Session mode taxonomy

OIFS supports three **SessionMode** variants ([src/ipc.rs#L39-L52](repo://src/ipc.rs#L39-L52)):

| Mode | Transport | IPC Overhead | Use Case |
|------|-----------|--------------|----------|
| `Standalone` (default) | None — direct `mmap` | Zero sockets, zero background threads | Single-process, CLI, embedded, testing |
| `Local` | Unix Domain Socket in per-user private runtime directory (`$XDG_RUNTIME_DIR/oifs` or `/tmp/oifs-<uid>/oifs`) | One background `IpcServer` thread on the Master; clients forward over UDS | Multi-process on one machine, containers, CI |
| `Network` | TCP + rendezvous `.image.master` file in image directory + **clock-free active Ping/Pong** probe | Master binds TCP; clients connect over TCP | NFS/Lustre, multi-node clusters, remote mounts |

**Standalone** is not a third variant of `OifsSession` — it is simply `SessionMode::Standalone` which produces a `Direct` session **without** starting an `IpcServer`. The `OifsSession` enum itself has only two variants ([src/session.rs#L60-L98](repo://src/session.rs#L60-L98)):

```rust
pub enum OifsSession {
    Direct { dm: Arc<DiskManager>, server: Option<Arc<IpcServer>>, ... },
    Remote { client: Arc<RwLock<Arc<IpcClient>>>, dm_fallback: Arc<Mutex<Option<(Arc<DiskManager>, Option<Arc<IpcServer>>)>>>, ... },
}
```

- **Direct**: owns the `DiskManager` (and optionally a background `IpcServer`). Used by Master in Local/Network modes, and by **all** processes in Standalone mode.
- **Remote**: holds an `IpcClient` connection pool to the Master, plus a `dm_fallback` slot used during transparent failover.

### Entry points

Each mode exposes a family of constructors on `OifsSession`:

| Mode | Open existing | Open with password | Create encrypted | Open journaled |
|------|---------------|-------------------|------------------|----------------|
| Standalone | `open` / `get_or_open` | `open_with_password` / `get_or_open_with_password` | `create_encrypted` / `get_or_create_encrypted` | `open_journaled` / `get_or_open_journaled` |
| Local | `open_local` / `get_or_open_local` | `open_local_with_password` / `get_or_open_local_with_password` | `create_encrypted_local` / `get_or_create_encrypted_local` | `open_journaled_local` / `get_or_open_journaled_local` |
| Network | `open_network` / `get_or_open_network` | `open_network_with_password` / `get_or_open_network_with_password` | `create_encrypted_network` / `get_or_create_encrypted_network` | `open_journaled_network` / `get_or_open_journaled_network` |

All `get_or_open_*` variants are thread-safe and deduplicate via the process-wide session registry (see below).

## Master election: `bind_or_connect`

Master election is transport-specific and implemented in `bind_or_connect` ([src/ipc.rs#L1440-L1650](repo://src/ipc.rs#L1440-L1650)). The function either binds as Master (returning `MasterOrClient::Master`) or connects as Client (returning `MasterOrClient::Client`).

```mermaid
flowchart TD
    A[bind_or_connect called] --> B{SessionMode}
    B -- Standalone --> C[Error: IPC disabled]
    B -- Local --> D[UDS Master Election]
    B -- Network --> E[TCP Master Election]
```

### Local mode (UDS)

1. **Deterministic socket path**: `get_socket_path` ([src/ipc.rs#L123-L144](repo://src/ipc.rs#L123-L144)) derives `<private_runtime_dir>/oifs_<name>_<hash>.sock` from the canonical image path. The parent directory is created mode `0700`; the socket itself is created mode `0600`. A companion `.tok` file holds the session secret, also `0600`.
2. Process first **tries to connect** to the existing socket (up to 10 attempts, 15 ms apart).
3. If connection fails, it **removes any stale socket/token** and attempts to `bind`.
4. If `bind` fails with `EADDRINUSE`, it retries connecting (up to 15 attempts), then removes the stale socket and retries `bind` once more.
5. On success as Master: generates a fresh 32-byte session secret (`auth_secret`), writes it atomically to the `.tok` file via `O_EXCL` temp file + rename, and starts the `IpcServer`.

```mermaid
sequenceDiagram
    participant P1 as Process 1
    participant P2 as Process 2
    participant FS as Filesystem (rendezvous / socket)

    Note over P1,P2: Local Mode (UDS)
    P1->>FS: connect(socket) --> fails
    P1->>FS: bind(socket) --> succeeds
    P1->>FS: write .tok (auth_secret) atomically
    P1->>P1: start IpcServer
    P2->>FS: connect(socket) --> succeeds
```

### Network mode (TCP + rendezvous file)

1. **Rendezvous file**: `get_master_info_path` computes `.{image_name}.master` in the image directory.
2. If the file exists, the process reads `MasterInfo` (addr, pid, `auth_token`, `master_epoch`) and performs an **active Ping/Pong probe** (`is_tcp_master_alive`) against the advertised TCP endpoint. No clocks or TTLs are used — the probe either succeeds (live Master) or fails (dead Master).
3. On probe failure, the stale rendezvous file is atomically removed and the process **binds as Master**:
   - Creates a TCP listener on `bind_addr` (default `127.0.0.1:0`).
   - Generates a fresh 32-byte `auth_secret`.
   - Writes `MasterInfo` to a private temp file (`O_EXCL`, `0600`), then atomically publishes via `hard_link` so concurrent proxies never observe an empty `.master` file.
   - Starts `IpcServer` on the listener.
4. If `hard_link` fails with `EEXIST`, another process won the race; the new Master retries reading the file and connects as Client.

```mermaid
sequenceDiagram
    participant P1 as Process 1
    participant P2 as Process 2
    participant FS as Filesystem (image dir)

    Note over P1,P2: Network Mode (TCP + rendezvous)
    P1->>FS: stat(.master) --> missing
    P1->>FS: bind TCP, write temp, hard_link(.master) --> succeeds
    P1->>P1: start IpcServer
    P2->>FS: stat(.master) --> exists
    P2->>FS: read MasterInfo
    P2->>P1: TCP Ping/Pong --> succeeds
    P2->>P2: connect as Client
```

## Session registry and deduplication

A process-wide `SESSION_REGISTRY` (`OnceLock<Mutex<HashMap<PathBuf, OifsSession>>>`) at [src/session.rs#L120-L135](repo://src/session.rs#L120-L135) ensures thread-safe deduplication across all `get_or_open_*` calls. The registry key is the **canonical path** (`canonicalize_path` at [src/session.rs#L100-L118](repo://src/session.rs#L100-L118)), which resolves symlinks and normalizes `..` components so that all threads in a process share a single session even when opening via different symlinks.

The registry uses **poison-recovered locking** (`lock_unpoisoned` at [src/lib.rs#L78-L113](repo://src/lib.rs#L78-L113)) because the guarded state (`HashMap` of sessions) is reconstructible and a panic mid-critical-section must not permanently brick the subsystem.

## ReadSession: amortized shared-lock acquisition

Created via [`DiskManager::begin_read`], a `ReadSession` ([src/disk.rs#L12881-L13060](repo://src/disk.rs#L12881-L13060)) holds the filesystem's shared `RwLock` read guard once for its entire lifetime:

```rust
pub struct ReadSession<'a> {
    guard: crate::sync::SendRwLockReadGuard<'a, CachePadded<DiskManagerInner>>,
}
```

Batching lookups, inode stats, directory listings, and positional reads through a `ReadSession` eliminates per-call `RwLock` acquisition and the associated atomic reader-count cache-line contention across concurrent reader threads.

### ReadSession methods

| Method | Description |
|--------|-------------|
| `root_inode()` | Returns root directory inode ID without re-locking |
| `lookup(parent, name)` | Child entry lookup by name |
| `read_inode(id)` | Reads inode metadata |
| `read_allocated_inode(id)` | Reads allocated inode metadata |
| `is_inode_allocated(id)` | Checks allocation bitmap |
| `inode_gen(id)` | Returns mutation generation for cache validation |
| `list_dir(dir_id)` | Lists all directory entries |
| `read_data(id)` | Reads entire file contents |
| `read_at(id, offset, buf)` | Positional read |
| `open_file(id)` | **Pins** a validated regular file into `FileReadHandle` |

```mermaid
flowchart LR
    subgraph Session["ReadSession Lifetime"]
        G["Acquire guard.inner.read()"]
        B1["lookup()"]
        B2["read_inode()"]
        B3["list_dir()"]
        B4["read_at()"]
        B5["open_file() → FileReadHandle"]
        D["Drop guard"]
    end
    G --> B1 & B2 & B3 & B4 & B5 --> D
```

**Important**: Because a `ReadSession` holds a shared read lock, concurrent writers wait until all active `ReadSession`s are dropped. Keep sessions scoped to bounded read batches.

## FileReadHandle: pinned inode, zero-lock fast path

`FileReadHandle` ([src/disk.rs#L12972-L13172](repo://src/disk.rs#L12972-L13172)) pins a validated regular file inode within a `ReadSession`, eliminating both:
1. Per-call `RwLock` acquisition (the session already holds it)
2. `BoundedInodeCache` lookups (the inode is stored directly in the handle)

```rust
pub struct FileReadHandle<'s, 'a> {
    session: &'s ReadSession<'a>,
    inode_id: u64,
    inode: Inode,           // Pinned, validated at open_file time
    is_raw_fast: bool,      // Fast-path eligibility flag
}
```

### Fast-path eligibility (`is_raw_fast`)

Set to `true` only when **all** of the following hold:
- File is uncompressed (`compressed_size == 0`)
- File is unencrypted (`!encrypted` && `!superblock.encrypted`)
- Not seekable-64K (`!(flags & INODE_FLAG_SEEKABLE_64K)`)
- No active filters (`!filter_delta` && `!filter_shuffle` && `!filter_bitshuffle`)
- Backend is `IoBackend::Mmap` **OR** `FileIo` with no mmap slice available

### Fast paths

| Method | Storage Mode | Conditions | Returns |
|--------|--------------|------------|---------|
| `mmap_slice(offset, len)` | `Mmap` | `is_raw_fast` + physically contiguous blocks (no sparse holes) | `Option<&'s [u8]>` direct mmap slice |
| `pinned_slice(offset, len)` | `Mmap` | `is_raw_fast` + contiguous | `PinnedReadSlice::Mmap(&'s [u8])` |
| `pinned_slice(offset, len)` | `FileIo` | `is_raw_fast` + **single block** (`≤ 4 KiB`, non-cross-boundary) + page cache enabled | `PinnedReadSlice::CachedPage { page: Arc<[u8; 4096]>, offset, len }` (COW-isolated) |
| `read_at(offset, buf)` | Both | Any file type | Falls back to full `read_at_with_guard` |

<!-- openwiki: mermaid parse failed and this diagram was converted to a text fence so it does not break rendering. Fix the diagram source and restore the mermaid fence. Parser error: Parse error on line 6: ...es -> F[Return Mmap(&'s [u8])] E - Expecting 'SQE', 'DOUBLECIRCLEEND', 'PE', '-)', 'STADIUMEND', 'SUBROUTINEEND', 'PIPE', 'CYLINDEREND', 'DIAMOND_STOP', 'TAGEND', 'TRAPEND', 'INVTRAPEND', 'UNICODE_TEXT', 'TEXT', 'TAGSTART', got 'PS' -->
```text
flowchart TD
    A[FileReadHandle::pinned_slice] --> B{is_raw_fast?}
    B -- No --> C[Return None → caller uses read_at]
    B -- Yes --> D{StorageMode}
    D -- Mmap --> E{Contiguous physical blocks?}
    E -- Yes --> F[Return Mmap(&'s [u8])]
    E -- No --> C
    D -- FileIo --> G{single_block_pin_range OK?}
    G -- Yes --> H[pin_data_page → CachedPage]
    G -- No --> C
```

### Single-block pinning

`single_block_pin_range` ([src/disk.rs#L12943-L12972](repo://src/disk.rs#L12943-L12972)) computes `(blk_idx, in_blk_off, len)` only when the requested range:
- Is non-empty and within file bounds
- Fits within a single 4 KiB logical block (`len ≤ 4096` and no block boundary crossing)
- Returns `None` otherwise, forcing fallback to `read_at`

## Sharded cache architecture

All caches use **Fibonacci hashing** (`0x9E3779B97F4A7C15` / `0x517CC1B727220A95`) to map keys to shards, ensuring uniform distribution and cache-line padding (`CachePadded`) to eliminate false sharing.

### ChunkReadCache (16 shards)

- **Key**: `(inode_id, chunk_idx, raw_entry, valid_len)`
- **Shard index**: `(inode_id * M1 + chunk_idx * M2) >> 60`
- **Empty bypass**: `entry_count` atomic load — if zero, skip all shard locks
- **Eviction**: Per-shard `VecDeque` with `MAX_PER_SHARD = 4`; LRU via `pop_front()`
- **Invalidation**: `invalidate_inode` (exclusive) and `invalidate_inode_shared` (shared guard) scan all shards and retain entries for other inodes

### DecodedBlobCache (16 shards)

- **Key**: `DecodedBlobKey { inode_id, size, compressed_size, first_block, nonce[24] }` — binds to on-disk content identity
- **Shard index**: `(inode_id * M1) >> 60`
- **Per-entry cap**: `MAX_ENTRY_BYTES = 16 MiB`
- **Per-shard cap**: `MAX_ENTRIES_PER_SHARD = 2`
- **Global cap**: `MAX_TOTAL_BYTES = 32 MiB` enforced by scanning peer shards after insert (never holds two shard locks)
- **Eviction**: Pop front from target shard, then from peer shards until under global cap
- **Invalidation**: Only the home shard is scanned (`shard_idx(inode_id)`)

### ShardedDirCache (32 shards)

- **Key**: `dir_inode_id`
- **Shard index**: `(dir_inode_id * 0x517CC1B727220A95) & (num_shards - 1)`
- **Value**: `DirIndex` with:
  - `complete`: true after full scan (cold or after `DIR_INDEX_BUILD_AFTER_SCANS = 8` cold scans)
  - `plain_complete`: true once all plaintext names cached (encrypted FS)
  - `stored`: ciphertext name → `(inode_id, phys_block, stored_hash)`
  - `plain`: plaintext name → `(inode_id, plain_hash)` (encrypted FS only, avoids re-encryption)
  - `tail_offset`: cached `(phys_block, next_offset)` for append optimization
- **Promotion**: `list_dir` cold scans increment `cold_scans`; on threshold, full index built

### BoundedInodeCache (32 shards, Second-Chance/Clock)

- **Front-end**: Lock-free `SeqLock` pattern via `AtomicBool` reference bit
- **Shard index**: `(inode_id * 0x517CC1B727220A95) & (num_shards - 1)` (or 0 if single shard)
- **Per-shard**: `FxHashMap<u64, CachedInodeEntry>` + `VecDeque<u64>` order queue
- **Capacity**: Total `INODE_CACHE_CAPACITY = 2048`; per-shard = `capacity / 32` (min 1)
- **Eviction**: On overflow, pop from front; if `referenced` bit set, clear it and push back (second chance); else evict
- **Get**: Shared lock, `referenced.store(true, Relaxed)` on hit
- **Insert**: Exclusive lock, update or push back; run eviction loop
- **Remove**: Exclusive lock, remove from map and retain queue
- **Clear**: Exclusive lock on all shards

## Multi-process session locking (shared_lock.rs)

The `shared_lock.rs` crate provides **cross-process byte-range locking** for daemonless shared-disk access on Local FS, NFSv3/v4, and Lustre.

### Lock hierarchy

| Level | Range | Purpose |
|-------|-------|---------|
| Level 1 | 256-byte inode slot (`inode_slot_lock_range`) | Per-inode read/write leases |
| Level 2 | Bitmap + WAL region (`alloc_wal_lock_range`) | Allocator and WAL commit serialization |
| Recovery | Block 0 through inode table (`recovery_lock_range`) | Full metadata recovery |

### InodeLeaseTable (64 shards, in-process)

- `InodeLeaseState` (from `oifs-verified-lock`, Verus + Kani verified) tracks per-inode reader count and writer flag
- **Reader reference counting**: Multiple threads in same process share one kernel `F_RDLCK`; `0→1` acquires, `N→N-1` releases only when count reaches zero
- **Writer exclusivity**: `has_writer` flag + kernel `F_WRLCK`; `FailFastBusy` or `WaitTimeout` behavior
- **Condition variables** per shard for waiter wakeup

### VolumeLockCoord (process-wide, 64 shards)

- **Canonical lock FD per `(st_dev, st_ino)`**: Retained in `ProcessVolumeRegistry` so `F_SETLK` fallback (and macOS/BSD) never suffers accidental lock loss on unrelated `close(2)` calls
- **FD parking**: Upgraded FDs (`O_RDONLY` → `O_RDWR`) and unused FDs are parked, never closed while locks may be active
- **Lock types**: `InodeReadLease`, `InodeWriteLease`, `AllocWalLease`, `RecoveryLease` — all RAII with `active_leases` counter preventing pool eviction

### Coherence modes

| Mode | Behavior |
|------|----------|
| `LocalFast` | No mandatory `fdatasync` on unlock; relies on local page cache |
| `NetworkStrict` | `sync_data()` before releasing write lock; `posix_fadvise(DONTNEED)` on generation advance (NFSv3 mtime aliasing mitigation) |
| `Auto` (default) | `fstatfs` detects NFS (0x6969), Lustre (0x0bd00bd0), SMB (0xFF534D42) → `NetworkStrict`; else `LocalFast` |

### Path walk modes

| Mode | Behavior |
|------|----------|
| `OptimisticGeneration` (default) | Lock-free lookup validated against directory CRC32C + persistent `generation` counter; brief shared lock on miss/mismatch |
| `StrictLockedWalk` | Acquires shared byte-range lock on each directory inode during traversal |

## Master-Proxy epoch fencing

The Master maintains a monotonic `master_epoch` (Block 0 generation) that increments on every committed mutating transaction. Proxies use this for **stale-read detection** and **fenced mutations**.

### Remote RPC flow

1. `Remote` session reads `client.read().master_epoch()` (cached from last successful handshake or `GetMasterEpoch`)
2. For mutating requests, wraps inner request in `IpcRequest::Fenced { expected_epoch, inner }`
3. Master executes `verify_master_fencing()` (reads current Block 0 epoch under shared lock) — if `expected_epoch != live_epoch`, returns `StaleMasterEpoch { expected, found }`
4. On `StaleMasterEpoch`, client invalidates its cached epoch and retries (up to 5 attempts with backoff)

### Transparent failover

When a `Remote` session detects connection loss (`BrokenPipe`, `ConnectionReset`, etc.):
1. Re-invokes `open_with_mode` with same parameters
2. If **promoted to Master** (`Direct`): installs `dm` + `server` into `dm_fallback`, sets `has_fallback = true`
3. If **connected to new Master** (`Remote`): swaps `client` under `RwLock`
4. Retries the original request on the new session

```mermaid
sequenceDiagram
    participant C as Client (Remote)
    participant M1 as Master 1
    participant M2 as Master 2 (promoted Client)

    C->>M1: Fenced RPC (epoch=42)
    M1--xC: Connection lost
    C->>C: Re-open (bind_or_connect)
    alt C becomes Master
        C->>C: Install dm_fallback, has_fallback=true
        C->>C: Execute locally
    else C connects to M2
        C->>M2: TCP handshake
        C->>M2: Retry Fenced RPC (epoch=43)
    end
```

## Poison-recovered locking policy

The codebase uses **poison-recovered locks** (`lock_unpoisoned`, `read_unpoisoned`, `write_unpoisoned` at [src/lib.rs#L78-L113](repo://src/lib.rs#L78-L113)) for mutexes guarding **reconstructible in-memory state** where a panic mid-critical-section cannot leave data inconsistent:
- Session registry (`SESSION_REGISTRY`)
- IPC client pool
- Auto-defrag config
- Async flush pending ranges
- Decoded blob cache
- Directory cache
- Inode cache
- FUSE handle/parent maps

**Deliberate poison propagation**: `DiskManagerInner`'s `RwLock` deliberately propagates poison because a panic there could leave on-disk structures inconsistent, and continuing would risk data corruption.

## Extension points and configuration

### SharedDiskOptions ([src/shared_lock.rs#L150-L175](repo://src/shared_lock.rs#L150-L175))

| Option | Default | Description |
|--------|---------|-------------|
| `coherence` | `Auto` | `LocalFast` / `NetworkStrict` / `Auto` |
| `open_write_behavior` | `FailFastBusy` | `WaitTimeout` to block on writer contention |
| `path_walk_mode` | `OptimisticGeneration` | `StrictLockedWalk` for stronger consistency |
| `lock_timeout` | 10 s | Max wait for byte-range lock |
| `durability` | `Lazy` | `Strict` / `RangeAsync` rejected for shared volumes |
| `auto_grow` | disabled | In-place growth config |
| `fadvise_dontneed_on_stale` | false | NFSv3 mitigation |

### Session construction

All `open_*` / `create_encrypted_*` / `open_journaled_*` functions delegate to `open_with_mode_retry` ([src/session.rs#L1200](repo://src/session.rs#L1200)) which loops up to 5 retries with exponential backoff on transient failures (lock contention, authentication races).

---

**Key files:**
- [src/session.rs](repo://src/session.rs) — `OifsSession`, registry, constructors, failover
- [src/disk.rs](repo://src/disk.rs) — `ReadSession`, `FileReadHandle`, path resolution
- [src/disk/caches.rs](repo://src/disk/caches.rs) — All four sharded caches
- [src/ipc.rs](repo://src/ipc.rs) — `bind_or_connect`, `IpcServer`, `IpcClient`, auth, framing
- [src/shared_lock.rs](repo://src/shared_lock.rs) — Cross-process byte-range locking, leases, coherence
- [src/lib.rs](repo://src/lib.rs) — `lock_unpoisoned` / `read_unpoisoned` / `write_unpoisoned`
