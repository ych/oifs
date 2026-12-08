---
type: "Reference"
title: "Configuration & Feature Flags"
description: "Documents all configuration knobs: Cargo features, CLI flags, environment variables, session modes, compression modes, durability modes, auto-grow, Zstd dictionary registry, and their interactions."
tags: ["configuration", "cli", "environment", "runtime", "storage", "compression", "durability", "defragmentation", "session", "ipc"]
verified:
  - by: openwiki/0.9.0
    at: 2026-12-08T19:50:59.331Z
sources:
  - id: openwiki-source-651d1fb6c9e49916a916ab51
    resource: repo://Cargo.toml
  - id: openwiki-source-c4c0d1a8305275c15968c047
    resource: repo://src/bin/oifs.rs
  - id: openwiki-source-f9183fa58bb2f10bacc5bd4c
    resource: repo://src/disk.rs
  - id: openwiki-source-ea9e30b0c99ad48bf309d4ab
    resource: repo://src/io_engine.rs
generated: { by: "openwiki/0.9.0", at: "2026-12-08T19:50:59.331Z" }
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

### Session Mode Selection

The session mode determines how processes coordinate access to the same image. It is selected via CLI flags or the `OifsSession` API:

| Mode | CLI Flag | Description |
|------|----------|-------------|
| `Standalone` | (default) | Single-process, no IPC; the caller owns the `DiskManager` directly. |
| `Local` | `--ipc` | Multi-process on one machine via Unix Domain Socket (`/tmp/oifs-<hash>.sock`). |
| `Network` | `--network` / `-n` | Cross-machine via TCP; requires `mcp` feature and explicit `--bind` for non-loopback. |

## DurabilityMode

Controls when and how `msync` is called on the backing memory map. Shared memory mappings (`MAP_SHARED`) write directly to the OS page cache, ensuring modifications survive application process crashes. Durability policies balance power-loss resilience against write throughput.

```rust
pub enum DurabilityMode {
    Lazy = 0,                 // Default
    RangeAsync = 1,
    Strict = 2,
    LegacyWholeMmapAsync = 3,
}
```

| Variant | Behavior | Use Case |
|---------|----------|----------|
| `Lazy` (default) | Mutations update the shared mmap and OS page cache without per-mutation `msync`. Changes are immediately visible to all processes and survive process crashes/panics. Persistence across sudden power loss is guaranteed on explicit `flush()`, on `Drop`, or via periodic OS kernel writeback. Delivers ~45x faster bulk write throughput. | General-purpose, high-throughput workloads where OS writeback latency is acceptable. |
| `RangeAsync` | Asynchronously flushes only the modified byte ranges via `msync(MS_ASYNC)` on each mutation, avoiding full virtual-memory scans while scheduling dirty pages for early writeback. Batches up to 64 ops or 4 MiB before draining. | Databases needing better power-loss durability than `Lazy` without synchronous latency. |
| `Strict` | Synchronously flushes modified byte ranges via `msync(MS_SYNC)` on every mutation. Guarantees data has reached physical storage before the function returns. | Mission-critical data where power-loss durability is non-negotiable. |
| `LegacyWholeMmapAsync` | Asynchronously flushes the entire virtual memory map after every mutation (legacy whole-mapping flush behavior). | Compatibility with older behavior; superseded by `RangeAsync`. |

The mode can be set at runtime via `DiskManager::set_durability_mode()` or read via `durability_mode()`. The default is `Lazy`.

## CompressionMode

Controls when files should be compressed using Zstd. Can be specified per-write operation.

```rust
pub enum CompressionMode {
    Always,                                    // Always compress (Stream mode)
    Never,                                     // Never compress
    Auto,                                      // Default: compress files ≥ 8 KiB
    Stream { level: i32 },                     // Full-file stream compression with explicit level (1–19, 0 = default 3)
    Seekable { chunk_size: u32, level: i32 },  // Seekable chunked compression (64 KiB independent chunks)
}
```

| Variant | Behavior | CLI Flag (`put`) |
|---------|----------|------------------|
| `Always` | Compress every file regardless of size using stream mode. | `--compress` |
| `Never` | Disable compression entirely. | `--no-compress` |
| `Auto` (default) | Compress files ≥ 8 KiB using stream mode; smaller files stored raw. | (default) |
| `Stream { level }` | Single Zstd frame for entire file; explicit level 1–19 (0 = default 3). | `--compress` (level via API) |
| `Seekable { chunk_size, level }` | 64 KiB independent Zstd frames; enables random-access reads without full decompression. Recommended level 1. | `--chunked` |

