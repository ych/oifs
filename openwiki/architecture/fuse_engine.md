---
type: architecture
title: FUSE Engine
description: Pure-Rust FUSE kernel protocol engine implementing ABI v7.28 with cross-platform mount runners (Linux fuse3 and macOS macFUSE/FUSE-T), request/response handling, attribute caching, and mount options.
tags: [fuse, abi, kernel-protocol, mount, linux, macos, scm_rights, read-only, normalization, metadata-storm]
verified:
  - by: openwiki/0.9.0
    at: 2026-11-28T16:26:56.661Z
sources:
  - id: openwiki-source-f9183fa58bb2f10bacc5bd4c
    resource: repo://src/disk.rs
  - id: openwiki-source-062270e1dcd4de6ec5011c98
    resource: repo://src/fuse.rs
generated: { by: "openwiki/0.9.0", at: "2026-11-28T16:26:56.661Z" }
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

### Supported Opcodes

The engine implements 28 FUSE opcodes (major 7, minor 28):

| Opcode | Value | Description |
|--------|-------|-------------|
| `FUSE_LOOKUP` | 1 | Pathname lookup |
| `FUSE_FORGET` | 2 | Reference count drop |
| `FUSE_GETATTR` | 3 | Get inode attributes |
| `FUSE_SETATTR` | 4 | Set inode attributes (size only) |
| `FUSE_MKDIR` | 9 | Create directory |
| `FUSE_UNLINK` | 10 | Remove file |
| `FUSE_RMDIR` | 11 | Remove directory |
| `FUSE_RENAME` | 12 | Rename/move |
| `FUSE_OPEN` | 14 | Open file |
| `FUSE_READ` | 15 | Read file |
| `FUSE_WRITE` | 16 | Write file |
| `FUSE_STATFS` | 17 | Filesystem statistics |
| `FUSE_RELEASE` | 18 | Release file handle |
| `FUSE_FSYNC` | 20 | Synchronize file |
| `FUSE_SETXATTR` | 21 | Set extended attribute (stub) |
| `FUSE_GETXATTR` | 22 | Get extended attribute (stub) |
| `FUSE_LISTXATTR` | 23 | List extended attributes (stub) |
| `FUSE_REMOVEXATTR` | 24 | Remove extended attribute (stub) |
| `FUSE_FLUSH` | 25 | Flush file handle |
| `FUSE_INIT` | 26 | Protocol handshake |
| `FUSE_OPENDIR` | 27 | Open directory |
| `FUSE_READDIR` | 28 | Read directory |
| `FUSE_RELEASEDIR` | 29 | Release directory handle |
| `FUSE_FSYNCDIR` | 30 | Synchronize directory |
| `FUSE_ACCESS` | 34 | Check access permissions |
| `FUSE_CREATE` | 35 | Create and open file |
| `FUSE_DESTROY` | 38 | Teardown filesystem |
| `FUSE_BATCH_FORGET` | 42 | Batch forget |
| `FUSE_RENAME2` | 45 | Rename with flags |

Unsupported opcodes return `-ENOSYS`.

### One-Way Notifications

`FUSE_FORGET` and `FUSE_BATCH_FORGET` are one-way notifications from the kernel. The dispatcher returns an **empty `Vec<u8>`** (no reply frame) for these opcodes.

## FuseHandleTable — Single-FD Multiplexing

The `FuseHandleTable` maps FUSE `fh: u64` values to `FuseFileHandle` records:

```rust
pub struct FuseFileHandle {
    pub inode_id: u64,      // OIFS inode backing this handle
    pub flags: u32,         // POSIX open flags (O_RDONLY, O_WRONLY, O_APPEND, etc.)
    pub is_dir: bool,       // true for directory handles
}
```

### Lock-Free Hot Path

Hot `get(fh)` lookups use a **lock-free SeqLock** with 256 fast slots:

```rust
const FUSE_FAST_HANDLE_SLOTS: usize = 256;
```

- **SeqLock design**: Each slot has a sequence counter + data fields. Readers snapshot `seq`, read data, verify `seq` unchanged and even. Writers increment `seq` (odd), write data, increment `seq` (even).
- **Fallback**: Misses fall back to the `RwLock<FxHashMap<u64, FuseFileHandle>>` backing map.
- **Insert**: Allocates monotonically increasing `fh` from `AtomicU64`, writes to both fast slot and backing map.
- **Remove**: Removes from backing map, invalidates fast slot.
- **Invalidate by inode**: `invalidate_inode(inode_id)` removes all handles pointing to an inode (used after unlink/rmdir/overwrite).

