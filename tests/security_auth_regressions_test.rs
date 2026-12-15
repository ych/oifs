//! Regression tests for Batch 2 encryption, authentication, locking, and
//! stale-handle access control fixes.

use oifs::OifsSession;
use oifs::disk::{CompressionMode, DiskManager, DiskManagerError};
use oifs::fuse::{
    FUSE_RENAME_NOREPLACE, FUSE_ROOT_ID, FuseMountOptions, OifsFuseState, inode_to_nodeid,
};
use oifs::nfs::{
    MNT3_OK, MNT3ERR_ACCES, MNTPROC3_EXPORT, MNTPROC3_MNT, MOUNT_PROGRAM, MOUNT_VERSION_3,
    NFS_FILE_HANDLE_LEN, NFS_PROGRAM, NFS_VERSION_3, NFS3_OK, NFS3ERR_ACCES, NFS3ERR_STALE,
    NFSPROC3_GETATTR, NFSPROC3_READ, NFSPROC3_SETATTR, NFSPROC3_WRITE, NfsFileHandle,
    NfsMountOptions, OifsNfsFs, RPC_ACCEPT_SUCCESS, RPC_AUTH_NONE, RPC_AUTH_SYS, RPC_AUTH_TOOWEAK,
    RPC_MSG_CALL, RPC_MSG_REPLY, RPC_REJECT_AUTH_ERROR, RPC_REPLY_MSG_ACCEPTED,
    RPC_REPLY_MSG_DENIED, RPC_VERSION_2, UNSTABLE, XdrReader, XdrWriter,
};
use std::io::Read as _;
use std::sync::Arc;
use tempfile::tempdir;

fn build_rpc_call_auth_none(
    xid: u32,
    prog: u32,
    vers: u32,
    proc_num: u32,
    args: &[u8],
) -> Vec<u8> {
    let mut w = XdrWriter::with_capacity(48 + args.len());
    w.write_u32(xid);
    w.write_u32(RPC_MSG_CALL);
    w.write_u32(RPC_VERSION_2);
    w.write_u32(prog);
    w.write_u32(vers);
    w.write_u32(proc_num);
    w.write_u32(RPC_AUTH_NONE);
    w.write_u32(0);
    w.write_u32(RPC_AUTH_NONE);
    w.write_u32(0);
    let mut bytes = w.into_bytes();
    bytes.extend_from_slice(args);
    bytes
}

fn build_rpc_call(xid: u32, prog: u32, vers: u32, proc_num: u32, args: &[u8]) -> Vec<u8> {
    let (uid, gid) = unsafe { (libc::geteuid(), libc::getegid()) };
    build_rpc_call_auth_sys(xid, prog, vers, proc_num, uid, gid, args)
}

fn nfs_reply_status(reply: &[u8]) -> u32 {
    let mut r = XdrReader::new(reply);
    let _xid = r.read_u32().unwrap();
    let _msg_type = r.read_u32().unwrap();
    let _reply_stat = r.read_u32().unwrap();
    let _verf_flavor = r.read_u32().unwrap();
    let _ = r.read_opaque(64).unwrap();
    let accept_stat = r.read_u32().unwrap();
    assert_eq!(accept_stat, 0);
    r.read_u32().unwrap()
}

#[test]
fn test_encrypted_filename_e_prefix_is_encrypted_and_tampered_entries_rejected() {
    use oifs::EncryptionCipher;
    use oifs::storage::StorageMode;

    let dir = tempdir().unwrap();

    for (tag, cipher, tok_len, tamper_off) in [
        // v3 AES-256-GCM-SIV: 3 + base64_unpadded(32 + 16 = 48) = 67 bytes
        ("v3", EncryptionCipher::Aes256Gcm, 67usize, 60usize),
        // v2 XChaCha20-SIV: 3 + base64_unpadded(24 + 32 + 16 = 72) = 99 bytes
        ("v2", EncryptionCipher::XChaCha20Poly1305, 99usize, 90usize),
    ] {
        let img = dir.path().join(format!("enc_filenames_{tag}.img"));

        let (dir_a_id, dir_b_id) = {
            let dm = DiskManager::create_encrypted_with_cipher(
                &img,
                4 * 1024 * 1024,
                "pw123",
                false,
                StorageMode::Mmap,
                cipher,
            )
            .unwrap();
            let root = dm.superblock().root_inode;

            // 1. Filename starting literally with `_e_` must still be encrypted on disk.
            let lit = "_e_very_confidential_literal_marker_xyz";
            let f = dm.create_file(root, lit).unwrap();
            dm.write_data(f, 0, b"payload", CompressionMode::Auto)
                .unwrap();
            assert_eq!(dm.lookup(root, lit).unwrap(), f);
            let root_list = dm.list_dir(root).unwrap();
            assert!(root_list.iter().any(|e| e.name == lit));

            let dir_a = dm.create_directory(root, "dir_a").unwrap();
            let dir_b = dm.create_directory(root, "dir_b").unwrap();

            dm.create_file(dir_a, "legit_inside_dir_a_file_0001.bin")
                .unwrap();
            dm.create_file(dir_a, "forged_target_entry_name_002.bin")
                .unwrap();
            dm.create_file(dir_a, "replay_target_entry_name_003.bin")
                .unwrap();

            dm.create_file(dir_b, "unique_b_entry_for_replay_04.bin")
                .unwrap();
            dm.flush().unwrap();
            (dir_a, dir_b)
        };

        // Inspect raw disk image: plaintext `_e_very_confidential_literal_marker_xyz` must NOT appear.
        let mut raw = std::fs::read(&img).unwrap();
        assert!(
            !raw.windows(b"very_confidential_literal_marker".len())
                .any(|w| w == b"very_confidential_literal_marker"),
            "_e_-prefixed filename leaked in plaintext on disk for {tag}!"
        );

        // Find all `_e_` tokens belonging to dir_a/dir_b entries (32-byte plaintext -> `tok_len`).
        let is_b64url = |b: u8| b.is_ascii_alphanumeric() || b == b'-' || b == b'_';
        let mut tokens: Vec<(usize, Vec<u8>)> = Vec::new();
        let mut i = 0;
        while i + tok_len <= raw.len() {
            if &raw[i..i + 3] == b"_e_"
                && raw[i + 3..i + tok_len].iter().all(|&b| is_b64url(b))
                && (i + tok_len == raw.len() || !is_b64url(raw[i + tok_len]))
            {
                tokens.push((i, raw[i..i + tok_len].to_vec()));
                i += tok_len;
            } else {
                i += 1;
            }
        }
        assert_eq!(
            tokens.len(),
            4,
            "expected exactly 4 encrypted 32-byte filenames on disk for {tag}, found {}",
            tokens.len()
        );

        let dir_a_tok0_off = tokens[0].0;
        let dir_a_tok1_off = tokens[1].0;
        let dir_b_tok_bytes = tokens.last().unwrap().1.clone();

        // Tamper tag byte of dir_a token 0 (flip 'A'<->'B' within valid base64url alphabet).
        let tampered_byte = if raw[dir_a_tok0_off + tamper_off] == b'A' {
            b'B'
        } else {
            b'A'
        };
        raw[dir_a_tok0_off + tamper_off] = tampered_byte;
        // Replay dir_b's valid ciphertext into dir_a's slot 1 (same length, wrong parent_inode AAD).
        raw[dir_a_tok1_off..dir_a_tok1_off + tok_len].copy_from_slice(&dir_b_tok_bytes);
        // Re-seal any modified 4 KiB directory block's unkeyed `ODIR` CRC32C trailer so the test
        // exercises AEAD-SIV / parent-inode AAD authentication against an unkeyed storage attacker.
        for tok_off in [dir_a_tok0_off, dir_a_tok1_off] {
            let blk_start = (tok_off / oifs::BLOCK_SIZE) * oifs::BLOCK_SIZE;
            let blk_end = blk_start + oifs::BLOCK_SIZE;
            if blk_end <= raw.len()
                && &raw[blk_start + oifs::directory::DIR_TRAILER_OFFSET
                    ..blk_start + oifs::directory::DIR_TRAILER_OFFSET + 4]
                    == oifs::directory::DIR_BLOCK_MAGIC.as_slice()
            {
                oifs::directory::seal_dir_block(&mut raw[blk_start..blk_end]);
            }
        }
        std::fs::write(&img, &raw).unwrap();

        // Reopen image: list_dir(dir_a) must return ONLY the 1 valid remaining entry (neither tampered nor replayed!),
        // and list_dir(dir_b) still sees its legitimate entry.
        let dm = DiskManager::open_with_password(&img, 0, Some("pw123")).unwrap();
        let entries_a = dm.list_dir(dir_a_id).unwrap();
        assert_eq!(
            entries_a.len(),
            1,
            "tampered and cross-directory replayed entries must be rejected for {tag}, got: {:?}",
            entries_a.iter().map(|e| &e.name).collect::<Vec<_>>()
        );
        assert!(entries_a[0].name.ends_with(".bin"));
        assert!(!entries_a[0].name.starts_with("_e_Tampered"));

        // Verify dir_cache wasn't poisoned with raw ciphertext names either.
        let replayed_str = String::from_utf8(dir_b_tok_bytes).unwrap();
        assert!(dm.lookup(dir_a_id, &replayed_str).is_err());

        let entries_b = dm.list_dir(dir_b_id).unwrap();
        assert_eq!(entries_b.len(), 1);
        assert_eq!(entries_b[0].name, "unique_b_entry_for_replay_04.bin");
    }
}

