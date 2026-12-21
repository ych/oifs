//! C FFI bindings for daemonless shared-disk multi-process volumes and the
//! bounded 64-shard [`SharedImagePool`].
//!
//! Included as a submodule of `crate::ffi` so it reuses the crate's thread-local
//! error slot (`set_thread_last_error`), `cstr_to_str`, `OIFSFilterConfig`,
//! `OIFSLatencyStats`, `ListCallback`, and `policy_to_compression_mode` helpers.

use std::ffi::CString;
use std::os::raw::{c_char, c_void};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::time::Duration;

use super::{
    ListCallback, OIFSFilterConfig, OIFSLatencyStats, cstr_to_str, ffi_cipher_to_rust,
    ffi_filter_config_to_rust, policy_to_compression_mode, set_thread_last_error,
};

pub const OIFS_DURABILITY_LAZY: u8 = 0;
pub const OIFS_DURABILITY_RANGE_ASYNC: u8 = 1;
pub const OIFS_DURABILITY_STRICT: u8 = 2;
use crate::disk::{AutoGrowConfig, DurabilityMode};
use crate::inode::{FileType, INODE_FLAG_SEEKABLE_64K};
use crate::shared_lock::{
    EffectiveCoherence, OpenWriteBehavior, PathWalkMode, SharedCoherenceMode, SharedDiskOptions,
};
use crate::shared_pool::{SharedImagePool, SharedPoolConfig};
use crate::shared_volume::{SharedFileReader, SharedFileWriter, SharedVolume};

pub const OIFS_SHARED_COHERENCE_AUTO: u8 = 0;
pub const OIFS_SHARED_COHERENCE_LOCAL_FAST: u8 = 1;
pub const OIFS_SHARED_COHERENCE_NETWORK_STRICT: u8 = 2;

pub const OIFS_SHARED_OPEN_WRITE_FAIL_FAST: u8 = 0;
pub const OIFS_SHARED_OPEN_WRITE_WAIT_TIMEOUT: u8 = 1;

pub const OIFS_SHARED_PATH_WALK_OPTIMISTIC: u8 = 0;
pub const OIFS_SHARED_PATH_WALK_STRICT_LOCKED: u8 = 1;

pub struct OIFSSharedVolume {
    vol: SharedVolume,
}

pub struct OIFSSharedFileReader {
    reader: SharedFileReader,
}

pub struct OIFSSharedFileWriter {
    // `Option` lets `commit` / `commit_if_generation` consume the Rust writer while
    // `oifs_shared_writer_close` remains strictly safe and free of double-free risks.
    writer: Option<SharedFileWriter>,
}

pub struct OIFSSharedImagePool {
    pool: SharedImagePool,
}

#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct OIFSSharedDiskOptions {
    pub coherence: u8,
    pub open_write_behavior: u8,
    pub path_walk_mode: u8,
    pub durability: u8,
    pub fadvise_dontneed_on_stale: u8,
    pub auto_grow_enabled: u8,
    pub _reserved: [u8; 2],
    pub lock_timeout_ms: u64,
    pub auto_grow_max_size_bytes: u64,
}

const _: () = {
    assert!(std::mem::size_of::<OIFSSharedDiskOptions>() == 24);
};

#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct OIFSSharedVolumeMetrics {
    pub lock_wait: OIFSLatencyStats,
    pub dir_cache_hits: u64,
    pub dir_cache_misses: u64,
    pub single_phase_cow_commits: u64,
    pub two_phase_cow_commits: u64,
    pub orphan_blocks_reclaimed: u64,
}

#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct OIFSSharedPoolStats {
    pub open_volumes: usize,
    pub max_open_volumes: usize,
    pub hits: u64,
    pub misses: u64,
    pub evictions: u64,
    pub eviction_skipped_busy: u64,
}

#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct OIFSSharedStat {
    pub inode_id: u64,
    pub size: u64,
    pub compressed_size: u64,
    pub generation: u64,
    pub modified_at: u64,
    pub is_dir: u8,
    pub encrypted: u8,
    pub seekable_64k: u8,
    pub _reserved: [u8; 5],
}

