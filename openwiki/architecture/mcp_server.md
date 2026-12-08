---
type: architecture
title: MCP Server (oifs_mcp)
description: How the oifs_mcp binary exposes the OIFS storage engine as Model Context Protocol (MCP) tools and resources over stdio, providing AI agents with an isolated, single-file virtual filesystem for persistent memory.
tags: [mcp, rmcp, ai-agents, cursor, claude-desktop, sandbox, stdio, json-schema]
verified:
  - by: openwiki/0.9.0
    at: 2026-12-08T19:50:59.331Z
sources:
  - id: openwiki-source-1d8ff572dc201d9ae2619645
    resource: repo://src/bin/oifs_mcp.rs
  - id: openwiki-source-c1e8d5f8bb6497980a6b4166
    resource: repo://src/session.rs
generated: { by: "openwiki/0.9.0", at: "2026-12-08T19:50:59.331Z" }
---

## Responsibility and ownership

The [`oifs_mcp`](repo://src/bin/oifs_mcp.rs) binary exposes the OIFS filesystem engine to AI agents (such as Claude Desktop, Cursor, and autonomous agent loops) via the **Model Context Protocol (MCP)**.

Rather than giving AI agents unrestricted access to the host operating system filesystem, `oifs_mcp` provisions a self-contained, sandboxed `.img` container. All file operations, directory hierarchies, append logs, and storage metrics are fully confined within this single file image.

## Architecture and framework (rmcp)

`oifs_mcp` is built on top of [`rmcp`](repo://src/bin/oifs_mcp.rs#L10-L13) (the Rust MCP SDK), implementing an asynchronous JSON-RPC protocol over standard input/output (`stdio`):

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
- **Bootstrapping**: Constructed via [`OifsMcpServer::new`](repo://src/bin/oifs_mcp.rs#L45-L61). If the target image file does not yet exist and an `OIFS_PASSWORD` environment variable is detected, it automatically initializes an encrypted image via `DiskManager::open_with_options_and_cipher` (which creates encrypted images when a password is provided); otherwise, it calls `DiskManager::open_with_options_and_cipher` (which auto-creates a plain image if missing). For read-only mounts, it uses `DiskManager::open_read_only_with_storage_mode`. The size argument uses checked arithmetic (`checked_mul`) to prevent silent overflow on huge `--size` values.
- **Defaults**: Defaults to `agent_memory.img` with a default size of 10 MB ([`DEFAULT_IMAGE`](repo://src/bin/oifs_mcp.rs#L23), [`DEFAULT_SIZE_MB`](repo://src/bin/oifs_mcp.rs#L24)), configurable via `--size <MB>` and positional CLI arguments.

### Anti-token-drain defaults

The server enforces hard caps to prevent accidental LLM context/token drain from unbounded reads or directory listings:

| Constant | Default | Hard cap | Purpose |
|---|---|---|---|
| `DEFAULT_MCP_READ_MAX_BYTES` | 256 KiB | 4 MiB | Per-call byte ceiling for `read_file` |
| `DEFAULT_MCP_LIST_LIMIT` | 500 entries | 5,000 entries | Per-call pagination cap for `list_dir` |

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

### Exposed MCP resources

The server exposes **three read-only MCP resources** (no `resources/write` support):

| Resource URI | Name | MIME type | Description |
|---|---|---|---|
| `oifs://status` | `container_status` | `application/json` | Live container capacity, encryption/Keyslot summary, Zstd dictionaries, and fragmentation metrics |
| `oifs://integrity` | `integrity_report` | `application/json` | Online structural fsck report across inodes, directories, bitmaps, and indirect trees |
| `oifs://file/{path}` | `sandbox_utf8_file` | `text/plain` | Read a UTF-8 file inside the OIFS sandbox (256 KiB anti-token-drain cap) |

Resources are declared via `static_resources()` and `static_resource_templates()` at [`oifs_mcp.rs#L278-L320`](repo://src/bin/oifs_mcp.rs#L278-L320) and served by the `read_resource` handler at [`oifs_mcp.rs#L1281-L1335`](repo://src/bin/oifs_mcp.rs#L1281-L1335). The file resource template uses the same bounded UTF-8 reader (`read_bounded_utf8_file`) as the `read_file` tool, enforcing the same 256 KiB default cap.

## Transport

The server communicates exclusively over **stdio transport** (`rmcp::transport::stdio()` at [`oifs_mcp.rs#L1425`](repo://src/bin/oifs_mcp.rs#L1425)). There is no TCP transport option in the MCP server binary. The stdio transport pairs one stdin/stdout with one server process, making the MCP connection inherently sequential from a single agent's perspective.

## Single-image sandbox model and path resolution

The sandbox model is deliberately simple:

- **One image per server process** — All file operations are confined to the single `.img` file specified at startup.
- **No cross-image access** — An agent connected to one MCP server cannot access files in another agent's image.
- **Persistent state** — The disk image persists on disk. Reusing the same image path across sessions preserves agent memory.
- **Encryption per image** — When `OIFS_PASSWORD` is set, the entire image is encrypted (XAES-256-GCM or XChaCha20-Poly1305 with Argon2id key derivation). The same password must be provided to reopen it.

This model maps naturally to "one sandbox per agent session" or "one sandbox per project."

All paths are **relative to the image root** (inode 1). There is no working-directory concept. Paths like `"notes/todo.txt"` or `"."` are resolved by `DiskManager::resolve_path` starting from root. `write_file`, `mkdir`, and `append_file` use `resolve_parent` to locate the parent directory inode, then create the child. They **do not** auto-create intermediate directories — the agent must call `mkdir` for each level first.

## Tool registry (18 tools)

The server registers **18 tools** via `rmcp`'s `#[tool_router]` macro. Every tool:

- Clones the `DiskManager`
- Executes the operation inside `tokio::task::spawn_blocking` (bridging async `rmcp` to sync mmap I/O)
- Returns a **JSON string** built with `serde_json` (never hand-rolled `format!`) to guarantee correct escaping

### Response convention

- **Success**: `{"ok": true, ...}` with tool-specific fields.
- **Failure**: `{"ok": false, "error": "..."}`.

### File I/O tools

| Tool | Description | Parameters |
|---|---|---|
| `write_file` | Create or overwrite a file. Parent directories must already exist. Uses `CompressionMode::Auto` (auto-enables zstd for compressible content). | `path: string`, `content: string` |
| `read_file` | Read a file's contents as UTF-8 text with anti-token-drain pagination (default 256 KiB cap; pass `offset` and `max_bytes` up to 4 MiB for large files). | `path: string`, `offset?: number`, `max_bytes?: number` |
| `append_file` | Append a line to a file (creates file if missing). Auto-adds trailing newline. Uses `CompressionMode::Never` for clean JSONL logs. Serialized via `append_lock`. | `path: string`, `content: string` |
| `truncate_file` | Truncate or extend a file to a specific byte size. | `path: string`, `size: number` (bytes) |

### Directory & metadata tools

| Tool | Description | Parameters |
|---|---|---|
| `list_dir` | List entries at a path. Returns **JSON Lines (JSONL)** — one JSON object per line with `name`, `kind` ("file"/"dir"), `size`. Supports pagination via `offset`/`limit` (default 500, max 5000). | `path: string`, `offset?: number`, `limit?: number` |
| `mkdir` | Create a directory. Parent directories must exist (no `mkdir -p`). | `path: string` |
| `delete_file` | Delete a file. | `path: string` |
| `stat_path` | Inspect metadata: inode, kind, size, compressed_size, timestamps, encrypted flag, seekable_64k flag. | `path: string` |
| `rename_path` | Atomically rename or move a file or directory (POSIX overwrite semantics). | `old_path: string`, `new_path: string` |

### Container management tools

| Tool | Description | Parameters |
|---|---|---|
| `status` | Show filesystem stats: image path, byte size, quota ceiling, read-only/auto-grow state, encryption/Keyslot summary, Zstd dictionaries, total/used/free blocks, and fragmentation ratio. | *(none)* |
| `resize_image` | Online grow or resize the container image to `size_bytes` (supports in-place and inode-preserving cross-boundary relayout). Enforces operator quota ceiling (`max_image_bytes`). | `size_bytes: number`, `grow_only?: boolean` |
| `vacuum_image` | Reclaim trailing free blocks and compact sparse space in the container image. | `min_headroom_bytes?: number`, `headroom_percent?: number`, `min_image_bytes?: number`, `allow_relayout?: boolean` |
| `configure_auto_grow` | Configure dynamic Auto-Grow policy on the OIFS container (rejected on read-only mounts). | `enabled: boolean`, `growth_factor?: number`, `min_increment_bytes?: number`, `max_size_bytes?: number`, `allow_relayout?: boolean` |
| `verify_integrity` | Run online structural consistency check (fsck) on the OIFS image. | *(none)* |

### Atomic batch & compression tools

| Tool | Description | Parameters |
|---|---|---|
| `write_batch` | Execute multiple `create_file`, `mkdir`, `delete`, and `rename` operations atomically via `WriteBatch`. Supports per-file compression mode override. | `ops: array` of `CreateFile`/`Mkdir`/`Delete`/`Rename` |
| `train_zstd_dict` | Train a custom Zstd dictionary from sample files inside a directory in the OIFS image, optionally save it inside the image, and register/activate it. | `dir_path: string`, `save_path?: string`, `max_dict_bytes?: number`, `max_samples?: number`, `activate?: boolean` |
| `load_zstd_dict` | Load and register a trained Zstd dictionary stored inside the OIFS image. | `path: string`, `activate?: boolean` |
| `set_default_zstd_dict` | Set or clear (omit/null) the active default Zstd compression dictionary ID on this mount. | `dict_id?: number` |

### `list_dir` JSONL output example

`list_dir` returns **one JSON object per line** (not a JSON array):

```json
{"name":"notes","kind":"dir","size":0}
{"name":"logs","kind":"dir","size":0}
{"name":"hello.txt","kind":"file","size":13}
```

This streaming-friendly format lets an agent process large directories incrementally.

## Tool invocation flow

```text
sequenceDiagram
    participant Agent as AI Agent (Cursor / Claude)
    participant Transport as stdio (JSON-RPC 2.0)
    participant Handler as rmcp ServerHandler
    participant Router as ToolRouter (JsonSchema validation)
    participant Server as OifsMcpServer tool handler
    participant Blocking as tokio::task::spawn_blocking
    participant Disk as DiskManager (sync mmap I/O)
    
    Agent->>Transport: tools/call {method, params}
    Transport->>Handler: dispatch request
    Handler->>Router: validate params against tool schema
    Router->>Server: invoke async tool handler
    Server->>Blocking: spawn_blocking(move || dm.sync_op())
    Blocking->>Disk: synchronous mmap read/write
    Disk-->>Blocking: result / error
    Blocking-->>Server: Result<String>
    Server-->>Router: JSON response string (serde_json)
    Router-->>Handler: return to transport
    Handler-->>Transport: JSON-RPC response
    Transport-->>Agent: {result: {ok: true, ...}}
```

## CLI startup behavior

The entry point at [`oifs_mcp.rs#L1402`](repo://src/bin/oifs_mcp.rs#L1402) handles the following:

- **Image path**: Positional argument, defaults to `agent_memory.img`
- **Size**: `--size <MB>`, multiplied by `1024*1024` with checked arithmetic to prevent silent overflow
- **Encryption**: If `OIFS_PASSWORD` env var is set, opens/creates encrypted image via `DiskManager::open_with_options_and_cipher` with the selected cipher (`--cipher aes256-gcm` or `xchacha20-poly1305`). Otherwise opens/auto-creates plain image via the same function.
- **Read-only**: `--read-only` uses `DiskManager::open_read_only_with_storage_mode` (acquires `F_RDLCK`).
- **Journal**: `--journal` enables metadata WAL journaling on creation.
- **Storage mode**: `--no-mmap` selects `StorageMode::FileIo` (pure positional pread/pwrite).
- **Auto-grow**: `--auto-grow[=MAX_MB]` enables transparent auto-grow with optional cap.
- **Dictionary**: `--dict <PATH>` loads a trained Zstd dictionary from host at startup.
- **Schema dump**: `--print-schema` prints deterministic MCP tools & resources JSON schema to stdout and exits.

Example startup log (stderr):
```
[oifs-mcp] image=agent_memory.img size=10MB encrypted=false cipher=aes256-gcm journal=false read_only=false auto_grow=false
```

## Related documentation

- [MCP Integration Guide](../integrations/mcp_integration.md) — Client configuration for Claude Desktop, Cursor, and direct JSON-RPC testing
- [MCP Workflow](../workflows/mcp_workflow.md) — End-to-end agent memory patterns using OIFS
- [Architecture Overview](../architecture/overview.md) — System-wide component diagram
- [CLI Reference](../operations/cli_reference.md) — Full `oifs_mcp` flag reference
