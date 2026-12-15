use std::fs::{self, OpenOptions};
use std::io::Read;
use std::os::unix::fs::FileExt;
use std::path::Path;
use std::process::Command;

use oifs::disk::{CompressionMode, DefragMode, DiskManager, DiskManagerError, ResizeMethod, VacuumOptions};
use oifs::encryption::{EncryptionCipher, derive_key};
use oifs::ipc::{MasterInfo, get_master_info_path};
use oifs::journal::{JOURNAL_HEADER_LEN, JournalRing, JournalState, MetadataOp, encode_frame_with_epoch};
use oifs::keyslot::Argon2Params;
use oifs::session::{OifsSession, SessionError};
use oifs::storage::StorageMode;
use oifs::superblock::{
    FEATURE_FLAGS_LEN, FEATURE_FLAGS_OFFSET, FEATURE_INCOMPAT_METADATA_CRC, FeatureFlagsHeader,
    MASTER_FENCING_LEN, MASTER_FENCING_OFFSET, MasterFencingSlot, SuperBlock,
};
use tempfile::tempdir;

const MB: u64 = 1024 * 1024;

fn write_feature_flags_on_disk(
    path: &Path,
    password: Option<&str>,
    compat: u64,
    ro_compat: u64,
    incompat: u64,
) {
    let f = OpenOptions::new().read(true).write(true).open(path).unwrap();
    let mut blk0 = [0u8; 4096];
    f.read_exact_at(&mut blk0, 0).unwrap();
    let sb: SuperBlock = bincode::deserialize(&blk0).unwrap();
    let key = password.map(|pwd| {
        if let Ok(Some(table)) = oifs::keyslot::KeyslotTable::decode_from_block0(&blk0) {
            table.unwrap_dek_with_password(pwd).unwrap()
        } else {
            derive_key(pwd, &sb.encryption_salt).unwrap()
        }
    });
    let ff = FeatureFlagsHeader::new(compat, ro_compat, incompat);
    let encoded = ff.encode_into_slice(&sb, key.as_ref());
    f.write_all_at(&encoded, FEATURE_FLAGS_OFFSET as u64).unwrap();
    f.sync_all().unwrap();
}

fn overwrite_fencing_slot_on_disk(path: &Path, password: Option<&str>, new_epoch: u64) {
    let f = OpenOptions::new().read(true).write(true).open(path).unwrap();
    let mut blk0 = [0u8; 4096];
    f.read_exact_at(&mut blk0, 0).unwrap();
    let sb: SuperBlock = bincode::deserialize(&blk0).unwrap();
    let key = password.map(|pwd| {
        if let Ok(Some(table)) = oifs::keyslot::KeyslotTable::decode_from_block0(&blk0) {
            table.unwrap_dek_with_password(pwd).unwrap()
        } else {
            derive_key(pwd, &sb.encryption_salt).unwrap()
        }
    });
    let slot = MasterFencingSlot::new(new_epoch, 1_777_777_777_777, *b"NEWMASTR");
    let raw = slot.encode_into_slice(&sb, key.as_ref());
    f.write_all_at(&raw, MASTER_FENCING_OFFSET as u64).unwrap();
    f.sync_all().unwrap();
}

