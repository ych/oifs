---
type: architecture
title: FUSE Engine
description: Pure-Rust FUSE kernel protocol engine implementing ABI v7.28 with cross-platform mount runners (Linux fuse3 and macOS macFUSE/FUSE-T), request/response handling, attribute caching, and mount options.
tags: [fuse, abi, kernel-protocol, mount, linux, macos, scm_rights, read-only, normalization, metadata-storm]
verified:
  - by: openwiki/0.9.0
    at: 2026-12-22T15:22:16.334Z
sources:
  - id: openwiki-source-062270e1dcd4de6ec5011c98
    resource: repo://src/fuse.rs
generated: { by: "openwiki/0.9.0", at: "2026-12-22T15:22:16.334Z" }
---

# FUSE Kernel Protocol Engine

The OIFS FUSE engine is a **pure-Rust implementation of the FUSE kernel ABI v7.28** (major 7, minor 28) with zero external C dependencies. It provides a complete wire parser, frame dispatcher, stateful open-handle table, and cross-platform kernel mount runners for Linux and macOS. The engine multiplexes any number of open FUSE file handles over the single underlying OIFS image file descriptor owned by the `DiskManager`.

## Key Properties

- **Endianness-portable**: Every wire structure uses explicit little-endian `to_le_bytes` / `from_le_bytes` serialization.
- **Dual ABI support**: Simultaneously supports standard Linux 88-byte `FuseAttr` and macOS/Darwin 104-byte `FuseAttr` (with `crtime`, `crtimensec`, `flags`), plus both Linux 8-byte and macOS 16-byte xattr request headers.
- **Single-FD container**: The `FuseHandleTable` multiplexes thousands of FUSE `fh` values over one `.img` OS file descriptor.
- **Strict read-only enforcement**: When mounted read-only (via `DiskManager::is_read_only()` or `FuseMountOptions::read_only`), **every mutating operation returns `-EROFS` with zero disk writes**.
- **Panic-free frame dispatch**: `OifsFuseState::dispatch_frame_for_platform` validates every header and payload boundary and never panics on truncated or malformed input.
- **UTF-8 NFD→NFC normalization**: Transparently normalizes macOS APFS/Finder filenames from NFD to NFC for Linux-compatible directory indices.
- **macOS Finder metadata storm protection**: Fast-rejects `.DS_Store`, `._*`, `.Spotlight-V100`, `.Trashes`, `.fseventsd`, `.TemporaryItems` with `-ENOENT` to prevent metadata churn.

```mermaid
flowchart TD
    subgraph Kernel ["Kernel FUSE Channel"]
        VFS["VFS Layer"]
        Dev["/dev/fuse (Linux) / /dev/macfuseN (macOS)"]
    end
    subgraph Userspace ["OIFS Userspace"]
        Mount["mount(2) / fusermount3 / mount_macfuse"]
        FD["FUSE FD (SCM_RIGHTS)"]
        Session["OifsFuseState / OifsFuseFs"]
        Disk["DiskManager (single .img FD)"]
    end

    VFS --> Dev
    Dev --> Mount
    Mount --> FD
    FD --> Session
    Session --> Disk
```

## FUSE ABI Constants

The engine targets **FUSE kernel protocol version 7.28** with the following wire sizes:

| Structure | Linux ABI Size | macOS ABI Size |
|-----------|----------------|----------------|
| `FuseInHeader` | 40 B | 40 B |
| `FuseOutHeader` | 16 B | 16 B |
| `FuseAttr` | 88 B | 104 B |
| `FuseEntryOut` | 128 B | 144 B |
| `FuseAttrOut` | 104 B | 120 B |
| `FuseSetAttrIn` | 88 B | 128 B (extended) |
| `FuseInitIn` | 16 B | 16 B |
| `FuseInitOut` | 64 B (ABI v7.28) | 64 B |
| `fuse_setxattr_in` / `fuse_getxattr_in` | 8 B | 16 B (adds `position`) |
| `fuse_dirent` header | 24 B | 24 B |

```rust
pub const FUSE_KERNEL_VERSION: u32 = 7;
pub const FUSE_KERNEL_MINOR_VERSION: u32 = 28;
pub const FUSE_ROOT_ID: u64 = 1;
```

The platform-dependent layout is selected via `FuseAbiPlatform`:

```rust
pub enum FuseAbiPlatform {
    Linux,   // 88-byte FuseAttr, 128-byte FuseEntryOut, 104-byte FuseAttrOut
    MacOs,   // 104-byte FuseAttr, 144-byte FuseEntryOut, 120-byte FuseAttrOut
}
```

## Frame Parser & Dispatcher

### Request/Response Headers

`FuseInHeader` (40 bytes) and `FuseOutHeader` (16 bytes) are parsed with explicit bounds checking:

```rust
let Some(hdr) = FuseInHeader::parse(request) else {
    return FuseOutHeader::error_frame(unique, -libc::EINVAL);
};
let payload = &request[FUSE_IN_HEADER_SIZE..];
```

The dispatcher validates:
- `buf.len() >= 40`
- `header.len as usize == buf.len()`
- Opcode is supported (`FuseOpcode::from_u32`)
- Payload length matches declared sizes for each opcode

### Dispatch Loop

`OifsFuseState::dispatch_frame_for_platform` matches on `FuseOpcode` and routes to typed handlers. The function:
1. Parses `FuseInHeader` with full frame-length validation
2. Validates opcode is in the supported set
3. For each opcode, parses the exact expected payload structure
4. Calls the corresponding VFS method (e.g., `lookup`, `getattr`, `read`, `write`)
5. Serializes the response using the selected `FuseAbiPlatform` wire sizes
6. Returns empty `Vec<u8>` for one-way notifications (`FUSE_FORGET`, `FUSE_BATCH_FORGET`)

The dispatcher never panics: malformed frames yield `-EINVAL`, unsupported opcodes yield `-ENOSYS`.

```mermaid
sequenceDiagram
    participant Kernel
    participant Dispatcher
    participant VFS
    participant Disk

    Kernel->>Dispatcher: FUSE request frame (header + payload)
    Dispatcher->>Dispatcher: Validate header.len == buf.len()
    Dispatcher->>Dispatcher: Parse opcode (FuseOpcode::from_u32)
    alt FUSE_INIT
        Dispatcher->>Dispatcher: negotiate_max_write()
        Dispatcher-->>Kernel: FuseInitOut (negotiated caps)
    else FUSE_LOOKUP
        Dispatcher->>VFS: lookup(parent, name)
        VFS->>Disk: lookup(parent_inode, name)
        Disk-->>VFS: child_inode_id
        VFS->>Disk: read_allocated_inode(child_inode_id)
        VFS-->>Dispatcher: FuseEntryOut
        Dispatcher-->>Kernel: Response frame
    else FUSE_READ
        Dispatcher->>VFS: read(inode_id, offset, size)
        VFS->>Disk: read_allocated_at_append(...)
        VFS-->>Dispatcher: payload bytes
        Dispatcher-->>Kernel: Response frame (header + data)
    end
```

## Inode Lookup Caching & Handle Table

### Bijective NodeID ↔ Inode ID Mapping

OIFS inode IDs are 0-based (`0` = root). FUSE node IDs are 1-based (`1` = `FUSE_ROOT_ID`). The engine provides bijective mappings:

```rust
pub const fn inode_to_nodeid(inode_id: u64) -> Option<u64> {
    inode_id.checked_add(1)
}

pub const fn nodeid_to_inode(nodeid: u64) -> Option<u64> {
    if nodeid == 0 { None } else { Some(nodeid - 1) }
}
```

### FuseHandleTable — Lock-Free Open Handle Multiplexing

`FuseHandleTable` maps FUSE `fh: u64` → `FuseFileHandle { inode_id, flags, is_dir }`. It uses a **lock-free SeqLock fast-path** for the hot `get(fh)` lookup:

- **Fast slots**: 256 `SeqLockFuseHandleSlot` entries indexed by `fh & 255`
- **SeqLock per slot**: Even `seq` = stable, odd `seq` = in-progress write
- **Fallback**: `RwLock<FxHashMap<u64, FuseFileHandle>>` for mutations and cold lookups
- **Invalidation**: `invalidate_inode(inode_id)` removes all handles for a deleted/renamed inode
- **Limit**: Configurable `max_open_handles` (default 65,536), returns `-EMFILE` when exhausted

