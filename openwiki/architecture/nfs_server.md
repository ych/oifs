---
type: "Reference"
title: "NFSv3 Loopback Server"
description: "Pure-Rust local loopback NFSv3 server implementing ONC RPC v2/XDR, MOUNT v3 + NFS v3 procedures, zero-kext mounting, file handle encoding, and attribute caching."
tags: ["nfs", "rpc", "xdr", "mount", "loopback", "network-filesystem"]
verified:
  - by: openwiki/0.9.0
    at: 2026-12-22T15:22:16.334Z
sources:
  - id: openwiki-source-c4c0d1a8305275c15968c047
    resource: repo://src/bin/oifs.rs
  - id: openwiki-source-3631336be3d6ebf7c8d4dd97
    resource: repo://src/nfs.rs
generated: { by: "openwiki/0.9.0", at: "2026-12-22T15:22:16.334Z" }
---

# NFS v3 Loopback Server

OIFS embeds a pure-Rust, stateless NFSv3 server (`src/nfs.rs`) that enables **zero-dependency, kext-free, reboot-free native OS mounting** on macOS (via the built-in `mount_nfs` client) and on Linux (via `mount -t nfs`). Both **MOUNT v3** (program `100005`, version `3`) and **NFS v3** (program `100003`, version `3`) are multiplexed over a single loopback TCP listener (`127.0.0.1:<port>`) without any `rpcbind`/`portmap` daemon.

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
- **Hard caps**: `NFS_MAX_FRAME_LEN = 2 MiB` per reassembled RPC record; `NFS_MAX_IO_SIZE = 1 MiB` per READ/WRITE
- **Malformed input handling**: Returns `None`/`GARBAGE_ARGS` instead of panicking

```rust
// Example: bounded opaque read with alignment
pub fn read_opaque(&mut self, max_len: usize) -> Option<&'a [u8]> {
    let len = self.read_u32()? as usize;
    if len > max_len { return None; }
    ...
}
```

### ONC RPC v2 TCP Record Marking (RFC 5531)

- 4-byte big-endian fragment header (`bit 31 = last_fragment`, `bits 0..30 = fragment_length`)
- Reassembles multi-fragment RPC messages up to `NFS_MAX_FRAME_LEN`
- Parses `CALL` (`xid`, `rpcvers=2`, `prog`, `vers`, `proc`, `cred`, `verf`) and encodes `REPLY` (`MSG_ACCEPTED` / `MSG_DENIED`)
- Accepts `AUTH_NONE` and `AUTH_SYS` (extracting `uid`/`gid` for access control)

### Authentication & Authorization

- `AUTH_NONE`: Anonymous (allowed by default for MOUNT, restricted for NFS when `require_auth_sys=true`)
- `AUTH_SYS`: Unix UID/GID credentials parsed via `parse_auth_sys_uid_gid`
- Linux: Loopback peer UID verified against `/proc/net/tcp` socket ownership (states `01` ESTABLISHED, `04` FIN_WAIT1, `05` FIN_WAIT2)
- macOS: No per-socket kernel UID query; relies on `require_auth_sys=true` + atomic mount sealing + CSPRNG handles

---

## File Handle Encoding

```rust
pub struct NfsFileHandle {
    pub fs_generation: u64,  // little-endian bytes 0..7
    pub inode_id: u64,       // little-endian bytes 8..15
}
```

- **16 bytes total**, no variable-length fields
- `fs_generation`: CSPRNG per mount session (prevents stale handle collisions across remounts)
- `inode_id`: OIFS inode identifier (`0` = root directory)
- Returns `NFS3ERR_STALE` if generation mismatch or inode not allocated
- Root handle: `inode_id = 0`

---

## MOUNT v3 (Program 100005, Version 3)

| Procedure | Number | Behavior |
|-----------|--------|----------|
| `MNTPROC3_NULL` | 0 | Health check, returns success |
| `MNTPROC3_MNT` | 1 | Validates path (`/` or `/oifs`), returns `MNT3_OK` + root file handle + supported auth flavors (`AUTH_NONE`, `AUTH_SYS`) |
| `MNTPROC3_DUMP` | 2 | Returns empty mountlist |
| `MNTPROC3_UMNT` | 3 | Acknowledges unmount of specific path |
| `MNTPROC3_UMNTALL` | 4 | Acknowledges unmount all |
| `MNTPROC3_EXPORT` | 5 | Advertises `/` export; returns empty after `seal_mount()` |

### Mount Sealing

```rust
// Called after OS kernel mount completes
pub fn seal_mount(&self) {
    self.mount_sealed.store(true, Ordering::Release);
}
```

