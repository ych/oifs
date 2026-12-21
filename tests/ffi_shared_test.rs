//! Rust FFI + Native C11 / C++17 / C++20 Integration Tests for
//! `SharedVolume`, `SharedFileReader`, `SharedFileWriter`, and `SharedImagePool`.

use std::ffi::{CStr, CString, c_char, c_void};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::ptr;

use oifs::ffi::{
    OIFS_CIPHER_AES256_GCM, OIFS_DURABILITY_RANGE_ASYNC, OIFS_SHARED_COHERENCE_LOCAL_FAST,
    OIFS_SHARED_COHERENCE_NETWORK_STRICT, OIFS_SHARED_OPEN_WRITE_FAIL_FAST,
    OIFS_SHARED_PATH_WALK_OPTIMISTIC, OIFS_WRITE_POLICY_SEEKABLE_64K, OIFS_WRITE_POLICY_STREAM,
    OIFSFilterConfig, OIFSSharedDiskOptions, OIFSSharedPoolStats, OIFSSharedStat,
    OIFSSharedVolumeMetrics, oifs_last_error, oifs_shared_pool_evict_idle, oifs_shared_pool_free,
    oifs_shared_pool_get_or_open, oifs_shared_pool_new, oifs_shared_pool_remove,
    oifs_shared_pool_stats, oifs_shared_reader_close, oifs_shared_reader_generation,
    oifs_shared_reader_inode_id, oifs_shared_reader_read_at, oifs_shared_reader_size,
    oifs_shared_volume_close, oifs_shared_volume_coherence_mode, oifs_shared_volume_create,
    oifs_shared_volume_create_write, oifs_shared_volume_is_read_only, oifs_shared_volume_list_dir,
    oifs_shared_volume_lookup, oifs_shared_volume_metrics, oifs_shared_volume_mkdir,
    oifs_shared_volume_open, oifs_shared_volume_open_read, oifs_shared_volume_open_read_inode,
    oifs_shared_volume_open_write, oifs_shared_volume_reclaim_orphan_blocks,
    oifs_shared_volume_remove, oifs_shared_volume_rename, oifs_shared_volume_stat,
    oifs_shared_writer_base_generation, oifs_shared_writer_close, oifs_shared_writer_commit,
    oifs_shared_writer_commit_if_generation, oifs_shared_writer_inode_id,
    oifs_shared_writer_read_at, oifs_shared_writer_set_filters, oifs_shared_writer_set_policy,
    oifs_shared_writer_size, oifs_shared_writer_truncate, oifs_shared_writer_write_all,
    oifs_shared_writer_write_at,
};

fn last_err() -> String {
    let mut buf = [0u8; 512];
    let rc = oifs_last_error(ptr::null_mut(), buf.as_mut_ptr().cast::<c_char>(), buf.len() as u32);
    assert_eq!(rc, 0);
    unsafe { CStr::from_ptr(buf.as_ptr().cast::<c_char>()) }
        .to_string_lossy()
        .into_owned()
}

fn default_opts() -> OIFSSharedDiskOptions {
    OIFSSharedDiskOptions {
        coherence: OIFS_SHARED_COHERENCE_LOCAL_FAST,
        open_write_behavior: OIFS_SHARED_OPEN_WRITE_FAIL_FAST,
        path_walk_mode: OIFS_SHARED_PATH_WALK_OPTIMISTIC,
        durability: 0,
        fadvise_dontneed_on_stale: 0,
        auto_grow_enabled: 0,
        _reserved: [0; 2],
        lock_timeout_ms: 0,
        auto_grow_max_size_bytes: 0,
    }
}

extern "C" fn collect_names(name: *const c_char, _size: u64, _mtime: u64, ud: *mut c_void) {
    let names = unsafe { &mut *(ud.cast::<Vec<String>>()) };
    if !name.is_null() {
        names.push(
            unsafe { CStr::from_ptr(name) }
                .to_string_lossy()
                .into_owned(),
        );
    }
}