This design allows thousands of concurrent open handles without any additional OS file descriptors beyond the single `.img` FD.

## Strict Read-Only Enforcement

Read-only mode is enforced at **two layers**:

1. **`DiskManager::is_read_only()`**: Set when opening the image with `F_RDLCK` (file lock) or explicitly via `DiskManager::open_read_only()`.
2. **`FuseMountOptions::read_only`**: Set via mount options (`-o ro` or `FuseMountOptions { read_only: true, .. }`).

**Every mutating operation checks `self.is_read_only(dm)` first**:

```rust
pub fn is_read_only(&self, dm: &DiskManager) -> bool {
    dm.is_read_only() || self.options.read_only
}
```

Mutating operations that return `-EROFS` with **zero disk writes**:

| Operation | Check Location |
|-----------|----------------|
| `setattr` (size change) | `OifsFuseState::setattr_size` |
| `mkdir` | `OifsFuseState::mkdir` |
| `unlink` | `OifsFuseState::unlink` |
| `rmdir` | `OifsFuseState::rmdir` |
| `rename` | `OifsFuseState::rename` |
| `create` | `OifsFuseState::create` |
| `open` with `O_CREAT|O_TRUNC|O_WRONLY|O_RDWR|O_APPEND` | `OifsFuseState::open` |
| `write` | `OifsFuseState::write` |
| `setxattr` / `removexattr` | `OifsFuseState::setxattr` / `removexattr` |
| `flush` / `fsync` (async flush only) | `OifsFuseState::flush` / `fsync` |

Read operations (`lookup`, `getattr`, `read`, `readdir`, `statfs`, `access`, `getxattr`, `listxattr`) succeed normally.

## FUSE_INIT Negotiation & Dynamic max_write

### Handshake Flow

1. Kernel sends `FUSE_INIT_IN` with `major`, `minor`, `max_readahead`, `flags`.
2. Engine validates `major >= 7`, negotiates `minor = min(kernel_minor, 28)`.
3. Engine advertises supported flags: `ASYNC_READ | BIG_WRITES | ATOMIC_O_TRUNC | MAX_PAGES`.
4. Engine negotiates `max_write` and `max_pages` based on platform, kernel flags, and host page size.

### max_write Negotiation

```rust
pub fn negotiate_max_write(
    requested: u32,
    init_flags: u32,
    platform: FuseAbiPlatform,
    page_size: u32,
    linux_max_pages_limit: u32,
) -> (u32, u16)
```

| Platform | Kernel Flags | Negotiated max_write |
|----------|--------------|---------------------|
| Linux < 4.20 (no `MAX_PAGES`) | — | `min(requested, 128 KiB)` |
| Linux 4.20–6.12 (`MAX_PAGES`, no sysfs) | `MAX_PAGES` | `min(requested, 256 × page_size)` = 1 MiB |
| Linux 6.13+ (`max_pages_limit` sysfs) | `MAX_PAGES` | `min(requested, max_pages_limit × page_size)` up to 4 MiB |
| macOS (no `BIG_WRITES`) | — | 4 KiB (minimum) |
| macOS (`BIG_WRITES`, no `MAX_PAGES`) | `BIG_WRITES` | `requested` (capped at 4 MiB) |
| macOS (`BIG_WRITES` + `MAX_PAGES`) | `BIG_WRITES \| MAX_PAGES` | `requested`, `max_pages = max_write / page_size` |

**Defaults**:
- `FUSE_DEFAULT_MAX_WRITE = 1 MiB`
- `FUSE_MIN_MAX_WRITE = 4 KiB`
- `FUSE_MAX_SUPPORTED_WRITE = 4 MiB`
- `FUSE_LEGACY_MAX_WRITE = 128 KiB` (Linux < 4.20)

The `FuseMountOptions::effective_max_write()` clamps to `[4 KiB, 4 MiB]` aligned to 4 KiB boundaries.

### Linux max_pages_limit Detection

```rust
pub fn detect_linux_fuse_max_pages_limit() -> u32
```

Reads `/sys/module/fuse/parameters/max_pages_limit` (Linux 6.13+), clamped to `[32, 1024]`. Defaults to `256` on older kernels or non-Linux.

## Cross-Platform Mount Runners

