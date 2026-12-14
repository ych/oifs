//! Integration tests for **D6**:
//! 1. Systematic SQLite-style N-th I/O, ENOSPC, and 512B Torn-Write fault injection loops.
//! 2. Seeded Deterministic Simulation Testing (DST) with power-loss trace replay and
//!    authoritative in-memory Reference Model equivalence checks (plaintext + encrypted).
//! 3. Cross-layer tail-latency attribution (`lock_wait`, `storage_sync`, `ipc_rtt`).

use oifs::disk::{CompressionMode, DefragMode, DiskManager, DurabilityMode};
use oifs::inode::FileType;
use oifs::keyslot::Argon2Params;
use oifs::session::OifsSession;
use oifs::storage::StorageMode;
use oifs::storage::crash_sim::{
    DetRng, FaultErrorKind, FaultTarget, FileIoTraceEvent, fail_nth, fault_stats,
    start_file_io_trace, take_file_io_trace,
};
use oifs::{BLOCK_SIZE, EncryptionCipher};
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use tempfile::tempdir;

const MB: u64 = 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Eq, Default)]
struct FsState {
    dirs: BTreeSet<String>,
    files: BTreeMap<String, Vec<u8>>,
    xattrs: BTreeMap<String, BTreeMap<String, Vec<u8>>>,
}

fn collect_state_rec(dm: &DiskManager, dir_ino: u64, prefix: &str, out: &mut FsState) {
    let cur_path = if prefix.is_empty() { "/" } else { prefix };
    let mut xa = BTreeMap::new();
    for name in dm.list_xattrs(dir_ino).unwrap() {
        xa.insert(name.clone(), dm.get_xattr(dir_ino, &name).unwrap().unwrap());
    }
    if !xa.is_empty() {
        out.xattrs.insert(cur_path.to_string(), xa);
    }

    for entry in dm.list_dir(dir_ino).unwrap() {
        let full = if prefix.is_empty() {
            entry.name.clone()
        } else {
            format!("{prefix}/{}", entry.name)
        };
        let ino = dm.read_inode(entry.inode).unwrap();
        match ino.mode {
            FileType::Directory => {
                assert!(out.dirs.insert(full.clone()), "duplicate dir {full}");
                collect_state_rec(dm, entry.inode, &full, out);
            }
            FileType::File => {
                let data = dm.read_data(entry.inode).unwrap();
                assert!(
                    out.files.insert(full.clone(), data).is_none(),
                    "duplicate file {full}"
                );
                let mut fxa = BTreeMap::new();
                for name in dm.list_xattrs(entry.inode).unwrap() {
                    fxa.insert(
                        name.clone(),
                        dm.get_xattr(entry.inode, &name).unwrap().unwrap(),
                    );
                }
                if !fxa.is_empty() {
                    out.xattrs.insert(full, fxa);
                }
            }
        }
    }
}

fn snapshot_dm(dm: &DiskManager) -> FsState {
    let mut out = FsState::default();
    let root = dm.superblock().root_inode;
    collect_state_rec(dm, root, "", &mut out);
    out
}

fn assert_fsck_clean(dm: &DiskManager, ctx: &str) {
    let report = dm
        .verify_integrity()
        .unwrap_or_else(|e| panic!("[{ctx}] verify_integrity error: {e}"));
    assert!(report.is_clean, "[{ctx}] dirty fsck report: {report:?}");
}

#[allow(clippy::too_many_arguments)]
fn run_nth_fault_loop_for_op<F>(
    label: &str,
    base_bytes: &[u8],
    pre_state: &FsState,
    post_state: &FsState,
    kind: FaultErrorKind,
    target: FaultTarget,
    max_n: usize,
    work_dir: &Path,
    op: F,
) -> usize
where
    F: Fn(&DiskManager, &Path) -> Result<(), String>,
{
    let work_img = work_dir.join(format!("{label}.work.img"));
    let mut injected_count = 0usize;

    for n in 1..=max_n {
        std::fs::write(&work_img, base_bytes).unwrap();
        let dm =
            DiskManager::open_with_options(&work_img, 0, None, true, StorageMode::FileIo).unwrap();
        dm.set_durability_mode(DurabilityMode::Strict);

        let guard = fail_nth(&work_img, target, n, kind).unwrap();
        let _res = op(&dm, &work_img);
        let stats = fault_stats();
        drop(guard);
        drop(dm);

        if stats.faults_injected == 0 {
            break;
        }
        injected_count += 1;

        let reopened =
            DiskManager::open_with_options(&work_img, 0, None, true, StorageMode::FileIo)
                .unwrap_or_else(|e| panic!("[{label} n={n}] reopen failed: {e}"));
        assert_fsck_clean(&reopened, &format!("{label} n={n}"));
        let recovered = snapshot_dm(&reopened);
        assert!(
            &recovered == pre_state || &recovered == post_state,
            "[{label} n={n}] state diverged from both pre and post atomic commit states!\nrecovered_files={:?}\npre_files={:?}\npost_files={:?}",
            recovered.files.keys().collect::<Vec<_>>(),
            pre_state.files.keys().collect::<Vec<_>>(),
            post_state.files.keys().collect::<Vec<_>>()
        );
    }
    assert!(
        injected_count > 0,
        "[{label}] expected at least 1 injected fault during loop"
    );
    injected_count
}

