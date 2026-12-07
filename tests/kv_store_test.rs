use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::Duration;

use oifs::disk::CompressionMode;
use oifs::journal::crc32c;
use oifs::{DiskManager, FilterConfig, KvError, KvOptions, KvWriteBatch, StorageMode};
use tempfile::{NamedTempFile, TempDir};

#[test]
fn test_kv_basic_crud_and_overwrite() {
    let tmp = NamedTempFile::new().unwrap();
    let dm = DiskManager::open_journaled(tmp.path(), 32 * 1024 * 1024).unwrap();
    let kv = dm.kv_open_table("crud").unwrap();

    // Missing keys & key length bound
    assert_eq!(kv.get(b"missing").unwrap(), None);
    assert!(!kv.contains_key(b"missing").unwrap());
    let oversized = vec![b'k'; 2049];
    assert!(matches!(
        kv.put(&oversized, b"v"),
        Err(KvError::KeyTooLarge { len: 2049, max: 2048 })
    ));

    // Empty value + binary keys + overwrite + delete
    kv.put(b"empty", b"").unwrap();
    assert_eq!(kv.get(b"empty").unwrap(), Some(Vec::new()));
    assert!(kv.contains_key(b"empty").unwrap());

    let bin_key = [0u8, 1, 255, 10, 0];
    let bin_val = [254u8, 0, 128, 1, 2];
    kv.put(bin_key, bin_val).unwrap();
    assert_eq!(kv.get(bin_key).unwrap().as_deref(), Some(bin_val.as_slice()));

    kv.put(b"alpha", b"v1").unwrap();
    kv.put(b"alpha", b"v2_longer_payload").unwrap();
    assert_eq!(
        kv.get(b"alpha").unwrap().as_deref(),
        Some(b"v2_longer_payload".as_slice())
    );

    kv.delete(b"alpha").unwrap();
    assert!(!kv.contains_key(b"alpha").unwrap());
    assert_eq!(kv.get(b"alpha").unwrap(), None);

    // Flush to L0 SST and re-verify
    kv.flush().unwrap();
    assert_eq!(kv.get(b"alpha").unwrap(), None);
    assert_eq!(kv.get(b"empty").unwrap(), Some(Vec::new()));
    assert_eq!(kv.get(bin_key).unwrap().as_deref(), Some(bin_val.as_slice()));
    kv.verify().unwrap();
}

#[test]
fn test_kv_inline_vs_blob_and_get_range() {
    let tmp = NamedTempFile::new().unwrap();
    let dm = DiskManager::open_journaled(tmp.path(), 64 * 1024 * 1024).unwrap();
    let opts = KvOptions {
        blob_compression: CompressionMode::Seekable {
            chunk_size: 65536,
            level: 1,
        },
        blob_filters: FilterConfig::delta_only(8),
        ..KvOptions::default()
    };
    let kv = dm.kv_open_table_with_options("blobs", opts).unwrap();

    let small_val: Vec<u8> = (0..300).map(|i| (i % 251) as u8).collect();
    let blob_8k: Vec<u8> = (0..8192).map(|i| ((i * 7) % 256) as u8).collect();
    let mut blob_128k = Vec::with_capacity(128 * 1024);
    for i in 0..(128 * 1024 / 8) as u64 {
        blob_128k.extend_from_slice(&(i * 1000).to_le_bytes());
    }

    kv.put(b"small", &small_val).unwrap();
    kv.put(b"b8k", &blob_8k).unwrap();
    kv.put(b"b128k", &blob_128k).unwrap();

    // Unflushed MemTable get & get_range
    assert_eq!(kv.get(b"small").unwrap().as_deref(), Some(small_val.as_slice()));
    assert_eq!(
        kv.get_range(b"small", 10, 40).unwrap().as_deref(),
        Some(&small_val[10..50])
    );
    assert_eq!(
        kv.get_range(b"b8k", 4000, 300).unwrap().as_deref(),
        Some(&blob_8k[4000..4300])
    );
    assert_eq!(
        kv.get_range(b"b128k", 65000, 1024).unwrap().as_deref(),
        Some(&blob_128k[65000..66024])
    );

    // Flushed SST get & get_range
    kv.flush().unwrap();
    assert_eq!(kv.get(b"b8k").unwrap().as_deref(), Some(blob_8k.as_slice()));
    assert_eq!(kv.get(b"b128k").unwrap().as_deref(), Some(blob_128k.as_slice()));
    assert_eq!(
        kv.get_range(b"small", 250, 100).unwrap().as_deref(),
        Some(&small_val[250..])
    );
    assert_eq!(
        kv.get_range(b"b128k", 70000, 512).unwrap().as_deref(),
        Some(&blob_128k[70000..70512])
    );
    assert_eq!(kv.get_range(b"b128k", 999_999, 64).unwrap(), Some(Vec::new()));
    kv.verify().unwrap();
}

