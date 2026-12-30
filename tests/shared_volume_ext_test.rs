//! Integration tests for `SharedVolume` extensions:
//! - POSIX extended attributes (`xattr`) across plain, encrypted (`XAES-256-GCM`), CAS, RO,
//!   CoW payload writes, delete/rename block reclamation, and `SharedFileReader` zero-lock reads.
//! - Sparse `SEEK_DATA` / `SEEK_HOLE` across Direct/Single/Double Indirect tiers, seekable 64K
//!   files, compressed/encrypted non-seekable files, and `SharedFileReader`.
//! - Explicit multi-op `SharedWriteBatch` across plain/encrypted, `LocalFast`/`NetworkStrict`,
//!   SIMD filters, compression, atomicity on error, read-only/empty handling, WAL chunking
//!   (`wal_transactions >= 2`), and multi-threaded concurrent batches + readers.

use std::io;
use std::sync::Arc;
use std::thread;

use oifs::disk::{CompressionMode, DiskManager, DiskManagerError};
use oifs::encryption::EncryptionCipher;
use oifs::filters::FilterConfig;
use oifs::shared_lock::{OpenWriteBehavior, SharedCoherenceMode, SharedDiskOptions};
use oifs::shared_volume::SharedVolume;
use oifs::xattr::{XATTR_CREATE, XATTR_REPLACE};
use oifs::{BLOCK_SIZE, BatchOp};
use tempfile::tempdir;

const KB: u64 = 1024;
const MB: u64 = 1024 * 1024;
const PASSWORD: &str = "shared-ext-test-pass";

fn opts(mode: SharedCoherenceMode) -> SharedDiskOptions {
    SharedDiskOptions {
        coherence: mode,
        open_write_behavior: OpenWriteBehavior::FailFastBusy,
        ..SharedDiskOptions::default()
    }
}

fn open_shared(path: &std::path::Path, encrypted: bool, mode: SharedCoherenceMode) -> SharedVolume {
    if encrypted {
        SharedVolume::open_with_password(path, PASSWORD, opts(mode)).unwrap()
    } else {
        SharedVolume::open(path, opts(mode)).unwrap()
    }
}

fn create_shared(
    path: &std::path::Path,
    size: u64,
    encrypted: bool,
    mode: SharedCoherenceMode,
) -> SharedVolume {
    if encrypted {
        SharedVolume::create_with_password(
            path,
            size,
            PASSWORD,
            EncryptionCipher::Aes256Gcm,
            opts(mode),
        )
        .unwrap()
    } else {
        SharedVolume::create(path, size, opts(mode)).unwrap()
    }
}

fn open_dm(path: &std::path::Path, encrypted: bool) -> DiskManager {
    if encrypted {
        DiskManager::open_with_password(path, 0, Some(PASSWORD)).unwrap()
    } else {
        DiskManager::open(path, 0).unwrap()
    }
}

// ---------------------------------------------------------------------------
// 1. POSIX xattr on SharedVolume & SharedFileReader
// ---------------------------------------------------------------------------

#[test]
fn test_shared_xattr_plain_and_encrypted_modes() {
    let dir = tempdir().unwrap();

    for (label, encrypted, mode) in [
        ("plain_local", false, SharedCoherenceMode::LocalFast),
        ("plain_net", false, SharedCoherenceMode::NetworkStrict),
        ("enc_local", true, SharedCoherenceMode::LocalFast),
        ("enc_net", true, SharedCoherenceMode::NetworkStrict),
    ] {
        let img = dir.path().join(format!("xattr_{label}.img"));
        let vol = create_shared(&img, 16 * MB, encrypted, mode);
        let root_id = vol.superblock().root_inode;

        let dir_id = vol.mkdir("/meta").unwrap();
        let mut w = vol.create_write("/meta/data.bin").unwrap();
        let file_id = w.inode_id();
        w.write_all(b"initial payload").unwrap();
        let gen_after_write = w.commit().unwrap();

        // Empty xattrs initially
        assert_eq!(vol.list_xattrs("/meta/data.bin").unwrap(), Vec::<String>::new());
        assert_eq!(vol.get_xattr("/meta/data.bin", "user.missing").unwrap(), None);
        assert!(!vol.remove_xattr("/meta/data.bin", "user.missing").unwrap());

        // XATTR_REPLACE fails when absent
        let err = vol
            .set_xattr("/meta/data.bin", "user.k", b"v", XATTR_REPLACE)
            .unwrap_err();
        assert!(
            matches!(err, DiskManagerError::Io(ref e) if e.kind() == io::ErrorKind::NotFound),
            "{label}: expected NotFound, got {err:?}"
        );

        // Invalid names / flags rejected
        assert!(vol.set_xattr("/meta/data.bin", "", b"v", 0).is_err());
        assert!(vol.set_xattr("/meta/data.bin", "a\0b", b"v", 0).is_err());
        assert!(
            vol.set_xattr("/meta/data.bin", "user.bad", b"v", XATTR_CREATE | XATTR_REPLACE)
                .is_err()
        );

        // Create & read on both file and directories (root + subdir)
        vol.set_xattr("/meta/data.bin", "user.alpha", b"1", XATTR_CREATE)
            .unwrap();
        vol.set_xattr_inode(file_id, "user.beta", b"two", 0).unwrap();
        vol.set_xattr("/", "user.root_tag", b"root_val", 0).unwrap();
        vol.set_xattr_inode(dir_id, "user.dir_tag", b"dir_val", XATTR_CREATE)
            .unwrap();

        // XATTR_CREATE fails when already present
        let err = vol
            .set_xattr("/meta/data.bin", "user.alpha", b"dup", XATTR_CREATE)
            .unwrap_err();
        assert!(
            matches!(err, DiskManagerError::Io(ref e) if e.kind() == io::ErrorKind::AlreadyExists),
            "{label}: expected AlreadyExists, got {err:?}"
        );

        // XATTR_REPLACE succeeds when present
        vol.set_xattr("/meta/data.bin", "user.alpha", b"updated", XATTR_REPLACE)
            .unwrap();

        assert_eq!(
            vol.list_xattrs("/meta/data.bin").unwrap(),
            vec!["user.alpha".to_string(), "user.beta".to_string()]
        );
        assert_eq!(
            vol.get_xattr("/meta/data.bin", "user.alpha").unwrap().as_deref(),
            Some(b"updated".as_slice())
        );
        assert_eq!(
            vol.get_xattr_inode(file_id, "user.beta").unwrap().as_deref(),
            Some(b"two".as_slice())
        );
        assert_eq!(
            vol.get_xattr("/", "user.root_tag").unwrap().as_deref(),
            Some(b"root_val".as_slice())
        );
        assert_eq!(
            vol.get_xattr("/meta", "user.dir_tag").unwrap().as_deref(),
            Some(b"dir_val".as_slice())
        );

        // SharedFileReader reads xattrs with zero extra locks
        let reader = vol.open_read("/meta/data.bin").unwrap();
        assert_eq!(
            reader.list_xattrs().unwrap(),
            vec!["user.alpha".to_string(), "user.beta".to_string()]
        );
        assert_eq!(
            reader.get_xattr("user.alpha").unwrap().as_deref(),
            Some(b"updated".as_slice())
        );
        drop(reader);

        // CAS: set_xattr_if_unchanged & set_xattr_inode_if_unchanged
        let (_, inode_now) = vol.stat("/meta/data.bin").unwrap();
        assert!(inode_now.generation > gen_after_write);
        let stale_gen = inode_now.generation - 1;
        let err = vol
            .set_xattr_if_unchanged("/meta/data.bin", "user.cas", b"nope", 0, stale_gen)
            .unwrap_err();
        assert!(
            matches!(
                err,
                DiskManagerError::GenerationConflict { inode_id, expected, found }
                if inode_id == file_id && expected == stale_gen && found == inode_now.generation
            ),
            "{label}: unexpected CAS error: {err:?}"
        );
        assert_eq!(vol.get_xattr("/meta/data.bin", "user.cas").unwrap(), None);

        let cas_gen = vol
            .set_xattr_if_unchanged("/meta/data.bin", "user.cas", b"ok", 0, inode_now.generation)
            .unwrap();
        assert!(cas_gen > inode_now.generation);
        let cas_gen2 = vol
            .set_xattr_inode_if_unchanged(file_id, "user.cas", b"ok2", XATTR_REPLACE, cas_gen)
            .unwrap();
        assert!(cas_gen2 > cas_gen);
        assert_eq!(
            vol.get_xattr("/meta/data.bin", "user.cas").unwrap().as_deref(),
            Some(b"ok2".as_slice())
        );

        // Xattrs survive both single-phase (< 64 KiB) and 2-phase CoW (> 64 KiB) payload writes
        let mut w_small = vol.open_write("/meta/data.bin").unwrap();
        w_small.write_all(&vec![0x55; 12 * 1024]).unwrap();
        w_small.commit().unwrap();
        assert_eq!(
            vol.get_xattr("/meta/data.bin", "user.cas").unwrap().as_deref(),
            Some(b"ok2".as_slice())
        );

        let mut w_large = vol.open_write("/meta/data.bin").unwrap();
        w_large.write_all(&vec![0xAA; 128 * 1024]).unwrap();
        w_large.commit().unwrap();
        assert_eq!(
            vol.list_xattrs("/meta/data.bin").unwrap(),
            vec!["user.alpha".to_string(), "user.beta".to_string(), "user.cas".to_string()]
        );
        assert_eq!(
            vol.get_xattr("/meta/data.bin", "user.alpha").unwrap().as_deref(),
            Some(b"updated".as_slice())
        );

        // Read-only SharedVolume rejects mutations but allows reads
        let ro = if encrypted {
            SharedVolume::open_read_only_with_password(&img, PASSWORD, opts(mode)).unwrap()
        } else {
            SharedVolume::open_read_only(&img, opts(mode)).unwrap()
        };
        assert_eq!(
            ro.get_xattr("/meta/data.bin", "user.alpha").unwrap().as_deref(),
            Some(b"updated".as_slice())
        );
        assert_eq!(
            ro.list_xattrs("/meta/data.bin").unwrap(),
            vec!["user.alpha".to_string(), "user.beta".to_string(), "user.cas".to_string()]
        );
        assert!(matches!(
            ro.set_xattr("/meta/data.bin", "user.ro", b"x", 0),
            Err(DiskManagerError::ReadOnly)
        ));
        assert!(matches!(
            ro.remove_xattr("/meta/data.bin", "user.alpha"),
            Err(DiskManagerError::ReadOnly)
        ));
        drop(ro);

        // Removing all xattrs frees the xattr block cleanly
        let mut victim_w = vol.create_write("/meta/victim.bin").unwrap();
        victim_w.write_all(b"victim").unwrap();
        victim_w.commit().unwrap();
        vol.set_xattr("/meta/victim.bin", "user.tmp", b"1", 0).unwrap();
        assert!(vol.remove_xattr("/meta/victim.bin", "user.tmp").unwrap());
        assert_eq!(vol.stat("/meta/victim.bin").unwrap().1.xattr_block, 0);
        assert_eq!(vol.list_xattrs("/meta/victim.bin").unwrap(), Vec::<String>::new());

        // Deleting a file with xattrs and overwriting via rename reclaim xattr_block with zero leaks
        let mut del_w = vol.create_write("/meta/del_me.bin").unwrap();
        del_w.write_all(b"delete me").unwrap();
        del_w.commit().unwrap();
        vol.set_xattr("/meta/del_me.bin", "user.d", b"bye", 0).unwrap();
        vol.remove("/meta/del_me.bin").unwrap();

        let mut ov_dst = vol.create_write("/meta/dst.bin").unwrap();
        ov_dst.write_all(b"old dst").unwrap();
        ov_dst.commit().unwrap();
        vol.set_xattr("/meta/dst.bin", "user.old", b"old", 0).unwrap();
        let mut ov_src = vol.create_write("/meta/src.bin").unwrap();
        ov_src.write_all(b"new src").unwrap();
        ov_src.commit().unwrap();
        vol.set_xattr("/meta/src.bin", "user.new", b"new", 0).unwrap();
        vol.rename("/meta/src.bin", "/meta/dst.bin").unwrap();
        assert_eq!(
            vol.get_xattr("/meta/dst.bin", "user.new").unwrap().as_deref(),
            Some(b"new".as_slice())
        );
        assert_eq!(vol.get_xattr("/meta/dst.bin", "user.old").unwrap(), None);

        assert_eq!(vol.reclaim_orphan_blocks().unwrap(), 0, "{label}: leaked orphan blocks");
        drop(vol);

        // Interoperability & integrity check via DiskManager
        let dm = open_dm(&img, encrypted);
        assert_eq!(
            dm.get_xattr(file_id, "user.alpha").unwrap().as_deref(),
            Some(b"updated".as_slice())
        );
        assert_eq!(
            dm.list_xattrs(file_id).unwrap(),
            vec!["user.alpha".to_string(), "user.beta".to_string(), "user.cas".to_string()]
        );
        assert_eq!(
            dm.get_xattr(root_id, "user.root_tag").unwrap().as_deref(),
            Some(b"root_val".as_slice())
        );
        let report = dm.verify_integrity().unwrap();
        assert!(report.is_clean, "{label}: verify_integrity failed: {report:?}");
    }
}

