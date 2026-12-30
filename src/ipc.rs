//! IPC communication module for OIFS file system
//!
//! Provides dual-mode inter-process communication:
//! 1. Default Local Mode: Unix Domain Socket (UDS) based in `/tmp`
//! 2. Optional Network Mode: Rendezvous File (`.image.master`) in the image directory
//!    + TCP Transport + Clock-Free Active Ping Probe for NFS/Lustre/multi-node clusters.

use std::cell::RefCell;
use std::fs::{self, OpenOptions};
use std::io::{self, Read, Write};
use std::net::{TcpListener, TcpStream, ToSocketAddrs};
use std::os::unix::io::{AsRawFd, RawFd};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::SyncSender;
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use bincode::Options as _;
use serde::{Deserialize, Serialize, de::DeserializeOwned};

use crate::directory::DirectoryEntry;
use crate::disk::{
    CompressionMode, DefragMode, DefragStats, DiskManager, DiskManagerError, FragmentationStats,
    FsckReport, MigrationStats,
};
use crate::inode::Inode;
use crate::superblock::SuperBlock;

/// Session transport mode
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum SessionMode {
    /// Default: Standalone mode (IPC disabled, direct DiskManager access, no sockets or server threads)
    #[default]
    Standalone,
    /// Local machine IPC mode, using Unix Domain Socket (UDS) in `/tmp`
    Local,
    /// Network / Cluster mode: uses Rendezvous master file in the image directory + TCP transport + Active Ping Probe
    Network {
        /// Custom bind address (e.g. "0.0.0.0:9050" or "127.0.0.1:0")
        bind_addr: Option<String>,
    },
}

impl SessionMode {
    /// Returns `true` if IPC is enabled (`Local` or `Network`).
    pub fn is_ipc_enabled(&self) -> bool {
        !matches!(self, SessionMode::Standalone)
    }
}

/// Metadata stored in the `.image.master` rendezvous file for Network Mode
#[derive(Clone, Serialize, Deserialize)]
pub struct MasterInfo {
    pub addr: String,
    pub pid: u32,
    /// Hex-encoded session secret used to authenticate IPC clients.
    ///
    /// The rendezvous file is written with owner-only permissions, so only
    /// processes that may read the image directory can obtain it.
    #[serde(default)]
    pub auth_token: String,
    /// Monotonic Block 0 `master_epoch` held by the active Master publishing this rendezvous file.
    #[serde(default)]
    pub master_epoch: u64,
}

impl std::fmt::Debug for MasterInfo {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MasterInfo")
            .field("addr", &self.addr)
            .field("pid", &self.pid)
            .field("auth_token", &"<redacted>")
            .finish()
    }
}

impl Drop for MasterInfo {
    fn drop(&mut self) {
        zeroize::Zeroize::zeroize(&mut self.auth_token);
    }
}

pub(crate) const ERR_PASSWORD_REQUIRED: &str = "Password required to access encrypted filesystem";
pub(crate) const ERR_UNENCRYPTED_FS: &str =
    "Master does not accept a password for an unencrypted filesystem";
pub(crate) const ERR_AUTH_FAILED: &str = "Master failed to prove it holds the filesystem key";

#[inline]
fn fill_random_bytes(buf: &mut [u8]) {
    chacha20poly1305::aead::rand_core::RngCore::fill_bytes(
        &mut chacha20poly1305::aead::OsRng,
        buf,
    );
}

/// Abstract Stream supporting both Unix Domain Sockets and TCP
pub enum IpcStream {
    Unix(UnixStream),
    Tcp(TcpStream),
}

macro_rules! dispatch_stream {
    ($self:expr, $s:ident => $body:expr) => {
        match $self {
            IpcStream::Unix($s) => $body,
            IpcStream::Tcp($s) => $body,
        }
    };
}

impl Read for IpcStream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        dispatch_stream!(self, s => s.read(buf))
    }
}

impl Write for IpcStream {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        dispatch_stream!(self, s => s.write(buf))
    }

    fn flush(&mut self) -> io::Result<()> {
        dispatch_stream!(self, s => s.flush())
    }
}

impl AsRawFd for IpcStream {
    fn as_raw_fd(&self) -> RawFd {
        dispatch_stream!(self, s => s.as_raw_fd())
    }
}

impl IpcStream {
    pub fn set_nonblocking(&self, nonblocking: bool) -> io::Result<()> {
        dispatch_stream!(self, s => s.set_nonblocking(nonblocking))
    }

    /// Sets the read timeout of the underlying socket.
    pub fn set_read_timeout(&self, timeout: Option<Duration>) -> io::Result<()> {
        dispatch_stream!(self, s => s.set_read_timeout(timeout))
    }

    /// Sets the write timeout of the underlying socket.
    pub fn set_write_timeout(&self, timeout: Option<Duration>) -> io::Result<()> {
        dispatch_stream!(self, s => s.set_write_timeout(timeout))
    }

    /// Shuts the connection down in both directions.
    pub fn shutdown(&self, how: std::net::Shutdown) -> io::Result<()> {
        dispatch_stream!(self, s => s.shutdown(how))
    }
}

/// Abstract Listener supporting both Unix Domain Sockets and TCP
pub enum IpcListener {
    Unix {
        listener: UnixListener,
        socket_path: PathBuf,
        /// File holding the session secret, readable by the owner only.
        token_path: PathBuf,
        /// The session secret published to legitimate peers.
        auth_secret: [u8; AUTH_SECRET_LEN],
        /// Whether dropping an unstarted listener should remove its socket/token files.
        #[doc(hidden)]
        cleanup_on_drop: bool,
    },
    Tcp {
        listener: TcpListener,
        local_addr: String,
        master_file_path: PathBuf,
        /// The session secret published to legitimate peers.
        auth_secret: [u8; AUTH_SECRET_LEN],
        /// Whether dropping an unstarted listener should remove its `.master` file.
        #[doc(hidden)]
        cleanup_on_drop: bool,
    },
}

fn safe_remove_master_file_if_owned(master_path: &Path, expected_secret: &[u8; AUTH_SECRET_LEN]) {
    let Ok(info) = read_master_info(master_path) else {
        return;
    };
    let expected_hex = hex_encode(expected_secret);
    if ct_eq(info.auth_token.as_bytes(), expected_hex.as_bytes()) {
        safe_remove_owned_file(master_path);
    }
}

impl Drop for IpcListener {
    fn drop(&mut self) {
        match self {
            IpcListener::Unix {
                socket_path,
                token_path,
                cleanup_on_drop,
                ..
            } if *cleanup_on_drop => {
                safe_remove_owned_file(socket_path);
                safe_remove_owned_file(token_path);
            }
            IpcListener::Tcp {
                master_file_path,
                auth_secret,
                cleanup_on_drop,
                ..
            } if *cleanup_on_drop => {
                safe_remove_master_file_if_owned(master_file_path, auth_secret);
            }
            _ => {}
        }
    }
}

/// Event types emitted when other processes interact with the master
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum SessionEvent {
    /// A new peer process has connected
    PeerConnected { peer_id: usize },
    /// A peer process has disconnected
    PeerDisconnected { peer_id: usize },
    /// A request was handled by the master on behalf of a peer
    RequestHandled { peer_id: usize, req_type: String },
}

/// Computes a unique, deterministic Unix Domain Socket path for a given image file.
///
/// The socket lives in a per-user private directory (mode `0700`) instead of
/// the world-writable `/tmp`, and the socket itself is created with mode
/// `0600`. Both restrict access to the owner's own processes.
pub fn get_socket_path<P: AsRef<Path>>(image_path: P) -> PathBuf {
    use std::collections::hash_map::DefaultHasher;
    use std::hash::{Hash, Hasher};

    let abs_path = crate::session::canonicalize_path(image_path);

    let mut hasher = DefaultHasher::new();
    abs_path.to_string_lossy().hash(&mut hasher);
    let hash = hasher.finish();

    let file_name = abs_path
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_else(|| "image".to_string());

    let safe_name: String = file_name
        .chars()
        .map(|c| if c.is_alphanumeric() { c } else { '_' })
        .take(12)
        .collect();

    get_private_runtime_dir().join(format!("oifs_{}_{:016x}.sock", safe_name, hash))
}

/// Path of the file that holds the session secret of a local (UDS) master.
pub fn get_token_path<P: AsRef<Path>>(image_path: P) -> PathBuf {
    let mut path = get_socket_path(image_path).into_os_string();
    path.push(".tok");
    PathBuf::from(path)
}

/// Returns the per-user private directory used for IPC sockets and tokens.
///
/// The directory is created with mode `0700`, so only the owning user can
/// reach the socket or read the session secret. `$XDG_RUNTIME_DIR` is used
/// when it is set, otherwise a `oifs-<uid>` directory below the temp dir.
pub fn get_private_runtime_dir() -> PathBuf {
    match try_get_private_runtime_dir() {
        Ok(dir) => dir,
        Err(_) => raw_private_runtime_dir(
            std::env::var_os("XDG_RUNTIME_DIR").as_deref(),
            &std::env::temp_dir(),
            current_euid(),
        ),
    }
}

#[inline]
fn current_euid() -> u32 {
    // SAFETY: `geteuid` has no preconditions and is thread-safe on Unix.
    unsafe { libc::geteuid() }
}

fn raw_private_runtime_dir(
    xdg_runtime_dir: Option<&std::ffi::OsStr>,
    temp_base: &Path,
    euid: u32,
) -> PathBuf {
    let base = match xdg_runtime_dir {
        Some(dir) if !dir.is_empty() => PathBuf::from(dir),
        _ => temp_base.join(format!("oifs-{euid}")),
    };
    base.join("oifs")
}

/// Ensures `path` exists as a real (non-symlink) directory owned by `expected_uid`
/// with permissions restricted to owner-only (`mode & 0o077 == 0`, tightening to `0o700`).
pub fn ensure_private_dir(path: &Path, expected_uid: u32) -> io::Result<()> {
    use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};

    match fs::symlink_metadata(path) {
        Ok(_) => {}
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            if let Err(create_err) = fs::DirBuilder::new().mode(0o700).create(path)
                && create_err.kind() != io::ErrorKind::AlreadyExists
            {
                return Err(create_err);
            }
        }
        Err(e) => return Err(e),
    }

    let meta = fs::symlink_metadata(path)?;
    if meta.file_type().is_symlink() || !meta.file_type().is_dir() {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!(
                "Refusing untrusted non-directory or symlink IPC runtime path {:?}",
                path
            ),
        ));
    }
    if meta.uid() != expected_uid {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!(
                "IPC runtime directory {:?} is owned by uid {} instead of {}",
                path,
                meta.uid(),
                expected_uid
            ),
        ));
    }
    if (meta.mode() & 0o077) != 0 {
        fs::set_permissions(path, fs::Permissions::from_mode(0o700))?;
        let recheck = fs::symlink_metadata(path)?;
        if recheck.file_type().is_symlink()
            || !recheck.file_type().is_dir()
            || recheck.uid() != expected_uid
            || (recheck.mode() & 0o077) != 0
        {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!("Failed to restrict IPC runtime directory {:?}", path),
            ));
        }
    }
    Ok(())
}

/// Validates and initializes an isolated per-user runtime directory from explicit inputs.
pub fn resolve_private_runtime_dir_with(
    xdg_runtime_dir: Option<&std::ffi::OsStr>,
    temp_base: &Path,
    expected_uid: u32,
) -> io::Result<PathBuf> {
    let base = match xdg_runtime_dir {
        Some(dir) if !dir.is_empty() => {
            let p = PathBuf::from(dir);
            ensure_private_dir(&p, expected_uid)?;
            p
        }
        _ => {
            let p = temp_base.join(format!("oifs-{expected_uid}"));
            ensure_private_dir(&p, expected_uid)?;
            p
        }
    };
    let dir = base.join("oifs");
    ensure_private_dir(&dir, expected_uid)?;
    Ok(dir)
}

fn try_get_private_runtime_dir() -> io::Result<PathBuf> {
    resolve_private_runtime_dir_with(
        std::env::var_os("XDG_RUNTIME_DIR").as_deref(),
        &std::env::temp_dir(),
        current_euid(),
    )
}

fn validate_parent_private_dir(path: &Path) -> io::Result<()> {
    let Some(parent) = path.parent() else {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "IPC path has no parent directory",
        ));
    };
    // Validate the runtime root when the target lives under it, plus the immediate parent.
    let euid = current_euid();
    if let Ok(runtime_dir) = try_get_private_runtime_dir()
        && parent == runtime_dir
    {
        return Ok(());
    }
    ensure_private_dir(parent, euid)
}

fn safe_remove_owned_file(path: &Path) {
    use std::os::unix::fs::MetadataExt;
    if let Ok(meta) = fs::symlink_metadata(path)
        && !meta.file_type().is_symlink()
        && meta.uid() == current_euid()
    {
        let _ = fs::remove_file(path);
    }
}

#[cfg(any(
    target_os = "macos",
    target_os = "ios",
    target_os = "freebsd",
    target_os = "openbsd",
    target_os = "netbsd",
    target_os = "dragonfly"
))]
fn unix_peer_uid(fd: RawFd) -> io::Result<Option<u32>> {
    let mut peer_uid: libc::uid_t = 0;
    let mut peer_gid: libc::gid_t = 0;
    let rc = unsafe { libc::getpeereid(fd, &mut peer_uid, &mut peer_gid) };
    if rc != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(Some(peer_uid))
}

