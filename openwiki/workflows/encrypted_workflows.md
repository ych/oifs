---
type: workflow
title: Encrypted Filesystem Workflows
description: Step-by-step guide for creating, opening, and using encrypted OIFS images including password management, key derivation, context-bound AEAD, filename encryption (SIV), IPC authentication, keyslot management (password/raw key/KEM slots), and the key hierarchy.
tags: [encryption, workflow, cli, security, key-derivation, aead, siv, keyslot]
verified:
  - by: openwiki/0.9.0
    at: 2026-12-08T19:50:59.331Z
sources:
  - id: openwiki-source-c4c0d1a8305275c15968c047
    resource: repo://src/bin/oifs.rs
  - id: openwiki-source-f9183fa58bb2f10bacc5bd4c
    resource: repo://src/disk.rs
  - id: openwiki-source-115024023ade9f243c6b4ec3
    resource: repo://src/disk/maintenance.rs
  - id: openwiki-source-88657ea41344918d5e874716
    resource: repo://src/encryption.rs
  - id: openwiki-source-ef0afc6eaf5c925c9975314d
    resource: repo://src/ipc.rs
  - id: openwiki-source-32f1512ef9415ecb8e7277f7
    resource: repo://src/keyslot.rs
  - id: openwiki-source-c1e8d5f8bb6497980a6b4166
    resource: repo://src/session.rs
  - id: openwiki-source-ff3c4fb65b984fb93a3255ec
    resource: repo://src/superblock.rs
generated: { by: "openwiki/0.9.0", at: "2026-12-08T19:50:59.331Z" }
---

# Encrypted Filesystem Workflows

This guide covers the complete workflow for working with encrypted OIFS (Optimized Image File System) images, from initial creation through daily operations and advanced keyslot management.

## Creating an Encrypted Filesystem

To create a new encrypted OIFS image, use the `create` command with the `--encrypt` flag:

```bash
# Basic encrypted image (100 MB) — uses AES-256-GCM by default (encryption_version=3)
oifs -i myimage.img create --size 100 --encrypt

# Explicitly choose XChaCha20-Poly1305 (encryption_version=2)
oifs -i myimage.img create --size 100 --encrypt --cipher xchacha20-poly1305

# Encrypted image with metadata journaling (crash-safe metadata)
oifs -i myimage.img create --size 100 --encrypt --journal

# Custom Argon2id parameters (memory in KiB, iterations, parallelism)
oifs -i myimage.img create --size 100 --encrypt --argon2-mem-kib 131072 --argon2-time 4 --argon2-lanes 8
```

### What Happens During Creation

When you create an encrypted image with `--encrypt`:

1. **Salt Generation**: A cryptographically secure 16-byte random salt is generated via `OsRng` and stored in the superblock (`SuperBlock::encryption_salt`).
2. **Password Acquisition**: The system obtains the password in this precedence order:
   - `--password` command-line argument
   - `OIFS_PASSWORD` environment variable
   - Interactive prompt (with confirmation; suppressed in `--json` mode)
   - `--password-file` (reads from file, trailing newline trimmed)
   - `--password-fd` (reads from inherited file descriptor, Unix only)
3. **Key Derivation**: The password is hashed using **Argon2id** with OWASP/RFC 9106 hardened parameters:
   - Memory cost: **64 MiB** (`m = 65,536 KiB`)
   - Time cost: **3 iterations** (`t = 3`)
   - Parallelism: **4 lanes** (`p = 4`)
   - Output: 256-bit master key
   - *Custom parameters via `--argon2-mem-kib`, `--argon2-time`, `--argon2-lanes` are persisted per-keyslot and validated against DoS bounds (m ≥ 8×p KiB, m ≤ 1 GiB, t ≤ 32, p ≤ 16).*