#[test]
fn test_systematic_nth_io_and_enospc_fault_loop_journaled_file_io() {
    let dir = tempdir().unwrap();

    // Seed an intentionally fragmented image with mixed files, directories, seekable blocks, and xattrs.
    let seed_img = dir.path().join("seed_nth.img");
    {
        let dm = DiskManager::open_file_io_journaled(&seed_img, 8 * MB).unwrap();
        dm.set_durability_mode(DurabilityMode::Strict);
        let root = dm.superblock().root_inode;
        let _sub = dm.create_directory(root, "sub").unwrap();
        let f_existing = dm
            .create_file_with_data(
                root,
                "existing.txt",
                b"existing baseline payload",
                CompressionMode::Never,
            )
            .unwrap();
        dm.set_xattr(f_existing, "user.init", b"yes", 0).unwrap();
        let _hole_maker = dm
            .create_file_with_data(
                root,
                "hole_maker.bin",
                &vec![b'H'; 32 * 1024],
                CompressionMode::Never,
            )
            .unwrap();
        let f_victim = dm
            .create_file_with_data(root, "victim.txt", b"to be overwritten", CompressionMode::Never)
            .unwrap();
        dm.set_xattr(f_victim, "user.victim", b"v1", 0).unwrap();
        let f_seek = dm
            .create_file_with_data(
                root,
                "seek.bin",
                &vec![b'S'; 128 * 1024],
                CompressionMode::Seekable {
                    chunk_size: 65536,
                    level: 1,
                },
            )
            .unwrap();
        dm.set_xattr(f_seek, "user.kind", b"seek", 0).unwrap();
        // Delete middle file to guarantee free-block fragmentation before defragment() runs.
        dm.delete_file(root, "hole_maker.bin").unwrap();
        dm.flush().unwrap();
    }

    let base_bytes = std::fs::read(&seed_img).unwrap();
    let pre_state = {
        let dm = DiskManager::open_file_io_journaled(&seed_img, 0).unwrap();
        snapshot_dm(&dm)
    };

    let measure_post = |tag: &str, f: &dyn Fn(&DiskManager, &Path) -> Result<(), String>| -> FsState {
        let tmp = dir.path().join(format!("{tag}.post.img"));
        std::fs::write(&tmp, &base_bytes).unwrap();
        let dm = DiskManager::open_with_options(&tmp, 0, None, true, StorageMode::FileIo).unwrap();
        dm.set_durability_mode(DurabilityMode::Strict);
        f(&dm, &tmp).expect("baseline op without faults must succeed");
        dm.flush().unwrap();
        assert_fsck_clean(&dm, tag);
        snapshot_dm(&dm)
    };

    // 1. Inline small create_file_with_data (<= 8 KiB Strict WAL data-journaling path)
    let op_inline = |dm: &DiskManager, _p: &Path| -> Result<(), String> {
        let root = dm.superblock().root_inode;
        dm.create_file_with_data(root, "inline.txt", b"small wal payload", CompressionMode::Always)
            .map(|_| ())
            .map_err(|e| e.to_string())
    };
    let post_inline = measure_post("inline", &op_inline);
    let mut total_faults = 0usize;
    for kind in [FaultErrorKind::IoError, FaultErrorKind::NoSpace] {
        total_faults += run_nth_fault_loop_for_op(
            &format!("inline_{kind:?}"),
            &base_bytes,
            &pre_state,
            &post_inline,
            kind,
            FaultTarget::AnyWriteOrSync,
            64,
            dir.path(),
            op_inline,
        );
    }

    // 2. Large ordered-mode create_file_with_data (32 KiB)
    let op_large = |dm: &DiskManager, _p: &Path| -> Result<(), String> {
        let root = dm.superblock().root_inode;
        dm.create_file_with_data(
            root,
            "large.bin",
            &vec![0x5Au8; 32 * 1024],
            CompressionMode::Never,
        )
        .map(|_| ())
        .map_err(|e| e.to_string())
    };
    let post_large = measure_post("large", &op_large);
    total_faults += run_nth_fault_loop_for_op(
        "large_enospc",
        &base_bytes,
        &pre_state,
        &post_large,
        FaultErrorKind::NoSpace,
        FaultTarget::AnyWriteOrSync,
        96,
        dir.path(),
        op_large,
    );

    // 3. Rename overwriting target with xattr
    let op_rename_single = |dm: &DiskManager, _p: &Path| -> Result<(), String> {
        let root = dm.superblock().root_inode;
        dm.rename(root, "existing.txt", root, "victim.txt")
            .map(|_| ())
            .map_err(|e| e.to_string())
    };
    let post_rename = measure_post("rename", &op_rename_single);
    total_faults += run_nth_fault_loop_for_op(
        "rename",
        &base_bytes,
        &pre_state,
        &post_rename,
        FaultErrorKind::IoError,
        FaultTarget::AnyWriteOrSync,
        64,
        dir.path(),
        op_rename_single,
    );

    // 4. WriteBatch (create + delete + rename in single atomic commit)
    let op_batch = |dm: &DiskManager, _p: &Path| -> Result<(), String> {
        let root = dm.superblock().root_inode;
        let mut wb = dm.begin_write_batch();
        wb.create_file_with_data(root, "batch_new.txt", b"hello batch", CompressionMode::Never);
        wb.delete(root, "victim.txt");
        wb.rename(root, "existing.txt", root, "renamed.txt");
        wb.commit().map(|_| ()).map_err(|e| e.to_string())
    };
    let post_batch = measure_post("batch", &op_batch);
    total_faults += run_nth_fault_loop_for_op(
        "batch",
        &base_bytes,
        &pre_state,
        &post_batch,
        FaultErrorKind::IoError,
        FaultTarget::AnyWriteOrSync,
        128,
        dir.path(),
        op_batch,
    );

    // 5. SetXattr + Truncate Seekable 64K + Defragment(InPlace)
    let op_xattr = |dm: &DiskManager, _p: &Path| -> Result<(), String> {
        let root = dm.superblock().root_inode;
        let eid = dm.lookup(root, "existing.txt").map_err(|e| e.to_string())?;
        dm.set_xattr(eid, "user.extra", b"xattr-value", 0)
            .map_err(|e| e.to_string())
    };
    let post_xattr = measure_post("xattr_set", &op_xattr);
    total_faults += run_nth_fault_loop_for_op(
        "xattr_set",
        &base_bytes,
        &pre_state,
        &post_xattr,
        FaultErrorKind::IoError,
        FaultTarget::AnyWriteOrSync,
        64,
        dir.path(),
        op_xattr,
    );

    let op_trunc = |dm: &DiskManager, _p: &Path| -> Result<(), String> {
        let root = dm.superblock().root_inode;
        let sid = dm.lookup(root, "seek.bin").map_err(|e| e.to_string())?;
        dm.truncate(sid, 70_000).map_err(|e| e.to_string())
    };
    let post_trunc = measure_post("trunc_seek", &op_trunc);
    total_faults += run_nth_fault_loop_for_op(
        "trunc_seek",
        &base_bytes,
        &pre_state,
        &post_trunc,
        FaultErrorKind::IoError,
        FaultTarget::AnyWriteOrSync,
        64,
        dir.path(),
        op_trunc,
    );

    let op_defrag = |dm: &DiskManager, p: &Path| -> Result<(), String> {
        dm.defragment(p.to_str().unwrap(), DefragMode::InPlace, None)
            .map(|_| ())
            .map_err(|e| e.to_string())
    };
    let post_defrag = measure_post("defrag", &op_defrag);
    total_faults += run_nth_fault_loop_for_op(
        "defrag_inplace",
        &base_bytes,
        &pre_state,
        &post_defrag,
        FaultErrorKind::IoError,
        FaultTarget::AnyWriteOrSync,
        128,
        dir.path(),
        op_defrag,
    );

    assert!(total_faults >= 20, "expected broad fault coverage, got {total_faults}");
}

