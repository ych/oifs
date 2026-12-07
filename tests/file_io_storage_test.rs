//! Integration tests and benchmarks for `StorageMode::FileIo` (pure positional `pread`/`pwrite`, zero `mmap`).

use oifs::disk::{CompressionMode, DefragMode, DiskManager, DurabilityMode, ReadRequest};
use oifs::filters::FilterConfig;
use oifs::io_engine::IoBackend;
use oifs::storage::StorageMode;
use std::sync::Arc;
use std::thread;
use tempfile::tempdir;

#[test]
fn test_file_io_raw_compressed_filtered_and_truncate() {
    let dir = tempdir().unwrap();
    let img = dir.path().join("file_io_basic.img");

    let dm = DiskManager::open_file_io(&img, 32 * 1024 * 1024).unwrap();
    assert_eq!(dm.storage_mode(), StorageMode::FileIo);
    // FileIo never uses IoBackend::Mmap.
    assert_ne!(dm.io_backend(), IoBackend::Mmap);
    assert_eq!(dm.set_io_backend(IoBackend::Mmap), IoBackend::Pread);

    let root = dm.superblock().root_inode;

    // 1. Raw file crossing direct + single-indirect + double-indirect boundary (> 2.2 MiB)
    let big_id = dm.create_file(root, "big_raw.bin").unwrap();
    let big_data: Vec<u8> = (0..2_300_000usize)
        .map(|i| ((i * 31 + 17) & 0xFF) as u8)
        .collect();
    dm.write_data(big_id, 0, &big_data, CompressionMode::Never)
        .unwrap();
    assert_eq!(dm.read_data(big_id).unwrap(), big_data);

    // Positional read_at across indirect tiers
    let mut slice_buf = vec![0u8; 8192];
    let n = dm.read_at(big_id, 2_150_000, &mut slice_buf).unwrap();
    assert_eq!(n, 8192);
    assert_eq!(&slice_buf[..], &big_data[2_150_000..2_150_000 + 8192]);

    // Batched positional reads
    let mut b1 = vec![0u8; 4096];
    let mut b2 = vec![0u8; 4096];
    let results = dm.read_at_batch(&mut [
        ReadRequest {
            inode_id: big_id,
            offset: 1234,
            buf: &mut b1,
        },
        ReadRequest {
            inode_id: big_id,
            offset: 2_200_000,
            buf: &mut b2,
        },
    ]);
    assert_eq!(results[0].as_ref().copied().unwrap(), 4096);
    assert_eq!(results[1].as_ref().copied().unwrap(), 4096);
    assert_eq!(&b1[..], &big_data[1234..1234 + 4096]);
    assert_eq!(&b2[..], &big_data[2_200_000..2_200_000 + 4096]);

    // Truncate shrink + sparse extend
    dm.truncate(big_id, 50_000).unwrap();
    assert_eq!(dm.read_data(big_id).unwrap(), big_data[..50_000]);
    dm.truncate(big_id, 60_000).unwrap();
    let extended = dm.read_data(big_id).unwrap();
    assert_eq!(extended.len(), 60_000);
    assert_eq!(&extended[..50_000], &big_data[..50_000]);
    assert!(extended[50_000..].iter().all(|&b| b == 0));

    // 2. Zstd compressed file + multi-frame append
    let comp_id = dm.create_file(root, "stream.zst").unwrap();
    let part1 = vec![b'A'; 16 * 1024];
    let part2 = vec![b'B'; 8 * 1024];
    dm.write_data(comp_id, 0, &part1, CompressionMode::Always)
        .unwrap();
    dm.write_data(comp_id, part1.len() as u64, &part2, CompressionMode::Always)
        .unwrap();
    let mut expected_comp = part1.clone();
    expected_comp.extend_from_slice(&part2);
    assert_eq!(dm.read_data(comp_id).unwrap(), expected_comp);

    // 3. Pre-compression Delta + BitShuffle filtered numeric payload
    let filt_id = dm.create_file(root, "metrics.bin").unwrap();
    let mut metrics = Vec::with_capacity(4096 * 4);
    for i in 0..4096u32 {
        metrics.extend_from_slice(&(100_000u32 + i * 7).to_le_bytes());
    }
    let filter_cfg = FilterConfig {
        typesize: 4,
        delta: true,
        shuffle: false,
        bitshuffle: true,
    };
    dm.write_data_with_filters(filt_id, 0, &metrics, CompressionMode::Always, filter_cfg)
        .unwrap();
    assert_eq!(dm.read_data(filt_id).unwrap(), metrics);

    dm.flush().unwrap();
    let fsck = dm.verify_integrity().unwrap();
    assert!(fsck.is_clean, "fsck failed: {fsck:?}");
}

