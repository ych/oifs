---
type: "Reference"
title: "Basic Filesystem Operations"
description: "End-to-end workflows: create/mount image, file/directory CRUD, read/write, metadata ops, unmount. Covers CLI, FUSE, NFS, and FFI paths."
tags: ["workflow", "cli", "api", "session", "error-handling", "atomicity", "crud", "fuse", "nfs", "ffi"]
verified:
  - by: openwiki/0.9.0
    at: 2026-12-22T15:22:16.334Z
sources:
  - id: openwiki-source-c4c0d1a8305275c15968c047
    resource: repo://src/bin/oifs.rs
generated: { by: "openwiki/0.9.0", at: "2026-12-22T15:22:16.334Z" }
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

# Custom Argon2id parameters
oifs -i disk.img create --size 10 --encrypt \
  --argon2-mem-kib 131072 --argon2-time 4 --argon2-lanes 8
```

**Exit codes**: `0` success, `1` error (image exists, invalid size, password mismatch, I/O error).
**JSON output**: `--json` emits `{"ok":true,"message":"Filesystem created","journal":true}`.

### FFI (Direct)

```rust
use oifs::disk::{DiskManager, StorageMode};

// Create new plain image
let dm = DiskManager::open("disk.img", 10 * 1024 * 1024)?;

// Create encrypted with Argon2id parameters
let dm = DiskManager::open_with_options(
    "disk.img",
    10 * 1024 * 1024,
    Some("password"),
    false,  // no journal
    StorageMode::Mmap,
)?;

// Create journaled
let dm = DiskManager::open_journaled("disk.img", 10 * 1024 * 1024)?;
```

### FFI (Fluent Builder - Recommended)

```rust
use oifs::prelude::*;
use oifs::disk::{AutoGrowConfig, DurabilityMode, StorageMode};

// Recommended: use OpenOptions for new code
let dm = OpenOptions::new()
    .size_mb(32)
    .journal(true)
    .storage_mode(StorageMode::Mmap)
    .password("secret")
    .cipher(EncryptionCipher::Aes256Gcm)
    .argon2_params(Argon2Params::new(65536, 3, 4)?)
    .durability(DurabilityMode::Strict)
    .auto_grow(AutoGrowConfig::enabled().with_max_size_bytes(1024 * 1024 * 1024))
    .open("workspace.img")?;
```

---

## Opening / Mounting an Existing Image

### CLI (Read-Write)

```bash
# Open existing image (auto-detects encryption)
oifs -i disk.img info

# Open encrypted image (prompts for password)
oifs -i disk.img ls

# Non-interactive
OIFS_PASSWORD=secret oifs -i disk.img ls --json

# Password from file (avoids argv exposure)
oifs -i disk.img --password-file /run/secrets/oifs_pwd ls

# Password from file descriptor
oifs -i disk.img --password-fd 3 ls
```

### CLI (Read-Only)

```bash
# Strict read-only mount (shared F_RDLCK, zero writes, works on 0444 files)
oifs -i disk.img --read-only ls

# Read-only encrypted
oifs -i disk.img --read-only --password secret ls
```

### FUSE Mount (Linux/macOS)

```bash
# Auto-backend (Linux: FUSE, macOS: NFS)
oifs -i disk.img mount /mnt/oifs

# Force FUSE backend
oifs -i disk.img mount /mnt/oifs --backend fuse

# Force NFS backend (macOS native, no kext)
oifs -i disk.img mount /mnt/oifs --backend nfs --port 0

# Foreground with logging
oifs -i disk.img mount /mnt/oifs --foreground

# Allow other users (FUSE)
oifs -i disk.img mount /mnt/oifs --allow-other

# Read-only FUSE mount
oifs -i disk.img --read-only mount /mnt/oifs

# Register Zstd dictionary
oifs -i disk.img mount /mnt/oifs --dict /path/to/dict.zst
```

### NFS v3 Mount (macOS native, zero kext)

```bash
# Start NFS server + mount (background)
oifs -i disk.img mount /mnt/oifs --backend nfs