#[test]
fn test_kv_write_batch_dedup_and_direct_flush() {
    let tmp = NamedTempFile::new().unwrap();
    let dm = DiskManager::open_journaled(tmp.path(), 64 * 1024 * 1024).unwrap();
    let opts = KvOptions {
        memtable_flush_bytes: 32 * 1024,
        target_sst_bytes: 64 * 1024,
        ..KvOptions::default()
    };
    let kv = dm.kv_open_table_with_options("batch", opts).unwrap();

    // Intra-batch last-write-wins deduplication (including large blob shadowed by small inline)
    let mut b1 = KvWriteBatch::new();
    b1.put(b"k1", vec![0xAA; 16 * 1024])
        .put(b"k1", b"final_inline")
        .put(b"k2", b"temp")
        .delete(b"k2");
    kv.write_batch(b1).unwrap();
    assert_eq!(kv.get(b"k1").unwrap().as_deref(), Some(b"final_inline".as_slice()));
    assert_eq!(kv.get(b"k2").unwrap(), None);

    // No orphan blobs created for the shadowed 16 KiB `k1`
    let root_kv = dm.lookup(0, ".oifs_kv").unwrap();
    let t_dir = dm.lookup(root_kv, "batch").unwrap();
    let b_dir = dm.lookup(t_dir, "blobs").unwrap();
    assert!(dm.list_dir(b_dir).unwrap().is_empty());

    // Direct-flush fast path when batch exceeds memtable_flush_bytes
    let mut b2 = KvWriteBatch::new();
    for i in 0..400u32 {
        b2.put(format!("row:{i:05}"), vec![b'z'; 256]);
    }
    kv.write_batch(b2).unwrap();

    let st = kv.stats();
    assert_eq!(st.memtable_entries, 0, "Expected direct-flush to bypass MemTable");
    assert_eq!(st.active_wal_bytes, 0);
    assert!(st.l0_sst_count >= 1);
    assert_eq!(
        kv.get(b"row:00123").unwrap().as_deref(),
        Some(vec![b'z'; 256].as_slice())
    );
    assert_eq!(kv.get(b"k1").unwrap().as_deref(), Some(b"final_inline".as_slice()));
    kv.verify().unwrap();
}

#[test]
fn test_kv_reopen_wal_replay_and_torn_wal_recovery() {
    let tmp = NamedTempFile::new().unwrap();
    {
        let dm = DiskManager::open_journaled(tmp.path(), 32 * 1024 * 1024).unwrap();
        let kv = dm.kv_open_table("wal_test").unwrap();
        kv.put(b"persisted_in_sst", b"sst_val").unwrap();
        kv.flush().unwrap();

        kv.put(b"wal_only_1", b"first").unwrap();
        kv.put(b"wal_only_2", b"second").unwrap();
        kv.put(b"wal_only_blob", vec![0x77; 8192]).unwrap();
        kv.delete(b"persisted_in_sst").unwrap();

        // Simulate a torn trailing WAL write directly on wal_*.log
        let root_kv = dm.lookup(0, ".oifs_kv").unwrap();
        let t_dir = dm.lookup(root_kv, "wal_test").unwrap();
        let wal_entry = dm
            .list_dir(t_dir)
            .unwrap()
            .into_iter()
            .find(|e| e.name.starts_with("wal_") && e.name.ends_with(".log"))
            .expect("active wal file must exist");
        let existing = dm.read_data(wal_entry.inode).unwrap();
        let mut torn = existing.clone();
        torn.extend_from_slice(&existing[..existing.len().min(21)]); // partial corrupted tail
        dm.write_data(wal_entry.inode, 0, &torn, CompressionMode::Never)
            .unwrap();
    }

    // Reopen and verify committed WAL frames replayed cleanly while torn tail discarded
    let dm2 = DiskManager::open_journaled(tmp.path(), 32 * 1024 * 1024).unwrap();
    let kv2 = dm2.kv_open_table("wal_test").unwrap();
    assert_eq!(kv2.get(b"persisted_in_sst").unwrap(), None);
    assert_eq!(kv2.get(b"wal_only_1").unwrap().as_deref(), Some(b"first".as_slice()));
    assert_eq!(kv2.get(b"wal_only_2").unwrap().as_deref(), Some(b"second".as_slice()));
    assert_eq!(
        kv2.get(b"wal_only_blob").unwrap().as_deref(),
        Some(vec![0x77; 8192].as_slice())
    );
    // Verify subsequent writes continue working cleanly after truncated WAL
    kv2.put(b"wal_after_recovery", b"ok").unwrap();
    kv2.flush().unwrap();
    assert_eq!(
        kv2.get(b"wal_after_recovery").unwrap().as_deref(),
        Some(b"ok".as_slice())
    );
    kv2.verify().unwrap();
}

