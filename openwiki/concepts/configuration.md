---
type: "Reference"
title: "Configuration & Feature Flags"
description: "Central reference for all OIFS configuration knobs: Cargo features, CLI flags, environment variables, storage modes, I/O backends, durability modes, compression modes, encryption ciphers, auto-grow, auto-defrag, Zstd dictionary registry, and session modes."
tags: ["configuration", "cli", "environment", "runtime", "storage", "compression", "durability", "defragmentation", "session", "ipc"]
verified:
  - by: openwiki/0.9.0
    at: 2026-12-26T14:30:39.595Z
sources:
  - id: openwiki-source-651d1fb6c9e49916a916ab51
    resource: repo://Cargo.toml
  - id: openwiki-source-c4c0d1a8305275c15968c047
    resource: repo://src/bin/oifs.rs
  - id: openwiki-source-f9183fa58bb2f10bacc5bd4c
    resource: repo://src/disk.rs
  - id: openwiki-source-ea9e30b0c99ad48bf309d4ab
    resource: repo://src/io_engine.rs
generated: { by: "openwiki/0.9.0", at: "2026-12-22T15:22:16.334Z" }
---

# Configuration Reference

OIFS provides multiple configuration mechanisms to tailor functionality for different use cases, from embedded systems to high-performance clusters. Configuration occurs at build time via Cargo features, at runtime via CLI flags and environment variables, and through persistent filesystem properties stored in the superblock.

This page serves as the central reference for all configuration surfaces. For architectural context, see [Architecture Overview](../architecture/overview.md). For CLI usage details, see [CLI Reference](../operations/cli_reference.md).

---

## Build-Time Features (Cargo.toml)

Optional functionality is controlled through Cargo features defined in `Cargo.toml`:

| Feature | Description | Default |
|---------|-------------|---------|
| `default` | Enables `cli` and `io_uring` features | Yes |
| `cli` | Builds the `oifs` CLI binary (requires `clap`) | Yes (via default) |
| `mcp` | Adds MCP (Model Context Protocol) server capabilities via the `oifs_mcp` binary; required for the `--network` / `-n` CLI flag | No |
| `io_uring` | Enables Linux io_uring backend for accelerated I/O (Linux-only, requires kernel ≥ 5.15 or RHEL 9.3+ backport) | Yes (via default, Linux-only) |
| `blosc2` | Enables native C-Blosc2 interop wrappers (`filters::blosc2_compress`/`blosc2_decompress`) | No |

**Always-linked dependencies (not feature-gated):**

- **Encryption**: `chacha20poly1305`, `argon2`, `zeroize`, `blake2`, `base64ct`, `poly1305`, `aes`, `aes-gcm`, `aes-gcm-siv`, `ghash`, `polyval`
- **Compression**: `zstd`
- **Core subsystems**: FUSE (`src/fuse.rs`), NFS (`src/nfs.rs`), metadata WAL/journal (`src/journal.rs`), encryption (`src/encryption.rs`), keyslot rotation (`src/keyslot.rs`), synchronization (`src/sync.rs`), compression/filters (`src/filters.rs`, `src/zstd_pool.rs`), storage engines (`src/storage.rs`)

The `io_uring` feature is conditional: it only links the `io-uring` dependency on Linux targets (`cfg(target_os = "linux")`). On other platforms or when disabled, the io_uring backend compiles to nothing and falls back to `pread`.

`rayon` is not a direct dependency. `rand` is a dev-dependency only. `kani` formal verification harnesses are enabled via `cfg(kani)` and do not require a Cargo feature.

---

## Runtime Environment Variables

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

### I/O Backend Resolution

The I/O backend selection follows this precedence:

1. Explicit request via `DiskManager::set_io_backend(IoBackend)` (API)
2. `OIFS_IO_BACKEND` environment variable (parsed case-insensitively)
3. Default: `IoBackend::Mmap`