#[test]
fn test_shared_xattr_encrypted_oxae_cross_inode_rejected() {
    let dir = tempdir().unwrap();
    let img = dir.path().join("xattr_oxae_sec.img");
    let vol = create_shared(&img, 8 * MB, true, SharedCoherenceMode::LocalFast);

    let mut w1 = vol.create_write("/a.bin").unwrap();
    let id_a = w1.inode_id();
    w1.write_all(b"aaa").unwrap();
    w1.commit().unwrap();

    let mut w2 = vol.create_write("/b.bin").unwrap();
    let id_b = w2.inode_id();
    w2.write_all(b"bbb").unwrap();
    w2.commit().unwrap();

    vol.set_xattr_inode(id_a, "user.secret", b"topsecret", 0).unwrap();
    vol.set_xattr_inode(id_b, "user.other", b"other", 0).unwrap();
    let blk_a = vol.stat("/a.bin").unwrap().1.xattr_block;
    let blk_b = vol.stat("/b.bin").unwrap().1.xattr_block;
    drop(vol);

    // Transplant A's encrypted OXAE block onto B's block slot -> AAD bound to inode_id must reject.
    {
        use std::io::{Read, Seek, SeekFrom, Write};
        let mut f = std::fs::OpenOptions::new().read(true).write(true).open(&img).unwrap();
        let mut buf_a = [0u8; BLOCK_SIZE];
        f.seek(SeekFrom::Start(blk_a * BLOCK_SIZE as u64)).unwrap();
        f.read_exact(&mut buf_a).unwrap();
        f.seek(SeekFrom::Start(blk_b * BLOCK_SIZE as u64)).unwrap();
        f.write_all(&buf_a).unwrap();
        f.sync_all().unwrap();
    }

    let vol2 = open_shared(&img, true, SharedCoherenceMode::LocalFast);
    assert!(matches!(
        vol2.get_xattr_inode(id_b, "user.secret"),
        Err(DiskManagerError::DecryptionFailed)
    ));
    assert_eq!(
        vol2.get_xattr_inode(id_a, "user.secret").unwrap().as_deref(),
        Some(b"topsecret".as_slice())
    );
}

// ---------------------------------------------------------------------------
// 2. Sparse SEEK_DATA / SEEK_HOLE on SharedVolume & SharedFileReader
// ---------------------------------------------------------------------------

#[test]
fn test_shared_seek_data_and_hole_matches_disk_manager() {
    let dir = tempdir().unwrap();

    for encrypted in [false, true] {
        let label = if encrypted { "enc" } else { "plain" };
        let img = dir.path().join(format!("seek_{label}.img"));

        let dm = if encrypted {
            DiskManager::create_encrypted_with_cipher(
                &img,
                16 * MB,
                PASSWORD,
                true,
                oifs::storage::StorageMode::FileIo,
                EncryptionCipher::Aes256Gcm,
            )
            .unwrap()
        } else {
            DiskManager::open_file_io_journaled(&img, 16 * MB).unwrap()
        };
        let root = dm.superblock().root_inode;

        // Empty file
        let empty_id = dm.create_file(root, "empty.bin").unwrap();

        // Seekable 64K file (works for both plain and encrypted)
        let seek_id = dm.create_file(root, "seek64k.bin").unwrap();
        dm.write_data(
            seek_id,
            0,
            &vec![0x11; 64 * KB as usize],
            CompressionMode::Seekable {
                chunk_size: (64 * KB) as u32,
                level: 1,
            },
        )
        .unwrap();
        dm.write_data(
            seek_id,
            256 * KB,
            &vec![0x22; 64 * KB as usize],
            CompressionMode::Seekable {
                chunk_size: (64 * KB) as u32,
                level: 1,
            },
        )
        .unwrap();
        dm.truncate(seek_id, 512 * KB).unwrap();

        // Whole-file compressed/encrypted non-seekable file
        let comp_id = dm
            .create_file_with_data(root, "comp.bin", &vec![b'Z'; 32 * KB as usize], CompressionMode::Always)
            .unwrap();

        // Raw multi-tier sparse file (plain only, since encrypted images forbid unencrypted files)
        let raw_id_opt = if !encrypted {
            let raw_id = dm.create_file(root, "sparse_raw.bin").unwrap();
            let b0 = 0u64;
            let b1 = 16 * KB;
            let b2 = 64 * KB;
            let b3 = 2 * MB + 128 * KB;
            let eof = 2 * MB + 512 * KB;
            dm.write_data(raw_id, b0, &vec![0x11; BLOCK_SIZE], CompressionMode::Never)
                .unwrap();
            dm.write_data(raw_id, b1, &vec![0x22; BLOCK_SIZE], CompressionMode::Never)
                .unwrap();
            dm.write_data(raw_id, b2, &vec![0x33; BLOCK_SIZE], CompressionMode::Never)
                .unwrap();
            dm.write_data(raw_id, b3, &vec![0x44; BLOCK_SIZE], CompressionMode::Never)
                .unwrap();
            dm.truncate(raw_id, eof).unwrap();
            Some(raw_id)
        } else {
            None
        };

        dm.flush().unwrap();

        let seek_offsets = [0, 123, 64 * KB, 128 * KB, 256 * KB, 256 * KB + 99, 320 * KB, 512 * KB];
        let expected_seek64k: Vec<(u64, Option<u64>, Option<u64>)> = seek_offsets
            .iter()
            .map(|&off| (off, dm.seek_data(seek_id, off).unwrap(), dm.seek_hole(seek_id, off).unwrap()))
            .collect();

        type SeekExpectations = Vec<(u64, Option<u64>, Option<u64>)>;
        let expected_raw: Option<SeekExpectations> = raw_id_opt.map(|raw_id| {
            let raw_offsets = [
                0,
                123,
                4096,
                5000,
                16 * KB,
                16 * KB + 4096,
                64 * KB,
                64 * KB + 777,
                64 * KB + 4096,
                2 * MB + 128 * KB,
                2 * MB + 128 * KB + 500,
                2 * MB + 128 * KB + 4096,
                2 * MB + 512 * KB,
            ];
            raw_offsets
                .iter()
                .map(|&off| (off, dm.seek_data(raw_id, off).unwrap(), dm.seek_hole(raw_id, off).unwrap()))
                .collect()
        });

        drop(dm);

        let vol = open_shared(&img, encrypted, SharedCoherenceMode::LocalFast);

        // Empty file & directory error
        assert_eq!(vol.seek_data("/empty.bin", 0).unwrap(), None);
        assert_eq!(vol.seek_hole("/empty.bin", 0).unwrap(), None);
        assert_eq!(vol.seek_data_inode(empty_id, 10).unwrap(), None);
        assert!(vol.seek_data("/", 0).is_err());
        assert!(vol.seek_hole("/", 0).is_err());

        // Compare seekable 64K across offsets against DiskManager
        let seek_reader = vol.open_read("/seek64k.bin").unwrap();
        for (off, exp_d, exp_h) in expected_seek64k {
            assert_eq!(vol.seek_data("/seek64k.bin", off).unwrap(), exp_d, "{label} seek64k data @{off}");
            assert_eq!(vol.seek_hole("/seek64k.bin", off).unwrap(), exp_h, "{label} seek64k hole @{off}");
            assert_eq!(seek_reader.seek_data(off).unwrap(), exp_d, "{label} reader seek64k data @{off}");
            assert_eq!(seek_reader.seek_hole(off).unwrap(), exp_h, "{label} reader seek64k hole @{off}");
        }

        // Whole-file compressed/encrypted non-seekable
        assert_eq!(vol.seek_data("/comp.bin", 1234).unwrap(), Some(1234));
        assert_eq!(vol.seek_hole("/comp.bin", 1234).unwrap(), Some(32 * KB));
        let comp_reader = vol.open_read("/comp.bin").unwrap();
        assert_eq!(comp_reader.seek_data(0).unwrap(), Some(0));
        assert_eq!(comp_reader.seek_hole(0).unwrap(), Some(32 * KB));
        assert_eq!(vol.seek_data_inode(comp_id, 32 * KB).unwrap(), None);

        // Multi-tier raw sparse file parity with DiskManager
        if let Some(raw_expected) = expected_raw {
            let raw_reader = vol.open_read("/sparse_raw.bin").unwrap();
            for (off, exp_d, exp_h) in raw_expected {
                assert_eq!(vol.seek_data("/sparse_raw.bin", off).unwrap(), exp_d, "raw data @{off}");
                assert_eq!(vol.seek_hole("/sparse_raw.bin", off).unwrap(), exp_h, "raw hole @{off}");
                assert_eq!(raw_reader.seek_data(off).unwrap(), exp_d, "reader raw data @{off}");
                assert_eq!(raw_reader.seek_hole(off).unwrap(), exp_h, "reader raw hole @{off}");
            }
        }
    }
}

// ---------------------------------------------------------------------------
// 3. Explicit multi-op SharedWriteBatch
// ---------------------------------------------------------------------------

#[test]
fn test_shared_write_batch_mixed_ops_plain_and_encrypted() {
    let dir = tempdir().unwrap();

    for (label, encrypted, mode) in [
        ("plain_local", false, SharedCoherenceMode::LocalFast),
        ("plain_net", false, SharedCoherenceMode::NetworkStrict),
        ("enc_local", true, SharedCoherenceMode::LocalFast),
        ("enc_net", true, SharedCoherenceMode::NetworkStrict),
    ] {
        let img = dir.path().join(format!("batch_{label}.img"));
        let vol = create_shared(&img, 16 * MB, encrypted, mode);
        let root = vol.superblock().root_inode;

        // Pre-existing files for delete, rename, and overwrite
        let mut old_w = vol.create_write("/old.txt").unwrap();
        old_w.write_all(b"old content").unwrap();
        old_w.commit().unwrap();
        let mut del_w = vol.create_write("/remove_me.txt").unwrap();
        del_w.write_all(b"gone").unwrap();
        del_w.commit().unwrap();
        vol.set_xattr("/remove_me.txt", "user.tag", b"del", 0).unwrap();
        let mut dst_w = vol.create_write("/overwrite_dst.txt").unwrap();
        dst_w.write_all(b"will be overwritten").unwrap();
        dst_w.commit().unwrap();
        vol.set_xattr("/overwrite_dst.txt", "user.ov", b"old", 0).unwrap();

        let sub_id = vol.mkdir("/sub").unwrap();
        let filtered_data: Vec<u8> = (0..1024u32).flat_map(|i| i.to_le_bytes()).collect();
        let comp_data = vec![b'C'; 24 * 1024];
        let large_plain = vec![b'L'; 80 * 1024]; // exercises indirect blocks inside batch

        let mut batch = vol.begin_write_batch();
        assert!(batch.is_empty());
        batch
            .mkdir(root, "newdir")
            .create_file_with_data(sub_id, "plain.txt", b"hello batch".to_vec(), CompressionMode::Never)
            .create_file_with_data(sub_id, "comp.bin", comp_data.clone(), CompressionMode::Always)
            .create_file_with_data_with_filters(
                sub_id,
                "filtered.bin",
                filtered_data.clone(),
                CompressionMode::Always,
                FilterConfig {
                    delta: true,
                    shuffle: true,
                    bitshuffle: false,
                    typesize: 4,
                },
            )
            .create_file_with_data(sub_id, "large.bin", large_plain.clone(), CompressionMode::Never)
            .create_file_with_data(root, "ephemeral.txt", b"temp".to_vec(), CompressionMode::Never)
            .delete(root, "ephemeral.txt")
            .delete(root, "remove_me.txt")
            .rename(root, "old.txt", root, "overwrite_dst.txt")
            .push(BatchOp::Mkdir {
                parent_inode_id: sub_id,
                name: "nested".to_string(),
            });
        assert_eq!(batch.len(), 10);

        let res = batch.commit().unwrap();
        assert_eq!(res.ops_executed, 10);
        assert_eq!(res.created_inodes.len(), 7);
        assert_eq!(res.wal_transactions, 1, "{label}: expected single coalesced WAL tx");

        assert_eq!(vol.open_read("/sub/plain.txt").unwrap().read_all().unwrap(), b"hello batch");
        assert_eq!(vol.open_read("/sub/comp.bin").unwrap().read_all().unwrap(), comp_data);
        assert_eq!(vol.open_read("/sub/filtered.bin").unwrap().read_all().unwrap(), filtered_data);
        assert_eq!(vol.open_read("/sub/large.bin").unwrap().read_all().unwrap(), large_plain);
        assert_eq!(vol.open_read("/overwrite_dst.txt").unwrap().read_all().unwrap(), b"old content");
        assert!(vol.lookup("/old.txt").is_err());
        assert!(vol.lookup("/remove_me.txt").is_err());
        assert!(vol.lookup("/ephemeral.txt").is_err());
        assert!(vol.lookup("/newdir").is_ok());
        assert!(vol.lookup("/sub/nested").is_ok());

        // Empty batch is a no-op; read-only rejects
        let empty_res = vol.begin_write_batch().commit().unwrap();
        assert_eq!(empty_res.ops_executed, 0);
        assert_eq!(empty_res.wal_transactions, 0);
        assert!(empty_res.created_inodes.is_empty());

        let ro = if encrypted {
            SharedVolume::open_read_only_with_password(&img, PASSWORD, opts(mode)).unwrap()
        } else {
            SharedVolume::open_read_only(&img, opts(mode)).unwrap()
        };
        let mut ro_batch = ro.begin_write_batch();
        ro_batch.mkdir(root, "nope");
        assert!(matches!(ro_batch.commit(), Err(DiskManagerError::ReadOnly)));
        drop(ro);

        assert_eq!(vol.reclaim_orphan_blocks().unwrap(), 0, "{label}: leaked orphan blocks");
        drop(vol);

        let dm = open_dm(&img, encrypted);
        let report = dm.verify_integrity().unwrap();
        assert!(report.is_clean, "{label}: verify_integrity failed: {report:?}");
    }
}