### Linux: fusermount3 / fusermount + SCM_RIGHTS

```mermaid
sequenceDiagram
    participant App as OifsFuseFs
    participant Helper as fusermount3
    participant Kernel as Linux Kernel
    
    App->>Helper: socketpair()
    App->>Helper: spawn with _FUSE_COMMFD=child_fd
    Helper->>Kernel: mount("fuse.oifs", mountpoint, fd=...)
    Kernel-->>Helper: FUSE FD via SCM_RIGHTS on _FUSE_COMMFD
    Helper-->>App: FUSE FD via SCM_RIGHTS on parent socket
    App->>Kernel: serve_fuse_fd(FUSE FD)
```

1. Creates `socketpair(AF_UNIX, SOCK_STREAM)`
2. Spawns `fusermount3` (falls back to `fusermount`) with:
   - `_FUSE_COMMFD=child_fd` (FD_CLOEXEC cleared)
   - `-o <options> -- <mountpoint>`
3. Receives kernel FUSE FD via `SCM_RIGHTS` on parent socket
4. Enters `serve_fuse_fd()` loop on the kernel FD

**Mount options** (Linux-filtered):
```
fsname=oifs,default_permissions,subtype=oifs[,ro][,allow_other]
```

**Fallback**: Direct `/dev/fuse` + `mount(2)` for privileged/root containers (`MS_NOSUID | MS_NODEV [| MS_RDONLY]`).

### macOS: macFUSE / osxfuse via mount_macfuse / mount_osxfuse

```mermaid
sequenceDiagram
    participant App as OifsFuseFs
    participant Helper as mount_macfuse
    participant Kernel as macOS Kernel
    
    App->>Helper: socketpair()
    App->>Helper: spawn with _FUSE_CALL_BY_LIB=1, _FUSE_COMMFD, _FUSE_COMMVERS=2, _FUSE_DAEMON_PATH
    Helper->>Kernel: mount("osxfuse", mountpoint, ...)
    Kernel-->>Helper: /dev/macfuseN FD
    Helper-->>App: FUSE FD via SCM_RIGHTS
    App->>Kernel: serve_fuse_fd(FUSE FD, MacOs ABI)
```

1. Discovers backend: `FUSE-T` (kext-free NFSv4), `macFUSE` (`/Library/Filesystems/macfuse.fs/.../mount_macfuse`), or `osxfuse` (`mount_osxfuse`).
2. Creates `socketpair(AF_UNIX, SOCK_STREAM)`.
3. Spawns mount helper with:
   - `_FUSE_CALL_BY_LIB=1`
   - `_FUSE_COMMFD=child_fd`
   - `_FUSE_COMMVERS=2`
   - `_FUSE_DAEMON_PATH=/path/to/daemon`
   - `-o <options> <mountpoint>`
4. Receives kernel FUSE FD via `SCM_RIGHTS`.
5. Spawns background thread to `wait()` on helper (avoids deadlock: kernel `mount(2)` blocks until `FUSE_INIT` is answered).
6. Enters `serve_fuse_fd_with_platform(fd, MacOs)`.

**Mount options** (macOS-specific):
```
fsname=oifs,default_permissions,noappledouble,noapplexattr,local,
iosize=<max_write>,volname=<name>[,ro][,allow_other]
```

- `noappledouble` / `noapplexattr`: Suppress `._*` and AppleDouble xattr traffic.
- `local`: Opt out of remote filesystem behaviors.
- `iosize`: Sets kernel `max_write` (emitted as mount option on macOS).
- `volname`: Volume display name in Finder.

**FUSE-T**: Currently unsupported for kernel mount (uses NFSv4 userspace daemon). Returns clear error suggesting `macFUSE` install or userspace `serve_fuse_fd` / `serve_stream` / `dispatch_frame`.

### FUSE-T (Kext-Free Apple Silicon)

`discover_macos_fuse_backend()` detects `FUSE-T` at:
- `/Library/Application Support/fuse-t/bin/mount_fuse-t`
- `/usr/local/bin/go-nfsv4`
- `/opt/homebrew/bin/go-nfsv4`

FUSE-T is a **userspace NFSv4 daemon**, not a kernel FUSE implementation. OIFS does not yet support it as a kernel mount target but can serve FUSE frames over any FD/socket if the FUSE-T daemon provides a `/dev/macfuse`-compatible device.

## UTF-8 NFD → NFC Normalization