Requested backends that are unavailable (e.g., `io_uring` on non-Linux, `io_uring` feature disabled, kernel too old, `io_uring_disabled` sysctl, seccomp-filtered container) **silently fall back** to `IoBackend::Pread`. The actual backend in use can be queried via `IoBackend::resolve()`.

**Kernel version gating:** The io_uring backend requires Linux ≥ 5.15 or a RHEL 9.3+ backport (kernel `5.14.0-362+` with `.el9` in the release string). The check is enforced by `uring_supported()` in `src/io_engine.rs` unless `OIFS_ALLOW_PRE_5_15` is set in the environment.

### Storage Mode Resolution

The storage mode selection follows this precedence:

1. Explicit request via `DiskManager::open_with_storage_mode()` or `set_default_storage_mode()` (API)
2. `OIFS_STORAGE_MODE` environment variable (parsed case-insensitively)
3. Default: `StorageMode::Mmap`

---

## CLI Flags (Global)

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

### Command-Specific Configuration

**`create`**: `--size <MB>` (default 10), `--encrypt`, `--cipher <aes256-gcm|xchacha20-poly1305>` (default `aes256-gcm`), `--journal` (enables metadata WAL), `--argon2-mem-kib`, `--argon2-time`, `--argon2-lanes`

**`put`**: `--compress`, `--no-compress`, `--chunked` (seekable 64KB), `--filter <none|delta|shuffle|both|auto>`, `--typesize <1|2|4|8>`

**`mount`**: `--backend <auto|nfs|fuse>`, `--port <u16>`, `--foreground`, `--allow-other`

**`transfer`**: `--to <path>`, `--dest <path>`, `--move`, `--overwrite`, `--to-password`, `--to-password-file`

**`defrag`**: `--mode <safe|inplace>`

---

## Storage Modes

OIFS supports two image storage backends over the exact same on-disk format:

| Mode | Description | Trade-offs |
|------|-------------|------------|
| `StorageMode::Mmap` (default) | Maps the entire `.img` container with `memmap2::MmapMut` for zero-copy memory access (40–58 GB/s on resident pages) | Fastest when data is hot; risk of `SIGBUS` on NFS/network filesystems or if the underlying file is truncated externally |
| `StorageMode::FileIo` | 100% `mmap`-free positional `pread(2)` / `pwrite(2)` I/O backed by in-memory write-through bitmaps, an in-memory WAL mirror (when journaled), and a bounded 16-shard 4 KiB metadata block cache | Eliminates `SIGBUS` crashes and `unsafe` memory-mapping hazards; all I/O strictly in Safe Rust; slight throughput overhead |

**Environment variable**: `OIFS_STORAGE_MODE` (values: `mmap`, `pread`, `file`, `file_io`, `no-mmap`, case-insensitive)

**API**: `DiskManager::open_with_storage_mode()`, `DiskManager::set_default_storage_mode()`, `OpenOptions::storage_mode()`

---

## I/O Backends

Backend used to read file payload blocks. Three backends exist:

| Backend | Mechanism | Platform | Best For |
|---------|-----------|----------|----------|
| `IoBackend::Mmap` (default) | `memcpy` out of the shared mapping | All | Hot data in page cache; lowest latency |
| `IoBackend::Pread` | One positional `pread(2)` per physically-contiguous extent | All Unix | Cold data; turns many page faults into few large syscalls with kernel read-ahead |
| `IoBackend::IoUring` | Batched asynchronous submission through a Linux `io_uring` ring | Linux ≥ 5.6, `io_uring` cargo feature | High queue depth, NVMe, concurrent multi-extent reads |

**Environment variable**: `OIFS_IO_BACKEND` (values: `mmap`, `pread`, `io_uring`/`io-uring`/`iouring`/`uring`, case-insensitive)

**Resolution**: Explicit API call → `OIFS_IO_BACKEND` env → default `Mmap`. Unavailable backends silently fall back to `Pread`.

