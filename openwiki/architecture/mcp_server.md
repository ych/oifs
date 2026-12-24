---
type: architecture
title: MCP Server (oifs_mcp)
description: How the oifs_mcp binary exposes the OIFS storage engine as Model Context Protocol (MCP) tools and resources over stdio, providing AI agents with an isolated, single-file virtual filesystem for persistent memory.
tags: [mcp, rmcp, ai-agents, cursor, claude-desktop, sandbox, stdio, json-schema]
verified:
  - by: openwiki/0.9.0
    at: 2026-12-22T15:22:16.334Z
sources:
  - id: openwiki-source-1d8ff572dc201d9ae2619645
    resource: repo://src/bin/oifs_mcp.rs
  - id: openwiki-source-c1e8d5f8bb6497980a6b4166
    resource: repo://src/session.rs
generated: { by: "openwiki/0.9.0", at: "2026-12-22T15:22:16.334Z" }
---

## Responsibility and ownership

The [`oifs_mcp`](repo://src/bin/oifs_mcp.rs) binary exposes the OIFS filesystem engine to AI agents (such as Claude Desktop, Cursor, and autonomous agent loops) via the **Model Context Protocol (MCP)**.

Rather than giving AI agents unrestricted access to the host operating system filesystem, `oifs_mcp` provisions a self-contained, sandboxed `.img` container. All file operations, directory hierarchies, append logs, and storage metrics are fully confined within this single file image.

## Architecture and framework (rmcp)

`oifs_mcp` is built on top of [`rmcp`](repo://src/bin/oifs_mcp.rs#L10-L13) (the Rust MCP SDK), implementing an asynchronous JSON-RPC protocol over standard input/output (`stdio`):

<!-- openwiki: mermaid parse failed and this diagram was converted to a text fence so it does not break rendering. Fix the diagram source and restore the mermaid fence. Parser error: Parse error on line 2: ... A[AI Agent Host (Cursor / Claude Des Expecting 'SQE', 'DOUBLECIRCLEEND', 'PE', '-)', 'STADIUMEND', 'SUBROUTINEEND', 'PIPE', 'CYLINDEREND', 'DIAMOND_STOP', 'TAGEND', 'TRAPEND', 'INVTRAPEND', 'UNICODE_TEXT', 'TEXT', 'TAGSTART', got 'PS' -->
```text
flowchart TD
    A[AI Agent Host (Cursor / Claude Desktop)] -->|JSON-RPC (stdio transport)| B[rmcp Service Handler (ServerHandler)]
    B -->|ToolRouter dispatch & JsonSchema validation| C[OifsMcpServer]
    C -->|spawn_blocking| D[DiskManager (sync mmap I/O)]
    D -->|mmap & storage calls| E[OIFS Engine (DiskManager / Inode / Bitmap)]
```

### The OifsMcpServer structure

Server state is encapsulated by [`OifsMcpServer`](repo://src/bin/oifs_mcp.rs#L36-L43):

```rust
#[derive(Clone)]
struct OifsMcpServer {
    dm: DiskManager,
    append_lock: Arc<std::sync::Mutex<()>>,
    image_path: PathBuf,
    max_image_bytes: u64,
    tool_router: ToolRouter<Self>,
}
```

- **Async–sync bridge**: Because `rmcp` operates in an asynchronous Tokio runtime while `DiskManager` performs synchronous mmap I/O, each tool handler offloads the synchronous `DiskManager` work to a blocking task via `tokio::task::spawn_blocking`. The `DiskManager` itself is stored directly (not wrapped in a mutex) because each blocking task gets its own clone of the struct, and `DiskManager` uses internal `RwLock`/`Mutex` for its own synchronization (it is `Clone` via `#[derive(Clone)]` on the struct at [`disk.rs#L818`](repo://src/disk.rs#L818), cloning the inner `Arc<InnerLock>`).
- **Append serialization**: An additional `append_lock: Arc<std::sync::Mutex<()>>` serializes concurrent `append_file` calls so that multiple agents appending to the same log file interleave cleanly line-by-line.
- **Bootstrapping**: Constructed via [`OifsMcpServer::new`](repo://src/bin/oifs_mcp.rs#L45-L97). If the target image file does not yet exist and an `OIFS_PASSWORD` environment variable is detected, it automatically initializes an encrypted image via `DiskManager::open_with_options_and_cipher` (which creates encrypted images when a password is provided); otherwise, it calls `DiskManager::open_with_options_and_cipher` (which auto-creates a plain image if missing). For read-only mounts, it uses `DiskManager::open_read_only_with_storage_mode`. The size argument uses checked arithmetic (`checked_mul`) to prevent silent overflow on huge `--size` values.
- **Defaults**: Defaults to `agent_memory.img` with a default size of 10 MB ([`DEFAULT_IMAGE`](repo://src/bin/oifs_mcp.rs#L23), [`DEFAULT_SIZE_MB`](repo://src/bin/oifs_mcp.rs#L24)), configurable via `--size <MB>` and positional CLI arguments.

### Anti-token-drain defaults

The server enforces hard caps to prevent accidental LLM context/token drain from unbounded reads or directory listings:

| Constant | Default | Hard cap | Purpose |
|---|---|---|---|
| `DEFAULT_MCP_READ_MAX_BYTES` | 256 KiB | 4 MiB | Per-call byte ceiling for `read_file` |
| `DEFAULT_MCP_LIST_LIMIT` | 500 entries | 5,000 entries | Per-call pagination cap for `list_dir` |
| `HARD_MCP_MAX_IMAGE_BYTES` | — | 16 GiB | Operator-enforced upper bound on image size |

These limits are baked into the tool parameter schemas (`ReadFileParams.max_bytes`, `ListDirParams.limit`) with `clamp` enforcement inside the tool handlers at [`oifs_mcp.rs#L318-L325`](repo://src/bin/oifs_mcp.rs#L318-L325) and [`oifs_mcp.rs#L487-L493`](repo://src/bin/oifs_mcp.rs#L487-L493). Agents can explicitly request larger slices up to the hard caps by passing `offset`/`max_bytes` or `offset`/`limit`.

## Server capabilities and initialization

The server implements [`ServerHandler`](repo://src/bin/oifs_mcp.rs#L1237-L1335) to announce capabilities during the MCP handshake:

```rust
#[rmcp::tool_handler]
impl ServerHandler for OifsMcpServer {
    fn get_info(&self) -> ServerInfo {
        ServerInfo {
            instructions: Some(
                "OIFS Memory Sandbox — Local-only, zero-telemetry sandboxed inode filesystem for AI agent memory \
                 isolated inside a portable .img file. Supports bounded anti-token-drain pagination (read_file default \
                 256 KiB / list_dir default 500 entries), read-only MCP resources (oifs://status, oifs://integrity, \
                 oifs://file/{path}), optional XAES-256-GCM + Block 0 Keyslot encryption, F_RDLCK read-only mounts, \
                 atomic WriteBatch/rename, online fsck, and clean vendor-free export via FUSE or NFSv3."
                    .into(),
            ),
            capabilities: ServerCapabilities::builder()
                .enable_tools()
                .enable_resources()
                .build(),
            ..Default::default()
        }
    }

    fn list_resources(...) -> impl Future<Output = Result<ListResourcesResult>> + Send + '_ { ... }
    fn list_resource_templates(...) -> impl Future<Output = Result<ListResourceTemplatesResult>> + Send + '_ { ... }
    async fn read_resource(...) -> Result<ReadResourceResult> { ... }
}
```

By enabling `.enable_tools()` and `.enable_resources()`, the server advertises both its available tool registry and JSON schemas **and** its read-only resource URIs to connected LLMs.

## Tool registry (18 tools)

Each tool is registered via the `#[tool]` attribute macro, which auto-generates JSON Schema from the Rust parameter structs (using `schemars`). All tool responses are built with `serde_json` to ensure correct escaping of quotes, backslashes, and control characters.

| Tool | Purpose | Annotations |
|---|---|---|
| `write_file` | Create or overwrite a UTF-8 file (parent dirs must exist) | `readOnlyHint: false`, `destructiveHint: true`, `idempotentHint: true`, `openWorldHint: false` |
| `read_file` | Bounded UTF-8 read with pagination (default 256 KiB, max 4 MiB) | `readOnlyHint: true`, `destructiveHint: false`, `idempotentHint: true`, `openWorldHint: false` |
| `list_dir` | Paginated directory listing as JSONL (default 500, max 5000) | `readOnlyHint: true`, `destructiveHint: false`, `idempotentHint: true`, `openWorldHint: false` |
| `mkdir` | Create a directory (parent must exist) | `readOnlyHint: false`, `destructiveHint: false`, `idempotentHint: false`, `openWorldHint: false` |
| `delete_file` | Delete a file | `readOnlyHint: false`, `destructiveHint: true`, `idempotentHint: false`, `openWorldHint: false` |
| `truncate_file` | Truncate or extend a file to an exact byte size | `readOnlyHint: false`, `destructiveHint: true`, `idempotentHint: true`, `openWorldHint: false` |
| `append_file` | Append a line (auto-newline) to a file; creates if missing; serialized via `append_lock` | `readOnlyHint: false`, `destructiveHint: false`, `idempotentHint: false`, `openWorldHint: false` |
| `status` | Full container status: image path, size, quota ceiling, read-only/auto-grow state, encryption/Keyslot summary, Zstd dicts, block utilization, fragmentation | `readOnlyHint: true`, `destructiveHint: false`, `idempotentHint: true`, `openWorldHint: false` |
| `rename_path` | Atomic rename/move (POSIX overwrite semantics) | `readOnlyHint: false`, `destructiveHint: true`, `idempotentHint: false`, `openWorldHint: false` |
| `stat_path` | Inspect file/directory metadata (size, timestamps, encryption flag, xattrs) | `readOnlyHint: true`, `destructiveHint: false`, `idempotentHint: true`, `openWorldHint: false` |
| `write_batch` | Atomically execute multiple `create_file`/`mkdir`/`delete`/`rename` ops via `WriteBatch` | `readOnlyHint: false`, `destructiveHint: true`, `idempotentHint: false`, `openWorldHint: false` |
| `resize_image` | Grow or resize container (in-place or cross-boundary atomic relayout); enforces operator quota | `readOnlyHint: false`, `destructiveHint: true`, `idempotentHint: true`, `openWorldHint: false` |
| `vacuum_image` | Reclaim trailing free blocks and compact sparse space; configurable headroom | `readOnlyHint: false`, `destructiveHint: true`, `idempotentHint: true`, `openWorldHint: false` |
| `configure_auto_grow` | Enable/disable transparent auto-grow; validates against operator ceiling | `readOnlyHint: false`, `destructiveHint: false`, `idempotentHint: true`, `openWorldHint: false` |
| `train_zstd_dict` | Train a Zstd dictionary from sample files in a directory; optionally save & activate | `readOnlyHint: false`, `destructiveHint: true`, `idempotentHint: false`, `openWorldHint: false` |
| `load_zstd_dict` | Load/register a trained dictionary stored inside the image; optional activation | `readOnlyHint: false`, `destructiveHint: false`, `idempotentHint: true`, `openWorldHint: false` |
| `set_default_zstd_dict` | Set or clear the active default compression dictionary ID | `readOnlyHint: false`, `destructiveHint: false`, `idempotentHint: true`, `openWorldHint: false` |
| `verify_integrity` | Online structural fsck (orphans, leaked/cross-linked blocks, corrupted inodes) | `readOnlyHint: true`, `destructiveHint: false`, `idempotentHint: true`, `openWorldHint: false` |

### Read/Write helpers

- **`run_tool`**: Wraps every tool body in `tokio::task::spawn_blocking`, converting `JoinError` and inner errors to a JSON `{"ok": false, "error": "..."}` response via `json_error()`.
- **`read_bounded_utf8_file`**: Central read path for both `read_file` tool and `oifs://file/{path}` resource. Reads up to `cap + 1` bytes to detect true EOF, trims at valid UTF-8 codepoint boundaries, and appends a synthetic continuation hint (`[oifs_mcp: truncated at ...; call read_file with offset=...]`) when the response was truncated and the caller did **not** explicitly request a slice (i.e., no `offset`/`max_bytes` provided).
- **`list_entries_paginated`**: Shared pagination logic for `list_dir` tool; returns `(Vec<EntryInfo>, total_count)` with JSONL footer containing `has_more`, `offset`, `returned`, `total_entries`, `next_offset`.

## Resource URIs (read-only)

The server exposes three read-only resource URIs via `resources/list`, `resources/templates/list`, and `resources/read`:

| URI | Template | Description |
|---|---|---|
| `oifs://status` | static | Live container capacity, encryption/Keyslot summary, Zstd dicts, and fragmentation metrics (JSON) |
| `oifs://integrity` | static | Online structural fsck report across inodes, directories, bitmaps, and indirect trees (JSON) |
| `oifs://file/{path}` | `oifs://file/{path}` | Read a UTF-8 file inside the sandbox (256 KiB anti-token-drain cap applied; `text/plain`) |

Resource reads are also offloaded via `spawn_blocking`. Unknown URIs yield `McpError::resource_not_found`; missing files yield `McpError::resource_not_found` with the underlying I/O error.

## Safety policies (advertised in schema)

The `--print-schema` output and `ServerInfo.instructions` encode the following safety guarantees:

```json
"safetyPolicies": {
  "localOnly": true,
  "zeroTelemetry": true,
  "outboundNetworkAccess": false,
  "readOnlyLocking": "fcntl F_RDLCK + PROT_READ",
  "antiTokenDrain": {
    "readFileDefaultMaxBytes": 262144,
    "readFileHardMaxBytes": 4194304,
    "listDirDefaultLimit": 500,
    "listDirHardLimit": 5000
  },
  "defaultMaxImageBytes": 17179869184
}
```

- **Local-only**: No network sockets opened by the MCP server; all I/O is to the single `.img` file.
- **Zero telemetry**: No metrics, logs, or traces leave the process except structured JSON-RPC on stdio.
- **Read-only locking**: `--read-only` mounts acquire an `F_RDLCK` advisory lock and map pages `PROT_READ` only.
- **Anti-token-drain**: Bounded defaults + hard caps as described above.
- **Operator quota ceiling**: `HARD_MCP_MAX_IMAGE_BYTES` (16 GiB) bounds any `--auto-grow` or `resize_image` request.

## JSON schema generation

The server provides a deterministic machine-readable schema via `--print-schema` and `OifsMcpServer::build_machine_schema()`. The schema includes:

- Server metadata (name, title, version, license, protocol versions, transport)
- Complete safety policies block
- Full tool list with parameter schemas (sorted by name for determinism)
- Static resources and resource templates

This output is validated in CI against the checked-in `docs/mcp-tools.schema.json` to prevent drift ([test at `mcp_server_test.rs#L850-L870`](repo://tests/mcp_server_test.rs#L850-L870)).

## Parameter schemas

All tool parameter structs derive `Deserialize` + `JsonSchema`, ensuring the auto-generated schema matches the Rust types exactly. Key parameter types:

- `WriteFileParams { path: String, content: String }`
- `ReadFileParams { path: String, offset: Option<u64>, max_bytes: Option<usize> }`
- `ListDirParams { path: String, offset: Option<usize>, limit: Option<usize> }`
- `MkdirParams { path: String }`
- `DeleteFileParams { path: String }`
- `TruncateFileParams { path: String, size: u64 }`
- `AppendFileParams { path: String, content: String }`
- `RenamePathParams { old_path: String, new_path: String }`
- `StatPathParams { path: String }`
- `WriteBatchParams { ops: Vec<McpBatchOp> }` where `McpBatchOp` is a tagged enum (`create_file`, `mkdir`, `delete`, `rename`)
- `ResizeImageParams { size_bytes: u64, grow_only: Option<bool> }`
- `VacuumImageParams { min_headroom_bytes: Option<u64>, headroom_percent: Option<u8>, min_image_bytes: Option<u64>, allow_relayout: Option<bool> }`
- `ConfigureAutoGrowParams { enabled: bool, growth_factor: Option<f64>, min_increment_bytes: Option<u64>, max_size_bytes: Option<u64>, allow_relayout: Option<bool> }`
- `TrainZstdDictParams { dir_path: String, save_path: Option<String>, max_dict_bytes: Option<usize>, max_samples: Option<usize>, activate: Option<bool> }`
- `LoadZstdDictParams { path: String, activate: Option<bool> }`
- `SetDefaultZstdDictParams { dict_id: Option<u32> }`

## CLI entry point and configuration

The `main()` function ([`oifs_mcp.rs#L1365-L1506`](repo://src/bin/oifs_mcp.rs#L1365-L1506)) parses flags and constructs `OifsMcpConfig`, then spawns the `rmcp` stdio service.

| Flag | Description |
|---|---|
| `--size <MB>` | Initial size when creating a new image (default: 10 MB). Checked arithmetic prevents overflow. |
| `--journal` | Enable metadata WAL journaling when creating a new image. |
| `--no-mmap` | Use pure positional `pread`/`pwrite` I/O (`StorageMode::FileIo`) instead of memory-mapped I/O. |
| `--read-only` | Open existing image in strict read-only mode (`F_RDLCK` advisory lock; mutating tools return `{"ok":false}`). |
| `--auto-grow[=MAX_MB]` | Enable transparent auto-grow on capacity exhaustion. Optional cap in MB; defaults to operator ceiling (16 GiB). |
| `--dict <PATH>` | Load a trained Zstd dictionary from host filesystem at startup; registers and activates it. Enforces `MAX_ZSTD_DICT_BYTES` (64 MiB) limit. |
| `--cipher <NAME>` | Encryption cipher for new encrypted images: `aes256-gcm` (default) or `xchacha20-poly1305`. |
| `--print-schema` | Print deterministic MCP tools & resources JSON schema to stdout and exit. |
| `-h, --help` | Show usage. |

**Environment**:
- `OIFS_PASSWORD`: If set, opens (or creates) the image as encrypted using this password. Required to open an existing encrypted image.

On startup the server logs to **stderr**:
```
[oifs-mcp] image=agent_memory.img size=10MB encrypted=false cipher=aes256-gcm journal=false read_only=false auto_grow=false
```

## Relationship to other components

- **DiskManager**: The MCP server is a thin JSON-RPC façade over `DiskManager`. All filesystem operations delegate to `DiskManager` methods (e.g., `resolve_path`, `read_inode`, `write_data_truncated`, `create_file`, `begin_write_batch`, `resize`, `vacuum`, `verify_integrity`, `train_zstd_dict_from_dir`, `register_zstd_dict`, `set_auto_grow`).
- **Journal**: When `--journal` is passed at image creation, the underlying `DiskManager` enables the metadata WAL journal; `write_batch` commits its operations as a single journaled transaction.
- **Encryption/Keyslots**: Encrypted images (via `OIFS_PASSWORD`) use the Keyslot subsystem; `status` tool and `oifs://status` resource report `has_keyslots`, `keyslot_count`, and cipher without leaking secret material.
- **FUSE/NFS export**: The same `.img` file can be mounted via `oifs_fuse` or exported via `oifs_nfsd` for external access; the MCP server itself only speaks stdio/JSON-RPC.

## Extension points

- **New tools**: Add a `#[tool]` method on the `#[tool_router] impl OifsMcpServer` block with a parameter struct deriving `Deserialize` + `JsonSchema`.
- **New resources**: Extend `static_resources()` and/or `static_resource_templates()`, then add a match arm in `read_resource()`.
- **Custom compression modes**: The `parse_compression_str()` helper maps string aliases to `CompressionMode` enum variants; new modes can be added there and exposed via tool parameters.
- **Schema export**: `--print-schema` output is the single source of truth for external MCP clients; regenerate `docs/mcp-tools.schema.json` when tools change.

## Key invariants and failure semantics

- **Sandbox isolation**: One image per server process; no cross-image access possible.
- **Atomic mutations**: `write_batch` either commits all operations or rolls back entirely (verified by `test_mcp_v161_tools_batch_resize_vacuum_dict_and_read_only`).
- **Read-only guard**: `--read-only` rejects all mutating tools and resource writes with `{"ok":false}` or `McpError`; CLI also rejects `--read-only --auto-grow` combination at startup.
- **Operator quota enforcement**: `resize_image` and `configure_auto_grow` validate against `max_image_bytes` (derived from `--auto-grow=MAX_MB` or `HARD_MCP_MAX_IMAGE_BYTES`).
- **Dictionary size bounds**: `--dict` host file and `load_zstd_dict` image file both enforce `MAX_ZSTD_DICT_BYTES` (64 MiB) to prevent OOM.
- **UTF-8 safety**: `read_bounded_utf8_file` never returns invalid UTF-8; it trims at codepoint boundaries and signals truncation.
- **JSON safety**: All tool and resource responses use `serde_json` for correct escaping; hostile filenames cannot inject JSON (`test_mcp_tool_response_escapes_hostile_names`).
- **Token drain prevention**: Default caps are enforced by `clamp` in tool handlers; explicit `offset`/`max_bytes` or `offset`/`limit` can reach hard caps but never exceed them.
