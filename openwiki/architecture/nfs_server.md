---
type: "Reference"
title: "NFSv3 Server"
description: "Pure-Rust local loopback NFSv3 server implementing ONC RPC v2, XDR, MOUNT v3, and NFS v3 procedures for zero-kext mounting on macOS and unprivileged Linux."
tags: ["nfs", "rpc", "xdr", "mount", "loopback", "network-filesystem"]
verified:
  - by: openwiki/0.9.0
    at: 2026-12-11T00:48:14.755Z
sources:
  - id: openwiki-source-c4c0d1a8305275c15968c047
    resource: repo://src/bin/oifs.rs
  - id: openwiki-source-3631336be3d6ebf7c8d4dd97
    resource: repo://src/nfs.rs
generated: { by: "openwiki/0.9.0", at: "2026-12-11T00:48:14.755Z" }
---

# NFS v3 Server

OIFS embeds a pure-Rust, stateless NFSv3 server (`src/nfs.rs`) that enables **zero-dependency, kext-free, reboot-free native OS mounting** on macOS (via the built-in `mount_nfs` client) and on Linux (via `mount -t nfs`). Both **MOUNT v3** (program `100005`) and **NFS v3** (program `100003`) are multiplexed over a single loopback TCP listener (`127.0.0.1:<port>`) without any `rpcbind`/`portmap` daemon.

## Design Goals

| Goal | Implementation |
|------|----------------|
| **Zero external C/Go dependencies** | Pure Rust ONC RPC v2 (RFC 5531), XDR (RFC 4506), MOUNT v3 (RFC 1813 Appendix I), NFS v3 (RFC 1813) |
| **Single loopback TCP port** | Ephemeral port on `127.0.0.1` shared by both MOUNT and NFS programs |
| **No root / no kext** | macOS `mount_nfs -o port=P,mountport=P 127.0.0.1:/ <mp>` works as unprivileged user |
| **Single OS FD preserved** | Stateless 16-byte file handles (`[fs_generation, inode_id]`) map directly to OIFS inodes without per-file OS descriptors |
| **Full OIFS parity** | Works with `Mmap`/`FileIo`, plain/journaled/encrypted, compressed files, strict `--read-only` mounts |

## Why NFSv3 Over NFSv4 for Local Loopback

| Dimension | NFSv3 (Chosen) | NFSv4 |
|-----------|----------------|-------|
| **State model** | Stateless (`filehandle + offset + count`) | Stateful (`OPEN`, `stateid`, leases, grace periods) |
| **Complexity** | ~4× simpler to implement and verify | Requires `SETCLIENTID`, `OPEN_CONFIRM`, `seqid` |
| **Loopback latency** | 1 RPC/op; loopback RTT ~10–20 µs | `COMPOUND` helps WAN, marginal on loopback |
| **File locking** | `nolocks` → local kernel enforces `flock`/`fcntl` | Built-in `LOCK`/`LOCKU` for multi-host NAS |
| **macOS client** | Battle-tested `mount_nfs` reliability | v4.0 only; idmapping/Finder edge cases |
| **Formal verification** | Small bounded wire format | State-space explosion impractical |

> The ONC RPC v2 framing and XDR codec are shared, leaving NFSv4 extensibility open if multi-host mounting is ever required.

---

## Architecture Overview

```
┌─────────────────────────────────────────────────────────────────┐
│                    OifsNfsServer (src/nfs.rs)                   │
├─────────────────────────────────────────────────────────────────┤
│  ┌─────────────────┐    ┌──────────────────────────────────┐   │
│  │  TCP Listener   │───▶│  Accept Loop (background thread) │   │
│  │  127.0.0.1:port │    │  (MAX_CONCURRENT_NFS_CONNS=256)  │   │
│  └─────────────────┘    └──────────────────────────────────┘   │
│                              │                                  │
│                    ┌─────────┴─────────┐                        │
│                    ▼                   ▼                        │
│          ┌─────────────────┐   ┌─────────────────┐             │
│          │ Worker Thread 1 │   │ Worker Thread N │             │
│          │ (per-connection)│   │ (per-connection)│             │
│          └────────┬────────┘   └────────┬────────┘             │
│                   │                     │                       │
│                   └──────────┬──────────┘                       │
│                              ▼                                  │
│                 ┌──────────────────────┐                        │
│                 │ OifsNfsFs (dispatch) │                        │
│                 │  Arc<DiskManager>    │                        │
│                 └──────────────────────┘                        │
└─────────────────────────────────────────────────────────────────┘
```

