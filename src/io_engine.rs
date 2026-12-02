//! Pluggable data-block read engine.
//!
//! OIFS keeps all metadata (superblock, bitmaps, inodes, indirect pointer blocks,
//! directories) on the shared memory map: it is small, hot and benefits from
//! zero-copy access. File *payload* blocks, however, can be large and cold. Reading
//! them through the mmap means every uncached page is a synchronous page fault that
//! blocks the calling thread, one fault (plus kernel readahead) at a time.
//!
//! This module lets the payload-read path pick a backend:
//!
//! | Backend | Mechanism | Platforms |
//! | :--- | :--- | :--- |
//! | [`IoBackend::Mmap`] (default) | `memcpy` out of the shared mapping | all |
//! | [`IoBackend::Pread`] | positional `pread(2)` per coalesced extent | all Unix |
//! | [`IoBackend::IoUring`] | every extent of a request (or of a whole batch) is submitted to one `io_uring` ring and the kernel services them concurrently | Linux ≥ 5.6, `io_uring` cargo feature |
//!
//! All backends read through the same OS page cache as the `MAP_SHARED` mapping
//! (no `O_DIRECT`), so data written via the mmap — including dirty pages that have
//! not been `msync`ed yet under [`crate::disk::DurabilityMode::Lazy`] — is always
//! visible to `Pread` / `IoUring` reads.
//!
//! Requesting `IoUring` where it is unavailable (non-Linux, feature disabled, kernel
//! too old, `io_uring_disabled` sysctl, seccomp-filtered container) never fails:
//! the engine falls back to `Pread`, and the effective backend is reported separately
//! from the requested one.

use crate::{BLOCK_SIZE, FxHashMap};
use serde::{Deserialize, Serialize};
use std::fs::File;
use std::io;
use std::sync::Arc;

/// Environment variable consulted when a [`crate::DiskManager`] is opened.
///
/// Accepts `mmap`, `pread`, or `io_uring` (aliases: `uring`, `iouring`), case-insensitive.
pub const IO_BACKEND_ENV: &str = "OIFS_IO_BACKEND";

/// Backend used to read file payload blocks.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[repr(u8)]
pub enum IoBackend {
    /// Copy payload bytes straight out of the shared memory map (pre-behavior).
    /// Fastest when data is resident in the page cache; cold pages block on faults.
    #[default]
    Mmap = 0,
    /// One positional `pread(2)` per physically-contiguous extent. Portable; turns
    /// many page faults into a few large syscalls the kernel can read ahead for.
    Pread = 1,
    /// Batched asynchronous submission through a Linux `io_uring` ring. All extents of a
    /// request — or of every request in [`crate::DiskManager::read_at_batch`] — are in
    /// flight at once, letting the device work at queue depth > 1.
    IoUring = 2,
}

impl IoBackend {
    /// All backends, in declaration order.
    pub const ALL: [IoBackend; 3] = [IoBackend::Mmap, IoBackend::Pread, IoBackend::IoUring];

    /// Total decoding: unknown discriminants map to the default (`Mmap`).
    pub fn from_u8(val: u8) -> Self {
        match val {
            1 => Self::Pread,
            2 => Self::IoUring,
            _ => Self::Mmap,
        }
    }

    /// Parses a backend name (case-insensitive). Returns `None` for unknown names.
    pub fn parse(name: &str) -> Option<Self> {
        match name.trim().to_ascii_lowercase().as_str() {
            "mmap" => Some(Self::Mmap),
            "pread" => Some(Self::Pread),
            "io_uring" | "io-uring" | "iouring" | "uring" => Some(Self::IoUring),
            _ => None,
        }
    }

    /// Reads [`IO_BACKEND_ENV`]. Unset or unparsable values yield `None`.
    pub fn from_env() -> Option<Self> {
        std::env::var(IO_BACKEND_ENV)
            .ok()
            .and_then(|v| Self::parse(&v))
    }

    /// Canonical lowercase name.
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Mmap => "mmap",
            Self::Pread => "pread",
            Self::IoUring => "io_uring",
        }
    }

    /// Whether this backend can actually be used in the current process.
    ///
    /// `Mmap` and `Pread` are always available. `IoUring` requires Linux, the
    /// `io_uring` cargo feature, and a kernel that permits ring creation and supports
    /// `IORING_OP_READ` (5.6+). The probe result is computed once and cached.
    pub fn is_supported(&self) -> bool {
        match self {
            Self::Mmap | Self::Pread => true,
            Self::IoUring => uring_supported(),
        }
    }

    /// The backend that will actually run when `self` is requested.
    #[inline]
    pub fn resolve(self) -> Self {
        if self.is_supported() {
            self
        } else {
            Self::Pread
        }
    }
}

/// Minimum recommended Linux kernel version for stable production io_uring operation.
pub const MIN_RECOMMENDED_KERNEL: (u32, u32) = (5, 15);

/// Minimum RHEL 9 build number (5.14.0-362+) where io_uring was officially backported (RHEL 9.3+).
///
/// Historical context:
/// - RHEL 9.0 ~ 9.2: Kernel compiled with `CONFIG_IO_URING=n` by default due to upstream CVEs; unsupported.
/// - RHEL 9.3 (Nov 2023, kernel `5.14.0-362.8.1.el9_3`): Red Hat officially backported io_uring
///   kernel patches and SELinux support as a Technology Preview.
/// - RHEL 9.4+ (May 2024+, kernel `5.14.0-427+`): Added sysctl `kernel.io_uring_disabled`
///   (0 = allow all, 1 = privileged/group only, 2 = disabled). If sysctl blocks creation,
///   `IoEngine` cleanly falls back to `Pread`.
pub const MIN_RHEL9_BUILD_FOR_IO_URING: u32 = 362;

/// Parses major and minor numbers from a kernel release string (e.g. "5.15.0-76-generic" -> (5, 15)).
pub fn parse_kernel_version(release: &str) -> Option<(u32, u32)> {
    let mut numbers = release
        .split(|c: char| !c.is_ascii_digit())
        .filter(|s| !s.is_empty());
    let major = numbers.next()?.parse::<u32>().ok()?;
    let minor = numbers.next()?.parse::<u32>().ok()?;
    Some((major, minor))
}

