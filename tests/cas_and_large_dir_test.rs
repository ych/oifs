//! FS-layer CAS (`write_if_unchanged` / `set_xattr_if_unchanged`) and adaptive
//! large-directory indexed mode.

use oifs::disk::{CompressionMode, DiskManager, DiskManagerError};
use oifs::inode::{INODE_FLAG_LARGE_DIR, LARGE_DIR_BLOCK_THRESHOLD};
use std::sync::Arc;

fn fresh_image(name: &str, journaled: bool) -> (String, DiskManager) {
    let path = format!("{name}.img").replace(' ', "_");
    let _ = std::fs::remove_file(&path);
    let _ = std::fs::remove_file(format!("{path}.old"));
    let dm = DiskManager::open_with_options(
        &path,
        32 * 1024 * 1024,
        None,
        journaled,
        oifs::storage::StorageMode::default(),
    )
    .expect("open image");
    (path, dm)
}

fn cleanup(path: &str) {
    let _ = std::fs::remove_file(path);
    let _ = std::fs::remove_file(format!("{path}.old"));
}

#[test]
fn cas_write_prevents_lost_update_and_persists_generation() {
    for journaled in [false, true] {
        let (path, dm) = fresh_image(&format!("cas_write_{journaled}"), journaled);
        let root = dm.superblock().root_inode;
        let file = dm
            .create_file_with_data(root, "cfg.txt", b"v0", CompressionMode::Never)
            .expect("create");

        let g0 = dm.inode_generation(file).expect("gen");
        assert!(g0 >= 1, "creation must advance generation, got {g0}");

        // Two workers read the same generation; only the first CAS may land.
        let g1 = dm
            .write_if_unchanged(file, g0, 0, b"v1", CompressionMode::Never)
            .expect("first CAS write");
        assert_eq!(g1, g0 + 1);

        let conflict = dm.write_if_unchanged(file, g0, 0, b"v2", CompressionMode::Never);
        assert!(
            matches!(
                conflict,
                Err(DiskManagerError::GenerationConflict {
                    expected: e,
                    found: f,
                    ..
                }) if e == g0 && f == g1
            ),
            "stale CAS must conflict, got {conflict:?}"
        );
        assert_eq!(dm.read_data(file).expect("read"), b"v1");

        // Ordinary (non-CAS) writes also advance the generation.
        dm.write_data(file, 0, b"v3", CompressionMode::Never)
            .expect("plain write");
        assert_eq!(dm.inode_generation(file).expect("gen"), g1 + 1);
        dm.truncate(file, 1).expect("truncate");
        assert_eq!(dm.inode_generation(file).expect("gen"), g1 + 2);

        // Generation survives reopen; a pre-reopen expectation fails safe.
        let found = dm.inode_generation(file).unwrap();
        drop(dm);
        let dm = DiskManager::open_with_options(
            &path,
            32 * 1024 * 1024,
            None,
            journaled,
            oifs::storage::StorageMode::default(),
        )
        .expect("reopen");
        assert_eq!(dm.inode_generation(file).expect("gen"), found);
        assert!(matches!(
            dm.write_if_unchanged(file, g0, 0, b"vx", CompressionMode::Never),
            Err(DiskManagerError::GenerationConflict { .. })
        ));
        cleanup(&path);
    }
}

#[test]
fn cas_concurrent_workers_never_lose_an_update() {
    let (path, dm) = fresh_image("cas_threads", false);
    let root = dm.superblock().root_inode;
    let file = dm
        .create_file_with_data(root, "counter", b"0", CompressionMode::Never)
        .expect("create");
    let dm = Arc::new(dm);

    const WORKERS: u64 = 4;
    const PER_WORKER: u64 = 25;
    let mut handles = Vec::new();
    for _ in 0..WORKERS {
        let dm = Arc::clone(&dm);
        handles.push(std::thread::spawn(move || {
            for _ in 0..PER_WORKER {
                loop {
                    let generation = dm.inode_generation(file).expect("gen");
                    let cur: u64 = std::str::from_utf8(&dm.read_data(file).expect("read"))
                        .expect("utf8")
                        .parse()
                        .expect("counter");
                    let next = (cur + 1).to_string().into_bytes();
                    match dm.write_if_unchanged(file, generation, 0, &next, CompressionMode::Never)
                    {
                        Ok(_) => break,
                        Err(DiskManagerError::GenerationConflict { .. }) => continue,
                        Err(e) => panic!("unexpected CAS error: {e:?}"),
                    }
                }
            }
        }));
    }
    for h in handles {
        h.join().expect("worker");
    }

    let final_val: u64 = std::str::from_utf8(&dm.read_data(file).expect("read"))
        .expect("utf8")
        .parse()
        .expect("counter");
    assert_eq!(
        final_val,
        WORKERS * PER_WORKER,
        "every increment must land exactly once"
    );
    cleanup(&path);
}

