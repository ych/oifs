---
type: architecture
title: FUSE Engine
description: Pure-Rust FUSE kernel protocol engine implementing ABI v7.28 with cross-platform mount runners (Linux fuse3 and macOS macFUSE/FUSE-T), request/response handling, attribute caching, and mount options.
tags: [fuse, abi, kernel-protocol, mount, linux, macos, scm_rights, read-only, normalization, metadata-storm]
verified:
  - by: openwiki/0.9.0
    at: 2026-12-04T06:48:39.641Z
sources:
  - id: openwiki-source-062270e1dcd4de6ec5011c98
    resource: repo://src/fuse.rs
generated: { by: "openwiki/0.9.0", at: "2026-12-04T06:48:39.641Z" }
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

`OifsFuseState::dispatch_frame_for_platform` performs a zero-copy match on `FuseOpcode`:

```rust
match opcode {
    FuseOpcode::Lookup  => { /* parse name, call lookup() */ }
    FuseOpcode::Getattr => { /* call getattr() */ }
    FuseOpcode::Setattr => { /* validate read-only, call setattr_size() */ }
    FuseOpcode::Mkdir   => { /* validate read-only, call mkdir() */ }
    FuseOpcode::Unlink  => { /* validate read-only, call unlink() */ }
    FuseOpcode::Rmdir   => { /* validate read-only, call rmdir() */ }
    FuseOpcode::Rename  => { /* validate read-only, call rename() */ }
    FuseOpcode::Create  => { /* validate read-only, call create() */ }
    FuseOpcode::Open    => { /* validate read-only for write flags, call open() */ }
    FuseOpcode::Read    => { /* call read() */ }
    FuseOpcode::Write   => { /* validate read-only, call write() */ }
    FuseOpcode::Flush   => { /* call flush() */ }
    FuseOpcode::Fsync   => { /* call fsync() */ }
    FuseOpcode::Release => { /* call release() */ }
    FuseOpcode::Opendir => { /* call opendir() */ }
    FuseOpcode::Readdir => { /* call readdir() */ }
    FuseOpcode::Releasedir => { /* call releasedir() */ }
    FuseOpcode::Statfs  => { /* call statfs() */ }
    FuseOpcode::Access  => { /* validate read-only for W_OK, call access() */ }
    FuseOpcode::Setxattr / Getxattr / Listxattr / Removexattr => { /* return ENOTSUP or EROFS */ }
    FuseOpcode::Init    => { /* negotiate protocol, max_write, max_pages */ }
    FuseOpcode::Destroy => { /* clear handles, flush if not read-only */ }
    FuseOpcode::Forget | FuseOpcode::BatchForget => { /* no reply */ }
}
```

Each handler returns `Result<T, i32>` where `Err(errno)` is serialized as `FuseOutHeader::error_frame(unique, errno)`. The dispatcher never panics; all parse failures return `-EINVAL` or `-ENOSYS`.

```mermaid
sequenceDiagram
    participant Kernel
    participant FUSE as OifsFuseState
    participant Disk as DiskManager
    Kernel->>FUSE: FUSE_READ request (fh, offset, size)
    FUSE->>FUSE: Validate header, payload length
    FUSE->>FUSE: Resolve fh -> inode_id via FuseHandleTable
    FUSE->>Disk: read_allocated_inode(inode_id)
    FUSE->>Disk: read_at(inode_id, offset, buf)
    Disk-->>FUSE: data bytes
    FUSE-->>Kernel: FUSE_OUT_HEADER + data
```

## Read-Only Enforcement

Read-only enforcement is centralized in `OifsFuseState::is_read_only`:

```rust
pub fn is_read_only(&self, dm: &DiskManager) -> bool {
    dm.is_read_only() || self.options.read_only
}
```

This check gates **every mutating operation** at the entry point, returning `-EROFS` before any disk I/O:

| Operation | Read-Only Check Location | Error Path |
|-----------|-------------------------|------------|
| `mkdir` | `mkdir()` start | `-EROFS` |
| `unlink` | `unlink()` start | `-EROFS` |
| `rmdir` | `rmdir()` start | `-EROFS` |
| `rename` | `rename()` start | `-EROFS` |
| `create` | `create()` start | `-EROFS` |
| `open` (with `O_RDWR`/`O_WRONLY`) | `open()` flags check | `-EROFS` |
| `write` | `write()` start | `-EROFS` |
| `setattr` (size) | `setattr_size()` start | `-EROFS` |
| `setxattr` | `setxattr()` start | `-EROFS` |
| `removexattr` | `removexattr()` start | `-EROFS` |
| `access` (with `W_OK`) | `access()` mask check | `-EROFS` |
| `statfs` (`bavail`) | `statfs()` computed field | `bavail = 0` |

