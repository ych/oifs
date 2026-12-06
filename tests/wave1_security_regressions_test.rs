//! Wave 1 security & DoS regression tests for malformed / adversarial `.img`
//! metadata pointers, cyclic indirect trees, and seekable 64K edge cases.

use oifs::BLOCK_SIZE;
use oifs::disk::{CompressionMode, DefragMode, DiskManager};
use oifs::inode::{INODE_FLAG_SEEKABLE_64K};
use std::time::{Duration, Instant};
use tempfile::tempdir;

#[test]
fn test_w1_defrag_rejects_metadata_block_pointer_without_corrupting_bitmap_or_wal() {
    let tmp = tempdir().unwrap();

    for journaled in [false, true] {
        let img = tmp.path().join(format!("defrag_meta_ptr_j{journaled}.img"));
        let dm = if journaled {
            DiskManager::open_journaled(&img, 4 * 1024 * 1024).unwrap()
        } else {
            DiskManager::open(&img, 4 * 1024 * 1024).unwrap()
        };

        let root = dm.superblock().root_inode;
        // Create fragmentation (`free_runs >= 2`) so in-place defrag executes instead of
        // hitting the zero-fragmentation short-circuit.
        dm.create_file_with_data(
            root,
            "filler.bin",
            &vec![0x11u8; 4 * BLOCK_SIZE],
            CompressionMode::Never,
        )
        .unwrap();
        let id = dm
            .create_file_with_data(root, "corrupt_ptr.bin", b"legit", CompressionMode::Never)
            .unwrap();
        dm.delete_file(root, "filler.bin").unwrap();
        let mut inode = dm.read_inode(id).unwrap();
        // Point slot 0 directly at Block 1 (Inode Bitmap metadata block).
        inode.blocks[0] = 1;
        dm.write_inode(id, &inode).unwrap();
        dm.flush().unwrap();
        drop(dm);

        let before = std::fs::read(&img).unwrap();
        let blk1_before = before[BLOCK_SIZE..2 * BLOCK_SIZE].to_vec();

        {
            let dm = DiskManager::open(&img, 0).unwrap();
            let err = dm
                .defragment(img.to_str().unwrap(), DefragMode::InPlace, None)
                .expect_err("in-place defrag must reject metadata block pointer in inode");
            assert!(
                err.to_string().contains("data area"),
                "unexpected error for journaled={journaled}: {err}"
            );
            // Flush + drop cleanly.
            dm.flush().unwrap();
        }

        // Inode bitmap (block 1) must be untouched, and reopening journaled image must NOT brick WAL.
        let after = std::fs::read(&img).unwrap();
        assert_eq!(
            &after[BLOCK_SIZE..2 * BLOCK_SIZE],
            blk1_before.as_slice(),
            "defrag corrupted inode bitmap block 1 (journaled={journaled})"
        );
        let reopened = DiskManager::open(&img, 0)
            .expect("reopening image after rejected defrag must not fail due to bricked WAL");
        assert!(reopened.lookup(root, "corrupt_ptr.bin").is_ok());
    }
}