#[test]
fn test_systematic_nth_fault_loop_non_journaled_rollback_and_read_errors() {
    let dir = tempdir().unwrap();
    let img = dir.path().join("non_journal_faults.img");
    let fid = {
        let dm = DiskManager::open_with_options(&img, 4 * MB, None, false, StorageMode::FileIo)
            .unwrap();
        let root = dm.superblock().root_inode;
        let doc = dm
            .create_file_with_data(root, "doc.txt", b"hello world payload", CompressionMode::Never)
            .unwrap();
        let _uncached = dm
            .create_file_with_data(
                root,
                "uncached.bin",
                &vec![0x77; 128 * 1024],
                CompressionMode::Never,
            )
            .unwrap();
        dm.flush().unwrap();
        doc
    };

    // 1. Read fault propagation on uncached (> 64 KiB DataPageCache bypass) file
    {
        let dm2 = DiskManager::open_with_options(&img, 0, None, false, StorageMode::FileIo).unwrap();
        let root = dm2.superblock().root_inode;
        let uid = dm2.lookup(root, "uncached.bin").unwrap();
        let _rf = fail_nth(&img, FaultTarget::ReadOnly, 1, FaultErrorKind::IoError).unwrap();
        assert!(dm2.read_data(uid).is_err());
    }
    // Also verify `read_at` propagates both SIB indirect-block EIO (#1) and payload pread EIO (#2).
    for nth in [1usize, 2usize] {
        let dm3 = DiskManager::open_with_options(&img, 0, None, false, StorageMode::FileIo).unwrap();
        let root = dm3.superblock().root_inode;
        let uid = dm3.lookup(root, "uncached.bin").unwrap();
        let mut buf = vec![0u8; 4096];
        let _rf = fail_nth(&img, FaultTarget::ReadOnly, nth, FaultErrorKind::IoError).unwrap();
        assert!(
            dm3.read_at(uid, 40_960, &mut buf).is_err(),
            "read_at should fail on ReadOnly EIO fault #{nth}"
        );
    }

    // 2. Non-journaled set_xattr fault rollback preserves pre-existing xattr and clean fsck
    {
        let dm2 = DiskManager::open_with_options(&img, 0, None, false, StorageMode::FileIo).unwrap();
        dm2.set_xattr(fid, "user.safe", b"original", 0).unwrap();
        {
            let _wf = fail_nth(&img, FaultTarget::WriteOnly, 1, FaultErrorKind::IoError).unwrap();
            assert!(dm2.set_xattr(fid, "user.new", b"should-fail", 0).is_err());
        }
        assert_eq!(
            dm2.get_xattr(fid, "user.safe").unwrap(),
            Some(b"original".to_vec())
        );
        assert_eq!(dm2.get_xattr(fid, "user.new").unwrap(), None);
        assert_fsck_clean(&dm2, "non_journal_xattr_rollback");
    }
}