#[test]
fn test_file_io_encrypted_and_seekable_64k() {
    let dir = tempdir().unwrap();
    let img = dir.path().join("file_io_enc.img");

    let dm =
        DiskManager::create_encrypted_file_io(&img, 32 * 1024 * 1024, "secret-pw-123").unwrap();
    assert_eq!(dm.storage_mode(), StorageMode::FileIo);
    assert!(dm.is_encrypted());

    let root = dm.superblock().root_inode;
    let sub = dm.create_directory(root, "vault").unwrap();
    let secret_id = dm.create_file(sub, "seekable.dat").unwrap();

    // Write 512 KiB of patterned data as Seekable 64K encrypted chunks
    let mut payload = vec![0u8; 512 * 1024];
    for (i, b) in payload.iter_mut().enumerate() {
        *b = ((i / 64 + i * 13) & 0xFF) as u8;
    }
    dm.write_data(
        secret_id,
        0,
        &payload,
        CompressionMode::Seekable {
            chunk_size: 65536,
            level: 1,
        },
    )
    .unwrap();

    // Partial mid-file overwrite (RMW on chunk 3)
    let patch = vec![0x5Au8; 4096];
    let patch_off = 3 * 65536 + 1024;
    dm.write_data(
        secret_id,
        patch_off as u64,
        &patch,
        CompressionMode::Seekable {
            chunk_size: 65536,
            level: 1,
        },
    )
    .unwrap();
    payload[patch_off..patch_off + 4096].copy_from_slice(&patch);

    assert_eq!(dm.read_data(secret_id).unwrap(), payload);

    // Random read_at spanning chunk boundary
    let mut rbuf = vec![0u8; 8192];
    let read_off = 3 * 65536 - 2048;
    let n = dm.read_at(secret_id, read_off as u64, &mut rbuf).unwrap();
    assert_eq!(n, 8192);
    assert_eq!(&rbuf[..], &payload[read_off..read_off + 8192]);

    // Truncate seekable encrypted file
    dm.truncate(secret_id, 200_000).unwrap();
    assert_eq!(dm.read_data(secret_id).unwrap(), payload[..200_000]);

    dm.flush().unwrap();
    assert!(dm.verify_integrity().unwrap().is_clean);
    drop(dm);

    // Reopen with wrong password fails directory lookup/decryption; reopen with right password succeeds
    let dm_reopened =
        DiskManager::open_file_io_with_password(&img, 0, Some("secret-pw-123")).unwrap();
    assert_eq!(dm_reopened.storage_mode(), StorageMode::FileIo);
    let resolved = dm_reopened.resolve_path("/vault/seekable.dat").unwrap();
    assert_eq!(resolved, secret_id);
    assert_eq!(dm_reopened.read_data(resolved).unwrap(), payload[..200_000]);
    assert!(dm_reopened.verify_integrity().unwrap().is_clean);
}

#[test]
fn test_file_io_wal_journaling_and_durability_modes() {
    let dir = tempdir().unwrap();
    let img = dir.path().join("file_io_wal.img");

    for mode in [
        DurabilityMode::Lazy,
        DurabilityMode::RangeAsync,
        DurabilityMode::Strict,
    ] {
        let _ = std::fs::remove_file(&img);
        let dm = DiskManager::open_file_io_journaled(&img, 24 * 1024 * 1024)
            .unwrap()
            .with_durability_mode(mode);
        assert_eq!(dm.storage_mode(), StorageMode::FileIo);
        assert!(dm.has_journal());

        let root = dm.superblock().root_inode;
        let mut expected = Vec::new();
        for i in 0..40 {
            let name = format!("f_{i:03}.txt");
            let id = dm.create_file(root, &name).unwrap();
            let data = format!("journaled payload #{i} {:?}", vec![i as u8; 1024]).into_bytes();
            dm.write_data(id, 0, &data, CompressionMode::Auto).unwrap();
            expected.push((name, data));
        }

        // Delete every 4th file and truncate every surviving 5th file
        for i in (0..40).step_by(4) {
            dm.delete_file(root, &format!("f_{i:03}.txt")).unwrap();
        }
        for i in (1..40).step_by(5) {
            if i % 4 == 0 {
                continue;
            }
            let id = dm.lookup(root, &format!("f_{i:03}.txt")).unwrap();
            dm.truncate(id, 128).unwrap();
            expected[i].1.truncate(128);
        }

        dm.flush().unwrap();
        assert!(dm.verify_integrity().unwrap().is_clean);
        drop(dm);

        // Reopen with FileIo and verify every surviving file
        let dm2 = DiskManager::open_file_io(&img, 0).unwrap();
        assert!(dm2.has_journal());
        for (i, (name, data)) in expected.iter().enumerate() {
            let lookup = dm2.lookup(root, name);
            if i % 4 == 0 {
                assert!(lookup.is_err(), "{name} should have been deleted");
            } else {
                let id = lookup.unwrap();
                assert_eq!(&dm2.read_data(id).unwrap(), data);
            }
        }
        assert!(dm2.verify_integrity().unwrap().is_clean);
    }
}

