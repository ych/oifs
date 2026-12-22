# Files

- [Crash Safety Testing](crash_safety_testing.md) - Documents crash safety validation including power-loss simulation via fault injection VFS, WAL replay verification, metadata atomicity tests, and the crash_vfs_power_loss_test harness.
- [Integration Testing](integration_testing.md) - Documents end-to-end integration tests for OIFS: format migration (v1→v2), encryption round-trips, columnar storage, FUSE mount operations, NFS v3 server interoperability, FFI C/C++ API, MCP server JSON-RPC, shared volume, KV store, and cross-image transfer/clone verification.
- [Kani Formal Verification](kani_verification.md) - Documents the OIFS formal verification strategy using AWS Kani (symbolic model checking) for core engine modules and Verus (deductive SMT verification) for five
- [ThreadSanitizer & Concurrency Testing](tsan_testing.md) - Documents ThreadSanitizer-based data race detection in sharded caches, IPC, session management, and async task execution. Shuttle model checking for logic races. CI runs TSan via sanitizers-tsan job; local runs use nightly toolchain with -Zsanitizer=thread. No tsan Cargo feature.
