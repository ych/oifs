//! Integration, multi-threaded, multi-process, and SIGKILL crash-recovery
//! tests for the daemonless, zero-sidecar `SharedVolume` engine.

use oifs::disk::CompressionMode;
use oifs::{
    AutoGrowConfig, DiskManager, DiskManagerError, DurabilityMode, EffectiveCoherence,
    EncryptionCipher, FilterConfig, OpenWriteBehavior, PathWalkMode, SharedCoherenceMode,
    SharedDiskOptions, SharedVolume,
};
use std::process::Command;
use std::sync::{Arc, Barrier};
use std::thread;
use std::time::Duration;
use tempfile::TempDir;

const IMG_SIZE: u64 = 16 * 1024 * 1024;

#[test]
fn test_shared_volume_multithread_distinct_files_and_same_file_exclusive() {
    let dir = TempDir::new().unwrap();
    let img = dir.path().join("mt.img");
    let vol = SharedVolume::create(&img, IMG_SIZE, SharedDiskOptions::default()).unwrap();

    // Pre-create a shared file to test single-thread write exclusivity.
    {
        let mut w = vol.create_write("/exclusive.bin").unwrap();
        w.write_all(b"initial").unwrap();
        assert_eq!(w.commit().unwrap(), 2);
    }

    // 1. FailFastBusy rejects a second concurrent writer on the same file.
    {
        let mut w1 = vol.open_write("/exclusive.bin").unwrap();
        let err = match vol.open_write("/exclusive.bin") {
            Ok(_) => panic!("second writer on same inode must fail"),
            Err(e) => e,
        };
        assert!(
            matches!(err, DiskManagerError::AlreadyOpenForWrite { .. }),
            "expected AlreadyOpenForWrite, got {err:?}"
        );
        // Dropping without commit must leave on-disk bytes & generation untouched.
        w1.write_all(b"aborted").unwrap();
        drop(w1);

        let r = vol.open_read("/exclusive.bin").unwrap();
        assert_eq!(r.read_all().unwrap(), b"initial");
        assert_eq!(r.generation(), 2);
    }

    // 2. WaitTimeout blocks the second writer until the first commits.
    {
        let wait_opts = SharedDiskOptions {
            open_write_behavior: OpenWriteBehavior::WaitTimeout,
            lock_timeout: Duration::from_secs(5),
            ..Default::default()
        };
        let vol_wait = SharedVolume::open(&img, wait_opts).unwrap();
        let mut w1 = vol_wait.open_write("/exclusive.bin").unwrap();
        let vol_w2 = vol_wait.clone();
        let handle = thread::spawn(move || {
            let mut w2 = vol_w2.open_write("/exclusive.bin").unwrap();
            assert_eq!(w2.read_current().unwrap(), b"from_w1");
            w2.write_all(b"from_w2").unwrap();
            w2.commit().unwrap()
        });
        thread::sleep(Duration::from_millis(60));
        w1.write_all(b"from_w1").unwrap();
        assert_eq!(w1.commit().unwrap(), 3);
        let gen2 = handle.join().unwrap();
        assert_eq!(gen2, 4);
        assert_eq!(
            vol.open_read("/exclusive.bin").unwrap().read_all().unwrap(),
            b"from_w2"
        );
    }

    // 3. 16 threads concurrently creating, writing, and reading 16 distinct files.
    let n_threads = 16usize;
    let barrier = Arc::new(Barrier::new(n_threads));
    let mut handles = Vec::with_capacity(n_threads);
    for t in 0..n_threads {
        let v = vol.clone();
        let b = barrier.clone();
        handles.push(thread::spawn(move || {
            let path = format!("/file_{t:02}.bin");
            let payload: Vec<u8> = (0..12_288).map(|i| ((i + t * 17) & 0xFF) as u8).collect();
            b.wait();
            let mut w = v.create_write(&path).unwrap();
            w.write_all(&payload).unwrap();
            let g = w.commit().unwrap();
            assert!(g >= 2);
            let r = v.open_read(&path).unwrap();
            assert_eq!(r.read_all().unwrap(), payload);
        }));
    }
    for h in handles {
        h.join().unwrap();
    }

    drop(vol);
    let dm = DiskManager::open_read_only(&img).unwrap();
    let report = dm.verify_integrity();
    assert!(report.is_ok(), "fsck failed: {report:?}");
}