**API**: `DiskManager::set_io_backend()`, `DiskManager::io_backend()`, `DiskManager::requested_io_backend()`, `IoBackend::resolve()`

---

## Durability Modes

Controls when and how `msync` is called on the backing memory map. Shared memory mappings (`MAP_SHARED`) write directly to the OS page cache, ensuring modifications survive application process crashes (e.g. SIGKILL). Durability policies balance power-loss resilience against write throughput.

| Mode | Behavior | Guarantees | Typical Throughput |
|------|----------|------------|-------------------|
| `Lazy` (default) | Mutations update the shared mmap and OS page cache without issuing per-mutation `msync` syscalls. | Changes are immediately visible to all processes and survive process crashes/panics. Persistence across sudden machine power loss is guaranteed on explicit `DiskManager::flush()`, upon `Drop`, or via periodic OS kernel writeback. | Up to ~45x faster write throughput in bulk operations |
| `RangeAsync` | Asynchronously flushes only the modified byte ranges via `msync(MS_ASYNC)` on each mutation, avoiding full virtual-memory address space scans while scheduling dirty pages for early writeback. | Same as Lazy but with proactive kernel writeback of dirty ranges. | Moderate overhead |
| `Strict` | Synchronously flushes modified byte ranges via `msync(MS_SYNC)` on every mutation. | Guarantees that data has reached physical storage before the mutating function returns. | Lowest throughput, highest durability |
| `LegacyWholeMmapAsync` | Asynchronously flushes the entire virtual memory map after every mutation (legacy whole-mapping flush behavior). | Full mapping flush; retained for compatibility. | High overhead |

**Range coalescing**: Both `RangeAsync` and `Strict` coalesce adjacent/overlapping dirty ranges. `RangeAsync` bridges gaps ≤ 1 MiB (`RANGE_ASYNC_GAP_BRIDGE_BYTES`); `Strict` bridges gaps ≤ 256 KiB (`STRICT_GAP_BRIDGE_BYTES`) to collapse separate bitmap/inode `msync` calls.

**API**: `DiskManager::durability_mode()`, `DiskManager::set_durability_mode()`, `OpenOptions::durability()`

---

## Compression Modes

Controls when files should be compressed using zstd. Used with `DiskManager::create_file_with_data()`, `write_data()`, and `put` CLI.

| Mode | Description |
|------|-------------|
| `CompressionMode::Always` | Always compress, regardless of file size (Stream mode) |
| `CompressionMode::Never` | Never compress |
| `CompressionMode::Auto` (default) | Auto: compress files ≥ 8KB |
| `CompressionMode::Stream { level }` | Full-file stream compression with explicit Zstd compression level (1–19, 0 = default level 3) |
| `CompressionMode::Seekable { chunk_size, level }` | Seekable chunked compression (64KB independent chunks by default); logical chunk size in bytes, Zstd compression level (recommend level 1) |

**Pre-compression filters** (applied before Zstd): `none`, `delta`, `shuffle`, `both` (delta+shuffle), `auto` (heuristic). Element sizes: 1, 2, 4, 8 bytes. See [Defragmentation Workflow](../workflows/defragmentation_workflow.md) for interaction with seekable compression.

---

## Encryption Ciphers

Selectable authenticated encryption cipher suite for **new** encrypted OIFS images. Existing encrypted images always honor the cipher stored in their SuperBlock.

| Cipher | On-Disk Version | Description |
|--------|-----------------|-------------|
| `EncryptionCipher::XChaCha20Poly1305` | 2 | Context-bound `XChaCha20-Poly1305` for payloads & filenames |
| `EncryptionCipher::Aes256Gcm` (default) | 3 | C2SP `XAES-256-GCM` for payloads + RFC 8452 `AES-256-GCM-SIV` for filenames |

**String parsing** (case-insensitive): `aes256-gcm` / `aes` / `v3` / `xaes-256-gcm` → `Aes256Gcm`; `xchacha20-poly1305` / `chacha` / `v2` → `XChaCha20Poly1305`.

