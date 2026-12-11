---
type: "Reference"
title: "Quickstart"
description: "Entry point for developers and AI agents to quickly understand, build, and run OIFS. Routes readers through the wiki hierarchy. Must be refreshed to reflect current repository state, version, and navigation structure."
tags: ["quickstart", "cli", "build", "session-modes", "testing", "mcp"]
verified:
  - by: openwiki/0.9.0
    at: 2026-12-11T00:48:14.755Z
sources:
  - id: openwiki-source-651d1fb6c9e49916a916ab51
    resource: repo://Cargo.toml
generated: { by: "openwiki/0.9.0", at: "2026-12-11T00:48:14.755Z" }
---

# Quickstart

This guide gets you from zero to a working OIFS image in seconds, then points you to the authoritative reference for every domain.

**Canonical links:** [GitHub](https://github.com/ych/oifs) · [Online Documentation](https://ych.github.io/oifs/) · [DeepWiki](https://deepwiki.com/ych/oifs) · [llms.txt](https://github.com/ych/oifs/blob/main/llms.txt)

## Prerequisites

- Rust toolchain (Edition 2024, 1.85+): `rustup install stable`
- Linux for `io_uring` backend (optional feature)

## Build

```bash
# Default: builds CLI (oifs) + C shared library (liboifs.so/.dylib)
# MCP server (oifs_mcp) is NOT built by default; enable with --features mcp
cargo build --release

# Without optional features (smaller binary, works on older rustc)
cargo build --release --no-default-features

# With all optional features (io_uring backend, blosc2 C-library wrappers, MCP server)
cargo build --release --features io_uring,blosc2,mcp

# Build only the MCP server binary
cargo build --release --features mcp

# One-line install from GitHub Release (no git clone needed)
cargo install --git https://github.com/ych/oifs --tag 1.9.0

# Download prebuilt binaries (Linux x86_64/arm64 & macOS Intel/Apple Silicon)
# https://github.com/ych/oifs/releases
```

**Artifacts produced:**
| Binary | Path | Purpose |
|---|---|---|
| `oifs` | `target/release/oifs` | Main CLI for all filesystem operations |
| `liboifs.so` / `liboifs.dylib` | `target/release/` | C FFI shared library (`cdylib`) |
| `oifs_mcp` | `target/release/oifs_mcp` | Model Context Protocol server (requires `mcp` feature) |

## Session Modes — Choose One

Every command runs in one of three **session modes**. The mode determines how processes coordinate access to the same `.img` file.

| Mode | Flag | Transport | When to Use |
|---|---|---|---|
| **Standalone** | (default, no flag) | Direct `mmap` — zero sockets, zero background threads | Single-process use, maximum throughput, no concurrency needed |
| **Local IPC** | `--ipc` | Unix Domain Socket in `/tmp/oifs_<hash>.sock` | Multi-process on the same machine (containers, CI, parallel jobs) |
| **Network** | `--network` + `--bind ADDR` | TCP + rendezvous file `.img.master` in image directory | NFS/Lustre/shared storage, multi-node clusters, remote development |

**Selection rules:**
- **Standalone**: Default. Use for scripts, tests, and single-writer workloads.
- **Local (`--ipc`)**: First process becomes **Master** (holds `fcntl` lock on image, runs IPC server); subsequent processes become **Proxies** and forward operations over UDS. Transparent failover: if Master exits, a Proxy promotes itself.
- **Network (`--network` + `--bind`)**: Uses a `.img.master` rendezvous file containing the Master's TCP address and an auth token. Processes probe with ping/pong before connecting. Bind to `0.0.0.0:PORT` for multi-node; add `--allow-remote-ipc` only inside a tunnel (WireGuard/IPsec/SSH) — the IPC protocol is **not encrypted**.

```bash
# Standalone (default)
oifs -i disk.img ls

# Local multi-process
oifs -i disk.img --ipc put data.bin    # Process 1: becomes Master
oifs -i disk.img --ipc get data.bin    # Process 2: becomes Proxy

# Network mode (NFS/shared storage)
oifs -i /mnt/shared/disk.img --network --bind 127.0.0.1:8989 ls    # Master
oifs -i /mnt/shared/disk.img --network --bind 127.0.0.1:8989 put data.bin  # Proxy
```

<!-- openwiki: broken internal link [../architecture/concurrency_and_session.md] file "../architecture/concurrency_and_session.md" does not exist. Fix the href or restore the target, then delete this comment. -->
Details: [Concurrency & Session Model](../architecture/concurrency_and_session.md)

## Minimal Round-Trips

### 1. Plain Image (no encryption, no journal)

```bash
# Create 10 MiB image
oifs -i disk.img create --size 10

# Import a file
oifs -i disk.img put dataset.bin

# Export it back
oifs -i disk.img get dataset.bin extracted.bin

# Verify
diff dataset.bin extracted.bin
```

### 2. Encrypted Image

```bash
# Create with encryption (prompts twice for password confirmation)
oifs -i secret.img create --size 10 --encrypt

# Import (prompts for password, or use OIFS_PASSWORD env / --password flag)
oifs -i secret.img put dataset.bin

# Export
oifs -i secret.img get dataset.bin extracted.bin
```

**Password precedence** (highest → lowest):
1. `--password <pwd>` CLI flag
2. `--password-file <PATH>` (reads from file, trailing newline trimmed)
3. `--password-fd <FD>` (reads from inherited file descriptor)
4. `OIFS_PASSWORD` environment variable
5. Interactive masked prompt (disabled in `--json` mode)

<!-- openwiki: broken internal link [../workflows/encrypted_workflows.md] file "../workflows/encrypted_workflows.md" does not exist. Fix the href or restore the target, then delete this comment. -->
Details: [Encrypted Filesystem Workflows](../workflows/encrypted_workflows.md)

### 3. Journaled Image (Crash-Safe Metadata)

```bash
# Create with WAL journaling (reserves 33 blocks for circular ring buffer: 1 header + 128 KB ring)
oifs -i journal.img create --size 10 --journal

# Import / export work identically
oifs -i journal.img put dataset.bin
oifs -i journal.img get dataset.bin extracted.bin

# After power loss: mount replays WAL automatically — no fsck needed
```

<!-- openwiki: broken internal link [../architecture/journal.md] file "../architecture/journal.md" does not exist. Fix the href or restore the target, then delete this comment. -->
Details: [Metadata WAL / Journaling](../architecture/journal.md)

### 4. Encrypted + Journaled (Maximum Safety)

```bash
oifs -i safe.img create --size 10 --encrypt --journal
```

## Common Tasks — Command → Reference Map

| Task | Command | Reference |
|---|---|---|
<!-- openwiki: broken internal link [../operations/cli_reference.md#create] file "../operations/cli_reference.md" does not exist. Fix the href or restore the target, then delete this comment. -->
| **Create image** | `oifs -i disk.img create --size 10 [--encrypt] [--journal] [--cipher aes256-gcm\|xchacha20-poly1305]` | [CLI: create](../operations/cli_reference.md#create) |
<!-- openwiki: broken internal link [../operations/cli_reference.md#put] file "../operations/cli_reference.md" does not exist. Fix the href or restore the target, then delete this comment. -->
| **Import file** | `oifs -i disk.img put host.bin [dest.bin] [--compress\|--no-compress\|--chunked] [--filter auto\|delta\|shuffle\|both] [--typesize 4]` | [CLI: put](../operations/cli_reference.md#put) |
<!-- openwiki: broken internal link [../operations/cli_reference.md#get] file "../operations/cli_reference.md" does not exist. Fix the href or restore the target, then delete this comment. -->
| **Export file** | `oifs -i disk.img get name.bin [out.bin]` | [CLI: get](../operations/cli_reference.md#get) |
<!-- openwiki: broken internal link [../operations/cli_reference.md#append] file "../operations/cli_reference.md" does not exist. Fix the href or restore the target, then delete this comment. -->
| **Append text** | `oifs -i disk.img append log.txt "new line" [--no-newline]` | [CLI: append](../operations/cli_reference.md#append) |
<!-- openwiki: broken internal link [../operations/cli_reference.md#mkdir] file "../operations/cli_reference.md" does not exist. Fix the href or restore the target, then delete this comment. -->
| **Create directory** | `oifs -i disk.img mkdir dirname` | [CLI: mkdir](../operations/cli_reference.md#mkdir) |
<!-- openwiki: broken internal link [../operations/cli_reference.md#ls] file "../operations/cli_reference.md" does not exist. Fix the href or restore the target, then delete this comment. -->
| **List files** | `oifs -i disk.img ls [path] [-r/--recursive]` | [CLI: ls](../operations/cli_reference.md#ls) |
<!-- openwiki: broken internal link [../operations/cli_reference.md#rm] file "../operations/cli_reference.md" does not exist. Fix the href or restore the target, then delete this comment. -->
| **Delete** | `oifs -i disk.img rm path [-r/--recursive]` | [CLI: rm](../operations/cli_reference.md#rm) |
<!-- openwiki: broken internal link [../operations/cli_reference.md#analyze] file "../operations/cli_reference.md" does not exist. Fix the href or restore the target, then delete this comment. -->
| **Analyze fragmentation** | `oifs -i disk.img analyze` | [CLI: analyze](../operations/cli_reference.md#analyze) |
<!-- openwiki: broken internal link [../operations/cli_reference.md#defrag] file "../operations/cli_reference.md" does not exist. Fix the href or restore the target, then delete this comment. -->
| **Defragment** | `oifs -i disk.img defrag [--mode safe\|inplace]` | [CLI: defrag](../operations/cli_reference.md#defrag) |
<!-- openwiki: broken internal link [../operations/cli_reference.md#fsck] file "../operations/cli_reference.md" does not exist. Fix the href or restore the target, then delete this comment. -->
| **Integrity check (fsck)** | `oifs -i disk.img fsck [--json]` | [CLI: fsck](../operations/cli_reference.md#fsck) |
<!-- openwiki: broken internal link [../operations/cli_reference.md#migrate] file "../operations/cli_reference.md" does not exist. Fix the href or restore the target, then delete this comment. -->
| **Migrate legacy v1→v2/v3** | `oifs -i legacy.img migrate` | [CLI: migrate](../operations/cli_reference.md#migrate) |
<!-- openwiki: broken internal link [../operations/cli_reference.md#truncate] file "../operations/cli_reference.md" does not exist. Fix the href or restore the target, then delete this comment. -->
| **Truncate/extend file** | `oifs -i disk.img truncate path --size BYTES` | [CLI: truncate](../operations/cli_reference.md#truncate) |
<!-- openwiki: broken internal link [../operations/cli_reference.md#filter-analyze] file "../operations/cli_reference.md" does not exist. Fix the href or restore the target, then delete this comment. -->
| **Recommend compression filters** | `oifs filter-analyze dataset.bin` | [CLI: filter-analyze](../operations/cli_reference.md#filter-analyze) |
<!-- openwiki: broken internal link [../operations/cli_reference.md#mount] file "../operations/cli_reference.md" does not exist. Fix the href or restore the target, then delete this comment. -->
| **Mount via FUSE/NFS** | `oifs -i disk.img mount ./mnt [--backend auto\|fuse\|nfs] [--port PORT] [--foreground] [--allow-other]` | [CLI: mount](../operations/cli_reference.md#mount) |
<!-- openwiki: broken internal link [../operations/cli_reference.md#clone] file "../operations/cli_reference.md" does not exist. Fix the href or restore the target, then delete this comment. -->
| **Clone image (CoW)** | `oifs clone src.img dst.img` | [CLI: clone](../operations/cli_reference.md#clone) |
<!-- openwiki: broken internal link [../operations/cli_reference.md#transfer] file "../operations/cli_reference.md" does not exist. Fix the href or restore the target, then delete this comment. -->
| **Cross-image transfer** | `oifs -i src.img transfer --to dst.img path [--dest path] [--move] [--overwrite] [--offset BYTES] [--len BYTES] [--dst-offset BYTES] [--trim-mode keep\|punch-hole\|collapse]` | [CLI: transfer](../operations/cli_reference.md#transfer) |
<!-- openwiki: broken internal link [../operations/cli_reference.md#resize] file "../operations/cli_reference.md" does not exist. Fix the href or restore the target, then delete this comment. -->
| **Resize image** | `oifs -i disk.img resize --size 64 [--bytes BYTES]` | [CLI: resize](../operations/cli_reference.md#resize) |
<!-- openwiki: broken internal link [../operations/cli_reference.md#vacuum] file "../operations/cli_reference.md" does not exist. Fix the href or restore the target, then delete this comment. -->
| **Vacuum (compact)** | `oifs -i disk.img vacuum [--headroom-mb 1] [--headroom-pct 15] [--min-size-mb 0] [--no-relayout]` | [CLI: vacuum](../operations/cli_reference.md#vacuum) |
<!-- openwiki: broken internal link [../operations/cli_reference.md#dict] file "../operations/cli_reference.md" does not exist. Fix the href or restore the target, then delete this comment. -->
| **Train Zstd dictionary** | `oifs -i disk.img dict train --dir /logs -o logs.dict [--max-size BYTES] [--max-samples N]` | [CLI: dict](../operations/cli_reference.md#dict) |
<!-- openwiki: broken internal link [../workflows/mcp_workflow.md] file "../workflows/mcp_workflow.md" does not exist. Fix the href or restore the target, then delete this comment. -->
| **Run MCP server** | `oifs_mcp [--size MB] [--image PATH] [--journal] [--no-mmap] [--read-only] [--auto-grow[=MAX_MB]] [--dict PATH] [--cipher aes256-gcm\|xchacha20-poly1305]` | [MCP Workflow](../workflows/mcp_workflow.md) |

**Global flags** (work with every subcommand):
```
-i, --image PATH           Target image file (required)
-p, --password STR         Passphrase for encrypted images
--password-file PATH       Read password from file (single trailing newline trimmed)
--password-fd FD           Read password from inherited file descriptor
--ipc                      Local IPC mode (UDS)
-n, --network              Network TCP mode (requires --bind)
--bind ADDR                Custom bind address (e.g. 0.0.0.0:9050 or 127.0.0.1:0)
--allow-remote-ipc         Allow non-loopback bind (requires tunnel; alias: --allow-remote-ipsc)
--json                     Machine-readable output, no interactive prompts
--auto-defrag [THRESH]     Background defrag coordinator (default threshold 0.25)
--defrag-interval SEC      Check interval (default 300s)
--read-only                Open with shared F_RDLCK, zero writes, works on 0444 images
--no-mmap                  Use pure positional pread/pwrite (eliminates SIGBUS/mmap hazards)
--auto-grow [MAX_MB]       Auto-expand on block/inode exhaustion (optional cap in MiB)
--dict PATH                Custom Zstd dictionary file(s) to register (can specify multiple)
```

<!-- openwiki: broken internal link [../operations/cli_reference.md] file "../operations/cli_reference.md" does not exist. Fix the href or restore the target, then delete this comment. -->
Full reference: [CLI Reference](../operations/cli_reference.md)

## MCP Server (oifs_mcp) — AI Agent Memory Sandbox

The `oifs_mcp` binary exposes the OIFS filesystem as **18 Model Context Protocol tools** over stdio for AI agents (Claude Desktop, Cursor, etc.). It runs entirely in-process with the image file and enforces safety bounds to protect agent context budgets.

### Quick Start

```bash
# Build with MCP feature
cargo build --release --features mcp

# Run server (creates/opens agent_memory.img at 10 MB default)
./target/release/oifs_mcp

# Or with custom image and options
./target/release/oifs_mcp --image workspace.img --size 64 --journal --encrypt
```

### Configuration Options

| Option | Description | Default |
|---|---|---|
| `--image PATH` | Sandbox image file | `agent_memory.img` |
| `--size MB` | Initial size when creating new image | `10` |
| `--journal` | Enable metadata WAL journaling | off |
| `--no-mmap` | Use pure positional pread/pwrite I/O | off |
| `--read-only` | Open existing image in strict read-only mode (F_RDLCK) | off |
| `--auto-grow[=MAX_MB]` | Transparent auto-grow on capacity exhaustion | off |
| `--dict PATH` | Load trained Zstd dictionary from host at startup | none |
| `--cipher NAME` | Encryption cipher: `aes256-gcm` (XAES-256-GCM + AES-256-GCM-SIV) or `xchacha20-poly1305` | `aes256-gcm` |
| `--print-schema` | Print deterministic MCP tools/resources JSON schema and exit | — |

**Environment:** `OIFS_PASSWORD` — if set, opens (or creates) the image as encrypted.

### Exposed Tools (18 Total)

| Tool | Purpose | Anti-Token-Drain Bounds |
|---|---|---|
| `write_file` | Create/overwrite a file (parent dirs must exist) | — |
| `read_file` | Read UTF-8 file with pagination | Default 256 KiB, max 4 MiB via `max_bytes` |
| `list_dir` | List directory as JSONL | Default 500 entries, max 5000 via `limit` |
| `mkdir` | Create directory (parents must exist) | — |
| `delete_file` | Delete a file | — |
| `truncate_file` | Truncate/extend file to size | — |
| `append_file` | Append line to file (creates if missing, auto-newline) | Mutex-serialized for atomic JSONL logs |
| `rename_path` | Atomic rename/move (POSIX overwrite) | — |
| `stat_path` | Inspect file/directory metadata | — |
| `write_batch` | **Atomic** multi-op batch (create, mkdir, delete, rename) | All-or-nothing via WAL |
| `status` | Container status: quotas, encryption, dicts, fragmentation | — |
| `verify_integrity` | Online structural fsck (orphans, leaks, cross-links) | — |
| `resize_image` | Grow/shrink container (in-place or atomic relayout) | Enforces operator `max_image_bytes` ceiling |
| `vacuum_image` | Reclaim trailing free blocks, compact sparse space | — |
| `configure_auto_grow` | Set growth factor, min increment, max size, relayout | Rejected on read-only mounts |
| `train_zstd_dict` | Train Zstd dictionary from directory samples, register/activate | Max 16 MiB dict, 1024 samples |
| `load_zstd_dict` | Load/register dictionary stored inside image | Max 1 MiB (16 MiB compressed) |
| `set_default_zstd_dict` | Set/clear active default compression dictionary | — |

### MCP Resources (Read-Only)

| URI | Description |
|---|---|
| `oifs://status` | Live container capacity, encryption/Keyslot summary, Zstd dicts, fragmentation metrics |
| `oifs://integrity` | Online structural fsck report across inodes, directories, bitmaps, indirect trees |
| `oifs://file/{path}` | Bounded UTF-8 file read (256 KiB cap) via resource template |

### Client Configuration

**Claude Desktop** (`~/Library/Application Support/Claude/claude_desktop_config.json` on macOS):
```json
{
  "mcpServers": {
    "oifs": {
      "command": "/full/path/to/oifs_mcp",
      "args": ["--image", "/full/path/to/agent_memory.img", "--size", "64", "--journal"]
    }
  }
}
```

**Cursor** (`.cursor/mcp.json`):
```json
{
  "mcpServers": {
    "oifs": {
      "command": "/full/path/to/oifs_mcp",
      "args": ["--image", "/full/path/to/workspace.img"]
    }
  }
}
```

<!-- openwiki: broken internal link [../workflows/mcp_workflow.md] file "../workflows/mcp_workflow.md" does not exist. Fix the href or restore the target, then delete this comment. -->
<!-- openwiki: broken internal link [../integrations/mcp_integration.md] file "../integrations/mcp_integration.md" does not exist. Fix the href or restore the target, then delete this comment. -->
<!-- openwiki: broken internal link [../architecture/mcp_server.md] file "../architecture/mcp_server.md" does not exist. Fix the href or restore the target, then delete this comment. -->
Details: [MCP Workflow](../workflows/mcp_workflow.md) · [MCP Integration Guide](../integrations/mcp_integration.md) · [Architecture: MCP Server](../architecture/mcp_server.md)

## Running the Test Suite

OIFS uses a multi-tiered verification strategy. Run the layer appropriate for your change:

```bash
# 1. Unit + integration tests (all 83 test targets, release mode)
cargo test --release

# 2. With io_uring backend (Linux only; default feature)
cargo test --release --features io_uring

# 3. With MCP server tests
cargo test --release --features mcp

# 4. Property-based fuzzing (Bolero, 16 harnesses in bolero_fuzz_test.rs)
cargo test --test bolero_fuzz_test --release

# 5. Continuous fuzzing (libFuzzer/AFL/honggfuzz/Kani backends via cargo-bolero)
cargo bolero test --test bolero_fuzz_test blockpath_roundtrip
cargo bolero test --test bolero_fuzz_test --engine afl filter_pipeline_roundtrip

# 6. Concurrency model checking (Shuttle, DPOR, 8 scenarios in shuttle_concurrency_test.rs)
cargo test --test shuttle_concurrency_test --release -- --nocapture

# 7. Formal verification (Kani/CBMC, 154 proofs across 13 modules)
cargo kani                    # all proofs
cargo kani -j 8 --output-format=terse   # parallel, terse
cargo kani --harness proof_chunk_entry_roundtrip_all  # single harness

# 8. Data-race detection (ThreadSanitizer)
cargo test --release --features tsan

# 9. Full pre-release gate (fmt, clippy, build, test, shuttle, kani, coverage)
./scripts/release_check.sh --quick
```

| Layer | Command | What It Catches |
|---|---|---|
| Empirical | `cargo test` | Logic bugs, API regressions, end-to-end I/O |
| Bolero | `cargo test --test bolero_fuzz_test` | Edge-case panics, roundtrip invariants, parser robustness |
| Shuttle | `cargo test --test shuttle_concurrency_test` | Heisenbugs, data races, deadlocks under adversarial scheduling |
| Kani | `cargo kani` | **All** symbolic inputs: arithmetic safety, layout invariants, bijections, WAL idempotence |
| TSAN | `cargo test --features tsan` | Actual data races in compiled binary |

<!-- openwiki: broken internal link [../operations/testing_and_verification.md] file "../operations/testing_and_verification.md" does not exist. Fix the href or restore the target, then delete this comment. -->
<!-- openwiki: broken internal link [../testing/kani_verification.md] file "../testing/kani_verification.md" does not exist. Fix the href or restore the target, then delete this comment. -->
<!-- openwiki: broken internal link [../testing/integration_testing.md] file "../testing/integration_testing.md" does not exist. Fix the href or restore the target, then delete this comment. -->
<!-- openwiki: broken internal link [../testing/crash_safety_testing.md] file "../testing/crash_safety_testing.md" does not exist. Fix the href or restore the target, then delete this comment. -->
<!-- openwiki: broken internal link [../testing/tsan_testing.md] file "../testing/tsan_testing.md" does not exist. Fix the href or restore the target, then delete this comment. -->
Details: [Testing & Verification](../operations/testing_and_verification.md) · [Kani Verification](../testing/kani_verification.md) · [Integration Testing](../testing/integration_testing.md) · [Crash Safety Testing](../testing/crash_safety_testing.md) · [TSAN Testing](../testing/tsan_testing.md)

## Architecture Map — Where to Go Next

| Domain | Page | Covers |
|---|---|---|
<!-- openwiki: broken internal link [../architecture/overview.md] file "../architecture/overview.md" does not exist. Fix the href or restore the target, then delete this comment. -->
| **System Overview** | [Architecture Overview](../architecture/overview.md) | Crate structure, public API surface, runtime domains |
<!-- openwiki: broken internal link [../architecture/concurrency_and_session.md] file "../architecture/concurrency_and_session.md" does not exist. Fix the href or restore the target, then delete this comment. -->
| **Session Modes & IPC** | [Concurrency & Session Model](../architecture/concurrency_and_session.md) | Master/Proxy election, failover, UDS/TCP, session registry |
<!-- openwiki: broken internal link [../architecture/superblock_and_layout.md] file "../architecture/superblock_and_layout.md" does not exist. Fix the href or restore the target, then delete this comment. -->
| **On-Disk Layout** | [Superblock & Layout](../architecture/superblock_and_layout.md) | Block 0 superblock, v3 journaled layout, bitmap/inode/data regions |
<!-- openwiki: broken internal link [../architecture/block_allocation.md] file "../architecture/block_allocation.md" does not exist. Fix the href or restore the target, then delete this comment. -->
| **Block/Inode Allocation** | [Block & Inode Allocation](../architecture/block_allocation.md) | Two-bitmap allocator, search hints, AllocSim for journaled ops |
<!-- openwiki: broken internal link [../architecture/inode_and_directory.md] file "../architecture/inode_and_directory.md" does not exist. Fix the href or restore the target, then delete this comment. -->
| **Inodes & Directories** | [Inodes & Directories](../architecture/inode_and_directory.md) | 256-byte inode v3, triple-indirect, sharded dir cache, SIV filenames |
<!-- openwiki: broken internal link [../architecture/journal.md] file "../architecture/journal.md" does not exist. Fix the href or restore the target, then delete this comment. -->
| **Journaling (WAL)** | [Metadata WAL / Journaling](../architecture/journal.md) | Ring buffer, frame format, coalescing, idempotent replay, checkpointing |
<!-- openwiki: broken internal link [../architecture/encryption.md] file "../architecture/encryption.md" does not exist. Fix the href or restore the target, then delete this comment. -->
| **Encryption** | [Encryption & Key Hierarchy](../architecture/encryption.md) | Argon2id, BLAKE2b subkeys, XAES-256-GCM, XChaCha20-Poly1305, context-bound AAD |
<!-- openwiki: broken internal link [../architecture/compression_and_filters.md] file "../architecture/compression_and_filters.md" does not exist. Fix the href or restore the target, then delete this comment. -->
| **Compression & Filters** | [Compression & Filters](../architecture/compression_and_filters.md) | Stream vs Seekable 64K, Delta/Shuffle/BitShuffle, DecodedBlobCache |
<!-- openwiki: broken internal link [../architecture/async_io_and_engines.md] file "../architecture/async_io_and_engines.md" does not exist. Fix the href or restore the target, then delete this comment. -->
| **I/O Engines** | [Async I/O & Read Engines](../architecture/async_io_and_engines.md) | Mmap, Pread, IoUring backends, extent coalescing, `OIFS_IO_BACKEND` |
<!-- openwiki: broken internal link [../architecture/defragmentation.md] file "../architecture/defragmentation.md" does not exist. Fix the href or restore the target, then delete this comment. -->
| **Defragmentation** | [Defragmentation](../architecture/defragmentation.md) | COW passes, auto-defrag coordinator, journaled metadata deferral |
<!-- openwiki: broken internal link [../architecture/integrity_checking_fsck.md] file "../architecture/integrity_checking_fsck.md" does not exist. Fix the href or restore the target, then delete this comment. -->
| **Fsck** | [Integrity Checking](../architecture/integrity_checking_fsck.md) | Orphan/leaked/missing/cross-linked detection, journal reduces need |
<!-- openwiki: broken internal link [../architecture/ffi_interface.md] file "../architecture/ffi_interface.md" does not exist. Fix the href or restore the target, then delete this comment. -->
| **FFI / C API** | [FFI / C Interface](../architecture/ffi_interface.md) | Opaque handle, create/open/close, CRUD, async callbacks, version handshake |
<!-- openwiki: broken internal link [../architecture/mcp_server.md] file "../architecture/mcp_server.md" does not exist. Fix the href or restore the target, then delete this comment. -->
| **MCP Server** | [MCP Server](../architecture/mcp_server.md) | Tool router, JSONL output, stdio transport, encrypted sandbox |
<!-- openwiki: broken internal link [../architecture/fuse_engine.md] file "../architecture/fuse_engine.md" does not exist. Fix the href or restore the target, then delete this comment. -->
| **FUSE Engine** | [FUSE Engine](../architecture/fuse_engine.md) | Pure-Rust FUSE ABI v7.28, Linux/macOS, zero-C-deps |
<!-- openwiki: broken internal link [../architecture/nfs_server.md] file "../architecture/nfs_server.md" does not exist. Fix the href or restore the target, then delete this comment. -->
| **NFS Server** | [NFSv3 Server](../architecture/nfs_server.md) | Pure-Rust NFSv3, ONC RPC v2, XDR, loopback mount |
<!-- openwiki: broken internal link [../architecture/storage_engines.md] file "../architecture/storage_engines.md" does not exist. Fix the href or restore the target, then delete this comment. -->
| **Storage Engines** | [Storage Engines](../architecture/storage_engines.md) | Mmap, MmapReadOnly, FileIo with 64-shard DataPageCache |
<!-- openwiki: broken internal link [../architecture/rename_and_atomic_ops.md] file "../architecture/rename_and_atomic_ops.md" does not exist. Fix the href or restore the target, then delete this comment. -->
| **Rename & Atomic Ops** | [Rename & Atomic Ops](../architecture/rename_and_atomic_ops.md) | Atomic rename, write_batch, cross-image transfer tiers |
<!-- openwiki: broken internal link [../concepts/configuration.md] file "../concepts/configuration.md" does not exist. Fix the href or restore the target, then delete this comment. -->
| **Configuration** | [Configuration](../concepts/configuration.md) | Cargo features, env vars, DurabilityMode, CompressionMode, OpenMode |
<!-- openwiki: broken internal link [../integrations/ffi_integration.md] file "../integrations/ffi_integration.md" does not exist. Fix the href or restore the target, then delete this comment. -->
| **FFI Integration** | [FFI Integration Guide](../integrations/ffi_integration.md) | C/C++ bindings, Python/Node/Go/Rust examples, handle lifecycle |

## Workflow Deep-Dives

| Workflow | Page |
|---|---|
<!-- openwiki: broken internal link [../workflows/basic_operations.md] file "../workflows/basic_operations.md" does not exist. Fix the href or restore the target, then delete this comment. -->
| Basic file/directory operations (create, lookup, read, write, truncate, delete, list) | [Basic Operations](../workflows/basic_operations.md) |
<!-- openwiki: broken internal link [../workflows/compression_workflows.md] file "../workflows/compression_workflows.md" does not exist. Fix the href or restore the target, then delete this comment. -->
| Stream vs Seekable 64K compression, filter recommendation, cache interaction | [Compression Workflows](../workflows/compression_workflows.md) |
<!-- openwiki: broken internal link [../workflows/defragmentation_workflow.md] file "../workflows/defragmentation_workflow.md" does not exist. Fix the href or restore the target, then delete this comment. -->
| Online defrag, auto-defrag, fragmentation metrics, crash recovery | [Defragmentation Workflow](../workflows/defragmentation_workflow.md) |
<!-- openwiki: broken internal link [../workflows/encrypted_workflows.md] file "../workflows/encrypted_workflows.md" does not exist. Fix the href or restore the target, then delete this comment. -->
| Encrypted image creation, password/key handling, IPC auth, key hierarchy | [Encrypted Workflows](../workflows/encrypted_workflows.md) |
<!-- openwiki: broken internal link [../workflows/ffi_workflow.md] file "../workflows/ffi_workflow.md" does not exist. Fix the href or restore the target, then delete this comment. -->
| C API from Python/Node/Go/Rust, handle lifecycle, async callbacks | [FFI Workflow](../workflows/ffi_workflow.md) |
<!-- openwiki: broken internal link [../workflows/fsck_workflow.md] file "../workflows/fsck_workflow.md" does not exist. Fix the href or restore the target, then delete this comment. -->
| Fsck invocation, report interpretation, when it's needed | [Fsck Workflow](../workflows/fsck_workflow.md) |
<!-- openwiki: broken internal link [../workflows/mcp_workflow.md] file "../workflows/mcp_workflow.md" does not exist. Fix the href or restore the target, then delete this comment. -->
| MCP server setup, tool reference, anti-token-drain, client config | [MCP Workflow](../workflows/mcp_workflow.md) |

---

**Version:** 1.9.0 (Cargo.toml)  
**License:** Apache-2.0  
**Repository:** https://github.com/ych/oifs  
**Documentation:** https://ych.github.io/oifs/