macOS APFS/Finder stores filenames in **NFD (decomposed)** form (e.g., `é` = `e` + `´` = U+0065 U+0301). Linux and OIFS directory indices expect **NFC (composed)** form (U+00E9). The engine normalizes transparently:

```rust
pub fn normalize_filename_nfc(name: &str) -> Cow<'_, str>
```

### Algorithm

1. **Fast path**: Returns `Cow::Borrowed` for ASCII-only or already-composed strings (single scan).
2. **Canonical composition** for:
   - **Korean Hangul Jamo**: Algorithmic `L + V → LV`, `LV + T → LVT` (Unicode §3.12).
   - **Japanese Kana**: Dakuten (U+3099) and handakuten (U+309A) combining on Hiragana/Katakana.
   - **Latin / European / Cyrillic**: Combining diacritics (grave, acute, circumflex, tilde, macron, breve, dot above, diaeresis, ring above, double acute, caron, cedilla, ogonek).

### Integration

```rust
#[inline]
fn normalize_name<'a>(&self, name: &'a str) -> Cow<'a, str> {
    if self.options.normalize_nfc {
        normalize_filename_nfc(name)
    } else {
        Cow::Borrowed(name)
    }
}
```

Applied at **every VFS entry point**: `lookup`, `mkdir`, `create`, `unlink`, `rmdir`, `rename`, `readdir` (when reading directory entries). Controlled by `FuseMountOptions::normalize_nfc` (default: `true`).

## macOS Finder Metadata Storm Protection

macOS Finder aggressively creates metadata files that churn the FUSE namespace:

| Pattern | Examples |
|---------|----------|
| `._*` | `._foo.txt`, `._.DS_Store` (AppleDouble) |
| Explicit names | `.DS_Store`, `.Spotlight-V100`, `.Trashes`, `.fseventsd`, `.TemporaryItems` |

### Fast Reject

```rust
pub fn is_macos_metadata_filename(name: &str) -> bool {
    name.starts_with("._")
        || matches!(name, ".DS_Store" | ".Spotlight-V100" | ".Trashes" | ".fseventsd" | ".TemporaryItems")
}
```

At **every lookup-style entry point** (`lookup`, `mkdir`, `create`, `unlink`, `rmdir`, `rename`):

```rust
#[inline]
fn reject_if_macos_metadata(&self, name: &str) -> Result<(), i32> {
    if self.options.reject_macos_metadata && is_macos_metadata_filename(name) {
        return Err(-libc::ENOENT);
    }
    Ok(())
}
```

Returns `-ENOENT` (not `-EINVAL` or `-EPERM`) so Finder treats the file as non-existent and stops retrying.

### xattr Operations

All extended attribute operations return **`-ENOTSUP`** (never `-ENOSYS` or `-EINVAL`):

```rust
pub fn setxattr(...) -> Result<(), i32> { Err(-libc::ENOTSUP) }
pub fn getxattr(...) -> Result<Vec<u8>, i32> { Err(-libc::ENOTSUP) }
pub fn listxattr(...) -> Result<Vec<u8>, i32> { Err(-libc::ENOTSUP) }
pub fn removexattr(...) -> Result<(), i32> { Err(-libc::ENOTSUP) }
```

`-ENOTSUP` tells macOS Finder "xattrs not supported on this filesystem" → Finder stops issuing xattr calls. `-ENOSYS` would imply "not implemented" → Finder retries with fallbacks. `-EINVAL` would imply "bad arguments" → Finder retries differently.

Controlled by `FuseMountOptions::reject_macos_metadata` (default: `true`).

## Dual ABI Wire Structures

### FuseAttr (88 B Linux / 104 B macOS)

```rust
pub struct FuseAttr {
    pub ino: u64,
    pub size: u64,
    pub blocks: u64,
    pub atime: u64,
    pub mtime: u64,
    pub ctime: u64,
    pub crtime: u64,      // macOS only
    pub atimensec: u32,
    pub mtimensec: u32,
    pub ctimensec: u32,
    pub crtimensec: u32,  // macOS only
    pub mode: u32,
    pub nlink: u32,
    pub uid: u32,
    pub gid: u32,
    pub rdev: u32,
    pub flags: u32,       // macOS only (BSD chflags)
    pub blksize: u32,
    pub padding: u32,
}
```

