---
type: architecture
title: MCP Server (oifs_mcp)
description: How the oifs_mcp binary exposes the OIFS storage engine as Model Context Protocol (MCP) tools over stdio, providing AI agents with an isolated, single-file virtual filesystem for persistent memory.
tags: [mcp, rmcp, ai-agents, cursor, claude-desktop, sandbox, stdio, json-schema]
verified:
  - by: openwiki/0.9.0
    at: 2026-11-28T16:26:56.661Z
sources:
  - id: openwiki-source-1d8ff572dc201d9ae2619645
    resource: repo://src/bin/oifs_mcp.rs
  - id: openwiki-source-c1e8d5f8bb6497980a6b4166
    resource: repo://src/session.rs
generated: { by: "openwiki/0.9.0", at: "2026-11-28T16:26:56.661Z" }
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
    tool_router: ToolRouter<Self>,
}
```

- **Async–sync bridge**: Because `rmcp` operates in an asynchronous Tokio runtime while `DiskManager` performs synchronous mmap I/O, each tool handler offloads the synchronous `DiskManager` work to a blocking task via `tokio::task::spawn_blocking`. The `DiskManager` itself is stored directly (not wrapped in a mutex) because each blocking task gets its own clone of the struct, and `DiskManager` uses internal `RwLock`/`Mutex` for its own synchronization (it is `Clone` via `#[derive(Clone)]` on the struct at [`disk.rs#L818`](repo://src/disk.rs#L818), cloning the inner `Arc<InnerLock>`).
- **Append serialization**: An additional `append_lock: Arc<std::sync::Mutex<()>>` serializes concurrent `append_file` calls so that multiple agents appending to the same log file interleave cleanly line-by-line.
- **Bootstrapping**: Constructed via [`OifsMcpServer::new`](repo://src/bin/oifs_mcp.rs#L45-L61). If the target image file does not yet exist and an `OIFS_PASSWORD` environment variable is detected, it automatically initializes an encrypted image via `DiskManager::create_encrypted`; otherwise, it calls `DiskManager::open_with_options_and_cipher` (which auto-creates a plain image if missing). The size argument uses checked arithmetic (`checked_mul`) to prevent silent overflow on huge `--size` values.
- **Defaults**: Defaults to `agent_memory.img` with a default size of 10 MB ([`DEFAULT_IMAGE`](repo://src/bin/oifs_mcp.rs#L23), [`DEFAULT_SIZE_MB`](repo://src/bin/oifs_mcp.rs#L24)), configurable via `--size <MB>` and positional CLI arguments.

### Anti-token-drain defaults

The server enforces hard caps to prevent accidental LLM context/token drain from unbounded reads or directory listings:

| Constant | Default | Hard cap | Purpose |
|---|---|---|---|
| `DEFAULT_MCP_READ_MAX_BYTES` | 256 KiB | 4 MiB | Per-call byte ceiling for `read_file` |
| `DEFAULT_MCP_LIST_LIMIT` | 500 entries | 5,000 entries | Per-call pagination cap for `list_dir` |

These limits are baked into the tool parameter schemas (`ReadFileParams.max_bytes`, `ListDirParams.limit`) with `clamp` enforcement inside the tool handlers at [`oifs_mcp.rs#L318-L325`](repo://src/bin/oifs_mcp.rs#L318-L325) and [`oifs_mcp.rs#L487-L493`](repo://src/bin/oifs_mcp.rs#L487-L493). Agents can explicitly request larger slices up to the hard caps by passing `offset`/`max_bytes` or `offset`/`limit`.

## Server capabilities and initialization

The server implements [`ServerHandler`](repo://src/bin/oifs_mcp.rs#L370-L386) to announce capabilities during the MCP handshake:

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

**The server does not expose MCP resources** (resource URIs, templates, or `resources/list`/`resources/read` handlers). All filesystem access is mediated exclusively through the registered tools (verified by full source scan at [`oifs_mcp.rs#L1-L421`](repo://src/bin/oifs_mcp.rs#L1-L421) and the `ServerHandler` impl at [`oifs_mcp.rs#L370-L386`](repo://src/bin/oifs_mcp.rs#L370-L386)).

## Transport

The server communicates exclusively over **stdio transport** (`rmcp::transport::stdio()` at [`oifs_mcp.rs#L442`](repo://src/bin/oifs_mcp.rs#L442)). There is no TCP transport option in the MCP server binary. The stdio transport pairs one stdin/stdout with one server process, making the MCP connection inherently sequential from a single agent's perspective.

## Single-image sandbox model and path resolution

The sandbox model is deliberately simple:

1. **One image per server process**: The CLI accepts a single image path (default: `agent_memory.img`). All tools operate exclusively within this image.
2. **Path resolution is always relative to the image root**: Paths like `"notes/todo.txt"` or `"."` are resolved by `DiskManager::resolve_path` ([`disk.rs#L6704`](repo://src/disk.rs#L6704)) starting from the root inode (inode 1). There is no concept of "current working directory" — every path is absolute within the sandbox.
3. **Parent directories must exist**: `write_file`, `mkdir`, and `append_file` use `resolve_parent` ([`disk.rs#L6840`](repo://src/disk.rs#L6840)) to locate the parent directory inode, then create the child. They do **not** auto-create intermediate directories (no `mkdir -p` semantics). The agent must create the directory hierarchy first with `mkdir` calls.
4. **Encryption is image-scoped**: If `OIFS_PASSWORD` is set at startup, the entire image is encrypted with AES-256-XTS (or XChaCha20-Poly1305 via `--cipher`). The same password must be supplied on every subsequent launch to open the image. The MCP server itself has no key-management logic — it simply forwards the environment variable to `DiskManager`.

## Session management and DiskManager integration

The MCP server does **not** use `OifsSession` from [`session.rs`](repo://src/session.rs). Instead, it constructs `DiskManager` directly via `DiskManager::open_with_options_and_cipher` (which delegates to `open_read_only_with_storage_mode` for `--read-only` mounts) or `DiskManager::create_encrypted`, which operates in **Standalone mode** (direct `mmap` access, zero IPC overhead).

- The `OifsSession` abstraction in `session.rs` provides a process-wide registry and supports three modes (`Standalone`, `Local` UDS IPC, `Network` TCP). The MCP server bypasses this entirely and holds a `DiskManager` directly.
- This means there is **no cross-process session sharing** for the MCP server — each `oifs_mcp` process has its own independent `DiskManager` handle to the image file. If multiple agent hosts need shared access, the IPC/daemon path ([`src/ipc.rs`](repo://src/ipc.rs)) or FUSE mount ([`src/fuse.rs`](repo://src/fuse.rs)) should be used instead.

## Available MCP tools

The server registers **18 tools** via `rmcp`'s `#[tool_router]` macro, grouped into three categories. Every tool:

- Clones the `DiskManager` (cheap `Arc` clone of the inner lock)
- Executes the operation inside `tokio::task::spawn_blocking` (bridging async `rmcp` to sync mmap I/O)
- Returns a **JSON string** built with `serde_json` (never hand-rolled `format!`) to guarantee correct escaping

### Response convention

- **Success**: `{"ok": true, ...}` with tool-specific fields.
- **Failure**: `{"ok": false, "error": "..."}`.

### Read / Inspect tools (8 tools)

| Tool | Description | Key parameters |
|---|---|---|
| `read_file` | Read UTF-8 file contents with anti-token-drain pagination (default 256 KiB cap; pass `offset` and `max_bytes` up to 4 MiB for large files). | `path: string`, `offset?: number`, `max_bytes?: number` |
| `list_dir` | List files and directories as JSONL with anti-token-drain pagination (default 500 entries, max 5000 via `offset` and `limit`). Returns one JSON object per line plus an optional pagination metadata line. | `path: string`, `offset?: number`, `limit?: number` |
| `stat_path` | Inspect metadata of a file or directory (inode, kind, size, compressed size, timestamps, encryption flag, seekable-64k flag). | `path: string` |
| `status` | Show filesystem status: image path, byte size, read-only/auto-grow state, Zstd dictionaries, total/used/free blocks, and fragmentation ratio. | *(none)* |
| `verify_integrity` | Run online structural consistency check (fsck) on the OIFS image; reports orphan inodes, leaked/missing/cross-linked blocks, corrupted inodes. | *(none)* |
| `read_file` (internal helpers) | The tool handler at [`oifs_mcp.rs#L186-L212`](repo://src/bin/oifs_mcp.rs#L186-L212) handles UTF-8 decoding with graceful truncation reporting when the anti-token-drain cap is hit without explicit `offset`/`max_bytes`. | — |
| `list_dir` (internal helpers) | The paginated lister at [`oifs_mcp.rs#L73-L100`](repo://src/bin/oifs_mcp.rs#L73-L100) produces streaming JSONL output via `list_entries_paginated`. | — |

### Write / Atomic batch tools (7 tools)

| Tool | Description | Key parameters |
|---|---|---|
| `write_file` | Write (create or overwrite) a file inside the OIFS sandbox image with automatic compression (`CompressionMode::Auto`). Parent directories must already exist. | `path: string`, `content: string` |
| `append_file` | Append a line to a file (creates file if missing). Auto-adds trailing newline. Uses `CompressionMode::Never` for JSONL memory logs. Serialized via `append_lock` for clean line-by-line interleaving. | `path: string`, `content: string` |
| `mkdir` | Create a directory. Parent directories must exist (no `mkdir -p`). | `path: string` |
| `delete_file` | Delete a file from the OIFS sandbox image. | `path: string` |
| `truncate_file` | Truncate or extend a file to the specified size in bytes. | `path: string`, `size: number` |
| `rename_path` | Atomically rename or move a file or directory (POSIX overwrite semantics). | `old_path: string`, `new_path: string` |
| `write_batch` | Execute multiple `create_file`, `mkdir`, `delete`, and `rename` operations atomically via `WriteBatch` (single WAL transaction). Supports per-operation compression mode (`auto`, `never`, `always`, `seekable`). | `ops: array` of `{op, path, content?, compression?}` |

### Capacity / Dict tools (3 tools)

| Tool | Description | Key parameters |
|---|---|---|
| `resize_image` | Online grow or resize the OIFS container image to `size_bytes` (supports in-place and inode-preserving cross-boundary relayout). Optional `grow_only` flag. | `size_bytes: number`, `grow_only?: boolean` |
| `vacuum_image` | Reclaim trailing free blocks and compact sparse space in the container image. Configurable headroom, floor size, and relayout permission. | `min_headroom_bytes?: number`, `headroom_percent?: number`, `min_image_bytes?: number`, `allow_relayout?: boolean` |
| `configure_auto_grow` | Configure dynamic Auto-Grow policy on the OIFS container (rejected on read-only mounts). | `enabled: boolean`, `growth_factor?: number`, `min_increment_bytes?: number`, `max_size_bytes?: number`, `allow_relayout?: boolean` |

### Zstd Dictionary tools (3 tools)

| Tool | Description | Key parameters |
|---|---|---|
| `train_zstd_dict` | Train a custom Zstd dictionary from sample files inside a directory in the OIFS image, optionally save it inside the image, and register/activate it. | `dir_path: string`, `save_path?: string`, `max_dict_bytes?: number`, `max_samples?: number`, `activate?: boolean` |
| `load_zstd_dict` | Load and register a trained Zstd dictionary stored inside the OIFS image. | `path: string`, `activate?: boolean` |
| `set_default_zstd_dict` | Set or clear (omit/null) the active default Zstd compression dictionary ID on this mount. | `dict_id?: number` |

## MCP tool invocation flow

The complete invocation flow from JSON-RPC request to JSON response:

```mermaid
sequenceDiagram
    participant Agent as AI Agent Host
    participant Transport as stdio (JSON-RPC 2.0)
    participant Handler as rmcp ServerHandler
    participant Router as ToolRouter (JsonSchema validation)
    participant Server as OifsMcpServer
    participant Blocking as tokio::task::spawn_blocking
    participant DM as DiskManager (sync mmap I/O)
    Agent->>Transport: tools/call {name, arguments}
    Transport->>Handler: decode & dispatch
    Handler->>Router: validate arguments against tool schema
    Router->>Server: call tool handler method
    Server->>Blocking: spawn_blocking(move || dm.sync_op())
    Blocking->>DM: execute synchronous mmap I/O
    DM-->>Blocking: Result<T, E>
    Blocking-->>Server: Result<String>
    Server->>Router: return JSON string (serde_json)
    Router->>Handler: wrap in CallToolResult
    Handler->>Transport: encode JSON-RPC response
    Transport->>Agent: {jsonrpc, id, result: {ok, ...}}
```

Code references:
- JSON-RPC over stdio entry: [`oifs_mcp.rs#L442`](repo://src/bin/oifs_mcp.rs#L442)
- ServerHandler dispatch: [`oifs_mcp.rs#L370-L386`](repo://src/bin/oifs_mcp.rs#L370-L386)
- ToolRouter via `#[tool_router]` macro: [`oifs_mcp.rs#L146`](repo://src/bin/oifs_mcp.rs#L146)
- Tool handlers (e.g., `write_file`, `read_file`, `append_file`): [`oifs_mcp.rs#L146-L348`](repo://src/bin/oifs_mcp.rs#L146-L348)
- `spawn_blocking` bridge: every handler at [`oifs_mcp.rs#L154`](repo://src/bin/oifs_mcp.rs#L154), [`oifs_mcp.rs#L186`](repo://src/bin/oifs_mcp.rs#L186), [`oifs_mcp.rs#L305`](repo://src/bin/oifs_mcp.rs#L305), etc.
- `DiskManager` synchronous operations: [`disk.rs`](repo://src/disk.rs)
- `serde_json` response construction: [`oifs_mcp.rs#L350-L362`](repo://src/bin/oifs_mcp.rs#L350-L362)

## CoW baton relay: `oifs clone` for O(1) fork

The `oifs` CLI (distinct from `oifs_mcp`) provides a `clone` subcommand at [`oifs.rs#L351`](repo://src/bin/oifs.rs#L351) and [`oifs.rs#L765`](repo://src/bin/oifs.rs#L765) that forks an entire `.img` file using the host OS's fastest copy-on-write primitive:

- **macOS (APFS)**: `clonefile(2)` — O(1) instant CoW fork, 0 extra space.
- **Linux (Btrfs / XFS / bcachefs / Lustre Lreflink)**: `ioctl(FICLONE)` — O(1) CoW clone.
- **Fallback**: standard byte copy.

The destination path must not already exist. The operation is exposed via `DiskManager::clone_image` ([`disk/transfer.rs#L999`](repo://src/disk/transfer.rs#L999)) and returns a `CloneMethod` enum indicating which primitive succeeded.

### Baton relay workflow for concurrent verifiers

1. **Agent A** runs `oifs_mcp` on `project.img` (read-write) and performs work.
2. **Verifier B** needs a consistent snapshot to run `verify_integrity` or audit without blocking Agent A.
3. Run `oifs clone project.img project-verifier.img` — creates an O(1) CoW clone.
4. Launch a **second** `oifs_mcp` process on the clone with `--read-only`:
   ```bash
   oifs_mcp --read-only project-verifier.img
   ```
5. The `--read-only` flag invokes `DiskManager::open_read_only_with_storage_mode` ([`disk.rs#L1513`](repo://src/disk.rs#L1513)), which acquires a shared `F_RDLCK` lock — allowing multiple concurrent verifiers on the same clone while preventing writers.
6. Verifier B calls `verify_integrity` or reads files via `read_file`/`list_dir` without interfering with Agent A's write path on the original image.
7. When done, Verifier B exits; the clone file can be discarded or retained for audit trails.

This pattern enables **non-blocking verification, auditing, or checkpointing** while the primary agent continues writing.

## Multi-client setup

### Claude Desktop / Cursor (mcp.json)

Both IDEs support an `mcp.json` (or `claude_desktop_config.json`) file to declare MCP servers:

```json
{
  "mcpServers": {
    "oifs-sandbox": {
      "command": "oifs_mcp",
      "args": ["/absolute/path/to/agent_workspace.img", "--size", "64"],
      "env": {
        "OIFS_PASSWORD": "optional-vault-password"
      }
    }
  }
}
```

- **`command`**: Path to the `oifs_mcp` binary (must be on `PATH` or use absolute path).
- **`args`**: Positional arguments passed to the server. The first argument is the image path; `--size <MB>` sets initial size when creating a new image.
- **`env`**: Environment variables for the child process. Use `OIFS_PASSWORD` to enable encryption. Omit for an unencrypted image.

**Claude Desktop**: Config at `~/Library/Application Support/Claude/claude_desktop_config.json` (macOS) or `%APPDATA%\Claude\claude_desktop_config.json` (Windows).

**Cursor**: Config at `~/.cursor/mcp.json` (macOS/Linux) or `%USERPROFILE%\.cursor\mcp.json` (Windows).

Restart the IDE after editing. The server appears in the MCP servers list.

### Direct JSON-RPC testing

```bash
echo '{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2024-11-05","capabilities":{},"clientInfo":{"name":"test","version":"1"}}}' | ./target/release/oifs_mcp --size 10 test.img
```

### CLI options reference

```bash
Usage: oifs_mcp [OPTIONS] [IMAGE_PATH]

Options:
  --size <MB>          Initial size when creating a new image (default: 10 MB)
  --journal            Enable metadata WAL journaling when creating a new image
  --no-mmap            Use pure positional pread/pwrite I/O (zero mmap)
  --read-only          Open existing image in strict read-only mode (F_RDLCK)
  --auto-grow[=MAX_MB] Enable transparent auto-grow on capacity exhaustion (optional cap in MB)
  --dict <PATH>        Load a trained Zstd dictionary file from host at startup
  --cipher <NAME>      Encryption cipher for new encrypted images: aes256-gcm (default) or xchacha20-poly1305
  -h, --help           Show this help

Environment:
  OIFS_PASSWORD        If set, opens (or creates) the image as encrypted.
                       Required to open an existing encrypted image.
```

### Startup behavior (from source)

At [`oifs_mcp.rs#L401-L407`](repo://src/bin/oifs_mcp.rs#L401-L407) and [`oifs_mcp.rs#L45-L61`](repo://src/bin/oifs_mcp.rs#L45-L61):

1. Parse CLI arguments and `OIFS_PASSWORD` env var.
2. Compute `size_bytes = size_mb * 1024 * 1024` with **checked arithmetic** (`checked_mul`) to prevent silent overflow.
3. Log to stderr: `[oifs-mcp] image=... size=...MB encrypted=... cipher=... journal=... read_only=... auto_grow=...`.
4. If `--read-only`: call `DiskManager::open_read_only_with_storage_mode`.
5. Else if image missing and `OIFS_PASSWORD` set: call `DiskManager::create_encrypted` (via `open_with_options_and_cipher` which creates encrypted when password present and file missing).
6. Else: call `DiskManager::open_with_options_and_cipher` (auto-creates plain image if missing).
7. If `--auto-grow` enabled: `dm.set_auto_grow(cfg)`.
8. If `--dict` provided: load dictionary and `dm.register_zstd_dict` (read-only) or `dm.register_and_use_zstd_dict` (read-write).
9. Start `rmcp::transport::stdio()` event loop.

## Concurrency model

- **Single-threaded from agent perspective**: MCP over stdio is inherently sequential — an LLM emits one tool call, waits for the result, then emits the next.
- **No cross-host fan-out**: The stdio transport pairs one stdin/stdout with one server process. Concurrent access from multiple agent hosts would require separate `oifs_mcp` processes (each with its own image or using the CoW clone pattern).
- **Internal parallelism**: `DiskManager` uses internal `RwLock` sharding for metadata and per-inode locks for data, allowing the `spawn_blocking` tasks to parallelize across independent inodes.
- **Append serialization**: The `append_lock` (`Arc<std::sync::Mutex<()>>`) at [`oifs_mcp.rs#L42`](repo://src/bin/oifs_mcp.rs#L42) and [`oifs_mcp.rs#L305-L348`](repo://src/bin/oifs_mcp.rs#L305-L348) serializes concurrent `append_file` calls so multiple agents appending to the same log file interleave cleanly line-by-line.

## Clean-exit sovereignty

The `oifs_mcp` binary is designed for **zero-surveillance, vendor-free operation**:

- **Zero outbound network**: The stdio transport only communicates with the parent process that spawned it. No telemetry, no metrics endpoints, no phone-home.
- **Zero telemetry**: No crash reporting, no usage analytics, no background threads phoning home.
- **Apache-2.0 licensed**: Fully permissive, vendor-neutral license.
- **Clean export paths**: The same `.img` file can be mounted via:
  - **FUSE** (`oifs mount` at [`oifs.rs#L1935`](repo://src/bin/oifs.rs#L1935)) — pure-Rust FUSE ABI v7.28, Linux/macOS.
  - **NFSv3** (loopback TCP server) — for Kubernetes sidecar or network file access.
  - **CLI tools** (`oifs get/put/ls/cat`) — direct `DiskManager` access.
  - **C/C++ FFI** (`src/ffi.rs`) — embeddable in other runtimes.

This ensures the agent's memory sandbox remains **portable, auditable, and free of external dependencies**.

## Path semantics summary

- All paths are **relative to the image root** (inode 1). No working-directory concept.
- `write_file`, `mkdir`, `append_file` use `resolve_parent` → parent must exist (no `mkdir -p`).
- `read_file`, `list_dir`, `stat_path`, `delete_file`, `truncate_file`, `rename_path` use `resolve_path`.
- Path components are raw directory entry names (no URL encoding).

## Related pages

- [Architecture Overview](../architecture/overview.md)
- [Concurrency and Session Management](../architecture/concurrency_and_session.md)
- [MCP Integration Guide](../integrations/mcp_integration.md)
- [MCP Workflow](../workflows/mcp_workflow.md)
- [Encrypted Workflows](../workflows/encrypted_workflows.md)
