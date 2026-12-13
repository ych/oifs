//! Regression tests for preventing encryption bypass / AEAD corruption on
//! non-zero-offset writes to encrypted images.

use oifs::disk::{CompressionMode, DiskManager};
use std::fs;
use std::path::Path;

struct EncImage {
    path: String,
}

impl EncImage {
    fn new(name: &str) -> Self {
        let path = format!("target/{}_{}.img", name, std::process::id());
        if Path::new(&path).exists() {
            let _ = fs::remove_file(&path);
        }
        Self { path }
    }
}

impl Drop for EncImage {
    fn drop(&mut self) {
        if Path::new(&self.path).exists() {
            let _ = fs::remove_file(&self.path);
        }
    }
}

/// Scenario A: a *new* file written at a non-zero offset on an encrypted image
/// must not leave plaintext on the disk.
#[test]
fn repro_scenario_a_new_file_at_nonzero_offset() {
    let img = EncImage::new("test_sec16_a");
    let dm = DiskManager::create_encrypted(&img.path, 10 * 1024 * 1024, "pw123456").unwrap();
    let root = dm.superblock().root_inode;
    let id = dm.create_file(root, "a.txt").unwrap();

    let secret = b"TOP_SECRET_PLAINTEXT_MARKER_0123456789";
    dm.write_data(id, 100, secret, CompressionMode::Never)
        .unwrap();

    let inode = dm.read_inode(id).unwrap();
    println!(
        "inode: size={} compressed={} encrypted={}",
        inode.size, inode.compressed_size, inode.encrypted
    );

    let raw = fs::read(&img.path).unwrap();
    let leaked = raw.windows(secret.len()).any(|w| w == secret.as_slice());
    println!("plaintext on disk: {leaked}");
    assert!(!leaked, "A: plaintext leaked to an encrypted image");
    assert!(inode.encrypted, "A: inode must be marked encrypted");
}

/// Scenario B: appending / partially overwriting an already encrypted
/// uncompressed file at a non-zero offset must not corrupt the ciphertext.
#[test]
fn repro_scenario_b_partial_write_into_encrypted_file() {
    let img = EncImage::new("test_sec16_b");
    let dm = DiskManager::create_encrypted(&img.path, 10 * 1024 * 1024, "pw123456").unwrap();
    let root = dm.superblock().root_inode;
    let id = dm.create_file(root, "b.txt").unwrap();

    let first = b"AAAAAAAABBBBBBBBCCCCCCCCDDDDDDDD";
    dm.write_data(id, 0, first, CompressionMode::Never).unwrap();
    assert_eq!(dm.read_data(id).unwrap(), first.to_vec());

    // Now write into the middle of the encrypted file.
    dm.write_data(id, 8, b"ZZZZ", CompressionMode::Never)
        .unwrap();

    let read_back = dm.read_data(id);
    println!("read back: {read_back:?}");
    let mut expected = first.to_vec();
    expected[8..12].copy_from_slice(b"ZZZZ");
    assert_eq!(
        read_back.unwrap(),
        expected,
        "B: partial write corrupted the encrypted file"
    );
}

/// Scenario C: shrinking overwrite of an encrypted uncompressed file at
/// offset 0 must keep the file readable and correctly sized.
#[test]
fn repro_scenario_c_shrinking_overwrite() {
    let img = EncImage::new("test_sec16_c");
    let dm = DiskManager::create_encrypted(&img.path, 10 * 1024 * 1024, "pw123456").unwrap();
    let root = dm.superblock().root_inode;
    let id = dm.create_file(root, "c.txt").unwrap();

    let first = vec![0x41u8; 200];
    dm.write_data(id, 0, &first, CompressionMode::Never)
        .unwrap();
    assert_eq!(dm.read_data(id).unwrap(), first);

    let second = vec![0x42u8; 20];
    dm.write_data_truncated(id, &second, CompressionMode::Never)
        .unwrap();

    let read_back = dm.read_data(id);
    println!("read back len: {:?}", read_back.as_ref().map(|d| d.len()));
    assert_eq!(
        read_back.unwrap(),
        second,
        "C: shrinking overwrite corrupted the encrypted file"
    );
}

