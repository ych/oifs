---
type: architecture
title: MCP Server (oifs_mcp)
description: How the oifs_mcp binary exposes the OIFS storage engine as Model Context Protocol (MCP) tools and resources over stdio, providing AI agents with an isolated, single-file virtual filesystem for persistent memory.
tags: [mcp, rmcp, ai-agents, cursor, claude-desktop, sandbox, stdio, json-schema]
verified:
  - by: openwiki/0.9.0
    at: 2026-12-15T15:14:14.331Z
sources:
  - id: openwiki-source-1d8ff572dc201d9ae2619645
    resource: repo://src/bin/oifs_mcp.rs
  - id: openwiki-source-c1e8d5f8bb6497980a6b4166
    resource: repo://src/session.rs
generated: { by: "openwiki/0.9.0", at: "2026-12-15T15:14:14.331Z" }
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

### Exposed MCP resources

The server exposes three read-only MCP resources:

| URI | Type | Description |
|---|---|---|
| `oifs://status` | `application/json` | Live container capacity, encryption/Keyslot summary, Zstd dictionaries, and fragmentation metrics |
| `oifs://integrity` | `application/json` | Online structural fsck report across inodes, directories, bitmaps, and indirect trees |
| `oifs://file/{path}` | `text/plain` | Read a UTF-8 file inside the OIFS sandbox (256 KiB anti-token-drain cap) |