**Note:** The `--filter` flag (`none`, `delta`, `shuffle`, `bitshuffle`, `both`, `auto`, `numeric`) and `--typesize` (1, 2, 4, 8) control pre-compression filters applied before Zstd.

## FilterConfig

Configuration for pre-compression data filters (compact representation stored in Inode metadata).

```rust
pub struct FilterConfig {
    pub typesize: u8,      // Element size in bytes for shuffle/delta (1, 2, 4, or 8). 0 = disabled.
    pub delta: bool,       // Enable first-order delta encoding
    pub shuffle: bool,     // Enable byte shuffle
    pub bitshuffle: bool,  // Enable bit shuffle
}
```

| Filter | Description | Factory Method |
|--------|-------------|----------------|
| Delta | First-order delta encoding | `FilterConfig::delta_only(typesize)` |
| Shuffle | Byte-wise shuffle (matrix transposition) | `FilterConfig::shuffle_only(typesize)` |
| BitShuffle | Bit-wise shuffle (higher compression for binary/boolean/bitfield data) | `FilterConfig::bitshuffle_only(typesize)` |
| Numeric pipeline | Delta + Shuffle (common for numeric arrays) | `FilterConfig::numeric(typesize)` |
| None | No filters | `FilterConfig::none()` |

**TruncPrecision** is available in the full `FilterPipeline`/`FilterType` API but is not represented in the compact `FilterConfig` stored in the inode.

CLI mapping for `put --filter`:
- `delta` → `delta_only(typesize)`
- `shuffle` → `shuffle_only(typesize)`
- `bitshuffle` → `bitshuffle_only(typesize)`
- `both` / `numeric` → `numeric(typesize)` (Delta + Shuffle)
- `auto` → Auto-selects best filter based on sample compression ratio
- `none` / empty → `none()`

## OpenMode

File opening mode matching standard POSIX semantics.

```rust
pub enum OpenMode {
    OpenExisting,    // Open existing file; fails with ENOENT if missing
    CreateNew,       // Atomically create new file exclusively; fails with EEXIST if exists
    CreateOrOpen,    // Open if exists, otherwise create
}
```

Used by `DiskManager::open_file()` and the internal write path to determine create/truncate semantics.

## EncryptionCipher

Selectable authenticated encryption cipher suite for new encrypted OIFS images.

```rust
pub enum EncryptionCipher {
    XChaCha20Poly1305 = 2,   // Context-bound XChaCha20-Poly1305 (encryption_version = 2)
    Aes256Gcm = 3,           // C2SP XAES-256-GCM + RFC 8452 AES-256-GCM-SIV (default, v3)
}
```

| Cipher | Version | Payload | Filenames |
|--------|---------|---------|-----------|
| `XChaCha20Poly1305` | 2 | Context-bound `XChaCha20-Poly1305` | Context-bound `XChaCha20-Poly1305` (SIV) |
| `Aes256Gcm` (default) | 3 | C2SP `XAES-256-GCM` | RFC 8452 `AES-256-GCM-SIV` |

**CLI:** `--cipher <aes256-gcm|xchacha20-poly1305>` (aliases accepted: `aes`, `aes256`, `v3`, `chacha`, `xchacha20`, `v2`).

Argon2id parameters (OWASP/RFC 9106): `m=65536 KiB`, `t=3`, `p=4`. Overridable via `--argon2-mem-kib`, `--argon2-time`, `--argon2-lanes`.

## AutoDefragConfig

Configuration of the background automatic defragmentation coordinator. The coordinator periodically measures fragmentation of the data area and runs an in-place defragmentation pass when it exceeds the threshold.

```rust
pub struct AutoDefragConfig {
    pub enabled: bool,                    // Whether the coordinator is running
    pub fragmentation_threshold: f64,     // Ratio (free_runs - 1) / (free_blocks - 1); 0.0 = fully contiguous, 1.0 = every block isolated; default 0.25
    pub check_interval: Duration,         // How often to measure (minimum 10 ms); default 300 s
    pub min_free_blocks: u64,             // Minimum free data blocks required before a pass (default 0)
    pub allow_journaled: bool,            // Allow defrag on WAL-enabled images (default true)
}
```

