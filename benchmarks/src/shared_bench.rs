//! Suite W7: Multi-process concurrency & Seekable 64K partial-write comparative benchmark
//! comparing `SharedVolume` vs `OifsSession` IPC vs `DiskManager`.

use std::fs;
use std::hint::black_box;
use std::path::Path;
use std::process::Command;
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use oifs::disk::CompressionMode;
use oifs::inode::CHUNK_SIZE_64K;
use oifs::session::OifsSession;
use oifs::shared_lock::{OpenWriteBehavior, SharedCoherenceMode, SharedDiskOptions};
use oifs::shared_volume::SharedVolume;
use oifs::{DiskManager, StorageMode};
use tempfile::TempDir;

use crate::stats::{BenchRow, XorShift64};
use crate::build_row;

const MB: u64 = 1024 * 1024;
const KB: usize = 1024;

const READ_PROCS: usize = 8;
const READS_PER_PROC: usize = 2_000;
const READ_SIZE: usize = 4 * KB;
const READ_FILE_SIZE: usize = 4 * MB as usize;

const WRITE_PROCS: usize = 4;
const WRITES_PER_PROC: usize = 64;
const WRITE_SIZE: usize = 16 * KB;

const PATCH_FILE_SIZE: usize = 4 * MB as usize;
const PATCH_COUNT: usize = 32;
const PATCH_SIZE: usize = 4 * KB;

fn shared_opts() -> SharedDiskOptions {
    SharedDiskOptions {
        coherence: SharedCoherenceMode::LocalFast,
        open_write_behavior: OpenWriteBehavior::WaitTimeout,
        lock_timeout: Duration::from_secs(30),
        ..SharedDiskOptions::default()
    }
}

fn fill_pattern(buf: &mut [u8], seed: u64) {
    let mut rng = XorShift64::new(seed);
    for chunk in buf.chunks_mut(8) {
        let v = rng.next_u64().to_le_bytes();
        let n = chunk.len();
        chunk.copy_from_slice(&v[..n]);
    }
}

/// Dispatches worker subprocess invocations (`--worker-mode <spec>`).
/// Returns `Some(Ok(()))` if handled as a worker, `None` for normal benchmark execution.
pub fn maybe_run_worker(args: &[String]) -> Option<Result<(), Box<dyn std::error::Error>>> {
    if args.len() < 3 || args[1] != "--worker-mode" {
        return None;
    }
    let spec = &args[2];
    let img_path = &args[3];
    let worker_id: usize = args[4].parse().expect("worker_id");
    Some(run_worker(spec, Path::new(img_path), worker_id))
}