4. **Subkey Derivation**: The 256-bit master key is immediately split into **domain-separated 256-bit subkeys** via BLAKE2b-512:
   - `payload_key` → file/chunk AEAD (XChaCha20-Poly1305 for v2, C2SP XAES-256-GCM for v3)
   - `filename_siv_key` → BLAKE2b-512 synthetic nonce for filename SIV (v2)
   - `filename_cipher_key` → filename XChaCha20-Poly1305 AEAD (v2)
   - `ipc_auth_key` → IPC challenge-response authentication (BLAKE2b MAC)
   - `aes_payload_key` → file/chunk C2SP XAES-256-GCM AEAD (v3)
   - `aes_filename_key` → filename RFC 8452 AES-256-GCM-SIV AEAD (v3)
   - `superblock_mac_key` → SuperBlock header MAC anti-downgrade protection
   - `keyslot_mac_key` → Keyslot table MAC authentication
5. **Keyslot Initialization**: A Block 0 `KeyslotTable` is created containing the initial Argon2id password slot wrapping the DEK (data encryption key). The table is authenticated with a BLAKE2b-256 MAC bound to the DEK and superblock header.
6. **Scheme Selection**: New images default to **hardware-accelerated AEAD** (`encryption_version = 3`, C2SP XAES-256-GCM + AES-256-GCM-SIV). Use `--cipher xchacha20-poly1305` for **context-bound XChaCha20-Poly1305** (`encryption_version = 2`). The legacy scheme (`encryption_version = 1`, empty AAD) is readable but not created.
7. **Filesystem Initialization**: The image is created with the derived keys and encryption enabled.

### Cipher Selection

| `--cipher` Value | Encryption Version | Payload AEAD | Filename AEAD |
|------------------|-------------------|--------------|---------------|
| `aes256-gcm` (default) | 3 | C2SP XAES-256-GCM (24-byte nonce) | RFC 8452 AES-256-GCM-SIV |
| `xchacha20-poly1305` | 2 | XChaCha20-Poly1305 (24-byte nonce) | XChaCha20-Poly1305 SIV |

Version 3 (AES-256-GCM) is the default for new images because it benefits from AES-NI hardware acceleration on modern CPUs. Version 2 (XChaCha20-Poly1305) remains fully supported and is preferred on platforms without AES-NI or for compliance requirements.

### Password Requirements

- **Cannot be empty** — rejected at creation time
- **Warning issued** if shorter than 8 characters (interactive mode only; not in `--json` mode)
- **JSON mode** (`--json`): password **must** be provided via `--password`, `--password-file`, `--password-fd`, or `OIFS_PASSWORD` (no interactive prompt)
- Password confirmation required during interactive creation

### Two Creation Variants

| Command | Function | Journaling |
|---------|----------|------------|
| `DiskManager::create_encrypted` / `OifsSession::create_encrypted_with_cipher` | Standard encrypted image | No |
| `DiskManager::create_encrypted_journaled` / `OifsSession::open_journaled_with_mode` | Encrypted + metadata journaling | Yes (metadata WAL) |

Journaling provides crash-safe metadata updates (inode table, bitmaps) but adds a small write overhead.

---

## Opening an Encrypted Filesystem

When opening an existing encrypted image, the system automatically detects encryption by attempting to open without credentials. If a password is required, it returns `DiskManagerError::PasswordRequired`, and the CLI follows this precedence:

1. **`--password`** command-line argument
2. **`--password-file`** path (reads file, trailing newline trimmed)
3. **`--password-fd`** integer (reads from inherited Unix file descriptor)
4. **`OIFS_PASSWORD`** environment variable
5. **Interactive prompt** (hidden input) — *disabled in `--json` mode*

```bash
# Interactive password prompt
oifs -i myimage.img ls

# Using password flag
oifs -i myimage.img --password mysecret put hostfile.txt

# Using password file (64 KiB max)
oifs -i myimage.img --password-file /run/secrets/img_pwd put hostfile.txt

# Using environment variable
export OIFS_PASSWORD=mysecret
oifs -i myimage.img get remote.txt

# JSON mode (requires explicit password source)
oifs -i myimage.img --json --password mysecret ls
```

### Keyslot-Based Unlock

The Block 0 `KeyslotTable` (if present) is decoded first. The CLI tries each Argon2id password slot with the provided password; if one unwraps the DEK successfully and the table MAC verifies, the image opens. If no keyslot table exists (legacy direct-KDF images), the password is hashed directly with the superblock salt (`derive_key(password, salt)`).

