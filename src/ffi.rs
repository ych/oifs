#![allow(clippy::not_unsafe_ptr_arg_deref)]

use crate::disk::DiskManager;
use crate::inode::FileType;
use crate::io_engine::IoBackend;
use std::ffi::{CStr, CString};
use std::os::raw::{c_char, c_void};
use std::ptr;

static FFI_ACTIVE_ERROR_THREADS: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(0);

struct FfiThreadErrorSlot {
    msg: Option<String>,
}

impl Drop for FfiThreadErrorSlot {
    fn drop(&mut self) {
        if self.msg.take().is_some() {
            FFI_ACTIVE_ERROR_THREADS.fetch_sub(1, std::sync::atomic::Ordering::AcqRel);
        }
    }
}

thread_local! {
    static FFI_LAST_ERROR: std::cell::RefCell<FfiThreadErrorSlot> =
        const { std::cell::RefCell::new(FfiThreadErrorSlot { msg: None }) };
}

// Opaque handle for C
pub struct OIFSHandle {
    pub dm: DiskManager,
    pub fuse_state: std::sync::OnceLock<crate::fuse::OifsFuseState>,
}

#[inline]
fn set_thread_last_error(err: Option<String>) {
    match err {
        None => {
            // Lock-free and TLV-free fast path when no thread in the process currently
            // holds a recorded FFI error (the common case on hot FFI reads).
            if FFI_ACTIVE_ERROR_THREADS.load(std::sync::atomic::Ordering::Acquire) == 0 {
                return;
            }
            OIFSHandle::clear_last_error_slow();
        }
        Some(msg) => OIFSHandle::set_last_error_some(msg),
    }
}

impl OIFSHandle {
    pub fn new(dm: DiskManager) -> Self {
        Self {
            dm,
            fuse_state: std::sync::OnceLock::new(),
        }
    }

    pub fn fuse_state(&self) -> &crate::fuse::OifsFuseState {
        self.fuse_state.get_or_init(|| {
            let opts = crate::fuse::FuseMountOptions {
                read_only: self.dm.is_read_only(),
                ..crate::fuse::FuseMountOptions::default()
            };
            crate::fuse::OifsFuseState::new(opts)
        })
    }

    #[inline]
    pub fn set_last_error(&self, err: Option<String>) {
        set_thread_last_error(err);
    }

    #[cold]
    #[inline(never)]
    fn clear_last_error_slow() {
        let _ = FFI_LAST_ERROR.try_with(|cell| {
            if let Ok(mut slot) = cell.try_borrow_mut()
                && slot.msg.take().is_some()
            {
                FFI_ACTIVE_ERROR_THREADS.fetch_sub(1, std::sync::atomic::Ordering::AcqRel);
            }
        });
    }

    #[cold]
    #[inline(never)]
    fn set_last_error_some(msg: String) {
        let _ = FFI_LAST_ERROR.try_with(|cell| {
            if let Ok(mut slot) = cell.try_borrow_mut()
                && slot.msg.replace(msg).is_none()
            {
                FFI_ACTIVE_ERROR_THREADS.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
            }
        });
    }

    pub fn get_last_error(&self) -> Option<String> {
        get_thread_last_error()
    }
}

fn get_thread_last_error() -> Option<String> {
    if FFI_ACTIVE_ERROR_THREADS.load(std::sync::atomic::Ordering::Acquire) == 0 {
        return None;
    }
    FFI_LAST_ERROR
        .try_with(|cell| cell.try_borrow().ok().and_then(|slot| slot.msg.clone()))
        .ok()
        .flatten()
}

/// Converts a C string pointer into a `&str`.
///
/// The dereference happens at the call site, which is always inside a
/// `catch_unwind` closure, so a fault while converting the string cannot
/// unwind across the `extern "C"` boundary.
unsafe fn cstr_to_str<'a>(ptr: *const c_char) -> Result<&'a str, &'static str> {
    if ptr.is_null() {
        return Err("Null argument provided");
    }
    unsafe { CStr::from_ptr(ptr) }
        .to_str()
        .map_err(|_| "Invalid UTF-8 filename")
}

#[inline]
fn ffi_slice_bytes_valid(len: usize, elem_size: usize) -> bool {
    len.checked_mul(elem_size)
        .is_some_and(|bytes| bytes <= isize::MAX as usize)
}

#[inline]
fn ffi_try_vec_with_capacity<T>(cap: usize) -> Result<Vec<T>, &'static str> {
    let mut v = Vec::new();
    v.try_reserve_exact(cap)
        .map_err(|_| "Out of memory allocating FFI buffer")?;
    Ok(v)
}

#[inline]
fn ffi_try_copy_slice(src: &[u8]) -> Result<Vec<u8>, &'static str> {
    let mut v = Vec::new();
    v.try_reserve_exact(src.len())
        .map_err(|_| "Out of memory copying FFI payload")?;
    v.extend_from_slice(src);
    Ok(v)
}

#[inline]
unsafe fn ffi_slice<'a>(buf: *const u8, len: u64) -> Result<&'a [u8], &'static str> {
    let Ok(len_usize) = usize::try_from(len) else {
        return Err("Buffer size overflows usize");
    };
    if len_usize == 0 {
        return Ok(&[][..]);
    }
    if buf.is_null() {
        return Err("Null buffer provided with a non-zero size");
    }
    if !ffi_slice_bytes_valid(len_usize, 1) {
        return Err("Buffer size exceeds isize::MAX");
    }
    Ok(unsafe { std::slice::from_raw_parts(buf, len_usize) })
}

#[inline]
unsafe fn ffi_slice_mut<'a>(buf: *mut u8, len: u64) -> Result<&'a mut [u8], &'static str> {
    let Ok(len_usize) = usize::try_from(len) else {
        return Err("Buffer size overflows usize");
    };
    if len_usize == 0 {
        return Ok(&mut [][..]);
    }
    if buf.is_null() {
        return Err("Null buffer provided with a non-zero size");
    }
    if !ffi_slice_bytes_valid(len_usize, 1) {
        return Err("Buffer size exceeds isize::MAX");
    }
    Ok(unsafe { std::slice::from_raw_parts_mut(buf, len_usize) })
}

trait FfiStatus {
    fn err_val() -> Self;
}

impl FfiStatus for i32 {
    #[inline]
    fn err_val() -> Self {
        -1
    }
}

impl FfiStatus for i64 {
    #[inline]
    fn err_val() -> Self {
        -1
    }
}

impl<T> FfiStatus for *mut T {
    #[inline]
    fn err_val() -> Self {
        ptr::null_mut()
    }
}

unsafe fn ffi_with_handle<R: FfiStatus>(
    handle: *const OIFSHandle,
    set_null_err: bool,
    panic_msg: &str,
    f: impl FnOnce(&OIFSHandle) -> Result<R, String>,
) -> R {
    if handle.is_null() {
        if set_null_err {
            set_thread_last_error(Some("Null handle provided".to_string()));
        }
        return R::err_val();
    }
    let handle_ref = unsafe { &*handle };
    let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| f(handle_ref)));
    match res {
        Ok(Ok(val)) => {
            handle_ref.set_last_error(None);
            val
        }
        Ok(Err(msg)) => {
            handle_ref.set_last_error(Some(msg));
            R::err_val()
        }
        Err(_) => {
            handle_ref.set_last_error(Some(panic_msg.to_string()));
            R::err_val()
        }
    }
}

unsafe fn ffi_parent_op(
    handle: *mut OIFSHandle,
    path: *const c_char,
    panic_msg: &str,
    op: impl FnOnce(&DiskManager, u64, &str) -> Result<(), crate::disk::DiskManagerError>,
) -> i32 {
    unsafe {
        ffi_with_handle(handle, false, panic_msg, |h| {
            let path_str = cstr_to_str(path).map_err(str::to_owned)?;
            if h.dm.is_read_only() {
                return Err(crate::disk::DiskManagerError::ReadOnly.to_string());
            }
            let (parent_id, name) = h.dm.resolve_parent(path_str).map_err(|e| e.to_string())?;
            op(&h.dm, parent_id, &name).map_err(|e| e.to_string())?;
            Ok(0)
        })
    }
}

unsafe fn optional_cstr<'a>(ptr: *const c_char, empty_as_none: bool) -> Result<Option<&'a str>, ()> {
    if ptr.is_null() {
        return Ok(None);
    }
    match unsafe { CStr::from_ptr(ptr) }.to_str() {
        Ok("") if empty_as_none => Ok(None),
        Ok(s) => Ok(Some(s)),
        Err(_) => Err(()),
    }
}

#[inline]
const fn storage_mode_from_u8(storage_mode: u8) -> crate::storage::StorageMode {
    if storage_mode == OIFS_STORAGE_MODE_FILE_IO {
        crate::storage::StorageMode::FileIo
    } else {
        crate::storage::StorageMode::Mmap
    }
}

fn ffi_open_with_path<E: std::fmt::Display>(
    path: *const c_char,
    f: impl FnOnce(&str) -> Result<DiskManager, E>,
) -> *mut OIFSHandle {
    let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        if path.is_null() {
            set_thread_last_error(Some("Null path provided".to_string()));
            return ptr::null_mut();
        }
        let Ok(path_str) = (unsafe { CStr::from_ptr(path) }).to_str() else {
            set_thread_last_error(Some("Invalid UTF-8 path".to_string()));
            return ptr::null_mut();
        };
        match f(path_str) {
            Ok(dm) => {
                set_thread_last_error(None);
                Box::into_raw(Box::new(OIFSHandle::new(dm)))
            }
            Err(e) => {
                set_thread_last_error(Some(e.to_string()));
                ptr::null_mut()
            }
        }
    }));
    res.unwrap_or_else(|_| {
        set_thread_last_error(Some("Panic occurred while opening OIFS image".to_string()));
        ptr::null_mut()
    })
}

fn list_dir_to_cb(
    dm: &DiskManager,
    dir_inode_id: u64,
    cb_fn: ListCallback,
    user_data: *mut c_void,
) -> Result<(), String> {
    let entries = dm.list_dir(dir_inode_id).map_err(|e| e.to_string())?;
    for entry in entries {
        if let Ok(inode) = dm.read_inode(entry.inode) {
            let c_name = CString::new(entry.name).unwrap_or_default();
            cb_fn(
                c_name.as_ptr(),
                inode.logical_size(),
                inode.modified_at,
                user_data,
            );
        }
    }
    Ok(())
}

unsafe fn write_cstr_error(err_str: &str, buf: *mut c_char, buf_size: u32) -> i32 {
    let sanitized = err_str.replace('\0', " ");
    let Ok(c_err) = CString::new(sanitized) else {
        return -1;
    };
    let bytes = c_err.as_bytes_with_nul();
    let to_copy = bytes.len().min(buf_size as usize);
    unsafe {
        std::ptr::copy_nonoverlapping(bytes.as_ptr() as *const c_char, buf, to_copy);
        if to_copy > 0 {
            std::ptr::write(buf.add(to_copy - 1), 0);
        }
    }
    0
}

#[unsafe(no_mangle)]
pub extern "C" fn oifs_open(path: *const c_char, size: u64) -> *mut OIFSHandle {
    ffi_open_with_path(path, |path_str| DiskManager::open(path_str, size))
}

#[unsafe(no_mangle)]
pub extern "C" fn oifs_open_with_password(
    path: *const c_char,
    size: u64,
    password: *const c_char,
) -> *mut OIFSHandle {
    ffi_open_with_path(path, |path_str| {
        let pwd_str = unsafe { optional_cstr(password, false) }.map_err(|()| {
            crate::disk::DiskManagerError::Io(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "Invalid UTF-8 password",
            ))
        })?;
        if matches!(pwd_str, Some("")) {
            return Err(crate::disk::DiskManagerError::Io(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "Password cannot be empty (pass NULL for unencrypted)",
            )));
        }
        DiskManager::open_with_password(path_str, size, pwd_str)
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn oifs_get_or_open(path: *const c_char, size: u64) -> *mut OIFSHandle {
    ffi_open_with_path(path, |path_str| {
        match crate::session::OifsSession::get_or_open(path_str, size) {
            Ok(crate::session::OifsSession::Direct { dm, .. }) => Ok((*dm).clone()),
            Ok(crate::session::OifsSession::Remote { .. }) => {
                Err("Image is locked by another Master process; remote proxy handles cannot be used directly via FFI".to_string())
            }
            Err(e) => Err(e.to_string()),
        }
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn oifs_get_or_open_with_password(
    path: *const c_char,
    size: u64,
    password: *const c_char,
) -> *mut OIFSHandle {
    ffi_open_with_path(path, |path_str| {
        let pwd_str = unsafe { optional_cstr(password, false) }
            .map_err(|_| "Invalid UTF-8 password".to_string())?;
        if matches!(pwd_str, Some("")) {
            return Err("Password cannot be empty (pass NULL for unencrypted)".to_string());
        }
        let session_res =
            crate::session::OifsSession::get_or_open_with_password(path_str, size, pwd_str);
        match session_res {
            Ok(crate::session::OifsSession::Direct { dm, .. }) => Ok((*dm).clone()),
            Ok(crate::session::OifsSession::Remote { .. }) => {
                Err("Image is locked by another Master process; remote proxy handles cannot be used directly via FFI".to_string())
            }
            Err(e) => Err(e.to_string()),
        }
    })
}

/// Removes `path` from the process-wide session registry if present, allowing the
/// underlying file lock and `mmap` to be released once all handles are closed.
///
/// Returns `1` if an entry was removed, `0` if not present, or `-1` on invalid input.
#[unsafe(no_mangle)]
pub extern "C" fn oifs_session_unregister(path: *const c_char) -> i32 {
    let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        if path.is_null() {
            set_thread_last_error(Some("Null path provided".to_string()));
            return -1;
        }
        let Ok(path_str) = (unsafe { CStr::from_ptr(path) }).to_str() else {
            set_thread_last_error(Some("Invalid UTF-8 path".to_string()));
            return -1;
        };
        set_thread_last_error(None);
        i32::from(crate::session::OifsSession::unregister_from_registry(path_str).is_some())
    }));
    res.unwrap_or_else(|_| {
        set_thread_last_error(Some(
            "Panic occurred while unregistering OIFS session".to_string(),
        ));
        -1
    })
}

/// Clears all entries from the process-wide session registry so closed handles release
/// their file locks and memory mappings immediately.
#[unsafe(no_mangle)]
pub extern "C" fn oifs_session_clear_registry() {
    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        crate::session::OifsSession::clear_registry();
    }));
}

#[unsafe(no_mangle)]
pub extern "C" fn oifs_close(handle: *mut OIFSHandle) {
    unsafe { ffi_free_box(handle) }
}

/// Frees a `Box`-allocated FFI object behind a panic boundary (null is a no-op).
///
/// # Safety
/// `ptr` must be null or a pointer previously produced by `Box::into_raw` for `T`.
#[inline]
unsafe fn ffi_free_box<T>(ptr: *mut T) {
    if !ptr.is_null() {
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| unsafe {
            let _ = Box::from_raw(ptr);
        }));
    }
}

// Callback: void (*cb)(const char* name, uint64_t size, uint64_t mtime, void* user_data)
pub type ListCallback = extern "C" fn(*const c_char, u64, u64, *mut c_void);