#[test]
fn test_ffi_shared_null_and_error_guards() {
    let bad_opts = OIFSSharedDiskOptions {
        durability: OIFS_DURABILITY_RANGE_ASYNC,
        ..default_opts()
    };
    let path = CString::new("/tmp/oifs_never_created_shared_ffi.img").unwrap();
    assert!(oifs_shared_volume_create(ptr::null(), 8 * 1024 * 1024, ptr::null(), 0, ptr::null()).is_null());
    assert!(oifs_shared_volume_create(path.as_ptr(), 8 * 1024 * 1024, ptr::null(), 0, &bad_opts).is_null());
    assert!(last_err().contains("durability"));

    let mut invalid_coherence = default_opts();
    invalid_coherence.coherence = 99;
    assert!(oifs_shared_pool_new(4, &invalid_coherence).is_null());

    assert_eq!(oifs_shared_volume_is_read_only(ptr::null()), -1);
    assert_eq!(oifs_shared_volume_coherence_mode(ptr::null()), -1);
    assert_eq!(oifs_shared_volume_metrics(ptr::null(), ptr::null_mut()), -1);
    assert_eq!(oifs_shared_volume_reclaim_orphan_blocks(ptr::null(), ptr::null_mut()), -1);
    assert_eq!(oifs_shared_volume_lookup(ptr::null(), path.as_ptr(), ptr::null_mut()), -1);
    assert_eq!(oifs_shared_volume_stat(ptr::null(), path.as_ptr(), ptr::null_mut()), -1);
    assert_eq!(oifs_shared_volume_list_dir(ptr::null(), ptr::null(), Some(collect_names), ptr::null_mut()), -1);
    assert_eq!(oifs_shared_volume_mkdir(ptr::null(), path.as_ptr(), ptr::null_mut()), -1);
    assert_eq!(oifs_shared_volume_remove(ptr::null(), path.as_ptr()), -1);
    assert_eq!(oifs_shared_volume_rename(ptr::null(), path.as_ptr(), path.as_ptr()), -1);
    assert!(oifs_shared_volume_open_read(ptr::null(), path.as_ptr()).is_null());
    assert!(oifs_shared_volume_open_write(ptr::null(), path.as_ptr()).is_null());
    assert!(oifs_shared_volume_create_write(ptr::null(), path.as_ptr()).is_null());
    assert_eq!(oifs_shared_reader_read_at(ptr::null(), 0, ptr::null_mut(), 0), -1);
    assert_eq!(oifs_shared_writer_write_all(ptr::null_mut(), ptr::null(), 0), -1);
    assert_eq!(oifs_shared_writer_commit(ptr::null_mut(), ptr::null_mut()), -1);
    assert_eq!(oifs_shared_pool_evict_idle(ptr::null(), ptr::null_mut()), -1);
    assert_eq!(oifs_shared_pool_remove(ptr::null(), path.as_ptr(), 0), -1);
    assert_eq!(oifs_shared_pool_stats(ptr::null(), ptr::null_mut()), -1);

    // Safe no-op closes on NULL.
    oifs_shared_volume_close(ptr::null_mut());
    oifs_shared_reader_close(ptr::null_mut());
    oifs_shared_writer_close(ptr::null_mut());
    oifs_shared_pool_free(ptr::null_mut());

    // Reject lengths > isize::MAX before creating any Rust slice (UB guard).
    let huge_len = (isize::MAX as usize) + 1;
    let mut dummy = [0u8; 1];
    let tmp = tempfile::tempdir().unwrap();
    let p_ok = CString::new(tmp.path().join("ub_guard.img").to_str().unwrap()).unwrap();
    let v_ok = oifs_shared_volume_create(p_ok.as_ptr(), 8 * 1024 * 1024, ptr::null(), 0, &default_opts());
    assert!(!v_ok.is_null(), "{}", last_err());
    let w_ok = oifs_shared_volume_create_write(v_ok, CString::new("/f.bin").unwrap().as_ptr());
    assert!(!w_ok.is_null(), "{}", last_err());
    assert_eq!(oifs_shared_writer_write_all(w_ok, dummy.as_ptr(), huge_len), -1);
    assert!(last_err().contains("isize::MAX"));
    assert_eq!(oifs_shared_writer_write_at(w_ok, 0, dummy.as_ptr(), huge_len), -1);
    assert!(last_err().contains("isize::MAX"));
    assert_eq!(oifs_shared_writer_read_at(w_ok, 0, dummy.as_mut_ptr(), huge_len), -1);
    assert!(last_err().contains("isize::MAX"));
    assert_eq!(oifs_shared_writer_commit(w_ok, ptr::null_mut()), 0);
    oifs_shared_writer_close(w_ok);
    let r_ok = oifs_shared_volume_open_read(v_ok, CString::new("/f.bin").unwrap().as_ptr());
    assert!(!r_ok.is_null(), "{}", last_err());
    assert_eq!(oifs_shared_reader_read_at(r_ok, 0, dummy.as_mut_ptr(), huge_len), -1);
    assert!(last_err().contains("isize::MAX"));
    oifs_shared_reader_close(r_ok);
    oifs_shared_volume_close(v_ok);
}

