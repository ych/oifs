//! Comprehensive integration tests for:
//! - `#10`: Runtime observability & latency histograms (`OifsMetricsSnapshot`)
//! - `#9a`: Sparse file `SEEK_DATA` / `SEEK_HOLE` & `FUSE_LSEEK`
//! - `#9b`: POSIX extended attributes (`xattr`) across format, WAL, defrag, resize, encryption, and RO

use oifs::allocator::AllocatorError;
use oifs::disk::{AutoGrowConfig, CompressionMode, DefragMode, DiskManager, DiskManagerError, VacuumOptions};
use oifs::fuse::{
    FUSE_INIT, FUSE_LSEEK, FUSE_OUT_HEADER_SIZE, FuseAbiPlatform, FuseInHeader, FuseInitIn,
    FuseLseekIn, FuseLseekOut, FuseMountOptions, FuseOutHeader, OifsFuseFs,
};
use oifs::inode::INODE_FLAG_SEEKABLE_64K;
use oifs::keyslot::Argon2Params;
use oifs::session::OifsSession;
use oifs::storage::StorageMode;
use oifs::superblock::SuperBlock;
use oifs::xattr::{XATTR_CREATE, XATTR_REPLACE, XattrBlock};
use oifs::{BLOCK_SIZE, EncryptionCipher, TransferOptions};
use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::Path;
use tempfile::tempdir;

const MB: u64 = 1024 * 1024;
const KB: u64 = 1024;

// ---------------------------------------------------------------------------
// FUSE frame helpers
// ---------------------------------------------------------------------------

fn build_fuse_request(opcode: u32, unique: u64, nodeid: u64, payload: &[u8]) -> Vec<u8> {
    let total = 40 + payload.len();
    let hdr = FuseInHeader {
        len: total as u32,
        opcode,
        unique,
        nodeid,
        uid: 0,
        gid: 0,
        pid: 1,
        padding: 0,
    };
    let mut out = Vec::with_capacity(total);
    out.extend_from_slice(&hdr.to_bytes());
    out.extend_from_slice(payload);
    out
}

fn parse_fuse_reply(resp: &[u8]) -> (FuseOutHeader, &[u8]) {
    let hdr = FuseOutHeader::parse(resp).expect("valid FuseOutHeader");
    assert_eq!(hdr.len as usize, resp.len());
    (hdr, &resp[FUSE_OUT_HEADER_SIZE..])
}

fn fuse_init(fs: &OifsFuseFs, platform: FuseAbiPlatform) {
    let init_in = FuseInitIn {
        major: 7,
        minor: 28,
        max_readahead: 128 * 1024,
        flags: 0,
    };
    let req = build_fuse_request(FUSE_INIT, 1, 0, &init_in.to_bytes());
    let resp = fs.dispatch_frame_for_platform(&req, platform);
    let (hdr, _) = parse_fuse_reply(&resp);
    assert_eq!(hdr.error, 0, "FUSE_INIT failed");
}

// ---------------------------------------------------------------------------
// 1. Observability Metrics (#10)
// ---------------------------------------------------------------------------

