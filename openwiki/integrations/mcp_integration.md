---
type: integration guide
title: MCP Integration Guide
description: Guide to integrating AI agents and IDEs with OIFS via the Model Context Protocol server. Covers stdio transport, the 18-tool surface, resources, read-only and encrypted sandboxes, anti-token-drain pagination, and client configuration.
tags: [mcp, integration, ai-agents, ide, filesystem, sandbox]
verified:
  - by: openwiki/0.9.0
    at: 2026-12-26T14:30:39.595Z
sources:
  - id: openwiki-source-651d1fb6c9e49916a916ab51
    resource: repo://Cargo.toml
  - id: openwiki-source-23775c3de52f3ab95a13cb8b
    resource: repo://README.md
  - id: openwiki-source-1d8ff572dc201d9ae2619645
    resource: repo://src/bin/oifs_mcp.rs
  - id: openwiki-source-f9183fa58bb2f10bacc5bd4c
    resource: repo://src/disk.rs
  - id: openwiki-source-88657ea41344918d5e874716
    resource: repo://src/encryption.rs
  - id: openwiki-source-ff3c4fb65b984fb93a3255ec
    resource: repo://src/superblock.rs
  - id: openwiki-source-b0f9117e3c34930435de9b17
    resource: repo://tests/mcp_server_test.rs
generated: { by: "openwiki/0.9.0", at: "2026-12-26T14:30:39.595Z" }
---

# MCP Integration Guide

This guide explains how to integrate AI agents and IDEs with the OIFS filesystem using the Model Context Protocol (MCP) server. The MCP server exposes OIFS as a set of tools — plus read-only resources — that AI agents can use to read, write, and manage files within a sandboxed disk image.

## Running the MCP Server

The MCP server is provided as a standalone binary: `oifs_mcp`. It is **not built by default**; enable the opt-in `mcp` Cargo feature (`rmcp`, `tokio`, `schemars` dependencies) and build it:

```bash
cargo build --release --features mcp --bin oifs_mcp
```

### Basic Usage

```bash
oifs_mcp [IMAGE_PATH] [OPTIONS]
# or during development:
cargo run --features mcp --bin oifs_mcp -- [IMAGE_PATH] [OPTIONS]
```

If `IMAGE_PATH` is omitted, the server defaults to `agent_memory.img` in the current directory with an initial size of 10 MB (`DEFAULT_IMAGE`, `DEFAULT_SIZE_MB`).

### Options

| Flag | Description |
|------|-------------|
| `--size <MB>` | Set the initial size of the disk image when creating a new image (default: 10 MB). Parsed with checked arithmetic to prevent silent overflow. |
| `--journal` | Enable metadata WAL journaling when creating a new image. |
| `--no-mmap` | Use pure positional `pread`/`pwrite` I/O (`StorageMode::FileIo`, zero mmap) instead of memory-mapped I/O. |
| `--read-only` | Open the existing image in strict read-only mode (`F_RDLCK` shared lock + `PROT_READ` mapping); mutating tools return `{"ok":false,...}`. Incompatible with `--auto-grow` (rejected at CLI validation). |
| `--auto-grow[=MAX_MB]` | Enable transparent auto-grow on capacity exhaustion, with an optional operator cap in MB. When set, the cap is also the operator quota ceiling for `resize_image` / `configure_auto_grow`. |
| `--dict <PATH>` | Load a trained Zstd dictionary file from the host at startup; registers and activates it. Rejected if the file exceeds `MAX_ZSTD_DICT_BYTES`. |
| `--cipher <NAME>` | Encryption cipher for new encrypted images: `aes256-gcm` (default) or `xchacha20-poly1305`. |
| `--print-schema` | Print the deterministic MCP tools & resources JSON schema to stdout and exit (no server started). |
| `-h, --help` | Show the help message. |

### Environment Variables

- `OIFS_PASSWORD`: If set, the disk image is opened (or created) as encrypted using this password. Required to open an existing encrypted image.

### Example

```bash
# Run with default image (agent_memory.img) and size (10 MB)
./target/release/oifs_mcp

# Run with custom image, size, journaling, and an auto-grow cap
./target/release/oifs_mcp --size 64 --journal --auto-grow=512 my_agent.img

# Run with encryption (requires OIFS_PASSWORD set)
OIFS_PASSWORD="secret" ./target/release/oifs_mcp encrypted.img

# Read-only inspector attached to an existing image
./target/release/oifs_mcp --read-only shared_state.img

# Dump the machine-readable tool/resource schema
./target/release/oifs_mcp --print-schema
```

