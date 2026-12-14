//! Thread-agnostic synchronization and shutdown-aware I/O primitives.

use std::cell::UnsafeCell;
use std::io::{self, Read, Write};
use std::marker::PhantomData;
use std::ops::{Deref, DerefMut};
use std::os::unix::io::AsRawFd;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, LockResult, Mutex, PoisonError, TryLockError, TryLockResult};
use std::time::{Duration, Instant};

const WRITER_ACTIVE: usize = 1 << (usize::BITS - 1);
const WRITER_WAITING: usize = 1 << (usize::BITS - 2);
const READER_MASK: usize = !(WRITER_ACTIVE | WRITER_WAITING);

/// Writer-preferring read-write lock whose guards are `Send` (when `T` allows)
/// so POSIX thread-affinity restrictions of `std::sync::RwLock` never cause
/// cross-thread drop UB when read sessions/handles move across OS threads or async tasks.
pub(crate) struct SendRwLock<T> {
    state: AtomicUsize,
    poisoned: AtomicBool,
    wait_lock: Mutex<usize>,
    readers_cv: Condvar,
    writers_cv: Condvar,
    wait_metrics: Option<Arc<crate::metrics::DiskMetrics>>,
    data: UnsafeCell<T>,
}

// SAFETY: Concurrent readers require `T: Sync`; transferring the lock across threads requires `T: Send`.
unsafe impl<T: Send + Sync> Send for SendRwLock<T> {}
// SAFETY: Shared references coordinate exclusive/shared access via atomic state + Mutex/Condvar.
unsafe impl<T: Send + Sync> Sync for SendRwLock<T> {}
impl<T> std::panic::UnwindSafe for SendRwLock<T> {}
impl<T> std::panic::RefUnwindSafe for SendRwLock<T> {}

/// RAII shared read guard for [`SendRwLock`]. Safe to drop on any thread when `T: Sync`.
pub(crate) struct SendRwLockReadGuard<'a, T: 'a> {
    lock: &'a SendRwLock<T>,
    _marker: PhantomData<&'a T>,
}

// SAFETY: Read guards only allow shared `&T` access, safe to send/share across threads when `T: Sync`.
unsafe impl<T: Sync> Send for SendRwLockReadGuard<'_, T> {}
// SAFETY: Multiple references to `&SendRwLockReadGuard<T>` only observe `&T`.
unsafe impl<T: Sync> Sync for SendRwLockReadGuard<'_, T> {}

/// RAII exclusive write guard for [`SendRwLock`]. Safe to drop on any thread when `T: Send`.
pub(crate) struct SendRwLockWriteGuard<'a, T: 'a> {
    lock: &'a SendRwLock<T>,
    _marker: PhantomData<&'a mut T>,
}

// SAFETY: Write guard confers unique access to `T`; sending ownership across threads is sound for `T: Send`.
unsafe impl<T: Send> Send for SendRwLockWriteGuard<'_, T> {}
// SAFETY: Shared reference to a write guard only exposes `&T`.
unsafe impl<T: Sync> Sync for SendRwLockWriteGuard<'_, T> {}