#[test]
fn test_shared_volume_multithread_reader_refcount_coalescing() {
    let dir = TempDir::new().unwrap();
    let img = dir.path().join("readers.img");
    let vol = SharedVolume::create(&img, IMG_SIZE, SharedDiskOptions::default()).unwrap();
    {
        let mut w = vol.create_write("/shared.txt").unwrap();
        w.write_all(b"stable-payload").unwrap();
        w.commit().unwrap();
    }

    let n_readers = 8usize;
    let mut readers = Vec::with_capacity(n_readers);
    for _ in 0..n_readers {
        readers.push(vol.open_read("/shared.txt").unwrap());
    }

    // While any reader remains open, a FailFastBusy writer must be rejected.
    for _ in 0..(n_readers - 1) {
        let r = readers.pop().unwrap();
        assert_eq!(r.read_all().unwrap(), b"stable-payload");
        drop(r);
        let err = match vol.open_write("/shared.txt") {
            Ok(_) => panic!("writer must be blocked while readers remain active"),
            Err(e) => e,
        };
        assert!(matches!(err, DiskManagerError::AlreadyOpenForWrite { .. }));
    }

    // Drop the final reader; writer must now succeed immediately.
    drop(readers.pop().unwrap());
    let mut w = vol.open_write("/shared.txt").unwrap();
    w.write_all(b"updated-payload").unwrap();
    w.commit().unwrap();
    assert_eq!(
        vol.open_read("/shared.txt").unwrap().read_all().unwrap(),
        b"updated-payload"
    );
}

#[test]
fn test_shared_volume_encrypted_compressed_and_network_strict() {
    let dir = TempDir::new().unwrap();
    let img = dir.path().join("enc.img");
    let opts = SharedDiskOptions {
        coherence: SharedCoherenceMode::NetworkStrict,
        path_walk_mode: PathWalkMode::StrictLockedWalk,
        durability: DurabilityMode::Strict,
        ..Default::default()
    };
    let vol = SharedVolume::create_with_password(
        &img,
        IMG_SIZE,
        "correct-horse-battery",
        EncryptionCipher::Aes256Gcm,
        opts,
    )
    .unwrap();
    assert_eq!(vol.coherence_mode(), EffectiveCoherence::NetworkStrict);

    vol.mkdir("/dir_a").unwrap();
    vol.mkdir("/dir_b").unwrap();

    // Write structured numeric payload with Delta filter + Zstd + AES-256-GCM.
    let mut payload = Vec::with_capacity(4096 * 4);
    for i in 0u32..4096 {
        payload.extend_from_slice(&i.wrapping_mul(13).to_le_bytes());
    }
    let mut w = vol.create_write("/dir_a/wave.bin").unwrap();
    w.set_compression(CompressionMode::Stream { level: 1 })
        .set_filters(FilterConfig {
            typesize: 4,
            delta: true,
            shuffle: false,
            bitshuffle: false,
        });
    w.write_all(&payload).unwrap();
    w.commit().unwrap();

    // Cross-directory encrypted rename (SIV filename re-encryption).
    vol.rename("/dir_a/wave.bin", "/dir_b/moved.bin").unwrap();
    assert!(vol.lookup("/dir_a/wave.bin").is_err());
    let r = vol.open_read("/dir_b/moved.bin").unwrap();
    assert_eq!(r.read_all().unwrap(), payload);
    let mut partial = vec![0u8; 64];
    assert_eq!(r.read_at(128, &mut partial).unwrap(), 64);
    assert_eq!(&partial[..], &payload[128..192]);
    drop(r);

    let entries = vol.list_dir("/dir_b").unwrap();
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].name, "moved.bin");

    // Verify interoperability with `DiskManager::open_read_only_with_password`.
    drop(vol);
    let dm = DiskManager::open_read_only_with_password(&img, Some("correct-horse-battery")).unwrap();
    let root = dm.superblock().root_inode;
    let db = dm.lookup(root, "dir_b").unwrap();
    let moved = dm.lookup(db, "moved.bin").unwrap();
    assert_eq!(dm.read_data(moved).unwrap(), payload);
    assert!(dm.verify_integrity().is_ok());
}

#[test]
fn test_shared_volume_rejects_range_async_and_coexists_with_shared_ro() {
    let dir = TempDir::new().unwrap();
    let img = dir.path().join("ro.img");

    let bad_opts = SharedDiskOptions {
        durability: DurabilityMode::RangeAsync,
        ..Default::default()
    };
    assert!(SharedVolume::create(&img, IMG_SIZE, bad_opts).is_err());

    let rw = SharedVolume::create(&img, IMG_SIZE, SharedDiskOptions::default()).unwrap();
    let mut w = rw.create_write("/doc.txt").unwrap();
    w.write_all(b"v1").unwrap();
    w.commit().unwrap();

    // Shared read-only holds zero locks when idle so an occasional writer is never blocked.
    let ro = SharedVolume::open_read_only(&img, SharedDiskOptions::default()).unwrap();
    assert!(ro.is_read_only());
    assert!(ro.open_write("/doc.txt").is_err());
    assert_eq!(ro.open_read("/doc.txt").unwrap().read_all().unwrap(), b"v1");

    let mut w2 = rw.open_write("/doc.txt").unwrap();
    w2.write_all(b"v2-updated").unwrap();
    w2.commit().unwrap();
    assert_eq!(
        ro.open_read("/doc.txt").unwrap().read_all().unwrap(),
        b"v2-updated"
    );

    // Non-shared `DiskManager::open` (whole-file F_WRLCK) must be excluded while a lease is held.
    let active_reader = ro.open_read("/doc.txt").unwrap();
    assert!(
        DiskManager::open_file_io(&img, IMG_SIZE).is_err(),
        "Standalone open must fail while SharedFileReader holds a byte-range lease"
    );
    drop(active_reader);
}