The server communicates via stdio (standard input/output) and expects JSON-RPC 2.0 messages, making it compatible with any MCP client. Its `--print-schema` manifest advertises MCP protocol versions `2025-06-18`, `2025-03-26`, and `2024-11-05`, and the server is strictly **local-only**: zero sockets, zero outbound network requests, zero telemetry.

### Startup Behavior

1. **Image creation/open**: The CLI accepts exactly one positional image argument. `OifsMcpConfig` is constructed from the parsed flags; `OifsMcpServer::new` then opens the image with `DiskManager::open_with_options_and_cipher` (auto-creates a plain image when missing, or an encrypted one when `OIFS_PASSWORD` is set), or `DiskManager::open_read_only_with_storage_mode` when `--read-only` is passed. The `--read-only` + `--auto-grow` combination is rejected before any I/O happens.
2. **Size handling**: The `--size` value (megabytes) is converted to bytes via two checked multiplications by 1024 — a huge `--size` fails loudly instead of wrapping around into a tiny image.
3. **Dictionary loading**: `--dict` reads at most `MAX_ZSTD_DICT_BYTES + 1` bytes and refuses oversized dictionaries before they can be used.
4. **Quota ceiling**: `max_image_bytes` is derived from the `--auto-grow=MAX_MB` cap when present, otherwise from the hard default `HARD_MCP_MAX_IMAGE_BYTES` (16 GiB); it is never lower than the image's current size.
5. **Single image per process**: All tools operate exclusively inside that one image — this is the sandbox boundary for the entire process.
6. **Logging**: On startup the server logs to **stderr**: `[oifs-mcp] image=agent_memory.img size=10MB encrypted=false cipher=aes256-gcm journal=false read_only=false auto_grow=false`.

### MCP Protocol Handshake

When an MCP client spawns the server, the following sequence occurs over stdio:

```mermaid
sequenceDiagram
    participant C as MCP Client
    participant S as oifs_mcp ServerHandler
    C->>S: initialize (protocolVersion, clientInfo)
    S-->>C: ServerInfo with tools + resources capabilities
    C->>S: notifications/initialized
    C->>S: tools/list
    S-->>C: 18 tools with inputSchema and ToolAnnotations
    C->>S: tools/call (or resources/read)
    S-->>C: JSON tool result / resource contents
```

*The stdio MCP handshake and request lifecycle of `oifs_mcp`.*

1. Client sends `initialize` request with protocol version and client info
2. Client sends `notifications/initialized` notification
3. Client calls `tools/list` to discover available tools (and may call `resources/list`, `resources/templates/list`)
4. Subsequent `tools/call` invocations perform file operations; `resources/read` fetches read-only URIs

The server implements the MCP `ServerHandler` interface and advertises both **tool** and **resource** capabilities during initialization. Its `ServerInfo.instructions` identifies itself as the "OIFS Memory Sandbox" — a local-only, zero-telemetry sandboxed inode filesystem for AI agent memory — and enumerates its read-only resources, encryption options, and pagination defaults.

## Sandbox Isolation Model

Each `oifs_mcp` server instance operates on **exactly one disk image**. This creates a strong isolation boundary:

- **One image per server process** — All file operations are confined to the single `.img` file specified at startup.
- **No cross-image access** — An agent connected to one MCP server cannot access files in another agent's image.
- **Persistent state** — The disk image persists on disk. Reusing the same image path across sessions preserves agent memory.
- **Encryption per image** — When `OIFS_PASSWORD` is set, the image is opened/created as encrypted with the selected cipher (`--cipher aes256-gcm` default; `xchacha20-poly1305` legacy). The same password must be supplied on every subsequent launch.
- **Operator capacity ceiling** — `resize_image` and `configure_auto_grow` are validated against `max_image_bytes`, so an agent cannot grow its own sandbox past the operator's cap.

This model maps naturally to "one sandbox per agent session" or "one sandbox per project."

### Session Isolation for Multi-Tenant Use

The underlying `OifsSession` abstraction (in `src/session.rs`) provides three session modes that affect how multiple processes share an image:

| Mode | Transport | Use Case |
|------|-----------|----------|
| **Standalone** | Direct `mmap` — zero sockets, zero background threads | Single-process use (default for MCP server) |
| **Local IPC** | Unix Domain Socket in `/tmp` | Multi-process on the same machine |
| **Network** | TCP + rendezvous file (`.img.master`) | NFS/Lustre/shared storage, multi-node clusters |

The MCP server operates in **Standalone mode** — it holds a `DiskManager` directly (not the `OifsSession` wrapper) with no IPC. Each MCP server process gets its own independent `DiskManager` handle; nothing in the MCP server coordinates two writable processes on the same image. For multi-tenant scenarios where multiple agents need isolated sandboxes, run separate `oifs_mcp` processes with different image paths. For **shared, concurrent read-only inspection**, attach additional `oifs_mcp --read-only` processes to the same image — each acquires a shared `fcntl(F_RDLCK)` lock, so several verifier agents can inspect one image without mutation. For a **CoW handoff**, fork a workspace in O(1) with `oifs clone agent_a.img agent_b.img` (zero extra disk space until write divergence) and point the next agent's server at the clone.

**Authentication** for encrypted images is handled entirely via the `OIFS_PASSWORD` environment variable. The MCP server forwards this to `DiskManager`; it has no independent key-management logic. In IPC/Network modes, the Master process holds the encryption credentials and Proxies authenticate via a session secret or the password.

## Connecting from IDEs and AI Agents

The MCP server uses the **stdio transport** with **JSON-RPC 2.0**. Any MCP-compatible client can spawn the binary and communicate over stdin/stdout.

### Client Configuration

**Claude Code** registers the server directly:

```bash
claude mcp add oifs-sandbox -- oifs_mcp /path/to/agent_workspace.img --size 64 --journal --auto-grow=512
```

**Claude Desktop / Cursor / Codex / Gemini CLI** use an `mcp.json` (or `claude_desktop_config.json`) file to declare MCP servers. Add an entry for `oifs_mcp`:

```json
{
  "mcpServers": {
    "oifs-sandbox": {
      "command": "oifs_mcp",
      "args": ["/absolute/path/to/agent_workspace.img", "--size", "64", "--journal", "--auto-grow=512"],
      "env": {
        "OIFS_PASSWORD": "optional-vault-password"
      }
    }
  }
}
```

- **`command`**: Path to the `oifs_mcp` binary (must be on `PATH` or use absolute path).
- **`args`**: Arguments passed to the server. The first positional argument is the image path; `--size <MB>` sets initial size when creating a new image; other flags (`--journal`, `--auto-grow=MAX_MB`, `--read-only`, `--dict`, `--cipher`) are forwarded as shown above.
- **`env`**: Environment variables for the child process. Use `OIFS_PASSWORD` to enable encryption. Omit for an unencrypted image.

**Claude Desktop**: Place the config at `~/Library/Application Support/Claude/claude_desktop_config.json` (macOS) or `%APPDATA%\Claude\claude_desktop_config.json` (Windows).

**Cursor**: Place the config at `~/.cursor/mcp.json` (macOS/Linux) or `%USERPROFILE%\.cursor\mcp.json` (Windows).

Restart the IDE after editing the config file. The server will appear in the MCP servers list.

### Direct JSON-RPC Testing

You can test the server manually by piping JSON-RPC requests to its stdin:

```bash
echo '{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2024-11-05","capabilities":{},"clientInfo":{"name":"test","version":"1"}}}' | ./target/release/oifs_mcp --size 10 test.img
```

For a full tool/resource inventory without spawning a server, run `oifs_mcp --print-schema`. The output is deterministic (tools sorted by name) and is verified in CI to stay in sync with the checked-in `docs/mcp-tools.schema.json`.

## Available MCP Tools

The server registers **eighteen tools** via `rmcp`'s `#[tool_router]` macro. Every tool:

- Clones the `DiskManager`
- Executes the operation inside `tokio::task::spawn_blocking` (bridging async `rmcp` to sync mmap/pread I/O)
- Returns a **JSON string** built with `serde_json` (never hand-rolled `format!`) to guarantee correct escaping
- Carries explicit MCP **ToolAnnotations** (`readOnlyHint`, `destructiveHint`, `idempotentHint`, and always `openWorldHint: false`)