#[test]
fn test_shared_write_batch_atomicity_on_errors() {
    let dir = tempdir().unwrap();
    let img = dir.path().join("batch_atomic.img");
    let vol = create_shared(&img, 8 * MB, false, SharedCoherenceMode::LocalFast);
    let root = vol.superblock().root_inode;

    let d1 = vol.mkdir("/d1").unwrap();
    let d2 = vol.mkdir("/d2").unwrap();
    let mut keep = vol.create_write("/d1/keep.txt").unwrap();
    keep.write_all(b"keep").unwrap();
    keep.commit().unwrap();
    let mut existing = vol.create_write("/exists.txt").unwrap();
    existing.write_all(b"exists").unwrap();
    existing.commit().unwrap();

    // 1. Duplicate name
    let mut b = vol.begin_write_batch();
    b.create_file_with_data(root, "should_not_exist_1.txt", b"x".to_vec(), CompressionMode::Never)
        .create_file_with_data(root, "exists.txt", b"dup".to_vec(), CompressionMode::Never);
    assert!(b.commit().is_err());
    assert!(vol.lookup("/should_not_exist_1.txt").is_err());

    // 2. Missing delete target
    let mut b = vol.begin_write_batch();
    b.create_file_with_data(root, "should_not_exist_2.txt", b"x".to_vec(), CompressionMode::Never)
        .delete(root, "nonexistent.txt");
    assert!(b.commit().is_err());
    assert!(vol.lookup("/should_not_exist_2.txt").is_err());

    // 3. Delete non-empty directory
    let mut b = vol.begin_write_batch();
    b.create_file_with_data(root, "should_not_exist_3.txt", b"x".to_vec(), CompressionMode::Never)
        .delete(root, "d1");
    assert!(b.commit().is_err());
    assert!(vol.lookup("/should_not_exist_3.txt").is_err());
    assert!(vol.lookup("/d1/keep.txt").is_ok());

    // 4. Rename directory into itself / descendant cycle
    vol.mkdir("/d1/child").unwrap();
    let child_id = vol.lookup("/d1/child").unwrap();
    let mut b = vol.begin_write_batch();
    b.create_file_with_data(root, "should_not_exist_4.txt", b"x".to_vec(), CompressionMode::Never)
        .rename(root, "d1", child_id, "cycle");
    assert!(b.commit().is_err());
    assert!(vol.lookup("/should_not_exist_4.txt").is_err());
    assert!(vol.lookup("/d1").is_ok());

    // 5. Overwrite directory with file
    let mut b = vol.begin_write_batch();
    b.create_file_with_data(root, "should_not_exist_5.txt", b"x".to_vec(), CompressionMode::Never)
        .rename(root, "exists.txt", root, "d2");
    assert!(b.commit().is_err());
    assert!(vol.lookup("/should_not_exist_5.txt").is_err());
    assert_eq!(vol.lookup("/d2").unwrap(), d2);
    assert_eq!(d1, vol.lookup("/d1").unwrap());

    assert_eq!(vol.reclaim_orphan_blocks().unwrap(), 0);
    drop(vol);
    let dm = open_dm(&img, false);
    let report = dm.verify_integrity().unwrap();
    assert!(report.is_clean, "verify_integrity failed: {report:?}");
}

#[test]
fn test_shared_write_batch_large_wal_chunking() {
    let dir = tempdir().unwrap();
    let img = dir.path().join("batch_chunked.img");
    let vol = create_shared(&img, 16 * MB, false, SharedCoherenceMode::LocalFast);

    // Spread files across 32 directories so every dir stays well within direct blocks
    // while worst-case WAL size exceeds BATCH_WAL_BUDGET (96 KiB).
    let mut dir_ids = Vec::new();
    for d in 0..32 {
        dir_ids.push(vol.mkdir(&format!("/g{d}")).unwrap());
    }

    let mut batch = vol.begin_write_batch();
    for (d_idx, &did) in dir_ids.iter().enumerate() {
        for f_idx in 0..10 {
            batch.create_file_with_data(
                did,
                format!("f_{f_idx}.bin"),
                format!("payload-{d_idx}-{f_idx}").into_bytes(),
                CompressionMode::Never,
            );
        }
    }
    let res = batch.commit().unwrap();
    assert_eq!(res.ops_executed, 320);
    assert_eq!(res.created_inodes.len(), 320);
    assert!(
        res.wal_transactions >= 2,
        "expected >= 2 WAL transactions, got {}",
        res.wal_transactions
    );

    assert_eq!(
        vol.open_read("/g0/f_0.bin").unwrap().read_all().unwrap(),
        b"payload-0-0"
    );
    assert_eq!(
        vol.open_read("/g31/f_9.bin").unwrap().read_all().unwrap(),
        b"payload-31-9"
    );
    assert_eq!(vol.reclaim_orphan_blocks().unwrap(), 0);
    drop(vol);

    let dm = open_dm(&img, false);
    let report = dm.verify_integrity().unwrap();
    assert!(report.is_clean, "verify_integrity failed: {report:?}");
}

#[test]
fn test_shared_write_batch_concurrent_threads_and_readers() {
    let dir = tempdir().unwrap();
    let img = dir.path().join("batch_mt.img");
    let vol = create_shared(&img, 16 * MB, false, SharedCoherenceMode::LocalFast);

    let mut dirs = Vec::new();
    for t in 0..4 {
        dirs.push(vol.mkdir(&format!("/t{t}")).unwrap());
    }
    let mut seed_w = vol.create_write("/seed.txt").unwrap();
    seed_w.write_all(b"seed-data-constant").unwrap();
    seed_w.commit().unwrap();
    vol.set_xattr("/seed.txt", "user.k", b"seed-xattr", 0).unwrap();

    let vol_arc = Arc::new(vol);
    let mut handles = Vec::new();
    for (t, dir_id) in dirs.into_iter().enumerate() {
        let v = Arc::clone(&vol_arc);
        handles.push(thread::spawn(move || {
            let mut b = v.begin_write_batch();
            for i in 0..15 {
                b.create_file_with_data(
                    dir_id,
                    format!("item_{i}.txt"),
                    format!("t{t}-i{i}").into_bytes(),
                    CompressionMode::Never,
                );
            }
            let r = b.commit().unwrap();
            assert_eq!(r.ops_executed, 15);
            assert_eq!(r.created_inodes.len(), 15);
        }));
    }
    for _ in 0..2 {
        let v = Arc::clone(&vol_arc);
        handles.push(thread::spawn(move || {
            let reader = v.open_read("/seed.txt").unwrap();
            for _ in 0..50 {
                assert_eq!(reader.read_all().unwrap(), b"seed-data-constant");
                assert_eq!(
                    reader.get_xattr("user.k").unwrap().as_deref(),
                    Some(b"seed-xattr".as_slice())
                );
                assert_eq!(reader.seek_data(0).unwrap(), Some(0));
            }
        }));
    }
    for h in handles {
        h.join().unwrap();
    }

    for t in 0..4 {
        for i in 0..15 {
            assert_eq!(
                vol_arc
                    .open_read(&format!("/t{t}/item_{i}.txt"))
                    .unwrap()
                    .read_all()
                    .unwrap(),
                format!("t{t}-i{i}").into_bytes()
            );
        }
    }
    assert_eq!(vol_arc.reclaim_orphan_blocks().unwrap(), 0);
    drop(vol_arc);

    let dm = open_dm(&img, false);
    let report = dm.verify_integrity().unwrap();
    assert!(report.is_clean, "verify_integrity failed: {report:?}");
}

// ---------------------------------------------------------------------------
// 4. Seekable 64K partial random writes & multi-process stress
// ---------------------------------------------------------------------------

fn read_raw_chunk_entry(img_path: &std::path::Path, inode_id: u64, chunk_idx: usize) -> u64 {
    use std::io::{Read, Seek, SeekFrom};
    let dm = DiskManager::open(img_path, 0).unwrap();
    let sb = dm.superblock();
    drop(dm);

    let mut f = std::fs::File::open(img_path).unwrap();
    let inode_off = sb.inode_table_block * BLOCK_SIZE as u64 + inode_id * 256;
    let mut slot = [0u8; 256];
    f.seek(SeekFrom::Start(inode_off)).unwrap();
    f.read_exact(&mut slot).unwrap();
    let inode = oifs::inode_format::decode_for(&slot, sb.inode_record_version_for(inode_id)).unwrap();
    let path = oifs::inode::BlockPath::from_logical_with_ptrs(chunk_idx, oifs::inode::PTRS_PER_BLOCK_CRC)
        .unwrap();
    match path {
        oifs::inode::BlockPath::Direct(i) => inode.blocks[i],
        oifs::inode::BlockPath::Single(i) => {
            let mut blk = [0u8; BLOCK_SIZE];
            f.seek(SeekFrom::Start(inode.blocks[10] * BLOCK_SIZE as u64)).unwrap();
            f.read_exact(&mut blk).unwrap();
            u64::from_le_bytes(blk[i * 8..i * 8 + 8].try_into().unwrap())
        }
        _ => panic!("unexpected tier"),
    }
}

fn fill_incompressible_chunk(dst: &mut [u8], seed: u64) {
    let mut s = seed;
    for b in dst.iter_mut() {
        s ^= s << 13;
        s ^= s >> 7;
        s ^= s << 17;
        *b = (s & 0xFF) as u8;
    }
}