```mermaid
flowchart LR
    subgraph FuseHandleTable
        FastSlots[256 SeqLock Slots]
        Map[RwLock<FxHashMap<u64, FuseFileHandle>>]
    end

    Get(fh) --> FastSlots
    FastSlots -->|hit| Return[FuseFileHandle]
    FastSlots -->|miss| Map
    Map --> Return
    Insert --> Map
    Insert --> FastSlots
    Remove --> Map
    Remove --> FastSlots
    InvalidateInode --> Map
    InvalidateInode --> FastSlots
```

### Parent Directory Cache (`ParentIndex`)

For accurate `..` entries in `readdir`, a `ParentIndex` tracks `(child_inode_id → parent_inode_id)` mappings:
- **Authoritative**: Recorded on `mkdir`, `rename` (directory moves)
- **Observed**: Recorded on `lookup`, `readdir` child visits
- **Epoch-based**: `current_epoch()` increments on mutations; observed entries with stale epoch are ignored
- **Fast slots + fallback map** like `FuseHandleTable`

### Directory Snapshot Cache (`DirSnapshotCache`)

`readdir` uses a sorted, cached directory listing:
- Keyed by `(dir_id, write_gen, size, modified_at)`
- Capacity: 8 snapshots (MRU eviction)
- Sorted by filename for stable `offset` cookies
- Invalidate on any directory mutation (`create`, `unlink`, `mkdir`, `rmdir`, `rename`)

## VFS Operations Mapping

| FUSE Opcode | OIFS Method | DiskManager Call | Notes |
|-------------|-------------|------------------|-------|
| `LOOKUP` | `lookup` | `lookup` + `read_allocated_inode` | NFD→NFC norm, metadata filter |
| `GETATTR` | `getattr` | `read_allocated_inode` | Builds `FuseAttr` from `Inode` |
| `SETATTR` (size) | `setattr_size` | `truncate` + `read_allocated_inode` | Rejects on directories |
| `MKDIR` | `mkdir` | `create_directory` | Records parent authoritative |
| `UNLINK` | `unlink` | `unlink_file` | Invalidates handle table |
| `RMDIR` | `rmdir` | `rmdir_empty` | Invalidates handle table + parent index |
| `RENAME` / `RENAME2` | `rename` | `rename_detailed` | Handles overwrite, dir moves |
| `OPEN` | `open` | `read_allocated_inode` + `truncate(O_TRUNC)` | Inserts handle |
| `CREATE` | `create` | `create_or_open_regular_file` | Atomic create+open |
| `READ` | `read` / `read_frame` | `read_allocated_at_append` | `read_frame` writes directly to reply buffer |
| `WRITE` | `write` | `write_data` | Handles `O_APPEND` under global mutex |
| `FLUSH` | `flush` | `flush_async` (non-read-only) | No-op for read-only handles |
| `FSYNC` / `FSYNCDIR` | `fsync` | `flush` (non-read-only) | |
| `RELEASE` | `release` | — | Removes handle |
| `OPENDIR` | `opendir` | `read_allocated_inode` | Inserts dir handle |
| `READDIR` | `readdir` | `list_dir` (via snapshot cache) | Streams dirents with budget |
| `RELEASEDIR` | `releasedir` | — | Removes dir handle |
| `STATFS` | `statfs` | `superblock` + `analyze_fragmentation` | Reports free space/inodes |
| `ACCESS` | `access` | `read_allocated_inode` | Read-only rejects `W_OK` |
| `LSEEK` | `lseek` | `seek_data` / `seek_hole` | Platform `whence` decode |
| `SETXATTR` | `setxattr_for_platform` | `set_xattr` | Flag decode, read-only check |
| `GETXATTR` | `getxattr_for_platform` | `get_xattr` | Size query (`size=0`) support |
| `LISTXATTR` | `listxattr` | `list_xattrs_nul` | NUL-separated list |
| `REMOVEXATTR` | `removexattr_for_platform` | `remove_xattr` | Returns platform `ENODATA/ENOATTR` |

## Permission Model & Read-Only Enforcement

### File Mode Construction

`FuseAttr::from_inode` builds POSIX modes from OIFS `FileType`:

```rust
let (mode, nlink) = match inode.mode {
    FileType::Directory => (POSIX_S_IFDIR | perm, 2),
    FileType::File => (POSIX_S_IFREG | perm, 1),
};
let perm = if read_only { 0o555 } else { 0o755 }; // dir
let perm = if read_only { 0o444 } else { 0o644 }; // file
```

