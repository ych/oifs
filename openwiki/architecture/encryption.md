---
type: "Reference"
title: "Encryption & Key Hierarchy"
description: "Argon2id KDF, BLAKE2b-512 subkeys, XChaCha20-Poly1305 and C2SP XAES-256-GCM AEAD for data, 192-bit SIV and AES-256-GCM-SIV for filenames, and key management."
tags: ["encryption", "cryptography", "security", "argon2id", "xchacha20-poly1305", "xaes-256-gcm", "aes-256-gcm-siv", "siv", "blake2b", "ipc"]
verified:
  - by: openwiki/0.9.0
    at: 2026-12-04T06:48:39.641Z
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
generated: { by: "openwiki/0.9.0", at: "2026-12-04T06:48:39.641Z" }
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

    MasterKey --> derive
    derive --> PayloadKey
    derive --> FilenameSIVKey
    derive --> FilenameCipherKey
    derive --> IPCAuthKey
    derive --> AESPayloadKey
    derive --> AESFilenameKey
    derive --> SB_MAC_Key
```

**Figure**: Encryption key hierarchy — a single 256-bit master key produces seven domain-separated 256-bit subkeys via BLAKE2b-512. The master key is never used directly for any cryptographic operation. Pre-expanded AES-256 key schedules (`aes_payload_cipher`, `aes_payload_k1`, `aes_filename_cipher`) are derived once at `EncryptionKey` construction for v3 performance.

## Key derivation and memory hygiene

### Memory hygiene with ZeroizeOnDrop

[`EncryptionKey`](repo://src/encryption.rs#L50-L111) wraps the master key and all seven subkeys plus pre-expanded AES state with `zeroize` macros:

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
}
```

