---
type: "Reference"
title: "Basic File/Directory Operations"
description: "End-to-end workflow for file/directory CRUD in OIFS: create, lookup, read, write, truncate, delete, list — with session modes, error handling, and atomicity guarantees."
tags: ["workflow", "cli", "api", "session", "error-handling", "atomicity", "crud"]
verified:
  - by: openwiki/0.9.0
    at: 2026-11-28T16:26:56.661Z
sources:
  - id: openwiki-source-c4c0d1a8305275c15968c047
    resource: repo://src/bin/oifs.rs
generated: { by: "openwiki/0.9.0", at: "2026-11-28T16:26:56.661Z" }
---

# Basic File/Directory Operations

This guide documents the end-to-end flows for core filesystem operations in OIFS, covering both **Direct** mode (single-process `DiskManager` with `mmap`) and **Remote** mode (transparent IPC proxy to a Master process). The same high-level API is provided by `OifsSession`; the implementation path is selected at session creation time.

> **Related pages:** [Concurrency & Session](../architecture/concurrency_and_session.md), [Disk Manager & Persistence](../architecture/disk_manager_and_persistence.md), [Inode & Directory](../architecture/inode_and_directory.md), [CLI Reference](../operations/cli_reference.md)

---

## Session Modes

| Mode | Entry Point | Transport | Use Case |
|------|-------------|-----------|----------|
| **Standalone** | `OifsSession::open` / `oifs` CLI without `--ipc`/`--network` | None (direct `mmap`) | Single process, zero overhead |
| **Local (Master)** | `OifsSession::open_local` / `oifs --ipc` | Unix Domain Socket (`/tmp/oifs-<hash>.sock`) | Multi-process on same host |
| **Network (Master)** | `OifsSession::open_network` / `oifs --network` | TCP via rendezvous file (`.<image>.master`) | Multi-node / NFS / Lustre clusters |
| **Remote (Client)** | Same entry points; auto-detects existing Master | UDS or TCP | Additional processes attaching to an already-open image |

`OifsSession` is an enum (`Direct { dm, server?, … }` | `Remote { client, … }`) that implements the full operation set by delegating either to the local `Arc<DiskManager>` or by sending framed `IpcRequest` messages to the Master.

### Mode Selection in Code

```rust
use oifs::{OifsSession, SessionMode};

// Standalone (default, no IPC)
let session = OifsSession::open("disk.img", 10 * 1024 * 1024)?;

// Local IPC (UDS in /tmp)
let session = OifsSession::open_local("disk.img", 10 * 1024 * 1024)?;

// Network (TCP + rendezvous file)
let session = OifsSession::open_network("disk.img", 10 * 1024 * 1024, None)?;

// Encrypted variants
let session = OifsSession::open_with_password("disk.img", 10 * 1024 * 1024, Some("pwd"))?;        // standalone
let session = OifsSession::open_local_with_password("disk.img", 10 * 1024 * 1024, Some("pwd"))?;   // local
let session = OifsSession::open_network_with_password("disk.img", 10 * 1024 * 1024, None, Some("pwd"))?; // network

// Journaled variants (WAL enabled)
let session = OifsSession::open_journaled("disk.img", 10 * 1024 * 1024)?;            // standalone
let session = OifsSession::open_journaled_local("disk.img", 10 * 1024 * 1024)?;      // local
let session = OifsSession::open_journaled_with_mode("disk.img", 10 * 1024 * 1024, SessionMode::Network { bind_addr: None }, None, false)?; // network
```

### CLI Flags for Session Mode

```bash
# Standalone (default)
oifs -i disk.img create --size 10

# Local IPC (UDS)
oifs -i disk.img --ipc create --size 10
oifs -i disk.img --ipc put file.txt

# Network (TCP + rendezvous)
oifs -i disk.img --network create --size 10
oifs -i disk.img --network put file.txt

# Explicit bind address (Network mode)
oifs -i disk.img --network --bind 0.0.0.0:9050 create --size 10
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

### Programmatic (Session API)

```rust
use oifs::{OifsSession, SessionMode};

// Unencrypted, no journal
let session = OifsSession::open_with_mode("disk.img", 10 * 1024 * 1024, SessionMode::Standalone, None, false)?;

// Unencrypted, with journal
let session = OifsSession::open_journaled_with_mode("disk.img", 10 * 1024 * 1024, SessionMode::Standalone, None, false)?;

// Encrypted, no journal (password required)
let session = OifsSession::open_with_mode("disk.img", 10 * 1024 * 1024, SessionMode::Standalone, Some("password"), true)?;