#[test]
fn test_systematic_sector_torn_write_recovery_journaled_strict() {
    let dir = tempdir().unwrap();
    let seed_img = dir.path().join("seed_torn.img");
    {
        let dm = DiskManager::open_file_io_journaled(&seed_img, 8 * MB).unwrap();
        dm.set_durability_mode(DurabilityMode::Strict);
        let root = dm.superblock().root_inode;
        dm.create_file_with_data(root, "anchor.txt", b"anchor", CompressionMode::Never)
            .unwrap();
        dm.create_file(root, "torn_seek.bin").unwrap();
        dm.flush().unwrap();
    }
    let base_bytes = std::fs::read(&seed_img).unwrap();
    let pre_state = {
        let dm = DiskManager::open_file_io_journaled(&seed_img, 0).unwrap();
        snapshot_dm(&dm)
    };

    // Single-transaction Seekable 64K write_data
    let op_seek_write = |dm: &DiskManager, _p: &Path| -> Result<(), String> {
        let root = dm.superblock().root_inode;
        let tid = dm.lookup(root, "torn_seek.bin").map_err(|e| e.to_string())?;
        dm.write_data(
            tid,
            0,
            &vec![b'T'; 128 * 1024],
            CompressionMode::Seekable {
                chunk_size: 65536,
                level: 1,
            },
        )
        .map_err(|e| e.to_string())
    };
    let post_seek = {
        let p = dir.path().join("torn_seek_post.img");
        std::fs::write(&p, &base_bytes).unwrap();
        let dm = DiskManager::open_file_io_journaled(&p, 0).unwrap();
        dm.set_durability_mode(DurabilityMode::Strict);
        op_seek_write(&dm, &p).unwrap();
        dm.flush().unwrap();
        snapshot_dm(&dm)
    };
    let n1 = run_nth_fault_loop_for_op(
        "torn_write_seek_512",
        &base_bytes,
        &pre_state,
        &post_seek,
        FaultErrorKind::TornWrite { keep_bytes: 512 },
        FaultTarget::WriteOnly,
        96,
        dir.path(),
        op_seek_write,
    );

    // Single-transaction large raw create_file_with_data (32 KiB)
    let op_large_create = |dm: &DiskManager, _p: &Path| -> Result<(), String> {
        let root = dm.superblock().root_inode;
        dm.create_file_with_data(
            root,
            "torn_large.bin",
            &vec![0x33u8; 32 * 1024],
            CompressionMode::Never,
        )
        .map(|_| ())
        .map_err(|e| e.to_string())
    };
    let post_large = {
        let p = dir.path().join("torn_large_post.img");
        std::fs::write(&p, &base_bytes).unwrap();
        let dm = DiskManager::open_file_io_journaled(&p, 0).unwrap();
        dm.set_durability_mode(DurabilityMode::Strict);
        op_large_create(&dm, &p).unwrap();
        dm.flush().unwrap();
        snapshot_dm(&dm)
    };
    let n2 = run_nth_fault_loop_for_op(
        "torn_write_large_512",
        &base_bytes,
        &pre_state,
        &post_large,
        FaultErrorKind::TornWrite { keep_bytes: 512 },
        FaultTarget::WriteOnly,
        96,
        dir.path(),
        op_large_create,
    );
    assert!(n1 + n2 >= 8, "expected multiple torn writes injected, got {}", n1 + n2);
}

