# Files

- [CLI Reference](cli_reference.md) - Complete reference for the oifs and oifs_mcp CLI commands: global flags, subcommands, arguments, JSON output, and exit codes.
- [Testing & Verification](testing_and_verification.md) - Multi-tier verification strategy: empirical unit/integration tests (70+ test suites), Bolero property/fuzz testing (16 harnesses), Shuttle DPOR concurrency testing (8 scenarios), Kani formal verification (192 proof harnesses including 8 function contracts and 5 stub-verified proofs), Verus deductive verification (218 items across 5 no_std crates), TLA+ model checking (3 specifications), ThreadSanitizer data-race detection, and release_check.sh gate script.