### IPC Authentication Handshake (Client Mode)

When running in **Local** or **Network** session mode (not Standalone), the client authenticates with the master process via a **challenge-response protocol** — the password **never travels over the wire**:

1. Client generates random `client_nonce`, sends `AuthChallenge { client_nonce, has_password }`
2. Master responds with `AuthChallenge { server_nonce, salt, encrypted }` indicating whether it expects a password (`encrypted = true`) or session secret (`encrypted = false`)
3. Client derives the appropriate subkey:
   - If `has_password = true`: derives `ipc_auth_key` from password + salt via Argon2id
   - If `has_password = false`: uses the published session secret directly
4. Client computes `client_mac = BLAKE2b(ipc_auth_key, transcript(0, client_nonce, server_nonce, salt))` and sends `AuthResponse { client_mac }`
5. Master verifies `client_mac`, computes its own `server_mac = BLAKE2b(ipc_auth_key, transcript(1, ...))`, and responds with `AuthVerify { server_mac }`
6. Client verifies `server_mac` — mutual authentication complete

**Critical properties**:
- **Mutual authentication**: Client verifies it talks to the genuine master; master verifies client knows the credential
- **No password exposure**: Only MACs transit; the password stays client-side
- **Encrypted vs plain images**: Master rejects password for unencrypted images, rejects session secret for encrypted images
- **DoS protection**: Cumulative Argon2id `sum(m_cost_kib × t_cost)` across all password slots is bounded to 4 GiB·iter per authentication attempt

---

## Read-Only Encrypted Mounts

OIFS supports opening encrypted images in strictly read-only mode with zero disk writes, using shared advisory file locks (`F_RDLCK`):

```bash
# Read-only mount with password prompt
oifs -i secure.img --read-only ls

# Read-only with environment variable password
OIFS_PASSWORD=mysecret oifs -i secure.img --read-only cat file.txt
```

**Properties**:
- Opens the image file with `O_RDONLY` — works on `0444` permission files
- Acquires a shared file lock (`F_RDLCK`), allowing **multiple concurrent read-only processes** while rejecting concurrent read-write mounts (`F_WRLCK`)
- Under `StorageMode::Mmap`, maps the image `PROT_READ` with full zero-copy slice support
- On journaled images, verifies with zero disk writes that `0` unrecovered transactions remain pending in the WAL ring
- Available via `--read-only` CLI flag or `DiskManager::open_read_only_with_password()` / `open_read_only_with_storage_mode()`

---

## Using Encrypted Filesystems

Once successfully opened, all filesystem operations work transparently:

- **Data Encryption**: File contents encrypted/decrypted on-the-fly using the selected AEAD cipher (XAES-256-GCM v3 or XChaCha20-Poly1305 v2) with unique 192-bit (24-byte) nonces per file/chunk
- **Filename Encryption**: Filenames encrypted deterministically using **SIV (v2)** or **AES-256-GCM-SIV (v3)**, parent inode as tweak, producing `_e_` prefixed Base64URL names
- **Directory Operations**: Listings show decrypted filenames while maintaining encrypted storage
- **All Commands Work**: `put`, `get`, `ls`, `mkdir`, `append`, `analyze`, `defrag`, `fsck`, `migrate` function identically to unencrypted filesystems

---

## Encryption Schemes

OIFS supports three encryption scheme versions stored in `SuperBlock::encryption_version`:

| Scheme | Constant | Value | AAD Behavior | Use Case |
|--------|----------|-------|--------------|----------|
| **Legacy** | `ENCRYPTION_SCHEME_LEGACY` | `1` | Empty AAD (`Vec::new()`) — no binding | Pre-v2 images; readable but not created |
| **Context-Bound (v2)** | `ENCRYPTION_SCHEME_CONTEXT_BOUND` | `2` | Structured AAD binding `inode_id` (file) or `inode_id`, `chunk_idx`, `flags` (chunk) | `--cipher xchacha20-poly1305` |
| **Hardware-Accelerated (v3, default)** | `ENCRYPTION_SCHEME_AES256_GCM_V3` | `3` | C2SP XAES-256-GCM for payloads; RFC 8452 AES-256-GCM-SIV for filenames | Default for new images (`--cipher aes256-gcm`) |