const _: () = {
    assert!(std::mem::size_of::<OIFSSharedStat>() == 48);
};

fn ffi_shared_options_to_rust(
    opts: *const OIFSSharedDiskOptions,
) -> Result<SharedDiskOptions, String> {
    if opts.is_null() {
        return Ok(SharedDiskOptions::default());
    }
    // SAFETY: Non-null pointer validated above; C caller provides initialized POD struct.
    let raw = unsafe { &*opts };

    let coherence = match raw.coherence {
        OIFS_SHARED_COHERENCE_AUTO => SharedCoherenceMode::Auto,
        OIFS_SHARED_COHERENCE_LOCAL_FAST => SharedCoherenceMode::LocalFast,
        OIFS_SHARED_COHERENCE_NETWORK_STRICT => SharedCoherenceMode::NetworkStrict,
        other => return Err(format!("Invalid shared coherence mode: {other}")),
    };
    let open_write_behavior = match raw.open_write_behavior {
        OIFS_SHARED_OPEN_WRITE_FAIL_FAST => OpenWriteBehavior::FailFastBusy,
        OIFS_SHARED_OPEN_WRITE_WAIT_TIMEOUT => OpenWriteBehavior::WaitTimeout,
        other => return Err(format!("Invalid shared open_write_behavior: {other}")),
    };
    let path_walk_mode = match raw.path_walk_mode {
        OIFS_SHARED_PATH_WALK_OPTIMISTIC => PathWalkMode::OptimisticGeneration,
        OIFS_SHARED_PATH_WALK_STRICT_LOCKED => PathWalkMode::StrictLockedWalk,
        other => return Err(format!("Invalid shared path_walk_mode: {other}")),
    };
    let durability = match raw.durability {
        OIFS_DURABILITY_LAZY => DurabilityMode::Lazy,
        OIFS_DURABILITY_STRICT => DurabilityMode::Strict,
        other => {
            return Err(format!(
                "Unsupported durability mode for shared volume: {other}"
            ));
        }
    };
    let lock_timeout = if raw.lock_timeout_ms == 0 {
        Duration::from_secs(10)
    } else {
        Duration::from_millis(raw.lock_timeout_ms)
    };
    let auto_grow = if raw.auto_grow_enabled != 0 {
        AutoGrowConfig {
            enabled: true,
            max_size_bytes: raw.auto_grow_max_size_bytes,
            ..AutoGrowConfig::default()
        }
    } else {
        AutoGrowConfig::default()
    };

    Ok(SharedDiskOptions {
        coherence,
        open_write_behavior,
        path_walk_mode,
        lock_timeout,
        durability,
        auto_grow,
        fadvise_dontneed_on_stale: raw.fadvise_dontneed_on_stale != 0,
    })
}

unsafe fn optional_password<'a>(password: *const c_char) -> Result<Option<&'a str>, &'static str> {
    if password.is_null() {
        return Ok(None);
    }
    let s = unsafe { cstr_to_str(password)? };
    if s.is_empty() { Ok(None) } else { Ok(Some(s)) }
}

unsafe fn byte_slice<'a>(ptr: *const u8, len: usize) -> Result<&'a [u8], &'static str> {
    if len == 0 {
        return Ok(&[]);
    }
    if ptr.is_null() {
        return Err("Null buffer with non-zero length");
    }
    if len > isize::MAX as usize {
        return Err("Buffer length exceeds isize::MAX");
    }
    Ok(unsafe { std::slice::from_raw_parts(ptr, len) })
}

unsafe fn byte_slice_mut<'a>(ptr: *mut u8, len: usize) -> Result<&'a mut [u8], &'static str> {
    if len == 0 {
        return Ok(&mut []);
    }
    if ptr.is_null() {
        return Err("Null output buffer with non-zero length");
    }
    if len > isize::MAX as usize {
        return Err("Buffer length exceeds isize::MAX");
    }
    Ok(unsafe { std::slice::from_raw_parts_mut(ptr, len) })
}