#[test]
fn test_ffi_shared_volume_plain_encrypted_two_phase_cow_cas_and_pool() {
    let dir = tempfile::tempdir().unwrap();
    let plain_path = CString::new(dir.path().join("plain.img").to_str().unwrap()).unwrap();
    let enc_path = CString::new(dir.path().join("enc.img").to_str().unwrap()).unwrap();
    let pwd = CString::new("ffi-shared-secret").unwrap();
    let opts = default_opts();

    // Create plain volume + exercise 2-Phase CoW (> 64 KiB), CAS, drop rollback, and out-of-order close.
    let vol = oifs_shared_volume_create(plain_path.as_ptr(), 16 * 1024 * 1024, ptr::null(), 0, &opts);
    assert!(!vol.is_null(), "{}", last_err());
    assert_eq!(oifs_shared_volume_is_read_only(vol), 0);
    assert_eq!(oifs_shared_volume_coherence_mode(vol), i32::from(OIFS_SHARED_COHERENCE_LOCAL_FAST));

    let dir_p = CString::new("/data").unwrap();
    let mut dir_ino = 0u64;
    assert_eq!(oifs_shared_volume_mkdir(vol, dir_p.as_ptr(), &mut dir_ino), 0);

    let file_p = CString::new("/data/big.bin").unwrap();
    let big: Vec<u8> = (0..128 * 1024).map(|i| (i % 251) as u8).collect();
    let w = oifs_shared_volume_create_write(vol, file_p.as_ptr());
    assert!(!w.is_null(), "{}", last_err());
    assert!(oifs_shared_writer_inode_id(w) > 0);
    assert_eq!(oifs_shared_writer_write_all(w, big.as_ptr(), big.len()), 0);
    assert_eq!(oifs_shared_writer_size(w), big.len() as u64);
    let mut gen1 = 0u64;
    assert_eq!(oifs_shared_writer_commit(w, &mut gen1), 0);
    // Double commit rejected cleanly.
    assert_eq!(oifs_shared_writer_commit(w, ptr::null_mut()), -1);
    oifs_shared_writer_close(w);

    // CAS mismatch fails without modifying data.
    let w2 = oifs_shared_volume_open_write(vol, file_p.as_ptr());
    assert!(!w2.is_null(), "{}", last_err());
    assert_eq!(oifs_shared_writer_base_generation(w2), gen1);
    assert_eq!(oifs_shared_writer_write_at(w2, 0, b"XXXX".as_ptr(), 4), 0);
    let mut peek = [0u8; 4];
    assert_eq!(oifs_shared_writer_read_at(w2, 0, peek.as_mut_ptr(), peek.len()), 4);
    assert_eq!(&peek, b"XXXX");
    assert_eq!(oifs_shared_writer_commit_if_generation(w2, gen1 + 99, ptr::null_mut()), -1);
    oifs_shared_writer_close(w2);

    // Uncommitted truncate rollback + valid CAS update + out-of-order close.
    let w3 = oifs_shared_volume_open_write(vol, file_p.as_ptr());
    assert_eq!(oifs_shared_writer_truncate(w3, 8), 0);
    assert_eq!(oifs_shared_writer_size(w3), 8);
    oifs_shared_writer_close(w3);

    let r = oifs_shared_volume_open_read(vol, file_p.as_ptr());
    assert!(!r.is_null(), "{}", last_err());
    let ino = oifs_shared_reader_inode_id(r);
    assert_eq!(oifs_shared_reader_size(r), big.len() as u64);
    assert_eq!(oifs_shared_reader_generation(r), gen1);
    let mut got = vec![0u8; big.len()];
    assert_eq!(oifs_shared_reader_read_at(r, 0, got.as_mut_ptr(), got.len()), big.len() as i64);
    assert_eq!(got, big);

    // Stat, list_dir, rename, metrics, orphan reclaim.
    let mut st = OIFSSharedStat {
        inode_id: 0,
        size: 0,
        compressed_size: 0,
        generation: 0,
        modified_at: 0,
        is_dir: 0,
        encrypted: 0,
        seekable_64k: 0,
        _reserved: [0; 5],
    };
    assert_eq!(oifs_shared_volume_stat(vol, file_p.as_ptr(), &mut st), 0);
    assert_eq!(st.inode_id, ino);
    assert_eq!(st.size, big.len() as u64);
    assert_eq!(st.is_dir, 0);

    let mut names = Vec::<String>::new();
    assert_eq!(
        oifs_shared_volume_list_dir(vol, dir_p.as_ptr(), Some(collect_names), (&mut names as *mut Vec<String>).cast()),
        0
    );
    assert_eq!(names, vec!["big.bin"]);

    // Close active reader lease before `rename` / exclusive `reclaim_orphan_blocks`.
    oifs_shared_reader_close(r);
    let renamed = CString::new("/data/moved.bin").unwrap();
    assert_eq!(oifs_shared_volume_rename(vol, file_p.as_ptr(), renamed.as_ptr()), 0);
    let mut looked = 0u64;
    assert_eq!(oifs_shared_volume_lookup(vol, renamed.as_ptr(), &mut looked), 0);
    assert_eq!(looked, ino);

    let mut metrics = unsafe { std::mem::zeroed::<OIFSSharedVolumeMetrics>() };
    assert_eq!(oifs_shared_volume_metrics(vol, &mut metrics), 0);
    assert!(metrics.two_phase_cow_commits >= 1);

    let mut reclaimed = 99u64;
    assert_eq!(oifs_shared_volume_reclaim_orphan_blocks(vol, &mut reclaimed), 0);
    assert_eq!(reclaimed, 0);

    // Out-of-order close: close volume BEFORE reader.
    let r_out = oifs_shared_volume_open_read(vol, renamed.as_ptr());
    assert!(!r_out.is_null(), "{}", last_err());
    oifs_shared_volume_close(vol);
    let mut tail = [0u8; 4];
    assert_eq!(oifs_shared_reader_read_at(r_out, 0, tail.as_mut_ptr(), 4), 4);
    assert_eq!(&tail, &big[..4]);
    oifs_shared_reader_close(r_out);

    // Encrypted volume + NetworkStrict + SIMD filters + pool eviction & busy protection.
    let mut strict_opts = default_opts();
    strict_opts.coherence = OIFS_SHARED_COHERENCE_NETWORK_STRICT;
    let enc_vol = oifs_shared_volume_create(
        enc_path.as_ptr(),
        16 * 1024 * 1024,
        pwd.as_ptr(),
        OIFS_CIPHER_AES256_GCM,
        &strict_opts,
    );
    assert!(!enc_vol.is_null(), "{}", last_err());
    assert_eq!(
        oifs_shared_volume_coherence_mode(enc_vol),
        i32::from(OIFS_SHARED_COHERENCE_NETWORK_STRICT)
    );
    let wf = CString::new("/wave.bin").unwrap();
    let ew = oifs_shared_volume_create_write(enc_vol, wf.as_ptr());
    let fcfg = OIFSFilterConfig {
        typesize: 4,
        delta: 1,
        shuffle: 1,
        bitshuffle: 0,
    };
    assert_eq!(oifs_shared_writer_set_policy(ew, OIFS_WRITE_POLICY_STREAM, 3), 0);
    assert_eq!(oifs_shared_writer_set_filters(ew, &fcfg), 0);
    let wave: Vec<u8> = (0u32..4096).flat_map(u32::to_le_bytes).collect();
    assert_eq!(oifs_shared_writer_write_all(ew, wave.as_ptr(), wave.len()), 0);
    let mut egen = 0u64;
    assert_eq!(oifs_shared_writer_commit(ew, &mut egen), 0);
    oifs_shared_writer_close(ew);
    oifs_shared_volume_close(enc_vol);

    let pool = oifs_shared_pool_new(2, &opts);
    assert!(!pool.is_null());
    let pv = oifs_shared_pool_get_or_open(pool, enc_path.as_ptr(), pwd.as_ptr(), 1);
    assert!(!pv.is_null(), "{}", last_err());
    assert_eq!(oifs_shared_volume_is_read_only(pv), 1);

    let mut pr_inode = 0u64;
    assert_eq!(oifs_shared_volume_lookup(pv, wf.as_ptr(), &mut pr_inode), 0);
    let er = oifs_shared_volume_open_read_inode(pv, pr_inode);
    assert!(!er.is_null());
    let mut wgot = vec![0u8; wave.len()];
    assert_eq!(oifs_shared_reader_read_at(er, 0, wgot.as_mut_ptr(), wgot.len()), wave.len() as i64);
    assert_eq!(wgot, wave);

    // Free pool while volume & reader are still open (Arc refcount keeps them valid).
    let mut pstats = unsafe { std::mem::zeroed::<OIFSSharedPoolStats>() };
    assert_eq!(oifs_shared_pool_stats(pool, &mut pstats), 0);
    assert_eq!(pstats.open_volumes, 1);
    assert_eq!(pstats.misses, 1);
    let mut evicted = 99usize;
    assert_eq!(oifs_shared_pool_evict_idle(pool, &mut evicted), 0);
    assert_eq!(evicted, 0); // Busy handle protected!
    assert_eq!(oifs_shared_pool_remove(pool, enc_path.as_ptr(), 1), 1);
    oifs_shared_pool_free(pool);

    // Still readable after pool drop.
    assert_eq!(oifs_shared_reader_read_at(er, 0, wgot.as_mut_ptr(), 16), 16);
    assert_eq!(&wgot[..16], &wave[..16]);
    oifs_shared_reader_close(er);
    oifs_shared_volume_close(pv);

    // Reopen plain volume & verify remove.
    let v2 = oifs_shared_volume_open(plain_path.as_ptr(), ptr::null(), 0, &opts);
    assert!(!v2.is_null());
    assert_eq!(oifs_shared_volume_remove(v2, renamed.as_ptr()), 0);
    assert_eq!(oifs_shared_volume_lookup(v2, renamed.as_ptr(), &mut looked), -1);
    oifs_shared_volume_close(v2);

    // Exercise Seekable64K policy constant too.
    let v3 = oifs_shared_volume_open(plain_path.as_ptr(), ptr::null(), 0, &opts);
    let sk = CString::new("/seek.bin").unwrap();
    let sw = oifs_shared_volume_create_write(v3, sk.as_ptr());
    assert_eq!(oifs_shared_writer_set_policy(sw, OIFS_WRITE_POLICY_SEEKABLE_64K, 3), 0);
    assert_eq!(oifs_shared_writer_write_all(sw, big.as_ptr(), big.len()), 0);
    assert_eq!(oifs_shared_writer_commit(sw, ptr::null_mut()), 0);
    oifs_shared_writer_close(sw);
    oifs_shared_volume_close(v3);
}