#[test]
fn test_metrics_observability_mmap_and_file_io_and_caches() {
    let dir = tempdir().unwrap();

    for (label, mode) in [("mmap", StorageMode::Mmap), ("file_io", StorageMode::FileIo)] {
        let img = dir.path().join(format!("metrics_{label}.img"));
        let dm = match mode {
            StorageMode::Mmap => DiskManager::open_journaled(&img, 8 * MB).unwrap(),
            StorageMode::FileIo => DiskManager::open_file_io_journaled(&img, 8 * MB).unwrap(),
        };
        let root = dm.superblock().root_inode;

        dm.reset_metrics();
        let initial = dm.metrics_snapshot();
        assert!(initial.enabled);
        assert_eq!(initial.read.count, 0);
        assert_eq!(initial.write.count, 0);
        assert_eq!(initial.wal_commits, 0);

        // Trigger metadata ops (`create_directory`, `create_file`, `truncate`) so metadata latency is populated
        let _dir_id = dm.create_directory(root, "meta_dir").unwrap();
        let meta_file = dm.create_file(root, "meta.bin").unwrap();
        dm.truncate(meta_file, 8192).unwrap();

        // Regular uncompressed file
        let raw_payload = vec![b'A'; 16 * 1024];
        let raw_id = dm
            .create_file_with_data(root, "raw.bin", &raw_payload, CompressionMode::Never)
            .unwrap();

        // Compressed whole-file stream (exercises DecodedBlobCache)
        let stream_payload = vec![b'B'; 32 * 1024];
        let stream_id = dm
            .create_file_with_data(root, "stream.zst", &stream_payload, CompressionMode::Always)
            .unwrap();

        // Seekable 64K file (exercises ChunkReadCache)
        let seek_payload = vec![b'C'; 128 * 1024];
        let seek_id = dm
            .create_file_with_data(
                root,
                "seek64k.bin",
                &seek_payload,
                CompressionMode::Seekable {
                    chunk_size: 65536,
                    level: 1,
                },
            )
            .unwrap();

        // Trigger lookup + dir_cache hits + inode_cache hits + reads across caches
        for _ in 0..3 {
            let found = dm.lookup(root, "raw.bin").unwrap();
            assert_eq!(found, raw_id);
            let mut buf = [0u8; 4096];
            assert_eq!(dm.read_at(raw_id, 0, &mut buf).unwrap(), 4096);
            assert_eq!(dm.read_data(stream_id).unwrap().len(), stream_payload.len());
            assert_eq!(dm.read_at(stream_id, 4096, &mut buf).unwrap(), 4096);
            assert_eq!(dm.read_at(seek_id, 1024, &mut buf).unwrap(), 4096);
        }
        dm.flush().unwrap();

        let snap = dm.metrics_snapshot();
        assert!(snap.enabled, "{label}: enabled");
        assert!(snap.write.count >= 3, "{label}: write count={}", snap.write.count);
        assert!(snap.read.count >= 6, "{label}: read count={}", snap.read.count);
        assert!(snap.lookup.count >= 3, "{label}: lookup count={}", snap.lookup.count);
        assert!(snap.metadata.count >= 3, "{label}: metadata count={}", snap.metadata.count);
        assert!(snap.flush.count >= 1, "{label}: flush count={}", snap.flush.count);
        assert!(snap.bytes_written >= (16 + 32 + 128) * 1024);
        assert!(snap.bytes_read > 0);
        assert!(snap.wal_commits > 0, "{label}: wal_commits={}", snap.wal_commits);

        // Quantile monotonicity
        for stats in [&snap.read, &snap.write, &snap.metadata, &snap.lookup, &snap.flush] {
            if stats.count > 0 {
                assert!(stats.p50_ns <= stats.p95_ns);
                assert!(stats.p95_ns <= stats.p99_ns);
                assert!(stats.p99_ns <= stats.max_ns);
            }
        }

        // Cache hit/miss counters populated (`Mmap` uses direct zero-copy inode decode, while `FileIo` caches inodes & pages)
        assert!(snap.dir_cache.hits > 0, "{label}: dir_cache hits");
        assert!(
            snap.chunk_read_cache.hits > 0 || snap.chunk_read_cache.misses > 0,
            "{label}: chunk_read_cache"
        );
        assert!(
            snap.decoded_blob_cache.hits > 0 || snap.decoded_blob_cache.misses > 0,
            "{label}: decoded_blob_cache"
        );
        if mode == StorageMode::FileIo {
            assert!(snap.inode_cache.hits > 0, "{label}: inode_cache hits");
            assert!(
                snap.metadata_block_cache.hits > 0 || snap.metadata_block_cache.misses > 0,
                "file_io metadata_block_cache"
            );
            assert!(
                snap.data_page_cache.hits > 0 || snap.data_page_cache.misses > 0,
                "file_io data_page_cache"
            );
        }

        // Prometheus exposition text
        let prom = snap.to_prometheus_text();
        assert!(prom.contains("oifs_metrics_enabled 1"));
        assert!(prom.contains("oifs_op_latency_ns{op=\"read\",quantile=\"0.99\"}"));
        assert!(prom.contains("oifs_cache_hits_total{cache=\"inode\"}"));
        assert!(prom.contains("oifs_wal_commits_total"));

        // Disable metrics -> operations stop incrementing counts
        dm.set_metrics_enabled(false);
        dm.reset_metrics();
        assert!(!dm.is_metrics_enabled());
        let _ = dm.lookup(root, "raw.bin").unwrap();
        let _ = dm.read_data(raw_id).unwrap();
        let disabled_snap = dm.metrics_snapshot();
        assert!(!disabled_snap.enabled);
        assert_eq!(disabled_snap.read.count, 0);
        assert_eq!(disabled_snap.lookup.count, 0);

        // Re-enable
        dm.set_metrics_enabled(true);
        let _ = dm.read_data(raw_id).unwrap();
        assert!(dm.metrics_snapshot().read.count >= 1);
    }
}

// ---------------------------------------------------------------------------
// 2. Sparse SEEK_DATA / SEEK_HOLE & FUSE_LSEEK (#9a)
// ---------------------------------------------------------------------------

