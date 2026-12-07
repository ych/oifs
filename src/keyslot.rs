//! Keyslot architecture (`KEK -> DEK` separation), persisted Argon2id parameters,
//! and future hybrid post-quantum (`X-Wing = ML-KEM-768 + X25519`) extension hooks.
//!
//! Stored inside Block 0 `[256..4096)` right after [`crate::superblock::SuperBlock`]
//! without altering any historical `SuperBlock` field offsets (`[0..126)`).

use blake2::{Blake2b512, Digest};
use chacha20poly1305::aead::OsRng;
use chacha20poly1305::aead::rand_core::RngCore;
use serde::{Deserialize, Serialize};
use zeroize::{Zeroize, Zeroizing};

use crate::BLOCK_SIZE;
use crate::encryption::{
    ARGON2_M_COST_KIB, ARGON2_P_COST, ARGON2_T_COST, EncryptionError, EncryptionKey,
    KDF_CONTEXT_KEYSLOT_WRAP, ct_eq_slice, derive_key_with_params, derive_subkey,
    xaes256gcm_unwrap_dek, xaes256gcm_wrap_dek,
};
use crate::superblock::SuperBlock;

/// Byte offset inside Block 0 where the optional Keyslot table starts.
pub const KEYSLOT_BLOCK_OFFSET: usize = 256;
/// Maximum byte span reserved for the Keyslot table inside Block 0 (`4096 - 256 = 3840`).
pub const KEYSLOT_REGION_LEN: usize = BLOCK_SIZE - KEYSLOT_BLOCK_OFFSET;
/// Magic identifying an initialized Block 0 Keyslot table (`"OIFSKS01"`).
pub const KEYSLOT_MAGIC: [u8; 8] = *b"OIFSKS01";
/// Current on-disk Keyslot table version.
pub const KEYSLOT_VERSION: u16 = 1;
/// Size of the fixed Keyslot table header (`magic[8] + ver[2] + flags[2] + count[1] + resv[1] + used[2] + mac[32]`).
pub const KEYSLOT_HEADER_LEN: usize = 48;
/// Size of each TLV slot prefix (`slot_id[2] + kind[1] + flags[1] + payload_len[2]`).
pub const KEYSLOT_TLV_PREFIX_LEN: usize = 6;
/// Maximum active slots permitted in a single Keyslot table.
pub const MAX_KEYSLOTS: usize = 8;
/// Canonical hybrid X-Wing (`ML-KEM-768 + X25519`) KEM ciphertext length (`1088 + 32`).
pub const XWING_CIPHERTEXT_LEN: usize = 1120;

const ARGON2_PAYLOAD_LEN: usize = 100; // salt[16] + m[4] + t[4] + p[4] + nonce[24] + wrapped[48]
const RAWKEY_PAYLOAD_LEN: usize = 88; // key_id[16] + nonce[24] + wrapped[48]
const XWING_PAYLOAD_LEN: usize = 1208; // recipient_id[16] + ct[1120] + nonce[24] + wrapped[48]

/// Hardened upper bound for persisted Argon2id cost parameters.
pub const MIN_ARGON2_M_COST_KIB: u32 = 8;
pub const MAX_ARGON2_M_COST_KIB: u32 = 1_048_576; // 1 GiB upper bound against DoS headers
pub const MIN_ARGON2_T_COST: u32 = 1;
pub const MAX_ARGON2_T_COST: u32 = 32;
pub const MIN_ARGON2_P_COST: u32 = 1;
pub const MAX_ARGON2_P_COST: u32 = 16;

/// Maximum cumulative Argon2id `sum(m_cost_kib * t_cost)` work budget permitted
/// during a single IPC challenge authentication (`4 GiB * iter`).
///
/// Covers a full 8-slot table of default OWASP parameters (`8 * 64 MiB * 3 = 1.5 GiB*iter`)
/// or a single heavy `1 GiB * 4` slot while rejecting `8 x 1 GiB x t=32` (`256 GiB*iter`)
/// amplification challenges before running KDFs.
pub const MAX_IPC_ARGON2_TOTAL_MEM_ITER_KIB: u64 = 4 * 1024 * 1024;

/// Persisted Argon2id key derivation parameters stored per password keyslot.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Argon2Params {
    pub m_cost_kib: u32,
    pub t_cost: u32,
    pub p_cost: u32,
}

impl Default for Argon2Params {
    fn default() -> Self {
        Self {
            m_cost_kib: ARGON2_M_COST_KIB,
            t_cost: ARGON2_T_COST,
            p_cost: ARGON2_P_COST,
        }
    }
}

impl Argon2Params {
    /// Creates persisted Argon2id parameters after enforcing safety/DoS bounds.
    pub fn new(m_cost_kib: u32, t_cost: u32, p_cost: u32) -> Result<Self, &'static str> {
        let params = Self {
            m_cost_kib,
            t_cost,
            p_cost,
        };
        params.validate()?;
        Ok(params)
    }

    /// Validates that persisted Argon2id parameters satisfy RFC 9106 structural rules
    /// (`m_cost_kib >= 8 * p_cost`) and upper DoS bounds.
    #[inline]
    pub fn validate(&self) -> Result<(), &'static str> {
        if !(MIN_ARGON2_M_COST_KIB..=MAX_ARGON2_M_COST_KIB).contains(&self.m_cost_kib) {
            return Err("Argon2id memory cost out of bounds");
        }
        if !(MIN_ARGON2_T_COST..=MAX_ARGON2_T_COST).contains(&self.t_cost) {
            return Err("Argon2id time cost out of bounds");
        }
        if !(MIN_ARGON2_P_COST..=MAX_ARGON2_P_COST).contains(&self.p_cost) {
            return Err("Argon2id parallelism out of bounds");
        }
        let min_for_lanes = self.p_cost.saturating_mul(8);
        if self.m_cost_kib < min_for_lanes {
            return Err("Argon2id memory cost must be at least 8 * p_cost KiB");
        }
        Ok(())
    }

    /// Derives a 256-bit KEK buffer using these parameters and `salt`.
    pub fn derive_kek(
        &self,
        password: &str,
        salt: &[u8; 16],
    ) -> Result<Zeroizing<[u8; 32]>, EncryptionError> {
        if self.validate().is_err() {
            return Err(EncryptionError::KeyDerivationFailed);
        }
        let derived = derive_key_with_params(
            password,
            salt,
            self.m_cost_kib,
            self.t_cost,
            self.p_cost,
        )?;
        Ok(Zeroizing::new(*derived.as_bytes()))
    }
}