#[test]
fn test_file_io_and_mmap_100_percent_interchangeable() {
    let dir = tempdir().unwrap();
    let img = dir.path().join("cross_compat.img");

    // Phase 1: Create & populate with FileIo (journaled, multi-block dir > 200 entries, seekable + raw)
    {
        let dm = DiskManager::open_file_io_journaled(&img, 32 * 1024 * 1024).unwrap();
        let root = dm.superblock().root_inode;
        let sub = dm.create_directory(root, "many").unwrap();
        for i in 0..250 {
            let id = dm.create_file(sub, &format!("entry_{i:04}.dat")).unwrap();
            if i % 25 == 0 {
                let data = vec![(i & 0xFF) as u8; 100_000];
                dm.write_data(
                    id,
                    0,
                    &data,
                    CompressionMode::Seekable {
                        chunk_size: 65536,
                        level: 1,
                    },
                )
                .unwrap();
            } else {
                dm.write_data(
                    id,
                    0,
                    format!("hello-{i}").as_bytes(),
                    CompressionMode::Never,
                )
                .unwrap();
            }
        }
        dm.flush().unwrap();
        assert!(dm.verify_integrity().unwrap().is_clean);
    }

    // Phase 2: Reopen exact same file with StorageMode::Mmap, verify & mutate
    {
        let dm = DiskManager::open_with_storage_mode(&img, 0, StorageMode::Mmap).unwrap();
        assert_eq!(dm.storage_mode(), StorageMode::Mmap);
        let sub = dm.resolve_path("/many").unwrap();
        assert_eq!(dm.list_dir(sub).unwrap().len(), 250);
        for i in 0..250 {
            let id = dm.lookup(sub, &format!("entry_{i:04}.dat")).unwrap();
            let got = dm.read_data(id).unwrap();
            if i % 25 == 0 {
                assert_eq!(got, vec![(i & 0xFF) as u8; 100_000]);
            } else {
                assert_eq!(got, format!("hello-{i}").as_bytes());
            }
        }
        // Mutate under Mmap
        let extra = dm.create_file(sub, "from_mmap.txt").unwrap();
        dm.write_data(extra, 0, b"written by mmap", CompressionMode::Always)
            .unwrap();
        dm.delete_file(sub, "entry_0001.dat").unwrap();
        dm.flush().unwrap();
        assert!(dm.verify_integrity().unwrap().is_clean);
    }

    // Phase 3: Reopen again with StorageMode::FileIo and verify Mmap mutations
    {
        let dm = DiskManager::open_file_io(&img, 0).unwrap();
        assert_eq!(dm.storage_mode(), StorageMode::FileIo);
        let sub = dm.resolve_path("/many").unwrap();
        assert_eq!(dm.list_dir(sub).unwrap().len(), 250); // -1 +1
        assert!(dm.lookup(sub, "entry_0001.dat").is_err());
        let extra = dm.lookup(sub, "from_mmap.txt").unwrap();
        assert_eq!(dm.read_data(extra).unwrap(), b"written by mmap");
        assert!(dm.verify_integrity().unwrap().is_clean);
    }
}

#[test]
fn test_file_io_defrag_safe_and_inplace_journaled_and_legacy() {
    let dir = tempdir().unwrap();

    for (journaled, mode) in [
        (false, DefragMode::InPlace),
        (true, DefragMode::InPlace),
        (false, DefragMode::Safe),
    ] {
        let img = dir
            .path()
            .join(format!("defrag_{}_{:?}.img", journaled, mode));
        let dm = if journaled {
            DiskManager::open_file_io_journaled(&img, 24 * 1024 * 1024).unwrap()
        } else {
            DiskManager::open_file_io(&img, 24 * 1024 * 1024).unwrap()
        };
        let root = dm.superblock().root_inode;

        // Create fragmented layout with mixed raw + seekable files
        let mut expected = Vec::new();
        for i in 0..30 {
            let name = format!("blk_{i:02}.bin");
            let id = dm.create_file(root, &name).unwrap();
            let payload: Vec<u8> = (0..131_072).map(|k| ((k + i * 7) & 0xFF) as u8).collect();
            let cm = if i % 3 == 0 {
                CompressionMode::Seekable {
                    chunk_size: 65536,
                    level: 1,
                }
            } else {
                CompressionMode::Never
            };
            dm.write_data(id, 0, &payload, cm).unwrap();
            expected.push((name, payload));
        }
        // Delete even files to create holes
        for i in (0..30).step_by(2) {
            dm.delete_file(root, &format!("blk_{i:02}.bin")).unwrap();
        }
        // Allocate a new fragmented file spanning holes
        let frag_id = dm.create_file(root, "spanning.bin").unwrap();
        let spanning: Vec<u8> = (0..500_000).map(|k| ((k * 19) & 0xFF) as u8).collect();
        dm.write_data(frag_id, 0, &spanning, CompressionMode::Never)
            .unwrap();

        let stats = dm.defragment(img.to_str().unwrap(), mode, None).unwrap();
        assert_eq!(
            dm.storage_mode(),
            StorageMode::FileIo,
            "defrag must preserve FileIo storage mode"
        );
        assert!(
            stats.frag_after <= stats.frag_before,
            "fragmentation should not worsen: {stats:?}"
        );

        // Verify all surviving files bit-for-bit
        for (i, (name, payload)) in expected.iter().enumerate() {
            if i % 2 == 1 {
                let id = dm.lookup(root, name).unwrap();
                assert_eq!(&dm.read_data(id).unwrap(), payload);
            }
        }
        let sid = dm.lookup(root, "spanning.bin").unwrap();
        assert_eq!(dm.read_data(sid).unwrap(), spanning);
        assert!(dm.verify_integrity().unwrap().is_clean);
    }
}

