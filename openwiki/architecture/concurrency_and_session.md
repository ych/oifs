---
type: "Reference"
title: "Concurrency & Session Model"
description: "Explains Master/Proxy session architecture, multi-process IPC (UDS/TCP), session registry, lock ordering, cache coherence, and failover semantics."
tags: ["concurrency", "session", "ipc", "master-election", "failover", "caches", "locking", "ffi"]
verified:
  - by: openwiki/0.9.0
    at: 2026-12-17T14:42:28.745Z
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
generated: { by: "openwiki/0.9.0", at: "2026-12-17T14:42:28.745Z" }
---

## Responsibility and ownership

The session layer owns the process coordination contract while the IPC layer owns the transport. `OifsSession` ([src/session.rs#L60-L98](repo://src/session.rs#L60-L98)) decides whether a given process runs in **Direct (Master)** or **Remote (Proxy)** mode and forwards every operation to the right place. `src/ipc.rs` provides the `bind_or_connect` master election, the `IpcServer` request dispatcher, and the length-prefixed framing used on every hop. The actual mutation of the image happens inside a single Master's `DiskManager` (`Arc<RwLock<DiskManagerInner>>`), which provides shared parallel reader access and exclusive writer serialization with a dedicated `sync_mutex` for physical durability flushes.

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

1. **Rendezvous file** `.image.master` is created in the image directory (mode `0600`) with `MasterInfo`: bind address, PID, `auth_token`, and `master_epoch` (Block 0 epoch at promotion time).
2. Atomic publish: Master stages `MasterInfo` in a unique temp file (`O_EXCL`), then atomically promotes via `hard_link` so concurrent clients never observe a partial/empty file.
3. Client reads rendezvous file, **actively probes** the advertised TCP endpoint via `PingRequest`/`PingResponse` (clock-free, timeout-driven). If the probe fails, the rendezvous file is stale — client removes it and retries election.
4. `master_epoch` enables **fenced RPCs**: clients include `expected_epoch` with mutating requests; Master rejects stale requests with `StaleMasterEpoch` to prevent split-brain during failover.

```mermaid
sequenceDiagram
    participant P1 as Process 1 (Master)
    participant P2 as Process 2 (Client)
    participant FS as Filesystem (rendezvous file)
    participant Net as TCP Transport

    Note over P1,P2: Network Mode (TCP)
    P1->>FS: write .image.master (atomic hard_link)
    P1->>Net: bind TCP, start IpcServer
    P2->>FS: read .image.master
    P2->>Net: PingRequest (active probe)
    Net-->>P2: PingResponse (alive)
    P2->>Net: AuthChallenge + IPC session
```

## Session registry (process-wide deduplication)

`SESSION_REGISTRY: OnceLock<Mutex<HashMap<PathBuf, OifsSession>>>` ([src/session.rs#L100-L110](repo://src/session.rs#L100-L110)) ensures **one session object per canonical image path per process**. All `get_or_open_*` entry points:

1. Canonicalize the path (resolve symlinks, normalize `.`/`..`).
2. Lock the registry and return the existing session if present, verifying password consistency.
3. Otherwise create a new session, insert it, and return the clone.

This allows any number of threads in the same process to share a single `Direct` (Standalone/Master) or `Remote` (Proxy) handle with zero overhead.

## Transparent failover (Remote → Direct promotion)

When a Remote session detects a connection error (broken pipe, connection reset, EOF, etc.), it enters a **retry loop** ([src/session.rs#L1160-L1250](repo://src/session.rs#L1160-L1250)):

1. Attempts to reconnect up to 5 times with exponential backoff.
2. On each retry, calls `OifsSession::open_with_mode` again — which re-runs `bind_or_connect`.
3. If the old Master has exited, the new process wins the election and becomes the new Master (`Direct`).
4. The **promoted client** installs its `DiskManager` + `IpcServer` into its `dm_fallback` slot and sets `has_fallback = true`.
4. All subsequent requests from this session execute locally via `IpcServer::handle_request` against the promoted `DiskManager` (bypassing IPC entirely).
5. Other Remote sessions that retry will connect to the new Master over the normal IPC path.

**Fenced RPCs for mutating operations**: Before the failover completes, in-flight mutating requests carry `expected_epoch` (the last known `master_epoch`). The Master rejects requests with stale epochs, returning `StaleMasterEpoch`, which the client translates to `DiskManagerError::StaleMasterEpoch` so the caller can retry. This prevents a stale Proxy from committing writes against an old Master that has already lost the election but whose TCP connection hasn't yet failed.

## IPC protocol: framing, authentication, connection pooling

### Transport abstraction

`IpcStream` and `IpcListener` ([src/ipc.rs#L200-L350](repo://src/ipc.rs#L200-L350)) unify Unix Domain Sockets and TCP behind a single enum. Both implement `AsRawFd` for `poll`-based accept loops.

### Length-prefixed framing

Every IPC frame is: `[u32 LE payload_len][payload_bytes]`. Max frame size: 16 MiB (`MAX_FRAME_BYTES`). Read/write timeouts: 30 s (`IPC_FRAME_IO_TIMEOUT`). `bincode` serialization with `FixintEncoding`.

### Mutual authentication (challenge-response)

- **Session secret**: 32 bytes generated by Master at startup (UDS: in `.tok` file; Network: in `.image.master` rendezvous file).
- **Handshake** ([src/ipc.rs#L2400-L2600](repo://src/ipc.rs#L2400-L2600)):
  1. Client sends `AuthChallenge` with `client_nonce`, `has_password`, `client_secret_mac = MAC(session_secret, transcript)`.
  2. Master responds with `server_nonce`, `server_secret_mac`, `salt`, `encrypted` flag, `keyslot_blob` (if Format v2 keyslot in use).
  3. Client verifies `server_secret_mac` proves Master holds `session_secret`.
  4. Both derive `ipc_auth_key` = `HKDF(password + session_secret)` (encrypted) or `session_secret` (unencrypted).
  5. Client sends `AuthResponse{client_mac = MAC(ipc_auth_key, transcript)}`.
  6. Master verifies and responds with `server_mac = MAC(ipc_auth_key, transcript)`.
- **Password never travels** over the wire. Client proves knowledge; Master proves knowledge of session secret.

### Connection pooling (`IpcClient`)

`IpcClient` ([src/ipc.rs#L2350-L2500](repo://src/ipc.rs#L2350-L2500)) maintains a bounded pool of authenticated streams (`MAX_CLIENT_POOL_STREAMS = 32`):

- `checkout_stream()`: returns an idle stream or spawns a new authenticated one (up to the cap).
- `CheckedOutStream` RAII guard returns the stream to the pool on drop.
- Pool protected by `Mutex<ClientPoolState>` + `Condvar` for waiting when all streams are busy.
- Concurrent RPCs across threads share the pool; contention is a single mutex lock per RPC dispatch.

### Peer tracking & events

`IpcServer` tracks:
- `peer_counter`: total peers ever connected (monotonic)
- `active_peers`: currently connected (bounded by `MAX_CONCURRENT_PEERS = 256`)
- `SyncSender<SessionEvent>` channel (capacity `MAX_PENDING_SESSION_EVENTS = 1024`) for `PeerConnected`, `PeerDisconnected`, `RequestHandled` events. Direct sessions call `take_event_receiver()` to drain.

## Lock ordering & cache coherence

### DiskManager lock hierarchy

`DiskManager` wraps `Arc<RwLock<CachePadded<DiskManagerInner>>>` ([src/disk.rs#L7338-L7345](repo://src/disk.rs#L7338-L7345)). Lock acquisition order (outer → inner):

1. **`inner.read()`** — shared read lock (multiple concurrent readers).
2. **`inner.write()`** — exclusive write lock (single writer, blocks new readers).
3. **`sync_mutex`** (internal `Mutex<()>`) — serializes physical `msync`/`fdatasync` flushes. Acquired **after** dropping the write lock in `DurabilityMode::Strict` journal path.

### `ReadSession` & `FileReadHandle` (concurrent readers without per-call lock overhead)

`DiskManager::begin_read()` returns a `ReadSession<'_>` ([src/disk.rs#L12874-L12891](repo://src/disk.rs#L12874-L12891)) that holds the **shared read lock for its entire lifetime**. All read operations (`lookup`, `read_inode`, `list_dir`, `read_data`, `read_at`) execute without re-acquiring the outer `RwLock`.

`ReadSession::open_file(inode_id)` returns a `FileReadHandle<'s, 'a>` ([src/disk.rs#L13102-L13150](repo://src/disk.rs#L13102-L13150)) that pins the validated `Inode`. Subsequent `FileReadHandle::read_at` calls skip both the outer lock **and** the `BoundedInodeCache` lookup.

**Zero-copy paths** via `FileReadHandle`:
- **MmapSlice**: Under `StorageMode::Mmap`, returns `&'s [u8]` directly into the memory-mapped region for contiguous raw files.
- **CachedPage**: Under `StorageMode::FileIo`, returns an `Arc<[u8; 4096]>` pinned from the user-space `DataPageCache` for single-block (`<= 4 KiB`, non-cross-boundary) raw reads. The page is isolated via COW if the block is later overwritten while pinned.

This eliminates atomic reader-count cache-line contention (`RwLock` read-side increments) under multi-threaded read workloads. Note: while any `ReadSession` is live, writers wait for the shared lock to be released.

### Three-stage write pipeline (out-of-lock CPU work)

`write_data_with_filters` executes in three stages ([src/disk.rs#L8800-L9200](repo://src/disk.rs#L8800-L9200)):

1. **Stage 1 (shared read lock)**: Inspect inode, metadata, and (for transformed payloads) read existing decompressed content. Compute the write plan. **Lock dropped immediately.**
2. **Stage 2 (zero locks)**: Run CPU-bound filter (Delta/Shuffle/Bitshuffle), Zstd compression, XChaCha20 encryption. Zero filesystem locks held — concurrent readers proceed unhindered.
3. **Stage 3 (exclusive write lock)**: Re-verify inode generation (CAS), allocate blocks, write payload, update inode pointers, commit journal transaction (or in-place metadata + `sync_mutex` flush). **Exclusive lock held only for the commit.**

```mermaid
sequenceDiagram
    participant Writer
    participant Readers
    participant DiskManager

    Writer->>DiskManager: Stage 1: inner.read() (inspect, collect metadata)
    Writer->>DiskManager: DROP read lock
    par Writer: Stage 2: filter/compress/encrypt (NO locks)
    and Readers: inner.read() (concurrent reads proceed)
    end
    Writer->>DiskManager: Stage 3: inner.write() (verify CAS, allocate, commit)
    Writer->>DiskManager: DROP write lock, flush via sync_mutex
```

### Block allocation & merge semantics

Block allocation is serialized by the **exclusive write lock** (Stage 3). There are no per-block locks. The merge policy for overlapping writes is implicit:

- **Disjoint byte offsets within the same block**: Handled by `write_buffer_at_offset` ([src/disk.rs#L8315-L8500](repo://src/disk.rs#L8315-L8500)) which copies into the same physical block (via `with_block_mut` for mmap or `write_all_at` for FileIo). Since the exclusive lock serializes all writers, disjoint writes to the same block merge in place without conflict.
- **Overlapping byte offsets**: Last-writer-wins by virtue of exclusive lock serialization — the second writer's Stage 3 overwrites the first's payload.
- **Seekable 64K compression**: Uses copy-on-write — allocates fresh 64 KiB chunks, atomically swaps the `ChunkEntry` pointer in the chunk index, frees old chunks after commit.
- **Stream compression append**: If appending at EOF to an unencrypted stream-compressed file, the new data is compressed as an independent Zstd frame and appended (multi-frame). Otherwise falls back to read-modify-recompress (decompress existing, splice, recompress from offset 0).

### `fcntl` whole-file locking (cross-process exclusion)

`DiskManager` uses **open-file-description locks** (`F_OFD_SETLK` on Linux, `flock` on BSD/macOS) on the image file ([src/disk.rs#L3190-L3350](repo://src/disk.rs#L3190-L3350)):

- **Exclusive lock** (`F_WRLCK`): Taken by the first process opening the image (Master in Local/Network, or the sole process in Standalone). Held for the process lifetime.
- **Shared lock** (`F_RDLCK`): **Not currently used** by readers. The `try_lock_whole_file_shared` function exists but is not invoked in the read path.
- OFD locks are bound to the kernel open file description, not `(pid, inode)`, so `fork()`/`exec()` of unrelated FDs never releases the lock.
- This provides **cross-process mutual exclusion** ensuring only one Master exists per image, even if the session registry (process-local) cannot coordinate across processes.

### POSIX `OpenMode` with double-checked locking

`create_or_open_regular_file` ([src/disk.rs#L6285-L6485](repo://src/disk.rs#L6285-L6485)) implements POSIX semantics under concurrent races:

1. **Stage 1 (shared read lock)**: Validate filename, encrypt name (SIV), check directory for existing entry. Lock dropped.
2. **Stage 2 (exclusive write lock)**: Re-check directory under write lock. If entry appeared → return existing (or error for `CreateNew`). Otherwise allocate inode, create directory entry, optionally write initial payload/truncate.
3. This **double-checked locking** pattern ensures that under concurrent races on non-existent files, exactly one thread succeeds while contenders receive `EEXIST` (AlreadyExists), preventing duplicate directory entries or orphan inodes.

## Summary of concurrency guarantees

| Operation | Lock held | Contention scope |
|-----------|-----------|------------------|
| `ReadSession` reads (lookup, read_at, list_dir) | Shared (`inner.read()`) | Multiple concurrent readers; writers wait |
| `write_data_with_filters` Stage 1 | Shared (`inner.read()`) | Brief; dropped before CPU work |
| `write_data_with_filters` Stage 2 | **None** | Zero — readers fully concurrent |
| `write_data_with_filters` Stage 3 | Exclusive (`inner.write()`) | Single writer; blocks new readers |
| `sync_mutex` flush | Dedicated mutex | Serializes `msync`/`fdatasync`; no metadata lock |
| `fcntl` whole-file | Kernel OFD lock | Cross-process Master election enforcement |
| `IpcClient` pool | `Mutex<ClientPoolState>` | Per-RPC; bounded pool, `Condvar` wait |

This architecture provides: **snapshot isolation** for read batches (`ReadSession`), **non-blocking CPU work** for writers, **single-writer serialization** for metadata, and **transparent failover** with fenced RPCs for multi-process deployments.