#[unsafe(no_mangle)]
pub extern "C" fn oifs_ls(
    handle: *mut OIFSHandle,
    cb: Option<ListCallback>,
    user_data: *mut c_void,
) -> i32 {
    unsafe {
        ffi_with_handle(
            handle,
            false,
            "Panic occurred during directory listing",
            |h| {
                let cb_fn = cb.ok_or_else(|| "Null callback provided".to_string())?;
                let root_inode_id = h.dm.superblock().root_inode;
                let root_inode = h.dm.read_inode(root_inode_id).map_err(|e| e.to_string())?;
                if root_inode.mode != FileType::Directory {
                    return Ok(0);
                }
                list_dir_to_cb(&h.dm, root_inode_id, cb_fn, user_data)?;
                Ok(0)
            },
        )
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn oifs_create_file(handle: *mut OIFSHandle, path: *const c_char) -> i32 {
    unsafe {
        ffi_parent_op(
            handle,
            path,
            "Panic occurred during file creation",
            |dm, parent_id, name| dm.create_file(parent_id, name).map(|_| ()),
        )
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn oifs_create_or_open_file(handle: *mut OIFSHandle, path: *const c_char) -> i32 {
    unsafe {
        ffi_parent_op(
            handle,
            path,
            "Panic occurred during file create_or_open",
            |dm, parent_id, name| dm.create_or_open_file(parent_id, name).map(|_| ()),
        )
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn oifs_delete_file(handle: *mut OIFSHandle, path: *const c_char) -> i32 {
    unsafe {
        ffi_parent_op(
            handle,
            path,
            "Panic occurred during file deletion",
            |dm, parent_id, name| dm.delete_file(parent_id, name),
        )
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn oifs_read_at(
    handle: *mut OIFSHandle,
    filename: *const c_char,
    offset: u64,
    buf: *mut u8,
    buf_size: u64,
) -> i64 {
    let handle_ref = unsafe {
        if handle.is_null() {
            return -1;
        }
        &(*handle)
    };

    if filename.is_null() {
        handle_ref.set_last_error(Some("Null argument provided".to_string()));
        return -1;
    }

    if buf.is_null() {
        if buf_size == 0 {
            return 0;
        }
        handle_ref.set_last_error(Some("Null argument provided".to_string()));
        return -1;
    }

    let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let filename_str = match unsafe { cstr_to_str(filename) } {
            Ok(s) => s,
            Err(msg) => {
                handle_ref.set_last_error(Some(msg.to_string()));
                return -1;
            }
        };

        let dm = &handle_ref.dm;
        match (|| -> Result<i64, Box<dyn std::error::Error>> {
            let inode_id = dm.resolve_path(filename_str)?;
            let out_slice =
                unsafe { ffi_slice_mut(buf, buf_size) }.map_err(std::io::Error::other)?;
            let bytes_read = dm.read_at(inode_id, offset, out_slice)?;
            Ok(bytes_read as i64)
        })() {
            Ok(bytes) => {
                handle_ref.set_last_error(None);
                bytes
            }
            Err(e) => {
                handle_ref.set_last_error(Some(e.to_string()));
                -1
            }
        }
    }));

    match res {
        Ok(val) => val,
        Err(_) => {
            handle_ref.set_last_error(Some("Panic occurred during read_at".to_string()));
            -1
        }
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn oifs_read_file(
    handle: *mut OIFSHandle,
    filename: *const c_char,
    buf: *mut u8,
    buf_size: u64,
) -> i64 {
    oifs_read_at(handle, filename, 0, buf, buf_size)
}

#[unsafe(no_mangle)]
pub extern "C" fn oifs_write_file(
    handle: *mut OIFSHandle,
    filename: *const c_char,
    buf: *const u8,
    buf_size: u64,
) -> i32 {
    oifs_write_file_with_policy(handle, filename, 0, buf, buf_size, OIFS_WRITE_POLICY_DEFAULT, 0)
}

pub const OIFS_WRITE_POLICY_DEFAULT: u32 = 0x00;
pub const OIFS_WRITE_POLICY_RAW: u32 = 0x01;
pub const OIFS_WRITE_POLICY_STREAM: u32 = 0x02;
pub const OIFS_WRITE_POLICY_SEEKABLE_64K: u32 = 0x08;

#[unsafe(no_mangle)]
pub extern "C" fn oifs_write_file_with_policy(
    handle: *mut OIFSHandle,
    filename: *const c_char,
    offset: u64,
    buf: *const u8,
    buf_size: u64,
    policy_flags: u32,
    zstd_level: i32,
) -> i32 {
    oifs_write_file_with_filters(
        handle,
        filename,
        offset,
        buf,
        buf_size,
        policy_flags,
        zstd_level,
        ptr::null(),
    )
}

#[unsafe(no_mangle)]
pub extern "C" fn oifs_mkdir(handle: *mut OIFSHandle, path: *const c_char) -> i32 {
    unsafe {
        ffi_parent_op(handle, path, "Panic occurred during mkdir", |dm, parent_id, name| {
            dm.create_directory(parent_id, name).map(|_| ())
        })
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn oifs_last_error(handle: *mut OIFSHandle, buf: *mut c_char, buf_size: u32) -> i32 {
    if buf.is_null() || buf_size == 0 {
        return -1;
    }
    let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let err_opt = if handle.is_null() {
            get_thread_last_error()
        } else {
            unsafe { &(*handle) }.get_last_error()
        };
        let err_str = err_opt.as_deref().unwrap_or("No error");
        unsafe { write_cstr_error(err_str, buf, buf_size) }
    }));
    res.unwrap_or(-1)
}

#[unsafe(no_mangle)]
pub extern "C" fn oifs_set_io_backend(handle: *mut OIFSHandle, backend: u8) -> i32 {
    let handle_ref = unsafe {
        if handle.is_null() {
            return -1;
        }
        &(*handle)
    };
    let b = IoBackend::from_u8(backend);
    // Never let a panic unwind across the `extern "C"` boundary.
    let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let effective = handle_ref.dm.set_io_backend(b);
        effective as i32
    }));
    match res {
        Ok(val) => val,
        Err(_) => {
            handle_ref.set_last_error(Some("Panic occurred during set_io_backend".to_string()));
            -1
        }
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn oifs_get_io_backend(handle: *mut OIFSHandle) -> i32 {
    let handle_ref = unsafe {
        if handle.is_null() {
            return -1;
        }
        &(*handle)
    };
    // Never let a panic unwind across the `extern "C"` boundary.
    let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        handle_ref.dm.io_backend() as i32
    }));
    match res {
        Ok(val) => val,
        Err(_) => {
            handle_ref.set_last_error(Some("Panic occurred during get_io_backend".to_string()));
            -1
        }
    }
}

const fn parse_u32(s: &str) -> u32 {
    let bytes = s.as_bytes();
    let mut val = 0u32;
    let mut i = 0;
    while i < bytes.len() {
        val = val * 10 + (bytes[i] - b'0') as u32;
        i += 1;
    }
    val
}

pub const OIFS_VERSION_MAJOR: u32 = parse_u32(env!("CARGO_PKG_VERSION_MAJOR"));
pub const OIFS_VERSION_MINOR: u32 = parse_u32(env!("CARGO_PKG_VERSION_MINOR"));
pub const OIFS_VERSION_PATCH: u32 = parse_u32(env!("CARGO_PKG_VERSION_PATCH"));
pub const OIFS_VERSION_STRING: &str = concat!(env!("CARGO_PKG_VERSION"), "\0");

#[inline]
pub const fn make_version_code(major: u32, minor: u32, patch: u32) -> u64 {
    ((major as u64) << 32) | ((minor as u64) << 16) | (patch as u64)
}

pub const OIFS_VERSION_CODE: u64 =
    make_version_code(OIFS_VERSION_MAJOR, OIFS_VERSION_MINOR, OIFS_VERSION_PATCH);

/// Returns the major version number of the loaded OIFS dynamic library.
#[unsafe(no_mangle)]
pub extern "C" fn oifs_version_major() -> u32 {
    OIFS_VERSION_MAJOR
}

/// Returns the minor version number of the loaded OIFS dynamic library.
#[unsafe(no_mangle)]
pub extern "C" fn oifs_version_minor() -> u32 {
    OIFS_VERSION_MINOR
}

/// Returns the patch version number of the loaded OIFS dynamic library.
#[unsafe(no_mangle)]
pub extern "C" fn oifs_version_patch() -> u32 {
    OIFS_VERSION_PATCH
}

/// Returns the monotonic 64-bit encoded version code: (major << 32) | (minor << 16) | patch.
#[unsafe(no_mangle)]
pub extern "C" fn oifs_version_code() -> u64 {
    OIFS_VERSION_CODE
}

/// Returns a null-terminated static C string of the library version (e.g., "0.1.0").
#[unsafe(no_mangle)]
pub extern "C" fn oifs_version_string() -> *const c_char {
    OIFS_VERSION_STRING.as_ptr() as *const c_char
}

pub const OIFS_VERSION_COMPAT_OK: i32 = 0;
pub const OIFS_VERSION_COMPAT_WARN: i32 = 1;
pub const OIFS_VERSION_COMPAT_ERR: i32 = -1;

/// Checks whether the loaded dynamic library is compatible with the requested version.
///
/// Policy:
/// - Returns 0 (`OIFS_VERSION_COMPAT_OK`): Expected version match (exact match, all good).
/// - Returns 1 (`OIFS_VERSION_COMPAT_WARN`): Newer library version (warning, allowed to proceed).
/// - Returns -1 (`OIFS_VERSION_COMPAT_ERR`): Older library version (error out, blocked).
#[unsafe(no_mangle)]
pub extern "C" fn oifs_check_version(req_major: u32, req_minor: u32, req_patch: u32) -> i32 {
    // Panic-free by construction (pure integer arithmetic), so no `catch_unwind`
    // is required here; this keeps the Kani proof harness below modelable.
    let req_code = make_version_code(req_major, req_minor, req_patch);
    if OIFS_VERSION_CODE == req_code {
        OIFS_VERSION_COMPAT_OK
    } else if OIFS_VERSION_CODE > req_code {
        OIFS_VERSION_COMPAT_WARN
    } else {
        OIFS_VERSION_COMPAT_ERR
    }
}

/// Retrieves the absolute filesystem path from which this dynamic library was loaded.
/// Writes up to `buf_size` bytes into `buf` (including null terminator).
/// Returns 0 on success, or -1 on failure/truncation.
#[unsafe(no_mangle)]
pub extern "C" fn oifs_loaded_path(buf: *mut c_char, buf_size: usize) -> i32 {
    if buf.is_null() || buf_size == 0 {
        return -1;
    }
    // Never let a panic unwind across the `extern "C"` boundary.
    let res = std::panic::catch_unwind(|| unsafe {
        let mut info: libc::Dl_info = std::mem::zeroed();
        let ret = libc::dladdr(oifs_version_code as *const c_void, &mut info);
        if ret == 0 || info.dli_fname.is_null() {
            return -1;
        }
        let c_fname = CStr::from_ptr(info.dli_fname);
        let bytes = c_fname.to_bytes_with_nul();
        if bytes.len() > buf_size {
            return -1;
        }
        std::ptr::copy_nonoverlapping(bytes.as_ptr() as *const c_char, buf, bytes.len());
        0
    });
    res.unwrap_or(-1)
}

#[unsafe(no_mangle)]
pub extern "C" fn oifs_truncate_file(
    handle: *mut OIFSHandle,
    filename: *const c_char,
    new_size: u64,
) -> i32 {
    unsafe {
        ffi_parent_op(
            handle,
            filename,
            "Panic occurred during truncate_file",
            |dm, parent_id, name| {
                let inode_id = dm.lookup(parent_id, name)?;
                dm.truncate(inode_id, new_size)
            },
        )
    }
}

#[inline]
fn policy_to_compression_mode(policy_flags: u32, zstd_level: i32) -> crate::disk::CompressionMode {
    if policy_flags & OIFS_WRITE_POLICY_SEEKABLE_64K != 0 {
        crate::disk::CompressionMode::Seekable {
            chunk_size: crate::inode::CHUNK_SIZE_64K as u32,
            level: zstd_level,
        }
    } else if policy_flags & OIFS_WRITE_POLICY_RAW != 0 {
        crate::disk::CompressionMode::Never
    } else if policy_flags & OIFS_WRITE_POLICY_STREAM != 0 {
        crate::disk::CompressionMode::Stream { level: zstd_level }
    } else {
        crate::disk::CompressionMode::Auto
    }
}

pub const OIFS_STORAGE_MODE_MMAP: u8 = 0;
pub const OIFS_STORAGE_MODE_FILE_IO: u8 = 1;

pub const OIFS_CIPHER_DEFAULT: u8 = 0;
pub const OIFS_CIPHER_XCHACHA20_POLY1305: u8 = crate::encryption::ENCRYPTION_SCHEME_CONTEXT_BOUND;
pub const OIFS_CIPHER_AES256_GCM: u8 = crate::encryption::ENCRYPTION_SCHEME_AES256_GCM_V3;

#[inline]
pub(crate) const fn ffi_cipher_to_rust(
    cipher: u8,
) -> Option<crate::encryption::EncryptionCipher> {
    match cipher {
        OIFS_CIPHER_DEFAULT | OIFS_CIPHER_AES256_GCM => {
            Some(crate::encryption::EncryptionCipher::Aes256Gcm)
        }
        OIFS_CIPHER_XCHACHA20_POLY1305 => {
            Some(crate::encryption::EncryptionCipher::XChaCha20Poly1305)
        }
        _ => None,
    }
}

/// Opens or creates an OIFS image with explicit storage mode (`0 = Mmap`, `1 = FileIo`)
/// and optional metadata WAL journaling (`journaled != 0`).
#[unsafe(no_mangle)]
pub extern "C" fn oifs_open_with_options(
    path: *const c_char,
    size: u64,
    password: *const c_char,
    storage_mode: u8,
    journaled: u8,
) -> *mut OIFSHandle {
    oifs_open_with_cipher(
        path,
        size,
        password,
        storage_mode,
        journaled,
        OIFS_CIPHER_DEFAULT,
    )
}

/// Opens or creates an OIFS image with explicit storage mode, WAL journaling flag,
/// and creation-time encryption cipher suite (`OIFS_CIPHER_*`).
#[unsafe(no_mangle)]
pub extern "C" fn oifs_open_with_cipher(
    path: *const c_char,
    size: u64,
    password: *const c_char,
    storage_mode: u8,
    journaled: u8,
    cipher: u8,
) -> *mut OIFSHandle {
    ffi_open_with_path(path, |path_str| {
        let pwd_str = unsafe { optional_cstr(password, true) }
            .map_err(|_| "Invalid UTF-8 or empty password".to_string())?;
        let cipher_suite = ffi_cipher_to_rust(cipher)
            .ok_or_else(|| "Unsupported encryption cipher id".to_string())?;
        DiskManager::open_with_options_and_cipher(
            path_str,
            size,
            pwd_str,
            journaled != 0,
            storage_mode_from_u8(storage_mode),
            cipher_suite,
        )
        .map_err(|e| e.to_string())
    })
}

/// Returns the on-disk encryption scheme version (`0` unencrypted, `1`/`2` XChaCha20-Poly1305,
/// `3` C2SP XAES-256-GCM + AES-256-GCM-SIV), or `-1` if `handle` is NULL.
#[unsafe(no_mangle)]
pub extern "C" fn oifs_encryption_cipher(handle: *const OIFSHandle) -> i32 {
    if handle.is_null() {
        return -1;
    }
    let handle_ref = unsafe { &(*handle) };
    let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let sb = handle_ref.dm.superblock();
        if sb.encrypted {
            sb.encryption_version as i32
        } else {
            0
        }
    }));
    res.unwrap_or(-1)
}

/// Opens an existing OIFS image in read-only mode (`0 = Mmap`, `1 = FileIo`).
///
/// Acquires a shared OS read lock (`F_RDLCK`), never opens the backing file for writing,
/// and supports multiple concurrent read-only readers on `0444` images.
#[unsafe(no_mangle)]
pub extern "C" fn oifs_open_read_only(
    path: *const c_char,
    password: *const c_char,
    storage_mode: u8,
) -> *mut OIFSHandle {
    ffi_open_with_path(path, |path_str| {
        let pwd_str = unsafe { optional_cstr(password, true) }
            .map_err(|_| "Invalid UTF-8 or empty password".to_string())?;
        DiskManager::open_read_only_with_storage_mode(
            path_str,
            pwd_str,
            storage_mode_from_u8(storage_mode),
        )
        .map_err(|e| e.to_string())
    })
}

/// Returns `1` if `handle` is mounted read-only, `0` if read-write, or `-1` if `handle` is null.
#[unsafe(no_mangle)]
pub extern "C" fn oifs_is_read_only(handle: *const OIFSHandle) -> i32 {
    if handle.is_null() {
        return -1;
    }
    let handle_ref = unsafe { &(*handle) };
    let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        i32::from(handle_ref.dm.is_read_only())
    }));
    res.unwrap_or(-1)
}

#[unsafe(no_mangle)]
pub extern "C" fn oifs_set_file_io_cache_bytes(handle: *mut OIFSHandle, bytes: usize) -> i32 {
    if handle.is_null() {
        return -1;
    }
    let handle_ref = unsafe { &(*handle) };
    let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        handle_ref.dm.set_file_io_cache_bytes(bytes);
        0
    }));
    res.unwrap_or(-1)
}

#[unsafe(no_mangle)]
pub extern "C" fn oifs_flush(handle: *mut OIFSHandle) -> i32 {
    if handle.is_null() {
        return -1;
    }
    let handle_ref = unsafe { &(*handle) };
    let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        match handle_ref.dm.flush() {
            Ok(()) => {
                handle_ref.set_last_error(None);
                0
            }
            Err(e) => {
                handle_ref.set_last_error(Some(e.to_string()));
                -1
            }
        }
    }));
    res.unwrap_or(-1)
}

#[unsafe(no_mangle)]
pub extern "C" fn oifs_set_durability_mode(handle: *mut OIFSHandle, mode: u8) -> i32 {
    if handle.is_null() {
        return -1;
    }
    let handle_ref = unsafe { &(*handle) };
    let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let d = crate::disk::DurabilityMode::from_u8(mode);
        handle_ref.dm.set_durability_mode(d);
        0
    }));
    res.unwrap_or(-1)
}

/// Resolves a filesystem path to its `inode_id` (`>= 0` on success, `-1` on error).
#[unsafe(no_mangle)]
pub extern "C" fn oifs_resolve_path(handle: *mut OIFSHandle, path: *const c_char) -> i64 {
    if handle.is_null() {
        return -1;
    }
    let handle_ref = unsafe { &(*handle) };
    if path.is_null() {
        handle_ref.set_last_error(Some("Null path provided".to_string()));
        return -1;
    }
    let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let path_str = match unsafe { cstr_to_str(path) } {
            Ok(s) => s,
            Err(msg) => {
                handle_ref.set_last_error(Some(msg.to_string()));
                return -1;
            }
        };
        match handle_ref.dm.resolve_path(path_str) {
            Ok(id) => {
                handle_ref.set_last_error(None);
                id as i64
            }
            Err(e) => {
                handle_ref.set_last_error(Some(e.to_string()));
                -1
            }
        }
    }));
    res.unwrap_or(-1)
}

/// Atomically creates a new file and writes its initial payload in a single transaction.
/// Returns the new `inode_id` (`>= 0`) on success, or `-1` on error.
#[unsafe(no_mangle)]
pub extern "C" fn oifs_create_file_with_data(
    handle: *mut OIFSHandle,
    path: *const c_char,
    buf: *const u8,
    buf_size: u64,
    policy_flags: u32,
    zstd_level: i32,
) -> i64 {
    oifs_create_file_with_data_filtered(
        handle,
        path,
        buf,
        buf_size,
        policy_flags,
        zstd_level,
        ptr::null(),
    )
}

/// Performs a positional read by `inode_id` without path resolution overhead.
#[unsafe(no_mangle)]
pub extern "C" fn oifs_read_at_inode(
    handle: *mut OIFSHandle,
    inode_id: u64,
    offset: u64,
    buf: *mut u8,
    buf_size: u64,
) -> i64 {
    if handle.is_null() {
        return -1;
    }
    let handle_ref = unsafe { &(*handle) };
    if buf.is_null() {
        if buf_size == 0 {
            return 0;
        }
        handle_ref.set_last_error(Some("Null buffer provided".to_string()));
        return -1;
    }
    let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let out_slice = match unsafe { ffi_slice_mut(buf, buf_size) } {
            Ok(s) => s,
            Err(msg) => {
                handle_ref.set_last_error(Some(msg.to_string()));
                return -1;
            }
        };
        match handle_ref.dm.read_at(inode_id, offset, out_slice) {
            Ok(n) => {
                handle_ref.set_last_error(None);
                n as i64
            }
            Err(e) => {
                handle_ref.set_last_error(Some(e.to_string()));
                -1
            }
        }
    }));
    res.unwrap_or(-1)
}

/// Scatter-gather batch read item for [`oifs_read_at_batch`].
#[repr(C)]
pub struct OIFSReadBatchItem {
    pub inode_id: u64,
    pub offset: u64,
    pub buf: *mut u8,
    pub buf_size: u64,
    pub result: i64,
}