fn apply_events(img: &mut Vec<u8>, events: &[FileIoTraceEvent]) {
    for ev in events {
        match ev {
            FileIoTraceEvent::Write { offset, data } => {
                let start = *offset as usize;
                let end = start + data.len();
                if end > img.len() {
                    img.resize(end, 0);
                }
                img[start..end].copy_from_slice(data);
            }
            FileIoTraceEvent::SetLen { new_len } => {
                img.resize(*new_len as usize, 0);
            }
            FileIoTraceEvent::Sync => {}
        }
    }
}

fn adversarial_power_loss_replays(
    rng: &mut DetRng,
    pre_disk: &[u8],
    trace: &[FileIoTraceEvent],
    valid_states: &[FsState],
    pw: Option<&str>,
    scratch_path: &Path,
    label: &str,
) {
    // Partition `trace` into unsynced intervals strictly between `Sync` barriers.
    // All events before `b_start` have already crossed a durable `Sync` barrier and are
    // applied verbatim; only `[b_start..b_end)` is subject to subset drop, reorder, or torn writes.
    let mut intervals: Vec<(usize, usize)> = Vec::new();
    let mut cur_start = 0usize;
    for (idx, ev) in trace.iter().enumerate() {
        if matches!(ev, FileIoTraceEvent::Sync) {
            if cur_start < idx {
                intervals.push((cur_start, idx));
            }
            cur_start = idx + 1;
        }
    }
    if cur_start < trace.len() {
        intervals.push((cur_start, trace.len()));
    }
    if intervals.is_empty() {
        return;
    }

    let sample_indices: Vec<usize> = if intervals.len() <= 3 {
        (0..intervals.len()).collect()
    } else {
        vec![0, intervals.len() / 2, intervals.len() - 1]
    };

    for (round, &iv_idx) in sample_indices.iter().enumerate() {
        let (b_start, b_end) = intervals[iv_idx];
        let mut img = pre_disk.to_vec();
        apply_events(&mut img, &trace[..b_start]);

        let mut volatile = trace[b_start..b_end].to_vec();
        if volatile.len() > 1 && rng.gen_bool(1, 2) {
            let a = rng.gen_range(volatile.len());
            let b = rng.gen_range(volatile.len());
            volatile.swap(a, b);
        }
        let mut mutated = Vec::new();
        for (i, ev) in volatile.into_iter().enumerate() {
            if rng.gen_bool(1, 3) {
                continue;
            }
            match ev {
                FileIoTraceEvent::Write { offset, mut data } => {
                    if i == 0 && data.len() > 512 && rng.gen_bool(1, 2) {
                        data.truncate(512);
                    }
                    mutated.push(FileIoTraceEvent::Write { offset, data });
                }
                other => mutated.push(other),
            }
        }
        apply_events(&mut img, &mutated);

        std::fs::write(scratch_path, &img).unwrap();
        let dm = if let Some(pwd) = pw {
            DiskManager::open_with_options_and_argon2(
                scratch_path,
                0,
                Some(pwd),
                true,
                StorageMode::FileIo,
                EncryptionCipher::Aes256Gcm,
                Argon2Params::new(512, 1, 1).unwrap(),
            )
            .unwrap_or_else(|e| panic!("[{label} round={round}] enc crash reopen failed: {e}"))
        } else {
            DiskManager::open_with_options(scratch_path, 0, None, true, StorageMode::FileIo)
                .unwrap_or_else(|e| panic!("[{label} round={round}] crash reopen failed: {e}"))
        };
        assert_fsck_clean(&dm, &format!("{label}_round_{round}"));
        let recovered = snapshot_dm(&dm);
        assert!(
            valid_states.iter().any(|s| s == &recovered),
            "[{label} round={round}] DST crash recovery broke atomicity! recovered={:?}",
            recovered.files.keys().collect::<Vec<_>>()
        );
    }
}

