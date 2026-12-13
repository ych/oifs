---
type: "Reference"
title: "MCP Workflow"
description: "Documents the OIFS MCP server (oifs_mcp) that exposes the OIFS filesystem as Model Context Protocol tools over stdio for AI agent memory."
tags: ["mcp", "workflow", "server", "tools", "filesystem"]
verified:
  - by: openwiki/0.9.0
    at: 2026-12-12T23:27:30.304Z
sources:
  - id: openwiki-source-1d8ff572dc201d9ae2619645
    resource: repo://src/bin/oifs_mcp.rs
  - id: openwiki-source-b0f9117e3c34930435de9b17
    resource: repo://tests/mcp_server_test.rs
generated: { by: "openwiki/0.9.0", at: "2026-12-12T23:27:30.304Z" }
---

# MCP Workflow

The OIFS MCP server (`oifs_mcp`) exposes the OIFS filesystem as a set of tools via the Model Context Protocol (MCP) over standard input/output (stdio). This gives AI agents (Claude Desktop, Cursor, custom agent loops) a persistent, sandboxed memory store contained in a single `.img` file.

---

## Prerequisites

1. **Build with the `mcp` feature**  
   ```bash
   cargo build --release --features mcp
   ```
   Produces `target/release/oifs_mcp`.

2. **Choose an image path**  
   Example: `agent_memory.img`. The server creates the image on first run if it doesn't exist.

3. **Optional encryption**  
   Set `OIFS_PASSWORD` in the environment to open or create an encrypted image (AES-256-GCM or XChaCha20-Poly1305 with Argon2id key derivation, selectable via `--cipher`).

---

## Server Startup

The binary communicates over stdio and is intended to be spawned by an MCP host (Claude Desktop, Cursor, or a test harness). Launch manually for debugging:

```bash
# Defaults: agent_memory.img, 10 MB, unencrypted
./target/release/oifs_mcp

# Custom image and size (MB)
./target/release/oifs_mcp --size 20 custom_agent.img

# Encrypted image (OIFS_PASSWORD must be set)
OIFS_PASSWORD=secret ./target/release/oifs_mcp encrypted.img

# Read-only mount with file I/O (no mmap)
./target/release/oifs_mcp --read-only --no-mmap existing.img

# Enable auto-grow with a 100 MB ceiling
./target/release/oifs_mcp --auto-grow=100 growing.img

# Load a trained Zstd dictionary from host at startup
./target/release/oifs_mcp --dict /path/to/trained.dict image.img

# Specify encryption cipher for new encrypted images
./target/release/oifs_mcp --cipher xchacha20-poly1305 encrypted.img

# Print deterministic MCP schema and exit
./target/release/oifs_mcp --print-schema
```

On startup the server logs to **stderr**:
```
[oifs-mcp] image=agent_memory.img size=10MB encrypted=false cipher=aes256-gcm journal=false read_only=false auto_grow=false
```

The server then enters the MCP `stdio` transport loop, waiting for JSON-RPC 2.0 requests.

### Startup Behavior (from source)

- **Image creation**: If the image file doesn't exist and `OIFS_PASSWORD` is set, `DiskManager::create_encrypted` is called with the selected cipher. Otherwise `DiskManager::open_with_options_and_cipher` auto-creates a plain image.
- **Size handling**: The `--size` value (megabytes) is multiplied by `1024 * 1024` with checked arithmetic to prevent silent overflow.
- **Single image per process**: The CLI accepts exactly one positional image argument. All tools operate exclusively inside that image.
- **Storage mode**: `--no-mmap` selects pure positional `pread`/`pwrite` I/O (`StorageMode::FileIo`) instead of memory-mapped I/O.
- **Read-only mounts**: `--read-only` opens the image with an `F_RDLCK` advisory lock, rejecting all mutating operations.
- **Auto-grow**: `--auto-grow` (optionally with `=MAX_MB`) enables transparent growth on capacity exhaustion. The operator ceiling defaults to 16 GiB (`HARD_MCP_MAX_IMAGE_BYTES`) if no explicit cap is provided.
- **Zstd dictionary**: `--dict` loads a trained Zstd dictionary from the host filesystem at startup, registering and activating it for the session.
- **Encryption cipher**: `--cipher` selects `aes256-gcm` (default) or `xchacha20-poly1305` for newly created encrypted images.
- **Schema export**: `--print-schema` prints the deterministic MCP tools & resources JSON schema to stdout and exits.

