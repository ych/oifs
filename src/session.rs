//! Session module for transparent Master-Proxy coordination
//!
//! Provides `OifsSession`, an abstraction that automatically determines whether
//! to operate in Direct mode (Master: direct `mmap`, zero IPC overhead) or
//! Remote mode (Client: transparent IPC proxy).
//!
//! Supports three session modes:
//! - `SessionMode::Standalone`: Default, direct `DiskManager` access with IPC disabled (zero sockets, zero background threads).
//! - `SessionMode::Local`: Opt-in via `open_local`/`--ipc`, uses Unix Domain Socket (UDS) in `/tmp`
//! - `SessionMode::Network`: Opt-in via `open_network`/`--network`, uses Rendezvous `.image.master` file in the image directory
//!   + TCP transport + Clock-Free Active Ping Probe for NFS/Lustre/multi-node clusters.

use crate::directory::DirectoryEntry;
use crate::disk::{
    CompressionMode, DefragMode, DefragStats, DiskManager, DiskManagerError, FragmentationStats,
    FsckReport, MigrationStats,
};
use crate::inode::Inode;
use crate::ipc::{
    AuthCredential, IpcClient, IpcRequest, IpcResponseData, IpcServer, MasterOrClient,
    SessionEvent, SessionMode, bind_or_connect,
};
use crate::superblock::SuperBlock;
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{Receiver, sync_channel};
use std::sync::{Arc, Mutex, OnceLock};

/// Errors that can occur during session operations
#[derive(Debug)]
pub enum SessionError {
    /// Local DiskManager error
    DiskManager(DiskManagerError),
    /// Standard I/O error
    Io(std::io::Error),
    /// Remote error from Master
    Remote(String),
    /// Unexpected response payload from Master
    UnexpectedResponse,
}

impl std::fmt::Display for SessionError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::DiskManager(e) => write!(f, "DiskManager error: {e}"),
            Self::Io(e) => write!(f, "IO error: {e}"),
            Self::Remote(msg) => write!(f, "Remote error: {msg}"),
            Self::UnexpectedResponse => write!(f, "Unexpected IPC response payload"),
        }
    }
}

impl std::error::Error for SessionError {}

impl From<DiskManagerError> for SessionError {
    fn from(e: DiskManagerError) -> Self {
        Self::DiskManager(e)
    }
}

impl From<std::io::Error> for SessionError {
    fn from(e: std::io::Error) -> Self {
        Self::Io(e)
    }
}

/// Unified session handle for accessing an OIFS file system
///
/// If this process is the first to open the filesystem, it runs in **Direct (Master)** mode:
/// - Local operations directly access `mmap` with zero IPC overhead.
/// - In the background, an IPC server listens for peer processes.
/// - Emits `SessionEvent` when other processes connect.
///
/// If another process is already accessing the filesystem, it runs in **Remote (Client)** mode:
/// - Requests are transparently forwarded to the Master process over a single connection FD.
/// - Automatically handles seamless failover/reconnection if Master exits.
type FallbackMasterSlot = Arc<Mutex<Option<(Arc<DiskManager>, Option<Arc<IpcServer>>)>>>;

#[derive(Clone)]
pub enum OifsSession {
    /// Direct mode with direct disk access (Standalone, or Master with background IPC server)
    Direct {
        dm: Arc<DiskManager>,
        server: Option<Arc<IpcServer>>,
        event_rx: Arc<Mutex<Option<Receiver<SessionEvent>>>>,
        mode: SessionMode,
    },
    /// Client mode with transparent IPC forwarding and self-healing failover
    Remote {
        client: Arc<std::sync::RwLock<Arc<IpcClient>>>,
        image_path: PathBuf,
        mode: SessionMode,
        /// The password kept for the automatic reconnection.
        ///
        /// It lives in a zeroizing buffer, so it is wiped when the
        /// session is dropped instead of lingering in plain heap memory.
        password: Option<zeroize::Zeroizing<String>>,
        dm_fallback: FallbackMasterSlot,
        /// Lock-free fast-path flag set once `dm_fallback` has been populated.
        has_fallback: Arc<std::sync::atomic::AtomicBool>,
    },
}

static SESSION_REGISTRY: OnceLock<Mutex<HashMap<PathBuf, OifsSession>>> = OnceLock::new();

fn session_registry() -> &'static Mutex<HashMap<PathBuf, OifsSession>> {
    SESSION_REGISTRY.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Normalize a path lexically (resolving `.` and `..` without touching disk).
fn normalize_lexical(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            std::path::Component::Prefix(p) => out.push(p.as_os_str()),
            std::path::Component::RootDir => out.push(std::path::Component::RootDir.as_os_str()),
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                if matches!(
                    out.components().next_back(),
                    Some(std::path::Component::Normal(_))
                ) {
                    out.pop();
                } else if !out.has_root() {
                    out.push(std::path::Component::ParentDir.as_os_str());
                }
            }
            std::path::Component::Normal(s) => out.push(s),
        }
    }
    if out.as_os_str().is_empty() {
        PathBuf::from(".")
    } else {
        out
    }
}

/// Resolves a path to its canonical, absolute representation, following any symbolic links
/// (even if the final target file has not yet been created on disk).
pub(crate) fn canonicalize_path<P: AsRef<Path>>(path: P) -> PathBuf {
    let path_ref = path.as_ref();
    if let Ok(canon) = fs::canonicalize(path_ref) {
        return canon;
    }

    let mut current = if path_ref.is_absolute() {
        path_ref.to_path_buf()
    } else {
        std::env::current_dir()
            .unwrap_or_else(|_| PathBuf::from("."))
            .join(path_ref)
    };

    let mut hops = 0;
    while hops < 32 {
        if let Ok(target) = fs::read_link(&current) {
            if target.is_absolute() {
                current = target;
            } else {
                let parent = current.parent().unwrap_or(Path::new("."));
                current = parent.join(target);
            }
            hops += 1;
        } else {
            break;
        }
    }

    if let Ok(canon) = fs::canonicalize(&current) {
        return canon;
    }

    // Walk ancestors upward until we find the deepest existing directory that
    // can be canonicalized, preserving all non-existent trailing components so
    // distinct missing paths never collapse onto `current_dir()`.
    let mut missing: Vec<std::ffi::OsString> = Vec::new();
    let mut probe = current.as_path();
    let mut base = None;
    loop {
        if let Ok(canon) = fs::canonicalize(probe) {
            base = Some(canon);
            break;
        }
        let Some(name) = probe.file_name() else {
            break;
        };
        missing.push(name.to_os_string());
        let Some(parent) = probe.parent() else {
            break;
        };
        if parent.as_os_str().is_empty() {
            break;
        }
        probe = parent;
    }

    let resolved = if let Some(mut b) = base {
        for comp in missing.into_iter().rev() {
            b.push(comp);
        }
        b
    } else {
        current
    };
    normalize_lexical(&resolved)
}

