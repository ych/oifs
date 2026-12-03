use oifs::disk::DiskManager;
use std::fs;
use std::path::Path;
use std::process::Command;

#[test]
fn test_cli_ls() {
    let path_str = "test_fs_cli.img";
    let path = Path::new(path_str);
    let total_size = 10 * 1024 * 1024; // 10MB

    if path.exists() {
        fs::remove_file(path).unwrap();
    }

    // 1. Setup FS with a file
    /*
    {
        let mut dm = DiskManager::open(path, total_size).expect("Failed to create");

        // Update root inode (Inode 0)
        let mut root_inode = dm.read_inode(0).expect("Read root inode");
        root_inode.mode = FileType::Directory;

        // Allocate a block for directory data
        let mut block_alloc = dm.data_block_allocator();
        let dir_block_id = block_alloc.allocate().expect("Allocate block");
        root_inode.blocks[0] = dir_block_id;

        // Allocate a inode for a file "hello.txt"
        let mut inode_alloc = dm.inode_allocator();
        let file_inode_id = inode_alloc.allocate().expect("Allocate inode");

        // Write file inode
        let mut file_inode = Inode::new(FileType::File);
        file_inode.size = 123;
        file_inode.modified_at = 1672531200; // Some timestamp
        dm.write_inode(file_inode_id, &file_inode).expect("Write file inode");

        // Write directory entry into dir_block
        if let Some(block_data) = dm.get_block_mut(dir_block_id) {
            let entry = DirectoryEntry {
                inode: file_inode_id,
                hash: 0, // Mock hash
                name: "hello.txt".to_string(),
            };
            let mut cursor = std::io::Cursor::new(block_data);
            entry.serialize_into(&mut cursor).expect("Serialize entry");
        }

        // Save root inode
        dm.write_inode(0, &root_inode).expect("Write root inode");
    }
    */

    // Use high level API for setup instead
    {
        let dm = DiskManager::open(path, total_size).expect("Setup");
        let root = dm.resolve_path(".").unwrap();
        // create_file checks if file exists, if it does it might error? No, checking impl.
        match dm.create_file(root, "hello.txt") {
            Ok(id) => {
                let data = vec![0u8; 123];
                dm.write_data(id, 0, &data, oifs::disk::CompressionMode::Auto)
                    .unwrap();
            }
            Err(_) => {
                // If it exists (e.g. failed cleanup), try to lookup?
                // But we remove file at start.
            }
        }
    }

    // 2. Run CLI
    let output = Command::new(env!("CARGO_BIN_EXE_oifs"))
        .args(["--image", path_str, "ls"])
        .output()
        .expect("Failed to execute command");

    let stdout = String::from_utf8(output.stdout).unwrap();
    let stderr = String::from_utf8(output.stderr).unwrap();

    println!("STDOUT:\n{}", stdout);
    println!("STDERR:\n{}", stderr);

    assert!(output.status.success());
    assert!(stdout.contains("hello.txt"));
    assert!(stdout.contains("123"));

    // Cleanup
    fs::remove_file(path).unwrap();
}

