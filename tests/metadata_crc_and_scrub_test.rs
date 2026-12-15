use std::fs::OpenOptions;
use std::io::ErrorKind;
use std::os::unix::fs::FileExt;
use std::path::Path;
use std::process::Command;

use oifs::disk::{CompressionMode, DefragMode, DiskManager, DurabilityMode, ResizeMethod, ScrubIssueKind};
use oifs::encryption::EncryptionCipher;
use oifs::inode::{ChunkEntry, INODE_FLAG_SEEKABLE_64K};
use oifs::inode_format::{INODE_SLOT_SIZE, encode_v2};
use oifs::journal::{JOURNAL_HEADER_LEN, JournalRing, JournalState, MetadataOp, encode_frame_with_epoch};
use oifs::keyslot::Argon2Params;
use oifs::kv::KvOptions;
use oifs::session::OifsSession;
use oifs::storage::StorageMode;
use oifs::superblock::{FEATURE_FLAGS_LEN, FEATURE_FLAGS_OFFSET};
use tempfile::tempdir;

const MB: u64 = 1024 * 1024;
const BLOCK_SIZE: usize = 4096;

fn flip_bit_on_disk(path: &Path, byte_offset: u64, bit: u8) {
    let f = OpenOptions::new().read(true).write(true).open(path).unwrap();
    let mut b = [0u8; 1];
    f.read_exact_at(&mut b, byte_offset).unwrap();
    b[0] ^= 1 << bit;
    f.write_all_at(&b, byte_offset).unwrap();
    f.sync_all().unwrap();
}

fn read_u64_ptr_on_disk(path: &Path, blk_id: u64, slot: usize) -> u64 {
    let f = OpenOptions::new().read(true).open(path).unwrap();
    let mut buf = [0u8; 8];
    f.read_exact_at(&mut buf, blk_id * BLOCK_SIZE as u64 + (slot * 8) as u64)
        .unwrap();
    u64::from_le_bytes(buf)
}