/// Discriminant identifying the KEK mechanism protecting a keyslot.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[repr(u8)]
pub enum KeyslotKind {
    Argon2idPassword = 1,
    RawKey256 = 2,
    XWingMlKem768X25519 = 3,
}

impl KeyslotKind {
    #[inline]
    fn from_u8(val: u8) -> Option<Self> {
        match val {
            1 => Some(Self::Argon2idPassword),
            2 => Some(Self::RawKey256),
            3 => Some(Self::XWingMlKem768X25519),
            _ => None,
        }
    }
}

/// Non-secret metadata describing an active keyslot.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct KeyslotInfo {
    pub slot_id: u16,
    pub kind: KeyslotKind,
    pub argon2_params: Option<Argon2Params>,
    pub key_id: Option<[u8; 16]>,
}

/// Extension hook for encapsulating a shared secret to a post-quantum recipient
/// (`X-Wing = ML-KEM-768 + X25519` yields a 1,120-byte `kem_ciphertext` + 32-byte `shared_secret`).
pub trait KemWrapper {
    fn encapsulate(&self) -> Result<(Vec<u8>, Zeroizing<[u8; 32]>), EncryptionError>;
}

/// Extension hook for decapsulating a 1,120-byte `X-Wing` KEM ciphertext into a 32-byte shared secret.
pub trait KemUnwrapper {
    fn recipient_key_id(&self) -> &[u8; 16];
    fn decapsulate(&self, ciphertext: &[u8]) -> Result<Zeroizing<[u8; 32]>, EncryptionError>;
}

#[derive(Clone)]
enum KeyslotEntryData {
    Argon2idPassword {
        salt: [u8; 16],
        params: Argon2Params,
        wrap_nonce: [u8; 24],
        wrapped_dek: [u8; 48],
    },
    RawKey256 {
        key_id: [u8; 16],
        wrap_nonce: [u8; 24],
        wrapped_dek: [u8; 48],
    },
    XWingMlKem768X25519 {
        recipient_key_id: [u8; 16],
        kem_ciphertext: Vec<u8>,
        wrap_nonce: [u8; 24],
        wrapped_dek: [u8; 48],
    },
}

impl Zeroize for KeyslotEntryData {
    fn zeroize(&mut self) {
        match self {
            Self::Argon2idPassword {
                salt,
                wrap_nonce,
                wrapped_dek,
                ..
            } => {
                salt.zeroize();
                wrap_nonce.zeroize();
                wrapped_dek.zeroize();
            }
            Self::RawKey256 {
                key_id,
                wrap_nonce,
                wrapped_dek,
            } => {
                key_id.zeroize();
                wrap_nonce.zeroize();
                wrapped_dek.zeroize();
            }
            Self::XWingMlKem768X25519 {
                recipient_key_id,
                kem_ciphertext,
                wrap_nonce,
                wrapped_dek,
            } => {
                recipient_key_id.zeroize();
                kem_ciphertext.zeroize();
                wrap_nonce.zeroize();
                wrapped_dek.zeroize();
            }
        }
    }
}

#[derive(Clone)]
struct KeyslotEntry {
    slot_id: u16,
    data: KeyslotEntryData,
}

impl Zeroize for KeyslotEntry {
    fn zeroize(&mut self) {
        self.slot_id = 0;
        self.data.zeroize();
    }
}

impl KeyslotEntry {
    fn kind(&self) -> KeyslotKind {
        match self.data {
            KeyslotEntryData::Argon2idPassword { .. } => KeyslotKind::Argon2idPassword,
            KeyslotEntryData::RawKey256 { .. } => KeyslotKind::RawKey256,
            KeyslotEntryData::XWingMlKem768X25519 { .. } => KeyslotKind::XWingMlKem768X25519,
        }
    }

    fn payload_len(&self) -> usize {
        match self.data {
            KeyslotEntryData::Argon2idPassword { .. } => ARGON2_PAYLOAD_LEN,
            KeyslotEntryData::RawKey256 { .. } => RAWKEY_PAYLOAD_LEN,
            KeyslotEntryData::XWingMlKem768X25519 { .. } => XWING_PAYLOAD_LEN,
        }
    }

    fn info(&self) -> KeyslotInfo {
        match &self.data {
            KeyslotEntryData::Argon2idPassword { params, .. } => KeyslotInfo {
                slot_id: self.slot_id,
                kind: KeyslotKind::Argon2idPassword,
                argon2_params: Some(*params),
                key_id: None,
            },
            KeyslotEntryData::RawKey256 { key_id, .. } => KeyslotInfo {
                slot_id: self.slot_id,
                kind: KeyslotKind::RawKey256,
                argon2_params: None,
                key_id: Some(*key_id),
            },
            KeyslotEntryData::XWingMlKem768X25519 {
                recipient_key_id, ..
            } => KeyslotInfo {
                slot_id: self.slot_id,
                kind: KeyslotKind::XWingMlKem768X25519,
                argon2_params: None,
                key_id: Some(*recipient_key_id),
            },
        }
    }

    fn encode_payload(&self, out: &mut Vec<u8>) {
        let payload_len = self.payload_len() as u16;
        out.extend_from_slice(&self.slot_id.to_le_bytes());
        out.push(self.kind() as u8);
        out.push(0); // slot flags
        out.extend_from_slice(&payload_len.to_le_bytes());
        match &self.data {
            KeyslotEntryData::Argon2idPassword {
                salt,
                params,
                wrap_nonce,
                wrapped_dek,
            } => {
                out.extend_from_slice(salt);
                out.extend_from_slice(&params.m_cost_kib.to_le_bytes());
                out.extend_from_slice(&params.t_cost.to_le_bytes());
                out.extend_from_slice(&params.p_cost.to_le_bytes());
                out.extend_from_slice(wrap_nonce);
                out.extend_from_slice(wrapped_dek);
            }
            KeyslotEntryData::RawKey256 {
                key_id,
                wrap_nonce,
                wrapped_dek,
            } => {
                out.extend_from_slice(key_id);
                out.extend_from_slice(wrap_nonce);
                out.extend_from_slice(wrapped_dek);
            }
            KeyslotEntryData::XWingMlKem768X25519 {
                recipient_key_id,
                kem_ciphertext,
                wrap_nonce,
                wrapped_dek,
            } => {
                out.extend_from_slice(recipient_key_id);
                out.extend_from_slice(kem_ciphertext);
                out.extend_from_slice(wrap_nonce);
                out.extend_from_slice(wrapped_dek);
            }
        }
    }
}