#[test]
fn test_dst_seeded_random_workload_and_power_loss_crash_replay() {
    let dir = tempdir().unwrap();

    let seeds: Vec<u64> = if let Ok(s) = std::env::var("OIFS_DST_SEED")
        && let Ok(parsed) = s.trim().parse::<u64>()
    {
        vec![parsed]
    } else {
        vec![0xD6_0001, 0xD6_0002]
    };

    for &seed in &seeds {
        for encrypted in [false, true] {
            let pw = if encrypted { Some("DstSec#2026") } else { None };
            let img = dir.path().join(format!("dst_{seed}_{encrypted}.img"));
            let crash_scratch = dir.path().join(format!("dst_{seed}_{encrypted}_crash.img"));
            let mut rng = DetRng::new(seed ^ if encrypted { 0xE11C } else { 0 });

            let live_dm = if let Some(pwd) = pw {
                DiskManager::open_with_options_and_argon2(
                    &img,
                    12 * MB,
                    Some(pwd),
                    true,
                    StorageMode::FileIo,
                    EncryptionCipher::Aes256Gcm,
                    Argon2Params::new(512, 1, 1).unwrap(),
                )
                .unwrap()
            } else {
                DiskManager::open_file_io_journaled(&img, 12 * MB).unwrap()
            };
            live_dm.set_durability_mode(DurabilityMode::Strict);

            let mut model = FsState::default();

            for step in 0..45usize {
                let do_crash_trace = step % 7 == 0;
                let (pre_disk, pre_snap) = if do_crash_trace {
                    live_dm.flush().unwrap();
                    (std::fs::read(&img).unwrap(), model.clone())
                } else {
                    (Vec::new(), FsState::default())
                };

                let _trace_guard = if do_crash_trace {
                    Some(start_file_io_trace(&img).unwrap())
                } else {
                    None
                };

                let root = live_dm.superblock().root_inode;
                let choice = rng.gen_range(100);
                let mut mutated = true;
                let mut intermediate_snap: Option<FsState> = None;

                if choice < 25 || model.files.is_empty() {
                    let fname = format!("f_{}.bin", rng.gen_range(12));
                    let len = match rng.gen_range(3) {
                        0 => 200 + rng.gen_range(1500),
                        1 => 16 * 1024 + rng.gen_range(8192),
                        _ => 72 * 1024 + rng.gen_range(4096),
                    };
                    let mut payload = vec![0u8; len];
                    let fill = (rng.next_u64() & 0xFF) as u8;
                    for (idx, b) in payload.iter_mut().enumerate() {
                        *b = fill.wrapping_add((idx % 31) as u8);
                    }
                    let mode = match rng.gen_range(3) {
                        0 => CompressionMode::Never,
                        1 => CompressionMode::Always,
                        _ => CompressionMode::Seekable {
                            chunk_size: 65536,
                            level: 1,
                        },
                    };
                    if let Ok(existing_id) = live_dm.lookup(root, &fname) {
                        live_dm.write_data(existing_id, 0, &payload, mode).unwrap();
                        let entry = model.files.entry(fname).or_default();
                        if entry.len() < payload.len() {
                            entry.resize(payload.len(), 0);
                        }
                        entry[..payload.len()].copy_from_slice(&payload);
                    } else {
                        if matches!(mode, CompressionMode::Seekable { .. }) {
                            // `create_file_with_data` for Seekable executes create_file (Tx1) + write_chunked (Tx2).
                            let mut mid = model.clone();
                            mid.files.insert(fname.clone(), Vec::new());
                            intermediate_snap = Some(mid);
                        }
                        live_dm
                            .create_file_with_data(root, &fname, &payload, mode)
                            .unwrap();
                        model.files.insert(fname, payload);
                    }
                } else if choice < 40 {
                    let dname = format!("d_{}", rng.gen_range(4));
                    if !model.dirs.contains(&dname) && !model.files.contains_key(&dname) {
                        live_dm.create_directory(root, &dname).unwrap();
                        model.dirs.insert(dname);
                    } else {
                        mutated = false;
                    }
                } else if choice < 55 {
                    let keys: Vec<String> = model.files.keys().cloned().collect();
                    let target = &keys[rng.gen_range(keys.len())];
                    let fid = live_dm.lookup(root, target).unwrap();
                    let attr = format!("user.k{}", rng.gen_range(4));
                    if rng.gen_bool(2, 3) {
                        let val = format!("v_{}_{}", seed, step).into_bytes();
                        live_dm.set_xattr(fid, &attr, &val, 0).unwrap();
                        model
                            .xattrs
                            .entry(target.clone())
                            .or_default()
                            .insert(attr, val);
                    } else {
                        let removed = live_dm.remove_xattr(fid, &attr).unwrap();
                        if let Some(map) = model.xattrs.get_mut(target) {
                            let m_removed = map.remove(&attr).is_some();
                            assert_eq!(removed, m_removed);
                            if map.is_empty() {
                                model.xattrs.remove(target);
                            }
                        } else {
                            assert!(!removed);
                        }
                    }
                } else if choice < 70 {
                    let keys: Vec<String> = model.files.keys().cloned().collect();
                    let src = keys[rng.gen_range(keys.len())].clone();
                    let dst = format!("f_{}.bin", rng.gen_range(12));
                    if src != dst {
                        live_dm.rename(root, &src, root, &dst).unwrap();
                        let data = model.files.remove(&src).unwrap();
                        model.files.insert(dst.clone(), data);
                        model.xattrs.remove(&dst);
                        if let Some(sx) = model.xattrs.remove(&src) {
                            model.xattrs.insert(dst, sx);
                        }
                    } else {
                        mutated = false;
                    }
                } else if choice < 85 && model.files.len() > 2 {
                    let keys: Vec<String> = model.files.keys().cloned().collect();
                    let target = keys[rng.gen_range(keys.len())].clone();
                    live_dm.delete_file(root, &target).unwrap();
                    model.files.remove(&target);
                    model.xattrs.remove(&target);
                } else if choice < 95 {
                    let keys: Vec<String> = model.files.keys().cloned().collect();
                    let target = keys[rng.gen_range(keys.len())].clone();
                    let fid = live_dm.lookup(root, &target).unwrap();
                    let cur_len = model.files[&target].len();
                    let new_len = if cur_len > 0 {
                        rng.gen_range(cur_len)
                    } else {
                        0
                    };
                    live_dm.truncate(fid, new_len as u64).unwrap();
                    model.files.get_mut(&target).unwrap().truncate(new_len);
                } else {
                    live_dm
                        .defragment(img.to_str().unwrap(), DefragMode::InPlace, None)
                        .unwrap();
                }

                if do_crash_trace && mutated {
                    let trace = take_file_io_trace();
                    drop(_trace_guard);
                    let mut valid_states = vec![pre_snap, model.clone()];
                    if let Some(mid) = intermediate_snap {
                        valid_states.push(mid);
                    }
                    let label = format!("seed={seed}_enc={encrypted}_step={step}");
                    adversarial_power_loss_replays(
                        &mut rng,
                        &pre_disk,
                        &trace,
                        &valid_states,
                        pw,
                        &crash_scratch,
                        &label,
                    );
                } else {
                    let _ = take_file_io_trace();
                }
            }

            live_dm.flush().unwrap();
            drop(live_dm);
            let reopened = if let Some(pwd) = pw {
                DiskManager::open_with_options_and_argon2(
                    &img,
                    0,
                    Some(pwd),
                    true,
                    StorageMode::FileIo,
                    EncryptionCipher::Aes256Gcm,
                    Argon2Params::new(512, 1, 1).unwrap(),
                )
                .unwrap()
            } else {
                DiskManager::open_file_io_journaled(&img, 0).unwrap()
            };
            assert_fsck_clean(&reopened, &format!("final seed={seed} enc={encrypted}"));
            let actual = snapshot_dm(&reopened);
            assert_eq!(actual, model, "final DST model mismatch seed={seed} enc={encrypted}");
        }
    }
}