#[test]
fn test_kv_multi_flush_and_compaction_reclaims_tombstones_and_blobs() {
    let tmp = NamedTempFile::new().unwrap();
    let dm = DiskManager::open_journaled(tmp.path(), 64 * 1024 * 1024).unwrap();
    let opts = KvOptions {
        memtable_flush_bytes: 16 * 1024 * 1024,
        target_sst_bytes: 4096, // Force multiple L1 SSTs to exercise L1 splitting!
        l0_compaction_trigger: 100,
        ..KvOptions::default()
    };
    let kv = dm.kv_open_table_with_options("compact_tbl", opts).unwrap();

    // Flush 1: 120 keys + 3 blobs
    for i in 0..120u32 {
        kv.put(format!("k:{i:04}"), vec![b'a'; 128]).unwrap();
    }
    kv.put(b"big_dead_1", vec![1u8; 8192]).unwrap();
    kv.put(b"big_dead_2", vec![2u8; 8192]).unwrap();
    kv.put(b"big_live", vec![3u8; 8192]).unwrap();
    kv.flush().unwrap();

    // Flush 2: overwrite big_dead_1 with inline, delete big_dead_2, overwrite half of k:*
    kv.put(b"big_dead_1", b"small_now").unwrap();
    kv.delete(b"big_dead_2").unwrap();
    for i in (0..120u32).step_by(2) {
        kv.delete(format!("k:{i:04}")).unwrap();
    }
    kv.flush().unwrap();

    // Verify 3 blobs exist in blobs/ before compaction, and 1 remains after compaction
    let root_kv = dm.lookup(0, ".oifs_kv").unwrap();
    let t_dir = dm.lookup(root_kv, "compact_tbl").unwrap();
    let b_dir = dm.lookup(t_dir, "blobs").unwrap();
    assert_eq!(dm.list_dir(b_dir).unwrap().len(), 3);

    let cstats = kv.compact().unwrap();
    assert_eq!(cstats.input_sst_count, 2);
    assert!(cstats.output_sst_count >= 2);
    assert_eq!(cstats.tombstones_dropped, 61);
    assert_eq!(cstats.dead_blobs_deleted, 2);
    assert_eq!(dm.list_dir(b_dir).unwrap().len(), 1);

    let st = kv.stats();
    assert_eq!(st.l0_sst_count, 0);
    assert_eq!(st.l1_sst_count, cstats.output_sst_count);
    assert_eq!(st.total_sst_entries, 62); // 60 remaining k:* + big_dead_1 + big_live

    for i in 0..120u32 {
        let val = kv.get(format!("k:{i:04}")).unwrap();
        if i % 2 == 0 {
            assert_eq!(val, None);
        } else {
            assert_eq!(val.as_deref(), Some(vec![b'a'; 128].as_slice()));
        }
    }
    assert_eq!(kv.get(b"big_dead_1").unwrap().as_deref(), Some(b"small_now".as_slice()));
    assert_eq!(kv.get(b"big_dead_2").unwrap(), None);
    assert_eq!(kv.get(b"big_live").unwrap().as_deref(), Some(vec![3u8; 8192].as_slice()));
    kv.verify().unwrap();
}