# Custom port
oifs -i disk.img mount /mnt/oifs --backend nfs --port 2049

# Read-only NFS
oifs -i disk.img --read-only mount /mnt/oifs --backend nfs
```

The NFS backend starts a loopback TCP server on `127.0.0.1:<port>` and invokes the system `mount_nfs` client automatically.

### FFI (Direct Session)

```rust
use oifs::{OifsSession, SessionMode};

// Open existing (auto-detect encryption)
let session = OifsSession::open("disk.img", 0)?;

// Open with explicit password
let session = OifsSession::open_with_password("disk.img", 0, Some("pwd"))?;

// Open read-only
let session = OifsSession::open_read_only("disk.img")?;

// Open read-only encrypted
let session = OifsSession::open_read_only_with_password("disk.img", Some("pwd"))?;

// Different session modes
let session = OifsSession::open_local("disk.img", 0)?;
let session = OifsSession::open_network("disk.img", 0, None)?;

// Open with automatic session mode detection and fallback
let session = OifsSession::open_with_mode("disk.img", 0, SessionMode::Standalone, None, false)?;
```

---

## Directory and File Management Workflows

### List Directory Contents

**CLI:**
```bash
# List root
oifs -i disk.img ls

# List specific path
oifs -i disk.img ls /path/to/dir

# Recursive listing
oifs -i disk.img ls -r /path/to/dir

# JSON output
oifs -i disk.img ls --json
```

**FFI:**
```rust
// List root
let entries = dm.list_dir(0)?;  // inode 0 = root

// List by inode
let entries = dm.list_dir(dir_inode_id)?;

// Resolve path to inode, then list
let inode_id = dm.resolve_path("/path/to/dir")?;
let entries = dm.list_dir(inode_id)?;

// Each entry: DirectoryEntry { inode, name, file_type }
```

### Create Directory

**CLI:**
```bash
oifs -i disk.img mkdir newdir
oifs -i disk.img mkdir /path/to/newdir
```

**FFI:**
```rust
// Create directory under parent inode
let dir_id = dm.create_directory(parent_inode_id, "dirname")?;

// Create nested path (resolve parent, then create)
let parent_id = dm.resolve_path("/parent/path")?;
let dir_id = dm.create_directory(parent_id, "newdir")?;

// Flush to persist
dm.flush()?;
```

### Create File (Empty)

**CLI:**
```bash
# Create empty file
oifs -i disk.img put /dev/null empty.txt
```

**FFI:**
```rust
// Create empty regular file
let file_id = dm.create_file(parent_inode_id, "filename")?;
dm.flush()?;
```

### Import File from Host (Put)

**CLI:**
```bash
# Basic import (auto-compress >= 8KB)
oifs -i disk.img put /host/path/file.txt

# Specify destination name
oifs -i disk.img put /host/path/file.txt dest_name.txt

# Force compression
oifs -i disk.img put file.txt --compress

# Disable compression
oifs -i disk.img put file.txt --no-compress

# Seekable 64KB chunked compression
oifs -i disk.img put file.txt --chunked

# Pre-compression filter
oifs -i disk.img put file.txt --filter delta --typesize 4
oifs -i disk.img put file.txt --filter shuffle --typesize 4
oifs -i disk.img put file.txt --filter both --typesize 4  # delta + shuffle
oifs -i disk.img put file.txt --filter auto  # analyze & pick best

# JSON output
oifs -i disk.img put file.txt --json
```

**FFI:**
```rust
use oifs::disk::{CompressionMode, FilterConfig};
use std::fs;

// Read host file
let data = fs::read("/host/path/file.txt")?;

// Create file and write data in one call
let inode_id = dm.create_file_with_data_with_filters(
    parent_id,
    "filename",
    &data,
    CompressionMode::Auto,
    FilterConfig::none(),
)?;