The `DiskManager` layer also enforces read-only internally, providing defense-in-depth. No mutating operation performs a disk write when read-only is active.

## FUSE Operations

### Lookup

```rust
pub fn lookup(&self, dm: &DiskManager, parent: u64, name: &str) -> Result<FuseEntryOut, i32>
```

- Normalizes `name` via NFD→NFC if `normalize_nfc` is enabled
- Rejects macOS metadata filenames (`._*`, `.DS_Store`, etc.) with `-ENOENT` if `reject_macos_metadata`
- Resolves parent inode, calls `DiskManager::lookup`, records parent-child relationship in `ParentIndex`
- Returns `FuseEntryOut` with `entry_valid`/`attr_valid` TTLs from mount options

### Getattr / Setattr

```rust
pub fn getattr(&self, dm: &DiskManager, nodeid: u64) -> Result<FuseAttrOut, i32>
pub fn setattr_size(&self, dm: &DiskManager, nodeid: u64, new_size: u64) -> Result<FuseAttrOut, i32>
```

- `getattr`: Resolves inode, builds `FuseAttr` from `Inode` (mode, size, timestamps, blocks, uid/gid)
- `setattr_size`: Rejects on directories (`-EISDIR`), enforces read-only (`-EROFS`), calls `DiskManager::truncate`, returns updated attributes

### Mkdir / Rmdir

```rust
pub fn mkdir(&self, dm: &DiskManager, parent: u64, name: &str, _mode: u32) -> Result<FuseEntryOut, i32>
pub fn rmdir(&self, dm: &DiskManager, parent: u64, name: &str) -> Result<(), i32>
```

- Both enforce read-only and normalize/reject metadata names
- `mkdir`: Calls `DiskManager::create_directory`, records authoritative parent
- `rmdir`: Calls `DiskManager::rmdir_empty`, invalidates handles, forgets parent record

### Unlink

```rust
pub fn unlink(&self, dm: &DiskManager, parent: u64, name: &str) -> Result<(), i32>
```

- Enforces read-only, normalizes/rejects metadata names
- Calls `DiskManager::unlink_file`, invalidates any open handles for the deleted inode

### Rename

```rust
pub fn rename(
    &self,
    dm: &DiskManager,
    parent: u64,
    name: &str,
    newparent: u64,
    newname: &str,
    flags: u32,
) -> Result<(), i32>
```

- Enforces read-only, normalizes both names, rejects metadata names
- Supports `FUSE_RENAME_NOREPLACE` (flags=1); other flags return `-EINVAL`
- Calls `DiskManager::rename_detailed` which handles overwrite semantics
- Updates `ParentIndex` for moved directories; invalidates handles for overwritten inodes

### Create / Open

```rust
pub fn create(
    &self,
    dm: &DiskManager,
    parent: u64,
    name: &str,
    flags: u32,
    _mode: u32,
) -> Result<(FuseEntryOut, FuseOpenOut), i32>

pub fn open(&self, dm: &DiskManager, nodeid: u64, flags: u32) -> Result<FuseOpenOut, i32>
```

- `create`: Enforces read-only, normalizes/rejects metadata names, calls `DiskManager::create_or_open_regular_file` with `O_EXCL`/`O_TRUNC` semantics, allocates `fh` in `FuseHandleTable`
- `open`: Allows read-only opens; rejects write flags when read-only (`-EROFS`), handles `O_TRUNC` by truncating, allocates `fh`
- Returns `FuseOpenOut { fh, open_flags: 0 }`; `fh` is an opaque `u64` handle

### Read / Write

```rust
pub fn read(
    &self,
    dm: &DiskManager,
    nodeid: u64,
    fh: u64,
    offset: u64,
    size: u32,
) -> Result<Vec<u8>, i32>

pub fn write(
    &self,
    dm: &DiskManager,
    nodeid: u64,
    fh: u64,
    offset: u64,
    data: &[u8],
    flags: u32,
) -> Result<u32, i32>
```