### Key Types

| Type | Purpose |
|------|---------|
| `OifsNfsServer` | Embedded loopback TCP server; binds `127.0.0.1:port`, spawns accept + worker threads |
| `OifsNfsFs` | Stateless protocol dispatcher implementing MOUNT v3 + NFS v3 procedures |
| `NfsMountOptions` | Configuration (read-only, port, compression, macOS metadata filtering, uid/gid) |
| `NfsFileHandle` | 16-byte stateless handle: `[fs_generation: u64 LE, inode_id: u64 LE]` |
| `XdrReader` / `XdrWriter` | Panic-free bounded XDR codec with 4-byte alignment and 2 MiB frame cap |
| `RpcCallHeader` | Parsed ONC RPC v2 CALL header (xid, rpcvers=2, prog, vers, proc, cred) |

---

## ONC RPC v2 / XDR Foundation

### XDR Codec (`XdrReader` / `XdrWriter`)

The codec enforces **panic-free bounds checking** on every read/write:

- **4-byte alignment**: `(len + 3) & !3` padding for all opaque/string payloads
- **Hard caps**: `NFS_MAX_FRAME_LEN = 2 MiB` per reassembled RPC record; `NFS_MAX_IO_SIZE = 1 MiB` per READ/WRITE; `NFS_PREFERRED_IO_SIZE = 128 KiB`
- **Malformed input handling**: Returns `None`/`GARBAGE_ARGS` instead of panicking

```rust
// Example: bounded opaque read with alignment
pub fn read_opaque(&mut self, max_len: usize) -> Option<&'a [u8]> {
    let len = self.read_u32()? as usize;
    if len > max_len { return None; }
    // ... padding handled by read_fixed_opaque
}
```

### ONC RPC v2 Record Marking (RFC 5531)

TCP streaming uses 4-byte fragment headers:
```
bit 31 = last_fragment (1 = last)
bits 0–30 = fragment_length (max 0x7FFF_FFFF)
```

`read_rpc_record` reassembles multiple fragments up to `NFS_MAX_FRAME_LEN` (2 MiB) with a limit of `MAX_RPC_FRAGMENTS = 64`. `write_rpc_record` emits a single last-fragment frame.

### `RpcCallHeader` Parsing

Parses: `xid`, `rpcvers=2`, `prog`, `vers`, `proc_num`, `cred_flavor`, `cred_body`, `verf_flavor`, `verf_body`. Supports `AUTH_NONE` and `AUTH_SYS` (extracts `uid`/`gid`). Malformed or oversized auth fields (>400 bytes) yield `GARBAGE_ARGS`. Invalid `AUTH_SYS` yields `RPC_AUTH_BADCRED`.

---

## File Handle Encoding & Stale-Handle Semantics

### `NfsFileHandle` (16 bytes, little-endian)

```rust
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct NfsFileHandle {
    pub fs_generation: u64,
    pub inode_id: u64,
}
```

- **Layout**: `[fs_generation: u64 LE][inode_id: u64 LE]` (little-endian)
- **Root handle**: `inode_id = 0`
- **Generation**: Random per-mount-session `fs_generation` (from `OsRng`, non-zero; Kani harness uses fixed `0x4F49_4653_4E46_5333`). On macOS this is generated once per `mount_and_serve_nfs` call. A differing generation or an unallocated `inode_id` triggers `NFS3ERR_STALE`.
- **Bijection**: `to_bytes`/`from_bytes` round-trip is lossless; non-16-byte slices decode to `None`.