/// Authenticated Block 0 Keyslot Table (`KEK -> DEK`).
#[derive(Clone)]
pub struct KeyslotTable {
    entries: Vec<KeyslotEntry>,
    table_mac: [u8; 32],
}

impl std::fmt::Debug for KeyslotTable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("KeyslotTable")
            .field("slot_count", &self.entries.len())
            .field("slots", &self.list_info())
            .finish()
    }
}

impl Drop for KeyslotTable {
    fn drop(&mut self) {
        for e in &mut self.entries {
            e.zeroize();
        }
        self.table_mac.zeroize();
    }
}

/// Builds domain-separated canonical AEAD associated data for wrapping/unwrapping a slot DEK.
pub(crate) fn argon2_slot_aad(slot_id: u16, salt: &[u8; 16], params: Argon2Params) -> [u8; 45] {
    let mut aad = [0u8; 45];
    aad[..14].copy_from_slice(b"OIFS-KS-WRAP1\0");
    aad[14..16].copy_from_slice(&slot_id.to_le_bytes());
    aad[16] = KeyslotKind::Argon2idPassword as u8;
    aad[17..33].copy_from_slice(salt);
    aad[33..37].copy_from_slice(&params.m_cost_kib.to_le_bytes());
    aad[37..41].copy_from_slice(&params.t_cost.to_le_bytes());
    aad[41..45].copy_from_slice(&params.p_cost.to_le_bytes());
    aad
}

pub(crate) fn raw_key_slot_aad(slot_id: u16, key_id: &[u8; 16]) -> [u8; 33] {
    let mut aad = [0u8; 33];
    aad[..14].copy_from_slice(b"OIFS-KS-WRAP1\0");
    aad[14..16].copy_from_slice(&slot_id.to_le_bytes());
    aad[16] = KeyslotKind::RawKey256 as u8;
    aad[17..33].copy_from_slice(key_id);
    aad
}

pub(crate) fn xwing_slot_aad(
    slot_id: u16,
    recipient_key_id: &[u8; 16],
    kem_ct_digest: &[u8; 32],
) -> [u8; 65] {
    let mut aad = [0u8; 65];
    aad[..14].copy_from_slice(b"OIFS-KS-WRAP1\0");
    aad[14..16].copy_from_slice(&slot_id.to_le_bytes());
    aad[16] = KeyslotKind::XWingMlKem768X25519 as u8;
    aad[17..33].copy_from_slice(recipient_key_id);
    aad[33..65].copy_from_slice(kem_ct_digest);
    aad
}

fn blake2b_256(bytes: &[u8]) -> [u8; 32] {
    let mut hasher = Blake2b512::new();
    hasher.update(bytes);
    let mut digest = hasher.finalize_reset();
    let mut out = [0u8; 32];
    out.copy_from_slice(&digest[..32]);
    digest.zeroize();
    out
}

fn random_bytes<const N: usize>() -> [u8; N] {
    let mut out = [0u8; N];
    OsRng.fill_bytes(&mut out);
    out
}

fn wrap_with_kek(
    kek: &[u8; 32],
    aad: &[u8],
    dek: &EncryptionKey,
) -> Result<([u8; 24], [u8; 48]), EncryptionError> {
    let wrap_key = Zeroizing::new(derive_subkey(kek, KDF_CONTEXT_KEYSLOT_WRAP));
    let wrap_nonce = random_bytes::<24>();
    let wrapped_dek = xaes256gcm_wrap_dek(&wrap_key, &wrap_nonce, aad, dek.as_bytes())?;
    Ok((wrap_nonce, wrapped_dek))
}

fn unwrap_with_kek(
    kek: &[u8; 32],
    nonce: &[u8; 24],
    aad: &[u8],
    wrapped_dek: &[u8; 48],
) -> Result<EncryptionKey, EncryptionError> {
    let wrap_key = Zeroizing::new(derive_subkey(kek, KDF_CONTEXT_KEYSLOT_WRAP));
    let plain = xaes256gcm_unwrap_dek(&wrap_key, nonce, aad, wrapped_dek)?;
    Ok(EncryptionKey::from_bytes(*plain))
}

impl KeyslotTable {
    /// Creates a new authenticated keyslot table containing an initial Argon2id password slot.
    pub fn new_with_password(
        dek: &EncryptionKey,
        sb: &SuperBlock,
        password: &str,
        params: Argon2Params,
    ) -> Result<Self, EncryptionError> {
        let mut table = Self {
            entries: Vec::with_capacity(2),
            table_mac: [0u8; 32],
        };
        let _ = table.build_password_entry(0, dek, password, params)?;
        table.recompute_mac(dek, sb);
        Ok(table)
    }

    /// Creates a new authenticated keyslot table initialized with a raw 256-bit recovery key slot.
    pub fn new_with_raw_key(
        dek: &EncryptionKey,
        sb: &SuperBlock,
        key_id: [u8; 16],
        raw_kek: &[u8; 32],
    ) -> Result<Self, EncryptionError> {
        let mut table = Self {
            entries: Vec::with_capacity(2),
            table_mac: [0u8; 32],
        };
        let _ = table.build_raw_key_entry(0, dek, key_id, raw_kek)?;
        table.recompute_mac(dek, sb);
        Ok(table)
    }

    /// Creates a new authenticated keyslot table initialized with an X-Wing KEM slot.
    pub fn new_with_kem(
        dek: &EncryptionKey,
        sb: &SuperBlock,
        recipient_key_id: [u8; 16],
        wrapper: &dyn KemWrapper,
    ) -> Result<Self, EncryptionError> {
        let mut table = Self {
            entries: Vec::with_capacity(2),
            table_mac: [0u8; 32],
        };
        let _ = table.build_kem_entry(0, dek, recipient_key_id, wrapper)?;
        table.recompute_mac(dek, sb);
        Ok(table)
    }

    fn next_slot_id(&self) -> Result<u16, EncryptionError> {
        let candidate = self
            .entries
            .iter()
            .map(|e| e.slot_id)
            .max()
            .map_or(Some(0), |m| m.checked_add(1));
        if let Some(id) = candidate
            && !self.entries.iter().any(|e| e.slot_id == id)
        {
            return Ok(id);
        }
        (0..=u16::MAX)
            .find(|id| !self.entries.iter().any(|e| e.slot_id == *id))
            .ok_or(EncryptionError::EncryptionFailed)
    }