#[test]
fn test_session_registry_enforces_password_on_cached_encrypted_session() {
    let dir = tempdir().unwrap();
    let img = dir.path().join("reg_pw_check.img");
    OifsSession::unregister_from_registry(&img);

    let s1 = OifsSession::get_or_create_encrypted(&img, 4 * 1024 * 1024, "correct_pw").unwrap();
    let root = s1.resolve_path(".").unwrap();
    let fid = s1.create_file(root, "secret.txt").unwrap();
    s1.write_data(fid, 0, b"confidential", CompressionMode::Auto)
        .unwrap();

    // Missing password on cached encrypted session must fail with PasswordRequired
    assert!(matches!(
        OifsSession::get_or_open(&img, 0),
        Err(oifs::SessionError::DiskManager(
            DiskManagerError::PasswordRequired
        ))
    ));

    // Wrong password on cached encrypted session must fail with DecryptionFailed
    assert!(matches!(
        OifsSession::get_or_open_with_password(&img, 0, Some("wrong_pw")),
        Err(oifs::SessionError::DiskManager(
            DiskManagerError::DecryptionFailed
        ))
    ));

    // Correct password succeeds and shares access cleanly
    let s2 = OifsSession::get_or_open_with_password(&img, 0, Some("correct_pw")).unwrap();
    assert_eq!(s2.read_data(fid).unwrap(), b"confidential");

    OifsSession::unregister_from_registry(&img);
}

#[test]
fn child_lock_holder_helper() {
    let Ok(img_path) = std::env::var("OIFS_SEC_LOCK_CHILD_IMG") else {
        return;
    };
    let _dm = DiskManager::open(&img_path, 0).expect("child open image");
    println!("LOCKED");
    use std::io::Write as _;
    let _ = std::io::stdout().flush();
    let mut line = String::new();
    let _ = std::io::stdin().read_line(&mut line);
}

#[test]
fn test_create_encrypted_does_not_truncate_live_locked_image_and_rejects_tiny_size() {
    use std::io::{BufRead as _, BufReader, Write as _};
    use std::process::{Command, Stdio};

    let dir = tempdir().unwrap();
    let img = dir.path().join("live_locked.img");

    let payload = b"important live data";
    let fid = {
        let dm = DiskManager::open(&img, 2 * 1024 * 1024).unwrap();
        let root = dm.superblock().root_inode;
        let fid = dm.create_file(root, "precious.txt").unwrap();
        dm.write_data(fid, 0, payload, CompressionMode::Never)
            .unwrap();
        dm.flush().unwrap();
        fid
    };

    // Hold an OS-level `fcntl(F_WRLCK)` lock from a separate process (POSIX `fcntl` locks are per-process).
    let exe = std::env::current_exe().unwrap();
    let mut child = Command::new(exe)
        .arg("--exact")
        .arg("child_lock_holder_helper")
        .arg("--nocapture")
        .env("OIFS_SEC_LOCK_CHILD_IMG", &img)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
        .unwrap();
    let mut stdout = BufReader::new(child.stdout.take().unwrap());
    let mut line = String::new();
    loop {
        line.clear();
        let n = stdout.read_line(&mut line).unwrap();
        assert!(n > 0, "lock-holder child exited before signaling LOCKED");
        if line.trim() == "LOCKED" {
            break;
        }
    }

    // Competing create_encrypted while live lock is held must fail with Locking AND never truncate the image.
    let err = DiskManager::create_encrypted(&img, 4 * 1024 * 1024, "pw")
        .err()
        .expect("competing create_encrypted should fail while image lock is held");
    assert!(
        matches!(err, DiskManagerError::Locking(_)),
        "expected Locking error, got {err:?}"
    );

    if let Some(mut stdin) = child.stdin.take() {
        let _ = writeln!(stdin, "DONE");
    }
    assert!(child.wait().unwrap().success());

    assert_eq!(std::fs::metadata(&img).unwrap().len(), 2 * 1024 * 1024);
    let dm = DiskManager::open(&img, 0).unwrap();
    assert_eq!(dm.read_data(fid).unwrap(), payload);

    // Tiny image sizes must return FileTooSmall cleanly rather than panicking in SuperBlock::new_v3.
    let tiny = dir.path().join("tiny.img");
    assert!(matches!(
        DiskManager::open(&tiny, 4 * 4096),
        Err(DiskManagerError::FileTooSmall)
    ));
    let tiny_j = dir.path().join("tiny_j.img");
    assert!(matches!(
        DiskManager::open_journaled(&tiny_j, 38 * 4096),
        Err(DiskManagerError::FileTooSmall)
    ));
}

#[test]
fn test_fuse_open_then_unlink_rejects_stale_handle_read_and_write() {
    let dir = tempdir().unwrap();
    let img = dir.path().join("fuse_stale.img");
    let dm = DiskManager::open(&img, 2 * 1024 * 1024).unwrap();
    let fuse = OifsFuseState::new(FuseMountOptions::default());

    let (entry1, open1) = fuse
        .create(&dm, 1, "temp.txt", libc::O_RDWR as u32, 0o644)
        .unwrap();
    assert_eq!(
        fuse.write(&dm, entry1.attr.ino, open1.fh, 0, b"first_file_bytes", 0)
            .unwrap(),
        16
    );

    // Unlink while fh is open must invalidate fh.
    fuse.unlink(&dm, 1, "temp.txt").unwrap();

    // New file likely reuses inode 1 / freed data blocks.
    let (entry2, open2) = fuse
        .create(&dm, 1, "new.txt", libc::O_RDWR as u32, 0o644)
        .unwrap();
    assert_eq!(
        fuse.write(&dm, entry2.attr.ino, open2.fh, 0, b"SECOND_SECRET", 0)
            .unwrap(),
        13
    );

    // Old handle must be rejected (-EBADF) and never read or overwrite `new.txt`!
    assert_eq!(
        fuse.read(&dm, entry1.attr.ino, open1.fh, 0, 16),
        Err(-libc::EBADF)
    );
    assert_eq!(
        fuse.write(&dm, entry1.attr.ino, open1.fh, 0, b"CORRUPT", 0),
        Err(-libc::EBADF)
    );
    assert_eq!(
        fuse.read(&dm, entry2.attr.ino, open2.fh, 0, 13).unwrap(),
        b"SECOND_SECRET"
    );

    // Direct nodeid access on an unallocated inode (fh=0) must return -ESTALE.
    let bogus_nodeid = inode_to_nodeid(50).unwrap();
    assert_eq!(fuse.getattr(&dm, bogus_nodeid), Err(-libc::ESTALE));
    assert_eq!(fuse.read(&dm, bogus_nodeid, 0, 0, 16), Err(-libc::ESTALE));
}