impl OifsSession {
    /// Gets an existing session for the given path from the process-wide registry, or opens a new one in Standalone mode (IPC disabled).
    ///
    /// Automatically resolves symbolic links and relative paths to their canonical form,
    /// ensuring all threads in the same process share the same session with zero IPC overhead.
    pub fn get_or_open<P: AsRef<Path>>(path: P, total_size: u64) -> Result<Self, SessionError> {
        Self::get_or_open_with_mode(path, total_size, SessionMode::Standalone, None, false)
    }

    /// Gets an existing encrypted session or opens a new one with a password in Standalone mode (IPC disabled).
    pub fn get_or_open_with_password<P: AsRef<Path>>(
        path: P,
        total_size: u64,
        password: Option<&str>,
    ) -> Result<Self, SessionError> {
        Self::get_or_open_with_mode(path, total_size, SessionMode::Standalone, password, false)
    }

    /// Gets an existing encrypted session or creates a new one in Standalone mode (IPC disabled).
    pub fn get_or_create_encrypted<P: AsRef<Path>>(
        path: P,
        total_size: u64,
        password: &str,
    ) -> Result<Self, SessionError> {
        Self::get_or_open_with_mode(
            path,
            total_size,
            SessionMode::Standalone,
            Some(password),
            true,
        )
    }

    /// Gets an existing session in Local IPC mode (UDS in /tmp) or opens a new one.
    pub fn get_or_open_local<P: AsRef<Path>>(
        path: P,
        total_size: u64,
    ) -> Result<Self, SessionError> {
        Self::get_or_open_with_mode(path, total_size, SessionMode::Local, None, false)
    }

    /// Alias for `get_or_open_local`.
    pub fn get_or_open_ipc<P: AsRef<Path>>(path: P, total_size: u64) -> Result<Self, SessionError> {
        Self::get_or_open_local(path, total_size)
    }

    /// Gets an existing encrypted session or opens a new one with a password in Local IPC mode (UDS in /tmp).
    pub fn get_or_open_local_with_password<P: AsRef<Path>>(
        path: P,
        total_size: u64,
        password: Option<&str>,
    ) -> Result<Self, SessionError> {
        Self::get_or_open_with_mode(path, total_size, SessionMode::Local, password, false)
    }

    /// Alias for `get_or_open_local_with_password`.
    pub fn get_or_open_ipc_with_password<P: AsRef<Path>>(
        path: P,
        total_size: u64,
        password: Option<&str>,
    ) -> Result<Self, SessionError> {
        Self::get_or_open_local_with_password(path, total_size, password)
    }

    /// Gets an existing encrypted session or creates a new one in Local IPC mode (UDS in /tmp).
    pub fn get_or_create_encrypted_local<P: AsRef<Path>>(
        path: P,
        total_size: u64,
        password: &str,
    ) -> Result<Self, SessionError> {
        Self::get_or_open_with_mode(path, total_size, SessionMode::Local, Some(password), true)
    }

    /// Alias for `get_or_create_encrypted_local`.
    pub fn get_or_create_encrypted_ipc<P: AsRef<Path>>(
        path: P,
        total_size: u64,
        password: &str,
    ) -> Result<Self, SessionError> {
        Self::get_or_create_encrypted_local(path, total_size, password)
    }

    /// Gets an existing session in Network mode or opens a new one.
    pub fn get_or_open_network<P: AsRef<Path>>(
        path: P,
        total_size: u64,
        bind_addr: Option<String>,
    ) -> Result<Self, SessionError> {
        Self::get_or_open_with_mode(
            path,
            total_size,
            SessionMode::Network { bind_addr },
            None,
            false,
        )
    }

    /// Gets an existing encrypted session in Network mode or opens a new one with a password.
    pub fn get_or_open_network_with_password<P: AsRef<Path>>(
        path: P,
        total_size: u64,
        bind_addr: Option<String>,
        password: Option<&str>,
    ) -> Result<Self, SessionError> {
        Self::get_or_open_with_mode(
            path,
            total_size,
            SessionMode::Network { bind_addr },
            password,
            false,
        )
    }

    /// Gets an existing session or opens a new one with full configuration mode.
    ///
    /// Thread-safe: Concurrent calls from multiple threads for the same file (or symlinks pointing
    /// to the same file) will safely synchronize and return clones of the single Master session.
    pub fn get_or_open_with_mode<P: AsRef<Path>>(
        path: P,
        total_size: u64,
        mode: SessionMode,
        password: Option<&str>,
        create_encrypted: bool,
    ) -> Result<Self, SessionError> {
        let canon_key = canonicalize_path(path.as_ref());
        let registry = session_registry();
        let mut guard = crate::lock_unpoisoned(registry);

        if let Some(session) = guard.get(&canon_key) {
            match session {
                OifsSession::Direct { dm, .. } => {
                    dm.verify_password(password)?;
                }
                OifsSession::Remote {
                    password: cached_pwd,
                    dm_fallback,
                    has_fallback,
                    ..
                } => {
                    if has_fallback.load(std::sync::atomic::Ordering::Acquire)
                        && let Some((dm, _)) = crate::lock_unpoisoned(dm_fallback).as_ref()
                    {
                        dm.verify_password(password)?;
                    } else {
                        let is_encrypted = session.superblock()?.encrypted;
                        if !is_encrypted && password.is_some() {
                            return Err(DiskManagerError::NotEncrypted.into());
                        }
                        if is_encrypted {
                            let pwd = password.ok_or(DiskManagerError::PasswordRequired)?;
                            let expected = cached_pwd
                                .as_ref()
                                .ok_or(DiskManagerError::PasswordRequired)?;
                            if !crate::encryption::ct_eq_slice(pwd.as_bytes(), expected.as_bytes())
                            {
                                return Err(DiskManagerError::DecryptionFailed.into());
                            }
                        }
                    }
                }
            }
            return Ok(session.clone());
        }

        let session =
            Self::open_with_mode(&canon_key, total_size, mode, password, create_encrypted)?;
        guard.insert(canon_key, session.clone());
        Ok(session)
    }

    /// Removes a path from the process-wide session registry if present.
    pub fn unregister_from_registry<P: AsRef<Path>>(path: P) -> Option<OifsSession> {
        let canon_key = canonicalize_path(path.as_ref());
        let registry = session_registry();
        let mut guard = crate::lock_unpoisoned(registry);
        guard.remove(&canon_key)
    }