#[test]
fn test_seek_data_and_hole_across_tiers_seekable_compressed_and_session() {
    let dir = tempdir().unwrap();
    let img = dir.path().join("seek.img");
    let dm = DiskManager::open(&img, 16 * MB).unwrap();
    let root = dm.superblock().root_inode;

    // A. 0-byte empty file
    let empty_id = dm.create_file(root, "empty.bin").unwrap();
    assert_eq!(dm.seek_data(empty_id, 0).unwrap(), None);
    assert_eq!(dm.seek_hole(empty_id, 0).unwrap(), None);
    assert_eq!(dm.seek_data(empty_id, 100).unwrap(), None);

    // Directory inode must error
    assert!(dm.seek_data(root, 0).is_err());
    assert!(dm.seek_hole(root, 0).is_err());

    // B. Raw sparse file spanning Direct, Single Indirect (> 40 KiB), Double Indirect (> 2 MiB)
    let sparse_id = dm.create_file(root, "sparse_raw.bin").unwrap();
    let b0 = 0u64;
    let b1 = 16 * KB;
    let b2 = 64 * KB;
    let b3 = 2 * MB + 128 * KB;
    let eof = 2 * MB + 512 * KB;

    dm.write_data(sparse_id, b0, &vec![0x11; BLOCK_SIZE], CompressionMode::Never)
        .unwrap();
    dm.write_data(sparse_id, b1, &vec![0x22; BLOCK_SIZE], CompressionMode::Never)
        .unwrap();
    dm.write_data(sparse_id, b2, &vec![0x33; BLOCK_SIZE], CompressionMode::Never)
        .unwrap();
    dm.write_data(sparse_id, b3, &vec![0x44; BLOCK_SIZE], CompressionMode::Never)
        .unwrap();
    dm.truncate(sparse_id, eof).unwrap();

    // Verify block 0 data & first hole
    assert_eq!(dm.seek_data(sparse_id, 0).unwrap(), Some(0));
    assert_eq!(dm.seek_data(sparse_id, 123).unwrap(), Some(123));
    assert_eq!(dm.seek_hole(sparse_id, 0).unwrap(), Some(4096));
    assert_eq!(dm.seek_hole(sparse_id, 123).unwrap(), Some(4096));

    // Inside first hole (4 KiB .. 16 KiB)
    assert_eq!(dm.seek_data(sparse_id, 5000).unwrap(), Some(b1));
    assert_eq!(dm.seek_hole(sparse_id, 5000).unwrap(), Some(5000));

    // Inside second hole -> Single Indirect data at 64 KiB
    assert_eq!(dm.seek_data(sparse_id, b1 + 4096).unwrap(), Some(b2));
    assert_eq!(dm.seek_hole(sparse_id, b2 + 777).unwrap(), Some(b2 + 4096));

    // Skip across Double Indirect hole -> data at 2 MiB + 128 KiB
    assert_eq!(dm.seek_data(sparse_id, b2 + 4096).unwrap(), Some(b3));
    assert_eq!(dm.seek_data(sparse_id, b3 + 500).unwrap(), Some(b3 + 500));
    assert_eq!(dm.seek_hole(sparse_id, b3 + 500).unwrap(), Some(b3 + 4096));

    // Trailing hole after last data block
    assert_eq!(dm.seek_data(sparse_id, b3 + 4096).unwrap(), None);
    assert_eq!(dm.seek_hole(sparse_id, b3 + 4096).unwrap(), Some(b3 + 4096));

    // At or beyond EOF
    assert_eq!(dm.seek_data(sparse_id, eof).unwrap(), None);
    assert_eq!(dm.seek_hole(sparse_id, eof).unwrap(), None);
    assert_eq!(dm.seek_data(sparse_id, eof + 1).unwrap(), None);
    assert_eq!(dm.seek_hole(sparse_id, eof + 1).unwrap(), None);

    // C. Seekable 64K sparse file
    let sk_id = dm.create_file(root, "seek64k_sparse.bin").unwrap();
    let sk_mode = CompressionMode::Seekable {
        chunk_size: 65536,
        level: 1,
    };
    dm.write_data(sk_id, 0, &vec![b'X'; 65536], sk_mode).unwrap();
    dm.write_data(sk_id, 256 * KB, &vec![b'Y'; 65536], sk_mode)
        .unwrap();
    dm.truncate(sk_id, 384 * KB).unwrap();
    let sk_inode = dm.read_inode(sk_id).unwrap();
    assert_ne!(sk_inode.flags & INODE_FLAG_SEEKABLE_64K, 0);

    assert_eq!(dm.seek_data(sk_id, 0).unwrap(), Some(0));
    assert_eq!(dm.seek_hole(sk_id, 0).unwrap(), Some(65536));
    assert_eq!(dm.seek_data(sk_id, 100_000).unwrap(), Some(256 * KB));
    assert_eq!(dm.seek_hole(sk_id, 256 * KB + 500).unwrap(), Some(320 * KB));
    assert_eq!(dm.seek_data(sk_id, 320 * KB).unwrap(), None);
    assert_eq!(dm.seek_hole(sk_id, 320 * KB).unwrap(), Some(320 * KB));

    // D. Whole-file compressed file: entire extent is treated as data, virtual hole at EOF
    let z_id = dm
        .create_file_with_data(root, "stream.zst", &vec![b'Z'; 32 * 1024], CompressionMode::Always)
        .unwrap();
    assert_eq!(dm.seek_data(z_id, 0).unwrap(), Some(0));
    assert_eq!(dm.seek_data(z_id, 1024).unwrap(), Some(1024));
    assert_eq!(dm.seek_hole(z_id, 0).unwrap(), Some(32 * 1024));
    assert_eq!(dm.seek_hole(z_id, 1024).unwrap(), Some(32 * 1024));
    assert_eq!(dm.seek_data(z_id, 32 * 1024).unwrap(), None);
    assert_eq!(dm.seek_hole(z_id, 32 * 1024).unwrap(), None);

    // E. OifsSession wrappers
    drop(dm);
    let session = OifsSession::open(&img, 0).unwrap();
    assert_eq!(session.seek_data(sparse_id, 5000).unwrap(), Some(b1));
    assert_eq!(session.seek_hole(sparse_id, 0).unwrap(), Some(4096));
}