#[test]
fn test_kv_range_and_prefix_scan_across_memtable_l0_l1() {
    let tmp = NamedTempFile::new().unwrap();
    let dm = DiskManager::open_journaled(tmp.path(), 64 * 1024 * 1024).unwrap();
    let opts = KvOptions {
        target_sst_bytes: 4096,
        l0_compaction_trigger: 100,
        ..KvOptions::default()
    };
    let kv = dm.kv_open_table_with_options("scan", opts).unwrap();
    let mut oracle: BTreeMap<Vec<u8>, Vec<u8>> = BTreeMap::new();

    // Populate L1
    for i in 0..150u32 {
        let k = format!("item:{i:04}").into_bytes();
        let v = if i % 25 == 0 {
            vec![(i % 255) as u8; 5000]
        } else {
            format!("l1:{i}").into_bytes()
        };
        kv.put(&k, &v).unwrap();
        oracle.insert(k, v);
    }
    kv.compact().unwrap();

    // Populate L0 SST #1 (overwrites + tombstones + new prefix)
    for i in (0..150u32).step_by(3) {
        let k = format!("item:{i:04}").into_bytes();
        let v = format!("l0_a:{i}").into_bytes();
        kv.put(&k, &v).unwrap();
        oracle.insert(k, v);
    }
    for i in (5..150u32).step_by(10) {
        let k = format!("item:{i:04}").into_bytes();
        kv.delete(&k).unwrap();
        oracle.remove(&k);
    }
    kv.flush().unwrap();

    // Populate MemTable (newest overrides + tombstones + extra prefix)
    for i in (0..150u32).step_by(7) {
        let k = format!("item:{i:04}").into_bytes();
        let v = b"mem_latest".to_vec();
        kv.put(&k, &v).unwrap();
        oracle.insert(k, v);
    }
    kv.delete(b"item:0012").unwrap();
    oracle.remove(b"item:0012".as_slice());
    kv.put(b"other:1", b"x").unwrap();
    oracle.insert(b"other:1".to_vec(), b"x".to_vec());

    // Verify full range scan
    let got_all = kv.scan_range(b"item:", b"item;").unwrap();
    let exp_all: Vec<(Vec<u8>, Vec<u8>)> = oracle
        .range(b"item:".to_vec()..b"item;".to_vec())
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();
    assert_eq!(got_all, exp_all);

    // Verify prefix scan + partial subrange
    let got_sub = kv.scan_range(b"item:0020", b"item:0085").unwrap();
    let exp_sub: Vec<(Vec<u8>, Vec<u8>)> = oracle
        .range(b"item:0020".to_vec()..b"item:0085".to_vec())
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();
    assert_eq!(got_sub, exp_sub);

    let got_other = kv.scan_prefix(b"other:").unwrap();
    assert_eq!(got_other, vec![(b"other:1".to_vec(), b"x".to_vec())]);
    kv.verify().unwrap();
}

#[test]
fn test_kv_zero_copy_pinned_reads_mmap_and_file_io() {
    for mode in [StorageMode::Mmap, StorageMode::FileIo] {
        let tmp = NamedTempFile::new().unwrap();
        let dm = match mode {
            StorageMode::Mmap => DiskManager::open_journaled(tmp.path(), 32 * 1024 * 1024).unwrap(),
            StorageMode::FileIo => {
                DiskManager::open_file_io_journaled(tmp.path(), 32 * 1024 * 1024).unwrap()
            }
        };
        let kv = dm.kv_open_table("zerocopy").unwrap();
        let inline_val = b"inline_zero_copy_value";
        let blob_4k = vec![0x5Au8; 4096];
        kv.put(b"k_inline", inline_val).unwrap();
        kv.put(b"k_blob4k", &blob_4k).unwrap();
        kv.flush().unwrap();

        let rs = kv.read_session();
        let v_inline = rs.get_pinned(b"k_inline").unwrap().unwrap();
        assert!(
            v_inline.is_zero_copy(),
            "Inline SST lookup must be zero-copy under {mode:?}"
        );
        assert_eq!(v_inline.as_slice(), inline_val);

        let v_blob = rs.get_pinned(b"k_blob4k").unwrap().unwrap();
        assert!(
            v_blob.is_zero_copy(),
            "4 KiB blob lookup must be zero-copy under {mode:?}"
        );
        assert_eq!(v_blob.as_slice(), blob_4k.as_slice());
    }
}