/// Executes a batch of positional reads under a single read lock and single I/O engine submission.
/// Populates `items[i].result` with the number of bytes read (`>= 0`) or `-1` on per-item error.
/// Returns `0` if all items succeeded, or `-1` if any item failed.
#[unsafe(no_mangle)]
pub extern "C" fn oifs_read_at_batch(
    handle: *mut OIFSHandle,
    items: *mut OIFSReadBatchItem,
    count: usize,
) -> i32 {
    if handle.is_null() {
        return -1;
    }
    let handle_ref = unsafe { &(*handle) };
    if count == 0 {
        return 0;
    }
    if items.is_null() {
        handle_ref.set_last_error(Some("Null batch items pointer".to_string()));
        return -1;
    }
    if !ffi_slice_bytes_valid(count, std::mem::size_of::<OIFSReadBatchItem>()) {
        handle_ref.set_last_error(Some("Batch item count overflows isize::MAX".to_string()));
        return -1;
    }
    let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let Some(range_slots) = count.checked_add(1) else {
            handle_ref.set_last_error(Some("Batch item count overflow".to_string()));
            return -1;
        };
        let Some(items_bytes) = count.checked_mul(std::mem::size_of::<OIFSReadBatchItem>()) else {
            handle_ref.set_last_error(Some("Batch item byte size overflow".to_string()));
            return -1;
        };
        let items_start = items as usize;
        let Some(items_end) = items_start.checked_add(items_bytes) else {
            handle_ref.set_last_error(Some("Batch item pointer address overflow".to_string()));
            return -1;
        };
        let mut ranges: Vec<(usize, usize)> = match ffi_try_vec_with_capacity(range_slots) {
            Ok(v) => v,
            Err(msg) => {
                handle_ref.set_last_error(Some(msg.to_string()));
                return -1;
            }
        };
        ranges.push((items_start, items_end));
        let mut reqs = match ffi_try_vec_with_capacity(count) {
            Ok(v) => v,
            Err(msg) => {
                handle_ref.set_last_error(Some(msg.to_string()));
                return -1;
            }
        };
        let slice = unsafe { std::slice::from_raw_parts_mut(items, count) };
        for item in slice.iter_mut() {
            if item.buf.is_null() && item.buf_size > 0 {
                item.result = -1;
                handle_ref.set_last_error(Some("Null buffer in batch item".to_string()));
                return -1;
            }
            let Ok(len) = usize::try_from(item.buf_size) else {
                item.result = -1;
                handle_ref.set_last_error(Some("Batch item size overflows usize".to_string()));
                return -1;
            };
            if len > isize::MAX as usize {
                item.result = -1;
                handle_ref.set_last_error(Some("Batch item size exceeds isize::MAX".to_string()));
                return -1;
            }
            if len > 0 {
                let start = item.buf as usize;
                let Some(end) = start.checked_add(len) else {
                    item.result = -1;
                    handle_ref.set_last_error(Some("Batch item address overflow".to_string()));
                    return -1;
                };
                ranges.push((start, end));
            }
        }
        // Creating multiple `&mut [u8]` slices to overlapping ranges is UB even across
        // distinct batch items; reject overlaps deterministically before building slices.
        if ranges.len() > 1 {
            ranges.sort_unstable_by_key(|&(s, _)| s);
            for w in ranges.windows(2) {
                if w[0].1 > w[1].0 {
                    for item in slice.iter_mut() {
                        item.result = -1;
                    }
                    handle_ref.set_last_error(Some(
                        "Overlapping output buffers in oifs_read_at_batch".to_string(),
                    ));
                    return -1;
                }
            }
        }
        for item in slice.iter_mut() {
            let buf_slice = match unsafe { ffi_slice_mut(item.buf, item.buf_size) } {
                Ok(s) => s,
                Err(msg) => {
                    item.result = -1;
                    handle_ref.set_last_error(Some(msg.to_string()));
                    return -1;
                }
            };
            reqs.push(crate::disk::ReadRequest {
                inode_id: item.inode_id,
                offset: item.offset,
                buf: buf_slice,
            });
        }
        let results = handle_ref.dm.read_at_batch(&mut reqs);
        let mut status = 0;
        for (item, r) in slice.iter_mut().zip(results) {
            match r {
                Ok(n) => item.result = n as i64,
                Err(e) => {
                    item.result = -1;
                    status = -1;
                    handle_ref.set_last_error(Some(e.to_string()));
                }
            }
        }
        status
    }));
    res.unwrap_or(-1)
}

// ---------------------------------------------------------------------------
// Shared ReadSession & Pinned FileHandle with Arc-protected FFI lifetime
// ---------------------------------------------------------------------------

struct FfiSharedSession {
    // Field drop order is top-to-bottom: `session` (holding RwLockReadGuard) is dropped
    // BEFORE `_dm` (owning the Arc<InnerLock>).
    session: crate::disk::ReadSession<'static>,
    _dm: Box<DiskManager>,
}

impl FfiSharedSession {
    fn new(dm: DiskManager) -> std::sync::Arc<Self> {
        let boxed_dm = Box::new(dm);
        let session_ref: crate::disk::ReadSession<'_> = boxed_dm.begin_read();
        // SAFETY: `session_ref` borrows from `*boxed_dm`, which lives at a stable heap
        // address inside `FfiSharedSession` and is dropped strictly AFTER `session`.
        let session_static: crate::disk::ReadSession<'static> =
            unsafe { std::mem::transmute(session_ref) };
        std::sync::Arc::new(Self {
            session: session_static,
            _dm: boxed_dm,
        })
    }
}

const _: () = {
    const fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<FfiSharedSession>();
    assert_send_sync::<OIFSReadSession>();
    assert_send_sync::<OIFSFileHandle>();
};

pub struct OIFSReadSession {
    shared: std::sync::Arc<FfiSharedSession>,
}

pub struct OIFSFileHandle {
    // Field drop order is top-to-bottom: `file` (borrowing from ` _shared.session`) is
    // dropped BEFORE `_shared`. Holds its own `Arc<FfiSharedSession>` so even if a C caller
    // destroys `OIFSReadSession` before `OIFSFileHandle`, the underlying read lock and `mmap`
    // stay valid (zero UAF).
    file: crate::disk::FileReadHandle<'static, 'static>,
    _shared: std::sync::Arc<FfiSharedSession>,
}

impl OIFSFileHandle {
    fn from_session(
        shared: std::sync::Arc<FfiSharedSession>,
        inode_id: u64,
    ) -> Result<Self, crate::disk::DiskManagerError> {
        let fh: crate::disk::FileReadHandle<'_, 'static> = shared.session.open_file(inode_id)?;
        // SAFETY: `fh` borrows from `shared.session`, which is owned by `_shared: Arc<FfiSharedSession>`
        // stored alongside `file` and dropped strictly AFTER `file`.
        let file_static: crate::disk::FileReadHandle<'static, 'static> =
            unsafe { std::mem::transmute(fh) };
        Ok(Self {
            file: file_static,
            _shared: shared,
        })
    }
}

/// Acquires a shared read session over `handle`. Must be released with [`oifs_end_read`].
#[unsafe(no_mangle)]
pub extern "C" fn oifs_begin_read(handle: *mut OIFSHandle) -> *mut OIFSReadSession {
    if handle.is_null() {
        return ptr::null_mut();
    }
    let handle_ref = unsafe { &(*handle) };
    let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let shared = FfiSharedSession::new(handle_ref.dm.clone());
        Box::into_raw(Box::new(OIFSReadSession { shared }))
    }));
    res.unwrap_or(ptr::null_mut())
}

/// Releases an [`OIFSReadSession`].
#[unsafe(no_mangle)]
pub extern "C" fn oifs_end_read(session: *mut OIFSReadSession) {
    unsafe { ffi_free_box(session) }
}

/// Opens a pinned [`OIFSFileHandle`] by path within an [`OIFSReadSession`].
#[unsafe(no_mangle)]
pub extern "C" fn oifs_session_open_file(
    session: *const OIFSReadSession,
    path: *const c_char,
) -> *mut OIFSFileHandle {
    if session.is_null() || path.is_null() {
        return ptr::null_mut();
    }
    let sess_ref = unsafe { &(*session) };
    let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let Ok(path_str) = (unsafe { cstr_to_str(path) }) else {
            return ptr::null_mut();
        };
        let trimmed = path_str.trim_matches('/');
        let root = sess_ref.shared.session.root_inode();
        let inode_id = if trimmed.is_empty() {
            root
        } else {
            let mut cur = root;
            for part in trimmed.split('/') {
                if part.is_empty() || part == "." {
                    continue;
                }
                match sess_ref.shared.session.lookup(cur, part) {
                    Ok(next) => cur = next,
                    Err(_) => return ptr::null_mut(),
                }
            }
            cur
        };
        match OIFSFileHandle::from_session(std::sync::Arc::clone(&sess_ref.shared), inode_id) {
            Ok(fh) => Box::into_raw(Box::new(fh)),
            Err(_) => ptr::null_mut(),
        }
    }));
    res.unwrap_or(ptr::null_mut())
}

/// Opens a pinned [`OIFSFileHandle`] by `inode_id` within an [`OIFSReadSession`].
#[unsafe(no_mangle)]
pub extern "C" fn oifs_session_open_inode(
    session: *const OIFSReadSession,
    inode_id: u64,
) -> *mut OIFSFileHandle {
    if session.is_null() {
        return ptr::null_mut();
    }
    let sess_ref = unsafe { &(*session) };
    let res =
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(
            || match OIFSFileHandle::from_session(std::sync::Arc::clone(&sess_ref.shared), inode_id)
            {
                Ok(fh) => Box::into_raw(Box::new(fh)),
                Err(_) => ptr::null_mut(),
            },
        ));
    res.unwrap_or(ptr::null_mut())
}

/// Closes a pinned [`OIFSFileHandle`].
#[unsafe(no_mangle)]
pub extern "C" fn oifs_file_close(file: *mut OIFSFileHandle) {
    unsafe { ffi_free_box(file) }
}

/// Returns the logical size in bytes of a pinned [`OIFSFileHandle`].
#[unsafe(no_mangle)]
pub extern "C" fn oifs_file_size(file: *const OIFSFileHandle) -> u64 {
    if file.is_null() {
        return 0;
    }
    let file_ref = unsafe { &(*file) };
    file_ref.file.size()
}

/// Returns the `inode_id` of a pinned [`OIFSFileHandle`].
#[unsafe(no_mangle)]
pub extern "C" fn oifs_file_inode_id(file: *const OIFSFileHandle) -> u64 {
    if file.is_null() {
        return 0;
    }
    let file_ref = unsafe { &(*file) };
    file_ref.file.inode_id()
}

/// Positional read from a pinned [`OIFSFileHandle`] (zero `RwLock` acquisition, zero inode lookup).
#[unsafe(no_mangle)]
pub extern "C" fn oifs_file_read_at(
    file: *const OIFSFileHandle,
    offset: u64,
    buf: *mut u8,
    buf_size: u64,
) -> i64 {
    if file.is_null() {
        return -1;
    }
    if buf.is_null() {
        return if buf_size == 0 { 0 } else { -1 };
    }
    let file_ref = unsafe { &(*file) };
    let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let out_slice = match unsafe { ffi_slice_mut(buf, buf_size) } {
            Ok(s) => s,
            Err(_) => return -1,
        };
        match file_ref.file.read_at(offset, out_slice) {
            Ok(n) => n as i64,
            Err(_) => -1,
        }
    }));
    res.unwrap_or(-1)
}

/// True Zero-Copy view into the memory-mapped image for a pinned [`OIFSFileHandle`].
///
/// - Returns `0` on zero-copy success, setting `*out_ptr` and `*out_len` to a direct slice
///   into the mapping valid as long as `file` (or its parent `OIFSReadSession`) remains open.
/// - Returns `1` when zero-copy is unavailable for this range (e.g. `StorageMode::FileIo`,
///   compressed/encrypted file, sparse hole, or non-contiguous block boundary), signaling the
///   caller to fall back to [`oifs_file_read_at`].
/// - Returns `-1` on invalid arguments or error.
#[unsafe(no_mangle)]
pub extern "C" fn oifs_file_mmap_slice(
    file: *const OIFSFileHandle,
    offset: u64,
    max_len: u64,
    out_ptr: *mut *const u8,
    out_len: *mut u64,
) -> i32 {
    if file.is_null() || out_ptr.is_null() || out_len.is_null() {
        return -1;
    }
    let file_ref = unsafe { &(*file) };
    let clamp_len = usize::try_from(max_len).unwrap_or(usize::MAX);
    let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        match file_ref.file.mmap_slice(offset, clamp_len) {
            Ok(Some(slice)) => unsafe {
                *out_ptr = slice.as_ptr();
                *out_len = slice.len() as u64;
                0
            },
            Ok(None) => unsafe {
                *out_ptr = ptr::null();
                *out_len = 0;
                1
            },
            Err(_) => -1,
        }
    }));
    res.unwrap_or(-1)
}

/// Opaque ref-counted block pin token returned by [`oifs_file_pin_slice`] when pinning a
/// cached 4 KiB page under [`crate::StorageMode::FileIo`]. Release with [`oifs_pinned_block_free`].
#[repr(C)]
pub struct OIFSPinnedBlock {
    _private: [u8; 0],
}

/// True Zero-Copy view into either the memory-mapped image (`StorageMode::Mmap`) or a pinned
/// `Arc<[u8; 4096]>` cache page (`StorageMode::FileIo` single-block raw reads).
///
/// - Returns `0` on zero-copy success, setting `*out_ptr` and `*out_len`.
///   - When `*out_pin` is non-null (`FileIo` cached page), callers MUST eventually release it with
///     [`oifs_pinned_block_free`].
///   - When `*out_pin` is null (`Mmap` slice), `*out_ptr` remains valid while `file` or its
///     parent `OIFSReadSession` stays open.
/// - Returns `1` when zero-copy pinning does not apply (multi-block `FileIo`, cross-block
///   boundary, disabled cache, compressed/encrypted/filtered file, or sparse hole), signaling
///   callers to fall back to [`oifs_file_read_at`].
/// - Returns `-1` on invalid arguments or I/O error.
#[unsafe(no_mangle)]
pub extern "C" fn oifs_file_pin_slice(
    file: *const OIFSFileHandle,
    offset: u64,
    max_len: u64,
    out_ptr: *mut *const u8,
    out_len: *mut u64,
    out_pin: *mut *mut OIFSPinnedBlock,
) -> i32 {
    if file.is_null() || out_ptr.is_null() || out_len.is_null() || out_pin.is_null() {
        return -1;
    }
    unsafe {
        *out_ptr = ptr::null();
        *out_len = 0;
        *out_pin = ptr::null_mut();
    }
    let file_ref = unsafe { &(*file) };
    let clamp_len = usize::try_from(max_len).unwrap_or(usize::MAX);
    let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        match file_ref.file.pinned_slice(offset, clamp_len) {
            Ok(Some(crate::disk::PinnedReadSlice::Mmap(slice))) => unsafe {
                *out_ptr = slice.as_ptr();
                *out_len = slice.len() as u64;
                *out_pin = ptr::null_mut();
                0
            },
            Ok(Some(crate::disk::PinnedReadSlice::CachedPage {
                page,
                offset: in_blk,
                len,
            })) => unsafe {
                let ptr = page.as_ptr().add(in_blk);
                *out_ptr = ptr;
                *out_len = len as u64;
                *out_pin = std::sync::Arc::into_raw(page) as *mut OIFSPinnedBlock;
                0
            },
            Ok(None) => 1,
            Err(_) => -1,
        }
    }));
    res.unwrap_or(-1)
}

/// Releases a block pin token returned via `*out_pin` by [`oifs_file_pin_slice`].
/// Safe to call with `NULL`.
#[unsafe(no_mangle)]
pub extern "C" fn oifs_pinned_block_free(pin: *mut OIFSPinnedBlock) {
    if !pin.is_null() {
        drop(unsafe { std::sync::Arc::from_raw(pin as *const [u8; crate::BLOCK_SIZE]) });
    }
}

// ---------------------------------------------------------------------------
// Async FFI: OIFSAsyncFuture (Inline Fast-Path + Drop Barrier + Group Commit)
// ---------------------------------------------------------------------------

enum FfiAsyncTaskState {
    Pending(crate::disk::OifsAsyncTask<Result<i64, String>>),
    Waiting,
    Done,
}

struct OifsAsyncFutureInner {
    state: FfiAsyncTaskState,
    last_error: Option<String>,
}

pub struct OIFSAsyncFuture {
    ready: std::sync::atomic::AtomicBool,
    inner: std::sync::Mutex<OifsAsyncFutureInner>,
    done_cv: std::sync::Condvar,
}

impl OIFSAsyncFuture {
    #[inline]
    fn into_raw(task: crate::disk::OifsAsyncTask<Result<i64, String>>) -> *mut Self {
        let ready = std::sync::atomic::AtomicBool::new(task.is_ready());
        Box::into_raw(Box::new(Self {
            ready,
            inner: std::sync::Mutex::new(OifsAsyncFutureInner {
                state: FfiAsyncTaskState::Pending(task),
                last_error: None,
            }),
            done_cv: std::sync::Condvar::new(),
        }))
    }
}

/// Asynchronously reads up to `buf_size` bytes from `inode_id` at `offset` into `buf`.
///
/// - Hot cache-hit and `Mmap` reads complete immediately on the calling thread (`oifs_async_poll == 1`)
///   with zero thread context switch.
/// - Cold reads or compressed/encrypted decodes execute on the persistent background pool.
/// - Safe against Use-After-Free: if `oifs_async_free` is called while a background read is still
///   writing into `buf`, `oifs_async_free` waits for completion before returning.
#[unsafe(no_mangle)]
pub extern "C" fn oifs_read_at_async(
    handle: *mut OIFSHandle,
    inode_id: u64,
    offset: u64,
    buf: *mut u8,
    buf_size: u64,
) -> *mut OIFSAsyncFuture {
    if handle.is_null() || (buf.is_null() && buf_size > 0) {
        return ptr::null_mut();
    }
    let handle_ref = unsafe { &(*handle) };
    let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let out_slice = match unsafe { ffi_slice_mut(buf, buf_size) } {
            Ok(s) => s,
            Err(msg) => {
                handle_ref.set_last_error(Some(msg.to_string()));
                return ptr::null_mut();
            }
        };
        if out_slice.is_empty() {
            return OIFSAsyncFuture::into_raw(crate::disk::OifsAsyncTask::ready(Ok(0)));
        }
        if let Some(inline_res) = handle_ref
            .dm
            .try_read_at_inline_into(inode_id, offset, out_slice)
        {
            let mapped = inline_res.map(|n| n as i64).map_err(|e| e.to_string());
            return OIFSAsyncFuture::into_raw(crate::disk::OifsAsyncTask::ready(mapped));
        }

        let dm = handle_ref.dm.clone();
        let len = out_slice.len();
        let raw_addr = buf as usize;
        let task = crate::disk::OifsAsyncTask::spawn_with_drop_policy(
            move || {
                // SAFETY: `wait_on_drop = true` guarantees `OIFSAsyncFuture` will not be destroyed
                // before this closure returns, and `ffi_slice_mut` validated `len <= isize::MAX`.
                let dst = unsafe { std::slice::from_raw_parts_mut(raw_addr as *mut u8, len) };
                dm.read_at(inode_id, offset, dst)
                    .map(|n| n as i64)
                    .map_err(|e| e.to_string())
            },
            true,
        );
        OIFSAsyncFuture::into_raw(task)
    }));
    res.unwrap_or(ptr::null_mut())
}

/// Asynchronously creates a file and populates it with `buf[..buf_size]` via the Group-Commit
/// write pipeline. The caller's `path` and `buf` are copied before returning, so they may be
/// freed or reused immediately.
fn write_or_create_at_path(
    dm: &DiskManager,
    path: &str,
    offset: u64,
    data: &[u8],
    mode: crate::disk::CompressionMode,
    filter: crate::filters::FilterConfig,
) -> Result<u64, crate::disk::DiskManagerError> {
    let (parent_id, name) = dm.resolve_parent(path)?;
    match dm.lookup(parent_id, &name) {
        Ok(existing_id) => {
            dm.write_data_with_filters(existing_id, offset, data, mode, filter)?;
            Ok(existing_id)
        }
        Err(_) if offset == 0 => {
            dm.create_file_with_data_with_filters(parent_id, &name, data, mode, filter)
        }
        Err(_) => {
            let id = dm.create_file(parent_id, &name)?;
            dm.write_data_with_filters(id, offset, data, mode, filter)?;
            Ok(id)
        }
    }
}