#[test]
fn cas_xattr_set_conflicts_on_stale_generation() {
    let (path, dm) = fresh_image("cas_xattr", false);
    let root = dm.superblock().root_inode;
    let file = dm
        .create_file_with_data(root, "doc", b"data", CompressionMode::Never)
        .expect("create");

    let g0 = dm.inode_generation(file).expect("gen");
    let g1 = dm
        .set_xattr_if_unchanged(file, "user.owner", b"alice", 0, g0)
        .expect("first CAS xattr");
    assert_eq!(g1, g0 + 1);
    assert_eq!(
        dm.get_xattr(file, "user.owner").expect("get").as_deref(),
        Some(b"alice".as_slice())
    );

    // Stale expectation: refused, previous value untouched.
    assert!(matches!(
        dm.set_xattr_if_unchanged(file, "user.owner", b"bob", 0, g0),
        Err(DiskManagerError::GenerationConflict { .. })
    ));
    assert_eq!(
        dm.get_xattr(file, "user.owner").expect("get").as_deref(),
        Some(b"alice".as_slice())
    );

    // Fresh expectation lands.
    let g2 = dm
        .set_xattr_if_unchanged(file, "user.owner", b"bob", 0, g1)
        .expect("second CAS xattr");
    assert_eq!(g2, g1 + 1);
    assert_eq!(
        dm.get_xattr(file, "user.owner").expect("get").as_deref(),
        Some(b"bob".as_slice())
    );
    cleanup(&path);
}

#[test]
fn cas_write_on_seekable_chunked_file() {
    let (path, dm) = fresh_image("cas_seekable", false);
    let root = dm.superblock().root_inode;
    let seekable = CompressionMode::Seekable {
        chunk_size: 65536,
        level: 1,
    };
    let file = dm
        .create_file_with_data(root, "seq.bin", &b"a".repeat(70_000), seekable)
        .expect("create seekable");
    let g0 = dm.inode_generation(file).expect("gen");
    let g1 = dm
        .write_if_unchanged(file, g0, 0, &b"b".repeat(70_000), seekable)
        .expect("CAS seekable write");
    assert_eq!(g1, g0 + 1);
    assert!(matches!(
        dm.write_if_unchanged(file, g0, 0, &b"c".repeat(16), seekable),
        Err(DiskManagerError::GenerationConflict { .. })
    ));
    assert_eq!(dm.read_data(file).expect("read")[0], b'b');
    cleanup(&path);
}

#[test]
fn large_directory_upgrades_to_indexed_mode_and_stays_correct() {
    let (path, dm) = fresh_image("large_dir", false);
    let root = dm.superblock().root_inode;
    let big = dm.create_directory(root, "big").expect("mkdir");
    let small = dm.create_directory(root, "small").expect("mkdir small");

    // Small directories keep the compact layout (flag clear).
    let small_id = dm.create_file(small, "only").expect("create small file");
    let small_inode = dm.read_inode(small).expect("read small");
    assert_eq!(small_inode.flags & INODE_FLAG_LARGE_DIR, 0);
    assert!(!small_inode.is_large_dir());
    let _ = small_id;

    const N: u64 = 1500;
    for i in 0..N {
        dm.create_file(big, &format!("entry_{i:04}.dat"))
            .expect("create entry");
    }

    let big_inode = dm.read_inode(big).expect("read big");
    let blocks = DiskManager::dir_num_blocks(&big_inode);
    assert!(
        blocks > LARGE_DIR_BLOCK_THRESHOLD,
        "expected >{LARGE_DIR_BLOCK_THRESHOLD} blocks, got {blocks}"
    );
    assert_ne!(
        big_inode.flags & INODE_FLAG_LARGE_DIR,
        0,
        "large directory must be flagged indexed"
    );
    assert!(big_inode.is_large_dir());

    // Lookups stay correct across the whole directory, including misses.
    for i in [0u64, 1, 42, N / 2, N - 2, N - 1] {
        dm.lookup(big, &format!("entry_{i:04}.dat"))
            .expect("lookup existing");
    }
    assert!(dm.lookup(big, "entry_9999.dat").is_err());

    // Deletions keep the index consistent.
    for i in [0u64, 7, N - 1] {
        dm.delete_file(big, &format!("entry_{i:04}.dat"))
            .expect("delete");
        assert!(dm.lookup(big, &format!("entry_{i:04}.dat")).is_err());
    }
    assert_eq!(dm.list_dir(big).expect("list").len() as u64, N - 3);

    // Indexed flag persists across reopen (cold promotion stays immediate).
    drop(dm);
    let dm = DiskManager::open_with_options(
        &path,
        32 * 1024 * 1024,
        None,
        false,
        oifs::storage::StorageMode::default(),
    )
    .expect("reopen");
    let big_inode = dm.read_inode(big).expect("read big after reopen");
    assert_ne!(big_inode.flags & INODE_FLAG_LARGE_DIR, 0);
    dm.lookup(big, "entry_0042.dat")
        .expect("lookup after reopen");
    assert!(dm.lookup(big, "nope.dat").is_err());
    cleanup(&path);
}