#[inline]
fn ffi_ret_ptr<T>(f: impl FnOnce() -> Result<T, String>) -> *mut T {
    match catch_unwind(AssertUnwindSafe(f)) {
        Ok(Ok(val)) => {
            set_thread_last_error(None);
            Box::into_raw(Box::new(val))
        }
        Ok(Err(msg)) => {
            set_thread_last_error(Some(msg));
            std::ptr::null_mut()
        }
        Err(_) => {
            set_thread_last_error(Some("Rust panic caught at FFI boundary".to_string()));
            std::ptr::null_mut()
        }
    }
}

#[inline]
fn ffi_ret_i32(f: impl FnOnce() -> Result<i32, String>) -> i32 {
    match catch_unwind(AssertUnwindSafe(f)) {
        Ok(Ok(v)) => {
            set_thread_last_error(None);
            v
        }
        Ok(Err(msg)) => {
            set_thread_last_error(Some(msg));
            -1
        }
        Err(_) => {
            set_thread_last_error(Some("Rust panic caught at FFI boundary".to_string()));
            -1
        }
    }
}

#[inline]
fn ffi_ret_i64(f: impl FnOnce() -> Result<i64, String>) -> i64 {
    match catch_unwind(AssertUnwindSafe(f)) {
        Ok(Ok(v)) => {
            set_thread_last_error(None);
            v
        }
        Ok(Err(msg)) => {
            set_thread_last_error(Some(msg));
            -1
        }
        Err(_) => {
            set_thread_last_error(Some("Rust panic caught at FFI boundary".to_string()));
            -1
        }
    }
}

// -----------------------------------------------------------------------------
// SharedVolume lifecycle & metadata
// -----------------------------------------------------------------------------

