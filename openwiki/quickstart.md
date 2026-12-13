---
type: "Reference"
title: "Quickstart"
description: "Entry point for new users: build, basic CLI workflows (plain/encrypted/journaled images), session mode selection, common task-to-command map, test suite tiers, and navigation to architecture/workflow references."
tags: ["quickstart", "cli", "build", "session-modes", "testing"]
verified:
  - by: openwiki/0.9.0
    at: 2026-12-12T23:27:30.304Z
sources:
  - id: openwiki-source-651d1fb6c9e49916a916ab51
    resource: repo://Cargo.toml
generated: { by: "openwiki/0.9.0", at: "2026-12-12T23:27:30.304Z" }
---

# Quickstart

This guide gets you from zero to a working OIFS image in seconds, then points you to the authoritative reference for every domain.

**Canonical links:** [GitHub](https://github.com/ych/oifs) · [Online Documentation](https://ych.github.io/oifs/)

## Prerequisites

- Rust toolchain (Edition 2024): `rustup install stable`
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

Details: [Concurrency & Session Model](architecture/concurrency_and_session.md)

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
2. `OIFS_PASSWORD` environment variable
3. Interactive masked prompt (disabled in `--json` mode)

Details: [Encrypted Filesystem Workflows](workflows/encrypted_workflows.md)

### 3. Journaled Image (Crash-Safe Metadata)

```bash
# Create with WAL journaling (reserves 33 blocks for circular ring buffer: 1 header + 128 KB ring)
oifs -i journal.img create --size 10 --journal

# Import / export work identically
oifs -i journal.img put dataset.bin
oifs -i journal.img get dataset.bin extracted.bin

# After power loss: mount replays WAL automatically — no fsck needed
```

Details: [Metadata WAL / Journaling](architecture/journal.md)

### 4. Encrypted + Journaled (Maximum Safety)

```bash
oifs -i safe.img create --size 10 --encrypt --journal
```

## Common Tasks — Command → Reference Map

| Task | Command | Reference |
|---|---|---|
<!-- openwiki: broken internal link [operations/cli_reference.md#create] heading anchor "create" does not exist in "operations/cli_reference.md". Fix the href or restore the target, then delete this comment. -->
| **Create image** | `oifs -i disk.img create --size 10 [--encrypt] [--journal]` | [CLI: create](operations/cli_reference.md#create) |
<!-- openwiki: broken internal link [operations/cli_reference.md#put] heading anchor "put" does not exist in "operations/cli_reference.md". Fix the href or restore the target, then delete this comment. -->
| **Import file** | `oifs -i disk.img put host.bin [dest.bin] [--compress/--no-compress/--chunked] [--filter auto\|delta\|shuffle\|both\|bitshuffle] [--typesize 4]` | [CLI: put](operations/cli_reference.md#put) |
<!-- openwiki: broken internal link [operations/cli_reference.md#get] heading anchor "get" does not exist in "operations/cli_reference.md". Fix the href or restore the target, then delete this comment. -->
| **Export file** | `oifs -i disk.img get name.bin [out.bin]` | [CLI: get](operations/cli_reference.md#get) |
<!-- openwiki: broken internal link [operations/cli_reference.md#append] heading anchor "append" does not exist in "operations/cli_reference.md". Fix the href or restore the target, then delete this comment. -->
| **Append text** | `oifs -i disk.img append log.txt "new line" [--no-newline]` | [CLI: append](operations/cli_reference.md#append) |
<!-- openwiki: broken internal link [operations/cli_reference.md#mkdir] heading anchor "mkdir" does not exist in "operations/cli_reference.md". Fix the href or restore the target, then delete this comment. -->
| **Create directory** | `oifs -i disk.img mkdir dirname` | [CLI: mkdir](operations/cli_reference.md#mkdir) |
<!-- openwiki: broken internal link [operations/cli_reference.md#ls] heading anchor "ls" does not exist in "operations/cli_reference.md". Fix the href or restore the target, then delete this comment. -->
| **List files** | `oifs -i disk.img ls [path] [-r/--recursive]` | [CLI: ls](operations/cli_reference.md#ls) |
<!-- openwiki: broken internal link [operations/cli_reference.md#rm] heading anchor "rm" does not exist in "operations/cli_reference.md". Fix the href or restore the target, then delete this comment. -->
| **Delete** | `oifs -i disk.img rm path [-r/--recursive]` | [CLI: rm](operations/cli_reference.md#rm) |
<!-- openwiki: broken internal link [operations/cli_reference.md#analyze] heading anchor "analyze" does not exist in "operations/cli_reference.md". Fix the href or restore the target, then delete this comment. -->
| **Analyze fragmentation** | `oifs -i disk.img analyze` | [CLI: analyze](operations/cli_reference.md#analyze) |
<!-- openwiki: broken internal link [operations/cli_reference.md#defrag] heading anchor "defrag" does not exist in "operations/cli_reference.md". Fix the href or restore the target, then delete this comment. -->
| **Defragment** | `oifs -i disk.img defrag [--mode safe\|inplace]` | [CLI: defrag](operations/cli_reference.md#defrag) |
<!-- openwiki: broken internal link [operations/cli_reference.md#fsck] heading anchor "fsck" does not exist in "operations/cli_reference.md". Fix the href or restore the target, then delete this comment. -->
| **Integrity check (fsck)** | `oifs -i disk.img fsck [--json]` | [CLI: fsck](operations/cli_reference.md#fsck) |
<!-- openwiki: broken internal link [operations/cli_reference.md#migrate] heading anchor "migrate" does not exist in "operations/cli_reference.md". Fix the href or restore the target, then delete this comment. -->
| **Migrate legacy v1→v2/v3** | `oifs -i legacy.img migrate` | [CLI: migrate](operations/cli_reference.md#migrate) |
<!-- openwiki: broken internal link [operations/cli_reference.md#truncate] heading anchor "truncate" does not exist in "operations/cli_reference.md". Fix the href or restore the target, then delete this comment. -->
| **Truncate/extend file** | `oifs -i disk.img truncate path --size BYTES` | [CLI: truncate](operations/cli_reference.md#truncate) |
<!-- openwiki: broken internal link [operations/cli_reference.md#filter-analyze] heading anchor "filter-analyze" does not exist in "operations/cli_reference.md". Fix the href or restore the target, then delete this comment. -->
| **Recommend compression filters** | `oifs filter-analyze dataset.bin` | [CLI: filter-analyze](operations/cli_reference.md#filter-analyze) |
<!-- openwiki: broken internal link [operations/cli_reference.md#mount] heading anchor "mount" does not exist in "operations/cli_reference.md". Fix the href or restore the target, then delete this comment. -->
| **Mount via FUSE/NFS** | `oifs -i disk.img mount ./mnt [--backend auto\|fuse\|nfs] [--foreground]` | [CLI: mount](operations/cli_reference.md#mount) |
<!-- openwiki: broken internal link [operations/cli_reference.md#clone] heading anchor "clone" does not exist in "operations/cli_reference.md". Fix the href or restore the target, then delete this comment. -->
| **Clone image (CoW)** | `oifs clone src.img dst.img` | [CLI: clone](operations/cli_reference.md#clone) |
<!-- openwiki: broken internal link [operations/cli_reference.md#transfer] heading anchor "transfer" does not exist in "operations/cli_reference.md". Fix the href or restore the target, then delete this comment. -->
| **Cross-image transfer** | `oifs -i src.img transfer --to dst.img path [--dest path] [--move] [--overwrite]` | [CLI: transfer](operations/cli_reference.md#transfer) |
<!-- openwiki: broken internal link [operations/cli_reference.md#resize] heading anchor "resize" does not exist in "operations/cli_reference.md". Fix the href or restore the target, then delete this comment. -->
| **Resize image** | `oifs -i disk.img resize --size 64` | [CLI: resize](operations/cli_reference.md#resize) |
<!-- openwiki: broken internal link [operations/cli_reference.md#vacuum] heading anchor "vacuum" does not exist in "operations/cli_reference.md". Fix the href or restore the target, then delete this comment. -->
| **Vacuum (compact)** | `oifs -i disk.img vacuum [--headroom-mb 1] [--headroom-pct 15]` | [CLI: vacuum](operations/cli_reference.md#vacuum) |
<!-- openwiki: broken internal link [operations/cli_reference.md#dict] heading anchor "dict" does not exist in "operations/cli_reference.md". Fix the href or restore the target, then delete this comment. -->
| **Train Zstd dictionary** | `oifs -i disk.img dict train --dir /logs -o logs.dict` | [CLI: dict](operations/cli_reference.md#dict) |
<!-- openwiki: broken internal link [operations/cli_reference.md#passwd] heading anchor "passwd" does not exist in "operations/cli_reference.md". Fix the href or restore the target, then delete this comment. -->
| **Change password (O(1))** | `oifs -i disk.img passwd --old-password ... --new-password ...` | [CLI: passwd](operations/cli_reference.md#passwd) |
<!-- openwiki: broken internal link [operations/cli_reference.md#keyslot] heading anchor "keyslot" does not exist in "operations/cli_reference.md". Fix the href or restore the target, then delete this comment. -->
| **Manage keyslots** | `oifs -i disk.img keyslot list\|add-password\|remove` | [CLI: keyslot](operations/cli_reference.md#keyslot) |
| **Run MCP server** | `oifs_mcp [--size MB] [--image PATH]` | [MCP Workflow](workflows/mcp_workflow.md) |

**Global flags** (work with every subcommand):
```
-i, --image PATH           Target image file (required)
-p, --password STR         Passphrase for encrypted images
--password-file PATH       Read password from host file (trailing newline trimmed)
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
--dict PATH                Custom Zstd dictionary file(s) to register (repeatable)
```

Full reference: [CLI Reference](operations/cli_reference.md)

## Running the Test Suite

OIFS uses a multi-tiered verification strategy. Run the layer appropriate for your change:

```bash
# 1. Unit + integration tests (all 83 test targets, release mode)
cargo test --release

# 2. With io_uring backend (Linux only; default feature)
cargo test --release --features io_uring

# 3. Property-based fuzzing (Bolero, 16 harnesses in bolero_fuzz_test.rs)
cargo test --test bolero_fuzz_test --release

# 4. Continuous fuzzing (libFuzzer/AFL/honggfuzz/Kani backends via cargo-bolero)
cargo bolero test --test bolero_fuzz_test blockpath_roundtrip
cargo bolero test --test bolero_fuzz_test --engine afl filter_pipeline_roundtrip

# 5. Concurrency model checking (Shuttle, DPOR, 8 scenarios in shuttle_concurrency_test.rs)
cargo test --test shuttle_concurrency_test --release -- --nocapture

# 6. Formal verification (Kani/CBMC, ~145 proofs across 13 modules)
cargo kani                    # all proofs
cargo kani -j 8 --output-format=terse   # parallel, terse
cargo kani --harness proof_chunk_entry_roundtrip_all  # single harness

# 7. Data-race detection (ThreadSanitizer)
cargo test --release --features tsan

# 8. Full pre-release gate (fmt, clippy, build, test, shuttle, kani, coverage)
./scripts/release_check.sh --quick
```

| Layer | Command | What It Catches |
|---|---|---|
| Empirical | `cargo test` | Logic bugs, API regressions, end-to-end I/O |
| Bolero | `cargo test --test bolero_fuzz_test` | Edge-case panics, roundtrip invariants, parser robustness |
| Shuttle | `cargo test --test shuttle_concurrency_test` | Heisenbugs, data races, deadlocks under adversarial scheduling |
| Kani | `cargo kani` | **All** symbolic inputs: arithmetic safety, layout invariants, bijections, WAL idempotence |
| TSAN | `cargo test --features tsan` | Actual data races in compiled binary |

Details: [Testing & Verification](operations/testing_and_verification.md)

## Architecture Map — Where to Go Next

| Domain | Page | Covers |
|---|---|---|
| **System Overview** | [Architecture Overview](architecture/overview.md) | Crate structure, public API surface, runtime domains |
| **Session Modes & IPC** | [Concurrency & Session Model](architecture/concurrency_and_session.md) | Master/Proxy election, failover, UDS/TCP, session registry |
| **On-Disk Layout** | [Superblock & Layout](architecture/superblock_and_layout.md) | Block 0 superblock, v3 journaled layout, bitmap/inode/data regions |
| **Block/Inode Allocation** | [Block & Inode Allocation](architecture/block_allocation.md) | Two-bitmap allocator, search hints, AllocSim for journaled ops |
| **Inodes & Directories** | [Inodes & Directories](architecture/inode_and_directory.md) | 256-byte inode v3, triple-indirect, sharded dir cache, SIV filenames |
| **Journaling (WAL)** | [Metadata WAL / Journaling](architecture/journal.md) | Ring buffer, frame format, coalescing, idempotent replay, checkpointing |
| **Encryption** | [Encryption & Key Hierarchy](architecture/encryption.md) | Argon2id, BLAKE2b subkeys, XAES-256-GCM, XChaCha20-Poly1305, context-bound AAD |
| **Compression & Filters** | [Compression & Filters](architecture/compression_and_filters.md) | Stream vs Seekable 64K, Delta/Shuffle/BitShuffle, DecodedBlobCache |
| **I/O Engines** | [Async I/O & Read Engines](architecture/async_io_and_engines.md) | Mmap, Pread, IoUring backends, extent coalescing, `OIFS_IO_BACKEND` |
| **Defragmentation** | [Defragmentation](architecture/defragmentation.md) | COW passes, auto-defrag coordinator, journaled metadata deferral |
| **Fsck** | [Integrity Checking](architecture/integrity_checking_fsck.md) | Orphan/leaked/missing/cross-linked detection, journal reduces need |
| **FFI / C API** | [FFI / C Interface](architecture/ffi_interface.md) | Opaque handle, create/open/close, CRUD, async callbacks, version handshake |
| **MCP Server** | [MCP Server](architecture/mcp_server.md) | Tool router, JSONL output, stdio transport, encrypted sandbox |
| **NFS v3 Server** | [NFS v3 Server](architecture/nfs_server.md) | ONC RPC v2, XDR, MOUNT v3 + NFS v3, zero-kext macOS/Linux mount |
| **Configuration Knobs** | [Configuration](concepts/configuration.md) | Cargo features, env vars, DurabilityMode, CompressionMode, OpenMode |

## Workflow Deep-Dives

| Workflow | Page |
|---|---|
| Basic file/directory operations (create, lookup, read, write, truncate, delete, list) | [Basic Operations](workflows/basic_operations.md) |
| Stream vs Seekable 64K compression, filter recommendation, cache interaction | [Compression Workflows](workflows/compression_workflows.md) |
| Online defrag, auto-defrag, fragmentation metrics, crash recovery | [Defragmentation Workflow](workflows/defragmentation_workflow.md) |
| Encrypted image creation, password/key handling, IPC auth, key hierarchy | [Encrypted Workflows](workflows/encrypted_workflows.md) |
| C API from Python/Node/Go/Rust, handle lifecycle, async callbacks | [FFI Workflow](workflows/ffi_workflow.md) |
| Fsck invocation, report interpretation, when it's needed | [Fsck Workflow](workflows/fsck_workflow.md) |
| MCP server as agent sandbox, tool schemas, encrypted sandbox | [MCP Workflow](workflows/mcp_workflow.md) |

---

**Next:** Pick a workflow above, or start with [Basic Operations](workflows/basic_operations.md) for the canonical end-to-end flow.
