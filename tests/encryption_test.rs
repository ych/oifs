use oifs::disk::{CompressionMode, DiskManager};
use std::fs;
use tempfile::TempDir;

#[test]
fn test_create_encrypted_filesystem() {
    let temp_dir = TempDir::new().unwrap();
    let image_path = temp_dir.path().join("encrypted.img");

    // Create encrypted filesystem
    let password = "test_password_123";
    let size = 10 * 1024 * 1024; // 10MB

    let dm = DiskManager::create_encrypted(&image_path, size, password).unwrap();

    // Verify superblock has encryption enabled
    let sb = dm.superblock();
    assert!(sb.encrypted, "Superblock should have encrypted flag set");
    assert_ne!(sb.encryption_salt, [0u8; 16], "Salt should be non-zero");
    assert_eq!(
        sb.encryption_version,
        oifs::encryption::ENCRYPTION_SCHEME_AES256_GCM_V3,
        "New images default to the v3 XAES-256-GCM + AES-256-GCM-SIV encryption scheme"
    );
}

#[test]
fn test_encrypted_write_read_roundtrip() {
    let temp_dir = TempDir::new().unwrap();
    let image_path = temp_dir.path().join("encrypted.img");

    let password = "secure_password";
    let size = 10 * 1024 * 1024;

    // Create encrypted filesystem
    let dm = DiskManager::create_encrypted(&image_path, size, password).unwrap();

    // Create a file
    let root_inode = dm.superblock().root_inode;
    let file_inode = dm.create_file(root_inode, "secret.txt").unwrap();

    // Write encrypted data
    let plaintext = b"This is secret data that should be encrypted!";
    dm.write_data(file_inode, 0, plaintext, CompressionMode::Never)
        .unwrap();

    // Read back and verify
    let decrypted = dm.read_data(file_inode).unwrap();
    assert_eq!(decrypted, plaintext, "Decrypted data should match original");

    // Verify the inode is marked as encrypted
    let inode = dm.read_inode(file_inode).unwrap();
    assert!(inode.encrypted, "Inode should be marked as encrypted");
    assert_ne!(
        inode.encryption_nonce, [0u8; 24],
        "Nonce should be non-zero"
    );
}

#[test]
fn test_wrong_password_fails() {
    let temp_dir = TempDir::new().unwrap();
    let image_path = temp_dir.path().join("encrypted.img");

    let correct_password = "correct_password";
    let wrong_password = "wrong_password";
    let size = 10 * 1024 * 1024;

    // Create encrypted filesystem with correct password
    let file_inode;
    {
        let dm = DiskManager::create_encrypted(&image_path, size, correct_password).unwrap();
        let root_inode = dm.superblock().root_inode;
        file_inode = dm.create_file(root_inode, "file.txt").unwrap();
        dm.write_data(file_inode, 0, b"secret", CompressionMode::Never)
            .unwrap();
    }

    // Try to open with wrong password: authenticated mount must reject immediately with DecryptionFailed
    assert!(matches!(
        DiskManager::open_with_password(&image_path, 0, Some(wrong_password)),
        Err(oifs::disk::DiskManagerError::DecryptionFailed)
    ));
    assert!(matches!(
        DiskManager::open_read_only_with_password(&image_path, Some(wrong_password)),
        Err(oifs::disk::DiskManagerError::DecryptionFailed)
    ));
}

#[test]
fn test_encryption_with_compression() {
    let temp_dir = TempDir::new().unwrap();
    let image_path = temp_dir.path().join("encrypted.img");

    let password = "compress_and_encrypt";
    let size = 10 * 1024 * 1024;

    let dm = DiskManager::create_encrypted(&image_path, size, password).unwrap();
    let root_inode = dm.superblock().root_inode;
    let file_inode = dm.create_file(root_inode, "compressible.txt").unwrap();

    // Create highly compressible data (10KB of repeated pattern)
    let plaintext = vec![b'A'; 10 * 1024];

    // Write with compression enabled
    dm.write_data(file_inode, 0, &plaintext, CompressionMode::Always)
        .unwrap();

    // Verify inode shows both compression and encryption
    let inode = dm.read_inode(file_inode).unwrap();
    assert!(inode.encrypted, "File should be encrypted");
    assert!(inode.compressed_size > 0, "File should be compressed");
    assert_eq!(
        inode.size,
        plaintext.len() as u64,
        "Logical size should match original"
    );

    // Read back and verify
    let decrypted = dm.read_data(file_inode).unwrap();
    assert_eq!(
        decrypted, plaintext,
        "Decrypted+decompressed data should match original"
    );
}

#[test]
fn test_multiple_files_unique_nonces() {
    let temp_dir = TempDir::new().unwrap();
    let image_path = temp_dir.path().join("encrypted.img");

    let password = "multi_file_test";
    let size = 10 * 1024 * 1024;

    let dm = DiskManager::create_encrypted(&image_path, size, password).unwrap();
    let root_inode = dm.superblock().root_inode;

    // Create multiple files
    let mut nonces = Vec::new();
    for i in 0..5 {
        let filename = format!("file{}.txt", i);
        let file_inode = dm.create_file(root_inode, &filename).unwrap();
        dm.write_data(file_inode, 0, b"data", CompressionMode::Never)
            .unwrap();

        let inode = dm.read_inode(file_inode).unwrap();
        nonces.push(inode.encryption_nonce);
    }

    // Verify all nonces are unique
    for i in 0..nonces.len() {
        for j in (i + 1)..nonces.len() {
            assert_ne!(
                nonces[i], nonces[j],
                "Nonces should be unique for different files"
            );
        }
    }
}

#[test]
fn test_cannot_open_encrypted_without_password() {
    let temp_dir = TempDir::new().unwrap();
    let image_path = temp_dir.path().join("encrypted.img");

    let password = "required_password";
    let size = 10 * 1024 * 1024;

    // Create encrypted filesystem
    {
        let _dm = DiskManager::create_encrypted(&image_path, size, password).unwrap();
    }

    // Try to open without password using regular open()
    let result = DiskManager::open(&image_path, 0);
    assert!(
        result.is_err(),
        "Opening encrypted filesystem without password should fail"
    );

    // Verify it's specifically a PasswordRequired error
    match result {
        Err(oifs::disk::DiskManagerError::PasswordRequired) => {
            // Expected error
        }
        _ => panic!("Expected PasswordRequired error"),
    }
}

#[test]
fn test_data_is_actually_encrypted_on_disk() {
    let temp_dir = TempDir::new().unwrap();
    let image_path = temp_dir.path().join("encrypted.img");

    let password = "encryption_test";
    let size = 10 * 1024 * 1024;
    let plaintext = b"VERY_DISTINCTIVE_SECRET_TEXT_THAT_SHOULD_NOT_APPEAR_IN_RAW_DISK";

    let secret_filename = "VERY_DISTINCTIVE_SECRET_FILENAME_XYZ12345.TXT";

    // Create encrypted filesystem and write data
    {
        let dm = DiskManager::create_encrypted(&image_path, size, password).unwrap();
        let root_inode = dm.superblock().root_inode;
        let file_inode = dm.create_file(root_inode, secret_filename).unwrap();
        dm.write_data(file_inode, 0, plaintext, CompressionMode::Never)
            .unwrap();
    }

    // Read raw disk image
    let raw_disk = fs::read(&image_path).unwrap();

    // Convert plaintext to string for searching
    let plaintext_str = String::from_utf8_lossy(plaintext);
    let raw_disk_str = String::from_utf8_lossy(&raw_disk);

    // Verify plaintext data does NOT appear in raw disk
    assert!(
        !raw_disk_str.contains(plaintext_str.as_ref()),
        "Plaintext should not be visible in raw disk image - data is not encrypted!"
    );

    // Verify filename does NOT appear in raw disk (Option 2: Filename Encryption)
    assert!(
        !raw_disk_str.contains(secret_filename),
        "Filename should not be visible in raw disk image - filename is not encrypted!"
    );

    // Verify we can still read it correctly with password
    // Need to reopen the file since we closed it above
    let dm = DiskManager::open_with_password(&image_path, size, Some(password)).unwrap();
    let root_inode = dm.superblock().root_inode;
    let file_inode = dm.lookup(root_inode, secret_filename).unwrap();
    let decrypted = dm.read_data(file_inode).unwrap();
    assert_eq!(
        decrypted, plaintext,
        "Should be able to decrypt with correct password"
    );
}

