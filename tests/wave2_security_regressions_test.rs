//! Wave 2 security & robustness regression tests covering W2-7 through W2-17.

use oifs::BLOCK_SIZE;
use oifs::disk::{CompressionMode, DiskManager, SpliceOptions, SpliceTrimMode};
use oifs::encryption::{ENCRYPTION_SCHEME_AES256_GCM_V3, EncryptionCipher, unlock_key_from_block0};
use oifs::journal::{JOURNAL_RING_BLOCKS, JournalRing};
use oifs::keyslot::{Argon2Params, KeyslotTable, MAX_IPC_ARGON2_TOTAL_MEM_ITER_KIB};
use std::io::Write;
use std::process::{Command, Stdio};
use tempfile::tempdir;

#[test]
fn test_w2_persist_superblock_zeroes_removed_keyslot_residue() {
    let dir = tempdir().unwrap();
    let img = dir.path().join("keyslot_zero_pad.img");
    let params = Argon2Params::new(64, 1, 1).unwrap();
    let dm = DiskManager::open_with_options_and_argon2(
        &img,
        4 * 1024 * 1024,
        Some("pw1"),
        false,
        oifs::storage::StorageMode::Mmap,
        EncryptionCipher::Aes256Gcm,
        params,
    )
    .unwrap();
    let slot2 = dm.add_password_keyslot("pw2", params).unwrap();
    dm.flush().unwrap();

    // Removing the second slot shrinks the compact KeyslotTable; Block 0 trailing bytes
    // past the shorter table MUST be zeroed instead of retaining old slot residue.
    dm.remove_keyslot(slot2).unwrap();
    dm.flush().unwrap();
    drop(dm);

    let disk = std::fs::read(&img).unwrap();
    let table = KeyslotTable::decode_from_block0(&disk[..BLOCK_SIZE])
        .unwrap()
        .expect("keyslot table present");
    let table_len = table.encode_compact().unwrap().len();
    let tail_start = oifs::keyslot::KEYSLOT_BLOCK_OFFSET + table_len;
    assert!(
        disk[tail_start..BLOCK_SIZE].iter().all(|&b| b == 0),
        "trailing Block 0 bytes after keyslot shrink must be all zeros"
    );
}

#[test]
fn test_w2_unlock_key_from_block0_enforces_header_mac_on_all_paths() {
    let dir = tempdir().unwrap();
    let img = dir.path().join("unlock_mac.img");
    let pw = "mac-check-pass";
    let params = Argon2Params::new(64, 1, 1).unwrap();
    let dm = DiskManager::open_with_options_and_argon2(
        &img,
        4 * 1024 * 1024,
        Some(pw),
        false,
        oifs::storage::StorageMode::Mmap,
        EncryptionCipher::Aes256Gcm,
        params,
    )
    .unwrap();
    let sb = dm.superblock();
    assert_eq!(sb.encryption_version, ENCRYPTION_SCHEME_AES256_GCM_V3);
    drop(dm);

    let blk0 = &std::fs::read(&img).unwrap()[..BLOCK_SIZE];
    // 1. Keyslot path rejects tampered SuperBlock header_mac.
    let mut bad_sb = sb;
    bad_sb.header_mac[0] ^= 0xFF;
    assert!(unlock_key_from_block0(blk0, &bad_sb, pw).is_err());

    // 2. Direct-KDF path (empty Block 0 tail with no keyslot table) ALSO enforces header_mac for v3.
    let mut no_keyslot_blk0 = vec![0u8; BLOCK_SIZE];
    let sb_bytes = bincode::serialize(&sb).unwrap();
    no_keyslot_blk0[..sb_bytes.len()].copy_from_slice(&sb_bytes);

    let mut direct_v3_bad_mac = sb;
    direct_v3_bad_mac.header_mac = [0u8; 32];
    assert!(
        unlock_key_from_block0(&no_keyslot_blk0, &direct_v3_bad_mac, pw).is_err(),
        "direct-KDF unlock on v3 must reject zero/missing header_mac"
    );

    let mut direct_v3_wrong_mac = sb;
    direct_v3_wrong_mac.header_mac[7] ^= 0x01;
    assert!(
        unlock_key_from_block0(&no_keyslot_blk0, &direct_v3_wrong_mac, pw).is_err(),
        "direct-KDF unlock on v3 must reject tampered header_mac"
    );
}