### Response Convention

- **Success**: `{"ok": true, ...}` with tool-specific fields.
- **Failure**: `{"ok": false, "error": "..."}`.
- **Exceptions**: `read_file` returns raw UTF-8 text (with a synthetic truncation footer when the default cap kicks in), and `list_dir` returns JSON Lines (JSONL) — one JSON object per line.

### Tool Reference

| Tool | Description | Parameters |
|------|-------------|------------|
| `write_file` | Create or overwrite a file. Parent directories must already exist. | `path`, `content` |
| `read_file` | Read UTF-8 file content with anti-token-drain pagination. | `path`, `offset?`, `max_bytes?` |
| `list_dir` | List entries at a path as JSONL with anti-token-drain pagination. | `path`, `offset?`, `limit?` |
| `mkdir` | Create a directory. Parent directories must exist (no `mkdir -p`). | `path` |
| `delete_file` | Delete a file. | `path` |
| `truncate_file` | Truncate or extend a file to a specific byte size. | `path`, `size` (bytes) |
| `append_file` | Append a line to a file (creates file if missing). Auto-adds trailing newline. Ideal for **JSONL memory logs**. | `path`, `content` |
| `status` | Container status: image path, byte size, quota ceiling, read-only/auto-grow state, encryption/Keyslot summary (no secret material), Zstd dictionaries, total/used/free blocks, fragmentation ratio, runtime metrics. | *(none)* |
| `rename_path` | Atomically rename or move a file or directory (POSIX overwrite semantics). | `old_path`, `new_path` |
| `stat_path` | Inspect metadata of a file or directory: inode, kind, size, compressed size, timestamps, encrypted flag, seekable flag, xattrs. | `path` |
| `write_batch` | Atomically execute multiple `create_file`/`mkdir`/`delete`/`rename` operations via `WriteBatch`; commits as chunked WAL transactions or rolls back entirely. `create_file` takes an optional `compression` mode (`"auto"`, `"never"`, `"always"`, `"seekable"`). | `ops` |
| `resize_image` | Online grow/resize the container to `size_bytes` (in-place or inode-preserving atomic relayout); enforces the operator quota. | `size_bytes`, `grow_only?` |
| `vacuum_image` | Reclaim trailing free blocks and compact sparse space, with configurable headroom floors. | `min_headroom_bytes?`, `headroom_percent?`, `min_image_bytes?`, `allow_relayout?` |
| `configure_auto_grow` | Enable/disable transparent auto-grow policy; validated against the operator ceiling (cannot request unlimited or above-cap growth). | `enabled`, `growth_factor?`, `min_increment_bytes?`, `max_size_bytes?`, `allow_relayout?` |
| `train_zstd_dict` | Train a Zstd dictionary from sample files inside a sandbox directory, optionally persist it in the image, and register/activate it. | `dir_path`, `save_path?`, `max_dict_bytes?`, `max_samples?`, `activate?` |
| `load_zstd_dict` | Load and register a trained dictionary stored inside the image; optional activation. | `path`, `activate?` |
| `set_default_zstd_dict` | Set or clear (null/omitted) the active default Zstd compression dictionary ID. | `dict_id?` |
| `verify_integrity` | Online structural consistency check (fsck): orphan inodes, leaked/missing/cross-linked blocks, corrupted inodes. | *(none)* |

### Anti-Token-Drain Pagination

Two tools enforce bounded responses so a huge file or directory cannot flood an LLM's context window:

| Bound | Default | Hard cap |
|-------|---------|----------|
| `read_file` per call | 256 KiB (`DEFAULT_MCP_READ_MAX_BYTES`) | 4 MiB (`HARD_MCP_READ_MAX_BYTES`) |
| `list_dir` per call | 500 entries (`DEFAULT_MCP_LIST_LIMIT`) | 5,000 entries (`HARD_MCP_LIST_LIMIT`) |

- `read_file` clamps the requested `max_bytes` to `[1, 4 MiB]`. When the default cap truncates a larger file (and the caller did not pass an explicit `offset`/`max_bytes` slice), the response is trimmed at a valid UTF-8 codepoint boundary and ends with a synthetic footer: `[oifs_mcp: truncated at N of M bytes to protect context budget; call read_file with offset=K to continue]`. Explicit slices return the exact bytes requested with no footer. An `offset` at or beyond EOF returns an empty string.
- `list_dir` clamps `limit` to `[1, 5000]` and returns one page of entries. When a page was requested (non-zero `offset` or more entries remain), a final JSONL footer line carries `has_more`, `offset`, `returned`, `total_entries`, and `next_offset` for the next call. An empty directory returns `{"entries":0}`.