#[test]
fn test_unencrypted_filesystem_still_works() {
    let temp_dir = TempDir::new().unwrap();
    let image_path = temp_dir.path().join("unencrypted.img");

    let size = 10 * 1024 * 1024;

    // Create normal (unencrypted) filesystem
    let dm = DiskManager::open(&image_path, size).unwrap();

    // Verify superblock shows not encrypted
    let sb = dm.superblock();
    assert!(!sb.encrypted, "Superblock should not have encrypted flag");

    // Write and read data normally
    let root_inode = sb.root_inode;
    let file_inode = dm.create_file(root_inode, "normal.txt").unwrap();
    let data = b"Normal unencrypted data";
    dm.write_data(file_inode, 0, data, CompressionMode::Never)
        .unwrap();

    let read_data = dm.read_data(file_inode).unwrap();
    assert_eq!(read_data, data);

    // Verify inode is not marked as encrypted
    let inode = dm.read_inode(file_inode).unwrap();
    assert!(!inode.encrypted, "Inode should not be encrypted");
}

#[test]
fn test_encrypted_compressed_append() {
    let temp_dir = TempDir::new().unwrap();
    let image_path = temp_dir.path().join("enc_append.img");
    let size = 10 * 1024 * 1024;
    let password = "append_secret_pwd";

    let dm = DiskManager::create_encrypted(&image_path, size, password).unwrap();
    let root_inode = dm.superblock().root_inode;
    let file_inode = dm.create_file(root_inode, "encrypted_log.txt").unwrap();

    // 1. Initial write with compression + encryption
    dm.write_data(
        file_inode,
        0,
        b"Part 1: Encrypted initial\n",
        CompressionMode::Always,
    )
    .unwrap();

    // 2. Append to compressed + encrypted file
    dm.write_data(
        file_inode,
        26,
        b"Part 2: Encrypted appended\n",
        CompressionMode::Always,
    )
    .unwrap();

    // 3. Read back and verify
    let read_back = dm.read_data(file_inode).unwrap();
    assert_eq!(
        read_back,
        b"Part 1: Encrypted initial\nPart 2: Encrypted appended\n"
    );
}

fn patch_image_bytes(path: &std::path::Path, offset: u64, bytes: &[u8]) {
    use std::io::{Seek, SeekFrom, Write};
    let mut f = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(path)
        .unwrap();
    f.seek(SeekFrom::Start(offset)).unwrap();
    f.write_all(bytes).unwrap();
}

fn recompute_inode_v3_crc(path: &std::path::Path, slot_offset: u64) {
    use oifs::inode_format::{
        INODE_SLOT_SIZE, INODE_V2_CRC32C_OFFSET, INODE_V2_RECORD_VERSION_GENERATION,
        INODE_V2_RECORD_VERSION_OFFSET, INODE_V2_RECORD_VERSION_XATTR, INODE_V2_XATTR_BLOCK_OFFSET,
        INODE_V4_RESERVED_START, INODE_V5_RESERVED_START,
    };
    use std::io::{Read, Seek, SeekFrom};

    let mut f = fs::OpenOptions::new().read(true).open(path).unwrap();
    f.seek(SeekFrom::Start(slot_offset)).unwrap();
    let mut slot = [0u8; INODE_SLOT_SIZE];
    f.read_exact(&mut slot).unwrap();
    let crc = match slot[INODE_V2_RECORD_VERSION_OFFSET] {
        INODE_V2_RECORD_VERSION_GENERATION => {
            let mut covered = [0u8; INODE_V2_CRC32C_OFFSET + 16];
            covered[..INODE_V2_CRC32C_OFFSET].copy_from_slice(&slot[..INODE_V2_CRC32C_OFFSET]);
            covered[INODE_V2_CRC32C_OFFSET..]
                .copy_from_slice(&slot[INODE_V2_XATTR_BLOCK_OFFSET..INODE_V5_RESERVED_START]);
            oifs::journal::crc32c(&covered)
        }
        INODE_V2_RECORD_VERSION_XATTR => {
            let mut covered = [0u8; INODE_V2_CRC32C_OFFSET + 8];
            covered[..INODE_V2_CRC32C_OFFSET].copy_from_slice(&slot[..INODE_V2_CRC32C_OFFSET]);
            covered[INODE_V2_CRC32C_OFFSET..]
                .copy_from_slice(&slot[INODE_V2_XATTR_BLOCK_OFFSET..INODE_V4_RESERVED_START]);
            oifs::journal::crc32c(&covered)
        }
        _ => oifs::journal::crc32c(&slot[..INODE_V2_CRC32C_OFFSET]),
    };
    patch_image_bytes(
        path,
        slot_offset + INODE_V2_CRC32C_OFFSET as u64,
        &crc.to_le_bytes(),
    );
}

#[test]
fn test_encrypted_image_rejects_unencrypted_inode_injection() {
    let temp_dir = TempDir::new().unwrap();
    let image_path = temp_dir.path().join("inject_inode.img");
    let size = 8 * 1024 * 1024;
    let password = "strong_password";

    let (itb, raw_ino, raw_blk, seek_ino);
    {
        let dm = DiskManager::create_encrypted(&image_path, size, password).unwrap();
        let root = dm.superblock().root_inode;

        raw_ino = dm.create_file(root, "genuine.txt").unwrap();
        dm.write_data(raw_ino, 0, b"genuine secret", CompressionMode::Never)
            .unwrap();

        seek_ino = dm.create_file(root, "seekable.bin").unwrap();
        dm.write_data(
            seek_ino,
            0,
            &vec![0x5Au8; 128 * 1024],
            CompressionMode::Seekable {
                chunk_size: 65536,
                level: 1,
            },
        )
        .unwrap();

        itb = dm.superblock().inode_table_block;
        raw_blk = dm.read_inode(raw_ino).unwrap().blocks[0];
        dm.flush().unwrap();
    }

    // Tamper raw file inode: clear `encrypted` byte (offset 129), write plaintext into its block,
    // and recompute the unkeyed v3 CRC32C ([171..175)) as an active disk attacker could, so reads
    // exercise the `!inode.encrypted` -> `DecryptionFailed` guard rather than failing on ChecksumMismatch.
    let raw_slot = itb * 4096 + raw_ino * 256;
    let payload = b"ATTACKER CONTROLLED";
    patch_image_bytes(&image_path, raw_blk * 4096, payload);
    patch_image_bytes(
        &image_path,
        raw_slot + 1,
        &(payload.len() as u64).to_le_bytes(),
    );
    patch_image_bytes(&image_path, raw_slot + 9, &0u64.to_le_bytes());
    patch_image_bytes(&image_path, raw_slot + 129, &[0]);
    recompute_inode_v3_crc(&image_path, raw_slot);

    // Tamper seekable file inode: clear `encrypted` byte (offset 129) and recompute v3 CRC32C.
    let seek_slot = itb * 4096 + seek_ino * 256;
    patch_image_bytes(&image_path, seek_slot + 129, &[0]);
    recompute_inode_v3_crc(&image_path, seek_slot);

    let dm = DiskManager::open_with_password(&image_path, 0, Some(password)).unwrap();

    // Both full read and positional read must reject the unencrypted inode.
    assert!(
        matches!(
            dm.read_data(raw_ino),
            Err(oifs::DiskManagerError::DecryptionFailed)
        ),
        "read_data must reject unencrypted file on an encrypted image"
    );
    let mut buf = [0u8; 32];
    assert!(
        matches!(
            dm.read_at(raw_ino, 0, &mut buf),
            Err(oifs::DiskManagerError::DecryptionFailed)
        ),
        "read_at must reject unencrypted file on an encrypted image"
    );

    // Seekable read_data and read_at must also reject the unencrypted inode.
    assert!(
        matches!(
            dm.read_data(seek_ino),
            Err(oifs::DiskManagerError::DecryptionFailed)
        ),
        "seekable read_data must reject unencrypted file on an encrypted image"
    );
    assert!(
        matches!(
            dm.read_at(seek_ino, 0, &mut buf),
            Err(oifs::DiskManagerError::DecryptionFailed)
        ),
        "seekable read_at must reject unencrypted file on an encrypted image"
    );
}