- `read`: Resolves `fh` or `nodeid` to inode, bounds-checks against logical file size, calls `DiskManager::read_at`, returns data up to `max_write` limit
- `write`: Enforces read-only (`-EROFS`), supports `O_APPEND` via append-locked critical section, calls `DiskManager::write_data` with configured `CompressionMode`, returns bytes written

### Flush / Fsync

```rust
pub fn flush(&self, dm: &DiskManager, nodeid: u64, fh: u64) -> Result<(), i32>
pub fn fsync(&self, dm: &DiskManager, nodeid: u64, fh: u64, _datasync: bool) -> Result<(), i32>
```

- `flush`: Called on every `close(2)`; if handle was opened for writing and not read-only, calls `DiskManager::flush_async`
- `fsync`: Called on `fsync(2)`/`fdatasync(2)`; if not read-only, calls `DiskManager::flush` (synchronous)
- Both no-op on read-only mounts (no disk writes needed)

### Opendir / Readdir / Releasedir

```rust
pub fn opendir(&self, dm: &DiskManager, nodeid: u64, flags: u32) -> Result<FuseOpenOut, i32>
pub fn readdir(
    &self,
    dm: &DiskManager,
    nodeid: u64,
    fh: u64,
    offset: u64,
    max_bytes: u32,
) -> Result<Vec<FuseDirEntry>, i32>
pub fn releasedir(&self, _nodeid: u64, fh: u64) -> Result<(), i32>
```

- `opendir`: Validates inode is a directory, allocates `fh` with `is_dir = true`
- `readdir`: Uses `DirSnapshotCache` for sorted, stable directory iteration; synthesizes `.` and `..` entries (using `ParentIndex` for `..`); encodes `fuse_dirent` records with 8-byte alignment; records observed parent-child relationships for child directories
- `releasedir`: Removes `fh` from handle table

### Statfs

```rust
pub fn statfs(&self, dm: &DiskManager, nodeid: u64) -> Result<FuseKStatfs, i32>
```

- Returns filesystem statistics from `SuperBlock` and fragmentation analysis
- On read-only mounts, `bavail = 0` (no free blocks available to unprivileged users)

### Access

```rust
pub fn access(&self, dm: &DiskManager, nodeid: u64, mask: u32) -> Result<(), i32>
```

- Resolves inode, enforces read-only for `W_OK` requests (`-EROFS`)
- No permission checks beyond read-only (OIFS uses FUSE `default_permissions` for kernel-enforced ACLs)

### Extended Attributes

```rust
pub fn setxattr(...) -> Result<(), i32>   // -ENOTSUP (or -EROFS)
pub fn getxattr(...) -> Result<Vec<u8>, i32> // -ENOTSUP
pub fn listxattr(...) -> Result<Vec<u8>, i32> // -ENOTSUP
pub fn removexattr(...) -> Result<(), i32> // -ENOTSUP (or -EROFS)
```

- OIFS does not support extended attributes; returns `-ENOTSUP` (not `-ENOSYS` or `-EINVAL` to avoid macOS Finder copy aborts)
- Mutating xattr ops (`setxattr`, `removexattr`) return `-EROFS` on read-only mounts first

## Handle Table

`FuseHandleTable` multiplexes thousands of FUSE file handles (`fh : u64`) over the single `.img` file descriptor:

```rust
const FUSE_FAST_HANDLE_SLOTS: usize = 256;

struct FuseHandleTable {
    fast: [SeqLockFuseHandleSlot; FUSE_FAST_HANDLE_SLOTS],
    overflow: Mutex<HashMap<u64, FuseFileHandle>>,
    next_fh: AtomicU64,
}
```

- **Fast path**: First 256 handles use a lock-free seqlock array for wait-free reads
- **Overflow**: Additional handles use a `Mutex<HashMap>`
- `FuseFileHandle` stores `inode_id`, `flags`, and `is_dir`
- `invalidate_inode(inode_id)` removes all handles for a given inode (used on unlink/rmdir/rename overwrite)

## Attribute & Entry Caching

TTLs are configured via `FuseMountOptions`:

```rust
pub attr_ttl_secs: u64,   // default: 1 second
pub entry_ttl_secs: u64,  // default: 1 second
```

- `FuseAttrOut.attr_valid` and `FuseEntryOut.attr_valid` set to `attr_ttl_secs`
- `FuseEntryOut.entry_valid` set to `entry_ttl_secs`
- Kernel caches attributes/entries for this duration; short TTLs ensure consistency for container workloads

