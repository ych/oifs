---
type: "Reference"
title: "MCP Workflow"
description: "Documents the OIFS MCP server (oifs_mcp) that exposes the OIFS filesystem as Model Context Protocol tools over stdio for AI agent memory."
tags: ["mcp", "workflow", "server", "tools", "filesystem"]
verified:
  - by: openwiki/0.9.0
    at: 2026-12-19T13:40:22.687Z
sources:
  - id: openwiki-source-1d8ff572dc201d9ae2619645
    resource: repo://src/bin/oifs_mcp.rs
  - id: openwiki-source-b0f9117e3c34930435de9b17
    resource: repo://tests/mcp_server_test.rs
generated: { by: "openwiki/0.9.0", at: "2026-12-19T13:40:22.687Z" }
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

---

## Tool Discovery

The server registers **18 tools** via the `#[tool_router]` macro. Each tool includes `ToolAnnotations` with accurate `readOnlyHint`, `destructiveHint`, `idempotentHint`, and `openWorldHint` (all `false` for sandbox isolation).

### File I/O Tools

| Tool | Description | Annotations |
|------|-------------|-------------|
| `write_file` | Create or overwrite a file (parent directories must exist). | `readOnlyHint=false`, `destructiveHint=true`, `idempotentHint=true` |
| `read_file` | Read UTF-8 file contents with anti-token-drain pagination (default 256 KiB cap, up to 4 MiB via `offset`/`max_bytes`). | `readOnlyHint=true`, `destructiveHint=false`, `idempotentHint=true` |
| `append_file` | Append a line to a file (creates if missing, auto-adds newline, `CompressionMode::Never`). Protected by a dedicated mutex for atomicity — suited for JSONL memory logs. | `readOnlyHint=false`, `destructiveHint=false`, `idempotentHint=false` |
| `delete_file` | Delete a file from the sandbox. | `readOnlyHint=false`, `destructiveHint=true`, `idempotentHint=false` |
| `truncate_file` | Truncate or extend a file to the specified size in bytes. | `readOnlyHint=false`, `destructiveHint=true`, `idempotentHint=true` |
| `stat_path` | Inspect metadata of a file or directory (size, timestamps, encryption flag, xattrs). | `readOnlyHint=true`, `destructiveHint=false`, `idempotentHint=true` |

### Directory Tools

| Tool | Description | Annotations |
|------|-------------|-------------|
| `list_dir` | List entries as JSONL with anti-token-drain pagination (default 500 entries, max 5000 via `offset`/`limit`). Returns `has_more`, `next_offset` footer when paginated. | `readOnlyHint=true`, `destructiveHint=false`, `idempotentHint=true` |
| `mkdir` | Create a directory (parent must exist). | `readOnlyHint=false`, `destructiveHint=false`, `idempotentHint=false` |
| `rename_path` | Atomically rename or move a file/directory (POSIX overwrite semantics). | `readOnlyHint=false`, `destructiveHint=true`, `idempotentHint=false` |

### Batch & Atomic Operations

| Tool | Description | Annotations |
|------|-------------|-------------|
| `write_batch` | Execute ordered `create_file`, `mkdir`, `delete`, `rename` operations atomically via OIFS WAL with full rollback on failure. Response includes `ops_executed`, `wal_transactions`, `created_inodes`. | `readOnlyHint=false`, `destructiveHint=true`, `idempotentHint=false` |

### Container Management Tools

| Tool | Description | Annotations |
|------|-------------|-------------|
| `status` | Show filesystem status: image path, byte size, quota ceiling, read-only/auto-grow state, encryption/Keyslot summary, Zstd dictionaries, block utilization, fragmentation ratio, and I/O metrics. | `readOnlyHint=true`, `destructiveHint=false`, `idempotentHint=true` |
| `resize_image` | Online grow or resize the container image to `size_bytes` (supports in-place and inode-preserving cross-boundary relayout). Respects operator quota ceiling. | `readOnlyHint=false`, `destructiveHint=true`, `idempotentHint=true` |
| `vacuum_image` | Reclaim trailing free blocks and compact sparse space. Configurable headroom and relayout. | `readOnlyHint=false`, `destructiveHint=true`, `idempotentHint=true` |
| `configure_auto_grow` | Configure dynamic Auto-Grow policy (growth factor, min increment, max size cap, relayout). Rejected on read-only mounts. | `readOnlyHint=false`, `destructiveHint=false`, `idempotentHint=true` |
| `verify_integrity` | Run online structural consistency check (fsck) — orphans, leaked/missing/cross-linked blocks, corrupted inodes. | `readOnlyHint=true`, `destructiveHint=false`, `idempotentHint=true` |