fn get_dylib_path() -> PathBuf {
    if let Ok(explicit) = std::env::var("OIFS_DYLIB_PATH")
        && !explicit.is_empty()
    {
        let p = PathBuf::from(explicit);
        assert!(p.exists(), "OIFS_DYLIB_PATH does not exist: {}", p.display());
        return p;
    }
    let manifest_dir = std::env::var("CARGO_MANIFEST_DIR").unwrap_or_else(|_| ".".into());
    let base = Path::new(&manifest_dir);
    let dylib_name = if cfg!(target_os = "macos") {
        "liboifs.dylib"
    } else if cfg!(target_os = "windows") {
        "oifs.dll"
    } else {
        "liboifs.so"
    };
    let status = Command::new("cargo")
        .args(["build", "--lib"])
        .env_remove("RUSTFLAGS")
        .env_remove("CARGO_ENCODED_RUSTFLAGS")
        .status()
        .expect("cargo build --lib failed");
    assert!(status.success(), "Failed to build liboifs");
    base.join("target/debug").join(dylib_name)
}

fn has_tool(name: &str) -> bool {
    Command::new(name)
        .arg("--version")
        .output()
        .is_ok_and(|o| o.status.success())
}

fn split_flags(var: &str) -> Vec<String> {
    std::env::var(var)
        .unwrap_or_default()
        .split_whitespace()
        .map(str::to_string)
        .collect()
}