#[test]
fn test_kv_coexists_with_posix_files_and_fsck() {
    let tmp = NamedTempFile::new().unwrap();
    let dm = DiskManager::open_journaled(tmp.path(), 32 * 1024 * 1024).unwrap();

    // Standard POSIX tree
    let docs = dm.create_directory(0, "docs").unwrap();
    dm.create_file_with_data(docs, "readme.txt", b"POSIX hello", CompressionMode::Never)
        .unwrap();

    // Two independent KV tables in the same .img container
    let t1 = dm.kv_open_table("meta").unwrap();
    let t2 = dm.kv_open_table("sessions").unwrap();
    t1.put(b"readme.txt", b"author=ych").unwrap();
    t2.put(b"sess:1", vec![0x33; 6000]).unwrap();
    t1.flush().unwrap();
    t2.flush().unwrap();

    assert_eq!(
        dm.read_data(dm.lookup(docs, "readme.txt").unwrap()).unwrap(),
        b"POSIX hello"
    );
    assert_eq!(
        t1.get(b"readme.txt").unwrap().as_deref(),
        Some(b"author=ych".as_slice())
    );
    assert_eq!(t2.get(b"sess:1").unwrap().as_deref(), Some(vec![0x33; 6000].as_slice()));

    let fs_report = dm.verify_integrity().unwrap();
    assert!(fs_report.is_clean);
    t1.verify().unwrap();
    t2.verify().unwrap();
}

#[test]
fn test_kv_read_only_mount_immutability() {
    let dir = TempDir::new().unwrap();
    let img_path = dir.path().join("ro_kv.img");
    {
        let dm = DiskManager::open_journaled(&img_path, 32 * 1024 * 1024).unwrap();
        let kv = dm.kv_open_table("ro_tbl").unwrap();
        kv.put(b"flushed_k", b"flushed_v").unwrap();
        kv.flush().unwrap();
        kv.put(b"wal_k", b"wal_v").unwrap();
        kv.put(b"blob_k", vec![0xBC; 8192]).unwrap();
        dm.flush().unwrap();
    }

    let before_crc = crc32c(&std::fs::read(&img_path).unwrap());

    let dm_ro = DiskManager::open_read_only(&img_path).unwrap();
    assert!(matches!(
        dm_ro.kv_open_table("nonexistent"),
        Err(KvError::TableNotFound(_))
    ));
    let kv_ro = dm_ro.kv_open_table("ro_tbl").unwrap();
    assert_eq!(kv_ro.get(b"flushed_k").unwrap().as_deref(), Some(b"flushed_v".as_slice()));
    assert_eq!(kv_ro.get(b"wal_k").unwrap().as_deref(), Some(b"wal_v".as_slice()));
    assert_eq!(
        kv_ro.get(b"blob_k").unwrap().as_deref(),
        Some(vec![0xBC; 8192].as_slice())
    );
    assert!(matches!(kv_ro.put(b"x", b"y"), Err(KvError::ReadOnly)));
    assert!(matches!(kv_ro.delete(b"wal_k"), Err(KvError::ReadOnly)));
    assert!(matches!(kv_ro.flush(), Err(KvError::ReadOnly)));
    assert!(matches!(kv_ro.compact(), Err(KvError::ReadOnly)));
    assert!(matches!(dm_ro.kv_drop_table("ro_tbl"), Err(KvError::ReadOnly)));
    kv_ro.verify().unwrap();
    drop(kv_ro);
    drop(dm_ro);

    let after_crc = crc32c(&std::fs::read(&img_path).unwrap());
    assert_eq!(before_crc, after_crc, "Read-only mount modified image bytes");
}

#[test]
fn test_kv_encrypted_image_roundtrip() {
    let dir = TempDir::new().unwrap();
    let img_path = dir.path().join("enc_kv.img");
    let pass = "StrongPass#KV2026!";

    {
        let dm = DiskManager::create_encrypted_journaled(&img_path, 32 * 1024 * 1024, pass).unwrap();
        let kv = dm.kv_open_table("secrets").unwrap();
        kv.put(b"token:a", b"secret_inline").unwrap();
        kv.put(b"token:b", vec![0x9E; 12_000]).unwrap();
        kv.flush().unwrap();
        kv.put(b"token:c", b"in_wal").unwrap();
        kv.compact().unwrap();
        kv.verify().unwrap();
    }

    let dm2 = DiskManager::open_with_password(&img_path, 32 * 1024 * 1024, Some(pass)).unwrap();
    let kv2 = dm2.kv_open_table("secrets").unwrap();
    assert_eq!(
        kv2.get(b"token:a").unwrap().as_deref(),
        Some(b"secret_inline".as_slice())
    );
    assert_eq!(
        kv2.get(b"token:b").unwrap().as_deref(),
        Some(vec![0x9E; 12_000].as_slice())
    );
    assert_eq!(
        kv2.get_range(b"token:b", 500, 256).unwrap().as_deref(),
        Some(vec![0x9E; 256].as_slice())
    );
    assert_eq!(kv2.get(b"token:c").unwrap().as_deref(), Some(b"in_wal".as_slice()));
    let rows = kv2.scan_prefix(b"token:").unwrap();
    assert_eq!(rows.len(), 3);
    kv2.verify().unwrap();
}