**Layout differences**:
- Linux: `ctime` at offset 40, `atimensec` at 48, `mode` at 60 (88 bytes total).
- macOS: `crtime` at 48, `atimensec` at 56, `mode` at 72, `flags` at 92 (104 bytes total).

### FuseEntryOut (128 B Linux / 144 B macOS)

```rust
pub struct FuseEntryOut {
    pub nodeid: u64,
    pub generation: u64,
    pub entry_valid: u64,
    pub attr_valid: u64,
    pub entry_valid_nsec: u32,
    pub attr_valid_nsec: u32,
    pub attr: FuseAttr,  // platform-sized
}
```

### FuseAttrOut (104 B Linux / 120 B macOS)

```rust
pub struct FuseAttrOut {
    pub attr_valid: u64,
    pub attr_valid_nsec: u32,
    pub dummy: u32,
    pub attr: FuseAttr,  // platform-sized
}
```

### xattr Headers (8 B Linux / 16 B macOS)

```rust
pub struct FuseSetXattrIn { pub size: u32, pub flags: u32, pub position: u32, pub padding: u32 }
pub struct FuseGetXattrIn { pub size: u32, pub padding: u32, pub position: u32, pub padding2: u32 }
```

macOS adds `position` (resource fork byte offset) + padding.

### Directory Entries

```rust
pub struct FuseDirEntry {
    pub ino: u64,
    pub off: u64,
    pub file_type: u32,  // FUSE_DT_DIR (4) or FUSE_DT_REG (8)
    pub name: String,
}
```

Wire encoding: 24-byte header (`ino`, `off`, `namelen`, `file_type`) + UTF-8 name + zero-padding to 8-byte boundary (`fuse_dirent_align`).

## Attribute Caching & TTL

`FuseMountOptions` controls cache TTLs:

| Option | Default | FUSE Field |
|--------|---------|------------|
| `attr_ttl_secs` | 1 | `attr_valid` in `FuseAttrOut` / `FuseEntryOut` |
| `entry_ttl_secs` | 1 | `entry_valid` in `FuseEntryOut` |

**Zero nanoseconds** (`attr_valid_nsec = 0`, `entry_valid_nsec = 0`). The kernel caches attributes/entries for the TTL duration, reducing `GETATTR`/`LOOKUP` round-trips.

## Directory Snapshot Cache

`OifsFuseState` maintains a **multi-page sorted directory snapshot cache** (`VecDeque` capacity 8):

```rust
struct DirSnapshotKey {
    dir_id: u64,
    write_gen: u64,        // DiskManager::inode_gen(dir_id)
    size: u64,             // dir_inode.size
    modified_at: u64,      // dir_inode.modified_at
}
type SortedDirEntries = Arc<[(String, u64)]>;  // (name, child_inode_id)
```

- **Key**: `(dir_id, write_gen, size, modified_at)` — invalidates on any directory mutation.
- **Value**: Arc-wrapped sorted `Vec<(name, child_inode_id)>` for zero-copy sharing.
- **Lookup**: Checks cache (newest-first) for matching key → returns `Arc` clone.
- **Miss**: Reads directory via `ReadSession::list_dir`, sorts by name, stores in cache (evicts oldest if full, evicts other snapshots for same `dir_id`).
- **readdir**: Uses snapshot to emit `.`, `..`, then children with accurate `file_type` (looks up child inode for `DT_DIR` vs `DT_REG`).

## Parent Directory Cache (for `..` entries)

Accurate `..` entries require knowing each directory's parent. Maintained via:

```rust
parent_map: RwLock<FxHashMap<u64, u64>>,      // child_inode -> parent_inode
fast_parents: Box<[AtomicU64; 256]>,         // packed (child << 32) | parent
```

- `record_parent(child, parent)`: Called on `mkdir`, `create` (new file), `lookup` (directory), `rename` (moved directory), `readdir` (when seeing child directory).
- `forget_parent(child)`: Called on `unlink`, `rmdir`, `rename` (overwritten destination).
- `parent_nodeid_of(inode_id)`: Fast path via `fast_parents` (lower 32 bits = parent for child ≤ u32::MAX), fallback to `parent_map`.

Root inode (`0`) maps to parent `0` → `FUSE_ROOT_ID (1)`.

## Append Serialization

Concurrent `O_APPEND` writes are serialized via a dedicated mutex:

```rust
append_lock: Mutex<()>,
```

