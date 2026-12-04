---
type: architecture
title: MCP Server (oifs_mcp)
description: How the oifs_mcp binary exposes the OIFS storage engine as Model Context Protocol (MCP) tools over stdio, providing AI agents with an isolated, single-file virtual filesystem for persistent memory.
tags: [mcp, rmcp, ai-agents, cursor, claude-desktop, sandbox, stdio, json-schema]
verified:
  - by: openwiki/0.9.0
    at: 2026-12-04T06:48:39.641Z
sources:
  - id: openwiki-source-1d8ff572dc201d9ae2619645
    resource: repo://src/bin/oifs_mcp.rs
  - id: openwiki-source-c1e8d5f8bb6497980a6b4166
    resource: repo://src/session.rs
generated: { by: "openwiki/0.9.0", at: "2026-12-04T06:48:39.641Z" }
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

The server implements [`ServerHandler`](repo://src/bin/oifs_mcp.rs#L1088-L1108) to announce capabilities during the MCP handshake:

```rust
#[rmcp::tool_handler]
impl ServerHandler for OifsMcpServer {
    fn get_info(&self) -> ServerInfo {
        ServerInfo {
            instructions: Some(
                "OIFS Memory Sandbox — Local-only, zero-telemetry sandboxed inode filesystem for AI agent memory \
                 isolated inside a portable .img file. Supports bounded anti-token-drain pagination (read_file default \
                 256 KiB / list_dir default 500 entries), optional XAES-256-GCM encryption, F_RDLCK read-only mounts, \
                 atomic WriteBatch/rename, online fsck, and clean vendor-free export via FUSE or NFSv3."
                    .into(),
            ),
            capabilities: ServerCapabilities::builder().enable_tools().build(),
            ..Default::default()
        }
    }
}
```

By enabling `.enable_tools()`, the server advertises its available tool registry and JSON schemas to connected LLMs.

**The server does not expose MCP resources** (resource URIs, templates, or `resources/list`/`resources/read` handlers). All filesystem access is mediated exclusively through the 18 registered tools (verified by full source scan at [`oifs_mcp.rs#L1-L421`](repo://src/bin/oifs_mcp.rs#L1-L421) and the `ServerHandler` impl at [`oifs_mcp.rs#L1088-L1108`](repo://src/bin/oifs_mcp.rs#L1088-L1108)).

## Transport

The server communicates exclusively over **stdio transport** (`rmcp::transport::stdio()` at [`oifs_mcp.rs#L1142`](repo://src/bin/oifs_mcp.rs#L1142)). There is no TCP transport option in the MCP server binary. The stdio transport pairs one stdin/stdout with one server process, making the MCP connection inherently sequential from a single agent's perspective.

## Single-image sandbox model and path resolution

The sandbox model is deliberately simple:

- **One image per process** — The CLI accepts exactly one positional image path argument. All tools operate inside that image.
- **No cross-image access** — An agent connected to one MCP server cannot access files in another agent's image.
- **Persistent state** — The disk image persists on disk. Reusing the same image path across sessions preserves agent memory.
- **Encryption per image** — When `OIFS_PASSWORD` is set, the entire image is encrypted (see [Encryption & Key Hierarchy](../architecture/encryption.md) for details). The same password must be provided to reopen it.

All paths are **relative to the image root** (inode 1). There is no working-directory concept. Paths like `"notes/todo.txt"` or `"."` are resolved by `DiskManager::resolve_path` starting from root. `write_file`, `mkdir`, and `append_file` use `resolve_parent` to locate the parent directory inode, then create the child. They **do not** auto-create intermediate directories — the agent must call `mkdir` for each level first.

## Tool categories and schemas

The server registers **18 tools** across four functional categories via `rmcp`'s `#[tool_router]` macro. Every tool:

- Clones the `DiskManager`
- Executes the operation inside `tokio::task::spawn_blocking` (bridging async `rmcp` to sync mmap I/O)
- Returns a **JSON string** built with `serde_json` (never hand-rolled `format!`) to guarantee correct escaping

### Response convention

- **Success**: `{"ok": true, ...}` with tool-specific fields.
- **Failure**: `{"ok": false, "error": "..."}`.

### Filesystem tools (fs)

| Tool | Description | Key parameters |
|------|-------------|----------------|
| `write_file` | Create or overwrite a file with automatic compression (`CompressionMode::Auto`). Parent directories must already exist. | `path: string`, `content: string` |
| `read_file` | Read a file's contents as UTF-8 text with anti-token-drain pagination (default 256 KiB cap; pass `offset` and `max_bytes` up to 4 MiB for large files). | `path: string`, `offset?: u64`, `max_bytes?: usize` |
| `list_dir` | List entries at a path as **JSON Lines (JSONL)** — one JSON object per line with `name`, `kind` ("file"/"dir"), `size`. Anti-token-drain pagination (default 500 entries, max 5000). | `path: string`, `offset?: usize`, `limit?: usize` |
| `mkdir` | Create a directory. Parent directories must exist (no `mkdir -p`). | `path: string` |
| `delete_file` | Delete a file. | `path: string` |
| `truncate_file` | Truncate or extend a file to a specific byte size. | `path: string`, `size: u64` |
| `rename_path` | Atomically rename or move a file or directory (POSIX overwrite semantics). | `old_path: string`, `new_path: string` |
| `stat_path` | Inspect metadata of a file or directory (size, timestamps, compression flags, encryption status). | `path: string` |

### Append-log tools (analysis)

| Tool | Description | Key parameters |
|------|-------------|----------------|
| `append_file` | Append a line to a file inside the OIFS sandbox image. Creates the file if it does not exist. Uses `CompressionMode::Never` for uncompressed JSONL memory logs. Auto-adds trailing newline. Serialized via `append_lock`. | `path: string`, `content: string` |

### Batch & atomic operations (analysis)

| Tool | Description | Key parameters |
|------|-------------|----------------|
| `write_batch` | Execute multiple create_file, mkdir, delete, and rename operations atomically via `WriteBatch`. Supports per-operation compression mode. | `ops: McpBatchOp[]` |

### Storage management tools (image)

| Tool | Description | Key parameters |
|------|-------------|----------------|
| `status` | Show filesystem stats: image path, byte size, read-only/auto-grow state, Zstd dictionaries, total/used/free blocks, fragmentation ratio. | *(none)* |
| `resize_image` | Online grow or resize the OIFS container image to `size_bytes` (supports in-place and inode-preserving cross-boundary relayout). Respects operator quota ceiling (`max_image_bytes`). | `size_bytes: u64`, `grow_only?: bool` |
| `vacuum_image` | Reclaim trailing free blocks and compact sparse space in the OIFS container image. | `min_headroom_bytes?: u64`, `headroom_percent?: u8`, `min_image_bytes?: u64`, `allow_relayout?: bool` |
| `configure_auto_grow` | Configure dynamic Auto-Grow policy on the OIFS container (rejected on read-only mounts). | `enabled: bool`, `growth_factor?: f64`, `min_increment_bytes?: u64`, `max_size_bytes?: u64`, `allow_relayout?: bool` |

### Compression dictionary tools (crypto/analysis)

| Tool | Description | Key parameters |
|------|-------------|----------------|
| `train_zstd_dict` | Train a custom Zstd dictionary from sample files inside a directory in the OIFS image, optionally save it inside the image, and register/activate it. | `dir_path: string`, `save_path?: string`, `max_dict_bytes?: usize`, `max_samples?: usize`, `activate?: bool` |
| `load_zstd_dict` | Load and register a trained Zstd dictionary stored inside the OIFS image. | `path: string`, `activate?: bool` |
| `set_default_zstd_dict` | Set or clear (omit/null) the active default Zstd compression dictionary ID on this mount. | `dict_id?: u32` |

### Integrity tools (analysis)

| Tool | Description | Key parameters |
|------|-------------|----------------|
| `verify_integrity` | Run online structural consistency check (fsck) on the OIFS image. Reports orphan inodes, leaked/missing/cross-linked blocks, corrupted inodes. | *(none)* |

## Encrypted sandbox initialization and session isolation

### Encryption at startup

The server's CLI entry point ([`main`](repo://src/bin/oifs_mcp.rs#L1132-L1226)) reads the `OIFS_PASSWORD` environment variable:

- **If `OIFS_PASSWORD` is set and the image doesn't exist**: `DiskManager::open_with_options_and_cipher` is called with the password and chosen cipher (`aes256-gcm` default or `xchacha20-poly1305` via `--cipher`), creating a new encrypted image.
- **If `OIFS_PASSWORD` is set and the image exists**: The same call opens the existing encrypted image (password required).
- **If `OIFS_PASSWORD` is not set**: `DiskManager::open_with_options_and_cipher` opens or auto-creates a plain (unencrypted) image.
- **If `--read-only` is passed**: `DiskManager::open_read_only_with_storage_mode` opens the image with an advisory `F_RDLCK` lock; combining `--read-only` with `--auto-grow` is rejected.

The `--size` value (megabytes) is multiplied by `1024 * 1024` with checked arithmetic (`checked_mul`) to prevent silent overflow on huge values.

### Session isolation (Standalone mode)

The MCP server operates exclusively in **Standalone mode** (direct `mmap` access, zero IPC overhead). It **does not use `OifsSession` from `session.rs`**; it constructs `DiskManager` directly via `DiskManager::open_with_options_and_cipher` or `DiskManager::open_read_only_with_storage_mode`. Each MCP server process gets its own `DiskManager` instance. For multi-tenant scenarios where multiple agents need isolated sandboxes, run separate `oifs_mcp` processes with different image paths.

## Concurrency model

`OifsMcpServer` holds `DiskManager` directly (not behind a `TokioMutex` — each blocking task gets its own clone, and `DiskManager` uses internal `RwLock`/`Mutex` for synchronization). An additional `append_lock: Arc<std::sync::Mutex<()>>` serializes concurrent `append_file` calls so that multiple agents appending to the same log file interleave cleanly line-by-line.

### Why this is acceptable for agent workloads

- **MCP over stdio is inherently sequential** from a single agent's perspective: an LLM emits one tool call, waits for the result, then emits the next.
- **No fan-out from a single host** — the stdio transport pairs one stdin/stdout with one server process. Concurrent access would only occur if multiple agent hosts connected to the same process, which the transport prevents by design.
- **Throughput implication**: The async–sync bridge adds negligible latency (microseconds) per tool call. For workloads requiring true parallelism (e.g., batch indexing, multi-agent coordination), the IPC/daemon path (`src/ipc.rs`) provides a multi-threaded alternative with a dedicated master process.

## Tool invocation flow

The MCP tool invocation flow follows:

1. **JSON-RPC over stdio** — Client sends `tools/call` request
2. **rmcp ServerHandler** — Receives and validates request
3. **ToolRouter dispatch** — `#[tool_router]` macro routes to typed handler
4. **OifsMcpServer tool handler** — Clones `DiskManager`, captures parameters
5. **tokio::task::spawn_blocking** — Offloads sync I/O to blocking thread pool
6. **DiskManager synchronous operations** — Executes mmap/file I/O under internal locks
7. **JSON response via serde_json** — Returns properly escaped JSON string

## Configuration and operations

### CLI options

| Option | Description |
|--------|-------------|
| `--size <MB>` | Initial size when creating a new image (default: 10 MB) |
| `--journal` | Enable metadata WAL journaling when creating a new image |
| `--no-mmap` | Use pure positional pread/pwrite I/O (zero mmap) |
| `--read-only` | Open existing image in strict read-only mode (F_RDLCK) |
| `--auto-grow[=MAX_MB]` | Enable transparent auto-grow on capacity exhaustion (optional cap in MB) |
| `--dict <PATH>` | Load a trained Zstd dictionary file from host at startup |
| `--cipher <NAME>` | Encryption cipher for new encrypted images: `aes256-gcm` (default) or `xchacha20-poly1305` |

### Environment variables

| Variable | Purpose |
|----------|---------|
| `OIFS_PASSWORD` | If set, opens (or creates) the image as encrypted. Required to open an existing encrypted image. |

### Startup logging

On startup the server logs to **stderr**:
```
[oifs-mcp] image=agent_memory.img size=10MB encrypted=false cipher=aes256-gcm journal=false read_only=false auto_grow=false
```

## Extension points

- **Custom tools**: Add new `#[tool]` methods to the `#[tool_router]` impl block in `OifsMcpServer`.
- **Additional compression modes**: Extend `parse_compression_str` and the `McpBatchOp::CreateFile` variant.
- **Resource support**: Implement `resources/list` and `resources/read` handlers in `ServerHandler` if URI-based access is needed.
- **Transport variants**: The `rmcp` crate supports other transports; the stdio transport is hardcoded at [`oifs_mcp.rs#L1142`](repo://src/bin/oifs_mcp.rs#L1142).

## Related pages

- [Encryption & Key Hierarchy](../architecture/encryption.md) — Argon2id KDF, XAES-256-GCM, XChaCha20-Poly1305, filename SIV.
- [MCP Integration Guide](../integrations/mcp_integration.md) — Client configuration (Claude Desktop, Cursor), JSON-RPC testing.
- [MCP Workflow](../workflows/mcp_workflow.md) — Detailed tool usage patterns and examples.