#[test]
fn test_native_c11_shared_volume_and_pool() {
    let cc = if has_tool("clang") {
        "clang"
    } else if has_tool("gcc") {
        "gcc"
    } else {
        eprintln!("Skipping C11 shared test: no C compiler found");
        return;
    };

    let dylib = get_dylib_path();
    let dylib_dir = dylib.parent().unwrap();
    let tmp = tempfile::tempdir().unwrap();
    let src = tmp.path().join("shared_c11.c");
    let bin = tmp.path().join("shared_c11");
    let img = tmp.path().join("c11_shared.img");

    let c_code = r#"
#include "oifs.h"
#include <assert.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

static void count_cb(const char *name, uint64_t size, uint64_t mtime, void *ud) {
    (void)name; (void)mtime;
    uint64_t *total = (uint64_t *)ud;
    *total += size;
}

int main(int argc, char **argv) {
    assert(argc == 2);
    const char *path = argv[1];

    OIFSSharedDiskOptions opts = {0};
    opts.coherence = OIFS_SHARED_COHERENCE_LOCAL_FAST;
    opts.open_write_behavior = OIFS_SHARED_OPEN_WRITE_FAIL_FAST;
    opts.path_walk_mode = OIFS_SHARED_PATH_WALK_OPTIMISTIC;
    opts.durability = OIFS_DURABILITY_LAZY;

    OIFSSharedVolume *vol = oifs_shared_volume_create(path, 16ULL * 1024 * 1024, NULL, 0, &opts);
    assert(vol != NULL);

    uint64_t dir_ino = 0;
    assert(oifs_shared_volume_mkdir(vol, "/logs", &dir_ino) == 0);

    /* >64 KiB triggers 2-Phase CoW */
    const size_t n = 96 * 1024;
    uint8_t *buf = (uint8_t *)malloc(n);
    assert(buf != NULL);
    for (size_t i = 0; i < n; ++i) buf[i] = (uint8_t)(i & 0xFF);

    OIFSSharedFileWriter *w = oifs_shared_volume_create_write(vol, "/logs/run.bin");
    assert(w != NULL);
    assert(oifs_shared_writer_write_all(w, buf, n) == 0);
    uint64_t gen = 0;
    assert(oifs_shared_writer_commit(w, &gen) == 0);
    oifs_shared_writer_close(w);

    uint64_t listed_bytes = 0;
    assert(oifs_shared_volume_list_dir(vol, "/logs", count_cb, &listed_bytes) == 0);
    assert(listed_bytes == n);

    OIFSSharedVolumeMetrics metrics = {0};
    assert(oifs_shared_volume_metrics(vol, &metrics) == 0);
    assert(metrics.two_phase_cow_commits >= 1);
    oifs_shared_volume_close(vol);

    OIFSSharedImagePool *pool = oifs_shared_pool_new(4, &opts);
    assert(pool != NULL);
    OIFSSharedVolume *pv = oifs_shared_pool_get_or_open(pool, path, NULL, 1);
    assert(pv != NULL);
    assert(oifs_shared_volume_is_read_only(pv) == 1);

    OIFSSharedFileReader *r = oifs_shared_volume_open_read(pv, "/logs/run.bin");
    assert(r != NULL);
    assert(oifs_shared_reader_size(r) == n);
    assert(oifs_shared_reader_generation(r) == gen);
    uint8_t *out = (uint8_t *)malloc(n);
    assert(out != NULL);
    assert(oifs_shared_reader_read_at(r, 0, out, n) == (int64_t)n);
    assert(memcmp(buf, out, n) == 0);
    oifs_shared_reader_close(r);
    oifs_shared_volume_close(pv);

    size_t evicted = 0;
    assert(oifs_shared_pool_evict_idle(pool, &evicted) == 0);
    assert(evicted == 1);
    oifs_shared_pool_free(pool);

    free(buf);
    free(out);
    printf("C11 shared_volume & pool test passed\n");
    return 0;
}
"#;
    std::fs::write(&src, c_code).unwrap();

    let mut cmd = Command::new(cc);
    cmd.args(["-std=c11", "-Wall", "-Wextra", "-Wpedantic", "-Werror", "-Iinclude"])
        .arg(&src)
        .arg(format!("-L{}", dylib_dir.display()))
        .arg(format!("-Wl,-rpath,{}", dylib_dir.display()))
        .args(["-loifs", "-o"])
        .arg(&bin);
    cmd.args(split_flags("OIFS_C_EXTRA_FLAGS"));
    let compile = cmd.output().expect("run C compiler");
    assert!(
        compile.status.success(),
        "C11 compile failed:\n{}",
        String::from_utf8_lossy(&compile.stderr)
    );

    let run = Command::new(&bin).arg(&img).output().expect("run C11 binary");
    assert!(
        run.status.success(),
        "C11 binary failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&run.stdout),
        String::from_utf8_lossy(&run.stderr)
    );
}