// Or create empty file first, then write
let inode_id = dm.create_file(parent_id, "filename")?;
dm.write_data_with_filters(inode_id, 0, &data, CompressionMode::Auto, FilterConfig::none())?;
dm.flush()?;
```

### Export File to Host (Get)

**CLI:**
```bash
# Export to current directory with same name
oifs -i disk.img get remote_file.txt

# Export to specific destination
oifs -i disk.img get remote_file.txt /host/dest/path.txt

# Export to directory (keeps original filename)
oifs -i disk.img get remote_file.txt /host/dest/dir/
```

**FFI:**
```rust
// Read entire file into memory
let data = dm.read_data(inode_id)?;

// Write to host file
fs::write("/host/dest/path.txt", data)?;

// Or stream for large files
let mut file = fs::File::create("/host/dest/path.txt")?;
let mut offset = 0;
let chunk_size = 1024 * 1024;  // 1MB chunks
let total_size = dm.read_inode(inode_id)?.logical_size();

while offset < total_size {
    let remaining = total_size - offset;
    let to_read = chunk_size.min(remaining as usize);
    let mut buf = vec![0u8; to_read];
    let n = dm.read_at(inode_id, offset, &mut buf)?;
    if n == 0 { break; }
    file.write_all(&buf[..n])?;
    offset += n as u64;
}
```

### Read File Contents (Cat)

**CLI:**
```bash
# Print to stdout
oifs -i disk.img cat remote_file.txt

# JSON with content
oifs -i disk.img cat remote_file.txt --json
```

**FFI:**
```rust
// Full read
let data = dm.read_data(inode_id)?;
println!("{}", String::from_utf8_lossy(&data));

// Partial read at offset
let mut buf = vec![0u8; 4096];
let n = dm.read_at(inode_id, 1024, &mut buf)?;
```

### Append to File

**CLI:**
```bash
# Append content (adds newline by default)
oifs -i disk.img append file.txt "new content"

# Append without newline
oifs -i disk.img append file.txt "new content" --no-newline
```

**FFI:**
```rust
// Read existing, append, rewrite
let mut data = dm.read_data(inode_id)?;
data.extend_from_slice(b"new content");
data.push(b'\n');  // optional
dm.write_data(inode_id, 0, &data, CompressionMode::Auto)?;
dm.flush()?;
```

### Truncate / Extend File

**CLI:**
```bash
# Truncate to exact size
oifs -i disk.img truncate file.txt --size 1024

# Extend with zeros (sparse)
oifs -i disk.img truncate file.txt --size 1048576
```

**FFI:**
```rust
// Truncate or extend (sparse holes)
dm.truncate(inode_id, new_size)?;
dm.flush()?;
```

### Delete File or Directory

**CLI:**
```bash
# Delete file
oifs -i disk.img rm file.txt

# Delete empty directory
oifs -i disk.img rm dirname

# Delete non-empty directory (recursive)
oifs -i disk.img rm dirname --recursive
```

**FFI:**
```rust
// Delete file
dm.delete_file(parent_inode_id, "filename")?;
dm.flush()?;

// Delete empty directory
dm.delete_file(parent_inode_id, "dirname")?;

// Delete non-empty directory (recursive traversal required)
fn delete_recursive(dm: &DiskManager, dir_id: u64) -> Result<()> {
    for entry in dm.list_dir(dir_id)? {
        let child_inode = dm.read_inode(entry.inode)?;
        if child_inode.mode == FileType::Directory {
            delete_recursive(dm, entry.inode)?;
        }
        dm.delete_file(dir_id, &entry.name)?;
    }
    Ok(())
}
```

### File Metadata (Stat)

**CLI:**
```bash
oifs -i disk.img stat /path/to/file
oifs -i disk.img stat /path/to/dir
```

**FFI:**
```rust
let inode = dm.read_inode(inode_id)?;
// inode.size, inode.logical_size(), inode.compressed_size
// inode.encrypted, inode.created_at, inode.modified_at
// inode.mode (FileType::File / Directory)
// inode.flags (seekable, etc.)
```

---

## File Read/Write Operations

### Write Data (Random Access)

**FFI:**
```rust
// Write at specific offset (extends file if needed)
dm.write_data(inode_id, offset, &data, CompressionMode::Auto)?;