    fn encoded_bytes_len(&self) -> usize {
        KEYSLOT_HEADER_LEN
            + self
                .entries
                .iter()
                .map(|e| KEYSLOT_TLV_PREFIX_LEN + e.payload_len())
                .sum::<usize>()
    }

    fn check_capacity_for(&self, extra_payload_len: usize) -> Result<(), EncryptionError> {
        if self.entries.len() >= MAX_KEYSLOTS {
            return Err(EncryptionError::EncryptionFailed);
        }
        let needed = self.encoded_bytes_len() + KEYSLOT_TLV_PREFIX_LEN + extra_payload_len;
        if needed > KEYSLOT_REGION_LEN {
            return Err(EncryptionError::EncryptionFailed);
        }
        Ok(())
    }

    fn build_password_entry(
        &mut self,
        slot_id: u16,
        dek: &EncryptionKey,
        password: &str,
        params: Argon2Params,
    ) -> Result<u16, EncryptionError> {
        let salt = random_bytes::<16>();
        let kek = params.derive_kek(password, &salt)?;
        let aad = argon2_slot_aad(slot_id, &salt, params);
        let (wrap_nonce, wrapped_dek) = wrap_with_kek(&kek, &aad, dek)?;
        self.entries.push(KeyslotEntry {
            slot_id,
            data: KeyslotEntryData::Argon2idPassword {
                salt,
                params,
                wrap_nonce,
                wrapped_dek,
            },
        });
        Ok(slot_id)
    }

    fn build_raw_key_entry(
        &mut self,
        slot_id: u16,
        dek: &EncryptionKey,
        key_id: [u8; 16],
        raw_kek: &[u8; 32],
    ) -> Result<u16, EncryptionError> {
        let aad = raw_key_slot_aad(slot_id, &key_id);
        let (wrap_nonce, wrapped_dek) = wrap_with_kek(raw_kek, &aad, dek)?;
        self.entries.push(KeyslotEntry {
            slot_id,
            data: KeyslotEntryData::RawKey256 {
                key_id,
                wrap_nonce,
                wrapped_dek,
            },
        });
        Ok(slot_id)
    }

    fn build_kem_entry(
        &mut self,
        slot_id: u16,
        dek: &EncryptionKey,
        recipient_key_id: [u8; 16],
        wrapper: &dyn KemWrapper,
    ) -> Result<u16, EncryptionError> {
        let (kem_ciphertext, kek) = wrapper.encapsulate()?;
        if kem_ciphertext.len() != XWING_CIPHERTEXT_LEN {
            return Err(EncryptionError::EncryptionFailed);
        }
        let ct_digest = blake2b_256(&kem_ciphertext);
        let aad = xwing_slot_aad(slot_id, &recipient_key_id, &ct_digest);
        let (wrap_nonce, wrapped_dek) = wrap_with_kek(&kek, &aad, dek)?;
        self.entries.push(KeyslotEntry {
            slot_id,
            data: KeyslotEntryData::XWingMlKem768X25519 {
                recipient_key_id,
                kem_ciphertext,
                wrap_nonce,
                wrapped_dek,
            },
        });
        Ok(slot_id)
    }

    /// Appends a new Argon2id password slot wrapping `dek` and updates `table_mac`.
    pub fn add_password_slot(
        &mut self,
        dek: &EncryptionKey,
        sb: &SuperBlock,
        password: &str,
        params: Argon2Params,
    ) -> Result<u16, EncryptionError> {
        self.check_capacity_for(ARGON2_PAYLOAD_LEN)?;
        let slot_id = self.next_slot_id()?;
        self.build_password_entry(slot_id, dek, password, params)?;
        self.recompute_mac(dek, sb);
        Ok(slot_id)
    }

    /// Appends a raw 256-bit key/recovery slot wrapping `dek` and updates `table_mac`.
    pub fn add_raw_key_slot(
        &mut self,
        dek: &EncryptionKey,
        sb: &SuperBlock,
        key_id: [u8; 16],
        raw_kek: &[u8; 32],
    ) -> Result<u16, EncryptionError> {
        self.check_capacity_for(RAWKEY_PAYLOAD_LEN)?;
        let slot_id = self.next_slot_id()?;
        self.build_raw_key_entry(slot_id, dek, key_id, raw_kek)?;
        self.recompute_mac(dek, sb);
        Ok(slot_id)
    }

    /// Appends an X-Wing hybrid post-quantum KEM slot wrapping `dek` and updates `table_mac`.
    pub fn add_kem_slot(
        &mut self,
        dek: &EncryptionKey,
        sb: &SuperBlock,
        recipient_key_id: [u8; 16],
        wrapper: &dyn KemWrapper,
    ) -> Result<u16, EncryptionError> {
        self.check_capacity_for(XWING_PAYLOAD_LEN)?;
        let slot_id = self.next_slot_id()?;
        self.build_kem_entry(slot_id, dek, recipient_key_id, wrapper)?;
        self.recompute_mac(dek, sb);
        Ok(slot_id)
    }

    /// Replaces the first password slot matching `old_password` with a fresh salt, nonce,
    /// and `new_params` wrapping the same `dek`, leaving all other slots intact.
    pub fn replace_password_slot(
        &mut self,
        dek: &EncryptionKey,
        sb: &SuperBlock,
        old_password: &str,
        new_password: &str,
        new_params: Argon2Params,
    ) -> Result<u16, EncryptionError> {
        let mut target_idx = None;
        for (idx, entry) in self.entries.iter().enumerate() {
            if let KeyslotEntryData::Argon2idPassword {
                salt,
                params,
                wrap_nonce,
                wrapped_dek,
            } = &entry.data
                && let Ok(kek) = params.derive_kek(old_password, salt)
            {
                let aad = argon2_slot_aad(entry.slot_id, salt, *params);
                if let Ok(candidate) = unwrap_with_kek(&kek, wrap_nonce, &aad, wrapped_dek)
                    && ct_eq_slice(candidate.as_bytes(), dek.as_bytes())
                {
                    target_idx = Some(idx);
                    break;
                }
            }
        }
        let idx = target_idx.ok_or(EncryptionError::DecryptionFailed)?;
        let slot_id = self.entries[idx].slot_id;
        let new_salt = random_bytes::<16>();
        let new_kek = new_params.derive_kek(new_password, &new_salt)?;
        let new_aad = argon2_slot_aad(slot_id, &new_salt, new_params);
        let (new_nonce, new_wrapped) = wrap_with_kek(&new_kek, &new_aad, dek)?;

        let mut replacement = KeyslotEntry {
            slot_id,
            data: KeyslotEntryData::Argon2idPassword {
                salt: new_salt,
                params: new_params,
                wrap_nonce: new_nonce,
                wrapped_dek: new_wrapped,
            },
        };
        std::mem::swap(&mut self.entries[idx], &mut replacement);
        replacement.zeroize();
        self.recompute_mac(dek, sb);
        Ok(slot_id)
    }