#[test]
fn test_fuse_lseek_linux_and_macos_whence_and_enxio() {
    let dir = tempdir().unwrap();
    let img = dir.path().join("fuse_lseek.img");
    let dm = DiskManager::open(&img, 8 * MB).unwrap();
    let root = dm.superblock().root_inode;
    let fid = dm.create_file(root, "sparse.bin").unwrap();
    dm.write_data(fid, 0, &vec![1u8; 4096], CompressionMode::Never)
        .unwrap();
    dm.write_data(fid, 16 * 1024, &vec![2u8; 4096], CompressionMode::Never)
        .unwrap();
    drop(dm);

    for (platform, seek_data_code, seek_hole_code) in [
        (FuseAbiPlatform::Linux, 3u32, 4u32),
        (FuseAbiPlatform::MacOs, 4u32, 3u32),
    ] {
        let reopened = DiskManager::open(&img, 0).unwrap();
        let fs = OifsFuseFs::new(reopened, FuseMountOptions::default());
        fuse_init(&fs, platform);

        // SEEK_HOLE from 0 -> 4096
        let hole_req = build_fuse_request(
            FUSE_LSEEK,
            10,
            fid + 1, // FUSE nodeid = inode_id + 1
            &FuseLseekIn {
                fh: 0,
                offset: 0,
                whence: seek_hole_code,
                padding: 0,
            }
            .to_bytes(),
        );
        let resp = fs.dispatch_frame_for_platform(&hole_req, platform);
        let (hdr, body) = parse_fuse_reply(&resp);
        assert_eq!(hdr.error, 0, "{platform:?}: FUSE_LSEEK SEEK_HOLE failed");
        let out = FuseLseekOut::parse(body).unwrap();
        assert_eq!(out.offset, 4096);

        // SEEK_DATA from 5000 -> 16384
        let data_req = build_fuse_request(
            FUSE_LSEEK,
            11,
            fid + 1,
            &FuseLseekIn {
                fh: 0,
                offset: 5000,
                whence: seek_data_code,
                padding: 0,
            }
            .to_bytes(),
        );
        let resp = fs.dispatch_frame_for_platform(&data_req, platform);
        let (hdr, body) = parse_fuse_reply(&resp);
        assert_eq!(hdr.error, 0, "{platform:?}: FUSE_LSEEK SEEK_DATA failed");
        let out = FuseLseekOut::parse(body).unwrap();
        assert_eq!(out.offset, 16 * 1024);

        // At EOF -> -ENXIO (-6)
        let eof_req = build_fuse_request(
            FUSE_LSEEK,
            12,
            fid + 1,
            &FuseLseekIn {
                fh: 0,
                offset: 20 * 1024,
                whence: seek_data_code,
                padding: 0,
            }
            .to_bytes(),
        );
        let resp = fs.dispatch_frame_for_platform(&eof_req, platform);
        let (hdr, _) = parse_fuse_reply(&resp);
        assert_eq!(hdr.error, -libc::ENXIO);
    }
}

// ---------------------------------------------------------------------------
// 3. POSIX Extended Attributes (#9b)
// ---------------------------------------------------------------------------