// Encrypted, with journal
let session = OifsSession::open_journaled_with_mode("disk.img", 10 * 1024 * 1024, SessionMode::Standalone, Some("password"), true)?;

// Encrypted with explicit cipher
use oifs::EncryptionCipher;
let session = OifsSession::create_encrypted_with_cipher(
    "disk.img",
    10 * 1024 * 1024,
    SessionMode::Standalone,
    "password",
    true,  // journal
    EncryptionCipher::XChaCha20Poly1305V3,
)?;
```

### Key Details

| Option | Description |
|--------|-------------|
| `--size <MB>` | Total image capacity in megabytes (default: 10). Must be ≥ 4 MB for viable layout. |
| `--journal` | Enables metadata WAL. Reserves 33 blocks (1 header + 128 KB ring) between the data bitmap and inode table. Uncommitted transactions replay automatically on next mount — `fsck` not required after power loss. |
| `--encrypt` | Enables XChaCha20-Poly1305 encryption. Password derived via Argon2id. If `--journal` is also set, the WAL region is encrypted too. |
| `--cipher` | Encryption cipher: `xchacha20-poly1305-v3` (default), `aes256-gcm-siv-v1`. |
| **Password precedence** | `--password` flag > `OIFS_PASSWORD` env > interactive masked prompt (disabled in `--json` mode). |

---

## Read-Only Mount Workflow

Open an image read-only (shared `F_RDLCK`, zero writes, works on `0444` files):

```bash
# CLI
oifs -i disk.img --read-only info
oifs -i disk.img --read-only cat /file.txt
oifs -i disk.img --read-only get /file.txt ./output.txt

# JSON mode requires env or flag (no interactive prompt)
OIFS_PASSWORD=secret oifs -i encrypted.img --read-only --json cat /file.txt
```

```rust
use oifs::{OifsSession, DiskManager};

// Via DiskManager
let dm = DiskManager::open_read_only("disk.img")?;
let data = dm.read_data(inode_id)?;

// Via OifsSession (read-only via global --read-only flag at CLI layer)
let session = OifsSession::open_with_mode("disk.img", 0, SessionMode::Standalone, None, false)?;
```

---

## Core Operations Walkthrough

This section walks through the complete lifecycle: **create → put → list → stat → get → rename → remove → truncate**.

### 1. Create Image

```bash
oifs -i demo.img create --size 20 --journal
```

```rust
let session = OifsSession::open_journaled_with_mode("demo.img", 20 * 1024 * 1024, SessionMode::Standalone, None, false)?;
```

### 2. Import Files (`put`)

```bash
# Basic import (auto-compresses files ≥ 8 KB)
oifs -i demo.img put ./local.txt

# Force compression regardless of size
oifs -i demo.img put ./small.txt --compress

# Never compress
oifs -i demo.img put ./data.bin --no-compress

# Seekable 64 KB chunked compression (random reads, partial updates)
oifs -i demo.img put ./large.log --chunked

# With pre-compression filter (delta for time-series, shuffle for struct arrays)
oifs -i demo.img put ./metrics.bin --filter delta --typesize 8

# Multiple files (batch loop)
for f in *.log; do oifs -i demo.img put "$f"; done
```

```rust
// Single file
let inode = session.put("local.txt", None, CompressionMode::Auto, FilterConfig::none())?;

// Batch import (loop over entries)
for entry in std::fs::read_dir(".")? {
    let path = entry?.path();
    if path.is_file() {
        session.put(&path, None, CompressionMode::Auto, FilterConfig::none())?;
    }
}
```

### 3. List Directory (`ls`)

```bash
# Root directory
oifs -i demo.img ls

# Subdirectory (recursive)
oifs -i demo.img ls /logs --recursive

# JSON output for parsing
oifs -i demo.img ls --json
```

```rust
let entries = session.list_dir(0)?; // root inode = 0
for e in entries {
    println!("{}  {}  {}", e.kind, e.name, e.size);
}
```

### 4. Inspect Metadata (`stat`)

```bash
oifs -i demo.img stat /local.txt
```

```rust
let stat = session.stat("/local.txt")?;
println!("inode={} size={} compressed={} encrypted={} created={} modified={}",
    stat.inode, stat.size, stat.compressed_size, stat.encrypted,
    stat.created_at, stat.modified_at);
```

### 5. Export Files (`get`)

```bash
# Export to current directory with same name
oifs -i demo.img get local.txt

# Export to specific destination
oifs -i demo.img get local.txt ./backup/local.txt

