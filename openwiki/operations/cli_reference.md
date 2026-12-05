---
type: "Reference"
title: "CLI Reference"
description: "Complete reference for the oifs and oifs_mcp CLI commands: global flags, subcommands, arguments, JSON output, and exit codes."
tags: ["cli", "reference", "operations", "oifs", "oifs_mcp"]
verified:
  - by: openwiki/0.9.0
    at: 2026-12-05T16:39:56.325Z
sources:
  - id: openwiki-source-1d8ff572dc201d9ae2619645
    resource: repo://src/bin/oifs_mcp.rs
  - id: openwiki-source-c4c0d1a8305275c15968c047
    resource: repo://src/bin/oifs.rs
generated: { by: "openwiki/0.9.0", at: "2026-12-05T16:39:56.325Z" }
---

## Overview

The OIFS project provides two command-line executables:

| Binary | Source | Purpose |
| :--- | :--- | :--- |
| `oifs` | [`src/bin/oifs.rs`](../../src/bin/oifs.rs) | Full-featured CLI for creating, inspecting, modifying, and diagnosing OIFS filesystem images. |
| `oifs_mcp` | [`src/bin/oifs_mcp.rs`](../../src/bin/oifs_mcp.rs) | MCP (Model Context Protocol) server that exposes OIFS as tools for AI agents via stdio. |