// Write with explicit compression mode and filters
use oifs::disk::{CompressionMode, FilterConfig};
dm.write_data_with_filters(
    inode_id,
    offset,
    &data,
    CompressionMode::Always,
    FilterConfig::delta_only(4),
)?;

// Seekable 64KB chunked write
dm.write_data_with_filters(
    inode_id,
    offset,
    &data,
    CompressionMode::Seekable { chunk_size: 64 * 1024, level: 1 },
    FilterConfig::none(),
)?;

dm.flush()?;
```

### Read Data (Random Access)

**FFI:**
```rust
// Read at offset into buffer
let mut buf = vec![0u8; 4096];
let n = dm.read_at(inode_id, offset, &mut buf)?;
let data = &buf[..n];

// Read entire file
let data = dm.read_data(inode_id)?;
```

### Batch Reads

**FFI:**
```rust
use oifs::disk::ReadRequest;

let requests = vec![
    ReadRequest { inode_id: 10, offset: 0, buf: &mut buf1 },
    ReadRequest { inode_id: 10, offset: 4096, buf: &mut buf2 },
    ReadRequest { inode_id: 20, offset: 0, buf: &mut buf3 },
];
dm.read_at_batch(&requests)?;
```

### Standard Library Cursor (Read/Seek)

```rust
use std::io::{Read, Seek, SeekFrom};

// Pinned read session + standard library Read/Seek cursor
let session = dm.begin_read();
let handle = session.open_file(file_id)?;
let mut cursor = handle.cursor();
cursor.seek(SeekFrom::Start(65_536))?;
let mut slice = [0u8; 16];
cursor.read_exact(&mut slice)?;
drop(session);
```

---

## Extended Attributes (xattrs)

### CLI

```bash
# Get xattr
oifs -i disk.img xattr get /path/file user.comment

# Set xattr
oifs -i disk.img xattr set /path/file user.comment "value"

# Set with create-only (fail if exists)
oifs -i disk.img xattr set /path/file user.comment "value" --create

# Set with replace-only (fail if missing)
oifs -i disk.img xattr set /path/file user.comment "value" --replace

# List xattrs
oifs -i disk.img xattr list /path/file

# Remove xattr
oifs -i disk.img xattr rm /path/file user.comment
```

### FFI

```rust
// Set xattr
dm.set_xattr(inode_id, "user.comment", b"value", 0)?;

// Create-only
dm.set_xattr(inode_id, "user.comment", b"value", oifs::xattr::XATTR_CREATE)?;

// Replace-only
dm.set_xattr(inode_id, "user.comment", b"value", oifs::xattr::XATTR_REPLACE)?;

// Get xattr
let value = dm.get_xattr(inode_id, "user.comment")?;

// List xattr names
let names = dm.list_xattrs(inode_id)?;

// Remove xattr
let removed = dm.remove_xattr(inode_id, "user.comment")?;

dm.flush()?;
```

---

## Atomic Rename Operations

OIFS provides **atomic rename with overwrite semantics** at the filesystem level:

### CLI (not directly exposed; use FFI or mount)

### FFI

```rust
// Rename with overwrite (atomic replace if dest exists)
let outcome = dm.rename(parent_src, "src_name", parent_dst, "dst_name")?;
// outcome.overwritten = Some((inode_id, file_type)) if replaced

// Rename no-replace (fail with EEXIST if dest exists)
let outcome = dm.rename_noreplace(parent_src, "src_name", parent_dst, "dst_name")?;

// Both are atomic: directory entries updated in single transaction
dm.flush()?;
```

---

## Image Lifecycle Operations

### Flush / Sync

**CLI:**
```bash
# Explicit flush (automatic on unmount)
oifs -i disk.img info  # triggers flush on read-only
```

**FFI:**
```rust
// Flush all dirty data and metadata to disk
dm.flush()?;