#[test]
fn test_shared_seekable_64k_partial_random_write_plain_and_encrypted() {
    use oifs::inode::{CHUNK_SIZE_64K, ChunkEntry, INODE_FLAG_SEEKABLE_64K};

    let dir = tempdir().unwrap();

    for (label, encrypted, mode) in [
        ("plain_local", false, SharedCoherenceMode::LocalFast),
        ("plain_net", false, SharedCoherenceMode::NetworkStrict),
        ("enc_local", true, SharedCoherenceMode::LocalFast),
        ("enc_net", true, SharedCoherenceMode::NetworkStrict),
    ] {
        let img = dir.path().join(format!("seek64k_rw_{label}.img"));
        let vol = create_shared(&img, 32 * MB, encrypted, mode);

        // Build a 2 MiB (32 chunks: Direct 0..10 + Single Indirect 10..32) Seekable 64K file
        // mixing compressible chunks and incompressible chunks (exercises FLAG_RAW 65536 / 65576).
        let total_len = 32 * CHUNK_SIZE_64K;
        let mut expected = vec![0u8; total_len];
        for (ci, chunk) in expected.chunks_mut(CHUNK_SIZE_64K).enumerate() {
            if ci % 3 == 0 {
                fill_incompressible_chunk(chunk, 0xABCD_0000 + ci as u64);
            } else {
                chunk.fill((ci & 0xFF) as u8);
            }
        }

        let mut w = vol.create_write("/big.bin").unwrap();
        let file_id = w.inode_id();
        w.set_compression(CompressionMode::Seekable {
            chunk_size: CHUNK_SIZE_64K as u32,
            level: 1,
        });
        w.write_all(&expected).unwrap();
        let gen1 = w.commit().unwrap();
        let inode1 = vol.stat("/big.bin").unwrap().1;
        assert_ne!(inode1.flags & INODE_FLAG_SEEKABLE_64K, 0, "{label}: flag not set");

        // Record physical chunk entries for untouched chunks (plain image direct read check).
        let (vol, untouched_before) = if !encrypted {
            drop(vol);
            let c0 = ChunkEntry(read_raw_chunk_entry(&img, file_id, 0)).start_block();
            let c20 = ChunkEntry(read_raw_chunk_entry(&img, file_id, 20)).start_block();
            let c15 = ChunkEntry(read_raw_chunk_entry(&img, file_id, 15)).start_block();
            (open_shared(&img, false, mode), Some((c0, c20, c15)))
        } else {
            (vol, None)
        };

        // 1. Unaligned partial patch crossing chunk 15 -> 16 boundary via open_write + write_at.
        let patch_off = 15 * CHUNK_SIZE_64K + 1234;
        let patch_data = vec![0xEE; CHUNK_SIZE_64K]; // spans into chunk 16
        expected[patch_off..patch_off + patch_data.len()].copy_from_slice(&patch_data);

        let mut pw = vol.open_write("/big.bin").unwrap();
        assert_eq!(pw.base_generation(), gen1);
        pw.write_at(patch_off as u64, &patch_data).unwrap();
        let gen2 = pw.commit().unwrap();
        assert!(gen2 > gen1);

        // 2. Patch chunk 3 (incompressible) via convenience write_chunked_64k.
        let patch2_off = 3 * CHUNK_SIZE_64K + 500;
        let patch2_data = b"partial-patch-in-raw-chunk!".to_vec();
        expected[patch2_off..patch2_off + patch2_data.len()].copy_from_slice(&patch2_data);
        let gen3 = vol
            .write_chunked_64k("/big.bin", patch2_off as u64, &patch2_data, 1)
            .unwrap();
        assert!(gen3 > gen2);

        // 3. Full aligned chunk overwrite (zero read path) on chunk 25.
        let mut aligned = vec![0u8; CHUNK_SIZE_64K];
        fill_incompressible_chunk(&mut aligned, 0x9999_2525);
        let off25 = 25 * CHUNK_SIZE_64K;
        expected[off25..off25 + CHUNK_SIZE_64K].copy_from_slice(&aligned);
        let mut aw = vol.open_write("/big.bin").unwrap();
        aw.write_at(off25 as u64, &aligned).unwrap();
        let gen4 = aw.commit().unwrap();
        assert!(gen4 > gen3);

        // 4. CAS conflict leaves data untouched.
        let mut bad_cas = vol.open_write("/big.bin").unwrap();
        bad_cas.write_at(0, b"NOPE").unwrap();
        assert!(matches!(
            bad_cas.commit_if_generation(gen1),
            Err(DiskManagerError::GenerationConflict { .. })
        ));

        // Verify byte-for-byte via SharedFileReader.
        let reader = vol.open_read("/big.bin").unwrap();
        let got = reader.read_all().unwrap();
        assert_eq!(got.len(), expected.len(), "{label}: len mismatch");
        assert_eq!(got, expected, "{label}: content mismatch after partial writes");
        drop(reader);

        // Verify untouched chunks kept exact same physical start_block (zero full-file rebuild).
        if let Some((c0_before, c20_before, c15_before)) = untouched_before {
            assert_eq!(vol.reclaim_orphan_blocks().unwrap(), 0, "{label}: orphan blocks");
            drop(vol);
            let c0_after = ChunkEntry(read_raw_chunk_entry(&img, file_id, 0)).start_block();
            let c20_after = ChunkEntry(read_raw_chunk_entry(&img, file_id, 20)).start_block();
            let c15_after = ChunkEntry(read_raw_chunk_entry(&img, file_id, 15)).start_block();
            assert_eq!(c0_after, c0_before, "{label}: chunk 0 was rebuilt unexpectedly");
            assert_eq!(c20_after, c20_before, "{label}: chunk 20 was rebuilt unexpectedly");
            assert_ne!(c15_after, c15_before, "{label}: patched chunk 15 must CoW relocate");
        } else {
            assert_eq!(vol.reclaim_orphan_blocks().unwrap(), 0, "{label}: orphan blocks");
            drop(vol);
        }

        // Verify interoperability with DiskManager + verify_integrity.
        let dm = open_dm(&img, encrypted);
        let dm_got = dm.read_data(file_id).unwrap();
        assert_eq!(dm_got, expected, "{label}: DiskManager read_data mismatch");
        let report = dm.verify_integrity().unwrap();
        assert!(report.is_clean, "{label}: verify_integrity failed: {report:?}");
        drop(dm);

        // 5. Truncate shrink (mid-chunk) and grow (creates sparse hole visible to SEEK_DATA/SEEK_HOLE).
        let vol = open_shared(&img, encrypted, mode);
        let shrink_len = 12 * CHUNK_SIZE_64K + 3000;
        expected.truncate(shrink_len);
        let mut tw = vol.open_write("/big.bin").unwrap();
        tw.truncate(shrink_len as u64).unwrap();
        tw.commit().unwrap();
        assert_eq!(vol.open_read("/big.bin").unwrap().read_all().unwrap(), expected);

        let grown_len = 16 * CHUNK_SIZE_64K;
        let mut gw = vol.open_write("/big.bin").unwrap();
        gw.truncate(grown_len as u64).unwrap();
        gw.commit().unwrap();
        expected.resize(grown_len, 0);
        assert_eq!(vol.open_read("/big.bin").unwrap().read_all().unwrap(), expected);
        assert_eq!(
            vol.seek_hole("/big.bin", 12 * CHUNK_SIZE_64K as u64).unwrap(),
            Some(13 * CHUNK_SIZE_64K as u64)
        );
        assert_eq!(vol.reclaim_orphan_blocks().unwrap(), 0, "{label}: orphan blocks after truncate");
        drop(vol);

        let dm = open_dm(&img, encrypted);
        let report = dm.verify_integrity().unwrap();
        assert!(report.is_clean, "{label}: verify_integrity after truncate failed: {report:?}");
    }
}

#[test]
fn test_shared_seekable_64k_multiprocess_stress() {
    use oifs::inode::CHUNK_SIZE_64K;

    if let Ok(role) = std::env::var("OIFS_SEEK64K_MP_WORKER") {
        let img = std::env::var("OIFS_SEEK64K_MP_IMG").unwrap();
        let wid: usize = role.parse().unwrap();
        let vol = open_shared(
            std::path::Path::new(&img),
            false,
            SharedCoherenceMode::LocalFast,
        );
        let target = format!("/w{wid}.bin");
        for iter in 0..8usize {
            let off = ((iter * 3 + wid) % 8) * CHUNK_SIZE_64K + 77;
            let patch = vec![(0x10 + wid * 16 + iter) as u8; 4096];
            vol.write_chunked_64k(&target, off as u64, &patch, 1).unwrap();
            let reader = vol.open_read("/shared_ro.bin").unwrap();
            let mut probe = [0u8; 256];
            assert_eq!(reader.read_at((iter * CHUNK_SIZE_64K) as u64, &mut probe).unwrap(), 256);
            assert!(probe.iter().all(|&b| b == 0x7E));
        }
        return;
    }

    let dir = tempdir().unwrap();
    let img = dir.path().join("seek64k_mp_stress.img");
    let vol = create_shared(&img, 32 * MB, false, SharedCoherenceMode::LocalFast);

    let file_len = 8 * CHUNK_SIZE_64K;
    let mut ro_w = vol.create_write("/shared_ro.bin").unwrap();
    ro_w.set_compression(CompressionMode::Seekable {
        chunk_size: CHUNK_SIZE_64K as u32,
        level: 1,
    });
    ro_w.write_all(&vec![0x7E; file_len]).unwrap();
    ro_w.commit().unwrap();

    for wid in 0..4usize {
        let mut w = vol.create_write(&format!("/w{wid}.bin")).unwrap();
        w.set_compression(CompressionMode::Seekable {
            chunk_size: CHUNK_SIZE_64K as u32,
            level: 1,
        });
        w.write_all(&vec![0x33; file_len]).unwrap();
        w.commit().unwrap();
    }
    drop(vol);

    let exe = std::env::current_exe().unwrap();
    let mut children = Vec::new();
    for wid in 0..4usize {
        children.push(
            std::process::Command::new(&exe)
                .args(["--exact", "test_shared_seekable_64k_multiprocess_stress"])
                .env("OIFS_SEEK64K_MP_WORKER", wid.to_string())
                .env("OIFS_SEEK64K_MP_IMG", &img)
                .spawn()
                .unwrap(),
        );
    }
    for mut c in children {
        let status = c.wait().unwrap();
        assert!(status.success(), "child process failed: {status}");
    }

    let vol = open_shared(&img, false, SharedCoherenceMode::LocalFast);
    for wid in 0..4usize {
        let mut expected = vec![0x33u8; file_len];
        for iter in 0..8usize {
            let off = ((iter * 3 + wid) % 8) * CHUNK_SIZE_64K + 77;
            expected[off..off + 4096].fill((0x10 + wid * 16 + iter) as u8);
        }
        let got = vol.open_read(&format!("/w{wid}.bin")).unwrap().read_all().unwrap();
        assert_eq!(got, expected, "worker {wid} file mismatch");
    }
    assert_eq!(vol.reclaim_orphan_blocks().unwrap(), 0);
    drop(vol);

    let dm = open_dm(&img, false);
    let report = dm.verify_integrity().unwrap();
    assert!(report.is_clean, "verify_integrity failed: {report:?}");
}

// ---------------------------------------------------------------------------
// 5. SharedPageCache, IndirectReadCache, coalesced streaming, & WAL minimal writes
// ---------------------------------------------------------------------------