#[test]
fn test_cross_layer_tail_latency_lock_wait_and_storage_sync() {
    let dir = tempdir().unwrap();

    for (label, mode) in [("mmap", StorageMode::Mmap), ("file_io", StorageMode::FileIo)] {
        let img = dir.path().join(format!("latency_{label}.img"));
        let dm = DiskManager::open_with_options(&img, 4 * MB, None, false, mode).unwrap();
        dm.set_durability_mode(DurabilityMode::Strict);
        dm.reset_metrics();

        let root = dm.superblock().root_inode;
        let _fid = dm
            .create_file_with_data(root, "sync_probe.bin", b"payload", CompressionMode::Never)
            .unwrap();
        dm.flush().unwrap();

        let after_sync = dm.metrics_snapshot();
        assert!(
            after_sync.storage_sync.count >= 1,
            "{label}: expected storage_sync count >= 1, got {}",
            after_sync.storage_sync.count
        );
        assert!(after_sync.storage_sync.max_ns > 0);
        assert!(after_sync.storage_sync.p50_ns <= after_sync.storage_sync.p95_ns);
        assert!(after_sync.storage_sync.p95_ns <= after_sync.storage_sync.p99_ns);
        assert!(after_sync.storage_sync.p99_ns <= after_sync.storage_sync.max_ns);

        // Induce real writer lock contention via ReadSession held for 15ms
        let dm_bg = dm.clone();
        let rs = dm.begin_read();
        let writer = std::thread::spawn(move || {
            let root_id = dm_bg.superblock().root_inode;
            dm_bg
                .create_file_with_data(root_id, "contended.txt", b"after-wait", CompressionMode::Never)
                .unwrap();
        });
        std::thread::sleep(std::time::Duration::from_millis(15));
        drop(rs);
        writer.join().unwrap();

        let after_lock = dm.metrics_snapshot();
        assert!(
            after_lock.lock_wait.count >= 1,
            "{label}: expected lock_wait.count >= 1"
        );
        assert!(
            after_lock.lock_wait.max_ns >= 1_000_000,
            "{label}: expected lock_wait.max_ns >= 1ms, got {}",
            after_lock.lock_wait.max_ns
        );
        assert!(after_lock.lock_wait.p50_ns <= after_lock.lock_wait.p95_ns);
        assert!(after_lock.lock_wait.p95_ns <= after_lock.lock_wait.p99_ns);
        assert!(after_lock.lock_wait.p99_ns <= after_lock.lock_wait.max_ns);

        let prom = after_lock.to_prometheus_text();
        assert!(prom.contains("oifs_op_latency_ns{op=\"lock_wait\",quantile=\"0.99\"}"));
        assert!(prom.contains("oifs_op_latency_ns{op=\"storage_sync\",quantile=\"0.99\"}"));
        assert!(prom.contains("oifs_op_latency_ns{op=\"ipc_rtt\",quantile=\"0.99\"}"));
    }
    let _ = BLOCK_SIZE;
}