#[test]
fn test_encrypted_image_rejects_plaintext_directory_entry_injection() {
    let temp_dir = TempDir::new().unwrap();
    let image_path = temp_dir.path().join("inject_dir.img");
    let size = 8 * 1024 * 1024;
    let password = "strong_password";

    let (dir_blk, genuine_ino);
    {
        let dm = DiskManager::create_encrypted(&image_path, size, password).unwrap();
        let root = dm.superblock().root_inode;
        genuine_ino = dm.create_file(root, "real.txt").unwrap();
        dm.write_data(genuine_ino, 0, b"real", CompressionMode::Never)
            .unwrap();
        dir_blk = dm.read_inode(root).unwrap().blocks[0];
        dm.flush().unwrap();
    }

    // Append an unauthenticated plaintext directory entry "injected.txt" directly into root's dir block
    // (updating the unkeyed `ODIR` CRC32C trailer as an unauthenticated storage attacker would).
    let mut img = fs::read(&image_path).unwrap();
    let blk_off = (dir_blk * 4096) as usize;
    let has_odir = &img[blk_off + oifs::directory::DIR_TRAILER_OFFSET
        ..blk_off + oifs::directory::DIR_TRAILER_OFFSET + 4]
        == oifs::directory::DIR_BLOCK_MAGIC.as_slice();
    let data_limit = if has_odir {
        oifs::directory::DIR_BLOCK_DATA_LIMIT_CRC
    } else {
        4096
    };
    let insert_off = oifs::directory::find_insert_offset_in_block(&img[blk_off..blk_off + data_limit]);
    let injected = oifs::directory::DirectoryEntry {
        inode: genuine_ino,
        hash: oifs::directory::hash_filename("injected.txt"),
        name: "injected.txt".to_string(),
    };
    let mut encoded = Vec::new();
    injected.serialize_into(&mut encoded).unwrap();
    img[blk_off + insert_off..blk_off + insert_off + encoded.len()].copy_from_slice(&encoded);
    if has_odir {
        oifs::directory::seal_dir_block(&mut img[blk_off..blk_off + 4096]);
    }
    patch_image_bytes(&image_path, blk_off as u64, &img[blk_off..blk_off + 4096]);

    let dm = DiskManager::open_with_password(&image_path, 0, Some(password)).unwrap();
    let root = dm.superblock().root_inode;

    // Plaintext entry must not be found by lookup, delete_file, or list_dir.
    assert!(
        dm.lookup(root, "injected.txt").is_err(),
        "lookup must reject plaintext directory entry on encrypted image"
    );
    assert!(
        dm.delete_file(root, "injected.txt").is_err(),
        "delete_file must reject plaintext directory entry on encrypted image"
    );
    let listed: Vec<String> = dm
        .list_dir(root)
        .unwrap()
        .into_iter()
        .map(|e| e.name)
        .collect();
    assert_eq!(listed, vec!["real.txt".to_string()]);
}

#[test]
fn test_password_rejected_when_superblock_encrypted_flag_downgraded() {
    let temp_dir = TempDir::new().unwrap();
    let image_path = temp_dir.path().join("downgrade.img");
    let size = 8 * 1024 * 1024;
    let password = "strong_password";

    {
        let _dm = DiskManager::create_encrypted(&image_path, size, password).unwrap();
    }

    // 1. Flipping only `encrypted` (byte 64) leaves `encryption_version == 2` inconsistent,
    //    which SuperBlock::validate rejects immediately as CorruptedSuperblock.
    patch_image_bytes(&image_path, 64, &[0]);
    let res = DiskManager::open_with_password(&image_path, 0, Some(password));
    assert!(
        matches!(res, Err(oifs::DiskManagerError::CorruptedSuperblock(_))),
        "inconsistent encrypted=false with non-zero encryption_version must fail validation"
    );

    // 2. If an attacker zeroes `encryption_version` (byte 81) while `header_mac` is still
    //    non-zero, SuperBlock::validate rejects it as CorruptedSuperblock for both callers.
    patch_image_bytes(&image_path, 81, &[0]);
    assert!(matches!(
        DiskManager::open_with_password(&image_path, 0, Some(password)),
        Err(oifs::DiskManagerError::CorruptedSuperblock(_))
    ));
    assert!(matches!(
        DiskManager::open(&image_path, 0),
        Err(oifs::DiskManagerError::CorruptedSuperblock(_))
    ));

    // 3. Even if an attacker also zeroes `header_mac` (bytes 94..126) to make the
    //    superblock look like a clean unencrypted image, open_with_password must refuse
    //    with NotEncrypted instead of silently writing plaintext.
    patch_image_bytes(&image_path, 94, &[0u8; 32]);
    let res = DiskManager::open_with_password(&image_path, 0, Some(password));
    assert!(
        matches!(res, Err(oifs::DiskManagerError::NotEncrypted)),
        "open_with_password must refuse to open a downgraded/unencrypted image with a password"
    );
}

#[test]
fn test_open_with_password_on_new_path_creates_encrypted_image() {
    let temp_dir = TempDir::new().unwrap();
    let image_path = temp_dir.path().join("new_with_password.img");
    let size = 8 * 1024 * 1024;
    let password = "brand_new_password";

    {
        let dm = DiskManager::open_with_password(&image_path, size, Some(password)).unwrap();
        assert!(
            dm.is_encrypted(),
            "open_with_password on a new path must create an encrypted image"
        );
        let root = dm.superblock().root_inode;
        let ino = dm.create_file(root, "secret_file.txt").unwrap();
        dm.write_data(ino, 0, b"TOP_SECRET_PAYLOAD_12345", CompressionMode::Never)
            .unwrap();
        dm.flush().unwrap();
    }

    let raw = fs::read(&image_path).unwrap();
    assert!(
        !raw.windows(24).any(|w| w == b"TOP_SECRET_PAYLOAD_12345"),
        "Payload must not appear in plaintext on disk"
    );
    assert!(
        !raw.windows(15).any(|w| w == b"secret_file.txt"),
        "Filename must not appear in plaintext on disk"
    );

    // Reopening with the same password succeeds and returns the original data.
    let dm = DiskManager::open_with_password(&image_path, 0, Some(password)).unwrap();
    let ino = dm.lookup(0, "secret_file.txt").unwrap();
    assert_eq!(dm.read_data(ino).unwrap(), b"TOP_SECRET_PAYLOAD_12345");
}

