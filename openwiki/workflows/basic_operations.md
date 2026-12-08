---
type: "Reference"
title: "Basic Filesystem Operations"
description: "End-to-end workflows: create/mount image, file/directory CRUD, read/write, metadata ops, unmount. Covers CLI, FUSE, NFS, and FFI paths."
tags: ["workflow", "cli", "api", "session", "error-handling", "atomicity", "crud", "fuse", "nfs", "ffi"]
verified:
  - by: openwiki/0.9.0
    at: 2026-12-08T19:50:59.331Z
sources:
  - id: openwiki-source-c4c0d1a8305275c15968c047
    resource: repo://src/bin/oifs.rs
generated: { by: "openwiki/0.9.0", at: "2026-12-08T19:50:59.331Z" }
---

# Basic Filesystem Operations

This guide documents the end-to-end flows for core filesystem operations in OIFS, covering **four access methods**:

| Method | Entry Point | Transport | Use Case |
|--------|-------------|-----------|----------|
| **CLI** | `oifs` binary | Direct, UDS, or TCP | Scripts, CI/CD, one-off commands |
| **FUSE** | `oifs mount` / `OifsFuseFs` | `/dev/fuse` (Linux) / `macFUSE` (macOS) | Native OS mount, POSIX apps |
| **NFS v3** | `oifs mount --backend nfs` / `OifsNfsFs` | Loopback TCP (`127.0.0.1:<port>`) | macOS native mount, containers, no-FUSE envs |
| **FFI (C ABI)** | `oifs_open` / `oifs_*` | In-process `mmap` or `FileIo` | Language bindings, embedded, hot paths |

All methods share the same on-disk format and `DiskManager` operation semantics. The difference is the **session mode** (Standalone / Local IPC / Network) and the **protocol layer** above `DiskManager`.

---

## Session Modes (Underlying Transport)

> The session mode is orthogonal to the access method. FUSE, NFS, and FFI can run in any mode; the CLI `--ipc` / `--network` flags control this.

| Mode | Entry Point | Transport | Typical Use |
|------|-------------|-----------|-------------|
| **Standalone** | `OifsSession::open` / `oifs` (no flags) | Direct `mmap` (or `FileIo`) | Single process, zero overhead |
| **Local (Master)** | `OifsSession::open_local` / `oifs --ipc` | Unix Domain Socket in `/tmp/oifs-<hash>.sock` | Multi-process on same host |
| **Network (Master)** | `OifsSession::open_network` / `oifs --network` | TCP via rendezvous file `.image.master` | Multi-node / NFS / Lustre clusters |
| **Remote (Client)** | Auto-detected when Master exists | UDS or TCP to Master | Additional processes attaching to open image |

### Mode Selection Examples

```rust
use oifs::{OifsSession, SessionMode};

// Standalone (default)
let session = OifsSession::open("disk.img", 10 * 1024 * 1024)?;

// Local IPC (UDS in /tmp)
let session = OifsSession::open_local("disk.img", 10 * 1024 * 1024)?;

// Network (TCP + rendezvous file)
let session = OifsSession::open_network("disk.img", 10 * 1024 * 1024, None)?;

// Encrypted variants
let session = OifsSession::open_with_password("disk.img", 10 * 1024 * 1024, Some("pwd"))?;
let session = OifsSession::open_local_with_password("disk.img", 10 * 1024 * 1024, Some("pwd"))?;
let session = OifsSession::open_network_with_password("disk.img", 10 * 1024 * 1024, None, Some("pwd"))?;

// Journaled variants (WAL enabled)
let session = OifsSession::open_journaled("disk.img", 10 * 1024 * 1024)?;
let session = OifsSession::open_journaled_local("disk.img", 10 * 1024 * 1024)?;
```

```bash
# CLI flags
oifs -i disk.img create --size 10                    # Standalone
oifs -i disk.img --ipc create --size 10              # Local IPC
oifs -i disk.img --network create --size 10          # Network
oifs -i disk.img --network --bind 0.0.0.0:9050 create --size 10  # Network with bind addr
```

---

## Creating a Filesystem Image

### CLI