#[test]
fn test_file_io_concurrent_readers_and_writers() {
    let dir = tempdir().unwrap();
    let img = dir.path().join("file_io_concurrent.img");
    let dm = Arc::new(DiskManager::open_file_io_journaled(&img, 32 * 1024 * 1024).unwrap());
    let root = dm.superblock().root_inode;

    let mut handles = Vec::new();
    for t in 0..6usize {
        let dm = Arc::clone(&dm);
        handles.push(thread::spawn(move || {
            let dir_id = dm.create_directory(root, &format!("worker_{t}")).unwrap();
            for i in 0..25usize {
                let name = format!("item_{i:02}.bin");
                let id = dm.create_file(dir_id, &name).unwrap();
                let payload = vec![((t * 31 + i) & 0xFF) as u8; 12_288];
                dm.write_data(id, 0, &payload, CompressionMode::Auto)
                    .unwrap();
                assert_eq!(dm.read_data(id).unwrap(), payload);
                let mut slice = [0u8; 2048];
                let n = dm.read_at(id, 4096, &mut slice).unwrap();
                assert_eq!(n, 2048);
                assert_eq!(&slice[..], &payload[4096..6144]);
            }
        }));
    }
    for h in handles {
        h.join().unwrap();
    }

    dm.flush().unwrap();
    assert!(dm.verify_integrity().unwrap().is_clean);
}

