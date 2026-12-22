---
type: architecture
title: Shared Volume & Multi-Process IPC
description: Documents SharedVolume, SharedImagePool, cross-process CoW clone, 3-tier transfer (FICLONERANGE, copy_file_range, raw block copy), punch hole/collapse range, and hardened IPC protocol.
tags: [shared-volume, ipc, cross-image-transfer, concurrency, reflink, punch-hole, collapse-range, session-handshake]
verified:
  - by: openwiki/0.9.0
    at: 2026-12-22T15:22:16.334Z
sources:
  - id: openwiki-source-aebe03963d55942c121cc7ad
    resource: repo://docs/cross_image_reflink_design.md
  - id: openwiki-source-815458f7d1f1606424d91844
    resource: repo://src/disk/transfer.rs
  - id: openwiki-source-ef0afc6eaf5c925c9975314d
    resource: repo://src/ipc.rs
  - id: openwiki-source-c93d4941efcf178c83bc9fe8
    resource: repo://src/shared_lock.rs
  - id: openwiki-source-7c43555c52330d3613ad9ec0
    resource: repo://src/shared_pool.rs
  - id: openwiki-source-570fbb4f04f46180da6b56fb
    resource: repo://src/shared_volume.rs
generated: { by: "openwiki/0.9.0", at: "2026-12-22T15:22:16.334Z" }
---

# Shared Volume & Multi-Process IPC

This page documents the daemonless shared-disk multi-process architecture of OIFS. It covers:

- **`SharedVolume`** — Lock-free / sharded multi-threaded container API with 256-byte inode-slot locking (Level 1) and bitmap+WAL region locking (Level 2)
- **`SharedImagePool`** — 64-shard bounded-FD handle pool for 1,000+ images with second-chance clock eviction and busy-lease protection
- **Cross-image CoW cloning** (`DiskManager::clone_image`) — Whole-image O(1) fork via APFS `clonefile(2)` or Linux `FICLONE`
- **3-tier cross-image transfer pipeline** (`transfer_file_to`, `splice_range_to`) — `FICLONERANGE` → `copy_file_range` → raw compressed block copy
- **Punch hole / collapse range** (`SpliceTrimMode`) — Sandwich (Head/Body/Tail) alignment splitting with `Copy-Commit-Then-Trim` crash safety
- **Hardened IPC protocol** — Dual-mode UDS (Local) and TCP + rendezvous file (Network), mutual authentication via BLAKE2b MAC, frame length limits, and master-proxy session handshake with epoch fencing

## SharedVolume Architecture

`SharedVolume` is the core abstraction enabling concurrent multi-process / multi-threaded access to a single `.img` file over Local FS, NFSv3/v4, and Lustre **with zero sidecar files**.

### Key Invariants

| Property | Mechanism |
|----------|-----------|
| **No outer `RwLock` over the image** | `SharedVolume` is `Clone + Send + Sync`; all coordination via byte-range locks |
| **Level 1 lock granularity** | 256-byte inode slot (`F_OFD_SETLK` on Linux, `F_SETLK` fallback) |
| **Level 2 lock granularity** | Bitmap + WAL region `[inode_bitmap_block, inode_table_block)` |
| **Reader locks** | Refcounted per inode inside 64-shard `InodeLeaseTable`; releasing one thread never drops another thread's kernel lock |
| **Writer locks** | Single-thread + single-process exclusivity via in-process `has_writer` + kernel `F_WRLCK` on the inode slot |
| **Canonical lock descriptor** | One per `(st_dev, st_ino)` retained in 64-shard `ProcessVolumeRegistry` so POSIX `F_SETLK` never loses locks on unrelated `close(2)` |
| **Storage mode** | Strictly `StorageMode::FileIo` (zero `mmap`, zero sidecar files) |
| **Metadata I/O** | Bypasses 4 KiB `MetadataBlockCache` for 256-byte inode slot I/O to avoid false sharing between neighbor inodes across processes |
| **Directory lookup** | Optimistic CRC32C + `inode.generation` validation; falls back to brief shared lock on miss/mismatch |

