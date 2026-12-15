---
type: "Reference"
title: "Configuration & Feature Flags"
description: "Documents all configuration knobs: Cargo features, CLI flags, environment variables, session modes, compression modes, durability modes, auto-grow, Zstd dictionary registry, and their interactions."
tags: ["configuration", "cli", "environment", "runtime", "storage", "compression", "durability", "defragmentation", "session", "ipc"]
verified:
  - by: openwiki/0.9.0
    at: 2026-12-15T15:14:14.331Z
sources:
  - id: openwiki-source-651d1fb6c9e49916a916ab51
    resource: repo://Cargo.toml
  - id: openwiki-source-c4c0d1a8305275c15968c047
    resource: repo://src/bin/oifs.rs
  - id: openwiki-source-f9183fa58bb2f10bacc5bd4c
    resource: repo://src/disk.rs
  - id: openwiki-source-ea9e30b0c99ad48bf309d4ab
    resource: repo://src/io_engine.rs
generated: { by: "openwiki/0.9.0", at: "2026-12-15T15:14:14.331Z" }
---

OIFS provides multiple configuration mechanisms to tailor functionality for different use cases, from embedded systems to high-performance clusters. Configuration occurs at build time via Cargo features, at runtime via CLI flags and environment variables, and through persistent filesystem properties stored in the superblock.

## Build-Time Features

Optional functionality is controlled through Cargo features in `Cargo.toml`:

| Feature | Description | Default |
|---------|-------------|---------|
| `default` | Enables `cli` and `io_uring` features | Yes |
| `cli` | Builds the `oifs` CLI binary (requires `clap`) | Yes (via default) |
| `mcp` | Adds MCP (Model Context Protocol) server capabilities via the `oifs_mcp` binary; required for the `--network` / `-n` CLI flag | No |
| `io_uring` | Enables Linux io_uring backend for accelerated I/O (Linux-only, requires kernel ≥ 5.15 or RHEL 9.3+ backport) | Yes (via default, Linux-only) |
| `blosc2` | Enables native C-Blosc2 interop wrappers (`filters::blosc2_compress`/`blosc2_decompress`) | No |

**Encryption dependencies** (`chacha20poly1305`, `argon2`, `zeroize`, `blake2`, `base64ct`, `poly1305`, `aes`, `aes-gcm`, `aes-gcm-siv`, `ghash`, `polyval`) and **compression dependency** (`zstd`) are always linked; they are not behind feature flags. `rayon` is not a direct dependency. `rand` is a dev-dependency only.

The `io_uring` feature is conditional: it only links the `io-uring` dependency on Linux targets (`cfg(target_os = "linux")`). On other platforms or when disabled, the io_uring backend compiles to nothing and falls back to `pread`.

**Subsystems always available (not feature-gated):** FUSE (`src/fuse.rs`), NFS (`src/nfs.rs`), metadata WAL/journal (`src/journal.rs`), encryption (`src/encryption.rs`), keyslot rotation (`src/keyslot.rs`), synchronization primitives (`src/sync.rs`), compression/filters (`src/filters.rs`, `src/zstd_pool.rs`), and the core storage engines (`src/storage.rs`). The `kani` formal verification harnesses are enabled via `cfg(kani)` and do not require a Cargo feature.

## Runtime Configuration

### Environment Variables