#[cfg(target_os = "linux")]
fn unix_peer_uid(fd: RawFd) -> io::Result<Option<u32>> {
    let mut cred = libc::ucred {
        pid: 0,
        uid: 0,
        gid: 0,
    };
    let mut len = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
    let rc = unsafe {
        libc::getsockopt(
            fd,
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            (&mut cred as *mut libc::ucred).cast(),
            &mut len,
        )
    };
    if rc != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(Some(cred.uid))
}

#[cfg(not(any(
    target_os = "macos",
    target_os = "ios",
    target_os = "freebsd",
    target_os = "openbsd",
    target_os = "netbsd",
    target_os = "dragonfly",
    target_os = "linux"
)))]
fn unix_peer_uid(_fd: RawFd) -> io::Result<Option<u32>> {
    Ok(None)
}

/// Verifies via kernel peer credentials that a connected Unix Domain Socket belongs
/// strictly to the current effective UID.
fn verify_unix_peer_uid(stream: &UnixStream) -> io::Result<()> {
    let expected_uid = current_euid();
    if let Some(peer_uid) = unix_peer_uid(stream.as_raw_fd())?
        && peer_uid != expected_uid
    {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!(
                "Unix IPC peer UID {} does not match owner UID {}",
                peer_uid, expected_uid
            ),
        ));
    }
    Ok(())
}

/// Restricts a path to the given POSIX mode (best effort).
fn restrict_permissions(path: &Path, mode: u32) {
    use std::os::unix::fs::PermissionsExt;
    let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode));
}

/// Computes the path for the `.image.master` rendezvous file in the image directory
pub fn get_master_info_path<P: AsRef<Path>>(image_path: P) -> PathBuf {
    let abs_p = crate::session::canonicalize_path(image_path);

    let file_name = abs_p
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_else(|| "disk.img".to_string());
    let parent = abs_p.parent().unwrap_or(Path::new("."));
    parent.join(format!(".{}.master", file_name))
}

/// Returns `true` when every address of `bind_addr` is a loopback address.
///
/// The network transport is plain TCP without TLS, so it must not be
/// exposed to other machines by accident. A non-loopback bind therefore has to
/// be requested explicitly.
pub fn is_loopback_bind(bind_addr: &str) -> bool {
    let host = bind_addr
        .rsplit_once(':')
        .map(|(host, _)| host)
        .unwrap_or(bind_addr)
        .trim_matches(|c| c == '[' || c == ']');
    // An empty host means "all interfaces".
    if host.is_empty() {
        return false;
    }
    match host.parse::<std::net::IpAddr>() {
        Ok(ip) => ip.is_loopback(),
        // A host name cannot be resolved synchronously here; treat it as
        // non-loopback so the safe default applies.
        Err(_) => false,
    }
}

/// Maximum client-side response frame accepted during `AuthChallenge` / `AuthResponse`.
///
/// Sized for the signed `AuthChallenge` envelope plus a compact `KEYSLOT_REGION_LEN`
/// (3,840 B) keyslot table while rejecting unauthenticated multi-megabyte replies.
pub const CLIENT_AUTH_MAX_FRAME_BYTES: usize = 8192;

fn configure_client_stream_timeouts(stream: &IpcStream, timeout: Duration) {
    match stream {
        IpcStream::Unix(u) => {
            let _ = u.set_read_timeout(Some(timeout));
            let _ = u.set_write_timeout(Some(timeout));
        }
        IpcStream::Tcp(t) => {
            let _ = t.set_read_timeout(Some(timeout));
            let _ = t.set_write_timeout(Some(timeout));
        }
    }
}

fn connect_tcp_with_timeout(addr_str: &str, timeout: Duration) -> io::Result<TcpStream> {
    let addrs: Vec<_> = addr_str.to_socket_addrs()?.collect();
    if addrs.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "No resolved socket addresses for TCP IPC endpoint",
        ));
    }
    let mut last_err = None;
    for addr in addrs {
        match crate::retry_eintr(|| TcpStream::connect_timeout(&addr, timeout)) {
            Ok(s) => return Ok(s),
            Err(e) => last_err = Some(e),
        }
    }
    Err(last_err.unwrap_or_else(|| io::Error::other("TCP connect failed")))
}

/// Probes a TCP master address to verify if it is alive (Clock-Free Active Ping Probe)
pub fn is_tcp_master_alive(addr_str: &str) -> bool {
    let addrs: Vec<_> = match addr_str.to_socket_addrs() {
        Ok(iter) => iter.collect(),
        Err(_) => return false,
    };

    for addr in addrs {
        if let Ok(mut stream) =
            crate::retry_eintr(|| TcpStream::connect_timeout(&addr, Duration::from_millis(500)))
        {
            let _ = stream.set_nodelay(true);
            let _ = stream.set_read_timeout(Some(Duration::from_millis(500)));
            let _ = stream.set_write_timeout(Some(Duration::from_millis(500)));
            if write_framed(&mut stream, &IpcRequest::Ping).is_ok()
                && let Ok(IpcResponse::Success(IpcResponseData::Pong)) =
                    read_framed_with_limit::<_, IpcResponse>(&mut stream, PRE_AUTH_MAX_FRAME_BYTES)
            {
                return true;
            }
        }
    }
    false
}

/// Length of the nonces exchanged during the authentication handshake.
pub const AUTH_NONCE_LEN: usize = 32;

/// Length of the authentication MAC.
pub const AUTH_MAC_LEN: usize = 32;

/// Length of the session secret a master publishes to legitimate peers.
pub const AUTH_SECRET_LEN: usize = 32;

/// Domain separator for the authentication transcript.
const AUTH_DOMAIN: &[u8] = b"oifs-ipc-auth-v1";

/// Maximum number of peers that may be connected to a master at the same time.
///
/// Bounds the resource usage of a hostile client that opens connections and
/// never authenticates.
pub const MAX_CONCURRENT_PEERS: usize = 256;

/// Time budget for the authentication handshake of a single connection.
///
/// A peer that connects but never authenticates is dropped after this
/// timeout, so a Slowloris-style client cannot hold a worker thread
/// indefinitely.
pub const AUTH_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);

/// Maximum total pre-authentication requests allowed on a single connection
/// before disconnecting the peer.
const MAX_PRE_AUTH_REQUESTS: u8 = 8;

/// Maximum failed/unauthorized pre-authentication requests allowed on a single
/// connection before disconnecting the peer.
const MAX_PRE_AUTH_FAILURES: u8 = 3;

/// Maximum time allowed for reading/writing a single authenticated IPC frame.
pub const IPC_FRAME_IO_TIMEOUT: Duration = Duration::from_secs(30);

/// Returns `true` if `key` is non-empty and not all zeros.
#[inline]
fn is_valid_auth_key(key: &[u8]) -> bool {
    !key.is_empty() && key.iter().any(|&b| b != 0)
}

/// Computes the authentication MAC over a transcript with a pre-shared key.
///
/// Keyed BLAKE2b (`Blake2bMac`) is used so the key is mixed into the block
/// function instead of being merely prefixed to the message.
fn auth_mac(key: &[u8], transcript: &[u8]) -> [u8; AUTH_MAC_LEN] {
    use blake2::digest::{FixedOutput, Update};
    let mut mac = blake2::Blake2bMac512::new_with_salt_and_personal(key, &[], AUTH_DOMAIN)
        .expect("the authentication key is shorter than the BLAKE2b block size");
    mac.update(transcript);
    let out = mac.finalize_fixed();
    let mut tag = [0u8; AUTH_MAC_LEN];
    tag.copy_from_slice(&out[..AUTH_MAC_LEN]);
    tag
}

/// Builds the handshake transcript for one direction of the exchange on the stack.
///
/// The direction byte keeps the two tags from being interchangeable.
#[inline]
fn auth_transcript(
    direction: u8,
    client_nonce: &[u8; AUTH_NONCE_LEN],
    server_nonce: &[u8; AUTH_NONCE_LEN],
    salt: &[u8; 16],
) -> [u8; 1 + AUTH_NONCE_LEN + AUTH_NONCE_LEN + 16] {
    let mut transcript = [0u8; 1 + AUTH_NONCE_LEN + AUTH_NONCE_LEN + 16];
    transcript[0] = direction;
    transcript[1..1 + AUTH_NONCE_LEN].copy_from_slice(client_nonce);
    transcript[1 + AUTH_NONCE_LEN..1 + 2 * AUTH_NONCE_LEN].copy_from_slice(server_nonce);
    transcript[1 + 2 * AUTH_NONCE_LEN..].copy_from_slice(salt);
    transcript
}

/// Constant-time equality check for authentication tags.
#[inline]
fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    crate::encryption::ct_eq_slice(a, b)
}

fn hash_keyslot_blob(blob: Option<&[u8]>) -> [u8; 32] {
    use blake2::digest::{FixedOutput, Update};
    const KEYSLOT_DIGEST_KEY: [u8; 32] = *b"oifs-ipc-keyslot-digest-v1-key!!";
    let mut mac =
        blake2::Blake2bMac512::new_with_salt_and_personal(&KEYSLOT_DIGEST_KEY, &[], AUTH_DOMAIN)
            .expect("32-byte key fits BLAKE2b block size");
    match blob {
        Some(b) => {
            mac.update(&[1u8]);
            mac.update(&(b.len() as u64).to_le_bytes());
            mac.update(b);
        }
        None => {
            mac.update(&[0u8]);
            mac.update(&0u64.to_le_bytes());
        }
    }
    let out = mac.finalize_fixed();
    let mut digest = [0u8; 32];
    digest.copy_from_slice(&out[..32]);
    digest
}

#[inline]
fn client_secret_transcript(
    client_nonce: &[u8; AUTH_NONCE_LEN],
    has_password: bool,
) -> [u8; 1 + AUTH_NONCE_LEN + 1] {
    let mut transcript = [0u8; 1 + AUTH_NONCE_LEN + 1];
    transcript[0] = 0;
    transcript[1..1 + AUTH_NONCE_LEN].copy_from_slice(client_nonce);
    transcript[1 + AUTH_NONCE_LEN] = u8::from(has_password);
    transcript
}

#[inline]
fn server_secret_transcript(
    client_nonce: &[u8; AUTH_NONCE_LEN],
    server_nonce: &[u8; AUTH_NONCE_LEN],
    salt: &[u8; 16],
    encrypted: bool,
    keyslot_digest: &[u8; 32],
) -> [u8; 1 + AUTH_NONCE_LEN + AUTH_NONCE_LEN + 16 + 1 + 32] {
    let mut transcript = [0u8; 1 + AUTH_NONCE_LEN + AUTH_NONCE_LEN + 16 + 1 + 32];
    transcript[0] = 1;
    let mut pos = 1;
    transcript[pos..pos + AUTH_NONCE_LEN].copy_from_slice(client_nonce);
    pos += AUTH_NONCE_LEN;
    transcript[pos..pos + AUTH_NONCE_LEN].copy_from_slice(server_nonce);
    pos += AUTH_NONCE_LEN;
    transcript[pos..pos + 16].copy_from_slice(salt);
    pos += 16;
    transcript[pos] = u8::from(encrypted);
    pos += 1;
    transcript[pos..].copy_from_slice(keyslot_digest);
    transcript
}

fn combine_auth_keys(
    auth_secret: &[u8; AUTH_SECRET_LEN],
    dek_auth_key: &[u8; 32],
) -> zeroize::Zeroizing<[u8; 32]> {
    const LABEL: &[u8; 25] = b"oifs-ipc-combined-auth-v1";
    let mut buf = [0u8; 25 + 32];
    buf[..25].copy_from_slice(LABEL);
    buf[25..].copy_from_slice(dek_auth_key);
    let mac = auth_mac(auth_secret, &buf);
    zeroize::Zeroize::zeroize(&mut buf);
    zeroize::Zeroizing::new(mac)
}

/// The credential a client presents during the authentication handshake.
#[derive(Clone)]
pub enum AuthCredential {
    /// The client knows both the filesystem password and the published session secret.
    Password {
        password: String,
        secret: [u8; AUTH_SECRET_LEN],
    },
    /// The client holds the session secret published by the master.
    Secret([u8; AUTH_SECRET_LEN]),
}

impl AuthCredential {
    /// Returns the published session secret bound to this credential.
    #[inline]
    pub fn session_secret(&self) -> &[u8; AUTH_SECRET_LEN] {
        match self {
            Self::Password { secret, .. } | Self::Secret(secret) => secret,
        }
    }
}

impl std::fmt::Debug for AuthCredential {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Password { .. } => f.write_str("AuthCredential::Password(<redacted>)"),
            Self::Secret(_) => f.write_str("AuthCredential::Secret(<redacted>)"),
        }
    }
}

impl Drop for AuthCredential {
    fn drop(&mut self) {
        match self {
            Self::Password { password, secret } => {
                zeroize::Zeroize::zeroize(password);
                zeroize::Zeroize::zeroize(secret);
            }
            Self::Secret(sec) => zeroize::Zeroize::zeroize(sec),
        }
    }
}

