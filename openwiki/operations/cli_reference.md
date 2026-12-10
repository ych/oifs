---
type: "Reference"
title: "CLI Reference"
description: "Complete reference for the oifs and oifs_mcp CLI commands: global flags, subcommands, arguments, JSON output, and exit codes."
tags: ["cli", "reference", "operations", "oifs", "oifs_mcp"]
verified:
  - by: openwiki/0.9.0
    at: 2026-12-08T19:50:59.331Z
sources:
  - id: openwiki-source-1d8ff572dc201d9ae2619645
    resource: repo://src/bin/oifs_mcp.rs
  - id: openwiki-source-c4c0d1a8305275c15968c047
    resource: repo://src/bin/oifs.rs
generated: { by: "openwiki/0.9.0", at: "2026-12-08T19:50:59.331Z" }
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

#### Common JSON Success Schemas

| Subcommand | Success Schema | Notes |
| :--- | :--- | :--- |
| `create` | `{"ok": true, "message": "Filesystem created", "journal": boolean, "cipher": "string", "encryption_version": number}` | `journal` true if `--journal` specified; `cipher` and `encryption_version` only for encrypted images |
| `put` | `{"ok": true, "inode": <u64>, "bytes": <usize>}` | |
| `get` | `{"ok": true, "bytes": <usize>, "dest": "<path>"}` | |
| `cat` | `{"ok": true, "path": "<name>", "bytes": <usize>, "content": "<utf8_lossy>"}` | |
| `append` | `{"ok": true, "inode": <u64>, "total_bytes": <usize>}` | |
| `mkdir` | `{"ok": true, "inode": <u64>}` | |
| `rm` | `{"ok": true, "removed": "<path>", "inode": <u64>, "recursive": <bool>}` | |
| `analyze` | `{"ok": true, "total_blocks": <u64>, "used_blocks": <u64>, "free_blocks": <u64>, "free_runs": <u64>, "largest_free_run": <u64>, "avg_gap_size": <f64>, "fragmentation_ratio": <f64>}` | |
| `defrag` | `{"ok": true, "files_processed": <u64>, "bytes_moved": <u64>, "frag_before": <f64>, "frag_after": <f64>}` | |
| `migrate` | `{"ok": true, "from_version": <u32>, "to_version": <u32>, "inodes_rewritten": <u64>, "already_current": <bool>}` | |
| `fsck` | `{"ok": true, "is_clean": <bool>, "orphan_inodes": [...], "leaked_blocks": [...], "missing_blocks": [...], "cross_linked_blocks": [...], "corrupted_inodes": [...]}` | Exits with code 1 if `is_clean` is `false` |
| `truncate` | `{"ok": true, "path": "<path>", "size": <u64>}` | |
| `mount` | `{"ok": true, "backend": "nfs"\|"fuse", "mountpoint": "<path>", "read_only": <bool>, "foreground": <bool>, "allow_other": <bool>}` | |
| `clone` | `{"ok": true, "src": "<path>", "dst": "<path>", "method": "string"}` | |
| `transfer` | `{"ok": true, "src_inode": <u64>, "dst_inode": <u64>, "bytes_spliced"\|"logical_bytes": <u64>, ...}` | Varies by mode (splice vs whole-file) |
| `dict train` | `{"ok": true, "dict_id": <u32>, "bytes": <usize>, "output": "<path>"}` | |
| `resize` | `{"ok": true, "bytes_before": <u64>, "bytes_after": <u64>, "blocks_before": <u64>, "blocks_after": <u64>, "inodes_before": <u64>, "inodes_after": <u64>, "method": "string"}` | |
| `vacuum` | `{"ok": true, "bytes_before": <u64>, "bytes_after": <u64>, "bytes_reclaimed": <u64>, "blocks_before": <u64>, "blocks_after": <u64>, "blocks_relocated": <u64>, "method": "string"}` | |
| `passwd` | `{"ok": true, "slot_id": <u16>, "argon2": {"m_cost_kib": <u32>, "t_cost": <u32>, "p_cost": <u32>}}` | |
| `keyslot list` | `{"ok": true, "keyslots": [...]}` | |
| `keyslot add-password` | `{"ok": true, "slot_id": <u16>}` | |
| `keyslot remove` | `{"ok": true, "removed_slot_id": <u16>}` | |

---

### Subcommands (23 total)

#### Image Lifecycle

| Command | Purpose | Key Arguments |
| :--- | :--- | :--- |
| `create` | Create a new OIFS image | `--size <MB>` (default 10), `--encrypt`, `--cipher <aes256-gcm\|xchacha20-poly1305>`, `--journal`, `--argon2-mem-kib`, `--argon2-time`, `--argon2-lanes` |
| `info` | Display filesystem superblock and configuration | No arguments |
| `clone` | Clone an entire OIFS image using OS CoW reflink (APFS clonefile / Linux FICLONE) | `<src> <dst>` (source and destination paths) |
| `resize` | Grow or shrink an OIFS image container | `--size <MiB>` \| `--bytes <N>` |
| `vacuum` | Compact used blocks and shrink the image to reclaim unused space | `--headroom-mb <N>` (default 1), `--headroom-pct <0-100>` (default 15), `--min-size-mb <N>` (default 0), `--no-relayout` |