### Path Semantics

- All paths are **relative to the image root inode** (`superblock.root_inode`, inode 0 in current images); there is no working-directory concept. Empty components and `"."` are skipped, and `".."` is rejected as path traversal.
- Paths like `"notes/todo.txt"` or `"."` are resolved by `DiskManager::resolve_path` starting from root.
- `write_file`, `mkdir`, `append_file`, `rename_path`, and the `write_batch` operations use `resolve_parent` to locate the parent directory inode, then create/modify the child. They **do not** auto-create intermediate directories — the agent must call `mkdir` for each level first.
- Path components are not URL-encoded; they are used as raw directory entry names and validated as filenames.

### `list_dir` JSONL Output

`list_dir` returns **one JSON object per line** (not a JSON array):

```json
{"name":"notes","kind":"dir","size":0}
{"name":"logs","kind":"dir","size":0}
{"name":"hello.txt","kind":"file","size":13}
```

This streaming-friendly format lets an agent process large directories incrementally.

## Resources

The server implements `resources/list`, `resources/templates/list`, and `resources/read`, advertising three read-only resource URIs alongside the tools:

| URI | Kind | Contents |
|-----|------|----------|
| `oifs://status` | static resource | Live container status (same JSON as the `status` tool: capacity, quota, encryption/Keyslot summary, Zstd dicts, fragmentation, metrics), served as `application/json`. |
| `oifs://integrity` | static resource | Online structural fsck report (orphans, leaked/missing/cross-linked blocks, corrupted inodes), served as `application/json`. |
| `oifs://file/{path}` | resource template | Read a UTF-8 file inside the sandbox, served as `text/plain`. Uses the same bounded reader as `read_file` — the default 256 KiB anti-token-drain cap applies. |

Reading an unknown URI (or a missing file) returns a JSON-RPC `resource_not_found` error. Resource reads are also offloaded via `spawn_blocking`. Agents that only need status or a file's text can use resources; all mutations still go through the tools.

## Tool Allowlists and Sandbox Directory Restrictions

The MCP server does **not** implement a configurable tool allowlist or directory-level permissions within the sandbox. The sandbox boundary is the **entire disk image**:

- All eighteen tools are always available when the server starts.
- There is no mechanism to disable specific tools per-client.
- There is no path-prefix restriction inside the image — any path under the image root is accessible.

To achieve finer-grained isolation, run **separate `oifs_mcp` processes** with **different image files** per agent/project. Each process provides a completely independent filesystem with its own tool namespace.

## Typical Agent Loop

A common memory pattern for an agent across a conversation:

```text
1. write_file  →  create/overwrite a structured note (e.g., "context/project_plan.md")
2. append_file →  stream JSONL observations to a log (e.g., "logs/memory.jsonl")
3. list_dir    →  browse the sandbox to discover what exists (JSONL output)
4. read_file   →  recall a specific note or log file
```

Because the `.img` file persists on disk, **the same image path reused in a later session restores all files**. The agent's memory survives process restarts, host restarts, and machine reboots.

### Example: JSONL Log with `append_file`

**Request:**
```json
{"jsonrpc":"2.0","id":10,"method":"tools/call","params":{"name":"append_file","arguments":{"path":"logs/memory.jsonl","content":"{\"event\":\"observation\",\"ts\":1720000000,\"data\":{\"key\":\"value\"}}"}}}
```

**Response (success):**
```json
{"ok":true,"inode":42,"total_bytes":1024}
```

Each call appends one line (the tool auto-adds `\n` if missing) and reports the file's new `total_bytes`. The resulting `logs/memory.jsonl` is valid JSONL — one complete JSON object per line — ready for streaming parsers. Encrypted images are unaffected: appends never inject NUL bytes and reported sizes are exact logical sizes.

### Example: Atomic Multi-Step Change with `write_batch`

