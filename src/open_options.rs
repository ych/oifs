//! Fluent builder for opening or creating [`DiskManager`] containers.
//!
//! Prefer [`OpenOptions`] over the positional `DiskManager::open_*` helpers in
//! new Rust code:
//!
//! ```no_run
//! use oifs::prelude::*;
//!
//! let dm = OpenOptions::new()
//!     .size_mb(32)
//!     .journal(true)
//!     .storage_mode(StorageMode::Mmap)
//!     .open("workspace.img")?;
//! # Ok::<(), oifs::DiskManagerError>(())
//! ```

use std::fmt;
use std::path::Path;

use zeroize::Zeroize;

use crate::disk::{AutoGrowConfig, DiskManager, DiskManagerError, DurabilityMode};
use crate::encryption::EncryptionCipher;
use crate::keyslot::Argon2Params;
use crate::storage::StorageMode;

const DEFAULT_IMAGE_SIZE_BYTES: u64 = 16 * 1024 * 1024;

/// Builder for configuring and opening or creating an OIFS [`DiskManager`] image.
///
/// Any password supplied via [`Self::password`] is redacted from [`fmt::Debug`]
/// output and zeroed from memory when the options value is dropped.
pub struct OpenOptions {
    size_bytes: u64,
    journaled: bool,
    read_only: bool,
    password: Option<String>,
    cipher: EncryptionCipher,
    argon2_params: Argon2Params,
    storage_mode: Option<StorageMode>,
    durability: Option<DurabilityMode>,
    auto_grow: Option<AutoGrowConfig>,
}

impl Default for OpenOptions {
    fn default() -> Self {
        Self {
            size_bytes: DEFAULT_IMAGE_SIZE_BYTES,
            journaled: true,
            read_only: false,
            password: None,
            cipher: EncryptionCipher::Aes256Gcm,
            argon2_params: Argon2Params::default(),
            storage_mode: None,
            durability: None,
            auto_grow: None,
        }
    }
}

impl fmt::Debug for OpenOptions {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OpenOptions")
            .field("size_bytes", &self.size_bytes)
            .field("journaled", &self.journaled)
            .field("read_only", &self.read_only)
            .field("password", &self.password.as_ref().map(|_| "<redacted>"))
            .field("cipher", &self.cipher)
            .field("argon2_params", &self.argon2_params)
            .field("storage_mode", &self.storage_mode)
            .field("durability", &self.durability)
            .field("auto_grow", &self.auto_grow)
            .finish()
    }
}

impl Drop for OpenOptions {
    fn drop(&mut self) {
        if let Some(pwd) = &mut self.password {
            pwd.zeroize();
        }
    }
}

impl OpenOptions {
    /// Creates a new [`OpenOptions`] with defaults: 16 MiB initial size, WAL enabled,
    /// read-write mode, default cipher ([`EncryptionCipher::Aes256Gcm`]), and the
    /// process-default [`StorageMode`].
    pub fn new() -> Self {
        Self::default()
    }

    /// Sets the initial container size in bytes when creating a new image.
    pub fn size_bytes(mut self, bytes: u64) -> Self {
        self.size_bytes = bytes;
        self
    }

    /// Sets the initial container size in MiB (`mib * 1024 * 1024`) when creating a new image.
    pub fn size_mb(mut self, mib: u64) -> Self {
        self.size_bytes = mib.saturating_mul(1024 * 1024);
        self
    }

    /// Enables or disables the CRC32C Metadata WAL when creating a new image.
    pub fn journal(mut self, enabled: bool) -> Self {
        self.journaled = enabled;
        self
    }

    /// Opens an existing image in strictly read-only mode (`O_RDONLY`, shared OS lock,
    /// `PROT_READ` mmap when using [`StorageMode::Mmap`], zero disk writes).
    pub fn read_only(mut self, read_only: bool) -> Self {
        self.read_only = read_only;
        self
    }

    /// Sets the passphrase used to create or unlock an encrypted image.
    pub fn password(mut self, password: impl Into<String>) -> Self {
        self.password = Some(password.into());
        self
    }

    /// Selects the AEAD cipher suite used when creating a new encrypted image.
    ///
    /// Existing encrypted images always honor the cipher stored in their SuperBlock.
    pub fn cipher(mut self, cipher: EncryptionCipher) -> Self {
        self.cipher = cipher;
        self
    }