#[test]
fn test_xattr_crud_validation_capacity_preservation_and_deallocation() {
    let dir = tempdir().unwrap();
    let img = dir.path().join("xattr_core.img");
    let dm = DiskManager::open(&img, 8 * MB).unwrap();
    dm.set_auto_grow(AutoGrowConfig::enabled());
    let root = dm.superblock().root_inode;

    // 1. Directory (including root), 0-byte file, and regular file xattrs
    dm.set_xattr(root, "user.root", b"root_val", 0).unwrap();
    assert_eq!(dm.get_xattr(root, "user.root").unwrap(), Some(b"root_val".to_vec()));

    let empty_id = dm.create_file(root, "empty.txt").unwrap();
    dm.set_xattr(empty_id, "user.empty_val", b"", 0).unwrap();
    assert_eq!(dm.get_xattr(empty_id, "user.empty_val").unwrap(), Some(Vec::new()));

    let doc_id = dm
        .create_file_with_data(root, "doc.txt", b"initial bytes", CompressionMode::Never)
        .unwrap();

    // XATTR_CREATE / XATTR_REPLACE semantics
    assert!(dm.set_xattr(doc_id, "user.a", b"1", XATTR_REPLACE).is_err());
    dm.set_xattr(doc_id, "user.a", b"1", XATTR_CREATE).unwrap();
    assert!(dm.set_xattr(doc_id, "user.a", b"2", XATTR_CREATE).is_err());
    dm.set_xattr(doc_id, "user.a", b"2", XATTR_REPLACE).unwrap();
    assert_eq!(dm.get_xattr(doc_id, "user.a").unwrap(), Some(b"2".to_vec()));
    assert_eq!(dm.list_xattrs(doc_id).unwrap(), vec!["user.a".to_string()]);

    // Invalid names rejected
    assert!(dm.set_xattr(doc_id, "", b"x", 0).is_err());
    assert!(dm.set_xattr(doc_id, "a\0b", b"x", 0).is_err());
    let long_name = "x".repeat(256);
    assert!(dm.set_xattr(doc_id, &long_name, b"x", 0).is_err());

    // 2. 4 KiB xattr block capacity overflow -> AllocatorError::NoSpace WITHOUT spurious Auto-Grow
    let size_before_overflow = dm.image_size_bytes();
    let too_big = vec![b'V'; BLOCK_SIZE];
    let err = dm.set_xattr(doc_id, "user.overflow", &too_big, 0).unwrap_err();
    assert!(
        matches!(err, DiskManagerError::Allocator(AllocatorError::NoSpace)),
        "expected NoSpace on 4 KiB xattr overflow, got: {err:?}"
    );
    assert_eq!(
        dm.image_size_bytes(),
        size_before_overflow,
        "4 KiB xattr overflow must not trigger Auto-Grow"
    );

    // 3. write_data & truncate(0) must preserve attached xattrs intact
    dm.write_data(doc_id, 0, b"overwritten payload", CompressionMode::Never)
        .unwrap();
    assert_eq!(dm.get_xattr(doc_id, "user.a").unwrap(), Some(b"2".to_vec()));
    dm.truncate(doc_id, 0).unwrap();
    assert_eq!(dm.get_xattr(doc_id, "user.a").unwrap(), Some(b"2".to_vec()));

    // 4. Delete, rename overwrite, and WriteBatch deletion all reclaim xattr blocks cleanly
    dm.delete_file(root, "doc.txt").unwrap();
    assert!(dm.verify_integrity().unwrap().is_clean);

    let src = dm.create_file_with_data(root, "src.txt", b"s", CompressionMode::Never).unwrap();
    let dst = dm.create_file_with_data(root, "dst.txt", b"d", CompressionMode::Never).unwrap();
    dm.set_xattr(src, "user.src", b"S", 0).unwrap();
    dm.set_xattr(dst, "user.dst", b"D", 0).unwrap();
    dm.rename(root, "src.txt", root, "dst.txt").unwrap();
    assert_eq!(dm.get_xattr(src, "user.src").unwrap(), Some(b"S".to_vec()));
    assert!(dm.verify_integrity().unwrap().is_clean);

    let doomed = dm.create_file(root, "batch_rm.txt").unwrap();
    dm.set_xattr(doomed, "user.doomed", b"gone", 0).unwrap();
    let mut wb = dm.begin_write_batch();
    wb.delete(root, "batch_rm.txt");
    wb.commit().unwrap();
    assert!(dm.verify_integrity().unwrap().is_clean);

    // Removing last xattr clears xattr_block back to 0 and keeps fsck clean
    assert!(dm.remove_xattr(empty_id, "user.empty_val").unwrap());
    assert!(!dm.remove_xattr(empty_id, "user.empty_val").unwrap());
    assert_eq!(dm.read_inode(empty_id).unwrap().xattr_block, 0);
    assert!(dm.verify_integrity().unwrap().is_clean);
}