/// Request payloads sent from Client processes to the Master process
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum IpcRequest {
    Ping,
    /// First step of the authentication handshake.
    ///
    /// The client sends a random nonce, proves possession of the published
    /// session secret via `client_secret_mac`, and *never* sends a password.
    AuthChallenge {
        client_nonce: [u8; AUTH_NONCE_LEN],
        /// Whether the client holds the filesystem password.
        has_password: bool,
        /// Keyed MAC proving the client holds the published session secret before
        /// the master reveals encrypted status, salt, or `keyslot_blob`.
        client_secret_mac: [u8; AUTH_MAC_LEN],
    },
    /// The client's answer to the master's challenge.
    AuthResponse {
        client_mac: [u8; AUTH_MAC_LEN],
    },
    CreateFile {
        parent_inode_id: u64,
        name: String,
    },
    CreateDirectory {
        parent_inode_id: u64,
        name: String,
    },
    Lookup {
        parent_inode_id: u64,
        name: String,
    },
    ReadData {
        inode_id: u64,
    },
    ReadAt {
        inode_id: u64,
        file_offset: u64,
        len: usize,
    },
    WriteData {
        inode_id: u64,
        file_offset: u64,
        data: Vec<u8>,
        compression_mode: CompressionMode,
        filter_config: crate::filters::FilterConfig,
    },
    DeleteFile {
        parent_inode_id: u64,
        name: String,
    },
    ResolvePath {
        path: String,
    },
    ResolveParent {
        path: String,
    },
    ReadInode {
        inode_id: u64,
    },
    ListDir {
        dir_inode_id: u64,
    },
    GetSuperblock,
    Flush,
    AnalyzeFragmentation,
    Defragment {
        source_path: String,
        mode: DefragMode,
        output_path: Option<String>,
    },
    VerifyIntegrity,
    /// Upgrade a legacy (v1) image to the current inode format.
    Migrate,
    GetBlockCopy {
        block_id: u64,
    },
    Truncate {
        inode_id: u64,
        new_size: u64,
    },
    /// Query the Master's current durable `master_epoch` fencing token.
    GetMasterEpoch,
    /// Fenced mutation wrapper verifying `expected_epoch == master.verify_master_fencing()`.
    Fenced {
        expected_epoch: u64,
        inner: Box<IpcRequest>,
    },
}

impl IpcRequest {
    /// Returns the short operation name without formatting debug strings or allocating memory
    pub fn name(&self) -> &'static str {
        match self {
            IpcRequest::Ping => "Ping",
            IpcRequest::AuthChallenge { .. } => "AuthChallenge",
            IpcRequest::AuthResponse { .. } => "AuthResponse",
            IpcRequest::CreateFile { .. } => "CreateFile",
            IpcRequest::CreateDirectory { .. } => "CreateDirectory",
            IpcRequest::Lookup { .. } => "Lookup",
            IpcRequest::ReadData { .. } => "ReadData",
            IpcRequest::ReadAt { .. } => "ReadAt",
            IpcRequest::WriteData { .. } => "WriteData",
            IpcRequest::DeleteFile { .. } => "DeleteFile",
            IpcRequest::Truncate { .. } => "Truncate",
            IpcRequest::ResolvePath { .. } => "ResolvePath",
            IpcRequest::ResolveParent { .. } => "ResolveParent",
            IpcRequest::ReadInode { .. } => "ReadInode",
            IpcRequest::ListDir { .. } => "ListDir",
            IpcRequest::GetSuperblock => "GetSuperblock",
            IpcRequest::Flush => "Flush",
            IpcRequest::AnalyzeFragmentation => "AnalyzeFragmentation",
            IpcRequest::Defragment { .. } => "Defragment",
            IpcRequest::VerifyIntegrity => "VerifyIntegrity",
            IpcRequest::Migrate => "Migrate",
            IpcRequest::GetBlockCopy { .. } => "GetBlockCopy",
            IpcRequest::GetMasterEpoch => "GetMasterEpoch",
            IpcRequest::Fenced { inner, .. } => inner.name(),
        }
    }

    /// Returns `true` when this RPC mutates filesystem state and should carry a fencing token.
    #[inline]
    pub fn is_mutating(&self) -> bool {
        match self {
            IpcRequest::CreateFile { .. }
            | IpcRequest::CreateDirectory { .. }
            | IpcRequest::WriteData { .. }
            | IpcRequest::DeleteFile { .. }
            | IpcRequest::Truncate { .. }
            | IpcRequest::Defragment { .. }
            | IpcRequest::Migrate => true,
            IpcRequest::Fenced { inner, .. } => inner.is_mutating(),
            _ => false,
        }
    }
}

/// Data returned on successful IPC request execution
#[derive(Debug, Serialize, Deserialize)]
pub enum IpcResponseData {
    Pong,
    InodeId(u64),
    Data(Vec<u8>),
    Unit,
    ResolveParent {
        parent_id: u64,
        name: String,
    },
    Inode(Inode),
    DirectoryEntries(Vec<DirectoryEntry>),
    Superblock(SuperBlock),
    Fragmentation(FragmentationStats),
    Defrag(DefragStats),
    Fsck(FsckReport),
    Migration(MigrationStats),
    BlockCopy(Option<Vec<u8>>),
    /// The master's challenge: its nonce, the image's salt and whether the
    /// image is encrypted (which decides which credential the client must use).
    AuthChallenge {
        server_nonce: [u8; AUTH_NONCE_LEN],
        server_secret_mac: [u8; AUTH_MAC_LEN],
        salt: [u8; 16],
        encrypted: bool,
        keyslot_blob: Option<Vec<u8>>,
    },
    /// The master's proof that it holds the same key as the client.
    AuthVerify {
        server_mac: [u8; AUTH_MAC_LEN],
    },
    /// Active monotonic Block 0 `master_epoch` reported by the Master.
    MasterEpoch(u64),
}

/// Top-level response frame
#[derive(Debug, Serialize, Deserialize)]
pub enum IpcResponse {
    Success(IpcResponseData),
    Error(String),
}

/// Maximum size of a single IPC frame payload (bytes).
///
/// Frames larger than this are rejected before any allocation happens, so a
/// malicious or buggy peer cannot force the receiver to reserve arbitrary
/// amounts of memory by simply announcing a huge length.
pub const MAX_FRAME_BYTES: usize = 128 * 1024 * 1024;

/// Maximum plaintext/payload bytes allowed in a single `ReadData` or `ReadAt` IPC response,
/// leaving headroom below [`MAX_FRAME_BYTES`] for the bincode `IpcResponse` envelope.
pub const MAX_IPC_DATA_PAYLOAD: usize = MAX_FRAME_BYTES - 64;

/// Chunk size used to stream frame payloads off the wire.
const FRAME_READ_CHUNK: usize = 64 * 1024;

/// Returns `true` if an announced frame payload length is within the allowed limit.
///
/// This is the single source of truth for frame-length validation and is used
/// by both the read and the write path *before* any allocation happens.
#[inline]
pub const fn frame_len_is_valid(len: u32) -> bool {
    (len as usize) <= MAX_FRAME_BYTES
}

/// Bincode configuration used for every IPC frame.
///
/// It reproduces the legacy `bincode::serialize_into` / `bincode::deserialize`
/// wire format exactly (fixint encoding, trailing bytes allowed) but adds a
/// hard byte limit. Without the limit, a small frame can announce a `Vec` or
/// `String` length of `u64::MAX` and make the receiver allocate gigabytes
/// before reading a single payload byte.
fn frame_codec(limit: u64) -> impl bincode::Options {
    bincode::DefaultOptions::new()
        .with_fixint_encoding()
        .allow_trailing_bytes()
        .with_limit(limit)
}

/// Capacity above which a pooled frame buffer is shrunk back down.
///
/// Sized at 4 MiB so common 1 MiB–2 MiB read/write frames plus bincode headers
/// reuse their capacity across steady-state RPCs without per-call shrinking or
/// `realloc` thrashing, while still releasing multi-megabyte outlier buffers.
const FRAME_BUF_SHRINK_THRESHOLD: usize = 4 * 1024 * 1024;

thread_local! {
    /// Reusable scratch buffer for the *write* path. Kept separate from the
    /// read buffer so a thread that writes a response right after reading a
    /// request never needs two buffers at once.
    static FRAME_WRITE_BUF: RefCell<Vec<u8>> = const { RefCell::new(Vec::new()) };
    /// Reusable scratch buffer for the *read* path.
    static FRAME_READ_BUF: RefCell<Vec<u8>> = const { RefCell::new(Vec::new()) };
}

/// Releases the capacity of a pooled buffer that grew beyond the threshold.
fn shrink_frame_buf(buf: &mut Vec<u8>) {
    if buf.capacity() > FRAME_BUF_SHRINK_THRESHOLD {
        buf.shrink_to(FRAME_BUF_SHRINK_THRESHOLD);
    }
}

/// Serializes and writes a length-prefixed frame to a stream.
///
/// The serialization buffer is pooled per thread, so steady-state traffic
/// performs zero heap allocations for the frame itself.
pub fn write_framed<W: Write, T: Serialize>(writer: &mut W, val: &T) -> io::Result<()> {
    FRAME_WRITE_BUF.with(|cell| {
        let mut buf = cell.borrow_mut();
        buf.clear();
        buf.extend_from_slice(&[0u8; 4]);
        frame_codec(MAX_FRAME_BYTES as u64)
            .serialize_into(&mut *buf, val)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        let payload_len = buf.len() - 4;
        let len = u32::try_from(payload_len).map_err(|_| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                "Message frame exceeds size limit",
            )
        })?;
        if !frame_len_is_valid(len) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "Message frame exceeds size limit",
            ));
        }
        buf[..4].copy_from_slice(&len.to_le_bytes());
        writer.write_all(&buf)?;
        writer.flush()?;
        // A large frame must not pin its buffer for the lifetime of
        // the worker thread.
        shrink_frame_buf(&mut buf);
        Ok(())
    })
}

/// Maximum frame size accepted on unauthenticated IPC connections (`AuthChallenge` / `AuthResponse` / `Ping`).
pub const PRE_AUTH_MAX_FRAME_BYTES: usize = 4096;

/// Reads a length-prefixed frame up to `max_len` (clamped by [`MAX_FRAME_BYTES`]) and deserializes it.
///
/// The payload is streamed in bounded chunks into a pooled buffer: the length
/// prefix is validated *before* allocating, and the buffer capacity is reused
/// across frames instead of being reallocated per message.
pub fn read_framed_with_limit<R: Read, T: DeserializeOwned>(
    reader: &mut R,
    max_len: usize,
) -> io::Result<T> {
    let mut len_buf = [0u8; 4];
    reader.read_exact(&mut len_buf)?;
    let raw_len = u32::from_le_bytes(len_buf);
    let len = raw_len as usize;

    if !frame_len_is_valid(raw_len) || len > max_len {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "Message frame exceeds size limit",
        ));
    }

    FRAME_READ_BUF.with(|cell| {
        let mut buf = cell.borrow_mut();
        buf.clear();
        if len > 0 {
            // Stream directly into `FRAME_READ_BUF` in bounded 64 KiB chunks:
            // never allocate an unverified announced size up front, and avoid staging
            // through a separate chunk buffer.
            let mut offset = 0usize;
            while offset < len {
                let chunk = (len - offset).min(FRAME_READ_CHUNK);
                buf.resize(offset + chunk, 0);
                if let Err(e) = reader.read_exact(&mut buf[offset..offset + chunk]) {
                    buf.clear();
                    shrink_frame_buf(&mut buf);
                    return Err(e);
                }
                offset += chunk;
            }
        }
        // The limit is the size of the frame itself: a payload can never claim
        // more bytes than the frame carries, so a crafted length prefix cannot
        // trigger a huge allocation.
        let result = frame_codec(buf.len() as u64)
            .deserialize(buf.as_slice())
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e));
        // Release the capacity of a large frame again.
        shrink_frame_buf(&mut buf);
        result
    })
}

/// Reads a length-prefixed frame up to [`MAX_FRAME_BYTES`] and deserializes it.
pub fn read_framed<R: Read, T: DeserializeOwned>(reader: &mut R) -> io::Result<T> {
    read_framed_with_limit(reader, MAX_FRAME_BYTES)
}

/// The result of attempting to acquire master status or connect to an existing master
pub enum MasterOrClient {
    Master(IpcListener),
    Client {
        stream: IpcStream,
        target_path: PathBuf,
        /// The session secret published by the master (empty when the master
        /// could not be reached for it).
        auth_secret: Option<[u8; AUTH_SECRET_LEN]>,
    },
}

fn is_addr_in_use(err: &io::Error) -> bool {
    if err.kind() == io::ErrorKind::AddrInUse || err.kind() == io::ErrorKind::AlreadyExists {
        return true;
    }
    if let Some(code) = err.raw_os_error()
        && (code == libc::EADDRINUSE || code == libc::EEXIST)
    {
        return true;
    }
    false
}

/// Binds a Unix Domain Socket with owner-only permissions.
///
/// The socket is created inside a `0700` private directory and the socket
/// itself is restricted to `0600`, so only processes of the same user can
/// reach it.
fn bind_unix_listener(socket_path: &Path) -> io::Result<UnixListener> {
    validate_parent_private_dir(socket_path)?;
    let listener = UnixListener::bind(socket_path)?;
    restrict_permissions(socket_path, 0o600);
    Ok(listener)
}

/// Hex-encodes a session secret.
fn hex_encode(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        out.push_str(&format!("{byte:02x}"));
    }
    out
}