#[test]
fn test_nfs_forged_and_deleted_handles_return_nfs3err_stale() {
    let dir = tempdir().unwrap();
    let img = dir.path().join("nfs_stale.img");
    let dm = Arc::new(DiskManager::open(&img, 2 * 1024 * 1024).unwrap());
    let root = dm.superblock().root_inode;
    let fid = dm.create_file(root, "victim.txt").unwrap();
    dm.write_data(fid, 0, b"secret_victim", CompressionMode::Never)
        .unwrap();

    let nfs = OifsNfsFs::from_arc(Arc::clone(&dm), NfsMountOptions::default());

    // 1. MNT "/" to obtain session fs_generation
    let mut mnt_args = XdrWriter::new();
    mnt_args.write_string("/");
    let mnt_reply = nfs.dispatch_rpc(&build_rpc_call(
        1,
        MOUNT_PROGRAM,
        MOUNT_VERSION_3,
        MNTPROC3_MNT,
        &mnt_args.into_bytes(),
    ));
    assert_eq!(nfs_reply_status(&mnt_reply), MNT3_OK);

    // Delete victim.txt (inode `fid` is now unallocated)
    dm.delete_file(root, "victim.txt").unwrap();

    // Try both the deleted handle and an unallocated forged handle with valid fs_generation
    for bad_inode in [fid, 99u64] {
        let bad_fh = NfsFileHandle::new(nfs.fs_generation(), bad_inode).to_bytes();

        // GETATTR
        let mut ga = XdrWriter::with_capacity(NFS_FILE_HANDLE_LEN + 8);
        ga.write_opaque(&bad_fh);
        let ga_reply = nfs.dispatch_rpc(&build_rpc_call(
            2,
            NFS_PROGRAM,
            NFS_VERSION_3,
            NFSPROC3_GETATTR,
            &ga.into_bytes(),
        ));
        assert_eq!(nfs_reply_status(&ga_reply), NFS3ERR_STALE);

        // READ
        let mut rd = XdrWriter::with_capacity(NFS_FILE_HANDLE_LEN + 24);
        rd.write_opaque(&bad_fh);
        rd.write_u64(0);
        rd.write_u32(64);
        let rd_reply = nfs.dispatch_rpc(&build_rpc_call(
            3,
            NFS_PROGRAM,
            NFS_VERSION_3,
            NFSPROC3_READ,
            &rd.into_bytes(),
        ));
        assert_eq!(nfs_reply_status(&rd_reply), NFS3ERR_STALE);

        // WRITE
        let mut wr = XdrWriter::with_capacity(NFS_FILE_HANDLE_LEN + 32);
        wr.write_opaque(&bad_fh);
        wr.write_u64(0);
        wr.write_u32(4);
        wr.write_u32(UNSTABLE);
        wr.write_opaque(b"PWN!");
        let wr_reply = nfs.dispatch_rpc(&build_rpc_call(
            4,
            NFS_PROGRAM,
            NFS_VERSION_3,
            NFSPROC3_WRITE,
            &wr.into_bytes(),
        ));
        assert_eq!(nfs_reply_status(&wr_reply), NFS3ERR_STALE);

        // SETATTR
        let mut sa = XdrWriter::with_capacity(NFS_FILE_HANDLE_LEN + 48);
        sa.write_opaque(&bad_fh);
        for _ in 0..6 {
            sa.write_bool(false);
        }
        sa.write_bool(false); // no guard
        let sa_reply = nfs.dispatch_rpc(&build_rpc_call(
            5,
            NFS_PROGRAM,
            NFS_VERSION_3,
            NFSPROC3_SETATTR,
            &sa.into_bytes(),
        ));
        assert_eq!(nfs_reply_status(&sa_reply), NFS3ERR_STALE);
    }

    // Verify creating another file right after deletion was never touched by stale NFS ops.
    let f2 = dm.create_file(root, "fresh.txt").unwrap();
    assert_eq!(dm.read_data(f2).unwrap().len(), 0);
    let _ = std::io::empty().read(&mut [0u8; 1]);
}

fn build_auth_sys_cred(uid: u32, gid: u32) -> Vec<u8> {
    let mut w = XdrWriter::with_capacity(64);
    w.write_u32(1); // stamp
    w.write_string("localhost");
    w.write_u32(uid);
    w.write_u32(gid);
    w.write_u32(1); // gids.len()
    w.write_u32(gid);
    w.into_bytes()
}

fn build_rpc_call_auth_sys(
    xid: u32,
    prog: u32,
    vers: u32,
    proc_num: u32,
    uid: u32,
    gid: u32,
    args: &[u8],
) -> Vec<u8> {
    let cred = build_auth_sys_cred(uid, gid);
    let mut w = XdrWriter::with_capacity(64 + cred.len() + args.len());
    w.write_u32(xid);
    w.write_u32(RPC_MSG_CALL);
    w.write_u32(RPC_VERSION_2);
    w.write_u32(prog);
    w.write_u32(vers);
    w.write_u32(proc_num);
    w.write_u32(RPC_AUTH_SYS);
    w.write_opaque(&cred);
    w.write_u32(RPC_AUTH_NONE);
    w.write_u32(0);
    let mut bytes = w.into_bytes();
    bytes.extend_from_slice(args);
    bytes
}

#[test]
fn test_ipc_rejects_symlinked_runtime_dir_and_verifies_uds_peer_uid() {
    use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};

    let tmp = tempfile::tempdir().unwrap();
    let euid = unsafe { libc::geteuid() };

    // 1. Overly broad 0755 own runtime dir must be tightened to 0700.
    let broad = tmp.path().join("broad_runtime");
    std::fs::create_dir(&broad).unwrap();
    std::fs::set_permissions(&broad, std::fs::Permissions::from_mode(0o755)).unwrap();
    let resolved =
        oifs::ipc::resolve_private_runtime_dir_with(Some(broad.as_os_str()), tmp.path(), euid)
            .expect("owned 0755 dir should tighten cleanly to 0700");
    assert_eq!(
        std::fs::symlink_metadata(&broad).unwrap().mode() & 0o777,
        0o700
    );
    assert_eq!(
        std::fs::symlink_metadata(&resolved).unwrap().mode() & 0o777,
        0o700
    );

    // 2. Symlinked runtime directory (e.g. XDG_RUNTIME_DIR or /tmp/oifs-<uid> hijack) must fail.
    let decoy = tmp.path().join("decoy_target");
    std::fs::create_dir(&decoy).unwrap();
    let link_dir = tmp.path().join("symlink_runtime");
    symlink(&decoy, &link_dir).unwrap();
    let err =
        oifs::ipc::resolve_private_runtime_dir_with(Some(link_dir.as_os_str()), tmp.path(), euid)
            .expect_err("symlinked runtime dir must be rejected");
    assert_eq!(err.kind(), std::io::ErrorKind::PermissionDenied);

    let tmp_sub = tmp.path().join("temp_base");
    std::fs::create_dir(&tmp_sub).unwrap();
    let uid_dir_link = tmp_sub.join(format!("oifs-{euid}"));
    symlink(&decoy, &uid_dir_link).unwrap();
    let fallback_err = oifs::ipc::resolve_private_runtime_dir_with(None, &tmp_sub, euid)
        .expect_err("symlinked /tmp/oifs-<uid> fallback dir must be rejected");
    assert_eq!(fallback_err.kind(), std::io::ErrorKind::PermissionDenied);

    // 3. Real Local UDS session succeeds, verifies peer UID, and sets 0600 on token file.
    let img = tmp.path().join("uds_hardened.img");
    let master = OifsSession::open_ipc(&img, 2 * 1024 * 1024).unwrap();
    assert!(master.is_direct());
    let proxy = OifsSession::open_ipc(&img, 0).unwrap();
    assert!(!proxy.is_direct());
    let fid = proxy.create_file(0, "verified_peer.txt").unwrap();
    proxy
        .write_data(fid, 0, b"peer-uid-ok", CompressionMode::Never)
        .unwrap();
    assert_eq!(master.read_data(fid).unwrap(), b"peer-uid-ok");

    let tok_path = oifs::ipc::get_token_path(&img);
    let tok_meta = std::fs::symlink_metadata(&tok_path).unwrap();
    assert!(!tok_meta.file_type().is_symlink());
    assert_eq!(tok_meta.uid(), euid);
    assert_eq!(tok_meta.mode() & 0o077, 0);
}

