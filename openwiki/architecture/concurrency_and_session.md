---
type: "Reference"
title: "Concurrency & Session Model"
description: "Explains Master/Proxy session architecture, multi-process IPC (UDS/TCP), session registry, lock ordering, cache coherence, and failover semantics."
tags: ["concurrency", "session", "ipc", "master-election", "failover", "caches", "locking", "ffi"]
verified:
  - by: openwiki/0.9.0
    at: 2026-12-15T15:14:14.331Z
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
generated: { by: "openwiki/0.9.0", at: "2026-12-15T15:14:14.331Z" }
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
    P2->>FS: read .tok --> auth_secret
```

### Network mode (TCP + rendezvous file)

1. **Rendezvous file**: `get_master_info_path` creates `.image_name.master` in the image directory. The file stores `MasterInfo { addr, pid, auth_token }` as JSON.
2. On startup, process checks if the file exists and if the advertised master is alive via **clock-free active Ping/Pong** (`is_tcp_master_alive` connects, sends `Ping`, expects `Pong` within timeout — no wall-clock dependency).
3. If alive: reads `auth_token` and connects as Client.
4. If dead or missing: removes stale file, binds TCP listener, stages `MasterInfo` in a private `O_NOFOLLOW | O_EXCL` temp file, then atomically publishes via `hard_link` so concurrent proxies never observe an empty `.master` file.
5. On `EEXIST` from `hard_link`: another process won the race; retry reading and connecting.

```mermaid
sequenceDiagram
    participant P1 as Process 1
    participant P2 as Process 2
    participant FS as Image directory (.master file)
    participant Net as TCP

    Note over P1,P2: Network Mode (TCP + rendezvous)
    P1->>FS: stat(.master) --> missing
    P1->>Net: bind TCP --> success
    P1->>FS: write .master.tmp (JSON) --> hard_link --> .master
    P1->>P1: start IpcServer

    P2->>FS: stat(.master) --> exists
    P2->>Net: connect(addr) + Ping/Pong --> alive
    P2->>FS: read auth_token
    P2->>Net: connect + authenticate
```

## IPC protocol: framing and dispatch

### Length-prefixed Bincode frames

All IPC messages use a **little-endian 4-byte length prefix** followed by a Bincode-serialized payload ([src/ipc.rs#L317-L346](repo://src/ipc.rs#L317-L346)). Maximum frame size is **128 MiB** (`MAX_FRAME_BYTES`). A pooled read buffer (`FRAME_READ_BUF`) streams payloads in 64 KiB chunks, validating the length prefix before any allocation.

```mermaid
sequenceDiagram
    participant Client
    participant Server

    Client->>Server: [len: u32 LE][Bincode(IpcRequest)]
    Server->>Client: [len: u32 LE][Bincode(IpcResponse)]
```

### Single dispatcher: `IpcServer::handle_request`

`IpcServer::handle_request` ([src/ipc.rs#L1780-L1920](repo://src/ipc.rs#L1780-L1920)) is the **sole request dispatcher**. It matches each `IpcRequest` variant to a corresponding `DiskManager` method and wraps the result in `IpcResponseData`. Authentication requests (`Ping`, `AuthChallenge`, `AuthResponse`) are handled by the per-connection worker **before** reaching the dispatcher.

<!-- openwiki: mermaid parse failed and this diagram was converted to a text fence so it does not break rendering. Fix the diagram source and restore the mermaid fence. Parser error: Parse error on line 4: ...rver::handle_request(dm, req)] D -> Expecting 'SQE', 'DOUBLECIRCLEEND', 'PE', '-)', 'STADIUMEND', 'SUBROUTINEEND', 'PIPE', 'CYLINDEREND', 'DIAMOND_STOP', 'TAGEND', 'TRAPEND', 'INVTRAPEND', 'UNICODE_TEXT', 'TEXT', 'TAGSTART', got 'PS' -->
```text
flowchart TD
    A[Worker thread reads framed request] --> B{Authenticated?}
    B -- No --> C[Handle Ping / AuthChallenge / AuthResponse]
    B -- Yes --> D[IpcServer::handle_request(dm, req)]
    D --> E[Match IpcRequest variant]
    E --> F[Call DiskManager method]
    F --> G[Return IpcResponseData]
    G --> H[Worker writes framed response]