/// Decodes a hex-encoded session secret.
#[inline]
pub fn decode_auth_token(text: &str) -> Option<[u8; AUTH_SECRET_LEN]> {
    hex_decode(text)
}

fn hex_decode(text: &str) -> Option<[u8; AUTH_SECRET_LEN]> {
    if text.len() != AUTH_SECRET_LEN * 2 {
        return None;
    }
    let mut out = [0u8; AUTH_SECRET_LEN];
    for (i, chunk) in text.as_bytes().chunks(2).enumerate() {
        let hex = std::str::from_utf8(chunk).ok()?;
        out[i] = u8::from_str_radix(hex, 16).ok()?;
    }
    Some(out)
}

/// Generates a fresh random non-zero session secret.
fn generate_auth_secret() -> [u8; AUTH_SECRET_LEN] {
    let mut secret = [0u8; AUTH_SECRET_LEN];
    loop {
        fill_random_bytes(&mut secret);
        if is_valid_auth_key(&secret) {
            return secret;
        }
    }
}

/// Reads the session secret published by a local (UDS) master.
///
/// A master publishes the secret right after it binds its socket, so a client
/// that wins the race may see the socket before the secret exists. The read
/// therefore waits briefly for the file to appear.
fn read_token_file(token_path: &Path) -> Option<[u8; AUTH_SECRET_LEN]> {
    let deadline = std::time::Instant::now() + Duration::from_millis(500);
    loop {
        if let Some(secret) = read_token_file_once(token_path) {
            return Some(secret);
        }
        if std::time::Instant::now() >= deadline {
            return None;
        }
        thread::sleep(Duration::from_millis(5));
    }
}

/// Reads the session secret once, without waiting, refusing symlinks or
/// files owned by another user / overly permissive modes.
fn read_token_file_once(token_path: &Path) -> Option<[u8; AUTH_SECRET_LEN]> {
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt};

    validate_parent_private_dir(token_path).ok()?;
    let mut file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(token_path)
        .ok()?;
    let meta = file.metadata().ok()?;
    if !meta.file_type().is_file()
        || meta.uid() != current_euid()
        || (meta.mode() & 0o077) != 0
        || meta.len() != AUTH_SECRET_LEN as u64
    {
        return None;
    }
    let mut secret = [0u8; AUTH_SECRET_LEN];
    file.read_exact(&mut secret).ok()?;
    Some(secret)
}

/// Reads a Network-mode `.master` rendezvous file without following symlinks and
/// checks that it is a regular file owned by the current effective UID.
fn read_master_file_nofollow(master_path: &Path) -> io::Result<String> {
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt};

    let mut file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(master_path)?;
    let meta = file.metadata()?;
    if !meta.file_type().is_file() {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "Refusing non-regular master rendezvous file",
        ));
    }
    let euid = current_euid();
    if meta.uid() != euid {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!(
                "Master rendezvous file {:?} is owned by uid {} instead of {}",
                master_path,
                meta.uid(),
                euid
            ),
        ));
    }
    if (meta.mode() & 0o077) != 0 {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!(
                "Master rendezvous file {:?} has overly permissive mode {:04o} (expected 0600)",
                master_path,
                meta.mode() & 0o7777
            ),
        ));
    }
    if meta.len() > 64 * 1024 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "Master rendezvous file exceeds maximum size",
        ));
    }
    let mut content = String::new();
    file.read_to_string(&mut content)?;
    Ok(content)
}

/// Writes the session secret of a local (UDS) master with owner-only access.
///
/// Written to an unguessable `O_NOFOLLOW | O_EXCL` temporary file and
/// atomically renamed into place so a concurrent client can never observe a
/// truncated, symlink-redirected, or partially written token.
fn write_token_file(token_path: &Path, secret: &[u8; AUTH_SECRET_LEN]) -> io::Result<()> {
    use std::io::Write as _;
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt};

    validate_parent_private_dir(token_path)?;
    let parent = token_path
        .parent()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "Token path has no parent"))?;
    let base_name = token_path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "oifs.tok".to_string());

    let mut rng_bytes = [0u8; 8];
    let mut file_opt = None;
    let mut tmp_path = PathBuf::new();
    for _ in 0..8 {
        fill_random_bytes(&mut rng_bytes);
        let rand_hex = u64::from_le_bytes(rng_bytes);
        tmp_path = parent.join(format!("{base_name}.tmp.{rand_hex:016x}"));
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(&tmp_path)
        {
            Ok(f) => {
                file_opt = Some(f);
                break;
            }
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    }
    let mut file = file_opt.ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::AlreadyExists,
            "Failed to allocate unique temporary token file",
        )
    })?;

    let write_res = (|| -> io::Result<()> {
        let meta = file.metadata()?;
        if meta.uid() != current_euid() || (meta.mode() & 0o077) != 0 {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "Unexpected ownership or permissions on temporary token file",
            ));
        }
        file.write_all(secret)?;
        file.flush()?;
        drop(file);
        fs::rename(&tmp_path, token_path)?;
        restrict_permissions(token_path, 0o600);
        Ok(())
    })();

    if write_res.is_err() {
        let _ = fs::remove_file(&tmp_path);
    }
    write_res
}

fn unix_client_from_stream(
    stream: UnixStream,
    socket_path: PathBuf,
    token_path: &Path,
) -> io::Result<MasterOrClient> {
    verify_unix_peer_uid(&stream)?;
    Ok(MasterOrClient::Client {
        stream: IpcStream::Unix(stream),
        target_path: socket_path,
        auth_secret: read_token_file(token_path),
    })
}

fn try_connect_unix_client(
    socket_path: &Path,
    token_path: &Path,
    attempts: usize,
    delay: Duration,
) -> io::Result<Option<MasterOrClient>> {
    for attempt in 0..attempts {
        if let Ok(stream) = crate::retry_eintr(|| UnixStream::connect(socket_path)) {
            return Ok(Some(unix_client_from_stream(
                stream,
                socket_path.to_path_buf(),
                token_path,
            )?));
        }
        if attempt + 1 < attempts {
            thread::sleep(delay);
        }
    }
    Ok(None)
}

fn bind_unix_master(socket_path: PathBuf, token_path: PathBuf) -> io::Result<MasterOrClient> {
    let listener = bind_unix_listener(&socket_path)?;
    let auth_secret = generate_auth_secret();
    let wrapped = IpcListener::Unix {
        listener,
        socket_path,
        token_path: token_path.clone(),
        auth_secret,
        cleanup_on_drop: true,
    };
    write_token_file(&token_path, &auth_secret)?;
    Ok(MasterOrClient::Master(wrapped))
}

fn read_master_info(master_path: &Path) -> io::Result<MasterInfo> {
    let content = read_master_file_nofollow(master_path)?;
    serde_json::from_str::<MasterInfo>(&content)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))
}

fn tcp_client_from_info(master_path: PathBuf, info: &MasterInfo) -> io::Result<MasterOrClient> {
    let stream = connect_tcp_with_timeout(&info.addr, AUTH_HANDSHAKE_TIMEOUT)?;
    let _ = stream.set_nodelay(true);
    let ipc_stream = IpcStream::Tcp(stream);
    configure_client_stream_timeouts(&ipc_stream, IPC_FRAME_IO_TIMEOUT);
    Ok(MasterOrClient::Client {
        stream: ipc_stream,
        target_path: master_path,
        auth_secret: hex_decode(&info.auth_token),
    })
}

/// Attempts to bind as Master or connect as Client according to SessionMode
pub fn bind_or_connect<P: AsRef<Path>>(
    image_path: P,
    mode: &SessionMode,
) -> io::Result<MasterOrClient> {
    match mode {
        SessionMode::Standalone => Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "IPC is disabled in Standalone mode",
        )),
        SessionMode::Local => {
            let _ = try_get_private_runtime_dir()?;
            let socket_path = get_socket_path(&image_path);
            let token_path = get_token_path(&image_path);
            validate_parent_private_dir(&socket_path)?;

            if fs::symlink_metadata(&socket_path).is_ok() {
                if let Some(client) = try_connect_unix_client(
                    &socket_path,
                    &token_path,
                    10,
                    Duration::from_millis(15),
                )? {
                    return Ok(client);
                }
                safe_remove_owned_file(&socket_path);
                safe_remove_owned_file(&token_path);
            }

            match bind_unix_master(socket_path.clone(), token_path.clone()) {
                Ok(master) => Ok(master),
                Err(e) if is_addr_in_use(&e) => {
                    if let Some(client) = try_connect_unix_client(
                        &socket_path,
                        &token_path,
                        15,
                        Duration::from_millis(15),
                    )? {
                        return Ok(client);
                    }
                    // If connecting still fails because socket became stale/dead, remove and retry bind
                    safe_remove_owned_file(&socket_path);
                    safe_remove_owned_file(&token_path);
                    match bind_unix_master(socket_path.clone(), token_path.clone()) {
                        Ok(master) => Ok(master),
                        Err(_) => {
                            let stream = crate::retry_eintr(|| UnixStream::connect(&socket_path))?;
                            unix_client_from_stream(stream, socket_path, &token_path)
                        }
                    }
                }
                Err(e) => Err(e),
            }
        }
        SessionMode::Network { bind_addr } => {
            let master_path = get_master_info_path(image_path);

            // 1. Check if rendezvous master file exists
            if fs::symlink_metadata(&master_path).is_ok() {
                if let Ok(info) = read_master_info(&master_path)
                    && is_tcp_master_alive(&info.addr)
                    && let Ok(client) = tcp_client_from_info(master_path.clone(), &info)
                {
                    return Ok(client);
                }
                // Dead master! Clean up stale rendezvous file
                safe_remove_owned_file(&master_path);
            }

            // 2. Bind listener and stage MasterInfo in a private temp file first, then atomically
            //    publish via `hard_link` so concurrent proxies never observe an empty 0-byte `.master`.
            let bind_target = bind_addr.as_deref().unwrap_or("127.0.0.1:0");
            if !is_loopback_bind(bind_target) {
                // The transport is plain TCP. Warn loudly
                // instead of exposing the filesystem silently.
                eprintln!(
                    "⚠️  OIFS is binding the IPC master to {bind_target}, which is reachable \
                     from other machines. The transport is plain TCP without TLS: tunnel it \
                     over WireGuard/IPsec/SSH or keep the default loopback bind."
                );
            }
            let listener = TcpListener::bind(bind_target)?;
            let local_addr = listener.local_addr()?;
            let local_addr_str = local_addr.to_string();
            let auth_secret = generate_auth_secret();

            let info = MasterInfo {
                addr: local_addr_str.clone(),
                pid: std::process::id(),
                auth_token: hex_encode(&auth_secret),
                master_epoch: 0,
            };
            let json = serde_json::to_string(&info)
                .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))?;

            use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
            let mut rng_bytes = [0u8; 8];
            let mut tmp_path = PathBuf::new();
            let mut tmp_file_opt = None;
            for _ in 0..8 {
                fill_random_bytes(&mut rng_bytes);
                let rand_hex = u64::from_le_bytes(rng_bytes);
                tmp_path = master_path.with_extension(format!(
                    "master.tmp.{}.{rand_hex:016x}",
                    std::process::id(),
                ));
                match OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .mode(0o600)
                    .custom_flags(libc::O_NOFOLLOW)
                    .open(&tmp_path)
                {
                    Ok(f) => {
                        tmp_file_opt = Some(f);
                        break;
                    }
                    Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
                    Err(e) => return Err(e),
                }
            }
            let mut tmp_file = tmp_file_opt.ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::AlreadyExists,
                    "Failed to create unique master rendezvous temp file",
                )
            })?;
            if let Err(e) = (|| -> io::Result<()> {
                // Enforce 0600 via fchmod on the open descriptor to avoid path-based chmod TOCTOU.
                tmp_file.set_permissions(fs::Permissions::from_mode(0o600))?;
                tmp_file.write_all(json.as_bytes())?;
                tmp_file.flush()?;
                Ok(())
            })() {
                let _ = fs::remove_file(&tmp_path);
                return Err(e);
            }
            drop(tmp_file);

            let link_res = fs::hard_link(&tmp_path, &master_path);
            let _ = fs::remove_file(&tmp_path);
            match link_res {
                Ok(()) => {
                    restrict_permissions(&master_path, 0o600);
                    Ok(MasterOrClient::Master(IpcListener::Tcp {
                        listener,
                        local_addr: local_addr_str,
                        master_file_path: master_path,
                        auth_secret,
                        cleanup_on_drop: true,
                    }))
                }
                Err(e) if is_addr_in_use(&e) => {
                    drop(listener);
                    // Another process won the race. Retry reading info and connecting
                    for attempt in 0..10 {
                        if let Ok(info) = read_master_info(&master_path)
                            && let Ok(client) = tcp_client_from_info(master_path.clone(), &info)
                        {
                            return Ok(client);
                        }
                        if attempt < 9 {
                            thread::sleep(Duration::from_millis(20));
                        }
                    }
                    let info = read_master_info(&master_path)?;
                    tcp_client_from_info(master_path, &info)
                }
                Err(e) => Err(e),
            }
        }
    }
}

/// Background IPC Server running on the Master process
pub struct IpcServer {
    cleanup_path: PathBuf,
    /// Additional files removed on shutdown (the session secret of a local
    /// master).
    extra_cleanup_paths: Vec<PathBuf>,
    /// Expected `auth_secret` for verifying TCP `.master` ownership before cleanup.
    master_file_auth_secret: Option<[u8; AUTH_SECRET_LEN]>,
    shutdown_signal: Arc<AtomicBool>,
    peer_counter: Arc<AtomicUsize>,
    active_peers: Arc<AtomicUsize>,
    server_thread: Option<JoinHandle<()>>,
}