```mermaid
flowchart TD
    subgraph SV["SharedVolume"]
        direction TB
        Inner["SharedVolumeInner (Arc)"]
        Coord["VolumeLockCoord (Arc)"]
        File["File (Arc<File>)"]
        Locks["64-shard InodeLeaseTable"]
        Registry["ProcessVolumeRegistry (64 shards)"]
        PageCache["SharedPageCache (64 shards, generation-keyed)"]
        DirCache["ShardedDirCache"]
        InodeCache["BoundedInodeCache"]
    end

    SV --> Inner
    Inner --> Coord
    Coord --> File
    Coord --> Locks
    Coord --> Registry
    Inner --> PageCache
    Inner --> DirCache
    Inner --> InodeCache
```

### Readers: `SharedFileReader`

- `Send + Sync` lock-free concurrent read handle
- Acquires refcounted Level 1 shared lock (`F_RDLCK`) on the file's 256-byte inode slot at open time
- All `read_at` / `read_all` execute with **zero additional locks or `fcntl` syscalls**
- Per-handle indirect-block pointer cache (`IndirectReadCache`) safe without invalidation because the Level 1 lease prevents mutation

### Writers: `SharedFileWriter`

- `Send + !Sync` exclusive write handle
- Compile-time exclusivity: `!Sync` + `&mut self`
- Runtime exclusivity: 64-shard in-process `has_writer` + kernel 256-byte `F_WRLCK`
- Changes staged locally (compression, filtering, encryption, CoW) **outside any shared lock**
- Only block allocation and ordered WAL v2 commit briefly acquire Level 2 `[inode_bitmap, inode_table)` lock

### Coherence Modes

<!-- openwiki: mermaid parse failed and this diagram was converted to a text fence so it does not break rendering. Fix the diagram source and restore the mermaid fence. Parser error: Parse error on line 3: ...> EffectiveCoherence::LocalFast : local ... Expecting 'SPACE', 'NL', 'HIDE_EMPTY', 'scale', 'COMPOSIT_STATE', 'STRUCT_STOP', 'STATE_DESCR', 'ID', 'FORK', 'JOIN', 'CHOICE', 'CONCURRENT', 'note', 'acc_title', 'acc_descr', 'acc_descr_multiline_value', 'CLICK', 'classDef', 'style', 'class', 'direction_tb', 'direction_bt', 'direction_rl', 'direction_lr', 'EDGE_STATE', got 'DES -->
```text
stateDiagram-v2
    [*] --> SharedCoherenceMode::Auto
    SharedCoherenceMode::Auto --> EffectiveCoherence::LocalFast : local FS (fstatfs)
    SharedCoherenceMode::Auto --> EffectiveCoherence::NetworkStrict : NFS / Lustre / SMB
    SharedCoherenceMode::LocalFast --> EffectiveCoherence::LocalFast
    SharedCoherenceMode::NetworkStrict --> EffectiveCoherence::NetworkStrict
    
    state EffectiveCoherence::LocalFast {
        [*] --> NoMandatoryFdatasync
    }
    
    state EffectiveCoherence::NetworkStrict {
        [*] --> SyncDataBeforeUnlock
        SyncDataBeforeUnlock --> PosixFadviseDontneedOnStale : fadvise_dontneed_on_stale
    }
```

- **`LocalFast`** — Relies on local OS unified page cache; no mandatory `fdatasync` on unlock
- **`NetworkStrict`** — Flushes dirty writes to server/OST via `sync_data()` before releasing any write lock so remote nodes always observe committed bytes; optionally issues `posix_fadvise(POSIX_FADV_DONTNEED)` when an inode's on-disk `generation` advances (mitigates NFSv3 1-second `mtime` aliasing)

### Path Walk Modes

- **`OptimisticGeneration`** (default) — Lock-free directory traversal validated against each directory's on-disk CRC32C and persistent `generation` counter; falls back to brief shared lock on miss/mismatch. Avoids root-directory lock contention across unrelated files.
- **`StrictLockedWalk`** — Acquires brief shared byte-range lock on each directory inode during traversal.

---

## SharedImagePool: Bounded Handle Pool

`SharedImagePool` manages 1,000+ `SharedVolume` instances with **zero global locks** and **busy-lease eviction protection**.

### Design

