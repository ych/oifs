//! Integration and concurrency tests for large-file 2-Phase CoW, orphan block
//! reclamation, lock-free metrics observability, and 64-shard `SharedImagePool`.

use oifs::{
    DiskManager, EncryptionCipher, SharedDiskOptions, SharedImagePool, SharedPoolConfig,
    SharedVolume,
};
use std::fs::OpenOptions;
use std::io::{Read, Seek, SeekFrom, Write};
use std::sync::{Arc, Barrier};
use std::thread;
use tempfile::TempDir;

const IMG_SIZE: u64 = 16 * 1024 * 1024;
const SMALL_IMG_SIZE: u64 = 512 * 1024;

#[test]
fn test_two_phase_cow_large_file_parallel_writes_and_metrics() {
    let dir = TempDir::new().unwrap();
    let img = dir.path().join("twophase.img");
    let vol = SharedVolume::create(&img, IMG_SIZE, SharedDiskOptions::default()).unwrap();

    // Small file commit (<= 64 KiB) hits single-phase CoW.
    {
        let mut w = vol.create_write("/small.bin").unwrap();
        w.write_all(&vec![0x5Au8; 16 * 1024]).unwrap();
        w.commit().unwrap();
    }

    // 8 threads concurrently writing large payloads (> 64 KiB) trigger 2-Phase CoW
    // with lock-free contiguous run streaming.
    let n_threads = 8usize;
    let barrier = Arc::new(Barrier::new(n_threads));
    let mut handles = Vec::with_capacity(n_threads);
    for t in 0..n_threads {
        let v = vol.clone();
        let b = barrier.clone();
        handles.push(thread::spawn(move || {
            let path = format!("/large_{t:02}.bin");
            // Non-page-aligned size (140 KiB + 123 B) exercises trailing partial block handling.
            let len = 140 * 1024 + 123 + t * 517;
            let payload: Vec<u8> = (0..len).map(|i| ((i * 7 + t * 29) & 0xFF) as u8).collect();
            b.wait();
            let mut w = v.create_write(&path).unwrap();
            w.write_all(&payload).unwrap();
            let g = w.commit().unwrap();
            assert!(g >= 2);
            // Repeated lookup exercises optimistic dir cache hit counter.
            assert!(v.lookup(&path).is_ok());
            assert!(v.lookup(&path).is_ok());
            let r = v.open_read(&path).unwrap();
            assert_eq!(r.read_all().unwrap(), payload);
        }));
    }
    for h in handles {
        h.join().unwrap();
    }

    // Also test overwriting a large file with another large payload (exercises old_blocks freeing).
    let overwrite_payload = vec![0xA5u8; 192 * 1024 + 77];
    {
        let mut w = vol.open_write("/large_00.bin").unwrap();
        w.write_all(&overwrite_payload).unwrap();
        w.commit().unwrap();
    }
    assert_eq!(
        vol.open_read("/large_00.bin").unwrap().read_all().unwrap(),
        overwrite_payload
    );

    let m = vol.metrics_snapshot();
    assert!(m.two_phase_cow_commits >= 9, "expected >=9 2-phase commits, got {m:?}");
    assert!(m.single_phase_cow_commits >= 1, "expected >=1 single-phase commit, got {m:?}");
    assert!(m.lock_wait.count > 0, "expected lock_wait samples, got {m:?}");
    assert!(m.dir_cache_hits > 0, "expected dir_cache_hits > 0, got {m:?}");

    drop(vol);
    let dm = DiskManager::open_read_only(&img).unwrap();
    let report = dm.verify_integrity();
    assert!(report.is_ok(), "fsck failed after 2-Phase CoW: {report:?}");
}

#[test]
fn test_reclaim_orphan_blocks_clears_leaked_data_bitmap_bits() {
    let dir = TempDir::new().unwrap();
    let img = dir.path().join("orphan.img");
    let vol = SharedVolume::create(&img, 4 * 1024 * 1024, SharedDiskOptions::default()).unwrap();

    let payload = vec![0x3Cu8; 100 * 1024];
    {
        let mut w = vol.create_write("/live.bin").unwrap();
        w.write_all(&payload).unwrap();
        w.commit().unwrap();
    }
    let sb = vol.superblock();
    assert_eq!(vol.reclaim_orphan_blocks().unwrap(), 0);

    // Manually set 5 unreferenced high data-bitmap bits to simulate a writer
    // killed during Phase 2 before Phase 3 WAL commit.
    let db_off = sb.data_bitmap_block * 4096;
    let data_cap = sb.block_count - sb.data_block_start;
    assert!(data_cap > 200);
    let orphan_rels = [data_cap - 10, data_cap - 9, data_cap - 8, data_cap - 7, data_cap - 6];
    {
        let mut f = OpenOptions::new().read(true).write(true).open(&img).unwrap();
        let mut bm = vec![0u8; (sb.data_bitmap_blocks() as usize) * 4096];
        f.seek(SeekFrom::Start(db_off)).unwrap();
        f.read_exact(&mut bm).unwrap();
        for &rel in &orphan_rels {
            let byte = (rel / 8) as usize;
            let bit = 1u8 << (rel % 8);
            assert_eq!(bm[byte] & bit, 0, "expected target bit to be free");
            bm[byte] |= bit;
        }
        f.seek(SeekFrom::Start(db_off)).unwrap();
        f.write_all(&bm).unwrap();
        f.sync_data().unwrap();
    }

    let reclaimed = vol.reclaim_orphan_blocks().unwrap();
    assert_eq!(reclaimed, 5);
    assert_eq!(vol.metrics_snapshot().orphan_blocks_reclaimed, 5);
    assert_eq!(vol.reclaim_orphan_blocks().unwrap(), 0);
    assert_eq!(vol.open_read("/live.bin").unwrap().read_all().unwrap(), payload);

    drop(vol);
    let dm = DiskManager::open_read_only(&img).unwrap();
    assert!(dm.verify_integrity().is_ok());
}