#[cfg(unix)]
#[test]
fn test_new_image_has_owner_only_permissions_and_create_encrypted_refuses_symlink() {
    use std::os::unix::fs::{PermissionsExt, symlink};

    let temp_dir = TempDir::new().unwrap();
    let plain_img = temp_dir.path().join("plain_0600.img");
    let enc_img = temp_dir.path().join("enc_0600.img");

    {
        let _dm = DiskManager::open(&plain_img, 4 * 1024 * 1024).unwrap();
        let _edm = DiskManager::create_encrypted(&enc_img, 4 * 1024 * 1024, "pw").unwrap();
    }

    let plain_mode = fs::metadata(&plain_img).unwrap().permissions().mode() & 0o777;
    let enc_mode = fs::metadata(&enc_img).unwrap().permissions().mode() & 0o777;
    assert_eq!(plain_mode, 0o600, "plain image must be created 0600");
    assert_eq!(enc_mode, 0o600, "encrypted image must be created 0600");

    // create_encrypted uses truncate(true) and must refuse to follow a symlink.
    let victim = temp_dir.path().join("victim.txt");
    fs::write(&victim, b"do not truncate me").unwrap();
    let link = temp_dir.path().join("evil_link.img");
    symlink(&victim, &link).unwrap();

    let res = DiskManager::create_encrypted(&link, 4 * 1024 * 1024, "pw");
    assert!(
        res.is_err(),
        "create_encrypted must refuse to follow symlinks (O_NOFOLLOW)"
    );
    assert_eq!(
        fs::read(&victim).unwrap(),
        b"do not truncate me",
        "symlink target must remain untouched"
    );
}

#[test]
fn test_selectable_cipher_suites_v2_and_v3_full_lifecycle() {
    use oifs::EncryptionCipher;
    use oifs::disk::{DefragMode, TransferOptions};
    use oifs::storage::StorageMode;

    let temp_dir = TempDir::new().unwrap();
    let pw = "SelectableCipher#2026";
    let p_v3 = temp_dir.path().join("suite_v3.img");
    let p_v2 = temp_dir.path().join("suite_v2.img");

    let seek_payload: Vec<u8> = (0..(150 * 1024)).map(|i| (i % 197) as u8).collect();
    let small_payload = b"compact confidential config";

    for (path, cipher, expected_ver, mode) in [
        (
            &p_v3,
            EncryptionCipher::Aes256Gcm,
            oifs::encryption::ENCRYPTION_SCHEME_AES256_GCM_V3,
            StorageMode::Mmap,
        ),
        (
            &p_v2,
            EncryptionCipher::XChaCha20Poly1305,
            oifs::encryption::ENCRYPTION_SCHEME_CONTEXT_BOUND,
            StorageMode::FileIo,
        ),
    ] {
        {
            let dm = DiskManager::create_encrypted_with_cipher(
                path,
                8 * 1024 * 1024,
                pw,
                true,
                mode,
                cipher,
            )
            .unwrap();
            assert_eq!(dm.superblock().encryption_version, expected_ver);
            assert_eq!(dm.encryption_cipher(), Some(cipher));

            let root = dm.superblock().root_inode;
            let sub = dm.create_directory(root, "secrets").unwrap();
            dm.create_file_with_data(sub, "small.txt", small_payload, CompressionMode::Auto)
                .unwrap();
            let seek_id = dm
                .create_file_with_data(
                    sub,
                    "large_seek.bin",
                    &seek_payload,
                    CompressionMode::Seekable {
                        chunk_size: 65536,
                        level: 1,
                    },
                )
                .unwrap();

            // WriteBatch + rename
            let mut wb = dm.begin_write_batch();
            wb.create_file_with_data(sub, "batch_doc.txt", b"batch_cipher_ok", CompressionMode::Auto)
                .rename(sub, "small.txt", root, "small_moved.txt");
            wb.commit().unwrap();

            // Partial read_at & append on Seekable 64K
            let mut tail = vec![0u8; 4096];
            let n = dm
                .read_at(seek_id, (seek_payload.len() - 4096) as u64, &mut tail)
                .unwrap();
            assert_eq!(n, 4096);
            assert_eq!(&tail, &seek_payload[seek_payload.len() - 4096..]);

            let backing = dm.backing_path().to_str().unwrap().to_string();
            dm.defragment(&backing, DefragMode::InPlace, None).unwrap();
            dm.flush().unwrap();
        }

        // Reopen without specifying cipher: auto-detects from SuperBlock (`v2` vs `v3`)
        let dm = DiskManager::open_with_options(path, 0, Some(pw), true, mode).unwrap();
        assert_eq!(dm.superblock().encryption_version, expected_ver);
        assert_eq!(dm.encryption_cipher(), Some(cipher));
        assert!(dm.verify_integrity().unwrap().is_clean);

        let small_id = dm.resolve_path("small_moved.txt").unwrap();
        assert_eq!(dm.read_data(small_id).unwrap(), small_payload);
        let seek_id = dm.resolve_path("secrets/large_seek.bin").unwrap();
        assert_eq!(dm.read_data(seek_id).unwrap(), seek_payload);
        let batch_id = dm.resolve_path("secrets/batch_doc.txt").unwrap();
        assert_eq!(dm.read_data(batch_id).unwrap(), b"batch_cipher_ok");

        // Read-only mount auto-detects cipher and verifies zero-write immutability
        drop(dm);
        let ro = DiskManager::open_read_only_with_storage_mode(path, Some(pw), mode).unwrap();
        assert_eq!(ro.encryption_cipher(), Some(cipher));
        assert_eq!(
            ro.read_data(ro.resolve_path("small_moved.txt").unwrap()).unwrap(),
            small_payload
        );
        assert!(matches!(
            DiskManager::open_read_only_with_storage_mode(path, Some("wrong"), mode),
            Err(oifs::disk::DiskManagerError::DecryptionFailed)
        ));
    }

    // Cross-cipher `transfer_file_to` (v3 -> v2) must cleanly re-encrypt across cipher suites
    let dm_v3 = DiskManager::open_with_password(&p_v3, 0, Some(pw)).unwrap();
    let dm_v2 = DiskManager::open_with_password(&p_v2, 0, Some(pw)).unwrap();
    let root3 = dm_v3.superblock().root_inode;
    let root2 = dm_v2.superblock().root_inode;
    dm_v3
        .transfer_file_to(
            root3,
            "small_moved.txt",
            &dm_v2,
            root2,
            "from_v3_aes.txt",
            TransferOptions {
                move_file: false,
                overwrite: false,
            },
        )
        .unwrap();
    assert_eq!(
        dm_v2
            .read_data(dm_v2.resolve_path("from_v3_aes.txt").unwrap())
            .unwrap(),
        small_payload
    );
}