```bash
# Create a 10 MB unencrypted image
oifs -i disk.img create --size 10

# Create with metadata journaling (WAL)
oifs -i disk.img create --size 10 --journal

# Create encrypted (prompts for password)
oifs -i disk.img create --size 10 --encrypt

# Create encrypted with journaling
oifs -i disk.img create --size 10 --encrypt --journal

# Non-interactive password via env (CI/CD safe)
OIFS_PASSWORD=secret oifs -i disk.img create --size 10 --encrypt --json

# Specify cipher (default: XChaCha20-Poly1305 v3)
oifs -i disk.img create --size 10 --encrypt --cipher xchacha20-poly1305-v3
```

**Exit codes**: `0` success, `1` error (image exists, invalid size, password mismatch, I/O error).
**JSON output**: `--json` emits `{"ok":true,"message":"Filesystem created","journal":true}`.

### FFI (C ABI)

```c
#include <oifs.h>

// Standalone create + open
OIFSHandle* h = oifs_open("disk.img", 10 * 1024 * 1024);
if (!h) { fprintf(stderr, "Error: %s\n", oifs_last_error(NULL, buf, sizeof(buf))); }

// Encrypted create
OIFSHandle* h = oifs_open_with_password("disk.img", 10 * 1024 * 1024, "mypassword");
if (!h) { /* handle error */ }

// Advanced options (cipher, Argon2 params, journaling, storage mode)
OIFSHandle* h = oifs_open_with_cipher("disk.img", 10 * 1024 * 1024,
    "mypassword", OIFS_CIPHER_XCHACHA20_POLY1305_V3,
    1 /*journal*/, 0 /*Mmap*/, 65536 /*argon2 m_cost_kib*/, 3 /*t_cost*/, 1 /*p_cost*/);
```

**Error handling**: Functions return `NULL` / `-1` on failure; call `oifs_last_error(handle, buf, buf_size)` for details.

### Rust API (Session)

```rust
use oifs::{OifsSession, SessionMode};

// Standalone
let session = OifsSession::open("disk.img", 10_000_000)?;

// Encrypted
let session = OifsSession::create_encrypted("disk.img", 10_000_000, "password")?;

// Journaled + encrypted with explicit cipher
use oifs::encryption::EncryptionCipher;
let session = OifsSession::create_encrypted_with_cipher(
    "disk.img", 10_000_000, SessionMode::Standalone, "password", true, EncryptionCipher::default()
)?;
```

---

## Opening / Attaching to an Existing Image

### CLI (Implicit Open)

Most CLI commands open the image automatically:

```bash
oifs -i disk.img put file.txt              # Opens in Standalone
oifs -i disk.img --ipc put file.txt        # Opens/attaches via Local IPC
oifs -i disk.img --network put file.txt    # Opens/attaches via Network
```

### FFI

```c
// Opens existing or creates new (Standalone)
OIFSHandle* h = oifs_get_or_open("disk.img", 10 * 1024 * 1024);

// Opens existing encrypted
OIFSHandle* h = oifs_get_or_open_with_password("disk.img", 10 * 1024 * 1024, "password");

// Read-only open (no password for encrypted)
OIFSHandle* h = oifs_open_read_only("disk.img");
```

### Rust Session

```rust
use oifs::{OifsSession, SessionMode};

// Standalone
let session = OifsSession::open("disk.img", 0)?;  // 0 = use existing size

// Local IPC (attaches to existing Master or becomes Master)
let session = OifsSession::open_local("disk.img", 0)?;

// Network
let session = OifsSession::open_network("disk.img", 0, None)?;

// Encrypted
let session = OifsSession::open_with_password("disk.img", 0, Some("password"))?;
```

---

## File & Directory CRUD

### Create File

| Method | Call |
|--------|------|
| **CLI** | `oifs -i disk.img put host_file.txt [remote_name]` |
| **CLI (atomic create+write)** | `oifs -i disk.img append remote_name --content "data" --no-newline` |
| **FUSE** | `open(path, O_CREAT|O_EXCL|O_WRONLY, 0644)` |
| **NFS** | `CREATE` RPC (exclusive) |
| **FFI** | `oifs_create_file_with_data(handle, "path/to/file", data, len, OIFS_COMPRESSION_AUTO)` |
| **Rust Session** | `session.create_file(parent_inode, "name")?` then `session.write_data(inode_id, 0, data, CompressionMode::Auto)?` |
| **Rust (atomic)** | `session.create_file_with_data(parent_inode, "name", data, CompressionMode::Auto, FilterConfig::none())?` |