### Context-Bound AAD Structure (v2/v3)

The Associated Data binds ciphertext to its context, preventing chunk reordering, rollback, or cross-file injection:

```text
File AAD (20 bytes):
  [0]     = 0x01 (AAD_KIND_FILE)
  [1..12] = "OIFS-AAD-v1" (11-byte domain separator)
  [12..20]= inode_id (u64, little-endian)

Chunk AAD (29 bytes):
  [0]     = 0x02 (AAD_KIND_CHUNK)
  [1..12] = "OIFS-AAD-v1"
  [12..20]= inode_id (u64, little-endian)
  [20..28]= chunk_idx (u64, little-endian)
  [28]    = flags (u8: FLAG_EMPTY=0, FLAG_COMPRESSED=1, FLAG_RAW=2)

Filename AAD (20 bytes):
  [0]     = 0x03 (AAD_KIND_FILENAME)
  [1..12] = "OIFS-AAD-v1"
  [12..20]= parent_inode (u64, little-endian)
```

Stack-allocated helpers (`file_aad_for_scheme_stack`, `chunk_aad_for_scheme_stack`) avoid heap allocations on the hot path.

**Legacy images remain readable** because `file_aad_for_scheme` / `chunk_aad_for_scheme` return empty AAD for `scheme < ENCRYPTION_SCHEME_CONTEXT_BOUND`.

### v3 C2SP XAES-256-GCM (Payloads)

- **C2SP** (Cryptography Suite Proposal) XAES-256-GCM: single-pass AES-256-GCM with 24-byte nonce, AAD binding
- Derives per-chunk `(Kx, Nx)` from batch seed nonce[0..12] using pre-expanded AES-256 key schedule and precomputed CMAC K1
- Reuses one derived `AES-256-GCM` key schedule across all chunks in a write batch for performance

### v3 AES-256-GCM-SIV (Filenames)

- **RFC 8452** deterministic AEAD: `AES-256-GCM-SIV` with 12-byte nonce = `"OFN3" || parent_inode` (4+8 bytes)
- Parent inode bound in both nonce and AAD (`_e_<ct||tag>`) for directory isolation
- No SIV verification step needed — SIV security built into the primitive

---

## Filename Encryption

Plain directory entries expose filename patterns, extensions, and directory topology. OIFS encrypts filenames deterministically:

### Version 2 (XChaCha20-Poly1305 SIV) — `--cipher xchacha20-poly1305`

**Encryption Process (`encrypt_filename`)**:

1. **SIV Nonce Derivation** (24 bytes / 192 bits):
   ```
   nonce = BLAKE2b-512(
     "OIFS_SIV_FILENAME_V2_XCHACHA20" || filename_siv_key || parent_inode || plaintext_name
   )[0..24]
   ```
   - Parent inode mixed in → same filename in different directories produces **unrelated ciphertexts**
   - Domain-separated `filename_siv_key` isolates from other subkeys

2. **AAD Binding**: `filename_aad_stack(parent_inode)` binds ciphertext to its parent directory

3. **AEAD Encryption**: XChaCha20-Poly1305 with `filename_cipher_key`, 24-byte SIV nonce, and AAD

4. **Encoding**: `[24-byte nonce | ciphertext | 16-byte tag]` → unpadded Base64URL → prefix `_e_`

**Output format**: `_e_` + Base64URLUnpadded(`nonce || ciphertext || tag`)

**Decryption & Verification (`decrypt_filename_authenticated`)**:

1. Strip `_e_` prefix, decode Base64URL
2. Split into `nonce (24)`, `ciphertext`, `tag (16)`
3. Decrypt with `filename_cipher_key`, SIV nonce, and parent-inode-bound AAD
4. **SIV Verification**: Re-compute synthetic nonce from candidate plaintext; compare in constant time (`ct_eq_slice`)
   - Prevents ciphertext manipulation even if AEAD key were compromised
5. **Legacy Fallback**: If v2 decryption fails, tries legacy 12-byte `ChaCha20Poly1305` format (`OIFS_SIV_FILENAME_V1`) for backward compatibility (only allowed when `encryption_version < 2`)