In `write()`:
```rust
let is_append = ((handle.flags | flags) & libc::O_APPEND) != 0;
if is_append {
    let _guard = self.append_lock.lock().unwrap();
    // read current size, write at end
}
```

Without this, concurrent appends would race on `logical_file_size()` reads.

## DiskManager Integration

### Read Path

```rust
pub fn read(&self, dm: &DiskManager, nodeid, fh, offset, size) -> Result<Vec<u8>, i32> {
    let inode_id = fh != 0 ? handles.get(fh).inode_id : nodeid_to_inode(nodeid);
    let inode = dm.read_allocated_inode(inode_id)?;
    let logical_size = logical_file_size(&inode);
    if offset >= logical_size { return Ok(vec![]); }
    let mut buf = vec![0; to_read];
    let n = dm.read_at(inode_id, offset, &mut buf)?;
    buf.truncate(n);
    Ok(buf)
}
```

- Uses `fh` if provided, else resolves `nodeid` → `inode_id`.
- `logical_file_size()` handles encrypted non-seekable files (stored size = plaintext + 16-byte tag).
- `dm.read_at()` handles compression, encryption, seekable/non-seekable transparently.

### Write Path

```rust
pub fn write(&self, dm, nodeid, fh, offset, data, flags) -> Result<u32, i32> {
    if is_read_only(dm) { return Err(-EROFS); }
    let (inode_id, handle_flags) = fh != 0 ? handles.get(fh) : (nodeid_to_inode(nodeid), 0);
    let is_append = ((handle_flags | flags) & O_APPEND) != 0;
    if is_append {
        lock(append_lock);
        let inode = dm.read_allocated_inode(inode_id)?;
        offset = logical_file_size(&inode);
    } else {
        let inode = dm.read_allocated_inode(inode_id)?;
    }
    dm.write_data(inode_id, offset, data, compression_mode)?;
    Ok(data.len() as u32)
}
```

- Read-only check first.
- `O_APPEND` serializes via `append_lock`, computes offset from current logical size.
- `dm.write_data()` handles compression mode (`Auto`, `Always`, `Never`, `Stream`, `Seekable`), encryption, block allocation.

### Truncate (setattr size)

```rust
pub fn setattr_size(&self, dm, nodeid, new_size) -> Result<FuseAttrOut, i32> {
    if is_read_only(dm) { return Err(-EROFS); }
    let (inode_id, inode) = resolve_file_inode(dm, nodeid)?;
    if inode.mode == Directory { return Err(-EISDIR); }
    dm.truncate(inode_id, new_size)?;
    let updated = dm.read_inode(inode_id)?;
    build_attr_out(dm, inode_id, &updated)
}
```

### Flush / Fsync

```rust
pub fn flush(&self, dm, nodeid, fh) -> Result<(), i32> {
    if !is_read_only(dm) { dm.flush_async()?; }
    Ok(())
}

pub fn fsync(&self, dm, nodeid, fh, datasync) -> Result<(), i32> {
    if !is_read_only(dm) { dm.flush()?; }
    Ok(())
}
```

- `flush` → async flush (`msync(MS_ASYNC)` or equivalent).
- `fsync` → sync flush (`msync(MS_SYNC)` or `fdatasync`).
- No-op on read-only mounts.

## VFS Facade: OifsFuseFs

`OifsFuseFs` wraps `Arc<DiskManager>` + `OifsFuseState` and exposes:

### High-Level API (method-per-opcode)

| Method | FUSE Opcode |
|--------|-------------|
| `lookup(parent, name)` | LOOKUP |
| `getattr(nodeid)` | GETATTR |
| `setattr_size(nodeid, new_size)` | SETATTR |
| `mkdir(parent, name, mode)` | MKDIR |
| `unlink(parent, name)` | UNLINK |
| `rmdir(parent, name)` | RMDIR |
| `rename(parent, name, newparent, newname, flags)` | RENAME / RENAME2 |
| `open(nodeid, flags)` | OPEN |
| `create(parent, name, flags, mode)` | CREATE |
| `read(nodeid, fh, offset, size)` | READ |
| `write(nodeid, fh, offset, data, flags)` | WRITE |
| `flush(nodeid, fh)` | FLUSH |
| `fsync(nodeid, fh, datasync)` | FSYNC / FSYNCDIR |
| `release(nodeid, fh)` | RELEASE |
| `opendir(nodeid, flags)` | OPENDIR |
| `readdir(nodeid, fh, offset, max_bytes)` | READDIR |
| `releasedir(nodeid, fh)` | RELEASEDIR |
| `statfs(nodeid)` | STATFS |
| `access(nodeid, mask)` | ACCESS |
| `setxattr/getxattr/listxattr/removexattr` | XATTR stubs |