unsafe fn spawn_group_write_future<F>(
    handle: *mut OIFSHandle,
    path: *const c_char,
    buf: *const u8,
    buf_size: u64,
    op: F,
) -> *mut OIFSAsyncFuture
where
    F: FnOnce(&DiskManager, &str, &[u8]) -> Result<u64, crate::disk::DiskManagerError>
        + Send
        + 'static,
{
    if handle.is_null() || path.is_null() || (buf.is_null() && buf_size > 0) {
        return ptr::null_mut();
    }
    let handle_ref = unsafe { &(*handle) };
    let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        if handle_ref.dm.is_read_only() {
            return OIFSAsyncFuture::into_raw(crate::disk::OifsAsyncTask::ready(Err(
                crate::disk::DiskManagerError::ReadOnly.to_string(),
            )));
        }
        let Ok(path_str) = (unsafe { cstr_to_str(path) }).map(str::to_owned) else {
            return ptr::null_mut();
        };
        let payload = match (unsafe { ffi_slice(buf, buf_size) }).and_then(ffi_try_copy_slice) {
            Ok(v) => v,
            Err(msg) => {
                handle_ref.set_last_error(Some(msg.to_string()));
                return ptr::null_mut();
            }
        };
        let state = crate::disk::AsyncTaskState::new_pending();
        let state_done = std::sync::Arc::clone(&state);
        crate::disk::submit_group_write_op(
            handle_ref.dm.clone(),
            move |dm| op(dm, &path_str, &payload),
            move |res| {
                state_done.complete(res.map(|id| id as i64).map_err(|e| e.to_string()));
            },
        );
        OIFSAsyncFuture::into_raw(crate::disk::OifsAsyncTask::from_state(state, false))
    }));
    res.unwrap_or(ptr::null_mut())
}

#[unsafe(no_mangle)]
pub extern "C" fn oifs_create_file_with_data_async(
    handle: *mut OIFSHandle,
    path: *const c_char,
    buf: *const u8,
    buf_size: u64,
    policy_flags: u32,
    zstd_level: i32,
) -> *mut OIFSAsyncFuture {
    let mode = policy_to_compression_mode(policy_flags, zstd_level);
    unsafe {
        spawn_group_write_future(handle, path, buf, buf_size, move |dm, path_str, payload| {
            let (parent_id, name) = dm.resolve_parent(path_str)?;
            dm.create_file_with_data(parent_id, &name, payload, mode)
        })
    }
}

/// Asynchronously writes `buf[..buf_size]` to `path` at `offset` via the Group-Commit write pipeline.
#[unsafe(no_mangle)]
pub extern "C" fn oifs_write_file_async(
    handle: *mut OIFSHandle,
    path: *const c_char,
    offset: u64,
    buf: *const u8,
    buf_size: u64,
    policy_flags: u32,
    zstd_level: i32,
) -> *mut OIFSAsyncFuture {
    let mode = policy_to_compression_mode(policy_flags, zstd_level);
    unsafe {
        spawn_group_write_future(handle, path, buf, buf_size, move |dm, path_str, payload| {
            write_or_create_at_path(
                dm,
                path_str,
                offset,
                payload,
                mode,
                crate::filters::FilterConfig::none(),
            )
        })
    }
}

/// Asynchronously flushes all pending data and WAL transactions on the background pool.
#[unsafe(no_mangle)]
pub extern "C" fn oifs_flush_async(handle: *mut OIFSHandle) -> *mut OIFSAsyncFuture {
    if handle.is_null() {
        return ptr::null_mut();
    }
    let handle_ref = unsafe { &(*handle) };
    let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let dm = handle_ref.dm.clone();
        let task = crate::disk::OifsAsyncTask::spawn(move || {
            dm.flush().map(|()| 0i64).map_err(|e| e.to_string())
        });
        OIFSAsyncFuture::into_raw(task)
    }));
    res.unwrap_or(ptr::null_mut())
}

/// Polls an [`OIFSAsyncFuture`] without blocking (`1` = ready, `0` = pending, `-1` = invalid/null).
#[unsafe(no_mangle)]
pub extern "C" fn oifs_async_poll(fut: *const OIFSAsyncFuture) -> i32 {
    if fut.is_null() {
        return -1;
    }
    let fut_ref = unsafe { &(*fut) };
    if fut_ref.ready.load(std::sync::atomic::Ordering::Acquire) {
        return 1;
    }
    let inner = crate::lock_unpoisoned(&fut_ref.inner);
    let is_ready = match &inner.state {
        FfiAsyncTaskState::Pending(t) => t.is_ready(),
        FfiAsyncTaskState::Waiting => false,
        FfiAsyncTaskState::Done => true,
    };
    if is_ready {
        fut_ref
            .ready
            .store(true, std::sync::atomic::Ordering::Release);
    }
    i32::from(is_ready)
}

/// Blocks until `fut` completes and returns its result (`bytes_read` / `inode_id` / `0`, or `-1`
/// on error). Does not free `fut` so the caller may inspect [`oifs_async_last_error`] on failure;
/// always release `fut` with [`oifs_async_free`].
#[unsafe(no_mangle)]
pub extern "C" fn oifs_async_wait(fut: *mut OIFSAsyncFuture) -> i64 {
    if fut.is_null() {
        return -1;
    }
    let fut_ref = unsafe { &(*fut) };
    struct WaitCompletionGuard<'a>(&'a OIFSAsyncFuture, bool);
    impl Drop for WaitCompletionGuard<'_> {
        fn drop(&mut self) {
            if self.1 {
                let mut inner = crate::lock_unpoisoned(&self.0.inner);
                if matches!(inner.state, FfiAsyncTaskState::Waiting) {
                    inner.state = FfiAsyncTaskState::Done;
                    if inner.last_error.is_none() {
                        inner.last_error = Some("Async task panicked during wait".to_string());
                    }
                    self.0
                        .ready
                        .store(true, std::sync::atomic::Ordering::Release);
                    self.0.done_cv.notify_all();
                }
            }
        }
    }

    let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let task = {
            let mut inner = crate::lock_unpoisoned(&fut_ref.inner);
            loop {
                match std::mem::replace(&mut inner.state, FfiAsyncTaskState::Waiting) {
                    FfiAsyncTaskState::Pending(t) => break t,
                    FfiAsyncTaskState::Waiting => {
                        inner = fut_ref
                            .done_cv
                            .wait(inner)
                            .unwrap_or_else(|e| e.into_inner());
                    }
                    FfiAsyncTaskState::Done => {
                        inner.state = FfiAsyncTaskState::Done;
                        return -1;
                    }
                }
            }
        };

        let mut guard = WaitCompletionGuard(fut_ref, true);
        let outcome = task.wait();
        let (ret, err_opt) = match outcome {
            Ok(val) => (val, None),
            Err(err) => (-1, Some(err)),
        };
        let mut inner = crate::lock_unpoisoned(&fut_ref.inner);
        inner.last_error = err_opt;
        inner.state = FfiAsyncTaskState::Done;
        fut_ref
            .ready
            .store(true, std::sync::atomic::Ordering::Release);
        guard.1 = false;
        fut_ref.done_cv.notify_all();
        ret
    }));
    res.unwrap_or(-1)
}

/// Retrieves the error message from a failed [`OIFSAsyncFuture`].
#[unsafe(no_mangle)]
pub extern "C" fn oifs_async_last_error(
    fut: *const OIFSAsyncFuture,
    buf: *mut c_char,
    buf_size: u32,
) -> i32 {
    if fut.is_null() || buf.is_null() || buf_size == 0 {
        return -1;
    }
    let fut_ref = unsafe { &(*fut) };
    let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let err_owned = {
            let inner = crate::lock_unpoisoned(&fut_ref.inner);
            inner.last_error.clone()
        };
        let err_str = err_owned.as_deref().unwrap_or("No error");
        unsafe { write_cstr_error(err_str, buf, buf_size) }
    }));
    res.unwrap_or(-1)
}

/// Releases an [`OIFSAsyncFuture`]. If the task is still writing to a caller buffer, blocks
/// until the write finishes so the caller's buffer is never accessed after `oifs_async_free` returns.
#[unsafe(no_mangle)]
pub extern "C" fn oifs_async_free(fut: *mut OIFSAsyncFuture) {
    unsafe { ffi_free_box(fut) }
}

/// Callback invoked when [`oifs_read_at_async_cb`] completes (`status >= 0` is bytes read and
/// `data[..data_len]` is valid for the duration of the callback; `status < 0` indicates error).
pub type OifsAsyncReadCallback = extern "C" fn(i64, *const u8, usize, *mut c_void);

/// Callback invoked when [`oifs_create_file_with_data_async_cb`] completes (`status >= 0` is
/// the created `inode_id`; `status < 0` indicates error).
pub type OifsAsyncStatusCallback = extern "C" fn(i64, *mut c_void);

#[unsafe(no_mangle)]
pub extern "C" fn oifs_read_at_async_cb(
    handle: *mut OIFSHandle,
    inode_id: u64,
    offset: u64,
    len: u64,
    cb: Option<OifsAsyncReadCallback>,
    user_data: *mut c_void,
) -> i32 {
    if handle.is_null() {
        return -1;
    }
    let Some(cb_fn) = cb else {
        return -1;
    };
    let Ok(max_len) = usize::try_from(len) else {
        return -1;
    };
    let handle_ref = unsafe { &(*handle) };
    let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        // Inline Fast-Path probe
        if max_len <= crate::storage::MAX_CACHED_EXTENT
            && let Ok(mut buf) = DiskManager::try_alloc_zeroed_vec(max_len)
            && let Some(inline_res) = handle_ref
                .dm
                .try_read_at_inline_into(inode_id, offset, &mut buf)
        {
            match inline_res {
                Ok(n) => cb_fn(n as i64, buf.as_ptr(), n, user_data),
                Err(_) => cb_fn(-1, ptr::null(), 0, user_data),
            }
            return 0;
        }
        let dm = handle_ref.dm.clone();
        let ud_addr = user_data as usize;
        crate::disk::submit_async_job(Box::new(move || {
            let ud = ud_addr as *mut c_void;
            let read_res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                dm.read_at_vec(inode_id, offset, max_len)
            }));
            // Drop `dm` before invoking the callback so a caller waking from `cb_fn`
            // never races a live `F_WRLCK` when immediately reopening read-only.
            drop(dm);
            match read_res {
                Ok(Ok(v)) => cb_fn(v.len() as i64, v.as_ptr(), v.len(), ud),
                _ => cb_fn(-1, ptr::null(), 0, ud),
            }
        }));
        0
    }));
    res.unwrap_or(-1)
}

#[unsafe(no_mangle)]
pub extern "C" fn oifs_create_file_with_data_async_cb(
    handle: *mut OIFSHandle,
    path: *const c_char,
    buf: *const u8,
    buf_size: u64,
    policy_flags: u32,
    zstd_level: i32,
    cb: Option<OifsAsyncStatusCallback>,
    user_data: *mut c_void,
) -> i32 {
    if handle.is_null() || path.is_null() || (buf.is_null() && buf_size > 0) {
        return -1;
    }
    let Some(cb_fn) = cb else {
        return -1;
    };
    let handle_ref = unsafe { &(*handle) };
    let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let Ok(path_str) = (unsafe { cstr_to_str(path) }).map(str::to_owned) else {
            return -1;
        };
        let payload = match (unsafe { ffi_slice(buf, buf_size) }).and_then(ffi_try_copy_slice) {
            Ok(v) => v,
            Err(msg) => {
                handle_ref.set_last_error(Some(msg.to_string()));
                return -1;
            }
        };
        let mode = policy_to_compression_mode(policy_flags, zstd_level);
        let ud_addr = user_data as usize;
        crate::disk::submit_group_write_op(
            handle_ref.dm.clone(),
            move |dm| {
                let (parent_id, name) = dm.resolve_parent(&path_str)?;
                dm.create_file_with_data(parent_id, &name, &payload, mode)
            },
            move |res| {
                let ud = ud_addr as *mut c_void;
                match res {
                    Ok(id) => cb_fn(id as i64, ud),
                    Err(_) => cb_fn(-1, ud),
                }
            },
        );
        0
    }));
    res.unwrap_or(-1)
}

/// Dispatches a raw FUSE Kernel ABI v7.28 request frame against `handle` and copies the
/// serialized response frame into `resp_buf[..resp_len]`.
///
/// File handles (`fh`) opened via `FUSE_OPEN` / `FUSE_CREATE` / `FUSE_OPENDIR` persist
/// across successive calls on the same `OIFSHandle`, and read-only handles enforce
/// `-EROFS` on all mutating opcodes.
///
/// Returns the response byte length (`>= 16` for request/reply opcodes, `0` for one-way
/// notifications such as `FUSE_FORGET`), or `-1` on invalid arguments or insufficient `resp_cap`.
#[unsafe(no_mangle)]
pub extern "C" fn oifs_fuse_dispatch_frame(
    handle: *mut OIFSHandle,
    req_buf: *const u8,
    req_len: usize,
    resp_buf: *mut u8,
    resp_cap: usize,
) -> i64 {
    let handle_ref = unsafe {
        if handle.is_null() {
            return -1;
        }
        &(*handle)
    };

    if req_buf.is_null() || req_len == 0 {
        handle_ref.set_last_error(Some("Invalid FUSE request buffer".to_string()));
        return -1;
    }

    if !ffi_slice_bytes_valid(req_len, 1) || !ffi_slice_bytes_valid(resp_cap, 1) {
        handle_ref.set_last_error(Some("FUSE buffer length exceeds isize::MAX".to_string()));
        return -1;
    }

    if resp_buf.is_null() && resp_cap > 0 {
        handle_ref.set_last_error(Some("Null response buffer provided".to_string()));
        return -1;
    }

    let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let req_slice = unsafe { std::slice::from_raw_parts(req_buf, req_len) };
        let fuse_state = handle_ref.fuse_state();
        let resp = fuse_state.dispatch_frame(&handle_ref.dm, req_slice);

        if resp.len() > resp_cap {
            handle_ref.set_last_error(Some(format!(
                "FUSE response buffer too small: need {} bytes, capacity is {}",
                resp.len(),
                resp_cap
            )));
            return -1;
        }

        if !resp.is_empty() {
            if resp_buf.is_null() {
                handle_ref.set_last_error(Some("Null response buffer provided".to_string()));
                return -1;
            }
            unsafe {
                std::ptr::copy_nonoverlapping(resp.as_ptr(), resp_buf, resp.len());
            }
        }

        handle_ref.set_last_error(None);
        match i64::try_from(resp.len()) {
            Ok(n) => n,
            Err(_) => {
                handle_ref.set_last_error(Some("FUSE response length overflow".to_string()));
                -1
            }
        }
    }));

    match res {
        Ok(val) => val,
        Err(_) => {
            handle_ref.set_last_error(Some(
                "Panic occurred during FUSE frame dispatch".to_string(),
            ));
            -1
        }
    }
}

// ---------------------------------------------------------------------------
// Atomic POSIX Rename
// ---------------------------------------------------------------------------

/// Atomically renames or moves a file or directory within the filesystem.
///
/// Resolves both `old_path` and `new_path` to their parent directories and entry names,
/// then delegates to [`DiskManager::rename`]. Returns `0` on success or `-1` on error.
#[unsafe(no_mangle)]
pub extern "C" fn oifs_rename(
    handle: *mut OIFSHandle,
    old_path: *const c_char,
    new_path: *const c_char,
) -> i32 {
    let handle_ref = unsafe {
        if handle.is_null() {
            return -1;
        }
        &(*handle)
    };

    if old_path.is_null() || new_path.is_null() {
        handle_ref.set_last_error(Some("Null path provided".to_string()));
        return -1;
    }

    let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let old_str = match unsafe { cstr_to_str(old_path) } {
            Ok(s) => s,
            Err(msg) => {
                handle_ref.set_last_error(Some(msg.to_string()));
                return -1;
            }
        };
        let new_str = match unsafe { cstr_to_str(new_path) } {
            Ok(s) => s,
            Err(msg) => {
                handle_ref.set_last_error(Some(msg.to_string()));
                return -1;
            }
        };

        let dm = &handle_ref.dm;
        match (|| -> Result<(), Box<dyn std::error::Error>> {
            if dm.is_read_only() {
                return Err(crate::disk::DiskManagerError::ReadOnly.into());
            }
            let (old_parent_id, old_name) = dm.resolve_parent(old_str)?;
            let (new_parent_id, new_name) = dm.resolve_parent(new_str)?;
            dm.rename(old_parent_id, &old_name, new_parent_id, &new_name)?;
            Ok(())
        })() {
            Ok(()) => {
                handle_ref.set_last_error(None);
                0
            }
            Err(e) => {
                handle_ref.set_last_error(Some(e.to_string()));
                -1
            }
        }
    }));

    match res {
        Ok(val) => val,
        Err(_) => {
            handle_ref.set_last_error(Some("Panic occurred during rename".to_string()));
            -1
        }
    }
}

// ---------------------------------------------------------------------------
// Cross-Image CoW Clone, 3-Tier Fast Transfer & Sub-Range Splice
// ---------------------------------------------------------------------------

pub const OIFS_CLONE_METHOD_APFS_CLONEFILE: u8 = 0;
pub const OIFS_CLONE_METHOD_LINUX_FICLONE: u8 = 1;
pub const OIFS_CLONE_METHOD_STANDARD_COPY: u8 = 2;

pub const OIFS_TRANSFER_METHOD_REFLINK: u8 = 0;
pub const OIFS_TRANSFER_METHOD_COPY_FILE_RANGE: u8 = 1;
pub const OIFS_TRANSFER_METHOD_RAW_BLOCK_COPY: u8 = 2;
pub const OIFS_TRANSFER_METHOD_LOGICAL_REENCODE: u8 = 3;

pub const OIFS_TRANSFER_FLAG_MOVE: u32 = 0x01;
pub const OIFS_TRANSFER_FLAG_OVERWRITE: u32 = 0x02;

pub const OIFS_SPLICE_TRIM_KEEP: u8 = 0;
pub const OIFS_SPLICE_TRIM_PUNCH_HOLE: u8 = 1;
pub const OIFS_SPLICE_TRIM_COLLAPSE: u8 = 2;

#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct OIFSTransferStats {
    pub src_inode: u64,
    pub dst_inode: u64,
    pub logical_bytes: u64,
    pub physical_bytes: u64,
    pub extents_transferred: u64,
    pub method: u8,
    pub _pad: [u8; 7],
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct OIFSSpliceStats {
    pub src_inode: u64,
    pub dst_inode: u64,
    pub bytes_spliced: u64,
    pub logical_rmw_bytes: u64,
    pub body_fast_path_bytes: u64,
    pub physical_bytes: u64,
    pub extents_transferred: u64,
    pub src_blocks_freed: u64,
    pub method: u8,
    pub _pad: [u8; 7],
}

const _: () = {
    assert!(std::mem::size_of::<OIFSTransferStats>() == 48);
    assert!(std::mem::size_of::<OIFSSpliceStats>() == 72);
};