```

### Accept loop and per-peer workers

The `IpcServer` background thread uses `libc::poll` on the listener FD (50 ms timeout) to accept connections ([src/ipc.rs#L1360-L1450](repo://src/ipc.rs#L1360-L1450)). For each accepted connection it **spawns a dedicated worker thread** (`oifs-ipc-peer`) that owns the full request/response lifecycle for that peer, including authentication, request dispatch, and event emission. A semaphore (`MAX_CONCURRENT_PEERS = 256`) limits concurrent peers.

<!-- openwiki: mermaid parse failed and this diagram was converted to a text fence so it does not break rendering. Fix the diagram source and restore the mermaid fence. Parser error: Parse error on line 2: ...cceptLoop: IpcServer::start AcceptLo Expecting 'SPACE', 'NL', 'HIDE_EMPTY', 'scale', 'COMPOSIT_STATE', 'STRUCT_STOP', 'STATE_DESCR', 'ID', 'FORK', 'JOIN', 'CHOICE', 'CONCURRENT', 'note', 'acc_title', 'acc_descr', 'acc_descr_multiline_value', 'CLICK', 'classDef', 'style', 'class', 'direction_tb', 'direction_bt', 'direction_rl', 'direction_lr', 'EDGE_STATE', got 'DESCR' -->
```text
stateDiagram-v2
    [*] --> AcceptLoop: IpcServer::start
    AcceptLoop --> PollListener: poll(listener_fd, 50ms)
    PollListener --> AcceptLoop: timeout / shutdown
    PollListener --> SpawnWorker: connection accepted
    SpawnWorker --> ReservePeerSlot: atomic CAS active_peers < MAX
    ReservePeerSlot --> SpawnWorker: full (reject)
    ReservePeerSlot --> AuthHandshake: slot reserved
    AuthHandshake --> Authenticated: success
    AuthHandshake --> DropConnection: failure / timeout
    Authenticated --> RequestLoop: read framed request
    RequestLoop --> Dispatch: handle_request
    Dispatch --> WriteResponse: write framed response
    WriteResponse --> RequestLoop: continue
    RequestLoop --> DropConnection: EOF / error / shutdown
    DropConnection --> ReleasePeerSlot: active_peers--
```

## Authentication: challenge-response with mutual proof

The handshake uses a **challenge-response protocol with mutual keyed MACs** ([src/ipc.rs#L1561-L1780](repo://src/ipc.rs#L1561-L1780)). The password **never travels on the wire**. Both sides prove possession of the same derived key.

### Key derivation

- **Encrypted images**: `Argon2id(password, salt)` → DEK → `ipc_auth_key` (32 bytes). Combined with session secret: `BLAKE2b(session_secret || ipc_auth_key)` → `master_key`.
- **Plain images**: session secret (32 bytes) used directly as `master_key`.

### Transcript and domain separation

Each MAC is computed over a **domain-separated transcript** ([src/ipc.rs#L443-L491](repo://src/ipc.rs#L443-L491)):

```
client_secret_transcript(client_nonce, has_password)
server_secret_transcript(client_nonce, server_nonce, salt, encrypted, keyslot_digest)
auth_transcript(direction_byte, client_nonce, server_nonce, salt)
```

The `direction_byte` (`0` for client→server, `1` for server→client) prevents tag interchangeability across directions.

### Handshake flow

```mermaid
sequenceDiagram
    participant C as Client
    participant S as Server (Master)

    C->>S: AuthChallenge{client_nonce, has_password, client_secret_mac}
    Note right of C: client_secret_mac = MAC(auth_secret, client_secret_transcript)

    alt Invalid session secret
        S-->>C: Error("invalid session secret")
    else Valid
        S->>S: Generate server_nonce, compute server_secret_mac
        S->>C: AuthChallenge{server_nonce, server_secret_mac, salt, encrypted, keyslot_blob?}
        Note left of S: server_secret_mac = MAC(auth_secret, server_secret_transcript)
    end

    C->>C: Verify server_secret_mac using auth_secret
    C->>C: Derive master_key (Argon2id or session_secret)
    C->>S: AuthResponse{client_mac}
    Note right of C: client_mac = MAC(master_key, auth_transcript(0, ...))

    alt Invalid client_mac
        S-->>C: Error("decryption failed" / "authentication failed")
    else Valid
        S->>S: Verify client_mac using master_key
        S->>C: AuthVerify{server_mac}
        Note left of S: server_mac = MAC(master_key, auth_transcript(1, ...))
    end

    C->>C: Verify server_mac → detects redirection to fake master
