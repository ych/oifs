---
type: "Reference"
title: "Encryption & Key Hierarchy"
description: "Argon2id KDF, BLAKE2b-512 subkey derivation, XChaCha20-Poly1305 and C2SP XAES-256-GCM AEAD for data, 192-bit SIV and AES-256-GCM-SIV for filenames, and keyslot management with O(1) password change."
tags: ["encryption", "cryptography", "security", "argon2id", "xchacha20-poly1305", "xaes-256-gcm", "aes-256-gcm-siv", "siv", "blake2b", "keyslot"]
verified:
  - by: openwiki/0.9.0
    at: 2026-12-17T14:42:28.745Z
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
generated: { by: "openwiki/0.9.0", at: "2026-12-17T14:42:28.745Z" }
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

[`EncryptionKey`](repo://src/encryption.rs#L50-L111) wraps the master key and all nine subkeys plus pre-expanded AES state with `zeroize` macros. The `Drop` impl calls `zeroize()` which overwrites all key material, expanded key schedules, and CMAC subkeys before deallocation. A `const` assertion at module load verifies `ZeroizeOnDrop` is implemented for `EncryptionKey`, `Aes256`, and `XChaCha20Poly1305`.

### Argon2id passphrase hashing

The default key derivation uses OWASP / RFC 9106 hardened Argon2id parameters: `m = 64 MiB` (65,536 KiB), `t = 3` iterations, `p = 4` parallel lanes ([`ARGON2_M_COST_KIB`](repo://src/encryption.rs#L19), [`ARGON2_T_COST`](repo://src/encryption.rs#L21), [`ARGON2_P_COST`](repo://src/encryption.rs#L23)). The `derive_key` function hashes the password directly into a zeroized stack buffer, avoiding any intermediate `Output` buffer that could retain the master key. Per-keyslot parameters are persisted in the Keyslot table and validated on load (minimum `m_cost_kib >= 8 * p_cost`, maximum `m_cost_kib = 1 GiB`, `t_cost ≤ 32`, `p_cost ≤ 16`).

### Domain-separated subkey derivation

The master key is never reused directly. Instead, [`derive_subkey`](repo://src/encryption.rs#L60-L73) produces a cryptographically isolated 256-bit subkey per usage domain:

```
BLAKE2b-512("OIFS-BLAKE2B-SUBKEY-KDF-V2" || len(context) || context || master_key)[:32]
```

The nine domain separation labels are constants in `encryption.rs`:

| Subkey | Constant | Purpose |
|--------|----------|---------|
| `payload_key` | `KDF_CONTEXT_PAYLOAD` | XChaCha20-Poly1305 file/chunk payloads (v2) |
| `filename_siv_key` | `KDF_CONTEXT_FILENAME_SIV` | BLAKE2b-512 synthetic nonce for SIV filenames (v2) |
| `filename_cipher_key` | `KDF_CONTEXT_FILENAME_CIPHER` | XChaCha20-Poly1305 filename AEAD (v2) |
| `aes_payload_key` | `KDF_CONTEXT_PAYLOAD_XAES256GCM` | C2SP XAES-256-GCM payloads (v3) |
| `aes_filename_key` | `KDF_CONTEXT_FILENAME_AES256GCMSIV` | AES-256-GCM-SIV filenames (v3) |
| `ipc_auth_key` | `KDF_CONTEXT_IPC_AUTH` | IPC challenge-response BLAKE2b-MAC |
| `superblock_mac_key` | `KDF_CONTEXT_SUPERBLOCK_MAC` | Superblock anti-downgrade MAC |
| `keyslot_mac_key` | `KDF_CONTEXT_KEYSLOT_MAC` | Keyslot table integrity MAC |
| `keyslot_wrap_key` | `KDF_CONTEXT_KEYSLOT_WRAP` | KEK→DEK wrap (C2SP XAES-256-GCM) |

### C2SP XAES-256-GCM precomputation

For v3 images, `EncryptionKey::from_bytes` pre-expands the AES-256 key schedule and derives the CMAC doubling constant `K1` once ([`xaes256gcm_derive_k1`](repo://src/encryption.rs#L170-L192)). This avoids per-encryption AES key expansion overhead. The pre-expanded `Aes256` and `k1` are stored in `EncryptionKey` and zeroized on drop.

## Key hierarchy: master key → file/data keys → per-chunk nonces

The system uses a **single stable Data Encryption Key (DEK)** per filesystem image, wrapped by one or more Key Encryption Keys (KEKs) in the Keyslot table. File and chunk encryption keys are derived **per-operation** from the DEK's `payload_key` (v2) or `aes_payload_key` (v3) subkey combined with a unique nonce.

```
Master Key (Argon2id output or supplied)
    │
    ├── derive_subkey → payload_key (v2) ──► XChaCha20-Poly1305 ──► per-file nonce (24B)
    │                                           └──► per-chunk nonce (24B)
    │
    ├── derive_subkey → aes_payload_key (v3) ──► C2SP XAES-256-GCM ──► per-file nonce (24B)
    │                                               └──► per-chunk nonce (24B)
    │
    ├── derive_subkey → filename_siv_key ──► BLAKE2b-512 ──► 192-bit synthetic nonce
    │                                           └──► filename_cipher_key ──► XChaCha20-Poly1305
    │
    └── derive_subkey → aes_filename_key ──► AES-256-GCM-SIV (deterministic, nonce = "OFN3" || parent_inode)
```

**No per-file key derivation occurs.** The DEK is constant; uniqueness comes from nonces (random for whole files, synthetic SIV for filenames, and per-chunk nonces derived from a batch seed). This design enables O(1) password change: the DEK never changes, only the KEK-wrapped copy in the Keyslot table is replaced.

## Data payload AEAD: XChaCha20-Poly1305 (v2) and C2SP XAES-256-GCM (v3)

### Whole-file encryption

A regular (non-seekable) encrypted file stores a single AEAD ciphertext: `[24-byte nonce | ciphertext | 16-byte tag]`. The nonce is generated once via `OsRng` at file creation and stored in `inode.encryption_nonce`. The associated data binds the ciphertext to the inode:

```rust
// file_aad_stack(inode_id) → [AAD_KIND_FILE(0x01) | "OIFS-AAD-v1" | inode_id_le]
```

The `encryption_version` in the SuperBlock selects the cipher suite:
- `1` (`ENCRYPTION_SCHEME_LEGACY`): XChaCha20-Poly1305 with empty AAD (read-only compatibility).
- `2` (`ENCRYPTION_SCHEME_CONTEXT_BOUND`): XChaCha20-Poly1305 with context-bound AAD.
- `3` (`ENCRYPTION_SCHEME_AES256_GCM_V3`, default): C2SP XAES-256-GCM with context-bound AAD.

C2SP XAES-256-GCM derives a per-nonce AES-256-GCM key `Kx` and 96-bit nonce `Nx` from the 24-byte nonce and the pre-expanded `Aes256` + `k1` ([`xaes256gcm_derive_subkey_with_cipher`](repo://src/encryption.rs#L194-L232)). This provides AES-NI accelerated AEAD with a 192-bit nonce space.

### Seekable 64 KiB chunk encryption

When `INODE_FLAG_SEEKABLE_64K` is set (`0x0001`, defined in [`inode.rs`](repo://src/inode.rs#L78-L82)), the file is split into 64 KiB logical chunks. Each chunk is encrypted independently:

- **Nonce**: 24-byte (192-bit) unique per chunk. For a write batch, a random `batch_seed` is generated; chunk `i` uses `derive_batch_chunk_nonce(batch_seed, i)` which varies only the last 8 bytes, keeping `nonce[0..12]` identical so C2SP XAES-256-GCM can reuse one derived `Kx` across the batch.
- **AAD**: [`chunk_aad_stack(inode_id, chunk_idx, flags)`](repo://src/encryption.rs#L811-L828) → `[AAD_KIND_CHUNK(0x02) | "OIFS-AAD-v1" | inode_id_le | chunk_idx_le | flags]` where `flags` is `FLAG_EMPTY=0`, `FLAG_COMPRESSED=1`, or `FLAG_RAW=2` (from [`ChunkEntry`](repo://src/inode.rs#L107-L155)).
- **Ciphertext layout on disk**: `[24-byte nonce | ciphertext | 16-byte tag]` stored in the chunk's block run.
- **Decryption** verifies AAD before returning plaintext, preventing chunk reordering, rollback, or cross-file injection.

**Batch encryption optimization**: [`PrecomputedBatchAead`](repo://src/encryption.rs#L578-L640) pre-derives the AES-256-GCM key schedule (or constructs the XChaCha20Poly1305 instance) once per write batch, varying only the nonce suffix per chunk. This eliminates per-chunk `OsRng` syscalls and repeated key setup.

On encrypted filesystems, seekable files **must** have `inode.encrypted=true`; otherwise reads fail with `DecryptionFailed`.

## Filename encryption: deterministic SIV constructions

Directory entries store encrypted filenames as ASCII strings prefixed with `_e_` followed by unpadded Base64URL-encoded ciphertext.

### Version 2 (encryption_version = 2): 192-bit SIV + XChaCha20-Poly1305

[`encrypt_filename`](repo://src/encryption.rs#L1137-L1221):

1. **Synthetic nonce** (SIV): `BLAKE2b-512("OIFS_SIV_FILENAME_V2_XCHACHA20" || filename_siv_key || parent_inode_le || plaintext)[:24]`
2. **AAD**: `filename_aad_stack(parent_inode)` → `[AAD_KIND_FILENAME(0x03) | "OIFS-AAD-v1" | parent_inode_le]`
3. **AEAD**: XChaCha20-Poly1305 with `filename_cipher_key`, synthetic nonce, and AAD.
4. **Output**: `_e_` + Base64URL(`nonce || ciphertext || tag`).

Decryption ([`decrypt_filename_authenticated`](repo://src/encryption.rs#L1320-L1480)) re-derives the expected SIV nonce from the candidate plaintext and compares in constant time. A legacy v1 fallback (12-byte ChaCha20Poly1305 nonce, `OIFS_SIV_FILENAME_V1`) is supported only for `encryption_version < 2`.

### Version 3 (encryption_version = 3): RFC 8452 AES-256-GCM-SIV

[`encrypt_filename_for_scheme`](repo://src/encryption.rs#L1223-L1318):

- **Nonce**: Deterministic 12-byte `filename_aes_gcmsiv_nonce(parent_inode)` → `"OFN3" || parent_inode_le[8]`.
- **AAD**: Same `filename_aad_stack(parent_inode)` as v2.
- **AEAD**: AES-256-GCM-SIV (misuse-resistant, deterministic) with `aes_filename_key`.
- **Output**: `_e_` + Base64URL(`ciphertext || tag`) — **no nonce stored**, since it's derived from `parent_inode`.

AES-256-GCM-SIV provides nonce-misuse resistance: even if the same `(key, nonce)` pair encrypts two different plaintexts, confidentiality is preserved (only equality of plaintexts leaks). The `parent_inode` binding in both nonce and AAD prevents directory traversal attacks.

## Keyslot architecture: KEK → DEK with O(1) password change

The Keyslot table lives in Block 0 `[256..4096)` ([`keyslot.rs`](repo://src/keyslot.rs#L19-L25)). It authenticates the DEK under multiple independent KEKs:

### Structure

- **Header** (48 bytes): magic `OIFSKS01`, version, flags, slot count, reserved, used_bytes, `table_mac` (32-byte BLAKE2b-MAC).
- **TLV slots** (max 8): each has `slot_id(u16)`, `kind(u8)`, `flags(u8)`, `payload_len(u16)`, payload.
- **Slot kinds**:
  - `Argon2idPassword` (1): salt(16) + params(12) + wrap_nonce(24) + wrapped_dek(48) = 100 bytes.
  - `RawKey256` (2): key_id(16) + wrap_nonce(24) + wrapped_dek(48) = 88 bytes.
  - `XWingMlKem768X25519` (3): recipient_key_id(16) + kem_ciphertext(1120) + wrap_nonce(24) + wrapped_dek(48) = 1208 bytes.

### KEK derivation and DEK wrapping

For password slots, the KEK is derived via the slot's persisted `Argon2Params` and salt. For raw key slots, the provided 32-byte key is used directly. For X-Wing slots, the KEM shared secret is the KEK. In all cases, a domain-separated wrap key is derived:

```
wrap_key = derive_subkey(KEK, KDF_CONTEXT_KEYSLOT_WRAP)  // "oifs.kdf.v4.keyslot.wrap.xaes256gcm"
```

The DEK (32-byte master key) is wrapped with **C2SP XAES-256-GCM** under `wrap_key` ([`xaes256gcm_wrap_dek`](repo://src/encryption.rs#L119-L138)), using a fresh 24-byte nonce and AAD that binds `slot_id`, `kind`, and kind-specific parameters (salt+params for Argon2, key_id for raw, recipient_key_id+kem_ciphertext_digest for X-Wing).

### Table integrity MAC

`table_mac` is a keyed BLAKE2b-256 over:
- Domain separator `"OIFS-KEYSLOT-TABLE-MAC-V1"`
- `dek.keyslot_mac_key()`
- `superblock.header_mac_canonical_bytes()`
- Header fields + all slot TLVs

The MAC is verified on every unlock ([`verify_mac`](repo://src/keyslot.rs#L674-L682)) and recomputed after any mutation ([`recompute_mac`](repo://src/keyslot.rs#L664-L672)). Non-zero MAC is mandatory; zero MAC rejects the table.

### O(1) password change

[`replace_password_slot`](repo://src/keyslot.rs#L430-L457) locates the slot matching the old password (by unwrapping and constant-time comparing the DEK), then replaces **only that slot** with a fresh salt, Argon2 params, wrap nonce, and DEK wrapped under the new KEK. The stable DEK means **no file data re-encryption** is needed. The table MAC is updated atomically.

### Unlock flow

[`unlock_key_from_block0`](repo://src/encryption.rs#L1077-L1113):
1. If Keyslot table exists in Block 0: try each Argon2id slot with the provided password (with DoS budget `MAX_IPC_ARGON2_TOTAL_MEM_ITER_KIB = 4 GiB*iter`), verify `table_mac`, then verify `superblock.header_mac`.
2. Else (legacy direct-KDF): `derive_key(password, sb.encryption_salt)`, verify `superblock.header_mac` if present.

## Context-bound AAD construction

All AEAD operations (file, chunk, filename, xattr) use stack-allocated AAD with a kind byte and domain separator:

```rust
const AAD_DOMAIN: &[u8] = b"OIFS-AAD-v1";
const AAD_KIND_FILE: u8     = 0x01;
const AAD_KIND_CHUNK: u8    = 0x02;
const AAD_KIND_FILENAME: u8 = 0x03;
const AAD_KIND_XATTR: u8    = 0x04;
```

| Context | AAD layout (stack) | Binds |
|---------|-------------------|-------|
| Whole file | `[kind(1) | domain(11) | inode_id(8)]` = 20B | inode identity |
| Seekable chunk | `[kind(1) | domain(11) | inode_id(8) | chunk_idx(8) | flags(1)]` = 29B | inode, chunk index, compression state |
| Filename | `[kind(1) | domain(11) | parent_inode(8)]` = 20B | parent directory |
| Xattr block | `[kind(1) | domain(11) | inode_id(8)]` = 20B | owning inode |

Legacy `encryption_version = 1` uses empty AAD for backward compatibility. Schemes `≥ 2` enforce context-bound AAD.

## Superblock anti-downgrade MAC

`SuperBlock::header_mac` (32-byte BLAKE2b-256) covers the 94-byte canonical header (all fields before `header_mac`) ([`header_mac_canonical_bytes`](repo://src/superblock.rs#L430-L460)). The MAC key is `superblock_mac_key` derived from the DEK. Computation:

```
BLAKE2b-256("OIFS-SUPERBLOCK-MAC-V1" || superblock_mac_key || header_canonical_bytes)
```

Verification is mandatory for `encryption_version = 3` and for any v2 image that has a non-zero MAC. A zero MAC on an encrypted image is rejected. This prevents:
- Version downgrade (changing `encryption_version` from 3→2)
- Salt tampering (changing `encryption_salt` to force a known key)
- Format/geometry tampering (changing `block_count`, `inode_table_block`, etc.)

## IPC challenge-response authentication

A dedicated subkey `ipc_auth_key` (derived via `KDF_CONTEXT_IPC_AUTH`) is used for mutual authentication between OIFS processes. The protocol computes a keyed BLAKE2b-256 MAC over a transcript containing:
- Direction byte (`0`=client→server, `1`=server→client)
- Client nonce (32B)
- Server nonce (32B)
- Filesystem salt (16B from SuperBlock)

This binds the authentication to the specific filesystem instance and prevents cross-mount replay.

## Encryption version negotiation and defaults

- `EncryptionCipher::Aes256Gcm` (v3) is the default for new encrypted images ([`ENCRYPTION_SCHEME_DEFAULT`](repo://src/encryption.rs#L606)).
- Users can select `XChaCha20Poly1305` (v2) via `EncryptionCipher::parse("xchacha20-poly1305")`.
- Mount automatically detects the version from `SuperBlock::encryption_version` and uses the matching cipher suite.
- v1 (legacy, no AAD) is read-only compatible.

## Invariants and failure semantics

| Invariant | Enforcement |
|-----------|-------------|
| Master key never used directly | All operations use domain-separated subkeys |
| Nonce reuse prevention | Random nonces for files; SIV for filenames; batch seed + counter for chunks |
| DEK stability across password changes | Keyslot wraps DEK; `replace_password_slot` re-wraps only the changed slot |
| Keyslot table integrity | `table_mac` verified on every unlock; zero MAC rejected |
| Superblock integrity | `header_mac` verified on unlock; zero MAC rejected on encrypted images |
| Argon2 DoS bounds | Per-slot params validated on load; cumulative `m*t` budget enforced during unlock |
| Constant-time secret comparison | `ct_eq_slice` used for MAC verification, DEK comparison, SIV nonce verification |
| Memory hygiene | `ZeroizeOnDrop` on `EncryptionKey`, `KeyslotEntry`, `KeyslotTable`, key schedules |

## Extension points

- **Post-quantum KEM**: `KeyslotKind::XWingMlKem768X25519` with `KemWrapper`/`KemUnwrapper` traits for hybrid ML-KEM-768 + X25519 encapsulation (1120-byte ciphertext).
- **Custom Argon2 parameters**: Per-slot `Argon2Params` persisted in the keyslot, validated against hardened bounds.
- **Additional cipher suites**: `EncryptionCipher` enum and `scheme` parameter in AEAD functions allow future suites.
- **External key sources**: `EncryptionKey::from_bytes` accepts any 256-bit master key (HSM, KMS, etc.).

## Configuration and operations

| Operation | Entry point | Key detail |
|-----------|-------------|------------|
| Create encrypted image | `DiskManager::create_encrypted` / `format_encrypted` | Generates DEK, derives master key from password, creates Keyslot table, writes SuperBlock v3 |
| Mount encrypted image | `DiskManager::open_encrypted` | `unlock_key_from_block0` → Keyslot or legacy KDF → verify MACs |
| Change password | `DiskManager::change_password` | `KeyslotTable::replace_password_slot` (O(1), no data re-encryption) |
| Add recovery key | `KeyslotTable::add_raw_key_slot` | Raw 32-byte KEK with 16-byte `key_id` |
| Add post-quantum slot | `KeyslotTable::add_kem_slot` | Requires `KemWrapper` implementation |
| List slots | `KeyslotTable::list_info` | Returns `KeyslotInfo` without secrets |
| Remove slot | `KeyslotTable::remove_slot` | Refuses removing last slot; updates `table_mac` |

## Testing highlights

- **Kani proofs** for `Argon2Params::validate` bounds, keyslot header/TLV parsing panic-freedom, AAD domain separation injectivity ([`keyslot.rs`](repo://src/keyslot.rs#L1070-L1140)).
- **Round-trip tests** for password, raw key, and X-Wing slots with tamper guards (bit-flip in MAC/params fails verification) ([`keyslot.rs`](repo://src/keyslot.rs#L950-L1030)).
- **Block path exhaustive proofs** for inode pointer tree (direct/single/double/triple) including 511-slot CRC layout ([`inode.rs`](repo://src/inode.rs#L280-L420)).
- **Short-message fast path** validation for XChaCha20-Poly1305 scalar implementation matching NEON output byte-for-byte ([`encryption.rs`](repo://src/encryption.rs#L736-L830)).

---

**Related pages**: [Inode & Directory](../architecture/inode_and_directory.md), [Journal & WAL](../architecture/journal.md), [Superblock & Layout](../architecture/superblock_and_layout.md), [Encrypted Workflows](../workflows/encrypted_workflows.md)