**CLI Example**:
```bash
oifs -i disk.img put ./local.txt docs/remote.txt
# Creates directories as needed; defaults to CompressionMode::Auto
```

**FFI Example**:
```c
// Create empty file
int rc = oifs_create_file(handle, "docs/new.txt");  // returns 0 on success, -1 on error (EEXIST, ENOTDIR, EROFS)

// Atomic create + write with compression policy
int rc = oifs_create_file_with_data(handle, "docs/new.txt", payload, payload_len, OIFS_COMPRESSION_AUTO);
// Compression policies: OIFS_COMPRESSION_AUTO, OIFS_COMPRESSION_ALWAYS, OIFS_COMPRESSION_NEVER, OIFS_COMPRESSION_SEEKABLE_64K
```

**Error codes**: `EEXIST` (file exists), `ENOTDIR` (parent not directory), `EROFS` (read-only mount), `ENOSPC` (out of space), `EINVAL` (invalid filename).

### Create Directory

| Method | Call |
|--------|------|
| **CLI** | `oifs -i disk.img mkdir dir_name` |
| **FUSE** | `mkdir(path, 0755)` |
| **NFS** | `MKDIR` RPC |
| **FFI** | `oifs_mkdir(handle, "path/to/dir")` |
| **Rust Session** | `session.create_directory(parent_inode, "name")?` |

```bash
oifs -i disk.img mkdir docs/subdir
```

```c
int rc = oifs_mkdir(handle, "docs/subdir");  // 0 success, -1 error (EEXIST, ENOTDIR, EROFS)
```

### Lookup / Open

| Method | Call |
|--------|------|
| **CLI** | `oifs -i disk.img stat path` |
| **FUSE** | `open(path, O_RDONLY)` → `getattr` |
| **NFS** | `LOOKUP` RPC |
| **FFI** | `oifs_resolve_path(handle, "path")` → returns `inode_id` (i64) or `-1` |
| **Rust Session** | `session.lookup(parent_inode, "name")?` or `session.resolve_path("path/to/file")?` |

```c
int64_t inode_id = oifs_resolve_path(handle, "docs/file.txt");
if (inode_id < 0) { /* ENOENT, ENOTDIR, EACCES */ }
```

### Read File

| Method | Call |
|--------|------|
| **CLI** | `oifs -i disk.img get remote_name [host_path]` → writes to file |
| **CLI (stdout)** | `oifs -i disk.img cat remote_name` → prints to stdout |
| **FUSE** | `read(fh, buf, size, offset)` |
| **NFS** | `READ` RPC |
| **FFI** | `oifs_read_at(handle, "path", offset, buf, buf_size)` → returns bytes read or `-1` |
| **FFI (whole file)** | `oifs_read_file(handle, "path", buf, buf_size)` |
| **Rust Session** | `session.read_data(inode_id)?` or `session.read_at(inode_id, offset, &mut buf)?` |

```bash
# CLI: write to file
oifs -i disk.img get docs/file.txt ./out.txt

# CLI: cat to stdout
oifs -i disk.img cat docs/file.txt
```

```c
// Positional read
char buf[4096];
int64_t n = oifs_read_at(handle, "docs/file.txt", 0, buf, sizeof(buf));
if (n < 0) { /* ENOENT, EISDIR, EIO */ }

// Whole file (convenience)
int64_t n = oifs_read_file(handle, "docs/file.txt", buf, sizeof(buf));
```

**FFI Batch Read** (single lock, multiple reads):
```c
OIFSReadBatchItem items[3] = {
    {.inode_id = 123, .offset = 0, .buf = buf1, .buf_size = 4096},
    {.inode_id = 123, .offset = 4096, .buf = buf2, .buf_size = 4096},
    {.inode_id = 456, .offset = 0, .buf = buf3, .buf_size = 4096},
};
int64_t results[3];
int64_t count = oifs_read_at_batch(handle, items, 3, results);
// results[i] = bytes read or negative errno
```

### Write File