    /// Removes `slot_id` (refusing to remove the last remaining keyslot) and updates `table_mac`.
    pub fn remove_slot(
        &mut self,
        dek: &EncryptionKey,
        sb: &SuperBlock,
        slot_id: u16,
    ) -> Result<(), EncryptionError> {
        if self.entries.len() <= 1 {
            return Err(EncryptionError::InvalidKey);
        }
        let pos = self
            .entries
            .iter()
            .position(|e| e.slot_id == slot_id)
            .ok_or(EncryptionError::InvalidKey)?;
        let mut removed = self.entries.remove(pos);
        removed.zeroize();
        self.recompute_mac(dek, sb);
        Ok(())
    }

    /// Attempts to unwrap the DEK from any Argon2id password slot matching `password`.
    pub fn unwrap_dek_with_password(&self, password: &str) -> Result<EncryptionKey, EncryptionError> {
        self.unwrap_dek_with_password_bounded(password, u64::MAX)
    }

    /// Attempts to unwrap the DEK from any Argon2id password slot matching `password`,
    /// enforcing a cumulative `sum(m_cost_kib * t_cost) <= max_total_mem_iter_kib` DoS budget.
    pub fn unwrap_dek_with_password_bounded(
        &self,
        password: &str,
        max_total_mem_iter_kib: u64,
    ) -> Result<EncryptionKey, EncryptionError> {
        let mut accum_work_kib = 0u64;
        for entry in &self.entries {
            if let KeyslotEntryData::Argon2idPassword {
                salt,
                params,
                wrap_nonce,
                wrapped_dek,
            } = &entry.data
            {
                let slot_work = (params.m_cost_kib as u64).saturating_mul(params.t_cost as u64);
                accum_work_kib = accum_work_kib.saturating_add(slot_work);
                if accum_work_kib > max_total_mem_iter_kib {
                    return Err(EncryptionError::KeyDerivationFailed);
                }
                let Ok(kek) = params.derive_kek(password, salt) else {
                    continue;
                };
                let aad = argon2_slot_aad(entry.slot_id, salt, *params);
                if let Ok(dek) = unwrap_with_kek(&kek, wrap_nonce, &aad, wrapped_dek) {
                    return Ok(dek);
                }
            }
        }
        Err(EncryptionError::DecryptionFailed)
    }

    /// Attempts to unwrap the DEK from any raw 256-bit key slot matching `raw_kek`.
    pub fn unwrap_dek_with_raw_key(
        &self,
        raw_kek: &[u8; 32],
    ) -> Result<EncryptionKey, EncryptionError> {
        for entry in &self.entries {
            if let KeyslotEntryData::RawKey256 {
                key_id,
                wrap_nonce,
                wrapped_dek,
            } = &entry.data
            {
                let aad = raw_key_slot_aad(entry.slot_id, key_id);
                if let Ok(dek) = unwrap_with_kek(raw_kek, wrap_nonce, &aad, wrapped_dek) {
                    return Ok(dek);
                }
            }
        }
        Err(EncryptionError::DecryptionFailed)
    }

    /// Attempts to unwrap the DEK from an X-Wing KEM slot matching `unwrapper`.
    pub fn unwrap_dek_with_kem(
        &self,
        unwrapper: &dyn KemUnwrapper,
    ) -> Result<EncryptionKey, EncryptionError> {
        let target_id = unwrapper.recipient_key_id();
        for entry in &self.entries {
            if let KeyslotEntryData::XWingMlKem768X25519 {
                recipient_key_id,
                kem_ciphertext,
                wrap_nonce,
                wrapped_dek,
            } = &entry.data
                && ct_eq_slice(recipient_key_id, target_id)
                && let Ok(kek) = unwrapper.decapsulate(kem_ciphertext)
            {
                let ct_digest = blake2b_256(kem_ciphertext);
                let aad = xwing_slot_aad(entry.slot_id, recipient_key_id, &ct_digest);
                if let Ok(dek) = unwrap_with_kek(&kek, wrap_nonce, &aad, wrapped_dek) {
                    return Ok(dek);
                }
            }
        }
        Err(EncryptionError::DecryptionFailed)
    }

    /// Returns metadata for all configured keyslots without exposing secrets.
    pub fn list_info(&self) -> Vec<KeyslotInfo> {
        self.entries.iter().map(KeyslotEntry::info).collect()
    }

    fn compute_mac_bytes(&self, dek: &EncryptionKey, sb: &SuperBlock) -> [u8; 32] {
        let mut slots_buf = Vec::with_capacity(self.encoded_bytes_len());
        let used_bytes = self.encoded_bytes_len() as u16;
        let mut hdr16 = [0u8; 16];
        hdr16[0..8].copy_from_slice(&KEYSLOT_MAGIC);
        hdr16[8..10].copy_from_slice(&KEYSLOT_VERSION.to_le_bytes());
        hdr16[10..12].copy_from_slice(&0u16.to_le_bytes());
        hdr16[12] = self.entries.len() as u8;
        hdr16[13] = 0;
        hdr16[14..16].copy_from_slice(&used_bytes.to_le_bytes());
        for entry in &self.entries {
            entry.encode_payload(&mut slots_buf);
        }

        let mut hasher = Blake2b512::new();
        hasher.update(b"OIFS-KEYSLOT-TABLE-MAC-V1");
        hasher.update(dek.keyslot_mac_key());
        hasher.update(sb.header_mac_canonical_bytes());
        hasher.update(hdr16);
        hasher.update(&slots_buf);
        let mut digest = hasher.finalize_reset();
        let mut mac = [0u8; 32];
        mac.copy_from_slice(&digest[..32]);
        digest.zeroize();
        if mac == [0u8; 32] {
            mac[0] = 1;
        }
        mac
    }