#[test]
fn test_kv_concurrent_readers_and_writer_stress() {
    let tmp = NamedTempFile::new().unwrap();
    let dm = DiskManager::open_journaled(tmp.path(), 64 * 1024 * 1024).unwrap();
    let opts = KvOptions {
        memtable_flush_bytes: 16 * 1024,
        l0_compaction_trigger: 3,
        target_sst_bytes: 32 * 1024,
        ..KvOptions::default()
    };
    let kv = Arc::new(dm.kv_open_table_with_options("concurrent", opts).unwrap());

    for i in 0..200u32 {
        kv.put(format!("k:{i:04}"), format!("init:{i}")).unwrap();
    }

    let stop = Arc::new(AtomicBool::new(false));
    let mut handles = Vec::new();
    for tid in 0..4usize {
        let kvc = Arc::clone(&kv);
        let st = Arc::clone(&stop);
        handles.push(thread::spawn(move || {
            let mut idx = tid as u32;
            while !st.load(Ordering::Relaxed) {
                let rs = kvc.read_session();
                let key = format!("k:{:04}", idx % 200);
                let _ = rs.get_pinned(key.as_bytes()).unwrap();
                if idx.is_multiple_of(17) {
                    let _ = rs.scan_range(b"k:0010", b"k:0030").unwrap();
                }
                idx = idx.wrapping_add(1);
            }
        }));
    }

    for round in 0..40u32 {
        let mut wb = KvWriteBatch::new();
        for j in 0..20u32 {
            let id = (round * 20 + j) % 200;
            if id % 19 == 0 {
                wb.delete(format!("k:{id:04}"));
            } else {
                wb.put(format!("k:{id:04}"), format!("r{round}:val:{id}:{}", "x".repeat(96)));
            }
        }
        kv.write_batch(wb).unwrap();
        if round == 20 {
            kv.compact().unwrap();
        }
    }

    thread::sleep(Duration::from_millis(10));
    stop.store(true, Ordering::Relaxed);
    for h in handles {
        h.join().unwrap();
    }
    kv.verify().unwrap();
}

#[test]
fn test_kv_table_management() {
    let tmp = NamedTempFile::new().unwrap();
    let dm = DiskManager::open_journaled(tmp.path(), 32 * 1024 * 1024).unwrap();
    assert!(dm.kv_list_tables().unwrap().is_empty());

    let t1 = dm.kv_open_table("alpha").unwrap();
    let t2 = dm.kv_open_table("beta").unwrap();
    t1.put(b"a", b"1").unwrap();
    t2.put(b"b", vec![7u8; 8192]).unwrap();
    t1.flush().unwrap();
    t2.flush().unwrap();

    assert_eq!(dm.kv_list_tables().unwrap(), vec!["alpha", "beta"]);
    drop(t1);
    dm.kv_drop_table("alpha").unwrap();
    assert_eq!(dm.kv_list_tables().unwrap(), vec!["beta"]);
    assert!(matches!(
        dm.kv_drop_table("alpha"),
        Err(KvError::TableNotFound(_))
    ));
}