    /// Clears all cached sessions from the process-wide registry.
    pub fn clear_registry() {
        let registry = session_registry();
        let mut guard = crate::lock_unpoisoned(registry);
        guard.clear();
    }

    /// Opens an existing filesystem or creates a new one in Standalone mode (IPC disabled).
    pub fn open<P: AsRef<Path>>(path: P, total_size: u64) -> Result<Self, SessionError> {
        Self::open_with_mode(path, total_size, SessionMode::Standalone, None, false)
    }

    /// Opens an encrypted filesystem with a password in Standalone mode (IPC disabled).
    pub fn open_with_password<P: AsRef<Path>>(
        path: P,
        total_size: u64,
        password: Option<&str>,
    ) -> Result<Self, SessionError> {
        Self::open_with_mode(path, total_size, SessionMode::Standalone, password, false)
    }

    /// Creates a new encrypted filesystem in Standalone mode (IPC disabled).
    pub fn create_encrypted<P: AsRef<Path>>(
        path: P,
        total_size: u64,
        password: &str,
    ) -> Result<Self, SessionError> {
        Self::open_with_mode(
            path,
            total_size,
            SessionMode::Standalone,
            Some(password),
            true,
        )
    }

    /// Creates a new encrypted filesystem using an explicit [`crate::encryption::EncryptionCipher`].
    pub fn create_encrypted_with_cipher<P: AsRef<Path>>(
        path: P,
        total_size: u64,
        mode: SessionMode,
        password: &str,
        journal: bool,
        cipher: crate::encryption::EncryptionCipher,
    ) -> Result<Self, SessionError> {
        Self::open_with_mode_retry(
            path.as_ref(),
            total_size,
            mode,
            Some(password),
            true,
            journal,
            cipher,
            0,
        )
    }

    /// Opens an existing filesystem or creates a new one in Local IPC mode (UDS in /tmp).
    pub fn open_local<P: AsRef<Path>>(path: P, total_size: u64) -> Result<Self, SessionError> {
        Self::open_with_mode(path, total_size, SessionMode::Local, None, false)
    }

    /// Alias for `open_local`.
    pub fn open_ipc<P: AsRef<Path>>(path: P, total_size: u64) -> Result<Self, SessionError> {
        Self::open_local(path, total_size)
    }

    /// Opens an encrypted filesystem with a password in Local IPC mode (UDS in /tmp).
    pub fn open_local_with_password<P: AsRef<Path>>(
        path: P,
        total_size: u64,
        password: Option<&str>,
    ) -> Result<Self, SessionError> {
        Self::open_with_mode(path, total_size, SessionMode::Local, password, false)
    }

    /// Alias for `open_local_with_password`.
    pub fn open_ipc_with_password<P: AsRef<Path>>(
        path: P,
        total_size: u64,
        password: Option<&str>,
    ) -> Result<Self, SessionError> {
        Self::open_local_with_password(path, total_size, password)
    }

    /// Creates a new encrypted filesystem in Local IPC mode (UDS in /tmp).
    pub fn create_encrypted_local<P: AsRef<Path>>(
        path: P,
        total_size: u64,
        password: &str,
    ) -> Result<Self, SessionError> {
        Self::open_with_mode(path, total_size, SessionMode::Local, Some(password), true)
    }

    /// Alias for `create_encrypted_local`.
    pub fn create_encrypted_ipc<P: AsRef<Path>>(
        path: P,
        total_size: u64,
        password: &str,
    ) -> Result<Self, SessionError> {
        Self::create_encrypted_local(path, total_size, password)
    }

    /// Opens an existing filesystem in Network mode (TCP + Rendezvous File)
    pub fn open_network<P: AsRef<Path>>(
        path: P,
        total_size: u64,
        bind_addr: Option<String>,
    ) -> Result<Self, SessionError> {
        Self::open_with_mode(
            path,
            total_size,
            SessionMode::Network { bind_addr },
            None,
            false,
        )
    }

    /// Opens an encrypted filesystem in Network mode (TCP + Rendezvous File)
    pub fn open_network_with_password<P: AsRef<Path>>(
        path: P,
        total_size: u64,
        bind_addr: Option<String>,
        password: Option<&str>,
    ) -> Result<Self, SessionError> {
        Self::open_with_mode(
            path,
            total_size,
            SessionMode::Network { bind_addr },
            password,
            false,
        )
    }

    /// Creates an encrypted filesystem in Network mode (TCP + Rendezvous File)
    pub fn create_encrypted_network<P: AsRef<Path>>(
        path: P,
        total_size: u64,
        bind_addr: Option<String>,
        password: &str,
    ) -> Result<Self, SessionError> {
        Self::open_with_mode(
            path,
            total_size,
            SessionMode::Network { bind_addr },
            Some(password),
            true,
        )
    }

    /// Unified session constructor
    pub fn open_with_mode<P: AsRef<Path>>(
        path: P,
        total_size: u64,
        mode: SessionMode,
        password: Option<&str>,
        create_encrypted: bool,
    ) -> Result<Self, SessionError> {
        Self::open_with_mode_ext(path, total_size, mode, password, create_encrypted, false)
    }

    /// Unified session constructor that creates a **journaled** image.
    ///
    /// Journaling is decided at creation time. Once the image exists, every later
    /// open (including from Proxy processes) auto-detects the journaled layout from
    /// the superblock geometry and replays any outstanding transactions, so callers
    /// never need to pass this flag again.
    pub fn open_journaled_with_mode<P: AsRef<Path>>(
        path: P,
        total_size: u64,
        mode: SessionMode,
        password: Option<&str>,
        create_encrypted: bool,
    ) -> Result<Self, SessionError> {
        Self::open_with_mode_ext(path, total_size, mode, password, create_encrypted, true)
    }

    /// Opens or creates a journaled filesystem in Standalone mode (IPC disabled).
    pub fn open_journaled<P: AsRef<Path>>(path: P, total_size: u64) -> Result<Self, SessionError> {
        Self::open_journaled_with_mode(path, total_size, SessionMode::Standalone, None, false)
    }

    /// Opens or creates a journaled filesystem in Local IPC mode (UDS in /tmp).
    pub fn open_journaled_local<P: AsRef<Path>>(
        path: P,
        total_size: u64,
    ) -> Result<Self, SessionError> {
        Self::open_journaled_with_mode(path, total_size, SessionMode::Local, None, false)
    }