#[unsafe(no_mangle)]
pub extern "C" fn oifs_shared_volume_create(
    path: *const c_char,
    size: u64,
    password: *const c_char,
    cipher: u8,
    opts: *const OIFSSharedDiskOptions,
) -> *mut OIFSSharedVolume {
    ffi_ret_ptr(|| {
        let p = unsafe { cstr_to_str(path) }.map_err(str::to_string)?;
        let pwd = unsafe { optional_password(password) }.map_err(str::to_string)?;
        let rust_opts = ffi_shared_options_to_rust(opts)?;
        let vol = match pwd {
            None => SharedVolume::create(p, size, rust_opts).map_err(|e| e.to_string())?,
            Some(secret) => {
                let rust_cipher = ffi_cipher_to_rust(cipher)
                    .ok_or_else(|| format!("Invalid cipher suite: {cipher}"))?;
                SharedVolume::create_with_password(p, size, secret, rust_cipher, rust_opts)
                    .map_err(|e| e.to_string())?
            }
        };
        Ok(OIFSSharedVolume { vol })
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn oifs_shared_volume_open(
    path: *const c_char,
    password: *const c_char,
    read_only: u8,
    opts: *const OIFSSharedDiskOptions,
) -> *mut OIFSSharedVolume {
    ffi_ret_ptr(|| {
        let p = unsafe { cstr_to_str(path) }.map_err(str::to_string)?;
        let pwd = unsafe { optional_password(password) }.map_err(str::to_string)?;
        let rust_opts = ffi_shared_options_to_rust(opts)?;
        let vol = match (read_only != 0, pwd) {
            (false, None) => SharedVolume::open(p, rust_opts),
            (false, Some(secret)) => SharedVolume::open_with_password(p, secret, rust_opts),
            (true, None) => SharedVolume::open_read_only(p, rust_opts),
            (true, Some(secret)) => SharedVolume::open_read_only_with_password(p, secret, rust_opts),
        }
        .map_err(|e| e.to_string())?;
        Ok(OIFSSharedVolume { vol })
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn oifs_shared_volume_close(vol: *mut OIFSSharedVolume) {
    if !vol.is_null() {
        let _ = catch_unwind(AssertUnwindSafe(|| {
            drop(unsafe { Box::from_raw(vol) });
        }));
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn oifs_shared_volume_is_read_only(vol: *const OIFSSharedVolume) -> i32 {
    ffi_ret_i32(|| {
        if vol.is_null() {
            return Err("Null OIFSSharedVolume handle".to_string());
        }
        Ok(i32::from(unsafe { &*vol }.vol.is_read_only()))
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn oifs_shared_volume_coherence_mode(vol: *const OIFSSharedVolume) -> i32 {
    ffi_ret_i32(|| {
        if vol.is_null() {
            return Err("Null OIFSSharedVolume handle".to_string());
        }
        let code = match unsafe { &*vol }.vol.coherence_mode() {
            EffectiveCoherence::LocalFast => OIFS_SHARED_COHERENCE_LOCAL_FAST,
            EffectiveCoherence::NetworkStrict => OIFS_SHARED_COHERENCE_NETWORK_STRICT,
        };
        Ok(i32::from(code))
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn oifs_shared_volume_metrics(
    vol: *const OIFSSharedVolume,
    out_metrics: *mut OIFSSharedVolumeMetrics,
) -> i32 {
    ffi_ret_i32(|| {
        if vol.is_null() || out_metrics.is_null() {
            return Err("Null argument provided".to_string());
        }
        let m = unsafe { &*vol }.vol.metrics_snapshot();
        unsafe {
            *out_metrics = OIFSSharedVolumeMetrics {
                lock_wait: OIFSLatencyStats::from(m.lock_wait),
                dir_cache_hits: m.dir_cache_hits,
                dir_cache_misses: m.dir_cache_misses,
                single_phase_cow_commits: m.single_phase_cow_commits,
                two_phase_cow_commits: m.two_phase_cow_commits,
                orphan_blocks_reclaimed: m.orphan_blocks_reclaimed,
            };
        }
        Ok(0)
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn oifs_shared_volume_reclaim_orphan_blocks(
    vol: *const OIFSSharedVolume,
    out_reclaimed: *mut u64,
) -> i32 {
    ffi_ret_i32(|| {
        if vol.is_null() {
            return Err("Null OIFSSharedVolume handle".to_string());
        }
        let count = unsafe { &*vol }
            .vol
            .reclaim_orphan_blocks()
            .map_err(|e| e.to_string())?;
        if !out_reclaimed.is_null() {
            unsafe { *out_reclaimed = count };
        }
        Ok(0)
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn oifs_shared_volume_lookup(
    vol: *const OIFSSharedVolume,
    path: *const c_char,
    out_inode: *mut u64,
) -> i32 {
    ffi_ret_i32(|| {
        if vol.is_null() || out_inode.is_null() {
            return Err("Null argument provided".to_string());
        }
        let p = unsafe { cstr_to_str(path) }.map_err(str::to_string)?;
        let inode_id = unsafe { &*vol }.vol.lookup(p).map_err(|e| e.to_string())?;
        unsafe { *out_inode = inode_id };
        Ok(0)
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn oifs_shared_volume_stat(
    vol: *const OIFSSharedVolume,
    path: *const c_char,
    out_stat: *mut OIFSSharedStat,
) -> i32 {
    ffi_ret_i32(|| {
        if vol.is_null() || out_stat.is_null() {
            return Err("Null argument provided".to_string());
        }
        let p = unsafe { cstr_to_str(path) }.map_err(str::to_string)?;
        let (inode_id, inode) = unsafe { &*vol }.vol.stat(p).map_err(|e| e.to_string())?;
        unsafe {
            *out_stat = OIFSSharedStat {
                inode_id,
                size: inode.logical_size(),
                compressed_size: inode.compressed_size,
                generation: inode.generation,
                modified_at: inode.modified_at,
                is_dir: u8::from(inode.mode == FileType::Directory),
                encrypted: u8::from(inode.encrypted),
                seekable_64k: u8::from((inode.flags & INODE_FLAG_SEEKABLE_64K) != 0),
                _reserved: [0; 5],
            };
        }
        Ok(0)
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn oifs_shared_volume_list_dir(
    vol: *const OIFSSharedVolume,
    path: *const c_char,
    cb: Option<ListCallback>,
    user_data: *mut c_void,
) -> i32 {
    ffi_ret_i32(|| {
        if vol.is_null() {
            return Err("Null OIFSSharedVolume handle".to_string());
        }
        let callback = cb.ok_or_else(|| "Null ListCallback".to_string())?;
        let p = if path.is_null() {
            "/"
        } else {
            unsafe { cstr_to_str(path) }.map_err(str::to_string)?
        };
        let v = &unsafe { &*vol }.vol;
        let entries = v.list_dir(p).map_err(|e| e.to_string())?;
        let prefix = p.trim_end_matches('/');
        for entry in entries {
            let Ok(c_name) = CString::new(entry.name.as_str()) else {
                continue;
            };
            let full = if prefix.is_empty() {
                format!("/{}", entry.name)
            } else {
                format!("{prefix}/{}", entry.name)
            };
            let (sz, mtime) = v
                .stat(&full)
                .map_or((0, 0), |(_, ino)| (ino.logical_size(), ino.modified_at));
            callback(c_name.as_ptr(), sz, mtime, user_data);
        }
        Ok(0)
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn oifs_shared_volume_mkdir(
    vol: *const OIFSSharedVolume,
    path: *const c_char,
    out_inode: *mut u64,
) -> i32 {
    ffi_ret_i32(|| {
        if vol.is_null() {
            return Err("Null OIFSSharedVolume handle".to_string());
        }
        let p = unsafe { cstr_to_str(path) }.map_err(str::to_string)?;
        let inode_id = unsafe { &*vol }.vol.mkdir(p).map_err(|e| e.to_string())?;
        if !out_inode.is_null() {
            unsafe { *out_inode = inode_id };
        }
        Ok(0)
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn oifs_shared_volume_remove(
    vol: *const OIFSSharedVolume,
    path: *const c_char,
) -> i32 {
    ffi_ret_i32(|| {
        if vol.is_null() {
            return Err("Null OIFSSharedVolume handle".to_string());
        }
        let p = unsafe { cstr_to_str(path) }.map_err(str::to_string)?;
        unsafe { &*vol }.vol.remove(p).map_err(|e| e.to_string())?;
        Ok(0)
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn oifs_shared_volume_rename(
    vol: *const OIFSSharedVolume,
    old_path: *const c_char,
    new_path: *const c_char,
) -> i32 {
    ffi_ret_i32(|| {
        if vol.is_null() {
            return Err("Null OIFSSharedVolume handle".to_string());
        }
        let old_p = unsafe { cstr_to_str(old_path) }.map_err(str::to_string)?;
        let new_p = unsafe { cstr_to_str(new_path) }.map_err(str::to_string)?;
        unsafe { &*vol }
            .vol
            .rename(old_p, new_p)
            .map_err(|e| e.to_string())?;
        Ok(0)
    })
}

// -----------------------------------------------------------------------------
// SharedFileReader
// -----------------------------------------------------------------------------

#[unsafe(no_mangle)]
pub extern "C" fn oifs_shared_volume_open_read(
    vol: *const OIFSSharedVolume,
    path: *const c_char,
) -> *mut OIFSSharedFileReader {
    ffi_ret_ptr(|| {
        if vol.is_null() {
            return Err("Null OIFSSharedVolume handle".to_string());
        }
        let p = unsafe { cstr_to_str(path) }.map_err(str::to_string)?;
        let reader = unsafe { &*vol }
            .vol
            .open_read(p)
            .map_err(|e| e.to_string())?;
        Ok(OIFSSharedFileReader { reader })
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn oifs_shared_volume_open_read_inode(
    vol: *const OIFSSharedVolume,
    inode_id: u64,
) -> *mut OIFSSharedFileReader {
    ffi_ret_ptr(|| {
        if vol.is_null() {
            return Err("Null OIFSSharedVolume handle".to_string());
        }
        let reader = unsafe { &*vol }
            .vol
            .open_read_inode(inode_id)
            .map_err(|e| e.to_string())?;
        Ok(OIFSSharedFileReader { reader })
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn oifs_shared_reader_close(reader: *mut OIFSSharedFileReader) {
    if !reader.is_null() {
        let _ = catch_unwind(AssertUnwindSafe(|| {
            drop(unsafe { Box::from_raw(reader) });
        }));
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn oifs_shared_reader_inode_id(reader: *const OIFSSharedFileReader) -> u64 {
    if reader.is_null() {
        return 0;
    }
    unsafe { &*reader }.reader.inode_id()
}

#[unsafe(no_mangle)]
pub extern "C" fn oifs_shared_reader_size(reader: *const OIFSSharedFileReader) -> u64 {
    if reader.is_null() {
        return 0;
    }
    unsafe { &*reader }.reader.size()
}

#[unsafe(no_mangle)]
pub extern "C" fn oifs_shared_reader_generation(reader: *const OIFSSharedFileReader) -> u64 {
    if reader.is_null() {
        return 0;
    }
    unsafe { &*reader }.reader.generation()
}

#[unsafe(no_mangle)]
pub extern "C" fn oifs_shared_reader_read_at(
    reader: *const OIFSSharedFileReader,
    offset: u64,
    out_buf: *mut u8,
    len: usize,
) -> i64 {
    ffi_ret_i64(|| {
        if reader.is_null() {
            return Err("Null OIFSSharedFileReader handle".to_string());
        }
        if len == 0 {
            return Ok(0);
        }
        let buf = unsafe { byte_slice_mut(out_buf, len) }.map_err(str::to_string)?;
        let n = unsafe { &*reader }
            .reader
            .read_at(offset, buf)
            .map_err(|e| e.to_string())?;
        i64::try_from(n).map_err(|_| "Read length exceeds i64".to_string())
    })
}

// -----------------------------------------------------------------------------
// SharedFileWriter
// -----------------------------------------------------------------------------

#[unsafe(no_mangle)]
pub extern "C" fn oifs_shared_volume_open_write(
    vol: *const OIFSSharedVolume,
    path: *const c_char,
) -> *mut OIFSSharedFileWriter {
    ffi_ret_ptr(|| {
        if vol.is_null() {
            return Err("Null OIFSSharedVolume handle".to_string());
        }
        let p = unsafe { cstr_to_str(path) }.map_err(str::to_string)?;
        let writer = unsafe { &*vol }
            .vol
            .open_write(p)
            .map_err(|e| e.to_string())?;
        Ok(OIFSSharedFileWriter {
            writer: Some(writer),
        })
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn oifs_shared_volume_open_write_inode(
    vol: *const OIFSSharedVolume,
    inode_id: u64,
) -> *mut OIFSSharedFileWriter {
    ffi_ret_ptr(|| {
        if vol.is_null() {
            return Err("Null OIFSSharedVolume handle".to_string());
        }
        let writer = unsafe { &*vol }
            .vol
            .open_write_inode(inode_id)
            .map_err(|e| e.to_string())?;
        Ok(OIFSSharedFileWriter {
            writer: Some(writer),
        })
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn oifs_shared_volume_create_write(
    vol: *const OIFSSharedVolume,
    path: *const c_char,
) -> *mut OIFSSharedFileWriter {
    ffi_ret_ptr(|| {
        if vol.is_null() {
            return Err("Null OIFSSharedVolume handle".to_string());
        }
        let p = unsafe { cstr_to_str(path) }.map_err(str::to_string)?;
        let writer = unsafe { &*vol }
            .vol
            .create_write(p)
            .map_err(|e| e.to_string())?;
        Ok(OIFSSharedFileWriter {
            writer: Some(writer),
        })
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn oifs_shared_writer_close(writer: *mut OIFSSharedFileWriter) {
    if !writer.is_null() {
        let _ = catch_unwind(AssertUnwindSafe(|| {
            drop(unsafe { Box::from_raw(writer) });
        }));
    }
}

fn active_writer(w: *const OIFSSharedFileWriter) -> Result<&'static SharedFileWriter, String> {
    if w.is_null() {
        return Err("Null OIFSSharedFileWriter handle".to_string());
    }
    unsafe { &*w }
        .writer
        .as_ref()
        .ok_or_else(|| "SharedFileWriter already committed".to_string())
}

fn active_writer_mut(
    w: *mut OIFSSharedFileWriter,
) -> Result<&'static mut SharedFileWriter, String> {
    if w.is_null() {
        return Err("Null OIFSSharedFileWriter handle".to_string());
    }
    unsafe { &mut *w }
        .writer
        .as_mut()
        .ok_or_else(|| "SharedFileWriter already committed".to_string())
}

#[unsafe(no_mangle)]
pub extern "C" fn oifs_shared_writer_inode_id(writer: *const OIFSSharedFileWriter) -> u64 {
    active_writer(writer).map_or(0, SharedFileWriter::inode_id)
}

#[unsafe(no_mangle)]
pub extern "C" fn oifs_shared_writer_base_generation(writer: *const OIFSSharedFileWriter) -> u64 {
    active_writer(writer).map_or(0, SharedFileWriter::base_generation)
}

#[unsafe(no_mangle)]
pub extern "C" fn oifs_shared_writer_size(writer: *const OIFSSharedFileWriter) -> u64 {
    active_writer(writer).map_or(0, SharedFileWriter::size)
}

#[unsafe(no_mangle)]
pub extern "C" fn oifs_shared_writer_set_policy(
    writer: *mut OIFSSharedFileWriter,
    policy_flags: u32,
    zstd_level: i32,
) -> i32 {
    ffi_ret_i32(|| {
        let w = active_writer_mut(writer)?;
        w.set_compression(policy_to_compression_mode(policy_flags, zstd_level));
        Ok(0)
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn oifs_shared_writer_set_filters(
    writer: *mut OIFSSharedFileWriter,
    filters: *const OIFSFilterConfig,
) -> i32 {
    ffi_ret_i32(|| {
        let w = active_writer_mut(writer)?;
        let cfg = unsafe { ffi_filter_config_to_rust(filters) };
        w.set_filters(cfg);
        Ok(0)
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn oifs_shared_writer_write_all(
    writer: *mut OIFSSharedFileWriter,
    data: *const u8,
    len: usize,
) -> i32 {
    ffi_ret_i32(|| {
        let w = active_writer_mut(writer)?;
        let slice = unsafe { byte_slice(data, len) }.map_err(str::to_string)?;
        w.write_all(slice).map_err(|e| e.to_string())?;
        Ok(0)
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn oifs_shared_writer_write_at(
    writer: *mut OIFSSharedFileWriter,
    offset: u64,
    data: *const u8,
    len: usize,
) -> i32 {
    ffi_ret_i32(|| {
        let w = active_writer_mut(writer)?;
        let slice = unsafe { byte_slice(data, len) }.map_err(str::to_string)?;
        w.write_at(offset, slice).map_err(|e| e.to_string())?;
        Ok(0)
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn oifs_shared_writer_read_at(
    writer: *const OIFSSharedFileWriter,
    offset: u64,
    out_buf: *mut u8,
    len: usize,
) -> i64 {
    ffi_ret_i64(|| {
        let w = active_writer(writer)?;
        if len == 0 {
            return Ok(0);
        }
        let buf = unsafe { byte_slice_mut(out_buf, len) }.map_err(str::to_string)?;
        let n = w.read_at(offset, buf).map_err(|e| e.to_string())?;
        i64::try_from(n).map_err(|_| "Read length exceeds i64".to_string())
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn oifs_shared_writer_truncate(
    writer: *mut OIFSSharedFileWriter,
    new_size: u64,
) -> i32 {
    ffi_ret_i32(|| {
        let w = active_writer_mut(writer)?;
        w.truncate(new_size).map_err(|e| e.to_string())?;
        Ok(0)
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn oifs_shared_writer_commit(
    writer: *mut OIFSSharedFileWriter,
    out_generation: *mut u64,
) -> i32 {
    ffi_ret_i32(|| {
        if writer.is_null() {
            return Err("Null OIFSSharedFileWriter handle".to_string());
        }
        let inner = unsafe { &mut *writer }
            .writer
            .take()
            .ok_or_else(|| "SharedFileWriter already committed".to_string())?;
        let new_gen = inner.commit().map_err(|e| e.to_string())?;
        if !out_generation.is_null() {
            unsafe { *out_generation = new_gen };
        }
        Ok(0)
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn oifs_shared_writer_commit_if_generation(
    writer: *mut OIFSSharedFileWriter,
    expected_generation: u64,
    out_generation: *mut u64,
) -> i32 {
    ffi_ret_i32(|| {
        if writer.is_null() {
            return Err("Null OIFSSharedFileWriter handle".to_string());
        }
        let inner = unsafe { &mut *writer }
            .writer
            .take()
            .ok_or_else(|| "SharedFileWriter already committed".to_string())?;
        let new_gen = inner
            .commit_if_generation(expected_generation)
            .map_err(|e| e.to_string())?;
        if !out_generation.is_null() {
            unsafe { *out_generation = new_gen };
        }
        Ok(0)
    })
}

// -----------------------------------------------------------------------------
// SharedImagePool
// -----------------------------------------------------------------------------

#[unsafe(no_mangle)]
pub extern "C" fn oifs_shared_pool_new(
    max_open_volumes: usize,
    default_opts: *const OIFSSharedDiskOptions,
) -> *mut OIFSSharedImagePool {
    ffi_ret_ptr(|| {
        let rust_opts = ffi_shared_options_to_rust(default_opts)?;
        let cfg = SharedPoolConfig {
            max_open_volumes: if max_open_volumes == 0 {
                128
            } else {
                max_open_volumes
            },
            default_options: rust_opts,
        };
        Ok(OIFSSharedImagePool {
            pool: SharedImagePool::new(cfg),
        })
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn oifs_shared_pool_free(pool: *mut OIFSSharedImagePool) {
    if !pool.is_null() {
        let _ = catch_unwind(AssertUnwindSafe(|| {
            drop(unsafe { Box::from_raw(pool) });
        }));
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn oifs_shared_pool_get_or_open(
    pool: *const OIFSSharedImagePool,
    path: *const c_char,
    password: *const c_char,
    read_only: u8,
) -> *mut OIFSSharedVolume {
    ffi_ret_ptr(|| {
        if pool.is_null() {
            return Err("Null OIFSSharedImagePool handle".to_string());
        }
        let p = unsafe { cstr_to_str(path) }.map_err(str::to_string)?;
        let pwd = unsafe { optional_password(password) }.map_err(str::to_string)?;
        let pool_ref = &unsafe { &*pool }.pool;
        let vol = match (read_only != 0, pwd) {
            (false, None) => pool_ref.get_or_open(p),
            (false, Some(secret)) => pool_ref.get_or_open_with_password(p, secret),
            (true, None) => pool_ref.get_or_open_read_only(p),
            (true, Some(secret)) => pool_ref.get_or_open_read_only_with_password(p, secret),
        }
        .map_err(|e| e.to_string())?;
        Ok(OIFSSharedVolume { vol })
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn oifs_shared_pool_evict_idle(
    pool: *const OIFSSharedImagePool,
    out_evicted: *mut usize,
) -> i32 {
    ffi_ret_i32(|| {
        if pool.is_null() {
            return Err("Null OIFSSharedImagePool handle".to_string());
        }
        let evicted = unsafe { &*pool }.pool.evict_idle();
        if !out_evicted.is_null() {
            unsafe { *out_evicted = evicted };
        }
        Ok(0)
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn oifs_shared_pool_remove(
    pool: *const OIFSSharedImagePool,
    path: *const c_char,
    read_only: u8,
) -> i32 {
    ffi_ret_i32(|| {
        if pool.is_null() {
            return Err("Null OIFSSharedImagePool handle".to_string());
        }
        let p = unsafe { cstr_to_str(path) }.map_err(str::to_string)?;
        Ok(i32::from(
            unsafe { &*pool }.pool.remove(p, read_only != 0),
        ))
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn oifs_shared_pool_stats(
    pool: *const OIFSSharedImagePool,
    out_stats: *mut OIFSSharedPoolStats,
) -> i32 {
    ffi_ret_i32(|| {
        if pool.is_null() || out_stats.is_null() {
            return Err("Null argument provided".to_string());
        }
        let s = unsafe { &*pool }.pool.stats();
        unsafe {
            *out_stats = OIFSSharedPoolStats {
                open_volumes: s.open_volumes,
                max_open_volumes: s.max_open_volumes,
                hits: s.hits,
                misses: s.misses,
                evictions: s.evictions,
                eviction_skipped_busy: s.eviction_skipped_busy,
            };
        }
        Ok(0)
    })
}