// Flush specific byte ranges (DurabilityMode::RangeAsync)
dm.sync_mutation_ranges(&[(offset, len)])?;
```

### Unmount (FUSE/NFS)

```bash
# FUSE unmount
fusermount3 -u /mnt/oifs    # Linux
umount /mnt/oifs            # macOS (FUSE-T/macFUSE)

# NFS unmount
umount /mnt/oifs            # macOS/Linux
```

**FFI (programmatic):**
```rust
// Drop the DiskManager/Arc to close
drop(dm);  // flushes on drop (unless read-only or fenced out)

// Explicit unmount via FUSE engine
oifs::fuse::unmount(&mountpoint)?;
```

### Image Info

**CLI:**
```bash
oifs -i disk.img info

# With runtime metrics
oifs -i disk.img info --metrics
```

**FFI:**
```rust
let sb = dm.superblock()?;
// sb.block_size, sb.block_count, sb.inode_count
// sb.encrypted, sb.encryption_version, sb.has_journal_layout()

let keyslots = dm.keyslots();
let metrics = dm.metrics_snapshot()?;
```

---

## Image Backup and Clone Procedures

### OS-Level Clone (CoW Reflink)

**CLI:**
```bash
# Clone image using APFS clonefile / Linux FICLONE (instant, zero space)
oifs -i disk.img clone /path/to/backup.img
```

**FFI:**
```rust
use oifs::DiskManager;

// Instant CoW clone (same filesystem supporting reflink)
let method = DiskManager::clone_image("disk.img", "backup.img")?;
// method = CloneMethod::Reflink / CopyFileRange / RawCopy
```

### Full Image Copy (Byte-for-Byte)

```bash
# Standard copy (allocates full space)
cp disk.img backup.img

# Or via CLI (also creates exact copy)
oifs -i disk.img clone disk.img backup.img  # uses reflink if available
```

### Backup Encrypted Image (Key Rotation)

```bash
# Change password without re-encrypting data (O(1) keyslot rotation)
oifs -i disk.img passwd --old-password old --new-password new

# Add secondary password (additional keyslot)
oifs -i disk.img keyslot add-password --new-password secondary

# List keyslots
oifs -i disk.img keyslot list

# Remove keyslot
oifs -i disk.img keyslot remove --slot-id 1
```

---

## Filesystem Maintenance

### Fragmentation Analysis

**CLI:**
```bash
oifs -i disk.img analyze

# JSON
oifs -i disk.img analyze --json
```

**FFI:**
```rust
let stats = dm.analyze_fragmentation()?;
// stats.fragmentation_ratio, stats.free_runs, stats.largest_free_run
```

### Defragmentation

**CLI:**
```bash
# Safe mode (create new image, swap on success)
oifs -i disk.img defrag --mode safe

# In-place mode (faster, risky if interrupted)
oifs -i disk.img defrag --mode inplace
```

**FFI:**
```rust
use oifs::disk::DefragMode;

let stats = dm.defragment("disk.img", DefragMode::Safe, None)?;
// stats.frag_before, stats.frag_after, stats.bytes_moved
```

### Filesystem Consistency Check (fsck)

**CLI:**
```bash
oifs -i disk.img fsck

# JSON (exits 1 if corrupted)
oifs -i disk.img fsck --json
```

**FFI:**
```rust
let report = dm.verify_integrity()?;
// report.is_clean
// report.orphan_inodes, report.leaked_blocks, report.missing_blocks
// report.cross_linked_blocks, report.corrupted_inodes

// Online scrub of headers, metadata block CRCs, and embedded KV containers
let scrub = dm.scrub()?;
// scrub.is_clean
```

### Format Migration

**CLI:**
```bash
# Upgrade legacy v1 inode format to current
oifs -i disk.img migrate
```

**FFI:**
```rust
let stats = dm.migrate()?;
// stats.from_version, stats.to_version, stats.inodes_rewritten
```

### Image Resize (Grow/Shrink)

**CLI:**
```bash
# Grow to 100 MB
oifs -i disk.img resize --size 100