This design preserves OIFS's single OS file descriptor per image—no per-file OS handles are opened.

---

## Mount Daemon (MOUNT v3, Program 100005)

All procedures run over the same loopback port as NFS v3.

| Procedure | Number | Behavior |
|-----------|--------|----------|
| `MNTPROC3_NULL` | 0 | Health check; returns success |
| `MNTPROC3_MNT` | 1 | Validates export path (`/` or `/oifs`). If mount not yet sealed and caller UID authorized, returns `MNT3_OK` + root file handle + auth flavors. After `seal_mount()` returns `MNT3ERR_ACCES`. |
| `MNTPROC3_DUMP` | 2 | Returns empty mountlist |
| `MNTPROC3_UMNT` | 3 | Acknowledges unmount |
| `MNTPROC3_UMNTALL` | 4 | Acknowledges unmount all |
| `MNTPROC3_EXPORT` | 5 | Advertises `/` export if not sealed; empty list after seal |

### Mount Sealing

After the OS kernel client completes `mount_nfs`/`mount -t nfs`, `OifsNfsFs::seal_mount()` is called. This closes `MNTPROC3_MNT` to prevent unrelated local processes from minting root handles over `127.0.0.1:<port>`. `MNTPROC3_EXPORT` returns an empty list once sealed. The `seal_on_first_mount` option (default `false`, forced `true` by `mount_and_serve_nfs`) seals atomically on the first successful `MNTPROC3_MNT`.

### Authorization

- **`allow_other = false` (default)**: Only owner UID (`options.uid`) or root (UID 0) may mount. `AUTH_SYS` required unless `require_auth_sys = false`.
- **`allow_other = true`**: Any local UID may mount; `AUTH_NONE` accepted.
- **`require_auth_sys = true`** (enforced by `mount_and_serve_nfs`): Forces `AUTH_SYS` for all non-NULL NFS procedures when `!allow_other`.

---

## NFS v3 Procedures (Program 100003, Version 3)

All 22 NFS v3 procedures (0–21) are dispatched. Mutating procedures enforce `is_read_only()` first and return `NFS3ERR_ROFS`. Unimplemented procedures return `NFS3ERR_NOTSUPP`.