#[test]
fn test_indirect_sib_dib_tib_1bit_flip_rejection_plain_and_encrypted() {
    let dir = tempdir().unwrap();

    for (label, password) in [("plain", None), ("encrypted", Some("IndCrc#2026"))] {
        let img = dir.path().join(format!("{label}_ind_crc.img"));
        let params = Argon2Params::new(64, 1, 1).unwrap();

        let (fid, sib_blk, dib_blk, dib_child_sib, tib_blk, tib_child_dib, tib_grandchild_sib) = {
            let dm = DiskManager::open_with_options_and_argon2(
                &img,
                8 * MB,
                password,
                false,
                StorageMode::FileIo,
                EncryptionCipher::Aes256Gcm,
                params,
            )
            .unwrap();
            let root = dm.superblock().root_inode;
            let fid = dm.create_file(root, "sparse_tree.bin").unwrap();

            if password.is_some() {
                // Seekable 64K uses ChunkEntry in the indirect tree so encrypted files exercise
                // SIB (slot 10..520), DIB (521..), and TIB (261_642..) sparsely.
                dm.write_data(fid, 12 * 65_536, &[0xA1u8; 4096], CompressionMode::Seekable { chunk_size: 65_536, level: 1 })
                    .unwrap();
                dm.write_data(fid, 525 * 65_536, &[0xB2u8; 4096], CompressionMode::Seekable { chunk_size: 65_536, level: 1 })
                    .unwrap();
                dm.write_data(fid, 261_645 * 65_536, &[0xC3u8; 4096], CompressionMode::Seekable { chunk_size: 65_536, level: 1 })
                    .unwrap();
            } else {
                dm.write_data(fid, 12 * 4096, &[0xA1u8; 4096], CompressionMode::Never)
                    .unwrap();
                dm.write_data(fid, 525 * 4096, &[0xB2u8; 4096], CompressionMode::Never)
                    .unwrap();
                dm.write_data(fid, 261_645 * 4096, &[0xC3u8; 4096], CompressionMode::Never)
                    .unwrap();
            }
            dm.flush().unwrap();

            let inode = dm.read_inode(fid).unwrap();
            let sib = inode.blocks[10];
            let dib = inode.blocks[11];
            let tib = inode.triple_indirect;
            assert_ne!(sib, 0);
            assert_ne!(dib, 0);
            assert_ne!(tib, 0);
            drop(dm);

            let dib_child_sib = read_u64_ptr_on_disk(&img, dib, 0);
            let tib_child_dib = read_u64_ptr_on_disk(&img, tib, 0);
            let tib_grandchild_sib = read_u64_ptr_on_disk(&img, tib_child_dib, 0);
            assert_ne!(dib_child_sib, 0);
            assert_ne!(tib_child_dib, 0);
            assert_ne!(tib_grandchild_sib, 0);

            (
                fid,
                sib,
                dib,
                dib_child_sib,
                tib,
                tib_child_dib,
                tib_grandchild_sib,
            )
        };

        let unit = if password.is_some() { 65_536u64 } else { 4096u64 };

        // Corrupt each indirect block in turn, verify rejection on BOTH Mmap & FileIo, then restore.
        let targets = [
            ("sib", sib_blk, 12 * unit, 3 * 8 + 1),
            ("dib", dib_blk, 525 * unit, 0),
            ("dib_sib", dib_child_sib, 525 * unit, 4 * 8 + 2),
            ("tib", tib_blk, 261_645 * unit, 0),
            ("tib_dib", tib_child_dib, 261_645 * unit, 0),
            ("tib_sib", tib_grandchild_sib, 261_645 * unit, 3 * 8 + 4),
        ];

        for (tag, blk_id, read_off, in_blk_off) in targets {
            let disk_off = blk_id * BLOCK_SIZE as u64 + in_blk_off as u64;
            flip_bit_on_disk(&img, disk_off, 5);

            for mode in [StorageMode::Mmap, StorageMode::FileIo] {
                let dm = DiskManager::open_read_only_with_storage_mode(&img, password, mode).unwrap();
                let mut buf = [0u8; 64];
                let err = dm.read_at(fid, read_off, &mut buf).unwrap_err();
                assert!(
                    matches!(err, oifs::DiskManagerError::Io(ref e) if e.kind() == ErrorKind::InvalidData),
                    "{label}/{tag}/{mode:?}: expected InvalidData on 1-bit indirect flip, got {err:?}"
                );
            }

            // Flip back to restore clean state before testing next indirect tier.
            flip_bit_on_disk(&img, disk_off, 5);
        }

        // Restored image passes full scrub cleanly.
        let dm = DiskManager::open_read_only_with_storage_mode(&img, password, StorageMode::FileIo)
            .unwrap();
        let report = dm.scrub().unwrap();
        assert!(report.is_clean, "{label}: expected clean scrub after restore: {report:?}");
    }
}