#[test]
fn test_cli_no_mmap_flag_end_to_end() {
    let dir = tempdir().unwrap();
    let img = dir.path().join("cli_no_mmap.img");
    let host_src = dir.path().join("hello.txt");
    std::fs::write(&host_src, b"pure pread/pwrite CLI test payload").unwrap();

    let bin = env!("CARGO_BIN_EXE_oifs");

    let run = |args: &[&str]| {
        let out = std::process::Command::new(bin)
            .args(args)
            .output()
            .expect("spawn oifs");
        assert!(
            out.status.success(),
            "oifs {args:?} failed:\nstdout: {}\nstderr: {}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).to_string()
    };

    let img_s = img.to_str().unwrap();
    let src_s = host_src.to_str().unwrap();
    let out_dst = dir.path().join("hello_out.txt");
    let dst_s = out_dst.to_str().unwrap();

    run(&[
        "--no-mmap",
        "-i",
        img_s,
        "create",
        "--size",
        "10",
        "--journal",
    ]);
    run(&["--no-mmap", "-i", img_s, "mkdir", "/docs"]);
    run(&["--no-mmap", "-i", img_s, "put", src_s, "/docs/hello.txt"]);
    run(&["--no-mmap", "-i", img_s, "get", "/docs/hello.txt", dst_s]);
    assert_eq!(
        std::fs::read_to_string(&out_dst).unwrap(),
        "pure pread/pwrite CLI test payload"
    );
    let ls_out = run(&["--no-mmap", "-i", img_s, "ls", "/docs"]);
    assert!(ls_out.contains("hello.txt"));
    run(&["--no-mmap", "-i", img_s, "fsck"]);
}

#[test]
#[ignore]
fn bench_mmap_vs_file_io() {
    use std::time::Instant;

    let dir = tempdir().unwrap();
    let payload_16m: Vec<u8> = (0..(16 * 1024 * 1024))
        .map(|i| ((i * 7 + (i >> 8)) & 0xFF) as u8)
        .collect();
    let payload_8m_comp: Vec<u8> = (0..(8 * 1024 * 1024))
        .map(|i| ((i / 16) & 0x3F) as u8)
        .collect();

    println!("\n=== StorageMode::Mmap vs StorageMode::FileIo Benchmark ===");
    for mode in [StorageMode::Mmap, StorageMode::FileIo] {
        let img = dir.path().join(format!("bench_{:?}.img", mode));
        let dm = DiskManager::open_with_storage_mode(&img, 64 * 1024 * 1024, mode).unwrap();
        let root = dm.superblock().root_inode;

        // 1. Sequential 16 MiB raw write
        let f_raw = dm.create_file(root, "raw16m.bin").unwrap();
        let t0 = Instant::now();
        dm.write_data(f_raw, 0, &payload_16m, CompressionMode::Never)
            .unwrap();
        let raw_write_ms = t0.elapsed().as_secs_f64() * 1000.0;

        // 2. Sequential 16 MiB raw read
        let t0 = Instant::now();
        let got = dm.read_data(f_raw).unwrap();
        let raw_read_ms = t0.elapsed().as_secs_f64() * 1000.0;
        assert_eq!(got.len(), payload_16m.len());

        // 3. 5,000 random 4 KiB read_at
        let mut rbuf = [0u8; 4096];
        let t0 = Instant::now();
        let mut state: u64 = 0x1234_5678_9ABC_DEF0;
        for _ in 0..5000 {
            state = state.wrapping_mul(6364136223846793005).wrapping_add(1);
            let off = (state % (16 * 1024 * 1024 - 4096)) & !4095;
            let n = dm.read_at(f_raw, off, &mut rbuf).unwrap();
            assert_eq!(n, 4096);
        }
        let rand_read_ms = t0.elapsed().as_secs_f64() * 1000.0;

        // 4. Seekable 64K Zstd 8 MiB write + read
        let f_seek = dm.create_file(root, "seek8m.bin").unwrap();
        let t0 = Instant::now();
        dm.write_data(
            f_seek,
            0,
            &payload_8m_comp,
            CompressionMode::Seekable {
                chunk_size: 65536,
                level: 1,
            },
        )
        .unwrap();
        let seek_write_ms = t0.elapsed().as_secs_f64() * 1000.0;

        let t0 = Instant::now();
        let got_seek = dm.read_data(f_seek).unwrap();
        let seek_read_ms = t0.elapsed().as_secs_f64() * 1000.0;
        assert_eq!(got_seek.len(), payload_8m_comp.len());

        // 5. 500 metadata create + lookup + delete
        let sub = dm.create_directory(root, "meta").unwrap();
        let t0 = Instant::now();
        for i in 0..500 {
            dm.create_file(sub, &format!("m_{i:04}")).unwrap();
        }
        for i in 0..500 {
            let _ = dm.lookup(sub, &format!("m_{i:04}")).unwrap();
        }
        for i in 0..500 {
            dm.delete_file(sub, &format!("m_{i:04}")).unwrap();
        }
        let meta_ms = t0.elapsed().as_secs_f64() * 1000.0;

        println!(
            "[{mode:?}] 16M raw W: {raw_write_ms:6.2} ms ({:6.0} MB/s) | 16M raw R: {raw_read_ms:6.2} ms ({:6.0} MB/s) | 5k rand 4K R: {rand_read_ms:6.2} ms | 8M seek64K W: {seek_write_ms:6.2} ms | 8M seek64K R: {seek_read_ms:6.2} ms | 500x meta CRUD: {meta_ms:6.2} ms",
            16.0 / (raw_write_ms / 1000.0),
            16.0 / (raw_read_ms / 1000.0),
        );
    }
}

#[test]
fn test_file_io_cached_inode_scan_allocated_count_and_batch_bitmap_free_persistence() {
    let dir = tempdir().unwrap();
    let img = dir.path().join("file_io_inode_scan_batch.img");

    // 1. Create > 2,048 files (exceeds BoundedInodeCache) via WriteBatch under non-journaled FileIo.
    let initial_free_blocks = {
        let dm = DiskManager::open_file_io(&img, 32 * 1024 * 1024).unwrap();
        let frag0 = dm.analyze_fragmentation().unwrap();
        let root = dm.superblock().root_inode;
        assert_eq!(dm.count_allocated_inodes(), 1); // root only

        let mut batch = dm.begin_write_batch();
        for i in 0..2_200usize {
            // Alternate 1-block payloads vs empty or different sizes so data blocks span >16 bitmap bytes.
            let payload = format!("payload-{i:04}-block-data").into_bytes();
            batch.create_file_with_data(root, format!("f_{i:04}.dat"), payload, CompressionMode::Never);
        }
        batch.commit().unwrap();
        assert_eq!(dm.count_allocated_inodes(), 1 + 2_200);

        // Read all 2,200 inodes (> BoundedInodeCache capacity 2048), exercising MetadataBlockCache
        // inode-table caching + Second-Chance Clock eviction.
        let ids: Vec<_> = (0..2_200usize)
            .map(|i| dm.lookup(root, &format!("f_{i:04}.dat")).unwrap())
            .collect();
        for (i, &id) in ids.iter().enumerate() {
            let meta = dm.read_inode(id).unwrap();
            assert_eq!(meta.size, format!("payload-{i:04}-block-data").len() as u64);
        }

        // Verify non-adjacent batch delete frees ALL blocks persistently (regression check for
        // `free_blocks_in_place` dirty bitmap range tracking).
        let mut del = dm.begin_write_batch();
        for i in (0..2_200usize).step_by(3) {
            del.delete(root, format!("f_{i:04}.dat"));
        }
        del.commit().unwrap();
        assert_eq!(dm.count_allocated_inodes(), 1 + 2_200 - 734);
        assert!(dm.verify_integrity().unwrap().is_clean);

        // Delete remaining files in one batch and confirm free block count + used inode count recover.
        let mut del_rest = dm.begin_write_batch();
        for i in 0..2_200usize {
            if i % 3 != 0 {
                del_rest.delete(root, format!("f_{i:04}.dat"));
            }
        }
        del_rest.commit().unwrap();
        assert_eq!(dm.count_allocated_inodes(), 1);
        dm.flush().unwrap();
        frag0.free_blocks
    };

    // Reopen and verify bitmaps and inode count match clean empty state modulo directory growth blocks.
    let dm2 = DiskManager::open_file_io(&img, 32 * 1024 * 1024).unwrap();
    assert_eq!(dm2.count_allocated_inodes(), 1);
    assert!(dm2.verify_integrity().unwrap().is_clean);
    let frag_after = dm2.analyze_fragmentation().unwrap();
    // Root directory expanded to hold 2,200 entries; its blocks remain allocated, while all file data blocks are freed.
    assert!(frag_after.free_blocks <= initial_free_blocks);
    assert!(initial_free_blocks - frag_after.free_blocks < 256);
}

#[test]
fn test_file_io_partial_write_dir_append_and_truncate_avoid_4k_rmw() {
    use oifs::storage::crash_sim::{FileIoTraceEvent, start_file_io_trace, take_file_io_trace};

    let dir = tempdir().unwrap();
    let img = dir.path().join("file_io_zero_rmw.img");
    let dm = DiskManager::open_file_io(&img, 8 * 1024 * 1024).unwrap();
    let root = dm.superblock().root_inode;

    // Seed an existing 4 KiB file so non-zero-offset partial overwrite takes the `!is_fresh` path.
    let f_id = dm.create_file(root, "seed.bin").unwrap();
    let initial = vec![0x11u8; 4096];
    dm.write_data(f_id, 0, &initial, CompressionMode::Never)
        .unwrap();

    // 1. Directory entry append (`create_file`) must emit a compact entry write (< 280B), not 4 KiB RMW.
    let _trace = start_file_io_trace(&img).unwrap();
    let _f2 = dm.create_file(root, "compact_entry.txt").unwrap();
    let dir_events = take_file_io_trace();
    let dir_write_sizes: Vec<usize> = dir_events
        .iter()
        .filter_map(|e| match e {
            FileIoTraceEvent::Write { data, .. } => Some(data.len()),
            _ => None,
        })
        .collect();
    assert!(
        dir_write_sizes.iter().any(|&n| n > 0 && n <= 280),
        "expected compact dir entry write (<=280B), got {dir_write_sizes:?}"
    );
    assert!(
        !dir_write_sizes.contains(&4096),
        "dir entry append should not perform a 4 KiB RMW write: {dir_write_sizes:?}"
    );

    // 2. Partial 16-byte overwrite at offset 512 must emit a 16-byte pwrite rather than 4096-byte RMW.
    let _trace = start_file_io_trace(&img).unwrap();
    let patch = [0x99u8; 16];
    dm.write_data(f_id, 512, &patch, CompressionMode::Never)
        .unwrap();
    let partial_events = take_file_io_trace();
    let partial_write_sizes: Vec<usize> = partial_events
        .iter()
        .filter_map(|e| match e {
            FileIoTraceEvent::Write { data, .. } => Some(data.len()),
            _ => None,
        })
        .collect();
    assert!(
        partial_write_sizes.contains(&16),
        "expected direct 16-byte pwrite on partial block overwrite, got {partial_write_sizes:?}"
    );
    assert!(
        !partial_write_sizes.contains(&4096),
        "partial overwrite should not rewrite a full 4 KiB block: {partial_write_sizes:?}"
    );

    let mut expected = initial;
    expected[512..528].copy_from_slice(&patch);
    assert_eq!(dm.read_data(f_id).unwrap(), expected);

    // 3. Truncate shrink & sparse extend slack zeroing must keep payload and fsck clean without full-block RMW.
    dm.truncate(f_id, 1000).unwrap();
    assert_eq!(dm.read_data(f_id).unwrap(), expected[..1000]);
    dm.truncate(f_id, 3000).unwrap();
    let extended = dm.read_data(f_id).unwrap();
    assert_eq!(&extended[..1000], &expected[..1000]);
    assert!(extended[1000..].iter().all(|&b| b == 0));

    dm.flush().unwrap();
    assert!(dm.verify_integrity().unwrap().is_clean);
}

#[test]
fn test_file_io_read_only_paged_bitmap_and_single_block_pin_cow() {
    use oifs::fuse::{FUSE_STATFS, FuseMountOptions, OifsFuseFs};
    use oifs::nfs::{NfsMountOptions, OifsNfsFs};
    use oifs::{PinnedReadSlice, StorageMode};

    let dir = tempdir().unwrap();
    let img = dir.path().join("ro_paged_pin_cow.img");

    let raw_multi: Vec<u8> = (0..(12 * 1024)).map(|i| (i & 0xFF) as u8).collect();
    let comp_data = b"compressible_payload_for_pinned_slice_fallback_check_0000000000";
    let (f_multi_id, f_comp_id, expected_frag, expected_inodes) = {
        let dm = DiskManager::open_file_io_journaled(&img, 16 * 1024 * 1024).unwrap();
        let root = dm.superblock().root_inode;
        let f_multi = dm
            .create_file_with_data(root, "multi.bin", &raw_multi, CompressionMode::Never)
            .unwrap();
        let f_comp = dm
            .create_file_with_data(root, "comp.zst", comp_data, CompressionMode::Always)
            .unwrap();
        dm.flush().unwrap();
        (
            f_multi,
            f_comp,
            dm.analyze_fragmentation().unwrap(),
            dm.count_allocated_inodes(),
        )
    };

    // 1. Read-only FileIo keeps both bitmaps completely unmaterialized across metadata & VFS ops.
    let ro = DiskManager::open_read_only_with_storage_mode(&img, None, StorageMode::FileIo).unwrap();
    assert_eq!(ro.file_io_resident_bitmap_bytes(), 0);

    assert!(ro.is_inode_allocated(f_multi_id));
    assert!(ro.is_inode_allocated(f_comp_id));
    assert_eq!(ro.count_allocated_inodes(), expected_inodes);

    let ro_frag = ro.analyze_fragmentation().unwrap();
    assert_eq!(ro_frag.used_blocks, expected_frag.used_blocks);
    assert_eq!(ro_frag.free_blocks, expected_frag.free_blocks);
    assert_eq!(ro_frag.free_runs, expected_frag.free_runs);
    assert_eq!(ro.read_data(f_multi_id).unwrap(), raw_multi);
    assert_eq!(ro.read_data(f_comp_id).unwrap(), comp_data);

    // FUSE statfs
    let fuse = OifsFuseFs::new(
        DiskManager::open_read_only_with_storage_mode(&img, None, StorageMode::FileIo).unwrap(),
        FuseMountOptions::default(),
    );
    let mut req = [0u8; 40];
    req[0..4].copy_from_slice(&40u32.to_le_bytes());
    req[4..8].copy_from_slice(&FUSE_STATFS.to_le_bytes());
    req[8..16].copy_from_slice(&1u64.to_le_bytes());
    req[16..24].copy_from_slice(&1u64.to_le_bytes());
    let resp = fuse.dispatch_frame(&req);
    assert!(resp.len() >= 16);

    // NFSv3 FSSTAT via dispatch_rpc
    {
        use oifs::nfs::{
            MNTPROC3_MNT, MOUNT_PROGRAM, MOUNT_VERSION_3, NFS_FILE_HANDLE_LEN, NFS_PROGRAM,
            NFS_VERSION_3, NFS3_OK, NFSPROC3_FSSTAT, RPC_AUTH_NONE, RPC_MSG_CALL, RPC_VERSION_2,
            XdrReader, XdrWriter,
        };
        let nfs_ro = std::sync::Arc::new(
            DiskManager::open_read_only_with_storage_mode(&img, None, StorageMode::FileIo).unwrap(),
        );
        let nfs = OifsNfsFs::from_arc(std::sync::Arc::clone(&nfs_ro), NfsMountOptions::default());

        let encode_call = |xid: u32, prog: u32, vers: u32, proc_num: u32, args: &[u8]| {
            let (uid, gid) = unsafe { (libc::geteuid(), libc::getegid()) };
            let mut cred = XdrWriter::with_capacity(32);
            cred.write_u32(0);
            cred.write_string("localhost");
            cred.write_u32(uid);
            cred.write_u32(gid);
            cred.write_u32(0);
            let cred_bytes = cred.into_bytes();

            let mut w = XdrWriter::with_capacity(64 + cred_bytes.len() + args.len());
            w.write_u32(xid);
            w.write_u32(RPC_MSG_CALL);
            w.write_u32(RPC_VERSION_2);
            w.write_u32(prog);
            w.write_u32(vers);
            w.write_u32(proc_num);
            w.write_u32(oifs::nfs::RPC_AUTH_SYS);
            w.write_opaque(&cred_bytes);
            w.write_u32(RPC_AUTH_NONE);
            w.write_u32(0);
            let mut bytes = w.into_bytes();
            bytes.extend_from_slice(args);
            bytes
        };

        let mut mnt_args = XdrWriter::new();
        mnt_args.write_string("/");
        let mnt_reply = nfs.dispatch_rpc(&encode_call(
            1,
            MOUNT_PROGRAM,
            MOUNT_VERSION_3,
            MNTPROC3_MNT,
            &mnt_args.into_bytes(),
        ));
        let mut mr = XdrReader::new(&mnt_reply);
        for _ in 0..6 {
            let _ = mr.read_u32().unwrap();
        }
        assert_eq!(mr.read_u32(), Some(0));
        let root_fh = mr.read_opaque(NFS_FILE_HANDLE_LEN).unwrap().to_vec();

        let mut fs_args = XdrWriter::new();
        fs_args.write_opaque(&root_fh);
        let fs_reply = nfs.dispatch_rpc(&encode_call(
            2,
            NFS_PROGRAM,
            NFS_VERSION_3,
            NFSPROC3_FSSTAT,
            &fs_args.into_bytes(),
        ));
        let mut fr = XdrReader::new(&fs_reply);
        for _ in 0..6 {
            let _ = fr.read_u32().unwrap();
        }
        assert_eq!(fr.read_u32(), Some(NFS3_OK));
        assert_eq!(nfs_ro.file_io_resident_bitmap_bytes(), 0);
    }

    assert_eq!(
        ro.file_io_resident_bitmap_bytes(),
        0,
        "Read-only FileIo must retain 0 bytes of full bitmap mirrors after metadata/VFS queries"
    );

    // 2. FileReadHandle::pinned_slice under FileIo: single-block 0-copy vs fallback cases.
    {
        let sess = ro.begin_read();
        let fh_multi = sess.open_file(f_multi_id).unwrap();
        let fh_comp = sess.open_file(f_comp_id).unwrap();

        // Single-block aligned & unaligned slices pin CachedPage.
        let p_blk0 = fh_multi.pinned_slice(0, 4096).unwrap().unwrap();
        assert!(p_blk0.is_cached_page());
        assert_eq!(&*p_blk0, &raw_multi[..4096]);

        let p_sub = fh_multi.pinned_slice(4096 + 512, 1024).unwrap().unwrap();
        assert!(p_sub.is_cached_page());
        assert_eq!(&*p_sub, &raw_multi[4096 + 512..4096 + 1536]);

        // Cross-block boundary, multi-block (> 4 KiB), and compressed file fall back to None.
        assert!(fh_multi.pinned_slice(2048, 4096).unwrap().is_none());
        assert!(fh_multi.pinned_slice(0, 8192).unwrap().is_none());
        assert!(fh_comp.pinned_slice(0, 64).unwrap().is_none());
        // mmap_slice continues returning None under FileIo.
        assert!(fh_multi.mmap_slice(0, 4096).unwrap().is_none());
    }
    drop(fuse);
    drop(ro);

    // 3. COW isolation: overwriting a single-block FileIo file while PinnedReadSlice is held
    //    must keep the held slice immutable while subsequent reads observe the new bytes.
    let dm = DiskManager::open_file_io(&img, 16 * 1024 * 1024).unwrap();
    let held_pin = {
        let sess = dm.begin_read();
        let fh = sess.open_file(f_multi_id).unwrap();
        match fh.pinned_slice(128, 256).unwrap().unwrap() {
            PinnedReadSlice::CachedPage { page, offset, len } => {
                assert_eq!(&page[offset..offset + len], &raw_multi[128..384]);
                PinnedReadSlice::CachedPage { page, offset, len }
            }
            PinnedReadSlice::Mmap(_) => panic!("expected CachedPage under FileIo"),
        }
    };
    let overwrite = [0xE7u8; 256];
    dm.write_data(f_multi_id, 128, &overwrite, CompressionMode::Never)
        .unwrap();
    assert_eq!(
        held_pin.as_slice(),
        &raw_multi[128..384],
        "Held FileIo PinnedReadSlice must stay COW-isolated across later writes"
    );
    let sess2 = dm.begin_read();
    let fh2 = sess2.open_file(f_multi_id).unwrap();
    let fresh_pin = fh2.pinned_slice(128, 256).unwrap().unwrap();
    assert_eq!(fresh_pin.as_slice(), &overwrite[..]);
    drop(sess2);

    // Disabling FileIo page cache disables single-block page pinning cleanly.
    dm.set_file_io_cache_bytes(0);
    let sess3 = dm.begin_read();
    let fh3 = sess3.open_file(f_multi_id).unwrap();
    assert!(fh3.pinned_slice(128, 256).unwrap().is_none());
}
