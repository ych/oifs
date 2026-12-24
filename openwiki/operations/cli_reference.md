---
type: "Reference"
title: "CLI Reference"
description: "Complete reference for the oifs and oifs_mcp CLI commands: global flags, subcommands, arguments, JSON output, and exit codes."
tags: ["cli", "reference", "operations", "oifs", "oifs_mcp"]
verified:
  - by: openwiki/0.9.0
    at: 2026-12-22T15:22:16.334Z
sources:
  - id: openwiki-source-1d8ff572dc201d9ae2619645
    resource: repo://src/bin/oifs_mcp.rs
  - id: openwiki-source-c4c0d1a8305275c15968c047
    resource: repo://src/bin/oifs.rs
generated: { by: "openwiki/0.9.0", at: "2026-12-22T15:22:16.334Z" }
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
| | `--password-file <PATH>` | Read filesystem password from a host file instead of passing `--password` on argv (single trailing newline trimmed). |
| | `--password-fd <FD>` | Read filesystem password from an inherited OS file descriptor instead of `--password` on argv (single trailing newline trimmed). |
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

### Password Resolution (5-Tier Hierarchy)

When interacting with encrypted filesystems, `oifs` determines passphrases according to a strict precedence hierarchy ([`src/bin/oifs.rs#L519-L601`](../../src/bin/oifs.rs#L519-L601)):

```
1. CLI Argument (--password <PWD>)
       │ (Present?) ── Yes ──> Use CLI argument
       No
2. CLI Argument (--password-file <PATH>)
       │ (Present?) ── Yes ──> Read password from file
       No
3. CLI Argument (--password-fd <FD>)
       │ (Present?) ── Yes ──> Read password from file descriptor
       No
4. Environment Variable (OIFS_PASSWORD)
       │ (Present?) ── Yes ──> Use environment variable
       No
5. Execution Mode Check (--json)
       ├── Enabled  ──> Abort immediately with JSON error
       └── Disabled ──> Secure Interactive Terminal Prompt (libc::termios)
```

1. **CLI Flag (`--password <pwd>`)**: Highest precedence. Useful for scripts and automated integration tests.
2. **Password File (`--password-file <PATH>`)**: Reads password from a file (trailing newline trimmed). Preferred over `--password` to avoid secrets in `ps aux` process tables.
3. **Password FD (`--password-fd <FD>`)**: Reads password from an inherited Unix file descriptor (trailing newline trimmed). Useful for passing secrets via `systemd` sockets or shell process substitution.
4. **Environment Variable (`OIFS_PASSWORD`)**: Preferred for CI/CD environments and background jobs to prevent secrets from appearing in `ps aux` process tables.
5. **Interactive Masked Prompt**: If neither flag nor environment variable is provided, `read_password` ([`src/bin/oifs.rs#L218-L256`](../../src/bin/oifs.rs#L218-L256)) disables terminal echo (`libc::ECHO`) via `libc::tcgetattr` / `libc::tcsetattr`, safely reading the password while masking input. Prompts are printed to `stderr` so stdout remains clean for shell pipes.
6. **Non-Interactive `--json` Enforcement**: In `--json` mode, interactive prompts are forbidden. If an encrypted image is opened without `--password`, `--password-file`, `--password-fd`, or `OIFS_PASSWORD`, the process immediately aborts with:
   ```json
   {"ok": false, "error": "Encrypted filesystem requires --password, --password-file, --password-fd, or OIFS_PASSWORD env in --json mode"}
   ```

**Password confirmation on creation** (`oifs -i disk.img create --encrypt`):
- Interactive mode prompts twice (`Enter password: ` and `Confirm password: `) to prevent accidental typos.
- If the password is fewer than 8 characters, a non-blocking warning is emitted to stderr: `⚠️ Warning: Password is shorter than 8 characters`.

---

### JSON Output Mode (`--json`)

The `--json` flag guarantees machine-readable outputs for automation, AI agent tools, and monitoring scripts:

- **Success Responses**: Emits JSON objects (e.g., `{"ok": true, "message": "..."}`) or formatted diagnostic reports.
- **Failure Responses**: Intercepts panics and errors in `main` ([`src/bin/oifs.rs#L358-L364`](../../src/bin/oifs.rs#L358-L364)), emitting `{"ok": false, "error": "<msg>"}` to stdout and exiting with status code 1.

---

### Exit Codes

| Code | Meaning |
| :--- | :--- |
| `0` | Success |
| `1` | General error (I/O, encryption, invalid arguments, fsck failures, etc.) |
| `2` | Usage error (invalid flags, missing required arguments — from clap) |

In `--json` mode, **all** error exits use code `1` with a JSON error object on stdout.

---

### Subcommands (25 total)

The following subcommands are organized by functional area. Each has an anchor for cross-referencing (e.g., `#create`, `#put`, `#oifs-mcp-status`).

#### Image Lifecycle

##### `create` {#create}

Create a new OIFS image.

```
oifs -i <image.img> create [--size <MB>] [--encrypt] [--cipher <NAME>] [--journal] [--argon2-mem-kib <KIB>] [--argon2-time <N>] [--argon2-lanes <N>]
```

| Argument | Description |
| :--- | :--- |
| `--size <MB>` | Image size in MiB (default: 10) |
| `--encrypt` | Enable encryption (prompts for password) |
| `--cipher <NAME>` | Encryption cipher: `aes256-gcm` (default, XAES-256-GCM + AES-256-GCM-SIV) or `xchacha20-poly1305` |
| `--journal` | Enable metadata WAL journaling (reserves 33 blocks) |
| `--argon2-mem-kib` | Argon2id memory cost in KiB (default: 65536 = 64 MiB) |
| `--argon2-time` | Argon2id iterations (default: 3) |
| `--argon2-lanes` | Argon2id parallelism lanes (default: 4) |

**JSON Success**:
```json
{"ok": true, "message": "Filesystem created", "journal": false}
```
**JSON Success (encrypted)**:
```json
{"ok": true, "message": "Encrypted filesystem created", "journal": false, "cipher": "aes256-gcm", "encryption_version": 3, "argon2": {"m_cost_kib": 65536, "t_cost": 3, "p_cost": 4}}
```

##### `info` {#info}

Display filesystem superblock and configuration information.

```
oifs -i <image.img> info [--metrics]
```

| Argument | Description |
| :--- | :--- |
| `--metrics` | Include runtime latency, cache, and WAL metrics snapshot |

**JSON Success**:
```json
{
  "ok": true,
  "image": "disk.img",
  "block_size": 4096,
  "block_count": 2560,
  "total_bytes": 10485760,
  "inode_count": 65536,
  "data_block_start": 256,
  "format_version": 3,
  "encrypted": false,
  "encryption_version": 0,
  "cipher": null,
  "keyslot_count": 0,
  "keyslots": [],
  "journaled": false,
  "read_only": false,
  "master_epoch": 1,
  "feature_flags": {"compat": 0, "ro_compat": 0, "incompat": 0}
}
```

##### `clone` {#clone}

Clone an entire OIFS image using OS CoW reflink (APFS `clonefile` / Linux `FICLONE`).

```
oifs clone <src.img> <dst.img>
```

No `--image` flag required; source and destination are positional arguments.

**JSON Success**:
```json
{"ok": true, "src": "src.img", "dst": "dst.img", "method": "Ficlone"}
```

##### `resize` {#resize}

Grow or shrink an OIFS image container.

```
oifs -i <image.img> resize [--size <MiB>] [--bytes <N>]
```

| Argument | Description |
| :--- | :--- |
| `--size <MiB>` | New target size in MiB |
| `--bytes <N>` | New target size in exact bytes (rounded up to 4 KiB blocks) |

Exactly one of `--size` or `--bytes` is required.

**JSON Success**:
```json
{"ok": true, "bytes_before": 10485760, "bytes_after": 67108864, "blocks_before": 2560, "blocks_after": 16384, "inodes_before": 65536, "inodes_after": 65536, "method": "atomic_relayout"}
```

##### `vacuum` {#vacuum}

Compact used blocks and shrink the image to reclaim unused space.

```
oifs -i <image.img> vacuum [--headroom-mb <N>] [--headroom-pct <0-100>] [--min-size-mb <N>] [--no-relayout]
```

| Argument | Description |
| :--- | :--- |
| `--headroom-mb <N>` | Minimum free headroom to retain in MiB (default: 1) |
| `--headroom-pct <0-100>` | Free headroom percentage relative to used data blocks (default: 15) |
| `--min-size-mb <N>` | Minimum image size floor in MiB (default: 0 = no floor) |
| `--no-relayout` | Disallow atomic cross-boundary re-layout (in-place shrink only) |

**JSON Success**:
```json
{"ok": true, "bytes_before": 67108864, "bytes_after": 20971520, "bytes_reclaimed": 46137344, "blocks_before": 16384, "blocks_after": 5120, "blocks_relocated": 128, "method": "atomic_relayout"}
```

#### File Operations

##### `ls` {#ls}

List files in the root directory or specified path.

```
oifs -i <image.img> ls [<path>] [-r|--recursive]
```

| Argument | Description |
| :--- | :--- |
| `<path>` | Path to list (optional, defaults to root) |
| `-r, --recursive` | List recursively |

**JSON Success** (array of entries):
```json
[
  {"name": "file.txt", "kind": "f", "size": 1024, "comp_size": 512, "modified": "2024-01-15 14:30:00"},
  {"name": "dir", "kind": "d", "size": 0, "comp_size": null, "modified": "2024-01-15 14:25:00"}
]
```

##### `put` {#put}

Import a file into the image.

```
oifs -i <image.img> put <host_path> [<remote_name>] [--compress] [--no-compress] [--chunked] [--filter <MODE>] [--typesize <1|2|4|8>]
```

| Argument | Description |
| :--- | :--- |
| `<host_path>` | File path on host |
| `<remote_name>` | Destination filename in OIFS (optional, defaults to host filename) |
| `--compress` | Always compress the file regardless of size |
| `--no-compress` | Never compress the file |
| `--chunked` | Seekable 64KB chunked compression (aliases: `--seekable`, `--chunked-64k`) |
| `--filter <MODE>` | Pre-compression filter: `none`, `delta`, `shuffle`, `bitshuffle`, `both`, `auto`, `numeric` (default: `none`) |
| `--typesize <N>` | Element size in bytes for filter: 1, 2, 4, 8 (default: 4) |

**JSON Success**:
```json
{"ok": true, "inode": 42, "bytes": 1048576}
```

##### `get` {#get}

Export a file from the image.

```
oifs -i <image.img> get <remote_name> [<host_path>]
```

| Argument | Description |
| :--- | :--- |
| `<remote_name>` | Filename in OIFS |
| `<host_path>` | Destination path on host (optional, defaults to remote filename) |

**JSON Success**:
```json
{"ok": true, "bytes": 1048576, "dest": "extracted.bin"}
```

##### `cat` {#cat}

Print file contents from the image to stdout.

```
oifs -i <image.img> cat <remote_name>
```

**JSON Success**:
```json
{"ok": true, "path": "file.txt", "bytes": 1024, "content": "file contents..."}
```

Non-JSON mode writes raw bytes to stdout.

##### `stat` {#stat}

Display inode metadata for a file or directory.

```
oifs -i <image.img> stat <path>
```

**JSON Success**:
```json
{"ok": true, "path": "file.txt", "inode": 42, "kind": "file", "size": 1024, "compressed_size": 512, "encrypted": false, "seekable_64k": false, "created": "2024-01-15 14:30:00", "modified": "2024-01-15 14:30:00", "xattrs": []}
```

##### `append` {#append}

Append content to a file in the image (creates file if missing).

```
oifs -i <image.img> append <remote_name> <content> [--no-newline]
```

| Argument | Description |
| :--- | :--- |
| `<remote_name>` | Destination filename in OIFS |
| `<content>` | Content to append |
| `--no-newline` | Do not append a newline automatically |

**JSON Success**:
```json
{"ok": true, "inode": 42, "total_bytes": 2048}
```

##### `mkdir` {#mkdir}

Create a directory.

```
oifs -i <image.img> mkdir <dir_name>
```

**JSON Success**:
```json
{"ok": true, "inode": 43}
```

##### `rm` {#rm}

Delete a file or directory.

```
oifs -i <image.img> rm <path> [-r|--recursive]
```

| Argument | Description |
| :--- | :--- |
| `<path>` | Path of the file or directory to delete |
| `-r, --recursive` | Allow deleting a directory that still has contents |

**JSON Success**:
```json
{"ok": true, "removed": "dir", "inode": 43, "recursive": true}
```

##### `truncate` {#truncate}

Truncate or extend a file to the specified size.

```
oifs -i <image.img> truncate <path> --size <bytes>
```

**JSON Success**:
```json
{"ok": true, "path": "file.txt", "size": 2048}
```

##### `transfer` {#transfer}

Fast cross-image file copy or move (3-tier: `FICLONERANGE` → `copy_file_range` → raw blocks).

```
oifs -i <src.img> transfer --to <dst.img> <src_path> [--dest <dst_path>] [--move] [--overwrite] [--to-password <STR>] [--to-password-file <PATH>] [--offset <N>] [--len <N>] [--dst-offset <N>] [--trim-mode <keep|punch-hole|collapse>]
```

| Argument | Description |
| :--- | :--- |
| `--to <PATH>` | Destination OIFS image path (required) |
| `<src_path>` | Source file path inside the source image |
| `--dest <PATH>` | Destination file path inside destination image (defaults to src_path) |
| `--move` | Remove source file after destination commits and flushes |
| `--overwrite` | Overwrite existing file at destination |
| `--to-password <STR>` | Password for encrypted destination image |
| `--to-password-file <PATH>` | Read destination password from host file |
| `--offset <N>` | Sub-range byte offset in source file (enables `splice_range_to`) |
| `--len <N>` | Sub-range byte length to splice (defaults to remaining source bytes from `--offset`) |
| `--dst-offset <N>` | Sub-range byte offset in destination file (defaults to `--offset` or 0) |
| `--trim-mode <MODE>` | Source trim mode for sub-range splice: `keep`, `punch-hole`, `collapse` (default: `keep`) |

**JSON Success** (whole file):
```json
{"ok": true, "src_inode": 42, "dst_inode": 43, "logical_bytes": 1048576, "physical_bytes": 1048576, "extents_transferred": 1, "method": "Ficlonerange", "moved": false}
```

**JSON Success** (splice sub-range):
```json
{"ok": true, "src_inode": 42, "dst_inode": 43, "bytes_spliced": 65536, "logical_rmw_bytes": 65536, "body_fast_path_bytes": 65536, "physical_bytes": 0, "extents_transferred": 1, "src_blocks_freed": 16, "method": "ZeroCopySplice", "trim_mode": "keep"}
```

#### Maintenance & Diagnostics

##### `analyze` {#analyze}

Analyze disk fragmentation.

```
oifs -i <image.img> analyze
```

**JSON Success**:
```json
{"ok": true, "total_blocks": 2560, "used_blocks": 1280, "free_blocks": 1280, "free_runs": 45, "largest_free_run": 200, "avg_gap_size": 28.44, "fragmentation_ratio": 0.034}
```

##### `defrag` {#defrag}

Defragment the filesystem.

```
oifs -i <image.img> defrag [--mode <safe|inplace>]
```

| Argument | Description |
| :--- | :--- |
| `--mode <MODE>` | Defragmentation mode: `safe` (COW, default) or `inplace` (direct modification, risky if interrupted) |

**JSON Success**:
```json
{"ok": true, "files_processed": 42, "bytes_moved": 5242880, "frag_before": 0.034, "frag_after": 0.002}
```

##### `fsck` {#fsck}

Check filesystem structural consistency.

```
oifs -i <image.img> fsck
```

**JSON Success**:
```json
{"ok": true, "is_clean": true, "orphan_inodes": [], "leaked_blocks": [], "missing_blocks": [], "cross_linked_blocks": [], "corrupted_inodes": []}
```

Exits with code `1` if `is_clean` is `false`.

##### `scrub` {#scrub}

Online read-only scrub of headers, metadata block CRCs, and embedded KV containers.

```
oifs -i <image.img> scrub
```

**JSON Success**:
```json
{"ok": true, "is_clean": true, "metadata_crc_enabled": true, "inodes_checked": 128, "indirect_blocks_checked": 45, "directory_blocks_checked": 12, "xattr_blocks_checked": 3, "kv_manifests_checked": 2, "kv_sst_files_checked": 4, "kv_sst_blocks_checked": 8, "issues": []}
```

Exits with code `1` if `is_clean` is `false`.

##### `migrate` {#migrate}

Upgrade a legacy image to the current inode format.

```
oifs -i <image.img> migrate
```

**JSON Success**:
```json
{"ok": true, "from_version": 1, "to_version": 3, "inodes_rewritten": 128, "already_current": false}
```

##### `filter-analyze` {#filter-analyze}

Analyze a file and recommend optimal blosc2-style compression filters.

```
oifs filter-analyze <host_path>
```

No `--image` flag required; operates on a host file directly.

**JSON Success**:
```json
{
  "original_size": 1048576,
  "baseline_compressed_size": 524288,
  "baseline_entropy": 4.2,
  "best_config": {"delta": true, "shuffle": false, "bitshuffle": false, "typesize": 4},
  "best_report": {"label": "delta", "entropy": 3.1, "compressed_size": 393216, "compression_ratio": 2.67, "space_savings_percent": 25.0},
  "candidates": [...]
}
```

#### Encryption & Key Management

##### `passwd` {#passwd}

Change an encrypted container's password in O(1) without re-encrypting file data.

```
oifs -i <image.img> passwd [--old-password <STR>] [--new-password <STR>] [--new-password-file <PATH>] [--new-password-fd <FD>] [--argon2-mem-kib <KIB>] [--argon2-time <N>] [--argon2-lanes <N>]
```

| Argument | Description |
| :--- | :--- |
| `--old-password` | Current password (falls back to global password resolution) |
| `--new-password` | New password (prompts when omitted outside `--json` mode) |
| `--new-password-file` | Read new password from host file |
| `--new-password-fd` | Read new password from inherited file descriptor |
| `--argon2-mem-kib` | Argon2id memory cost for rotated keyslot (default: 65536) |
| `--argon2-time` | Argon2id iterations for rotated keyslot (default: 3) |
| `--argon2-lanes` | Argon2id parallelism lanes for rotated keyslot (default: 4) |

**JSON Success**:
```json
{"ok": true, "slot_id": 0, "argon2": {"m_cost_kib": 65536, "t_cost": 3, "p_cost": 4}}
```

##### `keyslot list` {#keyslot-list}

List configured Block 0 encryption keyslots.

```
oifs -i <image.img> keyslot list
```

**JSON Success**:
```json
{"ok": true, "keyslots": [{"slot_id": 0, "kind": "Password", "argon2_params": {"m_cost_kib": 65536, "t_cost": 3, "p_cost": 4}}]}
```

##### `keyslot add-password` {#keyslot-add-password}

Add an additional password keyslot wrapping the same container DEK.

```
oifs -i <image.img> keyslot add-password [--new-password <STR>] [--new-password-file <PATH>] [--new-password-fd <FD>] [--argon2-mem-kib <KIB>] [--argon2-time <N>] [--argon2-lanes <N>]
```

**JSON Success**:
```json
{"ok": true, "slot_id": 1}
```

##### `keyslot remove` {#keyslot-remove}

Remove a keyslot by ID (refuses removing the last remaining slot).

```
oifs -i <image.img> keyslot remove <slot_id>
```

**JSON Success**:
```json
{"ok": true, "removed_slot_id": 1}
```

#### Dictionary Utilities

##### `dict train` {#dict-train}

Train a Zstd dictionary from sample files stored inside an OIFS directory.

```
oifs -i <image.img> dict train [--dir <PATH>] -o <OUTPUT> [--max-size <BYTES>] [--max-samples <N>]
```

| Argument | Description |
| :--- | :--- |
| `--dir <PATH>` | Directory path inside the image (default: `/`) |
| `-o, --output <PATH>` | Host output path for the trained Zstd dictionary |
| `--max-size <BYTES>` | Target dictionary size in bytes (256..=16777216, default: 112640) |
| `--max-samples <N>` | Maximum number of regular files sampled (default: 256) |

**JSON Success**:
```json
{"ok": true, "dict_id": 123456789, "bytes": 112640, "output": "dict.zst"}
```

#### Extended Attributes (xattrs)

##### `xattr get` {#xattr-get}

Get an extended attribute value for a file or directory.

```
oifs -i <image.img> xattr get <path> <name>
```

| Argument | Description |
| :--- | :--- |
| `<path>` | Path in OIFS |
| `<name>` | Extended attribute name (e.g. `user.tag`) |

**JSON Success**:
```json
{"ok": true, "path": "file.txt", "name": "user.tag", "value": "important", "len": 9}
```

##### `xattr set` {#xattr-set}

Set an extended attribute value on a file or directory.

```
oifs -i <image.img> xattr set <path> <name> <value> [--create] [--replace]
```

| Argument | Description |
| :--- | :--- |
| `<path>` | Path in OIFS |
| `<name>` | Extended attribute name |
| `<value>` | Attribute value (UTF-8 string) |
| `--create` | Fail if the attribute already exists (XATTR_CREATE) |
| `--replace` | Fail if the attribute does not already exist (XATTR_REPLACE) |

**JSON Success**:
```json
{"ok": true, "path": "file.txt", "name": "user.tag", "len": 9}
```

##### `xattr list` {#xattr-list}

List extended attribute names on a file or directory.

```
oifs -i <image.img> xattr list <path>
```

**JSON Success**:
```json
{"ok": true, "path": "file.txt", "xattrs": ["user.tag", "user.comment"]}
```

##### `xattr rm` {#xattr-rm}

Remove an extended attribute from a file or directory.

```
oifs -i <image.img> xattr rm <path> <name>
```

**JSON Success**:
```json
{"ok": true, "path": "file.txt", "name": "user.tag", "removed": true}
```

#### Mounting (FUSE / NFS)

##### `mount` {#mount}

Mount the OIFS image as a FUSE filesystem.

```
oifs -i <image.img> mount <mountpoint> [--backend <auto|nfs|fuse>] [--port <N>] [--foreground] [--allow-other]
```

| Argument | Description |
| :--- | :--- |
| `<mountpoint>` | Directory where the filesystem will be mounted |
| `--backend <BACKEND>` | Mount backend: `auto` (macOS: nfs, Linux: fuse), `nfs` (built-in local NFSv3, zero kext), or `fuse` (default: `auto`) |
| `--port <N>` | Loopback TCP port for NFSv3 backend (0 = OS-assigned ephemeral port, default: 0) |
| `--foreground` | Run attached in the foreground and log mount details to stderr |
| `--allow-other` | Allow other users to access the mounted filesystem (`allow_other`, FUSE backend) |

**JSON Success**:
```json
{"ok": true, "backend": "fuse", "mountpoint": "/mnt/oifs", "read_only": false, "foreground": true, "allow_other": false}
```

---

## `oifs_mcp` — MCP Server Reference {#oifs-mcp}

The `oifs_mcp` binary runs as an MCP server over stdio, exposing OIFS filesystem operations as tools for AI agents. It is designed for **local-only, zero-telemetry** operation with built-in anti-token-drain pagination bounds.

### Server Configuration

The server accepts the following command-line options:

| Option | Description |
| :--- | :--- |
| `[IMAGE_PATH]` | Optional positional argument for the image file (default: `agent_memory.img`) |
| `--size <MB>` | Initial size when creating a new image (default: 10 MB) |
| `--journal` | Enable metadata WAL journaling when creating a new image |
| `--no-mmap` | Use pure positional pread/pwrite I/O (zero mmap) |
| `--read-only` | Open existing image in strict read-only mode (F_RDLCK) |
| `--auto-grow[=MAX_MB]` | Enable transparent auto-grow on capacity exhaustion (optional cap in MB) |
| `--dict <PATH>` | Load a trained Zstd dictionary file from host at startup |
| `--cipher <NAME>` | Encryption cipher for new encrypted images: `aes256-gcm` (default) or `xchacha20-poly1305` |
| `--print-schema` | Print deterministic MCP tools & resources JSON schema to stdout and exit |
| `-h, --help` | Show help |

### Environment Variables

| Variable | Purpose |
| :--- | :--- |
| `OIFS_PASSWORD` | If set, opens (or creates) the image as encrypted. Required to open an existing encrypted image. |

### Exposed Tools (18 total) {#oifs-mcp-tools}

The server registers the following MCP tools via the `rmcp` crate's derive macro. All tools return JSON strings (not structured JSON objects) to comply with MCP protocol expectations.

| Tool | Description | Key Parameters |
| :--- | :--- | :--- |
| `write_file` | Write (create or overwrite) a file inside the OIFS sandbox. Parent directories must already exist. | `path: string`, `content: string` |
| `read_file` | Read UTF-8 file contents with anti-token-drain pagination (default 256 KiB cap; pass `offset` and `max_bytes` up to 4 MiB for large files). | `path: string`, `offset?: u64`, `max_bytes?: usize` |
| `list_dir` | List files and directories as JSONL with anti-token-drain pagination (default 500 entries, max 5000 via `offset` and `limit`). | `path: string`, `offset?: usize`, `limit?: usize` |
| `mkdir` | Create a directory (parent must exist). | `path: string` |
| `delete_file` | Delete a file from the sandbox. | `path: string` |
| `truncate_file` | Truncate or extend a file to the specified size in bytes. | `path: string`, `size: u64` |
| `append_file` | Append a line to a file (creates if missing; auto-adds newline). Ideal for JSONL memory logs. Uses a mutex for atomic appends. | `path: string`, `content: string` |
| `rename_path` | Atomically rename or move a file/directory (POSIX overwrite semantics). | `old_path: string`, `new_path: string` |
| `stat_path` | Inspect metadata of a file or directory. | `path: string` |
| `write_batch` | Execute multiple create_file, mkdir, delete, and rename operations atomically via WriteBatch (WAL-backed). | `ops: array<{op, path, content?, compression?, old_path?, new_path?}>` |
| `resize_image` | Online grow or resize the container image to `size_bytes` (supports in-place and inode-preserving cross-boundary relayout). | `size_bytes: u64`, `grow_only?: bool` |
| `vacuum_image` | Reclaim trailing free blocks and compact sparse space. | `min_headroom_bytes?: u64`, `headroom_percent?: u8`, `min_image_bytes?: u64`, `allow_relayout?: bool` |
| `configure_auto_grow` | Configure dynamic Auto-Grow policy (rejected on read-only mounts). | `enabled: bool`, `growth_factor?: f64`, `min_increment_bytes?: u64`, `max_size_bytes?: u64`, `allow_relayout?: bool` |
| `train_zstd_dict` | Train a custom Zstd dictionary from sample files inside a directory, optionally save it inside the image, and register/activate it. | `dir_path: string`, `save_path?: string`, `max_dict_bytes?: usize`, `max_samples?: usize`, `activate?: bool` |
| `load_zstd_dict` | Load and register a trained Zstd dictionary stored inside the OIFS image. | `path: string`, `activate?: bool` |
| `set_default_zstd_dict` | Set or clear (omit/null) the active default Zstd compression dictionary ID on this mount. | `dict_id?: u32` |
| `verify_integrity` | Run online structural consistency check (fsck) on the OIFS image. | No parameters |
| `status` | Show filesystem status: image path, byte size, quota ceiling, read-only/auto-grow state, encryption/Keyslot summary, Zstd dictionaries, total/used/free blocks, and fragmentation ratio. | No parameters |

### Anti-Token-Drain Bounds

| Constant | Value | Purpose |
| :--- | :--- | :--- |
| `DEFAULT_MCP_READ_MAX_BYTES` | 256 KiB | Default per-call byte ceiling for `read_file` |
| `HARD_MCP_READ_MAX_BYTES` | 4 MiB | Hard per-call byte ceiling for bounded paginated reads |
| `DEFAULT_MCP_LIST_LIMIT` | 500 | Default directory listing page size |
| `HARD_MCP_LIST_LIMIT` | 5,000 | Hard directory listing page size cap |
| `HARD_MCP_MAX_IMAGE_BYTES` | 16 GiB | Default container size ceiling when operator does not supply `--auto-grow=MAX_MB` |

### Exposed MCP Resources

The server exposes the following read-only MCP resources:

| URI | Name | Description |
| :--- | :--- | :--- |
| `oifs://status` | `container_status` | Live container capacity, encryption/Keyslot summary, Zstd dicts, and fragmentation metrics (JSON) |
| `oifs://integrity` | `integrity_report` | Online structural fsck report across inodes, directories, bitmaps, and indirect trees (JSON) |
| `oifs://file/{path}` | `sandbox_utf8_file` | Read a UTF-8 file inside the OIFS sandbox (256 KiB anti-token-drain cap) |

### Output Format

All tool responses are JSON strings. Successful responses follow the pattern:
```json
{"ok": true, "inode": 42, "bytes": 1024, ...}
```
Failed responses:
```json
{"ok": false, "error": "description"}
```

### Exit Codes {#oifs-mcp-exit-codes}

| Code | Meaning |
| :--- | :--- |
| 0 | Success |
| 1 | General error (invalid arguments, I/O error, encryption error, etc.) |
| 2 | Usage error (invalid flags, missing required arguments) |

---

## Cross-Cutting Concerns

### Encryption & Keyslots

- Both binaries support **Block 0 keyslot architecture**: multiple passwords can wrap the same container DEK (Data Encryption Key).
- Default cipher: **AES-256-GCM (XAES-256-GCM + AES-256-GCM-SIV, scheme v3)**. Alternative: `xchacha20-poly1305` (legacy v1/v2).
- Argon2id parameters are customizable per keyslot (`--argon2-mem-kib`, `--argon2-time`, `--argon2-lanes`).
- Password rotation via `oifs passwd` is O(1) — only the keyslot is re-wrapped, file data is never re-encrypted.

### Compression & Filters

- Zstd compression with four modes: `Auto` (heuristic), `Always`, `Never`, `Seekable` (64 KB chunked).
- Pre-compression filters: `delta`, `shuffle` (byte), `bitshuffle`, `both` (delta+shuffle).
- Custom Zstd dictionaries up to 16 MiB can be registered; the first registered dictionary becomes the default compressor.

### Auto-Defragmentation

- Background coordinator enabled via `--auto-defrag [THRESHOLD]` (default threshold 0.25).
- Check interval configurable via `--defrag-interval <SECONDS>` (default 300s).
- Only runs on the IPC master process; proxies will warn if auto-defrag is requested.

### Auto-Grow

- Transparent capacity expansion on block or inode exhaustion.
- Configurable growth factor (default 1.5x), minimum increment (default 4 MiB), and maximum size cap.
- On `oifs_mcp`, the operator quota ceiling defaults to 16 GiB unless `--auto-grow=MAX_MB` is specified.

### IPC Modes

| Mode | Flag | Transport | Use Case |
| :--- | :--- | :--- | :--- |
| Standalone | (none) | In-process | Single-process CLI use |
| Local IPC | `--ipc` | Unix Domain Sockets | Multi-process on same machine |
| Network | `--network` / `--bind` | Plain TCP | Cross-machine (NFS, Lustre, clusters) |

**Security Note**: The IPC transport is **plain TCP without TLS**. Non-loopback binding requires explicit `--allow-remote-ipc` and is only safe when traffic is tunnelled (WireGuard, IPsec, SSH port forwarding).

---

## Related Pages

- [Configuration](../concepts/configuration.md) — Configuration file reference and environment variables
- [Quickstart](../quickstart.md) — Getting started with OIFS
- [Basic Operations](../workflows/basic_operations.md) — Common CLI workflows
- [Compression Workflows](../workflows/compression_workflows.md) — Compression and filter selection
- [Defragmentation Workflow](../workflows/defragmentation_workflow.md) — Defragmentation procedures
- [Encrypted Workflows](../workflows/encrypted_workflows.md) — Encryption and key management
- [FFI Workflow](../workflows/ffi_workflow.md) — Foreign function interface usage
- [Fsck Workflow](../workflows/fsck_workflow.md) — Fsck procedures