| Method | Call |
|--------|------|
| **CLI** | `oifs -i disk.img put host_file.txt [remote_name]` (overwrites) |
| **CLI (append)** | `oifs -i disk.img append remote_name --content "data" [--no-newline]` |
| **FUSE** | `write(fh, buf, size, offset)` |
| **NFS** | `WRITE` RPC |
| **FFI** | `oifs_write_file(handle, "path", offset, data, len, policy)` |
| **FFI (policy)** | `oifs_write_file_with_policy(handle, "path", offset, data, len, policy, flags)` |
| **Rust Session** | `session.write_data(inode_id, offset, data, CompressionMode::Auto)?` |

```bash
# Overwrite (or create)
oifs -i disk.img put ./new_content.txt docs/file.txt

# Append
oifs -i disk.img append docs/log.txt --content "new line"
oifs -i disk.img append docs/log.txt --content "no newline" --no-newline
```

```c
// Simple write (offset 0 = overwrite from start)
int rc = oifs_write_file(handle, "docs/file.txt", 0, payload, payload_len, OIFS_COMPRESSION_AUTO);

// With explicit policy and flags (O_APPEND, etc.)
int rc = oifs_write_file_with_policy(handle, "docs/file.txt", 0, payload, payload_len,
    OIFS_COMPRESSION_AUTO, 0);  // flags: bit 0 = O_APPEND
```

**Write policies**: `OIFS_COMPRESSION_AUTO` (default), `OIFS_COMPRESSION_ALWAYS`, `OIFS_COMPRESSION_NEVER`, `OIFS_COMPRESSION_SEEKABLE_64K`.

**Error codes**: `ENOSPC`, `EROFS`, `EISDIR` (target is directory), `EFBIG` (offset+len overflow), `EINVAL` (invalid path).

### Delete / Remove

| Method | Call |
|--------|------|
| **CLI (file)** | `oifs -i disk.img rm path` |
| **CLI (dir, recursive)** | `oifs -i disk.img rm path --recursive` |
| **FUSE** | `unlink(path)` / `rmdir(path)` |
| **NFS** | `REMOVE` / `RMDIR` RPC |
| **FFI** | `oifs_delete_file(handle, "path")` (file or empty dir) |
| **Rust Session** | `session.delete_file(parent_inode, "name")?` |

```bash
oifs -i disk.img rm docs/old.txt
oifs -i disk.img rm docs/empty_dir --recursive
```

```c
int rc = oifs_delete_file(handle, "docs/old.txt");  // 0 success, -1 error (ENOENT, ENOTEMPTY, EISDIR, EROFS)
```

**Note**: Non-empty directory requires `--recursive` (CLI) or recursive traversal + delete (API). Root directory is protected.

### Rename / Move

| Method | Call |
|--------|------|
| **CLI** | Not directly exposed (use FUSE/NFS/FFI) |
| **FUSE** | `rename(oldpath, newpath)` (flags: `RENAME_NOREPLACE`) |
| **NFS** | `RENAME` RPC |
| **FFI** | `oifs_rename(handle, "old/path", "new/path", flags)` |
| **Rust Session** | `session.rename(old_parent, "old", new_parent, "new", flags)?` |

```c
// flags: 0 = replace if exists, 1 = RENAME_NOREPLACE (fail if dest exists)
int rc = oifs_rename(handle, "docs/old.txt", "docs/new.txt", 0);
```

---

## Metadata Operations

### Stat / Info

| Method | Call |
|--------|------|
| **CLI** | `oifs -i disk.img stat path` |
| **CLI (image info)** | `oifs -i disk.img info` |
| **FUSE** | `getattr` |
| **NFS** | `GETATTR` RPC |
| **FFI** | `oifs_stat(handle, "path", &out_stat)` |
| **Rust Session** | `session.read_inode(inode_id)?` |

```bash
oifs -i disk.img stat docs/file.txt
# Output: Path, Inode, Type, Size, Compressed Size, Encrypted, Seekable 64K, Created, Modified

oifs -i disk.img info
# Output: Block Size, Total Blocks, Inode Capacity, Encryption, Cipher, Keyslots, Journaled, Read-Only
```

```c
OIFSStat st;
int rc = oifs_stat(handle, "docs/file.txt", &st);
// st.inode_id, st.kind (OIFS_STAT_FILE/OIFS_STAT_DIR), st.size, st.compressed_size,
// st.encrypted, st.seekable_64k, st.created_at, st.modified_at (Unix timestamps)
```