#[test]
fn test_shared_page_cache_and_indirect_cache_coherence() {
    let dir = tempdir().unwrap();

    for (label, mode) in [
        ("local", SharedCoherenceMode::LocalFast),
        ("network", SharedCoherenceMode::NetworkStrict),
    ] {
        let img = dir.path().join(format!("page_cache_{label}.img"));

        // Build a raw file spanning Direct, Single Indirect, and Double Indirect (> 2 MiB)
        // plus a sparse hole inside it to exercise both coalesced data runs and zero runs.
        let dm = DiskManager::open_file_io_journaled(&img, 16 * MB).unwrap();
        let root = dm.superblock().root_inode;
        let file_size = 2 * MB + 128 * KB;
        let fid = dm.create_file(root, "big_raw.bin").unwrap();
        let mut expected = vec![0u8; file_size as usize];

        let fill_chunk = |expected: &mut [u8], off: usize, len: usize, val: u8| {
            expected[off..off + len].fill(val);
        };
        // Direct (0..16 KiB)
        fill_chunk(&mut expected, 0, 16 * KB as usize, 0x11);
        dm.write_data(fid, 0, &expected[0..16 * KB as usize], CompressionMode::Never)
            .unwrap();
        // Single indirect (64 KiB..192 KiB)
        fill_chunk(&mut expected, 64 * KB as usize, 128 * KB as usize, 0x22);
        dm.write_data(
            fid,
            64 * KB,
            &expected[64 * KB as usize..192 * KB as usize],
            CompressionMode::Never,
        )
        .unwrap();
        // Double indirect (2 MiB + 32 KiB..2 MiB + 96 KiB)
        fill_chunk(
            &mut expected,
            (2 * MB + 32 * KB) as usize,
            64 * KB as usize,
            0x33,
        );
        dm.write_data(
            fid,
            2 * MB + 32 * KB,
            &expected[(2 * MB + 32 * KB) as usize..(2 * MB + 96 * KB) as usize],
            CompressionMode::Never,
        )
        .unwrap();
        dm.truncate(fid, file_size).unwrap();
        dm.flush().unwrap();
        drop(dm);

        let vol_a = open_shared(&img, false, mode);
        let reader_a = vol_a.open_read("/big_raw.bin").unwrap();

        // 1. Hot random reads across Direct, Single, and Double Indirect (miss then cache hit)
        for round in 0..3 {
            for (off, byte) in [
                (0u64, 0x11u8),
                (16 * KB, 0x00),
                (64 * KB + 512, 0x22),
                (160 * KB, 0x22),
                (2 * MB + 32 * KB + 100, 0x33),
                (2 * MB + 96 * KB, 0x00),
            ] {
                let mut buf = [0u8; 4096];
                let n = reader_a.read_at(off, &mut buf).unwrap();
                assert!(n > 0, "{label} round {round} @{off}");
                if off != 64 * KB + 512 && off != 2 * MB + 32 * KB + 100 {
                    assert!(
                        buf[..n].iter().all(|&b| b == byte),
                        "{label} round {round} @{off} mismatch"
                    );
                } else {
                    assert_eq!(buf[0], byte, "{label} round {round} @{off}");
                }
            }
        }

        // 2. Streaming read > 64 KiB (exercises coalesced extent & sparse-hole fill path)
        let streamed = reader_a.read_all().unwrap();
        assert_eq!(streamed.len(), expected.len(), "{label}: streamed len");
        assert_eq!(streamed, expected, "{label}: streamed mismatch");
        drop(reader_a);

        // 3. Cross-handle update bumps generation -> reader reopened on vol_a MUST see fresh data
        let vol_b = open_shared(&img, false, mode);
        let mut wb = vol_b.open_write("/big_raw.bin").unwrap();
        let patch = vec![0x99u8; 4096];
        wb.write_at(0, &patch).unwrap();
        let new_gen = wb.commit().unwrap();
        drop(vol_b);

        let reader_a2 = vol_a.open_read("/big_raw.bin").unwrap();
        assert_eq!(reader_a2.generation(), new_gen);
        let mut buf = [0u8; 4096];
        assert_eq!(reader_a2.read_at(0, &mut buf).unwrap(), 4096);
        assert!(
            buf.iter().all(|&b| b == 0x99),
            "{label}: stale page served after generation bump"
        );
        // Unchanged offset still valid
        assert_eq!(reader_a2.read_at(64 * KB, &mut buf).unwrap(), 4096);
        assert!(buf.iter().all(|&b| b == 0x22));
        drop(reader_a2);

        // 4. Multiple sequential WAL minimal-slice commits + integrity check
        for i in 0..5u8 {
            let mut w = vol_a.create_write(&format!("/wal_{i}.bin")).unwrap();
            w.write_all(&vec![i; 4096]).unwrap();
            w.commit().unwrap();
        }
        assert_eq!(vol_a.reclaim_orphan_blocks().unwrap(), 0);
        drop(vol_a);

        let dm = open_dm(&img, false);
        let report = dm.verify_integrity().unwrap();
        assert!(report.is_clean, "{label}: verify_integrity failed: {report:?}");
    }
}

// ---------------------------------------------------------------------------
// 6. Security regressions: encrypted auto-grow MAC re-signing, OOM/bomb bounds,
//    legacy v1 write-freeze, and read-only dirty WAL rejection
// ---------------------------------------------------------------------------

#[test]
fn test_shared_encrypted_auto_grow_resigns_block0_macs_and_reopens() {
    use oifs::disk::AutoGrowConfig;

    let dir = tempdir().unwrap();
    let img = dir.path().join("enc_autogrow.img");
    let grow_opts = SharedDiskOptions {
        coherence: SharedCoherenceMode::LocalFast,
        open_write_behavior: OpenWriteBehavior::FailFastBusy,
        auto_grow: AutoGrowConfig {
            enabled: true,
            max_size_bytes: 16 * MB,
            growth_factor: 2.0,
            ..AutoGrowConfig::default()
        },
        ..SharedDiskOptions::default()
    };

    let vol = SharedVolume::create_with_password(
        &img,
        2 * MB,
        PASSWORD,
        EncryptionCipher::Aes256Gcm,
        grow_opts,
    )
    .unwrap();
    let initial_blocks = vol.superblock().block_count;

    // Write > 2 MiB of incompressible data so `try_grow_in_place` must fire.
    let mut payload = vec![0u8; (2 * MB + 256 * KB) as usize];
    for chunk in payload.chunks_mut(64 * 1024) {
        fill_incompressible_chunk(chunk, 0xDEAD_BEEF_1234_5678 ^ chunk.len() as u64);
    }
    let mut w = vol.create_write("/grown.bin").unwrap();
    w.write_all(&payload).unwrap();
    w.commit().unwrap();

    let grown_blocks = vol.superblock().block_count;
    assert!(
        grown_blocks > initial_blocks,
        "expected image to auto-grow from {initial_blocks} blocks (got {grown_blocks})"
    );
    drop(vol);

    // Must reopen cleanly with BOTH SharedVolume and DiskManager (all Block 0 MACs valid).
    let vol2 = SharedVolume::open_with_password(&img, PASSWORD, grow_opts).unwrap();
    assert_eq!(vol2.superblock().block_count, grown_blocks);
    assert_eq!(vol2.open_read("/grown.bin").unwrap().read_all().unwrap(), payload);
    drop(vol2);

    let dm = open_dm(&img, true);
    let root = dm.superblock().root_inode;
    let id = dm.lookup(root, "grown.bin").unwrap();
    assert_eq!(dm.read_data(id).unwrap(), payload);
    let report = dm.verify_integrity().unwrap();
    assert!(report.is_clean, "verify_integrity failed after encrypted auto-grow: {report:?}");
}

#[test]
fn test_shared_security_oom_bounds_legacy_v1_and_ro_dirty_wal() {
    use oifs::inode::{ChunkEntry, INODE_FLAG_SEEKABLE_64K};
    use oifs::inode_format::{decode_for, encode_v2};
    use oifs::journal::{JOURNAL_HEADER_LEN, JournalState};
    use std::io::{Read, Seek, SeekFrom, Write};

    let dir = tempdir().unwrap();

    // A. OOM / Zstd bomb / forged Seekable chunk block_count bounds
    {
        let img = dir.path().join("sec_bounds.img");
        let vol = create_shared(&img, 8 * MB, false, SharedCoherenceMode::LocalFast);
        let mut w1 = vol.create_write("/huge.bin").unwrap();
        let huge_id = w1.inode_id();
        w1.write_all(b"small").unwrap();
        w1.commit().unwrap();

        let mut w2 = vol.create_write("/zbomb.bin").unwrap();
        let zbomb_id = w2.inode_id();
        w2.set_compression(CompressionMode::Always);
        w2.write_all(&vec![b'A'; 16 * 1024]).unwrap();
        w2.commit().unwrap();

        let mut w3 = vol.create_write("/bad_chunk.bin").unwrap();
        let bad_chunk_id = w3.inode_id();
        w3.set_compression(CompressionMode::Seekable {
            chunk_size: 64 * 1024,
            level: 1,
        });
        w3.write_all(&vec![b'B'; 64 * 1024]).unwrap();
        w3.commit().unwrap();

        let sb = vol.superblock();
        drop(vol);

        let patch_inode = |id: u64, f: &mut dyn FnMut(&mut oifs::inode::Inode)| {
            let mut file = std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .open(&img)
                .unwrap();
            let off = sb.inode_table_block * BLOCK_SIZE as u64 + id * 256;
            let mut slot = [0u8; 256];
            file.seek(SeekFrom::Start(off)).unwrap();
            file.read_exact(&mut slot).unwrap();
            let mut inode = decode_for(&slot, sb.inode_record_version_for(id)).unwrap();
            f(&mut inode);
            let encoded = encode_v2(&inode);
            file.seek(SeekFrom::Start(off)).unwrap();
            file.write_all(&encoded).unwrap();
            file.sync_all().unwrap();
        };

        // 1. Forged raw size > MAX_READ_DATA_BYTES
        patch_inode(huge_id, &mut |ino| {
            ino.size = (DiskManager::MAX_READ_DATA_BYTES as u64) + 4096;
            ino.compressed_size = 0;
        });
        // 2. Forged compressed_size > data area & decompressed size > MAX_DECOMPRESSED_STREAM_BYTES
        patch_inode(zbomb_id, &mut |ino| {
            ino.size = (DiskManager::MAX_DECOMPRESSED_STREAM_BYTES as u64) + 4096;
            ino.compressed_size = 1024;
        });
        // 3. Forged Seekable chunk block_count = 200 (> 17)
        patch_inode(bad_chunk_id, &mut |ino| {
            ino.flags |= INODE_FLAG_SEEKABLE_64K;
            ino.blocks[0] = ChunkEntry::new(sb.data_block_start as u32, 200, ChunkEntry::FLAG_RAW, 4096).0;
        });

        let vol = open_shared(&img, false, SharedCoherenceMode::LocalFast);
        assert!(vol.open_read_inode(huge_id).unwrap().read_all().is_err());
        assert!(vol.open_read_inode(zbomb_id).unwrap().read_all().is_err());
        let mut small_buf = [0u8; 64];
        assert!(vol.open_read_inode(bad_chunk_id).unwrap().read_at(0, &mut small_buf).is_err());
        drop(vol);

        // Also verify compressed_size > data_area_bytes
        patch_inode(zbomb_id, &mut |ino| {
            ino.size = 1024;
            ino.compressed_size = sb.block_count * BLOCK_SIZE as u64;
        });
        let vol = open_shared(&img, false, SharedCoherenceMode::LocalFast);
        assert!(vol.open_read_inode(zbomb_id).unwrap().read_all().is_err());
    }

    // B. Read-only SharedVolume rejects unrecovered dirty WAL
    {
        let img = dir.path().join("sec_dirty_wal.img");
        let vol = create_shared(&img, 8 * MB, false, SharedCoherenceMode::LocalFast);
        let sb = vol.superblock();
        drop(vol);

        let mut file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&img)
            .unwrap();
        let dirty = JournalState {
            cleanly_unmounted: false,
            head: 64,
            tail: 0,
            tx_seq: 1,
        };
        let hdr: [u8; JOURNAL_HEADER_LEN] = dirty.encode();
        file.seek(SeekFrom::Start(sb.journal_header_block() * BLOCK_SIZE as u64))
            .unwrap();
        file.write_all(&hdr).unwrap();
        file.sync_all().unwrap();
        drop(file);

        let err = SharedVolume::open_read_only(&img, opts(SharedCoherenceMode::LocalFast));
        assert!(
            matches!(err, Err(DiskManagerError::ReadOnly)),
            "expected ReadOnly on dirty WAL, got {}",
            err.err().map(|e| format!("{e:?}")).unwrap_or_else(|| "Ok".to_string())
        );
    }

    // C. Legacy v1 encrypted image refuses writable SharedVolume mount but allows read-only
    {
        let img = dir.path().join("sec_legacy_v1.img");
        let vol = create_shared(&img, 8 * MB, true, SharedCoherenceMode::LocalFast);
        let mut sb = vol.superblock();
        drop(vol);

        sb.encryption_version = oifs::encryption::ENCRYPTION_SCHEME_LEGACY;
        sb.header_mac = [0u8; 32];
        let mut b0 = [0u8; BLOCK_SIZE];
        let sb_bytes = bincode::serialize(&sb).unwrap();
        b0[..sb_bytes.len()].copy_from_slice(&sb_bytes);
        // Leave FeatureFlagsHeader / KeyslotTable zeroed to simulate a pre-v3 legacy v1 header.
        let mut file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&img)
            .unwrap();
        file.seek(SeekFrom::Start(0)).unwrap();
        file.write_all(&b0).unwrap();
        file.sync_all().unwrap();
        drop(file);

        let rw_res =
            SharedVolume::open_with_password(&img, PASSWORD, opts(SharedCoherenceMode::LocalFast));
        assert!(
            matches!(rw_res, Err(DiskManagerError::ReadOnly)),
            "expected ReadOnly freeze for legacy v1 encrypted image, got {}",
            rw_res.err().map(|e| format!("{e:?}")).unwrap_or_else(|| "Ok".to_string())
        );
        let ro_vol = SharedVolume::open_read_only_with_password(
            &img,
            PASSWORD,
            opts(SharedCoherenceMode::LocalFast),
        )
        .unwrap();
        assert!(ro_vol.is_read_only());
    }
}

// ---------------------------------------------------------------------------
// 7. NetworkStrict: zero per-commit fstat probes & lazy peer-grow discovery
// ---------------------------------------------------------------------------