    /// Configures persisted Argon2id parameters when creating a new encrypted image.
    pub fn argon2_params(mut self, params: Argon2Params) -> Self {
        self.argon2_params = params;
        self
    }

    /// Selects the backing storage engine ([`StorageMode::Mmap`] or [`StorageMode::FileIo`]).
    pub fn storage_mode(mut self, mode: StorageMode) -> Self {
        self.storage_mode = Some(mode);
        self
    }

    /// Overrides the [`DurabilityMode`] applied immediately after opening (read-write only).
    pub fn durability(mut self, mode: DurabilityMode) -> Self {
        self.durability = Some(mode);
        self
    }

    /// Applies an [`AutoGrowConfig`] immediately after opening (read-write only).
    pub fn auto_grow(mut self, config: AutoGrowConfig) -> Self {
        self.auto_grow = Some(config);
        self
    }

    /// Opens an existing image or creates a new one according to the configured options.
    pub fn open<P: AsRef<Path>>(&self, path: P) -> Result<DiskManager, DiskManagerError> {
        let mode = self
            .storage_mode
            .unwrap_or_else(DiskManager::default_storage_mode);

        if self.read_only {
            return DiskManager::open_read_only_with_storage_mode(
                path,
                self.password.as_deref(),
                mode,
            );
        }

        let dm = DiskManager::open_with_options_and_argon2(
            path,
            self.size_bytes,
            self.password.as_deref(),
            self.journaled,
            mode,
            self.cipher,
            self.argon2_params,
        )?;

        if let Some(durability) = self.durability {
            dm.set_durability_mode(durability);
        }
        if let Some(auto_grow) = self.auto_grow {
            dm.set_auto_grow(auto_grow);
        }
        Ok(dm)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::disk::CompressionMode;
    use tempfile::tempdir;

    #[test]
    fn test_open_options_debug_redacts_password() {
        let opts = OpenOptions::new().password("super-secret-value");
        let dbg = format!("{opts:?}");
        assert!(dbg.contains("<redacted>"));
        assert!(!dbg.contains("super-secret-value"));
    }

    #[test]
    fn test_open_options_plain_file_io_durability_and_auto_grow() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("plain.img");

        let grow = AutoGrowConfig {
            enabled: true,
            max_size_bytes: 32 * 1024 * 1024,
            ..AutoGrowConfig::default()
        };
        let dm = OpenOptions::new()
            .size_mb(8)
            .journal(true)
            .storage_mode(StorageMode::FileIo)
            .durability(DurabilityMode::Strict)
            .auto_grow(grow)
            .open(&path)
            .unwrap();

        assert_eq!(dm.storage_mode(), StorageMode::FileIo);
        assert_eq!(dm.durability_mode(), DurabilityMode::Strict);
        assert!(dm.auto_grow_config().enabled);
        let id = dm
            .create_file_with_data(0, "hello.txt", b"world", CompressionMode::Never)
            .unwrap();
        assert_eq!(dm.read_data(id).unwrap(), b"world");
    }

    #[test]
    fn test_open_options_encrypted_and_read_only_reopen() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("vault.img");
        let fast_kdf = Argon2Params {
            m_cost_kib: 8 * 1024,
            t_cost: 1,
            p_cost: 1,
        };

        {
            let dm = OpenOptions::new()
                .size_mb(8)
                .journal(true)
                .password("vault-pass")
                .cipher(EncryptionCipher::Aes256Gcm)
                .argon2_params(fast_kdf)
                .open(&path)
                .unwrap();
            let id = dm
                .create_file_with_data(0, "secret.txt", b"classified", CompressionMode::Auto)
                .unwrap();
            assert_eq!(dm.read_data(id).unwrap(), b"classified");
            dm.flush().unwrap();
        }

        let ro = OpenOptions::new()
            .read_only(true)
            .password("vault-pass")
            .open(&path)
            .unwrap();
        assert!(ro.is_read_only());
        let id = ro.lookup(0, "secret.txt").unwrap();
        assert_eq!(ro.read_data(id).unwrap(), b"classified");
        assert!(matches!(
            ro.create_file(0, "nope.txt"),
            Err(DiskManagerError::ReadOnly)
        ));
    }
}