## UTF-8 NFD→NFC Normalization

`normalize_filename_nfc` transparently normalizes macOS APFS/Finder NFD filenames to NFC for Linux-compatible directory indices:

```rust
pub fn normalize_filename_nfc(name: &str) -> Cow<'_, str>
```

**Algorithm**:
1. **Zero-allocation fast path**: Returns `Cow::Borrowed` for ASCII-only or already-composed strings (single scan for composable pairs)
2. **Hangul Jamo composition**: Algorithmic `L + V → LV`, `LV + T → LVT` per Unicode Standard §3.12
3. **Japanese Kana**: Hiragana/Katakana dakuten (`U+3099`) and handakuten (`U+309A`) composition
4. **Latin/Cyrillic diacritics**: Exhaustive match table for `U+0300`–`U+032F` combining marks (grave, acute, circumflex, tilde, macron, breve, dot above, diaeresis, ring above, double acute, caron, cedilla, ogonek, etc.)

The normalized name is used for all directory operations (`lookup`, `mkdir`, `unlink`, `rmdir`, `rename`, `create`, `readdir`).

## macOS Finder Metadata Storm Protection

```rust
pub fn is_macos_metadata_filename(name: &str) -> bool
```

When `FuseMountOptions::reject_macos_metadata` (default `true`), the following patterns are rejected with `-ENOENT` at the VFS entry point:

| Pattern | Examples |
|---------|----------|
| `._*` | `._.DS_Store`, `._foo.txt` (AppleDouble resource forks) |
| Exact matches | `.DS_Store`, `.Spotlight-V100`, `.Trashes`, `.fseventsd`, `.TemporaryItems` |

This prevents macOS Finder/Spotlight from generating metadata churn inside OIFS containers.

## Cross-Platform Mount Runners

### Linux (`mount_linux`)