#[test]
fn test_shared_network_strict_skips_commit_fstat_and_detects_peer_grow() {
    use oifs::disk::AutoGrowConfig;
    use oifs::inode::CHUNK_SIZE_64K;

    let dir = tempdir().unwrap();
    let img = dir.path().join("net_strict_lazy_sb.img");

    let no_grow_opts = SharedDiskOptions {
        coherence: SharedCoherenceMode::NetworkStrict,
        open_write_behavior: OpenWriteBehavior::FailFastBusy,
        auto_grow: AutoGrowConfig {
            enabled: false,
            ..AutoGrowConfig::default()
        },
        ..SharedDiskOptions::default()
    };
    let grow_opts = SharedDiskOptions {
        coherence: SharedCoherenceMode::NetworkStrict,
        open_write_behavior: OpenWriteBehavior::FailFastBusy,
        auto_grow: AutoGrowConfig {
            enabled: true,
            max_size_bytes: 8 * MB,
            growth_factor: 2.0,
            ..AutoGrowConfig::default()
        },
        ..SharedDiskOptions::default()
    };

    // Create a small 1 MiB journaled image so a single peer write forces in-place grow.
    let vol_init = SharedVolume::create(&img, MB, no_grow_opts).unwrap();
    let initial_block_count = vol_init.superblock().block_count;
    drop(vol_init);

    let vol_grow = SharedVolume::open(&img, grow_opts).unwrap();
    let vol_no_grow = SharedVolume::open(&img, no_grow_opts).unwrap();
    let vol_writer_stale = SharedVolume::open(&img, no_grow_opts).unwrap();
    let vol_alloc_stale = SharedVolume::open(&img, no_grow_opts).unwrap();

    // Run every commit path on `vol_no_grow` and confirm zero `fstat` probes occur.
    let mut w_single = vol_no_grow.create_write("/single.bin").unwrap();
    w_single.write_all(&vec![0x11u8; 8 * KB as usize]).unwrap();
    w_single.commit().unwrap();

    let mut w_two = vol_no_grow.create_write("/two_phase.bin").unwrap();
    w_two.write_all(&vec![0x22u8; 80 * KB as usize]).unwrap();
    w_two.commit().unwrap();

    vol_no_grow
        .set_xattr("/single.bin", "user.tag", b"v1", 0)
        .unwrap();
    assert!(vol_no_grow.remove_xattr("/single.bin", "user.tag").unwrap());

    let root = vol_no_grow.superblock().root_inode;
    let mut batch = vol_no_grow.begin_write_batch();
    batch.create_file_with_data(root, "batch.bin", b"batch-payload".to_vec(), CompressionMode::Never);
    batch.commit().unwrap();

    vol_no_grow.rename("/batch.bin", "/batch_renamed.bin").unwrap();

    let mut w_seek = vol_no_grow.create_write("/seek.bin").unwrap();
    w_seek.set_compression(CompressionMode::Seekable {
        chunk_size: CHUNK_SIZE_64K as u32,
        level: 1,
    });
    w_seek.write_all(&vec![0x33u8; 2 * CHUNK_SIZE_64K]).unwrap();
    w_seek.commit().unwrap();
    vol_no_grow
        .write_chunked_64k("/seek.bin", 70_000, b"patched!", 1)
        .unwrap();

    vol_no_grow.remove("/batch_renamed.bin").unwrap();

    assert_eq!(
        vol_no_grow.debug_sb_fstat_probes(),
        0,
        "commits must not trigger unconditional fstat probes"
    );

    // Trigger in-place grow from `vol_grow` and allocate regular, Seekable 64K, and xattr
    // blocks strictly inside the newly grown region.
    let mut peer_big = vec![0u8; (900 * KB) as usize];
    for (ci, chunk) in peer_big.chunks_mut(64 * 1024).enumerate() {
        fill_incompressible_chunk(chunk, 0xA5A5_0000_0000_0001 ^ ci as u64);
    }
    let mut wg = vol_grow.create_write("/peer_big.bin").unwrap();
    wg.write_all(&peer_big).unwrap();
    wg.commit().unwrap();

    let grown_block_count = vol_grow.superblock().block_count;
    assert!(
        grown_block_count > initial_block_count,
        "expected peer auto-grow from {initial_block_count} blocks (got {grown_block_count})"
    );

    let mut peer_seek = vec![0u8; 4 * CHUNK_SIZE_64K];
    for (ci, chunk) in peer_seek.chunks_mut(CHUNK_SIZE_64K).enumerate() {
        fill_incompressible_chunk(chunk, 0xB6B6_0000_0000_0002 ^ ci as u64);
    }
    let mut wgs = vol_grow.create_write("/peer_seek.bin").unwrap();
    wgs.set_compression(CompressionMode::Seekable {
        chunk_size: CHUNK_SIZE_64K as u32,
        level: 1,
    });
    wgs.write_all(&peer_seek).unwrap();
    wgs.commit().unwrap();

    vol_grow
        .set_xattr("/peer_big.bin", "user.peer", b"grown-xattr", 0)
        .unwrap();

    let mut peer_del = vec![0u8; (32 * KB) as usize];
    fill_incompressible_chunk(&mut peer_del, 0xC7C7_0000_0000_0003);
    let mut wgd = vol_grow.create_write("/peer_after.bin").unwrap();
    wgd.write_all(&peer_del).unwrap();
    wgd.commit().unwrap();

    // 1. `vol_no_grow` lazily refreshes ONCE when encountering blocks beyond initial_block_count.
    assert_eq!(
        vol_no_grow.open_read("/peer_big.bin").unwrap().read_all().unwrap(),
        peer_big
    );
    assert_eq!(
        vol_no_grow.open_read("/peer_seek.bin").unwrap().read_all().unwrap(),
        peer_seek
    );
    assert_eq!(
        vol_no_grow.get_xattr("/peer_big.bin", "user.peer").unwrap().as_deref(),
        Some(b"grown-xattr".as_slice())
    );
    assert_eq!(
        vol_no_grow.debug_sb_fstat_probes(),
        1,
        "stale handle should perform a single lazy fstat refresh after peer grow"
    );

    // Subsequent commits on `vol_no_grow` still incur zero extra `fstat` probes.
    let mut w_after = vol_no_grow.create_write("/after_refresh.bin").unwrap();
    w_after.write_all(b"still-zero-fstat").unwrap();
    w_after.commit().unwrap();
    assert_eq!(vol_no_grow.debug_sb_fstat_probes(), 1);

    // 2. `vol_writer_stale` (never refreshed yet, auto_grow disabled) overwrites and deletes
    // files living in the grown region without leaking orphan blocks.
    let mut peer_big_new = vec![0u8; (256 * KB) as usize];
    fill_incompressible_chunk(&mut peer_big_new, 0xD8D8_0000_0000_0004);
    let mut ws = vol_writer_stale.open_write("/peer_big.bin").unwrap();
    ws.truncate(0).unwrap();
    ws.write_all(&peer_big_new).unwrap();
    ws.commit().unwrap();
    vol_writer_stale.remove("/peer_after.bin").unwrap();
    assert_eq!(
        vol_writer_stale.reclaim_orphan_blocks().unwrap(),
        0,
        "no orphan blocks may leak in the peer-grown region"
    );
    assert_eq!(
        vol_writer_stale
            .open_read("/peer_big.bin")
            .unwrap()
            .read_all()
            .unwrap(),
        peer_big_new
    );

    // 3. `vol_alloc_stale` (auto_grow disabled, stale block_count) allocates past the initial
    // 1 MiB capacity by discovering the peer grow inside `try_grow_in_place`.
    let mut extra_fill = vec![0u8; (600 * KB) as usize];
    for (ci, chunk) in extra_fill.chunks_mut(64 * 1024).enumerate() {
        fill_incompressible_chunk(chunk, 0xE9E9_0000_0000_0005 ^ ci as u64);
    }
    let mut wa = vol_alloc_stale.create_write("/alloc_after_grow.bin").unwrap();
    wa.write_all(&extra_fill).unwrap();
    wa.commit().unwrap();
    assert_eq!(
        vol_alloc_stale
            .open_read("/alloc_after_grow.bin")
            .unwrap()
            .read_all()
            .unwrap(),
        extra_fill
    );
    assert!(vol_alloc_stale.debug_sb_fstat_probes() >= 1);

    drop(vol_alloc_stale);
    drop(vol_writer_stale);
    drop(vol_no_grow);
    drop(vol_grow);

    let dm = open_dm(&img, false);
    let report = dm.verify_integrity().unwrap();
    assert!(
        report.is_clean,
        "verify_integrity failed after peer grow and stale-handle ops: {report:?}"
    );
}

// ---------------------------------------------------------------------------
// 8. Indirect directory blocks (Single & Double Indirect) in SharedVolume & Batch
// ---------------------------------------------------------------------------

#[test]
fn test_shared_volume_and_batch_indirect_directory_blocks_plain_and_encrypted() {
    use oifs::inode::INODE_FLAG_LARGE_DIR;

    let dir = tempdir().unwrap();

    // 1. Single Indirect directory via SharedVolume (plain AND encrypted)
    for (label, encrypted) in [("plain", false), ("encrypted", true)] {
        let img = dir.path().join(format!("indirect_dir_{label}.img"));
        let vol = create_shared(&img, 16 * MB, encrypted, SharedCoherenceMode::LocalFast);
        let pad = "a".repeat(112); // ~120B plaintext name; encrypted stays well under 255B
        let count = 320usize;

        let mut names = Vec::with_capacity(count);
        for i in 0..count {
            let name = format!("f_{i:04}_{pad}");
            let mut w = vol.create_write(&format!("/{name}")).unwrap();
            w.write_all(format!("payload-{i}").as_bytes()).unwrap();
            w.commit().unwrap();
            names.push(name);
        }

        let root_inode = vol.stat("/").unwrap().1;
        assert_ne!(
            root_inode.blocks[10], 0,
            "{label}: expected Single Indirect dir block to be allocated"
        );
        assert_ne!(
            root_inode.flags & INODE_FLAG_LARGE_DIR,
            0,
            "{label}: expected INODE_FLAG_LARGE_DIR to be set"
        );

        let listed = vol.list_dir("/").unwrap();
        assert_eq!(listed.len(), count, "{label}: list_dir count mismatch");

        // Spot-check Direct (index 0) and Single Indirect (index 319) reads.
        for idx in [0usize, 150, count - 1] {
            let got = vol
                .open_read(&format!("/{}", names[idx]))
                .unwrap()
                .read_all()
                .unwrap();
            assert_eq!(got, format!("payload-{idx}").as_bytes(), "{label}: idx {idx}");
        }

        // Rename an entry living in Single Indirect and remove another Single Indirect entry.
        let renamed_name = format!("r_{:04}_{pad}", count - 1);
        vol.rename(
            &format!("/{}", names[count - 1]),
            &format!("/{renamed_name}"),
        )
        .unwrap();
        assert_eq!(
            vol.open_read(&format!("/{renamed_name}"))
                .unwrap()
                .read_all()
                .unwrap(),
            format!("payload-{}", count - 1).as_bytes()
        );
        vol.remove(&format!("/{}", names[count - 2])).unwrap();
        assert_eq!(vol.list_dir("/").unwrap().len(), count - 1);
        assert_eq!(vol.reclaim_orphan_blocks().unwrap(), 0, "{label}: orphans");
        drop(vol);

        let dm = open_dm(&img, encrypted);
        let root = dm.superblock().root_inode;
        assert_eq!(dm.list_dir(root).unwrap().len(), count - 1, "{label}: dm list_dir");
        let fsck = dm.verify_integrity().unwrap();
        assert!(fsck.is_clean, "{label}: verify_integrity failed: {fsck:?}");
        let scrub = dm.scrub().unwrap();
        assert!(scrub.is_clean, "{label}: scrub failed: {scrub:?}");
    }

    // 2. Single & Double Indirect + same-batch create/delete via SharedWriteBatch
    {
        let img = dir.path().join("batch_double_indirect_dir.img");
        let vol = create_shared(&img, 16 * MB, false, SharedCoherenceMode::LocalFast);
        let root = vol.superblock().root_inode;

        let mut mk = vol.begin_write_batch();
        mk.mkdir(root, "double_dir");
        let double_id = mk.commit().unwrap().created_inodes[0];

        // 240B names -> 258B/entry -> 15 entries/block (4088B ODIR).
        // 521 blocks (10 direct + 511 single indirect) hold 7,815 entries; 7,830 forces Double Indirect!
        let pad240 = "d".repeat(230);
        let total_files = 7_830usize;
        let chunk_size = 1_000usize;
        let mut start = 0usize;
        while start < total_files {
            let end = (start + chunk_size).min(total_files);
            let mut batch = vol.begin_write_batch();
            for i in start..end {
                batch.create_file_with_data(
                    double_id,
                    format!("e_{i:05}_{pad240}"),
                    Vec::new(),
                    CompressionMode::Never,
                );
            }
            let res = batch.commit().unwrap();
            assert_eq!(res.ops_executed, end - start);
            start = end;
        }

        let dir_inode = vol.stat("/double_dir").unwrap().1;
        assert_ne!(dir_inode.blocks[10], 0, "expected Single Indirect dir block");
        assert_ne!(dir_inode.blocks[11], 0, "expected Double Indirect dir block");
        assert_ne!(dir_inode.flags & INODE_FLAG_LARGE_DIR, 0);

        let entries = vol.list_dir("/double_dir").unwrap();
        assert_eq!(entries.len(), total_files);
        for idx in [0usize, 200, total_files - 1] {
            let path = format!("/double_dir/e_{idx:05}_{pad240}");
            assert_eq!(vol.open_read(&path).unwrap().read_all().unwrap(), Vec::<u8>::new());
        }

        // Same-batch create of Single Indirect subdir + 200 files, then delete all + rmdir.
        let mut mk_eph = vol.begin_write_batch();
        mk_eph.mkdir(root, "ephemeral_indirect");
        let eph_id = mk_eph.commit().unwrap().created_inodes[0];

        let mut eph_batch = vol.begin_write_batch();
        for i in 0..200usize {
            eph_batch.create_file_with_data(
                eph_id,
                format!("t_{i:04}_{pad240}"),
                Vec::new(),
                CompressionMode::Never,
            );
        }
        for i in 0..200usize {
            eph_batch.delete(eph_id, format!("t_{i:04}_{pad240}"));
        }
        eph_batch.delete(root, "ephemeral_indirect");
        let eph_res = eph_batch.commit().unwrap();
        assert_eq!(eph_res.ops_executed, 401);

        assert!(vol.stat("/ephemeral_indirect").is_err());
        assert_eq!(vol.reclaim_orphan_blocks().unwrap(), 0);
        drop(vol);

        let dm = open_dm(&img, false);
        let fsck = dm.verify_integrity().unwrap();
        assert!(fsck.is_clean, "verify_integrity failed on double-indirect dir: {fsck:?}");
        let scrub = dm.scrub().unwrap();
        assert!(scrub.is_clean, "scrub failed on double-indirect dir: {scrub:?}");
    }
}