```

### Security properties

- **Mutual authentication**: Both sides prove knowledge of the same key.
- **Redirection detection**: If a client is redirected to a fake master, the fake master cannot produce a valid `AuthVerify` MAC.
- **Replay protection**: Fresh nonces per handshake; consumed challenges cannot be reused.
- **No password on wire**: Only MACs derived from the password travel.
- **Encrypted-flag binding**: The `encrypted` flag is included in the transcript, preventing downgrade attacks.

## Session registry and deduplication

A process-wide **session registry** (`OnceLock<Mutex<HashMap<PathBuf, OifsSession>>>`) at `src/session.rs#L107` deduplicates sessions by canonical image path. `get_or_open_*` constructors acquire the registry lock, canonicalize the path (resolving symlinks), and return an existing session if present. Password verification is performed against the existing session before returning it.

```mermaid
flowchart TD
    A[get_or_open_with_mode] --> B[canonicalize_path]
    B --> C[Lock registry]
    C --> D{Session exists?}
    D -- Yes --> E[Verify password matches]
    E --> F[Return clone]
    D -- No --> G[open_with_mode_retry]
    G --> H[Insert into registry]
    H --> F
```

The registry lock uses `lock_unpoisoned` (poison recovery) because the registry guards only reconstructible in-memory state.

## Transparent failover (Remote → Direct promotion)