#[test]
fn test_511_pointer_boundaries_crossings_and_truncate() {
    let dir = tempdir().unwrap();
    let img = dir.path().join("boundary_511.img");
    let dm = DiskManager::open_journaled(&img, 8 * MB).unwrap();
    let root = dm.superblock().root_inode;
    let fid = dm.create_file(root, "cross_511.bin").unwrap();

    // Exact 511-fanout tier boundaries:
    // - SIB holds logical blocks 10..=520 (511 slots)
    // - DIB starts at logical block 521 (DIB slot 0)
    // - DIB covers 521..=261_641 (511*511 slots)
    // - TIB starts at logical block 261_642
    for &(blk_idx, fill) in &[
        (520usize, 0x10u8),
        (521, 0x21),
        (522, 0x22),
        (261_641, 0x31),
        (261_642, 0x32),
    ] {
        dm.write_data(
            fid,
            blk_idx as u64 * BLOCK_SIZE as u64,
            &vec![fill; BLOCK_SIZE],
            CompressionMode::Never,
        )
        .unwrap();
    }

    let inode = dm.read_inode(fid).unwrap();
    assert_ne!(inode.blocks[10], 0);
    assert_ne!(inode.blocks[11], 0);
    assert_ne!(inode.triple_indirect, 0);

    // Cross SIB -> DIB boundary in a single read (520..523) and DIB -> TIB boundary (261_641..261_643)
    let mut cross_sib_dib = vec![0u8; 3 * BLOCK_SIZE];
    dm.read_at(fid, 520 * 4096, &mut cross_sib_dib).unwrap();
    assert!(cross_sib_dib[..4096].iter().all(|&b| b == 0x10));
    assert!(cross_sib_dib[4096..8192].iter().all(|&b| b == 0x21));
    assert!(cross_sib_dib[8192..].iter().all(|&b| b == 0x22));

    let mut cross_dib_tib = vec![0u8; 2 * BLOCK_SIZE];
    dm.read_at(fid, 261_641 * 4096, &mut cross_dib_tib).unwrap();
    assert!(cross_dib_tib[..4096].iter().all(|&b| b == 0x31));
    assert!(cross_dib_tib[4096..].iter().all(|&b| b == 0x32));

    assert_eq!(dm.seek_data(fid, 523 * 4096).unwrap(), Some(261_641 * 4096));
    assert_eq!(dm.seek_hole(fid, 520 * 4096).unwrap(), Some(523 * 4096));

    // Truncate back to 521 blocks -> drops TIB completely while keeping DIB!
    dm.truncate(fid, 521 * 4096).unwrap();
    let after_t1 = dm.read_inode(fid).unwrap();
    assert_eq!(after_t1.triple_indirect, 0);
    assert_ne!(after_t1.blocks[10], 0);
    assert_eq!(after_t1.blocks[11], 0);
    assert!(dm.scrub().unwrap().is_clean);

    // Truncate to 0 drops SIB as well
    dm.truncate(fid, 0).unwrap();
    let after_t2 = dm.read_inode(fid).unwrap();
    assert_eq!(after_t2.blocks[10], 0);
    assert!(dm.scrub().unwrap().is_clean);
}

#[test]
fn test_dir_block_1bit_flip_rejection_across_ops() {
    let dir = tempdir().unwrap();
    let img = dir.path().join("dir_crc.img");
    let root_dir_blk = {
        let dm = DiskManager::open_journaled(&img, 4 * MB).unwrap();
        let root = dm.superblock().root_inode;
        dm.create_file_with_data(root, "alpha.txt", b"hello", CompressionMode::Never)
            .unwrap();
        dm.create_file_with_data(root, "beta.txt", b"world", CompressionMode::Never)
            .unwrap();
        dm.flush().unwrap();
        let root_inode = dm.read_inode(root).unwrap();
        root_inode.blocks[0]
    };

    for byte_in_blk in [4090u64, 12u64] {
        flip_bit_on_disk(&img, root_dir_blk * BLOCK_SIZE as u64 + byte_in_blk, 2);

        for mode in [StorageMode::Mmap, StorageMode::FileIo] {
            let dm = DiskManager::open_with_options(&img, 0, None, false, mode).unwrap();
            let root = dm.superblock().root_inode;

            assert!(matches!(
                dm.lookup(root, "alpha.txt"),
                Err(oifs::DiskManagerError::Io(ref e)) if e.kind() == ErrorKind::InvalidData
            ));
            assert!(matches!(
                dm.list_dir(root),
                Err(oifs::DiskManagerError::Io(ref e)) if e.kind() == ErrorKind::InvalidData
            ));
            assert!(matches!(
                dm.create_file(root, "gamma.txt"),
                Err(oifs::DiskManagerError::Io(ref e)) if e.kind() == ErrorKind::InvalidData
            ));
            assert!(matches!(
                dm.delete_file(root, "alpha.txt"),
                Err(oifs::DiskManagerError::Io(ref e)) if e.kind() == ErrorKind::InvalidData
            ));
            assert!(matches!(
                dm.rename(root, "alpha.txt", root, "moved.txt"),
                Err(oifs::DiskManagerError::Io(ref e)) if e.kind() == ErrorKind::InvalidData
            ));
        }

        // Restore byte before next case
        flip_bit_on_disk(&img, root_dir_blk * BLOCK_SIZE as u64 + byte_in_blk, 2);
    }
}