#[test]
fn repro_scenario_d_offset_zero_partial_write_preserves_tail() {
    use oifs::filters::FilterConfig;

    // 1. Encrypted Format-v3 non-filtered file (upgraded transparently to Seekable 64K)
    {
        let img = EncImage::new("test_f01_enc_offset0");
        let dm = DiskManager::create_encrypted(&img.path, 10 * 1024 * 1024, "pw123456").unwrap();
        let root = dm.superblock().root_inode;
        let id = dm.create_file(root, "enc.bin").unwrap();

        let initial: Vec<u8> = (0..10_000).map(|i| ((i * 13 + 7) & 0xFF) as u8).collect();
        dm.write_data(id, 0, &initial, CompressionMode::Never)
            .unwrap();

        let patch = b"PATCHED_HEAD_BYTES";
        dm.write_data(id, 0, patch, CompressionMode::Never)
            .unwrap();

        let mut expected = initial;
        expected[..patch.len()].copy_from_slice(patch);
        assert_eq!(dm.read_data(id).unwrap(), expected);
    }

    // 2. Compressed Always, Auto-compressed, and Filtered plain files
    {
        let img = EncImage::new("test_f01_plain_offset0");
        let dm = DiskManager::open(&img.path, 10 * 1024 * 1024).unwrap();
        let root = dm.superblock().root_inode;

        for (name, mode, filter) in [
            ("always.bin", CompressionMode::Always, FilterConfig::none()),
            ("auto.bin", CompressionMode::Auto, FilterConfig::none()),
            ("filtered.bin", CompressionMode::Never, FilterConfig::delta_only(4)),
        ] {
            let id = dm.create_file(root, name).unwrap();
            let initial: Vec<u8> = vec![b'A'; 16 * 1024];
            dm.write_data_with_filters(id, 0, &initial, mode, filter)
                .unwrap();

            let patch = vec![b'Z'; 64];
            dm.write_data_with_filters(id, 0, &patch, mode, FilterConfig::none())
                .unwrap();

            let mut expected = initial;
            expected[..64].copy_from_slice(&patch);
            assert_eq!(
                dm.read_data(id).unwrap(),
                expected,
                "{name}: offset-0 partial write must preserve tail"
            );
        }
    }
}

#[test]
fn repro_f02_logical_size_truncate_and_collapse_past_eof_on_encrypted_files() {
    use oifs::inode::{FileType, INODE_FLAG_SEEKABLE_64K, Inode};
    use oifs::{SpliceOptions, SpliceTrimMode};

    // Unit-check Inode::logical_size across variants
    let mut ino = Inode::new(FileType::File);
    ino.size = 100;
    assert_eq!(ino.logical_size(), 100);
    ino.encrypted = true;
    ino.size = 16; // 0-byte encrypted file
    assert_eq!(ino.logical_size(), 0);
    ino.size = 116; // 100-byte encrypted file
    assert_eq!(ino.logical_size(), 100);
    ino.compressed_size = 50;
    assert_eq!(ino.logical_size(), 116);
    ino.compressed_size = 0;
    ino.flags |= INODE_FLAG_SEEKABLE_64K;
    assert_eq!(ino.logical_size(), 116);

    // End-to-end truncate(id, plaintext_len + 16) and CollapseRange past logical EOF
    let img_src = EncImage::new("test_f02_src");
    let img_dst = EncImage::new("test_f02_dst");
    let src = DiskManager::create_encrypted(&img_src.path, 8 * 1024 * 1024, "pw123456").unwrap();
    let dst = DiskManager::create_encrypted(&img_dst.path, 8 * 1024 * 1024, "pw123456").unwrap();
    let src_root = src.superblock().root_inode;
    let dst_root = dst.superblock().root_inode;

    let enc_id = src.create_file(src_root, "enc_raw.bin").unwrap();
    let dst_id = dst.create_file(dst_root, "dst.bin").unwrap();
    let initial = vec![0x5Au8; 100];
    src.write_data(enc_id, 0, &initial, CompressionMode::Never)
        .unwrap();
    assert_eq!(src.read_inode(enc_id).unwrap().size, 116);
    assert_eq!(src.read_inode(enc_id).unwrap().logical_size(), 100);

    // CollapseRange starting past logical EOF (105..116) must be a no-op and never expand the file.
    let noop_stats = src
        .splice_range_to(
            enc_id,
            105,
            &dst,
            dst_id,
            0,
            11,
            SpliceOptions {
                trim_mode: SpliceTrimMode::CollapseRange,
            },
        )
        .unwrap();
    assert_eq!(noop_stats.bytes_spliced, 0);
    assert_eq!(src.read_data(enc_id).unwrap(), initial);

    // Truncating to plaintext_len + 16 (116) must extend with 16 zero bytes, NOT short-circuit.
    src.truncate(enc_id, 116).unwrap();
    let extended = src.read_data(enc_id).unwrap();
    assert_eq!(extended.len(), 116);
    assert_eq!(&extended[..100], &initial[..]);
    assert_eq!(&extended[100..116], &[0u8; 16]);
    assert_eq!(src.read_inode(enc_id).unwrap().logical_size(), 116);
}