#[test]
fn test_nfs_enforces_auth_sys_uid_seal_mount_and_csprng_handles() {
    let dir = tempdir().unwrap();
    let img = dir.path().join("nfs_uid_gate.img");
    let dm = Arc::new(DiskManager::open(&img, 2 * 1024 * 1024).unwrap());

    let nfs_a = OifsNfsFs::from_arc(
        Arc::clone(&dm),
        NfsMountOptions {
            uid: 1000,
            gid: 1000,
            allow_other: false,
            require_auth_sys: true,
            ..NfsMountOptions::default()
        },
    );
    let nfs_b = OifsNfsFs::from_arc(Arc::clone(&dm), NfsMountOptions::default());
    assert_ne!(
        nfs_a.fs_generation(),
        nfs_b.fs_generation(),
        "NFS session generation must use CSPRNG entropy"
    );

    let mut mnt_args = XdrWriter::new();
    mnt_args.write_string("/");
    let mnt_bytes = mnt_args.into_bytes();

    // Non-owner AUTH_SYS (uid=2000) is denied MNT even before seal_mount().
    let denied_mnt = nfs_a.dispatch_rpc(&build_rpc_call_auth_sys(
        1,
        MOUNT_PROGRAM,
        MOUNT_VERSION_3,
        MNTPROC3_MNT,
        2000,
        2000,
        &mnt_bytes,
    ));
    assert_eq!(nfs_reply_status(&denied_mnt), MNT3ERR_ACCES);

    // Owner AUTH_SYS (uid=1000) succeeds before seal_mount().
    let ok_mnt = nfs_a.dispatch_rpc(&build_rpc_call_auth_sys(
        2,
        MOUNT_PROGRAM,
        MOUNT_VERSION_3,
        MNTPROC3_MNT,
        1000,
        1000,
        &mnt_bytes,
    ));
    let mut mr = XdrReader::new(&ok_mnt);
    let _ = mr.read_u32(); // xid
    let _ = mr.read_u32(); // REPLY
    assert_eq!(mr.read_u32(), Some(RPC_REPLY_MSG_ACCEPTED));
    let _ = mr.read_u32(); // verf_flavor
    let _ = mr.read_opaque(400);
    assert_eq!(mr.read_u32(), Some(RPC_ACCEPT_SUCCESS));
    assert_eq!(mr.read_u32(), Some(MNT3_OK));
    let root_fh = mr.read_opaque(64).unwrap().to_vec();

    // Seal mount after OS mount handshake: MNT must reject and EXPORT must be empty.
    nfs_a.seal_mount();
    let sealed_mnt = nfs_a.dispatch_rpc(&build_rpc_call_auth_sys(
        3,
        MOUNT_PROGRAM,
        MOUNT_VERSION_3,
        MNTPROC3_MNT,
        1000,
        1000,
        &mnt_bytes,
    ));
    assert_eq!(nfs_reply_status(&sealed_mnt), MNT3ERR_ACCES);

    let sealed_export = nfs_a.dispatch_rpc(&build_rpc_call_auth_sys(
        4,
        MOUNT_PROGRAM,
        MOUNT_VERSION_3,
        MNTPROC3_EXPORT,
        1000,
        1000,
        &[],
    ));
    let mut er = XdrReader::new(&sealed_export);
    let _ = er.read_u32();
    let _ = er.read_u32();
    assert_eq!(er.read_u32(), Some(RPC_REPLY_MSG_ACCEPTED));
    let _ = er.read_u32();
    let _ = er.read_opaque(400);
    assert_eq!(er.read_u32(), Some(RPC_ACCEPT_SUCCESS));
    assert_eq!(er.read_bool(), Some(false));

    // NFS GETATTR checks AUTH_NONE -> AUTH_TOOWEAK, other UID -> NFS3ERR_ACCES, owner UID -> NFS3_OK.
    let mut ga_args = XdrWriter::with_capacity(NFS_FILE_HANDLE_LEN + 8);
    ga_args.write_opaque(&root_fh);
    let ga_bytes = ga_args.into_bytes();

    let auth_none_ga = nfs_a.dispatch_rpc(&build_rpc_call_auth_none(
        5,
        NFS_PROGRAM,
        NFS_VERSION_3,
        NFSPROC3_GETATTR,
        &ga_bytes,
    ));
    let mut dr = XdrReader::new(&auth_none_ga);
    assert_eq!(dr.read_u32(), Some(5));
    assert_eq!(dr.read_u32(), Some(RPC_MSG_REPLY));
    assert_eq!(dr.read_u32(), Some(RPC_REPLY_MSG_DENIED));
    assert_eq!(dr.read_u32(), Some(RPC_REJECT_AUTH_ERROR));
    assert_eq!(dr.read_u32(), Some(RPC_AUTH_TOOWEAK));

    let other_uid_ga = nfs_a.dispatch_rpc(&build_rpc_call_auth_sys(
        6,
        NFS_PROGRAM,
        NFS_VERSION_3,
        NFSPROC3_GETATTR,
        2000,
        2000,
        &ga_bytes,
    ));
    assert_eq!(nfs_reply_status(&other_uid_ga), NFS3ERR_ACCES);

    let owner_uid_ga = nfs_a.dispatch_rpc(&build_rpc_call_auth_sys(
        7,
        NFS_PROGRAM,
        NFS_VERSION_3,
        NFSPROC3_GETATTR,
        1000,
        1000,
        &ga_bytes,
    ));
    assert_eq!(nfs_reply_status(&owner_uid_ga), NFS3_OK);

    // Explicit allow_other: true permits non-owner UID 2000.
    let nfs_shared = OifsNfsFs::from_arc(
        Arc::clone(&dm),
        NfsMountOptions {
            uid: 1000,
            gid: 1000,
            allow_other: true,
            require_auth_sys: true,
            ..NfsMountOptions::default()
        },
    );
    let shared_fh = nfs_shared.root_handle().to_bytes();
    let mut shared_ga_args = XdrWriter::with_capacity(NFS_FILE_HANDLE_LEN + 8);
    shared_ga_args.write_opaque(&shared_fh);
    let shared_ga = nfs_shared.dispatch_rpc(&build_rpc_call_auth_sys(
        8,
        NFS_PROGRAM,
        NFS_VERSION_3,
        NFSPROC3_GETATTR,
        2000,
        2000,
        &shared_ga_args.into_bytes(),
    ));
    assert_eq!(nfs_reply_status(&shared_ga), NFS3_OK);
}