impl<T> SendRwLock<T> {
    /// Creates a new unlocked `SendRwLock`.
    #[inline]
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) const fn new(data: T) -> Self {
        Self {
            state: AtomicUsize::new(0),
            poisoned: AtomicBool::new(false),
            wait_lock: Mutex::new(0),
            readers_cv: Condvar::new(),
            writers_cv: Condvar::new(),
            wait_metrics: None,
            data: UnsafeCell::new(data),
        }
    }

    /// Creates a new unlocked `SendRwLock` that attributes contended slow-path
    /// wait durations into `metrics.lock_wait` with zero uncontended overhead.
    #[inline]
    pub(crate) fn with_metrics(data: T, metrics: Arc<crate::metrics::DiskMetrics>) -> Self {
        Self {
            state: AtomicUsize::new(0),
            poisoned: AtomicBool::new(false),
            wait_lock: Mutex::new(0),
            readers_cv: Condvar::new(),
            writers_cv: Condvar::new(),
            wait_metrics: Some(metrics),
            data: UnsafeCell::new(data),
        }
    }

    #[inline]
    fn wrap_read(&self) -> LockResult<SendRwLockReadGuard<'_, T>> {
        let guard = SendRwLockReadGuard {
            lock: self,
            _marker: PhantomData,
        };
        if self.poisoned.load(Ordering::Acquire) {
            Err(PoisonError::new(guard))
        } else {
            Ok(guard)
        }
    }

    #[inline]
    fn wrap_write(&self) -> LockResult<SendRwLockWriteGuard<'_, T>> {
        let guard = SendRwLockWriteGuard {
            lock: self,
            _marker: PhantomData,
        };
        if self.poisoned.load(Ordering::Acquire) {
            Err(PoisonError::new(guard))
        } else {
            Ok(guard)
        }
    }

    /// Acquires a shared read lock, blocking until no writer holds or waits for the lock.
    #[inline]
    pub(crate) fn read(&self) -> LockResult<SendRwLockReadGuard<'_, T>> {
        let mut s = self.state.load(Ordering::Relaxed);
        while s & (WRITER_ACTIVE | WRITER_WAITING) == 0 {
            if s == READER_MASK {
                panic!("SendRwLock reader count overflow");
            }
            match self
                .state
                .compare_exchange_weak(s, s + 1, Ordering::Acquire, Ordering::Relaxed)
            {
                Ok(_) => return self.wrap_read(),
                Err(next) => s = next,
            }
        }
        self.read_slow()
    }

    #[cold]
    fn read_slow(&self) -> LockResult<SendRwLockReadGuard<'_, T>> {
        let t0 = self.wait_metrics.as_ref().and_then(|m| m.start_timer());
        let mut waiters = crate::lock_unpoisoned(&self.wait_lock);
        loop {
            let s = self.state.load(Ordering::Acquire);
            if s & (WRITER_ACTIVE | WRITER_WAITING) == 0 {
                if s == READER_MASK {
                    panic!("SendRwLock reader count overflow");
                }
                if self
                    .state
                    .compare_exchange(s, s + 1, Ordering::Acquire, Ordering::Relaxed)
                    .is_ok()
                {
                    if let Some(m) = &self.wait_metrics {
                        m.record_lock_wait(t0);
                    }
                    return self.wrap_read();
                }
                continue;
            }
            waiters = self
                .readers_cv
                .wait(waiters)
                .unwrap_or_else(|e| e.into_inner());
        }
    }

    /// Acquires a shared read guard, recovering cleanly if the lock was poisoned.
    #[inline]
    pub(crate) fn read_unpoisoned(&self) -> SendRwLockReadGuard<'_, T> {
        self.read().unwrap_or_else(|e| e.into_inner())
    }

    /// Attempts to acquire a shared read lock without blocking.
    #[inline]
    pub(crate) fn try_read(&self) -> TryLockResult<SendRwLockReadGuard<'_, T>> {
        let mut s = self.state.load(Ordering::Relaxed);
        while s & (WRITER_ACTIVE | WRITER_WAITING) == 0 {
            if s == READER_MASK {
                panic!("SendRwLock reader count overflow");
            }
            match self
                .state
                .compare_exchange_weak(s, s + 1, Ordering::Acquire, Ordering::Relaxed)
            {
                Ok(_) => {
                    return self.wrap_read().map_err(TryLockError::Poisoned);
                }
                Err(next) => s = next,
            }
        }
        Err(TryLockError::WouldBlock)
    }

    /// Acquires an exclusive write lock, blocking until all active readers and writers exit.
    #[inline]
    pub(crate) fn write(&self) -> LockResult<SendRwLockWriteGuard<'_, T>> {
        if self
            .state
            .compare_exchange(0, WRITER_ACTIVE, Ordering::Acquire, Ordering::Relaxed)
            .is_ok()
        {
            return self.wrap_write();
        }
        self.write_slow()
    }

    #[cold]
    fn write_slow(&self) -> LockResult<SendRwLockWriteGuard<'_, T>> {
        let t0 = self.wait_metrics.as_ref().and_then(|m| m.start_timer());
        let mut waiters = crate::lock_unpoisoned(&self.wait_lock);
        *waiters = waiters.checked_add(1).expect("writer queue overflow");
        self.state.fetch_or(WRITER_WAITING, Ordering::AcqRel);
        loop {
            let s = self.state.load(Ordering::Acquire);
            if s & (WRITER_ACTIVE | READER_MASK) == 0 {
                let desired = if *waiters > 1 {
                    WRITER_ACTIVE | WRITER_WAITING
                } else {
                    WRITER_ACTIVE
                };
                if self
                    .state
                    .compare_exchange(s, desired, Ordering::AcqRel, Ordering::Acquire)
                    .is_ok()
                {
                    *waiters -= 1;
                    if let Some(m) = &self.wait_metrics {
                        m.record_lock_wait(t0);
                    }
                    return self.wrap_write();
                }
                continue;
            }
            waiters = self
                .writers_cv
                .wait(waiters)
                .unwrap_or_else(|e| e.into_inner());
        }
    }

    /// Attempts to acquire an exclusive write lock without blocking.
    #[inline]
    #[allow(dead_code)]
    pub(crate) fn try_write(&self) -> TryLockResult<SendRwLockWriteGuard<'_, T>> {
        if self
            .state
            .compare_exchange(0, WRITER_ACTIVE, Ordering::Acquire, Ordering::Relaxed)
            .is_ok()
        {
            return self.wrap_write().map_err(TryLockError::Poisoned);
        }
        Err(TryLockError::WouldBlock)
    }
}