    /// Recomputes `table_mac` binding `SuperBlock` fields and all keyslot TLVs under `dek`.
    pub fn recompute_mac(&mut self, dek: &EncryptionKey, sb: &SuperBlock) {
        self.table_mac = self.compute_mac_bytes(dek, sb);
    }

    /// Verifies `table_mac` in constant time against `dek` and `sb`.
    pub fn verify_mac(&self, dek: &EncryptionKey, sb: &SuperBlock) -> bool {
        if self.table_mac == [0u8; 32] {
            return false;
        }
        let expected = self.compute_mac_bytes(dek, sb);
        ct_eq_slice(&expected, &self.table_mac)
    }

    /// Encodes the compact keyslot table (`[0..used_bytes)`) for IPC challenge transport.
    pub fn encode_compact(&self) -> Result<Vec<u8>, EncryptionError> {
        if self.entries.is_empty() || self.entries.len() > MAX_KEYSLOTS {
            return Err(EncryptionError::EncryptionFailed);
        }
        let used = self.encoded_bytes_len();
        if used > KEYSLOT_REGION_LEN {
            return Err(EncryptionError::EncryptionFailed);
        }
        let mut out = Vec::with_capacity(used);
        out.extend_from_slice(&KEYSLOT_MAGIC);
        out.extend_from_slice(&KEYSLOT_VERSION.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.push(self.entries.len() as u8);
        out.push(0);
        out.extend_from_slice(&(used as u16).to_le_bytes());
        out.extend_from_slice(&self.table_mac);
        debug_assert_eq!(out.len(), KEYSLOT_HEADER_LEN);
        for entry in &self.entries {
            entry.encode_payload(&mut out);
        }
        Ok(out)
    }

    /// Encodes the keyslot table into a zero-padded 3,840-byte Block 0 keyslot region.
    pub fn encode_into_region(&self) -> Result<[u8; KEYSLOT_REGION_LEN], EncryptionError> {
        let compact = self.encode_compact()?;
        let mut region = [0u8; KEYSLOT_REGION_LEN];
        region[..compact.len()].copy_from_slice(&compact);
        Ok(region)
    }

    /// Decodes an optional Block 0 `[256..4096)` keyslot region from a full 4096-byte Block 0.
    pub fn decode_from_block0(block0: &[u8]) -> Result<Option<Self>, &'static str> {
        if block0.len() < BLOCK_SIZE {
            return Err("Block 0 buffer too short for keyslot region");
        }
        Self::decode_from_region(&block0[KEYSLOT_BLOCK_OFFSET..BLOCK_SIZE])
    }

    /// Decodes a Keyslot table from a region slice (`>= 48` bytes).
    ///
    /// Returns `Ok(None)` iff the entire region is zero-filled (legacy direct-KDF format).
    /// Rejects non-zero corrupt magic, invalid bounds, duplicate slot IDs, or non-zero padding.
    pub fn decode_from_region(region: &[u8]) -> Result<Option<Self>, &'static str> {
        let Some((slot_count, used_bytes)) = parse_keyslot_header(region)? else {
            return Ok(None);
        };
        let mut table_mac = [0u8; 32];
        table_mac.copy_from_slice(&region[16..48]);

        let mut cursor = KEYSLOT_HEADER_LEN;
        let mut entries = Vec::with_capacity(slot_count);
        for _ in 0..slot_count {
            if cursor + KEYSLOT_TLV_PREFIX_LEN > used_bytes {
                return Err("Truncated keyslot TLV header");
            }
            let slot_id = u16::from_le_bytes([region[cursor], region[cursor + 1]]);
            if entries.iter().any(|e: &KeyslotEntry| e.slot_id == slot_id) {
                return Err("Duplicate keyslot ID");
            }
            let payload_len =
                u16::from_le_bytes([region[cursor + 4], region[cursor + 5]]) as usize;
            let (kind, payload_start) = validate_tlv_frame(
                cursor,
                used_bytes,
                region[cursor + 2],
                region[cursor + 3],
                payload_len,
            )?;
            let payload_end = payload_start + payload_len;
            let p = &region[payload_start..payload_end];
            let data = match kind {
                KeyslotKind::Argon2idPassword => {
                    let mut salt = [0u8; 16];
                    salt.copy_from_slice(&p[0..16]);
                    let params = Argon2Params {
                        m_cost_kib: u32::from_le_bytes(p[16..20].try_into().unwrap()),
                        t_cost: u32::from_le_bytes(p[20..24].try_into().unwrap()),
                        p_cost: u32::from_le_bytes(p[24..28].try_into().unwrap()),
                    };
                    params.validate()?;
                    let mut wrap_nonce = [0u8; 24];
                    wrap_nonce.copy_from_slice(&p[28..52]);
                    let mut wrapped_dek = [0u8; 48];
                    wrapped_dek.copy_from_slice(&p[52..100]);
                    KeyslotEntryData::Argon2idPassword {
                        salt,
                        params,
                        wrap_nonce,
                        wrapped_dek,
                    }
                }
                KeyslotKind::RawKey256 => {
                    let mut key_id = [0u8; 16];
                    key_id.copy_from_slice(&p[0..16]);
                    let mut wrap_nonce = [0u8; 24];
                    wrap_nonce.copy_from_slice(&p[16..40]);
                    let mut wrapped_dek = [0u8; 48];
                    wrapped_dek.copy_from_slice(&p[40..88]);
                    KeyslotEntryData::RawKey256 {
                        key_id,
                        wrap_nonce,
                        wrapped_dek,
                    }
                }
                KeyslotKind::XWingMlKem768X25519 => {
                    let mut recipient_key_id = [0u8; 16];
                    recipient_key_id.copy_from_slice(&p[0..16]);
                    let kem_ciphertext = p[16..16 + XWING_CIPHERTEXT_LEN].to_vec();
                    let mut wrap_nonce = [0u8; 24];
                    wrap_nonce.copy_from_slice(
                        &p[16 + XWING_CIPHERTEXT_LEN..40 + XWING_CIPHERTEXT_LEN],
                    );
                    let mut wrapped_dek = [0u8; 48];
                    wrapped_dek.copy_from_slice(
                        &p[40 + XWING_CIPHERTEXT_LEN..88 + XWING_CIPHERTEXT_LEN],
                    );
                    KeyslotEntryData::XWingMlKem768X25519 {
                        recipient_key_id,
                        kem_ciphertext,
                        wrap_nonce,
                        wrapped_dek,
                    }
                }
            };
            entries.push(KeyslotEntry { slot_id, data });
            cursor = payload_end;
        }