**Request:**
```json
{"jsonrpc":"2.0","id":11,"method":"tools/call","params":{"name":"write_batch","arguments":{"ops":[
  {"op":"mkdir","path":"corpus"},
  {"op":"create_file","path":"corpus/rec_0.json","content":"{\"id\":0}","compression":"raw"},
  {"op":"rename","old_path":"corpus/rec_0.json","new_path":"corpus/final.json"}
]}}}
```

**Response (success):** `{"ok":true,"ops_executed":3,"wal_transactions":...,"created_inodes":...}`. If any operation fails (e.g., deleting a non-existent path), the whole batch rolls back and returns `{"ok":false,...}` — an agent never observes a half-applied plan.

## Encrypted Sandbox Workflow

1. **Set the password** in the host environment (or in the MCP client config `env` section):
   ```bash
   export OIFS_PASSWORD="strong-passphrase"
   ```
2. **Launch the server** (first run creates the encrypted image):
   ```bash
   ./target/release/oifs_mcp --size 50 agent_memory.img
   ```
   Startup log shows `encrypted=true`. Optionally select the cipher for new images with `--cipher xchacha20-poly1305` (the default is `aes256-gcm`).
3. **Reopen later** — the same `OIFS_PASSWORD` must be present in the environment, otherwise opening the encrypted image fails.

The encryption is **image-scoped**: the entire `.img` file (superblock, inode table, data blocks, directory entries, filenames) is encrypted with AEAD ciphers and Argon2id key derivation. The `status` tool and `oifs://status` resource report `encrypted`, `encryption_version`, `cipher`, `has_keyslots`, and `keyslot_count` — but never key material. Because compression happens before encryption, avoid sharing a single encrypted file or Zstd dictionary between untrusted inputs and secrets (see `SECURITY.md`).

## Concurrency Model

`OifsMcpServer` holds `DiskManager` directly (not behind a `TokioMutex` — each blocking task gets its own clone, and `DiskManager` uses internal `RwLock`/`Mutex` for synchronization). An additional `append_lock: Arc<std::sync::Mutex<()>>` serializes concurrent `append_file` calls so that multiple agents appending to the same log file interleave cleanly line-by-line: each append re-reads the file's current logical size under the lock and writes its payload after it.

### Why This Is Acceptable for Agent Workloads

- **MCP over stdio is inherently sequential** from a single agent's perspective: an LLM emits one tool call, waits for the result, then emits the next.
- **No fan-out from a single host** — the stdio transport pairs one stdin/stdout with one server process. Concurrent access would only occur if multiple agent hosts connected to the same process, which the transport prevents by design.
- **Throughput implication**: The async–sync bridge adds negligible latency (microseconds) per tool call. For workloads requiring true parallelism (e.g., batch indexing, multi-agent coordination), the IPC/daemon path (`src/ipc.rs`) provides a multi-threaded alternative with a dedicated master process.

## Read-Only Inspector Pattern

`--read-only` turns the server into a strictly non-mutating inspector:

- The image is opened with `O_RDONLY` and a shared `fcntl(F_RDLCK)` advisory lock plus `PROT_READ` mapping, so multiple verifier agents can attach to the same image concurrently without interfering with each other.
- Mutating tools (`write_file`, `mkdir`, `delete_file`, `truncate_file`, `append_file`, `rename_path`, `write_batch`, `resize_image`, `vacuum_image`, `configure_auto_grow`, `train_zstd_dict`, `set_default_zstd_dict`) return `{"ok":false,...}` errors such as `ReadOnly`.
- Read/inspect tools (`read_file`, `list_dir`, `stat_path`, `status`, `verify_integrity`) continue to work; `load_zstd_dict` with `activate=false` also succeeds so decoding still works.
- `--read-only` combined with `--auto-grow` is rejected at CLI validation before any I/O.

This is the recommended way to attach auditor or verifier agents to a live workspace.

## Related Pages

- [MCP Server Architecture](../architecture/mcp_server.md) — internal structure, `rmcp` integration, tool registration, resource handlers.
- [MCP Workflow](../workflows/mcp_workflow.md) — detailed tool usage patterns and examples.
- [Quickstart](../quickstart.md) — building and running the MCP server.
- [Encrypted Workflows](../workflows/encrypted_workflows.md) — Argon2id parameters, key hierarchy, IPC authentication.
- [CLI Reference](../operations/cli_reference.md) — complete `oifs_mcp` flag and tool reference.