**Factory:** `AutoDefragConfig::new(threshold)` creates an enabled config with the given threshold (clamped to 0.0–1.0; `NaN` falls back to 0.25). Use `.with_check_interval()`, `.with_min_free_blocks()`, `.with_allow_journaled()` to customize.

**CLI:** `--auto-defrag[=THRESHOLD]` (default threshold 0.25), `--defrag-interval <seconds>` (default 300).

**API:** `DiskManager::set_auto_defrag_config()`, `DiskManager::auto_defrag_config()`, `OifsSession::set_auto_defrag_config()`, `OifsSession::auto_defrag_config()`.

## AutoGrowConfig

Policy controlling automatic image expansion on block or inode exhaustion. Disabled by default to preserve deterministic `AllocatorError::NoSpace` behavior.

```rust
pub struct AutoGrowConfig {
    pub enabled: bool,                    // Whether auto-grow is active
    pub growth_factor: f64,               // Multiplicative target (1.1–4.0), default 1.5
    pub min_increment_bytes: u64,         // Minimum byte increment per expansion, default 4 MiB
    pub max_size_bytes: u64,              // Optional hard upper cap in bytes (0 = unbounded)
    pub allow_relayout: bool,             // Allow online atomic re-layout when crossing bitmap/inode-table limits, default true
}
```

**Factory methods:**
- `AutoGrowConfig::disabled()` — Returns disabled config.
- `AutoGrowConfig::enabled()` — Returns enabled config with defaults (1.5×, min +4 MiB, no cap).
- `.with_growth_factor(f64)` — Sets growth factor (clamped to 1.1–4.0).
- `.with_min_increment_bytes(u64)` — Sets minimum increment.
- `.with_max_size_bytes(u64)` — Sets hard upper cap (0 = unlimited).
- `.with_allow_relayout(bool)` — Enables/disables cross-boundary re-layout.

**CLI:** `--auto-grow[=MAX_MB]` enables auto-grow with an optional hard cap in MiB (e.g., `--auto-grow=64`).
**API:** `DiskManager::set_auto_grow(config)`, `DiskManager::auto_grow_config()`, `OifsSession::set_auto_grow()`, `OifsSession::auto_grow_config()`.

When capacity is exhausted, the target block count is computed as `max(current * growth_factor, current + min_increment, required)` and clamped to `max_size_bytes` if set.

## ZstdDictRegistry

Thread-safe registry of Zstd compression/decompression dictionaries (`CDict` / `DDict`) keyed by 32-bit `dict_id` (plus level for `CDict`). Multiple dictionary revisions coexist safely for decompression while one optional `default_dict_id` governs new writes.

**Limits:** Max 64 registered dictionaries, max 256 cached `CDict`s, max 16 MiB raw dictionary size.

### Registration & Training

| Method | Description |
|--------|-------------|
| `register(dict_bytes: &[u8]) -> Result<u32>` | Validates and registers a trained Zstd dictionary; returns its `dict_id`. |
| `register_and_use_zstd_dict(dict_bytes: &[u8]) -> Result<u32>` | Registers a dictionary **and** sets it as the active default compressor. |
| `train_zstd_dict(samples, max_dict_bytes) -> Result<Vec<u8>>` | Trains a dictionary from caller-supplied sample buffers (256 B–16 MiB). |
| `train_zstd_dict_from_dir(dir_inode_id, max_dict_bytes, max_samples) -> Result<Vec<u8>>` | Trains from regular files inside a directory (skips empty, >1 MiB files; max 64 MiB corpus). |

### Default Dictionary Control

| Method | Description |
|--------|-------------|
| `set_default(dict_id: Option<u32>) -> Result<()>` | Sets (or clears with `None`) the active default compression dictionary ID. |
| `default_dict_id() -> Option<u32>` | Returns the currently active default dictionary ID. |

### Lookup & Inspection

| Method | Description |
|--------|-------------|
| `get_ddict(dict_id) -> Option<Arc<DDict>>` | Returns the `DDict` for decompression. |
| `get_raw(dict_id) -> Option<Arc<Vec<u8>>>` | Returns raw dictionary bytes (for streaming fallback). |
| `get_raw_with_hash(dict_id) -> Option<(Arc<Vec<u8>>, [u8; 32])>` | Returns raw bytes and BLAKE2b-256 content hash. |
| `registered_ids() -> Vec<u32>` | Sorted list of all registered `dict_id`s. |
| `has_any() -> bool` | Whether at least one dictionary is registered. |
| `is_subset_of(other) -> bool` | Whether every `(dict_id, hash)` in this registry exists in `other`. |