### Version 3 (AES-256-GCM-SIV) — `--cipher aes256-gcm` (default)

**Encryption Process**:

1. **Nonce**: 12 bytes = `"OFN3" || parent_inode` (4+8 bytes)
2. **AAD**: `filename_aad_stack(parent_inode)` (same 20-byte structure)
3. **AEAD Encryption**: AES-256-GCM-SIV with `aes_filename_key`, 12-byte nonce, and AAD
4. **Encoding**: `ciphertext || 16-byte tag` → unpadded Base64URL → prefix `_e_`

**Output format**: `_e_` + Base64URLUnpadded(`ciphertext || tag`)

**Decryption**: Direct AES-256-GCM-SIV decryption with same nonce and AAD; no separate SIV verification needed.

### Security Properties (Both Versions)

- **Deterministic**: Same `(parent_inode, filename)` → same ciphertext → enables $O(1)$ directory lookups
- **Directory isolation**: Parent inode in both nonce/SIV and AAD prevents cross-directory correlation
- **Authentication**: Poly1305 tag + SIV verification (v2) or SIV primitive (v3) ensures integrity and origin authentication
- **Prefix identification**: `_e_` prefix allows instant recognition during directory traversal
- **Already-encrypted names** (starting with `_e_`) are encrypted again (never stored in plaintext)

---

## Keyslot Management (KEK → DEK)

OIFS uses a **keyslot architecture** separating Key Encryption Keys (KEKs) from the Data Encryption Key (DEK). The DEK is a randomly generated 256-bit key created at image creation and never derived from a password directly. Instead, each keyslot wraps the same DEK under a different KEK mechanism.

### Keyslot Kinds

| Kind | Value | KEK Source | Use Case |
|------|-------|------------|----------|
| `Argon2idPassword` | 1 | Password + per-slot salt + Argon2id params | Standard user passwords |
| `RawKey256` | 2 | Explicit 32-byte raw key (e.g., from KMS/HSM) | Recovery keys, automation |
| `XWingMlKem768X25519` | 3 | Hybrid post-quantum KEM encapsulation | Future PQC recipients |

Each slot stores: `slot_id`, `kind`, KEK-specific payload (salt+params+nonce+wrapped_dek for Argon2id; key_id+nonce+wrapped_dek for raw; recipient_id+kem_ct+nonce+wrapped_dek for X-Wing), and the table MAC authenticates all slots plus superblock header under the DEK's `keyslot_mac_key`.

### Keyslot Commands

```bash
# List all keyslots
oifs -i secure.img keyslot list

# Add a secondary password slot (prompts for new password)
oifs -i secure.img keyslot add-password

# Add password with custom Argon2id parameters
oifs -i secure.img keyslot add-password --new-password newpass --argon2-mem-kib 131072 --argon2-time 4 --argon2-lanes 8

# Add a raw 256-bit recovery key slot (generate key_id + raw_kek externally)
# Note: This requires programmatic use of DiskManager::add_raw_key_slot()

# Remove a keyslot by ID (refuses to remove the last remaining slot)
oifs -i secure.img keyslot remove 2
```

### Properties

- **Multiple independent credentials**: Each password slot has its own salt and Argon2id parameters; compromise of one does not affect others
- **Per-slot parameter tuning**: High-value keyslots can use heavier Argon2id parameters (`m=1 GiB, t=32, p=16`) while interactive ones use defaults
- **Atomic updates**: `add_password_slot`, `remove_slot`, `replace_password_slot` recompute the table MAC under the DEK
- **DoS bounds**: On unlock, cumulative `sum(m_cost_kib × t_cost)` across tried password slots ≤ 4 GiB·iter
- **Legacy fallback**: Images without a keyslot table (created before keyslot support) unlock via direct `derive_key(password, superblock_salt)` and are fully readable

### Key Rotation

**The DEK itself is immutable** once the image is created. Rotation is achieved by:
- Adding new keyslots (`keyslot add-password`, raw key, or KEM)
- Removing compromised keyslots (`keyslot remove`)
- Replacing a password slot's password and/or parameters (`replace_password_slot` — programmatic only)