fn encode_sattr3_size(size: Option<u64>) -> Vec<u8> {
    let mut w = XdrWriter::with_capacity(32);
    w.write_bool(false); // mode
    w.write_bool(false); // uid
    w.write_bool(false); // gid
    if let Some(sz) = size {
        w.write_bool(true);
        w.write_u64(sz);
    } else {
        w.write_bool(false);
    }
    w.write_u32(0); // atime DONT_CHANGE
    w.write_u32(0); // mtime DONT_CHANGE
    w.into_bytes()
}

fn build_nfs_create_args(
    dir_fh: &[u8; NFS_FILE_HANDLE_LEN],
    name: &str,
    create_mode: u32,
    size: Option<u64>,
) -> Vec<u8> {
    let mut w = XdrWriter::with_capacity(96 + name.len());
    w.write_opaque(dir_fh);
    w.write_string(name);
    w.write_u32(create_mode);
    if create_mode == oifs::nfs::CREATE_EXCLUSIVE {
        w.write_fixed_opaque(&[1u8; 8]);
    } else {
        let sattr = encode_sattr3_size(size);
        let mut out = w.into_bytes();
        out.extend_from_slice(&sattr);
        return out;
    }
    w.into_bytes()
}

fn parse_nfs_create_reply(reply: &[u8]) -> (u32, Option<u64>) {
    let mut r = XdrReader::new(reply);
    let _xid = r.read_u32().unwrap();
    let _msg_type = r.read_u32().unwrap();
    let _reply_stat = r.read_u32().unwrap();
    let _verf_flavor = r.read_u32().unwrap();
    let _ = r.read_opaque(64).unwrap();
    let accept_stat = r.read_u32().unwrap();
    assert_eq!(accept_stat, RPC_ACCEPT_SUCCESS);
    let status = r.read_u32().unwrap();
    if status != NFS3_OK {
        return (status, None);
    }
    let fh_follows = r.read_bool().unwrap();
    assert!(fh_follows);
    let fh_bytes = r.read_opaque(64).unwrap();
    let fh = NfsFileHandle::from_bytes(fh_bytes).unwrap();
    (status, Some(fh.inode_id))
}

fn parse_nfs_lookup_inode(reply: &[u8]) -> Result<u64, u32> {
    let mut r = XdrReader::new(reply);
    let _xid = r.read_u32().unwrap();
    let _msg_type = r.read_u32().unwrap();
    let _reply_stat = r.read_u32().unwrap();
    let _verf_flavor = r.read_u32().unwrap();
    let _ = r.read_opaque(64).unwrap();
    let accept_stat = r.read_u32().unwrap();
    assert_eq!(accept_stat, RPC_ACCEPT_SUCCESS);
    let status = r.read_u32().unwrap();
    if status != NFS3_OK {
        return Err(status);
    }
    let fh_bytes = r.read_opaque(64).unwrap();
    Ok(NfsFileHandle::from_bytes(fh_bytes).unwrap().inode_id)
}

#[test]
fn test_nfs_create_unchecked_rejects_existing_directory_and_encrypted_set_size() {
    use oifs::nfs::{
        CREATE_EXCLUSIVE, CREATE_GUARDED, CREATE_UNCHECKED, NFS3ERR_EXIST, NFS3ERR_ISDIR,
        NFSPROC3_CREATE,
    };

    let tmp = tempdir().unwrap();

    // 1. Plain image: CREATE_UNCHECKED on existing directory must return NFS3ERR_ISDIR (both None & Some(sz)).
    let plain_img = tmp.path().join("nfs_create_dir_plain.img");
    let dm = Arc::new(DiskManager::open(&plain_img, 4 * 1024 * 1024).unwrap());
    let root = dm.superblock().root_inode;
    let dir_id = dm.create_directory(root, "existing_dir").unwrap();
    let nfs = OifsNfsFs::from_arc(Arc::clone(&dm), NfsMountOptions::default());
    let root_fh = nfs.root_handle().to_bytes();

    for size_opt in [None, Some(4096u64)] {
        let args = build_nfs_create_args(&root_fh, "existing_dir", CREATE_UNCHECKED, size_opt);
        let reply = nfs.dispatch_rpc(&build_rpc_call(
            1,
            NFS_PROGRAM,
            NFS_VERSION_3,
            NFSPROC3_CREATE,
            &args,
        ));
        let (status, opt_id) = parse_nfs_create_reply(&reply);
        assert_eq!(status, NFS3ERR_ISDIR, "size_opt={size_opt:?}");
        assert!(opt_id.is_none());
    }
    assert_eq!(
        dm.read_allocated_inode(dir_id).unwrap().mode,
        oifs::inode::FileType::Directory
    );

    // 2. Encrypted journaled image: CREATE_UNCHECKED with set_size > 0 encrypts zero-extended payload.
    let enc_img = tmp.path().join("nfs_create_enc.img");
    let enc_dm = Arc::new(
        DiskManager::create_encrypted_journaled(&enc_img, 8 * 1024 * 1024, "secret-pass").unwrap(),
    );
    let enc_nfs = OifsNfsFs::from_arc(Arc::clone(&enc_dm), NfsMountOptions::default());
    let enc_root_fh = enc_nfs.root_handle().to_bytes();

    let args_new =
        build_nfs_create_args(&enc_root_fh, "zero_ext.bin", CREATE_UNCHECKED, Some(4096));
    let reply_new = enc_nfs.dispatch_rpc(&build_rpc_call(
        2,
        NFS_PROGRAM,
        NFS_VERSION_3,
        NFSPROC3_CREATE,
        &args_new,
    ));
    let (status_new, fid_opt) = parse_nfs_create_reply(&reply_new);
    assert_eq!(status_new, NFS3_OK);
    let fid = fid_opt.unwrap();
    let f_ino = enc_dm.read_allocated_inode(fid).unwrap();
    assert!(f_ino.encrypted, "extended zero file must be encrypted");
    assert_eq!(f_ino.size, 4096 + 16);
    assert_eq!(enc_dm.read_data(fid).unwrap(), vec![0u8; 4096]);

    // Guarded & Exclusive must reject existing entry with NFS3ERR_EXIST.
    for mode in [CREATE_GUARDED, CREATE_EXCLUSIVE] {
        let dup_args = build_nfs_create_args(&enc_root_fh, "zero_ext.bin", mode, Some(0));
        let dup_reply = enc_nfs.dispatch_rpc(&build_rpc_call(
            3,
            NFS_PROGRAM,
            NFS_VERSION_3,
            NFSPROC3_CREATE,
            &dup_args,
        ));
        let (st, _) = parse_nfs_create_reply(&dup_reply);
        assert_eq!(st, NFS3ERR_EXIST);
    }

    // CREATE_UNCHECKED with smaller size truncates cleanly while remaining encrypted & readable.
    let trunc_args =
        build_nfs_create_args(&enc_root_fh, "zero_ext.bin", CREATE_UNCHECKED, Some(128));
    let trunc_reply = enc_nfs.dispatch_rpc(&build_rpc_call(
        4,
        NFS_PROGRAM,
        NFS_VERSION_3,
        NFSPROC3_CREATE,
        &trunc_args,
    ));
    let (trunc_st, trunc_fid) = parse_nfs_create_reply(&trunc_reply);
    assert_eq!(trunc_st, NFS3_OK);
    assert_eq!(trunc_fid, Some(fid));
    assert_eq!(enc_dm.read_data(fid).unwrap(), vec![0u8; 128]);
    assert!(enc_dm.verify_integrity().unwrap().is_clean);
}