#[inline]
const fn clone_method_to_u8(method: crate::disk::CloneMethod) -> u8 {
    match method {
        crate::disk::CloneMethod::ApfsClonefile => OIFS_CLONE_METHOD_APFS_CLONEFILE,
        crate::disk::CloneMethod::LinuxFiclone => OIFS_CLONE_METHOD_LINUX_FICLONE,
        crate::disk::CloneMethod::StandardCopy => OIFS_CLONE_METHOD_STANDARD_COPY,
    }
}

#[inline]
const fn transfer_method_to_u8(method: crate::disk::TransferMethod) -> u8 {
    match method {
        crate::disk::TransferMethod::Reflink => OIFS_TRANSFER_METHOD_REFLINK,
        crate::disk::TransferMethod::CopyFileRange => OIFS_TRANSFER_METHOD_COPY_FILE_RANGE,
        crate::disk::TransferMethod::RawBlockCopy => OIFS_TRANSFER_METHOD_RAW_BLOCK_COPY,
        crate::disk::TransferMethod::LogicalReencode => OIFS_TRANSFER_METHOD_LOGICAL_REENCODE,
    }
}

/// Clones a whole OIFS `.img` container using the host OS's fastest CoW primitive
/// (`clonefile` on macOS APFS, `ioctl(FICLONE)` on Linux, or standard copy fallback).
///
/// If `out_method` is non-null, writes one of `OIFS_CLONE_METHOD_*`.
/// Returns `0` on success or `-1` on error.
#[unsafe(no_mangle)]
pub extern "C" fn oifs_clone_image(
    src_path: *const c_char,
    dst_path: *const c_char,
    out_method: *mut u8,
) -> i32 {
    if src_path.is_null() || dst_path.is_null() {
        return -1;
    }

    let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let Ok(src_str) = (unsafe { cstr_to_str(src_path) }) else {
            return -1;
        };
        let Ok(dst_str) = (unsafe { cstr_to_str(dst_path) }) else {
            return -1;
        };

        match DiskManager::clone_image(src_str, dst_str) {
            Ok(method) => {
                if !out_method.is_null() {
                    unsafe {
                        *out_method = clone_method_to_u8(method);
                    }
                }
                0
            }
            Err(_) => -1,
        }
    }));

    res.unwrap_or(-1)
}

/// Transfers a regular file from `src_handle` to `dst_handle` using the 3-tier fast-path
/// pipeline (`Reflink` -> `CopyFileRange` -> `RawBlockCopy`), falling back to `LogicalReencode`
/// across encrypted boundaries.
///
/// `flags` is a bitmask of `OIFS_TRANSFER_FLAG_MOVE` and `OIFS_TRANSFER_FLAG_OVERWRITE`.
/// If `out_stats` is non-null, populates transfer statistics on success.
/// Returns `0` on success or `-1` on error.
#[unsafe(no_mangle)]
pub extern "C" fn oifs_transfer_file_to(
    src_handle: *mut OIFSHandle,
    src_path: *const c_char,
    dst_handle: *mut OIFSHandle,
    dst_path: *const c_char,
    flags: u32,
    out_stats: *mut OIFSTransferStats,
) -> i32 {
    let src_ref = unsafe {
        if src_handle.is_null() {
            return -1;
        }
        &(*src_handle)
    };

    let dst_ref = unsafe {
        if dst_handle.is_null() {
            src_ref.set_last_error(Some("Null destination handle provided".to_string()));
            return -1;
        }
        &(*dst_handle)
    };

    let same_handle = ptr::eq(src_handle, dst_handle);
    let set_err = |msg: String| {
        src_ref.set_last_error(Some(msg.clone()));
        if !same_handle {
            dst_ref.set_last_error(Some(msg));
        }
    };

    if src_path.is_null() || dst_path.is_null() {
        set_err("Null path provided".to_string());
        return -1;
    }

    let options = crate::disk::TransferOptions {
        move_file: (flags & OIFS_TRANSFER_FLAG_MOVE) != 0,
        overwrite: (flags & OIFS_TRANSFER_FLAG_OVERWRITE) != 0,
    };

    let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let src_str = match unsafe { cstr_to_str(src_path) } {
            Ok(s) => s,
            Err(msg) => {
                set_err(msg.to_string());
                return -1;
            }
        };
        let dst_str = match unsafe { cstr_to_str(dst_path) } {
            Ok(s) => s,
            Err(msg) => {
                set_err(msg.to_string());
                return -1;
            }
        };

        match (|| -> Result<crate::disk::TransferStats, Box<dyn std::error::Error>> {
            if dst_ref.dm.is_read_only() || (options.move_file && src_ref.dm.is_read_only()) {
                return Err(crate::disk::DiskManagerError::ReadOnly.into());
            }
            let (src_parent, src_name) = src_ref.dm.resolve_parent(src_str)?;
            let (dst_parent, dst_name) = dst_ref.dm.resolve_parent(dst_str)?;
            let stats = src_ref.dm.transfer_file_to(
                src_parent,
                &src_name,
                &dst_ref.dm,
                dst_parent,
                &dst_name,
                options,
            )?;
            Ok(stats)
        })() {
            Ok(stats) => {
                if !out_stats.is_null() {
                    unsafe {
                        *out_stats = OIFSTransferStats {
                            src_inode: stats.src_inode,
                            dst_inode: stats.dst_inode,
                            logical_bytes: stats.logical_bytes,
                            physical_bytes: stats.physical_bytes,
                            extents_transferred: stats.extents_transferred as u64,
                            method: transfer_method_to_u8(stats.method),
                            _pad: [0; 7],
                        };
                    }
                }
                src_ref.set_last_error(None);
                if !same_handle {
                    dst_ref.set_last_error(None);
                }
                0
            }
            Err(e) => {
                set_err(e.to_string());
                -1
            }
        }
    }));

    match res {
        Ok(val) => val,
        Err(_) => {
            set_err("Panic occurred during transfer_file_to".to_string());
            -1
        }
    }
}

/// Splices a byte sub-range `[src_off, src_off + len)` from `src_inode` in `src_handle`
/// into `[dst_off, dst_off + len)` of `dst_inode` in `dst_handle`.
///
/// `trim_mode` must be one of `OIFS_SPLICE_TRIM_KEEP` (0), `OIFS_SPLICE_TRIM_PUNCH_HOLE` (1),
/// or `OIFS_SPLICE_TRIM_COLLAPSE` (2).
/// If `out_stats` is non-null, populates splice statistics on success.
/// Returns `0` on success or `-1` on error.
#[allow(clippy::too_many_arguments)]
#[unsafe(no_mangle)]
pub extern "C" fn oifs_splice_range_to(
    src_handle: *mut OIFSHandle,
    src_inode: u64,
    src_off: u64,
    dst_handle: *mut OIFSHandle,
    dst_inode: u64,
    dst_off: u64,
    len: u64,
    trim_mode: u8,
    out_stats: *mut OIFSSpliceStats,
) -> i32 {
    let src_ref = unsafe {
        if src_handle.is_null() {
            return -1;
        }
        &(*src_handle)
    };

    let dst_ref = unsafe {
        if dst_handle.is_null() {
            src_ref.set_last_error(Some("Null destination handle provided".to_string()));
            return -1;
        }
        &(*dst_handle)
    };

    let same_handle = ptr::eq(src_handle, dst_handle);
    let set_err = |msg: String| {
        src_ref.set_last_error(Some(msg.clone()));
        if !same_handle {
            dst_ref.set_last_error(Some(msg));
        }
    };

    let mode = match trim_mode {
        OIFS_SPLICE_TRIM_KEEP => crate::disk::SpliceTrimMode::Keep,
        OIFS_SPLICE_TRIM_PUNCH_HOLE => crate::disk::SpliceTrimMode::PunchHole,
        OIFS_SPLICE_TRIM_COLLAPSE => crate::disk::SpliceTrimMode::CollapseRange,
        _ => {
            set_err(format!("Invalid splice trim mode: {trim_mode}"));
            return -1;
        }
    };

    let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        match (|| -> Result<crate::disk::SpliceStats, Box<dyn std::error::Error>> {
            if dst_ref.dm.is_read_only()
                || (mode != crate::disk::SpliceTrimMode::Keep && src_ref.dm.is_read_only())
            {
                return Err(crate::disk::DiskManagerError::ReadOnly.into());
            }
            let stats = src_ref.dm.splice_range_to(
                src_inode,
                src_off,
                &dst_ref.dm,
                dst_inode,
                dst_off,
                len,
                crate::disk::SpliceOptions { trim_mode: mode },
            )?;
            Ok(stats)
        })() {
            Ok(stats) => {
                if !out_stats.is_null() {
                    unsafe {
                        *out_stats = OIFSSpliceStats {
                            src_inode: stats.src_inode,
                            dst_inode: stats.dst_inode,
                            bytes_spliced: stats.bytes_spliced,
                            logical_rmw_bytes: stats.logical_rmw_bytes,
                            body_fast_path_bytes: stats.body_fast_path_bytes,
                            physical_bytes: stats.physical_bytes,
                            extents_transferred: stats.extents_transferred as u64,
                            src_blocks_freed: stats.src_blocks_freed as u64,
                            method: transfer_method_to_u8(stats.method),
                            _pad: [0; 7],
                        };
                    }
                }
                src_ref.set_last_error(None);
                if !same_handle {
                    dst_ref.set_last_error(None);
                }
                0
            }
            Err(e) => {
                set_err(e.to_string());
                -1
            }
        }
    }));

    match res {
        Ok(val) => val,
        Err(_) => {
            set_err("Panic occurred during splice_range_to".to_string());
            -1
        }
    }
}

// ---------------------------------------------------------------------------
// Subdirectory Listing, Stat & Exists
// ---------------------------------------------------------------------------

#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct OIFSFileStat {
    pub inode_id: u64,
    pub size: u64,
    pub compressed_size: u64,
    pub created_at: u64,
    pub modified_at: u64,
    pub is_dir: u8,
    pub encrypted: u8,
    pub seekable_64k: u8,
    pub filter_typesize: u8,
    pub filter_delta: u8,
    pub filter_shuffle: u8,
    pub filter_bitshuffle: u8,
    pub _pad: u8,
}

const _: () = {
    assert!(std::mem::size_of::<OIFSFileStat>() == 48);
};

/// Lists entries in the directory at `path`.
///
/// Passing `NULL`, `""`, or `"/"` lists the root directory. Passing a path to any
/// subdirectory lists that directory; passing a regular file path returns `-1`.
#[unsafe(no_mangle)]
pub extern "C" fn oifs_ls_dir(
    handle: *mut OIFSHandle,
    path: *const c_char,
    cb: Option<ListCallback>,
    user_data: *mut c_void,
) -> i32 {
    unsafe {
        ffi_with_handle(
            handle,
            false,
            "Panic occurred during directory listing",
            |h| {
                let cb_fn = cb.ok_or_else(|| "Null callback provided".to_string())?;
                let dir_inode_id = if path.is_null() {
                    h.dm.superblock().root_inode
                } else {
                    let path_str = cstr_to_str(path).map_err(str::to_owned)?;
                    if path_str.is_empty() || path_str == "/" {
                        h.dm.superblock().root_inode
                    } else {
                        h.dm.resolve_path(path_str).map_err(|e| e.to_string())?
                    }
                };
                list_dir_to_cb(&h.dm, dir_inode_id, cb_fn, user_data)?;
                Ok(0)
            },
        )
    }
}

/// Retrieves inode metadata for `path` and writes it into `*out_stat`.
///
/// Returns `0` on success or `-1` on error.
#[unsafe(no_mangle)]
pub extern "C" fn oifs_stat(
    handle: *mut OIFSHandle,
    path: *const c_char,
    out_stat: *mut OIFSFileStat,
) -> i32 {
    unsafe {
        ffi_with_handle(handle, false, "Panic occurred during stat", |h| {
            if path.is_null() || out_stat.is_null() {
                return Err("Null argument provided".to_string());
            }
            let path_str = cstr_to_str(path).map_err(str::to_owned)?;
            let inode_id = h.dm.resolve_path(path_str).map_err(|e| e.to_string())?;
            let inode = h.dm.read_inode(inode_id).map_err(|e| e.to_string())?;
            *out_stat = OIFSFileStat {
                inode_id,
                size: inode.logical_size(),
                compressed_size: inode.compressed_size,
                created_at: inode.created_at,
                modified_at: inode.modified_at,
                is_dir: u8::from(inode.mode == FileType::Directory),
                encrypted: u8::from(inode.encrypted),
                seekable_64k: u8::from((inode.flags & crate::inode::INODE_FLAG_SEEKABLE_64K) != 0),
                filter_typesize: inode.filter_typesize,
                filter_delta: u8::from(inode.filter_delta),
                filter_shuffle: u8::from(inode.filter_shuffle),
                filter_bitshuffle: u8::from(inode.filter_bitshuffle),
                _pad: 0,
            };
            Ok(0)
        })
    }
}

/// Checks whether `path` exists in the filesystem.
///
/// Returns `1` if `path` exists, `0` if it does not exist, or `-1` on null/invalid handle or path.
#[unsafe(no_mangle)]
pub extern "C" fn oifs_exists(handle: *mut OIFSHandle, path: *const c_char) -> i32 {
    unsafe {
        ffi_with_handle(handle, false, "Panic occurred during exists", |h| {
            let path_str = cstr_to_str(path).map_err(str::to_owned)?;
            Ok(i32::from(h.dm.resolve_path(path_str).is_ok()))
        })
    }
}

// ---------------------------------------------------------------------------
// SIMD Numeric Pre-Compression Filters
// ---------------------------------------------------------------------------

#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct OIFSFilterConfig {
    pub typesize: u8,
    pub delta: u8,
    pub shuffle: u8,
    pub bitshuffle: u8,
}

const _: () = {
    assert!(std::mem::size_of::<OIFSFilterConfig>() == 4);
};

#[inline]
unsafe fn ffi_filter_config_to_rust(cfg: *const OIFSFilterConfig) -> crate::filters::FilterConfig {
    if cfg.is_null() {
        crate::filters::FilterConfig::none()
    } else {
        let c = unsafe { &*cfg };
        crate::filters::FilterConfig {
            typesize: c.typesize,
            delta: c.delta != 0,
            shuffle: c.shuffle != 0,
            bitshuffle: c.bitshuffle != 0,
        }
    }
}

/// Atomically creates a new file and writes its initial payload with optional SIMD
/// pre-compression filters.
///
/// Passing `NULL` for `filter_cfg` disables filters (`FilterConfig::none()`).
/// Returns the new `inode_id` (`>= 0`) on success, or `-1` on error.
#[unsafe(no_mangle)]
pub extern "C" fn oifs_create_file_with_data_filtered(
    handle: *mut OIFSHandle,
    path: *const c_char,
    buf: *const u8,
    buf_size: u64,
    policy_flags: u32,
    zstd_level: i32,
    filter_cfg: *const OIFSFilterConfig,
) -> i64 {
    let compression_mode = policy_to_compression_mode(policy_flags, zstd_level);
    unsafe {
        ffi_with_handle(
            handle,
            false,
            "Panic occurred during create_file_with_data_filtered",
            |h| {
                if path.is_null() || (buf.is_null() && buf_size > 0) {
                    return Err("Null argument provided".to_string());
                }
                let path_str = cstr_to_str(path).map_err(str::to_owned)?;
                let filter_config = ffi_filter_config_to_rust(filter_cfg);
                let data = ffi_slice(buf, buf_size).map_err(str::to_owned)?;
                if h.dm.is_read_only() {
                    return Err(crate::disk::DiskManagerError::ReadOnly.to_string());
                }
                let (parent_id, name) = h.dm.resolve_parent(path_str).map_err(|e| e.to_string())?;
                let id = h
                    .dm
                    .create_file_with_data_with_filters(
                        parent_id,
                        &name,
                        data,
                        compression_mode,
                        filter_config,
                    )
                    .map_err(|e| e.to_string())?;
                Ok(id as i64)
            },
        )
    }
}

/// Writes `buf[..buf_size]` to `path` at `offset` with explicit compression policy and
/// optional SIMD pre-compression filters. Creates the file if it does not yet exist.
///
/// Passing `NULL` for `filter_cfg` disables filters (`FilterConfig::none()`).
/// Returns `0` on success or `-1` on error.
#[allow(clippy::too_many_arguments)]
#[unsafe(no_mangle)]
pub extern "C" fn oifs_write_file_with_filters(
    handle: *mut OIFSHandle,
    path: *const c_char,
    offset: u64,
    buf: *const u8,
    buf_size: u64,
    policy_flags: u32,
    zstd_level: i32,
    filter_cfg: *const OIFSFilterConfig,
) -> i32 {
    let compression_mode = policy_to_compression_mode(policy_flags, zstd_level);
    unsafe {
        ffi_with_handle(
            handle,
            false,
            "Panic occurred during write_file_with_filters",
            |h| {
                if path.is_null() || (buf.is_null() && buf_size > 0) {
                    return Err("Null argument provided".to_string());
                }
                let path_str = cstr_to_str(path).map_err(str::to_owned)?;
                let filter_config = ffi_filter_config_to_rust(filter_cfg);
                let data = ffi_slice(buf, buf_size).map_err(str::to_owned)?;
                if h.dm.is_read_only() {
                    return Err(crate::disk::DiskManagerError::ReadOnly.to_string());
                }
                write_or_create_at_path(
                    &h.dm,
                    path_str,
                    offset,
                    data,
                    compression_mode,
                    filter_config,
                )
                .map_err(|e| e.to_string())?;
                Ok(0)
            },
        )
    }
}

// ---------------------------------------------------------------------------
// Online Maintenance & Diagnostics
// ---------------------------------------------------------------------------