Resources are served via [`list_resources`](repo://src/bin/oifs_mcp.rs#L1257-L1265), [`list_resource_templates`](repo://src/bin/oifs_mcp.rs#L1267-L1277), and [`read_resource`](repo://src/bin/oifs_mcp.rs#L1279-L1335) handlers. The `oifs://file/{path}` resource template uses the same bounded UTF-8 read logic as the `read_file` tool.

## MCP Tool Registry

The server exposes a comprehensive set of tools via the [`#[tool_router]`](repo://src/bin/oifs_mcp.rs#L507) macro. Each tool handler uses the async–sync bridge pattern (`spawn_blocking`) to run synchronous `DiskManager` operations off the Tokio runtime.

### File I/O tools

#### `write_file`
```rust
#[tool(description = "Write (create or overwrite) a file inside the OIFS sandbox image. Parent directories must already exist.")]
async fn write_file(&self, Parameters(params): Parameters<WriteFileParams>) -> String
```
- **Parameters**: `path` (String), `content` (String)
- **Behavior**: Creates or overwrites a file. Uses `CompressionMode::Auto` so the storage engine selects the best compression automatically (zstd for typical text/json, raw for incompressible data). Returns JSON with `ok`, `inode`, and `bytes` written.
- **Source**: [`oifs_mcp.rs#L515-L540`](repo://src/bin/oifs_mcp.rs#L515-L540)

#### `read_file`
```rust
#[tool(description = "Read UTF-8 file contents inside the OIFS sandbox image with anti-token-drain pagination (default 256 KiB cap; pass offset and max_bytes up to 4 MiB for large files).")]
async fn read_file(&self, Parameters(params): Parameters<ReadFileParams>) -> String
```
- **Parameters**: `path` (String), `offset` (Option<u64>, default 0), `max_bytes` (Option<usize>, default 256 KiB, max 4 MiB)
- **Behavior**: Returns UTF-8 text with automatic UTF-8 boundary trimming. If the read is truncated (implicit slice), appends a hint line with the next offset to continue reading. The logic lives in [`read_bounded_utf8_file`](repo://src/bin/oifs_mcp.rs#L197-L255).
- **Source**: [`oifs_mcp.rs#L542-L557`](repo://src/bin/oifs_mcp.rs#L542-L557)

#### `append_file`
```rust
#[tool(description = "Append a line to a file inside the OIFS sandbox image. Creates the file if it does not exist. Ideal for JSONL memory logs.")]
async fn append_file(&self, Parameters(params): Parameters<AppendFileParams>) -> String
```
- **Parameters**: `path` (String), `content` (String)
- **Behavior**: Appends a newline-terminated line. Creates the file if missing. Uses `CompressionMode::Never` for append efficiency (writes go directly to the end without recompressing existing data). Serialized via `append_lock` so concurrent appends from multiple agents interleave cleanly line-by-line. Returns `ok`, `inode`, and `total_bytes`.
- **Source**: [`oifs_mcp.rs#L765-L805`](repo://src/bin/oifs_mcp.rs#L765-L805)

#### `truncate_file`
```rust
#[tool(description = "Truncate or extend a file in the OIFS sandbox image to the specified size in bytes.")]
async fn truncate_file(&self, Parameters(params): Parameters<TruncateFileParams>) -> String
```
- **Parameters**: `path` (String), `size` (u64)
- **Source**: [`oifs_mcp.rs#L747-L763`](repo://src/bin/oifs_mcp.rs#L747-L763)

### Directory management tools

#### `list_dir`
```rust
#[tool(description = "List files and directories inside the OIFS sandbox image as JSONL with anti-token-drain pagination (default 500 entries, max 5000 via offset and limit).")]
async fn list_dir(&self, Parameters(params): Parameters<ListDirParams>) -> String
```
- **Parameters**: `path` (String), `offset` (Option<usize>, default 0), `limit` (Option<usize>, default 500, max 5000)
- **Behavior**: Returns newline-delimited JSON (JSONL) entry stream: each line is an `EntryInfo` object with `name`, `kind` ("file"/"dir"), and `size`. If paginated, appends a summary line with `has_more`, `offset`, `returned`, `total_entries`, and `next_offset`.
- **Source**: [`oifs_mcp.rs#L559-L595`](repo://src/bin/oifs_mcp.rs#L559-L595)

#### `mkdir`
```rust
#[tool(description = "Create a directory inside the OIFS sandbox image. Parent directories must exist.")]
async fn mkdir(&self, Parameters(params): Parameters<MkdirParams>) -> String
```
- **Parameters**: `path` (String)
- **Source**: [`oifs_mcp.rs#L602-L617`](repo://src/bin/oifs_mcp.rs#L602-L617)

#### `delete_file`
```rust
#[tool(description = "Delete a file from the OIFS sandbox image.")]
async fn delete_file(&self, Parameters(params): Parameters<DeleteFileParams>) -> String
```
- **Parameters**: `path` (String)
- **Source**: [`oifs_mcp.rs#L619-L634`](repo://src/bin/oifs_mcp.rs#L619-L634)

### Metadata and inspection tools

#### `stat_path`
```rust
#[tool(description = "Inspect metadata of a file or directory inside the OIFS sandbox image.")]
async fn stat_path(&self, Parameters(params): Parameters<StatPathParams>) -> String
```
- **Parameters**: `path` (String)
- **Returns**: `inode`, `kind`, `size`, `compressed_size`, timestamps, `encrypted` flag, `seekable_64k` flag, and `xattrs`.
- **Source**: [`oifs_mcp.rs#L844-L875`](repo://src/bin/oifs_mcp.rs#L844-L875)

#### `status`
```rust
#[tool(description = "Show filesystem status: image path, byte size, quota ceiling, read-only/auto-grow state, encryption/Keyslot summary, Zstd dictionaries, total/used/free blocks, and fragmentation ratio.")]
async fn status(&self) -> String
```
- **Returns**: Comprehensive JSON with `image`, `image_size_bytes`, `max_image_bytes`, `read_only`, `encrypted`, `encryption_version`, `cipher`, `has_keyslots`, `keyslot_count`, `auto_grow_enabled`, `default_zstd_dict_id`, `registered_zstd_dicts`, block counts, `free_bytes`, `fragmentation`, and `metrics`.
- **Source**: [`oifs_mcp.rs#L807-L842`](repo://src/bin/oifs_mcp.rs#L807-L842)

#### `verify_integrity`
```rust
#[tool(description = "Run online structural consistency check (fsck) on the OIFS image.")]
async fn verify_integrity(&self) -> String
```
- **Returns**: JSON with `ok`, `is_clean`, and counts of `orphan_inodes`, `leaked_blocks`, `missing_blocks`, `cross_linked_blocks`, `corrupted_inodes`.
- **Source**: [`oifs_mcp.rs#L1205-L1212`](repo://src/bin/oifs_mcp.rs#L1205-L1212)

### Atomic batch operations

#### `write_batch`
```rust
#[tool(description = "Execute multiple create_file, mkdir, delete, and rename operations atomically via WriteBatch.")]
async fn write_batch(&self, Parameters(params): Parameters<WriteBatchParams>) -> String
```
- **Parameters**: `ops` (Vec<McpBatchOp>) where each op is one of `CreateFile`, `Mkdir`, `Delete`, `Rename`
- **Behavior**: Uses `DiskManager::begin_write_batch()` to build a transaction, then commits atomically via WAL. `CreateFile` supports optional `compression` parameter ("auto", "never", "always", "seekable").
- **Source**: [`oifs_mcp.rs#L877-L918`](repo://src/bin/oifs_mcp.rs#L877-L918)

### Filesystem management tools

#### `rename_path`
```rust
#[tool(description = "Atomically rename or move a file or directory inside the OIFS sandbox image (POSIX overwrite semantics).")]
async fn rename_path(&self, Parameters(params): Parameters<RenamePathParams>) -> String
```
- **Parameters**: `old_path` (String), `new_path` (String)
- **Source**: [`oifs_mcp.rs#L826-L842`](repo://src/bin/oifs_mcp.rs#L826-L842)

#### `resize_image`
```rust
#[tool(description = "Online grow or resize the OIFS container image to size_bytes (supports in-place and inode-preserving cross-boundary relayout).")]
async fn resize_image(&self, Parameters(params): Parameters<ResizeImageParams>) -> String
```
- **Parameters**: `size_bytes` (u64), `grow_only` (Option<bool>)
- **Behavior**: Enforces operator quota ceiling (`max_image_bytes`). Uses `grow()` if `grow_only=true`, otherwise `resize()` (which can shrink). Returns before/after byte/block/inode counts and `method` ("no_op", "in_place", "atomic_relayout").
- **Source**: [`oifs_mcp.rs#L920-L955`](repo://src/bin/oifs_mcp.rs#L920-L955)

#### `vacuum_image`
```rust
#[tool(description = "Reclaim trailing free blocks and compact sparse space in the OIFS container image.")]
async fn vacuum_image(&self, Parameters(params): Parameters<VacuumImageParams>) -> String
```
- **Parameters**: `min_headroom_bytes`, `headroom_percent`, `min_image_bytes`, `allow_relayout`
- **Behavior**: Compacts the image by relocating used blocks to the front. Preserves configurable headroom.
- **Source**: [`oifs_mcp.rs#L957-L992`](repo://src/bin/oifs_mcp.rs#L957-L992)

#### `configure_auto_grow`
```rust
#[tool(description = "Configure dynamic Auto-Grow policy on the OIFS container (rejected on read-only mounts).")]
async fn configure_auto_grow(&self, Parameters(params): Parameters<ConfigureAutoGrowParams>) -> String
```
- **Parameters**: `enabled` (bool), `growth_factor` (1.1..=4.0), `min_increment_bytes`, `max_size_bytes` (0 = unlimited), `allow_relayout`
- **Behavior**: Rejected on read-only mounts. Enforces operator quota ceiling. Returns effective config.
- **Source**: [`oifs_mcp.rs#L994-L1048`](repo://src/bin/oifs_mcp.rs#L994-L1048)

### Zstd dictionary tools

#### `train_zstd_dict`
```rust
#[tool(description = "Train a custom Zstd dictionary from sample files inside a directory in the OIFS image, optionally save it inside the image, and register/activate it.")]
async fn train_zstd_dict(&self, Parameters(params): Parameters<TrainZstdDictParams>) -> String
```
- **Parameters**: `dir_path`, `save_path` (optional), `max_dict_bytes` (default 64 KiB), `max_samples` (default 1024), `activate` (default true on RW)
- **Source**: [`oifs_mcp.rs#L1050-L1095`](repo://src/bin/oifs_mcp.rs#L1050-L1095)

#### `load_zstd_dict`
```rust
#[tool(description = "Load and register a trained Zstd dictionary stored inside the OIFS image.")]
async fn load_zstd_dict(&self, Parameters(params): Parameters<LoadZstdDictParams>) -> String
```
- **Parameters**: `path`, `activate` (default false)
- **Source**: [`oifs_mcp.rs#L1097-L1145`](repo://src/bin/oifs_mcp.rs#L1097-L1145)

#### `set_default_zstd_dict`
```rust
#[tool(description = "Set or clear (omit/null) the active default Zstd compression dictionary ID on this mount.")]
async fn set_default_zstd_dict(&self, Parameters(params): Parameters<SetDefaultZstdDictParams>) -> String
```
- **Parameters**: `dict_id` (Option<u32>)
- **Source**: [`oifs_mcp.rs#L1147-L1168`](repo://src/bin/oifs_mcp.rs#L1147-L1168)

## CLI entry point and configuration

The `main()` function at [`oifs_mcp.rs#L1402-L1506`](repo://src/bin/oifs_mcp.rs#L1402-L1506) parses CLI arguments and environment variables:

| Option | Description |
|---|---|
| `--size <MB>` | Initial size when creating a new image (default: 10 MB) |
| `--journal` | Enable metadata WAL journaling when creating a new image |
| `--no-mmap` | Use pure positional pread/pwrite I/O (zero mmap) |
| `--read-only` | Open existing image in strict read-only mode (F_RDLCK) |
| `--auto-grow[=MAX_MB]` | Enable transparent auto-grow on capacity exhaustion (optional cap in MB) |
| `--dict <PATH>` | Load a trained Zstd dictionary file from host at startup |
| `--cipher <NAME>` | Encryption cipher: `aes256-gcm` (default) or `xchacha20-poly1305` |
| `--print-schema` | Print deterministic MCP tools & resources JSON schema to stdout and exit |

**Environment**: `OIFS_PASSWORD` — if set, opens (or creates) the image as encrypted. Required to open an existing encrypted image.

The `--print-schema` flag outputs a deterministic machine-readable JSON schema describing all tools, resources, resource templates, and safety policies — useful for integration testing and client auto-configuration.

## Session isolation and security model

- **Single-file sandbox**: Each `oifs_mcp` instance operates on exactly one `.img` file. No host filesystem access is exposed.
- **Read-only mounts**: `--read-only` acquires `fcntl(F_RDLCK)` on the image file and maps pages `PROT_READ`, preventing any writes at the OS level.
- **Encryption**: Optional XAES-256-GCM or XChaCha20-Poly1305 encryption with Block 0 Keyslot key hierarchy. Password derived via Argon2id.
- **No cross-process sharing**: `oifs_mcp` constructs `DiskManager` directly in Standalone mode (not via `OifsSession` from `session.rs`). Each MCP server process gets its own isolated DiskManager instance.
- **Zero telemetry**: No outbound network, no logging to external systems, no metrics export.

## Related documentation

- [Architecture Overview](../architecture/overview.md)
- [MCP Integration](../integrations/mcp_integration.md)
- [MCP Workflow](../workflows/mcp_workflow.md)