| Variable | Purpose | Values |
|----------|---------|--------|
| `OIFS_IO_BACKEND` | Selects I/O backend for payload reads | `mmap`, `pread`, `io_uring` (aliases: `uring`, `iouring`, `io-uring`), case-insensitive |
| `OIFS_PASSWORD` | Provides password for encrypted filesystems | String (overridden by `--password` flag unless in `--json` mode) |
| `OIFS_ALLOW_PRE_5_15` | Allows io_uring on kernels older than 5.15 / RHEL 9.3 backport (Linux only) | Any non-empty value (e.g., `1`, `true`) |
| `OIFS_STORAGE_MODE` | Selects default storage mode for new/open images | `mmap`, `pread`, `file`, `file_io`, `no-mmap` (case-insensitive) |
| `OIFS_FILE_IO_CACHE_MB` | User-space data page cache budget for `StorageMode::FileIo` in MiB (`0` disables) | Integer, default `32`, max `4096` (4 GiB) |
| `OIFS_FILE_IO_LAZY_BITMAP_KB` | Bitmap byte-size threshold above which `FileIo` keeps bitmaps in on-demand 4 KiB paged mode instead of eagerly pre-loading (in KiB; `0` forces lazy mode for all read-write images) | Integer, default `64` (64 KiB = 16 bitmap blocks = 2 GiB data area) |
| `OIFS_NEW_PASSWORD` | Provides new password for `oifs passwd` and `keyslot add-password` commands (used when `--new-password` flag is omitted in `--json` mode) | String |
| `RUST_LOG` | Standard tracing/log filter (honored when `tracing-subscriber` is active) | e.g., `info,oifs=debug` |

#### I/O Backend Resolution

The I/O backend selection follows this precedence:

1. Explicit request via `DiskManager::set_io_backend(IoBackend)` (API)
2. `OIFS_IO_BACKEND` environment variable (parsed case-insensitively)
3. Default: `IoBackend::Mmap`

Requested backends that are unavailable (e.g., `io_uring` on non-Linux, `io_uring` feature disabled, kernel too old, `io_uring_disabled` sysctl, seccomp-filtered container) silently fall back to `IoBackend::Pread`. The actual backend in use can be queried via `IoBackend::resolve()`.

**Kernel version gating:** The io_uring backend requires Linux ≥ 5.15 or a RHEL 9.3+ backport (kernel `5.14.0-362+` with `.el9` in the release string). The check is enforced by `uring_supported()` in `src/io_engine.rs` unless `OIFS_ALLOW_PRE_5_15` is set in the environment.

#### Storage Mode Resolution

The storage mode selection follows this precedence:

1. Explicit request via `DiskManager::open_with_storage_mode()` or `set_default_storage_mode()` (API)
2. `OIFS_STORAGE_MODE` environment variable (parsed case-insensitively)
3. Default: `StorageMode::Mmap`

### CLI Flags

Global flags affecting all commands (defined in `src/bin/oifs.rs`):

| Flag | Description |
|------|-------------|
| `--image`, `-i <path>` | Path to OIFS image file |
| `--password <pwd>` | Password for encrypted filesystem (overrides `OIFS_PASSWORD`) |
| `--password-file <path>` | Read filesystem password from a host file instead of passing `--password` on argv (single trailing newline trimmed) |
| `--password-fd <fd>` | Read filesystem password from an inherited OS file descriptor instead of `--password` on argv (single trailing newline trimmed; Unix only) |
| `--ipc` | Enable local IPC (Inter-Process Communication) mode for multi-process concurrency on the same machine (Unix Domain Socket in `/tmp`) |
| `--network`, `-n` | Enable cross-machine/network mode (for NFS, Lustre, or multi-node clusters); requires `mcp` feature |
| `--bind <addr>` | Custom bind address for network mode (e.g., `0.0.0.0:9050` or `127.0.0.1:0`) |
| `--allow-remote-ipc` | Allow the IPC master to bind a non-loopback address (required when using `--bind` with a non-loopback address; only safe when traffic is tunnelled via WireGuard, IPsec, SSH port forwarding) |
| `--json` | Output results as minified JSON (suppresses interactive password prompts) |
| `--auto-defrag[=THRESHOLD]` | Enable the background automatic defragmentation coordinator. Optional fragmentation threshold (0.0–1.0); defaults to 0.25. Ratio is `(free_runs - 1) / (free_blocks - 1)`. |
| `--defrag-interval <seconds>` | Interval in seconds between background fragmentation checks; defaults to 300 (minimum 10 ms enforced internally) |
| `--no-mmap` | Use pure positional `pread`/`pwrite` file I/O instead of mmap (eliminates `SIGBUS` and mmap hazards); sets `StorageMode::FileIo` |
| `--read-only` | Open the image in read-only mode (shared `F_RDLCK` lock, zero writes, works on 0444 images) |
| `--dict <path>` | Custom Zstd dictionary file(s) to register (first is also set as default compressor) |
| `--auto-grow[=MAX_MB]` | Automatically expand image capacity on block or inode exhaustion (optional hard cap in MiB, e.g. `--auto-grow` or `--auto-grow=64`) |