Both binaries are built with [`clap`](https://crates.io/crates/clap) using the derive pattern. The `oifs` CLI routes operations through the [`OifsSession`](../architecture/overview.md) layer, meaning CLI commands automatically participate in multi-process Master-Proxy concurrency when IPC is enabled.

---

## `oifs` — Complete Command Reference

### Global Options

Global options apply across all subcommands and must appear **before** the subcommand:

| Flag | Long Option | Description |
| :--- | :--- | :--- |
| `-i` | `--image <PATH>` | Path to the target `.img` container file (required for all image commands except `filter-analyze` and `clone`). |
| `-p` | `--password <STR>` | Passphrase for encrypted images. **Highest precedence** in password resolution. |
| | `--ipc` | Enables local IPC (Unix Domain Sockets) mode for multi-process concurrency on the same machine. |
| `-n` | `--network` | Enables cross-machine Network TCP mode (for NFS, Lustre, multi-node clusters). Implies network mode if `--bind` is also set. |
| | `--bind <ADDR>` | Custom host:port to bind in network mode (e.g., `0.0.0.0:9050` or `127.0.0.1:0`). |
| | `--allow-remote-ipc` | Allow the IPC master to bind a non-loopback address. **Only safe when traffic is tunnelled** (WireGuard, IPsec, SSH port forwarding); the IPC transport is plain TCP without TLS. |
| | `--json` | Formats all command outputs as structured JSON and **disables interactive stdin prompts**. |
| | `--auto-defrag [THRESHOLD]` | Enable background automatic defragmentation coordinator. Optional fragmentation threshold (ratio of `(free_runs - 1) / (free_blocks - 1)`) above which a defragmentation pass is triggered. Default: `0.25`. Range: `0.0` (all free space contiguous) to `1.0` (every free block isolated). |
| | `--defrag-interval <SECONDS>` | Interval in seconds between background fragmentation checks. Default: `300` (5 minutes). Minimum: `1`. |
| | `--no-mmap` | Use pure positional `pread`/`pwrite` file I/O instead of `mmap` (eliminates SIGBUS and mmap hazards on network filesystems). |
| | `--read-only` | Open the image in read-only mode (shared `F_RDLCK` lock, zero writes, works on `0444` images). |
| | `--dict <PATH>` | Custom Zstd dictionary file(s) to register (first is also set as default compressor). Can be specified multiple times. |
| | `--auto-grow[=MAX_MB]` | Automatically expand image capacity on block or inode exhaustion (optional hard cap in MiB, e.g. `--auto-grow` or `--auto-grow=64`). Requires `=` when specifying a value. |
| `-h` | `--help` | Prints help information. |
| `-V` | `--version` | Prints version. |

### Password Resolution (3-Tier Hierarchy)

When interacting with encrypted filesystems, `oifs` determines passphrases according to a strict precedence hierarchy ([`src/bin/oifs.rs#L519-L601`](../../src/bin/oifs.rs#L519-L601)):

```
1. CLI Argument (--password <PWD>)
       │ (Present?) ── Yes ──> Use CLI argument
       No
2. Environment Variable (OIFS_PASSWORD)
       │ (Present?) ── Yes ──> Use environment variable
       No
3. Execution Mode Check (--json)
       ├── Enabled  ──> Abort immediately with JSON error
       └── Disabled ──> Secure Interactive Terminal Prompt (libc::termios)
```

1. **CLI Flag (`--password <pwd>`)**: Highest precedence. Useful for scripts and automated integration tests.
2. **Environment Variable (`OIFS_PASSWORD`)**: Preferred for CI/CD environments and background jobs to prevent secrets from appearing in `ps aux` process tables.
3. **Interactive Masked Prompt**: If neither flag nor environment variable is provided, `read_password` ([`src/bin/oifs.rs#L218-L256`](../../src/bin/oifs.rs#L218-L256)) disables terminal echo (`libc::ECHO`) via `libc::tcgetattr` / `libc::tcsetattr`, safely reading the password while masking input. Prompts are printed to `stderr` so stdout remains clean for shell pipes.
4. **Non-Interactive `--json` Enforcement**: In `--json` mode, interactive prompts are forbidden. If an encrypted image is opened without `--password` or `OIFS_PASSWORD`, the process immediately aborts with:
   ```json
   {"ok": false, "error": "Encrypted filesystem requires --password or OIFS_PASSWORD env in --json mode"}
   ```

**Password confirmation on creation** (`oifs -i disk.img create --encrypt`):
- Interactive mode prompts twice (`Enter password: ` and `Confirm password: `) to prevent accidental typos.
- If the password is fewer than 8 characters, a non-blocking warning is emitted to stderr: `⚠️ Warning: Password is shorter than 8 characters`.

---

### JSON Output Mode (`--json`)

The `--json` flag guarantees machine-readable outputs for automation, AI agent tools, and monitoring scripts:

- **Success Responses**: Emits JSON objects (e.g., `{"ok": true, "message": "..."}`) or formatted diagnostic reports.
- **Failure Responses**: Intercepts panics and errors in `main` ([`src/bin/oifs.rs#L358-L364`](../../src/bin/oifs.rs#L358-L364)), emitting `{"ok": false, "error": "<msg>"}` to stdout and exiting with status code 1.

#### Common JSON Success Schemas

| Subcommand | Success Schema | Notes |
| :--- | :--- | :--- |
| `create` | `{"ok": true, "message": "Filesystem created", "journal": boolean, "cipher": "string", "encryption_version": number}` | `journal` true if `--journal` specified; `cipher` and `encryption_version` only for encrypted images |
| `put` | `{"ok": true, "inode": <u64>, "bytes": <usize>}` | |
| `get` | `{"ok": true, "bytes": <usize>, "dest": "<path>"}` | |
| `cat` | `{"ok": true, "path": "<name>", "bytes": <usize>, "content": "<utf8_lossy>"}` | |
| `append` | `{"ok": true, "inode": <u64>, "total_bytes": <usize>}` | |
| `mkdir` | `{"ok": true, "inode": <u64>}` | |
| `rm` | `{"ok": true, "removed": "<path>", "inode": <u64>, "recursive": boolean}` | |
| `stat` | `{"ok": true, "path": "<path>", "inode": <u64>, "kind": "file\|directory", "size": <u64>, "compressed_size": <u64>, "encrypted": boolean, "seekable_64k": boolean, "created": "<timestamp>", "modified": "<timestamp>"}` | |
| `ls` | `[{"name": "<path>", "kind": "f\|d", "size": <u64>, "comp_size": <u64|null>, "modified": "<timestamp>"}]` | JSON array of entries |
| `analyze` | `{"ok": true, "total_blocks": <u64>, "used_blocks": <u64>, "free_blocks": <u64>, "free_runs": <u64>, "largest_free_run": <u64>, "avg_gap_size": <f64>, "fragmentation_ratio": <f64>}` | |
| `defrag` | `{"ok": true, "files_processed": <u64>, "bytes_moved": <u64>, "frag_before": <f64>, "frag_after": <f64>}` | |
| `migrate` | `{"ok": true, "from_version": <u32>, "to_version": <u32>, "inodes_rewritten": <u64>, "already_current": boolean}` | |
| `fsck` | Full `VerifyIntegrityReport` (pretty-printed) | |
| `truncate` | `{"ok": true, "path": "<path>", "size": <u64>}` | |
| `info` | `{"ok": true, "image": "<path>", "block_size": <u32>, "block_count": <u64>, "total_bytes": <u64>, "inode_count": <u64>, "data_block_start": <u64>, "format_version": <u32>, "encrypted": boolean, "encryption_version": <u32>, "cipher": "<string|null>", "journaled": boolean, "read_only": boolean}` | |
| `mount` | `{"ok": true, "backend": "nfs\|fuse", "mountpoint": "<path>", "read_only": boolean, "foreground": boolean, "allow_other": boolean}` | |
| `clone` | `{"ok": true, "src": "<path>", "dst": "<path>", "method": "<CloneMethod>"}` | |
| `transfer` | `{"ok": true, "src_inode": <u64>, "dst_inode": <u64>, "logical_bytes": <u64>, "physical_bytes": <u64>, "extents_transferred": <usize>, "method": "<TransferMethod>", "moved": boolean}` | Non-splice mode |
| `transfer` (splice) | `{"ok": true, "src_inode": <u64>, "dst_inode": <u64>, "bytes_spliced": <u64>, "logical_rmw_bytes": <u64>, "body_fast_path_bytes": <u64>, "physical_bytes": <u64>, "extents_transferred": <usize>, "src_blocks_freed": <u64>, "method": "<TransferMethod>", "trim_mode": "<string>"}` | Splice mode |
| `dict train` | `{"ok": true, "dict_id": <u32>, "bytes": <usize>, "output": "<path>"}` | |
| `resize` | `{"ok": true, "bytes_before": <u64>, "bytes_after": <u64>, "blocks_before": <u64>, "blocks_after": <u64>, "inodes_before": <u64>, "inodes_after": <u64>, "method": "<ResizeMethod>"}` | |
| `vacuum` | `{"ok": true, "bytes_before": <u64>, "bytes_after": <u64>, "bytes_reclaimed": <u64>, "blocks_before": <u64>, "blocks_after": <u64>, "blocks_relocated": <u64>, "method": "<ResizeMethod>"}` | |

---

### Subcommands Reference

All subcommands are invoked as `oifs [GLOBAL_OPTS] <SUBCOMMAND> [ARGS]`.

#### `create` — Create a new OIFS image

```
oifs -i <image.img> create [--size <MB>] [--encrypt] [--cipher <NAME>] [--journal]
```

| Argument | Description |
| :--- | :--- |
| `--size <MB>` | Size in MiB (default: 10). |
| `--encrypt` | Enable encryption (prompts for password). |
| `--cipher <NAME>` | Encryption cipher when `--encrypt` is set: `aes256-gcm` (default, XAES-256-GCM + AES-256-GCM-SIV) or `xchacha20-poly1305`. |
| `--journal` | Enable metadata WAL (journaling) for crash-safe metadata updates. Reserves 33 blocks (1 header + 128 KB ring) between the data bitmap and inode table. |

**Examples:**
```bash
# Create 100 MB plain image
oifs -i data.img create --size 100

# Create encrypted image with journaling
oifs -i secret.img create --size 50 --encrypt --journal

# Create with specific cipher (non-interactive)
OIFS_PASSWORD=secret oifs -i data.img create --size 20 --encrypt --cipher aes256-gcm --json
```

---

#### `put` — Import a file into the image

```
oifs -i <image.img> put <host_path> [remote_name] [--compress] [--no-compress] [--chunked] [--filter <MODE>] [--typesize <N>]
```

| Argument | Description |
| :--- | :--- |
| `host_path` | File path on host to import. |
| `remote_name` | Destination filename in OIFS (optional, defaults to host filename). |
| `--compress` | Always compress the file regardless of size. |
| `--no-compress` | Never compress the file. |
| `--chunked` / `--seekable` / `--chunked-64k` | Seekable 64KB chunked compression. |
| `--filter <MODE>` | Pre-compression filter: `none`, `delta`, `shuffle`, `bitshuffle`, `both` (numeric), `auto`. Default: `none`. |
| `--typesize <N>` | Element size in bytes for filter (1, 2, 4, 8). Default: auto (4 for numeric filters). |

**Examples:**
```bash
# Import with auto-selected compression filter
oifs -i data.img put ./log.txt --filter auto

# Import with seekable chunked compression
oifs -i data.img put ./big.bin --chunked

# Import without compression
oifs -i data.img put ./already_compressed.gz --no-compress
```

---

#### `filter-analyze` — Analyze a file and recommend optimal compression filters

```
oifs filter-analyze <host_path>
```

| Argument | Description |
| :--- | :--- |
| `host_path` | File path on host to analyze (does not require an image). |

**Output:** Human-readable report or JSON with entropy, Zstd size, compression ratio, and savings for each filter candidate, plus a recommended Blosc2 filter chain.

**Examples:**
```bash
oifs filter-analyze ./dataset.bin
oifs filter-analyze ./data.csv --json
```

---

#### `get` — Export a file from the image

```
oifs -i <image.img> get <remote_name> [host_path]
```

| Argument | Description |
| :--- | :--- |
| `remote_name` | Filename in OIFS. |
| `host_path` | Destination path on host (optional, defaults to remote filename). If host_path is a directory, file is saved there with remote filename. |

**Examples:**
```bash
oifs -i data.img get notes.txt
oifs -i data.img get notes.txt ./backup/notes.txt
```

---

#### `cat` — Print file contents to stdout

```
oifs -i <image.img> cat <remote_name>
```

| Argument | Description |
| :--- | :--- |
| `remote_name` | Filename in OIFS. |

**Examples:**
```bash
oifs -i data.img cat config.json
oifs -i data.img cat notes.txt --json
```

---

#### `info` — Display filesystem superblock and configuration

```
oifs -i <image.img> info
```

Shows block size, total blocks/bytes, inode capacity, format version, encryption status, cipher, journaling status, and read-only state.

**Examples:**
```bash
oifs -i data.img info
oifs -i data.img info --json
```

---

#### `stat` — Display inode metadata for a file or directory

```
oifs -i <image.img> stat <path>
```

| Argument | Description |
| :--- | :--- |
| `path` | Path in OIFS (use `/` or empty for root). |

**Output:** Path, inode, type, size, compressed size, encryption status, seekable-64k flag, created/modified timestamps.

**Examples:**
```bash
oifs -i data.img stat /notes.txt
oifs -i data.img stat / --json
```

---

#### `append` — Append content to a file in the image

```
oifs -i <image.img> append <remote_name> <content> [--no-newline]
```

| Argument | Description |
| :--- | :--- |
| `remote_name` | Destination filename in OIFS (created if missing). |
| `content` | Content to append. |
| `--no-newline` | Do not append a newline automatically. |

**Examples:**
```bash
oifs -i data.img append log.txt "New log entry"
oifs -i data.img append log.txt "No newline" --no-newline
```

---

#### `mkdir` — Create a directory

```
oifs -i <image.img> mkdir <dir_name>
```

| Argument | Description |
| :--- | :--- |
| `dir_name` | Directory name (path segments created, parent must exist). |

**Examples:**
```bash
oifs -i data.img mkdir docs
oifs -i data.img mkdir docs/drafts
```

---

#### `rm` — Delete a file or directory

```
oifs -i <image.img> rm <path> [-r|--recursive]
```

| Argument | Description |
| :--- | :--- |
| `path` | Path of the file or directory to delete. |
| `-r`, `--recursive` | Allow deleting a directory that still has contents. |

**Examples:**
```bash
oifs -i data.img rm old.txt
oifs -i data.img rm docs/drafts --recursive
```

---

#### `ls` — List files in the root directory or specified path

```
oifs -i <image.img> ls [path] [-r|--recursive]
```

| Argument | Description |
| :--- | :--- |
| `path` | Path to list (optional, defaults to root). |
| `-r`, `--recursive` | List recursively. |

**Output:** Table with name, size, compressed size, modified time. With `-r`, full paths from the specified root.

**Examples:**
```bash
oifs -i data.img ls
oifs -i data.img ls docs --recursive
oifs -i data.img ls --json
```

---

#### `analyze` — Analyze disk fragmentation

```
oifs -i <image.img> analyze
```

Shows total/used/free blocks, free runs (gaps), largest free run, average gap size, and fragmentation ratio.

**Examples:**
```bash
oifs -i data.img analyze
oifs -i data.img analyze --json
```

---

#### `defrag` — Defragment the filesystem

```
oifs -i <image.img> defrag [--mode <safe|inplace>]
```

| Argument | Description |
| :--- | :--- |
| `--mode <safe|inplace>` | Defragmentation mode (default: `safe`). `safe` creates a new image; `inplace` modifies directly (⚠️ data loss risk if interrupted). |

**Examples:**
```bash
oifs -i data.img defrag
oifs -i data.img defrag --mode inplace
```

---

#### `fsck` — Check filesystem structural consistency

```
oifs -i <image.img> fsck
```

Runs `verify_integrity()` checking for orphan inodes, leaked/missing/cross-linked blocks, and corrupted inodes. Exits with code 1 if corrupted.

**Examples:**
```bash
oifs -i data.img fsck
oifs -i data.img fsck --json
```

---

#### `migrate` — Upgrade legacy image to current inode format

```
oifs -i <image.img> migrate
```

Upgrades from v1 inode format to current fixed-width format. Safe to run on already-current images (no-op).

**Examples:**
```bash
oifs -i data.img migrate
```

---

#### `truncate` — Truncate or extend a file to specified size

```
oifs -i <image.img> truncate <path> -s|--size <bytes>
```

| Argument | Description |
| :--- | :--- |
| `path` | Remote path in OIFS. |
| `-s`, `--size <bytes>` | New size in bytes. |

**Examples:**
```bash
oifs -i data.img truncate log.txt --size 0
oifs -i data.img truncate sparse.bin --size 1048576
```

---

#### `mount` — Mount the OIFS image as a FUSE/NFS filesystem

```
oifs -i <image.img> mount <mountpoint> [--backend <auto|nfs|fuse>] [--port <N>] [--foreground] [--allow-other]
```

| Argument | Description |
| :--- | :--- |
| `mountpoint` | Directory where the filesystem will be mounted. |
| `--backend` | Mount backend: `auto` (macOS: nfs, Linux: fuse), `nfs` (built-in local NFSv3, zero kext), or `fuse`. Default: `auto`. |
| `--port` | Loopback TCP port for NFSv3 backend (0 = OS-assigned ephemeral port). Default: 0. |
| `--foreground` | Run attached in the foreground and log mount details to stderr. |
| `--allow-other` | Allow other users to access the mounted filesystem (`allow_other`, FUSE backend). |

**Examples:**
```bash
# Foreground mount on macOS (uses NFSv3 by default)
oifs -i data.img mount /mnt/data --foreground

# Background FUSE mount on Linux
oifs -i data.img mount /mnt/data --backend fuse

# Read-only NFS mount with custom port
oifs -i data.img mount /mnt/data --backend nfs --port 9050 --read-only
```

---

#### `clone` — Clone an entire OIFS image using OS CoW reflink

```
oifs clone <src> <dst>
```

| Argument | Description |
| :--- | :--- |
| `src` | Source OIFS image path (defaults to `--image` if omitted). |
| `dst` | Destination OIFS image path (must not already exist). |

Uses `APFS clonefile` (macOS) or `FICLONE` (Linux) for instant copy-on-write cloning.

**Examples:**
```bash
oifs -i data.img clone backup.img
oifs clone source.img dest.img
```

---

#### `transfer` — Fast cross-image file copy or move

```
oifs -i <src.img> transfer --to <dst.img> <src_path> [--dest <dst_path>] [--move] [--overwrite] [--to-password <pwd>] [--offset <N>] [--len <N>] [--dst-offset <N>] [--trim-mode <keep|punch-hole|collapse>]
```

| Argument | Description |
| :--- | :--- |
| `--to <dst.img>` | Destination OIFS image path. |
| `src_path` | Source file path inside the source image. |
| `--dest <dst_path>` | Destination file path inside destination image (defaults to src_path). |
| `--move` | Remove source file after destination commits and flushes. |
| `--overwrite` | Overwrite existing file at destination. |
| `--to-password <pwd>` | Password for encrypted destination image. |
| `--offset <N>` | Sub-range byte offset in source file (enables `splice_range_to`). |
| `--len <N>` | Sub-range byte length to splice (defaults to remaining source bytes from `--offset`). |
| `--dst-offset <N>` | Sub-range byte offset in destination file (defaults to `--offset` or 0). |
| `--trim-mode <keep|punch-hole|collapse>` | Source trim mode for sub-range splice. Default: `keep`. |

Uses 3-tier optimization: `FICLONERANGE` → `copy_file_range` → raw block copy for direct session-to-session transfers.

**Examples:**
```bash
# Copy file between images
oifs -i src.img transfer --to dst.img notes.txt

# Move file (removes source after copy)
oifs -i src.img transfer --to dst.img notes.txt --move

# Splice a range (e.g., first 1MB) with punch-hole trim
oifs -i src.img transfer --to dst.img big.bin --offset 0 --len 1048576 --trim-mode punch-hole
```

---

#### `dict` — Zstd dictionary utilities

```
oifs -i <image.img> dict train [--dir <path>] --output <host_path> [--max-size <bytes>] [--max-samples <N>]
```

| Subcommand | Description |
| :--- | :--- |
| `train` | Train a Zstd dictionary from sample files inside an OIFS directory. |

| Argument | Description |
| :--- | :--- |
| `--dir <path>` | Directory path inside the image (e.g., `/` or `/logs`). Default: `/`. |
| `--output <host_path>` | Host output path for the trained Zstd dictionary. |
| `--max-size <bytes>` | Target dictionary size in bytes (256..=16777216). Default: 112640. |
| `--max-samples <N>` | Maximum number of regular files sampled from `--dir`. Default: 256. |

**Examples:**
```bash
oifs -i data.img dict train --dir /logs --output ./dict.zst --max-size 65536
```

---

#### `resize` — Resize (grow or shrink) an OIFS image container

```
oifs -i <image.img> resize [--size <MiB>] [--bytes <N>]
```

| Argument | Description |
| :--- | :--- |
| `--size <MiB>` | New target image size in MiB. |
| `--bytes <N>` | New target image size in exact bytes (rounded up to 4 KiB blocks). |

Exactly one of `--size` or `--bytes` must be specified. Supports in-place grow, in-place shrink, and cross-boundary atomic relayout.

**Examples:**
```bash
oifs -i data.img resize --size 200
oifs -i data.img resize --bytes 1073741824
```

---

#### `vacuum` — Compact used blocks and shrink the image to reclaim unused space

```
oifs -i <image.img> vacuum [--headroom-mb <N>] [--headroom-pct <N>] [--min-size-mb <N>] [--no-relayout]
```

| Argument | Description |
| :--- | :--- |
| `--headroom-mb <N>` | Minimum free headroom to retain in MiB. Default: 1. |
| `--headroom-pct <N>` | Free headroom percentage relative to used data blocks (0..=100). Default: 15. |
| `--min-size-mb <N>` | Minimum image size floor in MiB (0 = no floor). Default: 0. |
| `--no-relayout` | Disallow atomic cross-boundary re-layout (in-place shrink only). |

**Examples:**
```bash
oifs -i data.img vacuum
oifs -i data.img vacuum --headroom-mb 10 --no-relayout
```

---

## `oifs_mcp` — MCP Server Reference

### Purpose

`oifs_mcp` is an MCP (Model Context Protocol) server that exposes OIFS filesystem operations as tools for AI agents via stdio. It runs as a long-lived process communicating JSON-RPC over stdin/stdout.

### Launch Arguments

```
oifs_mcp [IMAGE_PATH] [--size <MB>] [--journal] [--auto-grow[=MAX_MB]] [--read-only] [--no-mmap] [--dict <PATH>] [--cipher <NAME>]
```

| Argument | Description |
| :--- | :--- |
| `IMAGE_PATH` | Path to the OIFS image file (positional, optional, default: `agent_memory.img`). |
| `--size <MB>` | Initial size when creating a new image (default: 10 MB). |
| `--journal` | Enable metadata WAL journaling when creating a new image. |
| `--auto-grow[=MAX_MB]` | Enable transparent auto-grow on capacity exhaustion (optional hard cap in MB). |
| `--read-only` | Open existing image in strict read-only mode (`F_RDLCK`). |
| `--no-mmap` | Use pure positional `pread`/`pwrite` I/O instead of `mmap`. |
| `--dict <PATH>` | Load a trained Zstd dictionary file from host at startup. |
| `--cipher <NAME>` | Encryption cipher for new encrypted images: `aes256-gcm` (default) or `xchacha20-poly1305`. |
| `-h`, `--help` | Show help. |

**Encryption:** The image is opened (or created) as encrypted when the `OIFS_PASSWORD` environment variable is set. There is no `--encrypt` or `--password` CLI flag; the environment variable is the sole mechanism.

**Examples:**
```bash
# Start MCP server with new 50 MB image
oifs_mcp memory.img --size 50 --journal

# Start with encryption (requires OIFS_PASSWORD env)
OIFS_PASSWORD=secret oifs_mcp secure.img --size 20 --cipher aes256-gcm

# Start read-only with auto-grow cap
oifs_mcp data.img --read-only --auto-grow=100

# Start with custom Zstd dictionary
oifs_mcp data.img --dict ./custom_dict.zst
```

### Exposed MCP Tools

The server registers **18 tools** (all return JSON responses with `"ok": true` on success or `"ok": false, "error": "<message>"` on failure):

| Tool | Description | Parameters |
| :--- | :--- | :--- |
| `write_file` | Write (create or overwrite) a file inside the OIFS sandbox image. Parent directories must already exist. | `path: string`, `content: string` |
| `read_file` | Read UTF-8 file contents with anti-token-drain pagination (default 256 KiB cap; pass `offset` and `max_bytes` up to 4 MiB for large files). | `path: string`, `offset?: number`, `max_bytes?: number` |
| `list_dir` | List files and directories as JSONL with anti-token-drain pagination (default 500 entries, max 5000 via `offset` and `limit`). | `path: string`, `offset?: number`, `limit?: number` |
| `mkdir` | Create a directory inside the OIFS sandbox image. Parent directories must exist. | `path: string` |
| `delete_file` | Delete a file from the OIFS sandbox image. | `path: string` |
| `truncate_file` | Truncate or extend a file to the specified size in bytes. | `path: string`, `size: number` |
| `append_file` | Append a line to a file (creates if not exists). Ideal for JSONL memory logs. Auto-adds newline if missing. | `path: string`, `content: string` |
| `rename_path` | Atomically rename or move a file or directory (POSIX overwrite semantics). | `old_path: string`, `new_path: string` |
| `stat_path` | Inspect metadata of a file or directory. | `path: string` |
| `write_batch` | Execute multiple create_file, mkdir, delete, and rename operations atomically via WriteBatch. | `ops: array` (each: `create_file`\|`mkdir`\|`delete`\|`rename`) |
| `resize_image` | Online grow or resize the OIFS container image (supports in-place and cross-boundary relayout). | `size_bytes: number`, `grow_only?: boolean` |
| `vacuum_image` | Reclaim trailing free blocks and compact sparse space. | `min_headroom_bytes?: number`, `headroom_percent?: number`, `min_image_bytes?: number`, `allow_relayout?: boolean` |
| `configure_auto_grow` | Configure dynamic Auto-Grow policy (rejected on read-only mounts). | `enabled: boolean`, `growth_factor?: number`, `min_increment_bytes?: number`, `max_size_bytes?: number`, `allow_relayout?: boolean` |
| `train_zstd_dict` | Train a custom Zstd dictionary from sample files inside a directory, optionally save it inside the image, and register/activate it. | `dir_path: string`, `save_path?: string`, `max_dict_bytes?: number`, `max_samples?: number`, `activate?: boolean` |
| `load_zstd_dict` | Load and register a trained Zstd dictionary stored inside the OIFS image. | `path: string`, `activate?: boolean` |
| `set_default_zstd_dict` | Set or clear (omit/null) the active default Zstd compression dictionary ID on this mount. | `dict_id?: number` |
| `verify_integrity` | Run online structural consistency check (fsck) on the OIFS image. | (none) |
| `status` | Show filesystem status: image path, byte size, read-only/auto-grow state, Zstd dictionaries, total/used/free blocks, and fragmentation ratio. | (none) |

### `write_batch` Operations

The `write_batch` tool accepts an ordered list of operations that commit atomically:

| Operation | Parameters |
| :--- | :--- |
| `create_file` | `path: string`, `content: string`, `compression?: "auto"\|"never"\|"always"\|"seekable"` |
| `mkdir` | `path: string` |
| `delete` | `path: string` |
| `rename` | `old_path: string`, `new_path: string` |

### Environment Variables

| Variable | Description |
| :--- | :--- |
| `OIFS_PASSWORD` | If set, opens (or creates) the image as encrypted. Required to open an existing encrypted image. |

### Response Format

All tools return JSON objects. Success responses include `"ok": true` plus tool-specific fields. Errors return:
```json
{"ok": false, "error": "<message>"}
```

### Anti-Token-Drain Pagination

- `read_file`: Default 256 KiB per call, max 4 MiB. Returns truncation notice with next `offset` if file continues.
- `list_dir`: Default 500 entries per call, max 5000. Returns `has_more`, `next_offset`, `total_entries` for pagination.

### Exit Codes

| Code | Meaning |
| :--- | :--- |
| 0 | Success (server ran until client disconnected) |
| 1 | Startup error (invalid args, cannot open image, password required but not provided) |

---

## Exit Codes (oifs)

| Code | Meaning |
| :--- | :--- |
| 0 | Success |
| 1 | General error (invalid arguments, I/O error, operation failed) |
| 1 | `--json` mode: encrypted image opened without `--password` or `OIFS_PASSWORD` |

---

## Concurrency & IPC Modes

| Mode | Flags | Use Case |
| :--- | :--- | :--- |
| Standalone | (none) | Single process, direct file access. |
| Local IPC | `--ipc` | Multiple processes on same machine share a Master via Unix Domain Sockets. |
| Network | `--network` or `--bind` | Cross-machine via TCP (NFS, Lustre, multi-node). Use `--allow-remote-ipc` for non-loopback binds (only over WireGuard/IPsec/SSH tunnel). |

The `OifsSession` abstraction routes commands automatically based on mode.

---

## Related Pages

- [Quickstart](../quickstart.md)
- [Basic Operations](../workflows/basic_operations.md)
- [Encrypted Workflows](../workflows/encrypted_workflows.md)
- [MCP Workflow](../workflows/mcp_workflow.md)
- [Testing & Verification](../operations/testing_and_verification.md)