#[test]
fn test_cross_layer_tail_latency_ipc_rtt_via_remote_session() {
    let dir = tempdir().unwrap();
    let ipc_img = dir.path().join("latency_ipc.img");
    let master = OifsSession::open_local(&ipc_img, 4 * MB).unwrap();
    assert!(master.is_direct());
    let proxy = OifsSession::open_local(&ipc_img, 0).unwrap();
    assert!(!proxy.is_direct(), "Proxy session must connect in Remote mode");

    let root = proxy.resolve_path(".").unwrap();
    let f = proxy.create_file(root, "remote.txt").unwrap();
    proxy
        .write_data(f, 0, b"via uds proxy", CompressionMode::Never)
        .unwrap();
    let data = proxy.read_data(f).unwrap();
    assert_eq!(data, b"via uds proxy");

    let snap = proxy.metrics_snapshot().unwrap();
    assert!(
        snap.ipc_rtt.count >= 4,
        "expected ipc_rtt.count >= 4, got {}",
        snap.ipc_rtt.count
    );
    assert!(snap.ipc_rtt.max_ns > 0);
    assert!(snap.ipc_rtt.p50_ns <= snap.ipc_rtt.p95_ns);
    assert!(snap.ipc_rtt.p95_ns <= snap.ipc_rtt.p99_ns);
    assert!(snap.ipc_rtt.p99_ns <= snap.ipc_rtt.max_ns);

    proxy.reset_metrics().unwrap();
    assert_eq!(proxy.metrics_snapshot().unwrap().ipc_rtt.count, 0);

    proxy.set_metrics_enabled(false).unwrap();
    let _ = proxy.read_data(f).unwrap();
    assert_eq!(proxy.metrics_snapshot().unwrap().ipc_rtt.count, 0);
    proxy.set_metrics_enabled(true).unwrap();
    let _ = proxy.read_data(f).unwrap();
    assert!(proxy.metrics_snapshot().unwrap().ipc_rtt.count >= 1);

    drop(proxy);
    drop(master);
}