#[test]
fn test_shared_volume_inplace_auto_grow() {
    let dir = TempDir::new().unwrap();
    let img = dir.path().join("grow.img");
    let opts = SharedDiskOptions {
        auto_grow: AutoGrowConfig {
            enabled: true,
            growth_factor: 2.0,
            max_size_bytes: 32 * 1024 * 1024,
            ..Default::default()
        },
        ..Default::default()
    };
    // Initial size 512 KiB (data area < 400 KiB), write 1.2 MiB payload to trigger InPlace grow.
    let vol = SharedVolume::create(&img, 512 * 1024, opts).unwrap();
    let big: Vec<u8> = (0..(1200 * 1024)).map(|i| ((i * 31) & 0xFF) as u8).collect();
    let mut w = vol.create_write("/big.bin").unwrap();
    w.write_all(&big).unwrap();
    w.commit().unwrap();

    assert!(vol.superblock().block_count * 4096 > 1200 * 1024);
    assert_eq!(vol.open_read("/big.bin").unwrap().read_all().unwrap(), big);
    drop(vol);
    assert!(DiskManager::open_read_only(&img).unwrap().verify_integrity().is_ok());
}

// -----------------------------------------------------------------------------
// Multi-process tests (named with `multiprocess` for TSAN_SKIP_MULTIPROCESS=1)
// -----------------------------------------------------------------------------

#[test]
fn test_shared_volume_multiprocess_neighbor_inodes_and_cas() {
    if let Ok(role) = std::env::var("OIFS_SHARED_TEST_ROLE") {
        let img = std::path::PathBuf::from(std::env::var("OIFS_SHARED_TEST_IMG").unwrap());
        let opts = SharedDiskOptions {
            open_write_behavior: OpenWriteBehavior::WaitTimeout,
            lock_timeout: Duration::from_secs(10),
            ..Default::default()
        };
        let vol = SharedVolume::open(&img, opts).unwrap();
        if role == "neighbor" {
            let mut w = vol.open_write("/a.txt").unwrap();
            w.write_all(b"child-updated-a").unwrap();
            w.commit().unwrap();
            return;
        }
        if let Some(worker_idx) = role.strip_prefix("cas_") {
            let wid: usize = worker_idx.parse().unwrap();
            let worker_file = format!("/w_{wid}.dat");
            let data = vec![(wid as u8).wrapping_add(1); 8192];
            let mut wf = vol.create_write(&worker_file).unwrap();
            wf.write_all(&data).unwrap();
            wf.commit().unwrap();

            for _ in 0..5 {
                loop {
                    let mut wc = vol.open_write("/counter.txt").unwrap();
                    let cur: u64 = String::from_utf8(wc.read_current().unwrap())
                        .unwrap()
                        .trim()
                        .parse()
                        .unwrap();
                    let expected_gen = wc.base_generation();
                    wc.write_all(format!("{}", cur + 1).as_bytes()).unwrap();
                    match wc.commit_if_generation(expected_gen) {
                        Ok(_) => break,
                        Err(DiskManagerError::GenerationConflict { .. }) => continue,
                        Err(e) => panic!("unexpected CAS error: {e:?}"),
                    }
                }
            }
            return;
        }
        panic!("unknown role: {role}");
    }

    let dir = TempDir::new().unwrap();
    let img = dir.path().join("mp.img");
    let vol = SharedVolume::create(&img, IMG_SIZE, SharedDiskOptions::default()).unwrap();
    {
        let mut wa = vol.create_write("/a.txt").unwrap();
        wa.write_all(b"initial-a").unwrap();
        wa.commit().unwrap();
        let mut wb = vol.create_write("/b.txt").unwrap();
        wb.write_all(b"initial-b").unwrap();
        wb.commit().unwrap();
        let mut wc = vol.create_write("/counter.txt").unwrap();
        wc.write_all(b"0").unwrap();
        wc.commit().unwrap();
    }

    // Prime parent's cache with neighbor inode `/b.txt` (same 4 KiB inode table block as `/a.txt`).
    assert_eq!(vol.open_read("/b.txt").unwrap().read_all().unwrap(), b"initial-b");
    let gen_a_before = vol.open_read("/a.txt").unwrap().generation();

    let exe = std::env::current_exe().unwrap();
    let status = Command::new(&exe)
        .args(["--exact", "test_shared_volume_multiprocess_neighbor_inodes_and_cas", "--nocapture"])
        .env("OIFS_SHARED_TEST_ROLE", "neighbor")
        .env("OIFS_SHARED_TEST_IMG", &img)
        .status()
        .unwrap();
    assert!(status.success(), "neighbor child failed");

    // Parent must immediately see child's update to `/a.txt` with zero 4 KiB false sharing.
    let ra = vol.open_read("/a.txt").unwrap();
    assert!(ra.generation() > gen_a_before);
    assert_eq!(ra.read_all().unwrap(), b"child-updated-a");
    drop(ra);

    // Spawn 4 concurrent child processes updating distinct files + contesting `/counter.txt` via CAS.
    let mut children = Vec::new();
    for wid in 0..4 {
        children.push(
            Command::new(&exe)
                .args(["--exact", "test_shared_volume_multiprocess_neighbor_inodes_and_cas", "--nocapture"])
                .env("OIFS_SHARED_TEST_ROLE", format!("cas_{wid}"))
                .env("OIFS_SHARED_TEST_IMG", &img)
                .spawn()
                .unwrap(),
        );
    }
    for mut c in children {
        assert!(c.wait().unwrap().success(), "cas child failed");
    }

    for wid in 0..4 {
        let data = vol
            .open_read(&format!("/w_{wid}.dat"))
            .unwrap()
            .read_all()
            .unwrap();
        assert_eq!(data, vec![(wid as u8).wrapping_add(1); 8192]);
    }
    let final_count: u64 = String::from_utf8(
        vol.open_read("/counter.txt").unwrap().read_all().unwrap(),
    )
    .unwrap()
    .trim()
    .parse()
    .unwrap();
    assert_eq!(final_count, 20, "lost update detected in multiprocess CAS");

    drop(vol);
    assert!(DiskManager::open_read_only(&img).unwrap().verify_integrity().is_ok());
}