### Startup Options Reference

| Flag | Description |
|------|-------------|
| `--size <MB>` | Initial size when creating a new image (default: 10 MB). |
| `--journal` | Enable metadata WAL journaling when creating a new image. |
| `--no-mmap` | Use pure positional `pread`/`pwrite` I/O (zero mmap). |
| `--read-only` | Open existing image in strict read-only mode (`F_RDLCK`). |
| `--auto-grow[=MAX_MB]` | Enable transparent auto-grow on capacity exhaustion (optional cap in MB). |
| `--dict <PATH>` | Load a trained Zstd dictionary file from host at startup. |
| `--cipher <NAME>` | Encryption cipher for new encrypted images: `aes256-gcm` (default) or `xchacha20-poly1305`. |
| `--print-schema` | Print deterministic MCP tools & resources JSON schema to stdout and exit. |
| `-h, --help` | Show usage. |

| Environment Variable | Description |
|---------------------|-------------|
| `OIFS_PASSWORD` | If set, opens (or creates) the image as encrypted. Required to open an existing encrypted image. |

---

## Connecting an AI Agent Host

MCP hosts launch `oifs_mcp` as a subprocess and speak JSON-RPC over the child's stdin/stdout. The standard handshake:

1. Host spawns `oifs_mcp` with desired arguments.
2. Host sends `initialize` request (protocol version, client info).
3. Host sends `notifications/initialized` notification.
4. Host calls `tools/list` to discover available tools.
5. Subsequent `tools/call` invocations perform file operations.

