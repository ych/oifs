---
type: "Reference"
title: "NFSv3 Server"
description: "Pure-Rust local loopback NFSv3 server implementing ONC RPC v2, XDR, MOUNT v3, and NFS v3 procedures for zero-kext mounting on macOS and unprivileged Linux."
tags: ["nfs", "rpc", "xdr", "mount", "loopback", "network-filesystem"]
verified:
  - by: openwiki/0.9.0
    at: 2026-12-15T15:14:14.331Z
sources:
  - id: openwiki-source-c4c0d1a8305275c15968c047
    resource: repo://src/bin/oifs.rs
  - id: openwiki-source-3631336be3d6ebf7c8d4dd97
    resource: repo://src/nfs.rs
generated: { by: "openwiki/0.9.0", at: "2026-12-15T15:14:14.331Z" }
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
- **Hard caps**: `NFS_MAX_FRAME_LEN = 2 MiB` per reassembled RPC record; `NFS_MAX_IO_SIZE = 1 MiB` per READ/WRITE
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

TCP streaming uses a 4-byte fragment header per record:

```text
+-----------------+-----------------+-----------------+-----------------+
| is_last (bit 31)|    fragment length (31 bits)               |
+-----------------+-----------------+-----------------+-----------------+
```

- **Reassembly**: `read_rpc_record()` loops until `is_last=1`, enforcing `NFS_MAX_FRAME_LEN` and `MAX_RPC_FRAGMENTS=64`.
- **Vectored writes**: `write_rpc_record()` emits the 4-byte record marker + payload via `write_vectored()` for single-segment TCP delivery under `TCP_NODELAY`.

### CALL Header Parsing

```rust
struct RpcCallHeader {
    xid: u32,
    rpcvers: u32,        // must be 2
    prog: u32,           // 100003 (NFS) or 100005 (MOUNT)
    vers: u32,           // must be 3
    proc_num: u32,       // procedure number
    cred_flavor: u32,    // 0=AUTH_NONE, 1=AUTH_SYS
    cred_uid: Option<u32>,
    cred_gid: Option<u32>,
}
```

- `AUTH_SYS` body parsed for `(uid, gid)` when `cred_flavor == 1`.
- Unknown programs → `PROG_UNAVAIL`; version mismatch → `PROG_MISMATCH`; malformed → `GARBAGE_ARGS`.

---

## Stateless 16-Byte File Handles

```
+-------------------+-------------------+
| fs_generation (u64 LE)            |  bytes 0..7
+-------------------+-------------------+
| inode_id (u64 LE)                 |  bytes 8..15
+-------------------+-------------------+
```

- `fs_generation`: CSPRNG-generated per server session (`generate_session_generation()`). Zero is reserved; if RNG yields zero it becomes `1`.
- `inode_id`: Direct mapping to OIFS inode number (root = 0).
- **Validation**: `decode_handle()` verifies `fs_generation` matches and `inode_id` is currently allocated via `DiskManager::is_inode_allocated()`.
- **Staleness**: Returns `NFS3ERR_STALE` if generation mismatches or inode freed.

---

## MOUNT v3 (Program 100005, Version 3)

| Procedure | Code | Behavior |
|-----------|------|----------|
| `MNTPROC3_NULL` | 0 | No-op success |
| `MNTPROC3_MNT` | 1 | Mount request; validates path = `"/"` or `"/oifs"`; returns root handle + auth flavors |
| `MNTPROC3_DUMP` | 2 | Returns empty mountlist |
| `MNTPROC3_UMNT` | 3 | No-op success (consumes path) |
| `MNTPROC3_UMNTALL` | 4 | No-op success |
| `MNTPROC3_EXPORT` | 5 | Returns single export entry `"/"` if not sealed; empty if sealed |

### MNTPROC3_MNT Success Reply

```
status = MNT3_OK (0)
root_fh = 16-byte handle for inode 0
auth_flavors = [AUTH_NONE (0), AUTH_SYS (1)]  // when !require_auth_sys || allow_other
auth_flavors = [AUTH_SYS (1)]                  // when require_auth_sys && !allow_other
```