### Management

| Method | Description |
|--------|-------------|
| `unregister(dict_id) -> bool` | Removes a dictionary; clears `default_dict_id` if it pointed to it. |
| `clear()` | Removes all dictionaries and cached prepared contexts. |

### CLI Usage

- `--dict <path>` — Registers a dictionary file; the first is also set as default compressor.
- `oifs dict train --dir <path> --output <file> [--max-size <bytes>] [--max-samples <N>]` — Trains a dictionary from files in an OIFS directory.

### API Usage

```rust
// DiskManager
dm.register_zstd_dict(&bytes)?;                 // Register only
dm.register_and_use_zstd_dict(&bytes)?;         // Register + set default
dm.set_default_zstd_dict(Some(id))?;            // Switch default
dm.default_zstd_dict_id();                      // Query default
dm.unregister_zstd_dict(id);                    // Remove
dm.registered_zstd_dict_ids();                  // List
dm.clear_zstd_dicts();                          // Clear all
dm.train_zstd_dict_from_dir(dir_id, 112_640, 256)?; // Train from dir

// OifsSession (Direct mode only)
session.register_zstd_dict(&bytes)?;
session.register_and_use_zstd_dict(&bytes)?;
```

### Dictionary Compression

When a default dictionary is set, `CompressionMode::Stream` and `CompressionMode::Seekable` automatically use `CDict`-based compression at the configured level. Decompression automatically detects the `dict_id` from the frame header and looks up the matching `DDict`. If the required dictionary is not registered, reads fail with `DiskManagerError::MissingDictionary { dict_id }`.

## StorageMode

Image storage backend mode.

```rust
pub enum StorageMode {
    Mmap = 0,   // Default: memmap2::MmapMut, zero-copy
    FileIo = 1, // Pure pread/pwrite, no mmap, 16-shard 4 KiB metadata cache + 64-shard data page cache
}
```

**Resolution precedence:** API explicit > `OIFS_STORAGE_MODE` env > default `Mmap`.

**FileIo details:**
- Eliminates `SIGBUS` crashes and `unsafe` mmap hazards.
- Write-through in-memory bitmap mirrors.
- Bounded metadata block cache (16 shards × 64 blocks = 4 MiB).
- Configurable data page cache (default 32 MiB, max 4 GiB) via `OIFS_FILE_IO_CACHE_MB`.
- Streaming reads > 64 KiB bypass data cache.
- Bitmap lazy-loading threshold configurable via `OIFS_FILE_IO_LAZY_BITMAP_KB`.

**CLI:** `--no-mmap` sets `StorageMode::FileIo`.

## IoBackend

Payload read engine backend.

```rust
pub enum IoBackend {
    Mmap = 0,      // Copy from shared mapping (default)
    Pread = 1,     // Positional pread per extent
    IoUring = 2,   // Batched async via Linux io_uring (Linux ≥ 5.15, feature = io_uring)
}
```

**Resolution:** API > `OIFS_IO_BACKEND` env > default `Mmap`. Unsupported requests silently fall back to `Pread`. `IoBackend::resolve()` returns the effective backend.

## Summary of Configuration Precedence

| Setting | Highest Precedence | Lowest Precedence |
|---------|-------------------|-------------------|
| I/O Backend | `DiskManager::set_io_backend()` | Default: `Mmap` |
| Storage Mode | `DiskManager::open_with_storage_mode()` | Default: `Mmap` |
| Durability Mode | `DiskManager::set_durability_mode()` | Default: `Lazy` |
| Auto-Grow | `DiskManager::set_auto_grow()` | Default: disabled |
| Auto-Defrag | `DiskManager::set_auto_defrag_config()` | Default: disabled |
| Default Zstd Dict | `DiskManager::set_default_zstd_dict()` | None |
| Session Mode | CLI `--ipc` / `--network` | Standalone |
| Compression Mode | Per-write `CompressionMode` arg | `Auto` |
| Open Mode | Per-open `OpenMode` arg | `CreateOrOpen` |