        if cursor != used_bytes {
            return Err("Keyslot table trailing bytes inside used_bytes");
        }
        if region[used_bytes..].iter().any(|&b| b != 0) {
            return Err("Non-zero padding after keyslot table");
        }

        Ok(Some(Self { entries, table_mac }))
    }
}

/// Validates and decodes the 48-byte Keyslot table header (`Ok(None)` iff zeroed legacy region).
fn parse_keyslot_header(region: &[u8]) -> Result<Option<(usize, usize)>, &'static str> {
    if region.len() < KEYSLOT_HEADER_LEN || region.len() > KEYSLOT_REGION_LEN {
        return Err("Invalid keyslot region length");
    }
    if region[0..8] == [0u8; 8] {
        if region.iter().any(|&b| b != 0) {
            return Err("Corrupted keyslot region with zeroed magic and non-zero payload");
        }
        return Ok(None);
    }
    if region[0..8] != KEYSLOT_MAGIC {
        return Err("Invalid keyslot table magic");
    }
    let version = u16::from_le_bytes([region[8], region[9]]);
    if version != KEYSLOT_VERSION {
        return Err("Unsupported keyslot table version");
    }
    let flags = u16::from_le_bytes([region[10], region[11]]);
    if flags != 0 {
        return Err("Unsupported keyslot table flags");
    }
    let slot_count = region[12] as usize;
    if slot_count == 0 || slot_count > MAX_KEYSLOTS {
        return Err("Invalid keyslot count");
    }
    if region[13] != 0 {
        return Err("Non-zero reserved byte in keyslot header");
    }
    let used_bytes = u16::from_le_bytes([region[14], region[15]]) as usize;
    if used_bytes < KEYSLOT_HEADER_LEN || used_bytes > region.len() {
        return Err("Keyslot table used_bytes out of bounds");
    }
    if region[16..48] == [0u8; 32] {
        return Err("Keyslot table missing authentication MAC");
    }
    Ok(Some((slot_count, used_bytes)))
}