impl<T> Deref for SendRwLockReadGuard<'_, T> {
    type Target = T;

    #[inline]
    fn deref(&self) -> &T {
        // SAFETY: At least one reader holds `state` with `WRITER_ACTIVE == 0`.
        unsafe { &*self.lock.data.get() }
    }
}

impl<T> Drop for SendRwLockReadGuard<'_, T> {
    #[inline]
    fn drop(&mut self) {
        let prev = self.lock.state.fetch_sub(1, Ordering::Release);
        if (prev & READER_MASK) == 1 && (prev & WRITER_WAITING) != 0 {
            let _waiters = crate::lock_unpoisoned(&self.lock.wait_lock);
            self.lock.writers_cv.notify_one();
        }
    }
}

impl<T> Deref for SendRwLockWriteGuard<'_, T> {
    type Target = T;

    #[inline]
    fn deref(&self) -> &T {
        // SAFETY: Writer holds exclusive access (`WRITER_ACTIVE` set, 0 readers).
        unsafe { &*self.lock.data.get() }
    }
}

impl<T> DerefMut for SendRwLockWriteGuard<'_, T> {
    #[inline]
    fn deref_mut(&mut self) -> &mut T {
        // SAFETY: Writer holds exclusive mutable access (`WRITER_ACTIVE` set, 0 readers).
        unsafe { &mut *self.lock.data.get() }
    }
}

impl<T> Drop for SendRwLockWriteGuard<'_, T> {
    #[inline]
    fn drop(&mut self) {
        if !self.lock.poisoned.load(Ordering::Relaxed) && std::thread::panicking() {
            self.lock.poisoned.store(true, Ordering::Release);
        }
        let waiters = crate::lock_unpoisoned(&self.lock.wait_lock);
        let prev = self
            .lock
            .state
            .fetch_and(!WRITER_ACTIVE, Ordering::Release);
        if *waiters > 0 || (prev & WRITER_WAITING) != 0 {
            self.lock.writers_cv.notify_one();
        } else {
            self.lock.readers_cv.notify_all();
        }
    }
}

/// Non-blocking stream wrapper that enforces monotonic deadlines and wakes
/// promptly when `shutdown` is signaled (returning `ConnectionAborted`, never `Interrupted`).
pub(crate) struct ShutdownAwareStream<'a, S> {
    inner: &'a mut S,
    shutdown: &'a AtomicBool,
    deadline: Instant,
}

impl<'a, S: AsRawFd> ShutdownAwareStream<'a, S> {
    #[inline]
    pub(crate) fn new(inner: &'a mut S, shutdown: &'a AtomicBool, timeout: Duration) -> Self {
        Self::with_deadline(inner, shutdown, Instant::now() + timeout)
    }

    #[inline]
    pub(crate) fn with_deadline(
        inner: &'a mut S,
        shutdown: &'a AtomicBool,
        deadline: Instant,
    ) -> Self {
        Self {
            inner,
            shutdown,
            deadline,
        }
    }

    fn poll_ready(&self, events: libc::c_short) -> io::Result<()> {
        let fd = self.inner.as_raw_fd();
        loop {
            if self.shutdown.load(Ordering::Acquire) {
                return Err(io::Error::new(
                    io::ErrorKind::ConnectionAborted,
                    "server shutting down",
                ));
            }
            let Some(remaining) = self.deadline.checked_duration_since(Instant::now()) else {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "socket I/O deadline exceeded",
                ));
            };
            let wait_ms = remaining.as_millis().clamp(1, 50) as libc::c_int;
            let mut pfd = libc::pollfd {
                fd,
                events,
                revents: 0,
            };
            // SAFETY: `pfd` is a valid stack-allocated single-element `pollfd`.
            let rc = unsafe { libc::poll(&mut pfd, 1, wait_ms) };
            if rc > 0 {
                return Ok(());
            }
            if rc < 0 {
                let err = io::Error::last_os_error();
                if err.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                return Err(err);
            }
        }
    }

    #[inline]
    fn io_loop<T>(
        &mut self,
        poll_events: libc::c_short,
        mut op: impl FnMut(&mut S) -> io::Result<T>,
    ) -> io::Result<T> {
        loop {
            match op(self.inner) {
                Ok(val) => return Ok(val),
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                    self.poll_ready(poll_events)?;
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {
                    if self.shutdown.load(Ordering::Acquire) {
                        return Err(io::Error::new(
                            io::ErrorKind::ConnectionAborted,
                            "server shutting down",
                        ));
                    }
                }
                Err(e) => return Err(e),
            }
        }
    }
}