| Procedure | Number | Key Behavior |
|-----------|--------|--------------|
| `NFSPROC3_NULL` | 0 | Returns success |
| `NFSPROC3_GETATTR` | 1 | Maps `Inode` → `fattr3` (type, mode, nlink, uid, gid, size, used, fsid, fileid, atime/mtime/ctime). Directories report size = `BLOCK_SIZE`. |
| `NFSPROC3_SETATTR` | 2 | Supports `size` (truncate), `mode`/`mtime`/`atime`. Read-only → `NFS3ERR_ROFS`. Returns wcc_data (pre/post attributes). |
| `NFSPROC3_LOOKUP` | 3 | **UTF-8 NFD→NFC normalization** via `normalize_filename_nfc`. Filters macOS Finder metadata (`._*`, `.DS_Store`, `.Spotlight-V100`, `.Trashes`, `.fseventsd`, `.TemporaryItems`) with `NFS3ERR_NOENT` when `filter_macos_metadata = true`. Returns file handle + post-op attributes for dir and target. Handles `.` and `..` specially. |
| `NFSPROC3_ACCESS` | 4 | Returns allowed bits (`READ`/`LOOKUP`/`MODIFY`/`EXTEND`/`DELETE`/`EXECUTE`). **Read-only masks `MODIFY`/`EXTEND`/`DELETE`**. |
| `NFSPROC3_READLINK` | 5 | Returns `NFS3ERR_NOTSUPP` (symlinks not implemented) |
| `NFSPROC3_READ` | 6 | Serves offset/count via `DiskManager::read_at`. Caps at `NFS_MAX_IO_SIZE` (1 MiB). Returns `eof` flag. Directory → `NFS3ERR_ISDIR`. |
| `NFSPROC3_WRITE` | 7 | Writes at offset via `DiskManager::write_data`. Handles `UNSTABLE`/`DATA_SYNC`/`FILE_SYNC` stability. On `DATA_SYNC`/`FILE_SYNC` calls `DiskManager::flush`. Returns `writeverf3` (8 bytes from `fs_generation`). Read-only → `NFS3ERR_ROFS`. Directory → `NFS3ERR_ISDIR`. |
| `NFSPROC3_CREATE` | 8 | Supports `UNCHECKED`, `GUARDED`, `EXCLUSIVE` modes. Normalizes name, filters macOS metadata. Read-only → `NFS3ERR_ROFS`. Returns new file handle + attributes + dir wcc. |
| `NFSPROC3_MKDIR` | 9 | Creates subdirectory. Normalizes name, filters macOS metadata. Read-only → `NFS3ERR_ROFS`. Records parent in `ParentIndex`. |
| `NFSPROC3_SYMLINK` | 10 | `NFS3ERR_NOTSUPP` |
| `NFSPROC3_MKNOD` | 11 | `NFS3ERR_NOTSUPP` |
| `NFSPROC3_REMOVE` | 12 | Unlinks file. Normalizes name. Read-only → `NFS3ERR_ROFS`. Returns dir wcc. |
| `NFSPROC3_RMDIR` | 13 | Removes empty directory. Normalizes name. Read-only → `NFS3ERR_ROFS`. Forgets parent in `ParentIndex`. |
| `NFSPROC3_RENAME` | 14 | Atomic cross-directory rename via `DiskManager::rename_detailed`. Normalizes both names. Read-only → `NFS3ERR_ROFS`. Updates `ParentIndex` for moved directory. Handles overwrite of destination. |
| `NFSPROC3_LINK` | 15 | `NFS3ERR_NOTSUPP` (hard links not implemented) |
| `NFSPROC3_READDIR` | 16 | Cookie-based pagination. Returns `.`, `..` (cookies 1, 2) then sorted directory entries. Respects `maxcount` byte budget. Emits `cookieverf3` from `write_verf`. |
| `NFSPROC3_READDIRPLUS` | 17 | Like `READDIR` but includes `post_op_attr` and `post_op_fh` for each entry. Uses separate `dircount`/`maxcount` budgets. Records observed parent for subdirectories in `ParentIndex`. |
| `NFSPROC3_FSSTAT` | 18 | Reports total/free/available bytes and inode slots (`avail = 0` in read-only mode). |
| `NFSPROC3_FSINFO` | 19 | Advertises `rtmax`/`wtmax` = 1 MiB, `rtpref`/`wtpref` = 128 KiB, `dtpref` = 32 KiB, `maxfilesize` = 512 GiB, `FSF3_HOMOGENEOUS | FSF3_CANSETTIME`, `time_delta = 1 sec`. |
| `NFSPROC3_PATHCONF` | 20 | Reports `linkmax=1`, `name_max=255`, `no_trunc=true`, `chown_restricted=true`, `case_insensitive=false`, `case_preserving=true`. |
| `NFSPROC3_COMMIT` | 21 | Flushes via `DiskManager::flush`. Returns `writeverf3`. Read-only skips flush. |

### Read-Only Enforcement

Every mutating procedure (`SETATTR`, `WRITE`, `CREATE`, `MKDIR`, `REMOVE`, `RMDIR`, `RENAME`, `COMMIT` for flush) begins with:

```rust
if self.is_read_only() {
    w.write_u32(NFS3ERR_ROFS);
    // ... return wcc_data with identical pre/post
    return w.into_bytes();
}
```

`ACCESS` replies mask `MODIFY` | `EXTEND` | `DELETE` bits. `FSSTAT` reports `abytes = 0`, `afiles = 0`.

### macOS Finder Metadata Filtering

When `NfsMountOptions::filter_macos_metadata = true` (default), the following names are rejected with `NFS3ERR_NOENT` in `LOOKUP`, `CREATE`, `MKDIR`, `REMOVE`, `RMDIR`, `RENAME`:

- `._*` (any name starting with `._`)
- `.DS_Store`
- `.Spotlight-V100`
- `.Trashes`
- `.fseventsd`
- `.TemporaryItems`

This prevents metadata storms from macOS Finder/Spotlight. Implemented via `crate::fuse::is_macos_metadata_filename` (shared with FUSE engine).

### UTF-8 Normalization

All filename arguments in `LOOKUP`, `CREATE`, `MKDIR`, `REMOVE`, `RMDIR`, `RENAME` are passed through `crate::fuse::normalize_filename_nfc` before directory operations. This performs canonical composition for:

- Korean Hangul Jamo (L+V → LV, LV+T → LVT)
- Japanese Hiragana/Katakana dakuten (U+3099) and handakuten (U+309A)
- Latin/Cyrillic combining diacritics

ASCII and already-composed strings are zero-allocation fast paths (return `Cow::Borrowed`).

---

## Server Concurrency & Security Model

### Loopback-Only Binding

`OifsNfsServer::bind` creates a `TcpListener` on `("127.0.0.1", options.port)`. The port is `0` for OS-assigned ephemeral port (actual port retrieved via `local_addr()`). Never binds `0.0.0.0`.

### Multi-Connection Accept Loop

- Background accept thread (`oifs-nfs-<port>`) polls listener FD with 50 ms timeout
- Up to `MAX_CONCURRENT_NFS_CONNS = 256` simultaneous connections tracked via atomic counter
- Each accepted connection spawns a worker thread (`oifs-nfs-conn`) running `serve_tcp_connection`
- Per-connection 30-second I/O timeout (`NFS_CONN_IO_TIMEOUT`)
- `TCP_NODELAY` enabled; blocking I/O after accept
- Idle connection timeout defaults to 60 seconds (`NFS_CONN_IDLE_TIMEOUT`)

### Linux Peer UID Verification

On Linux, when `allow_other = false`, each incoming connection is verified against `/proc/net/tcp` to ensure the peer socket UID matches `options.uid` or is root (UID 0). States checked: `ESTABLISHED` (01), `FIN_WAIT1` (04), `FIN_WAIT2` (05). `LISTEN` (0A) and unmatched tuples fail closed. Helper `parse_proc_net_tcp_uid` extracts UID from matching loopback TCP row (local address `0100007F` = 127.0.0.1 little-endian).

### Authentication

- `AUTH_NONE`: Accepted when `allow_other = true` or `require_auth_sys = false`
- `AUTH_SYS`: Parses `stamp`, `machinename`, `uid`, `gid`, `gids[≤16]`. Caller UID checked via `is_nfs_uid_authorized(caller_uid, owner_uid, allow_other)` → `allow_other || caller_uid == owner_uid || caller_uid == 0`
- Invalid `AUTH_SYS` → `RPC_AUTH_BADCRED`
- `require_auth_sys = true` (set by `mount_and_serve_nfs`) forces `AUTH_SYS` for all non-NULL NFS procedures when `!allow_other`

**Note on peer isolation**: Linux verifies loopback socket ownership via `/proc/net/tcp`, whereas macOS loopback TCP lacks per-socket kernel UID queries and relies on `require_auth_sys = true` + single-mount atomic sealing (`seal_on_first_mount = true`) + CSPRNG handles; prefer `--backend fuse` or `--read-only` on untrusted multi-user macOS.

---

## CLI Integration (`src/bin/oifs.rs`)

### Mount Command

```bash
oifs mount <mountpoint> --backend auto|nfs|fuse --port <u16> [--read-only] [--foreground] [--allow-other]
```

### Backend Selection Logic

```rust
let resolved_backend = match backend.as_str() {
    "auto" => {
        #[cfg(target_os = "macos")] { "nfs" }
        #[cfg(not(target_os = "macos"))] { "fuse" }
    }
    "nfs" => "nfs",
    "fuse" => "fuse",
    ...
};
```