/// Validates a single TLV prefix and checks its payload span stays within `used_bytes`.
#[inline]
fn validate_tlv_frame(
    cursor: usize,
    used_bytes: usize,
    kind_raw: u8,
    slot_flags: u8,
    payload_len: usize,
) -> Result<(KeyslotKind, usize), &'static str> {
    if used_bytes > KEYSLOT_REGION_LEN || cursor > used_bytes {
        return Err("Keyslot cursor out of bounds");
    }
    let payload_start = cursor
        .checked_add(KEYSLOT_TLV_PREFIX_LEN)
        .filter(|&end| end <= used_bytes)
        .ok_or("Truncated keyslot TLV header")?;
    let kind = KeyslotKind::from_u8(kind_raw).ok_or("Unknown keyslot entry kind")?;
    if slot_flags != 0 {
        return Err("Unsupported keyslot entry flags");
    }
    let expected_len = match kind {
        KeyslotKind::Argon2idPassword => ARGON2_PAYLOAD_LEN,
        KeyslotKind::RawKey256 => RAWKEY_PAYLOAD_LEN,
        KeyslotKind::XWingMlKem768X25519 => XWING_PAYLOAD_LEN,
    };
    if payload_len != expected_len {
        return Err(match kind {
            KeyslotKind::Argon2idPassword => "Invalid Argon2id keyslot payload length",
            KeyslotKind::RawKey256 => "Invalid raw-key keyslot payload length",
            KeyslotKind::XWingMlKem768X25519 => "Invalid X-Wing keyslot payload length",
        });
    }
    let payload_end = payload_start
        .checked_add(payload_len)
        .filter(|&end| end <= used_bytes)
        .ok_or("Truncated keyslot TLV payload")?;
    debug_assert!(payload_end <= KEYSLOT_REGION_LEN);
    Ok((kind, payload_start))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::encryption::{
        ENCRYPTION_SCHEME_AES256_GCM_V3, compute_superblock_mac, generate_random_key,
    };

    fn test_enc_sb(dek: &EncryptionKey) -> SuperBlock {
        let mut sb = SuperBlock::new_v3(2560, false);
        sb.encrypted = true;
        sb.encryption_salt = [0x24u8; 16];
        sb.encryption_version = ENCRYPTION_SCHEME_AES256_GCM_V3;
        sb.header_mac = compute_superblock_mac(dek, &sb);
        sb
    }

    struct MockXWingKem {
        recipient_id: [u8; 16],
        shared: [u8; 32],
    }

    impl KemWrapper for MockXWingKem {
        fn encapsulate(&self) -> Result<(Vec<u8>, Zeroizing<[u8; 32]>), EncryptionError> {
            let mut ct = vec![0x42u8; XWING_CIPHERTEXT_LEN];
            ct[0..16].copy_from_slice(&self.recipient_id);
            Ok((ct, Zeroizing::new(self.shared)))
        }
    }

    impl KemUnwrapper for MockXWingKem {
        fn recipient_key_id(&self) -> &[u8; 16] {
            &self.recipient_id
        }

        fn decapsulate(&self, ciphertext: &[u8]) -> Result<Zeroizing<[u8; 32]>, EncryptionError> {
            if ciphertext.len() != XWING_CIPHERTEXT_LEN || ciphertext[0..16] != self.recipient_id {
                return Err(EncryptionError::DecryptionFailed);
            }
            // Also verify 1-bit ciphertext integrity simulation
            if ciphertext[16..].iter().any(|&b| b != 0x42) {
                return Err(EncryptionError::DecryptionFailed);
            }
            Ok(Zeroizing::new(self.shared))
        }
    }

    #[test]
    fn test_keyslot_password_rawkey_and_xwing_roundtrip_plus_tamper_guards() {
        let dek = generate_random_key();
        let sb = test_enc_sb(&dek);
        let custom_params = Argon2Params::new(4096, 2, 2).unwrap();

        let mut table =
            KeyslotTable::new_with_password(&dek, &sb, "primary-pw", custom_params).unwrap();
        let raw_kek = [0x88u8; 32];
        let raw_id = [0x11u8; 16];
        let raw_slot = table.add_raw_key_slot(&dek, &sb, raw_id, &raw_kek).unwrap();

        let mock_xwing = MockXWingKem {
            recipient_id: [0x99u8; 16],
            shared: [0x77u8; 32],
        };
        let kem_slot = table
            .add_kem_slot(&dek, &sb, mock_xwing.recipient_id, &mock_xwing)
            .unwrap();

        let region = table.encode_into_region().unwrap();
        let decoded = KeyslotTable::decode_from_region(&region)
            .unwrap()
            .expect("must decode table");
        assert!(decoded.verify_mac(&dek, &sb));
        assert_eq!(decoded.list_info().len(), 3);
        assert_eq!(
            decoded.list_info()[0].argon2_params,
            Some(custom_params)
        );
        assert_eq!(
            decoded.list_info()[2].kind,
            KeyslotKind::XWingMlKem768X25519
        );

        assert_eq!(
            decoded
                .unwrap_dek_with_password("primary-pw")
                .unwrap()
                .as_bytes(),
            dek.as_bytes()
        );
        assert!(decoded.unwrap_dek_with_password("wrong-pw").is_err());
        assert_eq!(
            decoded.unwrap_dek_with_raw_key(&raw_kek).unwrap().as_bytes(),
            dek.as_bytes()
        );
        assert_eq!(
            decoded.unwrap_dek_with_kem(&mock_xwing).unwrap().as_bytes(),
            dek.as_bytes()
        );

        // Removing slots zeroes tail padding and refuses removing the final slot.
        table.remove_slot(&dek, &sb, kem_slot).unwrap();
        let shrunk_region = table.encode_into_region().unwrap();
        let used = u16::from_le_bytes([shrunk_region[14], shrunk_region[15]]) as usize;
        assert!(shrunk_region[used..].iter().all(|&b| b == 0));

        table.remove_slot(&dek, &sb, raw_slot).unwrap();
        assert!(table.remove_slot(&dek, &sb, 0).is_err());

        // Single-bit tamper inside table_mac or Argon2 params fails MAC verification.
        let mut tampered_region = region;
        tampered_region[20] ^= 0x01;
        let tampered = KeyslotTable::decode_from_region(&tampered_region)
            .unwrap()
            .unwrap();
        assert!(!tampered.verify_mac(&dek, &sb));

        // Zeroed magic with non-zero trailing payload is rejected cleanly.
        let mut bad_zero = [0u8; KEYSLOT_REGION_LEN];
        bad_zero[128] = 1;
        assert!(KeyslotTable::decode_from_region(&bad_zero).is_err());
        assert!(
            KeyslotTable::decode_from_region(&[0u8; KEYSLOT_REGION_LEN])
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn test_argon2_params_validation_bounds() {
        assert!(Argon2Params::new(0, 3, 4).is_err());
        assert!(Argon2Params::new(16, 3, 4).is_err()); // 16 < 8 * 4
        assert!(Argon2Params::new(32, 3, 4).is_ok());
        assert!(Argon2Params::new(MAX_ARGON2_M_COST_KIB + 1, 1, 1).is_err());
        assert!(Argon2Params::new(1024, 0, 1).is_err());
        assert!(Argon2Params::new(1024, MAX_ARGON2_T_COST + 1, 1).is_err());
        assert!(Argon2Params::new(1024, 1, 0).is_err());
        assert!(Argon2Params::new(1024, 1, MAX_ARGON2_P_COST + 1).is_err());
    }
}

#[cfg(kani)]
mod verification {
    use super::*;

    #[kani::proof]
    fn proof_argon2_params_validation_bounds() {
        let m: u32 = kani::any();
        let t: u32 = kani::any();
        let p: u32 = kani::any();
        let res = Argon2Params::new(m, t, p);
        let expected_ok = (MIN_ARGON2_M_COST_KIB..=MAX_ARGON2_M_COST_KIB).contains(&m)
            && (MIN_ARGON2_T_COST..=MAX_ARGON2_T_COST).contains(&t)
            && (MIN_ARGON2_P_COST..=MAX_ARGON2_P_COST).contains(&p)
            && m >= p.saturating_mul(8);
        assert_eq!(res.is_ok(), expected_ok);
    }

    #[kani::proof]
    #[kani::unwind(56)]
    fn proof_keyslot_header_and_tlv_bounds_panic_free() {
        let buf: [u8; 52] = kani::any();
        let len: usize = kani::any();
        kani::assume(len <= buf.len());
        match parse_keyslot_header(&buf[..len]) {
            Err(_) => {
                if len < KEYSLOT_HEADER_LEN {
                    // Shorter slices must always error.
                }
            }
            Ok(None) => {
                assert!(len >= KEYSLOT_HEADER_LEN);
                assert!(buf[..len].iter().all(|&b| b == 0));
            }
            Ok(Some((slot_count, used_bytes))) => {
                assert!(slot_count >= 1 && slot_count <= MAX_KEYSLOTS);
                assert!(used_bytes >= KEYSLOT_HEADER_LEN && used_bytes <= len);
            }
        }

        let cursor: usize = kani::any();
        let used_bytes: usize = kani::any();
        let kind_raw: u8 = kani::any();
        let slot_flags: u8 = kani::any();
        let payload_len: u16 = kani::any();
        if let Ok((_, payload_start)) =
            validate_tlv_frame(cursor, used_bytes, kind_raw, slot_flags, payload_len as usize)
        {
            assert!(used_bytes <= KEYSLOT_REGION_LEN);
            assert_eq!(payload_start, cursor + KEYSLOT_TLV_PREFIX_LEN);
            assert!(payload_start + (payload_len as usize) <= used_bytes);
        }
    }

    #[kani::proof]
    fn proof_keyslot_slot_aad_domain_separation_and_injectivity() {
        let id_a: u16 = kani::any();
        let id_b: u16 = kani::any();
        let salt: [u8; 16] = kani::any();
        let kid: [u8; 16] = kani::any();
        let digest: [u8; 32] = kani::any();
        let params = Argon2Params::default();

        let a_pw = argon2_slot_aad(id_a, &salt, params);
        let b_pw = argon2_slot_aad(id_b, &salt, params);
        let a_raw = raw_key_slot_aad(id_a, &kid);
        let a_xwing = xwing_slot_aad(id_a, &kid, &digest);

        assert_ne!(a_pw[16], a_raw[16]);
        assert_ne!(a_pw[16], a_xwing[16]);
        assert_ne!(a_raw[16], a_xwing[16]);
        assert_eq!(a_pw == b_pw, id_a == id_b);
    }
}