### Truncate

| Method | Call |
|--------|------|
| **CLI** | `oifs -i disk.img truncate path size` |
| **FUSE** | `ftruncate(fd, size)` / `setattr` with size |
| **NFS** | `SETATTR` with size |
| **FFI** | `oifs_truncate_file(handle, "path", new_size)` |
| **Rust Session** | `session.truncate(inode_id, new_size)?` or `session.truncate_path("path", new_size)?` |

```bash
oifs -i disk.img truncate docs/file.txt 1024
```

```c
int rc = oifs_truncate_file(handle, "docs/file.txt", 1024);  // 0 success, -1 error
```

### Flush / Sync

| Method | Call |
|--------|------|
| **CLI** | Automatic on command completion; `--json` commands flush |
| **FUSE** | `fsync(fd, 0)` / `flush` |
| **NFS** | `COMMIT` RPC |
| **FFI** | `oifs_flush(handle)` (async) / `oifs_flush_async` + `oifs_async_wait` |
| **Rust Session** | `session.flush()?` |

```c
int rc = oifs_flush(handle);  // synchronous
// Or async:
OIFSAsyncFuture* fut = oifs_flush_async(handle);
int64_t rc = oifs_async_wait(fut);
oifs_async_free(fut);
```

---

## Directory Listing

| Method | Call |
|--------|------|
| **CLI** | `oifs -i disk.img ls [path] [--recursive]` |
| **FUSE** | `readdir` / `readdirplus` |
| **NFS** | `READDIR` / `READDIRPLUS` RPC |
| **FFI** | `oifs_ls(handle, callback, user_data)` (callback per entry) |
| **FFI (dir by inode)** | `oifs_ls_dir(handle, dir_inode_id, callback, user_data)` |
| **Rust Session** | `session.list_dir(dir_inode_id)?` |

```bash
# Non-recursive
oifs -i disk.img ls
oifs -i disk.img ls docs/

# Recursive
oifs -i disk.img ls --recursive
```

```c
// Callback signature: void cb(const char* name, uint64_t size, uint64_t mtime, void* user_data)
void my_cb(const char* name, uint64_t size, uint64_t mtime, void* user_data) {
    printf("%s  %lu  %lu\n", name, size, mtime);
}
int rc = oifs_ls(handle, my_cb, NULL);  // lists root
int rc = oifs_ls_dir(handle, 123, my_cb, NULL);  // lists directory inode 123
```

---

## Mounting (FUSE & NFS)

### FUSE Mount

```bash
# Foreground (blocks until unmount)
oifs -i disk.img mount /mnt/point

# Background (daemonizes)
oifs -i disk.img mount /mnt/point --background

# Read-only
oifs -i disk.img --read-only mount /mnt/point

# Allow other users (requires user_allow_other in /etc/fuse.conf)
oifs -i disk.img mount /mnt/point --allow-other
```

**Unmount**:
```bash
# Linux
fusermount3 -u /mnt/point
# or
umount /mnt/point

# macOS
umount /mnt/point
```

### NFS v3 Mount (Loopback)

```bash
# macOS (default backend) / Linux
oifs -i disk.img mount /mnt/point --backend nfs

# Read-only
oifs -i disk.img --read-only mount /mnt/point --backend nfs

# Custom port
oifs -i disk.img mount /mnt/point --backend nfs --port 2049

# Allow other users
oifs -i disk.img mount /mnt/point --backend nfs --allow-other
```

**NFS Notes**:
- Runs on `127.0.0.1:<port>` (default 2049, auto-assign if busy).
- `MOUNT v3` + `NFS v3` multiplexed on one TCP port, no `rpcbind` needed.
- Stateless 16-byte file handles: `[fs_generation: u64 LE, inode_id: u64 LE]`.
- Auto-seals after first successful `MNTPROC3_MNT` (prevents handle minting by other local processes).
- macOS: built-in `mount_nfs` used; enforces AUTH_SYS UID checks.

**Unmount**:
```bash
umount /mnt/point
# Server shuts down automatically on client unmount (if foreground) or via SIGTERM
```