# Shrink to exact bytes (rounded to 4KB blocks)
oifs -i disk.img resize --bytes 52428800
```

**FFI:**
```rust
let stats = dm.resize(target_bytes)?;
// stats.bytes_before, stats.bytes_after, stats.method
```

### Vacuum (Compact + Shrink)

**CLI:**
```bash
# Reclaim unused space with headroom
oifs -i disk.img vacuum --headroom-mb 1 --headroom-pct 15 --min-size-mb 10

# In-place only (no cross-boundary relayout)
oifs -i disk.img vacuum --no-relayout
```

**FFI:**
```rust
use oifs::VacuumOptions;

let opts = VacuumOptions::default()
    .with_min_headroom_bytes(1 * 1024 * 1024)
    .with_headroom_percent(15)
    .with_min_image_bytes(10 * 1024 * 1024)
    .with_allow_relayout(true);

let stats = dm.vacuum(opts)?;
// stats.bytes_reclaimed, stats.blocks_relocated
```

---

## Encryption Key Management

### Change Container Password

```bash
# Interactive
oifs -i disk.img passwd

# Non-interactive
oifs -i disk.img passwd --old-password old --new-password new

# With custom Argon2id params
oifs -i disk.img passwd --old-password old --new-password new \
  --argon2-mem-kib 131072 --argon2-time 4 --argon2-lanes 8
```

### Keyslot Management

```bash
# List all keyslots
oifs -i disk.img keyslot list

# Add secondary password
oifs -i disk.img keyslot add-password --new-password secondary

# Remove keyslot (cannot remove last)
oifs -i disk.img keyslot remove 1
```

---

## Zstd Dictionary Management

### Train Dictionary from Image Content

```bash
# Train from all files in directory
oifs -i disk.img dict train --dir /logs --output dict.zst --max-size 112640 --max-samples 256
```

### Register Dictionary at Mount

```bash
# CLI
oifs -i disk.img mount /mnt --dict /path/to/dict.zst

# FFI
dm.register_zstd_dict(&dict_bytes)?;
dm.register_and_use_zstd_dict(&dict_bytes)?;  // also sets as default compressor
```

---

## Cross-Image Transfer (Fast Path)

### Copy File Between Images

**CLI:**
```bash
# Copy file from source image to dest image
oifs -i src.img transfer --to dst.img src_path

# Move (delete source after copy)
oifs -i src.img transfer --to dst.img src_path --move

# Overwrite existing
oifs -i src.img transfer --to dst.img src_path --overwrite

# Specify destination name
oifs -i src.img transfer --to dst.img src_path --dest new_name

# Encrypted destination
oifs -i src.img transfer --to dst.img src_path --to-password secret
```

### Sub-Range Splice (Efficient Range Copy)

```bash
# Copy byte range [offset, offset+len) from src to dst at dst_offset
oifs -i src.img transfer --to dst.img src_path \
  --offset 1024 --len 4096 --dst-offset 0 \
  --trim-mode keep          # keep | punch-hole | collapse
```

**FFI:**
```rust
use oifs::{SpliceOptions, SpliceTrimMode, TransferOptions};

// Full file transfer (3-tier: reflink -> copy_file_range -> raw blocks)
let stats = src_dm.transfer_file_to(
    src_parent, "src_name",
    dst_dm, dst_parent, "dst_name",
    TransferOptions { move_file: false, overwrite: true },
)?;

// Sub-range splice
let stats = src_dm.splice_range_to(
    src_inode, src_offset,
    dst_dm, dst_inode, dst_offset, length,
    SpliceOptions { trim_mode: SpliceTrimMode::Keep },
)?;
```

---

## Compression Workflows

### Compression Modes

| Mode | Description | Use Case |
|------|-------------|----------|
| `Auto` (default) | Compress files ≥ 8KB | General purpose |
| `Always` | Force stream compression | Known compressible data |
| `Never` | Disable compression | Already compressed / random data |
| `Stream { level }` | Full-file Zstd with level | Maximum ratio, no seek |
| `Seekable { chunk_size, level }` | 64KB independent chunks | Random access, DB files |

### Filter Pipeline (Pre-Compression)

```bash
# Auto-select best filter
oifs -i disk.img put file.txt --filter auto