/// Maximum number of buffered `SessionEvent`s held by a Master session.
///
/// Bounds memory growth when a Direct session never calls `take_event_receiver()`.
pub const MAX_PENDING_SESSION_EVENTS: usize = 1024;

impl IpcListener {
    /// Atomically updates the TCP `.image.master` rendezvous file with this Master's
    /// promoted `master_epoch` after Block 0 promotion completes. No-op for `Unix`.
    pub fn publish_master_epoch(&self, master_epoch: u64) -> io::Result<()> {
        let IpcListener::Tcp {
            local_addr,
            master_file_path,
            auth_secret,
            ..
        } = self
        else {
            return Ok(());
        };
        let info = MasterInfo {
            addr: local_addr.clone(),
            pid: std::process::id(),
            auth_token: hex_encode(auth_secret),
            master_epoch,
        };
        let json = serde_json::to_string(&info)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))?;
        use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
        let mut rng_bytes = [0u8; 8];
        fill_random_bytes(&mut rng_bytes);
        let rand_hex = u64::from_le_bytes(rng_bytes);
        let tmp_path = master_file_path.with_extension(format!(
            "master.tmp.{}.{rand_hex:016x}",
            std::process::id(),
        ));
        let mut tmp_file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(&tmp_path)?;
        if let Err(e) = (|| -> io::Result<()> {
            tmp_file.set_permissions(fs::Permissions::from_mode(0o600))?;
            tmp_file.write_all(json.as_bytes())?;
            tmp_file.flush()?;
            Ok(())
        })() {
            let _ = fs::remove_file(&tmp_path);
            return Err(e);
        }
        drop(tmp_file);
        if let Err(e) = fs::rename(&tmp_path, master_file_path) {
            let _ = fs::remove_file(&tmp_path);
            return Err(e);
        }
        Ok(())
    }

    #[allow(clippy::type_complexity)]
    fn take_server_ownership(
        &mut self,
    ) -> (
        PathBuf,
        Vec<PathBuf>,
        [u8; AUTH_SECRET_LEN],
        Option<[u8; AUTH_SECRET_LEN]>,
    ) {
        match self {
            IpcListener::Unix {
                socket_path,
                token_path,
                auth_secret,
                cleanup_on_drop,
                ..
            } => {
                *cleanup_on_drop = false;
                (socket_path.clone(), vec![token_path.clone()], *auth_secret, None)
            }
            IpcListener::Tcp {
                master_file_path,
                auth_secret,
                cleanup_on_drop,
                ..
            } => {
                *cleanup_on_drop = false;
                (
                    master_file_path.clone(),
                    Vec::new(),
                    *auth_secret,
                    Some(*auth_secret),
                )
            }
        }
    }

    fn set_nonblocking(&self, nonblocking: bool) -> io::Result<()> {
        match self {
            IpcListener::Unix { listener, .. } => listener.set_nonblocking(nonblocking),
            IpcListener::Tcp { listener, .. } => listener.set_nonblocking(nonblocking),
        }
    }

    fn raw_fd(&self) -> RawFd {
        match self {
            IpcListener::Unix { listener, .. } => listener.as_raw_fd(),
            IpcListener::Tcp { listener, .. } => listener.as_raw_fd(),
        }
    }

    fn accept_verified(&self) -> io::Result<Option<IpcStream>> {
        match self {
            IpcListener::Unix { listener, .. } => {
                let (stream, _) = listener.accept()?;
                if verify_unix_peer_uid(&stream).is_err() {
                    let _ = stream.shutdown(std::net::Shutdown::Both);
                    return Ok(None);
                }
                Ok(Some(IpcStream::Unix(stream)))
            }
            IpcListener::Tcp { listener, .. } => {
                let (stream, _) = listener.accept()?;
                let _ = stream.set_nodelay(true);
                Ok(Some(IpcStream::Tcp(stream)))
            }
        }
    }
}

impl IpcServer {
    /// Starts the background IPC server supporting both Unix and TCP listeners
    pub fn start(
        mut listener: IpcListener,
        dm: Arc<DiskManager>,
        event_tx: Option<SyncSender<SessionEvent>>,
    ) -> Self {
        let shutdown_signal = Arc::new(AtomicBool::new(false));
        let peer_counter = Arc::new(AtomicUsize::new(0));
        let active_peers = Arc::new(AtomicUsize::new(0));

        let shutdown_clone = shutdown_signal.clone();
        let peer_counter_clone = peer_counter.clone();
        let active_peers_clone = active_peers.clone();

        // Ownership of cleanup transfers from `IpcListener::Drop` to `IpcServer::Drop`.
        let (cleanup_path, extra_cleanup_paths, auth_secret, master_file_auth_secret) =
            listener.take_server_ownership();

        let server_thread = thread::spawn(move || {
            let mut client_threads: Vec<JoinHandle<()>> = Vec::new();

            #[inline]
            fn wait_for_fd_readable(fd: RawFd, timeout_ms: i32) -> bool {
                let mut pfd = libc::pollfd {
                    fd,
                    events: libc::POLLIN,
                    revents: 0,
                };
                let ret = unsafe { libc::poll(&mut pfd, 1, timeout_ms) };
                ret > 0 && (pfd.revents & (libc::POLLIN | libc::POLLHUP | libc::POLLERR)) != 0
            }

            let _ = listener.set_nonblocking(true);
            let raw_fd = listener.raw_fd();
            while !shutdown_clone.load(Ordering::Acquire) {
                client_threads.retain(|h| !h.is_finished());
                if wait_for_fd_readable(raw_fd, 50) {
                    match listener.accept_verified() {
                        Ok(Some(stream)) => {
                            Self::spawn_client_worker(
                                stream,
                                &dm,
                                &event_tx,
                                &peer_counter_clone,
                                &active_peers_clone,
                                &shutdown_clone,
                                &mut client_threads,
                                auth_secret,
                            );
                        }
                        Ok(None) => continue,
                        Err(ref e)
                            if e.kind() == io::ErrorKind::WouldBlock
                                || e.kind() == io::ErrorKind::Interrupted => {}
                        Err(ref e) if Self::is_fatal_accept_error(e) => break,
                        Err(_) => {
                            // Transient errors such as ECONNABORTED / ECONNRESET / EMFILE must
                            // not permanently terminate the accept loop while Master holds F_WRLCK.
                            thread::sleep(Duration::from_millis(10));
                        }
                    }
                }
            }

            for handle in client_threads {
                let _ = handle.join();
            }
        });

        Self {
            cleanup_path,
            extra_cleanup_paths,
            master_file_auth_secret,
            shutdown_signal,
            peer_counter,
            active_peers,
            server_thread: Some(server_thread),
        }
    }