- **Mount sealing**: `seal_on_first_mount=true` atomically closes `MNTPROC3_MNT` after first success; `seal_mount()` can be called explicitly after OS kernel mount completes.
- **Authorization**: `AUTH_SYS` UID checked against `options.uid` (owner) and root (0) unless `allow_other=true`.

---

## NFS v3 (Program 100003, Version 3)

All 22 NFSv3 procedure numbers (0–21) have dispatch handlers. Fully implemented procedures return success or standard NFSv3 errors. The following four procedures exist in the protocol but return `NFS3ERR_NOTSUPP` (10004) because OIFS does not support symlinks, special files, or hard links:

| Procedure | Code | Status |
|-----------|------|--------|
| `NFSPROC3_NULL` | 0 | Implemented |
| `NFSPROC3_GETATTR` | 1 | Implemented |
| `NFSPROC3_SETATTR` | 2 | Implemented |
| `NFSPROC3_LOOKUP` | 3 | Implemented |
| `NFSPROC3_ACCESS` | 4 | Implemented |
| `NFSPROC3_READLINK` | 5 | **NOTSUPP** |
| `NFSPROC3_READ` | 6 | Implemented |
| `NFSPROC3_WRITE` | 7 | Implemented |
| `NFSPROC3_CREATE` | 8 | Implemented |
| `NFSPROC3_MKDIR` | 9 | Implemented |
| `NFSPROC3_SYMLINK` | 10 | **NOTSUPP** |
| `NFSPROC3_MKNOD` | 11 | **NOTSUPP** |
| `NFSPROC3_REMOVE` | 12 | Implemented |
| `NFSPROC3_RMDIR` | 13 | Implemented |
| `NFSPROC3_RENAME` | 14 | Implemented |
| `NFSPROC3_LINK` | 15 | **NOTSUPP** |
| `NFSPROC3_READDIR` | 16 | Implemented |
| `NFSPROC3_READDIRPLUS` | 17 | Implemented |
| `NFSPROC3_FSSTAT` | 18 | Implemented |
| `NFSPROC3_FSINFO` | 19 | Implemented |
| `NFSPROC3_PATHCONF` | 20 | Implemented |
| `NFSPROC3_COMMIT` | 21 | Implemented |

### Procedure Details

#### GETATTR (1)
- Decodes handle → reads inode → writes `fattr3` (type, mode, nlink, uid/gid, size, used, fsid, fileid, timestamps).
- Directories report `mode=0o555` (read-only) or `0o755`, size = 4 KiB block.
- Files report logical (plaintext) size; `used` = compressed size rounded to block boundary.

#### SETATTR (2)
- Supports `size` (truncate) via `sattr3`; ignores mode/uid/gid/atime/mtime changes.
- **Read-only**: returns `NFS3ERR_ROFS` with WCC data.
- Returns pre/post attributes via `write_wcc_data()`.

#### LOOKUP (3)
- Resolves name in directory; handles `"."` and `".."` specially (parent via `ParentIndex`).
- UTF-8 NFC normalization; rejects names > `DirectoryEntry::MAX_FILENAME_LEN`.
- macOS metadata filter: `._*`, `.DS_Store`, `.Spotlight-V100` → `NFS3ERR_NOENT` when `filter_macos_metadata=true`.

#### ACCESS (4)
- Computes allowed bits from inode type: directories get all bits; files get `READ|MODIFY|EXTEND|EXECUTE`.
- **Read-only**: masks out `MODIFY|EXTEND|DELETE`.
- Returns `requested & allowed` in `access3resok`.

#### READ (6)
- Bounds `count` to `NFS_MAX_IO_SIZE (1 MiB)`.
- Streaming via `DiskManager::read_allocated_at_append()` with callback writing reply header + opaque data.
- `eof` set when `offset + bytes_read >= logical_file_size`.
- Padding: 0–3 zero bytes after payload for 4-byte alignment.