#[test]
fn test_block0_feature_flags_compat_ro_compat_incompat_plain_and_encrypted() {
    let dir = tempdir().unwrap();

    for (label, pwd, mode) in [
        ("plain_fileio", None, StorageMode::FileIo),
        ("plain_mmap", None, StorageMode::Mmap),
        ("enc_fileio", Some("D1Feat#2026"), StorageMode::FileIo),
        ("enc_mmap", Some("D1Feat#2026"), StorageMode::Mmap),
    ] {
        let img = dir.path().join(format!("{label}.img"));
        let fid = {
            let dm = if let Some(pw) = pwd {
                DiskManager::open_with_options_and_argon2(
                    &img,
                    4 * MB,
                    Some(pw),
                    true,
                    mode,
                    EncryptionCipher::Aes256Gcm,
                    Argon2Params::new(512, 1, 1).unwrap(),
                )
                .unwrap()
            } else {
                DiskManager::open_with_options(&img, 4 * MB, None, false, mode).unwrap()
            };
            assert_eq!(
                dm.feature_flags(),
                FeatureFlagsHeader::new(0, 0, FEATURE_INCOMPAT_METADATA_CRC)
            );
            assert_eq!(dm.master_epoch(), 1);
            let root = dm.superblock().root_inode;
            let fid = dm
                .create_file_with_data(root, "hello.txt", b"world", CompressionMode::Never)
                .unwrap();
            dm.flush().unwrap();
            fid
        };

        // 1. Unknown `compat_flags` mounts read-write cleanly and increments `master_epoch`.
        write_feature_flags_on_disk(&img, pwd, 1 << 7, 0, FEATURE_INCOMPAT_METADATA_CRC);
        {
            let dm = if let Some(pw) = pwd {
                DiskManager::open_with_options_and_argon2(
                    &img,
                    0,
                    Some(pw),
                    false,
                    mode,
                    EncryptionCipher::Aes256Gcm,
                    Argon2Params::new(512, 1, 1).unwrap(),
                )
                .unwrap()
            } else {
                DiskManager::open_with_options(&img, 0, None, false, mode).unwrap()
            };
            assert!(!dm.is_read_only());
            assert_eq!(dm.feature_flags().compat_flags, 1 << 7);
            assert_eq!(dm.master_epoch(), 2);
            assert_eq!(dm.read_data(fid).unwrap(), b"world");
            let root = dm.superblock().root_inode;
            dm.create_file_with_data(root, "compat_ok.txt", b"123", CompressionMode::Never)
                .unwrap();
            dm.flush().unwrap();
        }

        // 2. Unknown `ro_compat_flags` downgrades open automatically to strict read-only (0 disk writes).
        write_feature_flags_on_disk(&img, pwd, 1 << 7, 1 << 3, FEATURE_INCOMPAT_METADATA_CRC);
        let before_ro_compat = fs::read(&img).unwrap();
        {
            let dm = if let Some(pw) = pwd {
                DiskManager::open_with_options_and_argon2(
                    &img,
                    0,
                    Some(pw),
                    false,
                    mode,
                    EncryptionCipher::Aes256Gcm,
                    Argon2Params::new(512, 1, 1).unwrap(),
                )
                .unwrap()
            } else {
                DiskManager::open_with_options(&img, 0, None, false, mode).unwrap()
            };
            assert!(dm.is_read_only(), "{label}: ro_compat must force read_only");
            assert_eq!(dm.master_epoch(), 2, "read-only downgrade must not promote epoch");
            assert_eq!(dm.read_data(fid).unwrap(), b"world");
            let root = dm.superblock().root_inode;
            assert!(matches!(
                dm.create_file(root, "blocked.txt"),
                Err(DiskManagerError::ReadOnly)
            ));
        }
        assert_eq!(
            fs::read(&img).unwrap(),
            before_ro_compat,
            "{label}: ro_compat forced read-only mount must issue zero disk writes"
        );

        // 3. Unknown `incompat_flags` fails closed on both RW and RO mounts.
        write_feature_flags_on_disk(
            &img,
            pwd,
            0,
            0,
            FEATURE_INCOMPAT_METADATA_CRC | (1 << 4),
        );
        let rw_err = if let Some(pw) = pwd {
            DiskManager::open_with_options_and_argon2(
                &img,
                0,
                Some(pw),
                false,
                mode,
                EncryptionCipher::Aes256Gcm,
                Argon2Params::new(512, 1, 1).unwrap(),
            )
            .err()
            .unwrap()
        } else {
            DiskManager::open_with_options(&img, 0, None, false, mode)
                .err()
                .unwrap()
        };
        assert!(matches!(
            rw_err,
            DiskManagerError::IncompatibleFeatures {
                unknown_incompat
            } if unknown_incompat == (1 << 4)
        ));
        let ro_err = DiskManager::open_read_only_with_storage_mode(&img, pwd, mode)
            .err()
            .unwrap();
        assert!(matches!(
            ro_err,
            DiskManagerError::IncompatibleFeatures {
                unknown_incompat
            } if unknown_incompat == (1 << 4)
        ));

        // 4. Tampering with `[128..192)` header fails cleanly (CRC32C or MAC).
        write_feature_flags_on_disk(&img, pwd, 1 << 2, 0, FEATURE_INCOMPAT_METADATA_CRC);
        {
            let f = OpenOptions::new().read(true).write(true).open(&img).unwrap();
            let mut blk0 = [0u8; 4096];
            f.read_exact_at(&mut blk0, 0).unwrap();
            let tamper_off = if pwd.is_some() {
                FEATURE_FLAGS_OFFSET + 48
            } else {
                FEATURE_FLAGS_OFFSET + 10
            };
            blk0[tamper_off] ^= 0x40;
            f.write_all_at(&blk0, 0).unwrap();
            f.sync_all().unwrap();
        }
        let tamper_err = DiskManager::open_read_only_with_storage_mode(&img, pwd, mode)
            .err()
            .unwrap();
        if pwd.is_some() {
            assert!(matches!(tamper_err, DiskManagerError::DecryptionFailed));
        } else {
            assert!(matches!(
                tamper_err,
                DiskManagerError::CorruptedSuperblock(_)
            ));
        }

        // Confirm `[128..192)` matches exact 64B constant span.
        assert_eq!(FEATURE_FLAGS_LEN, 64);
        assert_eq!(MASTER_FENCING_LEN, 64);
    }
}