#[test]
fn test_native_cpp17_and_cpp20_shared_volume_and_pool() {
    let cxx = if has_tool("clang++") {
        "clang++"
    } else if has_tool("g++") {
        "g++"
    } else {
        eprintln!("Skipping C++ shared test: no C++ compiler found");
        return;
    };

    let dylib = get_dylib_path();
    let dylib_dir = dylib.parent().unwrap();
    let tmp = tempfile::tempdir().unwrap();
    let src = tmp.path().join("shared_cpp.cpp");

    let cpp_code = r#"
#include "oifs.hpp"
#include <cassert>
#include <cstdint>
#include <iostream>
#include <string>
#include <thread>
#include <vector>

int main(int argc, char** argv) {
    assert(argc == 3);
    const std::string plain_path = argv[1];
    const std::string enc_path = argv[2];

    oifs::SharedDiskOptions opts;
    opts.coherence = oifs::SharedCoherenceMode::LocalFast;

    {
        auto vol = oifs::SharedVolume::create(plain_path, 16ULL * 1024 * 1024, opts);
        vol.mkdir("/sim");

        // 2-Phase CoW (>64 KiB) with SIMD filter pipeline.
        std::vector<uint32_t> values(24576);
        for (size_t i = 0; i < values.size(); ++i) values[i] = static_cast<uint32_t>(i * 3 + 7);

        auto w = vol.create_write("/sim/wave.u32");
        w.set_policy(oifs::WritePolicy::Stream, 3)
         .set_filters(oifs::FilterConfig::numeric(4))
         .write_span(values.data(), values.size());
        uint64_t g1 = w.commit();
        assert(g1 >= 1);

        // CAS mismatch throws oifs::Error.
        bool caught = false;
        try {
            auto bad = vol.open_write("/sim/wave.u32");
            bad.write_at(0, oifs::ByteView(reinterpret_cast<const uint8_t*>(values.data()), 4));
            (void)bad.commit_if_generation(g1 + 42);
        } catch (const oifs::Error&) {
            caught = true;
        }
        assert(caught);

        auto st = vol.stat("/sim/wave.u32");
        assert(st.generation == g1);
        assert(st.size == values.size() * sizeof(uint32_t));
        auto entries = vol.list_dir("/sim");
        assert(entries.size() == 1 && entries[0].name == "wave.u32");

        // Concurrent readers across 4 std::thread instances.
        std::vector<std::thread> threads;
        for (int t = 0; t < 4; ++t) {
            threads.emplace_back([&]() {
                auto r = vol.open_read("/sim/wave.u32");
                auto got = r.read_as<uint32_t>();
                assert(got.size() == values.size());
                assert(got.front() == values.front());
                assert(got.back() == values.back());
            });
        }
        for (auto& th : threads) th.join();

        auto m = vol.metrics();
        assert(m.two_phase_cow_commits >= 1 || m.single_phase_cow_commits >= 1);
    }

    // Encrypted volume + SharedImagePool RO/RW coexistence & eviction.
    {
        oifs::SharedDiskOptions strict_opts;
        strict_opts.coherence = oifs::SharedCoherenceMode::NetworkStrict;
        auto enc = oifs::SharedVolume::create(
            enc_path, 16ULL * 1024 * 1024, strict_opts, "cpp-shared-pwd", oifs::EncryptionCipher::Aes256Gcm);
        auto w = enc.create_write("/secret.txt");
        std::string msg = "encrypted via C++ SharedVolume";
        w.write_all(oifs::ByteView(reinterpret_cast<const uint8_t*>(msg.data()), msg.size()));
        (void)w.commit();
    }

    {
        oifs::SharedImagePool pool(2, opts);
        auto ro = pool.get_or_open_read_only(enc_path, "cpp-shared-pwd");
        assert(ro.is_read_only());
        auto r = ro.open_read("/secret.txt");
        auto bytes = r.read_all();
        assert(std::string(bytes.begin(), bytes.end()) == "encrypted via C++ SharedVolume");

        // Busy handle must not be evicted.
        assert(pool.evict_idle() == 0);
        r.close();
        ro.close();
        assert(pool.evict_idle() == 1);
        auto stats = pool.stats();
        assert(stats.misses == 1 && stats.evictions == 1);
    }

    std::cout << "C++ shared_volume & pool test passed\n";
    return 0;
}
"#;
    std::fs::write(&src, cpp_code).unwrap();

    for std_flag in ["-std=c++17", "-std=c++20"] {
        let bin = tmp.path().join(if std_flag == "-std=c++17" {
            "shared_cpp17"
        } else {
            "shared_cpp20"
        });
        let plain_img = tmp.path().join(format!("plain_{}.img", &std_flag[5..]));
        let enc_img = tmp.path().join(format!("enc_{}.img", &std_flag[5..]));

        let mut cmd = Command::new(cxx);
        cmd.args([std_flag, "-Wall", "-Wextra", "-Wpedantic", "-Werror", "-pthread", "-Iinclude"])
            .arg(&src)
            .arg(format!("-L{}", dylib_dir.display()))
            .arg(format!("-Wl,-rpath,{}", dylib_dir.display()))
            .args(["-loifs", "-o"])
            .arg(&bin);
        cmd.args(split_flags("OIFS_CPP_EXTRA_FLAGS"));
        let compile = cmd.output().expect("run C++ compiler");
        assert!(
            compile.status.success(),
            "{std_flag} compile failed:\n{}",
            String::from_utf8_lossy(&compile.stderr)
        );

        let run = Command::new(&bin)
            .arg(&plain_img)
            .arg(&enc_img)
            .output()
            .expect("run C++ binary");
        assert!(
            run.status.success(),
            "{std_flag} binary failed:\nstdout: {}\nstderr: {}",
            String::from_utf8_lossy(&run.stdout),
            String::from_utf8_lossy(&run.stderr)
        );
    }
}
