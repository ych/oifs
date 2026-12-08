---
type: "Reference"
title: "Encryption & Key Hierarchy"
description: "Argon2id KDF, BLAKE2b-512 subkeys, XChaCha20-Poly1305 and C2SP XAES-256-GCM AEAD for data, 192-bit SIV and AES-256-GCM-SIV for filenames, and key management."
tags: ["encryption", "cryptography", "security", "argon2id", "xchacha20-poly1305", "xaes-256-gcm", "aes-256-gcm-siv", "siv", "blake2b", "ipc"]
verified:
  - by: openwiki/0.9.0
    at: 2026-12-08T19:50:59.331Z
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
generated: { by: "openwiki/0.9.0", at: "2026-12-08T19:50:59.331Z" }
---

## Responsibility and ownership

The encryption subsystem (`src/encryption.rs`) provides cryptographic privacy and authenticated integrity for stored files, directory entries, and on-disk metadata. It isolates cryptographic primitives into clean layers:

1. **Key Management and Hygiene**: Passphrase hashing with Argon2id, master-key-to-subkey derivation via BLAKE2b domain separation, and automatic secret erasure via `ZeroizeOnDrop` ([`EncryptionKey`](repo://src/encryption.rs#L50-L111)).
2. **File Payload AEAD**: Authenticated payload confidentiality via [`encrypt_data`](repo://src/encryption.rs#L487-L516) / [`decrypt_data`](repo://src/encryption.rs#L518-L542) and in-place variants, supporting both XChaCha20-Poly1305 (v2) and C2SP XAES-256-GCM (v3).
3. **Seekable Chunk AEAD**: Context-bound encryption for 64 KiB seekable chunks with AAD binding `inode_id`, `chunk_idx`, and `flags` ([`chunk_aad_stack`](repo://src/encryption.rs#L811-L828)), with batch encryption optimization ([`PrecomputedBatchAead`](repo://src/encryption.rs#L578-L640)).
4. **Deterministic Filename Privacy**: Two constructions:
   - v2: SIV using BLAKE2b-512 synthetic nonce + XChaCha20-Poly1305 AEAD, parent inode bound in AAD ([`encrypt_filename`](repo://src/encryption.rs#L1137-L1221), [`decrypt_filename_authenticated`](repo://src/encryption.rs#L1320-L1480)).
   - v3: RFC 8452 AES-256-GCM-SIV with `parent_inode` bound in both nonce and AAD ([`encrypt_filename_for_scheme`](repo://src/encryption.rs#L1223-L1318)).
5. **IPC Authentication**: Dedicated subkey (`ipc_auth_key`) for challenge-response mutual authentication using keyed BLAKE2b-MAC over a transcript with direction byte, client/server nonces, and filesystem salt.
6. **Superblock Integrity**: Dedicated subkey (`superblock_mac_key`) for BLAKE2b-MAC over superblock canonical bytes, preventing downgrade and parameter tampering.
7. **Keyslot Table Integrity**: Dedicated subkey (`keyslot_mac_key`) for BLAKE2b-MAC over the Block 0 keyslot region, binding all KEK-wrapped DEK slots to the superblock.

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

    MasterKey --> derive
    derive --> PayloadKey
    derive --> FilenameSIVKey
    derive --> FilenameCipherKey
    derive --> IPCAuthKey
    derive --> AESPayloadKey
    derive --> AESFilenameKey
    derive --> SB_MAC_Key
    derive --> KS_MAC_Key
```

**Figure**: Encryption key hierarchy — a single 256-bit master key produces eight domain-separated 256-bit subkeys via BLAKE2b-512. The master key is never used directly for any cryptographic operation. Pre-expanded AES-256 key schedules (`aes_payload_cipher`, `aes_payload_k1`, `aes_filename_cipher`) are derived once at `EncryptionKey` construction for v3 performance.

## Key derivation and memory hygiene

### Memory hygiene with ZeroizeOnDrop

[`EncryptionKey`](repo://src/encryption.rs#L50-L111) wraps the master key and all eight subkeys plus pre-expanded AES state with `zeroize` macros:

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
    /// Domain-separated 256-bit subkey for IPC challenge-response authentication
    ipc_auth_key: [u8; 32],
    /// Domain-separated 256-bit subkey for SuperBlock::header_mac anti-downgrade MAC
    superblock_mac_key: [u8; 32],
    /// Domain-separated 256-bit subkey for Block 0 KeyslotTable::table_mac integrity authentication
    keyslot_mac_key: [u8; 32],
}
```

- When an `EncryptionKey` instance goes out of scope, `ZeroizeOnDrop` automatically executes volatile memory zeroization on all key arrays and pre-expanded state.
- The `fmt::Debug` implementation explicitly overrides formatted output with `EncryptionKey([REDACTED])` ([repo://src/encryption.rs#L128-L130](repo://src/encryption.rs#L128-L130)), preventing secrets from accidentally leaking into log outputs or panic strings.
- `derive_subkey` also zeroizes the intermediate BLAKE2b-512 digest after extracting the 32-byte subkey ([repo://src/encryption.rs#L24-L44](repo://src/encryption.rs#L24-L44)).

### Argon2id password-based key derivation (PBKDF)

The primary entry point is [`derive_key`](repo://src/encryption.rs#L143-L171), which uses OWASP / RFC 9106 recommended Argon2id parameters:

- Memory cost: 64 MiB (`ARGON2_M_COST_KIB = 65_536` KiB)
- Time cost: 3 iterations (`ARGON2_T_COST = 3`)
- Parallelism: 4 lanes (`ARGON2_P_COST = 4`)
- Output length: 32 bytes (256-bit master key)

A 16-byte random salt (generated via `OsRng` and stored in `SuperBlock::encryption_salt`) ensures each image derives a unique master key from the same passphrase. The lower-level [`derive_key_with_params`](repo://src/encryption.rs#L173-L200) accepts explicit cost parameters for keyslot upgrades and testing.

```mermaid
sequenceDiagram
    participant User
    participant Argon2id as Argon2id KDF
    participant Master as Master Key (32 B)
    participant KDF as derive_subkey (BLAKE2b-512)
    participant Subkeys as 8 Subkeys (32 B each)
    participant AES as Pre-expanded AES

    User->>Argon2id: password + 16-byte salt
    Argon2id->>Master: 256-bit master key
    Master->>KDF: master + 8 context labels
    KDF->>Subkeys: payload_key, filename_siv_key, filename_cipher_key,<br/>ipc_auth_key, aes_payload_key, aes_filename_key,<br/>superblock_mac_key, keyslot_mac_key
    Subkeys->>AES: aes_payload_key, aes_filename_key
    AES->>Subkeys: aes_payload_cipher, aes_payload_k1, aes_filename_cipher
```

**Figure**: Key derivation flow from passphrase to domain-separated subkeys and pre-expanded AES schedules.

### Subkey domain separation

Each subkey is derived via [`derive_subkey`](repo://src/encryption.rs#L24-L44) using BLAKE2b-512 with a unique context label:

| Subkey | Context Label | Purpose |
|--------|---------------|---------|
| `payload_key` | `oifs.kdf.v2.payload.xchacha20poly1305` | v2 file & chunk XChaCha20-Poly1305 |
| `filename_siv_key` | `oifs.kdf.v2.filename.siv.blake2b` | v2 filename SIV synthetic nonce |
| `filename_cipher_key` | `oifs.kdf.v2.filename.aead.xchacha20poly1305` | v2 filename XChaCha20-Poly1305 AEAD |
| `ipc_auth_key` | `oifs.kdf.v2.ipc.auth.blake2b` | IPC challenge-response BLAKE2b-MAC |
| `aes_payload_key` | `oifs.kdf.v3.payload.xaes256gcm` | v3 C2SP XAES-256-GCM payloads |
| `aes_filename_key` | `oifs.kdf.v3.filename.aes256gcmsiv` | v3 RFC 8452 AES-256-GCM-SIV filenames |
| `superblock_mac_key` | `oifs.kdf.v3.superblock.mac.blake2b` | Superblock anti-downgrade MAC |
| `keyslot_mac_key` | `oifs.kdf.v4.keyslot.mac.blake2b` | Keyslot table integrity MAC |

The master key is **never used directly** for any cryptographic operation — every primitive receives its own domain-separated subkey.

## Encryption schemes and versioning

Three on-disk encryption scheme versions exist:

| Version | Constant | Payload AEAD | Filename AEAD | Nonce | AAD |
|---------|----------|--------------|---------------|-------|-----|
| v1 (legacy) | `ENCRYPTION_SCHEME_LEGACY = 1` | XChaCha20-Poly1305 (no AAD) | ChaCha20Poly1305 12-byte nonce (SIV fallback) | 24 B random | none |
| v2 (context-bound) | `ENCRYPTION_SCHEME_CONTEXT_BOUND = 2` | XChaCha20-Poly1305 | SIV: BLAKE2b-512 + XChaCha20-Poly1305 | 24 B random (file), 24 B SIV (filename) | inode_id, chunk_idx, flags |
| v3 (default, AES) | `ENCRYPTION_SCHEME_AES256_GCM_V3 = 3` | C2SP XAES-256-GCM | RFC 8452 AES-256-GCM-SIV | 24 B random (file), 12 B deterministic (filename) | inode_id, chunk_idx, flags |

The default for new encrypted images is v3 (`ENCRYPTION_SCHEME_DEFAULT = 3`). The `EncryptionCipher` enum ([repo://src/encryption.rs#L736-L800](repo://src/encryption.rs#L736-L800)) provides a typed selector with parsing from user-facing strings.

## File and chunk payload encryption

### Ciphertext layout

All encrypted payloads (whole-file and seekable chunks) share the same on-disk layout:

```
[24-byte nonce | ciphertext | 16-byte authentication tag]
```

- **Nonce**: 192-bit (24-byte) cryptographically random via `OsRng` ([`generate_nonce`](repo://src/encryption.rs#L606-L611)).
- **Tag**: 128-bit Poly1305 (v2) or GCM (v3) authentication tag.
- **AAD**: Binds ciphertext to its context via stack-allocated helpers:
  - Whole file: `file_aad_stack(inode_id)` → 20 bytes: `AAD_KIND_FILE(0x01) || "OIFS-AAD-v1" || inode_id`
  - Seekable chunk: `chunk_aad_stack(inode_id, chunk_idx, flags)` → 29 bytes: `AAD_KIND_CHUNK(0x02) || "OIFS-AAD-v1" || inode_id || chunk_idx || flags`

Flags for chunks: `FLAG_EMPTY=0`, `FLAG_COMPRESSED=1`, `FLAG_RAW=2` ([repo://src/inode.rs#L75-L79](repo://src/inode.rs#L75-L79)).

### Per-file keys

Each file receives a unique 24-byte nonce generated via `OsRng` at creation time, stored in `Inode::encryption_nonce`. This nonce is used as the file's encryption nonce for whole-file payloads, while seekable chunks generate fresh nonces per chunk.

### v2: XChaCha20-Poly1305 (context-bound)

Used when `encryption_version == 2`. The AEAD is instantiated with `payload_key` subkey. Short messages (≤192 bytes) use an exact RFC 8439 scalar fast path ([`xchacha20_poly1305_encrypt_short`](repo://src/encryption.rs#L989-L1127)) that computes only the needed 64-byte ChaCha20 blocks, avoiding NEON implementation's 256-byte block granularity waste on filenames and small chunks. All intermediate key material (`subkey`, `poly_key`) is zeroized after use.

### v3: C2SP XAES-256-GCM (default)

Used when `encryption_version == 3`. Implements [c2sp.org/XAES-256-GCM](https://c2sp.org/XAES-256-GCM) — a single-pass AES-256-GCM construction with 192-bit nonce that derives per-message subkeys `(Kx, Nx)` via CMAC from a pre-expanded AES-256 schedule and precomputed doubling constant `K1` ([`xaes256gcm_derive_subkey_with_cipher`](repo://src/encryption.rs#L255-L290)). The pre-expanded `Aes256` cipher and `K1` are derived once per `EncryptionKey` construction for performance.

**Batch encryption optimization for seekable chunks**: When writing multiple 64 KiB chunks in a single transaction, [`PrecomputedBatchAead`](repo://src/encryption.rs#L578-L640) pre-derives the AES-256-GCM key schedule from the batch seed's first 12 bytes (`nonce[0..12]`), varying only the last 8 bytes of the nonce per chunk (`derive_batch_chunk_nonce`). This eliminates per-chunk `OsRng` syscalls and repeated key setup.

### Seekable 64 KiB chunk encryption

Seekable chunks (files with `INODE_FLAG_SEEKABLE_64K`) are encrypted independently with per-chunk 24-byte nonces and AAD binding `inode_id`, `chunk_idx`, and chunk flags. Ciphertext layout is `[nonce | ciphertext | tag]` stored in the chunk's block run. Decryption verifies AAD before returning plaintext, preventing chunk reordering, rollback, or cross-file injection.

On encrypted filesystems, seekable files **must** have `inode.encrypted=true`; otherwise reads fail with `DecryptionFailed` ([repo://src/disk/chunked.rs#L314-L465](repo://src/disk/chunked.rs#L314-L465)).

## Deterministic filename encryption

Filename encryption provides privacy for directory entries while enabling deterministic lookup (same plaintext → same ciphertext under same key + parent directory).

### v2: SIV with BLAKE2b-512 + XChaCha20-Poly1305 (`ENCRYPTION_SCHEME_CONTEXT_BOUND = 2`)

1. **Synthetic nonce derivation**: 24-byte nonce computed as `BLAKE2b-512(key=siv_key, "OIFS_SIV_FILENAME_V2_XCHACHA20" || parent_inode || plaintext)[:24]` ([`derive_filename_siv_nonce`](repo://src/encryption.rs#L1070-L1080)).
2. **Authenticated encryption**: XChaCha20-Poly1305 with `filename_cipher_key` subkey and AAD binding `parent_inode` via `filename_aad_stack` ([repo://src/encryption.rs#L820-L828](repo://src/encryption.rs#L820-L828)).
3. **SIV verification**: On decryption, the nonce is recomputed from the decrypted plaintext and compared in constant time — a mismatch rejects the ciphertext.
4. **Wire format**: `[24-byte nonce | ciphertext | 16-byte tag]` → unpadded Base64URL → prefixed with `_e_`.

### v3: RFC 8452 AES-256-GCM-SIV (`ENCRYPTION_SCHEME_AES256_GCM_V3 = 3`)

1. **Deterministic nonce**: 12-byte nonce = `"OFN3" || parent_inode` (u64 LE) ([`filename_aes_gcmsiv_nonce`](repo://src/encryption.rs#L1223-L1230)).
2. **AAD binding**: `parent_inode` bound in AAD via `filename_aad_stack`.
3. **Encryption**: Single `Aes256GcmSiv` invocation (pre-expanded at `EncryptionKey` construction) — no stored nonce.
4. **Wire format**: `[ciphertext | 16-byte tag]` → unpadded Base64URL → prefixed with `_e_`. Compact: `len(plaintext) + 16` bytes before encoding.

### Legacy v1 fallback

When `encryption_version < 2`, a 12-byte ChaCha20Poly1305 format (`OIFS_SIV_FILENAME_V1`) is supported as a fallback only ([`decrypt_filename_legacy_v1`](repo://src/encryption.rs#L1260-L1318)).

### Anti-downgrade guarantees

- v3 decryption **rejects** v2 tokens (and vice versa) — no cross-version fallback.
- The `_e_` prefix is mandatory for all encrypted entries; even plaintext names beginning with `_e_` are encrypted.

## Superblock integrity MAC

`SuperBlock::header_mac` is a 32-byte BLAKE2b-256 keyed MAC computed over canonical superblock bytes using `superblock_mac_key` subkey with domain separator `"OIFS-SUPERBLOCK-MAC-V1"` ([`compute_superblock_mac`](repo://src/encryption.rs#L1082-L1100)). The tag is guaranteed non-zero (first byte forced to 1 if needed) so `header_mac == [0u8; 32]` unambiguously distinguishes pre-MAC legacy headers. Verification is constant-time ([`verify_superblock_mac`](repo://src/encryption.rs#L1102-L1110)).

Protected fields include: `format_version`, `encryption_version`, `encryption_salt`, `block_count`, `block_size`, `inode_table_start`, `inode_table_blocks`, `data_bitmap_start`, `data_bitmap_blocks`, `flags`, `created_at`. Any single-bit tampering (version downgrade, salt change, flag flip) fails verification.

## Keyslot architecture (KEK → DEK)

Block 0 `[256..4096)` stores an optional authenticated keyslot table ([`KeyslotTable`](repo://src/keyslot.rs#L400-L500)) enabling:

- **Multiple independent KEKs** wrapping the same DEK (passwords, raw recovery keys, post-quantum KEM recipients).
- **Rotation** without re-encrypting data: add/remove/replace slots, recompute `table_mac`.
- **Per-slot Argon2id parameters** persisted in each password slot, validated against DoS bounds (`m_cost_kib ≥ 8 * p_cost`, `m ≤ 1 GiB`, `t ≤ 32`, `p ≤ 16`).
- **Cumulative KDF budget enforcement** during IPC: `MAX_IPC_ARGON2_TOTAL_MEM_ITER_KIB = 4 GiB*iter` prevents amplification via many heavy slots.

### Slot kinds

| Kind | Constant | KEK Derivation | AAD Binding |
|------|----------|----------------|-------------|
| Argon2id Password | `KeyslotKind::Argon2idPassword = 1` | `derive_key_with_params(password, salt, params)` | slot_id, salt, params, kind |
| Raw 256-bit Key | `KeyslotKind::RawKey256 = 2` | Direct 32-byte key | slot_id, key_id, kind |
| X-Wing (ML-KEM-768 + X25519) | `KeyslotKind::XWingMlKem768X25519 = 3` | `KemWrapper::encapsulate()` → 1120-byte ct + 32-byte shared secret | slot_id, recipient_key_id, BLAKE2b(ct), kind |

### DEK wrapping

All slots wrap the 32-byte DEK using C2SP XAES-256-GCM under a domain-separated wrap key (`KDF_CONTEXT_KEYSLOT_WRAP = "oifs.kdf.v4.keyslot.wrap.xaes256gcm"`). The wrapped DEK is 48 bytes (32-byte ciphertext + 16-byte tag) with a unique 24-byte wrap nonce per slot. AAD binds slot metadata (see above).

### Table MAC

`KeyslotTable::table_mac` is a BLAKE2b-256 MAC over the entire table (header + all TLV payloads) + `SuperBlock::header_mac_canonical_bytes()` keyed by `keyslot_mac_key` with domain separator `"OIFS-KEYSLOT-TABLE-MAC-V1"`. This binds the keyslot table to the superblock, preventing slot injection or parameter tampering ([`compute_mac_bytes`](repo://src/keyslot.rs#L700-L730)).

### Rotation operations

- `add_password_slot` / `add_raw_key_slot` / `add_kem_slot`: Append new slot, recompute MAC.
- `replace_password_slot`: Verify old password unwraps current DEK, then replace with fresh salt/nonce/params.
- `remove_slot`: Refuses to remove the last remaining slot (must retain at least one KEK).

## IPC challenge-response authentication

IPC mutual authentication uses the dedicated `ipc_auth_key` subkey. The protocol ([`src/ipc.rs#L1600-L1700`](repo://src/ipc.rs#L1600-L1700), [`run_auth_handshake`](repo://src/ipc.rs#L1900-L2000)):

### Key derivation

- **Encrypted images**: Client derives `master_key = BLAKE2b(session_secret || DEK.ipc_auth_key())` via `combine_auth_keys`.
- **Unencrypted images**: Client uses the 32-byte session secret published in `.image.master` rendezvous file.

The **password never travels on the wire**.

### Handshake transcript

```
Client → Server: AuthChallenge { client_nonce[32], has_password, client_secret_mac }
Server → Client: AuthChallenge { server_nonce[32], server_secret_mac, salt, encrypted, keyslot_blob }
Client → Server: AuthResponse { client_mac }
Server → Client: AuthVerify { server_mac }
```

- **Direction byte** in transcript (0 = client→server, 1 = server→client) prevents tag reflection.
- **client_secret_mac** / **server_secret_mac**: BLAKE2b-MAC keyed by `session_secret` (or `master_key` for v2 handshake) over transcript including nonces, `has_password` flag, filesystem salt, and keyslot blob digest.
- **client_mac** / **server_mac**: BLAKE2b-MAC keyed by `master_key` over transcript with direction byte, both nonces, and salt.

### Security properties

- **10-second handshake timeout** (`AUTH_HANDSHAKE_TIMEOUT`) prevents Slowloris attacks.
- **Pre-auth request limits** (`MAX_PRE_AUTH_REQUESTS=5`, `MAX_PRE_AUTH_FAILURES=3`) bound unauthenticated work.
- **Authenticated streams are pooled** (up to 8 concurrent) to avoid repeated handshakes.
- **Constant-time tag comparison** (`ct_eq_slice`) prevents timing side channels.
- **Master proves it holds the filesystem key** — a client redirected to a fake master detects the redirection.
- **Keyslot blob** included in server challenge for encrypted images, allowing client to unwrap DEK locally.

## Unlocking the encryption key

[`unlock_key_from_block0`](repo://src/encryption.rs#L1112-L1160) automatically uses the keyslot table when present in Block 0 `[256..4096)`, or falls back to legacy direct-KDF `derive_key(password, &sb.encryption_salt)`:

1. Read Block 0, decode `SuperBlock`.
2. If `KeyslotTable` present: iterate password slots, unwrap DEK with provided password (enforcing cumulative KDF budget), verify `table_mac`.
3. Else: derive master key via Argon2id from password + salt, build `EncryptionKey`.
4. Verify `SuperBlock::header_mac` (if `encryption_version >= 3` or `has_header_mac()`).

## Configuration and operational notes

### Creating an encrypted image

- Choose cipher via `EncryptionCipher::parse()` ("aes256-gcm" default, "xchacha20-poly1305" for v2).
- Generate 16-byte salt via `generate_salt()`.
- Derive `EncryptionKey` via `derive_key(password, &salt)`.
- Initialize `SuperBlock` with `encrypted=true`, `encryption_version`, `encryption_salt`.
- Optionally create `KeyslotTable::new_with_password(dek, &sb, password, params)` for multi-slot support.

### Performance considerations

- **v3 (AES)** preferred on hardware with AES-NI; `PrecomputedBatchAead` amortizes key schedule derivation across chunk batches.
- **v2 (XChaCha)** preferred on platforms without AES acceleration; short-message fast path avoids NEON overhead for filenames/small chunks.
- **Pre-expanded AES schedules** (`aes_payload_cipher`, `aes_payload_k1`, `aes_filename_cipher`) constructed once per `EncryptionKey` avoid per-operation key expansion.
- **Thread-local scratch buffers** (`TL_CIPHER_SCRATCH`, `TL_DECOMP_SCRATCH`) in `chunked.rs` avoid heap allocations on steady-state reads.

### Failure modes

| Condition | Error |
|-----------|-------|
| Wrong password / corrupted data | `EncryptionError::DecryptionFailed` |
| Invalid key material | `EncryptionError::InvalidKey` |
| Argon2id parameter out of bounds | `EncryptionError::KeyDerivationFailed` |
| Superblock MAC mismatch | `DecryptionFailed` (downgrade/tamper detected) |
| Keyslot table MAC mismatch | `DecryptionFailed` (slot injection detected) |
| IPC handshake timeout | Connection closed |
| IPC tag mismatch | `ERR_AUTH_FAILED` |
| Seekable file on encrypted FS without `inode.encrypted` | `DecryptionFailed` |

## Extension points

- **KemWrapper / KemUnwrapper** traits in `keyslot.rs` for post-quantum KEM integration (X-Wing = ML-KEM-768 + X25519 stubbed).
- **EncryptionCipher** enum for future AEAD suites.
- **Argon2Params** per-slot for adaptive KDF hardening.
- **PrecomputedBatchAead** abstraction for batch encryption optimization across schemes.