# Export to directory (name preserved)
oifs -i demo.img get local.txt ./backup/
```

```rust
let bytes_written = session.get("/local.txt", "./output.txt")?;
```

### 6. View File Contents (`cat`)

```bash
oifs -i demo.img cat /local.txt
```

```rust
let content = session.cat("/local.txt")?;
// or
let data = session.read_data(inode_id)?;
```

### 7. Rename / Move (`rename`)

```bash
# Rename within same directory
oifs -i demo.img rename /old.txt /new.txt

# Move to subdirectory (directory must exist)
oifs -i demo.img rename /file.txt /subdir/file.txt
```

```rust
session.rename("/old.txt", "/new.txt")?;
```

### 8. Remove Files/Directories (`rm`)

```bash
# Remove file
oifs -i demo.img rm /local.txt

# Remove non-empty directory (recursive)
oifs -i demo.img rm /logs --recursive

# JSON mode for scripting
oifs -i demo.img rm /old.txt --json
```

```rust
session.remove("/local.txt")?;
session.remove_dir("/logs", true)?; // recursive = true
```

### 9. Create Directory (`mkdir`)

```bash
oifs -i demo.img mkdir /logs
oifs -i demo.img mkdir /logs/2024
```

```rust
session.create_directory(0, "logs")?; // parent=root (0)
```

### 10. Truncate File (`truncate`)

```bash
# Truncate to zero (empty file)
oifs -i demo.img truncate /file.txt --size 0

# Truncate to specific size
oifs -i demo.img truncate /file.txt --size 1024
```

```rust
session.truncate(inode_id, 0)?;           // empty
session.truncate_path("/file.txt", 1024)?; // specific size
```

---

## Complete Round-Trip Example

The following demonstrates a full CRUD lifecycle in one script:

```bash
#!/bin/bash
set -e

IMG="workflow.img"

# 1. Create journaled image
oifs -i "$IMG" create --size 50 --journal

# 2. Import files (create + put)
oifs -i "$IMG" put ./README.md
oifs -i "$IMG" put ./src/main.rs --compress
oifs -i "$IMG" put ./data/metrics.bin --filter delta --typesize 8

# 3. Create subdirectory
oifs -i "$IMG" mkdir /docs

# 4. Move file into subdirectory
oifs -i "$IMG" rename /README.md /docs/README.md

# 5. List and inspect
oifs -i "$IMG" ls --recursive
oifs -i "$IMG" stat /docs/README.md

# 6. Export for verification
mkdir -p ./verify
oifs -i "$IMG" get /docs/README.md ./verify/README.md
oifs -i "$IMG" get /main.rs ./verify/main.rs

# 7. Truncate
oifs -i "$IMG" truncate /main.rs --size 512

# 8. Verify fsck clean
oifs -i "$IMG" fsck

# 9. Cleanup (remove image)
rm "$IMG"
```

```rust
use oifs::{OifsSession, SessionMode, CompressionMode, Filters::FilterConfig};
use std::path::Path;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let session = OifsSession::open_journaled_with_mode(
        "workflow.img", 50 * 1024 * 1024, SessionMode::Standalone, None, false)?;

    // Put
    session.put(Path::new("README.md"), None, CompressionMode::Auto, FilterConfig::none())?;
    session.put(Path::new("src/main.rs"), None, CompressionMode::Always, FilterConfig::none())?;
    session.put(
        Path::new("data/metrics.bin"),
        None,
        CompressionMode::Auto,
        FilterConfig { delta: true, typesize: 8, ..Default::default() }
    )?;

    // Mkdir
    session.create_directory(0, "docs")?;

    // Rename
    session.rename("/README.md", "/docs/README.md")?;

    // List
    for e in session.list_dir(0)? {
        println!("{} {}", e.kind, e.name);
    }

    // Stat
    let stat = session.stat("/docs/README.md")?;
    println!("size={} compressed={}", stat.size, stat.compressed_size);

    // Get
    session.get("/docs/README.md", "./verify/README.md")?;
    session.get("/main.rs", "./verify/main.rs")?;

    // Truncate
    session.truncate_path("/main.rs", 512)?;

    // Verify
    let report = session.fsck()?;
    assert!(report.is_clean, "fsck found corruption: {:?}", report);

    // Cleanup
    drop(session);
    std::fs::remove_file("workflow.img")?;
    Ok(())
}
```

---

## Atomicity Guarantees

### Single-Transaction `create_file_with_data`

The `DiskManager::create_file_with_data` method (and its filtered variant) atomically creates a file and writes its initial contents in a **single write-lock acquisition**:

```rust
// Single syscall-equivalent operation: allocate inode + write payload + update directory
let inode_id = dm.create_file_with_data(parent_inode_id, name, data, compression_mode)?;
```

**Internally this performs:**
1. **Stage 1 (lock-free)**: Filename encryption, collision check, inode ID prediction, compression/filtering, AEAD encryption
2. **Stage 2 (exclusive lock)**: Allocate inode, write inode + data blocks + directory entry + parent inode update
3. **Single durability sync**: One `msync` covering inode bitmap, data bitmap, both inodes, and directory block

On journaled images (`--journal`), the entire operation is wrapped in a **single WAL transaction** — either all metadata persists or none does.

### WAL-Protected Metadata Mutations

When journaling is enabled (`--journal` at create time), these operations are atomic at the metadata level:
- `create_file`, `create_file_with_data`, `create_directory`
- `delete_file`, `delete_directory` (recursive)
- `rename`, `truncate`
- `write_data`, `write_data_with_filters`

The WAL uses a 128 KB ring buffer with CRC32C checksums per frame. On mount, uncommitted transactions replay automatically — no `fsck` required after power loss.

### Rollback on Failure

If any stage fails after inode allocation, the method rolls back:
- Frees allocated data blocks (updates data bitmap)
- Frees the inode (updates inode bitmap)
- Removes the directory entry if already inserted

This ensures **no orphan inodes or leaked blocks** on partial failure.

---

## Multi-File Batch Operations

### Batch Import with Pattern Matching

```bash
# Import all .txt files
for f in *.txt; do oifs -i demo.img put "$f"; done