#[test]
fn test_online_scrub_clean_fault_pinpointing_and_cli() {
    let dir = tempdir().unwrap();
    let img = dir.path().join("scrub_pinpoint.img");

    let (sub_dir_ino, sub_dir_blk, xattr_ino, xattr_blk, ind_file_ino, sib_blk, manifest_ino, sst_ino) = {
        let dm = DiskManager::open_journaled(&img, 12 * MB).unwrap();
        let root = dm.superblock().root_inode;

        // Directory with file + indirect file + xattr file
        let sub = dm.create_directory(root, "sub").unwrap();
        let f_in_sub = dm
            .create_file_with_data(sub, "leaf.txt", b"sub-data", CompressionMode::Never)
            .unwrap();
        dm.set_xattr(f_in_sub, "user.tag", b"v1", 0).unwrap();

        let ind_file = dm.create_file(root, "ind.bin").unwrap();
        dm.write_data(
            ind_file,
            0,
            &vec![0x5Au8; 12 * BLOCK_SIZE],
            CompressionMode::Never,
        )
        .unwrap();

        // Embedded KV store directory with MANIFEST + *.sst
        let kv = dm
            .kv_open_table_with_options("kvstore", KvOptions::default())
            .unwrap();
        for i in 0..200u32 {
            kv.put(format!("k{i:04}").as_bytes(), vec![0x33u8; 64].as_slice())
                .unwrap();
        }
        kv.flush().unwrap();
        drop(kv);
        dm.flush().unwrap();

        let kv_dir = dm.resolve_path("/.oifs_kv/kvstore").unwrap();
        let sub_inode = dm.read_inode(sub).unwrap();
        let xattr_inode = dm.read_inode(f_in_sub).unwrap();
        let ind_inode = dm.read_inode(ind_file).unwrap();
        let manifest_ino = dm.lookup(kv_dir, "MANIFEST").unwrap();
        let sst_ino = dm
            .list_dir(kv_dir)
            .unwrap()
            .into_iter()
            .find(|e| e.name.starts_with("sst_") && e.name.ends_with(".sst"))
            .expect("flushed KV table must have sst file")
            .inode;

        // Clean scrub via DiskManager + OifsSession + CLI
        let report = dm.scrub().unwrap();
        assert!(report.is_clean, "clean image scrub failed: {report:?}");
        assert!(report.metadata_crc_enabled);
        assert!(report.inodes_checked >= 5);
        assert!(report.indirect_blocks_checked >= 1);
        assert!(report.directory_blocks_checked >= 2);
        assert_eq!(report.xattr_blocks_checked, 1);
        assert_eq!(report.kv_manifests_checked, 1);
        assert!(report.kv_sst_files_checked >= 1);
        assert!(report.kv_sst_blocks_checked >= 1);
        drop(dm);

        let sess = OifsSession::open(&img, 0).unwrap();
        let sreport = sess.scrub().unwrap();
        assert!(sreport.is_clean);
        drop(sess);

        (
            sub,
            sub_inode.blocks[0],
            f_in_sub,
            xattr_inode.xattr_block,
            ind_file,
            ind_inode.blocks[10],
            manifest_ino,
            sst_ino,
        )
    };

    // CLI clean exit 0 & --json check
    let cli_ok = Command::new(env!("CARGO_BIN_EXE_oifs"))
        .args([
            "-i",
            img.to_str().unwrap(),
            "--no-mmap",
            "--read-only",
            "--json",
            "scrub",
        ])
        .output()
        .unwrap();
    assert!(
        cli_ok.status.success(),
        "oifs scrub clean failed: {}",
        String::from_utf8_lossy(&cli_ok.stderr)
    );
    let parsed: serde_json::Value = serde_json::from_slice(&cli_ok.stdout).unwrap();
    assert_eq!(parsed["is_clean"], true);

    // 1. Corrupt indirect block (`OIND`) -> pinpoints IndirectBlockChecksum
    let ind_off = sib_blk * BLOCK_SIZE as u64 + 4094;
    flip_bit_on_disk(&img, ind_off, 0);
    {
        let dm = DiskManager::open_read_only(&img).unwrap();
        let rep = dm.scrub().unwrap();
        assert!(!rep.is_clean);
        assert!(rep.issues.iter().any(|iss| {
            iss.kind == ScrubIssueKind::IndirectBlockChecksum
                && iss.inode_id == Some(ind_file_ino)
                && iss.block_id == Some(sib_blk)
        }), "missing IndirectBlockChecksum issue: {:?}", rep.issues);
    }
    // CLI fails cleanly with exit 1 on corrupted image
    let cli_bad = Command::new(env!("CARGO_BIN_EXE_oifs"))
        .args(["-i", img.to_str().unwrap(), "--no-mmap", "--read-only", "scrub"])
        .output()
        .unwrap();
    assert!(!cli_bad.status.success());
    flip_bit_on_disk(&img, ind_off, 0);

    // 2. Corrupt directory block (`ODIR`) -> pinpoints DirectoryBlockChecksum
    let dir_off = sub_dir_blk * BLOCK_SIZE as u64 + 4094;
    flip_bit_on_disk(&img, dir_off, 1);
    {
        let dm = DiskManager::open_read_only(&img).unwrap();
        let rep = dm.scrub().unwrap();
        assert!(!rep.is_clean);
        assert!(rep.issues.iter().any(|iss| {
            iss.kind == ScrubIssueKind::DirectoryBlockChecksum
                && iss.inode_id == Some(sub_dir_ino)
                && iss.block_id == Some(sub_dir_blk)
        }), "missing DirectoryBlockChecksum issue: {:?}", rep.issues);
    }
    flip_bit_on_disk(&img, dir_off, 1);

    // 3. Corrupt xattr block (`OXAT`) -> pinpoints XattrBlockChecksum
    let xb_off = xattr_blk * BLOCK_SIZE as u64 + 20;
    flip_bit_on_disk(&img, xb_off, 3);
    {
        let dm = DiskManager::open_read_only(&img).unwrap();
        let rep = dm.scrub().unwrap();
        assert!(!rep.is_clean);
        assert!(rep.issues.iter().any(|iss| {
            iss.kind == ScrubIssueKind::XattrBlockChecksum
                && iss.inode_id == Some(xattr_ino)
                && iss.block_id == Some(xattr_blk)
        }), "missing XattrBlockChecksum issue: {:?}", rep.issues);
    }
    flip_bit_on_disk(&img, xb_off, 3);

    // 4. Corrupt KV MANIFEST payload block -> pinpoints KvManifestCorrupt
    let man_phys = {
        let dm = DiskManager::open_read_only(&img).unwrap();
        dm.read_inode(manifest_ino).unwrap().blocks[0]
    };
    let man_off = man_phys * BLOCK_SIZE as u64 + 12;
    flip_bit_on_disk(&img, man_off, 4);
    {
        let dm = DiskManager::open_read_only(&img).unwrap();
        let rep = dm.scrub().unwrap();
        assert!(!rep.is_clean);
        assert!(rep.issues.iter().any(|iss| {
            iss.kind == ScrubIssueKind::KvManifestCorrupt && iss.inode_id == Some(manifest_ino)
        }), "missing KvManifestCorrupt issue: {:?}", rep.issues);
    }
    flip_bit_on_disk(&img, man_off, 4);

    // 5. Corrupt KV SST data block -> pinpoints KvSstCorrupt
    let sst_phys = {
        let dm = DiskManager::open_read_only(&img).unwrap();
        dm.read_inode(sst_ino).unwrap().blocks[0]
    };
    let sst_off = sst_phys * BLOCK_SIZE as u64 + 32;
    flip_bit_on_disk(&img, sst_off, 0);
    {
        let dm = DiskManager::open_read_only(&img).unwrap();
        let rep = dm.scrub().unwrap();
        assert!(!rep.is_clean);
        assert!(rep.issues.iter().any(|iss| {
            iss.kind == ScrubIssueKind::KvSstCorrupt && iss.inode_id == Some(sst_ino)
        }), "missing KvSstCorrupt issue: {:?}", rep.issues);
    }
    flip_bit_on_disk(&img, sst_off, 0);

    // Everything restored -> clean again.
    let dm = DiskManager::open_read_only(&img).unwrap();
    assert!(dm.scrub().unwrap().is_clean);
}

