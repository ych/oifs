# Security Policy & Threat Model

## Supported Versions

| Version | Supported | Security Hardening |
| :--- | :---: | :--- |
| `1.11.x` (`master`) | ✅ Yes | Block 0 Keyslots (`KEK -> DEK`), `XAES-256-GCM` + `AES-256-GCM-SIV` (`v3`), Master Epoch Fencing + per-OFD & 256B shared-disk locks, Inode/Indirect/Directory/Xattr CRC32C + `scrub`, bounded allocations, 192 Kani + 209 Verus proofs, 3 TLA+ specs |
| `1.10.x` | ⚠️ Maintenance | Legacy `1.10.x` builds without daemonless shared-disk `SharedVolume`/`SharedImagePool` or Verus-verified crates |
| `1.9.x` | ⚠️ Maintenance | Legacy `1.9.x` Keyslot/WAL/FUSE/NFS builds without Block 0 `FeatureFlagsHeader`/`MasterFencingSlot` or `OIND`/`ODIR` metadata block CRC32C |

## Security Architecture & Guarantees

1. **Authenticated Cryptography & Anti-Downgrade (`src/encryption.rs`)**:
   - Key derivation uses **OWASP / RFC 9106 Argon2id** (`64 MiB` memory, `t=3` iterations, `p=4` lanes) with **BLAKE2b-512** domain-separated subkeys.
   - Format **v3 encryption** (default) uses single-pass hardware-accelerated **C2SP XAES-256-GCM** (24-byte nonces, `inode_id` / `chunk_idx` / `flags` bound in AAD) and **RFC 8452 AES-256-GCM-SIV** deterministic filenames (`parent_inode` bound in nonce and AAD). Legacy `v2` XChaCha20-Poly1305 remains supported; legacy `v1` mounts read-only automatically to prevent write-side AAD downgrade.
   - Encrypted containers separate a random 256-bit DEK wrapped inside Block 0 Keyslots (`"OIFSKS01"`, persisted Argon2id params, O(1) rotation via `oifs passwd`, `RawKey256` & hybrid PQC `X-Wing` hooks) and sign the SuperBlock via keyed BLAKE2b-256 `header_mac` verified at mount time to detect cipher/salt/format tampering.
   - Freshly allocated data blocks and extension slack are zero-initialized before handoff, and Unix containers are created with owner-only `0600` permissions (`O_NOFOLLOW`).

2. **Metadata Integrity, Master Fencing & Resource-Exhaustion Defenses**:
   - Block 0 `FeatureFlagsHeader` (`"OIFX"`) enforces ext4/ZFS-compatible `compat`/`ro_compat`/`incompat` checks (`FEATURE_INCOMPAT_METADATA_CRC` enables end-to-end CRC32C across 511-slot indirect blocks `"OIND"` and 4088 B directory blocks `"ODIR"` alongside Inode v3/v4 CRC32C and `OXAT` xattr blocks, verified online via `oifs scrub`), while `MasterFencingSlot` (`"OFEN"`), WAL v2 (`WAL2`), and explicit-unlock per-OFD file locks (`F_OFD_SETLK` / `flock`) reject stale zombie writers.
   - `SuperBlock::validate` enforces format/encryption allow-lists and table/region bounds; block reclamation and allocators bound pointers to valid on-disk ranges.
   - Stream decompression bounds (`MAX_READ_DATA_BYTES = 2 GiB`, `MAX_DECOMPRESSED_STREAM_BYTES = 256 MiB`, fallible `try_reserve_exact`) block forged-size OOM and Zstd bombs.
   - The **`oifs_mcp` stdio server** executes 100% locally with **zero outbound network requests and zero telemetry**, enforces anti-token-drain defaults (`256 KiB` / max `4 MiB` per `read_file`; `500` / max `5,000` entries per `list_dir`), and supports OS-level shared read-only mounts (`F_RDLCK` / `LOCK_SH` + `PROT_READ`).

3. **Multi-Process IPC Hardening (`src/ipc.rs`)**:
   - IPC authentication uses keyed BLAKE2b challenge-response (passphrases never cross the wire), carries `master_epoch` fencing checks, and verifies `.master` ownership on cleanup.
   - Unix domain sockets and rendezvous files use `0700`/`0600` permissions, concurrent peer slots are bounded, and TCP IPC binds `127.0.0.1` loopback by default unless `--allow-remote-ipc` is explicitly supplied.

4. **Formal Verification & Testing**:
   - Verified continuously with **192 AWS Kani (CBMC) formal proofs** (8 function contracts + 184 standard harnesses, including 5 compositional `#[kani::stub_verified]` proofs; 34 fast harnesses in CI), **5 Verus `#![no_std]` production crates** (**209 verified items, 0 errors**, zero `assume`/`admit`/`external_body`), **3 TLA+ protocol specs** (TLC in CI), ASan/LSan (Linux)/UBSan/TSan & Miri checking, deterministic fault-injection simulation (DST), Bolero fuzzing targets, Shuttle DPOR concurrency scheduling tests, and **98 integration test suites**.

## Cryptographic Side-Channel & Memory Hygiene

- **Compression + Encryption (CRIME / BREACH Length Leakage)**: OIFS applies Zstd compression (and optional Zstd dictionaries) *before* AEAD encryption. For single-trust-domain containers (personal encrypted vaults or local agent sandboxes), this preserves storage efficiency safely. However, in **mixed-trust** encrypted containers—such as multi-tenant storage or AI Agent / MCP sandboxes where attacker-controlled inputs and confidential secrets share the **same file** or the **same trained Zstd dictionary**—compressed ciphertext lengths can leak information about the secret data. Mitigate by isolating untrusted inputs from secrets and disabling compression on mixed-trust files (`--no-compress`, `CompressionMode::Never`, or `WritePolicy::Raw`).
- **Key & Cipher Schedule Zeroization**: `EncryptionKey` scrubs all 256-bit master/derived subkeys and CMAC constants using volatile `zeroize` on drop, and Cargo unifies `zeroize` features across `aes`, `aes-gcm`, `poly1305`, `ghash`, and `polyval` (which scrubs `Aes256` round-key schedules held inside both `XAES-256-GCM` and `Aes256GcmSiv`). Note that upstream `polyval 0.6.2`'s ARMv8 `pmull` backend does not yet implement `Drop`-time register/state zeroization (`x86_64` CLMUL and software backends do).

## Reporting a Vulnerability

Please report suspected security issues privately rather than opening a public issue:

- **Email**: `ych@ychuang.org`
- **GitHub**: Open a private Security Advisory on [`ych/oifs`](https://github.com/ych/oifs/security/advisories)

Please include reproduction steps, affected version/commit, and impact assessment. Confirmed vulnerabilities are prioritized for patch release and Kani regression proof coverage.