<!-- openwiki: mermaid parse failed and this diagram was converted to a text fence so it does not break rendering. Fix the diagram source and restore the mermaid fence. Parser error: Lexical error on line 4. Unrecognized text. ... fd passed to parent] D -> E[serve_ -->
```text
flowchart TD
    A[OifsFuseFs::mount] --> B{spawn_fusermount_scm_rights}
    B -->|success| C[fusermount3/fusermount + SCM_RIGHTS]
    C --> D[/dev/fuse fd passed to parent]
    D --> E[serve_fuse_fd_with_platform Linux]
    B -->|failure| F{mount_linux_direct_dev_fuse}
    F -->|success| G[open /dev/fuse + mount(2) fuse.oifs]
    G --> E
    F -->|failure| H[Error: use serve_fuse_fd / serve_stream / dispatch_frame]
```

- **Primary**: `fusermount3` (or `fusermount` fallback) with `_FUSE_COMMFD` SCM_RIGHTS handshake
- **Fallback**: Direct `/dev/fuse` open + `mount(2)` with `fuse.oifs` subtype (requires `CAP_SYS_ADMIN`)
- Mount options include `subtype=oifs`, `default_permissions`, `fsname=oifs`, `ro`/`allow_other` as configured

### macOS (`mount_macos`)

```mermaid
flowchart TD
    A[OifsFuseFs::mount] --> B[discover_macos_fuse_backend]
    B -->|macFUSE/osxfuse| C[mount_macfuse/mount_osxfuse + SCM_RIGHTS]
    C --> D[socketpair + _FUSE_CALL_BY_LIB=1]
    D --> E[_FUSE_COMMFD=<fd> _FUSE_COMMVERS=2]
    E --> F[_FUSE_DAEMON_PATH=<exe>]
    F --> G[-o <opts> -- <mountpoint>]
    G --> H[serve_fuse_fd_with_platform MacOs]
    B -->|FUSE-T| I[Error: NFSv4 daemon, not /dev/macfuse]
    B -->|none| J[try fusermount SCM_RIGHTS]
    J -->|success| H
    J -->|failure| K[Error: install macFUSE or use serve_fuse_fd]
```

- Uses `socketpair` + `SCM_RIGHTS` via `mount_macfuse` / `mount_osxfuse`
- Environment variables: `_FUSE_CALL_BY_LIB=1`, `_FUSE_COMMFD=<child_fd>`, `_FUSE_COMMVERS=2`, `_FUSE_DAEMON_PATH=<current_exe>`
- No positional device fd argument; mount helper calls `mount(2)` after receiving fd
- Child process reaped on background thread to avoid deadlock on `FUSE_INIT`
- Mount options include macOS-specific: `noappledouble`, `noapplexattr`, `local`, `iosize=<max_write>`, `volname=<name>`

### Unprivileged Userspace Access

When kernel mount is unavailable, applications can use:
- `OifsFuseFs::serve_fuse_fd(fd)` — serve on pre-opened `/dev/fuse` or `/dev/macfuseN`
- `OifsFuseFs::serve_stream(stream)` — serve on `UnixStream` (e.g., from `fusermount`/`socat`)
- `OifsFuseFs::dispatch_frame(request)` — direct frame processing for custom transports

## Mount Options (`FuseMountOptions`)

```rust
pub struct FuseMountOptions {
    pub read_only: bool,              // enforce -EROFS on mutations
    pub compression_mode: CompressionMode, // Auto / Lz4 / Zstd / None
    pub uid: u32,                     // reported in FuseAttr (default: geteuid())
    pub gid: u32,                     // reported in FuseAttr (default: getegid())
    pub attr_ttl_secs: u64,           // attribute cache TTL (default: 1)
    pub entry_ttl_secs: u64,          // entry cache TTL (default: 1)
    pub allow_other: bool,            // mount -o allow_other
    pub abi_platform: FuseAbiPlatform, // Linux / MacOs
    pub reject_macos_metadata: bool,  // fast-reject ._*/.DS_Store (default: true)
    pub normalize_nfc: bool,          // NFD->NFC normalization (default: true)
    pub volname: Option<String>,      // macOS volume name
    pub max_write: u32,               // max FUSE_WRITE payload (default: 1 MiB)
}
```

`build_mount_options_for_os(target_os, effective_read_only)` generates OS-filtered `-o` strings:
- **Linux**: `fsname=oifs,default_permissions,subtype=oifs[,ro][,allow_other]`
- **macOS**: `fsname=oifs,default_permissions,noappledouble,noapplexattr,local,iosize=...,volname=...[,ro][,allow_other]`

## `FUSE_INIT` Negotiation

During `FUSE_INIT`, the engine negotiates:

```rust
pub fn negotiate_max_write(
    requested: u32,
    init_flags: u32,
    platform: FuseAbiPlatform,
    page_size: u32,
    linux_max_pages_limit: u32,
) -> (u32, u16)  // (max_write, max_pages)
```

| Platform | `FUSE_MAX_PAGES` absent | `FUSE_MAX_PAGES` present |
|----------|------------------------|-------------------------|
| **Linux** | Cap at 32 pages (128 KiB on 4K pages) | Cap at `max_pages_limit * page_size` (reads `/sys/module/fuse/parameters/max_pages_limit` on 6.13+, defaults to 256) |
| **macOS** | If no `FUSE_BIG_WRITES`: 4 KiB | If `FUSE_MAX_PAGES`: compute pages from `max_write` |

The negotiated `max_write` is stored in `AtomicU32` and used to bound `FUSE_READ`/`FUSE_WRITE` payloads.

## Formal Verification (Kani)

The engine includes Kani proofs for critical invariants:

- **NodeID↔Inode bijection**: `inode_to_nodeid(0) = 1 (FUSE_ROOT_ID)`, `nodeid_to_inode(0) = None`, round-trip identity for all valid inodes
- **Dirent alignment**: `fuse_dirent_align(24 + name_len)` always produces 8-byte multiple, `≥ unaligned`, `< unaligned + 8`, no overflow for `name_len ≤ 255`
- **Frame header parsing**: `FuseInHeader::parse` never panics, rejects `< 40` bytes, rejects `declared_len != buf.len()`

## Extension Points

- **Custom transports**: Implement `Read + Write` and call `dispatch_frame` in a loop
- **Alternative normalization**: Set `normalize_nfc = false` in mount options
- **Metadata handling**: Set `reject_macos_metadata = false` to allow AppleDouble files
- **Compression**: `FuseMountOptions::compression_mode` selects per-write compression
- **Cache TTLs**: Adjust `attr_ttl_secs`/`entry_ttl_secs` for workload tuning
- **ABI selection**: `FuseMountOptions::abi_platform` for cross-platform container images