#[test]
fn test_xattr_lifecycle_defrag_resize_vacuum_transfer_and_wal_recovery() {
    let dir = tempdir().unwrap();

    // A. Safe defrag + InPlace non-WAL defrag + InPlace journaled COW defrag
    for (name, journaled, mode) in [
        ("safe", false, DefragMode::Safe),
        ("inplace_nowal", false, DefragMode::InPlace),
        ("inplace_wal", true, DefragMode::InPlace),
    ] {
        let img = dir.path().join(format!("xattr_defrag_{name}.img"));
        let dm = if journaled {
            DiskManager::open_journaled(&img, 8 * MB).unwrap()
        } else {
            DiskManager::open(&img, 8 * MB).unwrap()
        };
        let root = dm.superblock().root_inode;
        let sub = dm.create_directory(root, "sub").unwrap();
        let zero = dm.create_file(root, "zero.bin").unwrap();
        let hole_maker = dm
            .create_file_with_data(root, "hole.bin", &vec![b'H'; 32 * 1024], CompressionMode::Never)
            .unwrap();
        let seek = dm
            .create_file_with_data(
                root,
                "seek.bin",
                &vec![b'K'; 128 * 1024],
                CompressionMode::Seekable {
                    chunk_size: 65536,
                    level: 1,
                },
            )
            .unwrap();

        dm.set_xattr(sub, "user.dir", b"dirv", 0).unwrap();
        dm.set_xattr(zero, "user.zero", b"zerov", 0).unwrap();
        dm.set_xattr(seek, "user.seek", b"seekv", 0).unwrap();
        // Force fragmentation before defrag
        let _ = hole_maker;
        dm.delete_file(root, "hole.bin").unwrap();

        dm.defragment(img.to_str().unwrap(), mode, None).unwrap();
        assert!(dm.verify_integrity().unwrap().is_clean, "{name}: fsck");
        assert_eq!(dm.get_xattr(sub, "user.dir").unwrap(), Some(b"dirv".to_vec()));
        assert_eq!(dm.get_xattr(zero, "user.zero").unwrap(), Some(b"zerov".to_vec()));
        assert_eq!(dm.get_xattr(seek, "user.seek").unwrap(), Some(b"seekv".to_vec()));

        // WAL persistence across reopen
        dm.flush().unwrap();
        drop(dm);
        let reopened = DiskManager::open(&img, 0).unwrap();
        assert!(reopened.verify_integrity().unwrap().is_clean, "{name}: reopen fsck");
        assert_eq!(reopened.get_xattr(seek, "user.seek").unwrap(), Some(b"seekv".to_vec()));
    }

    // B. Grow / Resize / Vacuum preserve xattrs cleanly
    {
        let img = dir.path().join("xattr_resize_vacuum.img");
        let dm = DiskManager::open(&img, 4 * MB).unwrap();
        let root = dm.superblock().root_inode;
        let f = dm
            .create_file_with_data(root, "keep.dat", &vec![b'R'; 24 * 1024], CompressionMode::Never)
            .unwrap();
        dm.set_xattr(f, "user.keep", b"persist-me", 0).unwrap();

        dm.grow(10 * MB).unwrap();
        assert_eq!(dm.get_xattr(f, "user.keep").unwrap(), Some(b"persist-me".to_vec()));
        assert!(dm.verify_integrity().unwrap().is_clean);

        dm.vacuum(VacuumOptions::default().with_min_image_bytes(4 * MB))
            .unwrap();
        assert_eq!(dm.get_xattr(f, "user.keep").unwrap(), Some(b"persist-me".to_vec()));
        assert!(dm.verify_integrity().unwrap().is_clean);
    }

    // C. Cross-image transfer_file_to (plain->plain copy/move + plain->encrypted)
    {
        let src_img = dir.path().join("xattr_xfer_src.img");
        let dst_img = dir.path().join("xattr_xfer_dst.img");
        let enc_img = dir.path().join("xattr_xfer_enc.img");

        let src_dm = DiskManager::open(&src_img, 4 * MB).unwrap();
        let dst_dm = DiskManager::open(&dst_img, 4 * MB).unwrap();
        let enc_dm = DiskManager::open_with_options_and_argon2(
            &enc_img,
            4 * MB,
            Some("xfer-pw"),
            false,
            StorageMode::Mmap,
            EncryptionCipher::Aes256Gcm,
            Argon2Params::new(512, 1, 1).unwrap(),
        )
        .unwrap();

        let src_root = src_dm.superblock().root_inode;
        let dst_root = dst_dm.superblock().root_inode;
        let enc_root = enc_dm.superblock().root_inode;
        let fid = src_dm
            .create_file_with_data(src_root, "asset.bin", b"payload-for-transfer", CompressionMode::Never)
            .unwrap();
        src_dm.set_xattr(fid, "user.origin", b"src-image", 0).unwrap();

        // Plain -> Encrypted copy
        src_dm
            .transfer_file_to(
                src_root,
                "asset.bin",
                &enc_dm,
                enc_root,
                "asset_enc.bin",
                TransferOptions::default(),
            )
            .unwrap();
        let enc_id = enc_dm.resolve_path("/asset_enc.bin").unwrap();
        assert_eq!(
            enc_dm.get_xattr(enc_id, "user.origin").unwrap(),
            Some(b"src-image".to_vec())
        );

        // Plain -> Plain move
        src_dm
            .transfer_file_to(
                src_root,
                "asset.bin",
                &dst_dm,
                dst_root,
                "asset_moved.bin",
                TransferOptions {
                    move_file: true,
                    overwrite: false,
                },
            )
            .unwrap();
        let dst_id = dst_dm.resolve_path("/asset_moved.bin").unwrap();
        assert_eq!(
            dst_dm.get_xattr(dst_id, "user.origin").unwrap(),
            Some(b"src-image".to_vec())
        );
        assert!(src_dm.resolve_path("/asset.bin").is_err());
        assert!(src_dm.verify_integrity().unwrap().is_clean);
        assert!(dst_dm.verify_integrity().unwrap().is_clean);
        assert!(enc_dm.verify_integrity().unwrap().is_clean);
    }
}