#### File Operations

| Command | Purpose | Key Arguments |
| :--- | :--- | :--- |
| `ls` | List files in the root directory or specified path | `<path>` (optional), `-r/--recursive` |
| `put` | Import a file into the image | `<host_path>`, `[remote_name]`, `--compress`, `--no-compress`, `--chunked`, `--filter <none\|delta\|shuffle\|bitshuffle\|both\|auto>`, `--typesize <1\|2\|4\|8>` |
| `get` | Export a file from the image | `<remote_name>`, `[host_path]` |
| `cat` | Print file contents from the image to stdout | `<remote_name>` |
| `stat` | Display inode metadata for a file or directory | `<path>` |
| `append` | Append content to a file in the image | `<remote_name> <content>`, `--no-newline` |
| `mkdir` | Create a directory | `<dir_name>` |
| `rm` | Delete a file or directory | `<path>`, `-r/--recursive` |
| `truncate` | Truncate or extend a file to the specified size | `<path>`, `--size <bytes>` |
| `transfer` | Fast cross-image file copy or move (3-tier: FICLONERANGE → copy_file_range → raw blocks) | `--to <dst_image>`, `<src_path>`, `--dest <dst_path>`, `--move`, `--overwrite`, `--to-password`, `--to-password-file`, `--offset`, `--len`, `--dst-offset`, `--trim-mode <keep\|punch-hole\|collapse>` |

#### Maintenance & Diagnostics

| Command | Purpose | Key Arguments |
| :--- | :--- | :--- |
| `analyze` | Analyze disk fragmentation | No arguments |
| `defrag` | Defragment the filesystem | `--mode <safe\|inplace>` (default safe) |
| `fsck` | Check filesystem structural consistency | No arguments |
| `migrate` | Upgrade a legacy image to the current inode format | No arguments |
| `filter-analyze` | Analyze a file and recommend optimal blosc2-style compression filters | `<host_path>` |

#### Encryption & Key Management

| Command | Purpose | Key Arguments |
| :--- | :--- | :--- |
| `passwd` | Change an encrypted container's password in O(1) without re-encrypting file data | `--old-password`, `--new-password`, `--new-password-file`, `--new-password-fd`, `--argon2-mem-kib`, `--argon2-time`, `--argon2-lanes` |
| `keyslot list` | List configured Block 0 encryption keyslots | No arguments |
| `keyslot add-password` | Add an additional password keyslot wrapping the same container DEK | `--new-password`, `--new-password-file`, `--new-password-fd`, `--argon2-mem-kib`, `--argon2-time`, `--argon2-lanes` |
| `keyslot remove` | Remove a keyslot by ID (refuses removing the last remaining slot) | `<slot_id>` |

#### Dictionary Utilities

| Command | Purpose | Key Arguments |
| :--- | :--- | :--- |
| `dict train` | Train a Zstd dictionary from sample files inside an OIFS directory | `--dir <path>` (default `/`), `-o/--output <path>`, `--max-size <bytes>` (default 112640), `--max-samples <N>` (default 256) |

#### Mounting (FUSE / NFS)

| Command | Purpose | Key Arguments |
| :--- | :--- | :--- |
| `mount` | Mount the OIFS image as a FUSE or NFS filesystem | `<mountpoint>`, `--backend <auto\|nfs\|fuse>`, `--port <N>` (default 0 = OS-assigned), `--foreground`, `--allow-other` |

---

## `oifs_mcp` — MCP Server Reference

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

### Exposed Tools (18 total)

The server registers the following MCP tools via the `rmcp` crate's derive macro:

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

All tool responses are JSON strings (not structured JSON objects) to comply with MCP protocol expectations. Successful responses follow the pattern:
```json
{"ok": true, "inode": 42, "bytes": 1024, ...}
```
Failed responses:
```json
{"ok": false, "error": "description"}
```

### Exit Codes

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

- Zstd compression with three modes: `Auto` (heuristic), `Always`, `Never`, `Seekable` (64 KB chunked).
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
- [MCP Integration](../integrations/mcp_integration.md) — IDE and agent integration details
- [Quickstart](../quickstart.md) — Getting started with OIFS
- [Basic Operations](../workflows/basic_operations.md) — Common CLI workflows
- [Defragmentation Workflow](../workflows/defragmentation_workflow.md) — Defragmentation procedures
- [Encrypted Workflows](../workflows/encrypted_workflows.md) — Encryption and key management
- [FFI Workflow](../workflows/ffi_workflow.md) — Foreign function interface usage
- [MCP Workflow](../workflows/mcp_workflow.md) — MCP server setup and usage