#[test]
fn test_cli_create_cipher_selection_and_info_output() {
    let bin = env!("CARGO_BIN_EXE_oifs");
    let temp_dir = TempDir::new().unwrap();
    let img_v3 = temp_dir.path().join("cli_default_v3.img");
    let img_v2 = temp_dir.path().join("cli_chacha_v2.img");
    let img_plain = temp_dir.path().join("cli_plain.img");

    // 1. --cipher without --encrypt must fail cleanly
    let bad = std::process::Command::new(bin)
        .args(["-i", img_plain.to_str().unwrap(), "create", "--cipher", "aes256-gcm"])
        .output()
        .unwrap();
    assert!(!bad.status.success());

    // 2. Default --encrypt chooses aes256-gcm (v3)
    let out_v3 = std::process::Command::new(bin)
        .args(["--json", "--password", "CliCipher#2026", "-i", img_v3.to_str().unwrap(), "create", "--size", "4", "--encrypt"])
        .output()
        .unwrap();
    assert!(out_v3.status.success(), "{}", String::from_utf8_lossy(&out_v3.stderr));
    let j3: serde_json::Value = serde_json::from_slice(&out_v3.stdout).unwrap();
    assert_eq!(j3["cipher"], "aes256-gcm");
    assert_eq!(j3["encryption_version"], 3);

    // 3. Explicit --cipher xchacha20-poly1305 creates v2 image and `info --json` reports it
    let out_v2 = std::process::Command::new(bin)
        .args(["--json", "--password", "CliCipher#2026", "-i", img_v2.to_str().unwrap(), "create", "--size", "4", "--encrypt", "--cipher", "xchacha20-poly1305"])
        .output()
        .unwrap();
    assert!(out_v2.status.success(), "{}", String::from_utf8_lossy(&out_v2.stderr));
    let j2: serde_json::Value = serde_json::from_slice(&out_v2.stdout).unwrap();
    assert_eq!(j2["cipher"], "xchacha20-poly1305");
    assert_eq!(j2["encryption_version"], 2);

    let info_v3 = std::process::Command::new(bin)
        .args(["--json", "--read-only", "--password", "CliCipher#2026", "-i", img_v3.to_str().unwrap(), "info"])
        .output()
        .unwrap();
    assert!(info_v3.status.success());
    let iv3: serde_json::Value = serde_json::from_slice(&info_v3.stdout).unwrap();
    assert_eq!(iv3["cipher"], "aes256-gcm");
    assert_eq!(iv3["encryption_version"], 3);
}

#[test]
fn test_superblock_header_mac_blocks_version_downgrade_and_tampering() {
    use oifs::EncryptionCipher;
    use oifs::disk::DiskManagerError;
    use oifs::encryption::{
        ENCRYPTION_SCHEME_AES256_GCM_V3, ENCRYPTION_SCHEME_CONTEXT_BOUND,
        ENCRYPTION_SCHEME_LEGACY,
    };
    use oifs::storage::StorageMode;

    let temp_dir = TempDir::new().unwrap();
    let pw = "HeaderMacGuard#2026";

    for (tag, cipher) in [
        ("v3", EncryptionCipher::Aes256Gcm),
        ("v2", EncryptionCipher::XChaCha20Poly1305),
    ] {
        for mode in [StorageMode::Mmap, StorageMode::FileIo] {
            let mode_lbl = if mode == StorageMode::Mmap {
                "mmap"
            } else {
                "fileio"
            };
            let base_path = temp_dir
                .path()
                .join(format!("mac_{tag}_{mode_lbl}.img"));
            let _file_ino;
            {
                let dm = DiskManager::create_encrypted_with_cipher(
                    &base_path,
                    6 * 1024 * 1024,
                    pw,
                    true,
                    mode,
                    cipher,
                )
                .unwrap();
                assert!(dm.superblock().has_header_mac());
                let root = dm.superblock().root_inode;
                _file_ino = dm.create_file(root, "secret_doc.bin").unwrap();
                dm.write_data(
                    _file_ino,
                    0,
                    b"superblock header mac test payload",
                    CompressionMode::Never,
                )
                .unwrap();
                dm.flush().unwrap();
            }

            // 1. Version flips with intact header_mac -> immediate DecryptionFailed on RW & RO mount
            let ver_targets: &[u8] = match cipher {
                EncryptionCipher::Aes256Gcm => {
                    &[ENCRYPTION_SCHEME_CONTEXT_BOUND, ENCRYPTION_SCHEME_LEGACY]
                }
                EncryptionCipher::XChaCha20Poly1305 => {
                    &[ENCRYPTION_SCHEME_AES256_GCM_V3, ENCRYPTION_SCHEME_LEGACY]
                }
            };
            for &bad_ver in ver_targets {
                let p = temp_dir
                    .path()
                    .join(format!("flip_{tag}_{mode_lbl}_to_{bad_ver}.img"));
                std::fs::copy(&base_path, &p).unwrap();
                patch_image_bytes(&p, 81, &[bad_ver]);
                assert!(matches!(
                    DiskManager::open_with_options(&p, 0, Some(pw), true, mode),
                    Err(DiskManagerError::DecryptionFailed)
                ));
                assert!(matches!(
                    DiskManager::open_read_only_with_storage_mode(&p, Some(pw), mode),
                    Err(DiskManagerError::DecryptionFailed)
                ));
            }

            // 2. Downgrading v3 -> v2/v1 AND zeroing header_mac -> caught by pre-MAC root dir check
            if cipher == EncryptionCipher::Aes256Gcm {
                for &bad_ver in &[ENCRYPTION_SCHEME_CONTEXT_BOUND, ENCRYPTION_SCHEME_LEGACY] {
                    let p = temp_dir
                        .path()
                        .join(format!("strip_v3_{mode_lbl}_to_{bad_ver}.img"));
                    std::fs::copy(&base_path, &p).unwrap();
                    patch_image_bytes(&p, 81, &[bad_ver]);
                    patch_image_bytes(&p, 94, &[0u8; 32]);
                    assert!(matches!(
                        DiskManager::open_with_options(&p, 0, Some(pw), true, mode),
                        Err(DiskManagerError::DecryptionFailed)
                    ));
                    assert!(matches!(
                        DiskManager::open_read_only_with_storage_mode(&p, Some(pw), mode),
                        Err(DiskManagerError::DecryptionFailed)
                    ));
                }

                // Zeroing header_mac on v3 while keeping version=3 -> CorruptedSuperblock
                let p_zero_v3 = temp_dir
                    .path()
                    .join(format!("zero_mac_v3_{mode_lbl}.img"));
                std::fs::copy(&base_path, &p_zero_v3).unwrap();
                patch_image_bytes(&p_zero_v3, 94, &[0u8; 32]);
                assert!(matches!(
                    DiskManager::open_with_options(&p_zero_v3, 0, Some(pw), true, mode),
                    Err(DiskManagerError::CorruptedSuperblock(_))
                ));
            }

            // 3. Keyslot-protected v2 downgrade -> rejected at mount by KeyslotTable::table_mac;
            //    genuine pre-keyslot legacy v1 direct-KDF mount remains read-only for migration.
            if cipher == EncryptionCipher::XChaCha20Poly1305 {
                let p_v2_to_v1 = temp_dir
                    .path()
                    .join(format!("strip_v2_to_v1_{mode_lbl}.img"));
                std::fs::copy(&base_path, &p_v2_to_v1).unwrap();
                patch_image_bytes(&p_v2_to_v1, 81, &[ENCRYPTION_SCHEME_LEGACY]);
                patch_image_bytes(&p_v2_to_v1, 94, &[0u8; 32]);
                assert!(
                    matches!(
                        DiskManager::open_with_options(&p_v2_to_v1, 0, Some(pw), true, mode),
                        Err(DiskManagerError::DecryptionFailed)
                    ),
                    "keyslot table_mac must reject downgraded version on keyslot-enabled image"
                );

                // Genuine pre-keyslot legacy v1 image (Block 0 [256..4096) zeroed, header_mac zeroed)
                let p_legacy_v1 = temp_dir
                    .path()
                    .join(format!("genuine_legacy_v1_{mode_lbl}.img"));
                let legacy_salt = [0x42u8; 16];
                let legacy_key = oifs::encryption::derive_key(pw, &legacy_salt).unwrap();
                {
                    let dm_seed = DiskManager::open_with_key_and_storage_mode(
                        &p_legacy_v1,
                        2 * 1024 * 1024,
                        Some(legacy_key),
                        mode,
                    )
                    .unwrap();
                    dm_seed.flush().unwrap();
                }
                patch_image_bytes(&p_legacy_v1, 65, &legacy_salt);
                patch_image_bytes(&p_legacy_v1, 81, &[ENCRYPTION_SCHEME_LEGACY]);
                patch_image_bytes(&p_legacy_v1, 94, &[0u8; 32]);
                patch_image_bytes(&p_legacy_v1, 128, &[0u8; 128]);

                let frozen = DiskManager::open_with_options(&p_legacy_v1, 0, Some(pw), false, mode)
                    .expect("genuine pre-keyslot pre-MAC v1 mount stays readable for migration");
                assert!(frozen.is_read_only());
                assert!(!frozen.has_keyslots());
                assert!(matches!(
                    frozen.create_file(frozen.superblock().root_inode, "blocked.txt"),
                    Err(DiskManagerError::ReadOnly)
                ));
            }

            // 4. Single-bit tamper in header_mac (byte 94), format_version (byte 82), and salt (byte 65)
            for off in [94usize, 82usize, 65usize] {
                let p_tamper = temp_dir
                    .path()
                    .join(format!("tamper_{tag}_{mode_lbl}_{off}.img"));
                std::fs::copy(&base_path, &p_tamper).unwrap();
                let mut raw = std::fs::read(&p_tamper).unwrap();
                raw[off] ^= 0x01;
                std::fs::write(&p_tamper, &raw).unwrap();
                let res = DiskManager::open_with_options(&p_tamper, 0, Some(pw), true, mode);
                assert!(
                    matches!(
                        res,
                        Err(DiskManagerError::DecryptionFailed)
                            | Err(DiskManagerError::CorruptedSuperblock(_))
                    ),
                    "expected DecryptionFailed or CorruptedSuperblock for offset {off}"
                );
            }

            // 5. Legitimate grow, cross-boundary relayout resize, and vacuum preserve valid header_mac
            let p_resize = temp_dir
                .path()
                .join(format!("resize_{tag}_{mode_lbl}.img"));
            std::fs::copy(&base_path, &p_resize).unwrap();
            {
                let dm = DiskManager::open_with_options(&p_resize, 0, Some(pw), true, mode)
                    .unwrap();
                dm.grow(10 * 1024 * 1024).unwrap();
                assert!(dm.superblock().has_header_mac());

                // Trigger cross-boundary atomic relayout by shrinking below M=1 in-place threshold then resizing across bitmap boundary
                let min_b = dm.superblock().in_place_block_count_range().0;
                let cross_down = (min_b.saturating_sub(16)).max(600) * 4096;
                dm.resize(cross_down).unwrap();
                assert!(dm.superblock().has_header_mac());

                let vac_opts = oifs::disk::VacuumOptions {
                    min_headroom_bytes: 512 * 1024,
                    min_image_bytes: 2 * 1024 * 1024,
                    headroom_percent: 10,
                    allow_relayout: true,
                };
                dm.vacuum(vac_opts).unwrap();
                assert!(dm.superblock().has_header_mac());
                dm.flush().unwrap();
            }
            let reopened = DiskManager::open_read_only_with_storage_mode(&p_resize, Some(pw), mode)
                .unwrap();
            assert!(reopened.superblock().has_header_mac());
            assert!(reopened.verify_integrity().unwrap().is_clean);
            assert_eq!(
                reopened
                    .read_data(reopened.resolve_path("secret_doc.bin").unwrap())
                    .unwrap(),
                b"superblock header mac test payload"
            );
        }
    }
}