#### WRITE (7)
- Reads opaque data payload; bounds to `NFS_MAX_IO_SIZE`.
- **Read-only**: `NFS3ERR_ROFS`.
- Writes via `DiskManager::write_data()` with configured `compression_mode`.
- `stable` handling: `DATA_SYNC`/`FILE_SYNC` → `dm.flush()` → `committed=FILE_SYNC`; else `UNSTABLE`.
- Returns `count`, `committed`, and `write_verf` (server `fs_generation` as BE bytes).

#### CREATE (8)
- Modes: `UNCHECKED` (open/create), `GUARDED` (fail if exists), `EXCLUSIVE` (verifier + fail if exists).
- Parses optional `sattr3` for size (pre-allocation).
- Returns new file handle + attributes + parent directory WCC.

#### MKDIR (9)
- Parses `sattr3` (ignored except size=0).
- Records authoritative parent in `ParentIndex` on success.
- Returns new dir handle + attributes + parent WCC.

#### REMOVE (12) / RMDIR (13)
- `REMOVE`: `unlink_file()`; `RMDIR`: `rmdir_empty()` (fails if not empty).
- Both return parent directory WCC pre/post.
- **Read-only**: `NFS3ERR_ROFS`.

#### RENAME (14)
- Cross-directory rename supported via `DiskManager::rename_detailed()`.
- `ParentIndex` updated for moved directories; overwritten directories forgotten.
- Returns both source and target directory WCC pre/post.

#### READDIR (16) / READDIRPLUS (17)
- Cookie-based pagination: cookies 1=`"."`, 2=`".."`, 3+=directory entries (sorted).
- `cookieverf3` = `write_verf` (server `fs_generation`).
- `READDIRPLUS` includes `post_op_attr` + `post_op_fh` per entry; respects `dircount`/`maxcount`.
- EOF flag when all entries emitted within size limits.

#### FSSTAT (18)
- Returns total/free/available blocks & files from superblock + fragmentation analysis.
- Read-only mounts report 0 available space/files.

#### FSINFO (19)
- Preferred/max transfer sizes: `rtmax/wtmax=1 MiB`, `rtpref/wtpref=128 KiB`, `dtpref=32 KiB`.
- `maxfilesize=512 GiB`, `time_delta=1 sec`, properties `HOMOGENEOUS|CANSETTIME`.

#### PATHCONF (20)
- `linkmax=1`, `name_max=255`, `no_trunc=true`, `chown_restricted=true`, `case_insensitive=false`, `case_preserving=true`.

#### COMMIT (21)
- Forces `dm.flush()` when not read-only; returns `write_verf`.

---

## Read-Only Enforcement

All mutating procedures check `is_read_only()` **before** any disk operation and return `NFS3ERR_ROFS` (30) with appropriate WCC/pre/post attributes:

| Procedure | Read-Only Response |
|-----------|-------------------|
| `SETATTR` | `NFS3ERR_ROFS` + WCC (pre=post) |
| `WRITE` | `NFS3ERR_ROFS` + WCC (pre=post) |
| `CREATE` | `NFS3ERR_ROFS` + parent WCC (pre=post) |
| `MKDIR` | `NFS3ERR_ROFS` + parent WCC (pre=post) |
| `REMOVE` | `NFS3ERR_ROFS` + parent WCC (pre=post) |
| `RMDIR` | `NFS3ERR_ROFS` + parent WCC (pre=post) |
| `RENAME` | `NFS3ERR_ROFS` + both dirs WCC (pre=post) |

`ACCESS` masks out `MODIFY|EXTEND|DELETE` bits in the allowed mask when read-only.

---

## CLI Integration (`src/bin/oifs.rs`)

### Backend Selection

```rust
#[arg(long, default_value = "auto")]
backend: String,
```

| `--backend` value | macOS | Linux |
|-------------------|-------|-------|
| `auto` (default) | `nfs` | `fuse` |
| `nfs` | `nfs` | `nfs` |
| `fuse` | `fuse` | `fuse` |

### NFS Mount Options

```rust
let nfs_opts = NfsMountOptions {
    read_only: is_ro,
    port: *port,              // 0 = OS-assigned ephemeral
    allow_other: *allow_other,
    // ... other defaults from NfsMountOptions::default()
};
```