See [`tests/mcp_server_test.rs`](repo://tests/mcp_server_test.rs#L1-L50) for a minimal working example of this sequence.

---

## Available Tools

**Eighteen tools** are registered via the `#[tool_router]` macro. Every tool acquires `self.dm.lock().await` (a `TokioMutex<DiskManager>`), executes the operation in a blocking task via `tokio::task::spawn_blocking`, and returns a **JSON string** built with `serde_json` (never hand-rolled `format!`) to guarantee correct escaping.

**Response convention**  
- Success: `{"ok": true, ...}` with tool-specific fields.  
- Failure: `{"ok": false, "error": "..."}`.

| Tool | Purpose |
|------|---------|
| `write_file` | Create or overwrite a file. Parent directories must already exist. |
| `read_file` | Read a file's contents as UTF-8 text with anti-token-drain pagination (default 256 KiB cap; `offset` and `max_bytes` up to 4 MiB for large files). |
| `list_dir` | List entries at a path as **JSON Lines (JSONL)** — one JSON object per line. Supports pagination (`offset`, `limit` up to 5000 entries). |
| `mkdir` | Create a directory. Parent directories must exist (no `mkdir -p`). |
| `delete_file` | Delete a file. |
| `truncate_file` | Truncate or extend a file to a specific byte size. |
| `append_file` | Append a line to a file (creates file if missing). Auto-adds trailing newline. Uses a dedicated mutex for atomicity across concurrent appends. Ideal for **JSONL memory logs**. |
| `status` | Show filesystem stats: image path, total/used/free blocks, fragmentation ratio, encryption state, auto-grow config, Zstd dictionary IDs. |
| `rename_path` | Atomically rename or move a file or directory (POSIX overwrite semantics). |
| `stat_path` | Inspect metadata of a file or directory (inode, kind, size, compressed size, timestamps, encryption flag, seekable-64k flag). |
| `write_batch` | Execute multiple create_file, mkdir, delete, and rename operations atomically via `WriteBatch` with optional per-file compression modes. |
| `resize_image` | Online grow or shrink the container image to a target size (supports in-place and inode-preserving cross-boundary relayout). Enforces operator ceiling (`--auto-grow=MAX_MB` or 16 GiB default). |
| `vacuum_image` | Reclaim trailing free blocks and compact sparse space with configurable headroom, minimum image size, and relayout options. |
| `configure_auto_grow` | Configure dynamic Auto-Grow policy at runtime (rejected on read-only mounts). Enforces operator ceiling. |
| `train_zstd_dict` | Train a custom Zstd dictionary from sample files in a directory, optionally save it inside the image, and register/activate it. |
| `load_zstd_dict` | Load and register a trained Zstd dictionary stored inside the OIFS image, optionally activate as default. |
| `set_default_zstd_dict` | Set or clear (omit/null `dict_id`) the active default Zstd compression dictionary ID on this mount. |
| `verify_integrity` | Run online structural consistency check (fsck) on the OIFS image; reports orphan inodes, leaked/missing/cross-linked blocks, corrupted inodes. |

---

## Tool Parameter Schemas

### `write_file`
```json
{
  "path": "string",     // Path inside the OIFS image (e.g. "notes/todo.txt")
  "content": "string"   // UTF-8 content to write
}
```
Parent directories must exist. Returns `{"ok": true, "inode": u64, "bytes": usize}`.

### `read_file`
```json
{
  "path": "string",
  "offset": "u64 (optional, default 0)",
  "max_bytes": "usize (optional, default 262144, max 4194304)"
}
```
Reads bounded UTF-8 content. If a read would exceed the default cap without explicit `offset`/`max_bytes`, the response appends a truncation notice with the next offset to continue. Returns raw text (truncated notice appended if applicable).

### `list_dir`
```json
{
  "path": "string",
  "offset": "usize (optional, default 0)",
  "limit": "usize (optional, default 500, max 5000)"
}
```
Returns **JSONL** — one entry per line:
```json
{"name": "file.txt", "kind": "file", "size": 123}
{"name": "subdir", "kind": "dir", "size": 0}
```
If `offset > 0` or there are more entries, a final pagination line is added:
```json
{"has_more": true, "offset": 0, "returned": 500, "total_entries": 1200, "next_offset": 500}
```

### `mkdir`
```json
{ "path": "string" }
```
Returns `{"ok": true, "inode": u64}`.

### `delete_file`
```json
{ "path": "string" }
```
Returns `{"ok": true}`.

### `truncate_file`
```json
{ "path": "string", "size": "u64" }
```
Returns `{"ok": true, "size": u64}`.

### `append_file`
```json
{ "path": "string", "content": "string" }
```
Auto-adds trailing newline if missing. Writes with `CompressionMode::Never` for predictable line boundaries. Uses dedicated `append_lock` mutex to serialize concurrent appends. Returns `{"ok": true, "inode": u64, "total_bytes": u64}`.

### `status`
```json
{}
```
Returns comprehensive JSON with: `image`, `image_size_bytes`, `max_image_bytes`, `read_only`, `encrypted`, `encryption_version`, `cipher`, `has_keyslots`, `keyslot_count`, `auto_grow_enabled`, `default_zstd_dict_id`, `registered_zstd_dicts`, `total_blocks`, `used_blocks`, `free_blocks`, `free_bytes`, `fragmentation`.

### `rename_path`
```json
{ "old_path": "string", "new_path": "string" }
```
POSIX overwrite semantics. Returns `{"ok": true, "old_path": "...", "new_path": "..."}`.

### `stat_path`
```json
{ "path": "string" }
```
Returns `{"ok": true, "inode": u64, "kind": "file|dir", "size": u64, "compressed_size": u64, "created_at": u64, "modified_at": u64, "encrypted": bool, "seekable_64k": bool}`.

### `write_batch`
```json
{
  "ops": [
    {"op": "create_file", "path": "string", "content": "string", "compression": "auto|never|always|seekable"},
    {"op": "mkdir", "path": "string"},
    {"op": "delete", "path": "string"},
    {"op": "rename", "old_path": "string", "new_path": "string"}
  ]
}
```
Atomic commit via OIFS WAL with full rollback on any failure. Returns `{"ok": true, "ops_executed": u64, "wal_transactions": u64, "created_inodes": u64}`.

### `resize_image`
```json
{ "size_bytes": "u64", "grow_only": "bool (optional)" }
```
Enforces operator ceiling (`max_image_bytes`). Returns `{"ok": true, "bytes_before": u64, "bytes_after": u64, "blocks_before": u64, "blocks_after": u64, "inodes_before": u64, "inodes_after": u64, "method": "no_op|in_place|atomic_relayout"}`.

### `vacuum_image`
```json
{
  "min_headroom_bytes": "u64 (optional, default 1MiB)",
  "headroom_percent": "u8 (optional, 0..=100, default 15)",
  "min_image_bytes": "u64 (optional, default 0)",
  "allow_relayout": "bool (optional, default true)"
}
```
Returns `{"ok": true, "bytes_before": u64, "bytes_after": u64, "bytes_reclaimed": u64, "blocks_before": u64, "blocks_after": u64, "blocks_relocated": u64, "method": "..."}`.

### `configure_auto_grow`
```json
{
  "enabled": "bool",
  "growth_factor": "f64 (optional, 1.1..=4.0, default 1.5)",
  "min_increment_bytes": "u64 (optional, default 4MiB)",
  "max_size_bytes": "u64 (optional, 0 = unlimited, subject to operator ceiling)",
  "allow_relayout": "bool (optional, default true)"
}
```
Rejected on read-only mounts. Enforces operator ceiling (`max_image_bytes` from `--auto-grow=MAX_MB` or `HARD_MCP_MAX_IMAGE_BYTES`). Returns effective config.

### `train_zstd_dict`
```json
{
  "dir_path": "string",
  "save_path": "string (optional)",
  "max_dict_bytes": "usize (optional, 256..=16MiB, default 65536)",
  "max_samples": "usize (optional, default 1024)",
  "activate": "bool (optional, default true on RW)"
}
```
Returns `{"ok": true, "dict_id": u32, "dict_bytes": usize, "activated": bool, "saved_path": "string|null"}`.

### `load_zstd_dict`
```json
{ "path": "string", "activate": "bool (optional, default true on RW)" }
```
Returns `{"ok": true, "dict_id": u32, "dict_bytes": usize, "activated": bool}`.

### `set_default_zstd_dict`
```json
{ "dict_id": "u32|null (optional, omit to clear)" }
```
Returns `{"ok": true, "default_zstd_dict_id": u32|null}`.

### `verify_integrity`
```json
{}
```
Returns `{"ok": true, "is_clean": bool, "orphan_inodes": usize, "leaked_blocks": usize, "missing_blocks": usize, "cross_linked_blocks": usize, "corrupted_inodes": usize}`.

---

## ServerHandler Implementation

The `OifsMcpServer` implements `ServerHandler` from the `rmcp` crate with the following methods:

### `get_info()`
Returns `ServerInfo` with:
- **Instructions**: Human-readable description of the sandbox capabilities including anti-token-drain bounds, resources, encryption, read-only locking, atomic operations, and export options.
- **Capabilities**: `tools` and `resources` enabled.
- **Protocol versions**: `["2025-06-18", "2025-03-26", "2024-11-05"]`.

### `list_resources()`
Returns static resources:
- `oifs://status` — Container status & quotas (JSON)
- `oifs://integrity` — Online integrity report (JSON)

### `list_resource_templates()`
Returns one template:
- `oifs://file/{path}` — Sandbox UTF-8 file with bounded read (256 KiB anti-token-drain cap)

### `read_resource(uri)`
Handles three URI patterns:
- **`oifs://status`**: Returns pretty-printed JSON from `build_status_json()` with `application/json` MIME type.
- **`oifs://integrity`**: Returns pretty-printed JSON from `build_integrity_json()` with `application/json` MIME type.
- **`oifs://file/{path}`**: Returns bounded UTF-8 file content (same logic as `read_file` tool with default caps) with `text/plain` MIME type. Returns `NotFound` error if file doesn't exist.
- **Unknown URI**: Returns `ResourceNotFound` error.

---

## Resource URI Details

| URI | MIME Type | Description |
|-----|-----------|-------------|
| `oifs://status` | `application/json` | Live container capacity, encryption/Keyslot summary, Zstd dicts, fragmentation metrics. |
| `oifs://integrity` | `application/json` | Online structural fsck report across inodes, directories, bitmaps, indirect trees. |
| `oifs://file/{path}` | `text/plain` | Read a UTF-8 file inside the OIFS sandbox (256 KiB anti-token-drain cap, truncation notice if exceeded). |

---

## Anti-Token-Drain Pagination

Two hard caps protect agent context budgets:

- **`read_file`**: Default 256 KiB per call (`DEFAULT_MCP_READ_MAX_BYTES = 262,144`), hard cap 4 MiB (`HARD_MCP_READ_MAX_BYTES = 4,194,304`). If a read would exceed the default cap without explicit `offset`/`max_bytes`, the response appends a truncation notice with the next offset to continue. UTF-8 boundary trimming ensures valid output.
- **`list_dir`**: Default 500 entries per call (`DEFAULT_MCP_LIST_LIMIT = 500`), hard cap 5,000 entries (`HARD_MCP_LIST_LIMIT = 5,000`). Paginated responses include a final JSONL line with `has_more`, `offset`, `returned`, `total_entries`, and `next_offset` fields.

---

## Atomic Append for JSONL Logs

`append_file` uses a dedicated `append_lock` (`Arc<Mutex<()>>` stored on the server) to serialize appends to the same file. Each call:
1. Resolves or creates the file.
2. Appends the payload with an auto-added newline if missing.
3. Writes with `CompressionMode::Never` for predictable line boundaries.
4. Returns the new total byte count.

This makes it safe for concurrent agents to append JSONL records (e.g., memory logs, event streams) without interleaving.

---

## WriteBatch Atomicity

`write_batch` collects an ordered list of operations (`create_file`, `mkdir`, `delete`, `rename`) into a `WriteBatch` and commits them atomically via the OIFS WAL. If any operation fails, the entire batch rolls back. The response includes `ops_executed`, `wal_transactions`, and `created_inodes` counts.

---

## Encryption and Ciphers

- **AES-256-GCM** (default): Hardware-accelerated on modern CPUs, 128-bit authentication tag.
- **XChaCha20-Poly1305**: Software-friendly, 256-bit key, 192-bit nonce (safer for random nonce generation).

Both use Argon2id key derivation from `OIFS_PASSWORD` with per-image salt stored in the superblock. The cipher is fixed at image creation (`--cipher`); existing encrypted images must be opened with the same cipher. The `status` tool and `oifs://status` resource report the active cipher via the `cipher` field.

---

## Configuration Reference

| Flag | Description |
|------|-------------|
| `--size <MB>` | Initial size when creating a new image (default: 10 MB). |
| `--journal` | Enable metadata WAL journaling when creating a new image. |
| `--no-mmap` | Use pure positional `pread`/`pwrite` I/O (zero mmap). |
| `--read-only` | Open existing image in strict read-only mode (`F_RDLCK`). |
| `--auto-grow[=MAX_MB]` | Enable transparent auto-grow on capacity exhaustion (optional cap in MB). |
| `--dict <PATH>` | Load a trained Zstd dictionary file from host at startup. |
| `--cipher <NAME>` | Encryption cipher for new encrypted images: `aes256-gcm` (default) or `xchacha20-poly1305`. |
| `--print-schema` | Print deterministic MCP tools & resources JSON schema to stdout and exit. |
| `-h, --help` | Show usage. |

| Environment Variable | Description |
|---------------------|-------------|
| `OIFS_PASSWORD` | If set, opens (or creates) the image as encrypted. Required to open an existing encrypted image. |

---

## Testing

The integration test [`tests/mcp_server_test.rs`](repo://tests/mcp_server_test.rs) exercises the full MCP handshake, all 18 tools, JSON escaping for hostile file names, atomic batch rollback, auto-grow, resize, vacuum, Zstd dictionary training/loading, integrity verification, read-only mount guards, resource endpoints (`resources/list`, `resources/templates/list`, `resources/read`), tool annotations (`openWorldHint: false`, accurate `readOnlyHint`/`destructiveHint`), operator quota enforcement, dictionary size bounds, and `--print-schema` sync with checked-in schema.