#[test]
fn test_legacy_unflagged_512_slot_backward_compatibility() {
    let dir = tempdir().unwrap();
    let img = dir.path().join("legacy_512.img");

    let root_blk = {
        let dm = DiskManager::open(&img, 6 * MB).unwrap();
        let root = dm.superblock().root_inode;
        let blk0 = dm.read_inode(root).unwrap().blocks[0];
        dm.flush().unwrap();
        blk0
    };

    // Simulate a pre-D5a image: zero out Block 0 `[128..192)` FeatureFlagsHeader and clear the
    // `ODIR` trailer on the root directory block `[4088..4096)`.
    {
        let f = OpenOptions::new().read(true).write(true).open(&img).unwrap();
        f.write_all_at(&[0u8; FEATURE_FLAGS_LEN], FEATURE_FLAGS_OFFSET as u64)
            .unwrap();
        f.write_all_at(&[0u8; BLOCK_SIZE], root_blk * BLOCK_SIZE as u64)
            .unwrap();
        f.sync_all().unwrap();
    }

    // Reopen -> legacy 512-slot / 4096B dir mode active, 0 disk CRC errors, full RW + scrub!
    {
        let dm = DiskManager::open(&img, 0).unwrap();
        assert!(!dm.feature_flags().has_metadata_crc());
        let root = dm.superblock().root_inode;
        let fid = dm.create_file(root, "legacy_double.bin").unwrap();

        // Logical block 522 is slot 0 of DIB in legacy 512-ptr mode (would be slot 1 in 511-ptr mode).
        dm.write_data(
            fid,
            522 * BLOCK_SIZE as u64,
            &[0x7Eu8; BLOCK_SIZE],
            CompressionMode::Never,
        )
        .unwrap();
        let mut read_back = vec![0u8; BLOCK_SIZE];
        dm.read_at(fid, 522 * BLOCK_SIZE as u64, &mut read_back).unwrap();
        assert!(read_back.iter().all(|&b| b == 0x7E));

        let scrub = dm.scrub().unwrap();
        assert!(scrub.is_clean);
        assert!(!scrub.metadata_crc_enabled);
        dm.truncate(fid, 521 * BLOCK_SIZE as u64).unwrap();
        assert!(dm.verify_integrity().unwrap().is_clean);
    }
}

