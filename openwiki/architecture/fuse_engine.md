---
type: architecture
title: FUSE Engine
description: Pure-Rust FUSE kernel protocol engine implementing ABI v7.28 with cross-platform mount runners (Linux fuse3 and macOS macFUSE/FUSE-T), request/response handling, attribute caching, and mount options.
tags: [fuse, abi, kernel-protocol, mount, linux, macos, scm_rights, read-only, normalization, metadata-storm]
verified:
  - by: openwiki/0.9.0
    at: 2026-12-15T15:14:14.331Z
sources:
  - id: openwiki-source-062270e1dcd4de6ec5011c98
    resource: repo://src/fuse.rs
generated: { by: "openwiki/0.9.0", at: "2026-12-15T15:14:14.331Z" }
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

`OifsFuseState::dispatch_frame_for_platform` decodes the opcode, validates the payload, and delegates to typed operation methods (e.g., `lookup`, `getattr`, `read`, `write`). Each operation returns a `Result` mapped to a serialized `FuseOutHeader` + body, or an empty `Vec` for one-way notifications (`FUSE_FORGET`, `FUSE_BATCH_FORGET`). The dispatcher never panics on any input slice.

## Cross-Platform Mount Runners

### Linux (`mount_linux`)

1. **Primary path**: Spawns `fusermount3` (falling back to `fusermount`) with `_FUSE_COMMFD` + `SCM_RIGHTS` socketpair. The kernel opens `/dev/fuse`, passes the FD back over the socketpair, and the engine serves frames on it.
2. **Privileged fallback**: If `fusermount3`/`fusermount` unavailable or fails, attempts direct `open("/dev/fuse")` + `mount(2)` with `fuse.oifs` subtype, `fd=<N>`, `user_id`, `group_id`, `default_permissions`, and `allow_other` when requested.
3. Mount options always include `fsname=oifs`, `default_permissions`, `subtype=oifs`, plus `ro` when read-only and `allow_other` when requested.

### macOS (`mount_macos`)

1. Discovers installed backend via `discover_macos_fuse_backend()`:
   - `FUSE-T` (kext-free NFSv4 userspace daemon) → not supported for direct `/dev/macfuse` use
   - `macFUSE` (`/Library/Filesystems/macfuse.fs/Contents/Resources/mount_macfuse`)
   - `osxfuse` (`/Library/Filesystems/osxfuse.fs/Contents/Resources/mount_osxfuse`)
2. Uses `socketpair` + `SCM_RIGHTS` with environment variables:
   - `_FUSE_CALL_BY_LIB=1`, `_FUSE_COMMFD=<fd>`, `_FUSE_COMMVERS=2`, `_FUSE_DAEMON_PATH=<exe>`
3. Mount options include: `default_permissions`, `noappledouble`, `noapplexattr`, `local`, `iosize=<max_write>`, `volname=<name>`
4. If no macFUSE/osxfuse binary found, returns clear error with installation instructions.

## FuseHandleTable — Handle Multiplexing

The `FuseHandleTable` maps FUSE `fh` (u64) values to active `FuseFileHandle` entries (`inode_id`, `flags`, `is_dir`). It multiplexes thousands of handles over the single `DiskManager` image FD.

### Lock-Free Fast Path

- **256 SeqLock slots** (`SeqLockFuseHandleSlot`) provide wait-free `get(fh)` lookups with zero mutex/RWLock traffic
- Each slot stores `seq` (monotonic version), `fh`, `inode_id`, and packed `meta` (flags + is_dir)
- Write path: `seq` odd → update fields → `seq` even (release semantics)
- Read path: acquire `seq`, copy fields, re-check `seq` unchanged and even
- Fallback: `RwLock<FxHashMap<u64, FuseFileHandle>>` for insert/remove/invalidate

### Capacity & Limits

- Default max handles: 65,536 (`FUSE_DEFAULT_MAX_OPEN_HANDLES`)
- Configurable via `FuseMountOptions::max_open_handles`
- Exhaustion returns `-EMFILE` on `open`/`create`/`opendir`