# Import with custom names
oifs -i demo.img put ./data.csv --compress
oifs -i demo.img put ./config.json --no-compress
```

### Batch Export

```bash
# Export all files (requires listing first)
oifs -i demo.img ls --json | jq -r '.[] | select(.kind=="f") | .name' | while read name; do
    oifs -i demo.img get "$name" "./export/$name"
done
```

### Programmatic Batch Operations

```rust
use oifs::{OifsSession, CompressionMode, Filters::FilterConfig};
use std::path::Path;

let session = OifsSession::open("demo.img", 0)?;

// Batch put with per-file compression decisions
let files = vec![
    ("small.txt", CompressionMode::Never, FilterConfig::none()),
    ("large.log", CompressionMode::Auto, FilterConfig::none()),
    ("metrics.bin", CompressionMode::Auto, FilterConfig { delta: true, typesize: 8, ..Default::default() }),
];

for (name, comp_mode, filter) in files {
    let path = Path::new(name);
    session.put(path, None, comp_mode, filter)?;
}

// Batch get
let entries = session.list_dir(0)?;
for entry in entries {
    if entry.kind == FileType::File {
        let dest = format!("./export/{}", entry.name);
        session.get(&format!("/{}", entry.name), &dest)?;
    }
}
```

### WriteBatch for Transactional Batching

For multiple mutations that should commit together, use `WriteBatch`:

```rust
use oifs::WriteBatch;

let mut batch = dm.begin_write_batch();
batch
    .create_file_with_data(0, "a.txt", b"content a", CompressionMode::Auto)
    .create_file_with_data(0, "b.txt", b"content b", CompressionMode::Auto)
    .mkdir(0, "subdir")
    .rename(0, "a.txt", "subdir/a.txt");
batch.commit()?; // single transaction on journaled images
```

---

## Verification: fsck & Integrity

### CLI

```bash
# Full structural consistency check
oifs -i demo.img fsck

# JSON output for monitoring
oifs -i demo.img fsck --json
```

### Programmatic

```rust
// Via DiskManager
let report = dm.fsck()?;
if !report.is_clean {
    eprintln!("Orphan inodes: {:?}", report.orphan_inodes);
    eprintln!("Leaked blocks: {:?}", report.leaked_blocks);
    eprintln!("Missing blocks: {:?}", report.missing_blocks);
    eprintln!("Cross-linked blocks: {:?}", report.cross_linked_blocks);
    eprintln!("Corrupted inodes: {:?}", report.corrupted_inodes);
}

// Via OifsSession
let report = session.fsck()?;
```

### What fsck Checks

| Check | Description |
|-------|-------------|
| **Orphan inodes** | Allocated inodes not referenced by any directory entry |
| **Leaked blocks** | Data bitmap marks block allocated but no inode maps it |
| **Missing blocks** | Inode maps a block that data bitmap marks free |
| **Cross-linked blocks** | Same block referenced by multiple inodes |
| **Corrupted inodes** | Inode fails format decoding or CRC32C verification |

---

## JSON Output Mode

All subcommands support `--json` for machine-readable output (CI/CD, automation, AI agents):

```bash
# Success format
{"ok": true, "inode": 42, "bytes": 1024}