There is **no re-encryption of file data** during keyslot changes because the DEK remains constant.

---

## Key Hierarchy

```
Password (per-slot)
   │
   ▼
Argon2id (per-slot m/t/p) + 16-byte salt (per-slot)
   │
   ▼
KEK (256-bit) ──▶ derive_subkey(KEK, "oifs.kdf.v4.keyslot.wrap.xaes256gcm") ──▶ wrap_key
   │                                                                          │
   │                                                                          ▼
   │                                                                  C2SP XAES-256-GCM
   │                                                                  (24-byte nonce, AAD)
   │                                                                  │
   ▼                                                                  ▼
┌──────────────────────────────────────────────────────────────────────────────┐
│                         MASTER KEY (256-bit) [from slot unwrap]             │
│           (32-byte DEK unwrapped from selected keyslot)                      │
└──────────────────────────────────────────────────────────────────────────────┘
   │
   ├─── derive_subkey(master, "oifs.kdf.v2.payload.xchacha20poly1305") ──▶ payload_key (256-bit)
   │                                                                         │
   │                                                                         ├─── XChaCha20-Poly1305 file payloads (v2)
   │                                                                         └─── XChaCha20-Poly1305 chunk payloads (v2)
   │
   ├─── derive_subkey(master, "oifs.kdf.v2.filename.siv.blake2b") ──────▶ filename_siv_key (256-bit)
   │                                                                         │
   │                                                                         └─── BLAKE2b-512 synthetic nonce for SIV (v2)
   │
   ├─── derive_subkey(master, "oifs.kdf.v2.filename.aead.xchacha20poly1305") ─▶ filename_cipher_key (256-bit)
   │                                                                         │
   │                                                                         └─── XChaCha20-Poly1305 filename AEAD (v2)
   │
   ├─── derive_subkey(master, "oifs.kdf.v2.ipc.auth.blake2b") ──────────▶ ipc_auth_key (256-bit)
   │                                                                         │
   │                                                                         └─── BLAKE2b IPC challenge-response
   │
   ├─── derive_subkey(master, "oifs.kdf.v3.payload.xaes256gcm") ─────────▶ aes_payload_key (256-bit)
   │                                                                         │
   │                                                                         ├─── Pre-expanded AES-256 cipher schedule
   │                                                                         ├─── Precomputed CMAC K1 constant
   │                                                                         └─── C2SP XAES-256-GCM file/chunk payloads (v3)
   │
   ├─── derive_subkey(master, "oifs.kdf.v3.filename.aes256gcmsiv") ──────▶ aes_filename_key (256-bit)
   │                                                                         │
   │                                                                         └─── Pre-expanded AES-256-GCM-SIV cipher (v3)
   │
   ├─── derive_subkey(master, "oifs.kdf.v3.superblock.mac.blake2b") ─────▶ superblock_mac_key (256-bit)
   │                                                                         │
   │                                                                         └─── SuperBlock header MAC anti-downgrade
   │
   └─── derive_subkey(master, "oifs.kdf.v4.keyslot.mac.blake2b") ────────▶ keyslot_mac_key (256-bit)
                                                                             │
                                                                             └─── Keyslot table MAC authentication
```

### Key Derivation Function

```rust
fn derive_subkey(master_key: &[u8; 32], context: &[u8]) -> [u8; 32] {
    let mut hasher = Blake2b512::new();
    hasher.update(b"OIFS-BLAKE2B-SUBKEY-KDF-V2");
    hasher.update([context.len() as u8]);
    hasher.update(context);
    hasher.update(master_key);
    let digest = hasher.finalize();
    let mut subkey = [0u8; 32];
    subkey.copy_from_slice(&digest[..32]);
    subkey
}
```

### Memory Hygiene

- `EncryptionKey` struct wraps all subkeys with `Zeroize` + `ZeroizeOnDrop`
- All keys zeroized on drop (volatile memory erase)
- `Debug` implementation shows `EncryptionKey([REDACTED])` — no secrets in logs/panics
- `Zeroizing` wrapper used for temporary password/derived key handling in CLI/IPC