#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct OIFSFsckReport {
    pub is_clean: u8,
    pub _pad: [u8; 7],
    pub orphan_inodes: u64,
    pub leaked_blocks: u64,
    pub missing_blocks: u64,
    pub cross_linked_blocks: u64,
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct OIFSFragmentationStats {
    pub total_blocks: u64,
    pub used_blocks: u64,
    pub free_blocks: u64,
    pub free_runs: u64,
    pub largest_free_run: u64,
    pub avg_gap_size: f64,
    pub fragmentation_ratio: f64,
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct OIFSDefragStats {
    pub files_processed: u64,
    pub bytes_moved: u64,
    pub blocks_freed: u64,
    pub frag_before: f64,
    pub frag_after: f64,
}

const _: () = {
    assert!(std::mem::size_of::<OIFSFsckReport>() == 40);
    assert!(std::mem::size_of::<OIFSFragmentationStats>() == 56);
    assert!(std::mem::size_of::<OIFSDefragStats>() == 40);
};

/// Runs a full structural consistency check (`fsck`) on the image and writes the summary
/// into `*out_report`.
///
/// Safe on both read-write and read-only handles. Returns `0` on success or `-1` on error.
#[unsafe(no_mangle)]
pub extern "C" fn oifs_verify_integrity(
    handle: *mut OIFSHandle,
    out_report: *mut OIFSFsckReport,
) -> i32 {
    unsafe {
        ffi_with_handle(handle, false, "Panic occurred during verify_integrity", |h| {
            if out_report.is_null() {
                return Err("Null output report pointer provided".to_string());
            }
            let report = h.dm.verify_integrity().map_err(|e| e.to_string())?;
            *out_report = OIFSFsckReport {
                is_clean: u8::from(report.is_clean),
                _pad: [0; 7],
                orphan_inodes: report.orphan_inodes.len() as u64,
                leaked_blocks: report.leaked_blocks.len() as u64,
                missing_blocks: report.missing_blocks.len() as u64,
                cross_linked_blocks: report.cross_linked_blocks.len() as u64,
            };
            Ok(0)
        })
    }
}

/// Analyzes data-block fragmentation and writes metrics into `*out_stats`.
///
/// Safe on both read-write and read-only handles. Returns `0` on success or `-1` on error.
#[unsafe(no_mangle)]
pub extern "C" fn oifs_analyze_fragmentation(
    handle: *mut OIFSHandle,
    out_stats: *mut OIFSFragmentationStats,
) -> i32 {
    unsafe {
        ffi_with_handle(
            handle,
            false,
            "Panic occurred during analyze_fragmentation",
            |h| {
                if out_stats.is_null() {
                    return Err("Null output stats pointer provided".to_string());
                }
                let stats = h.dm.analyze_fragmentation().map_err(|e| e.to_string())?;
                *out_stats = OIFSFragmentationStats {
                    total_blocks: stats.total_blocks as u64,
                    used_blocks: stats.used_blocks as u64,
                    free_blocks: stats.free_blocks as u64,
                    free_runs: stats.free_runs as u64,
                    largest_free_run: stats.largest_free_run as u64,
                    avg_gap_size: stats.avg_gap_size,
                    fragmentation_ratio: stats.fragmentation_ratio,
                };
                Ok(0)
            },
        )
    }
}

/// Runs online in-place defragmentation on `handle` (WAL-atomic COW on journaled images,
/// cycle-aware permutation on non-journaled images).
///
/// Rejects read-only handles cleanly with `DiskManagerError::ReadOnly`.
/// If `out_stats` is non-null, writes defragmentation statistics on success.
/// Returns `0` on success or `-1` on error.
#[unsafe(no_mangle)]
pub extern "C" fn oifs_defragment(handle: *mut OIFSHandle, out_stats: *mut OIFSDefragStats) -> i32 {
    unsafe {
        ffi_with_handle(handle, false, "Panic occurred during defragment", |h| {
            if h.dm.is_read_only() {
                return Err(crate::disk::DiskManagerError::ReadOnly.to_string());
            }
            let backing_path = h.dm.backing_path();
            let path_str = backing_path
                .to_str()
                .ok_or_else(|| "Backing image path is not valid UTF-8".to_string())?;
            let stats = h
                .dm
                .defragment(path_str, crate::disk::DefragMode::InPlace, None)
                .map_err(|e| e.to_string())?;
            if !out_stats.is_null() {
                *out_stats = OIFSDefragStats {
                    files_processed: stats.files_processed as u64,
                    bytes_moved: stats.bytes_moved,
                    blocks_freed: stats.blocks_freed as u64,
                    frag_before: stats.frag_before,
                    frag_after: stats.frag_after,
                };
            }
            Ok(0)
        })
    }
}

// ---------------------------------------------------------------------------
// Dynamic Auto-Grow, Online Resize & Vacuum
// ---------------------------------------------------------------------------

pub const OIFS_RESIZE_METHOD_NO_OP: u8 = 0;
pub const OIFS_RESIZE_METHOD_IN_PLACE: u8 = 1;
pub const OIFS_RESIZE_METHOD_ATOMIC_RELAYOUT: u8 = 2;

#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct OIFSAutoGrowConfig {
    pub enabled: u8,
    pub allow_relayout: u8,
    pub _pad: [u8; 6],
    pub growth_factor: f64,
    pub min_increment_bytes: u64,
    pub max_size_bytes: u64,
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct OIFSResizeStats {
    pub bytes_before: u64,
    pub bytes_after: u64,
    pub blocks_before: u64,
    pub blocks_after: u64,
    pub inodes_before: u64,
    pub inodes_after: u64,
    pub method: u8,
    pub _pad: [u8; 7],
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct OIFSVacuumOptions {
    pub min_headroom_bytes: u64,
    pub min_image_bytes: u64,
    pub headroom_percent: u8,
    pub allow_relayout: u8,
    pub _pad: [u8; 6],
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct OIFSVacuumStats {
    pub bytes_before: u64,
    pub bytes_after: u64,
    pub bytes_reclaimed: u64,
    pub blocks_before: u64,
    pub blocks_after: u64,
    pub blocks_relocated: u64,
    pub method: u8,
    pub _pad: [u8; 7],
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct OIFSBatchCommitResult {
    pub ops_executed: u64,
    pub wal_transactions: u64,
    pub created_count: u64,
}

#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct OIFSByteSlice {
    pub data: *const u8,
    pub len: usize,
}

const _: () = {
    assert!(std::mem::size_of::<OIFSAutoGrowConfig>() == 32);
    assert!(std::mem::size_of::<OIFSResizeStats>() == 56);
    assert!(std::mem::size_of::<OIFSVacuumOptions>() == 24);
    assert!(std::mem::size_of::<OIFSVacuumStats>() == 56);
    assert!(std::mem::size_of::<OIFSBatchCommitResult>() == 24);
    assert!(std::mem::size_of::<OIFSByteSlice>() == 2 * std::mem::size_of::<usize>());
};

#[inline]
const fn resize_method_to_u8(method: crate::disk::ResizeMethod) -> u8 {
    match method {
        crate::disk::ResizeMethod::NoOp => OIFS_RESIZE_METHOD_NO_OP,
        crate::disk::ResizeMethod::InPlace => OIFS_RESIZE_METHOD_IN_PLACE,
        crate::disk::ResizeMethod::AtomicRelayout => OIFS_RESIZE_METHOD_ATOMIC_RELAYOUT,
    }
}

#[inline]
fn ffi_auto_grow_config_to_rust(c: &OIFSAutoGrowConfig) -> crate::disk::AutoGrowConfig {
    let factor = if c.growth_factor.is_finite() && c.growth_factor > 0.0 {
        c.growth_factor.clamp(1.1, 4.0)
    } else {
        1.5
    };
    crate::disk::AutoGrowConfig {
        enabled: c.enabled != 0,
        growth_factor: factor,
        min_increment_bytes: c.min_increment_bytes,
        max_size_bytes: c.max_size_bytes,
        allow_relayout: c.allow_relayout != 0,
    }
}

#[inline]
fn ffi_vacuum_options_to_rust(o: &OIFSVacuumOptions) -> crate::disk::VacuumOptions {
    crate::disk::VacuumOptions {
        min_headroom_bytes: o.min_headroom_bytes,
        headroom_percent: o.headroom_percent.min(100),
        min_image_bytes: o.min_image_bytes,
        allow_relayout: o.allow_relayout != 0,
    }
}

#[inline]
fn write_resize_stats_out(out_stats: *mut OIFSResizeStats, stats: crate::disk::ResizeStats) {
    if !out_stats.is_null() {
        unsafe {
            *out_stats = OIFSResizeStats {
                bytes_before: stats.bytes_before,
                bytes_after: stats.bytes_after,
                blocks_before: stats.blocks_before,
                blocks_after: stats.blocks_after,
                inodes_before: stats.inodes_before,
                inodes_after: stats.inodes_after,
                method: resize_method_to_u8(stats.method),
                _pad: [0; 7],
            };
        }
    }
}

/// Returns the container image size in bytes according to the superblock, or `-1` on error.
#[unsafe(no_mangle)]
pub extern "C" fn oifs_image_size_bytes(handle: *const OIFSHandle) -> i64 {
    unsafe {
        ffi_with_handle(handle, true, "Panic occurred during oifs_image_size_bytes", |h| {
            i64::try_from(h.dm.image_size_bytes())
                .map_err(|_| "Image size overflows i64".to_string())
        })
    }
}

/// Configures dynamic Auto-Grow on `handle` (`NULL` disables auto-grow).
///
/// Rejects read-only handles with `DiskManagerError::ReadOnly`. Returns `0` on success or `-1`.
#[unsafe(no_mangle)]
pub extern "C" fn oifs_set_auto_grow(
    handle: *mut OIFSHandle,
    config: *const OIFSAutoGrowConfig,
) -> i32 {
    unsafe {
        ffi_with_handle(handle, true, "Panic occurred during oifs_set_auto_grow", |h| {
            if h.dm.is_read_only() {
                return Err(crate::disk::DiskManagerError::ReadOnly.to_string());
            }
            let cfg = if config.is_null() {
                crate::disk::AutoGrowConfig::disabled()
            } else {
                ffi_auto_grow_config_to_rust(&*config)
            };
            h.dm.set_auto_grow(cfg);
            Ok(0)
        })
    }
}

/// Reads the current Auto-Grow configuration into `*out_config`. Returns `0` or `-1`.
#[unsafe(no_mangle)]
pub extern "C" fn oifs_get_auto_grow(
    handle: *const OIFSHandle,
    out_config: *mut OIFSAutoGrowConfig,
) -> i32 {
    if handle.is_null() || out_config.is_null() {
        set_thread_last_error(Some("Null argument provided".to_string()));
        return -1;
    }
    unsafe {
        ffi_with_handle(handle, true, "Panic occurred during oifs_get_auto_grow", |h| {
            let cfg = h.dm.auto_grow_config();
            *out_config = OIFSAutoGrowConfig {
                enabled: u8::from(cfg.enabled),
                allow_relayout: u8::from(cfg.allow_relayout),
                _pad: [0; 6],
                growth_factor: cfg.growth_factor,
                min_increment_bytes: cfg.min_increment_bytes,
                max_size_bytes: cfg.max_size_bytes,
            };
            Ok(0)
        })
    }
}

fn ffi_grow_or_resize(
    handle: *mut OIFSHandle,
    new_size_bytes: u64,
    out_stats: *mut OIFSResizeStats,
    grow_only: bool,
) -> i32 {
    let panic_msg = if grow_only {
        "Panic occurred during oifs_grow"
    } else {
        "Panic occurred during oifs_resize"
    };
    unsafe {
        ffi_with_handle(handle, true, panic_msg, |h| {
            let outcome = if grow_only {
                h.dm.grow(new_size_bytes)
            } else {
                h.dm.resize(new_size_bytes)
            };
            let stats = outcome.map_err(|e| e.to_string())?;
            write_resize_stats_out(out_stats, stats);
            Ok(0)
        })
    }
}

/// Explicitly grows the container to at least `new_size_bytes`. Returns `0` or `-1`.
#[unsafe(no_mangle)]
pub extern "C" fn oifs_grow(
    handle: *mut OIFSHandle,
    new_size_bytes: u64,
    out_stats: *mut OIFSResizeStats,
) -> i32 {
    ffi_grow_or_resize(handle, new_size_bytes, out_stats, true)
}

/// Resizes (grows or shrinks) the container to `new_size_bytes`. Returns `0` or `-1`.
#[unsafe(no_mangle)]
pub extern "C" fn oifs_resize(
    handle: *mut OIFSHandle,
    new_size_bytes: u64,
    out_stats: *mut OIFSResizeStats,
) -> i32 {
    ffi_grow_or_resize(handle, new_size_bytes, out_stats, false)
}

/// Compacts free trailing blocks (and optionally rebalances metadata/inode tables) to shrink
/// the container on disk (`options == NULL` uses defaults). Returns `0` or `-1`.
#[unsafe(no_mangle)]
pub extern "C" fn oifs_vacuum(
    handle: *mut OIFSHandle,
    options: *const OIFSVacuumOptions,
    out_stats: *mut OIFSVacuumStats,
) -> i32 {
    unsafe {
        ffi_with_handle(handle, true, "Panic occurred during oifs_vacuum", |h| {
            let opts = if options.is_null() {
                crate::disk::VacuumOptions::default()
            } else {
                ffi_vacuum_options_to_rust(&*options)
            };
            let stats = h.dm.vacuum(opts).map_err(|e| e.to_string())?;
            if !out_stats.is_null() {
                *out_stats = OIFSVacuumStats {
                    bytes_before: stats.bytes_before,
                    bytes_after: stats.bytes_after,
                    bytes_reclaimed: stats.bytes_reclaimed,
                    blocks_before: stats.blocks_before,
                    blocks_after: stats.blocks_after,
                    blocks_relocated: stats.blocks_relocated,
                    method: resize_method_to_u8(stats.method),
                    _pad: [0; 7],
                };
            }
            Ok(0)
        })
    }
}

// ---------------------------------------------------------------------------
// Explicit Multi-Op Write Batch (`OIFSWriteBatch`)
// ---------------------------------------------------------------------------

enum FfiBatchOp {
    CreateFileWithData {
        path: String,
        data: Vec<u8>,
        compression_mode: crate::disk::CompressionMode,
        filter_config: crate::filters::FilterConfig,
    },
    Mkdir {
        path: String,
    },
    Delete {
        path: String,
    },
    Rename {
        old_path: String,
        new_path: String,
    },
}

/// Opaque handle representing a staged multi-operation `WriteBatch`.
pub struct OIFSWriteBatch {
    dm: DiskManager,
    ops: Vec<FfiBatchOp>,
    committed: bool,
}

/// Starts a multi-operation write batch against `handle`. Returns `NULL` on null/read-only handle.
#[unsafe(no_mangle)]
pub extern "C" fn oifs_batch_begin(handle: *mut OIFSHandle) -> *mut OIFSWriteBatch {
    unsafe {
        ffi_with_handle(handle, true, "Panic occurred during oifs_batch_begin", |h| {
            if h.dm.is_read_only() {
                return Err(crate::disk::DiskManagerError::ReadOnly.to_string());
            }
            Ok(Box::into_raw(Box::new(OIFSWriteBatch {
                dm: h.dm.clone(),
                ops: Vec::new(),
                committed: false,
            })))
        })
    }
}

/// Frees an `OIFSWriteBatch` (safe to call on `NULL` or after `oifs_batch_commit`).
#[unsafe(no_mangle)]
pub extern "C" fn oifs_batch_free(batch: *mut OIFSWriteBatch) {
    unsafe { ffi_free_box(batch) }
}

/// Returns the number of queued operations in `batch` (`0` if `NULL`).
#[unsafe(no_mangle)]
pub extern "C" fn oifs_batch_len(batch: *const OIFSWriteBatch) -> usize {
    if batch.is_null() {
        return 0;
    }
    let batch_ref = unsafe { &(*batch) };
    batch_ref.ops.len()
}

fn push_batch_op(batch: *mut OIFSWriteBatch, op: FfiBatchOp) -> i32 {
    if batch.is_null() {
        set_thread_last_error(Some("Null WriteBatch provided".to_string()));
        return -1;
    }
    let batch_ref = unsafe { &mut (*batch) };
    if batch_ref.committed {
        set_thread_last_error(Some("WriteBatch has already been committed".to_string()));
        return -1;
    }
    batch_ref.ops.push(op);
    set_thread_last_error(None);
    0
}

fn ffi_batch_push(
    batch: *mut OIFSWriteBatch,
    build: impl FnOnce() -> Result<FfiBatchOp, &'static str>,
) -> i32 {
    if batch.is_null() {
        set_thread_last_error(Some("Null argument provided".to_string()));
        return -1;
    }
    let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| match build() {
        Ok(op) => push_batch_op(batch, op),
        Err(msg) => {
            set_thread_last_error(Some(msg.to_string()));
            -1
        }
    }));
    res.unwrap_or(-1)
}

/// Queues a `CreateFileWithData` operation into `batch`. Returns `0` or `-1`.
#[unsafe(no_mangle)]
pub extern "C" fn oifs_batch_create_file_with_data(
    batch: *mut OIFSWriteBatch,
    path: *const c_char,
    buf: *const u8,
    buf_size: u64,
    policy_flags: u32,
    zstd_level: i32,
    filter_cfg: *const OIFSFilterConfig,
) -> i32 {
    if path.is_null() || (buf.is_null() && buf_size > 0) {
        set_thread_last_error(Some("Null argument provided".to_string()));
        return -1;
    }
    ffi_batch_push(batch, || {
        let path_str = unsafe { cstr_to_str(path) }?.to_owned();
        let data = ffi_try_copy_slice(unsafe { ffi_slice(buf, buf_size) }?)?;
        Ok(FfiBatchOp::CreateFileWithData {
            path: path_str,
            data,
            compression_mode: policy_to_compression_mode(policy_flags, zstd_level),
            filter_config: unsafe { ffi_filter_config_to_rust(filter_cfg) },
        })
    })
}

/// Queues a `Mkdir` operation into `batch`. Returns `0` or `-1`.
#[unsafe(no_mangle)]
pub extern "C" fn oifs_batch_mkdir(batch: *mut OIFSWriteBatch, path: *const c_char) -> i32 {
    if path.is_null() {
        set_thread_last_error(Some("Null argument provided".to_string()));
        return -1;
    }
    ffi_batch_push(batch, || {
        Ok(FfiBatchOp::Mkdir {
            path: unsafe { cstr_to_str(path) }?.to_owned(),
        })
    })
}

/// Queues a `Delete` operation into `batch`. Returns `0` or `-1`.
#[unsafe(no_mangle)]
pub extern "C" fn oifs_batch_delete(batch: *mut OIFSWriteBatch, path: *const c_char) -> i32 {
    if path.is_null() {
        set_thread_last_error(Some("Null argument provided".to_string()));
        return -1;
    }
    ffi_batch_push(batch, || {
        Ok(FfiBatchOp::Delete {
            path: unsafe { cstr_to_str(path) }?.to_owned(),
        })
    })
}

/// Queues an atomic `Rename` operation into `batch`. Returns `0` or `-1`.
#[unsafe(no_mangle)]
pub extern "C" fn oifs_batch_rename(
    batch: *mut OIFSWriteBatch,
    old_path: *const c_char,
    new_path: *const c_char,
) -> i32 {
    if old_path.is_null() || new_path.is_null() {
        set_thread_last_error(Some("Null argument provided".to_string()));
        return -1;
    }
    ffi_batch_push(batch, || {
        Ok(FfiBatchOp::Rename {
            old_path: unsafe { cstr_to_str(old_path) }?.to_owned(),
            new_path: unsafe { cstr_to_str(new_path) }?.to_owned(),
        })
    })
}

/// Commits all queued operations in `batch` atomically. Returns `0` on success or `-1` on error.
#[unsafe(no_mangle)]
pub extern "C" fn oifs_batch_commit(
    batch: *mut OIFSWriteBatch,
    out_result: *mut OIFSBatchCommitResult,
    out_created_inodes: *mut u64,
    out_created_cap: usize,
) -> i32 {
    if batch.is_null() {
        set_thread_last_error(Some("Null WriteBatch provided".to_string()));
        return -1;
    }
    if out_created_inodes.is_null() && out_created_cap > 0 {
        set_thread_last_error(Some("Null output inode array with non-zero capacity".to_string()));
        return -1;
    }
    if !ffi_slice_bytes_valid(out_created_cap, std::mem::size_of::<u64>()) {
        set_thread_last_error(Some("Output inode capacity exceeds isize::MAX".to_string()));
        return -1;
    }

    let batch_ref = unsafe { &mut (*batch) };
    let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        if batch_ref.committed {
            set_thread_last_error(Some("WriteBatch has already been committed".to_string()));
            return -1;
        }
        if batch_ref.dm.is_read_only() {
            set_thread_last_error(Some(crate::disk::DiskManagerError::ReadOnly.to_string()));
            return -1;
        }
        batch_ref.committed = true;
        let ops = std::mem::take(&mut batch_ref.ops);
        let dm = &batch_ref.dm;

        let commit_res = (|| -> Result<crate::disk::BatchCommitResult, crate::disk::DiskManagerError> {
            let mut wb = dm.begin_write_batch();
            for op in ops {
                match op {
                    FfiBatchOp::CreateFileWithData {
                        path,
                        data,
                        compression_mode,
                        filter_config,
                    } => {
                        let (parent, name) = dm.resolve_parent(&path)?;
                        wb.create_file_with_data_with_filters(
                            parent,
                            name,
                            data,
                            compression_mode,
                            filter_config,
                        );
                    }
                    FfiBatchOp::Mkdir { path } => {
                        let (parent, name) = dm.resolve_parent(&path)?;
                        wb.mkdir(parent, name);
                    }
                    FfiBatchOp::Delete { path } => {
                        let (parent, name) = dm.resolve_parent(&path)?;
                        wb.delete(parent, name);
                    }
                    FfiBatchOp::Rename { old_path, new_path } => {
                        let (old_parent, old_name) = dm.resolve_parent(&old_path)?;
                        let (new_parent, new_name) = dm.resolve_parent(&new_path)?;
                        wb.rename(old_parent, old_name, new_parent, new_name);
                    }
                }
            }
            wb.commit()
        })();

        match commit_res {
            Ok(stats) => {
                if !out_created_inodes.is_null() && out_created_cap > 0 {
                    let to_copy = stats.created_inodes.len().min(out_created_cap);
                    if to_copy > 0 {
                        unsafe {
                            std::ptr::copy_nonoverlapping(
                                stats.created_inodes.as_ptr(),
                                out_created_inodes,
                                to_copy,
                            );
                        }
                    }
                }
                if !out_result.is_null() {
                    unsafe {
                        *out_result = OIFSBatchCommitResult {
                            ops_executed: stats.ops_executed as u64,
                            wal_transactions: stats.wal_transactions as u64,
                            created_count: stats.created_inodes.len() as u64,
                        };
                    }
                }
                set_thread_last_error(None);
                0
            }
            Err(e) => {
                set_thread_last_error(Some(e.to_string()));
                -1
            }
        }
    }));
    res.unwrap_or_else(|_| {
        set_thread_last_error(Some("Panic occurred during oifs_batch_commit".to_string()));
        -1
    })
}

