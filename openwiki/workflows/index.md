# Files

- [Basic Filesystem Operations](basic_operations.md) - End-to-end workflows: create/mount image, file/directory CRUD, read/write, metadata ops, unmount. Covers CLI, FUSE, NFS, and FFI paths.
- [Compression Workflows](compression_workflows.md) - Guide for stream vs seekable 64 KiB chunked compression: when to use each, filter recommendation (filter-analyze), dictionary training, DecodedBlobCache tuning, and CLI flags (--compress, --chunked, --filter, --typesize, --dict).
- [Defragmentation Workflow](defragmentation_workflow.md) - Step-by-step guide to analyzing filesystem fragmentation, executing safe out-of-place defragmentation, running in-place WAL-atomic defragmentation, and configuring the background auto-defrag coordinator while maintaining data integrity.
- [Encrypted Filesystem Workflows](encrypted_workflows.md) - Step-by-step guide for creating, opening, and using encrypted OIFS images including password management, key derivation, context-bound AEAD, filename encryption (SIV), IPC authentication, keyslot management (password/raw key/KEM slots), and the key hierarchy.
- [FFI Integration Workflow](ffi_workflow.md)
- [Filesystem Check (fsck) Workflow](fsck_workflow.md) - Step-by-step guide to running OIFS fsck (CLI and API), interpreting the consistency report (orphan inodes, leaked blocks, missing blocks, cross-linked blocks, corrupted inodes), when manual fsck is needed versus journaled auto-recovery on mount, and the meaning of the is_clean flag.
- [MCP Workflow](mcp_workflow.md) - Documents the OIFS MCP server (oifs_mcp) that exposes the OIFS filesystem as Model Context Protocol tools over stdio for AI agent memory.