```mermaid
flowchart LR
    Client["Kernel / VFS"] -->|FUSE_READ / FUSE_WRITE / ...| Dispatcher["dispatch_frame"]
    Dispatcher -->|fh| FastSlot["SeqLock fast_slot(fh)"]
    FastSlot -. hit .-> Handle["FuseFileHandle { inode_id, flags, is_dir }"]
    FastSlot -. miss .-> Map["RwLock<FxHashMap<u64, FuseFileHandle>>"]
    Map --> Handle
    Handle --> Disk["DiskManager (single .img FD)"]
```

## Read-Only Enforcement

Read-only enforcement is **centralized and exhaustive**:

```rust
fn is_read_only(&self, dm: &DiskManager) -> bool {
    dm.is_read_only() || self.options.read_only
}
```

Every mutating entry point checks this **before any disk operation**:

| Operation | Read-Only Check Location |
|-----------|-------------------------|
| `mkdir` | `OifsFuseState::mkdir` line 1 |
| `unlink` | `OifsFuseState::unlink` line 1 |
| `rmdir` | `OifsFuseState::rmdir` line 1 |
| `rename` | `OifsFuseState::rename` line 1 |
| `open` (write flags) | `open_flags_request_write(flags)` |
| `create` | `OifsFuseState::create` line 1 |
| `write` | `OifsFuseState::write` line 1 |
| `setattr` (size) | `OifsFuseState::setattr_size` line 1 |
| `setxattr` | `OifsFuseState::setxattr` line 1 |
| `removexattr` | `OifsFuseState::removexattr` line 1 |
| `access` (W_OK) | `OifsFuseState::access` |
| `flush`/`fsync` | Only flush if **not** read-only |

**Result**: Zero disk writes occur when either `DiskManager::is_read_only()` (physical image opened read-only) or `FuseMountOptions::read_only` (logical mount flag) is true. All mutating operations return `-EROFS` immediately.

## Dynamic max_write Negotiation

During `FUSE_INIT`, the engine negotiates `max_write` based on kernel capabilities:

```rust
pub fn negotiate_max_write(
    requested: u32,
    init_flags: u32,
    platform: FuseAbiPlatform,
    page_size: u32,
    linux_max_pages_limit: u32,
) -> (u32, u16)
```

### Linux Negotiation Logic

| Kernel Version | `init_flags` | Cap Formula | Example (4 KiB pages) |
|----------------|--------------|-------------|----------------------|
| < 4.20 | `FUSE_MAX_PAGES` **not** set | `32 * page_size` (hard cap) | 128 KiB (`FUSE_LEGACY_MAX_WRITE`) |
| 4.20 – 6.12 | `FUSE_MAX_PAGES` set, no `/sys/module/fuse/parameters/max_pages_limit` | `256 * page_size` (kernel default) | 1 MiB |
| 6.13+ | `FUSE_MAX_PAGES` set, reads `max_pages_limit` (default 256, max 1024) | `max_pages_limit * page_size` | 1–4 MiB |

### macOS Negotiation Logic

| Condition | Cap |
|-----------|-----|
| `FUSE_BIG_WRITES` **not** set | 4 KiB (`FUSE_MIN_MAX_WRITE`) |
| `FUSE_BIG_WRITES` set | `requested` (up to `FUSE_MAX_SUPPORTED_WRITE` = 4 MiB) |

The negotiated `max_write` is stored in `AtomicU32` and used for:
- `FuseInitOut.max_write` reply to kernel
- Per-request `FUSE_READ`/`FUSE_WRITE` size clamping
- macOS `iosize=` mount option

## UTF-8 NFD → NFC Normalization

macOS APFS/Finder emits filenames in **NFD (decomposed)** form (e.g., `e` + `´` as separate code points). OIFS directory indices store **NFC (composed)** form for Linux compatibility.

### Implementation

```rust
pub fn normalize_filename_nfc(name: &str) -> Cow<'_, str>
```