- `require_auth_sys = true` (enforced in `mount_and_serve_nfs`).
- `seal_on_first_mount = true` (enforced in `mount_and_serve_nfs`).
- After OS mount succeeds, `fs.seal_mount()` called to close `MNTPROC3_MNT`.

### mount_os_nfs()

| OS | Binary | Key Options |
|----|--------|-------------|
| macOS | `/sbin/mount_nfs` | `nolocks,vers=3,tcp,rsize=131072,wsize=131072,port=P,mountport=P[,rdonly]` |
| Linux | `/usr/bin/mount` / `/bin/mount` / `/sbin/mount` | `nolock,vers=3,proto=tcp,rsize=131072,wsize=131072,port=P,mountport=P[,ro]` |

- Uses `--` end-of-options + `safe_mountpoint_arg()` to prevent argument injection.
- Both MOUNT and NFS programs use the **same loopback port** (`port` = `mountport`).

### Peer Isolation

| Platform | Mechanism |
|----------|-----------|
| **Linux** | `/proc/net/tcp` lookup verifies loopback socket UID matches owner UID (or root). Disabled when `allow_other=true`. |
| **macOS** | No per-socket kernel UID query; relies on `require_auth_sys=true` + `seal_on_first_mount=true` + CSPRNG handles. For untrusted multi-user macOS, prefer `--backend fuse` or `--read-only`. |

---

## Error Mapping

`disk_error_to_nfs3()` translates `DiskManagerError` → NFSv3 status:

| DiskManagerError | NFSv3 Status |
|------------------|--------------|
| `ReadOnly` | `NFS3ERR_ROFS (30)` |
| `StaleMasterEpoch` | `NFS3ERR_STALE (70)` |
| `IncompatibleFeatures` | `NFS3ERR_NOTSUPP (10004)` |
| `Allocator` | `NFS3ERR_NOSPC (28)` |
| `PasswordRequired` / `DecryptionFailed` / encryption errors | `NFS3ERR_ACCES (13)` |
| `Io(NotFound)` | `NFS3ERR_NOENT (2)` |
| `Io(AlreadyExists)` | `NFS3ERR_EXIST (17)` |
| `Io(PermissionDenied)` | `NFS3ERR_ACCES (13)` |
| `Io(InvalidInput)` with "Is a directory" | `NFS3ERR_ISDIR (21)` |
| `Io(InvalidInput)` with "Not a directory" | `NFS3ERR_NOTDIR (20)` |
| `Io(InvalidInput)` with "not empty" | `NFS3ERR_NOTEMPTY (66)` |
| `Io(InvalidInput)` with "too long" | `NFS3ERR_NAMETOOLONG (63)` |
| Other `Io` | `NFS3ERR_IO (5)` |

---

## Formal Verification (Kani)

The module includes Kani proof harnesses for critical wire-format logic:

```rust
#[cfg(kani)]
mod kani_proofs {
    // xdr_padded_len alignment + overflow safety
    #[kani::proof] fn kani_xdr_padding_and_bounds() { ... }

    // ONC RPC record marking + RpcCallHeader::parse panic-free
    #[kani::proof] fn kani_rpc_record_marking_framing() { ... }

    // NfsFileHandle round-trip + rejection of non-16-byte slices
    #[kani::proof] fn kani_nfs_filehandle_roundtrip() { ... }

    // parse_auth_sys_uid_gid panic-free; is_nfs_uid_authorized logic
    #[kani::proof] fn kani_auth_sys_parsing_and_uid_gate() { ... }
}
```

These prove:
- 4-byte XDR padding never overflows and aligns correctly.
- Record marking header parsing and CALL header parsing are panic-free for arbitrary bytes.
- File handle serialization is a lossless bijection; non-16-byte slices rejected.
- `AUTH_SYS` parsing and UID authorization gate are correct.

---

## Related Pages

- [Disk Manager & Persistence](../architecture/disk_manager_and_persistence.md)
- [FUSE Engine](../architecture/fuse_engine.md)
- [Basic Operations](../workflows/basic_operations.md)
