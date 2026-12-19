# Files

- [Crash Safety Testing](crash_safety_testing.md) - Documents crash safety validation including power-loss simulation via fault injection VFS, WAL replay verification, metadata atomicity tests, and the crash_vfs_power_loss_test harness.
- [Integration Testing](integration_testing.md) - Documents end-to-end integration tests for OIFS: format migration (v1→v2), encryption round-trips, columnar storage, FUSE mount operations, NFS v3 server interoperability, and cross-image transfer/clone verification.
- [Kani Formal Verification](kani_verification.md) - AWS Kani Rust Verifier is used to mathematically prove safety and correctness properties across the entire input space for core OIFS components, with formal proofs of bijectivity, arithmetic safety, layout validity, and filter roundtrip fidelity across 37 modules and 186 total proofs.
- [ThreadSanitizer & Concurrency Testing](tsan_testing.md) - Documents ThreadSanitizer-based data race detection in sharded caches, IPC, session management, and async task execution. Shuttle model checking for logic races. No tsan Cargo feature; CI has no TSAN integration; run locally with nightly toolchain and -Zsanitizer=thread.