/// Parses the 4th numeric component in a release string, corresponding to RHEL's build number
/// (e.g. "5.14.0-362.8.1.el9_3.x86_64" -> Some(362)).
pub fn parse_rhel_build(release: &str) -> Option<u32> {
    let mut numbers = release
        .split(|c: char| !c.is_ascii_digit())
        .filter(|s| !s.is_empty());
    let _maj = numbers.next()?;
    let _min = numbers.next()?;
    let _patch = numbers.next()?;
    numbers.next()?.parse::<u32>().ok()
}

/// Checks whether a given kernel release string qualifies for io_uring support:
/// - Standard mainline/distro Linux >= 5.15, OR
/// - RHEL 9.3+ backported kernel (5.14.0-362+ on .el9).
pub fn is_kernel_version_supported(release: &str) -> bool {
    let Some((major, minor)) = parse_kernel_version(release) else {
        return false;
    };
    if (major, minor) >= MIN_RECOMMENDED_KERNEL {
        return true;
    }
    // RHEL 9: 5.14.0-xxx with "el9" in release
    if major == 5
        && minor == 14
        && release.contains("el9")
        && let Some(build) = parse_rhel_build(release)
    {
        return build >= MIN_RHEL9_BUILD_FOR_IO_URING;
    }
    false
}

/// Returns the running OS kernel release string on Linux as `Option<String>`, or `None` if
/// unsupported or undetectable. Cached in memory via `OnceLock` across the process lifetime.
pub fn current_kernel_release() -> Option<String> {
    #[cfg(target_os = "linux")]
    {
        use std::sync::OnceLock;
        static RELEASE: OnceLock<Option<String>> = OnceLock::new();
        RELEASE
            .get_or_init(|| {
                let mut uts: libc::utsname = unsafe { std::mem::zeroed() };
                if unsafe { libc::uname(&mut uts) } != 0 {
                    return None;
                }
                let release_bytes: Vec<u8> = uts
                    .release
                    .iter()
                    .take_while(|&&c| c != 0)
                    .map(|&c| c as u8)
                    .collect();
                std::str::from_utf8(&release_bytes)
                    .ok()
                    .map(|s| s.to_string())
            })
            .clone()
    }
    #[cfg(not(target_os = "linux"))]
    {
        None
    }
}

/// Returns the running OS kernel version on Linux as `Some((major, minor))`, or `None` if
/// unsupported or undetectable.
pub fn current_kernel_version() -> Option<(u32, u32)> {
    current_kernel_release()
        .as_deref()
        .and_then(parse_kernel_version)
}

impl std::fmt::Display for IoBackend {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// One contiguous transfer: `len` bytes from image offset `disk_offset` into
/// `buf[buf_offset..buf_offset + len]` of the owning [`ReadTarget`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReadExtent {
    pub disk_offset: u64,
    pub buf_offset: usize,
    pub len: usize,
}

/// Ordered list of extents for one destination buffer.
///
/// [`ExtentList::push`] coalesces an extent into its predecessor when both the image
/// range and the buffer range continue exactly where the previous one ended. A file
/// whose blocks were allocated contiguously therefore collapses into a single extent,
/// i.e. a single `pread` / single SQE regardless of its size in blocks.
#[derive(Debug, Default, Clone)]
pub struct ExtentList {
    extents: Vec<ReadExtent>,
}

impl ExtentList {
    pub fn new() -> Self {
        Self::default()
    }

    /// Appends a transfer, merging it into the previous extent when contiguous.
    /// Zero-length transfers are ignored.
    #[inline]
    pub fn push(&mut self, disk_offset: u64, buf_offset: usize, len: usize) {
        if len == 0 {
            return;
        }
        if let Some(last) = self.extents.last_mut()
            && last.disk_offset.checked_add(last.len as u64) == Some(disk_offset)
            && last.buf_offset.checked_add(last.len) == Some(buf_offset)
            && let Some(new_len) = last.len.checked_add(len)
        {
            last.len = new_len;
            return;
        }
        self.extents.push(ReadExtent {
            disk_offset,
            buf_offset,
            len,
        });
    }

    #[inline]
    pub fn as_slice(&self) -> &[ReadExtent] {
        &self.extents
    }

    #[inline]
    pub fn len(&self) -> usize {
        self.extents.len()
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.extents.is_empty()
    }

    /// Sum of all extent lengths.
    pub fn total_bytes(&self) -> usize {
        self.extents.iter().map(|e| e.len).sum()
    }

    pub fn clear(&mut self) {
        self.extents.clear();
    }
}

/// A destination buffer together with the extents that fill it.
pub struct ReadTarget<'a> {
    pub buf: &'a mut [u8],
    pub extents: &'a [ReadExtent],
}

/// Rejects any extent that falls outside its buffer or outside the image.
///
/// This is the safety precondition for the `io_uring` backend, which hands raw buffer
/// pointers to the kernel, and keeps all backends' error behavior identical.
fn validate(targets: &[ReadTarget<'_>], image_len: u64) -> io::Result<()> {
    for t in targets {
        for e in t.extents {
            let buf_ok = e
                .buf_offset
                .checked_add(e.len)
                .is_some_and(|end| end <= t.buf.len());
            let disk_ok = e
                .disk_offset
                .checked_add(e.len as u64)
                .is_some_and(|end| end <= image_len);
            if !buf_ok || !disk_ok {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!(
                        "read extent out of range (disk_offset={}, buf_offset={}, len={}, buf_len={}, image_len={})",
                        e.disk_offset,
                        e.buf_offset,
                        e.len,
                        t.buf.len(),
                        image_len
                    ),
                ));
            }
        }
    }
    Ok(())
}

/// Per-`DiskManager` read engine: the requested backend, the backend actually in use,
/// and (for `IoUring`) a pool of reusable rings.
pub(crate) struct IoEngine {
    requested: IoBackend,
    effective: IoBackend,
    #[cfg(all(target_os = "linux", feature = "io_uring"))]
    rings: Option<uring::RingPool>,
}