### Read-Only Enforcement

`OifsFuseState::is_read_only(dm)` returns `true` if **either**:
- `dm.is_read_only()` — image opened read-only or encryption key unavailable
- `options.read_only` — mount option `-o ro` or `FuseMountOptions::read_only`

**Every mutating VFS method** checks this first and returns `-EROFS` without any disk I/O:

| Operation | Read-Only Check Location |
|-----------|-------------------------|
| `mkdir` | `OifsFuseState::mkdir` line 1 |
| `unlink` | `OifsFuseState::unlink` line 1 |
| `rmdir` | `OifsFuseState::rmdir` line 1 |
| `rename` | `OifsFuseState::rename` line 1 |
| `create` | `OifsFuseState::create` line 1 |
| `write` | `OifsFuseState::write` line 1 |
| `setattr` (size) | `OifsFuseState::setattr_size` line 1 |
| `setxattr` | `OifsFuseState::setxattr_for_platform` line 1 |
| `removexattr` | `OifsFuseState::removexattr_for_platform` line 1 |

`access()` rejects `W_OK` with `-EROFS` when read-only. `flush`/`fsync` skip `DiskManager::flush` when read-only.

## Directory Streaming (`readdir`)

`OifsFuseState::readdir` streams directory entries with a byte budget:

1. **Resolves** `fh` → `inode_id` (validates directory type)
2. **Loads** sorted snapshot from `DirSnapshotCache` (uses `write_gen` + `size` + `mtime` key)
3. **Emits** `.` (offset 1) and `..` (offset 2, parent from `ParentIndex`)
4. **Iterates** children from snapshot starting at `offset - 2`
5. **Encodes** each as 8-byte-aligned `fuse_dirent` (`FuseDirEntry::encode_into`)
6. **Stops** when `used + rec_len > budget` (max 1 MiB per call)

```mermaid
flowchart TD
    readdir[fh/offset/max_bytes] --> Resolve[inode_id from fh or nodeid]
    Resolve --> Validate[Check FileType::Directory]
    Validate --> Snapshot[DirSnapshotCache.get_or_load]
    Snapshot --> EmitDot[Encode . offset=1]
    EmitDot --> EmitDotDot[Encode .. offset=2 parent_nodeid]
    EmitDotDot --> Loop[For each child from offset-2]
    Loop --> CheckBudget{used + rec_len <= budget?}
    CheckBudget -->|yes| Encode[Encode child dirent]
    Encode --> RecordParent[ParentIndex.record_observed]
    RecordParent --> Loop
    CheckBudget -->|no| Return[Return page]
```

**Offset cookies** are 1-based monotonic: `.`=1, `..`=2, children=3+. This enables kernel `readdir` restart semantics.

## Extended Attribute Support

### Platform Flag Translation

`FuseAbiPlatform::decode_xattr_flags` translates kernel flags to OIFS canonical `XATTR_CREATE` / `XATTR_REPLACE`:

| Platform | `XATTR_CREATE` | `XATTR_REPLACE` | Ignored Flags |
|----------|----------------|-----------------|---------------|
| Linux | `flags & 0x1` | `flags & 0x2` | `flags & !0x3` → `EINVAL` |
| macOS | `flags & 0x2` | `flags & 0x4` | `XATTR_NOFOLLOW=0x1`, `XATTR_NOSECURITY=0x8`, `XATTR_NODEFAULT=0x10`, `XATTR_SHOWCOMPRESSION=0x20` |

Both platforms reject `CREATE | REPLACE` simultaneously.

### Missing Attribute Errors

```rust
pub const fn enodata_errno(self) -> i32 {
    match self {
        Linux => -61,  // ENODATA
        MacOs => -93,  // ENOATTR
    }
}
```

Returning `-ENOSYS` or `-EINVAL` for missing xattrs causes **Finder retry loops** on macOS; the platform-specific errors prevent this.

### macOS Resource Fork Position

macOS `fuse_setxattr_in` / `fuse_getxattr_in` include a `position` field (resource fork byte offset). The engine **rejects non-zero `position`** with `-EINVAL` as OIFS does not model resource forks.

## Cross-Platform Mount Runners

### Linux: `fusermount3` / `fusermount` + `SCM_RIGHTS`