#[test]
fn test_block0_extensions_preserved_across_grow_shrink_migrate_defrag_and_passwd() {
    let dir = tempdir().unwrap();

    // 1. Plain image: resize grow/shrink, vacuum relayout, defrag Safe & InPlace
    let plain_img = dir.path().join("preserve_plain.img");
    {
        let dm = DiskManager::open_file_io_journaled(&plain_img, 4 * MB).unwrap();
        let root = dm.superblock().root_inode;
        dm.create_file_with_data(root, "a.bin", &vec![0xAB; 64 * 1024], CompressionMode::Never)
            .unwrap();
        dm.flush().unwrap();
    }
    write_feature_flags_on_disk(&plain_img, None, 0xCAFE, 0, FEATURE_INCOMPAT_METADATA_CRC);
    {
        let dm = DiskManager::open_file_io_journaled(&plain_img, 0).unwrap();
        assert_eq!(dm.master_epoch(), 2);
        let grow = dm.resize(8 * MB).unwrap();
        assert_eq!(grow.method, ResizeMethod::InPlace);
        dm.defragment(plain_img.to_str().unwrap(), DefragMode::InPlace, None)
            .unwrap();
        let safe_out = dir.path().join("preserve_plain_safe.img");
        dm.defragment(
            plain_img.to_str().unwrap(),
            DefragMode::Safe,
            Some(safe_out.to_str().unwrap()),
        )
        .unwrap();
        let shrink = dm.resize(4 * MB).unwrap();
        assert_eq!(shrink.method, ResizeMethod::InPlace);
        let vac = dm
            .vacuum(VacuumOptions {
                min_image_bytes: 2 * MB,
                min_headroom_bytes: 256 * 1024,
                headroom_percent: 10,
                allow_relayout: true,
            })
            .unwrap();
        assert!(vac.bytes_after < 8 * MB);
        assert_eq!(dm.feature_flags().compat_flags, 0xCAFE);
        assert_eq!(dm.master_epoch(), 2);
    }
    {
        let dm_reopen = DiskManager::open_read_only_with_storage_mode(&plain_img, None, StorageMode::FileIo)
            .unwrap();
        assert_eq!(dm_reopen.feature_flags().compat_flags, 0xCAFE);
        assert_eq!(dm_reopen.master_epoch(), 2);
    }

    // 2. Encrypted image: resize + change_password keeps `[128..256)` signed against new SuperBlock
    let enc_img = dir.path().join("preserve_enc.img");
    {
        let dm = DiskManager::open_with_options_and_argon2(
            &enc_img,
            6 * MB,
            Some("OldPw#1"),
            true,
            StorageMode::FileIo,
            EncryptionCipher::Aes256Gcm,
            Argon2Params::new(512, 1, 1).unwrap(),
        )
        .unwrap();
        let root = dm.superblock().root_inode;
        dm.create_file_with_data(root, "sec.txt", b"secret-payload", CompressionMode::Auto)
            .unwrap();
    }
    write_feature_flags_on_disk(&enc_img, Some("OldPw#1"), 0xBEEF, 0, FEATURE_INCOMPAT_METADATA_CRC);
    {
        let dm = DiskManager::open_with_options_and_argon2(
            &enc_img,
            0,
            Some("OldPw#1"),
            false,
            StorageMode::FileIo,
            EncryptionCipher::Aes256Gcm,
            Argon2Params::new(512, 1, 1).unwrap(),
        )
        .unwrap();
        dm.resize(8 * MB).unwrap();
        dm.change_password_with_params("OldPw#1", "NewPw#2", Argon2Params::new(512, 1, 1).unwrap())
            .unwrap();
        assert_eq!(dm.feature_flags().compat_flags, 0xBEEF);
        assert_eq!(dm.master_epoch(), 2);
    }
    {
        let dm_ro = DiskManager::open_read_only_with_storage_mode(
            &enc_img,
            Some("NewPw#2"),
            StorageMode::FileIo,
        )
        .unwrap();
        assert_eq!(dm_ro.feature_flags().compat_flags, 0xBEEF);
        assert_eq!(dm_ro.master_epoch(), 2);
        let fid = dm_ro.resolve_path("/sec.txt").unwrap();
        assert_eq!(dm_ro.read_data(fid).unwrap(), b"secret-payload");
    }

    // 3. AtomicRelayout across the 128 MiB single-bitmap boundary preserves Block 0 extensions
    let relayout_img = dir.path().join("relayout_132m.img");
    {
        let dm = DiskManager::open_file_io_journaled(&relayout_img, 120 * MB).unwrap();
        let root = dm.superblock().root_inode;
        dm.create_file_with_data(root, "keep.txt", b"across-relayout", CompressionMode::Never)
            .unwrap();
    }
    write_feature_flags_on_disk(&relayout_img, None, 0x1234_5678, 0, 0);
    {
        let dm = DiskManager::open_file_io_journaled(&relayout_img, 0).unwrap();
        let stats = dm.resize(136 * MB).unwrap();
        assert_eq!(stats.method, ResizeMethod::AtomicRelayout);
        assert_eq!(dm.feature_flags().compat_flags, 0x1234_5678);
        assert_eq!(dm.master_epoch(), 2);
    }
    {
        let dm_check = DiskManager::open_read_only(&relayout_img).unwrap();
        assert_eq!(dm_check.feature_flags().compat_flags, 0x1234_5678);
        assert_eq!(dm_check.master_epoch(), 2);
        let fid = dm_check.resolve_path("/keep.txt").unwrap();
        assert_eq!(dm_check.read_data(fid).unwrap(), b"across-relayout");
    }
}