### Programmatic FUSE/NFS (Rust)

```rust
use oifs::fuse::{OifsFuseFs, FuseMountOptions};
use oifs::nfs::{OifsNfsFs, NfsMountOptions, mount_and_serve_nfs};
use std::sync::Arc;

// FUSE
let session = OifsSession::open("disk.img", 0)?;
let dm = match session {
    OifsSession::Direct { dm, .. } => dm,
    _ => panic!("FUSE requires Direct session"),
};
let opts = FuseMountOptions::for_host_kernel();
opts.read_only = false;
opts.allow_other = true;
let fuse_fs = OifsFuseFs::from_arc(dm.clone(), opts);
fuse_fs.mount("/mnt/point")?;

// NFS
let nfs_opts = NfsMountOptions {
    read_only: false,
    port: 0,  // auto
    allow_other: true,
    ..Default::default()
};
let nfs_fs = OifsNfsFs::from_arc(dm.clone(), nfs_opts);
let shutdown = Arc::new(std::sync::atomic::AtomicBool::new(false));
mount_and_serve_nfs(dm, "/mnt/point", nfs_opts, Some(shutdown))?;
```

---

## FFI Advanced: Async & Batch Operations

### Async Read / Write

```c
// Async read
OIFSAsyncFuture* fut = oifs_read_at_async(handle, inode_id, offset, buf, buf_size);
int64_t rc = oifs_async_wait(fut);  // blocks until complete
oifs_async_free(fut);

// Async write
OIFSAsyncFuture* fut = oifs_write_file_async(handle, "path", offset, data, len, OIFS_COMPRESSION_AUTO);
int64_t rc = oifs_async_wait(fut);
oifs_async_free(fut);

// Poll without blocking
int ready = oifs_async_poll(fut);  // 1 = ready, 0 = not ready, -1 = error
```

### Async Create File with Data

```c
OIFSAsyncFuture* fut = oifs_create_file_with_data_async(handle, "path", data, len, OIFS_COMPRESSION_AUTO);
int64_t inode_id = oifs_async_wait(fut);  // returns inode_id on success
oifs_async_free(fut);
```

### Callback-Based Async (Completion Callbacks)

```c
void on_read_done(int64_t status, void* user_data) {
    if (status >= 0) printf("Read %ld bytes\n", status);
    else fprintf(stderr, "Read error: %ld\n", status);
    // user_data points to your context
}

OIFSAsyncFuture* fut = oifs_read_at_async_cb(handle, inode_id, offset, buf, buf_size, on_read_done, my_context);
// Returns immediately; callback invoked on completion
// Must still call oifs_async_free(fut) when done
```

### Write Batch (Atomic Multi-Operation)

```c
OIFSWriteBatch* batch = oifs_batch_begin(handle);

// Add operations
oifs_batch_create_file_with_data(batch, "file1.txt", data1, len1, OIFS_COMPRESSION_AUTO);
oifs_batch_mkdir(batch, "subdir");
oifs_batch_create_file_with_data(batch, "subdir/file2.txt", data2, len2, OIFS_COMPRESSION_AUTO);
oifs_batch_delete(batch, "old_file.txt");
oifs_batch_rename(batch, "old_name.txt", "new_name.txt", 0);

// Commit atomically (single WAL transaction on journaled images)
OIFSBatchCommitResult result;
int rc = oifs_batch_commit(batch, &result);
// result.files_created, result.dirs_created, result.files_deleted, result.bytes_written
oifs_batch_free(batch);  // safe even after commit
```

---

## Error Handling Summary

### Common Error Codes (POSIX errno)

| Code | Meaning | Typical Cause |
|------|---------|---------------|
| `ENOENT` | No such file/directory | Path component missing |
| `EEXIST` | File exists | Create with `O_EXCL`, mkdir existing |
| `ENOTDIR` | Not a directory | Parent component is file |
| `EISDIR` | Is a directory | Read/write on directory inode |
| `EROFS` | Read-only filesystem | `--read-only` mount, encrypted image opened without password |
| `ENOSPC` | No space left | Image full, `auto_grow` disabled |
| `EINVAL` | Invalid argument | Bad filename, offset overflow, unknown flag |
| `EACCES` / `EPERM` | Permission denied | NFS AUTH_SYS UID mismatch, FUSE `allow_other` missing |
| `EBADF` | Bad file descriptor | Invalid FUSE/NFS handle |
| `ESTALE` | Stale file handle | NFS handle from previous mount generation |
| `ENOTEMPTY` | Directory not empty | `rmdir` / `RMDIR` on non-empty dir |
| `EFBIG` | File too large | Write beyond max file size |
| `EIO` | I/O error | Disk corruption, encryption failure |