1. **Spawn** trusted `fusermount3`/`fusermount` binary (validated: absolute path, root-owned, mode 0755, not group/world-writable)
2. **Create** `socketpair(AF_UNIX, SOCK_STREAM, 0)` with `FD_CLOEXEC` on both ends
3. **Pass** child socket FD via `_FUSE_COMMFD=<fd>` env var; clear `FD_CLOEXEC` only in child via `pre_exec`
4. **Receive** kernel `/dev/fuse` FD over `SCM_RIGHTS` on parent socket
5. **Serve** kernel packets via `serve_fuse_fd_with_platform(fd, Linux)`

**Fallback**: If `fusermount` unavailable, direct `/dev/fuse` open + `mount(2)` with `fuse.oifs` fstype (requires `CAP_SYS_ADMIN`).

```mermaid
sequenceDiagram
    participant OIFS
    participant fusermount3
    participant Kernel

    OIFS->>fusermount3: spawn(_FUSE_COMMFD=child_fd)
    fusermount3->>Kernel: mount(2) fuse.oifs
    Kernel->>fusermount3: /dev/fuse fd
    fusermount3->>OIFS: SCM_RIGHTS /dev/fuse fd
    OIFS->>Kernel: FUSE_INIT handshake
    Kernel->>OIFS: FUSE requests (read/write on /dev/fuse)
```

**Mount options** (`build_mount_options_for_os("linux")`):
```
fsname=oifs,default_permissions,subtype=oifs[,ro][,allow_other]
```

### macOS: `mount_macfuse` / `mount_osxfuse` + `SCM_RIGHTS`

1. **Discover** backend: `FUSE-T` (kext-free NFSv4), `macFUSE`, `osxfuse` (in priority order)
2. **FUSE-T** does not use `/dev/macfuse*`; returns error suggesting userspace serve
3. **For macFUSE/osxfuse**: Same `socketpair` + `SCM_RIGHTS` handshake with env vars:
   - `_FUSE_CALL_BY_LIB=1`
   - `_FUSE_COMMFD=<fd>`
   - `_FUSE_COMMVERS=2`
   - `_FUSE_DAEMON_PATH=<current_exe>`
4. **Mount helper** calls `mount(2)` *after* passing FD; OIFS must enter `serve_fuse_fd` immediately (reaps child on background thread)
5. **Serve** with `FuseAbiPlatform::MacOs`

**Mount options** (`build_mount_options_for_os("macos")`):
```
fsname=oifs,default_permissions,noappledouble,noapplexattr,local,
iosize=<max_write>,volname=<name>[,ro][,allow_other]
```

### FUSE-T (macOS Kext-Free Backend)

`FUSE-T` runs an NFSv4 userspace daemon (`go-nfsv4` / `mount_fuse-t`). OIFS detects it but **cannot use kernel packet serving**. Users must use:
- `OifsFuseFs::serve_stream` over Unix socket
- `OifsFuseFs::dispatch_frame` in custom event loop
- FFI bindings from other languages

## UTF-8 NFD → NFC Normalization

`normalize_filename_nfc` provides pure-Rust canonical composition:

### Fast Paths
- ASCII strings: zero allocation, borrowed `Cow::Borrowed`
- Already-composed UTF-8: single scan, no allocation

### Supported Compositions

| Category | Examples |
|----------|----------|
| **Korean Hangul Jamo** | `L + V → LV`, `LV + T → LVT` (algorithmic, no table) |
| **Japanese Kana** | `か + ゛ → が` (dakuten U+3099), `は + ゜ → ぱ` (handakuten U+309A) |
| **Latin/Cyrillic diacritics** | 100+ hardcoded pairs: `A + ̀ → À`, `E + ́ → É`, `И + ̆ → Й`, `Е + ̈ → Ё`, etc. |

The implementation uses explicit `match` arms for non-algorithmic compositions (Latin, Cyrillic) and arithmetic for Hangul/Kana per Unicode Standard §3.12.

## macOS Finder Metadata Storm Protection

### Fast-Reject Filenames

`is_macos_metadata_filename` rejects at **lookup entry point** (before any disk I/O):

```rust
name.starts_with("._")
|| matches!(name,
    ".DS_Store" | ".Spotlight-V100" | ".Trashes" |
    ".fseventsd" | ".TemporaryItems")
```