**Argon2id KDF parameters** (persisted per keyslot, defaults from `encryption.rs`):
- Memory cost: 65,536 KiB (64 MiB) — `ARGON2_M_COST_KIB`
- Time cost: 3 iterations — `ARGON2_T_COST`
- Parallelism: 4 lanes — `ARGON2_P_COST`

**API**: `OpenOptions::cipher()`, `OpenOptions::argon2_params()`, `EncryptionCipher::parse()`, `Argon2Params::new()`

See [Encrypted Workflows](../workflows/encrypted_workflows.md) for keyslot management and rotation.

---

## Auto-Grow Configuration

Policy controlling automatic image growth on block or inode exhaustion. Disabled by default so fixed-capacity mounts preserve deterministic `AllocatorError::NoSpace` behavior unless opted in.

```rust
pub struct AutoGrowConfig {
    pub enabled: bool,                    // default: false
    pub growth_factor: f64,               // multiplicative target (1.1..=4.0), default: 1.5
    pub min_increment_bytes: u64,         // minimum byte increment, default: 4 MiB
    pub max_size_bytes: u64,              // optional hard upper cap (0 = unbounded), default: 0
    pub allow_relayout: bool,             // allow online atomic re-layout when crossing bitmap/inode-table limits, default: true
}
```

**CLI**: `--auto-grow[=MAX_MB]` (e.g., `--auto-grow` or `--auto-grow=64`)

**API**: `OpenOptions::auto_grow()`, `DiskManager::set_auto_grow()`, `DiskManager::auto_grow_config()`

---

## Auto-Defrag Configuration

Background automatic defragmentation coordinator. Periodically measures fragmentation of the data area and, when it exceeds a configured threshold, runs an in-place defragmentation pass. Purpose: keep large contiguous free runs available so the contiguous block allocator and seekable 64 KiB chunked compressor stop falling back to fragmented allocations.

```rust
pub struct AutoDefragConfig {
    pub enabled: bool,                          // default: false
    pub fragmentation_threshold: f64,           // ratio (free_runs - 1) / (free_blocks - 1); 0.0=contiguous, 1.0=max fragmentation; default: 0.25
    pub check_interval: Duration,               // how often to measure; minimum 10 ms; default: 300s
    pub min_free_blocks: u64,                   // minimum free blocks required before pass; default: 0
    pub allow_journaled: bool,                  // whether to run on WAL-enabled images; default: true (fully journaled & atomic)
}
```

**Validation (`sanitized()`)**: NaN threshold → 0.25; clamp threshold to [0.0, 1.0]; interval < 10 ms → 10 ms.

**CLI**: `--auto-defrag[=THRESHOLD]` (default threshold 0.25), `--defrag-interval <seconds>` (default 300)

**API**: `DiskManager::set_auto_defrag_config()`, `DiskManager::auto_defrag_config()`, `DiskManager::auto_defrag_stats()`

**Design notes**: Worker owns only `Arc<InnerLock>` (never `DiskManager`), takes inner write lock for each pass (serializes against metadata mutations), fully journaled and atomic on WAL-enabled images, daemon thread exits when manager is dropped.

---

## Zstd Dictionary Registry

Thread-safe registry of Zstd compression/decompression dictionaries (`CDict` / `DDict`) keyed by 32-bit `dict_id` (plus level for `CDict`). Multiple dictionary revisions can coexist safely for decompression while one optional active `default_dict_id` governs new writes.

**Limits**:
- Max raw dictionary size: 16 MiB (`MAX_ZSTD_DICT_BYTES`)
- Max cached dictionaries: 64 (`MAX_CACHED_DICTS`)
- Max cached `CDict`s: 256 (`MAX_CACHED_CDICTS`)

**CLI**: `--dict <path>` (can be specified multiple times; first is also set as default compressor)