#[test]
fn test_zombie_writer_fencing_blocks_writes_wal_and_drop_clobber_mmap_and_file_io() {
    let dir = tempdir().unwrap();

    for (label, mode) in [
        ("zombie_fileio", StorageMode::FileIo),
        ("zombie_mmap", StorageMode::Mmap),
    ] {
        let img = dir.path().join(format!("{label}.img"));
        let anchor_id;
        let epoch_a;
        {
            let dm_zombie =
                DiskManager::open_with_options(&img, 8 * MB, None, true, mode).unwrap();
            dm_zombie.set_durability_mode(oifs::disk::DurabilityMode::Strict);
            let root = dm_zombie.superblock().root_inode;
            anchor_id = dm_zombie
                .create_file_with_data(root, "anchor.txt", b"v1-clean", CompressionMode::Never)
                .unwrap();
            dm_zombie.flush().unwrap();
            epoch_a = dm_zombie.master_epoch();
            assert_eq!(epoch_a, 1);

            // Simulate Node B winning takeover on shared storage by advancing Block 0 epoch -> 2.
            overwrite_fencing_slot_on_disk(&img, None, epoch_a + 1);

            assert!(dm_zombie.is_fenced(), "{label}: is_fenced must report true");
            let root = dm_zombie.superblock().root_inode;
            assert!(matches!(
                dm_zombie.verify_master_fencing(),
                Err(DiskManagerError::StaleMasterEpoch { expected: 1, found: 2 })
            ));
            assert!(matches!(
                dm_zombie.create_file(root, "zombie.txt"),
                Err(DiskManagerError::StaleMasterEpoch { expected: 1, found: 2 })
            ));
            assert!(matches!(
                dm_zombie.write_data(anchor_id, 0, b"clobber!", CompressionMode::Never),
                Err(DiskManagerError::StaleMasterEpoch { expected: 1, found: 2 })
            ));
            assert!(matches!(
                dm_zombie.truncate(anchor_id, 2),
                Err(DiskManagerError::StaleMasterEpoch { expected: 1, found: 2 })
            ));
            assert!(matches!(
                dm_zombie.rename(root, "anchor.txt", root, "zombie_renamed.txt"),
                Err(DiskManagerError::StaleMasterEpoch { expected: 1, found: 2 })
            ));
            assert!(matches!(
                dm_zombie.set_xattr(anchor_id, "user.z", b"bad", 0),
                Err(DiskManagerError::StaleMasterEpoch { expected: 1, found: 2 })
            ));
            assert!(matches!(
                dm_zombie.flush(),
                Err(DiskManagerError::StaleMasterEpoch { expected: 1, found: 2 })
            ));

            // Dropping the fenced-out zombie must NOT flush dirty buffers or clobber Block 0.
            drop(dm_zombie);
        }

        let reopened = DiskManager::open_with_options(&img, 0, None, true, mode).unwrap();
        assert_eq!(reopened.master_epoch(), epoch_a + 2);
        let report = reopened.verify_integrity().unwrap();
        assert!(report.is_clean, "{label}: fsck errors: {report:?}");
        let root = reopened.superblock().root_inode;
        assert!(reopened.lookup(root, "zombie.txt").is_err());
        assert_eq!(reopened.read_data(anchor_id).unwrap(), b"v1-clean");
        assert_eq!(reopened.get_xattr(anchor_id, "user.z").unwrap(), None);
    }
}