#[test]
fn test_e1_persisted_argon2_params_and_o1_password_rotation() {
    use oifs::encryption::EncryptionCipher;
    use oifs::keyslot::{Argon2Params, KeyslotKind};
    use oifs::storage::StorageMode;

    let temp_dir = TempDir::new().unwrap();
    let img = temp_dir.path().join("e1_rotate.img");
    let custom_params = Argon2Params::new(1024, 2, 1).unwrap();
    let pw1 = "InitialPw#2026!";
    let pw2 = "RotatedPw#2026!!";
    let rotated_params = Argon2Params::new(2048, 3, 2).unwrap();
    let payload = vec![0x5Au8; 200 * 1024];

    {
        let dm = DiskManager::open_with_options_and_argon2(
            &img,
            8 * 1024 * 1024,
            Some(pw1),
            true,
            StorageMode::Mmap,
            EncryptionCipher::Aes256Gcm,
            custom_params,
        )
        .unwrap();
        assert!(dm.has_keyslots());
        let slots = dm.keyslots();
        assert_eq!(slots.len(), 1);
        assert_eq!(slots[0].kind, KeyslotKind::Argon2idPassword);
        assert_eq!(slots[0].argon2_params, Some(custom_params));

        let root = dm.superblock().root_inode;
        let fid = dm.create_file(root, "big_secret.bin").unwrap();
        dm.write_data(fid, 0, &payload, CompressionMode::Never)
            .unwrap();
        dm.flush().unwrap();
    }

    // Reopen without specifying Argon2 params -> reads persisted params from Block 0
    {
        let dm = DiskManager::open_with_options(&img, 0, Some(pw1), true, StorageMode::Mmap)
            .unwrap();
        assert_eq!(dm.keyslots()[0].argon2_params, Some(custom_params));
        let before_bytes = fs::read(&img).unwrap();
        let rotated_id = dm
            .change_password_with_params(pw1, pw2, rotated_params)
            .unwrap();
        assert_eq!(dm.keyslots()[0].slot_id, rotated_id);
        assert_eq!(dm.keyslots()[0].argon2_params, Some(rotated_params));
        dm.flush().unwrap();
        drop(dm);

        let after_bytes = fs::read(&img).unwrap();
        assert_eq!(before_bytes.len(), after_bytes.len());
        // O(1) rotation modifies only Block 0 [0..4096); payload blocks stay untouched.
        assert_eq!(
            before_bytes[4096..],
            after_bytes[4096..],
            "O(1) password rotation must not rewrite blocks beyond Block 0"
        );
    }

    // Old password must fail; new password reads identical decrypted payload
    assert!(DiskManager::open_with_options(&img, 0, Some(pw1), true, StorageMode::Mmap).is_err());
    let dm2 = DiskManager::open_with_options(&img, 0, Some(pw2), true, StorageMode::Mmap).unwrap();
    assert_eq!(dm2.keyslots()[0].argon2_params, Some(rotated_params));
    let fid = dm2.resolve_path("big_secret.bin").unwrap();
    assert_eq!(dm2.read_data(fid).unwrap(), payload);
}