// ---------------------------------------------------------------------------
// Custom Zstd Dictionary Management & Training
// ---------------------------------------------------------------------------

fn copy_dict_bytes_to_out(dict: &[u8], out_buf: *mut u8, out_cap: usize) -> Result<i64, String> {
    if out_buf.is_null() || out_cap == 0 {
        return Err("Output dictionary buffer is null or empty".to_string());
    }
    let out_slice = unsafe { ffi_slice_mut(out_buf, out_cap as u64) }.map_err(str::to_owned)?;
    if dict.len() > out_slice.len() {
        return Err(format!(
            "Trained dictionary requires {} bytes, output buffer capacity is {}",
            dict.len(),
            out_slice.len()
        ));
    }
    out_slice[..dict.len()].copy_from_slice(dict);
    i64::try_from(dict.len()).map_err(|_| "Dictionary length overflows i64".to_string())
}

/// Registers a trained Zstd dictionary on `handle` (optionally setting it as the active
/// default when `set_as_default != 0`). Returns the 32-bit `dict_id` (`> 0`) or `-1` on error.
#[unsafe(no_mangle)]
pub extern "C" fn oifs_register_zstd_dict(
    handle: *mut OIFSHandle,
    dict_buf: *const u8,
    dict_len: usize,
    set_as_default: u8,
) -> i64 {
    unsafe {
        ffi_with_handle(
            handle,
            true,
            "Panic occurred during oifs_register_zstd_dict",
            |h| {
                if dict_buf.is_null() && dict_len > 0 {
                    return Err("Null dictionary buffer provided".to_string());
                }
                let dict_bytes = ffi_slice(dict_buf, dict_len as u64).map_err(str::to_owned)?;
                let result = if set_as_default != 0 {
                    h.dm.register_and_use_zstd_dict(dict_bytes)
                } else {
                    h.dm.register_zstd_dict(dict_bytes)
                };
                result.map(i64::from).map_err(|e| e.to_string())
            },
        )
    }
}

/// Sets or clears (`dict_id == 0`) the active default Zstd compression dictionary. Returns `0` or `-1`.
#[unsafe(no_mangle)]
pub extern "C" fn oifs_set_default_zstd_dict(handle: *mut OIFSHandle, dict_id: u32) -> i32 {
    unsafe {
        ffi_with_handle(
            handle,
            true,
            "Panic occurred during oifs_set_default_zstd_dict",
            |h| {
                let id = if dict_id == 0 { None } else { Some(dict_id) };
                h.dm.set_default_zstd_dict(id).map_err(|e| e.to_string())?;
                Ok(0)
            },
        )
    }
}

/// Returns the active default Zstd `dict_id` (`> 0`), `0` if none is active, or `-1` on error.
#[unsafe(no_mangle)]
pub extern "C" fn oifs_default_zstd_dict_id(handle: *const OIFSHandle) -> i64 {
    unsafe {
        ffi_with_handle(handle, true, "Panic occurred during oifs_default_zstd_dict_id", |h| {
            Ok(h.dm.default_zstd_dict_id().map_or(0, i64::from))
        })
    }
}

/// Unregisters a Zstd dictionary by `dict_id`. Returns `1` if removed, `0` if absent, or `-1` on error.
#[unsafe(no_mangle)]
pub extern "C" fn oifs_unregister_zstd_dict(handle: *mut OIFSHandle, dict_id: u32) -> i32 {
    unsafe {
        ffi_with_handle(handle, true, "Panic occurred during oifs_unregister_zstd_dict", |h| {
            Ok(i32::from(h.dm.unregister_zstd_dict(dict_id)))
        })
    }
}

/// Clears all registered Zstd dictionaries from `handle`. Returns `0` or `-1` on null handle.
#[unsafe(no_mangle)]
pub extern "C" fn oifs_clear_zstd_dicts(handle: *mut OIFSHandle) -> i32 {
    unsafe {
        ffi_with_handle(handle, true, "Panic occurred during oifs_clear_zstd_dicts", |h| {
            h.dm.clear_zstd_dicts();
            Ok(0)
        })
    }
}

/// Writes up to `cap` sorted registered Zstd `dict_id`s into `out_ids`.
/// Returns total registered count (`>= 0`) on success, or `-1` on error.
#[unsafe(no_mangle)]
pub extern "C" fn oifs_registered_zstd_dict_ids(
    handle: *const OIFSHandle,
    out_ids: *mut u32,
    cap: usize,
) -> i64 {
    unsafe {
        ffi_with_handle(
            handle,
            true,
            "Panic occurred during oifs_registered_zstd_dict_ids",
            |h| {
                if out_ids.is_null() && cap > 0 {
                    return Err("Null output dictionary ID array provided".to_string());
                }
                if !ffi_slice_bytes_valid(cap, std::mem::size_of::<u32>()) {
                    return Err("Dictionary ID buffer capacity exceeds isize::MAX".to_string());
                }
                let ids = h.dm.registered_zstd_dict_ids();
                if !out_ids.is_null() && cap > 0 {
                    let to_copy = ids.len().min(cap);
                    if to_copy > 0 {
                        std::ptr::copy_nonoverlapping(ids.as_ptr(), out_ids, to_copy);
                    }
                }
                i64::try_from(ids.len())
                    .map_err(|_| "Registered dictionary count overflows i64".to_string())
            },
        )
    }
}

/// Trains a Zstd dictionary from caller-provided sample buffers into `out_buf[..out_cap]`.
/// Returns the trained dictionary byte length on success, or `-1` on error.
#[unsafe(no_mangle)]
pub extern "C" fn oifs_train_zstd_dict(
    samples: *const OIFSByteSlice,
    sample_count: usize,
    max_dict_bytes: usize,
    out_buf: *mut u8,
    out_cap: usize,
) -> i64 {
    if (samples.is_null() && sample_count > 0) || out_buf.is_null() || out_cap == 0 {
        set_thread_last_error(Some("Null or empty argument provided".to_string()));
        return -1;
    }
    if !ffi_slice_bytes_valid(sample_count, std::mem::size_of::<OIFSByteSlice>()) {
        set_thread_last_error(Some("Sample slice array exceeds isize::MAX".to_string()));
        return -1;
    }
    let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let mut refs = match ffi_try_vec_with_capacity(sample_count) {
            Ok(v) => v,
            Err(msg) => {
                set_thread_last_error(Some(msg.to_string()));
                return -1;
            }
        };
        let slice_arr = if sample_count == 0 {
            &[][..]
        } else {
            unsafe { std::slice::from_raw_parts(samples, sample_count) }
        };
        for s in slice_arr {
            match unsafe { ffi_slice(s.data, s.len as u64) } {
                Ok(bytes) => refs.push(bytes),
                Err(msg) => {
                    set_thread_last_error(Some(msg.to_string()));
                    return -1;
                }
            }
        }
        match DiskManager::train_zstd_dict(&refs, max_dict_bytes) {
            Ok(dict) => match copy_dict_bytes_to_out(&dict, out_buf, out_cap) {
                Ok(len) => {
                    set_thread_last_error(None);
                    len
                }
                Err(msg) => {
                    set_thread_last_error(Some(msg));
                    -1
                }
            },
            Err(e) => {
                set_thread_last_error(Some(e.to_string()));
                -1
            }
        }
    }));
    res.unwrap_or_else(|_| {
        set_thread_last_error(Some("Panic occurred during oifs_train_zstd_dict".to_string()));
        -1
    })
}

/// Trains a Zstd dictionary directly from regular files inside `dir_path` in the OIFS image
/// (`NULL`, `""`, or `"/"` uses root). Returns trained byte length or `-1` on error.
#[unsafe(no_mangle)]
pub extern "C" fn oifs_train_zstd_dict_from_dir(
    handle: *mut OIFSHandle,
    dir_path: *const c_char,
    max_dict_bytes: usize,
    max_samples: usize,
    out_buf: *mut u8,
    out_cap: usize,
) -> i64 {
    unsafe {
        ffi_with_handle(
            handle,
            true,
            "Panic occurred during oifs_train_zstd_dict_from_dir",
            |h| {
                if out_buf.is_null() || out_cap == 0 {
                    return Err("Null or empty output dictionary buffer".to_string());
                }
                let dir_inode_id = if dir_path.is_null() {
                    h.dm.superblock().root_inode
                } else {
                    let path_str = cstr_to_str(dir_path).map_err(str::to_owned)?;
                    if path_str.is_empty() || path_str == "/" || path_str == "." {
                        h.dm.superblock().root_inode
                    } else {
                        h.dm.resolve_path(path_str).map_err(|e| e.to_string())?
                    }
                };
                let dict = h
                    .dm
                    .train_zstd_dict_from_dir(dir_inode_id, max_dict_bytes, max_samples)
                    .map_err(|e| e.to_string())?;
                copy_dict_bytes_to_out(&dict, out_buf, out_cap)
            },
        )
    }
}

// ---------------------------------------------------------------------------
// Runtime Observability Metrics (#10), Sparse Seeking (#9a), & POSIX Xattr (#9b)
// ---------------------------------------------------------------------------

pub const OIFS_XATTR_CREATE: u32 = crate::xattr::XATTR_CREATE;
pub const OIFS_XATTR_REPLACE: u32 = crate::xattr::XATTR_REPLACE;
pub const OIFS_XATTR_NOT_FOUND: i64 = -2;

#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct OIFSLatencyStats {
    pub count: u64,
    pub sum_ns: u64,
    pub mean_ns: u64,
    pub p50_ns: u64,
    pub p95_ns: u64,
    pub p99_ns: u64,
    pub max_ns: u64,
}

impl From<crate::metrics::LatencyStats> for OIFSLatencyStats {
    #[inline]
    fn from(s: crate::metrics::LatencyStats) -> Self {
        Self {
            count: s.count,
            sum_ns: s.sum_ns,
            mean_ns: s.mean_ns,
            p50_ns: s.p50_ns,
            p95_ns: s.p95_ns,
            p99_ns: s.p99_ns,
            max_ns: s.max_ns,
        }
    }
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct OIFSCacheMetrics {
    pub hits: u64,
    pub misses: u64,
    pub evictions: u64,
}

impl From<crate::metrics::CacheMetrics> for OIFSCacheMetrics {
    #[inline]
    fn from(c: crate::metrics::CacheMetrics) -> Self {
        Self {
            hits: c.hits,
            misses: c.misses,
            evictions: c.evictions,
        }
    }
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct OIFSMetricsSnapshot {
    pub enabled: u8,
    pub _pad: [u8; 7],
    pub read: OIFSLatencyStats,
    pub write: OIFSLatencyStats,
    pub metadata: OIFSLatencyStats,
    pub lookup: OIFSLatencyStats,
    pub flush: OIFSLatencyStats,
    pub lock_wait: OIFSLatencyStats,
    pub storage_sync: OIFSLatencyStats,
    pub ipc_rtt: OIFSLatencyStats,
    pub bytes_read: u64,
    pub bytes_written: u64,
    pub wal_commits: u64,
    pub wal_checkpoints: u64,
    pub inode_cache: OIFSCacheMetrics,
    pub dir_cache: OIFSCacheMetrics,
    pub chunk_read_cache: OIFSCacheMetrics,
    pub decoded_blob_cache: OIFSCacheMetrics,
    pub metadata_block_cache: OIFSCacheMetrics,
    pub data_page_cache: OIFSCacheMetrics,
}

/// Writes the current runtime observability metrics snapshot into `*out_metrics`.
/// Returns `0` on success, `-1` on error.
#[unsafe(no_mangle)]
pub extern "C" fn oifs_get_metrics(
    handle: *const OIFSHandle,
    out_metrics: *mut OIFSMetricsSnapshot,
) -> i32 {
    unsafe {
        ffi_with_handle(handle, false, "Panic occurred during oifs_get_metrics", |h| {
            if out_metrics.is_null() {
                return Err("Null output metrics pointer provided".to_string());
            }
            let snap = h.dm.metrics_snapshot();
            *out_metrics = OIFSMetricsSnapshot {
                enabled: u8::from(snap.enabled),
                _pad: [0; 7],
                read: snap.read.into(),
                write: snap.write.into(),
                metadata: snap.metadata.into(),
                lookup: snap.lookup.into(),
                flush: snap.flush.into(),
                lock_wait: snap.lock_wait.into(),
                storage_sync: snap.storage_sync.into(),
                ipc_rtt: snap.ipc_rtt.into(),
                bytes_read: snap.bytes_read,
                bytes_written: snap.bytes_written,
                wal_commits: snap.wal_commits,
                wal_checkpoints: snap.wal_checkpoints,
                inode_cache: snap.inode_cache.into(),
                dir_cache: snap.dir_cache.into(),
                chunk_read_cache: snap.chunk_read_cache.into(),
                decoded_blob_cache: snap.decoded_blob_cache.into(),
                metadata_block_cache: snap.metadata_block_cache.into(),
                data_page_cache: snap.data_page_cache.into(),
            };
            Ok(0)
        })
    }
}

/// Resets all runtime latency histograms, I/O/WAL counters, and cache counters to zero.
/// Returns `0` on success, `-1` on error.
#[unsafe(no_mangle)]
pub extern "C" fn oifs_reset_metrics(handle: *mut OIFSHandle) -> i32 {
    unsafe {
        ffi_with_handle(
            handle,
            false,
            "Panic occurred during oifs_reset_metrics",
            |h| {
                h.dm.reset_metrics();
                Ok(0)
            },
        )
    }
}

/// Enables (`enabled != 0`) or disables (`enabled == 0`) runtime metrics recording.
/// Returns `0` on success, `-1` on error.
#[unsafe(no_mangle)]
pub extern "C" fn oifs_set_metrics_enabled(handle: *mut OIFSHandle, enabled: u8) -> i32 {
    unsafe {
        ffi_with_handle(
            handle,
            false,
            "Panic occurred during oifs_set_metrics_enabled",
            |h| {
                h.dm.set_metrics_enabled(enabled != 0);
                Ok(0)
            },
        )
    }
}

/// Seeks to the next allocated data byte offset `>= offset` (`SEEK_DATA`).
///
/// Returns `1` (setting `*out_offset`) if found, `0` if none (`ENXIO`), or `-1` on error.
#[unsafe(no_mangle)]
pub extern "C" fn oifs_seek_data(
    handle: *const OIFSHandle,
    inode_id: u64,
    offset: u64,
    out_offset: *mut u64,
) -> i32 {
    unsafe {
        ffi_with_handle(handle, false, "Panic occurred during oifs_seek_data", |h| {
            if out_offset.is_null() {
                return Err("Null output offset pointer provided".to_string());
            }
            match h.dm.seek_data(inode_id, offset).map_err(|e| e.to_string())? {
                Some(pos) => {
                    *out_offset = pos;
                    Ok(1)
                }
                None => Ok(0),
            }
        })
    }
}

/// Seeks to the next sparse hole (or EOF) byte offset `>= offset` (`SEEK_HOLE`).
///
/// Returns `1` (setting `*out_offset`) if found, `0` if `offset >= file_size` (`ENXIO`), or `-1` on error.
#[unsafe(no_mangle)]
pub extern "C" fn oifs_seek_hole(
    handle: *const OIFSHandle,
    inode_id: u64,
    offset: u64,
    out_offset: *mut u64,
) -> i32 {
    unsafe {
        ffi_with_handle(handle, false, "Panic occurred during oifs_seek_hole", |h| {
            if out_offset.is_null() {
                return Err("Null output offset pointer provided".to_string());
            }
            match h.dm.seek_hole(inode_id, offset).map_err(|e| e.to_string())? {
                Some(pos) => {
                    *out_offset = pos;
                    Ok(1)
                }
                None => Ok(0),
            }
        })
    }
}

/// Sets or updates an extended attribute on `path`.
/// Returns `0` on success or `-1` on error.
#[unsafe(no_mangle)]
pub extern "C" fn oifs_set_xattr(
    handle: *mut OIFSHandle,
    path: *const c_char,
    name: *const c_char,
    value: *const u8,
    value_len: usize,
    flags: u32,
) -> i32 {
    unsafe {
        ffi_with_handle(handle, false, "Panic occurred during oifs_set_xattr", |h| {
            let path_str = cstr_to_str(path).map_err(str::to_owned)?;
            let name_str = cstr_to_str(name).map_err(str::to_owned)?;
            let val_slice = ffi_slice(value, value_len as u64).map_err(str::to_owned)?;
            let inode_id = h.dm.resolve_path(path_str).map_err(|e| e.to_string())?;
            h.dm.set_xattr(inode_id, name_str, val_slice, flags)
                .map_err(|e| e.to_string())?;
            Ok(0)
        })
    }
}

/// Reads an extended attribute `name` from `path`.
///
/// - If `out_buf == NULL && out_cap == 0`, probes and returns the exact attribute byte length (`>= 0`).
/// - Returns `>= 0` (the total attribute byte length) on success (returning `-1` with an error if
///   `out_cap < total_len`), `-2` (`OIFS_XATTR_NOT_FOUND`) when absent, or `-1` on error.
#[unsafe(no_mangle)]
pub extern "C" fn oifs_get_xattr(
    handle: *const OIFSHandle,
    path: *const c_char,
    name: *const c_char,
    out_buf: *mut u8,
    out_cap: usize,
) -> i64 {
    unsafe {
        ffi_with_handle(handle, false, "Panic occurred during oifs_get_xattr", |h| {
            if out_buf.is_null() && out_cap > 0 {
                return Err("Null output buffer with non-zero capacity".to_string());
            }
            if !ffi_slice_bytes_valid(out_cap, 1) {
                return Err("Output capacity exceeds isize::MAX".to_string());
            }
            let path_str = cstr_to_str(path).map_err(str::to_owned)?;
            let name_str = cstr_to_str(name).map_err(str::to_owned)?;
            let inode_id = h.dm.resolve_path(path_str).map_err(|e| e.to_string())?;
            let Some(val) = h.dm.get_xattr(inode_id, name_str).map_err(|e| e.to_string())? else {
                return Ok(OIFS_XATTR_NOT_FOUND);
            };
            let total = i64::try_from(val.len()).map_err(|_| "xattr size overflow".to_string())?;
            if out_buf.is_null() && out_cap == 0 {
                return Ok(total);
            }
            if out_cap < val.len() {
                return Err(format!(
                    "Buffer too small ({out_cap} bytes provided, need {})",
                    val.len()
                ));
            }
            if !val.is_empty() {
                std::ptr::copy_nonoverlapping(val.as_ptr(), out_buf, val.len());
            }
            Ok(total)
        })
    }
}

/// Lists all extended attribute names on `path` as `\0`-delimited UTF-8 strings.
///
/// - If `out_buf == NULL && out_cap == 0`, probes and returns the exact byte length (`>= 0`).
/// - Returns total byte length (`>= 0`) on success, or `-1` on error/insufficient capacity.
#[unsafe(no_mangle)]
pub extern "C" fn oifs_list_xattrs(
    handle: *const OIFSHandle,
    path: *const c_char,
    out_buf: *mut u8,
    out_cap: usize,
) -> i64 {
    unsafe {
        ffi_with_handle(handle, false, "Panic occurred during oifs_list_xattrs", |h| {
            if out_buf.is_null() && out_cap > 0 {
                return Err("Null output buffer with non-zero capacity".to_string());
            }
            if !ffi_slice_bytes_valid(out_cap, 1) {
                return Err("Output capacity exceeds isize::MAX".to_string());
            }
            let path_str = cstr_to_str(path).map_err(str::to_owned)?;
            let inode_id = h.dm.resolve_path(path_str).map_err(|e| e.to_string())?;
            let list = h.dm.list_xattrs_nul(inode_id).map_err(|e| e.to_string())?;
            let total =
                i64::try_from(list.len()).map_err(|_| "xattr list size overflow".to_string())?;
            if out_buf.is_null() && out_cap == 0 {
                return Ok(total);
            }
            if out_cap < list.len() {
                return Err(format!(
                    "Buffer too small ({out_cap} bytes provided, need {})",
                    list.len()
                ));
            }
            if !list.is_empty() {
                std::ptr::copy_nonoverlapping(list.as_ptr(), out_buf, list.len());
            }
            Ok(total)
        })
    }
}

/// Removes extended attribute `name` from `path`.
/// Returns `1` if removed, `0` if not present, or `-1` on error.
#[unsafe(no_mangle)]
pub extern "C" fn oifs_remove_xattr(
    handle: *mut OIFSHandle,
    path: *const c_char,
    name: *const c_char,
) -> i32 {
    unsafe {
        ffi_with_handle(
            handle,
            false,
            "Panic occurred during oifs_remove_xattr",
            |h| {
                let path_str = cstr_to_str(path).map_err(str::to_owned)?;
                let name_str = cstr_to_str(name).map_err(str::to_owned)?;
                let inode_id = h.dm.resolve_path(path_str).map_err(|e| e.to_string())?;
                let removed = h
                    .dm
                    .remove_xattr(inode_id, name_str)
                    .map_err(|e| e.to_string())?;
                Ok(i32::from(removed))
            },
        )
    }
}

#[cfg(kani)]
mod verification {
    use super::*;