#[test]
fn test_xattr_encryption_confidentiality_anti_downgrade_aad_and_ro_and_v1() {
    let dir = tempdir().unwrap();

    // 1. Encrypted image OXAE confidentiality + anti-downgrade + AAD inode binding + ReadOnly
    let enc_img = dir.path().join("xattr_enc_sec.img");
    let fast_argon = Argon2Params::new(512, 1, 1).unwrap();
    let pw = "XattrSec#2026";
    let (id_a, xb_a, xb_b);
    {
        let dm = DiskManager::open_with_options_and_argon2(
            &enc_img,
            4 * MB,
            Some(pw),
            false,
            StorageMode::Mmap,
            EncryptionCipher::Aes256Gcm,
            fast_argon,
        )
        .unwrap();
        let root = dm.superblock().root_inode;
        let a = dm.create_file_with_data(root, "a.txt", b"aaa", CompressionMode::Never).unwrap();
        let b = dm.create_file_with_data(root, "b.txt", b"bbb", CompressionMode::Never).unwrap();
        dm.set_xattr(a, "user.secret_key_name", b"TOP_SECRET_VALUE_999", 0)
            .unwrap();
        dm.set_xattr(b, "user.other", b"OTHER_VALUE_111", 0).unwrap();
        dm.flush().unwrap();
        id_a = a;
        xb_a = dm.read_inode(a).unwrap().xattr_block;
        xb_b = dm.read_inode(b).unwrap().xattr_block;
        assert_ne!(xb_a, 0);
        assert_ne!(xb_b, 0);
    }

    // Raw image must NOT contain plaintext xattr name or value
    let raw_bytes = std::fs::read(&enc_img).unwrap();
    assert!(
        !raw_bytes
            .windows(b"TOP_SECRET_VALUE_999".len())
            .any(|w| w == b"TOP_SECRET_VALUE_999"),
        "Encrypted xattr value leaked in plaintext!"
    );
    assert!(
        !raw_bytes
            .windows(b"user.secret_key_name".len())
            .any(|w| w == b"user.secret_key_name"),
        "Encrypted xattr name leaked in plaintext!"
    );

    // Read-only access to encrypted xattr succeeds, mutations rejected, zero mutation
    {
        let ro = DiskManager::open_read_only_with_password(&enc_img, Some(pw)).unwrap();
        assert_eq!(
            ro.get_xattr(id_a, "user.secret_key_name").unwrap(),
            Some(b"TOP_SECRET_VALUE_999".to_vec())
        );
        assert!(matches!(
            ro.set_xattr(id_a, "user.ro", b"no", 0),
            Err(DiskManagerError::ReadOnly)
        ));
        assert!(matches!(
            ro.remove_xattr(id_a, "user.secret_key_name"),
            Err(DiskManagerError::ReadOnly)
        ));
    }
    assert_eq!(std::fs::read(&enc_img).unwrap(), raw_bytes);

    // Anti-downgrade: replace inode A's OXAE block with plaintext OXAT -> DecryptionFailed
    {
        let mut fake = XattrBlock::new();
        fake.set("user.downgrade", b"plaintext", 0).unwrap();
        let plain_blk = fake.encode_plain_block().unwrap();

        let mut f = OpenOptions::new().write(true).open(&enc_img).unwrap();
        f.seek(SeekFrom::Start(xb_a * BLOCK_SIZE as u64)).unwrap();
        f.write_all(&plain_blk).unwrap();
        f.sync_all().unwrap();

        let dm = DiskManager::open_with_options_and_argon2(
            &enc_img,
            0,
            Some(pw),
            false,
            StorageMode::Mmap,
            EncryptionCipher::Aes256Gcm,
            fast_argon,
        )
        .unwrap();
        let err = dm.get_xattr(id_a, "user.downgrade").unwrap_err();
        assert!(
            matches!(err, DiskManagerError::DecryptionFailed),
            "expected DecryptionFailed on injected OXAT block, got: {err:?}"
        );
    }

    // AAD inode binding: transplant valid OXAE block from inode B into inode A -> DecryptionFailed
    {
        let mut blk_b = [0u8; BLOCK_SIZE];
        {
            let mut f = File::open(&enc_img).unwrap();
            f.seek(SeekFrom::Start(xb_b * BLOCK_SIZE as u64)).unwrap();
            f.read_exact(&mut blk_b).unwrap();
        }
        {
            let mut f = OpenOptions::new().write(true).open(&enc_img).unwrap();
            f.seek(SeekFrom::Start(xb_a * BLOCK_SIZE as u64)).unwrap();
            f.write_all(&blk_b).unwrap();
            f.sync_all().unwrap();
        }

        let dm = DiskManager::open_with_options_and_argon2(
            &enc_img,
            0,
            Some(pw),
            false,
            StorageMode::Mmap,
            EncryptionCipher::Aes256Gcm,
            fast_argon,
        )
        .unwrap();
        let err = dm.list_xattrs(id_a).unwrap_err();
        assert!(
            matches!(err, DiskManagerError::DecryptionFailed),
            "expected DecryptionFailed on cross-inode OXAE transplant, got: {err:?}"
        );
    }

    // 2. Format v1 image refuses xattr cleanly without corruption
    let v1_img = dir.path().join("xattr_v1.img");
    {
        let dm = DiskManager::open(&v1_img, 4 * MB).unwrap();
        let root = dm.superblock().root_inode;
        let _ = dm.create_file(root, "legacy.txt").unwrap();
    }
    downgrade_image_to_v1(&v1_img);
    let dm_v1 = DiskManager::open(&v1_img, 0).unwrap();
    let f_v1 = dm_v1.resolve_path("/legacy.txt").unwrap();
    assert!(dm_v1.set_xattr(f_v1, "user.v1", b"fail", 0).is_err());
    assert_eq!(dm_v1.list_xattrs(f_v1).unwrap(), Vec::<String>::new());
}