#[test]
fn test_e1_multi_slot_recovery_and_xwing_kem_extension() {
    use blake2::Digest;
    use oifs::encryption::{EncryptionCipher, EncryptionError};
    use oifs::keyslot::{
        Argon2Params, KEYSLOT_BLOCK_OFFSET, KEYSLOT_REGION_LEN, KemUnwrapper, KemWrapper,
        KeyslotKind, KeyslotTable, XWING_CIPHERTEXT_LEN,
    };
    use oifs::storage::StorageMode;
    use zeroize::Zeroizing;

    struct MockXWingRecipient {
        recipient_id: [u8; 16],
        shared_secret: [u8; 32],
    }

    impl KemWrapper for MockXWingRecipient {
        fn encapsulate(&self) -> Result<(Vec<u8>, Zeroizing<[u8; 32]>), EncryptionError> {
            let mut ct = vec![0x3Cu8; XWING_CIPHERTEXT_LEN];
            ct[..16].copy_from_slice(&self.recipient_id);
            let ss: [u8; 32] = blake2::Digest::finalize({
                let mut h = blake2::Blake2b::<blake2::digest::consts::U32>::new();
                blake2::Digest::update(&mut h, b"mock-xwing-ss");
                blake2::Digest::update(&mut h, ct.as_slice());
                blake2::Digest::update(&mut h, self.shared_secret);
                h
            })
            .into();
            Ok((ct, Zeroizing::new(ss)))
        }
    }

    impl KemUnwrapper for MockXWingRecipient {
        fn recipient_key_id(&self) -> &[u8; 16] {
            &self.recipient_id
        }

        fn decapsulate(&self, ciphertext: &[u8]) -> Result<Zeroizing<[u8; 32]>, EncryptionError> {
            if ciphertext.len() != XWING_CIPHERTEXT_LEN {
                return Err(EncryptionError::DecryptionFailed);
            }
            let ss: [u8; 32] = blake2::Digest::finalize({
                let mut h = blake2::Blake2b::<blake2::digest::consts::U32>::new();
                blake2::Digest::update(&mut h, b"mock-xwing-ss");
                blake2::Digest::update(&mut h, ciphertext);
                blake2::Digest::update(&mut h, self.shared_secret);
                h
            })
            .into();
            Ok(Zeroizing::new(ss))
        }
    }

    let temp_dir = TempDir::new().unwrap();
    let img = temp_dir.path().join("e1_multislot.img");
    let fast = Argon2Params::new(512, 1, 1).unwrap();
    let pw1 = "PrimaryUser#1";
    let pw2 = "BackupAdmin#2";
    let rec_id = [0xA1u8; 16];
    let rec_key = [0x7Bu8; 32];
    let xwing = MockXWingRecipient {
        recipient_id: [0xE7u8; 16],
        shared_secret: [0x99u8; 32],
    };

    let (slot_pw2, slot_rec, slot_kem);
    {
        let dm = DiskManager::open_with_options_and_argon2(
            &img,
            6 * 1024 * 1024,
            Some(pw1),
            true,
            StorageMode::FileIo,
            EncryptionCipher::Aes256Gcm,
            fast,
        )
        .unwrap();
        let root = dm.superblock().root_inode;
        let fid = dm.create_file(root, "vault.txt").unwrap();
        dm.write_data(fid, 0, b"multi-slot vault secret", CompressionMode::Never)
            .unwrap();

        slot_pw2 = dm.add_password_keyslot(pw2, fast).unwrap();
        slot_rec = dm.add_recovery_keyslot(rec_id, &rec_key).unwrap();
        slot_kem = dm.add_kem_keyslot(xwing.recipient_id, &xwing).unwrap();
        assert_eq!(dm.keyslots().len(), 4);
        assert!(dm.keyslots().iter().any(|s| s.kind == KeyslotKind::RawKey256));
        assert!(
            dm.keyslots()
                .iter()
                .any(|s| s.kind == KeyslotKind::XWingMlKem768X25519)
        );
        dm.flush().unwrap();
    }

    // Unlock via secondary password, raw recovery key (RW & RO), and X-Wing KEM (RW & RO)
    let verify_vault = |dm: DiskManager| {
        let fid = dm.resolve_path("vault.txt").unwrap();
        assert_eq!(dm.read_data(fid).unwrap(), b"multi-slot vault secret");
    };
    verify_vault(
        DiskManager::open_with_options(&img, 0, Some(pw2), true, StorageMode::FileIo).unwrap(),
    );
    verify_vault(
        DiskManager::open_with_recovery_key(&img, &rec_key, StorageMode::FileIo, false).unwrap(),
    );
    verify_vault(
        DiskManager::open_with_recovery_key(&img, &rec_key, StorageMode::Mmap, true).unwrap(),
    );
    verify_vault(DiskManager::open_with_kem(&img, &xwing, StorageMode::FileIo, false).unwrap());
    verify_vault(DiskManager::open_with_kem(&img, &xwing, StorageMode::Mmap, true).unwrap());

    // Tamper 1 bit in X-Wing KEM ciphertext -> decapsulation yields wrong SS -> DecryptionFailed
    let p_bad_kem = temp_dir.path().join("e1_bad_kem.img");
    fs::copy(&img, &p_bad_kem).unwrap();
    let mut raw = fs::read(&p_bad_kem).unwrap();
    let used = KeyslotTable::decode_from_block0(&raw)
        .unwrap()
        .unwrap()
        .encode_compact()
        .unwrap()
        .len();
    // Last slot is the 1208-byte X-Wing slot; flip a byte inside its KEM ciphertext
    raw[KEYSLOT_BLOCK_OFFSET + used - 200] ^= 0x01;
    fs::write(&p_bad_kem, &raw).unwrap();
    assert!(DiskManager::open_with_kem(&p_bad_kem, &xwing, StorageMode::Mmap, true).is_err());

    // Wrong recovery key or wrong recipient ID must fail
    let bad_raw = [0x01u8; 32];
    assert!(DiskManager::open_with_recovery_key(&img, &bad_raw, StorageMode::Mmap, true).is_err());
    let wrong_kem = MockXWingRecipient {
        recipient_id: [0x11u8; 16],
        shared_secret: [0x99u8; 32],
    };
    assert!(DiskManager::open_with_kem(&img, &wrong_kem, StorageMode::Mmap, true).is_err());

    // Remove pw2, recovery, and KEM slots; confirm trailing bytes scrubbed to 0 & last slot cannot be removed
    let dm = DiskManager::open_with_options(&img, 0, Some(pw1), true, StorageMode::FileIo).unwrap();
    dm.remove_keyslot(slot_kem).unwrap();
    dm.remove_keyslot(slot_rec).unwrap();
    dm.remove_keyslot(slot_pw2).unwrap();
    assert_eq!(dm.keyslots().len(), 1);
    let last_id = dm.keyslots()[0].slot_id;
    assert!(dm.remove_keyslot(last_id).is_err(), "cannot remove last slot");
    dm.flush().unwrap();
    drop(dm);

    let blk0 = &fs::read(&img).unwrap()[..4096];
    let compact_len = KeyslotTable::decode_from_block0(blk0)
        .unwrap()
        .unwrap()
        .encode_compact()
        .unwrap()
        .len();
    assert!(compact_len < KEYSLOT_REGION_LEN);
    assert!(
        blk0[KEYSLOT_BLOCK_OFFSET + compact_len..4096]
            .iter()
            .all(|&b| b == 0),
        "removed keyslot tail bytes in Block 0 must be scrubbed to zero"
    );
    assert!(DiskManager::open_with_options(&img, 0, Some(pw2), true, StorageMode::Mmap).is_err());
    assert!(DiskManager::open_with_recovery_key(&img, &rec_key, StorageMode::Mmap, true).is_err());
}