    #[inline]
    fn is_fatal_accept_error(e: &io::Error) -> bool {
        matches!(
            e.raw_os_error(),
            Some(libc::EBADF) | Some(libc::EINVAL) | Some(libc::ENOTSOCK)
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn spawn_client_worker(
        mut stream: IpcStream,
        dm: &Arc<DiskManager>,
        event_tx: &Option<SyncSender<SessionEvent>>,
        peer_counter: &Arc<AtomicUsize>,
        active_peers: &Arc<AtomicUsize>,
        shutdown_signal: &Arc<AtomicBool>,
        client_threads: &mut Vec<JoinHandle<()>>,
        auth_secret: [u8; AUTH_SECRET_LEN],
    ) {
        struct PeerSlotGuard {
            active_peers: Arc<AtomicUsize>,
            event_tx: Option<SyncSender<SessionEvent>>,
            peer_id: usize,
            notified_connect: bool,
        }

        impl Drop for PeerSlotGuard {
            fn drop(&mut self) {
                self.active_peers.fetch_sub(1, Ordering::AcqRel);
                if self.notified_connect
                    && let Some(tx) = &self.event_tx
                {
                    let _ = tx.try_send(SessionEvent::PeerDisconnected {
                        peer_id: self.peer_id,
                    });
                }
            }
        }

        // Atomically reserve a concurrent peer slot up to MAX_CONCURRENT_PEERS.
        let mut reserved = false;
        let mut cur = active_peers.load(Ordering::Acquire);
        while cur < MAX_CONCURRENT_PEERS {
            match active_peers.compare_exchange_weak(
                cur,
                cur + 1,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => {
                    reserved = true;
                    break;
                }
                Err(actual) => cur = actual,
            }
        }
        if !reserved {
            let _ = stream.shutdown(std::net::Shutdown::Both);
            return;
        }

        let peer_id = peer_counter.fetch_add(1, Ordering::SeqCst) + 1;
        let active_peers_worker = active_peers.clone();
        let dm_worker = dm.clone();
        let tx_worker = event_tx.clone();
        let shutdown_worker = shutdown_signal.clone();

        match thread::Builder::new()
            .name("oifs-ipc-peer".into())
            .spawn(move || {
                if let Some(tx) = &tx_worker {
                    let _ = tx.try_send(SessionEvent::PeerConnected { peer_id });
                }
                let _guard = PeerSlotGuard {
                    active_peers: active_peers_worker,
                    event_tx: tx_worker.clone(),
                    peer_id,
                    notified_connect: true,
                };

                let _ = stream.set_nonblocking(true);

                let is_encrypted = dm_worker.is_encrypted();
                let salt = dm_worker.encryption_salt();
                if !is_valid_auth_key(&auth_secret) {
                    return;
                }
                // Master requires the published session secret for ALL mounts, and for
                // encrypted mounts binds it with the DEK's IPC auth key so unauthenticated
                // peers cannot harvest `keyslot_blob` or bypass rendezvous permissions.
                let master_key: zeroize::Zeroizing<Vec<u8>> = if is_encrypted {
                    match dm_worker.auth_key() {
                        Some(dek_key) if is_valid_auth_key(&dek_key[..]) => {
                            zeroize::Zeroizing::new(combine_auth_keys(&auth_secret, &dek_key).to_vec())
                        }
                        _ => zeroize::Zeroizing::new(Vec::new()),
                    }
                } else {
                    zeroize::Zeroizing::new(auth_secret.to_vec())
                };
                if !is_valid_auth_key(&master_key) {
                    return;
                }

                let mut authenticated = false;
                let mut challenge: Option<([u8; AUTH_NONCE_LEN], [u8; AUTH_NONCE_LEN])> = None;
                let mut pre_auth_requests: u8 = 0;
                let mut pre_auth_failures: u8 = 0;
                let handshake_start = std::time::Instant::now();
                let raw_fd = stream.as_raw_fd();

                loop {
                    if shutdown_worker.load(Ordering::Acquire) {
                        break;
                    }
                    if !authenticated && handshake_start.elapsed() >= AUTH_HANDSHAKE_TIMEOUT {
                        break;
                    }

                    // Poll between requests so `IpcServer::drop` can cleanly close
                    // idle peer connections without ever aborting an in-flight RPC.
                    let mut pfd = libc::pollfd {
                        fd: raw_fd,
                        events: libc::POLLIN,
                        revents: 0,
                    };
                    let poll_ret = unsafe { libc::poll(&mut pfd, 1, 50) };
                    if poll_ret == 0 {
                        if shutdown_worker.load(Ordering::Acquire) {
                            break;
                        }
                        if !authenticated && handshake_start.elapsed() >= AUTH_HANDSHAKE_TIMEOUT {
                            break;
                        }
                        continue;
                    }
                    if poll_ret < 0 {
                        if io::Error::last_os_error().kind() == io::ErrorKind::Interrupted {
                            continue;
                        }
                        break;
                    }

                    let (frame_limit, frame_deadline) = if authenticated {
                        (
                            MAX_FRAME_BYTES,
                            std::time::Instant::now() + IPC_FRAME_IO_TIMEOUT,
                        )
                    } else {
                        (
                            PRE_AUTH_MAX_FRAME_BYTES,
                            handshake_start + AUTH_HANDSHAKE_TIMEOUT,
                        )
                    };
                    let req = {
                        let mut io_stream = crate::sync::ShutdownAwareStream::with_deadline(
                            &mut stream,
                            &shutdown_worker,
                            frame_deadline,
                        );
                        let Ok(req) =
                            read_framed_with_limit::<_, IpcRequest>(&mut io_stream, frame_limit)
                        else {
                            break;
                        };
                        req
                    };
                    // The name is only materialized when there is an
                    // event listener; `req.name()` is a `&'static str`.
                    let short_name = req.name();
                    let was_authenticated = authenticated;
                    if !was_authenticated {
                        pre_auth_requests = pre_auth_requests.saturating_add(1);
                    }

                    let resp = match req {
                        IpcRequest::Ping => IpcResponse::Success(IpcResponseData::Pong),
                        IpcRequest::AuthChallenge { .. } | IpcRequest::AuthResponse { .. }
                            if authenticated =>
                        {
                            IpcResponse::Error("Already authenticated".to_string())
                        }
                        IpcRequest::AuthChallenge {
                            client_nonce,
                            has_password,
                            client_secret_mac,
                        } => {
                            let expected_csm = auth_mac(
                                &auth_secret,
                                &client_secret_transcript(&client_nonce, has_password),
                            );
                            if !ct_eq(&client_secret_mac, &expected_csm) {
                                IpcResponse::Error(
                                    "Authentication failed: invalid session secret".to_string(),
                                )
                            } else if is_encrypted && !has_password {
                                IpcResponse::Error(ERR_PASSWORD_REQUIRED.to_string())
                            } else {
                                let mut server_nonce = [0u8; AUTH_NONCE_LEN];
                                fill_random_bytes(&mut server_nonce);
                                let keyslot_blob = if is_encrypted {
                                    dm_worker.keyslot_blob()
                                } else {
                                    None
                                };
                                let keyslot_digest = hash_keyslot_blob(keyslot_blob.as_deref());
                                let server_secret_mac = auth_mac(
                                    &auth_secret,
                                    &server_secret_transcript(
                                        &client_nonce,
                                        &server_nonce,
                                        &salt,
                                        is_encrypted,
                                        &keyslot_digest,
                                    ),
                                );
                                challenge = Some((client_nonce, server_nonce));
                                IpcResponse::Success(IpcResponseData::AuthChallenge {
                                    server_nonce,
                                    server_secret_mac,
                                    salt,
                                    encrypted: is_encrypted,
                                    keyslot_blob,
                                })
                            }
                        }
                        IpcRequest::AuthResponse { client_mac } => {
                            match challenge.take() {
                                Some((client_nonce, server_nonce)) => {
                                    let expected = auth_mac(
                                        &master_key,
                                        &auth_transcript(0, &client_nonce, &server_nonce, &salt),
                                    );
                                    if ct_eq(&client_mac, &expected) {
                                        authenticated = true;
                                        // The master proves that it holds the same
                                        // key, so a client that was redirected to a
                                        // fake master detects the redirection.
                                        let server_mac = auth_mac(
                                            &master_key,
                                            &auth_transcript(
                                                1,
                                                &client_nonce,
                                                &server_nonce,
                                                &salt,
                                            ),
                                        );
                                        IpcResponse::Success(IpcResponseData::AuthVerify {
                                            server_mac,
                                        })
                                    } else if is_encrypted {
                                        IpcResponse::Error(
                                            "Decryption failed: invalid password or credentials"
                                                .to_string(),
                                        )
                                    } else {
                                        IpcResponse::Error(
                                            "Authentication failed: invalid credentials"
                                                .to_string(),
                                        )
                                    }
                                }
                                None => IpcResponse::Error(
                                    "Unexpected authentication response".to_string(),
                                ),
                            }
                        }
                        _ if !authenticated => IpcResponse::Error(
                            "Password required to access encrypted filesystem".to_string(),
                        ),
                        _ => {
                            let resp_data = Self::handle_request(&dm_worker, req);
                            match resp_data {
                                Ok(data) => IpcResponse::Success(data),
                                Err(e) => IpcResponse::Error(e.to_string()),
                            }
                        }
                    };

                    if !was_authenticated && matches!(resp, IpcResponse::Error(_)) {
                        pre_auth_failures = pre_auth_failures.saturating_add(1);
                    }

                    {
                        let write_deadline = if was_authenticated {
                            std::time::Instant::now() + IPC_FRAME_IO_TIMEOUT
                        } else {
                            handshake_start + AUTH_HANDSHAKE_TIMEOUT
                        };
                        let mut wr_stream = crate::sync::ShutdownAwareStream::with_deadline(
                            &mut stream,
                            &shutdown_worker,
                            write_deadline,
                        );
                        if write_framed(&mut wr_stream, &resp).is_err() {
                            break;
                        }
                    }

                    if let Some(tx) = &tx_worker {
                        let _ = tx.try_send(SessionEvent::RequestHandled {
                            peer_id,
                            req_type: short_name.to_string(),
                        });
                    }

                    if !authenticated
                        && (pre_auth_requests >= MAX_PRE_AUTH_REQUESTS
                            || pre_auth_failures >= MAX_PRE_AUTH_FAILURES)
                    {
                        break;
                    }
                }
            }) {
            Ok(handle) => client_threads.push(handle),
            Err(_) => {
                active_peers.fetch_sub(1, Ordering::AcqRel);
            }
        }
    }

    /// Returns the number of currently active connected peer processes
    pub fn active_peers_count(&self) -> usize {
        self.active_peers.load(Ordering::SeqCst)
    }

    /// Returns the total number of peer connections accepted
    pub fn total_peers_served(&self) -> usize {
        self.peer_counter.load(Ordering::SeqCst)
    }

    /// Dispatches an incoming request against the local DiskManager
    pub(crate) fn handle_request(
        dm: &DiskManager,
        req: IpcRequest,
    ) -> Result<IpcResponseData, DiskManagerError> {
        match req {
            IpcRequest::Ping => Ok(IpcResponseData::Pong),
            IpcRequest::AuthChallenge { .. } | IpcRequest::AuthResponse { .. } => {
                // The handshake is handled by the connection worker, which owns
                // the per-connection authentication state.
                Err(DiskManagerError::Io(std::io::Error::other(
                    "Unexpected authentication request",
                )))
            }
            IpcRequest::CreateFile {
                parent_inode_id,
                name,
            } => dm
                .create_file(parent_inode_id, &name)
                .map(IpcResponseData::InodeId),
            IpcRequest::CreateDirectory {
                parent_inode_id,
                name,
            } => dm
                .create_directory(parent_inode_id, &name)
                .map(IpcResponseData::InodeId),
            IpcRequest::Lookup {
                parent_inode_id,
                name,
            } => dm
                .lookup(parent_inode_id, &name)
                .map(IpcResponseData::InodeId),
            IpcRequest::ReadData { inode_id } => {
                let inode = dm.read_inode(inode_id)?;
                if inode.mode != crate::inode::FileType::File {
                    return Err(DiskManagerError::Io(std::io::Error::other(
                        "Cannot read non-file inode",
                    )));
                }
                let logical_size = inode.logical_size();
                if logical_size > MAX_IPC_DATA_PAYLOAD as u64 {
                    return Err(DiskManagerError::Io(std::io::Error::new(
                        std::io::ErrorKind::InvalidInput,
                        format!(
                            "File size ({logical_size} bytes) exceeds IPC frame limit ({MAX_IPC_DATA_PAYLOAD} bytes); use chunked ReadAt"
                        ),
                    )));
                }
                dm.read_data(inode_id).map(IpcResponseData::Data)
            }
            IpcRequest::ReadAt {
                inode_id,
                file_offset,
                len,
            } => dm
                // Single shared-lock acquisition and single inode lookup via
                // `read_at_vec` (which clamps allocation to `inode.logical_size() - file_offset`).
                .read_at_vec(inode_id, file_offset, len.min(MAX_IPC_DATA_PAYLOAD))
                .map(IpcResponseData::Data),
            IpcRequest::WriteData {
                inode_id,
                file_offset,
                data,
                compression_mode,
                filter_config,
            } => dm
                .write_data_with_filters(
                    inode_id,
                    file_offset,
                    &data,
                    compression_mode,
                    filter_config,
                )
                .map(|()| IpcResponseData::Unit),
            IpcRequest::DeleteFile {
                parent_inode_id,
                name,
            } => dm
                .delete_file(parent_inode_id, &name)
                .map(|()| IpcResponseData::Unit),
            IpcRequest::Truncate { inode_id, new_size } => {
                dm.truncate(inode_id, new_size).map(|()| IpcResponseData::Unit)
            }
            IpcRequest::ResolvePath { path } => {
                dm.resolve_path(&path).map(IpcResponseData::InodeId)
            }
            IpcRequest::ResolveParent { path } => dm
                .resolve_parent(&path)
                .map(|(parent_id, name)| IpcResponseData::ResolveParent { parent_id, name }),
            IpcRequest::ReadInode { inode_id } => {
                dm.read_inode(inode_id).map(IpcResponseData::Inode)
            }
            IpcRequest::ListDir { dir_inode_id } => dm
                .list_dir(dir_inode_id)
                .map(IpcResponseData::DirectoryEntries),
            IpcRequest::GetSuperblock => Ok(IpcResponseData::Superblock(dm.superblock())),
            IpcRequest::Flush => dm.flush().map(|()| IpcResponseData::Unit),
            IpcRequest::AnalyzeFragmentation => dm
                .analyze_fragmentation()
                .map(IpcResponseData::Fragmentation),
            IpcRequest::Defragment {
                source_path,
                mode,
                output_path,
            } => {
                if output_path.is_some() {
                    return Err(DiskManagerError::Io(std::io::Error::new(
                        std::io::ErrorKind::InvalidInput,
                        "Remote IPC defragment does not accept caller-supplied output_path",
                    )));
                }
                dm.defragment(&source_path, mode, None)
                    .map(IpcResponseData::Defrag)
            }
            IpcRequest::VerifyIntegrity => dm.verify_integrity().map(IpcResponseData::Fsck),
            IpcRequest::Migrate => dm.migrate().map(IpcResponseData::Migration),
            IpcRequest::GetBlockCopy { block_id } => {
                Ok(IpcResponseData::BlockCopy(dm.get_block_copy(block_id)))
            }
            IpcRequest::GetMasterEpoch => {
                Ok(IpcResponseData::MasterEpoch(dm.master_epoch()))
            }
            IpcRequest::Fenced {
                expected_epoch,
                inner,
            } => {
                if matches!(
                    &*inner,
                    IpcRequest::Fenced { .. }
                        | IpcRequest::Ping
                        | IpcRequest::AuthChallenge { .. }
                        | IpcRequest::AuthResponse { .. }
                ) {
                    return Err(DiskManagerError::Io(std::io::Error::new(
                        std::io::ErrorKind::InvalidInput,
                        "Invalid nested fenced IPC request",
                    )));
                }
                let live_epoch = dm.verify_master_fencing()?;
                if expected_epoch != live_epoch {
                    return Err(DiskManagerError::StaleMasterEpoch {
                        expected: expected_epoch,
                        found: live_epoch,
                    });
                }
                Self::handle_request(dm, *inner)
            }
        }
    }
}

impl Drop for IpcServer {
    fn drop(&mut self) {
        // Signal worker and accept threads to shut down immediately so idle peer
        // poll loops exit within a single 50ms tick instead of stalling for 1.5s.
        self.shutdown_signal.store(true, Ordering::SeqCst);
        if let Some(thread) = self.server_thread.take() {
            let _ = thread.join();
        }
        if let Some(ref secret) = self.master_file_auth_secret {
            safe_remove_master_file_if_owned(&self.cleanup_path, secret);
        } else {
            let _ = fs::remove_file(&self.cleanup_path);
        }
        for path in &self.extra_cleanup_paths {
            let _ = fs::remove_file(path);
        }
    }
}

/// Maximum number of concurrent authenticated streams pooled by a single [`IpcClient`].
///
/// Additional streams are opened lazily only when multiple caller threads contend
/// simultaneously; single-threaded clients maintain a single socket.
pub const MAX_CLIENT_POOL_STREAMS: usize = 8;

#[derive(Clone, Copy)]
enum ClientTransport {
    Unix,
    Tcp {
        peer_addr: Option<std::net::SocketAddr>,
    },
}

#[derive(Clone)]
struct ClientAuthCache {
    /// Cached 32-byte key (combined session secret + DEK IPC auth key, or session secret),
    /// wiped automatically on drop so secondary pooled connections authenticate via fast
    /// keyed BLAKE2b without repeating Argon2id KDF.
    key: zeroize::Zeroizing<[u8; 32]>,
    auth_secret: zeroize::Zeroizing<[u8; AUTH_SECRET_LEN]>,
    salt: [u8; 16],
    has_password: bool,
    expected_encrypted: bool,
}

struct ClientPoolState {
    idle: Vec<IpcStream>,
    total_streams: usize,
    auth: Option<ClientAuthCache>,
}

/// RAII checkout guard for one pooled [`IpcStream`].
///
/// Protocol-synchronization invariant: while an RPC is in flight, the stream lives
/// exclusively inside this guard (outside `ClientPoolState::idle`). If `write_framed`,
/// `read_framed`, or an unwinding panic aborts mid-exchange, `return_to_pool` is
/// never called and `Drop` closes the desynchronized socket and decrements
/// `total_streams`. Only a clean request+response frame pair returns the socket to `idle`.
struct CheckedOutStream<'a> {
    client: &'a IpcClient,
    stream: Option<IpcStream>,
}

impl<'a> CheckedOutStream<'a> {
    #[inline]
    fn stream_mut(&mut self) -> &mut IpcStream {
        self.stream.as_mut().expect("checked-out stream present")
    }

    #[inline]
    fn return_to_pool(mut self) {
        if let Some(stream) = self.stream.take() {
            let mut guard = crate::lock_unpoisoned(&self.client.pool);
            guard.idle.push(stream);
            self.client.pool_cv.notify_one();
        }
    }
}

impl Drop for CheckedOutStream<'_> {
    fn drop(&mut self) {
        if let Some(stream) = self.stream.take() {
            drop(stream);
            self.client.release_stream_slot();
        }
    }
}

struct PendingStreamSlot<'a> {
    client: &'a IpcClient,
    active: bool,
}

impl<'a> PendingStreamSlot<'a> {
    #[inline]
    fn disarm(mut self) {
        self.active = false;
    }
}

impl Drop for PendingStreamSlot<'_> {
    fn drop(&mut self) {
        if self.active {
            self.client.release_stream_slot();
        }
    }
}

