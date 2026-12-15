# Files

- [Crash Safety Testing](crash_safety_testing.md) - Documents crash safety validation including power-loss simulation, WAL replay verification, fsck after unclean shutdown, durability mode guarantees, and test scenarios for concurrent operations during crash.
- [Integration Testing](integration_testing.md) - Documents end-to-end integration tests for OIFS: FUSE live mount, NFS live mount, FFI C/C++ interop, multi-process IPC security, async/FFI, and cross-image operations.
- [Kani Formal Verification](kani_verification.md) - AWS Kani Rust Verifier is used to mathematically prove safety and correctness properties across the entire input space for core OIFS components, with formal proofs of bijectivity, arithmetic safety, layout validity, and filter roundtrip fidelity across multiple modules.
- [ThreadSanitizer & Concurrency Testing](tsan_testing.md) - Documents ThreadSanitizer-based data race detection in sharded caches, IPC, session management, and async task execution. Shuttle model checking for logic races. No tsan Cargo feature; CI has no TSAN integration; run locally with nightly toolchain and -Zsanitizer=thread.