#[test]
fn test_kv_pinned_range_iter_and_for_each_zero_copy() {
    for mode in [StorageMode::Mmap, StorageMode::FileIo] {
        let tmp = NamedTempFile::new().unwrap();
        let dm = match mode {
            StorageMode::Mmap => DiskManager::open_journaled(tmp.path(), 32 * 1024 * 1024).unwrap(),
            StorageMode::FileIo => {
                DiskManager::open_file_io_journaled(tmp.path(), 32 * 1024 * 1024).unwrap()
            }
        };
        let opts = KvOptions {
            target_sst_bytes: 4096,
            l0_compaction_trigger: 100,
            ..KvOptions::default()
        };
        let kv = dm.kv_open_table_with_options("zc_scan", opts).unwrap();
        let mut oracle: BTreeMap<Vec<u8>, Vec<u8>> = BTreeMap::new();

        // Layer 1 (compacted L1 across multiple SSTs) + 4 KiB blob
        for i in 0..80u32 {
            let k = format!("row:{i:04}").into_bytes();
            let v = if i == 40 {
                vec![0x42u8; 4096]
            } else {
                format!("l1_val_{i:04}").into_bytes()
            };
            kv.put(&k, &v).unwrap();
            oracle.insert(k, v);
        }
        kv.compact().unwrap();

        // Single-level L1 fast-path check for for_each_range & iter_range_pinned
        {
            let rs = kv.read_session();
            let mut got_fe = Vec::new();
            rs.for_each_range(Some(b"row:0015"), Some(b"row:0050"), |k, v| {
                got_fe.push((k.to_vec(), v.to_vec()));
                true
            })
            .unwrap();
            let exp_sub: Vec<(Vec<u8>, Vec<u8>)> = oracle
                .range(b"row:0015".to_vec()..b"row:0050".to_vec())
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect();
            assert_eq!(got_fe, exp_sub);

            // Early stop at 5 items
            let mut early = 0usize;
            rs.for_each_prefix(b"row:", |_k, _v| {
                early += 1;
                early < 5
            })
            .unwrap();
            assert_eq!(early, 5);

            // Verify zero-copy iter_range_pinned for both inline and 4 KiB blob under Mmap & FileIo
            for res in rs.iter_range_pinned(Some(b"row:0039"), Some(b"row:0042")).unwrap() {
                let (k, v) = res.unwrap();
                assert!(k.is_zero_copy(), "Key must be zero-copy under {mode:?}");
                assert!(v.is_zero_copy(), "Value must be zero-copy under {mode:?}");
            }
        }

        // Now add L0 + MemTable overwrites/tombstones and verify multi-source merge
        kv.put(b"row:0020", b"l0_override").unwrap();
        oracle.insert(b"row:0020".to_vec(), b"l0_override".to_vec());
        kv.delete(b"row:0025").unwrap();
        oracle.remove(b"row:0025".as_slice());
        kv.flush().unwrap();

        kv.put(b"row:0030", b"mem_override").unwrap();
        oracle.insert(b"row:0030".to_vec(), b"mem_override".to_vec());
        kv.delete(b"row:0031").unwrap();
        oracle.remove(b"row:0031".as_slice());

        let rs = kv.read_session();
        let mut pinned_collected = Vec::new();
        for res in rs.iter_range_pinned(Some(b"row:0018"), Some(b"row:0045")).unwrap() {
            let (k, v) = res.unwrap();
            assert!(k.is_zero_copy());
            assert!(v.is_zero_copy());
            pinned_collected.push((k.into_vec(), v.into_vec()));
        }
        let mut fe_collected = Vec::new();
        rs.for_each_range(Some(b"row:0018"), Some(b"row:0045"), |k, v| {
            fe_collected.push((k.to_vec(), v.to_vec()));
            true
        })
        .unwrap();
        let exp: Vec<(Vec<u8>, Vec<u8>)> = oracle
            .range(b"row:0018".to_vec()..b"row:0045".to_vec())
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        assert_eq!(pinned_collected, exp);
        assert_eq!(fe_collected, exp);
    }
}