### CLI Error Handling

- Exit code `0` = success, `1` = failure.
- `--json` mode: `{"ok":false,"error":"message"}` on failure.
- Human-readable errors to stderr otherwise.

### FFI Error Handling

```c
// All functions return error indicator (NULL, -1, etc.)
// Retrieve last error:
char errbuf[256];
oifs_last_error(handle, errbuf, sizeof(errbuf));
// Or for NULL handle:
oifs_last_error(NULL, errbuf, sizeof(errbuf));

// Thread-local error state; each thread sees its own last error.
```

### FUSE/NFS Error Mapping

| OIFS Error | FUSE errno | NFSv3 Status |
|------------|------------|--------------|
| `DiskManagerError::Io(e)` | `e.raw_os_error()` | `NFS3ERR_IO` |
| `NotFound` / `NoEntry` | `ENOENT` | `NFS3ERR_NOENT` |
| `AlreadyExists` | `EEXIST` | `NFS3ERR_EXIST` |
| `NotDirectory` | `ENOTDIR` | `NFS3ERR_NOTDIR` |
| `IsDirectory` | `EISDIR` | `NFS3ERR_ISDIR` |
| `ReadOnly` | `EROFS` | `NFS3ERR_ROFS` |
| `NoSpace` | `ENOSPC` | `NFS3ERR_NOSPC` |
| `InvalidInput` | `EINVAL` | `NFS3ERR_INVAL` |
| `PermissionDenied` | `EACCES` | `NFS3ERR_ACCES` |
| `StaleHandle` | `ESTALE` | `NFS3ERR_STALE` |
| `DirectoryNotEmpty` | `ENOTEMPTY` | `NFS3ERR_NOTEMPTY` |
| `DecryptionFailed` | `EIO` | `NFS3ERR_IO` |

---

## Minimal Runnable Examples

### 1. CLI Round-Trip

```bash
#!/bin/bash
set -e

IMG="demo.img"
oifs -i "$IMG" create --size 10 --journal
echo "hello world" > /tmp/hello.txt
oifs -i "$IMG" put /tmp/hello.txt greetings/hello.txt
oifs -i "$IMG" mkdir greetings/subdir
oifs -i "$IMG" append greetings/hello.txt --content " appended line"
oifs -i "$IMG" cat greetings/hello.txt
oifs -i "$IMG" ls --recursive
oifs -i "$IMG" stat greetings/hello.txt
oifs -i "$IMG" truncate greetings/hello.txt 5
oifs -i "$IMG" cat greetings/hello.txt
oifs -i "$IMG" rm greetings/hello.txt
oifs -i "$IMG" rm greetings --recursive
```

### 2. FFI Basic Usage

```c
#include <stdio.h>
#include <oifs.h>

int main() {
    OIFSHandle* h = oifs_open("demo.img", 10 * 1024 * 1024);
    if (!h) { fprintf(stderr, "open failed\n"); return 1; }

    const char* msg = "Hello from FFI";
    if (oifs_create_file_with_data(h, "greeting.txt", msg, strlen(msg), OIFS_COMPRESSION_AUTO) != 0) {
        char err[256]; oifs_last_error(h, err, sizeof(err));
        fprintf(stderr, "write failed: %s\n", err);
        oifs_close(h); return 1;
    }

    char buf[128];
    int64_t n = oifs_read_file(h, "greeting.txt", buf, sizeof(buf) - 1);
    if (n < 0) { char err[256]; oifs_last_error(h, err, sizeof(err)); fprintf(stderr, "read failed: %s\n", err); }
    else { buf[n] = '\0'; printf("Read: %s\n", buf); }

    oifs_close(h);
    return 0;
}
```

### 3. Rust Session Round-Trip