// ---------------------------------------------------------------------------
// 9. Regressions: rename overlay (no zombie), ODIR CRC guard on write, and
//    cross-handle generation-keyed ChunkReadCache / DecodedBlobCache
// ---------------------------------------------------------------------------

#[test]
fn test_shared_rename_overlay_no_zombie_crc_guard_and_cross_handle_cache_gen() {
    use oifs::inode::CHUNK_SIZE_64K;
    use std::io::{Read, Seek, SeekFrom, Write};

    let dir = tempdir().unwrap();

    // 1. Multi-block same-parent rename (overlay + single generation bump)
    {
        let img = dir.path().join("rename_overlay.img");
        let vol = create_shared(&img, 16 * MB, false, SharedCoherenceMode::LocalFast);
        vol.mkdir("/rdir").unwrap();

        let pad = "p".repeat(118); // ~125B names -> 28 entries/block (4088B ODIR)
        let mut names = Vec::new();
        for i in 0..35usize {
            let name = format!("f_{i:02}_{pad}");
            let mut w = vol.create_write(&format!("/rdir/{name}")).unwrap();
            w.write_all(format!("val-{i}").as_bytes()).unwrap();
            w.commit().unwrap();
            names.push(name);
        }

        // Free one slot in block 0 so disk block 0 has room if overlay were bypassed.
        vol.remove(&format!("/rdir/{}", names[1])).unwrap();
        let gen_before = vol.stat("/rdir").unwrap().1.generation;

        // Same-parent rename overwriting a victim in block 1 must bump parent gen by 1 only.
        vol.rename(
            &format!("/rdir/{}", names[0]),
            &format!("/rdir/{}", names[34]),
        )
        .unwrap();
        assert_eq!(
            vol.stat("/rdir").unwrap().1.generation,
            gen_before + 1,
            "same-parent rename must bump parent generation exactly once"
        );
        assert!(vol.stat(&format!("/rdir/{}", names[0])).is_err());
        assert_eq!(
            vol.open_read(&format!("/rdir/{}", names[34]))
                .unwrap()
                .read_all()
                .unwrap(),
            b"val-0"
        );

        // Rename an entry from block 0 to a much longer name (forces `prepare_dir_insert`
        // fallback reading `overlay_blocks` instead of stale disk block 0).
        let long_dst = format!("longer_{}_{}", "z".repeat(200), 99);
        vol.rename(
            &format!("/rdir/{}", names[2]),
            &format!("/rdir/{long_dst}"),
        )
        .unwrap();
        assert!(vol.stat(&format!("/rdir/{}", names[2])).is_err());
        assert_eq!(
            vol.open_read(&format!("/rdir/{long_dst}"))
                .unwrap()
                .read_all()
                .unwrap(),
            b"val-2"
        );
        assert_eq!(vol.list_dir("/rdir").unwrap().len(), 33);
        assert_eq!(vol.reclaim_orphan_blocks().unwrap(), 0);
        drop(vol);

        let dm = open_dm(&img, false);
        let fsck = dm.verify_integrity().unwrap();
        assert!(fsck.is_clean, "verify_integrity failed: {fsck:?}");
    }

    // 2. Corrupted ODIR CRC32C must fail on write paths (never silently re-seal)
    {
        let img = dir.path().join("odir_crc_write_guard.img");
        let vol = create_shared(&img, 8 * MB, false, SharedCoherenceMode::LocalFast);
        vol.mkdir("/crcdir").unwrap();
        let mut w = vol.create_write("/crcdir/a.txt").unwrap();
        w.write_all(b"hello").unwrap();
        w.commit().unwrap();
        let dir_blk = vol.stat("/crcdir").unwrap().1.blocks[0];
        assert_ne!(dir_blk, 0);
        drop(vol);

        // Flip a byte inside `/crcdir`'s directory block payload.
        let mut f = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&img)
            .unwrap();
        let off = dir_blk * BLOCK_SIZE as u64 + 20;
        let mut b = [0u8; 1];
        f.seek(SeekFrom::Start(off)).unwrap();
        f.read_exact(&mut b).unwrap();
        b[0] ^= 0x5A;
        f.seek(SeekFrom::Start(off)).unwrap();
        f.write_all(&b).unwrap();
        f.sync_all().unwrap();
        drop(f);

        let vol = open_shared(&img, false, SharedCoherenceMode::LocalFast);
        assert!(
            vol.create_write("/crcdir/b.txt").is_err(),
            "prepare_dir_insert must reject corrupted ODIR block"
        );
        assert!(
            vol.remove("/crcdir/a.txt").is_err(),
            "prepare_dir_remove must reject corrupted ODIR block"
        );
        drop(vol);

        let dm = open_dm(&img, false);
        let scrub = dm.scrub().unwrap();
        assert!(!scrub.is_clean, "scrub must still detect corrupted ODIR block");
    }

    // 3. Cross-handle same-second Seekable 64K ChunkReadCache & DecodedBlobCache coherence
    {
        let img = dir.path().join("cross_handle_cache_gen.img");
        let vol_a = create_shared(&img, 16 * MB, false, SharedCoherenceMode::LocalFast);
        let vol_b = open_shared(&img, false, SharedCoherenceMode::LocalFast);

        // A. Seekable 64K incompressible chunk overwrite (same compressed_size & modified_at sec)
        let mut chunk0_v1 = vec![0u8; CHUNK_SIZE_64K];
        let mut chunk0_v2 = vec![0u8; CHUNK_SIZE_64K];
        fill_incompressible_chunk(&mut chunk0_v1, 0x1111_2222_3333_4444);
        fill_incompressible_chunk(&mut chunk0_v2, 0x5555_6666_7777_8888);
        let mut full_v1 = chunk0_v1.clone();
        full_v1.extend_from_slice(&vec![0xAB; CHUNK_SIZE_64K]);

        let mut ws = vol_a.create_write("/seek_gen.bin").unwrap();
        ws.set_compression(CompressionMode::Seekable {
            chunk_size: CHUNK_SIZE_64K as u32,
            level: 1,
        });
        ws.write_all(&full_v1).unwrap();
        ws.commit().unwrap();

        let mut buf = vec![0u8; CHUNK_SIZE_64K];
        assert_eq!(
            vol_b.open_read("/seek_gen.bin").unwrap().read_at(0, &mut buf).unwrap(),
            CHUNK_SIZE_64K
        );
        assert_eq!(buf, chunk0_v1);

        let mut ws2 = vol_a.open_write("/seek_gen.bin").unwrap();
        ws2.write_at(0, &chunk0_v2).unwrap();
        ws2.commit().unwrap();

        assert_eq!(
            vol_b.open_read("/seek_gen.bin").unwrap().read_at(0, &mut buf).unwrap(),
            CHUNK_SIZE_64K
        );
        assert_eq!(
            buf, chunk0_v2,
            "cross-handle ChunkReadCache served stale chunk on same-second overwrite"
        );

        // B. Non-seekable compressed file (DecodedBlobCache keyed by generation)
        let blob_v1 = vec![b'A'; 32 * 1024];
        let blob_v2 = vec![b'B'; 32 * 1024];
        let blob_v3 = vec![b'C'; 32 * 1024];
        let mut wb = vol_a.create_write("/blob_gen.bin").unwrap();
        wb.set_compression(CompressionMode::Always);
        wb.write_all(&blob_v1).unwrap();
        wb.commit().unwrap();

        let mut out = vec![0u8; 64];
        assert_eq!(
            vol_b.open_read("/blob_gen.bin").unwrap().read_at(0, &mut out).unwrap(),
            64
        );
        assert!(out.iter().all(|&x| x == b'A'));

        for data in [&blob_v2, &blob_v3] {
            let mut w = vol_a.open_write("/blob_gen.bin").unwrap();
            w.truncate(0).unwrap();
            w.write_all(data).unwrap();
            w.commit().unwrap();
        }
        assert_eq!(
            vol_b.open_read("/blob_gen.bin").unwrap().read_at(0, &mut out).unwrap(),
            64
        );
        assert!(
            out.iter().all(|&x| x == b'C'),
            "cross-handle DecodedBlobCache served stale payload after CoW reuse"
        );
    }
}