#[test]
fn test_w2_kv_blob_confused_deputy_rejected_and_forged_value_len_clamped() {
    let tmp = TempDir::new().unwrap();
    let img = tmp.path().join("kv_blob_sec.img");
    let secret_ino;
    let blob_ino;
    let blob_id = 1u64;
    let real_val = vec![0x5Au8; 8192];

    {
        let dm = DiskManager::open_with_storage_mode(&img, 16 * 1024 * 1024, StorageMode::FileIo)
            .unwrap();
        let root = dm.superblock().root_inode;
        secret_ino = dm
            .create_file_with_data(
                root,
                "secret.txt",
                b"TOP_SECRET_OUTSIDE_KV_NAMESPACE",
                CompressionMode::Never,
            )
            .unwrap();
        let kv = dm.kv_open_table("tbl").unwrap();
        kv.put(b"big", &real_val).unwrap();
        kv.flush().unwrap();

        let kv_root = dm.lookup(root, ".oifs_kv").unwrap();
        let tbl_dir = dm.lookup(kv_root, "tbl").unwrap();
        let blobs_dir = dm.lookup(tbl_dir, "blobs").unwrap();
        blob_ino = dm.lookup(blobs_dir, &format!("b_{blob_id:016x}")).unwrap();

        // Patch block 0 in `sst_0000000000000001.sst` so BlobRef points to `/secret.txt`.
        let sst_ino = dm.lookup(tbl_dir, "sst_0000000000000001.sst").unwrap();
        let mut sst_bytes = dm.read_data(sst_ino).unwrap();
        let mut needle = [0u8; 24];
        needle[0..8].copy_from_slice(&blob_id.to_le_bytes());
        needle[8..16].copy_from_slice(&blob_ino.to_le_bytes());
        needle[16..24].copy_from_slice(&(real_val.len() as u64).to_le_bytes());
        let pos = sst_bytes[..4088]
            .windows(24)
            .position(|w| w == needle)
            .expect("locate serialized BlobRef");
        sst_bytes[pos + 8..pos + 16].copy_from_slice(&secret_ino.to_le_bytes());
        let blk_crc = crc32c(&sst_bytes[..4092]);
        sst_bytes[4092..4096].copy_from_slice(&blk_crc.to_le_bytes());
        dm.write_data_truncated(sst_ino, &sst_bytes, CompressionMode::Never)
            .unwrap();
        dm.flush().unwrap();
    }

    // Reopen and verify every KV read/scan/verify path rejects the confused-deputy blob_inode_id.
    {
        let dm = DiskManager::open_with_storage_mode(&img, 0, StorageMode::FileIo).unwrap();
        let kv = dm.kv_open_table("tbl").unwrap();
        assert!(matches!(kv.get(b"big"), Err(KvError::CorruptData(_))));
        assert!(matches!(
            kv.get_range(b"big", 0, 16),
            Err(KvError::CorruptData(_))
        ));
        assert!(matches!(kv.verify(), Err(KvError::CorruptData(_))));
        {
            let rs = kv.read_session();
            let mut it = rs.iter_range_pinned(Some(b"big"), None).unwrap();
            assert!(matches!(it.next(), Some(Err(KvError::CorruptData(_)))));
        }

        // Now restore the genuine `blob_ino` but forge `value_len = u64::MAX` to test OOM clamping.
        let root = dm.superblock().root_inode;
        let kv_root = dm.lookup(root, ".oifs_kv").unwrap();
        let tbl_dir = dm.lookup(kv_root, "tbl").unwrap();
        let sst_ino = dm.lookup(tbl_dir, "sst_0000000000000001.sst").unwrap();
        let mut sst_bytes = dm.read_data(sst_ino).unwrap();
        let mut bad_ref = [0u8; 24];
        bad_ref[0..8].copy_from_slice(&blob_id.to_le_bytes());
        bad_ref[8..16].copy_from_slice(&secret_ino.to_le_bytes());
        bad_ref[16..24].copy_from_slice(&(real_val.len() as u64).to_le_bytes());
        let pos = sst_bytes[..4088]
            .windows(24)
            .position(|w| w == bad_ref)
            .expect("locate patched BlobRef");
        sst_bytes[pos + 8..pos + 16].copy_from_slice(&blob_ino.to_le_bytes());
        sst_bytes[pos + 16..pos + 24].copy_from_slice(&u64::MAX.to_le_bytes());
        let blk_crc = crc32c(&sst_bytes[..4092]);
        sst_bytes[4092..4096].copy_from_slice(&blk_crc.to_le_bytes());
        dm.write_data_truncated(sst_ino, &sst_bytes, CompressionMode::Never)
            .unwrap();
        dm.flush().unwrap();
    }

    let dm = DiskManager::open_with_storage_mode(&img, 0, StorageMode::FileIo).unwrap();
    let kv = dm.kv_open_table("tbl").unwrap();
    let rs = kv.read_session();
    let sliced = rs
        .get_range_pinned(b"big", 0, usize::MAX)
        .unwrap()
        .expect("value present");
    assert_eq!(sliced.as_slice(), real_val.as_slice());
}