**API**:
- `ZstdDictRegistry::register(dict_bytes)` → `dict_id`
- `ZstdDictRegistry::set_default(dict_id)` / `default_dict_id()`
- `ZstdDictRegistry::default_cdict(level)` → pooled `CDict`
- `ZstdDictRegistry::get_ddict(dict_id)` / `get_raw(dict_id)`
- `ZstdDictRegistry::registered_ids()`, `is_subset_of(other)`, `clear()`

---

## Session Modes

Three concurrency models for multi-process access:

| Mode | Flag | Description |
|------|------|-------------|
| **Direct** | (default) | Single-process, no IPC; full API access |
| **IPC** | `--ipc` | Local multi-process via Unix Domain Sockets in `/tmp`; Master-Proxy architecture with fenced writer lease |
| **Network** | `--network` / `-n` | Cross-machine via TCP (requires `mcp` feature); for NFS, Lustre, multi-node clusters |

**IPC/Network binding**: `--bind <addr>` (e.g., `0.0.0.0:9050`), `--allow-remote-ipc` required for non-loopback bind. IPC transport is plain TCP without TLS — only safe when tunnelled (WireGuard, IPsec, SSH port forwarding).

<!-- openwiki: broken internal link [../architecture/overview.md#concurrency-model] heading anchor "concurrency-model" does not exist in "../architecture/overview.md". Fix the href or restore the target, then delete this comment. -->
See [Architecture Overview](../architecture/overview.md#concurrency-model) for Master-Proxy details and [CLI Reference](../operations/cli_reference.md) for password resolution hierarchy.

---

## OpenOptions API (Rust)

Fluent builder for configuring and opening/creating `DiskManager` containers. Prefer over positional `DiskManager::open_*` helpers.

```rust
use oifs::prelude::*;

let dm = OpenOptions::new()
    .size_mb(32)
    .journal(true)
    .storage_mode(StorageMode::Mmap)
    .open("workspace.img")?;
```

**Configuration methods**:

| Method | Purpose |
|--------|---------|
| `size_bytes(bytes)` / `size_mb(mib)` | Initial container size when creating new image (default: 16 MiB) |
| `journal(enabled)` | Enable/disable CRC32C Metadata WAL on create (default: true) |
| `read_only(bool)` | Strictly read-only mode (`O_RDONLY`, shared lock, zero writes) |
| `password(pwd)` | Passphrase for encrypted images (redacted from Debug, zeroized on drop) |
| `cipher(EncryptionCipher)` | AEAD cipher suite for new encrypted images (default: `Aes256Gcm`) |
| `argon2_params(Argon2Params)` | Persisted Argon2id parameters for new encrypted images |
| `storage_mode(StorageMode)` | Backing storage engine (`Mmap` or `FileIo`) |
| `durability(DurabilityMode)` | Override durability policy after opening (read-write only) |
| `auto_grow(AutoGrowConfig)` | Apply auto-grow policy after opening (read-write only) |
| `open(path)` | Open existing or create new image per configured options |

**Password handling**: Any password supplied via `password()` is redacted from `fmt::Debug` output and zeroed from memory when the options value is dropped.

---

## Summary: Configuration Precedence

| Layer | Mechanism | Scope |
|-------|-----------|-------|
| Build | Cargo features | Binary capabilities |
| Process | Environment variables | Default behaviors |
| Process | `set_default_storage_mode()` API | Default storage mode |
| Mount | CLI flags / `OpenOptions` | Per-mount configuration |
| Persistent | Superblock fields | Cipher, journal, encryption version, feature flags |
| Runtime | `DiskManager::set_*()` methods | Live policy changes |

Cross-references: [Architecture Overview](../architecture/overview.md) · [CLI Reference](../operations/cli_reference.md) · [Defragmentation Workflow](../workflows/defragmentation_workflow.md) · [Encrypted Workflows](../workflows/encrypted_workflows.md)