#[test]
fn test_reclaim_orphan_blocks_also_reclaims_orphan_inodes_and_blocks() {
    use std::io::{Read, Seek, SeekFrom, Write};
    use oifs::inode::{FileType, Inode};
    use oifs::inode_format::{INODE_SLOT_SIZE, encode_v2};

    let dir = tempdir().unwrap();
    let img = dir.path().join("reclaim_orphan_inodes.img");
    let vol = create_shared(&img, 4 * MB, false, SharedCoherenceMode::LocalFast);

    vol.mkdir("/sub").unwrap();
    let live_payload = vec![0x4Au8; 16 * 1024];
    {
        let mut w = vol.create_write("/live.bin").unwrap();
        w.write_all(&live_payload).unwrap();
        w.commit().unwrap();
    }
    {
        let mut w = vol.create_write("/sub/keep.txt").unwrap();
        w.write_all(b"keep-me").unwrap();
        w.commit().unwrap();
    }

    let sb = vol.superblock();
    let ib_off = sb.inode_bitmap_block * BLOCK_SIZE as u64;
    let db_off = sb.data_bitmap_block * BLOCK_SIZE as u64;
    let ib_bytes = (sb.inode_bitmap_blocks() as usize) * BLOCK_SIZE;
    let db_bytes = (sb.data_bitmap_blocks() as usize) * BLOCK_SIZE;
    let inode_limit = sb.usable_inode_count();
    let data_cap = sb.block_count - sb.data_block_start;
    assert!(inode_limit > 50 && data_cap > 200);

    let set_bit = |buf: &mut [u8], idx: u64, expect_free: bool| {
        let byte = (idx / 8) as usize;
        let bit = 1u8 << (idx % 8);
        if expect_free {
            assert_eq!(buf[byte] & bit, 0, "expected bit {idx} to be free");
        }
        buf[byte] |= bit;
    };
    let get_bit = |buf: &[u8], idx: u64| -> bool {
        let byte = (idx / 8) as usize;
        let bit = 1u8 << (idx % 8);
        (buf[byte] & bit) != 0
    };

    // Sub-case A: orphan inodes ONLY (0 orphan data blocks).
    let orphan_i1 = inode_limit - 10;
    let orphan_i2 = inode_limit - 9;
    {
        let mut f = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&img)
            .unwrap();
        let mut ib = vec![0u8; ib_bytes];
        f.seek(SeekFrom::Start(ib_off)).unwrap();
        f.read_exact(&mut ib).unwrap();
        set_bit(&mut ib, orphan_i1, true);
        set_bit(&mut ib, orphan_i2, true);
        f.seek(SeekFrom::Start(ib_off)).unwrap();
        f.write_all(&ib).unwrap();
        f.sync_data().unwrap();
    }

    assert_eq!(vol.reclaim_orphan_blocks().unwrap(), 0);
    {
        let mut f = std::fs::File::open(&img).unwrap();
        let mut ib = vec![0u8; ib_bytes];
        f.seek(SeekFrom::Start(ib_off)).unwrap();
        f.read_exact(&mut ib).unwrap();
        assert!(!get_bit(&ib, orphan_i1), "orphan inode bit 1 must be cleared");
        assert!(!get_bit(&ib, orphan_i2), "orphan inode bit 2 must be cleared");
    }

    // Verify clean integrity after Sub-case A.
    drop(vol);
    {
        let dm = open_dm(&img, false);
        let fsck = dm.verify_integrity().unwrap();
        assert!(fsck.is_clean, "Sub-case A fsck failed: {fsck:?}");
    }

    // Sub-case B: orphan inode referencing one orphan block + 2 standalone orphan data blocks.
    let vol = open_shared(&img, false, SharedCoherenceMode::LocalFast);
    let orphan_i3 = inode_limit - 8;
    let orphan_rels = [data_cap - 12, data_cap - 11, data_cap - 10];
    let orphan_ref_blk = sb.data_block_start + orphan_rels[0];
    {
        let mut f = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&img)
            .unwrap();
        let mut ib = vec![0u8; ib_bytes];
        f.seek(SeekFrom::Start(ib_off)).unwrap();
        f.read_exact(&mut ib).unwrap();
        set_bit(&mut ib, orphan_i3, true);
        f.seek(SeekFrom::Start(ib_off)).unwrap();
        f.write_all(&ib).unwrap();

        let mut db = vec![0u8; db_bytes];
        f.seek(SeekFrom::Start(db_off)).unwrap();
        f.read_exact(&mut db).unwrap();
        for &rel in &orphan_rels {
            set_bit(&mut db, rel, true);
        }
        f.seek(SeekFrom::Start(db_off)).unwrap();
        f.write_all(&db).unwrap();

        let mut fake_orphan = Inode::new(FileType::File);
        fake_orphan.size = BLOCK_SIZE as u64;
        fake_orphan.blocks[0] = orphan_ref_blk;
        let slot = encode_v2(&fake_orphan);
        let slot_off = sb.inode_table_block * BLOCK_SIZE as u64
            + orphan_i3 * INODE_SLOT_SIZE as u64;
        f.seek(SeekFrom::Start(slot_off)).unwrap();
        f.write_all(&slot).unwrap();
        f.sync_data().unwrap();
    }

    let reclaimed = vol.reclaim_orphan_blocks().unwrap();
    assert_eq!(reclaimed, 3, "must reclaim orphan inode's block plus standalone orphan blocks");
    assert_eq!(vol.reclaim_orphan_blocks().unwrap(), 0);
    {
        let mut f = std::fs::File::open(&img).unwrap();
        let mut ib = vec![0u8; ib_bytes];
        f.seek(SeekFrom::Start(ib_off)).unwrap();
        f.read_exact(&mut ib).unwrap();
        assert!(!get_bit(&ib, orphan_i3), "orphan inode bit 3 must be cleared");
    }

    assert_eq!(vol.open_read("/live.bin").unwrap().read_all().unwrap(), live_payload);
    assert_eq!(vol.open_read("/sub/keep.txt").unwrap().read_all().unwrap(), b"keep-me");
    {
        let mut w = vol.create_write("/sub/after.txt").unwrap();
        w.write_all(b"post-reclaim").unwrap();
        w.commit().unwrap();
    }
    assert_eq!(vol.open_read("/sub/after.txt").unwrap().read_all().unwrap(), b"post-reclaim");
    drop(vol);

    let dm = open_dm(&img, false);
    let fsck = dm.verify_integrity().unwrap();
    assert!(fsck.is_clean, "Sub-case B fsck failed: {fsck:?}");
}

#[test]
fn test_shared_seekable_64k_parallel_multi_chunk_read_plain_encrypted_and_sparse() {
    use oifs::inode::CHUNK_SIZE_64K;
    let dir = tempdir().unwrap();
    let total_chunks = 10usize;
    let tail_len = 13 * 1024usize;
    let total_len = (total_chunks - 1) * CHUNK_SIZE_64K + tail_len;

    // Mix compressible, incompressible, and sparse-zero hole chunks across 10 chunks.
    let mut expected = vec![0u8; total_len];
    for cidx in 0..total_chunks {
        let start = cidx * CHUNK_SIZE_64K;
        let len = (total_len - start).min(CHUNK_SIZE_64K);
        match cidx {
            // Chunk 2 & 5 stay all-zero (sparse hole).
            2 | 5 => {}
            // Incompressible chunks.
            1 | 4 | 7 => fill_incompressible_chunk(&mut expected[start..start + len], 0x9E37_79B9_7F4A_7C15 ^ cidx as u64),
            // Compressible chunks.
            _ => {
                let pat = b'A' + (cidx as u8);
                expected[start..start + len].fill(pat);
            }
        }
    }

    for encrypted in [false, true] {
        let label = if encrypted { "enc" } else { "plain" };
        let img = dir.path().join(format!("p06_par_seek_{label}.img"));
        let vol = create_shared(&img, 16 * MB, encrypted, SharedCoherenceMode::LocalFast);

        {
            let mut w = vol.create_write("/par_seek.bin").unwrap();
            w.set_compression(CompressionMode::Seekable {
                chunk_size: CHUNK_SIZE_64K as u32,
                level: 1,
            });
            w.write_all(&expected).unwrap();
            w.commit().unwrap();
        }

        // Cold handle: full read triggers parallel wave decoding of all 10 chunks.
        let vol_cold = open_shared(&img, encrypted, SharedCoherenceMode::LocalFast);
        let full = vol_cold.open_read("/par_seek.bin").unwrap().read_all().unwrap();
        assert_eq!(full.len(), expected.len(), "{label}: length mismatch");
        assert_eq!(full, expected, "{label}: cold full parallel read mismatch");

        // Fresh cold handle: unaligned cross-chunk sub-range covering chunks 0..=4.
        let vol_sub = open_shared(&img, encrypted, SharedCoherenceMode::LocalFast);
        let sub_off = 32 * 1024 + 777;
        let sub_len = 3 * CHUNK_SIZE_64K + 5555;
        let mut sub_buf = vec![0u8; sub_len];
        let r = vol_sub.open_read("/par_seek.bin").unwrap();
        assert_eq!(r.read_at(sub_off as u64, &mut sub_buf).unwrap(), sub_len);
        assert_eq!(
            sub_buf,
            expected[sub_off..sub_off + sub_len],
            "{label}: cold cross-chunk sub-range mismatch"
        );

        // Warm-hit + cold-miss mix on the same reader (chunks 0..=4 warm, 5..=9 cold).
        let mut tail_mix = vec![0u8; total_len - CHUNK_SIZE_64K];
        assert_eq!(
            r.read_at(CHUNK_SIZE_64K as u64, &mut tail_mix).unwrap(),
            tail_mix.len()
        );
        assert_eq!(
            tail_mix,
            expected[CHUNK_SIZE_64K..],
            "{label}: mixed cache-hit + parallel-miss read mismatch"
        );

        drop(r);
        drop(vol_sub);
        drop(vol_cold);
        drop(vol);

        let dm = open_dm(&img, encrypted);
        let fsck = dm.verify_integrity().unwrap();
        assert!(fsck.is_clean, "{label}: verify_integrity failed: {fsck:?}");
    }
}

#[test]
fn test_shared_large_image_multi_block_bitmap_dirty_writeback_and_reclaim() {
    use oifs::inode::CHUNK_SIZE_64K;
    use std::io::{Read, Seek, SeekFrom, Write};

    let dir = tempdir().unwrap();
    let img = dir.path().join("multi_bm_dirty.img");
    let vol = create_shared(&img, 260 * MB, false, SharedCoherenceMode::LocalFast);
    let sb = vol.superblock();
    assert!(
        sb.data_bitmap_blocks() >= 2,
        "expected multi-block data bitmap on 260 MiB image, got {}",
        sb.data_bitmap_blocks()
    );

    // 1. Single-phase small file write + xattr + rename + delete.
    let small_payload = vec![0x42u8; 4 * 1024];
    let mut w = vol.create_write("/small.bin").unwrap();
    w.write_all(&small_payload).unwrap();
    w.commit().unwrap();
    vol.set_xattr("/small.bin", "user.tag", b"v1", 0).unwrap();
    vol.rename("/small.bin", "/small_renamed.bin").unwrap();
    assert_eq!(
        vol.get_xattr("/small_renamed.bin", "user.tag").unwrap().as_deref(),
        Some(b"v1".as_slice())
    );
    vol.remove_xattr("/small_renamed.bin", "user.tag").unwrap();

    // 2. Two-phase large file write (> 64 KiB) + Seekable 64K partial write.
    let big_payload = vec![0x7Au8; 160 * 1024];
    let mut bw = vol.create_write("/big.bin").unwrap();
    bw.write_all(&big_payload).unwrap();
    bw.commit().unwrap();

    let mut sw = vol.create_write("/seek.bin").unwrap();
    sw.set_compression(CompressionMode::Seekable {
        chunk_size: CHUNK_SIZE_64K as u32,
        level: 1,
    });
    sw.write_all(&vec![0x11u8; 4 * CHUNK_SIZE_64K]).unwrap();
    sw.commit().unwrap();
    let patch = vec![0x99u8; 8 * 1024];
    vol.write_chunked_64k("/seek.bin", (CHUNK_SIZE_64K + 512) as u64, &patch, 1)
        .unwrap();

    // 3. Explicit SharedWriteBatch creating, renaming, and deleting files.
    let mut batch = vol.begin_write_batch();
    batch.mkdir(0, "sub");
    batch.create_file_with_data(0, "b1.bin", vec![0x55u8; 2048], CompressionMode::Never);
    batch.create_file_with_data(0, "b2.bin", vec![0x66u8; 80 * 1024], CompressionMode::Never);
    batch.commit().unwrap();

    // Verify all payloads before orphan injection.
    assert_eq!(vol.open_read("/small_renamed.bin").unwrap().read_all().unwrap(), small_payload);
    assert_eq!(vol.open_read("/big.bin").unwrap().read_all().unwrap(), big_payload);
    let mut got_patch = vec![0u8; patch.len()];
    assert_eq!(
        vol.open_read("/seek.bin")
            .unwrap()
            .read_at((CHUNK_SIZE_64K + 512) as u64, &mut got_patch)
            .unwrap(),
        patch.len()
    );
    assert_eq!(got_patch, patch);
    drop(vol);

    // 4. Inject an orphan allocated bit in data bitmap page #1 (rel = 32_768 + 5) and reclaim it.
    let orphan_rel = (BLOCK_SIZE * 8) + 5;
    let byte_off = sb.data_bitmap_block * BLOCK_SIZE as u64 + (orphan_rel / 8) as u64;
    {
        let mut f = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&img)
            .unwrap();
        let mut b = [0u8; 1];
        f.seek(SeekFrom::Start(byte_off)).unwrap();
        f.read_exact(&mut b).unwrap();
        assert_eq!(b[0] & (1 << (orphan_rel % 8)), 0, "expected target bit free");
        b[0] |= 1 << (orphan_rel % 8);
        f.seek(SeekFrom::Start(byte_off)).unwrap();
        f.write_all(&b).unwrap();
    }

    let vol2 = open_shared(&img, false, SharedCoherenceMode::LocalFast);
    assert_eq!(vol2.reclaim_orphan_blocks().unwrap(), 1);
    assert_eq!(vol2.reclaim_orphan_blocks().unwrap(), 0);
    drop(vol2);

    let dm = DiskManager::open_read_only(&img).unwrap();
    let fsck = dm.verify_integrity().unwrap();
    assert!(fsck.is_clean, "verify_integrity failed: {fsck:?}");
}
