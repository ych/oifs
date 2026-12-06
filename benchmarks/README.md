# OIFS Phase 1 Cross-Engine Benchmarks

Standalone benchmark suite comparing **OIFS** (`StorageMode::Mmap` & `StorageMode::FileIo`, WAL enabled) against **`redb 2.6`** and **`Host FS`**.

Kept in an independent Cargo package (`benchmarks/Cargo.toml`) so external comparison dependencies (`redb`, `serde_json`, etc.) do not bloat the root `oifs` crate or CI builds.

## Run

```bash
cargo run --release --manifest-path benchmarks/Cargo.toml -- --suite all --durability both --rounds 3 --format md
```

Options:
- `--suite all|w1|w2|w3|w4|w5`
- `--durability lazy|strict|both`
- `--rounds <N>` (plus 1 warmup iteration)
- `--format md|json`

## Workloads
- **W1 (Small Values, 10,000 × 256 B)**: Batch write, 100 single-op durable commits, random point read, and actual allocated disk blocks (`st_blocks * 512`).
- **W2 (Medium Values, 2,000 × 4 KiB)**: Batch write, random read by key (`lookup` + `pinned_slice`), and random read by open handle/inode (`open_file` + `pinned_slice`).
- **W3 (Large Telemetry Values & Slices, 4 × 16 MiB)**: Raw vs `Seekable64K + Delta(8) + Zstd(1)` write, sequential full read, and 2,000 random 4 KiB slice reads.
- **W4 (Concurrent Reads)**: 1 / 4 / 8 threads × 10,000 random 4 KiB reads.
- **W5 (CoW State Fork)**: 64 MiB populated store fork (`DiskManager::clone_image` vs `std::fs::copy` vs recursive Host FS copy).

## Fairness Notes
1. **Checksum verification**: Every read computes an un-optimizable checksum fed into `std::hint::black_box`.
2. **macOS `F_FULLFSYNC` & `std::fs::copy`**: On macOS, `redb::Durability::Immediate` issues `F_FULLFSYNC`, whereas `OIFS` `DurabilityMode::Strict` and `Host FS` `sync_data` issue `fsync` / `msync(MS_SYNC)` (on Linux both use `fdatasync`). In `W5`, Rust `std::fs::copy` uses APFS `fclonefileat` on macOS (single-file CoW) vs full byte copy on Linux ext4.
3. **`Host FS [Strict]` batch sampling**: To avoid 40,000+ individual `sync_data` stalls per benchmark invocation, `W1a`/`W2a` `Host FS [Strict]` measures a 500-file `create+sync_data` sample (`ops/s` and `MB/s` scale directly) while `OIFS` and `redb` always run the full `10,000` / `2,000` batch.