#[test]
fn test_w2_journal_rejects_out_of_bounds_head_and_tail() {
    let bs = BLOCK_SIZE as u64;
    let ring_bytes = JOURNAL_RING_BLOCKS * bs;
    let mut region = vec![0u8; ((1 + JOURNAL_RING_BLOCKS) * bs) as usize];
    {
        let _ring = JournalRing::create(&mut region, bs).unwrap();
    }

    // Craft out-of-bounds head (= ring_bytes) in journal header bytes [12..20)
    region[12..20].copy_from_slice(&ring_bytes.to_le_bytes());
    assert!(
        JournalRing::open(&mut region, bs).is_err(),
        "out-of-bounds head >= ring_bytes must be rejected"
    );

    // Reset head=0 and craft out-of-bounds tail (= u64::MAX) in bytes [20..28)
    region[12..20].copy_from_slice(&0u64.to_le_bytes());
    region[20..28].copy_from_slice(&u64::MAX.to_le_bytes());
    assert!(
        JournalRing::open(&mut region, bs).is_err(),
        "out-of-bounds tail >= ring_bytes must be rejected"
    );
}

#[test]
fn test_w2_transfer_collapse_and_splice_sparse_file_no_oom() {
    let dir = tempdir().unwrap();
    let src_img = dir.path().join("sparse_src.img");
    let dst_img = dir.path().join("sparse_dst.img");
    let src_dm = DiskManager::open_journaled(&src_img, 16 * 1024 * 1024).unwrap();
    let dst_dm = DiskManager::open_journaled(&dst_img, 16 * 1024 * 1024).unwrap();

    // 1 GiB logical sparse file with two 4 KiB blocks written (256 MiB+ sparse gap in between).
    let root = src_dm.superblock().root_inode;
    let src_id = src_dm.create_file(root, "huge_sparse.bin").unwrap();
    let off_tail = 512u64 * 1024 * 1024;
    src_dm
        .write_data(src_id, 0, b"HEAD-4K", CompressionMode::Never)
        .unwrap();
    src_dm
        .write_data(src_id, off_tail, b"TAIL-MARKER", CompressionMode::Never)
        .unwrap();
    src_dm.flush().unwrap();

    let dst_root = dst_dm.superblock().root_inode;
    let dst_id = dst_dm.create_file(dst_root, "out.bin").unwrap();

    // Splice + CollapseRange across a 256 MiB aligned sparse region must complete rapidly
    // without allocating `vec![false; num_units]` / `vec![0u64; total_units]` dense tables.
    let collapse_off = 4096u64;
    let collapse_len = 256u64 * 1024 * 1024;
    let started = std::time::Instant::now();
    let stats = src_dm
        .splice_range_to(
            src_id,
            collapse_off,
            &dst_dm,
            dst_id,
            0,
            collapse_len,
            SpliceOptions {
                trim_mode: SpliceTrimMode::CollapseRange,
            },
        )
        .unwrap();
    assert!(
        started.elapsed() < std::time::Duration::from_secs(5),
        "sparse splice/collapse took too long: {:?}",
        started.elapsed()
    );
    assert_eq!(stats.bytes_spliced, collapse_len);

    // Source logical size shrunk by 256 MiB and TAIL-MARKER shifted to offset 256 MiB.
    let shifted_off = off_tail - collapse_len;
    let mut tail_buf = [0u8; 11];
    assert_eq!(src_dm.read_at(src_id, shifted_off, &mut tail_buf).unwrap(), 11);
    assert_eq!(&tail_buf, b"TAIL-MARKER");

    let mut head_buf = [0u8; 7];
    assert_eq!(src_dm.read_at(src_id, 0, &mut head_buf).unwrap(), 7);
    assert_eq!(&head_buf, b"HEAD-4K");
}