# Error format (exit code 1)
{"ok": false, "error": "File not found: /missing.txt"}
```

Key behaviors:
- **No interactive prompts** — encrypted images require `--password` or `OIFS_PASSWORD`
- **Structured errors** — consistent `{"ok": false, "error": "..."}` schema
- **All commands emit to stdout** — stderr reserved for warnings

---

## Durability Modes

Control write persistence vs. throughput trade-off:

```rust
use oifs::DurabilityMode;

dm.set_durability_mode(DurabilityMode::Lazy);         // Default: process-safe, ~45x faster bulk writes
dm.set_durability_mode(DurabilityMode::RangeAsync);   // Async range msync (balanced)
dm.set_durability_mode(DurabilityMode::Strict);       // Sync msync per mutation (power-loss safe)
```

| Mode | Sync Behavior | Throughput | Power-Loss Safety |
|------|---------------|------------|-------------------|
| `Lazy` (default) | No per-op sync; OS writeback | Highest | On explicit `flush()` / `Drop` |
| `RangeAsync` | Async `msync(MS_ASYNC)` per mutation | High | Pages scheduled for early writeback |
| `Strict` | Sync `msync(MS_SYNC)` per mutation | Lowest | Guaranteed on physical storage before return |

---

## Error Handling Quick Reference

### DiskManagerError Variants

| Error Variant | Cause | Resolution |
|---------------|-------|------------|
| `ReadOnly` | Mutation attempted on `--read-only` mount | Remove `--read-only` flag |
| `PasswordRequired` | Encrypted image opened without password | Provide `--password` or `OIFS_PASSWORD` |
| `DecryptionFailed` | Wrong password or corrupted data | Verify password; check image integrity |
| `NotEncrypted` | Password given for unencrypted image | Remove `--password` / `OIFS_PASSWORD` |
| `AlreadyExists` | Create file/dir with existing name | Use different name or remove first |
| `NotFound` | Lookup of missing path | Verify path exists with `ls`/`stat` |
| `NoSpace` | Image full (blocks or inodes) | Enable `--auto-grow` or run `vacuum` |
| `Locking` | Another process holds exclusive lock | Wait for other process; check `lsof` |
| `Allocator(NoSpace)` | Out of blocks or inodes | Auto-grow, vacuum, or resize image |
| `Io` | Underlying I/O error (disk full, permission) | Check disk space, permissions, hardware |
| `Encryption` | AEAD authentication failed | Data corruption or wrong key |
| `Journal` | WAL corruption or replay failure | Run `fsck`; may need manual recovery |
| `InodeFormat` | On-disk inode decode failure | Run `fsck`; metadata corruption |
| `MissingDictionary { dict_id }` | Zstd frame references unregistered dictionary | Register dictionary before reading |

### IPC Transport Errors

| Scenario | Error Manifestation | Resolution |
|----------|---------------------|------------|
| Master not running (Local) | `Connection refused` on UDS | Start master with `--ipc` first |
| Master not running (Network) | `Connection refused` on TCP + missing `.master` file | Start master with `--network` first |
| Stale rendezvous file | Connect to dead master PID | Remove `.master` file; restart master |
| Authentication mismatch | `Authentication failed` / `Decryption failed` | Verify password; ensure same image |
| Frame too large | `Message frame exceeds size limit` | Reduce payload size or chunk data |
| Master crashed mid-request | `Broken pipe` / `Connection reset` | Client auto-reconnects on next request |

### Read-Only Rejections

Any mutation on a read-only mount (CLI `--read-only` or `DiskManager::open_read_only`) returns `DiskManagerError::ReadOnly`:

```bash
$ oifs -i disk.img --read-only put file.txt
Error: Filesystem is mounted read-only
```

```rust
let dm = DiskManager::open_read_only("disk.img")?;
dm.create_file(0, "new.txt")?; // Err(DiskManagerError::ReadOnly)
```

---

## See Also

- [CLI Reference](../operations/cli_reference.md) — Complete command reference
- [Compression Workflows](../workflows/compression_workflows.md) — Filter pipelines, chunked compression
- [Encrypted Workflows](../workflows/encrypted_workflows.md) — Key management, re-encryption
- [Architecture: Disk Manager](../architecture/disk_manager_and_persistence.md) — Internals of `DiskManager`
- [Architecture: Concurrency & Session](../architecture/concurrency_and_session.md) — IPC, Master/Proxy model