#[test]
fn test_w1_cyclic_triple_indirect_does_not_oom_on_fsck_delete_defrag_or_relayout() {
    let tmp = tempdir().unwrap();

    for journaled in [false, true] {
        let img = tmp.path().join(format!("cyclic_tib_j{journaled}.img"));
        let cycle_blk;
        let root;
        let id;
        {
            let dm = if journaled {
                DiskManager::open_journaled(&img, 4 * 1024 * 1024).unwrap()
            } else {
                DiskManager::open(&img, 4 * 1024 * 1024).unwrap()
            };
            root = dm.superblock().root_inode;

            // Create fragmentation (`free_runs >= 2`) so in-place defrag runs rather than
            // returning early at `already_compacted`.
            dm.create_file_with_data(
                root,
                "filler.bin",
                &vec![0x22u8; 4 * BLOCK_SIZE],
                CompressionMode::Never,
            )
            .unwrap();

            // Allocate one real data block inside `cyclic_tib.bin` so `cycle_blk` is owned
            // and inside the data area, then patch that block on disk so every u64 pointer inside
            // points back to `cycle_blk`.
            id = dm
                .create_file_with_data(
                    root,
                    "cyclic_tib.bin",
                    &vec![0xAAu8; BLOCK_SIZE],
                    CompressionMode::Never,
                )
                .unwrap();
            dm.delete_file(root, "filler.bin").unwrap();
            let mut inode = dm.read_inode(id).unwrap();
            cycle_blk = inode.blocks[0];
            inode.blocks = [0; 12];
            inode.triple_indirect = cycle_blk;
            inode.size = u64::MAX / 2;
            dm.write_inode(id, &inode).unwrap();
            dm.flush().unwrap();
        }

        // Write 512 little-endian pointers equal to `cycle_blk` into block `cycle_blk`.
        let mut self_loop_block = [0u8; BLOCK_SIZE];
        let ptr_le = cycle_blk.to_le_bytes();
        for chunk in self_loop_block.as_chunks_mut::<8>().0 {
            chunk.copy_from_slice(&ptr_le);
        }
        {
            let mut raw = std::fs::read(&img).unwrap();
            let off = (cycle_blk as usize) * BLOCK_SIZE;
            raw[off..off + BLOCK_SIZE].copy_from_slice(&self_loop_block);
            std::fs::write(&img, raw).unwrap();
        }

        let dm = DiskManager::open(&img, 0).unwrap();

        let t0 = Instant::now();
        let report = dm.verify_integrity().unwrap();
        assert!(
            t0.elapsed() < Duration::from_secs(2),
            "verify_integrity hung on cyclic triple_indirect"
        );
        assert!(!report.is_clean);

        let t1 = Instant::now();
        assert!(dm
            .defragment(img.to_str().unwrap(), DefragMode::InPlace, None)
            .is_err());
        assert!(
            t1.elapsed() < Duration::from_secs(2),
            "defragment(InPlace) hung or OOM'd on cyclic triple_indirect"
        );

        let t2 = Instant::now();
        assert!(dm.resize(140 * 1024 * 1024).is_err());
        assert!(
            t2.elapsed() < Duration::from_secs(2),
            "relayout resize hung or OOM'd on cyclic triple_indirect"
        );

        let t3 = Instant::now();
        dm.delete_file(root, "cyclic_tib.bin").unwrap();
        assert!(
            t3.elapsed() < Duration::from_secs(2),
            "delete_file hung on cyclic triple_indirect"
        );
    }
}

#[test]
fn test_w1_seekable_truncate_u64_max_size_does_not_hang() {
    let tmp = tempdir().unwrap();

    for journaled in [false, true] {
        let img = tmp.path().join(format!("seekable_trunc_u64max_j{journaled}.img"));
        let dm = if journaled {
            DiskManager::open_journaled(&img, 4 * 1024 * 1024).unwrap()
        } else {
            DiskManager::open(&img, 4 * 1024 * 1024).unwrap()
        };
        let root = dm.superblock().root_inode;
        let id = dm
            .create_file_with_data(
                root,
                "seekable.zst",
                &vec![0x33u8; 70_000],
                CompressionMode::Seekable {
                    chunk_size: 64 * 1024,
                    level: 1,
                },
            )
            .unwrap();

        let mut inode = dm.read_inode(id).unwrap();
        assert_ne!(inode.flags & INODE_FLAG_SEEKABLE_64K, 0);
        inode.size = u64::MAX;
        dm.write_inode(id, &inode).unwrap();

        let start = Instant::now();
        dm.truncate(id, 0).unwrap();
        assert!(
            start.elapsed() < Duration::from_secs(1),
            "seekable truncate(u64::MAX -> 0) hung for {:?} (journaled={journaled})",
            start.elapsed()
        );

        let after = dm.read_inode(id).unwrap();
        assert_eq!(after.size, 0);
        assert_eq!(after.compressed_size, 0);
        assert!(dm.verify_integrity().unwrap().is_clean);
    }
}

#[test]
fn test_w1_seekable_compressed_size_i64_min_no_overflow_panic() {
    let tmp = tempdir().unwrap();

    for journaled in [false, true] {
        let img = tmp.path().join(format!("seekable_comp_i64min_j{journaled}.img"));
        let dm = if journaled {
            DiskManager::open_journaled(&img, 4 * 1024 * 1024).unwrap()
        } else {
            DiskManager::open(&img, 4 * 1024 * 1024).unwrap()
        };
        let root = dm.superblock().root_inode;
        let id = dm
            .create_file_with_data(
                root,
                "seekable_overflow.zst",
                &vec![0x55u8; 140_000],
                CompressionMode::Seekable {
                    chunk_size: 64 * 1024,
                    level: 1,
                },
            )
            .unwrap();

        // Poison `compressed_size` to `i64::MIN as u64` (0x8000_0000_0000_0000). Shrinking by 1 chunk
        // applies a negative `compressed_size_delta`, which previously panicked with signed i64 overflow.
        let mut inode = dm.read_inode(id).unwrap();
        inode.compressed_size = i64::MIN as u64;
        dm.write_inode(id, &inode).unwrap();

        dm.truncate(id, 65_536)
            .expect("truncate must not panic on poisoned i64::MIN compressed_size");
        let after = dm.read_inode(id).unwrap();
        assert_eq!(after.size, 65_536);
        assert!(after.compressed_size < i64::MIN as u64);
    }
}