#[test]
fn test_w2_ipc_keyslot_argon2_cumulative_budget_blocks_amplification() {
    let dir = tempdir().unwrap();
    let img = dir.path().join("amp_slots.img");
    let small = Argon2Params::new(64, 1, 1).unwrap();
    let dm = DiskManager::open_with_options_and_argon2(
        &img,
        4 * 1024 * 1024,
        Some("real-pw"),
        false,
        oifs::storage::StorageMode::Mmap,
        EncryptionCipher::Aes256Gcm,
        small,
    )
    .unwrap();
    let sb = dm.superblock();
    let table =
        KeyslotTable::new_with_password(&generate_dummy_key(), &sb, "slot0", small).unwrap();

    // Construct compact KeyslotTable bytes with 8 heavy (1 GiB, t=32) Argon2id slots.
    let compact = table.encode_compact().unwrap();
    // Duplicate slot 0 TLV payload 8 times after modifying slot_id + params (1 Mi KiB, t=32)
    let hdr_len = 48usize;
    let tlv_len = 6 + 100usize;
    assert_eq!(compact.len(), hdr_len + tlv_len);
    let mut base_tlv = compact[hdr_len..hdr_len + tlv_len].to_vec();
    // Argon2idPassword TLV payload layout:
    // [slot_id:2][kind:1][flags:1][len:2] | [salt:16][m_cost:4][t_cost:4][p_cost:4][nonce:24][wrapped:48]
    base_tlv[6 + 16..6 + 20].copy_from_slice(&1_048_576u32.to_le_bytes());
    base_tlv[6 + 20..6 + 24].copy_from_slice(&32u32.to_le_bytes());
    base_tlv[6 + 24..6 + 28].copy_from_slice(&1u32.to_le_bytes());

    let mut crafted = vec![0u8; hdr_len + 8 * tlv_len];
    let crafted_len = crafted.len() as u16;
    crafted[..hdr_len].copy_from_slice(&compact[..hdr_len]);
    crafted[12] = 8; // count = 8
    crafted[14..16].copy_from_slice(&crafted_len.to_le_bytes());
    for idx in 0..8usize {
        let mut t = base_tlv.clone();
        t[0..2].copy_from_slice(&((idx as u16) + 1).to_le_bytes());
        crafted[hdr_len + idx * tlv_len..hdr_len + (idx + 1) * tlv_len].copy_from_slice(&t);
    }

    let decoded = KeyslotTable::decode_from_region(&crafted)
        .unwrap()
        .expect("8 heavy slots decode cleanly");
    let started = std::time::Instant::now();
    let err = decoded
        .unwrap_dek_with_password_bounded("wrong-pw", MAX_IPC_ARGON2_TOTAL_MEM_ITER_KIB)
        .unwrap_err();
    assert!(matches!(
        err,
        oifs::encryption::EncryptionError::KeyDerivationFailed
    ));
    assert!(
        started.elapsed() < std::time::Duration::from_millis(200),
        "cumulative budget must reject 8 x 1 GiB x t=32 before running KDF"
    );
}

fn generate_dummy_key() -> oifs::encryption::EncryptionKey {
    oifs::encryption::derive_key("dummy", &[7u8; 16]).unwrap()
}

#[test]
fn test_w2_cli_dict_train_output_0600_and_refuses_symlink() {
    use std::os::unix::fs::{PermissionsExt, symlink};

    let bin = env!("CARGO_BIN_EXE_oifs");
    let dir = tempdir().unwrap();
    let img = dir.path().join("dict_sec.img");
    let img_str = img.to_str().unwrap();

    let dm = DiskManager::open(&img, 4 * 1024 * 1024).unwrap();
    let root = dm.superblock().root_inode;
    for i in 0..16 {
        let sample = format!("{{\"record\":{i},\"service\":\"oifs-security-audit\",\"status\":\"ok\",\"region\":\"ap-east-1\"}}");
        dm.create_file_with_data(
            root,
            &format!("sample_{i}.json"),
            sample.as_bytes(),
            CompressionMode::Never,
        )
        .unwrap();
    }
    dm.flush().unwrap();
    drop(dm);

    // 1. Dictionary output file must have strict 0600 permissions.
    let dict_out = dir.path().join("trained.zdict");
    let out1 = Command::new(bin)
        .args([
            "-i",
            img_str,
            "dict",
            "train",
            "--dir",
            "/",
            "--output",
            dict_out.to_str().unwrap(),
            "--max-size",
            "1024",
        ])
        .output()
        .unwrap();
    assert!(
        out1.status.success(),
        "dict train failed: {}",
        String::from_utf8_lossy(&out1.stderr)
    );
    let mode = std::fs::metadata(&dict_out).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o600, "trained dictionary must be 0600, got {mode:o}");

    // 2. Output pointing to a symlink MUST fail and leave victim intact.
    let victim = dir.path().join("victim.txt");
    std::fs::write(&victim, b"untouched").unwrap();
    let sym_out = dir.path().join("sym.zdict");
    symlink(&victim, &sym_out).unwrap();
    let out2 = Command::new(bin)
        .args([
            "-i",
            img_str,
            "dict",
            "train",
            "--dir",
            "/",
            "--output",
            sym_out.to_str().unwrap(),
            "--max-size",
            "1024",
        ])
        .output()
        .unwrap();
    assert!(!out2.status.success(), "dict train must refuse symlink output");
    assert_eq!(std::fs::read(&victim).unwrap(), b"untouched");
}