#[test]
fn test_parent_index_collision_and_concurrent_lookup_rename_rmdir() {
    const DEFAULT_FAST_PARENT_SLOTS: usize = 1024;
    use oifs::nfs::{NFSPROC3_LOOKUP, NFSPROC3_READDIRPLUS};
    use std::sync::atomic::{AtomicBool, Ordering};

    let tmp = tempdir().unwrap();
    let img = tmp.path().join("parent_index_race.img");
    let dm = Arc::new(DiskManager::open_journaled(&img, 16 * 1024 * 1024).unwrap());
    let root = dm.superblock().root_inode;

    // Create directories p1, p2 and colliding child dirs d_low / d_high (same slot mod 1024).
    let fs = Arc::new(OifsFuseState::new(FuseMountOptions::default()));
    let nfs = Arc::new(OifsNfsFs::from_arc(
        Arc::clone(&dm),
        NfsMountOptions::default(),
    ));

    let p1 = fs.mkdir(&dm, FUSE_ROOT_ID, "p1", 0o755).unwrap().nodeid;
    let p2 = fs.mkdir(&dm, FUSE_ROOT_ID, "p2", 0o755).unwrap().nodeid;
    let p1_ino = p1 - 1;
    let p2_ino = p2 - 1;

    let d_low_ent = fs.mkdir(&dm, p1, "d_low", 0o755).unwrap();
    let d_low_ino = d_low_ent.nodeid - 1;
    let target_slot = (d_low_ino as usize) & (DEFAULT_FAST_PARENT_SLOTS - 1);

    // Advance inode allocator with temporary files until the next created directory hits the same slot.
    let junk_dir = dm.create_directory(root, "junk").unwrap();
    for i in 0..(DEFAULT_FAST_PARENT_SLOTS + 8) {
        let j = dm.create_file(junk_dir, &format!("j_{i}")).unwrap();
        if (((j + 1) as usize) & (DEFAULT_FAST_PARENT_SLOTS - 1)) == target_slot {
            break;
        }
    }
    let d_high_ent = fs.mkdir(&dm, p2, "d_high", 0o755).unwrap();
    let d_high_ino = d_high_ent.nodeid - 1;
    if ((d_high_ino as usize) & (DEFAULT_FAST_PARENT_SLOTS - 1)) == target_slot {
        // Removing d_high must not clobber d_low's parent entry.
        fs.rmdir(&dm, p2, "d_high").unwrap();
        let dotdot = fs
            .readdir(&dm, d_low_ent.nodeid, 0, 0, 4096)
            .unwrap()
            .into_iter()
            .find(|e| e.name == "..")
            .unwrap();
        assert_eq!(dotdot.ino, p1);
    }

    // Populate p1 and p2 with mover_fuse and mover_nfs to race concurrent rename vs lookup/readdir.
    let mover_fuse = fs.mkdir(&dm, p1, "mover_fuse", 0o755).unwrap().nodeid;
    let mover_nfs = dm.create_directory(p1_ino, "mover_nfs").unwrap();
    let mover_nfs_fh = NfsFileHandle::new(nfs.fs_generation(), mover_nfs).to_bytes();

    // Prime NFS cache initially.
    let p1_fh = NfsFileHandle::new(nfs.fs_generation(), p1_ino).to_bytes();
    let mut lk_prime = XdrWriter::with_capacity(64);
    lk_prime.write_opaque(&p1_fh);
    lk_prime.write_string("mover_nfs");
    let prime_rep = nfs.dispatch_rpc(&build_rpc_call(
        1,
        NFS_PROGRAM,
        NFS_VERSION_3,
        NFSPROC3_LOOKUP,
        &lk_prime.into_bytes(),
    ));
    assert_eq!(parse_nfs_lookup_inode(&prime_rep), Ok(mover_nfs));

    let stop = Arc::new(AtomicBool::new(false));
    let mut readers = Vec::new();
    for tid in 0..2 {
        let dm_r = Arc::clone(&dm);
        let fs_r = Arc::clone(&fs);
        let nfs_r = Arc::clone(&nfs);
        let stop_r = Arc::clone(&stop);
        readers.push(std::thread::spawn(move || {
            let mut xid = 100u32 + tid * 10_000;
            while !stop_r.load(Ordering::Relaxed) {
                let _ = fs_r.lookup(&dm_r, p1, "mover_fuse");
                let _ = fs_r.lookup(&dm_r, p2, "mover_fuse");
                let _ = fs_r.readdir(&dm_r, mover_fuse, 0, 0, 4096);

                let mut args_lk = XdrWriter::with_capacity(64);
                args_lk.write_opaque(&p1_fh);
                args_lk.write_string("mover_nfs");
                xid += 1;
                let _ = nfs_r.dispatch_rpc(&build_rpc_call(
                    xid,
                    NFS_PROGRAM,
                    NFS_VERSION_3,
                    NFSPROC3_LOOKUP,
                    &args_lk.into_bytes(),
                ));

                let mut args_rdp = XdrWriter::with_capacity(48);
                args_rdp.write_opaque(&p1_fh);
                args_rdp.write_u64(0);
                args_rdp.write_fixed_opaque(&[0u8; 8]);
                args_rdp.write_u32(4096);
                args_rdp.write_u32(8192);
                xid += 1;
                let _ = nfs_r.dispatch_rpc(&build_rpc_call(
                    xid,
                    NFS_PROGRAM,
                    NFS_VERSION_3,
                    NFSPROC3_READDIRPLUS,
                    &args_rdp.into_bytes(),
                ));
            }
        }));
    }

    let p2_fh = NfsFileHandle::new(nfs.fs_generation(), p2_ino).to_bytes();
    let mut mover_in_p2 = false;
    for round in 0..60 {
        let (from_node, to_node, from_fh, to_fh) = if mover_in_p2 {
            (p2, p1, &p2_fh, &p1_fh)
        } else {
            (p1, p2, &p1_fh, &p2_fh)
        };
        fs.rename(&dm, from_node, "mover_fuse", to_node, "mover_fuse", 0)
            .unwrap();

        let mut rn_args = XdrWriter::with_capacity(128);
        rn_args.write_opaque(from_fh);
        rn_args.write_string("mover_nfs");
        rn_args.write_opaque(to_fh);
        rn_args.write_string("mover_nfs");
        let rn_rep = nfs.dispatch_rpc(&build_rpc_call(
            1000 + round,
            NFS_PROGRAM,
            NFS_VERSION_3,
            oifs::nfs::NFSPROC3_RENAME,
            &rn_args.into_bytes(),
        ));
        assert_eq!(nfs_reply_status(&rn_rep), NFS3_OK);
        mover_in_p2 = !mover_in_p2;
    }

    stop.store(true, Ordering::Release);
    for r in readers {
        r.join().unwrap();
    }

    let (expected_fuse_parent, expected_nfs_parent) = if mover_in_p2 {
        (p2, p2_ino)
    } else {
        (p1, p1_ino)
    };
    let fuse_dotdot = fs
        .readdir(&dm, mover_fuse, 0, 0, 4096)
        .unwrap()
        .into_iter()
        .find(|e| e.name == "..")
        .unwrap();
    assert_eq!(fuse_dotdot.ino, expected_fuse_parent);

    let mut dotdot_args = XdrWriter::with_capacity(48);
    dotdot_args.write_opaque(&mover_nfs_fh);
    dotdot_args.write_string("..");
    let dotdot_rep = nfs.dispatch_rpc(&build_rpc_call(
        9999,
        NFS_PROGRAM,
        NFS_VERSION_3,
        NFSPROC3_LOOKUP,
        &dotdot_args.into_bytes(),
    ));
    assert_eq!(parse_nfs_lookup_inode(&dotdot_rep), Ok(expected_nfs_parent));
    assert!(dm.verify_integrity().unwrap().is_clean);
}