#[test]
fn test_wal_recovery_ignores_stale_epoch_zombie_frames() {
    let dir = tempdir().unwrap();
    let img = dir.path().join("wal_epoch_filter.img");

    // Mount once -> epoch 1, twice -> epoch 2, third -> epoch 3.
    {
        let dm = DiskManager::open_file_io_journaled(&img, 4 * MB).unwrap();
        dm.flush().unwrap();
    }
    {
        let dm = DiskManager::open_file_io_journaled(&img, 0).unwrap();
        dm.flush().unwrap();
    }
    let sb = {
        let dm = DiskManager::open_file_io_journaled(&img, 0).unwrap();
        assert_eq!(dm.master_epoch(), 3);
        dm.flush().unwrap();
        dm.superblock()
    };

    // Plant one stale epoch-2 frame (claiming an unallocated block bit) and one legitimate
    // epoch-3 frame updating root inode mtime cleanly inside the WAL ring.
    let mut img_bytes = fs::read(&img).unwrap();
    let j_start = sb.journal_header_block() as usize * 4096;
    let j_end = j_start + oifs::journal::JOURNAL_RESERVED_BLOCKS as usize * 4096;
    let ring_slice = &mut img_bytes[j_start..j_end];

    let cur_state = JournalState::decode(&ring_slice[..JOURNAL_HEADER_LEN]).unwrap();
    let stale_op = MetadataOp::SetDataBitmap {
        block_id: sb.data_block_start + 50,
        allocated: true,
    };
    let mut root_inode_bytes = [0u8; 256];
    let root_off = sb.inode_table_block as usize * 4096;
    root_inode_bytes.copy_from_slice(&img_bytes[root_off..root_off + 256]);
    // Decode root inode cleanly and modify `modified_at` so valid epoch-3 WAL redo is observable.
    let mut root_inode = oifs::inode_format::decode_v2(&root_inode_bytes).unwrap();
    root_inode.modified_at = 1_999_888_777;
    let post_root = oifs::inode_format::encode_v2(&root_inode);
    let valid_op = MetadataOp::WriteInode {
        inode_id: 0,
        inode_bytes: Box::new(post_root),
    };

    let f_stale = encode_frame_with_epoch(cur_state.tx_seq + 1, 2, &[stale_op]);
    let f_valid = encode_frame_with_epoch(cur_state.tx_seq + 2, 3, &[valid_op]);

    let ring_data_off = 4096usize;
    let pos0 = ring_data_off;
    let pos1 = pos0 + f_stale.len();
    let pos2 = pos1 + f_valid.len();
    img_bytes[j_start + pos0..j_start + pos1].copy_from_slice(&f_stale);
    img_bytes[j_start + pos1..j_start + pos2].copy_from_slice(&f_valid);
    let new_state = JournalState {
        head: (pos2 - ring_data_off) as u64,
        tail: 0,
        tx_seq: cur_state.tx_seq + 2,
        cleanly_unmounted: false,
    };
    img_bytes[j_start..j_start + JOURNAL_HEADER_LEN].copy_from_slice(&new_state.encode());
    fs::write(&img, &img_bytes).unwrap();

    // Ensure `JournalRing::open` + `DiskManager::open` skips epoch-2 and applies epoch-3.
    let mut verify_ring_buf = img_bytes[j_start..j_end].to_vec();
    let ring = JournalRing::open(&mut verify_ring_buf, 4096).unwrap();
    assert_eq!(ring.pending_transactions(), 2);

    let recovered = DiskManager::open_file_io_journaled(&img, 0).unwrap();
    assert_eq!(recovered.master_epoch(), 4);
    assert_eq!(recovered.read_inode(0).unwrap().modified_at, 1_999_888_777);
    let report = recovered.verify_integrity().unwrap();
    assert!(
        report.is_clean,
        "stale zombie bitmap op must have been ignored: {report:?}",
    );
    assert_eq!(
        recovered.analyze_fragmentation().unwrap().used_blocks,
        1,
        "only root directory block should be allocated"
    );
}