- `seal_on_first_mount` option: atomically seals on first successful `MNT`
- After sealing, `MNT` returns `MNT3ERR_ACCES`, `EXPORT` returns empty list
- Prevents unrelated local processes from minting root handles post-bind

---

## NFS v3 (Program 100003, Version 3)

### Implemented Procedures

| Procedure | Number | Key Behavior |
|-----------|--------|--------------|
| `NFSPROC3_NULL` | 0 | No-op |
| `NFSPROC3_GETATTR` | 1 | Returns `fattr3` (type, mode, nlink, uid, gid, size, used, fsid, fileid, atime/mtime/ctime) |
| `NFSPROC3_SETATTR` | 2 | Supports `size` (truncate), `mode`/`mtime`/`atime` updates; `NFS3ERR_ROFS` in read-only |
| `NFSPROC3_LOOKUP` | 3 | UTF-8 NFD→NFC normalization, macOS Finder metadata filtering (`._*`, `.DS_Store`), returns handle + post-op attrs |
| `NFSPROC3_ACCESS` | 4 | Returns allowed bits (`READ`/`LOOKUP`/`MODIFY`/`EXTEND`/`DELETE`/`EXECUTE`); masks write bits in read-only |
| `NFSPROC3_READ` | 6 | Serves via `DiskManager::read_at` with `eof` flag; capped at `NFS_MAX_IO_SIZE` |
| `NFSPROC3_WRITE` | 7 | Writes at offset; handles `UNSTABLE`/`DATA_SYNC`/`FILE_SYNC`; returns session `writeverf3` (8 bytes) |
| `NFSPROC3_CREATE` | 8 | `UNCHECKED`/`GUARDED`/`EXCLUSIVE` modes; creates regular file |
| `NFSPROC3_MKDIR` | 9 | Creates subdirectory, records authoritative parent |
| `NFSPROC3_REMOVE` | 12 | Unlinks file |
| `NFSPROC3_RMDIR` | 13 | Removes empty directory, forgets authoritative parent |
| `NFSPROC3_RENAME` | 14 | Atomic rename with WAL support; cross-directory; updates `ParentIndex` |
| `NFSPROC3_READDIR` | 16 | Cookie-based pagination, `dircount`/`maxcount` byte budgets, returns `cookieverf3` |
| `NFSPROC3_READDIRPLUS` | 17 | `READDIR` + `fattr3` + file handle per entry; observes parent for directories |
| `NFSPROC3_FSSTAT` | 18 | Total/free/available bytes and inode slots (`avail = 0` in read-only) |
| `NFSPROC3_FSINFO` | 19 | `rtmax`/`wtmax` = 1 MiB, `rtpref`/`wtpref` = 128 KiB, `dtpref` = 32 KiB, `maxfilesize` = 512 GiB, `FSF3_HOMOGENEOUS \| FSF3_CANSETTIME` |
| `NFSPROC3_PATHCONF` | 20 | `linkmax=1`, `name_max=255`, `no_trunc=true`, `chown_restricted=true`, `case_insensitive=false`, `case_preserving=true` |
| `NFSPROC3_COMMIT` | 21 | Flushes via `DiskManager::flush`, returns `writeverf3` |

### Unsupported Procedures (return `NFS3ERR_NOTSUPP`)

`READLINK`, `SYMLINK`, `MKNOD`, `LINK`

### Attribute Mapping (`fattr3`)

```rust
fn write_fattr3(&self, w: &mut XdrWriter, inode_id: u64, inode: &Inode) {
    // File type: NF3REG (1) or NF3DIR (2)
    // Mode: read-only → 0o444/0o555, read-write → 0o644/0o755
    // nlink: 1 (file) or 2 (dir)
    // uid/gid: from NfsMountOptions
    // size: logical_file_size (uncompressed for regular files, BLOCK_SIZE for dirs)
    // used: compressed size rounded to block boundary
    // fsid: fs_generation | 1 (non-zero constant per mount)
    // fileid: inode_id + 1 (>= 1, root = 1)
    // atime/mtime/ctime: from inode timestamps (seconds + 0 nsec)
}
```

---

## Attribute Caching & Directory Snapshots

The server uses two caches to accelerate attribute and directory operations:

### `DirSnapshotCache` (from `src/fuse.rs`)

- Caches sorted directory entries (`SortedDirEntries`) per inode
- Keyed by inode ID, invalidated on directory mutations
- Used by both `READDIR` and `READDIRPLUS` for consistent ordering

### `ParentIndex` (from `src/directory.rs`)