Command-specific configuration:

- `create`: `--size <MB>` (default 10), `--encrypt`, `--cipher <aes256-gcm|xchacha20-poly1305>` (default `aes256-gcm`), `--journal` (enables metadata WAL), `--argon2-mem-kib`, `--argon2-time`, `--argon2-lanes`
- `put`: `--compress`, `--no-compress`, `--chunked` (seekable 64KB chunked compression), `--filter <type>` (`none`, `delta`, `shuffle`, `bitshuffle`, `both`, `auto`, `numeric`), `--typesize <bytes>` (1, 2, 4, 8)
- `defrag`: `--mode <safe|inplace>` (default `safe`)
- `mount`: `--backend <auto|nfs|fuse>`, `--port <N>`, `--foreground`, `--allow-other`, `--read-only`

### Session Modes

OIFS supports three session modes via `SessionMode` enum (`src/ipc.rs`):

| Mode | CLI Flag | Description |
|------|----------|-------------|
| `Standalone` | (default) | Direct `DiskManager` access with IPC disabled; zero sockets, zero background threads |
| `Local` | `--ipc` | Unix Domain Socket (UDS) in `/tmp` for multi-process concurrency on the same machine |
| `Network` | `--network` / `-n` | Rendezvous file (`.image.master`) in the image directory + TCP transport + Clock-Free Active Ping Probe for NFS/Lustre/multi-node clusters |

Session constructors:
- `OifsSession::get_or_open_*()` — returns existing session for path or creates new one
- `OifsSession::open_*()` — always creates new session (fails if already open in this process)

API variants:
- `get_or_open` / `open` — standalone mode
- `get_or_open_local` / `open_local` — local IPC mode
- `get_or_open_network` / `open_network` — network mode (requires `mcp` feature)
- `*_with_password` / `*_journaled` / `*_journaled_with_mode` — additional options for encryption and WAL

### Compression Modes

`CompressionMode` (`src/disk.rs`) controls when and how files are compressed using Zstd:

| Mode | Behavior |
|------|----------|
| `Auto` (default) | Compress files ≥ 8 KiB |
| `Always` | Always compress, stream mode |
| `Never` | Never compress |
| `Stream { level }` | Full-file stream compression with explicit Zstd level (1–19, 0 = default level 3) |
| `Seekable { chunk_size, level }` | Seekable chunked compression with independent chunks (default 64 KiB chunks, recommend level 1) |

The `put` command flags map to these modes:
- `--compress` → `Always`
- `--no-compress` → `Never`
- `--chunked` → `Seekable { chunk_size: 65536, level: 1 }`

Pre-compression filters (`--filter`):
- `none` (default): no filter
- `delta`: byte-wise delta encoding
- `shuffle`: byte shuffle (reorders bytes within each element)
- `bitshuffle`: bit shuffle (reorders bits within each element)
- `both`: shuffle + delta
- `auto`: automatic numeric detection (shuffle for float, delta for integer)
- `numeric`: treats data as numeric array with `--typesize` (1, 2, 4, 8)

### Durability Modes