#[test]
fn test_shared_image_pool_many_images_bounded_fd_and_concurrent_eviction() {
    let dir = TempDir::new().unwrap();
    let num_images = 64usize;
    let mut paths = Vec::with_capacity(num_images);
    for i in 0..num_images {
        let p = dir.path().join(format!("img_{i:03}.img"));
        let v = SharedVolume::create(&p, SMALL_IMG_SIZE, SharedDiskOptions::default()).unwrap();
        let mut w = v.create_write("/id.txt").unwrap();
        w.write_all(format!("image-{i}").as_bytes()).unwrap();
        w.commit().unwrap();
        paths.push(p);
    }

    let pool = SharedImagePool::with_capacity(12);
    let paths_arc = Arc::new(paths);
    let n_threads = 12usize;
    let barrier = Arc::new(Barrier::new(n_threads));
    let mut handles = Vec::with_capacity(n_threads);
    for t in 0..n_threads {
        let p = pool.clone();
        let ps = paths_arc.clone();
        let b = barrier.clone();
        handles.push(thread::spawn(move || {
            b.wait();
            for step in 0..32usize {
                let idx = (t * 7 + step * 3) % num_images;
                if step % 3 == 0 {
                    let v = p.get_or_open(&ps[idx]).unwrap();
                    let r = v.open_read("/id.txt").unwrap();
                    assert_eq!(r.read_all().unwrap(), format!("image-{idx}").as_bytes());
                } else {
                    let ro = p.get_or_open_read_only(&ps[idx]).unwrap();
                    let r = ro.open_read("/id.txt").unwrap();
                    assert_eq!(r.read_all().unwrap(), format!("image-{idx}").as_bytes());
                }
            }
        }));
    }
    for h in handles {
        h.join().unwrap();
    }

    let stats = pool.stats();
    assert!(stats.evictions > 20, "expected heavy eviction churn, got {stats:?}");
    assert!(stats.hits > 0, "expected pool cache hits, got {stats:?}");

    let drained = pool.evict_idle();
    assert!(drained <= num_images * 2);
    assert_eq!(pool.open_count(), 0);
}

#[test]
fn test_shared_image_pool_protects_active_leases_from_eviction() {
    let dir = TempDir::new().unwrap();
    let num_images = 24usize;
    let mut paths = Vec::with_capacity(num_images);
    for i in 0..num_images {
        let p = dir.path().join(format!("pin_{i:02}.img"));
        let v = SharedVolume::create(&p, SMALL_IMG_SIZE, SharedDiskOptions::default()).unwrap();
        let mut w = v.create_write("/data.txt").unwrap();
        w.write_all(format!("val-{i}").as_bytes()).unwrap();
        w.commit().unwrap();
        paths.push(p);
    }

    let pool = SharedImagePool::new(SharedPoolConfig {
        max_open_volumes: 4,
        ..Default::default()
    });
    let pinned_vol = pool.get_or_open(&paths[0]).unwrap();
    let pinned_reader = pinned_vol.open_read("/data.txt").unwrap();

    for p in &paths[1..] {
        let v = pool.get_or_open_read_only(p).unwrap();
        assert!(v.open_read("/data.txt").is_ok());
    }

    let stats = pool.stats();
    assert!(
        stats.eviction_skipped_busy > 0,
        "expected active volume #0 to be protected from eviction, got {stats:?}"
    );
    assert_eq!(pinned_reader.read_all().unwrap(), b"val-0");

    drop(pinned_reader);
    drop(pinned_vol);
    pool.evict_idle();
    assert_eq!(pool.open_count(), 0);
}

#[test]
fn test_shared_image_pool_encrypted_read_only_and_rw_coexistence() {
    let dir = TempDir::new().unwrap();
    let img = dir.path().join("pool_enc.img");
    {
        let v = SharedVolume::create_with_password(
            &img,
            2 * 1024 * 1024,
            "pool-secret-pass",
            EncryptionCipher::Aes256Gcm,
            SharedDiskOptions::default(),
        )
        .unwrap();
        let mut w = v.create_write("/secret.txt").unwrap();
        w.write_all(b"v1-secret").unwrap();
        w.commit().unwrap();
    }

    let pool = SharedImagePool::with_capacity(8);
    let rw = pool.get_or_open_with_password(&img, "pool-secret-pass").unwrap();
    let ro = pool
        .get_or_open_read_only_with_password(&img, "pool-secret-pass")
        .unwrap();
    assert_eq!(ro.open_read("/secret.txt").unwrap().read_all().unwrap(), b"v1-secret");

    let mut w = rw.open_write("/secret.txt").unwrap();
    w.write_all(b"v2-secret").unwrap();
    w.commit().unwrap();
    assert_eq!(ro.open_read("/secret.txt").unwrap().read_all().unwrap(), b"v2-secret");

    assert!(pool.remove(&img, false));
    assert!(pool.remove(&img, true));
    assert_eq!(pool.open_count(), 0);
}