# Delta encoding (time-series, sequential data)
oifs -i disk.img put file.txt --filter delta --typesize 4

# Byte shuffle (AoS struct arrays)
oifs -i disk.img put file.txt --filter shuffle --typesize 4

# Bit shuffle (sparse bits, boolean masks)
oifs -i disk.img put file.txt --filter bitshuffle --typesize 4

# Delta + shuffle (numeric/tabular)
oifs -i disk.img put file.txt --filter both --typesize 4
```

### Analyze File for Optimal Filters

```bash
oifs -i disk.img filter-analyze /host/path/file.txt
```

**FFI:**
```rust
use oifs::filters::recommend_filters;

let content = std::fs::read("/host/path/file.txt")?;
let rec = recommend_filters(&content);

// rec.best_config contains the optimal FilterConfig
// rec.candidates has all tested configurations with entropy/ratio/savings
```

---

## Durability Modes

Controls `msync` behavior on mutations:

| Mode | Behavior | Throughput | Power-Loss Safety |
|------|----------|------------|-------------------|
| **Lazy** (default) | No per-op sync; OS writeback | Highest (~45x) | On explicit flush/drop |
| **RangeAsync** | Async `msync(MS_ASYNC)` on mutated ranges | High | Scheduled writeback |
| **Strict** | Sync `msync(MS_SYNC)` on mutated ranges | Lower | Guaranteed on return |
| **LegacyWholeMmapAsync** | Async flush entire mapping | Low | Legacy behavior |

```rust
use oifs::disk::DurabilityMode;

dm.set_durability_mode(DurabilityMode::Strict)?;
```

---

## Error Handling Patterns

### Common CLI Exit Codes

| Code | Meaning |
|------|---------|
| `0` | Success |
| `1` | General error (I/O, not found, exists, invalid args) |
| `1` (with JSON) | `{"ok":false,"error":"..."}` |

### FFI Error Types

```rust
use oifs::disk::DiskManagerError;

match dm.create_file(parent, "name") {
    Ok(id) => { /* success */ }
    Err(DiskManagerError::Io(e)) if e.kind() == ErrorKind::AlreadyExists => { /* EEXIST */ }
    Err(DiskManagerError::Io(e)) if e.kind() == ErrorKind::NotFound => { /* ENOENT */ }
    Err(DiskManagerError::ReadOnly) => { /* EROFS */ }
    Err(DiskManagerError::PasswordRequired) => { /* encrypted, no password */ }
    Err(DiskManagerError::DecryptionFailed) => { /* wrong password */ }
    Err(DiskManagerError::GenerationConflict { inode_id, expected, found }) => { /* CAS failure */ }
    Err(DiskManagerError::AlreadyOpenForWrite { inode_id }) => { /* write lease held */ }
    Err(DiskManagerError::LockTimeout { op }) => { /* lock timeout */ }
    Err(DiskManagerError::StaleMasterEpoch { expected, found }) => { /* master fenced out */ }
    Err(DiskManagerError::IncompatibleFeatures { unknown_incompat }) => { /* unknown flags */ }
    Err(DiskManagerError::MissingDictionary { dict_id }) => { /* Zstd dict not registered */ }
    Err(e) => { /* other */ }
}
```

---

## Related Pages

- [CLI Reference](../operations/cli_reference.md) — Complete command reference
- [DiskManager & Persistence](../architecture/disk_manager_and_persistence.md) — Internals
- [FUSE Engine](../architecture/fuse_engine.md) — FUSE mount details
- [NFS Server](../architecture/nfs_server.md) — NFS mount details
- [Quickstart](../quickstart.md) — Getting started guide
- [Compression Workflows](compression_workflows.md) — Advanced compression
- [Defragmentation Workflow](defragmentation_workflow.md) — Defrag details