- Zero-allocation fast path for ASCII and already-composed strings
- Canonical composition for:
  - **Korean Hangul Jamo**: `L + V → LV`, `LV + T → LVT`
  - **Japanese Kana**: dakuten (`U+3099`), handakuten (`U+309A`)
  - **Latin/European/Cyrillic** combining diacritics (grave, acute, circumflex, tilde, macron, breve, dot above, diaeresis, ring above, double acute, caron, cedilla, ogonek)
- Enabled by default (`FuseMountOptions::normalize_nfc = true`)

## macOS Finder Metadata Storm Protection

macOS Finder aggressively creates hidden metadata files that cause churn in OIFS containers:

```
.DS_Store         ._* (AppleDouble)
.Spotlight-V100   .Trashes
.fseventsd        .TemporaryItems
```

### Fast Reject

```rust
pub fn is_macos_metadata_filename(name: &str) -> bool {
    name.starts_with("._")
        || matches!(name, ".DS_Store" | ".Spotlight-V100" | ".Trashes" | ".fseventsd" | ".TemporaryItems")
}
```

When `FuseMountOptions::reject_macos_metadata = true` (default), all operations on these names return `-ENOENT` **before** any disk lookup.

**Extended attribute operations** on macOS return `-ENOATTR` (via `platform.enodata_errno()`) rather than `-ENOSYS` or `-EINVAL`. This prevents Finder from retrying xattr operations in a loop. On Linux, missing xattrs return `-ENODATA`. The engine does not return `-ENOTSUP` for xattr operations; it returns the platform-standard "attribute not found" error code.

## Directory Snapshot Cache

`DirSnapshotCache` (capacity 8) caches sorted directory entries keyed by `(dir_id, write_gen, size, modified_at)`. On `readdir`:

1. Look up snapshot by key → instant hit if directory unchanged
2. On miss: `DiskManager::list_dir`, sort by name, wrap in `Arc<[(String, u64)]>`, cache
3. Iterate with 8-byte-aligned `fuse_dirent` encoding, respecting `offset` and `max_bytes` budget (1 MiB cap)

Parent directory (`..`) entries use `ParentIndex` to resolve the correct parent `nodeid`, falling back to `FUSE_ROOT_ID` if parent inode deallocated.

## Extended Attributes (xattr)

OIFS does not support user-defined extended attributes. The xattr operations return platform-standard "attribute not found" errors:

| Operation | Read-Only | Error (Linux) | Error (macOS) |
|-----------|-----------|---------------|---------------|
| `setxattr` | Yes | `-ENODATA` | `-ENOATTR` (`-EROFS` if read-only) |
| `getxattr` | N/A | `-ENODATA` | `-ENOATTR` |
| `listxattr` | N/A | `-ENODATA` | `-ENOATTR` |
| `removexattr` | Yes | `-ENODATA` | `-ENOATTR` (`-EROFS` if read-only) |

These are returned via `FuseAbiPlatform::enodata_errno()` which maps to `-libc::ENODATA` (61) on Linux and `-libc::ENOATTR` (93) on macOS. This prevents Finder from entering retry loops that would occur with `-ENOSYS` or `-EINVAL`.

## FUSE_INIT Handshake

`handle_init` processes the kernel's `FuseInitIn`:

1. Reject if `major < 7` (`-EPROTO`)
2. Cap minor to `28`
3. Cap `max_readahead` to 1 MiB
4. Negotiate flags: `FUSE_ASYNC_READ | FUSE_BIG_WRITES | FUSE_ATOMIC_O_TRUNC | FUSE_MAX_PAGES`
5. Call `negotiate_max_write` → store in `max_write` atomic
6. Reply `FuseInitOut` with:
   - `max_background: 16`, `congestion_threshold: 12`
   - `max_write` (negotiated)
   - `time_gran: 1_000_000_000` (1 ns)
   - `max_pages` (Linux only, derived from `max_write / page_size`)
   - `map_alignment: 0`

## Stream & Packet Device Servers

### `serve_fuse_fd` (Packet Device)

For Linux `/dev/fuse`, macOS `/dev/macfuseN`, or `AF_UNIX` `SOCK_DGRAM/SOCK_SEQPACKET`:

```rust
loop {
    let n = read(fd, buf, buf_len);  // buf_len = max_write + 4 KiB
    if n <= 0 { handle EINTR/EAGAIN/ENOENT/ENODEV/EOF }
    let resp = dispatch_frame_for_platform(&buf[..n], platform);
    if !resp.is_empty() { write(fd, resp) with EINTR retry }
    if opcode == FUSE_DESTROY { return Ok(()) }
}
```

### `serve_stream` (Unix Stream)

For `AF_UNIX` `SOCK_STREAM` (e.g., IPC tests):
- Reads exact 40-byte header first (`FuseInHeader::parse_prefix`)
- Allocates frame incrementally in 64 KiB chunks (bounded by 16 MiB max frame)
- 30 s read/write timeouts

## Kani Formal Verification

The engine includes three Kani proof harnesses:

1. **`proof_fuse_nodeid_inode_bijection_and_root_mapping`**: `inode_to_nodeid` / `nodeid_to_inode` form a strict bijection; root `0 ↔ 1`; `u64::MAX` rejected
2. **`proof_fuse_dirent_align_and_record_bounds`**: `fuse_dirent_align` never overflows for `name_len ≤ 255`, always multiple of 8, within `[unaligned, unaligned+8)`
3. **`proof_fuse_frame_header_parse_no_panic_and_bounds`**: `FuseInHeader::parse` never panics on any 64-byte buffer; rejects `< 40` bytes; rejects `header.len != buf.len()`

## Configuration (FuseMountOptions)

| Option | Default | Description |
|--------|---------|-------------|
| `read_only` | `false` | Enforce `-EROFS` on all mutations |
| `compression_mode` | `Auto` | Write compression policy |
| `uid` / `gid` | `geteuid()` / `getegid()` | Owner reported in `FuseAttr` |
| `attr_ttl_secs` | `1` | `attr_valid` TTL (seconds) |
| `entry_ttl_secs` | `1` | `entry_valid` TTL (seconds) |
| `allow_other` | `false` | Pass `allow_other` mount option |
| `abi_platform` | `Linux` / `MacOs` (host) | Wire ABI layout |
| `reject_macos_metadata` | `true` | Fast-reject Finder metadata files |
| `normalize_nfc` | `true` | NFD→NFC filename normalization |
| `volname` | `None` | macOS volume display name |
| `max_write` | `1 MiB` | Requested max write payload (clamped 4 KiB–4 MiB) |
| `max_open_handles` | `65,536` | Concurrent FUSE handle limit |

## Error Mapping

`disk_error_to_errno` translates `DiskManagerError` → negative POSIX `errno`:

| DiskManagerError | errno |
|------------------|-------|
| `ReadOnly` | `-EROFS` |
| `Allocator::NoSpace` | `-ENOSPC` |
| `Io(NotFound)` | `-ENOENT` (or `-ESTALE` on active handle/nodeid) |
| `Io(AlreadyExists)` | `-EEXIST` |
| `Io(PermissionDenied)` | `-EACCES` |
| `Io(InvalidInput)` with "too large" | `-ENAMETOOLONG` |
| `Io(InvalidInput)` other | `-EINVAL` |
| `Io(OutOfMemory)` | `-ENOMEM` |
| Directory not empty | `-ENOTEMPTY` |
| Not a directory | `-ENOTDIR` |
| Is a directory / cannot truncate dir | `-EISDIR` |
| `PasswordRequired` / `DecryptionFailed` | `-EACCES` |
| Other / unknown | `-EIO` |

## Related Pages

- [Concurrency and Session](../architecture/concurrency_and_session.md) — Session modes, IPC, and Master/Proxy coordination
- [Disk Manager and Persistence](../architecture/disk_manager_and_persistence.md) — Single-FD image backing, allocator, and encryption
- [Overview](../architecture/overview.md) — System-wide architecture
- [Basic Operations](../workflows/basic_operations.md) — Mount, read, write, and unmount workflows