```rust
use oifs::{OifsSession, CompressionMode, filters::FilterConfig};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let session = OifsSession::create_encrypted("demo.img", 10_000_000, "password")?;

    let root = session.superblock()?.root_inode;
    let dir_id = session.create_directory(root, "docs")?;
    let file_id = session.create_file_with_data(dir_id, "note.txt", b"Rust API works!", CompressionMode::Auto, FilterConfig::none())?;

    let data = session.read_data(file_id)?;
    println!("Read: {}", String::from_utf8_lossy(&data));

    session.write_data(file_id, 0, b"Updated!", CompressionMode::Auto)?;
    session.truncate(file_id, 4)?;

    let entries = session.list_dir(dir_id)?;
    for e in entries { println!("  {} (inode {})", e.name, e.inode); }

    session.delete_file(dir_id, "note.txt")?;
    session.flush()?;
    Ok(())
}
```

### 4. FUSE Mount + Shell

```bash
# Terminal 1: mount
oifs -i demo.img mount /mnt/oifs

# Terminal 2: use normally
cp /etc/passwd /mnt/oifs/passwd_copy
cat /mnt/oifs/passwd_copy | head -3
ls -la /mnt/oifs/
mkdir /mnt/oifs/newdir
echo "test" > /mnt/oifs/newdir/file.txt

# Terminal 1: Ctrl+C to unmount (foreground) or:
# fusermount3 -u /mnt/oifs
```

### 5. NFS Mount (macOS)

```bash
# Terminal 1: start NFS server (foreground)
oifs -i demo.img mount /mnt/nfs --backend nfs

# Terminal 2: mount via OS
sudo mount -t nfs -o rw,vers=3,port=2049 127.0.0.1:/ /mnt/nfs

# Use normally
ls /mnt/nfs/
cp /etc/hosts /mnt/nfs/hosts_copy

# Unmount
sudo umount /mnt/nfs
# Ctrl+C in Terminal 1 stops server
```

---

## Atomicity & Durability Guarantees

| Operation | Standalone | Journaled (Strict) | Journaled (Async) |
|-----------|------------|--------------------|-------------------|
| `create_file` | Crash-safe (alloc + dir entry atomic) | 1 sync barrier (metadata WAL) | Metadata buffered |
| `create_file_with_data` | 2-3 syncs (create + write + flush) | **1 sync** (data journaled inline ≤8 KiB) | Metadata + data buffered |
| `write_data` | 1-2 syncs | 1 sync (data in WAL) | Buffered |
| `truncate` | 1 sync | 1 sync | Buffered |
| `delete_file` / `rename` | 1-2 syncs | 1 sync | Buffered |
| `flush` / `fsync` | Forces pending syncs | Forces WAL checkpoint | Forces WAL checkpoint |

**Durability modes** (set via `session.set_durability_mode()` or `oifs_set_durability_mode`):
- `Strict` (default for journaled): Every metadata mutation fsyncs WAL.
- `Async`: Mutations buffered; periodic checkpoint or explicit `flush`.

---

## Cross-Interface Consistency

All access methods observe the same on-disk state:

1. **CLI** opens a `Direct` session (or attaches to Master).
2. **FUSE** runs `OifsFuseFs` over a `Direct` session's `DiskManager`.
3. **NFS** runs `OifsNfsFs` over a `Direct` session's `DiskManager`.
4. **FFI** operates directly on `DiskManager` (Standalone) or via `OifsSession::Remote` proxy.
5. **Remote CLI/FFI** (`--ipc`/`--network`) forward operations to Master; Master serializes via single write lock.

**Visibility**: A file created via CLI is immediately visible to FUSE/NFS/FFI. A file written via FUSE is readable by NFS without remount. The `flush()` / `fsync()` / `COMMIT` boundaries are the synchronization points.

---

## Related Pages

- [CLI Reference](../operations/cli_reference.md)
- [FUSE Engine](../architecture/fuse_engine.md)
- [NFS Server](../architecture/nfs_server.md)
- [FFI Integration](../integrations/ffi_integration.md)
- [Concurrency & Session](../architecture/concurrency_and_session.md)
- [Disk Manager & Persistence](../architecture/disk_manager_and_persistence.md)
- [Encrypted Workflows](../workflows/encrypted_workflows.md)
- [Quickstart](../quickstart.md)