impl IoEngine {
    /// Builds an engine, falling back to `Pread` if `requested` is unavailable.
    pub fn new(requested: IoBackend) -> Self {
        #[cfg(all(target_os = "linux", feature = "io_uring"))]
        {
            if requested == IoBackend::IoUring {
                if let Ok(pool) = uring::RingPool::new() {
                    return Self {
                        requested,
                        effective: IoBackend::IoUring,
                        rings: Some(pool),
                    };
                }
                return Self {
                    requested,
                    effective: IoBackend::Pread,
                    rings: None,
                };
            }
            Self {
                requested,
                effective: requested,
                rings: None,
            }
        }
        #[cfg(not(all(target_os = "linux", feature = "io_uring")))]
        {
            Self {
                requested,
                effective: requested.resolve(),
            }
        }
    }

    #[inline]
    pub fn requested(&self) -> IoBackend {
        self.requested
    }

    #[inline]
    pub fn effective(&self) -> IoBackend {
        self.effective
    }

    /// Executes every extent of every target.
    ///
    /// `mmap` must be the shared mapping of `file`; its length is the image length
    /// used for bounds checks. Bytes of a buffer not covered by any extent are left
    /// untouched. Extents within one buffer must not overlap.
    #[allow(dead_code)]
    pub fn read(&self, file: &File, mmap: &[u8], targets: &mut [ReadTarget<'_>]) -> io::Result<()> {
        validate(targets, mmap.len() as u64)?;
        match self.effective {
            IoBackend::Mmap => {
                read_mmap(mmap, targets);
                Ok(())
            }
            IoBackend::Pread => read_pread(file, targets),
            IoBackend::IoUring => {
                #[cfg(all(target_os = "linux", feature = "io_uring"))]
                {
                    match &self.rings {
                        Some(pool) => pool.read(file, targets),
                        None => read_pread(file, targets),
                    }
                }
                #[cfg(not(all(target_os = "linux", feature = "io_uring")))]
                {
                    read_pread(file, targets)
                }
            }
        }
    }

    /// Reads payload extents from an [`crate::storage::ImageBacking`] (`Mmap` or pure `FileIo`).
    pub(crate) fn read_backing(
        &self,
        file: &File,
        backing: &crate::storage::ImageBacking,
        targets: &mut [ReadTarget<'_>],
    ) -> io::Result<()> {
        validate(targets, backing.len() as u64)?;
        match (self.effective, backing.as_mmap_slice()) {
            (IoBackend::Mmap, Some(mmap)) => {
                read_mmap(mmap, targets);
                Ok(())
            }
            (IoBackend::Mmap, None) | (IoBackend::Pread, _) => {
                read_backing_cached_or_pread(file, backing, targets)
            }
            (IoBackend::IoUring, _) => {
                #[cfg(all(target_os = "linux", feature = "io_uring"))]
                {
                    match &self.rings {
                        Some(pool) => read_backing_cached_async(backing, targets, |ops| {
                            pool.read_ops(file, ops)
                        }),
                        None => read_backing_cached_or_pread(file, backing, targets),
                    }
                }
                #[cfg(not(all(target_os = "linux", feature = "io_uring")))]
                {
                    read_backing_cached_or_pread(file, backing, targets)
                }
            }
        }
    }
}

/// Largest single async/uring read transfer (1 MiB, keeping each SQE within `u32`).
#[cfg_attr(
    not(all(target_os = "linux", feature = "io_uring")),
    allow(dead_code)
)]
const MAX_OP_BYTES: usize = 1 << 20;

/// Returns `true` when an async/`io_uring` target of `target_bytes` should consult and populate
/// the `FileIo` user-space [`crate::storage::DataPageCache`] rather than streaming directly.
#[inline]
pub(crate) const fn is_uring_target_cacheable(has_cache: bool, target_bytes: usize) -> bool {
    has_cache && target_bytes <= crate::storage::MAX_CACHED_EXTENT
}

/// One pending low-level positional read transfer. Advanced in place on short reads.
#[cfg_attr(
    not(all(target_os = "linux", feature = "io_uring")),
    allow(dead_code)
)]
pub(crate) struct RawReadOp {
    pub(crate) ptr: *mut u8,
    pub(crate) len: usize,
    pub(crate) off: u64,
}

#[cfg_attr(
    not(all(target_os = "linux", feature = "io_uring")),
    allow(dead_code)
)]
struct CachedFillCopy {
    target_idx: usize,
    buf_off: usize,
    page_idx: usize,
    in_blk: usize,
    len: usize,
}