struct AuthHandshakeResult {
    key: zeroize::Zeroizing<[u8; 32]>,
    salt: [u8; 16],
    encrypted: bool,
}

struct AuthHandshakeError {
    err: io::Error,
    stream_synchronized: bool,
}

/// Client IPC proxy for communicating with the Master process (with bounded
/// concurrent connection pooling).
pub struct IpcClient {
    pool: Mutex<ClientPoolState>,
    pool_cv: Condvar,
    transport: ClientTransport,
    target_path: PathBuf,
    master_epoch: std::sync::atomic::AtomicU64,
}

impl IpcClient {
    /// Creates a new IpcClient seeded with an initial connected [`IpcStream`].
    pub fn new(stream: IpcStream, target_path: PathBuf) -> Self {
        Self::new_with_epoch(stream, target_path, 0)
    }

    /// Creates a new IpcClient seeded with an initial connected [`IpcStream`] and `master_epoch`.
    pub fn new_with_epoch(stream: IpcStream, target_path: PathBuf, master_epoch: u64) -> Self {
        configure_client_stream_timeouts(&stream, IPC_FRAME_IO_TIMEOUT);
        let transport = match &stream {
            IpcStream::Unix(_) => ClientTransport::Unix,
            IpcStream::Tcp(tcp) => ClientTransport::Tcp {
                peer_addr: tcp.peer_addr().ok(),
            },
        };
        let mut idle = Vec::with_capacity(MAX_CLIENT_POOL_STREAMS);
        idle.push(stream);
        Self {
            pool: Mutex::new(ClientPoolState {
                idle,
                total_streams: 1,
                auth: None,
            }),
            pool_cv: Condvar::new(),
            transport,
            target_path,
            master_epoch: std::sync::atomic::AtomicU64::new(master_epoch),
        }
    }

    /// Returns the cached `master_epoch` observed from the Master.
    #[inline]
    pub fn master_epoch(&self) -> u64 {
        self.master_epoch.load(Ordering::Acquire)
    }

    /// Queries the authenticated Master for its live `master_epoch` and updates the cached token.
    pub fn refresh_master_epoch(&self) -> Result<u64, io::Error> {
        match self.send(&IpcRequest::GetMasterEpoch)? {
            IpcResponseData::MasterEpoch(epoch) => {
                self.master_epoch.store(epoch, Ordering::Release);
                Ok(epoch)
            }
            other => Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("Unexpected response to GetMasterEpoch: {other:?}"),
            )),
        }
    }

    fn rpc_on_stream(stream: &mut IpcStream, req: &IpcRequest) -> Result<IpcResponse, io::Error> {
        Self::rpc_on_stream_with_limit(stream, req, MAX_FRAME_BYTES)
    }

    fn rpc_on_stream_with_limit(
        stream: &mut IpcStream,
        req: &IpcRequest,
        max_resp_bytes: usize,
    ) -> Result<IpcResponse, io::Error> {
        write_framed(stream, req)?;
        read_framed_with_limit(stream, max_resp_bytes)
    }

    fn decode_response(resp: IpcResponse) -> Result<IpcResponseData, io::Error> {
        match resp {
            IpcResponse::Success(data) => Ok(data),
            IpcResponse::Error(err_msg) => Err(io::Error::other(err_msg)),
        }
    }

    fn release_stream_slot(&self) {
        let mut guard = crate::lock_unpoisoned(&self.pool);
        guard.total_streams = guard.total_streams.saturating_sub(1);
        if guard.total_streams == 0 {
            self.pool_cv.notify_all();
        } else {
            self.pool_cv.notify_one();
        }
    }

    fn run_auth_handshake(
        stream: &mut IpcStream,
        has_password: bool,
        auth_secret: &[u8; AUTH_SECRET_LEN],
        resolve_key: impl FnOnce(
            [u8; 16],
            bool,
            Option<&[u8]>,
        ) -> Result<zeroize::Zeroizing<[u8; 32]>, AuthHandshakeError>,
    ) -> Result<AuthHandshakeResult, AuthHandshakeError> {
        let mut client_nonce = [0u8; AUTH_NONCE_LEN];
        fill_random_bytes(&mut client_nonce);
        let client_secret_mac = auth_mac(
            auth_secret,
            &client_secret_transcript(&client_nonce, has_password),
        );

        let challenge_resp = Self::rpc_on_stream_with_limit(
            stream,
            &IpcRequest::AuthChallenge {
                client_nonce,
                has_password,
                client_secret_mac,
            },
            CLIENT_AUTH_MAX_FRAME_BYTES,
        )
        .map_err(|err| AuthHandshakeError {
            err,
            stream_synchronized: false,
        })?;
        let challenge = Self::decode_response(challenge_resp).map_err(|err| AuthHandshakeError {
            err,
            stream_synchronized: true,
        })?;
        let (server_nonce, server_secret_mac, salt, encrypted, keyslot_blob) = match challenge {
            IpcResponseData::AuthChallenge {
                server_nonce,
                server_secret_mac,
                salt,
                encrypted,
                keyslot_blob,
            } => (
                server_nonce,
                server_secret_mac,
                salt,
                encrypted,
                keyslot_blob,
            ),
            _ => {
                return Err(AuthHandshakeError {
                    err: io::Error::other("Unexpected authentication response"),
                    stream_synchronized: true,
                });
            }
        };

        // Verify the master holds `auth_secret` BEFORE running any KDF or sending password-bound MACs.
        let keyslot_digest = hash_keyslot_blob(keyslot_blob.as_deref());
        let expected_ssm = auth_mac(
            auth_secret,
            &server_secret_transcript(
                &client_nonce,
                &server_nonce,
                &salt,
                encrypted,
                &keyslot_digest,
            ),
        );
        if !ct_eq(&server_secret_mac, &expected_ssm) {
            return Err(AuthHandshakeError {
                err: io::Error::other(ERR_AUTH_FAILED),
                stream_synchronized: false,
            });
        }

        let key = resolve_key(salt, encrypted, keyslot_blob.as_deref())?;
        let client_mac = auth_mac(
            &key[..],
            &auth_transcript(0, &client_nonce, &server_nonce, &salt),
        );
        let verify_resp = Self::rpc_on_stream_with_limit(
            stream,
            &IpcRequest::AuthResponse { client_mac },
            CLIENT_AUTH_MAX_FRAME_BYTES,
        )
        .map_err(|err| AuthHandshakeError {
            err,
            stream_synchronized: false,
        })?;
        let verified = Self::decode_response(verify_resp).map_err(|err| AuthHandshakeError {
            err,
            stream_synchronized: true,
        })?;
        match verified {
            IpcResponseData::AuthVerify { server_mac } => {
                let expected = auth_mac(
                    &key[..],
                    &auth_transcript(1, &client_nonce, &server_nonce, &salt),
                );
                if ct_eq(&server_mac, &expected) {
                    Ok(AuthHandshakeResult {
                        key,
                        salt,
                        encrypted,
                    })
                } else {
                    Err(AuthHandshakeError {
                        err: io::Error::other(ERR_AUTH_FAILED),
                        stream_synchronized: false,
                    })
                }
            }
            _ => Err(AuthHandshakeError {
                err: io::Error::other("Unexpected authentication response"),
                stream_synchronized: false,
            }),
        }
    }

    fn open_secondary_stream(&self) -> Result<IpcStream, io::Error> {
        let connect_res = match self.transport {
            ClientTransport::Unix => {
                validate_parent_private_dir(&self.target_path)?;
                let s = crate::retry_eintr(|| UnixStream::connect(&self.target_path))?;
                verify_unix_peer_uid(&s)?;
                Ok(IpcStream::Unix(s))
            }
            ClientTransport::Tcp { peer_addr } => {
                let tcp_res = if let Some(addr) = peer_addr {
                    crate::retry_eintr(|| TcpStream::connect_timeout(&addr, AUTH_HANDSHAKE_TIMEOUT))
                } else {
                    let info = read_master_info(&self.target_path)?;
                    connect_tcp_with_timeout(&info.addr, AUTH_HANDSHAKE_TIMEOUT)
                };
                tcp_res.map(|s| {
                    let _ = s.set_nodelay(true);
                    IpcStream::Tcp(s)
                })
            }
        };
        connect_res
            .inspect(|stream| {
                configure_client_stream_timeouts(stream, IPC_FRAME_IO_TIMEOUT);
            })
            .map_err(|e| {
                if e.kind() == io::ErrorKind::NotFound || e.kind() == io::ErrorKind::ConnectionRefused
                {
                    io::Error::new(io::ErrorKind::NotConnected, e)
                } else {
                    e
                }
            })
    }

    fn open_and_auth_secondary(&self, auth: &ClientAuthCache) -> Result<IpcStream, io::Error> {
        let mut stream = self.open_secondary_stream()?;
        configure_client_stream_timeouts(&stream, AUTH_HANDSHAKE_TIMEOUT);
        let auth_res = Self::run_auth_handshake(
            &mut stream,
            auth.has_password,
            &auth.auth_secret,
            |salt, encrypted, _blob| {
                if encrypted != auth.expected_encrypted || (encrypted && salt != auth.salt) {
                    return Err(AuthHandshakeError {
                        err: io::Error::new(
                            io::ErrorKind::ConnectionAborted,
                            "Master authentication parameters changed",
                        ),
                        stream_synchronized: false,
                    });
                }
                Ok(auth.key.clone())
            },
        );
        configure_client_stream_timeouts(&stream, IPC_FRAME_IO_TIMEOUT);
        auth_res.map_err(|e| e.err)?;
        Ok(stream)
    }

    fn checkout_stream(&self) -> Result<CheckedOutStream<'_>, io::Error> {
        let mut guard = crate::lock_unpoisoned(&self.pool);
        loop {
            if let Some(stream) = guard.idle.pop() {
                return Ok(CheckedOutStream {
                    client: self,
                    stream: Some(stream),
                });
            }

            if let Some(auth) = guard.auth.clone()
                && guard.total_streams < MAX_CLIENT_POOL_STREAMS
            {
                guard.total_streams += 1;
                drop(guard);
                let slot = PendingStreamSlot {
                    client: self,
                    active: true,
                };
                match self.open_and_auth_secondary(&auth) {
                    Ok(stream) => {
                        slot.disarm();
                        return Ok(CheckedOutStream {
                            client: self,
                            stream: Some(stream),
                        });
                    }
                    Err(err) => {
                        drop(slot);
                        guard = crate::lock_unpoisoned(&self.pool);
                        if guard.total_streams == 0 {
                            return Err(err);
                        }
                        if !guard.idle.is_empty() {
                            continue;
                        }
                    }
                }
            } else if guard.total_streams == 0 {
                return Err(io::Error::new(
                    io::ErrorKind::BrokenPipe,
                    "IPC connection closed",
                ));
            }

            if !guard.idle.is_empty() {
                continue;
            }
            guard = match self.pool_cv.wait(guard) {
                Ok(g) => g,
                Err(poisoned) => poisoned.into_inner(),
            };
        }
    }

    /// Performs the challenge-response handshake with the Master process.
    ///
    /// The password never travels over the wire: the client proves that it
    /// knows it by answering a fresh challenge with a keyed MAC, and the
    /// master proves the same in return. A client that was redirected to a
    /// fake master therefore neither leaks its password nor talks to the
    /// impostor.
    pub fn authenticate(&self, credential: &AuthCredential) -> Result<(), io::Error> {
        let mut checked = self.checkout_stream()?;
        let has_password = matches!(credential, AuthCredential::Password { .. });
        let session_secret = *credential.session_secret();
        configure_client_stream_timeouts(checked.stream_mut(), AUTH_HANDSHAKE_TIMEOUT);

        let handshake_res = Self::run_auth_handshake(
            checked.stream_mut(),
            has_password,
            &session_secret,
            |salt, encrypted, keyslot_blob| {
                // The master tells the client which credential it expects: an
                // encrypted image requires the filesystem password + session secret,
                // a plain image uses the published session secret.
                match credential {
                    AuthCredential::Password { password, secret } => {
                        if !encrypted {
                            return Err(AuthHandshakeError {
                                err: io::Error::other(ERR_UNENCRYPTED_FS),
                                stream_synchronized: true,
                            });
                        }
                        if let Some(blob) = keyslot_blob {
                            if blob.len() > crate::keyslot::KEYSLOT_REGION_LEN {
                                return Err(AuthHandshakeError {
                                    err: io::Error::new(
                                        io::ErrorKind::InvalidData,
                                        "Oversized keyslot blob in IPC challenge",
                                    ),
                                    stream_synchronized: false,
                                });
                            }
                            let table = crate::keyslot::KeyslotTable::decode_from_region(blob)
                                .map_err(|msg| AuthHandshakeError {
                                    err: io::Error::new(io::ErrorKind::InvalidData, msg),
                                    stream_synchronized: false,
                                })?
                                .ok_or_else(|| AuthHandshakeError {
                                    err: io::Error::new(
                                        io::ErrorKind::InvalidData,
                                        "Empty keyslot blob in IPC challenge",
                                    ),
                                    stream_synchronized: false,
                                })?;
                            let dek = table
                                .unwrap_dek_with_password_bounded(
                                    password,
                                    crate::keyslot::MAX_IPC_ARGON2_TOTAL_MEM_ITER_KIB,
                                )
                                .map_err(|e| AuthHandshakeError {
                                    err: io::Error::other(e.to_string()),
                                    stream_synchronized: true,
                                })?;
                            Ok(combine_auth_keys(secret, dek.ipc_auth_key()))
                        } else {
                            let derived = crate::encryption::derive_key(password, &salt).map_err(
                                |e| AuthHandshakeError {
                                    err: io::Error::other(e.to_string()),
                                    stream_synchronized: false,
                                },
                            )?;
                            Ok(combine_auth_keys(secret, derived.ipc_auth_key()))
                        }
                    }
                    AuthCredential::Secret(secret) => {
                        if encrypted {
                            return Err(AuthHandshakeError {
                                err: io::Error::other(ERR_PASSWORD_REQUIRED),
                                stream_synchronized: true,
                            });
                        }
                        Ok(zeroize::Zeroizing::new(*secret))
                    }
                }
            },
        );
        configure_client_stream_timeouts(checked.stream_mut(), IPC_FRAME_IO_TIMEOUT);
        match handshake_res {
            Ok(outcome) => {
                {
                    let mut guard = crate::lock_unpoisoned(&self.pool);
                    guard.auth = Some(ClientAuthCache {
                        key: outcome.key,
                        auth_secret: zeroize::Zeroizing::new(session_secret),
                        salt: outcome.salt,
                        has_password,
                        expected_encrypted: outcome.encrypted,
                    });
                }
                checked.return_to_pool();
                Ok(())
            }
            Err(e) => {
                if e.stream_synchronized {
                    checked.return_to_pool();
                }
                Err(e.err)
            }
        }
    }

    /// Sends an IPC request to the Master and waits for response.
    ///
    /// The request is taken by reference: a `WriteData` payload would
    /// otherwise be copied in full on every attempt of the retry loop.
    pub fn send(&self, req: &IpcRequest) -> Result<IpcResponseData, io::Error> {
        let mut checked = self.checkout_stream()?;
        let resp = Self::rpc_on_stream(checked.stream_mut(), req)?;
        checked.return_to_pool();
        Self::decode_response(resp)
    }

    /// Returns the target socket/master file path
    pub fn target_path(&self) -> &Path {
        &self.target_path
    }
}