    /// Formally prove that oifs_check_version adheres strictly to the version policy:
    /// - Returns OIFS_VERSION_COMPAT_OK (0) iff req_code == OIFS_VERSION_CODE
    /// - Returns OIFS_VERSION_COMPAT_WARN (1) iff req_code < OIFS_VERSION_CODE (newer library)
    /// - Returns OIFS_VERSION_COMPAT_ERR (-1) iff req_code > OIFS_VERSION_CODE (outdated library)
    /// - Never overflows or panics for ANY symbolic (req_major, req_minor, req_patch).
    #[kani::proof]
    fn proof_oifs_check_version_policy_soundness() {
        let req_major: u32 = kani::any();
        let req_minor: u32 = kani::any();
        let req_patch: u32 = kani::any();

        let res = oifs_check_version(req_major, req_minor, req_patch);
        let req_code = make_version_code(req_major, req_minor, req_patch);

        if req_code == OIFS_VERSION_CODE {
            assert_eq!(res, OIFS_VERSION_COMPAT_OK);
        } else if req_code < OIFS_VERSION_CODE {
            assert_eq!(res, OIFS_VERSION_COMPAT_WARN);
        } else {
            assert_eq!(res, OIFS_VERSION_COMPAT_ERR);
        }
    }

    /// Formally prove that `policy_to_compression_mode` is total and panic-free for
    /// all symbolic `(policy_flags, zstd_level)` inputs and adheres to the precedence order
    /// (`SEEKABLE_64K > RAW > STREAM > DEFAULT`).
    #[kani::proof]
    fn proof_policy_to_compression_mode_total_and_panic_free() {
        let policy_flags: u32 = kani::any();
        let zstd_level: i32 = kani::any();

        let mode = policy_to_compression_mode(policy_flags, zstd_level);
        if policy_flags & OIFS_WRITE_POLICY_SEEKABLE_64K != 0 {
            assert_eq!(
                mode,
                crate::disk::CompressionMode::Seekable {
                    chunk_size: crate::inode::CHUNK_SIZE_64K as u32,
                    level: zstd_level,
                }
            );
        } else if policy_flags & OIFS_WRITE_POLICY_RAW != 0 {
            assert_eq!(mode, crate::disk::CompressionMode::Never);
        } else if policy_flags & OIFS_WRITE_POLICY_STREAM != 0 {
            assert_eq!(
                mode,
                crate::disk::CompressionMode::Stream { level: zstd_level }
            );
        } else {
            assert_eq!(mode, crate::disk::CompressionMode::Auto);
        }
    }

    /// Formally prove that `resize_method_to_u8`, `ffi_auto_grow_config_to_rust`, and
    /// `ffi_vacuum_options_to_rust` are total, panic-free, and preserve safety bounds for all
    /// symbolic FFI inputs (including non-finite `growth_factor` and `headroom_percent > 100`).
    #[kani::proof]
    fn proof_ffi_resize_and_autogrow_conversions_total() {
        assert_eq!(
            resize_method_to_u8(crate::disk::ResizeMethod::NoOp),
            OIFS_RESIZE_METHOD_NO_OP
        );
        assert_eq!(
            resize_method_to_u8(crate::disk::ResizeMethod::InPlace),
            OIFS_RESIZE_METHOD_IN_PLACE
        );
        assert_eq!(
            resize_method_to_u8(crate::disk::ResizeMethod::AtomicRelayout),
            OIFS_RESIZE_METHOD_ATOMIC_RELAYOUT
        );

        let raw_cfg = OIFSAutoGrowConfig {
            enabled: kani::any(),
            allow_relayout: kani::any(),
            _pad: [0; 6],
            growth_factor: kani::any(),
            min_increment_bytes: kani::any(),
            max_size_bytes: kani::any(),
        };
        let cfg = ffi_auto_grow_config_to_rust(&raw_cfg);
        assert!(cfg.growth_factor.is_finite());
        assert!(cfg.growth_factor >= 1.1 && cfg.growth_factor <= 4.0);
        assert_eq!(cfg.enabled, raw_cfg.enabled != 0);
        assert_eq!(cfg.allow_relayout, raw_cfg.allow_relayout != 0);
        assert_eq!(cfg.min_increment_bytes, raw_cfg.min_increment_bytes);
        assert_eq!(cfg.max_size_bytes, raw_cfg.max_size_bytes);

        let raw_vac = OIFSVacuumOptions {
            min_headroom_bytes: kani::any(),
            min_image_bytes: kani::any(),
            headroom_percent: kani::any(),
            allow_relayout: kani::any(),
            _pad: [0; 6],
        };
        let vac = ffi_vacuum_options_to_rust(&raw_vac);
        assert!(vac.headroom_percent <= 100);
        assert_eq!(vac.min_headroom_bytes, raw_vac.min_headroom_bytes);
        assert_eq!(vac.min_image_bytes, raw_vac.min_image_bytes);
        assert_eq!(vac.allow_relayout, raw_vac.allow_relayout != 0);
    }
}

#[path = "ffi_shared.rs"]
mod shared;
pub use shared::*;

#[cfg(test)]
mod wave1_tests {
    use super::*;

    #[test]
    fn test_w1_ffi_async_poll_and_concurrent_wait_do_not_report_ready_mid_flight() {
        use std::sync::{
            Arc, Condvar, Mutex,
            atomic::{AtomicBool, Ordering},
        };

        let gate = Arc::new((Mutex::new(false), Condvar::new()));
        let entered_task = Arc::new(AtomicBool::new(false));
        let finished_write = Arc::new(AtomicBool::new(false));

        let gate_bg = Arc::clone(&gate);
        let entered_bg = Arc::clone(&entered_task);
        let written_bg = Arc::clone(&finished_write);

        let task = crate::disk::OifsAsyncTask::spawn_with_drop_policy(
            move || {
                entered_bg.store(true, Ordering::Release);
                let (lock, cv) = &*gate_bg;
                let mut g = lock.lock().unwrap();
                while !*g {
                    g = cv.wait(g).unwrap();
                }
                written_bg.store(true, Ordering::Release);
                Ok(42i64)
            },
            true,
        );

        let fut_addr = OIFSAsyncFuture::into_raw(task) as usize;
        while !entered_task.load(Ordering::Acquire) {
            std::thread::yield_now();
        }
        assert_eq!(oifs_async_poll(fut_addr as *const OIFSAsyncFuture), 0);

        let wait1_done = Arc::new(AtomicBool::new(false));
        let wait1_done_t = Arc::clone(&wait1_done);
        let h1 = std::thread::spawn(move || {
            let v = oifs_async_wait(fut_addr as *mut OIFSAsyncFuture);
            wait1_done_t.store(true, Ordering::Release);
            v
        });

        // Give Thread 1 a moment to enter `Waiting` state inside `oifs_async_wait`.
        std::thread::sleep(std::time::Duration::from_millis(25));
        assert!(
            !wait1_done.load(Ordering::Acquire),
            "first waiter returned prematurely"
        );
        // Critical regression check: poll must NOT return 1 while task is still in `Waiting`!
        assert_eq!(
            oifs_async_poll(fut_addr as *const OIFSAsyncFuture),
            0,
            "oifs_async_poll must return 0 while oifs_async_wait is in flight"
        );

        let wait2_done = Arc::new(AtomicBool::new(false));
        let wait2_done_t = Arc::clone(&wait2_done);
        let written_t2 = Arc::clone(&finished_write);
        let wait2_saw_written = Arc::new(AtomicBool::new(false));
        let wait2_saw_written_t = Arc::clone(&wait2_saw_written);
        let h2 = std::thread::spawn(move || {
            let v = oifs_async_wait(fut_addr as *mut OIFSAsyncFuture);
            wait2_saw_written_t.store(written_t2.load(Ordering::Acquire), Ordering::Release);
            wait2_done_t.store(true, Ordering::Release);
            v
        });

        std::thread::sleep(std::time::Duration::from_millis(25));
        assert!(
            !wait2_done.load(Ordering::Acquire),
            "concurrent second oifs_async_wait returned before background write finished!"
        );

        // Release background worker.
        {
            let (lock, cv) = &*gate;
            let mut g = lock.lock().unwrap();
            *g = true;
            cv.notify_all();
        }

        assert_eq!(h1.join().unwrap(), 42);
        assert_eq!(h2.join().unwrap(), -1);
        assert!(
            wait2_saw_written.load(Ordering::Acquire),
            "second waiter must only wake AFTER background buffer write finished"
        );
        assert_eq!(oifs_async_poll(fut_addr as *const OIFSAsyncFuture), 1);
        oifs_async_free(fut_addr as *mut OIFSAsyncFuture);
    }

    #[test]
    fn test_w1_ffi_fallible_alloc_rejects_huge_counts_without_abort() {
        let dir = tempfile::tempdir().unwrap();
        let img = dir.path().join("ffi_alloc_bounds.img");
        let path_c = CString::new(img.to_str().unwrap()).unwrap();
        let handle = oifs_open(path_c.as_ptr(), 4 * 1024 * 1024);
        assert!(!handle.is_null());

        let max_items = (isize::MAX as usize) / std::mem::size_of::<OIFSReadBatchItem>();
        let mut dummy_item = OIFSReadBatchItem {
            inode_id: 0,
            offset: 0,
            buf: ptr::null_mut(),
            buf_size: 0,
            result: 0,
        };
        assert_eq!(
            oifs_read_at_batch(handle, &mut dummy_item, max_items),
            -1,
            "oifs_read_at_batch must fail gracefully without SIGABRT on huge count"
        );

        let max_samples = (isize::MAX as usize) / std::mem::size_of::<OIFSByteSlice>();
        let dummy_sample = OIFSByteSlice {
            data: ptr::null(),
            len: 0,
        };
        let mut out_dict = [0u8; 64];
        assert_eq!(
            oifs_train_zstd_dict(
                &dummy_sample,
                max_samples,
                4096,
                out_dict.as_mut_ptr(),
                out_dict.len(),
            ),
            -1,
            "oifs_train_zstd_dict must fail gracefully without SIGABRT on huge sample_count"
        );

        oifs_close(handle);
    }

    #[test]
    fn test_w2_ffi_last_error_safe_during_tls_teardown() {
        let h = std::thread::spawn(|| {
            struct TlsDropProbe;
            impl Drop for TlsDropProbe {
                fn drop(&mut self) {
                    // Record error, clear/open with null during TLS destruction; must not panic!
                    assert!(oifs_open(ptr::null(), 0).is_null());
                    let mut err_buf = [0 as c_char; 64];
                    let _ = oifs_last_error(ptr::null_mut(), err_buf.as_mut_ptr(), err_buf.len() as u32);
                }
            }
            thread_local! {
                static PROBE: std::cell::RefCell<Option<TlsDropProbe>> =
                    const { std::cell::RefCell::new(Some(TlsDropProbe)) };
            }
            PROBE.with(|c| {
                assert!(c.borrow().is_some());
            });
            set_thread_last_error(Some("tls error".to_string()));
            assert!(!get_thread_last_error().is_none());
        });
        h.join().expect("thread TLS teardown must not panic");
    }

    #[test]
    fn test_w2_ffi_open_with_password_rejects_empty_and_preserves_existing_file() {
        let dir = tempfile::tempdir().unwrap();
        let img = dir.path().join("ffi_pwd_open.img");
        let path_c = CString::new(img.to_str().unwrap()).unwrap();
        let empty_c = CString::new("").unwrap();
        let pwd_c = CString::new("strong-ffi-pwd").unwrap();

        // Explicit non-NULL "" must fail instead of silently opening unencrypted.
        assert!(oifs_open_with_password(path_c.as_ptr(), 4 * 1024 * 1024, empty_c.as_ptr()).is_null());
        assert!(!img.exists());

        // Concurrent/repeated opens must never truncate an already-initialized encrypted image.
        let h1 = oifs_open_with_password(path_c.as_ptr(), 4 * 1024 * 1024, pwd_c.as_ptr());
        assert!(!h1.is_null());
        let fname = CString::new("/keep.txt").unwrap();
        let data = b"must-not-be-truncated";
        assert_eq!(oifs_write_file(h1, fname.as_ptr(), data.as_ptr(), data.len() as u64), 0);
        oifs_close(h1);

        let h2 = oifs_open_with_password(path_c.as_ptr(), 4 * 1024 * 1024, pwd_c.as_ptr());
        assert!(!h2.is_null());
        let mut out = vec![0u8; data.len() + 16];
        assert_eq!(
            oifs_read_file(h2, fname.as_ptr(), out.as_mut_ptr(), out.len() as u64),
            data.len() as i64
        );
        assert_eq!(&out[..data.len()], data);
        oifs_close(h2);
    }

    #[test]
    fn test_w2_ffi_read_at_batch_rejects_overlap_with_items_descriptor_array() {
        let dir = tempfile::tempdir().unwrap();
        let img = dir.path().join("ffi_batch_alias.img");
        let path_c = CString::new(img.to_str().unwrap()).unwrap();
        let handle = oifs_open(path_c.as_ptr(), 4 * 1024 * 1024);
        assert!(!handle.is_null());

        let fname = CString::new("/a.bin").unwrap();
        let payload = [0xABu8; 64];
        assert_eq!(
            oifs_write_file(handle, fname.as_ptr(), payload.as_ptr(), payload.len() as u64),
            0
        );
        let h_ref = unsafe { &*handle };
        let ino = h_ref.dm.resolve_path("/a.bin").unwrap();

        let mut items = [OIFSReadBatchItem {
            inode_id: ino,
            offset: 0,
            buf: ptr::null_mut(),
            buf_size: 8,
            result: 99,
        }];
        // Point `item.buf` straight back into the `items` descriptor array itself.
        items[0].buf = items.as_mut_ptr().cast::<u8>();
        let rc = oifs_read_at_batch(handle, items.as_mut_ptr(), items.len());
        assert_eq!(rc, -1);
        assert_eq!(items[0].result, -1);

        oifs_close(handle);
    }
}