#[test]
fn test_shared_volume_multiprocess_sigkill_recovery() {
    if std::env::var("OIFS_SHARED_KILL_CHILD").is_ok() {
        let img = std::path::PathBuf::from(std::env::var("OIFS_SHARED_TEST_IMG").unwrap());
        let opts = SharedDiskOptions {
            open_write_behavior: OpenWriteBehavior::WaitTimeout,
            lock_timeout: Duration::from_secs(10),
            ..Default::default()
        };
        let vol = SharedVolume::open(&img, opts).unwrap();
        for i in 0..500u64 {
            let mut w = vol.open_write("/target.bin").unwrap();
            w.write_all(&vec![(i & 0xFF) as u8; 16 * 1024]).unwrap();
            let _ = w.commit();
        }
        return;
    }

    let dir = TempDir::new().unwrap();
    let img = dir.path().join("kill.img");
    let vol = SharedVolume::create(&img, IMG_SIZE, SharedDiskOptions::default()).unwrap();
    {
        let mut w = vol.create_write("/target.bin").unwrap();
        w.write_all(b"seed").unwrap();
        w.commit().unwrap();
        let mut ws = vol.create_write("/stable.bin").unwrap();
        ws.write_all(b"never-touched").unwrap();
        ws.commit().unwrap();
    }
    drop(vol);

    let exe = std::env::current_exe().unwrap();
    let mut child = Command::new(&exe)
        .args(["--exact", "test_shared_volume_multiprocess_sigkill_recovery", "--nocapture"])
        .env("OIFS_SHARED_KILL_CHILD", "1")
        .env("OIFS_SHARED_TEST_IMG", &img)
        .spawn()
        .unwrap();

    thread::sleep(Duration::from_millis(80));
    unsafe {
        libc::kill(child.id() as libc::pid_t, libc::SIGKILL);
    }
    let _ = child.wait();

    // Parent must immediately recover locks & WAL and pass full fsck.
    let recovered = SharedVolume::open(&img, SharedDiskOptions::default()).unwrap();
    assert_eq!(
        recovered.open_read("/stable.bin").unwrap().read_all().unwrap(),
        b"never-touched"
    );
    let mut w = recovered.open_write("/target.bin").unwrap();
    w.write_all(b"post-recovery-ok").unwrap();
    w.commit().unwrap();
    assert_eq!(
        recovered.open_read("/target.bin").unwrap().read_all().unwrap(),
        b"post-recovery-ok"
    );
    drop(recovered);

    let dm = DiskManager::open_read_only(&img).unwrap();
    let report = dm.verify_integrity();
    assert!(report.is_ok(), "fsck failed after SIGKILL recovery: {report:?}");
}