- When an `EncryptionKey` instance goes out of scope, `ZeroizeOnDrop` automatically executes volatile memory zeroization on all key arrays and pre-expanded state.
- The `fmt::Debug` implementation explicitly overrides formatted output with `EncryptionKey([REDACTED])` ([repo://src/encryption.rs#L128-L130](repo://src/encryption.rs#L128-L130)), preventing secrets from accidentally leaking into log outputs or panic strings.
- `derive_subkey` also zeroizes the intermediate BLAKE2b-512 digest after extracting the 32-byte subkey ([repo://src/encryption.rs#L24-L44](repo://src/encryption.rs#L24-L44)).

### Argon2id password-based key derivation (PBKDF)

Keys are derived from user-supplied passphrases using Argon2id via [`derive_key`](repo://src/encryption.rs#L143-L171):

- **Parameters**: `m = 65,536 KiB (64 MiB)`, `t = 3`, `p = 4` (OWASP / RFC 9106 hardened defaults). Constants are [`ARGON2_M_COST_KIB`](repo://src/encryption.rs#L7-L9), [`ARGON2_T_COST`](repo://src/encryption.rs#L7-L9), [`ARGON2_P_COST`](repo://src/encryption.rs#L7-L9).
- **Salt Management**: A cryptographically secure 16-byte random salt is generated with `OsRng` via [`generate_salt()`](repo://src/encryption.rs#L606-L611). This salt is permanently stored in plaintext within the filesystem's `SuperBlock::encryption_salt` ([repo://src/superblock.rs#L47](repo://src/superblock.rs#L47)).
- **Rainbow Table and GPU Resistance**: Argon2id combines data-dependent and data-independent memory access passes, providing state-of-the-art resistance against both side-channel cache timing attacks and GPU/ASIC password cracking.
- The 256-bit output hash is copied into `EncryptionKey::from_bytes(key)`, which immediately derives the seven domain-separated subkeys via BLAKE2b-512.
- The master key buffer is zeroized immediately after subkey derivation ([repo://src/encryption.rs#L168-L170](repo://src/encryption.rs#L168-L170)).

### BLAKE2b-512 domain-separated subkey derivation

The [`derive_subkey`](repo://src/encryption.rs#L24-L44) function ensures the master key is never reused directly across distinct primitives:

```rust
pub fn derive_subkey(master_key: &[u8; 32], context: &[u8]) -> [u8; 32] {
    debug_assert!(context.len() <= u8::MAX as usize);
    let mut hasher = Blake2b512::new();
    hasher.update(b"OIFS-BLAKE2B-SUBKEY-KDF-V2");
    hasher.update([context.len() as u8]);
    hasher.update(context);
    hasher.update(master_key);
    let mut digest = hasher.finalize_reset();
    let mut subkey = [0u8; 32];
    subkey.copy_from_slice(&digest[..32]);
    digest.zeroize();
    subkey
}
```

Domain separation labels (constants at [repo://src/encryption.rs#L13-L21](repo://src/encryption.rs#L13-L21)):

| Subkey | Context Label | Purpose |
|--------|---------------|---------|
| `payload_key` | `oifs.kdf.v2.payload.xchacha20poly1305` | File & chunk payload encryption (v2) |
| `filename_siv_key` | `oifs.kdf.v2.filename.siv.blake2b` | SIV synthetic nonce derivation (v2) |
| `filename_cipher_key` | `oifs.kdf.v2.filename.aead.xchacha20poly1305` | Filename AEAD encryption (v2) |
| `aes_payload_key` | `oifs.kdf.v3.payload.xaes256gcm` | C2SP XAES-256-GCM payloads (v3) |
| `aes_filename_key` | `oifs.kdf.v3.filename.aes256gcmsiv` | AES-256-GCM-SIV filenames (v3) |
| `ipc_auth_key` | `oifs.kdf.v2.ipc.auth.blake2b` | IPC challenge-response MAC |
| `superblock_mac_key` | `oifs.kdf.v3.superblock.mac.blake2b` | Superblock header MAC |

Each label is distinct and versioned (`v2`/`v3`), guaranteeing cryptographic isolation. Tests verify pairwise distinctness of all subkeys and the master key ([repo://src/encryption.rs#L1670-L1690](repo://src/encryption.rs#L1670-L1690)).

## Encryption schemes (versioning)

The filesystem records `encryption_version` in the superblock ([repo://src/superblock.rs#L47](repo://src/superblock.rs#L47)). Three schemes exist:

| Scheme | Constant | Value | Cipher Suite | AAD |
|--------|----------|-------|--------------|-----|
| Legacy | `ENCRYPTION_SCHEME_LEGACY` | 1 | XChaCha20-Poly1305 | Empty (no binding) |
| Context-bound v2 | `ENCRYPTION_SCHEME_CONTEXT_BOUND` | 2 | XChaCha20-Poly1305 | Binds `inode_id` / `chunk_idx` / `flags` / `parent_inode` |
| Hardware-accelerated v3 | `ENCRYPTION_SCHEME_AES256_GCM_V3` | 3 | XAES-256-GCM (payloads), AES-256-GCM-SIV (filenames) | Same structured AAD as v2 |

- New images always use `ENCRYPTION_SCHEME_AES256_GCM_V3` (default via `ENCRYPTION_SCHEME_DEFAULT`) ([repo://src/encryption.rs#L645-L647](repo://src/encryption.rs#L645-L647)).
- Legacy images (scheme 1) remain readable; their AAD is empty, so ciphertexts can be moved across files/chunks without authentication failure.
- Context-bound v2 images remain readable and writable.
- `file_aad_for_scheme_stack` / `chunk_aad_for_scheme_stack` ([repo://src/encryption.rs#L889-L930](repo://src/encryption.rs#L889-L930)) select the appropriate AAD based on the scheme version.
- Validation rejects:
  - Unencrypted images with non-zero version
  - Encrypted images with unknown version
  - v3 images without `header_mac` ([repo://src/superblock.rs#L585-L595](repo://src/superblock.rs#L585-L595))

## Context-bound Associated Data (AAD)

AAD construction is stack-allocated (zero heap allocations) and domain-separated by a leading kind byte.

| Kind | Constant | Layout (bytes) | Binds |
|------|----------|----------------|-------|
| File | `AAD_KIND_FILE` (0x01) | `[kind][AAD_DOMAIN(11)][inode_id(8)]` = 20 | `inode_id` |
| Chunk | `AAD_KIND_CHUNK` (0x02) | `[kind][AAD_DOMAIN(11)][inode_id(8)][chunk_idx(8)][flags(1)]` = 29 | `inode_id`, `chunk_idx`, `flags` |
| Filename | `AAD_KIND_FILENAME` (0x03) | `[kind][AAD_DOMAIN(11)][parent_inode(8)]` = 20 | `parent_inode` |

- `AAD_DOMAIN = b"OIFS-AAD-v1"` (11 bytes).
- Functions: `file_aad_stack`, `chunk_aad_stack`, `filename_aad_stack` ([repo://src/encryption.rs#L796-L828](repo://src/encryption.rs#L796-L828)).
- Stack-allocated helpers returning `(buf, len)` for zero-copy hot paths: `file_aad_for_scheme_stack`, `chunk_aad_for_scheme_stack` ([repo://src/encryption.rs#L889-L930](repo://src/encryption.rs#L889-L930)).
- Kani proof verifies domain separation and injectivity ([repo://src/encryption.rs#L2055-L2085](repo://src/encryption.rs#L2055-L2085)).

## AEAD encryption/decryption

### File/chunk payloads

**v2 (XChaCha20-Poly1305)**
- **Nonce**: 192-bit (24 bytes) generated via `generate_nonce()` ([repo://src/encryption.rs#L606-L611](repo://src/encryption.rs#L606-L611)) — cryptographically random, unique per encryption.
- **Key**: `payload_key` (256-bit subkey).
- **AAD**: `file_aad_stack(inode_id)` for whole files, `chunk_aad_stack(inode_id, chunk_idx, flags)` for seekable chunks.
- **Operations**: `encrypt_data_for_scheme`, `decrypt_data_for_scheme`, `encrypt_data_in_place_for_scheme`, `decrypt_data_in_place_for_scheme`, `encrypt_with_nonce_prefix_for_scheme`, `decrypt_into_slice_for_scheme` ([repo://src/encryption.rs#L487-L600](repo://src/encryption.rs#L487-L600)).
- **Ciphertext layout**: `[24-byte nonce | ciphertext | 16-byte Poly1305 tag]` (produced by `encrypt_with_nonce_prefix_for_scheme`).

**v3 (C2SP XAES-256-GCM)**
- **Nonce**: 192-bit (24 bytes) — same layout, but only 12 bytes used for AES-GCM after C2SP key derivation.
- **Key**: `aes_payload_key` with pre-expanded `Aes256` schedule and CMAC constant `K1`.
- **Key derivation**: C2SP XAES-256-GCM derives per-nonce `Kx` (256-bit) and `Nx` (96-bit) from the 192-bit nonce using CMAC (`xaes256gcm_derive_subkey_with_cipher`, [repo://src/encryption.rs#L170-L220](repo://src/encryption.rs#L170-L220)).
- **Batch optimization**: `PrecomputedBatchAead` pre-derives the AES-256-GCM key schedule for a batch of chunks sharing `nonce[0..12]`, eliminating per-chunk `OsRng` syscalls and key setup ([repo://src/encryption.rs#L578-L640](repo://src/encryption.rs#L578-L640)).
- **Ciphertext layout**: Same `[24-byte nonce | ciphertext | 16-byte GCM tag]`.

### Short-message scalar fast path (v2 filenames)

On `aarch64` with NEON, the library's `chacha20` crate computes 4 blocks (256 B) per call and discards 3 for short messages — wasting 75% of work on filenames (`≤ 64 B`). A scalar RFC 8439 + XChaCha20 implementation (`xchacha20_poly1305_encrypt_short` / `xchacha20_poly1305_decrypt_short`, [repo://src/encryption.rs#L950-L1065](repo://src/encryption.rs#L950-L1065)) computes only the exact 64-byte blocks needed, remaining **byte-for-byte identical** to the reference implementation (proven by exhaustive test up to 192 bytes [repo://src/encryption.rs#L2130-L2190](repo://src/encryption.rs#L2130-L2190)). Threshold: `SHORT_XCHACHA_THRESHOLD = 192` bytes ([repo://src/encryption.rs#L945](repo://src/encryption.rs#L945)).

- Uses `hchacha20` to derive a 256-bit subkey from the 192-bit nonce's first 16 bytes.
- Generates Poly1305 key from ChaCha20 block 0; encrypts with blocks 1..N.
- All intermediate key material (subkey, Poly1305 key, per-block keystream) is zeroized after use ([repo://src/encryption.rs#L1025-L1060](repo://src/encryption.rs#L1025-L1060)).
- Used automatically by `encrypt_filename` and `decrypt_filename_authenticated` for payloads ≤ 192 bytes.

## Filename encryption

### v2: 192-bit SIV (deterministic, collision-resistant)

**Construction**

1. **Synthetic nonce (SIV)**: 24-byte (192-bit) derived via BLAKE2b-512 keyed by `filename_siv_key`:
   ```
   nonce = BLAKE2b-512("OIFS_SIV_FILENAME_V2_XCHACHA20" || filename_siv_key || parent_inode(8) || name)[0..24]
   ```
   ([`derive_filename_siv_nonce`](repo://src/encryption.rs#L1115-L1135))

2. **AEAD encryption**: XChaCha20-Poly1305 with `filename_cipher_key`, the 24-byte nonce, and `filename_aad_stack(parent_inode)` as AAD.

3. **Output format**: ASCII string `_e_` + Base64URL-unpadded(`nonce(24) || ciphertext || tag(16)`). Prefix `_e_` marks encrypted entries ([repo://src/encryption.rs#L1110](repo://src/encryption.rs#L1110)).

**Security properties**

- **Deterministic**: Same `(key, parent_inode, name)` → identical ciphertext. Enables directory listing without decryption.
- **Tweakable**: Different `parent_inode` → different ciphertext for same name. Prevents cross-directory correlation.
- **Authentication**: Poly1305 tag covers ciphertext + AAD (parent inode). Tampering detected.
- **SIV verification**: On decryption, the derived nonce is recomputed from candidate plaintext and compared in constant time (`ct_eq_slice`). Rejects ciphertexts where nonce was forged ([repo://src/encryption.rs#L1395-L1410](repo://src/encryption.rs#L1395-L1410)).
- **Legacy fallback**: Reads v1 12-byte `ChaCha20Poly1305` format (`OIFS_SIV_FILENAME_V1`) for backward compatibility when `encryption_version < ENCRYPTION_SCHEME_CONTEXT_BOUND` ([repo://src/encryption.rs#L1260-L1318](repo://src/encryption.rs#L1260-L1318)). Anti-downgrade: v1 tokens rejected on v2+ images.

### v3: RFC 8452 AES-256-GCM-SIV (deterministic, misuse-resistant)

**Construction**

1. **Nonce**: 12-byte deterministic nonce = `"OFN3" || parent_inode(8)` ([`filename_aes_gcmsiv_nonce`](repo://src/encryption.rs#L1223-L1230)).
2. **AAD**: `filename_aad_stack(parent_inode)` (same as v2).
3. **Encryption**: AES-256-GCM-SIV with `aes_filename_key` (pre-expanded `Aes256GcmSiv` instance).
4. **Output format**: Same `_e_` + Base64URL-unpadded(`ciphertext || tag(16)`) — **no stored nonce**, saving 24 bytes per filename.

**Security properties**

- **Deterministic**: Same `(key, parent_inode, name)` → identical ciphertext.
- **Tweakable**: Different `parent_inode` → different ciphertext (nonce and AAD both bind `parent_inode`).
- **Misuse-resistant**: GCM-SIV tolerates nonce reuse without catastrophic failure (though nonces are unique per directory by construction).
- **Compact wire format**: Ciphertext is exactly `len(name) + 16` bytes before Base64. Fits ~170-byte filenames in 255-char directory entry limit.
- **Anti-downgrade**: v2 tokens rejected on v3 images; v3 tokens rejected on v2 images ([repo://src/encryption.rs#L1850-L1870](repo://src/encryption.rs#L1850-L1870)).

```mermaid
sequenceDiagram
    participant User as User (password)
    participant KDF as Argon2id KDF
    participant Master as Master Key (32 B)
    participant Subkeys as BLAKE2b Subkey Derivation
    participant Payload_v2 as XChaCha20-Poly1305 (payload_key)
    participant Payload_v3 as C2SP XAES-256-GCM (aes_payload_key)
    participant Filename_v2 as SIV + XChaCha20-Poly1305 (filename_*_keys)
    participant Filename_v3 as AES-256-GCM-SIV (aes_filename_key)
    participant IPC as BLAKE2b-MAC (ipc_auth_key)
    participant SB as BLAKE2b-MAC (superblock_mac_key)

    User->>KDF: password + salt (16 B)
    KDF->>Master: 256-bit hash (m=64MiB, t=3, p=4)
    Master->>Subkeys: "OIFS-BLAKE2B-SUBKEY-KDF-V2" || len(ctx) || ctx || master
    Subkeys->>Payload_v2: payload_key (v2)
    Subkeys->>Filename_v2: filename_siv_key, filename_cipher_key (v2)
    Subkeys->>Payload_v3: aes_payload_key + pre-expanded schedule (v3)
    Subkeys->>Filename_v3: aes_filename_key + pre-expanded AES-GCM-SIV (v3)
    Subkeys->>IPC: ipc_auth_key
    Subkeys->>SB: superblock_mac_key
```

## Seekable 64 KiB chunk encryption

### Write path

In `DiskManager::prepare_chunk_payload` / `prepare_chunk_payload_with_batch` ([repo://src/disk/chunked.rs#L288-L465](repo://src/disk/chunked.rs#L288-L465)):

1. If compression yields smaller output, use compressed data; otherwise use raw 64 KiB chunk.
2. Generate fresh 24-byte nonce via `generate_nonce()` (or use batch nonce from `PrecomputedBatchAead`).
3. Build AAD via `chunk_aad_for_scheme_stack(inode_id, chunk_idx, flags, scheme)` where `flags` is `FLAG_COMPRESSED` (1) or `FLAG_RAW` (2).
4. Encrypt with `encrypt_with_nonce_prefix_for_scheme` → `[nonce | ciphertext | tag]`.
5. Store payload in the chunk's block run; record `compressed_len` and `block_count` in `ChunkEntry`.

**Batch optimization (v3)**: `PrecomputedBatchAead::new` pre-derives the AES-256-GCM key schedule bound to `batch_seed[0..12]`. `derive_batch_chunk_nonce` produces unique nonces per chunk by varying only the last 8 bytes, allowing the same `Kx` to be reused across all chunks in a write ([repo://src/encryption.rs#L578-L640](repo://src/encryption.rs#L578-L640)).

### Read path

In `DiskManager::read_single_chunk_into` ([repo://src/disk/chunked.rs#L420-L700](repo://src/disk/chunked.rs#L420-L700)):

1. Read ciphertext from block run (handles both mmap and pread via thread-local scratch buffers).
2. Extract 24-byte nonce, ciphertext+tag.
3. Rebuild identical AAD via `chunk_aad_for_scheme_stack(inode_id, chunk_idx, flags, scheme)`.
4. Decrypt with `decrypt_into_slice_for_scheme` directly into caller's destination buffer (zero intermediate copy for the happy path).
5. If compressed, decompress with Zstd into destination.

### Security properties

- **Per-chunk unique nonce**: Fresh 24-byte random nonce per encryption (or batch-derived unique nonce).
- **AAD binding**: `inode_id`, `chunk_idx`, and `flags` prevent chunk reordering, rollback, or cross-file injection.
- **Flag authentication**: Compressed vs. raw flag is authenticated; an attacker cannot flip the flag to bypass decompression or cause type confusion.
- **Encrypted inode requirement**: On encrypted filesystems, seekable files must have `inode.encrypted = true`; otherwise reads fail with `DecryptionFailed` ([repo://src/disk/chunked.rs#L515-L519](repo://src/disk/chunked.rs#L515-L519)).

## IPC challenge-response authentication

### Protocol

1. **Client → Server**: `AuthChallenge { client_nonce[32], has_password }`
2. **Server → Client**: `AuthChallenge { server_nonce[32], salt[16], encrypted }`
3. **Client → Server**: `AuthResponse { client_mac[32] }`
4. **Server → Client**: `AuthVerify { server_mac[32] }` (mutual authentication)

### Transcript construction

```rust
transcript = direction(1) || client_nonce(32) || server_nonce(32) || salt(16)
```
- `direction = 0` for client→server, `1` for server→client (prevents tag reflection).
- MAC = `BLAKE2b-MAC(ipc_auth_key, transcript, personal="oifs-ipc-auth-v1")` via `blake2::Blake2bMac512` ([repo://src/ipc.rs#L527-L540](repo://src/ipc.rs#L527-L540)).
- Constants: `AUTH_NONCE_LEN=32`, `AUTH_MAC_LEN=32`, `AUTH_SECRET_LEN=32`, `AUTH_DOMAIN=b"oifs-ipc-auth-v1"` ([repo://src/ipc.rs#L499-L508](repo://src/ipc.rs#L499-L508)).

### Key source

- **Encrypted images**: Client derives `ipc_auth_key` from password + salt (same Argon2id+BLAKE2b derivation as master). Password never travels on the wire.
- **Unencrypted images**: Master generates a 32-byte session secret via `generate_auth_secret()`, publishes hex-encoded in `.image.master` rendezvous file (`auth_token` field); client reads and uses directly ([repo://src/ipc.rs#L2112-L2135](repo://src/ipc.rs#L2112-L2135)).

### Security properties

- **10-second handshake timeout** (`AUTH_HANDSHAKE_TIMEOUT`) prevents Slowloris attacks ([repo://src/ipc.rs#L521](repo://src/ipc.rs#L521)).
- **Authenticated streams are pooled** — the client maintains a single authenticated connection to the master and reuses it for multiple requests, avoiding repeated handshakes ([repo://src/ipc.rs#L1407-L1412](repo://src/ipc.rs#L1407-L1412)).
- **Constant-time tag comparison** (`ct_eq` using `ct_eq_slice`) prevents timing side channels ([repo://src/ipc.rs#L542-L548](repo://src/ipc.rs#L542-L548)).
- Password verifier stored in `DiskManagerInner` uses BLAKE2b-512 with domain `OIFS-PWD-VERIFIER-V1` over `ipc_auth_key || password` ([repo://src/disk.rs#L1915-L1928](repo://src/disk.rs#L1915-L1928)).

## Superblock integrity (anti-downgrade)

- `compute_superblock_mac` / `verify_superblock_mac` ([repo://src/encryption.rs#L1075-L1100](repo://src/encryption.rs#L1075-L1100)) use `superblock_mac_key` to compute a BLAKE2b-256 MAC over `sb.header_mac_canonical_bytes()` with personalization `OIFS-SUPERBLOCK-MAC-V1`.
- MAC is guaranteed non-zero so `header_mac == [0u8; 32]` unambiguously distinguishes pre-MAC legacy headers.
- Validation ensures v3 encrypted images have a valid MAC; unencrypted images must have zero version and zero MAC ([repo://src/superblock.rs#L585-L595](repo://src/superblock.rs#L585-L595)).
- MAC covers `encryption_version`, `encryption_salt`, `format_version`, and all layout fields, preventing downgrade and parameter tampering.

## Per-filesystem key hierarchy and key rotation considerations

### Current design

- **Single master key per filesystem**: All files, chunks, and filenames derive from the same `EncryptionKey` hierarchy (master + 7 subkeys).
- **Per-object nonces**: Files and chunks use fresh random 192-bit nonces per encryption. Filenames use deterministic SIV nonces (v2) or directory-bound GCM-SIV nonces (v3).
- **AAD binding**: Context-bound schemes (v2/v3) bind ciphertexts to their logical location (`inode_id`, `chunk_idx`, `flags`, `parent_inode`), preventing cut-and-paste and rollback attacks.

### Key rotation implications

| Operation | Current support | Notes |
|-----------|----------------|-------|
| Password change | Requires full re-encryption | Master key changes → all subkeys change → all ciphertexts must be rewritten. |
| Subkey rotation | Not supported | No mechanism to rotate individual subkeys without changing master key. |
| Scheme upgrade | Supported (legacy → v2 → v3) | New files use v3; existing v1/v2 files readable but not automatically upgraded. |
| Master key rotation | Not supported | Would require re-encrypting entire filesystem (all files, chunks, filenames, inodes). |

**Design note**: The filesystem stores `encryption_salt` (16 B) and `encryption_version` (1 B) in the superblock. A key rotation feature would need:
1. A new salt + Argon2id derivation → new master key.
2. Re-encryption of every payload, chunk, and filename.
3. Atomic superblock update with new salt/version.
4. Crash-safe journaling of the re-encryption operation (supported via existing WAL).
