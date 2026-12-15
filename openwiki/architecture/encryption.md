---
type: "Reference"
title: "Encryption & Key Hierarchy"
description: "Argon2id KDF, BLAKE2b-512 subkeys, XChaCha20-Poly1305 and C2SP XAES-256-GCM AEAD for data, 192-bit SIV and AES-256-GCM-SIV for filenames, and key management."
tags: ["encryption", "cryptography", "security", "argon2id", "xchacha20-poly1305", "xaes-256-gcm", "aes-256-gcm-siv", "siv", "blake2b", "ipc"]
verified:
  - by: openwiki/0.9.0
    at: 2026-12-15T15:14:14.331Z
sources:
  - id: openwiki-source-01ceb1b2a92015c2306721dc
    resource: repo://src/disk/chunked.rs
  - id: openwiki-source-88657ea41344918d5e874716
    resource: repo://src/encryption.rs
  - id: openwiki-source-bc305a37042018e1ebd6d860
    resource: repo://src/inode.rs
  - id: openwiki-source-ef0afc6eaf5c925c9975314d
    resource: repo://src/ipc.rs
  - id: openwiki-source-ff3c4fb65b984fb93a3255ec
    resource: repo://src/superblock.rs
generated: { by: "openwiki/0.9.0", at: "2026-12-15T15:14:14.331Z" }
---

## Responsibility and ownership

The encryption subsystem (`src/encryption.rs`) provides cryptographic privacy and authenticated integrity for stored files, directory entries, and on-disk metadata. It isolates cryptographic primitives into clean layers:

1. **Key Management and Hygiene**: Passphrase hashing with Argon2id, master-key-to-subkey derivation via BLAKE2b domain separation, and automatic secret erasure via `ZeroizeOnDrop` ([`EncryptionKey`](repo://src/encryption.rs#L50-L111)).
2. **File Payload AEAD**: Authenticated payload confidentiality via [`encrypt_data`](repo://src/encryption.rs#L487-L516) / [`decrypt_data`](repo://src/encryption.rs#L518-L542) and in-place variants, supporting both XChaCha20-Poly1305 (v2) and C2SP XAES-256-GCM (v3).
3. **Seekable Chunk AEAD**: Context-bound encryption for 64 KiB seekable chunks with AAD binding `inode_id`, `chunk_idx`, and `flags` ([`chunk_aad_stack`](repo://src/encryption.rs#L811-L828)), with batch encryption optimization ([`PrecomputedBatchAead`](repo://src/encryption.rs#L578-L640)).
4. **Deterministic Filename Privacy**: Two constructions:
   - v2: SIV using BLAKE2b-512 synthetic nonce + XChaCha20-Poly1305 AEAD, parent inode bound in AAD ([`encrypt_filename`](repo://src/encryption.rs#L1137-L1221), [`decrypt_filename_authenticated`](repo://src/encryption.rs#L1320-L1480)).
   - v3: RFC 8452 AES-256-GCM-SIV with `parent_inode` bound in both nonce (`"OFN3" || parent_inode`) and AAD ([`encrypt_filename_for_scheme`](repo://src/encryption.rs#L1223-L1318)).
5. **IPC Authentication**: Dedicated subkey (`ipc_auth_key`) for challenge-response mutual authentication using keyed BLAKE2b-MAC over a transcript with direction byte, client/server nonces, and filesystem salt.
6. **Superblock Integrity**: Dedicated subkey (`superblock_mac_key`) for BLAKE2b-MAC over superblock canonical bytes, preventing downgrade and parameter tampering.
7. **Keyslot Table Integrity**: Dedicated subkey (`keyslot_mac_key`) for BLAKE2b-MAC over the Block 0 keyslot region, binding all KEK-wrapped DEK slots to the superblock.
8. **O(1) Password Change via Keyslot Re-encryption**: Replace a single password slot in the Keyslot table without re-encrypting file data, using the stable DEK and a new KEK derived from the new password ([`replace_password_slot`](repo://src/keyslot.rs#L430-L457)).

```mermaid
flowchart TD
    %% Key derivation hierarchy
    MasterKey["Master Key (256-bit)\nArgon2id(m=64MiB, t=3, p=4)\nor externally supplied"]
    derive["derive_subkey(master, context)\nBLAKE2b-512\n'OIFS-BLAKE2B-SUBKEY-KDF-V2' || len(context) || context || master"]
    PayloadKey["payload_key\nKDF_CONTEXT_PAYLOAD\n'oifs.kdf.v2.payload.xchacha20poly1305'\n→ XChaCha20-Poly1305 file & chunk payloads (v2)"]
    FilenameSIVKey["filename_siv_key\nKDF_CONTEXT_FILENAME_SIV\n'oifs.kdf.v2.filename.siv.blake2b'\n→ BLAKE2b-512 synthetic nonce for SIV (v2)"]
    FilenameCipherKey["filename_cipher_key\nKDF_CONTEXT_FILENAME_CIPHER\n'oifs.kdf.v2.filename.aead.xchacha20poly1305'\n→ XChaCha20-Poly1305 filename AEAD (v2)"]
    IPCAuthKey["ipc_auth_key\nKDF_CONTEXT_IPC_AUTH\n'oifs.kdf.v2.ipc.auth.blake2b'\n→ BLAKE2b IPC challenge-response"]
    AESPayloadKey["aes_payload_key\nKDF_CONTEXT_PAYLOAD_XAES256GCM\n'oifs.kdf.v3.payload.xaes256gcm'\n→ C2SP XAES-256-GCM payloads (v3)"]
    AESFilenameKey["aes_filename_key\nKDF_CONTEXT_FILENAME_AES256GCMSIV\n'oifs.kdf.v3.filename.aes256gcmsiv'\n→ AES-256-GCM-SIV filenames (v3)"]
    SB_MAC_Key["superblock_mac_key\nKDF_CONTEXT_SUPERBLOCK_MAC\n'oifs.kdf.v3.superblock.mac.blake2b'\n→ Superblock anti-downgrade MAC"]
    KS_MAC_Key["keyslot_mac_key\nKDF_CONTEXT_KEYSLOT_MAC\n'oifs.kdf.v4.keyslot.mac.blake2b'\n→ Keyslot table MAC"]
    KS_Wrap_Key["keyslot_wrap_key\nKDF_CONTEXT_KEYSLOT_WRAP\n'oifs.kdf.v4.keyslot.wrap.xaes256gcm'\n→ KEK→DEK wrap (C2SP XAES-256-GCM)"]

    MasterKey --> derive
    derive --> PayloadKey
    derive --> FilenameSIVKey
    derive --> FilenameCipherKey
    derive --> IPCAuthKey
    derive --> AESPayloadKey
    derive --> AESFilenameKey
    derive --> SB_MAC_Key
    derive --> KS_MAC_Key
    derive --> KS_Wrap_Key
```

**Figure**: Encryption key hierarchy — a single 256-bit master key produces nine domain-separated 256-bit subkeys via BLAKE2b-512. The master key is never used directly for any cryptographic operation. Pre-expanded AES-256 key schedules (`aes_payload_cipher`, `aes_payload_k1`, `aes_filename_cipher`) are derived once at `EncryptionKey` construction for v3 performance.

## Key derivation and memory hygiene

### Memory hygiene with ZeroizeOnDrop

[`EncryptionKey`](repo://src/encryption.rs#L50-L111) wraps the master key and all nine subkeys plus pre-expanded AES state with `zeroize` macros:

```rust
#[derive(Clone)]
pub struct EncryptionKey {
    /// Master 256-bit key derived from Argon2id (or supplied directly)
    key: [u8; 32],
    /// v2: Domain-separated 256-bit subkey for file and seekable-chunk XChaCha20-Poly1305 payloads
    payload_key: [u8; 32],
    /// v2: Domain-separated 256-bit subkey for filename SIV BLAKE2b-512 synthetic nonce derivation
    filename_siv_key: [u8; 32],
    /// v2: Domain-separated 256-bit subkey for filename XChaCha20-Poly1305 AEAD encryption
    filename_cipher_key: [u8; 32],
    /// v3: Domain-separated 256-bit subkey for file and chunk C2SP XAES-256-GCM payloads
    aes_payload_key: [u8; 32],
    /// Pre-expanded AES-256 cipher schedule for C2SP XAES-256-GCM subkey derivation
    aes_payload_cipher: Aes256,
    /// Precomputed C2SP XAES-256-GCM CMAC doubling constant K1 for aes_payload_key
    aes_payload_k1: [u8; 16],
    /// v3: Domain-separated 256-bit subkey for filename RFC 8452 AES-256-GCM-SIV encryption
    aes_filename_key: [u8; 32],
    /// Pre-expanded AES-256-GCM-SIV cipher instance for deterministic v3 filenames
    aes_filename_cipher: Aes256GcmSiv,
    /// Domain separation label: see [`KDF_CONTEXT_IPC_AUTH`].
    /// Domain-separated 256-bit subkey for IPC challenge-response authentication
    ipc_auth_key: [u8; 32],
    /// Domain-separated 256-bit subkey for `SuperBlock::header_mac` anti-downgrade MAC
    superblock_mac_key: [u8; 32],
    /// Domain-separated 256-bit subkey for Block 0 `KeyslotTable::table_mac` integrity authentication
    keyslot_mac_key: [u8; 32],
}
```

- When an `EncryptionKey` instance goes out of scope, `ZeroizeOnDrop` automatically executes volatile memory zeroization on all key arrays and pre-expanded state.
- `Aes256` and `Aes256GcmSiv` implement `ZeroizeOnDrop` upstream, scrubbing their expanded round-key schedules.
- Stack buffers used during key derivation (e.g., Argon2id output, intermediate MACs) are wrapped in `Zeroizing` or manually `.zeroize()`'d before returning.

### Argon2id parameters

The default password KDF uses RFC 9106 / OWASP recommended parameters:

| Parameter | Constant | Value | Rationale |
|-----------|----------|-------|-----------|
| Memory cost | `ARGON2_M_COST_KIB` | 65,536 KiB (64 MiB) | Limits ASIC/GPU parallelism |
| Time cost | `ARGON2_T_COST` | 3 iterations | Sequential work factor |
| Parallelism | `ARGON2_P_COST` | 4 lanes | Utilizes 4 CPU cores |

Custom parameters may be persisted per keyslot ([`Argon2Params`](repo://src/keyslot.rs#L24-L54)), validated against safety bounds (`m_cost_kib >= 8 * p_cost`, `m_cost_kib ≤ 1 GiB`, `t_cost ≤ 32`, `p_cost ≤ 16`).

### BLAKE2b-512 domain-separated subkey derivation

```rust
pub fn derive_subkey(master_key: &[u8; 32], context: &[u8]) -> [u8; 32] {
    let mut hasher = Blake2b512::new();
    hasher.update(b"OIFS-BLAKE2B-SUBKEY-KDF-V2");
    hasher.update([context.len() as u8]);
    hasher.update(context);
    hasher.update(master_key);
    // first 32 bytes of 512-bit output
}
```

Nine contexts are registered:

| Constant | Label | Use |
|----------|-------|-----|
| `KDF_CONTEXT_PAYLOAD` | `oifs.kdf.v2.payload.xchacha20poly1305` | v2 file/chunk payloads |
| `KDF_CONTEXT_FILENAME_SIV` | `oifs.kdf.v2.filename.siv.blake2b` | v2 filename SIV MAC |
| `KDF_CONTEXT_FILENAME_CIPHER` | `oifs.kdf.v2.filename.aead.xchacha20poly1305` | v2 filename AEAD |
| `KDF_CONTEXT_PAYLOAD_XAES256GCM` | `oifs.kdf.v3.payload.xaes256gcm` | v3 payload key |
| `KDF_CONTEXT_FILENAME_AES256GCMSIV` | `oifs.kdf.v3.filename.aes256gcmsiv` | v3 filename key |
| `KDF_CONTEXT_IPC_AUTH` | `oifs.kdf.v2.ipc.auth.blake2b` | IPC challenge-response |
| `KDF_CONTEXT_SUPERBLOCK_MAC` | `oifs.kdf.v3.superblock.mac.blake2b` | Superblock MAC |
| `KDF_CONTEXT_KEYSLOT_WRAP` | `oifs.kdf.v4.keyslot.wrap.xaes256gcm` | KEK→DEK wrap |
| `KDF_CONTEXT_KEYSLOT_MAC` | `oifs.kdf.v4.keyslot.mac.blake2b` | Keyslot table MAC |

## File payload AEAD

### XChaCha20-Poly1305 (v1/v2)

- Nonce: 192-bit (24 bytes) from OS CSPRNG (`generate_nonce`).
- Ciphertext layout: `[24-byte nonce | ciphertext | 16-byte Poly1305 tag]`.
- AAD binds:
  - **Whole-file** (`AAD_KIND_FILE = 0x01`): `inode_id` (20 bytes on stack via `file_aad_stack`).
  - **Seekable chunk** (`AAD_KIND_CHUNK = 0x02`): `inode_id`, `chunk_idx`, `flags` (29 bytes on stack via `chunk_aad_stack`).
  - **Legacy v1** (`encryption_version < 2`): empty AAD — no context binding.

### C2SP XAES-256-GCM (v3, default)

Per `c2sp.org/XAES-256-GCM` — a single-pass AES-256-GCM with a 192-bit nonce:

1. Derive per-message `(Kx, Nx)` from `(key, k1, nonce)` using CMAC-based PRF:
   ```
   M1 = 0x00 || 0x01 || 'X' || 0x00 || nonce[0..12]  ⊕ K1
   M2 = 0x00 || 0x02 || 'X' || 0x00 || nonce[0..12]  ⊕ K1
   Kx || _ = AES-256(M1) || AES-256(M2)
   Nx = nonce[12..24]  (last 8 bytes of 24-byte nonce)
   ```
2. Encrypt with `AES-256-GCM(Kx, Nx, AAD, plaintext)`.

Key properties:
- **Batch encryption optimization**: `PrecomputedBatchAead` pre-derives `Kx` once per write batch from `batch_seed[0..12]`. Only `nonce[12..24]` (last 8 bytes) varies per chunk via `derive_batch_chunk_nonce`, avoiding repeated AES key schedule expansion ([`PrecomputedBatchAead::new`](repo://src/encryption.rs#L578-L640)).
- Pre-expanded `aes_payload_cipher: Aes256` and `aes_payload_k1: [u8; 16]` are computed once at `EncryptionKey` construction.

### Seekable 64 KiB chunk encryption

Implemented in [`DiskManager::prepare_chunk_payload`](repo://src/disk/chunked.rs#L420-L490) and [`read_single_chunk_into`](repo://src/disk/chunked.rs#L492-L620):

- Each 64 KiB logical chunk encrypts independently with a fresh 24-byte nonce.
- AAD binds: `inode_id` (u64), `chunk_idx` (u64), `flags` (u8: `FLAG_EMPTY=0`, `FLAG_COMPRESSED=1`, `FLAG_RAW=2`).
- Ciphertext layout stored in the chunk's block run: `[24-byte nonce | ciphertext | 16-byte tag]`.
- Decryption verifies AAD before returning plaintext, preventing:
  - **Chunk reordering**: wrong `chunk_idx` in AAD → auth failure.
  - **Rollback**: AAD includes `inode_id`; cannot transplant chunk to different file.
  - **Cross-file injection**: AAD binds file identity.
- On encrypted filesystems, seekable files must have `inode.encrypted=true`; otherwise reads fail with `DecryptionFailed`.

## Deterministic filename encryption

Two versions coexist; the on-disk `SuperBlock::encryption_version` selects the active scheme.

### v2 (ENCRYPTION_SCHEME_CONTEXT_BOUND = 2)

Synthetic IV (SIV) construction:

1. **SIV nonce (24 bytes)**: `BLAKE2b-512("OIFS_SIV_FILENAME_V2_XCHACHA20" || filename_siv_key || parent_inode_le || filename_bytes)[0..24]` ([`derive_filename_siv_nonce`](repo://src/encryption.rs#L1077-L1090)).
2. **AEAD**: XChaCha20-Poly1305 with `filename_cipher_key`, nonce from step 1, AAD = `filename_aad_stack(parent_inode)` (`AAD_KIND_FILENAME = 0x03` + `OIFS-AAD-v1` + `parent_inode`).
3. **Verification**: On decrypt, recompute SIV nonce from candidate plaintext; constant-time compare with embedded nonce. This binds ciphertext to plaintext (SIV property) and to `parent_inode` via both the nonce derivation and the AEAD AAD.
4. **Format**: Unpadded Base64URL of `[24-byte nonce | ciphertext | 16-byte tag]` prefixed with `"_e_"`. Even inputs literally starting with `"_e_"` are encrypted.

### v3 (ENCRYPTION_SCHEME_AES256_GCM_V3 = 3, default)

RFC 8452 AES-256-GCM-SIV (deterministic AEAD):

- **Nonce (12 bytes)**: `"OFN3" || parent_inode_le` ([`filename_aes_gcmsiv_nonce`](repo://src/encryption.rs#L1223-L1230)).
- **AAD**: Same `filename_aad_stack(parent_inode)` as v2.
- **Ciphertext**: `[ciphertext | 16-byte tag]` — **no stored nonce** (SIV deterministically derives internal IV from plaintext + AAD).
- **Format**: Unpadded Base64URL of `[ciphertext | tag]` prefixed with `"_e_"`. More compact than v2 (saves 24 bytes per filename).

### Legacy v1 fallback

When `encryption_version < 2`, a 12-byte ChaCha20Poly1305 format (`OIFS_SIV_FILENAME_V1`) is supported as a read-only fallback ([`decrypt_filename_legacy_v1`](repo://src/encryption.rs#L1248-L1285)). Write path never produces v1.

## Keyslot architecture (KEK → DEK)

### Overview

Block 0 `[256..4096)` (3,840 bytes) stores an authenticated **KeyslotTable** (`"OIFSKS01"` magic, version 1) after the `SuperBlock` ([`keyslot.rs`](repo://src/keyslot.rs#L1-L1263)). Up to 8 slots (TLV-encoded):

| Kind | Value | Purpose |
|------|-------|---------|
| `Argon2idPassword` | 1 | Password-derived KEK wrapping DEK |
| `RawKey256` | 2 | Explicit 256-bit recovery key / hardware token |
| `XWingMlKem768X25519` | 3 | Post-quantum hybrid KEM (extensibility hook) |

Each slot stores:
- Per-slot salt (Argon2id) or key identifier (RawKey, X-Wing).
- Per-slot Argon2id parameters (`m_cost_kib`, `t_cost`, `p_cost`).
- 24-byte wrap nonce + 48-byte C2SP XAES-256-GCM wrapped DEK.
- AAD binds: slot ID, kind, salt/key_id, Argon2id params (for password slots).

### O(1) password change

[`KeyslotTable::replace_password_slot`](repo://src/keyslot.rs#L430-L457):

1. Locate the slot matching the old password by unwrapping with its KEK.
2. Generate fresh salt, derive new KEK from new password + new Argon2id params.
3. Re-wrap the **same DEK** with new KEK, new nonce, new AAD.
4. Replace the single TLV entry in the table.
5. Recompute `table_mac` (BLAKE2b over header + all TLVs + `superblock_mac_key` + `SuperBlock` canonical bytes).
6. Write updated Block 0.

**File data is never re-encrypted** — only the 48-byte wrapped DEK in one slot changes.

### Unlocking from Block 0

[`unlock_key_from_block0`](repo://src/encryption.rs#L1100-L1130):

1. If Keyslot table present: try each password slot with supplied password (bounded total Argon2id work `MAX_IPC_ARGON2_TOTAL_MEM_ITER_KIB = 4 GiB*iter` to prevent DoS).
2. Fallback: legacy direct `derive_key(password, salt)` if no table.
3. Verify `SuperBlock::header_mac` (if `encryption_version ≥ 3` or MAC present) and `KeyslotTable::table_mac`.

### Integrity

- `table_mac` binds all slots to the `SuperBlock` canonical bytes and the DEK's `keyslot_mac_key`.
- Zero-padded tail region verified on decode; non-zero padding rejected.
- Single-bit tamper in any slot or MAC causes `verify_mac` to fail in constant time.

## IPC challenge-response authentication

Located in [`src/ipc.rs`](repo://src/ipc.rs#L600-L800) and [`spawn_client_worker`](repo://src/ipc.rs#L1901-L2100).

### Key material

- Dedicated subkey: `ipc_auth_key` (BLAKE2b domain `oifs.kdf.v2.ipc.auth.blake2b`).
- For encrypted images: client derives KEK from password + salt; IPC auth key is `combine_auth_keys(session_secret, dek.ipc_auth_key)`.
- For unencrypted images: client uses 32-byte session secret from `.image.master` rendezvous file.

### Handshake flow

```
Client → Master: AuthChallenge { client_nonce, has_password, client_secret_mac }
Master → Client: AuthChallenge { server_nonce, server_secret_mac, salt, encrypted, keyslot_blob }
Client → Master: AuthResponse { client_mac }
Master → Client: AuthVerify { server_mac }
```

### Transcript structure (keyed BLAKE2b-MAC, `AUTH_DOMAIN = b"oifs-ipc-auth-v1"`)

| Message | Transcript (direction byte first) |
|---------|-----------------------------------|
| Client secret proof | `0 || client_nonce || has_password` |
| Server challenge | `1 || client_nonce || server_nonce || salt || encrypted_flag || keyslot_digest` |
| Client verification | `0 || client_nonce || server_nonce || salt` (under combined key) |
| Server verification | `1 || client_nonce || server_nonce || salt` (under combined key) |

### Security properties

- **Password never travels on wire** — only `has_password` flag and KEK-derived MAC.
- **Direction byte (0/1)** prevents tag reflection between client→server and server→client transcripts.
- **Constant-time tag comparison** (`ct_eq_slice`) prevents timing side channels.
- **10-second handshake timeout** (`AUTH_HANDSHAKE_TIMEOUT`) prevents Slowloris attacks.
- **Pre-auth rate limits**: `MAX_PRE_AUTH_REQUESTS = 8`, `MAX_PRE_AUTH_FAILURES = 3` before disconnect.
- **Authenticated streams are pooled** to avoid repeated handshakes.
- **Keyslot blob digest** in server challenge binds the handshake to the specific keyslot table (prevents downgrade to older slot configuration).

### Encryption version negotiation

- `keyslot_blob` in `AuthChallenge` response contains the compact Keyslot table (if encrypted).
- Client selects matching slot, derives KEK, unwraps DEK, derives `ipc_auth_key` for mutual verification.

## Superblock anti-downgrade MAC

[`compute_superblock_mac`](repo://src/encryption.rs#L1092-L1108) / [`verify_superblock_mac`](repo://src/encryption.rs#L1110-L1118):

- BLAKE2b-256 over `OIFS-SUPERBLOCK-MAC-V1 || superblock_mac_key || SuperBlock::header_mac_canonical_bytes()`.
- Result guaranteed non-zero so `header_mac == [0u8; 32]` unambiguously marks pre-MAC legacy headers.
- Required for `encryption_version ≥ 3`; optional but verified if present for v2.

## Block 0 extension MAC

[`compute_block0_ext_mac`](repo://src/encryption.rs#L1120-L1143) / [`verify_block0_ext_mac`](repo://src/encryption.rs#L1145-L1156):

- Domain-separated 28-byte BLAKE2b MAC for `FeatureFlagsHeader` and `MasterFencingSlot`.
- Binds `payload_36` to container identity via `SuperBlock::header_mac_canonical_bytes()`.

## Extension hooks

- **Post-quantum KEM**: `KemWrapper` / `KemUnwrapper` traits in `keyslot.rs` for `X-Wing = ML-KEM-768 + X25519` (1,120-byte ciphertext + 32-byte shared secret). Not implemented in-tree; available for downstream integration.
- **Hardware tokens**: `RawKey256` slot kind accepts externally supplied 256-bit KEKs (e.g., TPM-sealed, HSM-backed).

## Configuration and operations

### Creating an encrypted image

```rust
use oifs::{DiskManager, EncryptionCipher};

// Default (v3: XAES-256-GCM + AES-256-GCM-SIV)
let dm = DiskManager::create_encrypted(path, "password", None)?;

// Explicit cipher selection
let dm = DiskManager::create_encrypted(path, "password", Some(EncryptionCipher::XChaCha20Poly1305))?;
```

### Changing password (O(1))

```rust
dm.change_password("old_password", "new_password")?;
```
Internally calls `KeyslotTable::replace_password_slot` — only Block 0 is rewritten.

### Adding a recovery key

```rust
let recovery_key: [u8; 32] = generate_recovery_key();
dm.add_raw_key_slot(&recovery_key)?;
```

### Mounting

```rust
// Interactive (password prompt)
let dm = DiskManager::open(path)?;

// Programmatic
let dm = DiskManager::open_with_password(path, "password")?;

// IPC (requires session secret from .image.master or password)
let client = IpcClient::connect(&path)?;
let dm = client.authenticate("password")?;
```

## Invariants and failure modes

| Invariant | Enforcement |
|-----------|-------------|
| Master key never used directly | All operations use domain-separated subkeys via `derive_subkey` |
| No nonce reuse | 192-bit nonces from `OsRng` (24 bytes = 192 bits, collision probability negligible); batch nonces vary last 8 bytes deterministically |
| Context binding | AAD includes inode_id, chunk_idx, flags, parent_inode per operation |
| Keyslot table authenticity | `table_mac` verified before DEK unwrapping; zero MAC rejected |
| Superblock authenticity | `header_mac` verified on unlock; zero MAC rejected |
| Memory hygiene | All key material `ZeroizeOnDrop`; stack intermediates manually zeroized |
| Argon2id DoS bounds | Per-slot params validated; cumulative work budget enforced during IPC unlock |
| SIV nonce determinism | v2: BLAKE2b-512 over `(filename_siv_key, parent_inode, plaintext)`; v3: RFC 8452 internal IV derivation |

### Failure modes

| Error | Cause |
|-------|-------|
| `DecryptionFailed` | AEAD tag mismatch (wrong key, corrupted data, context mismatch, nonce reuse) |
| `KeyDerivationFailed` | Argon2id parameter validation failure or work budget exceeded |
| `InvalidKey` | Zero master key, wrong subkey length, cipher init failure |
| `EncryptionFailed` | AEAD encrypt error (should not occur with valid inputs) |
| `PasswordRequired` | Encrypted image accessed without unlocking |

## Tests and verification

### Representative tests

| File | Test | Coverage |
|------|------|----------|
| `encryption.rs` | `test_xaes256gcm_roundtrip` | v3 payload AEAD |
| `encryption.rs` | `test_filename_v2_siv_roundtrip` | v2 filename SIV |
| `encryption.rs` | `test_filename_v3_gcm_siv_roundtrip` | v3 AES-256-GCM-SIV filenames |
| `encryption.rs` | `test_encrypt_decrypt_chunk_aad` | Chunk AAD context binding |
| `keyslot.rs` | `test_keyslot_password_rawkey_and_xwing_roundtrip_plus_tamper_guards` | Keyslot table, MAC, O(1) password change, tamper detection |
| `keyslot.rs` | `test_argon2_params_validation_bounds` | Argon2id parameter safety bounds |
| `ipc.rs` | `test_ipc_auth_handshake` | Challenge-response, direction binding, timeout |
| `chunked.rs` | `test_chunked_encryption_reordering_protection` | Chunk AAD prevents reordering/rollback |

### Formal verification (Kani)

- `keyslot.rs`: `proof_argon2_params_validation_bounds` — exhaustively validates Argon2id parameter boundary logic.
- Property tests for ChunkEntry bit-packing roundtrips (`inode.rs` L457-L531).

## Related pages

- [Disk Manager & Persistence](../architecture/disk_manager_and_persistence.md) — chunked write/read pipeline integration
- [Inode & Directory](../architecture/inode_and_directory.md) — ChunkEntry layout, INODE_FLAG_SEEKABLE_64K
- [Encrypted Workflows](../workflows/encrypted_workflows.md) — operational procedures