When a Remote session detects a connection error (broken pipe, connection reset, EOF), it attempts **transparent failover** ([src/session.rs#L830-L980](repo://src/session.rs#L830-L980)):

1. Retry the RPC up to 5 times with exponential backoff (15ms, 30ms, 45ms, 60ms, 75ms).
2. On persistent failure, call `open_with_mode` again for the same image.
3. If the new session is **Direct** (this process became Master): store the `DiskManager` and optional `IpcServer` in `dm_fallback`, set `has_fallback = true`, and execute the request locally.
4. If the new session is **Remote** (another Master exists): swap the `IpcClient` in the `RwLock` and retry.

Subsequent RPCs on the Remote session first check `has_fallback` (lock-free atomic load); if set, they execute locally against the promoted `DiskManager` without IPC. The filesystem password is cached in a `Zeroizing<String>` ([src/session.rs#L76-L78](repo://src/session.rs#L76-L78)) so it can automatically re-authenticate when reconnecting to a new Master after the original Master crashes, without caller intervention.

```mermaid
stateDiagram-v2
    [*] --> Remote: Client connects to Master
    Remote --> RetryLoop: Connection error on send()
    RetryLoop --> Remote: Success within 5 retries
    RetryLoop --> ReopenSession: All retries failed
    ReopenSession --> PromotedDirect: open_with_mode returns Direct
    ReopenSession --> Remote: open_with_mode returns Remote (new Master)
    PromotedDirect --> LocalExecution: has_fallback = true
    LocalExecution --> LocalExecution: Subsequent RPCs execute locally
    Remote --> LocalExecution: Swap IpcClient, retry
```

## Lock ordering and poison recovery

### Sharded locks for caches

OIFS uses **sharded `RwLock`** caches to eliminate global contention:

| Cache | Shards | Lock type | Poison policy |
|-------|--------|-----------|---------------|
| `ChunkReadCache` | 16 | `RwLock<VecDeque>` | `read_unpoisoned` / `write_unpoisoned` |
| `DecodedBlobCache` | 16 | `RwLock<VecDeque>` | `read_unpoisoned` / `write_unpoisoned` |
| `ShardedDirCache` | 32 | `RwLock<FxHashMap>` | `read_unpoisoned` / `write_unpoisoned` |
| `BoundedInodeCache` | 32 | `RwLock<InodeCacheShard>` | `read_unpoisoned` / `write_unpoisoned` |

Shard index is computed via 64-bit Fibonacci hashing: `(key * 0x517cc1b727220a95) & (shards - 1)` for power-of-two shard counts. Consecutive inode IDs never map to the same shard.

### Poison recovery helpers

Three helpers in `src/lib.rs#L70-L105` recover from poisoned locks **only where a panic mid-critical-section cannot leave data inconsistent**:

```rust
pub fn lock_unpoisoned<T>(m: &Mutex<T>) -> MutexGuard<T>
pub fn read_unpoisoned<T>(r: &RwLock<T>) -> RwLockReadGuard<T>
pub fn write_unpoisoned<T>(r: &RwLock<T>) -> RwLockWriteGuard<T>
```

**Used for (recover poison):**
- Session registry (`Mutex<HashMap>`)
- IPC client pool (`Mutex<ClientPoolState>`)
- Auto-defrag config (`Mutex<Option<AutoDefragConfig>>`)
- Async flush pending ranges (`Mutex<Vec<...>>`)
- Decoded blob cache, chunk cache, directory cache, inode cache (all sharded `RwLock`)

**NOT used for (propagate poison):**
- `DiskManagerInner` (`RwLock<DiskManagerInner>`) — a panic here could leave on-disk structures inconsistent; propagating poison forces the process to crash rather than risk silent corruption.

### FUSE handle and parent maps

`OifsFuseState` ([src/fuse.rs#L2600](repo://src/fuse.rs#L2600)) contains:
- `handles: FuseHandleTable` — sharded `RwLock` mapping `fh -> FuseFileHandle`, uses `write_unpoisoned` for mutations.
- `parents: ParentIndex` — fixed-slot array with atomic epochs, uses `Mutex` for mutation guards.

Both guard reconstructible in-memory state and use poison recovery.

The `write_unpoisoned` helper ([src/lib.rs#L78-L85](repo://src/lib.rs#L78-L85)) is used for write locks on reconstructible in-memory state:
- Sharded directory cache ([src/disk/caches.rs#L436-L440](repo://src/disk/caches.rs#L436-L440))
- FUSE handle/parent maps ([src/fuse.rs#L2100-L2170](repo://src/fuse.rs#L2100-L2170), [src/directory.rs#L580-L630](repo://src/directory.rs#L580-L630))
- `DiskManagerInner` RwLock deliberately does **not** use `write_unpoisoned` and propagates poison.

## Cache coherence

### Directory snapshot cache

`DirSnapshotCache` in `OifsFuseState` and `OifsNfsFs` caches sorted directory entries keyed by `(dir_id, write_gen, size, modified_at)`. On `readdir`/`READDIRPLUS`, it returns a cached `Arc<[(String, u64)]>` if the key matches; otherwise it builds a fresh snapshot, stores it (evicting LRU beyond capacity 8), and returns it. Invalidation occurs on directory mutations (`create`, `delete`, `rename`) via `begin_mutation()` which bumps the epoch.

### Inode cache

`BoundedInodeCache` (32 shards, second-chance Clock eviction, capacity 2048) caches `Inode` structs. `get` sets a `referenced` bit (atomic `Relaxed` ordering); `insert` evicts unreferenced entries, giving referenced entries a second chance by clearing the bit and moving them to the back of the queue. `remove` purges both map and queue slot to avoid stale eviction victims.

### Payload caches

- `ChunkReadCache`: 16-shard LRU for seekable 64K chunk decompression results. Keyed by `(inode_id, chunk_idx, raw_entry, valid_len)`. Atomic `entry_count` fast-path bypasses lock when empty.
- `DecodedBlobCache`: 16-shard LRU for full-file decoded blobs (non-seekable compressed/encrypted). Keyed by inode identity `(size, compressed_size, first_block, nonce)`. Global byte budget (32 MiB) enforced across shards without holding two locks simultaneously.

## NFS server concurrency

`OifsNfsServer` ([src/nfs.rs#L2000](repo://src/nfs.rs#L2000)) binds a loopback TCP listener (`127.0.0.1:<port>`) and serves **MOUNT v3 + NFS v3** multiplexed over a single port. Each accepted connection spawns a worker thread (`serve_tcp_connection`) that:
- Reads ONC RPC records (reassembling fragments, 2 MiB cap) via `read_rpc_record`.
- Dispatches to `OifsNfsFs::dispatch_rpc` which routes by program/procedure.
- Writes reply via `write_rpc_record`.

Connection limits: `MAX_CONCURRENT_NFS_CONNS = 256` enforced by atomic semaphore. Idle timeout (default 60s) enforced per-connection. Linux `SO_PEERCRED` / `/proc/net/tcp` UID verification restricts loopback peers to the owner UID (or root) unless `--allow-other`.

## Write path: three-stage out-of-lock pipeline

Write operations (`write_data_with_filters`) execute in three stages ([src/disk.rs#L8200-L8400](repo://src/disk.rs#L8200-L8400)):

**Stage 1 — Shared read lock (inspection):**
- Acquires `inner.read()` guard
- Reads inode metadata, determines compression path (seekable vs stream)
- Performs fast-path checks (contiguous fresh file, multi-frame append eligibility)
- Drops the read lock before any CPU work

**Stage 2 — Zero locks (CPU-bound):**
- Runs filter pipeline (Delta/Shuffle/Bitshuffle)
- Compresses via pooled Zstd (`zstd_pool`)
- Encrypts in-place via AEAD
- Builds `WritePlan` with final payload, new size, compression flag, nonce

**Stage 3 — Exclusive write lock (commit):**
- Acquires `inner.write()` guard
- Verifies inode unchanged (epoch check)
- Allocates blocks, writes payload + indirect pointers
- Commits inode metadata via WAL or direct sync
- Releases write lock **before** flushing via `sync_mutex`

Concurrent readers are never blocked by compression/encryption CPU work. The `DiskManagerInner` mutex serializes only the brief metadata commit window.

```mermaid
sequenceDiagram
    participant T as Thread
    participant R as inner.read()
    participant W as inner.write()
    participant S as sync_mutex

    T->>R: Stage 1: inspect metadata, decide plan
    R-->>T: drop read lock
    T->>T: Stage 2: filter, compress, encrypt (zero locks)
    T->>W: Stage 3: allocate, write payload, commit inode
    W-->>T: drop write lock
    T->>S: flush ranges (async)
```

## Block-level merge policy

The Master's single `DiskManagerInner` mutex enforces merge policy rather than per-block locks ([src/disk.rs#L7691-L7851](repo://src/disk.rs#L7691-L7851)):

- **Disjoint byte offsets** in the same block: merge in place (COW for seekable 64K, append for stream)
- **Overlapping offsets**: Last-Writer-Wins due to exclusive lock serialization
- **Seekable 64K compression**: COW — allocates fresh blocks, atomically swaps `ChunkEntry` pointer, frees old blocks
- **Stream compression**: multi-frame append (if at EOF, unencrypted) or read-modify-recompress

The contiguous fresh-file fast path ([src/disk.rs#L7760-L7850](repo://src/disk.rs#L7760-L7850)) allocates all payload + indirect blocks in one contiguous bitmap run, writes the entire payload in one `write_all_at`, and writes each indirect pointer block once.

## POSIX OpenMode with double-checked locking

`OpenMode` ([src/disk.rs#L201-L210](repo://src/disk.rs#L201-L210)) implements standard POSIX semantics:

- `OpenExisting`: lookup only, fails `ENOENT` if missing
- `CreateNew`: atomic exclusive create, fails `EEXIST` if exists
- `CreateOrOpen`: open if exists, create if not

The implementation in `create_or_open_regular_file_impl` ([src/disk.rs#L6012-L6200](repo://src/disk.rs#L6012-L6200)) uses **double-checked locking**:
1. Fast read-lock pre-validation and SIV filename encryption outside the write lock
2. Write lock: re-checks existence, creates if absent, or opens/truncates existing
3. Under concurrent races on non-existent files, exactly one thread succeeds while contenders receive `EEXIST`, preventing duplicate directory entries or orphan inodes

## ReadSession and FileReadHandle

`ReadSession` ([src/disk.rs#L10512-L10674](repo://src/disk.rs#L10512-L10674)) holds the filesystem's shared `RwLock` read guard for its entire lifetime, amortizing lock acquisition across batches of lookups, inode stats, directory listings, and positional reads to eliminate per-call atomic reader-count cache-line contention.

`FileReadHandle` ([src/disk.rs#L12405-L12470](repo://src/disk.rs#L12405-L12470)) pins a validated regular file inode within a `ReadSession`, eliminating both per-call `RwLock` acquisition and `BoundedInodeCache` lookups. Provides fast single-block `mmap_slice` and `read_at` for raw uncompressed files under `IoBackend::Mmap`.

## Configuration and operations

### SessionMode selection

```rust
// Standalone (default)
OifsSession::open(path, size)

// Local IPC
OifsSession::open_local(path, size)

// Network IPC
OifsSession::open_network(path, size, Some("0.0.0.0:9050".into()))
```

### Event monitoring (Master only)

```rust
if let Some(rx) = session.take_event_receiver() {
    while let Ok(event) = rx.recv() {
        match event {
            SessionEvent::PeerConnected { peer_id } => ...
            SessionEvent::PeerDisconnected { peer_id } => ...
            SessionEvent::RequestHandled { peer_id, req_type } => ...
        }
    }
}
```

Queue bounded by `MAX_PENDING_SESSION_EVENTS = 1024` to prevent unbounded memory growth if caller never drains.

### Auto-defrag (Master only)

```rust
session.set_auto_defrag(AutoDefragConfig {
    interval: Duration::from_secs(300),
    threshold: 0.7,
    mode: DefragMode::Quick,
})?;
let stats = session.auto_defrag_stats();
```

## Failure semantics and invariants

| Scenario | Behavior |
|----------|----------|
| Master crashes while clients connected | Clients detect connection error, trigger failover retry loop; one client promotes to Master, others reconnect to it. |
| Stale UDS socket/token left by crashed Master | Next process removes stale files and binds anew. |
| Stale `.master` file from dead Network Master | Next process verifies liveness via Ping/Pong, removes stale file, binds anew. |
| Panic in cache critical section | Poison recovered; cache remains usable. |
| Panic in `DiskManagerInner` critical section | Poison propagated; process crashes (prevents silent on-disk corruption). |
| Network partition (TCP) | Clients eventually time out, failover to new Master if one emerges. |
| Duplicate `get_or_open` calls | Registry deduplicates; same `Arc<DiskManager>` shared. |

## Extension points

- **Custom `SessionMode`**: Not extensible (closed enum).
- **IPC transport**: `IpcStream` / `IpcListener` enums abstract Unix/TCP; new transports would require modifying these enums and `bind_or_connect`.
- **Authentication**: `AuthCredential` enum supports `Password` and `Secret`; new schemes would extend the handshake logic in `run_auth_handshake`.
- **Event types**: `SessionEvent` is non-exhaustive; new variants can be added for monitoring.
- **Cache sizing**: Constants (`NUM_DIR_CACHE_SHARDS`, `INODE_CACHE_CAPACITY`, etc.) are compile-time; tuning requires rebuild.

## Focused tests (representative)

| Test | Location | Verifies |
|------|----------|----------|
| `repro_h11_ipc_listener_drop_cleans_rendezvous_and_master_never_empty` | `src/ipc.rs` | Atomic `.master` publish, cleanup on drop |
| `repro_m12_auth_key_validation_debug_redaction_and_nonzero_secret` | `src/ipc.rs` | Auth key validation, debug redaction, challenge single-use, no-reauth |
| `test_cache_evicts_single_oldest_entry_not_all` | `src/disk/caches.rs` | Bounded inode cache evicts one, not all |
| `test_second_chance_clock_protects_referenced_hot_inode` | `src/disk/caches.rs` | Clock algorithm protects hot entries |
| `test_sharded_payload_caches_global_bounds_and_invalidation` | `src/disk/caches.rs` | Sharded cache global byte cap, invalidation |
| `proof_frame_len_validation_soundness` (Kani) | `src/ipc.rs` | Frame length validation invariant |
| `proof_zero_length_frame_is_valid` (Kani) | `src/ipc.rs` | Zero-length frame liveness |