#[test]
fn test_backlog_12_oob_pointer_delete_and_overwrite_no_oob_wal_op() {
    let dir = tempdir().unwrap();
    let img = dir.path().join("backlog_12_oob.img");

    let (std_id, seek_id, valid_std_blk, valid_seek_blk, sb) = {
        let dm = DiskManager::open_journaled(&img, 4 * MB).unwrap();
        let root = dm.superblock().root_inode;
        let s1 = dm
            .create_file_with_data(root, "oob_std.bin", &[0x11u8; 4096], CompressionMode::Never)
            .unwrap();
        let s2 = dm
            .create_file_with_data(root, "oob_seek.bin", &[0x22u8; 4096], CompressionMode::Never)
            .unwrap();
        dm.flush().unwrap();
        let i1 = dm.read_inode(s1).unwrap();
        let i2 = dm.read_inode(s2).unwrap();
        (s1, s2, i1.blocks[0], i2.blocks[0], dm.superblock())
    };

    // Inject valid bitmap-allocated blocks + out-of-bounds trailing pointers (`sb.block_count + 500`)
    // directly into the inode slots with valid v2 CRC32C.
    let oob_blk = sb.block_count + 500;
    {
        let dm = DiskManager::open_read_only(&img).unwrap();
        let mut std_inode = dm.read_inode(std_id).unwrap();
        let mut seek_inode = dm.read_inode(seek_id).unwrap();
        drop(dm);

        std_inode.blocks[0] = valid_std_blk;
        std_inode.blocks[1] = oob_blk;
        std_inode.size = 2 * BLOCK_SIZE as u64;

        seek_inode.flags |= INODE_FLAG_SEEKABLE_64K;
        seek_inode.blocks[0] =
            ChunkEntry::new(valid_seek_blk as u32, 1, ChunkEntry::FLAG_RAW, 4096).0;
        seek_inode.blocks[1] = ChunkEntry::new(oob_blk as u32, 2, ChunkEntry::FLAG_RAW, 8192).0;
        seek_inode.size = 2 * 65_536;

        let f = OpenOptions::new().read(true).write(true).open(&img).unwrap();
        let table_off = sb.inode_table_block * BLOCK_SIZE as u64;
        for (id, ino) in [(std_id, &std_inode), (seek_id, &seek_inode)] {
            let raw = encode_v2(ino);
            f.write_all_at(&raw, table_off + id * INODE_SLOT_SIZE as u64)
                .unwrap();
        }
        f.sync_all().unwrap();
    }

    // Reopen: fsck detects the OOB pointers in missing_blocks, while delete + overwrite succeed
    // cleanly without emitting out-of-bounds SetDataBitmap WAL ops!
    {
        let dm = DiskManager::open_journaled(&img, 0).unwrap();
        let fsck = dm.verify_integrity().unwrap();
        assert!(!fsck.is_clean);
        assert!(fsck.missing_blocks.contains(&oob_blk));
        assert!(fsck.missing_blocks.contains(&(oob_blk + 1)));

        let root = dm.superblock().root_inode;
        dm.delete_file(root, "oob_std.bin").unwrap();
        dm.write_data_truncated(seek_id, b"clean-replacement", CompressionMode::Never)
            .unwrap();
        assert_eq!(dm.read_data(seek_id).unwrap(), b"clean-replacement");
        dm.flush().unwrap();

        assert!(dm.scrub().unwrap().is_clean);
    }
}