### Zstd Dictionary Tools

| Tool | Description | Annotations |
|------|-------------|-------------|
| `train_zstd_dict` | Train a custom Zstd dictionary from sample files in a directory, optionally save it inside the image, register/activate it. | `readOnlyHint=false`, `destructiveHint=true`, `idempotentHint=false` |
| `load_zstd_dict` | Load and register a trained dictionary stored inside the image; optionally activate as default. | `readOnlyHint=false`, `destructiveHint=false`, `idempotentHint=true` |
| `set_default_zstd_dict` | Set or clear (omit/null `dict_id`) the active default Zstd compression dictionary on this mount. | `readOnlyHint=false`, `destructiveHint=false`, `idempotentHint=true` |

---

## Anti-Token-Drain Pagination

The server enforces bounded reads to protect LLM context windows:

- **`read_file`**: Default cap `DEFAULT_MCP_READ_MAX_BYTES = 262,144` (256 KiB). Hard cap `HARD_MCP_READ_MAX_BYTES = 4,194,304` (4 MiB). When a read would exceed the default cap without explicit `offset`/`max_bytes`, the response appends a truncation notice with the next UTF-8-aligned byte offset to continue.
- **`list_dir`**: Default limit `DEFAULT_MCP_LIST_LIMIT = 500` entries. Hard cap `HARD_MCP_LIST_LIMIT = 5,000` entries.
- UTF-8 boundary trimming: reads probe one extra byte to detect true EOF and trim at the last valid codepoint.
- Explicit `offset`/`max_bytes` or `offset`/`limit` parameters bypass the synthetic footer and return exact slices.

---

## Authentication & Encryption

- **Password-based encryption**: Set `OIFS_PASSWORD` environment variable to open or create an encrypted image.
- **Key derivation**: Argon2id (configurable memory/iterations/parallelism via `Argon2Params`); Block 0 stores a keyslot with salt and verifier.
- **Ciphers**: `aes256-gcm` (default) or `xchacha20-poly1305` via `--cipher`.
- **Read-only mounts**: `--read-only` acquires `F_RDLCK`; mutating tools return `{"ok":false,"error":"Read-only filesystem"}`.
- **Keyslot summary in status**: `has_keyslots`, `keyslot_count`, `cipher`, `encryption_version` — no secret material (salt, keys) is exposed.

---

## Session Handling

- **Single image per process**: The MCP server operates on exactly one `.img` file for its lifetime.
- **Transport**: stdio (JSON-RPC 2.0). The server implements `ServerHandler` with `tools`, `resources`, and `resourceTemplates` capabilities.
- **Blocking I/O**: All DiskManager operations run in `tokio::task::spawn_blocking` to avoid blocking the event loop.
- **Concurrency**: 
  - `append_file` uses a dedicated `append_lock` (`Arc<Mutex<()>>`) to serialize concurrent appends to the same file.
  - Read operations share a read session (`dm.begin_read()`).
  - Write operations use `dm.begin_write()` or `dm.begin_write_batch()`.
- **Read-only guard**: On read-only mounts, all mutating tools and dictionary registration/activation are rejected at the tool entry point.

---

## Resource Endpoints

The server exposes three read-only MCP resources:

| URI | MIME Type | Description |
|-----|-----------|-------------|
| `oifs://status` | `application/json` | Container status & quotas (same payload as `status` tool). |
| `oifs://integrity` | `application/json` | Online fsck report (same payload as `verify_integrity` tool). |
| `oifs://file/{path}` | `text/plain` | Bounded UTF-8 read of a file (256 KiB anti-token-drain cap, same logic as `read_file` default). |

Resource templates allow dynamic `oifs://file/{path}` discovery via `resources/templates/list`.

---

## Client Integration Patterns

### Claude Desktop / Cursor (stdio)

Add to your MCP client config:

```json
{
  "mcpServers": {
    "oifs": {
      "command": "/path/to/oifs_mcp",
      "args": ["--size", "50", "agent_memory.img"],
      "env": {
        "OIFS_PASSWORD": "optional-secret"
      }
    }
  }
}
```

### Custom Agent Loop (stdio JSON-RPC)

```python
import json, subprocess

proc = subprocess.Popen(
    ["./oifs_mcp", "--size", "20", "agent_memory.img"],
    stdin=subprocess.PIPE,
    stdout=subprocess.PIPE,
    stderr=subprocess.PIPE,
    text=True
)

# Initialize
init = {"jsonrpc":"2.0","id":1,"method":"initialize",
        "params":{"protocolVersion":"2024-11-05","capabilities":{},
        "clientInfo":{"name":"my-agent","version":"1.0"}}}
proc.stdin.write(json.dumps(init) + "\n")
proc.stdin.flush()

# Read initialize response
resp = json.loads(proc.stdout.readline())

# Send initialized notification
proc.stdin.write('{"jsonrpc":"2.0","method":"notifications/initialized"}\n')
proc.stdin.flush()

# Call a tool
call = {"jsonrpc":"2.0","id":2,"method":"tools/call",
        "params":{"name":"write_file","arguments":{"path":"notes.txt","content":"hello"}}}
proc.stdin.write(json.dumps(call) + "\n")
proc.stdin.flush()

# Read tool response
resp = json.loads(proc.stdout.readline())
```

### Schema Export for Client Validation

```bash
./oifs_mcp --print-schema > oifs_mcp_schema.json
```

The schema includes:
- Server metadata (name, version, protocol versions, transport)
- Safety policies (localOnly, zeroTelemetry, antiTokenDrain bounds)
- Complete tool definitions with input schemas and annotations
- Static resources and resource templates

The live schema stays strictly in sync with `docs/mcp-tools.schema.json` (verified by tests).

---

## Operational Notes

### Quota Enforcement

- Operator ceiling: `--auto-grow=MAX_MB` or default 16 GiB (`HARD_MCP_MAX_IMAGE_BYTES`).
- `resize_image` and `configure_auto_grow` reject requests exceeding the operator ceiling.
- `configure_auto_grow` with `max_size_bytes=0` (unlimited) is rejected on capped mounts.

### Dictionary Size Guards

- Host `--dict` files exceeding `MAX_ZSTD_DICT_BYTES` (16 MiB) are rejected at startup without unbounded reads.
- `load_zstd_dict` validates on-disk dictionary size before loading; oversized sparse files fail fast without pre-allocating.

### JSON Safety

All tool responses are built with `serde_json` — no hand-built `format!` strings. File names, error messages, and xattrs containing quotes, backslashes, or control characters cannot inject into the JSON structure.

### Read-Only Guarantees

- `--read-only` + `--auto-grow` fails at CLI validation.
- On read-only mounts: `write_file`, `append_file`, `delete_file`, `truncate_file`, `mkdir`, `rename_path`, `write_batch`, `resize_image`, `vacuum_image`, `configure_auto_grow` (enable), `train_zstd_dict`, `load_zstd_dict` (with `activate=true`), `set_default_zstd_dict` all return `{"ok":false,"error":"Read-only filesystem"}`.
- `load_zstd_dict` with `activate=false` (or omitted) succeeds for decoding use cases.

---

## Testing & Verification

Run the integration test suite:

```bash
cargo test --features mcp --test mcp_server_test
```

Key test scenarios:
- Tool listing returns all 18 tools with correct annotations
- Anti-token-drain pagination on `read_file` and `list_dir`
- Atomic `write_batch` rollback on failure
- Operator quota ceiling enforcement
- Encrypted containers with custom Argon2id params
- Read-only mount mutation rejection
- Dictionary size bounds and read-only guards
- Resource endpoints (`oifs://status`, `oifs://integrity`, `oifs://file/{path}`)
- Schema sync between `--print-schema` and `docs/mcp-tools.schema.json`
- `append_file` exact sizes, newline handling, no NUL injection

---

## Related Pages

- [MCP Server Architecture](../architecture/mcp_server.md)
- [MCP Integration Patterns](../integrations/mcp_integration.md)
- [CLI Reference](../operations/cli_reference.md)