#[cfg(kani)]
mod kani_proofs {
    use super::*;

    /// Prove the frame-length validation invariant.
    ///
    /// A frame is acceptable if and only if its announced payload length does
    /// not exceed `MAX_FRAME_BYTES`; the zero-length frame stays valid so that
    /// empty payloads can never wedge the protocol.
    #[kani::proof]
    fn proof_frame_len_validation_soundness() {
        let len: u32 = kani::any();

        let accepted = frame_len_is_valid(len);

        if accepted {
            assert!(
                (len as usize) <= MAX_FRAME_BYTES,
                "Accepted frames must respect the size limit"
            );
        } else {
            assert!(
                (len as usize) > MAX_FRAME_BYTES,
                "Rejected frames must exceed the size limit"
            );
        }

        kani::cover!(accepted, "Valid frame length reached");
        kani::cover!(!accepted, "Oversized frame length rejected");
    }

    /// Prove that a zero-length frame is always accepted (protocol liveness).
    #[kani::proof]
    fn proof_zero_length_frame_is_valid() {
        assert!(frame_len_is_valid(0));
    }

    /// Prove that `FRAME_BUF_SHRINK_THRESHOLD` accommodates 1–2 MiB RPC frames
    /// without per-call shrink/reallocation thrashing while staying within `MAX_FRAME_BYTES`.
    #[kani::proof]
    fn proof_frame_shrink_threshold_avoids_megabyte_thrash() {
        assert!(FRAME_BUF_SHRINK_THRESHOLD >= 2 * 1024 * 1024 + 4096);
        assert!(FRAME_BUF_SHRINK_THRESHOLD <= MAX_FRAME_BYTES);
        let payload_len: usize = kani::any();
        kani::assume(payload_len <= 2 * 1024 * 1024);
        let framed_len = payload_len + 4096;
        assert!(framed_len <= FRAME_BUF_SHRINK_THRESHOLD);
    }
}

#[cfg(test)]
mod repro_tests {
    use super::*;

    #[test]
    fn repro_h11_ipc_listener_drop_cleans_rendezvous_and_master_never_empty() {
        let dir = tempfile::tempdir().unwrap();

        // 1. Network `.master` publish is non-empty and cleaned when unstarted `IpcListener` drops.
        let net_img = dir.path().join("net_repro.img");
        let master_path = get_master_info_path(&net_img);
        {
            let res = bind_or_connect(&net_img, &SessionMode::Network { bind_addr: None }).unwrap();
            assert!(matches!(res, MasterOrClient::Master(_)));
            let content = std::fs::read_to_string(&master_path).unwrap();
            assert!(!content.is_empty(), ".master must be populated atomically before publish");
            let parsed: serde_json::Value = serde_json::from_str(&content).unwrap();
            assert!(parsed["addr"].as_str().is_some());
        }
        assert!(
            !master_path.exists(),
            "dropping unstarted TCP IpcListener must clean up stale .master file"
        );

        // 2. Unix listener drops socket & token files when dropped before IpcServer::start.
        let unix_img = dir.path().join("unix_repro.img");
        let sock_path = get_socket_path(&unix_img);
        let tok_path = get_token_path(&unix_img);
        {
            let res = bind_or_connect(&unix_img, &SessionMode::Local).unwrap();
            assert!(matches!(res, MasterOrClient::Master(_)));
            assert!(sock_path.exists());
            assert!(tok_path.exists());
        }
        assert!(!sock_path.exists(), "dropping unstarted Unix IpcListener leaked socket");
        assert!(!tok_path.exists(), "dropping unstarted Unix IpcListener leaked token");
    }

    #[test]
    fn repro_m12_auth_key_validation_debug_redaction_and_nonzero_secret() {
        assert!(!is_valid_auth_key(&[]));
        assert!(!is_valid_auth_key(&[0u8; 32]));
        assert!(is_valid_auth_key(&[0, 0, 1]));

        let secret = generate_auth_secret();
        assert!(is_valid_auth_key(&secret));

        let cred_pw = AuthCredential::Password {
            password: "SuperSecretPassword123".to_string(),
            secret: [0xCDu8; AUTH_SECRET_LEN],
        };
        let dbg_pw = format!("{cred_pw:?}");
        assert!(!dbg_pw.contains("SuperSecretPassword123"), "leaked pw: {dbg_pw}");

        let cred_sec = AuthCredential::Secret([0xABu8; AUTH_SECRET_LEN]);
        let dbg_sec = format!("{cred_sec:?}");
        assert!(!dbg_sec.contains("171"), "leaked secret bytes: {dbg_sec}");

        let info = MasterInfo {
            addr: "127.0.0.1:9000".to_string(),
            pid: 42,
            auth_token: "deadbeefcafebabe".to_string(),
            master_epoch: 0,
        };
        let dbg_info = format!("{info:?}");
        assert!(
            !dbg_info.contains("deadbeefcafebabe"),
            "leaked token in MasterInfo Debug: {dbg_info}"
        );

        // Verify challenge.take() single-use enforcement and no-reauth once authenticated.
        let dir = tempfile::tempdir().unwrap();
        let img = dir.path().join("m12_srv.img");
        let dm = std::sync::Arc::new(DiskManager::open(&img, 4 * 1024 * 1024).unwrap());
        let secret = generate_auth_secret();
        let peer_counter = Arc::new(AtomicUsize::new(0));
        let active_peers = Arc::new(AtomicUsize::new(0));
        let shutdown = Arc::new(AtomicBool::new(false));
        let mut threads = Vec::new();
        let (srv_sock, cli_sock) = UnixStream::pair().unwrap();
        IpcServer::spawn_client_worker(
            IpcStream::Unix(srv_sock),
            &dm,
            &None,
            &peer_counter,
            &active_peers,
            &shutdown,
            &mut threads,
            secret,
        );
        let mut raw = IpcStream::Unix(cli_sock);
        let c1 = [7u8; AUTH_NONCE_LEN];
        let c1_smac = auth_mac(&secret, &client_secret_transcript(&c1, false));
        // 1. Challenge, send invalid AuthResponse -> consumes challenge.
        write_framed(
            &mut raw,
            &IpcRequest::AuthChallenge {
                client_nonce: c1,
                has_password: false,
                client_secret_mac: c1_smac,
            },
        )
        .unwrap();
        let chal_resp: IpcResponse = read_framed(&mut raw).unwrap();
        let (server_nonce, salt) = match chal_resp {
            IpcResponse::Success(IpcResponseData::AuthChallenge {
                server_nonce, salt, ..
            }) => (server_nonce, salt),
            other => panic!("unexpected challenge resp: {other:?}"),
        };

        write_framed(
            &mut raw,
            &IpcRequest::AuthResponse {
                client_mac: [0xFFu8; AUTH_MAC_LEN],
            },
        )
        .unwrap();
        let bad_resp: IpcResponse = read_framed(&mut raw).unwrap();
        assert!(matches!(bad_resp, IpcResponse::Error(ref s) if s.contains("Authentication failed")));

        // Sending even the *valid* MAC for the consumed challenge must now be rejected.
        let valid_mac_stale = auth_mac(
            &secret,
            &auth_transcript(0, &c1, &server_nonce, &salt),
        );
        write_framed(
            &mut raw,
            &IpcRequest::AuthResponse {
                client_mac: valid_mac_stale,
            },
        )
        .unwrap();
        let replay_resp: IpcResponse = read_framed(&mut raw).unwrap();
        assert!(
            matches!(replay_resp, IpcResponse::Error(ref s) if s.contains("Unexpected authentication response")),
            "expected stale consumed challenge rejection, got {replay_resp:?}"
        );

        // 2. Re-challenge + valid authenticate succeeds, after which further AuthChallenge is rejected.
        let c2 = [8u8; AUTH_NONCE_LEN];
        let c2_smac = auth_mac(&secret, &client_secret_transcript(&c2, false));
        write_framed(
            &mut raw,
            &IpcRequest::AuthChallenge {
                client_nonce: c2,
                has_password: false,
                client_secret_mac: c2_smac,
            },
        )
        .unwrap();
        let (server_nonce2, salt2) = match read_framed(&mut raw).unwrap() {
            IpcResponse::Success(IpcResponseData::AuthChallenge {
                server_nonce, salt, ..
            }) => (server_nonce, salt),
            other => panic!("unexpected challenge2 resp: {other:?}"),
        };
        let valid_mac2 = auth_mac(
            &secret,
            &auth_transcript(0, &c2, &server_nonce2, &salt2),
        );
        write_framed(
            &mut raw,
            &IpcRequest::AuthResponse {
                client_mac: valid_mac2,
            },
        )
        .unwrap();
        assert!(matches!(
            read_framed(&mut raw).unwrap(),
            IpcResponse::Success(IpcResponseData::AuthVerify { .. })
        ));

        let c3 = [9u8; AUTH_NONCE_LEN];
        let c3_smac = auth_mac(&secret, &client_secret_transcript(&c3, false));
        write_framed(
            &mut raw,
            &IpcRequest::AuthChallenge {
                client_nonce: c3,
                has_password: false,
                client_secret_mac: c3_smac,
            },
        )
        .unwrap();
        let reauth_resp: IpcResponse = read_framed(&mut raw).unwrap();
        assert!(
            matches!(reauth_resp, IpcResponse::Error(ref s) if s.contains("Already authenticated")),
            "expected Already authenticated rejection, got {reauth_resp:?}"
        );
        drop(raw);
        shutdown.store(true, Ordering::Release);
        for t in threads {
            let _ = t.join();
        }
    }

    #[test]
    fn test_w1_is_fatal_accept_error_classification() {
        assert!(IpcServer::is_fatal_accept_error(&io::Error::from_raw_os_error(
            libc::EBADF
        )));
        assert!(IpcServer::is_fatal_accept_error(&io::Error::from_raw_os_error(
            libc::EINVAL
        )));
        assert!(IpcServer::is_fatal_accept_error(&io::Error::from_raw_os_error(
            libc::ENOTSOCK
        )));
        assert!(!IpcServer::is_fatal_accept_error(
            &io::Error::from_raw_os_error(libc::ECONNABORTED)
        ));
        assert!(!IpcServer::is_fatal_accept_error(
            &io::Error::from_raw_os_error(libc::ECONNRESET)
        ));
        assert!(!IpcServer::is_fatal_accept_error(
            &io::Error::from_raw_os_error(libc::EMFILE)
        ));
    }

    #[test]
    fn test_f03_ipc_read_data_rejects_oversized_sparse_file_before_alloc() {
        let dir = tempfile::tempdir().unwrap();
        let img = dir.path().join("ipc_oversized_sparse.img");
        let dm = crate::disk::DiskManager::open(&img, 4 * 1024 * 1024).unwrap();
        let root = dm.superblock().root_inode;
        let fid = dm.create_file(root, "sparse_150m.bin").unwrap();
        dm.truncate(fid, 150 * 1024 * 1024).unwrap();

        let err = IpcServer::handle_request(&dm, IpcRequest::ReadData { inode_id: fid })
            .expect_err("ReadData on 150 MiB file must reject before allocating");
        match err {
            crate::disk::DiskManagerError::Io(io_err) => {
                assert_eq!(io_err.kind(), io::ErrorKind::InvalidInput);
            }
            other => panic!("expected InvalidInput Io error, got {other:?}"),
        }
    }
}