#[test]
fn test_cli_get_traversal_prevention_and_panic_free() {
    let path_str = "test_cli_traversal.img";
    let path = Path::new(path_str);
    let total_size = 5 * 1024 * 1024;

    if path.exists() {
        let _ = fs::remove_file(path);
    }

    {
        let dm = DiskManager::open(path, total_size).expect("Setup");
        let root = dm.superblock().root_inode;
        let fid = dm.create_file(root, "export_me.txt").unwrap();
        dm.write_data(
            fid,
            0,
            b"secret contents 123",
            oifs::disk::CompressionMode::Auto,
        )
        .unwrap();
    }

    // 1. Calling get with '..' must not panic (Fix)
    let out_dotdot = Command::new(env!("CARGO_BIN_EXE_oifs"))
        .args(["--image", path_str, "get", ".."])
        .output()
        .expect("run oifs");
    assert!(!out_dotdot.status.success());
    let stderr_dotdot = String::from_utf8_lossy(&out_dotdot.stderr);
    assert!(!stderr_dotdot.contains("panicked at"));

    // 2. Calling get with '/' must not panic
    let out_slash = Command::new(env!("CARGO_BIN_EXE_oifs"))
        .args(["--image", path_str, "get", "/"])
        .output()
        .expect("run oifs");
    assert!(!out_slash.status.success());
    let stderr_slash = String::from_utf8_lossy(&out_slash.stderr);
    assert!(!stderr_slash.contains("panicked at"));

    // 3. Export to an existing host directory correctly joins filename
    let temp_export_dir = "test_export_target_dir";
    let _ = fs::remove_dir_all(temp_export_dir);
    fs::create_dir_all(temp_export_dir).unwrap();

    let out_dir_export = Command::new(env!("CARGO_BIN_EXE_oifs"))
        .args(["--image", path_str, "get", "export_me.txt", temp_export_dir])
        .output()
        .expect("run oifs");
    assert!(
        out_dir_export.status.success(),
        "Export to directory failed: {}",
        String::from_utf8_lossy(&out_dir_export.stderr)
    );

    let exported_file = Path::new(temp_export_dir).join("export_me.txt");
    assert!(exported_file.exists());
    assert_eq!(
        fs::read_to_string(&exported_file).unwrap(),
        "secret contents 123"
    );

    // Cleanup
    let _ = fs::remove_dir_all(temp_export_dir);
    let _ = fs::remove_file(path);
}

#[test]
fn repro_h12_cli_transfer_same_image_and_read_only_guard() {
    let dir = tempfile::tempdir().unwrap();
    let img_path = dir.path().join("same_transfer.img");
    let img_str = img_path.to_str().unwrap();
    let bin_path = env!("CARGO_BIN_EXE_oifs");

    let payload = b"same-image transfer integrity check payload 1234567890!";
    {
        let dm = DiskManager::open_journaled(&img_path, 4 * 1024 * 1024).unwrap();
        let root = dm.superblock().root_inode;
        dm.create_file_with_data(root, "src.bin", payload, oifs::disk::CompressionMode::Never)
            .unwrap();
    }

    // 1. Transferring from `same_transfer.img` to `same_transfer.img` MUST reuse one session
    //    instead of opening two conflicting write DiskManagers.
    let ok_out = Command::new(bin_path)
        .args([
            "-i", img_str, "transfer", "--to", img_str, "--dest", "dst.bin", "src.bin",
        ])
        .output()
        .expect("run same-image transfer");
    assert!(
        ok_out.status.success(),
        "same-image transfer failed: {}",
        String::from_utf8_lossy(&ok_out.stderr)
    );

    // 2. `--read-only` transfer targeting the same image must be rejected cleanly.
    let ro_out = Command::new(bin_path)
        .args([
            "--read-only",
            "-i",
            img_str,
            "transfer",
            "--to",
            img_str,
            "--dest",
            "dst_ro.bin",
            "src.bin",
        ])
        .output()
        .expect("run read-only same-image transfer");
    assert!(!ro_out.status.success(), "read-only same-image transfer must fail");

    // 3. Reopen image and confirm integrity + copied content.
    let dm = DiskManager::open_journaled(&img_path, 0).unwrap();
    let dst_ino = dm.lookup(0, "dst.bin").unwrap();
    assert_eq!(dm.read_data(dst_ino).unwrap(), payload);
    assert!(dm.lookup(0, "dst_ro.bin").is_err());
    assert!(dm.verify_integrity().unwrap().is_clean);
}