- **64 cache-line-padded shards** — Each shard has independent `RwLock<PoolShard>` with `FxHashMap<PoolKey, PoolEntry>` + `VecDeque` ring for second-chance clock
- **Eviction policy** — Two-pass second-chance clock:
  - Pass 0: Referenced entries get a second chance (`ClearAndRequeue`)
  - Pass 1: Unreferenced idle entries are evicted
- **Busy protection** — Volumes with active read/write/allocator/recovery leases (`active_lease_count() > 0`) are **always skipped**
- **Zero-contention hits** — Read-lock fast path on cache hits; opens happen **outside any shard lock**

```mermaid
sequenceDiagram
    participant Caller
    participant Pool as SharedImagePool
    participant Shard as PoolShard (1 of 64)
    participant Open as SharedVolume::open
    
    Caller->>Pool: get_or_open(path)
    Pool->>Shard: read_lock (fast path)
    alt Cache Hit
        Shard-->>Pool: PoolEntry (referenced=true)
        Pool-->>Caller: SharedVolume (Arc clone)
    else Cache Miss
        Pool->>Open: open image (outside shard lock)
        Open-->>Pool: SharedVolume
        Pool->>Shard: write_lock
        Pool->>Shard: insert entry + push ring
        Pool-->>Caller: SharedVolume
    end
```

### Configuration

```rust
pub struct SharedPoolConfig {
    pub max_open_volumes: usize,      // Default: 128 (clamped to >= 1)
    pub default_options: SharedDiskOptions,
}
```

### Observability

`SharedPoolStats` provides:
- `open_volumes` / `max_open_volumes`
- `hits` / `misses`
- `evictions` / `eviction_skipped_busy`

---

## Cross-Image CoW Clone: `DiskManager::clone_image`

Whole-image O(1) CoW fork creating an independent `.img` container.

| Platform / FS | Primitive | Method Enum |
|---------------|-----------|-------------|
| macOS APFS | `clonefile(2)` | `CloneMethod::ApfsClonefile` |
| Linux Btrfs / XFS (`reflink=1`) / bcachefs / Lustre Lreflink | `ioctl(FICLONE)` | `CloneMethod::LinuxFiclone` |
| Fallback | Standard byte copy | `CloneMethod::StandardCopy` |

**Crash safety**: Destination is created with `O_EXCL`; on failure the partial file is removed. Both images remain 100% independent — deleting `A.img` never affects `B.img`.

---

## 3-Tier Cross-Image Transfer Pipeline

For each contiguous physical block extent `(src_blk, dst_blk, block_count)` of a transferred file:

<!-- openwiki: mermaid parse failed and this diagram was converted to a text fence so it does not break rendering. Fix the diagram source and restore the mermaid fence. Parser error: Parse error on line 4: ...XDEV| CacheNeg[Mark (src_dev,dst_dev)\nu Expecting 'SQE', 'DOUBLECIRCLEEND', 'PE', '-)', 'STADIUMEND', 'SUBROUTINEEND', 'PIPE', 'CYLINDEREND', 'DIAMOND_STOP', 'TAGEND', 'TRAPEND', 'INVTRAPEND', 'UNICODE_TEXT', 'TEXT', 'TAGSTART', got 'PS' -->
```text
flowchart TD
    Start([Extent Transfer]) --> T1{FICLONERANGE<br/>supported?}
    T1 -->|Yes| Reflink[ioctl FICLONERANGE<br/>Zero-copy CoW]
    T1 -->|No/ENOTTY/EOPNOTSUPP/EXDEV| CacheNeg[Mark (src_dev,dst_dev)\nunsupported]
    CacheNeg --> T2{copy_file_range<br/>supported?}
    T2 -->|Yes| CopyRange[copy_file_range(2)\nKernel/server-side copy]
    T2 -->|No/EINVAL/EPERM/EXDEV| Raw[Raw pread/pwrite\nCompressed blocks]
    Reflink --> Done([TransferMethod::Reflink])
    CopyRange --> Done([TransferMethod::CopyFileRange])
    Raw --> Done([TransferMethod::RawBlockCopy])
    
    Encrypted{Encrypted?} -.->|Yes| Logical[LogicalReencode\nDecrypt + Re-encrypt]
    Dicts{Dicts compatible?} -.->|No| Logical
```

### Tier Details

| Tier | Primitive | Platforms | Characteristics |
|------|-----------|-----------|-----------------|
| **1. Reflink** | `ioctl(FICLONERANGE)` | Linux Btrfs, XFS (`reflink=1`), bcachefs, NFSv4.2, Lustre Lreflink (same OST) | 0 bytes disk I/O, 0 extra space; updates host FS CoW extent metadata only |
| **2. CopyFileRange** | `copy_file_range(2)` | Linux ext4, Lustre cross-OST, NFSv4.2 | Kernel/server-side copy; avoids userspace bounce buffers; no decompression |
| **3. RawBlockCopy** | `pread`/`pwrite` 4 KiB blocks | macOS APFS, older kernels, portable fallback | Transfers raw on-disk compressed blocks; skips Zstd decompress, inverse SIMD filters, re-compress (**90%+ CPU savings**) |

### Encryption Boundary

```rust
pub const fn should_use_raw_fast_path(src_encrypted: bool, dst_encrypted: bool) -> bool {
    !src_encrypted && !dst_encrypted
}
```

- Each encrypted `.img` has unique Argon2id salt/master key and binds AEAD ciphertext AAD to `inode_id`
- Raw ciphertext blocks **cannot** be reflinked across differently-keyed encrypted images
- When either image is encrypted → automatic fallback to `LogicalReencode` (decrypt → re-encrypt with destination key/AAD)
- **Exception**: Whole-image `clonefile`/`FICLONE` works for encrypted images because the clone retains identical salt, key, and `inode_id`s

### Transfer Method Lattice

`TransferMethod` forms a commutative, associative, idempotent, monotone join semilattice:

```
Reflink (rank 0)  ≤  CopyFileRange (rank 1)  ≤  RawBlockCopy (rank 2)  ≤  LogicalReencode (rank 3)
```

The conservative tier across all extents is reported in `TransferStats.method`.

### `transfer_file_to` API

```rust
pub fn transfer_file_to(
    &self,
    src_parent: u64,
    src_name: &str,
    dst: &DiskManager,
    dst_parent: u64,
    dst_name: &str,
    options: TransferOptions,
) -> Result<TransferStats, DiskManagerError>
```

**Lock ordering invariant**: Never holds `self.inner` while acquiring `dst.inner` — prevents AB-BA deadlocks under concurrent bidirectional transfers.

**At-Least-Once crash safety for `move_file`**:
1. Populate & commit `dst` (with `fdatasync` before WAL commit)
2. Flush `dst`
3. Only then delete source entry on `self`
4. A crash mid-move never loses data (at worst both images temporarily retain the file)

---

## Sub-Range Splice/Move: `splice_range_to`

`DiskManager::splice_range_to` transfers a byte sub-range `[src_off, src_off + len)` from one image into `[dst_off, dst_off + len)` of another, with **Sandwich (Head/Body/Tail) alignment splitting** and **Copy-Commit-Then-Trim** two-image crash safety.

### Sandwich Partition

```
src_off                                    src_off + len
    │                                          │
    ▼                                          ▼
┌─────────┬──────────────────────┬─────────┐
│  Head   │        Body          │  Tail   │
│ unaligned│ aligned to unit_size │ unaligned│
└─────────┴──────────────────────┴─────────┘
    │                │                    │
    ▼                ▼                    ▼
 Logical RMW    3-tier fast path    Logical RMW
```

- **`unit_size`**: `4096` (4 KiB) for raw uncompressed files, `65536` (64 KiB) for Seekable 64K files with identical filter metadata
- **Fast path eligibility** (`can_splice_fast_path`):
  - Both images unencrypted
  - Neither inode stream-compressed (`compressed_size > 0` without `INODE_FLAG_SEEKABLE_64K`)
  - Matching storage layouts (both Raw or both Seekable 64K with identical filter metadata)

### Trim Modes (`SpliceTrimMode`)

| Mode | Behavior |
|------|----------|
| `Keep` (default) | Sub-range copy; source untouched |
| `PunchHole` | Clear/zero `[src_off, src_off + len)` while keeping `src_inode.size`; full aligned units clear pointers to `0`, free OIFS blocks, issue `fallocate(FALLOC_FL_PUNCH_HOLE \| FALLOC_FL_KEEP_SIZE)` |
| `CollapseRange` | Remove `[src_off, src_off + len)` and shrink `src_inode.size` by `len`; when aligned on unencrypted file, shifts trailing pointers left in O(remaining units) with zero payload copying |

### Copy-Commit-Then-Trim Crash Safety

```mermaid
sequenceDiagram
    participant Src as Source Image
    participant Dst as Destination Image
    participant Host as Host FS

    Note over Src, Dst: Phase 1 & 2: Populate Destination
    Src->>Dst: Head (logical RMW)
    Src->>Dst: Body (3-tier: Reflink/CFR/Raw)
    Src->>Dst: Tail (logical RMW)
    Dst->>Host: fdatasync (Strict/RangeAsync)
    Dst->>Dst: WAL commit + flush
    Note over Src, Dst: Phase 3: Trim Source (atomic WAL tx)
    Src->>Src: PunchHole / CollapseRange
    Src->>Host: fallocate(PUNCH_HOLE) best-effort
```

- Destination fully committed and flushed **before** source is modified
- Source trim runs in its own atomic WAL transaction
- Best-effort host-OS hole punch **after** source metadata commits (CoW refcounts drop 2→1)

---

## Hardened IPC Protocol

Dual-mode inter-process communication for multi-process access to a shared volume.

### Session Modes

| Mode | Transport | Use Case |
|------|-----------|----------|
| `Standalone` | None (direct `DiskManager` access) | Single-process, no IPC |
| `Local` | Unix Domain Socket in `$XDG_RUNTIME_DIR/oifs/` (mode `0700`) + token file (`0600`) | Same-machine multi-process |
| `Network` | TCP + `.image.master` rendezvous file in image directory + **Clock-Free Active Ping Probe** | NFS/Lustre/multi-node clusters |

### UDS Security (Local Mode)

- Socket lives in per-user private directory (mode `0700`), socket itself `0600`
- Kernel peer credential verification (`SO_PEERCRED` on Linux, `getpeereid` on BSD/macOS) ensures **only same-UID processes connect**
- Session secret published to token file (`O_NOFOLLOW | O_EXCL` temp + atomic rename) — only readable by owner

### Network Mode: Rendezvous + Active Probe

```mermaid
sequenceDiagram
    participant Proxy as Proxy Process
    participant FS as Shared FS (NFS/Lustre)
    participant Master as Master Process
    
    Note over Proxy, Master: Master starts
    Master->>FS: Bind TCP listener (loopback default)
    Master->>FS: Write .image.master (tmp + hard_link atomic publish)
    Note over Master: master_epoch = 0
    
    Note over Proxy, Master: Proxy connects
    Proxy->>FS: Read .image.master (nofollow, owner-only, mode 0600)
    Proxy->>Master: TCP connect + Ping probe (500ms timeout)
    Master-->>Proxy: Pong
    Note over Proxy, Master: Mutual Auth (BLAKE2b MAC)
    Proxy->>Master: AuthChallenge (client_nonce + client_secret_mac)
    Master-->>Proxy: AuthChallenge (server_nonce + server_secret_mac + salt + encrypted + keyslot_blob)
    Proxy->>Master: AuthResponse (client_mac)
    Master-->>Proxy: AuthVerify (server_mac)
    Note over Proxy, Master: Authenticated RPC
```

- **No clocks** — Liveness verified by active TCP `Ping`/`Pong` probe (500 ms timeout)
- **Stale master cleanup** — If probe fails, proxy removes `.image.master` (owner-only check) and races to become master
- **Atomic publish** — Master writes `MasterInfo` to temp file, `hard_link` into place so concurrent proxies never see empty file

### Authentication Handshake

Mutual authentication via **keyed BLAKE2b MAC** (`Blake2bMac512`) with domain separator `oifs-ipc-auth-v1`.

```
Client                          Master
  │                                │
  ├─ AuthChallenge ───────────────►│  (client_nonce, has_password, client_secret_mac)
  │                                │  client_secret_mac = MAC(auth_secret, transcript_dir=0)
  │◄─ AuthChallenge ───────────────┤  (server_nonce, server_secret_mac, salt, encrypted, keyslot_blob)
  │                                │  server_secret_mac = MAC(auth_secret, transcript_dir=1)
  ├─ AuthResponse ────────────────►│  (client_mac)
  │                                │  client_mac = MAC(master_key, transcript_dir=0)
  │◄─ AuthVerify ─────────────────┤  (server_mac)
  │                                │  server_mac = MAC(master_key, transcript_dir=1)
```

- **`master_key`** = `auth_secret` (unencrypted) or `HKDF(auth_secret, dek_auth_key)` (encrypted)
- Encrypted mounts bind session secret with DEK's IPC auth key so unauthenticated peers cannot harvest `keyslot_blob`
- **Mutual proof** — Master proves it holds same key via `AuthVerify`; client detects fake-master redirection
- **Replay protection** — Fresh nonces per handshake; transcript includes both nonces + salt + direction byte

### Frame Protocol

- **Length-prefixed bincode frames** (`MAX_FRAME_BYTES = 128 MiB`)
- **Pre-auth limit** (`PRE_AUTH_MAX_FRAME_BYTES = 4 KiB`) — `AuthChallenge`/`AuthResponse`/`Ping` only
- **Streaming read** — Bounded 64 KiB chunks into thread-local pooled buffer; length validated **before** allocation
- **Hard limits** — `MAX_IPC_DATA_PAYLOAD = MAX_FRAME_BYTES - 64` for `ReadData`/`ReadAt`
- **Per-frame I/O timeout** (`IPC_FRAME_IO_TIMEOUT = 30s`); handshake timeout (`AUTH_HANDSHAKE_TIMEOUT = 10s`)

### Request/Response Types

```rust
enum IpcRequest {
    // Filesystem ops
    CreateFile { parent_inode_id, name }
    CreateDirectory { parent_inode_id, name }
    Lookup { parent_inode_id, name }
    ReadData { inode_id }
    ReadAt { inode_id, file_offset, len }
    WriteData { inode_id, file_offset, data, compression_mode, filter_config }
    DeleteFile { parent_inode_id, name }
    // ... Truncate, ResolvePath, ListDir, GetSuperblock, Flush, etc.
    
    // Fencing
    Fenced { expected_epoch, inner: Box<IpcRequest> }
    
    // Auth (handled by connection worker)
    AuthChallenge { client_nonce, has_password, client_secret_mac }
    AuthResponse { client_mac }
    Ping
}
```

```rust
enum IpcResponse {
    Success(IpcResponseData),
    Error(String),
}

enum IpcResponseData {
    InodeId(u64),
    Data(Vec<u8>),
    Inode(Inode),
    DirectoryEntries(Vec<DirectoryEntry>),
    Superblock(SuperBlock),
    AuthChallenge { server_nonce, server_secret_mac, salt, encrypted, keyslot_blob },
    AuthVerify { server_mac },
    MasterEpoch(u64),
    // ... Fragmentation, Defrag, Fsck, Migration, BlockCopy
}
```

### Master Epoch Fencing

- Monotonic `master_epoch` stored in Block 0, incremented on every mutating WAL commit
- Published in `.image.master` rendezvous file
- Clients wrap mutating requests in `Fenced { expected_epoch, inner }`
- Master rejects if `expected_epoch != current_master_epoch` (prevents split-brain on NFS/Lustre)

<!-- openwiki: mermaid parse failed and this diagram was converted to a text fence so it does not break rendering. Fix the diagram source and restore the mermaid fence. Parser error: Parse error on line 18: ...och changed; retry") end Expecting '()', 'SOLID_OPEN_ARROW', 'DOTTED_OPEN_ARROW', 'SOLID_ARROW', 'SOLID_ARROW_TOP', 'SOLID_ARROW_BOTTOM', 'STICK_ARROW_TOP', 'STICK_ARROW_BOTTOM', 'SOLID_ARROW_TOP_DOTTED', 'SOLID_ARROW_BOTTOM_DOTTED', 'STICK_ARROW_TOP_DOTTED', 'STICK_ARROW_BOTTOM_DOTTED', 'SOLID_ARROW_TOP_REVERSE', 'SOLID_ARROW_BOTTOM_REVERSE', 'STICK_ARROW_TOP_REVERSE',  -->
```text
sequenceDiagram
    participant Client
    participant Master
    participant Block0 as Block 0 (master_epoch)
    
    Client->>Master: GetMasterEpoch
    Master->>Block0: Read master_epoch
    Block0-->>Master: epoch = 42
    Master-->>Client: MasterEpoch(42)
    
    Client->>Master: Fenced { expected_epoch: 42, inner: WriteData {...} }
    Master->>Block0: Verify master_epoch == 42
    alt epoch matches
        Master->>Master: Execute WriteData
        Master->>Block0: Increment master_epoch (43)
        Master-->>Client: Success
    else epoch mismatch
        Master-->>Client: Error("Master epoch changed; retry")
    end
```

### Server Architecture

- **`IpcListener`** — Abstract over `UnixListener` / `TcpListener` with cleanup ownership transfer
- **`IpcServer`** — Background thread with `poll`/`accept` loop; spawns per-peer worker threads
- **Concurrency bounds** — `MAX_CONCURRENT_PEERS = 256`; per-connection auth handshake timeout; per-frame I/O timeout
- **Event emission** — Optional `SyncSender<SessionEvent>` for `PeerConnected`/`PeerDisconnected`/`RequestHandled`

```mermaid
flowchart TD
    subgraph Master["IpcServer"]
        Listener["IpcListener (Unix/Tcp)"]
        AcceptLoop["accept_verified + poll"]
        Workers["Vec<JoinHandle>"]
        PeerSlot["active_peers (AtomicUsize, max 256)"]
        Auth["Per-connection handshake state"]
    end
    
    Listener --> AcceptLoop
    AcceptLoop -->|new connection| PeerSlot
    PeerSlot -->|slot reserved| Workers
    Workers --> Auth
    Auth -->|authenticated| RPC["handle_request(DiskManager)"]
```

---

## Reflink Fallback Classification

```rust
pub enum ReflinkFallback {
    CacheUnsupportedDevicePair,  // EOPNOTSUPP, ENOTTY, EXDEV, ENOSYS → cache (src_dev,dst_dev)
    FallbackThisExtentOnly,      // EINVAL, EPERM, ETXTBSY → fallback this extent only
    Fatal,                       // ENOSPC, EIO, EBADF → abort transfer
}
```

- Negative device-pair cache (`is_reflink_device_pair_unsupported`, `mark_reflink_device_pair_unsupported`, `clear_unsupported_reflink_cache`) avoids repeated failing `FICLONERANGE` ioctls
- `EINVAL` (alignment mismatch) and `EPERM`/`ETXTBSY` (transient) don't poison the cache

---

## Transfer & Splice Statistics

### `TransferStats`

```rust
pub struct TransferStats {
    pub src_inode: u64,
    pub dst_inode: u64,
    pub logical_bytes: u64,
    pub physical_bytes: u64,           // Compressed/raw extent total
    pub extents_transferred: usize,
    pub method: TransferMethod,        // Most conservative tier used
}
```

### `SpliceStats`

```rust
pub struct SpliceStats {
    pub src_inode: u64,
    pub dst_inode: u64,
    pub bytes_spliced: u64,
    pub logical_rmw_bytes: u64,           // Head + Tail + fallback body
    pub body_fast_path_bytes: u64,        // Aligned body via 3-tier
    pub physical_bytes: u64,
    pub extents_transferred: usize,
    pub src_blocks_freed: usize,
    pub method: TransferMethod,
}
```

---

## Key Source Files

| Component | Path |
|-----------|------|
| SharedVolume / SharedFileReader / SharedFileWriter | `src/shared_volume.rs` |
| SharedImagePool | `src/shared_pool.rs` |
| IPC protocol (UDS/TCP, auth, framing, server) | `src/ipc.rs` |
| Cross-image transfer (3-tier, splice, punch/collapse) | `src/disk/transfer.rs` |
| Write batching | `src/shared_batch.rs` |
| Chunked partial write | `src/shared_chunked.rs` |
| Lock coordination (Level 1/2, lease table, registry) | `src/shared_lock.rs` |
| Cross-image reflink design doc | `docs/cross_image_reflink_design.md` |

---

## Related Pages

- [Concurrency & Session Architecture](../architecture/concurrency_and_session.md) — Session modes, DiskManager, FFI workflow
- [Disk Manager & Persistence](../architecture/disk_manager_and_persistence.md) — WAL v2, allocator, durability modes
- [FFI Workflow](../workflows/ffi_workflow.md) — C/C++ API, session lifecycle