### Binary Frame Dispatcher

```rust
pub fn dispatch_frame(&self, request: &[u8]) -> Vec<u8>
pub fn dispatch_frame_for_platform(&self, request: &[u8], platform: FuseAbiPlatform) -> Vec<u8>
```

- Parses `FuseInHeader`, validates length, opcode.
- Dispatches to typed handlers, builds `FuseOutHeader` + body.
- Returns empty `Vec` for `FORGET`/`BATCH_FORGET`.
- Never panics — all bounds checked, malformed frames return `-EINVAL`.

### Transport Runners

| Method | Description |
|--------|-------------|
| `serve_fuse_fd(fd)` | Atomic packet device (`/dev/fuse`, `/dev/macfuseN`, `SOCK_DGRAM/SEQPACKET`) |
| `serve_fuse_fd_with_platform(fd, platform)` | Same with explicit ABI |
| `serve_stream(stream)` | Framed Unix stream (`UnixStream`) |
| `mount(mountpoint)` | Kernel mount (Linux: `fusermount3`; macOS: `mount_macfuse`) |

## Kani Formal Verification

The engine includes Kani proof harnesses:

```rust
#[cfg(kani)]
mod kani_proofs {
    #[kani::proof]
    fn proof_fuse_nodeid_inode_bijection_and_root_mapping() { ... }

    #[kani::proof]
    fn proof_fuse_dirent_align_and_record_bounds() { ... }

    #[kani::proof]
    fn proof_fuse_frame_header_parse_no_panic_and_bounds() { ... }
}
```

Proves:
1. **NodeID ↔ Inode bijection**: `inode_to_nodeid(0) = 1 (FUSE_ROOT_ID)`, `nodeid_to_inode(0) = None`, `nodeid_to_inode(1) = Some(0)`, round-trip for all `inode_id < u64::MAX`.
2. **Dirent alignment**: `fuse_dirent_align(24 + name_len)` always multiple of 8, `≥ unaligned`, `< unaligned + 8`, for `name_len ≤ 255`.
3. **Header parse safety**: `FuseInHeader::parse` never panics, rejects `< 40` bytes, rejects `declared_len != buf.len()`.

## Mount Options Summary

```rust
pub struct FuseMountOptions {
    pub read_only: bool,
    pub compression_mode: CompressionMode,
    pub uid: u32,
    pub gid: u32,
    pub attr_ttl_secs: u64,
    pub entry_ttl_secs: u64,
    pub allow_other: bool,
    pub abi_platform: FuseAbiPlatform,
    pub reject_macos_metadata: bool,
    pub normalize_nfc: bool,
    pub volname: Option<String>,
    pub max_write: u32,
}
```

| Option | Default | Effect |
|--------|---------|--------|
| `read_only` | `false` | `-EROFS` on all mutations |
| `compression_mode` | `Auto` | Write compression policy |
| `uid`/`gid` | `geteuid()`/`getegid()` | Reported in `FuseAttr` |
| `attr_ttl_secs` | `1` | Attribute cache TTL |
| `entry_ttl_secs` | `1` | Entry cache TTL |
| `allow_other` | `false` | `allow_other` mount option |
| `abi_platform` | `Linux` / `host()` | Wire structure layout |
| `reject_macos_metadata` | `true` | `-ENOENT` on Finder metadata |
| `normalize_nfc` | `true` | NFD→NFC filename normalization |
| `volname` | `None` | macOS volume name |
| `max_write` | `1 MiB` | Negotiated `max_write` cap |

### `FuseMountOptions::for_host_kernel()`

Returns defaults with `abi_platform = FuseAbiPlatform::host()` (macOS → `MacOs`, else `Linux`).

### `build_mount_options_for_os(target_os, effective_read_only)`

Produces OS-filtered `-o` option strings:

**Linux**: `fsname=oifs,default_permissions,subtype=oifs[,ro][,allow_other]`
**macOS**: `fsname=oifs,default_permissions,noappledouble,noapplexattr,local,iosize=<max_write>,volname=<name>[,ro][,allow_other]`

Strips macOS-only options on Linux to prevent `fusermount3` "unknown option" failures.