#[test]
fn test_per_ofd_lock_survives_same_process_close_and_blocks_double_open() {
    if let Ok(target) = std::env::var("OIFS_D1_LOCK_CHILD_IMG") {
        let err = DiskManager::open(Path::new(&target), 0)
            .err()
            .expect("child process must fail to lock held image");
        assert!(matches!(err, DiskManagerError::Locking(_)));
        return;
    }

    let dir = tempdir().unwrap();
    let img = dir.path().join("per_ofd_lock.img");
    let dm1 = DiskManager::open(&img, 4 * MB).unwrap();

    // Simulate an unrelated module or C++ library inside the SAME process opening and closing
    // another FD to the same image file. Under legacy POSIX `fcntl(F_SETLK)`, `close()`
    // silently dropped `dm1`'s lock; under per-OFD locks (`flock` / `F_OFD_SETLK`), it stays intact.
    {
        let mut other = fs::File::open(&img).unwrap();
        let mut probe = [0u8; 32];
        other.read_exact(&mut probe).unwrap();
        drop(other);
    }

    let same_proc_res = DiskManager::open(&img, 0);
    assert!(
        matches!(same_proc_res, Err(DiskManagerError::Locking(_))),
        "same-process double RW open must fail with Locking after unrelated close()"
    );

    let exe = std::env::current_exe().unwrap();
    let status = Command::new(exe)
        .args([
            "--exact",
            "test_per_ofd_lock_survives_same_process_close_and_blocks_double_open",
        ])
        .env("OIFS_D1_LOCK_CHILD_IMG", &img)
        .status()
        .unwrap();
    assert!(status.success(), "child process lock probe failed");

    drop(dm1);
    let dm2 = DiskManager::open(&img, 0).unwrap();
    assert_eq!(dm2.master_epoch(), 2);
}