`DurabilityMode` (`src/disk.rs`) controls when and how `msync` is called on the backing memory map. Shared mappings (`MAP_SHARED`) write directly to the OS page cache, ensuring modifications survive process crashes (e.g., SIGKILL). Durability policies balance power-loss resilience against write throughput.

| Mode | Behavior |
|------|----------|
| `Lazy` (default) | Mutations update the shared mmap and OS page cache without per-mutation `msync` syscalls. Changes are immediately visible to all processes and survive process crashes/panics. Persistence across sudden machine power loss is guaranteed on explicit `DiskManager::flush()`, upon `Drop`, or via periodic OS kernel writeback. Delivers up to ~45x faster write throughput in bulk operations. |
| `RangeAsync` | Asynchronously flushes only modified byte ranges via `msync(MS_ASYNC)` on each mutation, avoiding full virtual-memory address space scans while scheduling dirty pages for early writeback. |
| `Strict` | Synchronously flushes modified byte ranges via `msync(MS_SYNC)` on every mutation. Guarantees that data has reached physical storage before the mutating function returns. |
| `LegacyWholeMmapAsync` | Asynchronously flushes the entire virtual memory map after every mutation (legacy whole-mapping flush behavior). |

`DurabilityMode::RangeAsync` and `Strict` are range-based (they flush specific mutated ranges). The mode is stored in `DiskManagerInner.durability_mode` as an `AtomicU8`.

### Auto-Defragmentation Coordinator

The background automatic defragmentation coordinator (`src/auto_defrag.rs`) periodically measures fragmentation and runs in-place defragmentation passes when it exceeds a configured threshold. It is fully journaled and atomic on WAL-enabled images.

Configuration via `AutoDefragConfig`:
- `enabled: bool` — whether the coordinator runs
- `fragmentation_threshold: f64` — ratio `(free_runs - 1) / (free_blocks - 1)` triggering a pass (default 0.25, clamped 0.0–1.0; `NaN` falls back to default)
- `check_interval: Duration` — how often to measure fragmentation (default 300s, minimum 10ms)
- `min_free_blocks: u64` — minimum free blocks required before a pass (default 0)
- `allow_journaled: bool` — allow defragmenting WAL-enabled images (default true)

CLI: `--auto-defrag[=THRESHOLD]` and `--defrag-interval <seconds>`

### Auto-Grow (Dynamic Capacity)

`AutoGrowConfig` (`src/disk/resize.rs`) controls automatic image expansion on block or inode exhaustion:

| Field | Default | Description |
|-------|---------|-------------|
| `enabled` | `false` | Whether automatic expansion is enabled |
| `growth_factor` | `1.5` | Multiplicative capacity target (clamped 1.1–4.0) |
| `min_increment_bytes` | `4 MiB` | Minimum byte increment per expansion |
| `max_size_bytes` | `0` | Optional hard upper cap in bytes (0 = unbounded) |
| `allow_relayout` | `true` | Allow online atomic re-layout when crossing bitmap or inode-table capacity limits |

CLI: `--auto-grow[=MAX_MB]` (MAX_MB in MiB, 0 = unbounded)

### Zstd Dictionary Registry

Custom Zstd dictionaries can be registered per-mount via:
- CLI: `--dict <path>` (repeatable; first dictionary also becomes the default compressor)
- API: `session.register_zstd_dict(bytes)` and `session.register_and_use_zstd_dict(bytes)`

Dictionary size limit: `MAX_ZSTD_DICT_BYTES` (currently ~1 MB). Dictionaries are cached as `CDict`/`DDict` in `ZstdDictRegistry` for zero-copy compression/decompression.

### FFI Configuration (C API)

The FFI layer (`src/ffi.rs`) exposes configuration structs matching the Rust types:

- `OIFSStorageMode` — `OIFS_STORAGE_MODE_MMAP (0)`, `OIFS_STORAGE_MODE_FILE_IO (1)`
- `OIFSDurabilityMode` — `OIFS_DURABILITY_LAZY (0)`, `OIFS_DURABILITY_RANGE_ASYNC (1)`, `OIFS_DURABILITY_STRICT (2)`, `OIFS_DURABILITY_LEGACY_WHOLE_MMAP_ASYNC (3)`
- `OIFSAutoGrowConfig` — 32-byte struct mirroring `AutoGrowConfig`
- `OIFSAutoDefragConfig` — mirrors `AutoDefragConfig`

Environment variables `OIFS_IO_BACKEND`, `OIFS_STORAGE_MODE`, `OIFS_FILE_IO_CACHE_MB`, `OIFS_FILE_IO_LAZY_BITMAP_KB`, `OIFS_ALLOW_PRE_5_15` are also respected by the FFI layer when opening images.

## Configuration Interactions and Precedence Summary

| Setting | Build-Time | Env Var | CLI Flag | API Method | Persistent |
|---------|------------|---------|----------|------------|------------|
| I/O Backend | `io_uring` feature | `OIFS_IO_BACKEND` | — | `DiskManager::set_io_backend()` | No |
| Storage Mode | — | `OIFS_STORAGE_MODE` | `--no-mmap` | `open_with_storage_mode()` | No |
| FileIo Cache | — | `OIFS_FILE_IO_CACHE_MB` | — | — | No |
| FileIo Lazy Bitmap | — | `OIFS_FILE_IO_LAZY_BITMAP_KB` | — | — | No |
| io_uring Kernel Check | — | `OIFS_ALLOW_PRE_5_15` | — | — | No |
| Encryption | — | `OIFS_PASSWORD` | `--password` / `--password-file` / `--password-fd` | `open_with_password()` | Yes (superblock) |
| Journaling | — | — | `--journal` (create) | `open_journaled()` | Yes (superblock) |
| Compression | — | — | `--compress` / `--chunked` (put) | `CompressionMode` per write | Per-inode |
| Durability | — | — | — | `DiskManager::set_durability_mode()` | No |
| Auto-Defrag | — | — | `--auto-defrag` | `set_auto_defrag()` | No |
| Auto-Grow | — | — | `--auto-grow` | `set_auto_grow()` | No |
| Session Mode | `mcp` feature for Network | — | `--ipc` / `--network` | `OifsSession::open_local()` / `open_network()` | No |
| Zstd Dictionaries | — | — | `--dict` | `register_zstd_dict()` | No |

## Subsystem Ownership Map

| Subsystem | Config Entry Points | Owner Module |
|-----------|---------------------|--------------|
| I/O Backend | `IoBackend`, `IO_BACKEND_ENV` | `src/io_engine.rs` |
| Storage Backend | `StorageMode`, `STORAGE_MODE_ENV`, `FILE_IO_CACHE_MB_ENV`, `FILE_IO_LAZY_BITMAP_KB_ENV` | `src/storage.rs` |
| Session/IPC | `SessionMode`, `--ipc`, `--network`, `--bind` | `src/session.rs`, `src/ipc.rs` |
| Encryption | `OIFS_PASSWORD`, `--password*`, `--cipher`, Argon2 params | `src/encryption.rs`, `src/keyslot.rs` |
| Journaling | `--journal` | `src/journal.rs` |
| Compression | `CompressionMode`, filters | `src/filters.rs`, `src/zstd_pool.rs` |
| Durability | `DurabilityMode` | `src/disk.rs` |
| Auto-Defrag | `AutoDefragConfig`, `--auto-defrag` | `src/auto_defrag.rs` |
| Auto-Grow | `AutoGrowConfig`, `--auto-grow` | `src/disk/resize.rs` |
| Zstd Dictionaries | `--dict`, `ZstdDictRegistry` | `src/zstd_pool.rs` |
| CLI Parser | All flags | `src/bin/oifs.rs` |
| MCP Server | `OIFS_PASSWORD`, defaults | `src/bin/oifs_mcp.rs` |