#[test]
fn repro_m10_cli_json_fsck_put_no_orphan_and_symlink_guards() {
    let dir = tempfile::tempdir().unwrap();
    let img_path = dir.path().join("m10_cli.img");
    let img_str = img_path.to_str().unwrap();
    let bin_path = env!("CARGO_BIN_EXE_oifs");

    // 1. Corrupt bitmap on disk -> `oifs --json fsck` must print 1 JSON object AND exit non-zero.
    {
        let dm = DiskManager::open(&img_path, 4 * 1024 * 1024).unwrap();
        let root = dm.superblock().root_inode;
        let id = dm
            .create_file_with_data(
                root,
                "live.bin",
                b"live payload",
                oifs::disk::CompressionMode::Never,
            )
            .unwrap();
        let blk = dm.read_inode(id).unwrap().blocks[0];
        dm.flush().unwrap();
        drop(dm);

        // Mark `blk` free in data bitmap while inode still references it -> missing block corruption.
        let sb = {
            let dm = DiskManager::open(&img_path, 0).unwrap();
            dm.superblock()
        };
        let byte_idx = (blk - sb.data_block_start) as usize / 8;
        let bit_mask = 1u8 << ((blk - sb.data_block_start) as usize % 8);
        let bitmap_off = sb.data_bitmap_block as usize * 4096 + byte_idx;
        let mut bytes = std::fs::read(&img_path).unwrap();
        bytes[bitmap_off] &= !bit_mask;
        std::fs::write(&img_path, &bytes).unwrap();
    }

    let fsck_out = Command::new(bin_path)
        .args(["--json", "-i", img_str, "fsck"])
        .output()
        .unwrap();
    assert!(
        !fsck_out.status.success(),
        "--json fsck on corrupt image must exit non-zero"
    );
    let stdout_str = String::from_utf8_lossy(&fsck_out.stdout);
    let parsed: serde_json::Value =
        serde_json::from_str(stdout_str.trim()).expect("must output exactly one valid JSON report");
    assert_eq!(parsed["is_clean"], false);

    // 2. `put` with missing host file or unknown `--filter` must leave NO orphan 0-byte inode.
    let put_img = dir.path().join("m10_put.img");
    let put_str = put_img.to_str().unwrap();
    {
        let _dm = DiskManager::open(&put_img, 4 * 1024 * 1024).unwrap();
    }
    let bad_put = Command::new(bin_path)
        .args([
            "-i",
            put_str,
            "put",
            dir.path().join("does_not_exist_host.bin").to_str().unwrap(),
            "orphan_candidate.bin",
        ])
        .output()
        .unwrap();
    assert!(!bad_put.status.success());

    let host_src = dir.path().join("real_host.bin");
    std::fs::write(&host_src, b"hello m10").unwrap();
    let bad_filter = Command::new(bin_path)
        .args([
            "-i",
            put_str,
            "put",
            "--filter",
            "bogusfilter",
            host_src.to_str().unwrap(),
            "orphan_filter.bin",
        ])
        .output()
        .unwrap();
    assert!(!bad_filter.status.success());

    {
        let dm = DiskManager::open(&put_img, 0).unwrap();
        assert!(dm.lookup(0, "orphan_candidate.bin").is_err());
        assert!(dm.lookup(0, "orphan_filter.bin").is_err());
    }

    // 3. `create` & `get` symlink refusal on Unix.
    #[cfg(unix)]
    {
        let sym_target = dir.path().join("secret_target.txt");
        std::fs::write(&sym_target, b"untouched").unwrap();
        let sym_img = dir.path().join("dangling_sym.img");
        std::os::unix::fs::symlink(dir.path().join("missing_target.img"), &sym_img).unwrap();

        let create_sym = Command::new(bin_path)
            .args(["-i", sym_img.to_str().unwrap(), "create", "--size", "4"])
            .output()
            .unwrap();
        assert!(
            !create_sym.status.success(),
            "create must reject dangling symlink target"
        );
        assert!(!dir.path().join("missing_target.img").exists());

        // Seed file in put_img, then test `get` refuses symlink destination.
        let ok_put = Command::new(bin_path)
            .args(["-i", put_str, "put", host_src.to_str().unwrap(), "file.txt"])
            .output()
            .unwrap();
        assert!(ok_put.status.success());

        let sym_out = dir.path().join("sym_out.txt");
        std::os::unix::fs::symlink(&sym_target, &sym_out).unwrap();
        let get_sym = Command::new(bin_path)
            .args([
                "-i",
                put_str,
                "get",
                "file.txt",
                sym_out.to_str().unwrap(),
            ])
            .output()
            .unwrap();
        assert!(!get_sym.status.success(), "get must reject symlink destination");
        assert_eq!(std::fs::read(&sym_target).unwrap(), b"untouched");
    }
}
