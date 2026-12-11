---
type: "Reference"
title: "MCP Workflow"
description: "Documents the OIFS MCP server (oifs_mcp) that exposes the OIFS filesystem as Model Context Protocol tools over stdio for AI agent memory."
tags: ["mcp", "workflow", "server", "tools", "filesystem"]
verified:
  - by: openwiki/0.9.0
    at: 2026-12-11T00:48:14.755Z
sources:
  - id: openwiki-source-1d8ff572dc201d9ae2619645
    resource: repo://src/bin/oifs_mcp.rs
  - id: openwiki-source-b0f9117e3c34930435de9b17
    resource: repo://tests/mcp_server_test.rs
generated: { by: "openwiki/0.9.0", at: "2026-12-11T00:48:14.755Z" }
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

# Print deterministic MCP tools & resources JSON schema to stdout
./target/release/oifs_mcp --print-schema
```

On startup the server logs to **stderr**:
```
[oifs-mcp] image=agent_memory.img size=10MB encrypted=false cipher=aes256-gcm journal=false read_only=false auto_grow=false
```

The server then enters the MCP `stdio` transport loop, waiting for JSON-RPC 2.0 requests.

### Startup Behavior (from source)

- **Image creation/opening**: If the image file doesn't exist and `OIFS_PASSWORD` is set, `DiskManager::open_with_options_and_cipher` creates an encrypted image with the selected cipher. Otherwise, the same function auto-creates a plain image. For read-only mounts, `DiskManager::open_read_only_with_storage_mode` is used.
- **Size handling**: The `--size` value (megabytes) is multiplied by `1024 * 1024` with checked arithmetic to prevent silent overflow.
- **Single image per process**: The CLI accepts exactly one positional image argument. All tools operate exclusively inside that image.
- **Storage mode**: `--no-mmap` selects pure positional `pread`/`pwrite` I/O (`StorageMode::FileIo`) instead of memory-mapped I/O.
- **Read-only mounts**: `--read-only` opens the image with an `F_RDLCK` advisory lock, rejecting all mutating operations. Cannot be combined with `--auto-grow` (validated at startup).
- **Auto-grow**: `--auto-grow` (optionally with `=MAX_MB`) enables transparent growth on capacity exhaustion. The operator ceiling defaults to 16 GiB (`HARD_MCP_MAX_IMAGE_BYTES`) if no explicit cap is provided. The ceiling is enforced at startup and at runtime for `resize_image` and `configure_auto_grow`.
- **Zstd dictionary**: `--dict` loads a trained Zstd dictionary from the host filesystem at startup, registering and activating it for the session. The dictionary file must not exceed `MAX_ZSTD_DICT_BYTES` (default 16 MiB).
- **Encryption cipher**: `--cipher` selects `aes256-gcm` (default) or `xchacha20-poly1305` for newly created encrypted images.
- **Schema export**: `--print-schema` prints the deterministic MCP tools & resources JSON schema to stdout and exits, for CI validation against `docs/mcp-tools.schema.json`.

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
| `write_file` | Create or overwrite a file. Parent directories must already exist. Accepts `path` (String) and `content` (String). Returns `inode` and `bytes` written. |
| `read_file` | Read a file's contents as UTF-8 text with anti-token-drain pagination (default 256 KiB cap; pass `offset` and `max_bytes` up to 4 MiB for large files). Returns the file content (possibly with a truncation notice). |
| `list_dir` | List entries at a path as **JSON Lines (JSONL)** — one JSON object per line. Supports pagination (`offset`, `limit` up to 5000 entries). Returns JSONL lines with `name`, `kind` (file/dir), `size`; final line includes pagination metadata (`has_more`, `offset`, `returned`, `total_entries`, `next_offset`). |
| `mkdir` | Create a directory. Parent directories must exist (no `mkdir -p`). Returns created `inode`. |
| `delete_file` | Delete a file. Returns success. |
| `truncate_file` | Truncate or extend a file to a specific byte size. Returns new `size`. |
| `append_file` | Append a line to a file (creates file if missing). Auto-adds trailing newline. Uses a dedicated mutex for atomicity across concurrent appends. Writes with `CompressionMode::Never` for predictable line boundaries. Ideal for **JSONL memory logs**. Returns `inode` and `total_bytes`. |
| `status` | Show filesystem stats: image path, total/used/free bytes, block utilization, fragmentation ratio, encryption state, auto-grow config, Zstd dictionary IDs, keyslot info. Returns full JSON object. |
| `rename_path` | Atomically rename or move a file or directory (POSIX overwrite semantics). Returns old and new paths. |
| `stat_path` | Inspect metadata of a file or directory: inode, kind, size, compressed size, timestamps (created/modified), encrypted flag, seekable-64k flag. |
| `write_batch` | Execute multiple create_file, mkdir, delete, and rename operations atomically via `WriteBatch` (OIFS WAL). Optional per-file compression modes (`auto`, `never`, `always`, `seekable`). Full rollback on any failure. Returns `ops_executed`, `wal_transactions`, `created_inodes`. |
| `resize_image` | Online grow or shrink the container image to a target size (supports in-place and inode-preserving cross-boundary relayout). Enforces operator ceiling (`--auto-grow=MAX_MB` or 16 GiB default). Returns `bytes_before`, `bytes_after`, `blocks_before`, `blocks_after`, `inodes_before`, `inodes_after`, `method` (`no_op`, `in_place`, `atomic_relayout`). |
| `vacuum_image` | Reclaim trailing free blocks and compact sparse space with configurable headroom, minimum image size, and relayout options. Returns `bytes_before`, `bytes_after`, `bytes_reclaimed`, `blocks_before`, `blocks_after`, `blocks_relocated`, `method`. |
| `configure_auto_grow` | Configure dynamic Auto-Grow policy at runtime (rejected on read-only mounts). Enforces operator ceiling; `max_size_bytes=0` (unlimited) is rejected. Returns effective config (`enabled`, `growth_factor`, `min_increment_bytes`, `max_size_bytes`, `allow_relayout`). |
| `train_zstd_dict` | Train a custom Zstd dictionary from sample files in a directory, optionally save it inside the image, and register/activate it. Rejected on read-only mounts. Returns `dict_id`, `dict_bytes`, `activated`, `saved_path` (if any). |
| `load_zstd_dict` | Load and register a trained Zstd dictionary stored inside the OIFS image, optionally activate as default. `activate=true` rejected on read-only mounts; `activate=false` succeeds for decoding. Validates dictionary size bounds (1..`MAX_ZSTD_DICT_BYTES`). Returns `dict_id`, `dict_bytes`, `activated`. |
| `set_default_zstd_dict` | Set or clear (omit/null `dict_id`) the active default Zstd compression dictionary ID on this mount. Rejected on read-only mounts. Returns new `default_zstd_dict_id`. |
| `verify_integrity` | Run online structural consistency check (fsck) on the OIFS image; reports orphan inodes, leaked/missing/cross-linked blocks, corrupted inodes. Returns `is_clean` and counts for each anomaly category. |

---

## Anti-Token-Drain Pagination

Two hard caps protect agent context budgets:

- **`read_file`**: Default 256 KiB per call (`DEFAULT_MCP_READ_MAX_BYTES`), hard cap 4 MiB (`HARD_MCP_READ_MAX_BYTES`). If a read would exceed the default cap without explicit `offset`/`max_bytes`, the response appends a truncation notice with the next offset to continue. The implementation reads `cap + 1` bytes to detect true EOF accurately (accounting for AEAD tag overhead on encrypted files) and trims at valid UTF-8 codepoint boundaries.
- **`list_dir`**: Default 500 entries per call (`DEFAULT_MCP_LIST_LIMIT`), hard cap 5,000 entries (`HARD_MCP_LIST_LIMIT`). Paginated responses include a final JSONL line with `has_more`, `offset`, `returned`, `total_entries`, and `next_offset` fields (null when no more pages).

---

## Atomic Append for JSONL Logs

`append_file` uses a dedicated `append_lock` (`Arc<std::sync::Mutex<()>>`) to serialize appends to the same file. Each call:
1. Acquires the lock.
2. Resolves or creates the file.
3. Appends the payload with an auto-added newline if missing.
4. Writes with `CompressionMode::Never` for predictable line boundaries.
5. Returns the new total byte count.

This makes it safe for concurrent agents to append JSONL records (e.g., memory logs, event streams) without interleaving.

---

## WriteBatch Atomicity

`write_batch` collects an ordered list of operations (`create_file`, `mkdir`, `delete`, `rename`) into a `WriteBatch` and commits them atomically via the OIFS WAL (Write-Ahead Log). If any operation fails, the entire batch rolls back. The response includes `ops_executed`, `wal_transactions`, and `created_inodes` counts. Per-file compression modes (`auto`, `never`, `always`, `seekable`) can be specified in `create_file` ops.

---

## Encryption and Ciphers

- **AES-256-GCM** (default): Hardware-accelerated on modern CPUs, 128-bit authentication tag.
- **XChaCha20-Poly1305**: Software-friendly, 256-bit key, 192-bit nonce (safer for random nonce generation).

Both use Argon2id key derivation from `OIFS_PASSWORD` with per-image salt stored in the superblock (Block 0 Keyslot format). The cipher is fixed at image creation (`--cipher`); existing encrypted images must be opened with the same cipher. The `status` tool reports `has_keyslots`, `keyslot_count`, and `cipher` without leaking secret material (salt, encryption key).

---

## Configuration Reference

| Flag | Description |
|------|-------------|
| `--size <MB>` | Initial size when creating a new image (default: 10 MB). Uses checked arithmetic to prevent overflow. |
| `--journal` | Enable metadata WAL journaling when creating a new image. |
| `--no-mmap` | Use pure positional `pread`/`pwrite` I/O (`StorageMode::FileIo`, zero mmap). |
| `--read-only` | Open existing image in strict read-only mode (`F_RDLCK`). Rejects all mutating operations. Cannot combine with `--auto-grow`. |
| `--auto-grow[=MAX_MB]` | Enable transparent auto-grow on capacity exhaustion (optional cap in MB). Default cap: 16 GiB (`HARD_MCP_MAX_IMAGE_BYTES`). |
| `--dict <PATH>` | Load a trained Zstd dictionary file from host at startup (max `MAX_ZSTD_DICT_BYTES`, default 16 MiB). |
| `--cipher <NAME>` | Encryption cipher for new encrypted images: `aes256-gcm` (default) or `xchacha20-poly1305`. |
| `--print-schema` | Print deterministic MCP tools & resources JSON schema to stdout and exit (for CI validation). |
| `OIFS_PASSWORD` (env) | If set, opens (or creates) the image as encrypted. Required to open an existing encrypted image. |

---

## Testing

The integration test [`tests/mcp_server_test.rs`](repo://tests/mcp_server_test.rs) exercises:
- Full MCP handshake (initialize, initialized, tools/list)
- All 18 tools with correct parameters and response shapes
- JSON escaping for hostile file names (quotes, backslashes, control characters)
- Atomic batch rollback on failure
- Anti-token-drain pagination for `read_file` (UTF-8 boundary trimming, truncation hints) and `list_dir` (JSONL pagination footers)
- Auto-grow enforcement (operator ceiling, runtime rejection of oversized requests)
- Resize and vacuum with method reporting
- Zstd dictionary training, saving, loading, activation, and size-bound validation (including read-only guards)
- Online integrity verification (fsck)
- Read-only mount mutations rejected with `{"ok": false, ...}`
- `--print-schema` output validation against `docs/mcp-tools.schema.json`