- **macOS `auto`**: Defaults to **NFSv3** (zero kext, works out of the box). `--backend fuse` opts into macFUSE.
- **Linux `auto`**: Defaults to **FUSE** (`/dev/fuse`). `--backend nfs` for unprivileged containers without `/dev/fuse`.

### NFS Mount Options Construction

```rust
let nfs_opts = NfsMountOptions {
    read_only: is_ro,
    port: *port,
    allow_other: *allow_other,
    ..NfsMountOptions::default()
};
// mount_and_serve_nfs enforces:
options.require_auth_sys = true;
options.seal_on_first_mount = true;
```

### `mount_os_nfs` (OS Native Mount Helper)

| OS | Command | Options |
|----|---------|---------|
| macOS | `mount_nfs` | `nolocks,vers=3,tcp,rsize=131072,wsize=131072,port=P,mountport=P` + `,rdonly` if read-only |
| Linux | `mount -t nfs` | `nolock,vers=3,proto=tcp,rsize=131072,wsize=131072,port=P,mountport=P` + `,ro` if read-only |

Both use `--` end-of-options and `./<mountpoint>` (via `safe_mountpoint_arg`) to prevent mountpoint injection. Binary paths resolved via `resolve_trusted_system_binary` (`/sbin/mount_nfs` on macOS; `/usr/bin/mount`, `/bin/mount`, `/sbin/mount` on Linux).

### Lifecycle

1. `OifsNfsServer::bind` → starts accept thread
2. `mount_os_nfs` → invokes OS mount command
3. `server.fs().seal_mount()` → closes `MNTPROC3_MNT`
4. Blocking loop polls `is_mounted(mountpoint)` every 100 ms; exits on external unmount or `shutdown` flag
5. `server.stop()` → joins accept/worker threads
6. `dm.flush()` if not read-only

---

## DiskManager Integration

`OifsNfsFs` holds `Arc<DiskManager>` and uses:

- **Read path**: `dm.read_allocated_inode(inode_id)`, `dm.read_at(inode_id, offset, buf)`
- **Write path**: `dm.write_data(inode_id, offset, data, compression_mode)`, `dm.truncate(inode_id, size)`, `dm.flush()`
- **Directory ops**: `dm.lookup`, `dm.create_or_open_regular_file`, `dm.create_directory`, `dm.unlink_file`, `dm.rmdir_empty`, `dm.rename_detailed`
- **Metadata**: `dm.superblock()`, `dm.analyze_fragmentation()`, `dm.count_allocated_inodes()`, `dm.is_inode_allocated(inode_id)`

All operations are stateless relative to the NFS connection—no per-file OS file descriptors are held.

### Read Sessions

`READDIR`/`READDIRPLUS` use `dm.begin_read()` to obtain a consistent `ReadSession` snapshot for directory listing. `ParentIndex` observations are recorded against the session's epoch.

---

## Formal Verification (Kani Proofs)

The crate includes Kani proof harnesses under `#[cfg(kani)]` in `src/nfs.rs`:

| Proof | Properties Verified |
|-------|---------------------|
| `kani_xdr_padding_and_bounds` | `xdr_padded_len` alignment, `XdrReader::read_opaque` bounds, position alignment |
| `kani_rpc_record_marking_framing` | `parse_record_marking_header` no panic, `RpcCallHeader::parse` panic-free |
| `kani_nfs_filehandle_roundtrip` | `NfsFileHandle` serialization bijection, 16-byte requirement |
| `kani_auth_sys_parsing_and_uid_gate` | `parse_auth_sys_uid_gid` panic-free, `is_nfs_uid_authorized` logic |

Run with `cargo kani --package oifs --lib nfs` (requires Kani toolchain).

---

## Related Pages

- [DiskManager and Persistence](../architecture/disk_manager_and_persistence.md)
- [FUSE Engine](../architecture/fuse_engine.md)
- [CLI Reference](../operations/cli_reference.md)