#[test]
fn test_journal_recovery_batch_defrag_and_resize_with_metadata_crc() {
    let dir = tempdir().unwrap();
    let img = dir.path().join("ops_metadata_crc.img");

    // 1. WriteBatch + Defrag (Safe & InPlace COW) + AtomicRelayout Grow past 128 MiB -> clean scrub
    {
        let dm = DiskManager::open_file_io_journaled(&img, 8 * MB).unwrap();
        dm.set_durability_mode(DurabilityMode::Strict);
        let root = dm.superblock().root_inode;
        let sub = dm.create_directory(root, "batch_dir").unwrap();

        let mut wb = dm.begin_write_batch();
        for i in 0..24u32 {
            wb.create_file_with_data(
                sub,
                format!("f_{i:02}.bin"),
                vec![(i as u8).wrapping_add(1); 8192],
                CompressionMode::Never,
            );
        }
        wb.delete(sub, "f_02.bin");
        wb.rename(sub, "f_03.bin", root, "promoted.bin");
        wb.commit().unwrap();

        dm.defragment(img.to_str().unwrap(), DefragMode::InPlace, None)
            .unwrap();
        assert!(dm.scrub().unwrap().is_clean);

        let safe_out = dir.path().join("safe_defrag.img");
        dm.defragment(
            img.to_str().unwrap(),
            DefragMode::Safe,
            Some(safe_out.to_str().unwrap()),
        )
        .unwrap();
        assert!(dm.scrub().unwrap().is_clean);

        let rstats = dm.resize(140 * MB).unwrap();
        assert_eq!(rstats.method, ResizeMethod::AtomicRelayout);
        assert!(dm.scrub().unwrap().is_clean);
    }

    // 2. Journal crash-recovery test with METADATA_CRC enabled (simulates uncommitted crash by
    // writing an unapplied committed frame to the WAL ring without checkpointing).
    let crash_img = dir.path().join("crash_crc.img");
    let (sb, epoch, new_blk) = {
        let dm = DiskManager::open_journaled(&crash_img, 4 * MB).unwrap();
        dm.flush().unwrap();
        let sb = dm.superblock();
        let ep = dm.master_epoch();
        drop(dm);
        (sb, ep, sb.data_block_start + 5)
    };
    {
        let mut ind_blk = [0u8; BLOCK_SIZE];
        ind_blk[0..8].copy_from_slice(&(new_blk + 1).to_le_bytes());
        oifs::inode::seal_indirect_block(&mut ind_blk);
        // Write uncheckpointed WAL transaction allocating new_blk cleanly
        let f = OpenOptions::new().read(true).write(true).open(&crash_img).unwrap();
        let j_off = sb.journal_header_block() * BLOCK_SIZE as u64;
        let j_len = oifs::journal::JOURNAL_RESERVED_BLOCKS as usize * BLOCK_SIZE;
        let mut j_area = vec![0u8; j_len];
        f.read_exact_at(&mut j_area, j_off).unwrap();
        let cur_state = {
            let ring = JournalRing::open(&mut j_area, BLOCK_SIZE as u64).unwrap();
            ring.state()
        };
        let ops = vec![
            MetadataOp::SetDataBitmap {
                block_id: new_blk,
                allocated: true,
            },
            MetadataOp::WriteBlockSlice {
                block_id: new_blk,
                offset: 0,
                data: ind_blk.to_vec(),
            },
        ];
        let frame = encode_frame_with_epoch(cur_state.tx_seq + 1, epoch, &ops);
        let pos = BLOCK_SIZE + cur_state.head as usize;
        j_area[pos..pos + frame.len()].copy_from_slice(&frame);
        let new_state = JournalState {
            head: cur_state.head + frame.len() as u64,
            tail: cur_state.tail,
            tx_seq: cur_state.tx_seq + 1,
            cleanly_unmounted: false,
        };
        j_area[..JOURNAL_HEADER_LEN].copy_from_slice(&new_state.encode());
        f.write_all_at(&j_area, j_off).unwrap();
        f.sync_all().unwrap();
    }
    {
        // Mount replays the committed WAL transaction and maintains valid CRC state.
        let dm = DiskManager::open_journaled(&crash_img, 0).unwrap();
        assert!(dm.feature_flags().has_metadata_crc());
        let mut ptr_back = [0u8; BLOCK_SIZE];
        {
            let f = OpenOptions::new().read(true).open(&crash_img).unwrap();
            f.read_exact_at(&mut ptr_back, new_blk * BLOCK_SIZE as u64)
                .unwrap();
        }
        assert!(oifs::inode::verify_indirect_block(&ptr_back));
        // Free the orphan synthetic block cleanly by truncating/cleaning or confirming root dir CRC.
        assert_eq!(dm.list_dir(dm.superblock().root_inode).unwrap().len(), 0);
    }
}