#[test]
fn test_e1_keyslot_tamper_transplant_and_overflow_consistency() {
    use oifs::encryption::{EncryptionCipher, EncryptionError};
    use oifs::keyslot::{
        Argon2Params, KEYSLOT_BLOCK_OFFSET, KemWrapper, XWING_CIPHERTEXT_LEN,
    };
    use oifs::storage::StorageMode;
    use zeroize::Zeroizing;

    struct DummyKem;
    impl KemWrapper for DummyKem {
        fn encapsulate(&self) -> Result<(Vec<u8>, Zeroizing<[u8; 32]>), EncryptionError> {
            Ok((vec![0xABu8; XWING_CIPHERTEXT_LEN], Zeroizing::new([0xCDu8; 32])))
        }
    }

    let temp_dir = TempDir::new().unwrap();
    let img_a = temp_dir.path().join("img_a.img");
    let img_b = temp_dir.path().join("img_b.img");
    let fast = Argon2Params::new(512, 1, 1).unwrap();
    let pw = "TransplantCheck#1";

    let dm_a = DiskManager::open_with_options_and_argon2(
        &img_a,
        4 * 1024 * 1024,
        Some(pw),
        true,
        StorageMode::Mmap,
        EncryptionCipher::Aes256Gcm,
        fast,
    )
    .unwrap();
    let dm_b = DiskManager::open_with_options_and_argon2(
        &img_b,
        4 * 1024 * 1024,
        Some(pw),
        true,
        StorageMode::Mmap,
        EncryptionCipher::Aes256Gcm,
        fast,
    )
    .unwrap();

    // Overflow test: Block 0 Keyslot region (3,840 B) fits 1 Argon2 slot + 3 X-Wing slots, rejects 4th.
    dm_a.add_kem_keyslot([1u8; 16], &DummyKem).unwrap();
    dm_a.add_kem_keyslot([2u8; 16], &DummyKem).unwrap();
    dm_a.add_kem_keyslot([3u8; 16], &DummyKem).unwrap();
    let count_before_overflow = dm_a.keyslots().len();
    assert_eq!(count_before_overflow, 4);
    assert!(
        dm_a.add_kem_keyslot([4u8; 16], &DummyKem).is_err(),
        "4th X-Wing slot must fail cleanly on Block 0 capacity"
    );
    assert_eq!(
        dm_a.keyslots().len(),
        count_before_overflow,
        "overflow failure must leave in-memory keyslots consistent"
    );
    dm_a.flush().unwrap();
    dm_b.flush().unwrap();
    drop(dm_a);
    drop(dm_b);

    // Strip keyslots from img_b -> rejected by verify_encrypted_superblock_on_mount (wrong DEK/MAC)
    let p_stripped = temp_dir.path().join("stripped_ks.img");
    fs::copy(&img_b, &p_stripped).unwrap();
    let mut raw_s = fs::read(&p_stripped).unwrap();
    raw_s[KEYSLOT_BLOCK_OFFSET..4096].fill(0);
    fs::write(&p_stripped, &raw_s).unwrap();
    assert!(DiskManager::open_with_options(&p_stripped, 0, Some(pw), true, StorageMode::Mmap).is_err());

    // Single-bit flip in Block 0 Keyslot MAC -> rejected at mount
    let p_mac_flip = temp_dir.path().join("mac_flip_ks.img");
    fs::copy(&img_b, &p_mac_flip).unwrap();
    let mut raw_m = fs::read(&p_mac_flip).unwrap();
    raw_m[KEYSLOT_BLOCK_OFFSET + 20] ^= 0x01;
    fs::write(&p_mac_flip, &raw_m).unwrap();
    assert!(DiskManager::open_with_options(&p_mac_flip, 0, Some(pw), true, StorageMode::Mmap).is_err());

    // Cross-image Keyslot transplant (img_b Keyslot bytes into img_a) -> rejected at mount
    let p_transplant = temp_dir.path().join("transplant_ks.img");
    let raw_b = fs::read(&img_b).unwrap();
    let mut raw_t = fs::read(&img_a).unwrap();
    raw_t[KEYSLOT_BLOCK_OFFSET..4096].copy_from_slice(&raw_b[KEYSLOT_BLOCK_OFFSET..4096]);
    fs::write(&p_transplant, &raw_t).unwrap();
    assert!(DiskManager::open_with_options(&p_transplant, 0, Some(pw), true, StorageMode::Mmap).is_err());
}

#[test]
fn test_e1_keyslots_survive_grow_relayout_vacuum_defrag_and_legacy_upgrade() {
    use oifs::disk::VacuumOptions;
    use oifs::encryption::{
        ENCRYPTION_SCHEME_CONTEXT_BOUND, EncryptionCipher, compute_superblock_mac, derive_key,
    };
    use oifs::keyslot::Argon2Params;
    use oifs::storage::StorageMode;

    let temp_dir = TempDir::new().unwrap();
    let img = temp_dir.path().join("e1_lifecycle.img");
    let fast = Argon2Params::new(512, 1, 1).unwrap();
    let pw1 = "LifecyclePw1#";
    let pw2 = "LifecyclePw2#";

    {
        let dm = DiskManager::open_with_options_and_argon2(
            &img,
            6 * 1024 * 1024,
            Some(pw1),
            true,
            StorageMode::Mmap,
            EncryptionCipher::Aes256Gcm,
            fast,
        )
        .unwrap();
        dm.add_password_keyslot(pw2, fast).unwrap();
        let root = dm.superblock().root_inode;
        let f1 = dm.create_file(root, "survive.bin").unwrap();
        dm.write_data(f1, 0, b"keyslots must survive relayout and defrag", CompressionMode::Never)
            .unwrap();

        dm.grow(10 * 1024 * 1024).unwrap();
        let min_b = dm.superblock().in_place_block_count_range().0;
        let cross_down = (min_b.saturating_sub(16)).max(600) * 4096;
        dm.resize(cross_down).unwrap();
        dm.vacuum(VacuumOptions {
            min_headroom_bytes: 512 * 1024,
            min_image_bytes: 2 * 1024 * 1024,
            headroom_percent: 10,
            allow_relayout: true,
        })
        .unwrap();
        dm.defragment(img.to_str().unwrap(), oifs::disk::DefragMode::Safe, None)
            .unwrap();
        dm.flush().unwrap();
    }

    // Both password slots still unlock cleanly & preserve persisted custom Argon2id params
    for pw in [pw1, pw2] {
        let dm = DiskManager::open_with_options(&img, 0, Some(pw), true, StorageMode::FileIo)
            .unwrap();
        assert_eq!(dm.keyslots().len(), 2);
        assert_eq!(dm.keyslots()[0].argon2_params, Some(fast));
        assert!(dm.verify_integrity().unwrap().is_clean);
        let fid = dm.resolve_path("survive.bin").unwrap();
        assert_eq!(
            dm.read_data(fid).unwrap(),
            b"keyslots must survive relayout and defrag"
        );
    }

    // Legacy pre-keyslot v2 direct-KDF image upgrades to Block 0 Keyslots on change_password
    let legacy_v2 = temp_dir.path().join("e1_legacy_v2_upgrade.img");
    let salt = [0x33u8; 16];
    let legacy_key = derive_key(pw1, &salt).unwrap();
    {
        let dm_seed = DiskManager::open_with_key_and_storage_mode(
            &legacy_v2,
            3 * 1024 * 1024,
            Some(legacy_key.clone()),
            StorageMode::Mmap,
        )
        .unwrap();
        dm_seed.flush().unwrap();
    }
    {
        let mut raw = fs::read(&legacy_v2).unwrap();
        raw[65..81].copy_from_slice(&salt);
        raw[81] = ENCRYPTION_SCHEME_CONTEXT_BOUND;
        let mut sb: oifs::superblock::SuperBlock = bincode::deserialize(&raw[..4096]).unwrap();
        sb.header_mac = compute_superblock_mac(&legacy_key, &sb);
        let mac_bytes = sb.header_mac;
        raw[94..126].copy_from_slice(&mac_bytes);
        raw[128..256].fill(0);
        fs::write(&legacy_v2, &raw).unwrap();
    }
    {
        let dm_legacy =
            DiskManager::open_with_options(&legacy_v2, 0, Some(pw1), false, StorageMode::Mmap)
                .unwrap();
        assert!(!dm_legacy.has_keyslots());
        let root = dm_legacy.superblock().root_inode;
        let f = dm_legacy.create_file(root, "legacy_item.txt").unwrap();
        dm_legacy
            .write_data(f, 0, b"upgraded legacy payload", CompressionMode::Never)
            .unwrap();
        dm_legacy.change_password_with_params(pw1, pw2, fast).unwrap();
        assert!(dm_legacy.has_keyslots());
        dm_legacy.flush().unwrap();
    }
    assert!(
        DiskManager::open_with_options(&legacy_v2, 0, Some(pw1), false, StorageMode::Mmap).is_err()
    );
    let dm_upgraded =
        DiskManager::open_with_options(&legacy_v2, 0, Some(pw2), false, StorageMode::Mmap).unwrap();
    assert!(dm_upgraded.has_keyslots());
    let f = dm_upgraded.resolve_path("legacy_item.txt").unwrap();
    assert_eq!(dm_upgraded.read_data(f).unwrap(), b"upgraded legacy payload");
}