---

## Password Management

### Sources (Precedence Order)

| Source | CLI Flag | Env Var | Interactive | JSON Mode |
|--------|----------|---------|-------------|-----------|
| Create / Open | `--password` | `OIFS_PASSWORD` | Prompt (+ confirm on create) | Required explicit |
| Create / Open | `--password-file` | — | — | Supported |
| Create / Open | `--password-fd` (Unix) | — | — | Supported |
| Keyslot add | `--new-password` | `OIFS_NEW_PASSWORD` | Prompt (+ confirm) | Required explicit |
| Keyslot add | `--new-password-file` | — | — | Supported |
| Keyslot add | `--new-password-fd` (Unix) | — | — | Supported |

### Best Practices

- **Avoid `--password` in scripts** — appears in process lists (`ps aux`)
- **Prefer `--password-file` or `OIFS_PASSWORD`** or interactive prompt for manual use
- **Automation**: Use `--password-file` with secure credential injection (e.g., from vault) or `--password-fd`
- **JSON integrations**: Must provide explicit password (no interactive fallback)
- **Backup your password** — no recovery mechanism exists beyond configured keyslots

---

## Inode Format Migration (Legacy Images)

Encrypted images created with older OIFS versions use the **legacy inode format (v1)**. They are fully functional but slower. The CLI warns once on open:

```
⚠️  This image uses the legacy inode format (v1). It is fully supported, but \
     run `oifs -i myimage.img migrate` to upgrade to v2.
```

### Migration Command

```bash
oifs -i myimage.img migrate
```

**Properties**:
- **Idempotent**: Safe to run on already-migrated images (reports zero work)
- **Resumable**: Interrupted migration resumes from `SuperBlock::migration_cursor`
- **Crash-safe**: Journal checkpointed first; inodes rewritten one at a time with flush before advancing cursor
- **No re-encryption**: Only inode record format changes; encryption keys/scheme unchanged

---

## Mermaid Diagram: Encrypted Open Flow

```mermaid
flowchart TD
    %% Encrypted open flow
    Start["Open Encrypted Image\n(OifsSession::open_with_mode)"]
    TryOpen["Try open without credentials"]
    Detected{"Encrypted?"}
    NoCred["Return PasswordRequired"]
    GetPwd["Obtain Password"]
    Flag["--password flag"]
    File["--password-file"]
    Fd["--password-fd (Unix)"]
    Env["OIFS_PASSWORD env"]
    Prompt["Interactive prompt\n(hidden, no confirm)"]
    JSONMode{"--json mode?"}
    Derive["Try keyslots\nArgon2id per-slot params\nFallback: direct KDF"]
    MasterKey["Master Key (DEK, 256-bit)"]
    Subkeys["derive_subkey × 9 via BLAKE2b-512"]
    Scheme{"encryption_version"}
    Legacy["Scheme 1: Legacy\n(empty AAD)"]
    ContextBound["Scheme 2: Context-bound XChaCha20\n(AAD binds inode/chunk)"]
    HardwareAccel["Scheme 3: C2SP XAES-256-GCM +\nAES-256-GCM-SIV (default)"]
    IPC{"Session mode?"}
    Standalone["Standalone: Direct DiskManager"]
    Client["Local/Network: IPC Client"]
    AuthHandshake["Challenge-Response Handshake\n(no password on wire)"]
    Success["OifsSession ready\nAll ops transparent"]

    Start --> TryOpen
    TryOpen --> Detected
    Detected -- No --> Success
    Detected -- Yes --> NoCred
    NoCred --> GetPwd
    GetPwd --> Flag
    GetPwd --> File
    GetPwd --> Fd
    GetPwd --> Env
    GetPwd --> Prompt
    Prompt --> JSONMode
    JSONMode -- Yes --> Err["Error: password required via --password, --password-file, --password-fd, or OIFS_PASSWORD"]
    JSONMode -- No --> Derive
    Flag --> Derive
    File --> Derive
    Fd --> Derive
    Env --> Derive
    Derive --> MasterKey
    MasterKey --> Subkeys
    Subkeys --> Scheme
    Scheme -- 1 --> Legacy
    Scheme -- 2 --> ContextBound
    Scheme -- 3 --> HardwareAccel
    Legacy --> IPC
    ContextBound --> IPC
    HardwareAccel --> IPC
    IPC -- Standalone --> Standalone
    IPC -- Local/Network --> Client
    Client --> AuthHandshake
    AuthHandshake --> Success
    Standalone --> Success

    style Start fill:#e1f5fe
    style Success fill:#c8e6c9
    style Err fill:#ffcdd2
    style MasterKey fill:#fff3e0
    style Subkeys fill:#fff3e0
```

