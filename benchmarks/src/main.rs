mod engines;
mod shared_bench;
mod stats;

use engines::{BUCKET_COUNT, HostFsEngine, OifsEngine, OifsKvEngine, RedbEngine, make_key_name};
use oifs::disk::CompressionMode;
use oifs::{DiskManager, FilterConfig, KvOptions, StorageMode};
use redb::TableDefinition;
use stats::{
    BenchDurability, BenchRow, XorShift64, compute_percentiles, copy_dir_recursive,
    disk_usage_bytes, gen_code_like, gen_telemetry_f64, median_f64, verify_checksum,
};
use std::hint::black_box;
use std::sync::Arc;
use std::thread;
use std::time::Instant;
use tempfile::TempDir;

const KV_TABLE: TableDefinition<&str, &[u8]> = TableDefinition::new("kv");

#[derive(Clone, Copy, PartialEq, Eq)]
enum OutputFormat {
    Markdown,
    Json,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum SuiteFilter {
    All,
    W1,
    W2,
    W3,
    W4,
    W5,
    W6,
    W7,
}

struct CliArgs {
    suite: SuiteFilter,
    durabilities: Vec<BenchDurability>,
    rounds: usize,
    format: OutputFormat,
}

fn parse_args() -> CliArgs {
    let args: Vec<String> = std::env::args().collect();
    let mut suite = SuiteFilter::All;
    let mut durabilities = vec![BenchDurability::Lazy, BenchDurability::Strict];
    let mut rounds = 3usize;
    let mut format = OutputFormat::Markdown;

    let mut i = 1;
    while i < args.len() {
        match args[i].as_str() {
            "--suite" if i + 1 < args.len() => {
                i += 1;
                suite = match args[i].as_str() {
                    "all" => SuiteFilter::All,
                    "w1" => SuiteFilter::W1,
                    "w2" => SuiteFilter::W2,
                    "w3" => SuiteFilter::W3,
                    "w4" => SuiteFilter::W4,
                    "w5" => SuiteFilter::W5,
                    "w6" => SuiteFilter::W6,
                    "w7" => SuiteFilter::W7,
                    other => panic!("Unknown --suite '{other}' (expected all|w1|w2|w3|w4|w5|w6|w7)"),
                };
            }
            "--durability" if i + 1 < args.len() => {
                i += 1;
                durabilities = match args[i].as_str() {
                    "lazy" => vec![BenchDurability::Lazy],
                    "strict" => vec![BenchDurability::Strict],
                    "both" => vec![BenchDurability::Lazy, BenchDurability::Strict],
                    other => panic!("Unknown --durability '{other}' (expected lazy|strict|both)"),
                };
            }
            "--rounds" if i + 1 < args.len() => {
                i += 1;
                rounds = args[i].parse::<usize>().expect("invalid --rounds integer").max(1);
            }
            "--format" if i + 1 < args.len() => {
                i += 1;
                format = match args[i].as_str() {
                    "md" | "markdown" => OutputFormat::Markdown,
                    "json" => OutputFormat::Json,
                    other => panic!("Unknown --format '{other}' (expected md|json)"),
                };
            }
            "--help" | "-h" => {
                eprintln!(
                    "Usage: oifs-bench [--suite all|w1|w2|w3|w4|w5|w6|w7] [--durability lazy|strict|both] [--rounds N] [--format md|json]"
                );
                std::process::exit(0);
            }
            other => panic!("Unknown argument '{other}'"),
        }
        i += 1;
    }

    CliArgs {
        suite,
        durabilities,
        rounds,
        format,
    }
}

fn make_keys(count: usize) -> Vec<(usize, String)> {
    (0..count)
        .map(|i| {
            // Simple multiplicative hash to spread keys across 64 buckets.
            let bucket = (i.wrapping_mul(0x9E37_79B9_7F4A_7C15) >> 58) & (BUCKET_COUNT - 1);
            (bucket, make_key_name(i))
        })
        .collect()
}

#[allow(clippy::too_many_arguments)]
fn build_row(
    workload: &str,
    durability: &str,
    engine: &str,
    ops: usize,
    total_bytes: u64,
    mut round_ms: Vec<f64>,
    mut per_op_ns: Vec<u64>,
    disk_bytes: Option<u64>,
    notes: &str,
) -> BenchRow {
    let median_ms = median_f64(&mut round_ms);
    let secs = (median_ms / 1000.0).max(1e-9);
    let ops_per_sec = ops as f64 / secs;
    let mb_per_sec = (total_bytes as f64 / (1024.0 * 1024.0)) / secs;
    let pct = compute_percentiles(&mut per_op_ns);
    BenchRow {
        workload: workload.to_string(),
        durability: durability.to_string(),
        engine: engine.to_string(),
        ops,
        total_bytes,
        median_ms,
        ops_per_sec,
        mb_per_sec,
        p50_us: pct.as_ref().map(|p| p.p50_us),
        p95_us: pct.as_ref().map(|p| p.p95_us),
        p99_us: pct.as_ref().map(|p| p.p99_us),
        disk_mib: disk_bytes.map(|b| b as f64 / (1024.0 * 1024.0)),
        notes: notes.to_string(),
    }
}

fn run_w1_small_values(
    durability: BenchDurability,
    rounds: usize,
    rows: &mut Vec<BenchRow>,
) -> Result<(), Box<dyn std::error::Error>> {
    const N: usize = 10_000;
    const VAL_SIZE: usize = 256;
    const SINGLE_N: usize = 100;
    let keys = make_keys(N);
    let payloads: Vec<Vec<u8>> = (0..N).map(|i| gen_code_like(i as u64 + 1, VAL_SIZE)).collect();
    let total_bytes = (N * VAL_SIZE) as u64;
    let dur_str = durability.as_str();

    // Pre-generate random lookup order
    let mut rng = XorShift64::new(0x1111_2222_3333_4444);
    let lookup_indices: Vec<usize> = (0..N).map(|_| rng.next_usize(N)).collect();

    // Helper closure over engine kinds for W1a (batch put), W1b (single commit put), W1c (random point read)
    for (engine_name, mode_opt) in [
        ("OIFS (Mmap)", Some(StorageMode::Mmap)),
        ("OIFS (FileIo)", Some(StorageMode::FileIo)),
    ] {
        let mode = mode_opt.unwrap();
        let mut batch_ms = Vec::with_capacity(rounds);
        let mut read_ms = Vec::with_capacity(rounds);
        let mut last_read_samples = Vec::with_capacity(N);
        let mut disk_bytes = 0u64;

        for r in 0..=rounds {
            let dir = TempDir::new()?;
            let img_path = dir.path().join("w1.img");
            let eng = OifsEngine::open(&img_path, 96 * 1024 * 1024, mode, durability)?;

            let t0 = Instant::now();
            eng.batch_put_raw(&keys, &payloads)?;
            let elapsed_batch = t0.elapsed().as_secs_f64() * 1000.0;

            let mut acc_ck = 0u64;
            let mut op_samples = if r == rounds { Vec::with_capacity(N) } else { Vec::new() };
            let t1 = Instant::now();
            {
                let session = eng.begin_read();
                for &idx in &lookup_indices {
                    let (b, ref name) = keys[idx];
                    let op_t = Instant::now();
                    acc_ck ^= eng.read_by_key_with_session(&session, b, name, verify_checksum)?;
                    if r == rounds {
                        op_samples.push(op_t.elapsed().as_nanos() as u64);
                    }
                }
            }
            black_box(acc_ck);
            let elapsed_read = t1.elapsed().as_secs_f64() * 1000.0;

            drop(eng);
            let used = disk_usage_bytes(&img_path);

            if r > 0 {
                batch_ms.push(elapsed_batch);
                read_ms.push(elapsed_read);
                disk_bytes = used;
                if r == rounds {
                    last_read_samples = op_samples;
                }
            }
        }

        // Single-commit put (W1b)
        let mut single_ms = Vec::with_capacity(rounds);
        let mut single_samples = Vec::with_capacity(SINGLE_N);
        for r in 0..=rounds {
            let dir = TempDir::new()?;
            let img_path = dir.path().join("w1_single.img");
            let eng = OifsEngine::open(&img_path, 32 * 1024 * 1024, mode, durability)?;
            let mut op_samples = if r == rounds { Vec::with_capacity(SINGLE_N) } else { Vec::new() };
            let t0 = Instant::now();
            for i in 0..SINGLE_N {
                let (b, ref name) = keys[i];
                let op_t = Instant::now();
                eng.single_put_raw(b, name, &payloads[i])?;
                if r == rounds {
                    op_samples.push(op_t.elapsed().as_nanos() as u64);
                }
            }
            let ms = t0.elapsed().as_secs_f64() * 1000.0;
            if r > 0 {
                single_ms.push(ms);
                if r == rounds {
                    single_samples = op_samples;
                }
            }
        }

        rows.push(build_row(
            "W1a Batch Put (10k x 256B)",
            dur_str,
            engine_name,
            N,
            total_bytes,
            batch_ms,
            Vec::new(),
            Some(disk_bytes),
            "1 WriteBatch (chunked WAL); 1 x 4KiB block/file",
        ));
        rows.push(build_row(
            "W1b Single Put (100 x 256B)",
            dur_str,
            engine_name,
            SINGLE_N,
            (SINGLE_N * VAL_SIZE) as u64,
            single_ms,
            single_samples,
            None,
            if matches!(durability, BenchDurability::Strict) {
                "1 WAL commit/op (sync_data)"
            } else {
                "1 WAL commit/op (Lazy)"
            },
        ));
        rows.push(build_row(
            "W1c Random Point Read (10k x 256B)",
            dur_str,
            engine_name,
            N,
            total_bytes,
            read_ms,
            last_read_samples,
            None,
            "ReadSession + lookup + pinned_slice zero-copy",
        ));
    }

    // OIFS-KV (Mmap & FileIo) for W1
    for (engine_name, mode) in [
        ("OIFS-KV (Mmap)", StorageMode::Mmap),
        ("OIFS-KV (FileIo)", StorageMode::FileIo),
    ] {
        let mut batch_ms = Vec::with_capacity(rounds);
        let mut read_ms = Vec::with_capacity(rounds);
        let mut last_read_samples = Vec::with_capacity(N);
        let mut disk_bytes = 0u64;

        for r in 0..=rounds {
            let dir = TempDir::new()?;
            let img_path = dir.path().join("w1_kv.img");
            let eng = OifsKvEngine::open(
                &img_path,
                16 * 1024 * 1024,
                mode,
                durability,
                KvOptions::default(),
            )?;

            let t0 = Instant::now();
            eng.batch_put(&keys, &payloads)?;
            let elapsed_batch = t0.elapsed().as_secs_f64() * 1000.0;

            let mut acc_ck = 0u64;
            let mut op_samples = if r == rounds { Vec::with_capacity(N) } else { Vec::new() };
            let t1 = Instant::now();
            {
                let rs = eng.begin_read();
                for &idx in &lookup_indices {
                    let op_t = Instant::now();
                    let val = rs.get_pinned(keys[idx].1.as_bytes())?.unwrap();
                    acc_ck ^= verify_checksum(val.as_slice());
                    if r == rounds {
                        op_samples.push(op_t.elapsed().as_nanos() as u64);
                    }
                }
            }
            black_box(acc_ck);
            let elapsed_read = t1.elapsed().as_secs_f64() * 1000.0;

            drop(eng);
            let used = disk_usage_bytes(&img_path);
            if r > 0 {
                batch_ms.push(elapsed_batch);
                read_ms.push(elapsed_read);
                disk_bytes = used;
                if r == rounds {
                    last_read_samples = op_samples;
                }
            }
        }

        let mut single_ms = Vec::with_capacity(rounds);
        let mut single_samples = Vec::with_capacity(SINGLE_N);
        for r in 0..=rounds {
            let dir = TempDir::new()?;
            let img_path = dir.path().join("w1_kv_single.img");
            let eng = OifsKvEngine::open(
                &img_path,
                16 * 1024 * 1024,
                mode,
                durability,
                KvOptions::default(),
            )?;
            let mut op_samples = if r == rounds { Vec::with_capacity(SINGLE_N) } else { Vec::new() };
            let t0 = Instant::now();
            for i in 0..SINGLE_N {
                let op_t = Instant::now();
                eng.single_put(&keys[i].1, &payloads[i])?;
                if r == rounds {
                    op_samples.push(op_t.elapsed().as_nanos() as u64);
                }
            }
            let ms = t0.elapsed().as_secs_f64() * 1000.0;
            if r > 0 {
                single_ms.push(ms);
                if r == rounds {
                    single_samples = op_samples;
                }
            }
        }

        rows.push(build_row(
            "W1a Batch Put (10k x 256B)",
            dur_str,
            engine_name,
            N,
            total_bytes,
            batch_ms,
            Vec::new(),
            Some(disk_bytes),
            "Sorted 4KiB SST direct-flush (inline values + Bloom + Fence)",
        ));
        rows.push(build_row(
            "W1b Single Put (100 x 256B)",
            dur_str,
            engine_name,
            SINGLE_N,
            (SINGLE_N * VAL_SIZE) as u64,
            single_ms,
            single_samples,
            None,
            if matches!(durability, BenchDurability::Strict) {
                "KVWL WAL append + Strict OIFS WAL sync"
            } else {
                "KVWL WAL append (Lazy)"
            },
        ));
        rows.push(build_row(
            "W1c Random Point Read (10k x 256B)",
            dur_str,
            engine_name,
            N,
            total_bytes,
            read_ms,
            last_read_samples,
            None,
            "Fence binary search + pinned_slice 0-copy in-block search",
        ));
    }

    // redb for W1
    {
        let mut batch_ms = Vec::with_capacity(rounds);
        let mut read_ms = Vec::with_capacity(rounds);
        let mut last_read_samples = Vec::with_capacity(N);
        let mut disk_bytes = 0u64;

        for r in 0..=rounds {
            let dir = TempDir::new()?;
            let db_path = dir.path().join("w1.redb");
            let eng = RedbEngine::open(&db_path, durability)?;

            let t0 = Instant::now();
            eng.batch_put(&keys, &payloads)?;
            let elapsed_batch = t0.elapsed().as_secs_f64() * 1000.0;

            let mut acc_ck = 0u64;
            let mut op_samples = if r == rounds { Vec::with_capacity(N) } else { Vec::new() };
            let t1 = Instant::now();
            {
                let rtx = eng.db.begin_read()?;
                let table = rtx.open_table(KV_TABLE)?;
                for &idx in &lookup_indices {
                    let op_t = Instant::now();
                    let guard = table.get(keys[idx].1.as_str())?.unwrap();
                    acc_ck ^= verify_checksum(guard.value());
                    if r == rounds {
                        op_samples.push(op_t.elapsed().as_nanos() as u64);
                    }
                }
            }
            black_box(acc_ck);
            let elapsed_read = t1.elapsed().as_secs_f64() * 1000.0;

            drop(eng);
            let used = disk_usage_bytes(&db_path);
            if r > 0 {
                batch_ms.push(elapsed_batch);
                read_ms.push(elapsed_read);
                disk_bytes = used;
                if r == rounds {
                    last_read_samples = op_samples;
                }
            }
        }

        let mut single_ms = Vec::with_capacity(rounds);
        let mut single_samples = Vec::with_capacity(SINGLE_N);
        for r in 0..=rounds {
            let dir = TempDir::new()?;
            let db_path = dir.path().join("w1_single.redb");
            let eng = RedbEngine::open(&db_path, durability)?;
            let mut op_samples = if r == rounds { Vec::with_capacity(SINGLE_N) } else { Vec::new() };
            let t0 = Instant::now();
            for i in 0..SINGLE_N {
                let op_t = Instant::now();
                eng.single_put(&keys[i].1, &payloads[i])?;
                if r == rounds {
                    op_samples.push(op_t.elapsed().as_nanos() as u64);
                }
            }
            let ms = t0.elapsed().as_secs_f64() * 1000.0;
            if r > 0 {
                single_ms.push(ms);
                if r == rounds {
                    single_samples = op_samples;
                }
            }
        }

        rows.push(build_row(
            "W1a Batch Put (10k x 256B)",
            dur_str,
            "redb 2.6",
            N,
            total_bytes,
            batch_ms,
            Vec::new(),
            Some(disk_bytes),
            "1 CoW B-tree tx; packed leaf pages",
        ));
        rows.push(build_row(
            "W1b Single Put (100 x 256B)",
            dur_str,
            "redb 2.6",
            SINGLE_N,
            (SINGLE_N * VAL_SIZE) as u64,
            single_ms,
            single_samples,
            None,
            if matches!(durability, BenchDurability::Strict) {
                "Immediate (F_FULLFSYNC on macOS)"
            } else {
                "Durability::None"
            },
        ));
        rows.push(build_row(
            "W1c Random Point Read (10k x 256B)",
            dur_str,
            "redb 2.6",
            N,
            total_bytes,
            read_ms,
            last_read_samples,
            None,
            "begin_read + B-tree get()",
        ));
    }

    // Host FS for W1
    {
        let mut batch_ms = Vec::with_capacity(rounds);
        let mut read_ms = Vec::with_capacity(rounds);
        let mut last_read_samples = Vec::with_capacity(N);
        let mut disk_bytes = 0u64;
        let strict_sample = matches!(durability, BenchDurability::Strict);
        let batch_n = if strict_sample { 500 } else { N };

        for r in 0..=rounds {
            let dir = TempDir::new()?;
            let eng = HostFsEngine::open(dir.path(), durability)?;

            let t0 = Instant::now();
            eng.batch_put(&keys[..batch_n], &payloads[..batch_n])?;
            let elapsed_batch = t0.elapsed().as_secs_f64() * 1000.0;

            if batch_n < N {
                let lazy_eng = HostFsEngine::open(dir.path(), BenchDurability::Lazy)?;
                lazy_eng.batch_put(&keys[batch_n..], &payloads[batch_n..])?;
            }

            let mut acc_ck = 0u64;
            let mut buf = Vec::with_capacity(VAL_SIZE);
            let mut op_samples = if r == rounds { Vec::with_capacity(N) } else { Vec::new() };
            let t1 = Instant::now();
            for &idx in &lookup_indices {
                let (b, ref name) = keys[idx];
                let p = eng.entry_path(b, name);
                let op_t = Instant::now();
                eng.read_all_into(&p, &mut buf)?;
                acc_ck ^= verify_checksum(&buf);
                if r == rounds {
                    op_samples.push(op_t.elapsed().as_nanos() as u64);
                }
            }
            black_box(acc_ck);
            let elapsed_read = t1.elapsed().as_secs_f64() * 1000.0;
            let used = disk_usage_bytes(dir.path());
            if r > 0 {
                batch_ms.push(elapsed_batch);
                read_ms.push(elapsed_read);
                disk_bytes = used;
                if r == rounds {
                    last_read_samples = op_samples;
                }
            }
        }

        let mut single_ms = Vec::with_capacity(rounds);
        let mut single_samples = Vec::with_capacity(SINGLE_N);
        for r in 0..=rounds {
            let dir = TempDir::new()?;
            let eng = HostFsEngine::open(dir.path(), durability)?;
            let mut op_samples = if r == rounds { Vec::with_capacity(SINGLE_N) } else { Vec::new() };
            let t0 = Instant::now();
            for i in 0..SINGLE_N {
                let (b, ref name) = keys[i];
                let op_t = Instant::now();
                eng.put_one(b, name, &payloads[i])?;
                if r == rounds {
                    op_samples.push(op_t.elapsed().as_nanos() as u64);
                }
            }
            let ms = t0.elapsed().as_secs_f64() * 1000.0;
            if r > 0 {
                single_ms.push(ms);
                if r == rounds {
                    single_samples = op_samples;
                }
            }
        }

        rows.push(build_row(
            "W1a Batch Put (10k x 256B)",
            dur_str,
            "Host FS",
            batch_n,
            (batch_n * VAL_SIZE) as u64,
            batch_ms,
            Vec::new(),
            Some(disk_bytes),
            if strict_sample {
                "500 individual create+sync_data sample (full 10k takes ~37s/round)"
            } else {
                "10k individual open+write (buffered)"
            },
        ));
        rows.push(build_row(
            "W1b Single Put (100 x 256B)",
            dur_str,
            "Host FS",
            SINGLE_N,
            (SINGLE_N * VAL_SIZE) as u64,
            single_ms,
            single_samples,
            None,
            if matches!(durability, BenchDurability::Strict) {
                "create+write+sync_data"
            } else {
                "create+write (OS pagecache)"
            },
        ));
        rows.push(build_row(
            "W1c Random Point Read (10k x 256B)",
            dur_str,
            "Host FS",
            N,
            total_bytes,
            read_ms,
            last_read_samples,
            None,
            "open+read+close syscall per lookup",
        ));
    }

    Ok(())
}

fn run_w2_medium_values(
    durability: BenchDurability,
    rounds: usize,
    rows: &mut Vec<BenchRow>,
) -> Result<(), Box<dyn std::error::Error>> {
    const N: usize = 2_000;
    const READ_N: usize = 10_000;
    const VAL_SIZE: usize = 4096;
    let keys = make_keys(N);
    let payloads: Vec<Vec<u8>> = (0..N).map(|i| gen_code_like(i as u64 + 10_001, VAL_SIZE)).collect();
    let total_write_bytes = (N * VAL_SIZE) as u64;
    let total_read_bytes = (READ_N * VAL_SIZE) as u64;
    let dur_str = durability.as_str();

    let mut rng = XorShift64::new(0x5555_6666_7777_8888);
    let lookup_indices: Vec<usize> = (0..READ_N).map(|_| rng.next_usize(N)).collect();

    for (engine_name, mode) in [
        ("OIFS (Mmap)", StorageMode::Mmap),
        ("OIFS (FileIo)", StorageMode::FileIo),
    ] {
        let mut batch_ms = Vec::with_capacity(rounds);
        let mut read_key_ms = Vec::with_capacity(rounds);
        let mut read_ino_ms = Vec::with_capacity(rounds);
        let mut last_key_samples = Vec::with_capacity(READ_N);
        let mut last_ino_samples = Vec::with_capacity(READ_N);
        let mut disk_bytes = 0u64;

        for r in 0..=rounds {
            let dir = TempDir::new()?;
            let img_path = dir.path().join("w2.img");
            let eng = OifsEngine::open(&img_path, 48 * 1024 * 1024, mode, durability)?;

            let t0 = Instant::now();
            let inodes = eng.batch_put_raw(&keys, &payloads)?;
            let elapsed_batch = t0.elapsed().as_secs_f64() * 1000.0;

            let mut acc_ck = 0u64;
            let mut key_samples = if r == rounds { Vec::with_capacity(READ_N) } else { Vec::new() };
            let t1 = Instant::now();
            {
                let session = eng.begin_read();
                for &idx in &lookup_indices {
                    let (b, ref name) = keys[idx];
                    let op_t = Instant::now();
                    acc_ck ^= eng.read_by_key_with_session(&session, b, name, verify_checksum)?;
                    if r == rounds {
                        key_samples.push(op_t.elapsed().as_nanos() as u64);
                    }
                }
            }
            black_box(acc_ck);
            let elapsed_read_key = t1.elapsed().as_secs_f64() * 1000.0;

            let mut scratch = vec![0u8; VAL_SIZE];
            let mut acc_ino = 0u64;
            let mut ino_samples = if r == rounds { Vec::with_capacity(READ_N) } else { Vec::new() };
            let t2 = Instant::now();
            {
                let session = eng.begin_read();
                for &idx in &lookup_indices {
                    let op_t = Instant::now();
                    acc_ino ^= OifsEngine::read_slice_by_inode(
                        &session,
                        inodes[idx],
                        0,
                        VAL_SIZE,
                        &mut scratch,
                        verify_checksum,
                    )?;
                    if r == rounds {
                        ino_samples.push(op_t.elapsed().as_nanos() as u64);
                    }
                }
            }
            black_box(acc_ino);
            let elapsed_read_ino = t2.elapsed().as_secs_f64() * 1000.0;

            drop(eng);
            let used = disk_usage_bytes(&img_path);
            if r > 0 {
                batch_ms.push(elapsed_batch);
                read_key_ms.push(elapsed_read_key);
                read_ino_ms.push(elapsed_read_ino);
                disk_bytes = used;
                if r == rounds {
                    last_key_samples = key_samples;
                    last_ino_samples = ino_samples;
                }
            }
        }

        rows.push(build_row(
            "W2a Batch Put (2k x 4KiB)",
            dur_str,
            engine_name,
            N,
            total_write_bytes,
            batch_ms,
            Vec::new(),
            Some(disk_bytes),
            "1 WriteBatch (chunked WAL)",
        ));
        rows.push(build_row(
            "W2b Rand Read by Key (10k x 4KiB)",
            dur_str,
            engine_name,
            READ_N,
            total_read_bytes,
            read_key_ms,
            last_key_samples,
            None,
            "lookup + open_file + pinned_slice",
        ));
        rows.push(build_row(
            "W2c Rand Read by Handle/Inode (10k x 4KiB)",
            dur_str,
            engine_name,
            READ_N,
            total_read_bytes,
            read_ino_ms,
            last_ino_samples,
            None,
            "open_file(inode) + pinned_slice zero-copy",
        ));
    }

    // OIFS-KV (Mmap & FileIo) for W2 (4 KiB values -> separated blob inodes)
    for (engine_name, mode) in [
        ("OIFS-KV (Mmap)", StorageMode::Mmap),
        ("OIFS-KV (FileIo)", StorageMode::FileIo),
    ] {
        let mut batch_ms = Vec::with_capacity(rounds);
        let mut read_ms = Vec::with_capacity(rounds);
        let mut last_samples = Vec::with_capacity(READ_N);
        let mut disk_bytes = 0u64;

        for r in 0..=rounds {
            let dir = TempDir::new()?;
            let img_path = dir.path().join("w2_kv.img");
            let eng = OifsKvEngine::open(
                &img_path,
                48 * 1024 * 1024,
                mode,
                durability,
                KvOptions::default(),
            )?;

            let t0 = Instant::now();
            eng.batch_put(&keys, &payloads)?;
            eng.kv.flush()?;
            let elapsed_batch = t0.elapsed().as_secs_f64() * 1000.0;

            let mut acc_ck = 0u64;
            let mut op_samples = if r == rounds { Vec::with_capacity(READ_N) } else { Vec::new() };
            let t1 = Instant::now();
            {
                let rs = eng.begin_read();
                for &idx in &lookup_indices {
                    let op_t = Instant::now();
                    let val = rs.get_pinned(keys[idx].1.as_bytes())?.unwrap();
                    acc_ck ^= verify_checksum(val.as_slice());
                    if r == rounds {
                        op_samples.push(op_t.elapsed().as_nanos() as u64);
                    }
                }
            }
            black_box(acc_ck);
            let elapsed_read = t1.elapsed().as_secs_f64() * 1000.0;

            drop(eng);
            let used = disk_usage_bytes(&img_path);
            if r > 0 {
                batch_ms.push(elapsed_batch);
                read_ms.push(elapsed_read);
                disk_bytes = used;
                if r == rounds {
                    last_samples = op_samples;
                }
            }
        }

        rows.push(build_row(
            "W2a Batch Put (2k x 4KiB)",
            dur_str,
            engine_name,
            N,
            total_write_bytes,
            batch_ms,
            Vec::new(),
            Some(disk_bytes),
            "WiscKey blobs (1 WriteBatch) + SST BlobRef flush",
        ));
        rows.push(build_row(
            "W2b Rand Read by Key (10k x 4KiB)",
            dur_str,
            engine_name,
            READ_N,
            total_read_bytes,
            read_ms,
            last_samples,
            None,
            "SST BlobRef -> blob pinned_slice zero-copy",
        ));
    }

    // redb for W2
    {
        let mut batch_ms = Vec::with_capacity(rounds);
        let mut read_ms = Vec::with_capacity(rounds);
        let mut last_samples = Vec::with_capacity(READ_N);
        let mut disk_bytes = 0u64;

        for r in 0..=rounds {
            let dir = TempDir::new()?;
            let db_path = dir.path().join("w2.redb");
            let eng = RedbEngine::open(&db_path, durability)?;

            let t0 = Instant::now();
            eng.batch_put(&keys, &payloads)?;
            let elapsed_batch = t0.elapsed().as_secs_f64() * 1000.0;

            let mut acc_ck = 0u64;
            let mut op_samples = if r == rounds { Vec::with_capacity(READ_N) } else { Vec::new() };
            let t1 = Instant::now();
            {
                let rtx = eng.db.begin_read()?;
                let table = rtx.open_table(KV_TABLE)?;
                for &idx in &lookup_indices {
                    let op_t = Instant::now();
                    let guard = table.get(keys[idx].1.as_str())?.unwrap();
                    acc_ck ^= verify_checksum(guard.value());
                    if r == rounds {
                        op_samples.push(op_t.elapsed().as_nanos() as u64);
                    }
                }
            }
            black_box(acc_ck);
            let elapsed_read = t1.elapsed().as_secs_f64() * 1000.0;

            drop(eng);
            let used = disk_usage_bytes(&db_path);
            if r > 0 {
                batch_ms.push(elapsed_batch);
                read_ms.push(elapsed_read);
                disk_bytes = used;
                if r == rounds {
                    last_samples = op_samples;
                }
            }
        }

        rows.push(build_row(
            "W2a Batch Put (2k x 4KiB)",
            dur_str,
            "redb 2.6",
            N,
            total_write_bytes,
            batch_ms,
            Vec::new(),
            Some(disk_bytes),
            "1 CoW B-tree tx",
        ));
        rows.push(build_row(
            "W2b Rand Read by Key (10k x 4KiB)",
            dur_str,
            "redb 2.6",
            READ_N,
            total_read_bytes,
            read_ms,
            last_samples,
            None,
            "begin_read + B-tree get()",
        ));
    }

    // Host FS for W2
    {
        let mut batch_ms = Vec::with_capacity(rounds);
        let mut read_ms = Vec::with_capacity(rounds);
        let mut last_samples = Vec::with_capacity(READ_N);
        let mut disk_bytes = 0u64;
        let strict_sample = matches!(durability, BenchDurability::Strict);
        let batch_n = if strict_sample { 500 } else { N };

        for r in 0..=rounds {
            let dir = TempDir::new()?;
            let eng = HostFsEngine::open(dir.path(), durability)?;

            let t0 = Instant::now();
            eng.batch_put(&keys[..batch_n], &payloads[..batch_n])?;
            let elapsed_batch = t0.elapsed().as_secs_f64() * 1000.0;

            if batch_n < N {
                let lazy_eng = HostFsEngine::open(dir.path(), BenchDurability::Lazy)?;
                lazy_eng.batch_put(&keys[batch_n..], &payloads[batch_n..])?;
            }

            let mut acc_ck = 0u64;
            let mut buf = Vec::with_capacity(VAL_SIZE);
            let mut op_samples = if r == rounds { Vec::with_capacity(READ_N) } else { Vec::new() };
            let t1 = Instant::now();
            for &idx in &lookup_indices {
                let (b, ref name) = keys[idx];
                let p = eng.entry_path(b, name);
                let op_t = Instant::now();
                eng.read_all_into(&p, &mut buf)?;
                acc_ck ^= verify_checksum(&buf);
                if r == rounds {
                    op_samples.push(op_t.elapsed().as_nanos() as u64);
                }
            }
            black_box(acc_ck);
            let elapsed_read = t1.elapsed().as_secs_f64() * 1000.0;
            let used = disk_usage_bytes(dir.path());
            if r > 0 {
                batch_ms.push(elapsed_batch);
                read_ms.push(elapsed_read);
                disk_bytes = used;
                if r == rounds {
                    last_samples = op_samples;
                }
            }
        }

        rows.push(build_row(
            "W2a Batch Put (2k x 4KiB)",
            dur_str,
            "Host FS",
            batch_n,
            (batch_n * VAL_SIZE) as u64,
            batch_ms,
            Vec::new(),
            Some(disk_bytes),
            if strict_sample {
                "500 individual create+sync_data sample (full 2k takes ~7.4s/round)"
            } else {
                "2k individual create+write"
            },
        ));
        rows.push(build_row(
            "W2b Rand Read by Key (10k x 4KiB)",
            dur_str,
            "Host FS",
            READ_N,
            total_read_bytes,
            read_ms,
            last_samples,
            None,
            "open+read+close syscall per lookup",
        ));
    }

    Ok(())
}

fn run_w3_large_values_and_slices(
    durability: BenchDurability,
    rounds: usize,
    rows: &mut Vec<BenchRow>,
) -> Result<(), Box<dyn std::error::Error>> {
    const FILES: usize = 4;
    const FILE_SIZE: usize = 16 * 1024 * 1024;
    const SLICE_LEN: usize = 4096;
    const SLICE_OPS: usize = 2_000;
    let total_full_bytes = (FILES * FILE_SIZE) as u64;
    let total_slice_bytes = (SLICE_OPS * SLICE_LEN) as u64;
    let dur_str = durability.as_str();

    let keys = make_keys(FILES);
    let payloads: Vec<Vec<u8>> = (0..FILES)
        .map(|i| gen_telemetry_f64(i as u64 + 1, FILE_SIZE))
        .collect();

    let mut rng = XorShift64::new(0xAAAA_BBBB_CCCC_DDDD);
    let max_off = (FILE_SIZE - SLICE_LEN) / 4096;
    let slice_queries: Vec<(usize, u64)> = (0..SLICE_OPS)
        .map(|_| (rng.next_usize(FILES), (rng.next_usize(max_off) * 4096) as u64))
        .collect();

    // OIFS Raw (Mmap & FileIo) + OIFS Seekable64K + Delta(8) (Mmap)
    for (engine_name, mode, compressed) in [
        ("OIFS (Mmap raw)", StorageMode::Mmap, false),
        ("OIFS (FileIo raw)", StorageMode::FileIo, false),
        ("OIFS (Mmap Seek64K+Delta)", StorageMode::Mmap, true),
    ] {
        let mut write_ms = Vec::with_capacity(rounds);
        let mut seq_ms = Vec::with_capacity(rounds);
        let mut slice_ms = Vec::with_capacity(rounds);
        let mut last_slice_samples = Vec::with_capacity(SLICE_OPS);
        let mut disk_bytes = 0u64;

        for r in 0..=rounds {
            let dir = TempDir::new()?;
            let img_path = dir.path().join("w3.img");
            let eng = OifsEngine::open(&img_path, 128 * 1024 * 1024, mode, durability)?;

            let t0 = Instant::now();
            let inodes = if compressed {
                eng.batch_put_seekable_delta(&keys, &payloads, 8)?
            } else {
                eng.batch_put_raw(&keys, &payloads)?
            };
            let elapsed_w = t0.elapsed().as_secs_f64() * 1000.0;

            let mut acc_seq = 0u64;
            let mut full_buf = vec![0u8; FILE_SIZE];
            let t1 = Instant::now();
            {
                let session = eng.begin_read();
                for &ino in &inodes {
                    let fh = session.open_file(ino)?;
                    if let Some(pinned) = fh.pinned_slice(0, FILE_SIZE)? {
                        acc_seq ^= verify_checksum(pinned.as_slice());
                    } else {
                        let n = fh.read_at(0, &mut full_buf)?;
                        acc_seq ^= verify_checksum(&full_buf[..n]);
                    }
                }
            }
            black_box(acc_seq);
            let elapsed_seq = t1.elapsed().as_secs_f64() * 1000.0;

            let mut acc_slice = 0u64;
            let mut scratch = vec![0u8; SLICE_LEN];
            let mut op_samples = if r == rounds { Vec::with_capacity(SLICE_OPS) } else { Vec::new() };
            let t2 = Instant::now();
            {
                let session = eng.begin_read();
                let handles: Vec<_> = inodes
                    .iter()
                    .map(|&ino| session.open_file(ino))
                    .collect::<Result<Vec<_>, _>>()?;
                for &(f_idx, off) in &slice_queries {
                    let op_t = Instant::now();
                    let fh = &handles[f_idx];
                    if let Some(pinned) = fh.pinned_slice(off, SLICE_LEN)? {
                        acc_slice ^= verify_checksum(pinned.as_slice());
                    } else {
                        let n = fh.read_at(off, &mut scratch)?;
                        acc_slice ^= verify_checksum(&scratch[..n]);
                    }
                    if r == rounds {
                        op_samples.push(op_t.elapsed().as_nanos() as u64);
                    }
                }
            }
            black_box(acc_slice);
            let elapsed_slice = t2.elapsed().as_secs_f64() * 1000.0;

            drop(eng);
            let used = disk_usage_bytes(&img_path);
            if r > 0 {
                write_ms.push(elapsed_w);
                seq_ms.push(elapsed_seq);
                slice_ms.push(elapsed_slice);
                disk_bytes = used;
                if r == rounds {
                    last_slice_samples = op_samples;
                }
            }
        }

        let note = if compressed {
            "Seekable 64K + Delta(8) + Zstd(1) telemetry"
        } else {
            "Uncompressed raw blocks + pinned_slice"
        };
        rows.push(build_row(
            "W3a Put (4 x 16MiB = 64MiB)",
            dur_str,
            engine_name,
            FILES,
            total_full_bytes,
            write_ms,
            Vec::new(),
            Some(disk_bytes),
            note,
        ));
        rows.push(build_row(
            "W3b Seq Read (4 x 16MiB)",
            dur_str,
            engine_name,
            FILES,
            total_full_bytes,
            seq_ms,
            Vec::new(),
            None,
            note,
        ));
        rows.push(build_row(
            "W3c Rand 4KiB Slice Read (2k ops)",
            dur_str,
            engine_name,
            SLICE_OPS,
            total_slice_bytes,
            slice_ms,
            last_slice_samples,
            None,
            "Held FileReadHandle + pinned_slice / read_at",
        ));
    }

    // OIFS-KV (Mmap raw & Mmap Seek64K+Delta) for W3
    for (engine_name, compressed) in [
        ("OIFS-KV (Mmap raw)", false),
        ("OIFS-KV (Mmap Seek64K+Delta)", true),
    ] {
        let mut write_ms = Vec::with_capacity(rounds);
        let mut seq_ms = Vec::with_capacity(rounds);
        let mut slice_ms = Vec::with_capacity(rounds);
        let mut last_slice_samples = Vec::with_capacity(SLICE_OPS);
        let mut disk_bytes = 0u64;

        let opts = if compressed {
            KvOptions {
                blob_compression: CompressionMode::Seekable {
                    chunk_size: 65536,
                    level: 1,
                },
                blob_filters: FilterConfig::delta_only(8),
                ..KvOptions::default()
            }
        } else {
            KvOptions::default()
        };

        for r in 0..=rounds {
            let dir = TempDir::new()?;
            let img_path = dir.path().join("w3_kv.img");
            let eng = OifsKvEngine::open(
                &img_path,
                128 * 1024 * 1024,
                StorageMode::Mmap,
                durability,
                opts.clone(),
            )?;

            let t0 = Instant::now();
            eng.batch_put(&keys, &payloads)?;
            eng.kv.flush()?;
            let elapsed_w = t0.elapsed().as_secs_f64() * 1000.0;

            let mut acc_seq = 0u64;
            let t1 = Instant::now();
            {
                let rs = eng.begin_read();
                for (_, name) in &keys {
                    let v = rs.get_pinned(name.as_bytes())?.unwrap();
                    acc_seq ^= verify_checksum(v.as_slice());
                }
            }
            black_box(acc_seq);
            let elapsed_seq = t1.elapsed().as_secs_f64() * 1000.0;

            let mut acc_slice = 0u64;
            let mut op_samples = if r == rounds { Vec::with_capacity(SLICE_OPS) } else { Vec::new() };
            let t2 = Instant::now();
            {
                let rs = eng.begin_read();
                for &(f_idx, off) in &slice_queries {
                    let op_t = Instant::now();
                    let s = rs
                        .get_range_pinned(keys[f_idx].1.as_bytes(), off, SLICE_LEN)?
                        .unwrap();
                    acc_slice ^= verify_checksum(s.as_slice());
                    if r == rounds {
                        op_samples.push(op_t.elapsed().as_nanos() as u64);
                    }
                }
            }
            black_box(acc_slice);
            let elapsed_slice = t2.elapsed().as_secs_f64() * 1000.0;

            drop(eng);
            let used = disk_usage_bytes(&img_path);
            if r > 0 {
                write_ms.push(elapsed_w);
                seq_ms.push(elapsed_seq);
                slice_ms.push(elapsed_slice);
                disk_bytes = used;
                if r == rounds {
                    last_slice_samples = op_samples;
                }
            }
        }

        let note = if compressed {
            "WiscKey blob Seekable 64K + Delta(8) + Zstd(1)"
        } else {
            "WiscKey blob raw + get_range_pinned"
        };
        rows.push(build_row(
            "W3a Put (4 x 16MiB = 64MiB)",
            dur_str,
            engine_name,
            FILES,
            total_full_bytes,
            write_ms,
            Vec::new(),
            Some(disk_bytes),
            note,
        ));
        rows.push(build_row(
            "W3b Seq Read (4 x 16MiB)",
            dur_str,
            engine_name,
            FILES,
            total_full_bytes,
            seq_ms,
            Vec::new(),
            None,
            note,
        ));
        rows.push(build_row(
            "W3c Rand 4KiB Slice Read (2k ops)",
            dur_str,
            engine_name,
            SLICE_OPS,
            total_slice_bytes,
            slice_ms,
            last_slice_samples,
            None,
            "KvReadSession::get_range_pinned(key, off, 4096)",
        ));
    }

    // redb for W3
    {
        let mut write_ms = Vec::with_capacity(rounds);
        let mut seq_ms = Vec::with_capacity(rounds);
        let mut slice_ms = Vec::with_capacity(rounds);
        let mut last_slice_samples = Vec::with_capacity(SLICE_OPS);
        let mut disk_bytes = 0u64;

        for r in 0..=rounds {
            let dir = TempDir::new()?;
            let db_path = dir.path().join("w3.redb");
            let eng = RedbEngine::open(&db_path, durability)?;

            let t0 = Instant::now();
            eng.batch_put(&keys, &payloads)?;
            let elapsed_w = t0.elapsed().as_secs_f64() * 1000.0;

            let mut acc_seq = 0u64;
            let t1 = Instant::now();
            {
                let rtx = eng.db.begin_read()?;
                let table = rtx.open_table(KV_TABLE)?;
                for (_, name) in &keys {
                    let g = table.get(name.as_str())?.unwrap();
                    acc_seq ^= verify_checksum(g.value());
                }
            }
            black_box(acc_seq);
            let elapsed_seq = t1.elapsed().as_secs_f64() * 1000.0;

            let mut acc_slice = 0u64;
            let mut op_samples = if r == rounds { Vec::with_capacity(SLICE_OPS) } else { Vec::new() };
            let t2 = Instant::now();
            {
                let rtx = eng.db.begin_read()?;
                let table = rtx.open_table(KV_TABLE)?;
                for &(f_idx, off) in &slice_queries {
                    let op_t = Instant::now();
                    let g = table.get(keys[f_idx].1.as_str())?.unwrap();
                    let s = &g.value()[off as usize..off as usize + SLICE_LEN];
                    acc_slice ^= verify_checksum(s);
                    if r == rounds {
                        op_samples.push(op_t.elapsed().as_nanos() as u64);
                    }
                }
            }
            black_box(acc_slice);
            let elapsed_slice = t2.elapsed().as_secs_f64() * 1000.0;

            drop(eng);
            let used = disk_usage_bytes(&db_path);
            if r > 0 {
                write_ms.push(elapsed_w);
                seq_ms.push(elapsed_seq);
                slice_ms.push(elapsed_slice);
                disk_bytes = used;
                if r == rounds {
                    last_slice_samples = op_samples;
                }
            }
        }

        rows.push(build_row(
            "W3a Put (4 x 16MiB = 64MiB)",
            dur_str,
            "redb 2.6",
            FILES,
            total_full_bytes,
            write_ms,
            Vec::new(),
            Some(disk_bytes),
            "Raw B-tree blob insert",
        ));
        rows.push(build_row(
            "W3b Seq Read (4 x 16MiB)",
            dur_str,
            "redb 2.6",
            FILES,
            total_full_bytes,
            seq_ms,
            Vec::new(),
            None,
            "table.get() whole value slice",
        ));
        rows.push(build_row(
            "W3c Rand 4KiB Slice Read (2k ops)",
            dur_str,
            "redb 2.6",
            SLICE_OPS,
            total_slice_bytes,
            slice_ms,
            last_slice_samples,
            None,
            "table.get() + subslice (zero-copy)",
        ));
    }

    // Host FS for W3
    {
        let mut write_ms = Vec::with_capacity(rounds);
        let mut seq_ms = Vec::with_capacity(rounds);
        let mut slice_ms = Vec::with_capacity(rounds);
        let mut last_slice_samples = Vec::with_capacity(SLICE_OPS);
        let mut disk_bytes = 0u64;

        for r in 0..=rounds {
            let dir = TempDir::new()?;
            let eng = HostFsEngine::open(dir.path(), durability)?;

            let t0 = Instant::now();
            eng.batch_put(&keys, &payloads)?;
            let elapsed_w = t0.elapsed().as_secs_f64() * 1000.0;

            let mut acc_seq = 0u64;
            let mut full_buf = Vec::with_capacity(FILE_SIZE);
            let t1 = Instant::now();
            for (b, name) in &keys {
                let p = eng.entry_path(*b, name);
                eng.read_all_into(&p, &mut full_buf)?;
                acc_seq ^= verify_checksum(&full_buf);
            }
            black_box(acc_seq);
            let elapsed_seq = t1.elapsed().as_secs_f64() * 1000.0;

            let mut acc_slice = 0u64;
            let mut scratch = vec![0u8; SLICE_LEN];
            let mut op_samples = if r == rounds { Vec::with_capacity(SLICE_OPS) } else { Vec::new() };
            let t2 = Instant::now();
            {
                use std::os::unix::fs::FileExt;
                let files: Vec<std::fs::File> = keys
                    .iter()
                    .map(|(b, name)| std::fs::File::open(eng.entry_path(*b, name)))
                    .collect::<Result<Vec<_>, _>>()?;
                for &(f_idx, off) in &slice_queries {
                    let op_t = Instant::now();
                    files[f_idx].read_exact_at(&mut scratch, off)?;
                    acc_slice ^= verify_checksum(&scratch);
                    if r == rounds {
                        op_samples.push(op_t.elapsed().as_nanos() as u64);
                    }
                }
            }
            black_box(acc_slice);
            let elapsed_slice = t2.elapsed().as_secs_f64() * 1000.0;

            let used = disk_usage_bytes(dir.path());
            if r > 0 {
                write_ms.push(elapsed_w);
                seq_ms.push(elapsed_seq);
                slice_ms.push(elapsed_slice);
                disk_bytes = used;
                if r == rounds {
                    last_slice_samples = op_samples;
                }
            }
        }

        rows.push(build_row(
            "W3a Put (4 x 16MiB = 64MiB)",
            dur_str,
            "Host FS",
            FILES,
            total_full_bytes,
            write_ms,
            Vec::new(),
            Some(disk_bytes),
            "4 OS files",
        ));
        rows.push(build_row(
            "W3b Seq Read (4 x 16MiB)",
            dur_str,
            "Host FS",
            FILES,
            total_full_bytes,
            seq_ms,
            Vec::new(),
            None,
            "fs::read_to_end",
        ));
        rows.push(build_row(
            "W3c Rand 4KiB Slice Read (2k ops)",
            dur_str,
            "Host FS",
            SLICE_OPS,
            total_slice_bytes,
            slice_ms,
            last_slice_samples,
            None,
            "Open File + pread(read_exact_at)",
        ));
    }

    Ok(())
}

fn run_w4_concurrent_reads(
    rounds: usize,
    rows: &mut Vec<BenchRow>,
) -> Result<(), Box<dyn std::error::Error>> {
    const N: usize = 2_000;
    const VAL_SIZE: usize = 4096;
    const OPS_PER_THREAD: usize = 10_000;
    let keys = Arc::new(make_keys(N));
    let payloads: Vec<Vec<u8>> = (0..N).map(|i| gen_code_like(i as u64 + 55_000, VAL_SIZE)).collect();

    for threads in [1usize, 4, 8] {
        let total_ops = threads * OPS_PER_THREAD;
        let total_bytes = (total_ops * VAL_SIZE) as u64;
        let label = format!("W4 Concurrent Rand Read ({threads}T x 10k x 4KiB)");

        // OIFS (Mmap) & OIFS (FileIo)
        for (engine_name, mode) in [
            ("OIFS (Mmap)", StorageMode::Mmap),
            ("OIFS (FileIo)", StorageMode::FileIo),
        ] {
            let dir = TempDir::new()?;
            let img_path = dir.path().join("w4.img");
            let eng = Arc::new(OifsEngine::open(
                &img_path,
                48 * 1024 * 1024,
                mode,
                BenchDurability::Lazy,
            )?);
            eng.batch_put_raw(&keys, &payloads)?;

            let mut round_ms = Vec::with_capacity(rounds);
            for r in 0..=rounds {
                let t0 = Instant::now();
                let handles: Vec<_> = (0..threads)
                    .map(|tid| {
                        let eng = Arc::clone(&eng);
                        let keys = Arc::clone(&keys);
                        thread::spawn(move || {
                            let mut rng = XorShift64::new((tid as u64 + 1) * 0x9E37_79B9);
                            let session = eng.begin_read();
                            let mut acc = 0u64;
                            for _ in 0..OPS_PER_THREAD {
                                let idx = rng.next_usize(N);
                                let (b, ref name) = keys[idx];
                                acc ^= eng
                                    .read_by_key_with_session(&session, b, name, verify_checksum)
                                    .unwrap();
                            }
                            black_box(acc)
                        })
                    })
                    .collect();
                for h in handles {
                    h.join().unwrap();
                }
                let elapsed = t0.elapsed().as_secs_f64() * 1000.0;
                if r > 0 {
                    round_ms.push(elapsed);
                }
            }

            rows.push(build_row(
                &label,
                "ReadOnly",
                engine_name,
                total_ops,
                total_bytes,
                round_ms,
                Vec::new(),
                None,
                "32-shard dir/inode cache + ReadSession",
            ));
        }

        // OIFS-KV (Mmap) & OIFS-KV (FileIo)
        for (engine_name, mode) in [
            ("OIFS-KV (Mmap)", StorageMode::Mmap),
            ("OIFS-KV (FileIo)", StorageMode::FileIo),
        ] {
            let dir = TempDir::new()?;
            let img_path = dir.path().join("w4_kv.img");
            let eng = Arc::new(OifsKvEngine::open(
                &img_path,
                48 * 1024 * 1024,
                mode,
                BenchDurability::Lazy,
                KvOptions::default(),
            )?);
            eng.batch_put(&keys, &payloads)?;
            eng.kv.flush()?;

            let mut round_ms = Vec::with_capacity(rounds);
            for r in 0..=rounds {
                let t0 = Instant::now();
                let handles: Vec<_> = (0..threads)
                    .map(|tid| {
                        let eng = Arc::clone(&eng);
                        let keys = Arc::clone(&keys);
                        thread::spawn(move || {
                            let mut rng = XorShift64::new((tid as u64 + 1) * 0x9E37_79B9);
                            let rs = eng.begin_read();
                            let mut acc = 0u64;
                            for _ in 0..OPS_PER_THREAD {
                                let idx = rng.next_usize(N);
                                let v = rs.get_pinned(keys[idx].1.as_bytes()).unwrap().unwrap();
                                acc ^= verify_checksum(v.as_slice());
                            }
                            black_box(acc)
                        })
                    })
                    .collect();
                for h in handles {
                    h.join().unwrap();
                }
                let elapsed = t0.elapsed().as_secs_f64() * 1000.0;
                if r > 0 {
                    round_ms.push(elapsed);
                }
            }

            rows.push(build_row(
                &label,
                "ReadOnly",
                engine_name,
                total_ops,
                total_bytes,
                round_ms,
                Vec::new(),
                None,
                "SST BlobRef -> blob pinned_slice zero-copy",
            ));
        }

        // redb
        {
            let dir = TempDir::new()?;
            let db_path = dir.path().join("w4.redb");
            let eng = Arc::new(RedbEngine::open(&db_path, BenchDurability::Lazy)?);
            eng.batch_put(&keys, &payloads)?;

            let mut round_ms = Vec::with_capacity(rounds);
            for r in 0..=rounds {
                let t0 = Instant::now();
                let handles: Vec<_> = (0..threads)
                    .map(|tid| {
                        let eng = Arc::clone(&eng);
                        let keys = Arc::clone(&keys);
                        thread::spawn(move || {
                            let mut rng = XorShift64::new((tid as u64 + 1) * 0x9E37_79B9);
                            let rtx = eng.db.begin_read().unwrap();
                            let table = rtx.open_table(KV_TABLE).unwrap();
                            let mut acc = 0u64;
                            for _ in 0..OPS_PER_THREAD {
                                let idx = rng.next_usize(N);
                                let g = table.get(keys[idx].1.as_str()).unwrap().unwrap();
                                acc ^= verify_checksum(g.value());
                            }
                            black_box(acc)
                        })
                    })
                    .collect();
                for h in handles {
                    h.join().unwrap();
                }
                let elapsed = t0.elapsed().as_secs_f64() * 1000.0;
                if r > 0 {
                    round_ms.push(elapsed);
                }
            }

            rows.push(build_row(
                &label,
                "ReadOnly",
                "redb 2.6",
                total_ops,
                total_bytes,
                round_ms,
                Vec::new(),
                None,
                "Concurrent ReadTransaction + table.get()",
            ));
        }

        // Host FS
        {
            let dir = TempDir::new()?;
            let eng = Arc::new(HostFsEngine::open(dir.path(), BenchDurability::Lazy)?);
            eng.batch_put(&keys, &payloads)?;

            let mut round_ms = Vec::with_capacity(rounds);
            for r in 0..=rounds {
                let t0 = Instant::now();
                let handles: Vec<_> = (0..threads)
                    .map(|tid| {
                        let eng = Arc::clone(&eng);
                        let keys = Arc::clone(&keys);
                        thread::spawn(move || {
                            let mut rng = XorShift64::new((tid as u64 + 1) * 0x9E37_79B9);
                            let mut buf = Vec::with_capacity(VAL_SIZE);
                            let mut acc = 0u64;
                            for _ in 0..OPS_PER_THREAD {
                                let idx = rng.next_usize(N);
                                let (b, ref name) = keys[idx];
                                let p = eng.entry_path(b, name);
                                eng.read_all_into(&p, &mut buf).unwrap();
                                acc ^= verify_checksum(&buf);
                            }
                            black_box(acc)
                        })
                    })
                    .collect();
                for h in handles {
                    h.join().unwrap();
                }
                let elapsed = t0.elapsed().as_secs_f64() * 1000.0;
                if r > 0 {
                    round_ms.push(elapsed);
                }
            }

            rows.push(build_row(
                &label,
                "ReadOnly",
                "Host FS",
                total_ops,
                total_bytes,
                round_ms,
                Vec::new(),
                None,
                "Parallel open+read+close syscalls",
            ));
        }
    }

    Ok(())
}

fn run_w5_cow_fork(
    rounds: usize,
    rows: &mut Vec<BenchRow>,
) -> Result<(), Box<dyn std::error::Error>> {
    const N: usize = 1_024;
    const VAL_SIZE: usize = 64 * 1024; // 64 MiB total logical payload
    let keys = make_keys(N);
    let payloads: Vec<Vec<u8>> = (0..N).map(|i| gen_code_like(i as u64 + 90_000, VAL_SIZE)).collect();
    let total_bytes = (N * VAL_SIZE) as u64;

    // 1. OIFS clone_image (CoW clonefile/FICLONE)
    {
        let dir = TempDir::new()?;
        let src_path = dir.path().join("src.img");
        let eng = OifsEngine::open(
            &src_path,
            96 * 1024 * 1024,
            StorageMode::Mmap,
            BenchDurability::Strict,
        )?;
        eng.batch_put_raw(&keys, &payloads)?;
        eng.dm.flush()?;
        drop(eng);
        let src_used = disk_usage_bytes(&src_path);

        let mut ms = Vec::with_capacity(rounds);
        let mut clone_method = String::new();
        for r in 0..=rounds {
            let dst_path = dir.path().join(format!("fork_{r}.img"));
            let t0 = Instant::now();
            let method = DiskManager::clone_image(&src_path, &dst_path)?;
            let elapsed = t0.elapsed().as_secs_f64() * 1000.0;
            if r > 0 {
                ms.push(elapsed);
                clone_method = format!("{method:?}");
            }
            let _ = std::fs::remove_file(&dst_path);
        }

        rows.push(build_row(
            "W5 State Fork / Clone (64 MiB store)",
            "Snapshot",
            "OIFS clone_image",
            1,
            total_bytes,
            ms,
            Vec::new(),
            Some(src_used),
            &format!("Method={clone_method} (0 extra disk blocks until COW write)"),
        ));
    }

    // 2. redb portable file copy (after clean close)
    {
        let dir = TempDir::new()?;
        let src_path = dir.path().join("src.redb");
        let eng = RedbEngine::open(&src_path, BenchDurability::Strict)?;
        eng.batch_put(&keys, &payloads)?;
        drop(eng);
        let src_used = disk_usage_bytes(&src_path);

        let mut ms = Vec::with_capacity(rounds);
        for r in 0..=rounds {
            let dst_path = dir.path().join(format!("fork_{r}.redb"));
            let t0 = Instant::now();
            std::fs::copy(&src_path, &dst_path)?;
            let elapsed = t0.elapsed().as_secs_f64() * 1000.0;
            if r > 0 {
                ms.push(elapsed);
            }
            let _ = std::fs::remove_file(&dst_path);
        }

        rows.push(build_row(
            "W5 State Fork / Clone (64 MiB store)",
            "Snapshot",
            "redb (std::fs::copy)",
            1,
            total_bytes,
            ms,
            Vec::new(),
            Some(src_used),
            "std::fs::copy (uses APFS CoW fclonefileat on macOS; byte-copy on ext4)",
        ));
    }

    // 3. Host FS recursive directory copy
    {
        let dir = TempDir::new()?;
        let src_dir = dir.path().join("src_fs");
        let eng = HostFsEngine::open(&src_dir, BenchDurability::Lazy)?;
        eng.batch_put(&keys, &payloads)?;
        let src_used = disk_usage_bytes(&src_dir);

        let mut ms = Vec::with_capacity(rounds);
        for r in 0..=rounds {
            let dst_dir = dir.path().join(format!("fork_fs_{r}"));
            let t0 = Instant::now();
            let copied = copy_dir_recursive(&src_dir, &dst_dir)?;
            black_box(copied);
            let elapsed = t0.elapsed().as_secs_f64() * 1000.0;
            if r > 0 {
                ms.push(elapsed);
            }
            let _ = std::fs::remove_dir_all(&dst_dir);
        }

        rows.push(build_row(
            "W5 State Fork / Clone (64 MiB store)",
            "Snapshot",
            "Host FS (recursive copy)",
            1,
            total_bytes,
            ms,
            Vec::new(),
            Some(src_used),
            "Recursive 1,024-file copy across 64 bucket dirs",
        ));
    }

    Ok(())
}

fn run_w6_range_scan(
    rounds: usize,
    rows: &mut Vec<BenchRow>,
) -> Result<(), Box<dyn std::error::Error>> {
    const N: usize = 10_000;
    const VAL_SIZE: usize = 256;
    const SCAN_SPAN: usize = 1_000;
    const SCANS_PER_ROUND: usize = 50;
    const TOTAL_ITEMS: usize = SCAN_SPAN * SCANS_PER_ROUND;
    let total_bytes = (TOTAL_ITEMS * VAL_SIZE) as u64;

    let keys = make_keys(N);
    let payloads: Vec<Vec<u8>> = (0..N).map(|i| gen_code_like(i as u64 + 1, VAL_SIZE)).collect();

    for (label_mode, mode) in [
        ("Mmap", StorageMode::Mmap),
        ("FileIo", StorageMode::FileIo),
    ] {
        let dir = TempDir::new()?;
        let img_path = dir.path().join("w6_kv.img");
        let eng = OifsKvEngine::open(
            &img_path,
            16 * 1024 * 1024,
            mode,
            BenchDurability::Lazy,
            KvOptions::default(),
        )?;
        eng.batch_put(&keys, &payloads)?;
        eng.kv.flush()?;

        // 1. Apples-to-apples Rust Iterator: iter_range_pinned()
        let mut iter_ms = Vec::with_capacity(rounds);
        for r in 0..=rounds {
            let mut acc_ck = 0u64;
            let mut count = 0usize;
            let t0 = Instant::now();
            {
                let rs = eng.begin_read();
                for _ in 0..SCANS_PER_ROUND {
                    for entry in rs.iter_range_pinned(Some(b"k_004000"), Some(b"k_005000"))? {
                        let (_k, v) = entry?;
                        acc_ck ^= verify_checksum(v.as_slice());
                        count += 1;
                    }
                }
            }
            assert_eq!(count, TOTAL_ITEMS);
            black_box(acc_ck);
            let elapsed = t0.elapsed().as_secs_f64() * 1000.0;
            if r > 0 {
                iter_ms.push(elapsed);
            }
        }

        // 2. Zero-overhead callback scan: for_each_range()
        let mut fe_ms = Vec::with_capacity(rounds);
        for r in 0..=rounds {
            let mut acc_ck = 0u64;
            let mut count = 0usize;
            let t0 = Instant::now();
            {
                let rs = eng.begin_read();
                for _ in 0..SCANS_PER_ROUND {
                    rs.for_each_range(Some(b"k_004000"), Some(b"k_005000"), |_k, v| {
                        acc_ck ^= verify_checksum(v);
                        count += 1;
                        true
                    })?;
                }
            }
            assert_eq!(count, TOTAL_ITEMS);
            black_box(acc_ck);
            let elapsed = t0.elapsed().as_secs_f64() * 1000.0;
            if r > 0 {
                fe_ms.push(elapsed);
            }
        }

        rows.push(build_row(
            "W6 Range Scan (50 x 1k / 10k x 256B)",
            "ReadOnly",
            &format!("OIFS-KV ({label_mode}) [iter_pinned]"),
            TOTAL_ITEMS,
            total_bytes,
            iter_ms,
            Vec::new(),
            None,
            "Zero-copy SST range Iterator (Mmap/CachedPage)",
        ));
        rows.push(build_row(
            "W6 Range Scan (50 x 1k / 10k x 256B)",
            "ReadOnly",
            &format!("OIFS-KV ({label_mode}) [for_each]"),
            TOTAL_ITEMS,
            total_bytes,
            fe_ms,
            Vec::new(),
            None,
            "Zero-alloc callback directly over SST blocks",
        ));
    }

    // redb 2.6 for W6
    {
        let dir = TempDir::new()?;
        let db_path = dir.path().join("w6.redb");
        let eng = RedbEngine::open(&db_path, BenchDurability::Lazy)?;
        eng.batch_put(&keys, &payloads)?;

        let mut scan_ms = Vec::with_capacity(rounds);
        for r in 0..=rounds {
            let mut acc_ck = 0u64;
            let mut count = 0usize;
            let t0 = Instant::now();
            {
                let rtx = eng.db.begin_read()?;
                let table = rtx.open_table(KV_TABLE)?;
                for _ in 0..SCANS_PER_ROUND {
                    for entry in table.range("k_004000".."k_005000")? {
                        let (_k, v) = entry?;
                        acc_ck ^= verify_checksum(v.value());
                        count += 1;
                    }
                }
            }
            assert_eq!(count, TOTAL_ITEMS);
            black_box(acc_ck);
            let elapsed = t0.elapsed().as_secs_f64() * 1000.0;
            if r > 0 {
                scan_ms.push(elapsed);
            }
        }

        rows.push(build_row(
            "W6 Range Scan (50 x 1k / 10k x 256B)",
            "ReadOnly",
            "redb 2.6",
            TOTAL_ITEMS,
            total_bytes,
            scan_ms,
            Vec::new(),
            None,
            "B-tree table.range(\"k_004000\"..\"k_005000\")",
        ));
    }

    Ok(())
}

fn print_markdown(rows: &[BenchRow]) {
    let cpus = thread::available_parallelism().map(|n| n.get()).unwrap_or(1);
    println!(
        "# OIFS Phase 1 Benchmark Report (`{} / {}`, `{cpus}` logical CPUs)\n",
        std::env::consts::OS,
        std::env::consts::ARCH
    );
    println!(
        "> **Durability note**: `Lazy` maps OIFS `DurabilityMode::Lazy` vs `redb::Durability::None` vs buffered Host FS. `Strict` maps OIFS `DurabilityMode::Strict` (`sync_data`/`msync`) vs `redb::Durability::Immediate` (`F_FULLFSYNC` on macOS, `fdatasync` on Linux) vs Host FS `sync_data`.\n"
    );

    let mut sections: Vec<(String, Vec<&BenchRow>)> = Vec::new();
    for r in rows {
        let key = format!("{} [{}]", r.workload, r.durability);
        if let Some((_, group)) = sections.iter_mut().find(|(k, _)| k == &key) {
            group.push(r);
        } else {
            sections.push((key, vec![r]));
        }
    }

    let fmt_opt = |v: Option<f64>| -> String {
        v.map(|x| format!("{x:.2}")).unwrap_or_else(|| "-".to_string())
    };
    for (idx, (section_key, group)) in sections.iter().enumerate() {
        if idx > 0 {
            println!();
        }
        println!("### {section_key}\n");
        println!(
            "| Engine | Median (ms) | Throughput (ops/s) | Bandwidth (MB/s) | p50 (us) | p95 (us) | p99 (us) | Disk Used (MiB) | Notes |"
        );
        println!("| :--- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | :--- |");
        for r in group {
            println!(
                "| {} | {:.2} | {:.0} | {:.1} | {} | {} | {} | {} | {} |",
                r.engine,
                r.median_ms,
                r.ops_per_sec,
                r.mb_per_sec,
                fmt_opt(r.p50_us),
                fmt_opt(r.p95_us),
                fmt_opt(r.p99_us),
                fmt_opt(r.disk_mib),
                r.notes
            );
        }
    }
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let raw_args: Vec<String> = std::env::args().collect();
    if let Some(res) = shared_bench::maybe_run_worker(&raw_args) {
        return res;
    }
    let cli = parse_args();
    let mut rows = Vec::new();

    for &dur in &cli.durabilities {
        if matches!(cli.suite, SuiteFilter::All | SuiteFilter::W1) {
            run_w1_small_values(dur, cli.rounds, &mut rows)?;
        }
        if matches!(cli.suite, SuiteFilter::All | SuiteFilter::W2) {
            run_w2_medium_values(dur, cli.rounds, &mut rows)?;
        }
        if matches!(cli.suite, SuiteFilter::All | SuiteFilter::W3) {
            run_w3_large_values_and_slices(dur, cli.rounds, &mut rows)?;
        }
    }
    if matches!(cli.suite, SuiteFilter::All | SuiteFilter::W4) {
        run_w4_concurrent_reads(cli.rounds, &mut rows)?;
    }
    if matches!(cli.suite, SuiteFilter::All | SuiteFilter::W5) {
        run_w5_cow_fork(cli.rounds, &mut rows)?;
    }
    if matches!(cli.suite, SuiteFilter::All | SuiteFilter::W6) {
        run_w6_range_scan(cli.rounds, &mut rows)?;
    }
    if matches!(cli.suite, SuiteFilter::W7) {
        shared_bench::run_w7_shared_multiprocess(cli.rounds, &mut rows)?;
    }

    match cli.format {
        OutputFormat::Markdown => print_markdown(&rows),
        OutputFormat::Json => println!("{}", serde_json::to_string_pretty(&rows)?),
    }

    Ok(())
}