fn run_worker(
    spec: &str,
    img_path: &Path,
    worker_id: usize,
) -> Result<(), Box<dyn std::error::Error>> {
    match spec {
        "read_shared" => {
            let vol = SharedVolume::open(img_path, shared_opts())?;
            let reader = vol.open_read("/hot.bin")?;
            let mut buf = vec![0u8; READ_SIZE];
            let mut rng = XorShift64::new(0x1000 + worker_id as u64);
            let max_off = (READ_FILE_SIZE - READ_SIZE) as u64;
            let mut acc = 0u64;
            for _ in 0..READS_PER_PROC {
                let off = (rng.next_u64() % (max_off / READ_SIZE as u64 + 1)) * READ_SIZE as u64;
                let n = reader.read_at(off, &mut buf)?;
                acc ^= buf[0] as u64 + n as u64;
            }
            black_box(acc);
        }
        "read_ipc" => {
            let sess = OifsSession::open_journaled_ipc(img_path, 0)?;
            let root = sess.superblock()?.root_inode;
            let id = sess.lookup(root, "hot.bin")?;
            let mut buf = vec![0u8; READ_SIZE];
            let mut rng = XorShift64::new(0x1000 + worker_id as u64);
            let max_off = (READ_FILE_SIZE - READ_SIZE) as u64;
            let mut acc = 0u64;
            for _ in 0..READS_PER_PROC {
                let off = (rng.next_u64() % (max_off / READ_SIZE as u64 + 1)) * READ_SIZE as u64;
                let n = sess.read_at(id, off, &mut buf)?;
                acc ^= buf[0] as u64 + n as u64;
            }
            black_box(acc);
        }
        "read_dm_ro" => {
            let dm = DiskManager::open_read_only(img_path)?;
            let root = dm.superblock().root_inode;
            let id = dm.lookup(root, "hot.bin")?;
            let mut buf = vec![0u8; READ_SIZE];
            let mut rng = XorShift64::new(0x1000 + worker_id as u64);
            let max_off = (READ_FILE_SIZE - READ_SIZE) as u64;
            let mut acc = 0u64;
            for _ in 0..READS_PER_PROC {
                let off = (rng.next_u64() % (max_off / READ_SIZE as u64 + 1)) * READ_SIZE as u64;
                let n = dm.read_at(id, off, &mut buf)?;
                acc ^= buf[0] as u64 + n as u64;
            }
            black_box(acc);
        }
        "write_shared" => {
            let vol = SharedVolume::open(img_path, shared_opts())?;
            let mut payload = vec![0u8; WRITE_SIZE];
            fill_pattern(&mut payload, 0x2000 + worker_id as u64);
            for i in 0..WRITES_PER_PROC {
                let path = format!("/p{worker_id}/f_{i}.bin");
                let mut w = vol.create_write(&path)?;
                w.write_all(&payload)?;
                w.commit()?;
            }
        }
        "write_shared_batch" => {
            let vol = SharedVolume::open(img_path, shared_opts())?;
            let dir_id = vol.lookup(&format!("/p{worker_id}"))?;
            let mut payload = vec![0u8; WRITE_SIZE];
            fill_pattern(&mut payload, 0x2000 + worker_id as u64);
            let mut batch = vol.begin_write_batch();
            for i in 0..WRITES_PER_PROC {
                batch.create_file_with_data(
                    dir_id,
                    format!("f_{i}.bin"),
                    payload.clone(),
                    CompressionMode::Never,
                );
            }
            batch.commit()?;
        }
        "write_ipc" => {
            let sess = OifsSession::open_journaled_ipc(img_path, 0)?;
            let root = sess.superblock()?.root_inode;
            let dir_id = sess.lookup(root, &format!("p{worker_id}"))?;
            let mut payload = vec![0u8; WRITE_SIZE];
            fill_pattern(&mut payload, 0x2000 + worker_id as u64);
            for i in 0..WRITES_PER_PROC {
                let id = sess.create_file(dir_id, &format!("f_{i}.bin"))?;
                sess.write_data(id, 0, &payload, CompressionMode::Never)?;
            }
        }
        other => return Err(format!("unknown worker mode: {other}").into()),
    }
    Ok(())
}

fn spawn_and_wait_workers(
    spec: &str,
    img_path: &Path,
    count: usize,
) -> Result<(), Box<dyn std::error::Error>> {
    let exe = std::env::current_exe()?;
    let img_str = img_path.to_str().expect("utf8 path");
    let mut children = Vec::with_capacity(count);
    for id in 0..count {
        let child = Command::new(&exe)
            .args(["--worker-mode", spec, img_str, &id.to_string()])
            .spawn()?;
        children.push(child);
    }
    for mut child in children {
        let status = child.wait()?;
        if !status.success() {
            return Err(format!("worker {spec} exited with {status}").into());
        }
    }
    Ok(())
}

fn create_read_fixture(img_path: &Path) -> Result<(), Box<dyn std::error::Error>> {
    let _ = fs::remove_file(img_path);
    let dm = DiskManager::open_file_io_journaled(img_path, 32 * MB)?;
    let root = dm.superblock().root_inode;
    let mut data = vec![0u8; READ_FILE_SIZE];
    fill_pattern(&mut data, 0xCAFE_BABE);
    dm.create_file_with_data(root, "hot.bin", &data, CompressionMode::Never)?;
    dm.flush()?;
    Ok(())
}