Returns `-ENOENT` from `lookup`, `getattr`, `open`, `mkdir`, `create`, `unlink`, `rmdir`, `rename`, `setxattr`, `getxattr`, `listxattr`, `removexattr`.

### Rationale

Without this filter, macOS Finder creates thousands of `._*` AppleDouble files and `.DS_Store` per directory, causing:
- Directory index bloat
- `readdir` metadata churn
- xattr storm on every file access
- Finder retry loops on `-ENOSYS`/`-EINVAL` xattr errors

## Dynamic `max_write` Negotiation

`negotiate_max_write` computes the effective `max_write` and `max_pages` for `FUSE_INIT_OUT`:

| Platform | Kernel Caps | Result |
|----------|-------------|--------|
| **Linux < 4.20** (no `FUSE_MAX_PAGES`) | 32 pages = 128 KiB (4K pages) | `min(requested, 128K)` |
| **Linux 4.20–6.12** (`FUSE_MAX_PAGES`, no sysfs) | 256 pages = 1 MiB | `min(requested, 256 * page_size)` |
| **Linux 6.13+** (sysfs `max_pages_limit`) | Configurable 32–1024 pages | `min(requested, limit * page_size)` |
| **macOS** (no `FUSE_MAX_PAGES`) | `FUSE_BIG_WRITES` only | `requested` (default 1 MiB) |

`detect_linux_fuse_max_pages_limit()` reads `/sys/module/fuse/parameters/max_pages_limit` on Linux 6.13+, defaults to 256.

The negotiated `max_write` is stored in `AtomicU32` and used to size read buffers in `serve_fuse_fd`.

## Formal Verification (Kani)

The engine includes Kani proofs for critical invariants:

| Proof | Property |
|-------|----------|
| `proof_fuse_nodeid_inode_bijection_and_root_mapping` | `inode_to_nodeid` / `nodeid_to_inode` bijection; root `0 ↔ 1`; `u64::MAX` rejected |
| `proof_fuse_dirent_align_and_record_bounds` | `fuse_dirent_align(24 + name_len)` ∈ `[unaligned, unaligned+8)`, multiple of 8, no overflow for `name_len ≤ 255` |
| `proof_fuse_frame_header_parse_no_panic_and_bounds` | `FuseInHeader::parse` never panics; rejects `< 40` bytes; rejects `header.len != buf.len()` |

Run with `cargo kani -p oifs --harness proof_fuse_nodeid_inode_bijection_and_root_mapping` etc.

## Configuration Reference (`FuseMountOptions`)

| Field | Default | Description |
|-------|---------|-------------|
| `read_only` | `false` | Enforce `-EROFS` on all mutations |
| `compression_mode` | `Auto` | Compression for FUSE writes |
| `uid` / `gid` | `geteuid()` / `getegid()` | Owner reported in `FuseAttr` |
| `attr_ttl_secs` | `1` | `attr_valid` cache TTL |
| `entry_ttl_secs` | `1` | `entry_valid` cache TTL |
| `allow_other` | `false` | Mount option `allow_other` |
| `abi_platform` | `Linux` / `host()` | Wire ABI layout |
| `reject_macos_metadata` | `true` | Fast-reject Finder metadata files |
| `normalize_nfc` | `true` | NFD→NFC filename normalization |
| `volname` | `None` | macOS volume label |
| `max_write` | `1 MiB` | Requested `max_write` (clamped 4 KiB–4 MiB) |
| `max_open_handles` | `65,536` | Concurrent FUSE handle limit |

## Extension Points

- **Custom `DiskManager`**: `OifsFuseState` is decoupled from `DiskManager` ownership; accepts `&DiskManager` for FFI reuse
- **Custom ABI**: `dispatch_frame_for_platform` accepts explicit `FuseAbiPlatform` for cross-platform testing
- **Stream serving**: `serve_stream(UnixStream)` for FUSE-T / userspace FUSE
- **Frame dispatch**: `dispatch_frame` for embedding in custom event loops
- **Parent index / dir snapshots**: Internal caches can be inspected for debugging

## Related Pages

- [MCP Server](../architecture/mcp_server.md) — FUSE-backed MCP resource server
- [NFS Server](../architecture/nfs_server.md) — NFSv3/v4 server using same VFS layer
- [FFI Integration](../integrations/ffi_integration.md) — C/Go/Python/Node.js bindings using `OifsFuseState`