impl<S: Read + AsRawFd> Read for ShutdownAwareStream<'_, S> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.io_loop(libc::POLLIN, |inner| inner.read(buf))
    }
}

impl<S: Write + AsRawFd> Write for ShutdownAwareStream<'_, S> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.io_loop(libc::POLLOUT, |inner| inner.write(buf))
    }

    fn write_vectored(&mut self, bufs: &[io::IoSlice<'_>]) -> io::Result<usize> {
        self.io_loop(libc::POLLOUT, |inner| inner.write_vectored(bufs))
    }

    fn flush(&mut self) -> io::Result<()> {
        self.io_loop(libc::POLLOUT, Write::flush)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    const fn _assert_send<T: Send>() {}
    const fn _assert_sync<T: Sync>() {}

    #[test]
    fn test_send_rwlock_guards_are_send_and_sync() {
        _assert_send::<SendRwLockReadGuard<'static, u64>>();
        _assert_sync::<SendRwLockReadGuard<'static, u64>>();
        _assert_send::<SendRwLockWriteGuard<'static, u64>>();
        _assert_sync::<SendRwLockWriteGuard<'static, u64>>();
    }

    #[test]
    fn repro_m14_send_rwlock_cross_thread_drop_while_writer_waits() {
        let lock = Arc::new(SendRwLock::new(42u64));
        // Acquire on main thread, move guard to another thread BEFORE writer waits, then drop on worker thread.
        let guard: SendRwLockReadGuard<'static, u64> =
            unsafe { std::mem::transmute(lock.read().unwrap()) };
        assert_eq!(*guard, 42);

        let lock_w = Arc::clone(&lock);
        let (started_tx, started_rx) = std::sync::mpsc::channel();
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let writer = std::thread::spawn(move || {
            let _ = started_tx.send(());
            let mut wg = lock_w.write().unwrap();
            *wg = 99;
            let _ = done_tx.send(());
        });

        started_rx.recv().unwrap();
        std::thread::sleep(Duration::from_millis(20));

        // Drop the read guard on a THIRD OS thread!
        let dropper = std::thread::spawn(move || {
            drop(guard);
        });
        dropper.join().unwrap();

        done_rx
            .recv_timeout(Duration::from_secs(3))
            .expect("writer must wake when read guard is dropped on a different OS thread");
        writer.join().unwrap();
        assert_eq!(*lock.read().unwrap(), 99);
    }

    #[test]
    fn test_send_rwlock_writer_preference_concurrent_readers_and_poison() {
        let lock = Arc::new(SendRwLock::new(10usize));
        let r1 = lock.read().unwrap();
        let r2 = lock.read().unwrap();
        assert_eq!(*r1, 10);
        assert_eq!(*r2, 10);

        let lock_w = Arc::clone(&lock);
        let (w_tx, w_rx) = std::sync::mpsc::channel();
        let writer = std::thread::spawn(move || {
            let _ = w_tx.send(());
            let mut w = lock_w.write().unwrap();
            *w = 20;
        });
        w_rx.recv().unwrap();
        // Once writer is registered, give it a moment to set WRITER_WAITING, then try_read must yield WouldBlock.
        let start = Instant::now();
        while !matches!(lock.try_read(), Err(TryLockError::WouldBlock)) {
            assert!(
                start.elapsed() < Duration::from_secs(2),
                "waiting writer should block new try_read callers"
            );
            std::thread::yield_now();
        }
        drop(r1);
        drop(r2);
        writer.join().unwrap();
        assert_eq!(*lock.read().unwrap(), 20);

        // Poison behavior
        let lock_p = Arc::clone(&lock);
        let _ = std::thread::spawn(move || {
            let mut w = lock_p.write().unwrap();
            *w = 77;
            panic!("intentional poison");
        })
        .join();
        assert!(lock.read().is_err());
        assert_eq!(*lock.read_unpoisoned(), 77);
    }
}