#[test]
fn test_fuse_and_nfs_atomic_rename_noreplace_unlink_rmdir_toctou_races() {
    use oifs::nfs::{
        NFS3ERR_ISDIR, NFS3ERR_NOENT, NFS3ERR_NOTDIR, NFS3ERR_NOTEMPTY, NFSPROC3_REMOVE,
        NFSPROC3_RMDIR,
    };

    let tmp = tempdir().unwrap();

    for (tag, journaled, password) in [
        ("plain", false, None),
        ("journaled", true, None),
        ("encrypted_journaled", true, Some("race-pw")),
    ] {
        let img = tmp.path().join(format!("toctou_{tag}.img"));
        let dm = match (journaled, password) {
            (false, None) => Arc::new(DiskManager::open(&img, 8 * 1024 * 1024).unwrap()),
            (true, None) => Arc::new(DiskManager::open_journaled(&img, 8 * 1024 * 1024).unwrap()),
            (true, Some(pw)) => Arc::new(
                DiskManager::create_encrypted_journaled(&img, 8 * 1024 * 1024, pw).unwrap(),
            ),
            _ => unreachable!(),
        };
        let root = dm.superblock().root_inode;
        let fs = Arc::new(OifsFuseState::new(FuseMountOptions::default()));
        let nfs = Arc::new(OifsNfsFs::from_arc(
            Arc::clone(&dm),
            NfsMountOptions::default(),
        ));
        let root_fh = nfs.root_handle().to_bytes();

        // 1. Race FUSE RENAME_NOREPLACE against concurrent destination creation.
        for i in 0..40usize {
            let src_name = format!("src_{i}");
            let dst_name = format!("dst_{i}");
            let src_payload = format!("SRC-{tag}-{i}").into_bytes();
            let src_id = dm
                .create_file_with_data(root, &src_name, &src_payload, CompressionMode::Never)
                .unwrap();

            let dm1 = Arc::clone(&dm);
            let fs1 = Arc::clone(&fs);
            let s1 = src_name.clone();
            let d1 = dst_name.clone();
            let t_rename = std::thread::spawn(move || {
                fs1.rename(
                    &dm1,
                    FUSE_ROOT_ID,
                    &s1,
                    FUSE_ROOT_ID,
                    &d1,
                    FUSE_RENAME_NOREPLACE,
                )
            });

            let dm2 = Arc::clone(&dm);
            let d2 = dst_name.clone();
            let t_create = std::thread::spawn(move || {
                dm2.create_file_with_data(root, &d2, b"DST-WINNER", CompressionMode::Never)
            });

            let rn_res = t_rename.join().unwrap();
            let cr_res = t_create.join().unwrap();

            match (rn_res, cr_res) {
                (Ok(()), Err(DiskManagerError::Io(ref e)))
                    if e.kind() == std::io::ErrorKind::AlreadyExists =>
                {
                    assert_eq!(dm.lookup(root, &dst_name).unwrap(), src_id);
                    assert_eq!(dm.read_data(src_id).unwrap(), src_payload);
                    assert!(dm.lookup(root, &src_name).is_err());
                }
                (Err(code), Ok(dst_id)) if code == -libc::EEXIST => {
                    assert_eq!(dm.lookup(root, &dst_name).unwrap(), dst_id);
                    assert_eq!(dm.read_data(dst_id).unwrap(), b"DST-WINNER");
                    assert_eq!(dm.read_data(src_id).unwrap(), src_payload);
                }
                other => panic!("{tag} iter={i}: unexpected NOREPLACE race outcome: {other:?}"),
            }
        }

        // 2. Race unlink / NFS REMOVE against type swaps (file <-> non-empty dir):
        // unlink/REMOVE must NEVER delete a directory.
        let mut t1_handles = Vec::new();
        for _ in 0..2 {
            let dm_t = Arc::clone(&dm);
            let fs_t = Arc::clone(&fs);
            let nfs_t = Arc::clone(&nfs);
            t1_handles.push(std::thread::spawn(move || {
                for i in 0..40u32 {
                    if i % 2 == 0 {
                        let res = fs_t.unlink(&dm_t, FUSE_ROOT_ID, "swap_unlink");
                        assert!(
                            matches!(res, Ok(()))
                                || matches!(res, Err(c) if c == -libc::ENOENT || c == -libc::EISDIR),
                            "{tag}: unexpected FUSE unlink result: {res:?}"
                        );
                    } else {
                        let mut args = XdrWriter::with_capacity(48);
                        args.write_opaque(&root_fh);
                        args.write_string("swap_unlink");
                        let rep = nfs_t.dispatch_rpc(&build_rpc_call(
                            2000 + i,
                            NFS_PROGRAM,
                            NFS_VERSION_3,
                            NFSPROC3_REMOVE,
                            &args.into_bytes(),
                        ));
                        let st = nfs_reply_status(&rep);
                        assert!(
                            matches!(st, NFS3_OK | NFS3ERR_NOENT | NFS3ERR_ISDIR),
                            "{tag}: unexpected NFS REMOVE status: {st}"
                        );
                    }
                }
            }));
        }
        for round in 0..40 {
            if let Ok(d) = dm.create_directory(root, "swap_unlink") {
                let _ = dm.create_file_with_data(d, "child.txt", b"child", CompressionMode::Never);
                let _ = dm.delete_file(d, "child.txt");
                let _ = dm.rmdir_empty(root, "swap_unlink");
            } else if let Ok(f) =
                dm.create_file_with_data(root, "swap_unlink", b"f", CompressionMode::Never)
            {
                let _ = f;
                let _ = dm.unlink_file(root, "swap_unlink");
            }
            if round % 5 == 0 {
                std::thread::yield_now();
            }
        }
        for h in t1_handles {
            h.join().unwrap();
        }

        // 3. Race rmdir / NFS RMDIR against type swaps (dir <-> regular file):
        // rmdir/RMDIR must NEVER delete a regular file.
        let keep_file_wins = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let dm_r = Arc::clone(&dm);
        let fs_r = Arc::clone(&fs);
        let nfs_r = Arc::clone(&nfs);
        let t_rmdir = std::thread::spawn(move || {
            for i in 0..40u32 {
                if i % 2 == 0 {
                    let res = fs_r.rmdir(&dm_r, FUSE_ROOT_ID, "swap_rmdir");
                    assert!(
                        matches!(res, Ok(()))
                            || matches!(
                                res,
                                Err(c) if c == -libc::ENOENT
                                    || c == -libc::ENOTDIR
                                    || c == -libc::ENOTEMPTY
                            ),
                        "{tag}: unexpected FUSE rmdir result: {res:?}"
                    );
                } else {
                    let mut args = XdrWriter::with_capacity(48);
                    args.write_opaque(&root_fh);
                    args.write_string("swap_rmdir");
                    let rep = nfs_r.dispatch_rpc(&build_rpc_call(
                        3000 + i,
                        NFS_PROGRAM,
                        NFS_VERSION_3,
                        NFSPROC3_RMDIR,
                        &args.into_bytes(),
                    ));
                    let st = nfs_reply_status(&rep);
                    assert!(
                        matches!(
                            st,
                            NFS3_OK | NFS3ERR_NOENT | NFS3ERR_NOTDIR | NFS3ERR_NOTEMPTY
                        ),
                        "{tag}: unexpected NFS RMDIR status: {st}"
                    );
                }
            }
        });
        for i in 0..40 {
            if i % 2 == 0 {
                if dm.create_directory(root, "swap_rmdir").is_ok() {
                    let _ = dm.rmdir_empty(root, "swap_rmdir");
                }
            } else if let Ok(fid) = dm.create_file_with_data(
                root,
                "swap_rmdir",
                b"regular-keep",
                CompressionMode::Never,
            ) {
                keep_file_wins.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                // rmdir race must NOT have deleted this regular file!
                assert_eq!(dm.read_data(fid).unwrap(), b"regular-keep");
                dm.unlink_file(root, "swap_rmdir").unwrap();
            }
        }
        t_rmdir.join().unwrap();
        let _ = keep_file_wins;

        assert!(
            dm.verify_integrity().unwrap().is_clean,
            "{tag}: fsck failed"
        );
    }
}