---

## Workflow Examples

### Creating and Populating

```bash
# Create 1GB encrypted image with journaling (default AES-256-GCM)
oifs -i secure.img create --size 1024 --encrypt --journal
# Enter password when prompted (confirmed)

# Create with XChaCha20-Poly1305 instead
oifs -i secure.img create --size 1024 --encrypt --cipher xchacha20-poly1305 --journal

# Create with custom Argon2id parameters for the initial password slot
oifs -i secure.img create --size 1024 --encrypt --journal \
  --argon2-mem-kib 131072 --argon2-time 4 --argon2-lanes 8

# Add files (password prompted again unless using OIFS_PASSWORD)
oifs -i secure.img put document.pdf
oifs -i secure.img put --compress photo.png

# Create directory structure
oifs -i secure.img mkdir projects
oifs -i secure.img put --remote-name projects/source.zip source.zip
```

### Daily Usage

```bash
# List contents (password prompt)
oifs -i secure.img ls

# Retrieve file
oifs -i secure.img get projects/source.zip ./source.zip

# Append to log
oifs -i secure.img append log.txt "$(date): Backup completed"

# Verify integrity
oifs -i secure.img fsck

# Migrate legacy inode format (if warned)
oifs -i secure.img migrate
```

### Read-Only Mount

```bash
# Multiple processes can open read-only simultaneously
oifs -i secure.img --read-only ls
oifs -i secure.img --read-only cat file.txt

# Works on 0444 read-only image files
chmod 444 secure.img
oifs -i secure.img --read-only ls
```

### Keyslot Management

```bash
# List current keyslots
oifs -i secure.img keyslot list

# Add a secondary password (e.g., for a team member)
oifs -i secure.img keyslot add-password
# Enter new password, confirm

# Add a password with heavier Argon2id (e.g., for long-term archival)
oifs -i secure.img keyslot add-password --new-password archival_pass \
  --argon2-mem-kib 262144 --argon2-time 6 --argon2-lanes 4

# Remove a compromised/lost keyslot (cannot remove the last one)
oifs -i secure.img keyslot remove 2
```

### Automated Backup Script

```bash
#!/bin/bash
# Secure password injection (example: from file readable only by this user)
export OIFS_PASSWORD=$(cat /secure/backup_password)
oifs -i backup.img --password "$OIFS_PASSWORD" put --compress database.sql
oifs -i backup.img --password "$OIFS_PASSWORD" put --compress logs.tar.gz
unset OIFS_PASSWORD
```

---

## Related Information

- **Architectural details**: [Encryption Architecture](../architecture/encryption.md) — key hierarchy, AEAD schemes, SIV, NEON optimizations
- **Concurrency & Sessions**: [Concurrency & Session](../architecture/concurrency_and_session.md) — IPC auth, session modes
- **Inode & Directory**: [Inode & Directory](../architecture/inode_and_directory.md) — inode encryption fields, seekable chunks, directory entry encryption
- **Basic operations**: [Basic Operations Workflow](../workflows/basic_operations.md)
- **Compression workflows**: [Compression Workflows](../workflows/compression_workflows.md) — pipeline: filter → compress → encrypt

> **Note**: Encrypted filesystems cannot be converted to/from unencrypted format. The encryption scheme version (legacy vs context-bound vs hardware-accelerated) is fixed at creation. The DEK is immutable; key rotation is achieved by adding/removing keyslots wrapping the same DEK. Backup your password(s) securely — there is **no recovery mechanism** beyond configured keyslots. The system does not currently support keyfiles, per-file key policies, or re-encryption of file data.