#[test]
fn test_network_ipc_master_epoch_rendezvous_fencing_and_safe_drop() {
    let dir = tempdir().unwrap();
    let img = dir.path().join("net_fencing.img");

    let master = OifsSession::open_network(&img, 8 * MB, None).unwrap();
    assert!(master.is_direct());
    assert_eq!(master.master_epoch(), 1);

    let master_file = get_master_info_path(&img);
    let info: MasterInfo = serde_json::from_str(&fs::read_to_string(&master_file).unwrap()).unwrap();
    assert_eq!(info.master_epoch, 1);

    let proxy = OifsSession::open_network(&img, 0, None).unwrap();
    assert!(!proxy.is_direct());
    assert_eq!(proxy.master_epoch(), 1);

    let root = proxy.resolve_path(".").unwrap();
    let fid = proxy.create_file(root, "p1.txt").unwrap();
    proxy
        .write_data(fid, 0, b"before-fencing", CompressionMode::Never)
        .unwrap();

    // Advance Block 0 epoch behind the Master's back to simulate a network split / takeover.
    overwrite_fencing_slot_on_disk(&img, None, 2);

    let proxy_err = proxy
        .create_file(root, "stale_from_proxy.txt")
        .expect_err("fenced master must reject mutating Fenced RPC from proxy");
    assert!(
        matches!(
            proxy_err,
            SessionError::DiskManager(DiskManagerError::StaleMasterEpoch {
                expected: 1,
                found: 2
            })
        ),
        "expected StaleMasterEpoch(1 -> 2), got {proxy_err:?}"
    );

    // Overwrite `.image.master` as if a new Master B published its own rendezvous token, then
    // drop the old Master A: Master A must NOT unlink Master B's `.image.master`.
    let replacement = MasterInfo {
        addr: "127.0.0.1:1".to_string(),
        pid: 4242,
        auth_token: "11".repeat(32),
        master_epoch: 2,
    };
    fs::write(&master_file, serde_json::to_string(&replacement).unwrap()).unwrap();
    drop(proxy);
    drop(master);
    assert!(
        master_file.exists(),
        "stale Master A drop must not delete newer Master B's rendezvous file"
    );
    let surviving: MasterInfo =
        serde_json::from_str(&fs::read_to_string(&master_file).unwrap()).unwrap();
    assert_eq!(surviving.pid, 4242);
    assert_eq!(surviving.master_epoch, 2);
}

#[test]
fn test_ofd_lock_drop_unlocks_immediately_across_concurrent_fork() {
    use std::process::Stdio;
    use std::sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    };

    struct JoinOnDrop {
        stop: Arc<AtomicBool>,
        handle: Option<std::thread::JoinHandle<()>>,
    }
    impl Drop for JoinOnDrop {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::Release);
            if let Some(h) = self.handle.take() {
                let _ = h.join();
            }
        }
    }

    let dir = tempdir().unwrap();
    let img = dir.path().join("concurrent_fork_ofd.img");
    let exe = std::env::current_exe().unwrap();

    // Seed initial image before hammering reopen cycles under concurrent child spawns.
    {
        let dm = DiskManager::open_journaled(&img, 4 * MB).unwrap();
        let root = dm.superblock().root_inode;
        dm.create_file_with_data(root, "seed.txt", b"ofd-unlock-check", CompressionMode::Never)
            .unwrap();
        dm.flush().unwrap();
    }

    let stop = Arc::new(AtomicBool::new(false));
    let stop_bg = Arc::clone(&stop);
    let spawner = std::thread::spawn(move || {
        while !stop_bg.load(Ordering::Acquire) {
            let status = Command::new(&exe)
                .arg("--list")
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
            if status.is_err() {
                break;
            }
        }
    });
    let _join_guard = JoinOnDrop {
        stop,
        handle: Some(spawner),
    };

    // Give the background thread a moment to enter active fork/execve cycles.
    std::thread::sleep(std::time::Duration::from_millis(20));

    let mut expected_epoch = 1u64;
    for round in 0..16u64 {
        let mode = if round % 2 == 0 {
            StorageMode::Mmap
        } else {
            StorageMode::FileIo
        };
        let dm = DiskManager::open_with_options(&img, 0, None, false, mode)
            .expect("drop must immediately release OFD lock even under concurrent fork/execve");
        expected_epoch += 1;
        assert_eq!(dm.master_epoch(), expected_epoch);
        drop(dm);

        // Immediately exercise RO shared -> drop -> next RW reopen under concurrent fork/execve.
        if round % 4 == 0 {
            let ro = DiskManager::open_read_only_with_storage_mode(&img, None, mode)
                .expect("RO shared open must immediately succeed after RW drop");
            assert!(ro.is_read_only());
            drop(ro);
        }
    }
}