fn patch_raw_image(path: &std::path::Path, offset: usize, bytes: &[u8]) {
    let mut data = std::fs::read(path).unwrap();
    data[offset..offset + bytes.len()].copy_from_slice(bytes);
    std::fs::write(path, data).unwrap();
}

fn append_dirty_wal_tx(path: &std::path::Path) {
    let mut data = std::fs::read(path).unwrap();
    let sb: oifs::superblock::SuperBlock = bincode::deserialize(&data[..oifs::BLOCK_SIZE]).unwrap();
    assert!(sb.has_journal_layout());
    let j_start = (sb.journal_header_block() as usize) * oifs::BLOCK_SIZE;
    let j_end = j_start + (oifs::journal::JOURNAL_RESERVED_BLOCKS as usize) * oifs::BLOCK_SIZE;
    {
        let mut ring =
            oifs::journal::JournalRing::open(&mut data[j_start..j_end], oifs::BLOCK_SIZE as u64)
                .expect("open journal ring");
        ring.append(&[oifs::journal::MetadataOp::SetDataBitmap {
            block_id: sb.data_block_start + 5,
            allocated: true,
        }])
        .expect("append pending WAL tx");
    }
    std::fs::write(path, data).unwrap();
}

#[test]
fn test_w1_wrong_password_on_dirty_pre_mac_journaled_image_never_mutates_disk() {
    use oifs::encryption::EncryptionCipher;
    use oifs::storage::StorageMode;

    let tmp = tempdir().unwrap();
    let img = tmp.path().join("pre_mac_dirty_wrong_pw.img");
    {
        let dm = DiskManager::create_encrypted_with_cipher(
            &img,
            4 * 1024 * 1024,
            "right-pw",
            true,
            StorageMode::Mmap,
            EncryptionCipher::XChaCha20Poly1305,
        )
        .unwrap();
        let root = dm.superblock().root_inode;
        dm.create_file_with_data(root, "secret.txt", b"payload", CompressionMode::Never)
            .unwrap();
        dm.flush().unwrap();
    }

    // Strip header_mac [94..126) and keyslots [256..4096) to model a genuine pre-MAC v2 image,
    // then inject an uncheckpointed WAL transaction.
    patch_raw_image(&img, 94, &[0u8; 32]);
    patch_raw_image(&img, 256, &[0u8; oifs::BLOCK_SIZE - 256]);
    append_dirty_wal_tx(&img);

    let before = std::fs::read(&img).unwrap();

    assert!(matches!(
        DiskManager::open_with_options(&img, 0, Some("wrong-pw"), true, StorageMode::Mmap),
        Err(DiskManagerError::DecryptionFailed)
    ));
    assert_eq!(
        std::fs::read(&img).unwrap(),
        before,
        "open_with_options with wrong password replayed WAL before auth!"
    );

    assert!(matches!(
        DiskManager::open_with_password(&img, 0, Some("wrong-pw")),
        Err(DiskManagerError::DecryptionFailed)
    ));
    assert_eq!(
        std::fs::read(&img).unwrap(),
        before,
        "open_with_password with wrong password replayed WAL before auth!"
    );

    // Also ensure open_with_recovery_key with a wrong key never replays WAL on a dirty keyslot image.
    let img_rec = tmp.path().join("dirty_wrong_recovery.img");
    {
        let dm = DiskManager::create_encrypted_with_cipher(
            &img_rec,
            4 * 1024 * 1024,
            "right-pw",
            true,
            StorageMode::Mmap,
            EncryptionCipher::Aes256Gcm,
        )
        .unwrap();
        let _ = dm.add_recovery_keyslot([0x11u8; 16], &[0x33u8; 32]).unwrap();
        dm.flush().unwrap();
    }
    append_dirty_wal_tx(&img_rec);
    let rec_before = std::fs::read(&img_rec).unwrap();
    assert!(matches!(
        DiskManager::open_with_recovery_key(&img_rec, &[0x99u8; 32], StorageMode::Mmap, false),
        Err(DiskManagerError::DecryptionFailed)
    ));
    assert_eq!(
        std::fs::read(&img_rec).unwrap(),
        rec_before,
        "open_with_recovery_key with wrong key mutated dirty journaled image!"
    );
}

#[test]
fn test_w1_legacy_v1_write_frozen_journaled_image_never_mutates_disk() {
    use oifs::encryption::{ENCRYPTION_SCHEME_LEGACY, EncryptionCipher};
    use oifs::storage::StorageMode;

    let tmp = tempdir().unwrap();
    let img = tmp.path().join("legacy_v1_journaled.img");
    {
        let dm = DiskManager::create_encrypted_with_cipher(
            &img,
            4 * 1024 * 1024,
            "v1-pw",
            true,
            StorageMode::Mmap,
            EncryptionCipher::XChaCha20Poly1305,
        )
        .unwrap();
        dm.flush().unwrap();
    }

    // Genuine pre-keyslot legacy v1 journaled image (version=1, zero header_mac, zero [128..4096)).
    patch_raw_image(&img, 81, &[ENCRYPTION_SCHEME_LEGACY]);
    patch_raw_image(&img, 94, &[0u8; 32]);
    patch_raw_image(&img, 128, &[0u8; oifs::BLOCK_SIZE - 128]);

    // 1. Clean journal: write-frozen mount succeeds read-only and performs ZERO writes on open or drop.
    let before_clean = std::fs::read(&img).unwrap();
    {
        let dm = DiskManager::open_with_options(&img, 0, Some("v1-pw"), true, StorageMode::Mmap)
            .expect("clean legacy v1 journaled image opens write-frozen");
        assert!(dm.is_read_only());
    }
    assert_eq!(
        std::fs::read(&img).unwrap(),
        before_clean,
        "open_with_options mutated write-frozen legacy v1 clean journal image"
    );

    {
        let dm = DiskManager::open_with_password(&img, 0, Some("v1-pw"))
            .expect("open_with_password on clean legacy v1 journaled image");
        assert!(dm.is_read_only());
    }
    assert_eq!(
        std::fs::read(&img).unwrap(),
        before_clean,
        "open_with_password mutated write-frozen legacy v1 image"
    );

    // 2. Dirty journal: write-frozen mount refuses dirty WAL with ReadOnly and never mutates disk.
    append_dirty_wal_tx(&img);
    let before_dirty = std::fs::read(&img).unwrap();

    assert!(matches!(
        DiskManager::open_with_options(&img, 0, Some("v1-pw"), true, StorageMode::Mmap),
        Err(DiskManagerError::ReadOnly)
    ));
    assert_eq!(
        std::fs::read(&img).unwrap(),
        before_dirty,
        "open_with_options mutated dirty write-frozen legacy v1 image"
    );

    assert!(matches!(
        DiskManager::open_with_password(&img, 0, Some("v1-pw")),
        Err(DiskManagerError::ReadOnly)
    ));
    assert_eq!(
        std::fs::read(&img).unwrap(),
        before_dirty,
        "open_with_password mutated dirty write-frozen legacy v1 image"
    );
}