    /// Alias for `open_journaled_local`.
    pub fn open_journaled_ipc<P: AsRef<Path>>(
        path: P,
        total_size: u64,
    ) -> Result<Self, SessionError> {
        Self::open_journaled_local(path, total_size)
    }

    fn open_with_mode_ext<P: AsRef<Path>>(
        path: P,
        total_size: u64,
        mode: SessionMode,
        password: Option<&str>,
        create_encrypted: bool,
        journal: bool,
    ) -> Result<Self, SessionError> {
        Self::open_with_mode_retry(
            path.as_ref(),
            total_size,
            mode,
            password,
            create_encrypted,
            journal,
            crate::encryption::EncryptionCipher::default(),
            0,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn open_with_mode_retry(
        path_ref: &Path,
        total_size: u64,
        mode: SessionMode,
        password: Option<&str>,
        create_encrypted: bool,
        journal: bool,
        cipher: crate::encryption::EncryptionCipher,
        retry_count: usize,
    ) -> Result<Self, SessionError> {
        if mode == SessionMode::Standalone {
            let dm = if create_encrypted {
                let pwd = password.unwrap_or_default();
                DiskManager::create_encrypted_with_cipher(
                    path_ref,
                    total_size,
                    pwd,
                    journal,
                    crate::storage::StorageMode::Mmap,
                    cipher,
                )?
            } else if let Some(pwd) = password {
                DiskManager::open_with_password(path_ref, total_size, Some(pwd))?
            } else if journal {
                DiskManager::open_journaled(path_ref, total_size)?
            } else {
                DiskManager::open(path_ref, total_size)?
            };

            return Ok(OifsSession::Direct {
                dm: Arc::new(dm),
                server: None,
                event_rx: Arc::new(Mutex::new(None)),
                mode,
            });
        }

        let master_or_client = match bind_or_connect(path_ref, &mode) {
            Ok(res) => res,
            Err(_e) if retry_count < 5 => {
                std::thread::sleep(std::time::Duration::from_millis(
                    20 * (retry_count + 1) as u64,
                ));
                return Self::open_with_mode_retry(
                    path_ref,
                    total_size,
                    mode,
                    password,
                    create_encrypted,
                    journal,
                    cipher,
                    retry_count + 1,
                );
            }
            Err(e) => return Err(e.into()),
        };

        match master_or_client {
            MasterOrClient::Master(listener) => {
                let dm_res = if create_encrypted {
                    let pwd = password.unwrap_or_default();
                    DiskManager::create_encrypted_with_cipher(
                        path_ref,
                        total_size,
                        pwd,
                        journal,
                        crate::storage::StorageMode::Mmap,
                        cipher,
                    )
                } else if let Some(pwd) = password {
                    DiskManager::open_with_password(path_ref, total_size, Some(pwd))
                } else if journal {
                    DiskManager::open_journaled(path_ref, total_size)
                } else {
                    DiskManager::open(path_ref, total_size)
                };

                let dm = match dm_res {
                    Ok(d) => d,
                    Err(DiskManagerError::Locking(errno)) => {
                        drop(listener);
                        if retry_count < 5 {
                            std::thread::sleep(std::time::Duration::from_millis(
                                25 * (retry_count + 1) as u64,
                            ));
                            return Self::open_with_mode_retry(
                                path_ref,
                                total_size,
                                mode,
                                password,
                                create_encrypted,
                                journal,
                                cipher,
                                retry_count + 1,
                            );
                        } else {
                            return Err(DiskManagerError::Locking(errno).into());
                        }
                    }
                    Err(e) => return Err(e.into()),
                };

                let dm_arc = Arc::new(dm);
                // Bound the event queue so a Master session whose caller
                // never drains `take_event_receiver()` does not accumulate events
                // without bound.
                let (tx, rx) = sync_channel(crate::ipc::MAX_PENDING_SESSION_EVENTS);
                let server = IpcServer::start(listener, dm_arc.clone(), Some(tx));

                Ok(OifsSession::Direct {
                    dm: dm_arc,
                    server: Some(Arc::new(server)),
                    event_rx: Arc::new(Mutex::new(Some(rx))),
                    mode,
                })
            }
            MasterOrClient::Client {
                stream,
                target_path,
                auth_secret,
            } => {
                let client = IpcClient::new(stream, target_path);
                // The credential is the filesystem password when the client
                // knows it, and the session secret published by the master
                // otherwise. The master decides which one it expects during
                // the handshake.
                let credential = match password {
                    Some(pwd) => AuthCredential::Password(pwd.to_string()),
                    None => match auth_secret {
                        Some(secret) => AuthCredential::Secret(secret),
                        None => AuthCredential::Secret([0u8; 32]),
                    },
                };
                if let Err(e) = client.authenticate(&credential) {
                    let msg = e.to_string();
                    if msg.contains("Password required") {
                        return Err(DiskManagerError::PasswordRequired.into());
                    } else if msg.contains("unencrypted filesystem") {
                        return Err(DiskManagerError::NotEncrypted.into());
                    } else if msg.contains("check password") || msg.contains("Decryption failed") {
                        return Err(DiskManagerError::DecryptionFailed.into());
                    } else if (Self::is_connection_error(&e)
                        || msg.contains("Authentication failed"))
                        && retry_count < 5
                    {
                        // The session secret of a master that is still binding
                        // its socket may not be readable yet, or a stale secret
                        // from a previous run may be in the way. Both clear up
                        // after a short retry.
                        std::thread::sleep(std::time::Duration::from_millis(
                            25 * (retry_count + 1) as u64,
                        ));
                        return Self::open_with_mode_retry(
                            path_ref,
                            total_size,
                            mode,
                            password,
                            create_encrypted,
                            journal,
                            cipher,
                            retry_count + 1,
                        );
                    } else {
                        return Err(SessionError::Remote(msg));
                    }
                }
                Ok(OifsSession::Remote {
                    client: Arc::new(std::sync::RwLock::new(Arc::new(client))),
                    image_path: path_ref.to_path_buf(),
                    mode,
                    password: password.map(|s| zeroize::Zeroizing::new(s.to_string())),
                    dm_fallback: Arc::new(Mutex::new(None)),
                    has_fallback: Arc::new(std::sync::atomic::AtomicBool::new(false)),
                })
            }
        }
    }

    /// Returns `true` if this session is the Master (Direct mode), `false` if Client (Remote mode)
    pub fn is_direct(&self) -> bool {
        matches!(self, OifsSession::Direct { .. })
    }

    /// Returns the session mode (Standalone, Local, or Network)
    pub fn mode(&self) -> &SessionMode {
        match self {
            OifsSession::Direct { mode, .. } => mode,
            OifsSession::Remote { mode, .. } => mode,
        }
    }

    /// Returns the underlying DiskManager if this session is Direct (Standalone or Master).
    pub fn disk_manager(&self) -> Option<Arc<DiskManager>> {
        match self {
            OifsSession::Direct { dm, .. } => Some(dm.clone()),
            OifsSession::Remote { .. } => None,
        }
    }

    /// Installs a background automatic defragmentation configuration.
    ///
    /// Only a Direct (Standalone / Master) session owns the `DiskManager`, so a
    /// Remote (client) session cannot start the coordinator and returns
    /// [`SessionError::Remote`] instead.
    pub fn set_auto_defrag(
        &self,
        config: crate::auto_defrag::AutoDefragConfig,
    ) -> Result<(), SessionError> {
        match self {
            OifsSession::Direct { dm, .. } => {
                dm.set_auto_defrag(config);
                Ok(())
            }
            OifsSession::Remote { .. } => Err(SessionError::Remote(
                "background auto-defragmentation is only available on the master session"
                    .to_string(),
            )),
        }
    }

    /// Returns the counters of the background auto-defragmentation coordinator.
    ///
    /// Returns `None` on a Remote (client) session, which does not own the
    /// `DiskManager`.
    pub fn auto_defrag_stats(&self) -> Option<crate::auto_defrag::AutoDefragStats> {
        match self {
            OifsSession::Direct { dm, .. } => Some(dm.auto_defrag_stats()),
            OifsSession::Remote { .. } => None,
        }
    }

    /// Returns the number of currently active peer processes connected to this Master
    pub fn peer_count(&self) -> usize {
        match self {
            OifsSession::Direct { server, .. } => {
                server.as_ref().map_or(0, |s| s.active_peers_count())
            }
            OifsSession::Remote { .. } => 0,
        }
    }

    /// Returns the total number of peer connections accepted by this Master
    pub fn total_peers_served(&self) -> usize {
        match self {
            OifsSession::Direct { server, .. } => {
                server.as_ref().map_or(0, |s| s.total_peers_served())
            }
            OifsSession::Remote { .. } => 0,
        }
    }

    /// Takes the event receiver (available on Direct Master session)
    pub fn take_event_receiver(&self) -> Option<Receiver<SessionEvent>> {
        match self {
            OifsSession::Direct { event_rx, .. } => {
                let mut guard = crate::lock_unpoisoned(event_rx);
                guard.take()
            }
            OifsSession::Remote { .. } => None,
        }
    }

    /// Sends an IPC request with automatic failover/reconnection if the Master exits
    fn send_request(&self, req: IpcRequest) -> Result<IpcResponseData, SessionError> {
        match self {
            OifsSession::Direct { dm, .. } => {
                IpcServer::handle_request(dm, req).map_err(SessionError::DiskManager)
            }
            OifsSession::Remote {
                client,
                image_path,
                mode,
                password,
                dm_fallback,
                has_fallback,
            } => {
                // 1. Lock-free check on steady-state Remote RPCs: only acquire
                // `dm_fallback` if this session previously failed over to a local Master.
                if has_fallback.load(std::sync::atomic::Ordering::Acquire) {
                    let local_dm = crate::lock_unpoisoned(dm_fallback)
                        .as_ref()
                        .map(|(dm, _)| dm.clone());
                    if let Some(dm) = local_dm {
                        return IpcServer::handle_request(&dm, req)
                            .map_err(SessionError::DiskManager);
                    }
                }

                // 2. Retry loop for high-concurrency master handovers
                let mut current_client = client.read().unwrap_or_else(|e| e.into_inner()).clone();
                for attempt in 0..5 {
                    // The request is borrowed, so a `WriteData`
                    // payload is not cloned for every attempt.
                    match current_client.send(&req) {
                        Ok(data) => return Ok(data),
                        Err(io_err) if Self::is_connection_error(&io_err) => {
                            if attempt == 4 {
                                return Err(SessionError::Remote(io_err.to_string()));
                            }
                            std::thread::sleep(std::time::Duration::from_millis(
                                15 * (attempt + 1) as u64,
                            ));

                            let retry_session = match Self::open_with_mode(
                                image_path,
                                0,
                                mode.clone(),
                                password.as_ref().map(|p| p.as_str()),
                                false,
                            ) {
                                Ok(s) => s,
                                Err(_) if attempt < 4 => {
                                    continue;
                                }
                                Err(e) => return Err(e),
                            };

                            match retry_session {
                                OifsSession::Direct { dm, server, .. } => {
                                    let active_dm = {
                                        let mut guard = crate::lock_unpoisoned(dm_fallback);
                                        if let Some((existing_dm, _)) = guard.as_ref() {
                                            existing_dm.clone()
                                        } else {
                                            // Keep the promoted `IpcServer` alive so other
                                            // secondary clients can connect to this new Master.
                                            *guard = Some((dm.clone(), server));
                                            dm
                                        }
                                    };
                                    has_fallback.store(true, std::sync::atomic::Ordering::Release);
                                    return IpcServer::handle_request(&active_dm, req)
                                        .map_err(SessionError::DiskManager);
                                }
                                OifsSession::Remote {
                                    client: new_client_lock,
                                    ..
                                } => {
                                    let new_client = new_client_lock
                                        .read()
                                        .unwrap_or_else(|e| e.into_inner())
                                        .clone();
                                    *client.write().unwrap_or_else(|e| e.into_inner()) =
                                        new_client.clone();
                                    current_client = new_client;
                                }
                            }
                        }
                        Err(other) => return Err(SessionError::Remote(other.to_string())),
                    }
                }

                Err(SessionError::Remote("Max retry attempts exceeded".into()))
            }
        }
    }

    fn is_connection_error(err: &std::io::Error) -> bool {
        if matches!(
            err.kind(),
            std::io::ErrorKind::BrokenPipe
                | std::io::ErrorKind::ConnectionReset
                | std::io::ErrorKind::ConnectionAborted
                | std::io::ErrorKind::UnexpectedEof
                | std::io::ErrorKind::NotConnected
        ) {
            return true;
        }

        let msg = err.to_string();
        msg.contains("Broken pipe")
            || msg.contains("Connection reset")
            || msg.contains("failed to fill whole buffer")
            || msg.contains("Connection refused")
    }

    /// Creates a new file in a directory
    pub fn create_file(&self, parent_inode_id: u64, name: &str) -> Result<u64, SessionError> {
        match self {
            OifsSession::Direct { dm, .. } => Ok(dm.create_file(parent_inode_id, name)?),
            OifsSession::Remote { .. } => {
                let resp = self.send_request(IpcRequest::CreateFile {
                    parent_inode_id,
                    name: name.to_string(),
                })?;

                match resp {
                    IpcResponseData::InodeId(id) => Ok(id),
                    _ => Err(SessionError::UnexpectedResponse),
                }
            }
        }
    }

    /// Creates a file if it does not exist, or opens (looks up) the existing file.
    pub fn create_or_open_file(
        &self,
        parent_inode_id: u64,
        name: &str,
    ) -> Result<u64, SessionError> {
        if let Some(dm) = self.disk_manager() {
            return dm
                .create_or_open_file(parent_inode_id, name)
                .map_err(SessionError::DiskManager);
        }
        match self.create_file(parent_inode_id, name) {
            Ok(inode_id) => Ok(inode_id),
            Err(SessionError::DiskManager(crate::disk::DiskManagerError::Io(e)))
                if e.kind() == std::io::ErrorKind::AlreadyExists =>
            {
                self.lookup(parent_inode_id, name)
            }
            Err(SessionError::Remote(msg)) if msg.contains("already exists") => {
                self.lookup(parent_inode_id, name)
            }
            Err(e) => Err(e),
        }
    }

    /// Opens a file with the specified [`OpenMode`] matching standard POSIX semantics.
    pub fn open_file(
        &self,
        parent_inode_id: u64,
        name: &str,
        mode: crate::disk::OpenMode,
    ) -> Result<u64, SessionError> {
        match mode {
            crate::disk::OpenMode::OpenExisting => self.lookup(parent_inode_id, name),
            crate::disk::OpenMode::CreateNew => self.create_file(parent_inode_id, name),
            crate::disk::OpenMode::CreateOrOpen => self.create_or_open_file(parent_inode_id, name),
        }
    }

    /// Creates a new directory in a parent directory
    pub fn create_directory(&self, parent_inode_id: u64, name: &str) -> Result<u64, SessionError> {
        match self {
            OifsSession::Direct { dm, .. } => Ok(dm.create_directory(parent_inode_id, name)?),
            OifsSession::Remote { .. } => {
                let resp = self.send_request(IpcRequest::CreateDirectory {
                    parent_inode_id,
                    name: name.to_string(),
                })?;

                match resp {
                    IpcResponseData::InodeId(id) => Ok(id),
                    _ => Err(SessionError::UnexpectedResponse),
                }
            }
        }
    }

    /// Looks up a file/directory by name within a parent directory
    pub fn lookup(&self, parent_inode_id: u64, name: &str) -> Result<u64, SessionError> {
        match self {
            OifsSession::Direct { dm, .. } => Ok(dm.lookup(parent_inode_id, name)?),
            OifsSession::Remote { .. } => {
                let resp = self.send_request(IpcRequest::Lookup {
                    parent_inode_id,
                    name: name.to_string(),
                })?;

                match resp {
                    IpcResponseData::InodeId(id) => Ok(id),
                    _ => Err(SessionError::UnexpectedResponse),
                }
            }
        }
    }

    /// Reads data from a file
    pub fn read_data(&self, inode_id: u64) -> Result<Vec<u8>, SessionError> {
        match self {
            OifsSession::Direct { dm, .. } => Ok(dm.read_data(inode_id)?),
            OifsSession::Remote { .. } => {
                let resp = self.send_request(IpcRequest::ReadData { inode_id })?;

                match resp {
                    IpcResponseData::Data(data) => Ok(data),
                    _ => Err(SessionError::UnexpectedResponse),
                }
            }
        }
    }

    /// Reads up to `buf.len()` bytes at `file_offset` from a file.
    pub fn read_at(
        &self,
        inode_id: u64,
        file_offset: u64,
        buf: &mut [u8],
    ) -> Result<usize, SessionError> {
        match self {
            OifsSession::Direct { dm, .. } => Ok(dm.read_at(inode_id, file_offset, buf)?),
            OifsSession::Remote { .. } => {
                let resp = self.send_request(IpcRequest::ReadAt {
                    inode_id,
                    file_offset,
                    len: buf.len(),
                })?;

                match resp {
                    IpcResponseData::Data(data) => {
                        let to_copy = data.len().min(buf.len());
                        buf[..to_copy].copy_from_slice(&data[..to_copy]);
                        Ok(to_copy)
                    }
                    _ => Err(SessionError::UnexpectedResponse),
                }
            }
        }
    }

    /// Writes data to a file (default: no pre-compression filters)
    pub fn write_data(
        &self,
        inode_id: u64,
        file_offset: u64,
        data: &[u8],
        compression_mode: CompressionMode,
    ) -> Result<(), SessionError> {
        self.write_data_with_filters(
            inode_id,
            file_offset,
            data,
            compression_mode,
            crate::filters::FilterConfig::none(),
        )
    }

    /// Writes data to a file with custom pre-compression filters
    pub fn write_data_with_filters(
        &self,
        inode_id: u64,
        file_offset: u64,
        data: &[u8],
        compression_mode: CompressionMode,
        filter_config: crate::filters::FilterConfig,
    ) -> Result<(), SessionError> {
        match self {
            OifsSession::Direct { dm, .. } => Ok(dm.write_data_with_filters(
                inode_id,
                file_offset,
                data,
                compression_mode,
                filter_config,
            )?),
            OifsSession::Remote { .. } => {
                let resp = self.send_request(IpcRequest::WriteData {
                    inode_id,
                    file_offset,
                    data: data.to_vec(),
                    compression_mode,
                    filter_config,
                })?;

                match resp {
                    IpcResponseData::Unit => Ok(()),
                    _ => Err(SessionError::UnexpectedResponse),
                }
            }
        }
    }

    /// Deletes a file from a directory
    pub fn delete_file(&self, parent_inode_id: u64, name: &str) -> Result<(), SessionError> {
        match self {
            OifsSession::Direct { dm, .. } => Ok(dm.delete_file(parent_inode_id, name)?),
            OifsSession::Remote { .. } => {
                let resp = self.send_request(IpcRequest::DeleteFile {
                    parent_inode_id,
                    name: name.to_string(),
                })?;

                match resp {
                    IpcResponseData::Unit => Ok(()),
                    _ => Err(SessionError::UnexpectedResponse),
                }
            }
        }
    }

    /// Truncates or extends a file to the specified size in bytes
    pub fn truncate(&self, inode_id: u64, new_size: u64) -> Result<(), SessionError> {
        match self {
            OifsSession::Direct { dm, .. } => Ok(dm.truncate(inode_id, new_size)?),
            OifsSession::Remote { .. } => {
                let resp = self.send_request(IpcRequest::Truncate { inode_id, new_size })?;

                match resp {
                    IpcResponseData::Unit => Ok(()),
                    _ => Err(SessionError::UnexpectedResponse),
                }
            }
        }
    }

    /// Truncates or extends a file by path
    pub fn truncate_path(&self, path: &str, new_size: u64) -> Result<(), SessionError> {
        let inode_id = self.resolve_path(path)?;
        self.truncate(inode_id, new_size)
    }

    /// Resolves a path (e.g. "docs/file.txt") to an Inode ID
    pub fn resolve_path(&self, path: &str) -> Result<u64, SessionError> {
        match self {
            OifsSession::Direct { dm, .. } => Ok(dm.resolve_path(path)?),
            OifsSession::Remote { .. } => {
                let resp = self.send_request(IpcRequest::ResolvePath {
                    path: path.to_string(),
                })?;

                match resp {
                    IpcResponseData::InodeId(id) => Ok(id),
                    _ => Err(SessionError::UnexpectedResponse),
                }
            }
        }
    }

    /// Resolves the parent directory inode ID and filename component for a path
    pub fn resolve_parent(&self, path: &str) -> Result<(u64, String), SessionError> {
        match self {
            OifsSession::Direct { dm, .. } => Ok(dm.resolve_parent(path)?),
            OifsSession::Remote { .. } => {
                let resp = self.send_request(IpcRequest::ResolveParent {
                    path: path.to_string(),
                })?;

                match resp {
                    IpcResponseData::ResolveParent { parent_id, name } => Ok((parent_id, name)),
                    _ => Err(SessionError::UnexpectedResponse),
                }
            }
        }
    }

    /// Reads an inode from the inode table
    pub fn read_inode(&self, inode_id: u64) -> Result<Inode, SessionError> {
        match self {
            OifsSession::Direct { dm, .. } => Ok(dm.read_inode(inode_id)?),
            OifsSession::Remote { .. } => {
                let resp = self.send_request(IpcRequest::ReadInode { inode_id })?;

                match resp {
                    IpcResponseData::Inode(inode) => Ok(inode),
                    _ => Err(SessionError::UnexpectedResponse),
                }
            }
        }
    }

    /// Lists all entries in a directory
    pub fn list_dir(&self, dir_inode_id: u64) -> Result<Vec<DirectoryEntry>, SessionError> {
        match self {
            OifsSession::Direct { dm, .. } => Ok(dm.list_dir(dir_inode_id)?),
            OifsSession::Remote { .. } => {
                let resp = self.send_request(IpcRequest::ListDir { dir_inode_id })?;

                match resp {
                    IpcResponseData::DirectoryEntries(entries) => Ok(entries),
                    _ => Err(SessionError::UnexpectedResponse),
                }
            }
        }
    }

    /// Gets a copy of the SuperBlock
    pub fn superblock(&self) -> Result<SuperBlock, SessionError> {
        match self {
            OifsSession::Direct { dm, .. } => Ok(dm.superblock()),
            OifsSession::Remote { .. } => {
                let resp = self.send_request(IpcRequest::GetSuperblock)?;

                match resp {
                    IpcResponseData::Superblock(sb) => Ok(sb),
                    _ => Err(SessionError::UnexpectedResponse),
                }
            }
        }
    }

    /// `true` when this image still uses the legacy inode format.
    pub fn needs_migration(&self) -> Result<bool, SessionError> {
        Ok(self.superblock()?.is_legacy_inode_format())
    }

    /// `true` when a previous format migration was interrupted.
    pub fn migration_in_progress(&self) -> Result<bool, SessionError> {
        Ok(self.superblock()?.is_migration_in_progress())
    }

    /// Upgrade a legacy image to the current inode format, in place.
    ///
    /// Idempotent and resumable; see [`crate::disk::DiskManager::migrate`] for the
    /// crash-safety argument.
    pub fn migrate(&self) -> Result<MigrationStats, SessionError> {
        match self {
            OifsSession::Direct { dm, .. } => Ok(dm.migrate()?),
            OifsSession::Remote { .. } => {
                let resp = self.send_request(IpcRequest::Migrate)?;
                match resp {
                    IpcResponseData::Migration(stats) => Ok(stats),
                    _ => Err(SessionError::UnexpectedResponse),
                }
            }
        }
    }

    /// Flushes any pending memory-mapped changes to disk
    pub fn flush(&self) -> Result<(), SessionError> {
        match self {
            OifsSession::Direct { dm, .. } => Ok(dm.flush()?),
            OifsSession::Remote { .. } => {
                let resp = self.send_request(IpcRequest::Flush)?;

                match resp {
                    IpcResponseData::Unit => Ok(()),
                    _ => Err(SessionError::UnexpectedResponse),
                }
            }
        }
    }

    /// Analyzes disk fragmentation
    pub fn analyze_fragmentation(&self) -> Result<FragmentationStats, SessionError> {
        match self {
            OifsSession::Direct { dm, .. } => Ok(dm.analyze_fragmentation()?),
            OifsSession::Remote { .. } => {
                let resp = self.send_request(IpcRequest::AnalyzeFragmentation)?;

                match resp {
                    IpcResponseData::Fragmentation(stats) => Ok(stats),
                    _ => Err(SessionError::UnexpectedResponse),
                }
            }
        }
    }

    /// Defragments the filesystem
    pub fn defragment(
        &self,
        source_path: &str,
        mode: DefragMode,
        output_path: Option<&str>,
    ) -> Result<DefragStats, SessionError> {
        match self {
            OifsSession::Direct { dm, .. } => Ok(dm.defragment(source_path, mode, output_path)?),
            OifsSession::Remote { .. } => {
                let resp = self.send_request(IpcRequest::Defragment {
                    source_path: source_path.to_string(),
                    mode,
                    output_path: output_path.map(|s| s.to_string()),
                })?;

                match resp {
                    IpcResponseData::Defrag(stats) => Ok(stats),
                    _ => Err(SessionError::UnexpectedResponse),
                }
            }
        }
    }

    /// Verifies structural filesystem integrity (fsck)
    pub fn verify_integrity(&self) -> Result<FsckReport, SessionError> {
        match self {
            OifsSession::Direct { dm, .. } => Ok(dm.verify_integrity()?),
            OifsSession::Remote { .. } => {
                let resp = self.send_request(IpcRequest::VerifyIntegrity)?;

                match resp {
                    IpcResponseData::Fsck(report) => Ok(report),
                    _ => Err(SessionError::UnexpectedResponse),
                }
            }
        }
    }

    /// Registers a trained Zstd dictionary on this mount and returns its `dict_id` (`Direct` mode).
    pub fn register_zstd_dict(&self, dict_bytes: &[u8]) -> Result<u32, SessionError> {
        match self {
            OifsSession::Direct { dm, .. } => Ok(dm.register_zstd_dict(dict_bytes)?),
            OifsSession::Remote { .. } => Err(SessionError::Remote(
                "Zstd dictionary registration is only supported in Direct/Standalone sessions"
                    .into(),
            )),
        }
    }

    /// Registers a trained Zstd dictionary and sets it as the default compression dictionary.
    pub fn register_and_use_zstd_dict(&self, dict_bytes: &[u8]) -> Result<u32, SessionError> {
        match self {
            OifsSession::Direct { dm, .. } => Ok(dm.register_and_use_zstd_dict(dict_bytes)?),
            OifsSession::Remote { .. } => Err(SessionError::Remote(
                "Zstd dictionary registration is only supported in Direct/Standalone sessions"
                    .into(),
            )),
        }
    }

    /// Sets or clears (`None`) the active default compression dictionary ID (`Direct` mode).
    pub fn set_default_zstd_dict(&self, dict_id: Option<u32>) -> Result<(), SessionError> {
        match self {
            OifsSession::Direct { dm, .. } => Ok(dm.set_default_zstd_dict(dict_id)?),
            OifsSession::Remote { .. } => Err(SessionError::Remote(
                "Zstd dictionary configuration is only supported in Direct/Standalone sessions"
                    .into(),
            )),
        }
    }

    /// Trains a Zstd dictionary from regular files inside `dir_inode_id` (`Direct` mode).
    pub fn train_zstd_dict_from_dir(
        &self,
        dir_inode_id: u64,
        max_dict_bytes: usize,
        max_samples: usize,
    ) -> Result<Vec<u8>, SessionError> {
        match self {
            OifsSession::Direct { dm, .. } => {
                Ok(dm.train_zstd_dict_from_dir(dir_inode_id, max_dict_bytes, max_samples)?)
            }
            OifsSession::Remote { .. } => Err(SessionError::Remote(
                "Zstd dictionary training is only supported in Direct/Standalone sessions".into(),
            )),
        }
    }

    /// Returns the total byte size of the mounted image (`Direct` mode).
    pub fn image_size_bytes(&self) -> Result<u64, SessionError> {
        match self {
            OifsSession::Direct { dm, .. } => Ok(dm.image_size_bytes()),
            OifsSession::Remote { .. } => Err(SessionError::Remote(
                "image_size_bytes is only supported in Direct/Standalone sessions".into(),
            )),
        }
    }

    /// Configures automatic container expansion on capacity exhaustion (`Direct` mode).
    pub fn set_auto_grow(&self, config: crate::disk::AutoGrowConfig) -> Result<(), SessionError> {
        match self {
            OifsSession::Direct { dm, .. } => {
                dm.set_auto_grow(config);
                Ok(())
            }
            OifsSession::Remote { .. } => Err(SessionError::Remote(
                "auto_grow is only supported in Direct/Standalone sessions".into(),
            )),
        }
    }

    /// Returns the active [`crate::disk::AutoGrowConfig`] (`Direct` mode).
    pub fn auto_grow_config(&self) -> Result<crate::disk::AutoGrowConfig, SessionError> {
        match self {
            OifsSession::Direct { dm, .. } => Ok(dm.auto_grow_config()),
            OifsSession::Remote { .. } => Err(SessionError::Remote(
                "auto_grow_config is only supported in Direct/Standalone sessions".into(),
            )),
        }
    }

    /// Explicitly grows the container to at least `new_size_bytes` (`Direct` mode).
    pub fn grow(&self, new_size_bytes: u64) -> Result<crate::disk::ResizeStats, SessionError> {
        match self {
            OifsSession::Direct { dm, .. } => Ok(dm.grow(new_size_bytes)?),
            OifsSession::Remote { .. } => Err(SessionError::Remote(
                "grow is only supported in Direct/Standalone sessions".into(),
            )),
        }
    }

    /// Resizes (grows or shrinks) the container to `new_size_bytes` (`Direct` mode).
    pub fn resize(&self, new_size_bytes: u64) -> Result<crate::disk::ResizeStats, SessionError> {
        match self {
            OifsSession::Direct { dm, .. } => Ok(dm.resize(new_size_bytes)?),
            OifsSession::Remote { .. } => Err(SessionError::Remote(
                "resize is only supported in Direct/Standalone sessions".into(),
            )),
        }
    }

    /// Compacts allocated blocks and reclaims unused space (`Direct` mode).
    pub fn vacuum(
        &self,
        options: crate::disk::VacuumOptions,
    ) -> Result<crate::disk::VacuumStats, SessionError> {
        match self {
            OifsSession::Direct { dm, .. } => Ok(dm.vacuum(options)?),
            OifsSession::Remote { .. } => Err(SessionError::Remote(
                "vacuum is only supported in Direct/Standalone sessions".into(),
            )),
        }
    }

    /// Reads a copy of a raw block (used by debug and low level tools)
    pub fn get_block_copy(&self, block_id: u64) -> Result<Option<Vec<u8>>, SessionError> {
        match self {
            OifsSession::Direct { dm, .. } => Ok(dm.get_block_copy(block_id)),
            OifsSession::Remote { .. } => {
                let resp = self.send_request(IpcRequest::GetBlockCopy { block_id })?;

                match resp {
                    IpcResponseData::BlockCopy(copy) => Ok(copy),
                    _ => Err(SessionError::UnexpectedResponse),
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_canonicalize_path_preserves_distinct_missing_parents() {
        let p1 = canonicalize_path("/definitely_nonexistent_parent_alpha/sub/disk.img");
        let p2 = canonicalize_path("/definitely_nonexistent_parent_beta/sub/disk.img");
        assert_ne!(p1, p2);
        assert!(p1.ends_with("definitely_nonexistent_parent_alpha/sub/disk.img"));
        assert!(p2.ends_with("definitely_nonexistent_parent_beta/sub/disk.img"));

        let r1 = canonicalize_path("nonexistent_rel_alpha/foo/../bar.img");
        let r2 = canonicalize_path("nonexistent_rel_beta/bar.img");
        assert_ne!(r1, r2);
        assert!(r1.ends_with("nonexistent_rel_alpha/bar.img"));
        assert!(r2.ends_with("nonexistent_rel_beta/bar.img"));
    }
}