#[test]
fn test_w2_cli_password_file_fd_and_passwd_json_without_argv() {
    let bin = env!("CARGO_BIN_EXE_oifs");
    let dir = tempdir().unwrap();
    let img = dir.path().join("cli_pw_file_fd.img");
    let img_str = img.to_str().unwrap();

    let pw1_file = dir.path().join("pw1.txt");
    let pw2_file = dir.path().join("pw2.txt");
    std::fs::write(&pw1_file, b"FilePass#One1!\n").unwrap();
    std::fs::write(&pw2_file, b"FilePass#Two2!\r\n").unwrap();

    // 1. Encrypted create via `--password-file` (zero argv password).
    let c_out = Command::new(bin)
        .args([
            "--json",
            "--password-file",
            pw1_file.to_str().unwrap(),
            "-i",
            img_str,
            "create",
            "--size",
            "4",
            "--encrypt",
            "--argon2-mem-kib",
            "64",
            "--argon2-time",
            "1",
            "--argon2-lanes",
            "1",
        ])
        .output()
        .unwrap();
    assert!(
        c_out.status.success(),
        "create with --password-file failed: {}",
        String::from_utf8_lossy(&c_out.stderr)
    );

    // 2. Open/info via `--password-fd 0` piping secret via stdin (fd 0).
    let mut fd_cmd = Command::new(bin)
        .args(["--json", "--password-fd", "0", "-i", img_str, "info"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    {
        let stdin = fd_cmd.stdin.as_mut().unwrap();
        stdin.write_all(b"FilePass#One1!\n").unwrap();
    }
    let fd_out = fd_cmd.wait_with_output().unwrap();
    assert!(
        fd_out.status.success(),
        "info with --password-fd 0 failed: {}",
        String::from_utf8_lossy(&fd_out.stderr)
    );

    // 3. `passwd --json` using --password-file + --new-password-file (no argv passwords).
    let p_out = Command::new(bin)
        .args([
            "--json",
            "--password-file",
            pw1_file.to_str().unwrap(),
            "-i",
            img_str,
            "passwd",
            "--new-password-file",
            pw2_file.to_str().unwrap(),
            "--argon2-mem-kib",
            "64",
            "--argon2-time",
            "1",
            "--argon2-lanes",
            "1",
        ])
        .output()
        .unwrap();
    assert!(
        p_out.status.success(),
        "passwd via password files failed: {}",
        String::from_utf8_lossy(&p_out.stderr)
    );

    // 4. Verify `OIFS_PASSWORD` + `OIFS_NEW_PASSWORD` in `--json` mode also works without argv.
    let env_out = Command::new(bin)
        .args([
            "--json",
            "-i",
            img_str,
            "passwd",
            "--argon2-mem-kib",
            "64",
            "--argon2-time",
            "1",
            "--argon2-lanes",
            "1",
        ])
        .env("OIFS_PASSWORD", "FilePass#Two2!")
        .env("OIFS_NEW_PASSWORD", "EnvPass#Three3!")
        .output()
        .unwrap();
    assert!(
        env_out.status.success(),
        "passwd via OIFS_NEW_PASSWORD env failed: {}",
        String::from_utf8_lossy(&env_out.stderr)
    );

    let verify_out = Command::new(bin)
        .args(["--json", "-i", img_str, "info"])
        .env("OIFS_PASSWORD", "EnvPass#Three3!")
        .output()
        .unwrap();
    assert!(verify_out.status.success());
}

#[test]
fn test_w2_list_dir_rejects_cross_linked_directory_blocks() {
    let dir = tempdir().unwrap();
    let img = dir.path().join("xlinked_dir.img");
    let dm = DiskManager::open(&img, 4 * 1024 * 1024).unwrap();
    let root = dm.superblock().root_inode;
    let sub = dm.create_directory(root, "sub").unwrap();

    // Fill `sub` so it spans at least 2 directory blocks.
    for i in 0..100 {
        dm.create_file(sub, &format!("entry_long_filename_{i:04}.txt"))
            .unwrap();
    }
    let mut sub_inode = dm.read_inode(sub).unwrap();
    assert_ne!(sub_inode.blocks[0], 0);
    assert_ne!(sub_inode.blocks[1], 0);
    // Point logical dir block 2 at the same physical block as block 0 (cross-linked cycle).
    sub_inode.blocks[2] = sub_inode.blocks[0];
    sub_inode.size = (3 * BLOCK_SIZE) as u64;
    dm.write_inode(sub, &sub_inode).unwrap();
    dm.flush().unwrap();
    drop(dm);

    let dm = DiskManager::open(&img, 0).unwrap();
    let err = dm.list_dir(sub).expect_err("cross-linked directory blocks must be rejected");
    assert!(
        err.to_string().contains("Cross-linked directory block"),
        "unexpected error: {err}"
    );
}