fn create_write_fixture(img_path: &Path, procs: usize) -> Result<(), Box<dyn std::error::Error>> {
    let _ = fs::remove_file(img_path);
    let dm = DiskManager::open_file_io_journaled(img_path, 32 * MB)?;
    let root = dm.superblock().root_inode;
    for p in 0..procs {
        dm.create_directory(root, &format!("p{p}"))?;
    }
    dm.flush()?;
    Ok(())
}

pub fn run_w7_shared_multiprocess(
    rounds: usize,
    rows: &mut Vec<BenchRow>,
) -> Result<(), Box<dyn std::error::Error>> {
    let tmp = TempDir::new()?;

    // -------------------------------------------------------------------------
    // W7a: Multi-process concurrent 4 KiB random reads (8 procs x 2,000 reads)
    // -------------------------------------------------------------------------
    let read_total_ops = READ_PROCS * READS_PER_PROC;
    let read_total_bytes = (read_total_ops * READ_SIZE) as u64;
    let read_img = tmp.path().join("w7a_read.img");
    create_read_fixture(&read_img)?;

    {
        let mut ms = Vec::new();
        for r in 0..=rounds {
            let t0 = Instant::now();
            spawn_and_wait_workers("read_shared", &read_img, READ_PROCS)?;
            let elapsed = t0.elapsed().as_secs_f64() * 1000.0;
            if r > 0 {
                ms.push(elapsed);
            }
        }
        rows.push(build_row(
            "W7a Multi-Proc 4K RandRead (8p x 2000)",
            "ReadOnly/Shared",
            "SharedVolume (LocalFast, 8 procs)",
            read_total_ops,
            read_total_bytes,
            ms,
            Vec::new(),
            None,
            "Zero-sidecar pread, pinned SharedFileReader per proc",
        ));
    }

    {
        let mut ms = Vec::new();
        for r in 0..=rounds {
            let master = OifsSession::open_journaled_ipc(&read_img, 0)?;
            let t0 = Instant::now();
            spawn_and_wait_workers("read_ipc", &read_img, READ_PROCS - 1)?;
            // Run the 8th worker in-process on the Master so total ops match exactly.
            let root = master.superblock()?.root_inode;
            let id = master.lookup(root, "hot.bin")?;
            let mut buf = vec![0u8; READ_SIZE];
            let mut rng = XorShift64::new(0x1000 + (READ_PROCS - 1) as u64);
            let max_off = (READ_FILE_SIZE - READ_SIZE) as u64;
            let mut acc = 0u64;
            for _ in 0..READS_PER_PROC {
                let off = (rng.next_u64() % (max_off / READ_SIZE as u64 + 1)) * READ_SIZE as u64;
                let n = master.read_at(id, off, &mut buf)?;
                acc ^= buf[0] as u64 + n as u64;
            }
            black_box(acc);
            let elapsed = t0.elapsed().as_secs_f64() * 1000.0;
            drop(master);
            if r > 0 {
                ms.push(elapsed);
            }
        }
        rows.push(build_row(
            "W7a Multi-Proc 4K RandRead (8p x 2000)",
            "ReadOnly/Shared",
            "OifsSession IPC (1 Master + 7 Proxies)",
            read_total_ops,
            read_total_bytes,
            ms,
            Vec::new(),
            None,
            "UDS Master-Proxy IPC (maintenance mode)",
        ));
    }

    {
        let mut ms = Vec::new();
        for r in 0..=rounds {
            let t0 = Instant::now();
            spawn_and_wait_workers("read_dm_ro", &read_img, READ_PROCS)?;
            let elapsed = t0.elapsed().as_secs_f64() * 1000.0;
            if r > 0 {
                ms.push(elapsed);
            }
        }
        rows.push(build_row(
            "W7a Multi-Proc 4K RandRead (8p x 2000)",
            "ReadOnly/Shared",
            "DiskManager RO (Mmap F_RDLCK, 8 procs)",
            read_total_ops,
            read_total_bytes,
            ms,
            Vec::new(),
            None,
            "Shared PROT_READ mmap (blocks concurrent writers)",
        ));
    }

    {
        let dm = Arc::new(DiskManager::open_with_storage_mode(&read_img, 0, StorageMode::Mmap)?);
        let root = dm.superblock().root_inode;
        let id = dm.lookup(root, "hot.bin")?;
        let mut ms = Vec::new();
        for r in 0..=rounds {
            let t0 = Instant::now();
            let mut handles = Vec::with_capacity(READ_PROCS);
            for w in 0..READ_PROCS {
                let d = Arc::clone(&dm);
                handles.push(thread::spawn(move || {
                    let mut buf = vec![0u8; READ_SIZE];
                    let mut rng = XorShift64::new(0x1000 + w as u64);
                    let max_off = (READ_FILE_SIZE - READ_SIZE) as u64;
                    let mut acc = 0u64;
                    for _ in 0..READS_PER_PROC {
                        let off =
                            (rng.next_u64() % (max_off / READ_SIZE as u64 + 1)) * READ_SIZE as u64;
                        let n = d.read_at(id, off, &mut buf).unwrap();
                        acc ^= buf[0] as u64 + n as u64;
                    }
                    black_box(acc);
                }));
            }
            for h in handles {
                h.join().unwrap();
            }
            let elapsed = t0.elapsed().as_secs_f64() * 1000.0;
            if r > 0 {
                ms.push(elapsed);
            }
        }
        rows.push(build_row(
            "W7a Multi-Proc 4K RandRead (8p x 2000)",
            "ReadOnly/Shared",
            "DiskManager (Single-Proc 8 threads, Mmap)",
            read_total_ops,
            read_total_bytes,
            ms,
            Vec::new(),
            None,
            "In-process baseline (zero process spawn)",
        ));
    }

    // -------------------------------------------------------------------------
    // W7b: Multi-process disjoint file writes (4 procs x 64 x 16 KiB)
    // -------------------------------------------------------------------------
    let write_total_ops = WRITE_PROCS * WRITES_PER_PROC;
    let write_total_bytes = (write_total_ops * WRITE_SIZE) as u64;

    {
        let mut ms = Vec::new();
        for r in 0..=rounds {
            let img = tmp.path().join(format!("w7b_shared_{r}.img"));
            create_write_fixture(&img, WRITE_PROCS)?;
            let t0 = Instant::now();
            spawn_and_wait_workers("write_shared", &img, WRITE_PROCS)?;
            let elapsed = t0.elapsed().as_secs_f64() * 1000.0;
            if r > 0 {
                ms.push(elapsed);
            }
        }
        rows.push(build_row(
            "W7b Multi-Proc Disjoint Writes (4p x 64 x 16K)",
            "Lazy (WAL v2)",
            "SharedVolume (LocalFast, 4 procs)",
            write_total_ops,
            write_total_bytes,
            ms,
            Vec::new(),
            None,
            "create_write + commit per file across 4 processes",
        ));
    }

    {
        let mut ms = Vec::new();
        for r in 0..=rounds {
            let img = tmp.path().join(format!("w7b_batch_{r}.img"));
            create_write_fixture(&img, WRITE_PROCS)?;
            let t0 = Instant::now();
            spawn_and_wait_workers("write_shared_batch", &img, WRITE_PROCS)?;
            let elapsed = t0.elapsed().as_secs_f64() * 1000.0;
            if r > 0 {
                ms.push(elapsed);
            }
        }
        rows.push(build_row(
            "W7b Multi-Proc Disjoint Writes (4p x 64 x 16K)",
            "Lazy (WAL v2)",
            "SharedVolume (WriteBatch, 4 procs)",
            write_total_ops,
            write_total_bytes,
            ms,
            Vec::new(),
            None,
            "1 coalesced SharedWriteBatch per process",
        ));
    }

    {
        let mut ms = Vec::new();
        for r in 0..=rounds {
            let img = tmp.path().join(format!("w7b_ipc_{r}.img"));
            create_write_fixture(&img, WRITE_PROCS)?;
            let master = OifsSession::open_journaled_ipc(&img, 0)?;
            let t0 = Instant::now();
            spawn_and_wait_workers("write_ipc", &img, WRITE_PROCS - 1)?;
            let root = master.superblock()?.root_inode;
            let dir_id = master.lookup(root, &format!("p{}", WRITE_PROCS - 1))?;
            let mut payload = vec![0u8; WRITE_SIZE];
            fill_pattern(&mut payload, 0x2000 + (WRITE_PROCS - 1) as u64);
            for i in 0..WRITES_PER_PROC {
                let id = master.create_file(dir_id, &format!("f_{i}.bin"))?;
                master.write_data(id, 0, &payload, CompressionMode::Never)?;
            }
            let elapsed = t0.elapsed().as_secs_f64() * 1000.0;
            drop(master);
            if r > 0 {
                ms.push(elapsed);
            }
        }
        rows.push(build_row(
            "W7b Multi-Proc Disjoint Writes (4p x 64 x 16K)",
            "Lazy (WAL v2)",
            "OifsSession IPC (1 Master + 3 Proxies)",
            write_total_ops,
            write_total_bytes,
            ms,
            Vec::new(),
            None,
            "UDS Master-Proxy IPC (maintenance mode)",
        ));
    }

    {
        let mut ms = Vec::new();
        for r in 0..=rounds {
            let img = tmp.path().join(format!("w7b_dm_{r}.img"));
            create_write_fixture(&img, WRITE_PROCS)?;
            let dm = Arc::new(DiskManager::open_file_io_journaled(&img, 0)?);
            let root = dm.superblock().root_inode;
            let mut dirs = Vec::with_capacity(WRITE_PROCS);
            for p in 0..WRITE_PROCS {
                dirs.push(dm.lookup(root, &format!("p{p}"))?);
            }
            let t0 = Instant::now();
            let mut handles = Vec::with_capacity(WRITE_PROCS);
            for (w, dir_id) in dirs.into_iter().enumerate() {
                let d = Arc::clone(&dm);
                handles.push(thread::spawn(move || {
                    let mut payload = vec![0u8; WRITE_SIZE];
                    fill_pattern(&mut payload, 0x2000 + w as u64);
                    for i in 0..WRITES_PER_PROC {
                        d.create_file_with_data(
                            dir_id,
                            &format!("f_{i}.bin"),
                            &payload,
                            CompressionMode::Never,
                        )
                        .unwrap();
                    }
                }));
            }
            for h in handles {
                h.join().unwrap();
            }
            let elapsed = t0.elapsed().as_secs_f64() * 1000.0;
            if r > 0 {
                ms.push(elapsed);
            }
        }
        rows.push(build_row(
            "W7b Multi-Proc Disjoint Writes (4p x 64 x 16K)",
            "Lazy (WAL v2)",
            "DiskManager (Single-Proc 4 threads, FileIo)",
            write_total_ops,
            write_total_bytes,
            ms,
            Vec::new(),
            None,
            "In-process baseline (single write lock)",
        ));
    }

    // -------------------------------------------------------------------------
    // W7c: Large 4 MiB file 4 KiB partial random patch (32 patches)
    // -------------------------------------------------------------------------
    let patch_bytes = (PATCH_COUNT * PATCH_SIZE) as u64;
    let mut base_data = vec![0u8; PATCH_FILE_SIZE];
    for (ci, chunk) in base_data.chunks_mut(CHUNK_SIZE_64K).enumerate() {
        chunk.fill((ci & 0xFF) as u8);
    }
    let patch_payload = vec![0xA5u8; PATCH_SIZE];
    let patch_offsets: Vec<u64> = (0..PATCH_COUNT)
        .map(|i| {
            let chunk = (i * 7 + 3) % (PATCH_FILE_SIZE / CHUNK_SIZE_64K);
            (chunk * CHUNK_SIZE_64K + 512) as u64
        })
        .collect();

    {
        let mut ms = Vec::new();
        for r in 0..=rounds {
            let img = tmp.path().join(format!("w7c_shared_seek_{r}.img"));
            let vol = SharedVolume::create(&img, 32 * MB, shared_opts())?;
            let mut w = vol.create_write("/big.bin")?;
            w.set_compression(CompressionMode::Seekable {
                chunk_size: CHUNK_SIZE_64K as u32,
                level: 1,
            });
            w.write_all(&base_data)?;
            w.commit()?;

            let t0 = Instant::now();
            for &off in &patch_offsets {
                vol.write_chunked_64k("/big.bin", off, &patch_payload, 1)?;
            }
            let elapsed = t0.elapsed().as_secs_f64() * 1000.0;
            if r > 0 {
                ms.push(elapsed);
            }
        }
        rows.push(build_row(
            "W7c 4 MiB File 4K Random Patch (32 patches)",
            "Lazy (WAL v2)",
            "SharedVolume (Seekable 64K partial)",
            PATCH_COUNT,
            patch_bytes,
            ms,
            Vec::new(),
            None,
            "CoW only dirty 64K chunk per patch",
        ));
    }

    {
        let mut ms = Vec::new();
        for r in 0..=rounds {
            let img = tmp.path().join(format!("w7c_shared_full_{r}.img"));
            let vol = SharedVolume::create(&img, 32 * MB, shared_opts())?;
            let mut w = vol.create_write("/big.bin")?;
            w.set_compression(CompressionMode::Never);
            w.write_all(&base_data)?;
            w.commit()?;

            let t0 = Instant::now();
            for &off in &patch_offsets {
                let mut pw = vol.open_write("/big.bin")?;
                pw.write_at(off, &patch_payload)?;
                pw.commit()?;
            }
            let elapsed = t0.elapsed().as_secs_f64() * 1000.0;
            if r > 0 {
                ms.push(elapsed);
            }
        }
        rows.push(build_row(
            "W7c 4 MiB File 4K Random Patch (32 patches)",
            "Lazy (WAL v2)",
            "SharedVolume (Full-file CoW rebuild)",
            PATCH_COUNT,
            patch_bytes,
            ms,
            Vec::new(),
            None,
            "Baseline: rewrites entire 4 MiB file each patch",
        ));
    }

    {
        let mut ms = Vec::new();
        for r in 0..=rounds {
            let img = tmp.path().join(format!("w7c_dm_seek_{r}.img"));
            let dm = DiskManager::open_file_io_journaled(&img, 32 * MB)?;
            let root = dm.superblock().root_inode;
            let id = dm.create_file_with_data(
                root,
                "big.bin",
                &base_data,
                CompressionMode::Seekable {
                    chunk_size: CHUNK_SIZE_64K as u32,
                    level: 1,
                },
            )?;

            let t0 = Instant::now();
            for &off in &patch_offsets {
                dm.write_chunked_64k(id, off, &patch_payload, 1)?;
            }
            let elapsed = t0.elapsed().as_secs_f64() * 1000.0;
            if r > 0 {
                ms.push(elapsed);
            }
        }
        rows.push(build_row(
            "W7c 4 MiB File 4K Random Patch (32 patches)",
            "Lazy (WAL v2)",
            "DiskManager (write_chunked_64k, FileIo)",
            PATCH_COUNT,
            patch_bytes,
            ms,
            Vec::new(),
            None,
            "Single-process Seekable 64K baseline",
        ));
    }

    Ok(())
}