- Tracks authoritative parent for each directory inode
- `record_authoritative(child, parent)` on `MKDIR`/`RENAME` into directory
- `forget_authoritative(child)` on `RMDIR`/`RENAME` out of directory
- `parent_of(inode_id)` returns authoritative parent or falls back to `0`
- Epoch-based observation recording during `LOOKUP`/`READDIRPLUS` for directories

---

## Read/Write Data Path

### READ (Procedure 6)

```rust
// decode handle → verify inode → read_allocated_at_append
// Caps count to NFS_MAX_IO_SIZE (1 MiB)
// Returns: status, post_op_attr, count, eof, opaque data (4-byte padded)
```

- Uses `DiskManager::read_allocated_at_append` with extent coalescing
- `eof = true` when `offset + count >= logical_file_size`

### WRITE (Procedure 7)

```rust
// decode handle → verify not read-only/directory → write_data
// stable_how: UNSTABLE (0) / DATA_SYNC (1) / FILE_SYNC (2)
// On DATA_SYNC/FILE_SYNC: calls DiskManager::flush()
// Returns: status, wcc_data, count, committed, writeverf3
```

- `writeverf3`: 8-byte mount-session verifier (`fs_generation` as big-endian)
- Compression mode from `NfsMountOptions.compression_mode`

---

## Concurrency & Security Model

- **Loopback-only binding**: Strictly `127.0.0.1:0` (never `0.0.0.0`)
- **Multi-connection**: Up to `MAX_CONCURRENT_NFS_CONNS = 256` simultaneous TCP connections
- **Per-connection worker threads** sharing `Arc<OifsNfsFs>`
- **Idle timeout**: `NFS_CONN_IDLE_TIMEOUT = 60s` (configurable via `NfsMountOptions.idle_timeout`)
- **Read-only enforcement**: Every mutating procedure checks `is_read_only()` → `NFS3ERR_ROFS`
- **Linux peer verification**: `/proc/net/tcp` socket UID matching (fail-closed)
- **macOS**: `require_auth_sys=true` + `seal_on_first_mount=true` by default

---

## CLI Integration (`src/bin/oifs.rs`)

```bash
oifs mount <mountpoint> --backend <auto|nfs|fuse> --port <u16>
```

| Platform | `auto` Default | Fallback |
|----------|----------------|----------|
| macOS | **NFSv3** (zero kext) | `--backend fuse` (macFUSE) |
| Linux | **FUSE** (`/dev/fuse`) | `--backend nfs` (unprivileged containers) |

- `--read-only` forces `NFS3ERR_ROFS` on all mutations
- Graceful shutdown: `SIGINT`/`SIGTERM` → unmount → stop listener → `DiskManager::flush()`

---

## Formal Verification (Kani Proofs)

The server includes **Kani model-checking proofs** for critical wire-codec paths:

| Proof | Property Verified |
|-------|-------------------|
| `kani_xdr_padding_and_bounds` | `xdr_padded_len` aligns to 4 bytes without overflow; `XdrReader::read_opaque` bounds checks never panic |
| `kani_rpc_record_marking_framing` | `parse_record_marking_header` and `RpcCallHeader::parse` are panic-free for arbitrary input |
| `kani_nfs_filehandle_roundtrip` | `NfsFileHandle` serialization is a lossless bijection; rejects non-16-byte slices |
| `kani_auth_sys_parsing_and_uid_gate` | `parse_auth_sys_uid_gid` panic-free; `is_nfs_uid_authorized` enforces owner-only gating |

Run with: `cargo kani -p oifs --harness kani_xdr_padding_and_bounds` (requires `kani` toolchain)

---

## Configuration Reference

```rust
pub struct NfsMountOptions {
    pub read_only: bool,                    // NFS3ERR_ROFS on mutations
    pub port: u16,                          // 0 = OS-assigned ephemeral
    pub compression_mode: CompressionMode,  // WRITE compression policy
    pub filter_macos_metadata: bool,        // Reject ._*, .DS_Store → NFS3ERR_NOENT
    pub uid: u32,                           // Effective UID in fattr3
    pub gid: u32,                           // Effective GID in fattr3
    pub allow_other: bool,                  // Permit non-owner UIDs
    pub require_auth_sys: bool,             // Require AUTH_SYS (default: true)
    pub idle_timeout: Duration,             // Default 60s
    pub seal_on_first_mount: bool,          // Auto-seal after first MNT (default: false)
}
```

---

## Related Pages

- [Async I/O & Engines](../architecture/async_io_and_engines.md) — `DiskManager` read/write backends used by NFS
- [FUSE Engine](../architecture/fuse_engine.md) — Alternative mounting backend with shared VFS helpers
- [MCP Server](../architecture/mcp_server.md) — External tool integration