/// Executes positional/cached reads through [`crate::storage::ImageBacking::read_data_cached`]
/// for cacheable small targets (`<= 64 KiB`) and direct `pread` otherwise.
fn read_backing_cached_or_pread(
    file: &File,
    backing: &crate::storage::ImageBacking,
    targets: &mut [ReadTarget<'_>],
) -> io::Result<()> {
    let has_cache = backing.has_data_page_cache();
    if has_cache {
        for t in targets.iter_mut() {
            let target_bytes: usize = t.extents.iter().map(|e| e.len).sum();
            if is_uring_target_cacheable(true, target_bytes) {
                for e in t.extents {
                    backing.read_data_cached(
                        e.disk_offset,
                        &mut t.buf[e.buf_offset..e.buf_offset + e.len],
                    )?;
                }
            } else {
                for e in t.extents {
                    backing.read_exact_at(
                        e.disk_offset,
                        &mut t.buf[e.buf_offset..e.buf_offset + e.len],
                    )?;
                }
            }
        }
        Ok(())
    } else {
        read_pread(file, targets)
    }
}

/// Batch async read pipeline integrating [`crate::storage::DataPageCache`] with async submission
/// engines (`io_uring`):
/// 1. Targets `<= MAX_CACHED_EXTENT` (64 KiB) probe `DataPageCache` per 4 KiB block first; hits are
///    copied immediately with zero I/O submission.
/// 2. Cold aligned 4 KiB blocks are deduplicated within the batch, allocated into unique
///    `Arc<[u8; 4096]>` pages, and submitted together alongside `> 64 KiB` streaming extents.
/// 3. Pages are copied into targets and inserted into `DataPageCache` only after `submit_ops`
///    succeeds without error.
#[cfg_attr(
    not(all(target_os = "linux", feature = "io_uring")),
    allow(dead_code)
)]
pub(crate) fn read_backing_cached_async<F>(
    backing: &crate::storage::ImageBacking,
    targets: &mut [ReadTarget<'_>],
    submit_ops: F,
) -> io::Result<()>
where
    F: FnOnce(&mut [RawReadOp]) -> io::Result<()>,
{
    let backing_len = backing.len();
    if !backing.has_data_page_cache() {
        let mut ops = Vec::new();
        for t in targets.iter_mut() {
            let base = t.buf.as_mut_ptr();
            for e in t.extents {
                let mut done = 0usize;
                while done < e.len {
                    let len = (e.len - done).min(MAX_OP_BYTES);
                    ops.push(RawReadOp {
                        // SAFETY: caller validated `e.buf_offset + e.len <= t.buf.len()`.
                        ptr: unsafe { base.add(e.buf_offset + done) },
                        len,
                        off: e.disk_offset + done as u64,
                    });
                    done += len;
                }
            }
        }
        if ops.is_empty() {
            return Ok(());
        }
        return submit_ops(&mut ops);
    }

    let mut direct_spans: Vec<(usize, usize, usize, u64)> = Vec::new();
    let mut missed_pages: Vec<(u64, Arc<[u8; BLOCK_SIZE]>)> = Vec::new();
    let mut missed_idx: FxHashMap<u64, usize> = FxHashMap::default();
    let mut copies: Vec<CachedFillCopy> = Vec::new();

    // Pass 1: serve hot cache hits immediately and plan direct/cached cold reads.
    for (t_idx, t) in targets.iter_mut().enumerate() {
        let target_bytes: usize = t.extents.iter().map(|e| e.len).sum();
        if !is_uring_target_cacheable(true, target_bytes) {
            for e in t.extents {
                let mut done = 0usize;
                while done < e.len {
                    let len = (e.len - done).min(MAX_OP_BYTES);
                    direct_spans.push((t_idx, e.buf_offset + done, len, e.disk_offset + done as u64));
                    done += len;
                }
            }
            continue;
        }

        for e in t.extents {
            let mut cur_off = e.disk_offset;
            let mut done = 0usize;
            while done < e.len {
                let blk_id = cur_off / BLOCK_SIZE as u64;
                let in_blk = (cur_off % BLOCK_SIZE as u64) as usize;
                let take = (e.len - done).min(BLOCK_SIZE - in_blk);
                let buf_off = e.buf_offset + done;
                if backing.try_copy_data_page_into(
                    blk_id,
                    in_blk,
                    &mut t.buf[buf_off..buf_off + take],
                ) {
                    done += take;
                    cur_off += take as u64;
                    continue;
                }

                let blk_byte_off = blk_id * BLOCK_SIZE as u64;
                if usize::try_from(blk_byte_off)
                    .ok()
                    .and_then(|s| s.checked_add(BLOCK_SIZE))
                    .is_some_and(|end| end <= backing_len)
                {
                    let page_idx = if let Some(&existing) = missed_idx.get(&blk_id) {
                        existing
                    } else {
                        let idx = missed_pages.len();
                        missed_pages.push((blk_id, crate::storage::alloc_zeroed_arc_block()));
                        missed_idx.insert(blk_id, idx);
                        idx
                    };
                    copies.push(CachedFillCopy {
                        target_idx: t_idx,
                        buf_off,
                        page_idx,
                        in_blk,
                        len: take,
                    });
                } else {
                    direct_spans.push((t_idx, buf_off, take, cur_off));
                }
                done += take;
                cur_off += take as u64;
            }
        }
    }

    // Pass 2: build `RawReadOp` pointers AFTER `missed_pages` stops growing so every pointer stays
    // valid until `submit_ops` completes. Hoist one `as_mut_ptr()` per target before indexing so
    // multiple direct spans inside the same `ReadTarget` never invalidate earlier sibling pointers
    // under Stacked Borrows / LLVM `noalias`.
    if !direct_spans.is_empty() || !missed_pages.is_empty() {
        let mut target_ptrs: Vec<*mut u8> =
            targets.iter_mut().map(|t| t.buf.as_mut_ptr()).collect();
        let mut ops = Vec::with_capacity(direct_spans.len() + missed_pages.len());
        for &(t_idx, buf_off, len, disk_off) in &direct_spans {
            ops.push(RawReadOp {
                // SAFETY: `t_idx` and `buf_off + len` are within `targets[t_idx].buf`, and spans
                // derived for the same target are strictly disjoint.
                ptr: unsafe { target_ptrs[t_idx].add(buf_off) },
                len,
                off: disk_off,
            });
        }
        let _ = &mut target_ptrs;
        for (blk_id, page) in missed_pages.iter_mut() {
            let buf = Arc::get_mut(page).expect("newly allocated async page Arc is unique");
            ops.push(RawReadOp {
                ptr: buf.as_mut_ptr(),
                len: BLOCK_SIZE,
                off: *blk_id * BLOCK_SIZE as u64,
            });
        }
        submit_ops(&mut ops)?;
    }

    // Pass 3: scatter copied slices into target buffers and populate `DataPageCache`.
    for c in copies {
        let src_page = &missed_pages[c.page_idx].1;
        targets[c.target_idx].buf[c.buf_off..c.buf_off + c.len]
            .copy_from_slice(&src_page[c.in_blk..c.in_blk + c.len]);
    }
    for (blk_id, page) in missed_pages {
        backing.insert_data_page(blk_id, page);
    }
    Ok(())
}

fn read_mmap(mmap: &[u8], targets: &mut [ReadTarget<'_>]) {
    for t in targets.iter_mut() {
        for e in t.extents {
            let src = e.disk_offset as usize;
            t.buf[e.buf_offset..e.buf_offset + e.len].copy_from_slice(&mmap[src..src + e.len]);
        }
    }
}

fn read_pread(file: &File, targets: &mut [ReadTarget<'_>]) -> io::Result<()> {
    use std::os::unix::fs::FileExt;
    for t in targets.iter_mut() {
        for e in t.extents {
            // read_exact_at retries on EINTR and on short reads.
            file.read_exact_at(
                &mut t.buf[e.buf_offset..e.buf_offset + e.len],
                e.disk_offset,
            )?;
        }
    }
    Ok(())
}

#[cfg(all(target_os = "linux", feature = "io_uring"))]
fn uring_supported() -> bool {
    use std::sync::OnceLock;
    static SUPPORTED: OnceLock<bool> = OnceLock::new();
    *SUPPORTED.get_or_init(|| {
        // Enforce kernel >= 5.15 or RHEL 9.3+ backport (5.14.0-362+ on el9) unless explicitly overridden
        if std::env::var("OIFS_ALLOW_PRE_5_15").is_err() {
            if let Some(release) = current_kernel_release() {
                if !is_kernel_version_supported(&release) {
                    return false;
                }
            }
        }
        uring::probe().is_ok()
    })
}

#[cfg(not(all(target_os = "linux", feature = "io_uring")))]
fn uring_supported() -> bool {
    false
}

#[cfg(all(target_os = "linux", feature = "io_uring"))]
mod uring {
    //! `io_uring` backend. Rings are pooled per engine so concurrent readers holding the
    //! shared `DiskManager` read lock each get their own ring without contention.

    use super::{MAX_OP_BYTES, RawReadOp, ReadTarget};
    use io_uring::{IoUring, Probe, opcode, types};
    use std::collections::VecDeque;
    use std::fs::File;
    use std::io;
    use std::os::unix::io::AsRawFd;
    use std::sync::Mutex;

    /// Submission queue depth (and cap on in-flight operations) per ring.
    const RING_ENTRIES: u32 = 64;
    /// Idle rings kept for reuse; extra rings created under contention are dropped.
    const MAX_IDLE_RINGS: usize = 16;

    /// Creates a ring and verifies the kernel supports `IORING_OP_READ`.
    fn new_ring() -> io::Result<IoUring> {
        let ring = IoUring::new(RING_ENTRIES)?;
        let mut probe = Probe::new();
        ring.submitter().register_probe(&mut probe)?;
        if !probe.is_supported(opcode::Read::CODE) {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "kernel io_uring lacks IORING_OP_READ",
            ));
        }
        Ok(ring)
    }

    pub(super) fn probe() -> io::Result<()> {
        new_ring().map(drop)
    }

    pub(super) struct RingPool {
        idle: Mutex<Vec<IoUring>>,
    }

    fn is_transient(err: &io::Error) -> bool {
        matches!(
            err.raw_os_error(),
            Some(libc::EINTR) | Some(libc::EAGAIN) | Some(libc::EBUSY)
        )
    }

    impl RingPool {
        pub fn new() -> io::Result<Self> {
            let ring = new_ring()?;
            Ok(Self {
                idle: Mutex::new(vec![ring]),
            })
        }

        fn checkout(&self) -> io::Result<IoUring> {
            if let Some(ring) = self.idle.lock().unwrap_or_else(|p| p.into_inner()).pop() {
                return Ok(ring);
            }
            new_ring()
        }

        fn checkin(&self, ring: IoUring) {
            let mut idle = self.idle.lock().unwrap_or_else(|p| p.into_inner());
            if idle.len() < MAX_IDLE_RINGS {
                idle.push(ring);
            }
        }

        /// Executes pre-built positional reads concurrently on a pooled ring.
        pub fn read_ops(&self, file: &File, ops: &mut [RawReadOp]) -> io::Result<()> {
            if ops.is_empty() {
                return Ok(());
            }
            let mut ring = self.checkout()?;
            let result = run(&mut ring, file, ops);
            self.checkin(ring);
            result
        }

        /// Reads all extents. Targets must already be validated by the caller.
        pub fn read(&self, file: &File, targets: &mut [ReadTarget<'_>]) -> io::Result<()> {
            let mut ops = Vec::new();
            for t in targets.iter_mut() {
                let base = t.buf.as_mut_ptr();
                for e in t.extents {
                    let mut done = 0usize;
                    while done < e.len {
                        let len = (e.len - done).min(MAX_OP_BYTES);
                        ops.push(RawReadOp {
                            // SAFETY: validate() guaranteed buf_offset + len <= buf.len().
                            ptr: unsafe { base.add(e.buf_offset + done) },
                            len,
                            off: e.disk_offset + done as u64,
                        });
                        done += len;
                    }
                }
            }
            self.read_ops(file, &mut ops)
        }
    }

    /// Drives `ops` to completion on `ring`.
    ///
    /// Invariant: this function never returns while any SQE is still in flight, because
    /// the kernel holds raw pointers into the caller's buffers. After the first hard
    /// error no new SQEs are submitted, but in-flight ones are still reaped.
    fn run(ring: &mut IoUring, file: &File, ops: &mut [RawReadOp]) -> io::Result<()> {
        let fd = types::Fd(file.as_raw_fd());
        let depth = RING_ENTRIES as usize;
        let mut pending: VecDeque<usize> = (0..ops.len()).collect();
        let mut inflight = 0usize;
        let mut first_err: Option<io::Error> = None;

        loop {
            if first_err.is_none() {
                let mut sq = ring.submission();
                while inflight < depth {
                    let Some(&idx) = pending.front() else { break };
                    let op = &ops[idx];
                    let sqe = opcode::Read::new(fd, op.ptr, op.len as u32)
                        .offset(op.off)
                        .build()
                        .user_data(idx as u64);
                    // SAFETY: the buffer region [ptr, ptr+len) stays valid and exclusively
                    // borrowed until its completion is reaped below (see invariant above).
                    if unsafe { sq.push(&sqe) }.is_err() {
                        break;
                    }
                    pending.pop_front();
                    inflight += 1;
                }
            }

            if inflight == 0 {
                break;
            }

            if let Err(e) = ring.submit_and_wait(1)
                && !is_transient(&e)
            {
                // A healthy ring only fails io_uring_enter transiently. If it fails hard
                // with SQEs in flight we cannot prove the kernel is done writing into the
                // caller's buffers, so releasing them would risk memory corruption.
                eprintln!(
                    "oifs: fatal io_uring_enter failure with {inflight} reads in flight: {e}"
                );
                std::process::abort();
            }

            for cqe in ring.completion() {
                inflight -= 1;
                let idx = cqe.user_data() as usize;
                let res = cqe.result();
                if res < 0 {
                    let err = io::Error::from_raw_os_error(-res);
                    if is_transient(&err) && first_err.is_none() {
                        pending.push_back(idx);
                    } else if first_err.is_none() {
                        first_err = Some(err);
                    }
                } else if res == 0 {
                    if first_err.is_none() {
                        first_err = Some(io::Error::new(
                            io::ErrorKind::UnexpectedEof,
                            "io_uring read hit end of image",
                        ));
                    }
                } else {
                    let n = res as usize;
                    let op = &mut ops[idx];
                    if n < op.len {
                        // Short read: resubmit the remainder.
                        // SAFETY: n < op.len keeps the pointer inside the same region.
                        op.ptr = unsafe { op.ptr.add(n) };
                        op.len -= n;
                        op.off += n as u64;
                        if first_err.is_none() {
                            pending.push_back(idx);
                        }
                    }
                }
            }
        }

        match first_err {
            Some(e) => Err(e),
            None => Ok(()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extent_list_coalesces_contiguous_runs() {
        let mut l = ExtentList::new();
        l.push(4096, 0, 4096);
        l.push(8192, 4096, 4096);
        l.push(12288, 8192, 100);
        assert_eq!(l.len(), 1);
        assert_eq!(
            l.as_slice()[0],
            ReadExtent {
                disk_offset: 4096,
                buf_offset: 0,
                len: 8292
            }
        );
    }

    #[test]
    fn extent_list_splits_on_disk_or_buffer_gap() {
        let mut l = ExtentList::new();
        l.push(4096, 0, 4096);
        l.push(16384, 4096, 4096); // disk gap
        l.push(20480, 12288, 4096); // buffer gap (sparse hole skipped)
        l.push(0, 0, 0); // ignored
        assert_eq!(l.len(), 3);
        assert_eq!(l.total_bytes(), 3 * 4096);
    }

    #[test]
    fn extent_list_push_overflow_safety() {
        let mut l = ExtentList::new();
        l.push(0, 0, usize::MAX - 10);
        // Contiguous in disk and buffer, but length would overflow usize::MAX
        l.push((usize::MAX - 10) as u64, usize::MAX - 10, 20);
        assert_eq!(
            l.len(),
            2,
            "overflowing run must split into a new extent rather than wrapping"
        );
        assert_eq!(l.as_slice()[0].len, usize::MAX - 10);
        assert_eq!(l.as_slice()[1].len, 20);
    }

    #[test]
    fn backend_parse_and_roundtrip() {
        for b in IoBackend::ALL {
            assert_eq!(IoBackend::parse(b.as_str()), Some(b));
            assert_eq!(IoBackend::from_u8(b as u8), b);
        }
        assert_eq!(IoBackend::parse(" URING "), Some(IoBackend::IoUring));
        assert_eq!(IoBackend::parse("io-uring"), Some(IoBackend::IoUring));
        assert_eq!(IoBackend::parse("bogus"), None);
        assert_eq!(IoBackend::from_u8(200), IoBackend::Mmap);
        assert!(IoBackend::Mmap.is_supported());
        assert!(IoBackend::Pread.is_supported());
        assert!(IoBackend::IoUring.resolve().is_supported());
    }

    #[test]
    fn validate_rejects_out_of_range_extents() {
        let mut buf = vec![0u8; 16];
        let bad_buf = [ReadExtent {
            disk_offset: 0,
            buf_offset: 8,
            len: 9,
        }];
        let t = [ReadTarget {
            buf: &mut buf,
            extents: &bad_buf,
        }];
        assert_eq!(
            validate(&t, 1024).unwrap_err().kind(),
            io::ErrorKind::InvalidInput
        );

        let mut buf = vec![0u8; 16];
        let bad_disk = [ReadExtent {
            disk_offset: 1020,
            buf_offset: 0,
            len: 8,
        }];
        let t = [ReadTarget {
            buf: &mut buf,
            extents: &bad_disk,
        }];
        assert!(validate(&t, 1024).is_err());

        let mut buf = vec![0u8; 16];
        let overflow = [ReadExtent {
            disk_offset: u64::MAX,
            buf_offset: 0,
            len: 2,
        }];
        let t = [ReadTarget {
            buf: &mut buf,
            extents: &overflow,
        }];
        assert!(validate(&t, u64::MAX).is_err());
    }

    /// Every available backend must produce byte-identical results.
    #[test]
    fn all_backends_agree_on_raw_file() {
        use std::io::Write;
        let path = std::env::temp_dir().join(format!("oifs_io_engine_{}.bin", std::process::id()));
        let image: Vec<u8> = (0..3 * 1024 * 1024u32)
            .map(|i| (i * 31 + 7) as u8)
            .collect();
        File::create(&path).unwrap().write_all(&image).unwrap();
        let file = File::open(&path).unwrap();
        let mmap = unsafe { memmap2::Mmap::map(&file).unwrap() };

        let mut extents = ExtentList::new();
        extents.push(10, 0, 5000);
        extents.push(1024 * 1024 + 3, 6000, 1_500_000); // > MAX_OP_BYTES: split on io_uring
        extents.push(100, 1_506_000, 1);
        let want_len = 1_506_001;

        let mut expected = vec![0xAAu8; want_len];
        expected[..5000].copy_from_slice(&image[10..5010]);
        expected[6000..1_506_000]
            .copy_from_slice(&image[1024 * 1024 + 3..1024 * 1024 + 3 + 1_500_000]);
        expected[1_506_000] = image[100];

        for b in IoBackend::ALL {
            let engine = IoEngine::new(b);
            assert_eq!(engine.requested(), b);
            assert_eq!(engine.effective(), b.resolve());
            let mut buf = vec![0xAAu8; want_len];
            engine
                .read(
                    &file,
                    &mmap,
                    &mut [ReadTarget {
                        buf: &mut buf,
                        extents: extents.as_slice(),
                    }],
                )
                .unwrap();
            assert!(buf == expected, "backend {b} returned different bytes");
        }
        drop(mmap);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn test_parse_kernel_version() {
        assert_eq!(parse_kernel_version("5.15.0-76-generic"), Some((5, 15)));
        assert_eq!(parse_kernel_version("6.1.0-18-amd64"), Some((6, 1)));
        assert_eq!(parse_kernel_version("5.10.120-1-pve"), Some((5, 10)));
        assert_eq!(parse_kernel_version("5.4.0-153-generic"), Some((5, 4)));
        assert_eq!(parse_kernel_version("6.8.0-40-generic"), Some((6, 8)));
        assert_eq!(
            parse_kernel_version("5.14.0-362.8.1.el9_3.x86_64"),
            Some((5, 14))
        );
        assert_eq!(parse_kernel_version("invalid"), None);
        assert_eq!(parse_kernel_version("5"), None);
    }

    #[test]
    fn test_rhel9_backport_detection() {
        // Mainline Linux >= 5.15 qualifies
        assert!(is_kernel_version_supported("5.15.0-76-generic"));
        assert!(is_kernel_version_supported("6.1.0-18-amd64"));
        assert!(is_kernel_version_supported("6.8.0-40-generic"));

        // Mainline Linux < 5.15 rejected
        assert!(!is_kernel_version_supported("5.10.120-1-pve"));
        assert!(!is_kernel_version_supported("5.4.0-153-generic"));
        assert!(!is_kernel_version_supported("5.14.0-custom-generic"));

        // RHEL 9.3+ with io_uring backport (build >= 362 on el9) qualifies
        assert!(is_kernel_version_supported("5.14.0-362.8.1.el9_3.x86_64"));
        assert!(is_kernel_version_supported("5.14.0-427.13.1.el9_4.aarch64"));
        assert!(is_kernel_version_supported("5.14.0-503.11.1.el9_5.x86_64"));
        assert!(is_kernel_version_supported("5.14.0-362.el9.x86_64"));

        // RHEL 9.0 ~ 9.2 (build < 362, pre-io_uring backport) rejected
        assert!(!is_kernel_version_supported("5.14.0-70.13.1.el9_0.x86_64"));
        assert!(!is_kernel_version_supported("5.14.0-162.6.1.el9_1.x86_64"));
        assert!(!is_kernel_version_supported("5.14.0-284.11.1.el9_2.x86_64"));
    }

    #[test]
    fn uring_cached_async_hits_misses_dedup_bypass_and_error_safety() {
        use crate::storage::{ImageBacking, StorageMode, file_read_exact_at};
        use std::io::Write;
        use std::sync::atomic::{AtomicUsize, Ordering};

        let path = std::env::temp_dir().join(format!(
            "oifs_uring_cache_pipe_{}.img",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&path);
        let img_len = 512 * 1024usize;
        let image: Vec<u8> = (0..img_len).map(|i| ((i * 17 + 3) & 0xFF) as u8).collect();
        File::create(&path).unwrap().write_all(&image).unwrap();
        let file = std::fs::OpenOptions::new().read(true).write(true).open(&path).unwrap();
        let backing = ImageBacking::open(&file, StorageMode::FileIo).unwrap();
        assert!(backing.has_data_page_cache());
        assert_eq!(backing.data_cache_used_bytes(), 0);

        // Simulated io_uring executor: fills each RawReadOp via positional pread and counts ops.
        let run_mock_uring = |ops: &mut [RawReadOp], count: &AtomicUsize| -> io::Result<()> {
            count.fetch_add(ops.len(), Ordering::Relaxed);
            for op in ops {
                let dst = unsafe { std::slice::from_raw_parts_mut(op.ptr, op.len) };
                file_read_exact_at(&file, op.off, dst)?;
            }
            Ok(())
        };

        // 1. Two small targets overlapping the SAME block (block 3 = 12288..16384) must deduplicate
        //    to a single 4 KiB op, populate DataPageCache, and return exact bytes.
        let submitted = AtomicUsize::new(0);
        let mut t1 = vec![0u8; 1024];
        let mut t2 = vec![0u8; 2048];
        let ext1 = [ReadExtent {
            disk_offset: 3 * BLOCK_SIZE as u64 + 100,
            buf_offset: 0,
            len: 1024,
        }];
        let ext2 = [ReadExtent {
            disk_offset: 3 * BLOCK_SIZE as u64 + 1500,
            buf_offset: 0,
            len: 2048,
        }];
        read_backing_cached_async(
            &backing,
            &mut [
                ReadTarget {
                    buf: &mut t1,
                    extents: &ext1,
                },
                ReadTarget {
                    buf: &mut t2,
                    extents: &ext2,
                },
            ],
            |ops| run_mock_uring(ops, &submitted),
        )
        .unwrap();
        assert_eq!(submitted.load(Ordering::Relaxed), 1);
        assert_eq!(t1, image[3 * BLOCK_SIZE + 100..3 * BLOCK_SIZE + 1124]);
        assert_eq!(t2, image[3 * BLOCK_SIZE + 1500..3 * BLOCK_SIZE + 3548]);
        assert_eq!(backing.data_cache_used_bytes(), BLOCK_SIZE);

        // 2. Subsequent repeat of block 3 must submit 0 ops (pure DataPageCache hit).
        let hit_ops = AtomicUsize::new(0);
        let mut t_hit = vec![0u8; 512];
        let ext_hit = [ReadExtent {
            disk_offset: 3 * BLOCK_SIZE as u64 + 256,
            buf_offset: 0,
            len: 512,
        }];
        read_backing_cached_async(
            &backing,
            &mut [ReadTarget {
                buf: &mut t_hit,
                extents: &ext_hit,
            }],
            |ops| run_mock_uring(ops, &hit_ops),
        )
        .unwrap();
        assert_eq!(hit_ops.load(Ordering::Relaxed), 0);
        assert_eq!(t_hit, image[3 * BLOCK_SIZE + 256..3 * BLOCK_SIZE + 768]);

        // 3. Large streaming target (> 64 KiB) bypasses DataPageCache (used bytes unchanged).
        let stream_ops = AtomicUsize::new(0);
        let stream_len = 80 * 1024usize;
        let mut t_stream = vec![0u8; stream_len];
        let ext_stream = [ReadExtent {
            disk_offset: 10 * BLOCK_SIZE as u64,
            buf_offset: 0,
            len: stream_len,
        }];
        read_backing_cached_async(
            &backing,
            &mut [ReadTarget {
                buf: &mut t_stream,
                extents: &ext_stream,
            }],
            |ops| run_mock_uring(ops, &stream_ops),
        )
        .unwrap();
        assert_eq!(stream_ops.load(Ordering::Relaxed), 1);
        assert_eq!(t_stream, image[10 * BLOCK_SIZE..10 * BLOCK_SIZE + stream_len]);
        assert_eq!(backing.data_cache_used_bytes(), BLOCK_SIZE);

        // 4. Error safety: failed submit_ops must not poison DataPageCache with zero pages.
        let mut t_err = vec![0u8; 256];
        let ext_err = [ReadExtent {
            disk_offset: 5 * BLOCK_SIZE as u64,
            buf_offset: 0,
            len: 256,
        }];
        let res = read_backing_cached_async(
            &backing,
            &mut [ReadTarget {
                buf: &mut t_err,
                extents: &ext_err,
            }],
            |_ops| Err(io::Error::other("injected ring error")),
        );
        assert!(res.is_err());
        assert_eq!(
            backing.data_cache_used_bytes(),
            BLOCK_SIZE,
            "failed async read must not insert zeroed page into DataPageCache"
        );
        let mut probe = [0u8; 4];
        assert!(!backing.try_copy_data_page_into(5, 0, &mut probe));

        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn repro_h1_read_backing_cached_async_multiple_direct_spans_in_single_target() {
        use crate::StorageMode;
        use crate::storage::ImageBacking;
        let path = std::env::temp_dir().join(format!(
            "oifs_repro_h1_aliasing_{}.img",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&path);

        let image: Vec<u8> = (0..24 * BLOCK_SIZE)
            .map(|i| ((i.wrapping_mul(17) ^ (i >> 5)) & 0xFF) as u8)
            .collect();
        std::fs::write(&path, &image).unwrap();
        let file = std::fs::OpenOptions::new().read(true).open(&path).unwrap();
        let backing = ImageBacking::open(&file, StorageMode::FileIo).unwrap();

        // Force direct-span async path (`len > MAX_CACHED_EXTENT`) with two disjoint extents
        // targeting different slices of the SAME `ReadTarget` buffer (previously emitted
        // overlapping `&mut targets[t_idx].buf` re-borrows in Pass 2).
        let span_len = crate::storage::MAX_CACHED_EXTENT + BLOCK_SIZE; // > 64 KiB -> direct spans
        let half = span_len / 2;
        let total = half * 2;
        let mut buf = vec![0u8; total];
        let extents = [
            ReadExtent {
                disk_offset: (2 * BLOCK_SIZE) as u64,
                buf_offset: 0,
                len: half,
            },
            ReadExtent {
                disk_offset: (10 * BLOCK_SIZE) as u64,
                buf_offset: half,
                len: half,
            },
        ];

        read_backing_cached_async(
            &backing,
            &mut [ReadTarget {
                buf: &mut buf,
                extents: &extents,
            }],
            |ops| {
                assert_eq!(ops.len(), 2);
                for op in ops.iter() {
                    let dst = unsafe { std::slice::from_raw_parts_mut(op.ptr, op.len) };
                    use std::os::unix::fs::FileExt;
                    file.read_exact_at(dst, op.off)?;
                }
                Ok(())
            },
        )
        .unwrap();

        assert_eq!(&buf[..half], &image[2 * BLOCK_SIZE..2 * BLOCK_SIZE + half]);
        assert_eq!(&buf[half..], &image[10 * BLOCK_SIZE..10 * BLOCK_SIZE + half]);

        let _ = std::fs::remove_file(&path);
    }
}

#[cfg(kani)]
mod verification {
    use super::*;

    /// Coalescing never loses or invents bytes, and merges exactly when both the image
    /// range and the buffer range of the second extent continue the first.
    #[kani::proof]
    #[kani::unwind(4)]
    fn proof_extent_push_preserves_coverage() {
        let d1: u64 = kani::any();
        let b1: usize = kani::any();
        let l1: usize = kani::any();
        let d2: u64 = kani::any();
        let b2: usize = kani::any();
        let l2: usize = kani::any();
        kani::assume(l1 > 0 && l1 <= 1 << 20);
        kani::assume(l2 > 0 && l2 <= 1 << 20);
        kani::assume(d1 <= u64::MAX / 2 && b1 <= usize::MAX / 2);

        let mut list = ExtentList::new();
        list.push(d1, b1, l1);
        list.push(d2, b2, l2);

        let contiguous = d1 + l1 as u64 == d2 && b1 + l1 == b2;
        assert_eq!(list.total_bytes(), l1 + l2);
        assert_eq!(list.len() == 1, contiguous);
        let first = list.as_slice()[0];
        assert_eq!(first.disk_offset, d1);
        assert_eq!(first.buf_offset, b1);
        kani::cover!(contiguous, "adjacent extents merged");
        kani::cover!(!contiguous, "separate extents kept");
    }

    /// `from_u8` is total and inverts the `repr(u8)` discriminant.
    #[kani::proof]
    fn proof_io_backend_from_u8_soundness() {
        let v: u8 = kani::any();
        let b = IoBackend::from_u8(v);
        if v <= 2 {
            assert_eq!(b as u8, v);
        } else {
            assert_eq!(b, IoBackend::Mmap);
        }
    }

    /// Formally prove `is_uring_target_cacheable` preserves disabled-cache bypass and
    /// strictly enforces `<= MAX_CACHED_EXTENT` scan-resistance bounds.
    #[kani::proof]
    fn proof_io_uring_cache_eligibility_bounds() {
        let has_cache: bool = kani::any();
        let target_bytes: usize = kani::any();
        let cacheable = is_uring_target_cacheable(has_cache, target_bytes);
        if !has_cache || target_bytes > crate::storage::MAX_CACHED_EXTENT {
            assert!(!cacheable);
        } else {
            assert!(cacheable);
            assert!(target_bytes <= crate::storage::MAX_CACHED_EXTENT);
        }
        kani::cover!(cacheable, "Eligible small async read uses DataPageCache");
        kani::cover!(
            has_cache && !cacheable,
            "Large streaming async read bypasses DataPageCache"
        );
    }
}