fn downgrade_image_to_v1(path: &Path) {
    let mut image = std::fs::read(path).unwrap();
    let sb: SuperBlock = bincode::deserialize(&image[..BLOCK_SIZE]).unwrap();

    #[derive(serde::Serialize)]
    struct SuperBlockV1 {
        magic: u32,
        block_size: u32,
        block_count: u64,
        inode_bitmap_block: u64,
        data_bitmap_block: u64,
        inode_table_block: u64,
        inode_count: u64,
        data_block_start: u64,
        root_inode: u64,
        encrypted: bool,
        encryption_salt: [u8; 16],
        encryption_version: u8,
    }
    let v1 = SuperBlockV1 {
        magic: sb.magic,
        block_size: sb.block_size,
        block_count: sb.block_count,
        inode_bitmap_block: sb.inode_bitmap_block,
        data_bitmap_block: sb.data_bitmap_block,
        inode_table_block: sb.inode_table_block,
        inode_count: sb.inode_count,
        data_block_start: sb.data_block_start,
        root_inode: sb.root_inode,
        encrypted: sb.encrypted,
        encryption_salt: sb.encryption_salt,
        encryption_version: sb.encryption_version,
    };
    let sb_bytes = bincode::serialize(&v1).unwrap();
    image[..BLOCK_SIZE].fill(0);
    image[..sb_bytes.len()].copy_from_slice(&sb_bytes);

    let ib_off = (sb.inode_bitmap_block * BLOCK_SIZE as u64) as usize;
    let inode_bitmap = image[ib_off..ib_off + BLOCK_SIZE].to_vec();
    for inode_id in 0..sb.inode_count {
        let bit = inode_id as usize;
        if inode_bitmap[bit / 8] & (1 << (bit % 8)) == 0 {
            continue;
        }
        let off = (sb.inode_table_block * BLOCK_SIZE as u64) as usize
            + inode_id as usize * oifs::inode_format::INODE_SLOT_SIZE;
        let inode = oifs::inode_format::decode_v2(&image[off..off + oifs::inode_format::INODE_SLOT_SIZE]).unwrap();
        let bin = oifs::inode_format::encode_v1_payload(&inode).unwrap();
        image[off..off + oifs::inode_format::INODE_SLOT_SIZE].fill(0);
        image[off..off + bin.len()].copy_from_slice(&bin);
    }
    std::fs::write(path, &image).unwrap();
}
