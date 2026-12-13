//! OIFS MCP Server — Exposes the OIFS filesystem as MCP tools for AI Agents.
//!
//! Run: `cargo run --bin oifs_mcp`
//! Then configure your IDE (Cursor, Claude Desktop, etc.) to use it via stdio.

use std::io::Read;
use std::path::PathBuf;
use std::sync::Arc;

type Result<T, E = Box<dyn std::error::Error + Send + Sync>> = std::result::Result<T, E>;
use rmcp::handler::server::router::tool::ToolRouter;
use rmcp::handler::server::wrapper::Parameters;
use rmcp::model::{
    Annotated, ErrorData as McpError, ListResourceTemplatesResult, ListResourcesResult,
    PaginatedRequestParams, RawResource, RawResourceTemplate, ReadResourceRequestParams,
    ReadResourceResult, Resource, ResourceContents, ResourceTemplate, ServerCapabilities,
    ServerInfo,
};
use rmcp::service::{RequestContext, RoleServer};
use rmcp::{ServerHandler, ServiceExt, tool, tool_router};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use oifs::EncryptionCipher;
use oifs::disk::{
    AutoGrowConfig, CompressionMode, DiskManager, DiskManagerError, ResizeMethod, VacuumOptions,
};
use oifs::inode::FileType;
use oifs::storage::StorageMode;

// ── Default image & anti-token-drain bounds ────────────────────────────
const DEFAULT_IMAGE: &str = "agent_memory.img";
const DEFAULT_SIZE_MB: u64 = 10;
/// Default per-call byte ceiling (256 KiB) to prevent accidental LLM context/token drain.
const DEFAULT_MCP_READ_MAX_BYTES: usize = 256 * 1024;
/// Hard per-call byte ceiling (4 MiB) for bounded paginated reads.
const HARD_MCP_READ_MAX_BYTES: usize = 4 * 1024 * 1024;
/// Default directory listing page size (500 entries) against large-directory token floods.
const DEFAULT_MCP_LIST_LIMIT: usize = 500;
/// Hard directory listing page size cap (5,000 entries).
const HARD_MCP_LIST_LIMIT: usize = 5_000;
/// Hard default container size ceiling (16 GiB) when the operator did not supply `--auto-grow=MAX_MB`.
const HARD_MCP_MAX_IMAGE_BYTES: u64 = 16 * 1024 * 1024 * 1024;

// ── MCP Server struct & config ─────────────────────────────────────────
struct OifsMcpConfig {
    image_path: PathBuf,
    size_bytes: u64,
    password: Option<String>,
    journal: bool,
    storage_mode: StorageMode,
    read_only: bool,
    auto_grow: AutoGrowConfig,
    dict_path: Option<PathBuf>,
    cipher: EncryptionCipher,
}

#[derive(Clone)]
struct OifsMcpServer {
    dm: DiskManager,
    append_lock: Arc<std::sync::Mutex<()>>,
    image_path: PathBuf,
    /// Operator-enforced upper bound on image size (from `--auto-grow=MAX_MB` or `HARD_MCP_MAX_IMAGE_BYTES`).
    max_image_bytes: u64,
    tool_router: ToolRouter<Self>,
}

impl OifsMcpServer {
    fn new(cfg: OifsMcpConfig) -> Result<Self> {
        if cfg.read_only && cfg.auto_grow.enabled {
            return Err("Cannot combine --read-only with --auto-grow".into());
        }
        let password = cfg.password.as_deref();
        let dm = if cfg.read_only {
            DiskManager::open_read_only_with_storage_mode(
                &cfg.image_path,
                password,
                cfg.storage_mode,
            )?
        } else {
            DiskManager::open_with_options_and_cipher(
                &cfg.image_path,
                cfg.size_bytes,
                password,
                cfg.journal,
                cfg.storage_mode,
                cfg.cipher,
            )?
        };
        if cfg.auto_grow.enabled {
            dm.set_auto_grow(cfg.auto_grow);
        }
        if let Some(dpath) = cfg.dict_path.as_ref() {
            let mut file = std::fs::File::open(dpath)?;
            let mut dict_bytes = Vec::new();
            file.by_ref()
                .take(oifs::MAX_ZSTD_DICT_BYTES as u64 + 1)
                .read_to_end(&mut dict_bytes)?;
            if dict_bytes.len() > oifs::MAX_ZSTD_DICT_BYTES {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    format!(
                        "Dictionary file {} exceeds {} byte limit",
                        dpath.display(),
                        oifs::MAX_ZSTD_DICT_BYTES
                    ),
                )
                .into());
            }
            let _ = Self::register_dict_opt_activate(&dm, &dict_bytes, None)?;
        }
        let current_bytes = {
            let sb = dm.superblock();
            sb.block_count.saturating_mul(sb.block_size as u64)
        };
        let configured_cap = if cfg.auto_grow.enabled && cfg.auto_grow.max_size_bytes > 0 {
            cfg.auto_grow.max_size_bytes
        } else {
            HARD_MCP_MAX_IMAGE_BYTES
        };
        let max_image_bytes = configured_cap.max(current_bytes);
        Ok(Self {
            dm,
            append_lock: Arc::new(std::sync::Mutex::new(())),
            image_path: cfg.image_path,
            max_image_bytes,
            tool_router: Self::tool_router(),
        })
    }

    /// Helper: list a bounded page of entries under a directory inode.
    fn list_entries_paginated(
        dm: &DiskManager,
        dir_inode_id: u64,
        offset: usize,
        limit: usize,
    ) -> Result<(Vec<EntryInfo>, usize)> {
        let sess = dm.begin_read();
        let inode = sess.read_inode(dir_inode_id)?;
        if inode.mode != FileType::Directory {
            return Err(format!("inode {} is not a directory", dir_inode_id).into());
        }

        let dir_entries = sess.list_dir(dir_inode_id)?;
        let total = dir_entries.len();
        let page = dir_entries.into_iter().skip(offset).take(limit);
        let mut entries = Vec::with_capacity(total.saturating_sub(offset).min(limit));
        for entry in page {
            let child_inode = sess.read_inode(entry.inode)?;
            let kind = match child_inode.mode {
                FileType::File => "file",
                FileType::Directory => "dir",
            };
            entries.push(EntryInfo {
                name: entry.name,
                kind: kind.to_string(),
                size: child_inode.logical_size(),
            });
        }
        Ok((entries, total))
    }

    async fn run_tool<F>(f: F) -> String
    where
        F: FnOnce() -> Result<String> + Send + 'static,
    {
        match tokio::task::spawn_blocking(f).await {
            Ok(Ok(msg)) => msg,
            Ok(Err(e)) => json_error(&e),
            Err(e) => json_error(&e),
        }
    }

    /// Reads bounded UTF-8 file content (default 256 KiB cap, up to 4 MiB) with UTF-8 boundary trimming.
    fn read_bounded_utf8_file(
        dm: &DiskManager,
        path: &str,
        offset: Option<u64>,
        max_bytes: Option<usize>,
    ) -> Result<String> {
        let inode_id = dm.resolve_path(path)?;
        let inode = dm.read_inode(inode_id)?;
        if inode.mode != FileType::File {
            return Err("Path is not a regular file".into());
        }
        let offset_val = offset.unwrap_or(0);
        let logical_size = inode.logical_size();
        if offset_val >= logical_size {
            return Ok(String::new());
        }
        let explicit_slice = offset.is_some() || max_bytes.is_some();
        let cap = max_bytes
            .unwrap_or(DEFAULT_MCP_READ_MAX_BYTES)
            .clamp(1, HARD_MCP_READ_MAX_BYTES);
        let remaining = logical_size - offset_val;
        // Read up to `cap + 1` bytes so we detect true decrypted EOF accurately.
        let probe_len = remaining.min((cap as u64).saturating_add(1)) as usize;
        let mut data = vec![0u8; probe_len];
        let n = dm.read_at(inode_id, offset_val, &mut data)?;
        let hit_eof = n <= cap;
        let kept = n.min(cap);
        data.truncate(kept);

        let text = match String::from_utf8(data) {
            Ok(s) => s,
            Err(e) => {
                let utf8_err = e.utf8_error();
                let valid = utf8_err.valid_up_to();
                if !hit_eof && utf8_err.error_len().is_none() && valid > 0 {
                    let mut bytes = e.into_bytes();
                    bytes.truncate(valid);
                    String::from_utf8(bytes).map_err(|_| "File contains non-UTF-8 data")?
                } else {
                    return Err("File contains non-UTF-8 data".into());
                }
            }
        };

        let is_truncated = !hit_eof || text.len() < kept;
        if is_truncated && !explicit_slice {
            Ok(format!(
                "{}\n[oifs_mcp: truncated at {} of {} bytes to protect context budget; call read_file with offset={} to continue]",
                text,
                text.len(),
                logical_size,
                offset_val.saturating_add(text.len() as u64)
            ))
        } else {
            Ok(text)
        }
    }

    /// Builds JSON container status including quota, block utilization, and non-secret Keyslot summary.
    fn build_status_json(
        dm: &DiskManager,
        image_display: &str,
        max_image_bytes: u64,
    ) -> Result<serde_json::Value> {
        let frag = dm.analyze_fragmentation()?;
        let ag = dm.auto_grow_config();
        let sb = dm.superblock();
        let keyslots = dm.keyslots();
        let metrics = dm.metrics_snapshot();
        Ok(serde_json::json!({
            "image": image_display,
            "image_size_bytes": dm.image_size_bytes(),
            "max_image_bytes": max_image_bytes,
            "read_only": dm.is_read_only(),
            "encrypted": sb.encrypted,
            "encryption_version": sb.encryption_version,
            "cipher": dm.encryption_cipher().map(|c| c.as_str()),
            "has_keyslots": dm.has_keyslots(),
            "keyslot_count": keyslots.len(),
            "auto_grow_enabled": ag.enabled,
            "default_zstd_dict_id": dm.default_zstd_dict_id(),
            "registered_zstd_dicts": dm.registered_zstd_dict_ids(),
            "total_blocks": frag.total_blocks,
            "used_blocks": frag.used_blocks,
            "free_blocks": frag.free_blocks,
            "free_bytes": (frag.free_blocks as u64).saturating_mul(oifs::BLOCK_SIZE as u64),
            "fragmentation": frag.fragmentation_ratio,
            "metrics": metrics,
        }))
    }

    /// Builds JSON online `fsck` structural integrity report.
    fn build_integrity_json(dm: &DiskManager) -> Result<serde_json::Value> {
        let report = dm.verify_integrity()?;
        Ok(serde_json::json!({
            "ok": true,
            "is_clean": report.is_clean,
            "orphan_inodes": report.orphan_inodes.len(),
            "leaked_blocks": report.leaked_blocks.len(),
            "missing_blocks": report.missing_blocks.len(),
            "cross_linked_blocks": report.cross_linked_blocks.len(),
            "corrupted_inodes": report.corrupted_inodes.len(),
        }))
    }

    fn static_resources() -> Vec<Resource> {
        vec![
            Annotated::new(
                RawResource {
                    uri: "oifs://status".to_string(),
                    name: "container_status".to_string(),
                    title: Some("OIFS Container Status & Quotas".to_string()),
                    description: Some(
                        "Live container capacity, encryption/Keyslot summary, Zstd dicts, and fragmentation metrics."
                            .to_string(),
                    ),
                    mime_type: Some("application/json".to_string()),
                    size: None,
                    icons: None,
                    meta: None,
                },
                None,
            ),
            Annotated::new(
                RawResource {
                    uri: "oifs://integrity".to_string(),
                    name: "integrity_report".to_string(),
                    title: Some("OIFS Online Integrity Report".to_string()),
                    description: Some(
                        "Online structural fsck report across inodes, directories, bitmaps, and indirect trees."
                            .to_string(),
                    ),
                    mime_type: Some("application/json".to_string()),
                    size: None,
                    icons: None,
                    meta: None,
                },
                None,
            ),
        ]
    }

    fn static_resource_templates() -> Vec<ResourceTemplate> {
        vec![Annotated::new(
            RawResourceTemplate {
                uri_template: "oifs://file/{path}".to_string(),
                name: "sandbox_utf8_file".to_string(),
                title: Some("OIFS Sandbox File (Bounded Read)".to_string()),
                description: Some(
                    "Read a UTF-8 file inside the OIFS sandbox (256 KiB anti-token-drain cap)."
                        .to_string(),
                ),
                mime_type: Some("text/plain".to_string()),
                icons: None,
            },
            None,
        )]
    }

    fn build_machine_schema() -> serde_json::Value {
        let mut tools = Self::tool_router().list_all();
        tools.sort_by(|a, b| a.name.cmp(&b.name));
        serde_json::json!({
            "server": "oifs_mcp",
            "title": "OIFS Memory Sandbox",
            "version": env!("CARGO_PKG_VERSION"),
            "license": "Apache-2.0",
            "protocolVersions": ["2025-06-18", "2025-03-26", "2024-11-05"],
            "transport": "stdio",
            "safetyPolicies": {
                "localOnly": true,
                "zeroTelemetry": true,
                "outboundNetworkAccess": false,
                "readOnlyLocking": "fcntl F_RDLCK + PROT_READ",
                "antiTokenDrain": {
                    "readFileDefaultMaxBytes": DEFAULT_MCP_READ_MAX_BYTES,
                    "readFileHardMaxBytes": HARD_MCP_READ_MAX_BYTES,
                    "listDirDefaultLimit": DEFAULT_MCP_LIST_LIMIT,
                    "listDirHardLimit": HARD_MCP_LIST_LIMIT,
                },
                "defaultMaxImageBytes": HARD_MCP_MAX_IMAGE_BYTES,
            },
            "tools": tools,
            "resources": Self::static_resources(),
            "resourceTemplates": Self::static_resource_templates(),
        })
    }

    fn register_dict_opt_activate(
        dm: &DiskManager,
        dict_bytes: &[u8],
        activate_opt: Option<bool>,
    ) -> Result<(u32, bool)> {
        let activate = activate_opt.unwrap_or(!dm.is_read_only());
        if activate && dm.is_read_only() {
            return Err(DiskManagerError::ReadOnly.into());
        }
        let dict_id = if activate {
            dm.register_and_use_zstd_dict(dict_bytes)?
        } else {
            dm.register_zstd_dict(dict_bytes)?
        };
        Ok((dict_id, activate))
    }
}

// ── Parameter schemas ─────────────────────────────────────────────────

#[derive(Deserialize, JsonSchema)]
struct WriteFileParams {
    /// Path inside the OIFS image (e.g. "notes/todo.txt")
    path: String,
    /// UTF-8 content to write
    content: String,
}

#[derive(Deserialize, JsonSchema)]
struct ReadFileParams {
    /// Path inside the OIFS image (e.g. "notes/todo.txt")
    path: String,
    /// Optional byte offset to start reading from (default 0)
    #[serde(default)]
    offset: Option<u64>,
    /// Optional max bytes to return in one call (default 262144 = 256 KiB, max 4194304 = 4 MiB; anti-token-drain cap)
    #[serde(default)]
    max_bytes: Option<usize>,
}

#[derive(Deserialize, JsonSchema)]
struct ListDirParams {
    /// Path inside the OIFS image (e.g. "." for root, "notes" for a subdirectory)
    path: String,
    /// Optional starting entry index for pagination (default 0)
    #[serde(default)]
    offset: Option<usize>,
    /// Optional maximum entries to return in one call (default 500, max 5000; anti-token-drain cap)
    #[serde(default)]
    limit: Option<usize>,
}

#[derive(Deserialize, JsonSchema)]
struct MkdirParams {
    /// Path of the new directory (e.g. "notes/drafts")
    path: String,
}

#[derive(Deserialize, JsonSchema)]
struct DeleteFileParams {
    /// Path of the file to delete (e.g. "notes/old.txt")
    path: String,
}

#[derive(Deserialize, JsonSchema)]
struct TruncateFileParams {
    /// Path inside the OIFS image (e.g. "notes/todo.txt")
    path: String,
    /// Target file size in bytes
    size: u64,
}

#[derive(Deserialize, JsonSchema)]
struct AppendFileParams {
    /// Path inside the OIFS image (e.g. "logs/memory.jsonl")
    path: String,
    /// UTF-8 content to append (a newline is auto-added if missing)
    content: String,
}

#[derive(Deserialize, JsonSchema)]
struct RenamePathParams {
    /// Current path inside the OIFS image
    old_path: String,
    /// New path inside the OIFS image (parent directory must exist)
    new_path: String,
}

#[derive(Deserialize, JsonSchema)]
struct StatPathParams {
    /// Path inside the OIFS image (e.g. "." or "notes/todo.txt")
    path: String,
}

#[derive(Deserialize, JsonSchema)]
#[serde(tag = "op", rename_all = "snake_case")]
enum McpBatchOp {
    /// Atomically create a new file with UTF-8 content
    CreateFile {
        path: String,
        content: String,
        /// Optional compression mode: "auto", "never", "always", or "seekable"
        #[serde(default)]
        compression: Option<String>,
    },
    /// Create a directory (parent must exist)
    Mkdir { path: String },
    /// Delete a file or empty directory
    Delete { path: String },
    /// Atomically rename or move an entry
    Rename { old_path: String, new_path: String },
}

#[derive(Deserialize, JsonSchema)]
struct WriteBatchParams {
    /// Ordered list of operations to commit atomically
    ops: Vec<McpBatchOp>,
}

#[derive(Deserialize, JsonSchema)]
struct ResizeImageParams {
    /// Target container size in bytes (rounded up to 4 KiB blocks)
    size_bytes: u64,
    /// If true, only allow growing (fail instead of shrinking)
    #[serde(default)]
    grow_only: Option<bool>,
}

#[derive(Deserialize, JsonSchema)]
struct VacuumImageParams {
    /// Minimum free headroom preserved after shrinking (bytes, default 1 MiB)
    #[serde(default)]
    min_headroom_bytes: Option<u64>,
    /// Percentage of used data blocks preserved as extra headroom (0..=100, default 15)
    #[serde(default)]
    headroom_percent: Option<u8>,
    /// Floor on post-vacuum image byte size (default 0)
    #[serde(default)]
    min_image_bytes: Option<u64>,
    /// Allow cross-boundary atomic re-layout when reclaiming space (default true)
    #[serde(default)]
    allow_relayout: Option<bool>,
}

#[derive(Deserialize, JsonSchema)]
struct ConfigureAutoGrowParams {
    /// Enable or disable transparent auto-grow on capacity exhaustion
    enabled: bool,
    /// Multiplicative capacity target (1.1..=4.0, default 1.5)
    #[serde(default)]
    growth_factor: Option<f64>,
    /// Minimum byte increment per expansion (default 4 MiB)
    #[serde(default)]
    min_increment_bytes: Option<u64>,
    /// Maximum container size cap in bytes (0 = unlimited)
    #[serde(default)]
    max_size_bytes: Option<u64>,
    /// Allow cross-boundary atomic re-layout (default true)
    #[serde(default)]
    allow_relayout: Option<bool>,
}

#[derive(Deserialize, JsonSchema)]
struct TrainZstdDictParams {
    /// Directory path inside the OIFS image containing sample files
    dir_path: String,
    /// Optional path inside the OIFS image to persist the trained raw dictionary
    #[serde(default)]
    save_path: Option<String>,
    /// Target maximum dictionary size in bytes (256..=16 MiB, default 65536)
    #[serde(default)]
    max_dict_bytes: Option<usize>,
    /// Maximum sample files to train from (default 1024)
    #[serde(default)]
    max_samples: Option<usize>,
    /// Also set as default compression dictionary on this mount (default true on RW)
    #[serde(default)]
    activate: Option<bool>,
}

#[derive(Deserialize, JsonSchema)]
struct LoadZstdDictParams {
    /// Path to a trained dictionary file stored inside the OIFS image
    path: String,
    /// Set as default compression dictionary (default true on RW)
    #[serde(default)]
    activate: Option<bool>,
}

#[derive(Deserialize, JsonSchema)]
struct SetDefaultZstdDictParams {
    /// Registered dictionary ID, or null/omitted to clear the default dictionary
    #[serde(default)]
    dict_id: Option<u32>,
}

#[derive(Serialize)]
struct EntryInfo {
    name: String,
    kind: String,
    size: u64,
}

// ── JSON helpers ───────────────────────────────────────────────────────
//
// The responses used to be assembled with `format!`, which does not
// escape quotes, backslashes or control characters. A file name or an error
// message could therefore inject arbitrary JSON into the response. Every
// response is now built with `serde_json`, which escapes correctly.

/// Builds the `{"ok":false,"error":...}` response of a failed tool call.
fn json_error(error: &dyn std::fmt::Display) -> String {
    serde_json::json!({
        "ok": false,
        "error": error.to_string(),
    })
    .to_string()
}

fn resize_method_name(method: ResizeMethod) -> &'static str {
    match method {
        ResizeMethod::NoOp => "no_op",
        ResizeMethod::InPlace => "in_place",
        ResizeMethod::AtomicRelayout => "atomic_relayout",
    }
}

fn parse_compression_str(s: Option<&str>) -> Result<CompressionMode> {
    match s {
        None => Ok(CompressionMode::Auto),
        Some(v) => match v.trim().to_ascii_lowercase().as_str() {
            "auto" | "default" => Ok(CompressionMode::Auto),
            "never" | "raw" | "none" => Ok(CompressionMode::Never),
            "always" | "stream" => Ok(CompressionMode::Always),
            "seekable" | "seekable_64k" => Ok(CompressionMode::Seekable {
                chunk_size: 65536,
                level: 3,
            }),
            other => Err(format!("Unsupported compression mode: '{other}'").into()),
        },
    }
}

// ── Tool implementations ──────────────────────────────────────────────

#[tool_router]
impl OifsMcpServer {
    #[tool(
        description = "Write (create or overwrite) a file inside the OIFS sandbox image. Parent directories must already exist.",
        annotations(
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    async fn write_file(&self, Parameters(params): Parameters<WriteFileParams>) -> String {
        let dm = self.dm.clone();
        Self::run_tool(move || {
            let (parent_id, name) = dm.resolve_parent(&params.path)?;
            let inode_id = match dm.lookup(parent_id, &name) {
                Ok(existing_id) => existing_id,
                Err(_) => dm.create_file(parent_id, &name)?,
            };
            dm.write_data_truncated(inode_id, params.content.as_bytes(), CompressionMode::Auto)?;
            Ok(serde_json::json!({
                "ok": true,
                "inode": inode_id,
                "bytes": params.content.len(),
            })
            .to_string())
        })
        .await
    }

    #[tool(
        description = "Read UTF-8 file contents inside the OIFS sandbox image with anti-token-drain pagination (default 256 KiB cap; pass offset and max_bytes up to 4 MiB for large files).",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    async fn read_file(&self, Parameters(params): Parameters<ReadFileParams>) -> String {
        let dm = self.dm.clone();
        Self::run_tool(move || {
            Self::read_bounded_utf8_file(&dm, &params.path, params.offset, params.max_bytes)
        })
        .await
    }

    #[tool(
        description = "List files and directories inside the OIFS sandbox image as JSONL with anti-token-drain pagination (default 500 entries, max 5000 via offset and limit).",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    async fn list_dir(&self, Parameters(params): Parameters<ListDirParams>) -> String {
        let dm = self.dm.clone();
        Self::run_tool(move || {
            let dir_inode_id = dm.resolve_path(&params.path)?;
            let offset = params.offset.unwrap_or(0);
            let limit = params
                .limit
                .unwrap_or(DEFAULT_MCP_LIST_LIMIT)
                .clamp(1, HARD_MCP_LIST_LIMIT);
            let (entries, total) = Self::list_entries_paginated(&dm, dir_inode_id, offset, limit)?;
            if total == 0 {
                return Ok("{\"entries\":0}".to_string());
            }
            let returned = entries.len();
            let next_offset = offset.saturating_add(returned);
            let has_more = next_offset < total;
            let mut lines: Vec<String> = entries
                .iter()
                .map(|e| serde_json::to_string(e).unwrap_or_default())
                .collect();
            if offset > 0 || has_more {
                let next_val = has_more.then_some(next_offset);
                lines.push(
                    serde_json::json!({
                        "has_more": has_more,
                        "offset": offset,
                        "returned": returned,
                        "total_entries": total,
                        "next_offset": next_val,
                    })
                    .to_string(),
                );
            }
            Ok(lines.join("\n"))
        })
        .await
    }

    #[tool(
        description = "Create a directory inside the OIFS sandbox image. Parent directories must exist.",
        annotations(
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = false,
            open_world_hint = false
        )
    )]
    async fn mkdir(&self, Parameters(params): Parameters<MkdirParams>) -> String {
        let dm = self.dm.clone();
        Self::run_tool(move || {
            let (parent_id, name) = dm.resolve_parent(&params.path)?;
            let dir_id = dm.create_directory(parent_id, &name)?;
            Ok(serde_json::json!({ "ok": true, "inode": dir_id }).to_string())
        })
        .await
    }

    #[tool(
        description = "Delete a file from the OIFS sandbox image.",
        annotations(
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = false,
            open_world_hint = false
        )
    )]
    async fn delete_file(&self, Parameters(params): Parameters<DeleteFileParams>) -> String {
        let dm = self.dm.clone();
        Self::run_tool(move || {
            let (parent_id, name) = dm.resolve_parent(&params.path)?;
            dm.delete_file(parent_id, &name)?;
            Ok(serde_json::json!({ "ok": true }).to_string())
        })
        .await
    }

    #[tool(
        description = "Truncate or extend a file in the OIFS sandbox image to the specified size in bytes.",
        annotations(
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    async fn truncate_file(&self, Parameters(params): Parameters<TruncateFileParams>) -> String {
        let dm = self.dm.clone();
        Self::run_tool(move || {
            dm.truncate_path(&params.path, params.size)?;
            Ok(serde_json::json!({ "ok": true, "size": params.size }).to_string())
        })
        .await
    }

    #[tool(
        description = "Append a line to a file inside the OIFS sandbox image. Creates the file if it does not exist. Ideal for JSONL memory logs.",
        annotations(
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = false,
            open_world_hint = false
        )
    )]
    async fn append_file(&self, Parameters(params): Parameters<AppendFileParams>) -> String {
        let dm = self.dm.clone();
        let append_lock = Arc::clone(&self.append_lock);
        Self::run_tool(move || {
            let _guard = append_lock.lock().unwrap_or_else(|e| e.into_inner());
            let (parent_id, name) = dm.resolve_parent(&params.path)?;
            let (inode_id, existing_size) = match dm.lookup(parent_id, &name) {
                Ok(existing_id) => {
                    let ino = dm.read_inode(existing_id)?;
                    (existing_id, ino.logical_size())
                }
                Err(_) => (dm.create_file(parent_id, &name)?, 0),
            };
            let mut payload = params.content;
            if !payload.ends_with('\n') {
                payload.push('\n');
            }
            dm.write_data(
                inode_id,
                existing_size,
                payload.as_bytes(),
                CompressionMode::Never,
            )?;
            let total_bytes = existing_size.saturating_add(payload.len() as u64);
            Ok(serde_json::json!({
                "ok": true,
                "inode": inode_id,
                "total_bytes": total_bytes,
            })
            .to_string())
        })
        .await
    }

    #[tool(
        description = "Show filesystem status: image path, byte size, quota ceiling, read-only/auto-grow state, encryption/Keyslot summary, Zstd dictionaries, total/used/free blocks, and fragmentation ratio.",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    async fn status(&self) -> String {
        let dm = self.dm.clone();
        let image_display = self.image_path.display().to_string();
        let max_image_bytes = self.max_image_bytes;
        Self::run_tool(move || {
            Ok(Self::build_status_json(&dm, &image_display, max_image_bytes)?.to_string())
        })
        .await
    }

    #[tool(
        description = "Atomically rename or move a file or directory inside the OIFS sandbox image (POSIX overwrite semantics).",
        annotations(
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = false,
            open_world_hint = false
        )
    )]
    async fn rename_path(&self, Parameters(params): Parameters<RenamePathParams>) -> String {
        let dm = self.dm.clone();
        Self::run_tool(move || {
            let (old_parent, old_name) = dm.resolve_parent(&params.old_path)?;
            let (new_parent, new_name) = dm.resolve_parent(&params.new_path)?;
            dm.rename(old_parent, &old_name, new_parent, &new_name)?;
            Ok(serde_json::json!({
                "ok": true,
                "old_path": params.old_path,
                "new_path": params.new_path,
            })
            .to_string())
        })
        .await
    }

    #[tool(
        description = "Inspect metadata of a file or directory inside the OIFS sandbox image.",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    async fn stat_path(&self, Parameters(params): Parameters<StatPathParams>) -> String {
        let dm = self.dm.clone();
        Self::run_tool(move || {
            let inode_id = dm.resolve_path(&params.path)?;
            let inode = dm.read_inode(inode_id)?;
            let kind = match inode.mode {
                FileType::File => "file",
                FileType::Directory => "dir",
            };
            let xattrs = dm.list_xattrs(inode_id).unwrap_or_default();
            Ok(serde_json::json!({
                "ok": true,
                "inode": inode_id,
                "kind": kind,
                "size": inode.logical_size(),
                "compressed_size": inode.compressed_size,
                "created_at": inode.created_at,
                "modified_at": inode.modified_at,
                "encrypted": inode.encrypted,
                "seekable_64k": (inode.flags & oifs::inode::INODE_FLAG_SEEKABLE_64K) != 0,
                "xattrs": xattrs,
            })
            .to_string())
        })
        .await
    }

    #[tool(
        description = "Execute multiple create_file, mkdir, delete, and rename operations atomically via WriteBatch.",
        annotations(
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = false,
            open_world_hint = false
        )
    )]
    async fn write_batch(&self, Parameters(params): Parameters<WriteBatchParams>) -> String {
        let dm = self.dm.clone();
        Self::run_tool(move || {
            let mut wb = dm.begin_write_batch();
            for op in params.ops {
                match op {
                    McpBatchOp::CreateFile {
                        path,
                        content,
                        compression,
                    } => {
                        let mode = parse_compression_str(compression.as_deref())?;
                        let (parent, name) = dm.resolve_parent(&path)?;
                        wb.create_file_with_data(parent, name, content.into_bytes(), mode);
                    }
                    McpBatchOp::Mkdir { path } => {
                        let (parent, name) = dm.resolve_parent(&path)?;
                        wb.mkdir(parent, name);
                    }
                    McpBatchOp::Delete { path } => {
                        let (parent, name) = dm.resolve_parent(&path)?;
                        wb.delete(parent, name);
                    }
                    McpBatchOp::Rename { old_path, new_path } => {
                        let (old_parent, old_name) = dm.resolve_parent(&old_path)?;
                        let (new_parent, new_name) = dm.resolve_parent(&new_path)?;
                        wb.rename(old_parent, old_name, new_parent, new_name);
                    }
                }
            }
            let res = wb.commit()?;
            Ok(serde_json::json!({
                "ok": true,
                "ops_executed": res.ops_executed,
                "wal_transactions": res.wal_transactions,
                "created_inodes": res.created_inodes,
            })
            .to_string())
        })
        .await
    }

    #[tool(
        description = "Online grow or resize the OIFS container image to `size_bytes` (supports in-place and inode-preserving cross-boundary relayout).",
        annotations(
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    async fn resize_image(&self, Parameters(params): Parameters<ResizeImageParams>) -> String {
        let dm = self.dm.clone();
        let max_image_bytes = self.max_image_bytes;
        Self::run_tool(move || {
            if params.size_bytes > max_image_bytes {
                return Err(format!(
                    "Requested size_bytes ({}) exceeds operator quota ceiling ({})",
                    params.size_bytes, max_image_bytes
                )
                .into());
            }
            let stats = if params.grow_only.unwrap_or(false) {
                dm.grow(params.size_bytes)?
            } else {
                dm.resize(params.size_bytes)?
            };
            Ok(serde_json::json!({
                "ok": true,
                "bytes_before": stats.bytes_before,
                "bytes_after": stats.bytes_after,
                "blocks_before": stats.blocks_before,
                "blocks_after": stats.blocks_after,
                "inodes_before": stats.inodes_before,
                "inodes_after": stats.inodes_after,
                "method": resize_method_name(stats.method),
            })
            .to_string())
        })
        .await
    }

    #[tool(
        description = "Reclaim trailing free blocks and compact sparse space in the OIFS container image.",
        annotations(
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    async fn vacuum_image(&self, Parameters(params): Parameters<VacuumImageParams>) -> String {
        let dm = self.dm.clone();
        Self::run_tool(move || {
            let mut opts = VacuumOptions::default();
            if let Some(bytes) = params.min_headroom_bytes {
                opts = opts.with_min_headroom_bytes(bytes);
            }
            if let Some(pct) = params.headroom_percent {
                opts = opts.with_headroom_percent(pct);
            }
            if let Some(floor) = params.min_image_bytes {
                opts = opts.with_min_image_bytes(floor);
            }
            if let Some(relayout) = params.allow_relayout {
                opts = opts.with_allow_relayout(relayout);
            }
            let stats = dm.vacuum(opts)?;
            Ok(serde_json::json!({
                "ok": true,
                "bytes_before": stats.bytes_before,
                "bytes_after": stats.bytes_after,
                "bytes_reclaimed": stats.bytes_reclaimed,
                "blocks_before": stats.blocks_before,
                "blocks_after": stats.blocks_after,
                "blocks_relocated": stats.blocks_relocated,
                "method": resize_method_name(stats.method),
            })
            .to_string())
        })
        .await
    }

    #[tool(
        description = "Configure dynamic Auto-Grow policy on the OIFS container (rejected on read-only mounts).",
        annotations(
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    async fn configure_auto_grow(
        &self,
        Parameters(params): Parameters<ConfigureAutoGrowParams>,
    ) -> String {
        let dm = self.dm.clone();
        let max_image_bytes = self.max_image_bytes;
        Self::run_tool(move || {
            if dm.is_read_only() {
                return Err(DiskManagerError::ReadOnly.into());
            }
            let mut cfg = if params.enabled {
                AutoGrowConfig::enabled()
            } else {
                AutoGrowConfig::disabled()
            };
            if let Some(factor) = params.growth_factor {
                cfg = cfg.with_growth_factor(factor);
            }
            if let Some(min_inc) = params.min_increment_bytes {
                cfg = cfg.with_min_increment_bytes(min_inc);
            }
            if params.enabled {
                match params.max_size_bytes {
                    Some(0) => {
                        return Err(format!(
                            "Cannot disable auto-grow size ceiling (operator limit: {} bytes)",
                            max_image_bytes
                        )
                        .into());
                    }
                    Some(req) if req > max_image_bytes => {
                        return Err(format!(
                            "Requested auto-grow max_size_bytes ({}) exceeds operator quota ceiling ({})",
                            req, max_image_bytes
                        )
                        .into());
                    }
                    Some(req) => {
                        cfg = cfg.with_max_size_bytes(req);
                    }
                    None => {
                        cfg = cfg.with_max_size_bytes(max_image_bytes);
                    }
                }
            } else if let Some(max_bytes) = params.max_size_bytes {
                cfg = cfg.with_max_size_bytes(max_bytes.min(max_image_bytes));
            }
            if let Some(relayout) = params.allow_relayout {
                cfg = cfg.with_allow_relayout(relayout);
            }
            dm.set_auto_grow(cfg);
            let effective = dm.auto_grow_config();
            Ok(serde_json::json!({
                "ok": true,
                "enabled": effective.enabled,
                "growth_factor": effective.growth_factor,
                "min_increment_bytes": effective.min_increment_bytes,
                "max_size_bytes": effective.max_size_bytes,
                "allow_relayout": effective.allow_relayout,
            })
            .to_string())
        })
        .await
    }

    #[tool(
        description = "Train a custom Zstd dictionary from sample files inside a directory in the OIFS image, optionally save it inside the image, and register/activate it.",
        annotations(
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = false,
            open_world_hint = false
        )
    )]
    async fn train_zstd_dict(&self, Parameters(params): Parameters<TrainZstdDictParams>) -> String {
        let dm = self.dm.clone();
        Self::run_tool(move || {
            if dm.is_read_only() {
                return Err(DiskManagerError::ReadOnly.into());
            }
            let dir_inode = dm.resolve_path(&params.dir_path)?;
            let max_dict = params.max_dict_bytes.unwrap_or(64 * 1024);
            let max_samples = params.max_samples.unwrap_or(1024);
            let dict_bytes = dm.train_zstd_dict_from_dir(dir_inode, max_dict, max_samples)?;

            let (dict_id, activated) =
                Self::register_dict_opt_activate(&dm, &dict_bytes, params.activate)?;

            let saved_path_val = if let Some(save_path) = params.save_path {
                let (parent, name) = dm.resolve_parent(&save_path)?;
                match dm.lookup(parent, &name) {
                    Ok(existing_id) => {
                        dm.write_data_truncated(existing_id, &dict_bytes, CompressionMode::Never)?;
                    }
                    Err(_) => {
                        dm.create_file_with_data(
                            parent,
                            &name,
                            &dict_bytes,
                            CompressionMode::Never,
                        )?;
                    }
                }
                Some(save_path)
            } else {
                None
            };

            Ok(serde_json::json!({
                "ok": true,
                "dict_id": dict_id,
                "dict_bytes": dict_bytes.len(),
                "activated": activated,
                "saved_path": saved_path_val,
            })
            .to_string())
        })
        .await
    }

    #[tool(
        description = "Load and register a trained Zstd dictionary stored inside the OIFS image.",
        annotations(
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    async fn load_zstd_dict(&self, Parameters(params): Parameters<LoadZstdDictParams>) -> String {
        let dm = self.dm.clone();
        Self::run_tool(move || {
            if params.activate == Some(true) && dm.is_read_only() {
                return Err(DiskManagerError::ReadOnly.into());
            }
            let inode_id = dm.resolve_path(&params.path)?;
            let dict_bytes = {
                let sess = dm.begin_read();
                let fh = sess.open_file(inode_id)?;
                let inode = fh.inode();
                let dict_size = inode.logical_size();
                if dict_size == 0 || dict_size > oifs::MAX_ZSTD_DICT_BYTES as u64 {
                    return Err(DiskManagerError::Io(std::io::Error::new(
                        std::io::ErrorKind::InvalidInput,
                        format!(
                            "Dictionary file size ({}) must be between 1 and {} bytes",
                            dict_size,
                            oifs::MAX_ZSTD_DICT_BYTES
                        ),
                    ))
                    .into());
                }
                if inode.compressed_size > oifs::MAX_ZSTD_DICT_BYTES as u64 + 1024 * 1024 {
                    return Err(DiskManagerError::Io(std::io::Error::new(
                        std::io::ErrorKind::InvalidInput,
                        "Compressed dictionary exceeds safe Zstd dictionary size limit",
                    ))
                    .into());
                }
                fh.read_all()?
            };
            let (dict_id, activated) =
                Self::register_dict_opt_activate(&dm, &dict_bytes, params.activate)?;
            Ok(serde_json::json!({
                "ok": true,
                "dict_id": dict_id,
                "dict_bytes": dict_bytes.len(),
                "activated": activated,
            })
            .to_string())
        })
        .await
    }

    #[tool(
        description = "Set or clear (omit/null) the active default Zstd compression dictionary ID on this mount.",
        annotations(
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    async fn set_default_zstd_dict(
        &self,
        Parameters(params): Parameters<SetDefaultZstdDictParams>,
    ) -> String {
        let dm = self.dm.clone();
        Self::run_tool(move || {
            if dm.is_read_only() {
                return Err(DiskManagerError::ReadOnly.into());
            }
            dm.set_default_zstd_dict(params.dict_id)?;
            Ok(serde_json::json!({
                "ok": true,
                "default_zstd_dict_id": dm.default_zstd_dict_id(),
            })
            .to_string())
        })
        .await
    }

    #[tool(
        description = "Run online structural consistency check (fsck) on the OIFS image.",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    async fn verify_integrity(&self) -> String {
        let dm = self.dm.clone();
        Self::run_tool(move || Ok(Self::build_integrity_json(&dm)?.to_string())).await
    }
}

// ── ServerHandler ─────────────────────────────────────────────────────

#[rmcp::tool_handler]
impl ServerHandler for OifsMcpServer {
    fn get_info(&self) -> ServerInfo {
        ServerInfo {
            instructions: Some(
                "OIFS Memory Sandbox — Local-only, zero-telemetry sandboxed inode filesystem for AI agent memory \
                 isolated inside a portable .img file. Supports bounded anti-token-drain pagination (read_file default \
                 256 KiB / list_dir default 500 entries), read-only MCP resources (oifs://status, oifs://integrity, \
                 oifs://file/{path}), optional XAES-256-GCM + Block 0 Keyslot encryption, F_RDLCK read-only mounts, \
                 atomic WriteBatch/rename, online fsck, and clean vendor-free export via FUSE or NFSv3."
                    .into(),
            ),
            capabilities: ServerCapabilities::builder()
                .enable_tools()
                .enable_resources()
                .build(),
            ..Default::default()
        }
    }

    fn list_resources(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> impl std::future::Future<Output = std::result::Result<ListResourcesResult, McpError>> + Send + '_
    {
        std::future::ready(Ok(ListResourcesResult {
            resources: Self::static_resources(),
            ..Default::default()
        }))
    }

    fn list_resource_templates(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> impl std::future::Future<
        Output = std::result::Result<ListResourceTemplatesResult, McpError>,
    > + Send + '_ {
        std::future::ready(Ok(ListResourceTemplatesResult {
            resource_templates: Self::static_resource_templates(),
            ..Default::default()
        }))
    }

    async fn read_resource(
        &self,
        request: ReadResourceRequestParams,
        _context: RequestContext<RoleServer>,
    ) -> std::result::Result<ReadResourceResult, McpError> {
        let uri = request.uri;
        let dm = self.dm.clone();
        let image_display = self.image_path.display().to_string();
        let max_image_bytes = self.max_image_bytes;

        match uri.as_str() {
            "oifs://status" => {
                let text = tokio::task::spawn_blocking(move || {
                    Self::build_status_json(&dm, &image_display, max_image_bytes)
                        .and_then(|v| Ok(serde_json::to_string_pretty(&v)?))
                })
                .await
                .map_err(|e| McpError::internal_error(format!("Task join error: {e}"), None))?
                .map_err(|e| McpError::internal_error(format!("{e}"), None))?;

                Ok(ReadResourceResult {
                    contents: vec![ResourceContents::TextResourceContents {
                        uri,
                        mime_type: Some("application/json".to_string()),
                        text,
                        meta: None,
                    }],
                })
            }
            "oifs://integrity" => {
                let text = tokio::task::spawn_blocking(move || {
                    Self::build_integrity_json(&dm)
                        .and_then(|v| Ok(serde_json::to_string_pretty(&v)?))
                })
                .await
                .map_err(|e| McpError::internal_error(format!("Task join error: {e}"), None))?
                .map_err(|e| McpError::internal_error(format!("{e}"), None))?;

                Ok(ReadResourceResult {
                    contents: vec![ResourceContents::TextResourceContents {
                        uri,
                        mime_type: Some("application/json".to_string()),
                        text,
                        meta: None,
                    }],
                })
            }
            _ => {
                let Some(path) = uri.strip_prefix("oifs://file/") else {
                    return Err(McpError::resource_not_found(
                        format!("Unknown OIFS resource URI: {uri}"),
                        None,
                    ));
                };
                if path.is_empty() {
                    return Err(McpError::invalid_params(
                        "Resource URI oifs://file/{path} requires a non-empty path",
                        None,
                    ));
                }
                let path_owned = path.to_string();
                let res = tokio::task::spawn_blocking(move || {
                    Self::read_bounded_utf8_file(&dm, &path_owned, None, None)
                })
                .await
                .map_err(|e| McpError::internal_error(format!("Task join error: {e}"), None))?;

                let text = res.map_err(|e| {
                    if let Some(DiskManagerError::Io(io_err)) = e.downcast_ref::<DiskManagerError>()
                        && io_err.kind() == std::io::ErrorKind::NotFound
                    {
                        McpError::resource_not_found(format!("{e}"), None)
                    } else {
                        McpError::internal_error(format!("{e}"), None)
                    }
                })?;

                Ok(ReadResourceResult {
                    contents: vec![ResourceContents::TextResourceContents {
                        uri,
                        mime_type: Some("text/plain".to_string()),
                        text,
                        meta: None,
                    }],
                })
            }
        }
    }
}

// ── Entry point ───────────────────────────────────────────────────────

fn print_usage() {
    eprintln!("Usage: oifs_mcp [OPTIONS] [IMAGE_PATH]");
    eprintln!();
    eprintln!("Options:");
    eprintln!(
        "  --size <MB>          Initial size when creating a new image (default: {} MB)",
        DEFAULT_SIZE_MB
    );
    eprintln!("  --journal            Enable metadata WAL journaling when creating a new image");
    eprintln!("  --no-mmap            Use pure positional pread/pwrite I/O (zero mmap)");
    eprintln!("  --read-only          Open existing image in strict read-only mode (F_RDLCK)");
    eprintln!(
        "  --auto-grow[=MAX_MB] Enable transparent auto-grow on capacity exhaustion (optional cap in MB)"
    );
    eprintln!("  --dict <PATH>        Load a trained Zstd dictionary file from host at startup");
    eprintln!(
        "  --cipher <NAME>      Encryption cipher for new encrypted images: aes256-gcm (default) or xchacha20-poly1305"
    );
    eprintln!(
        "  --print-schema       Print deterministic MCP tools & resources JSON schema to stdout and exit"
    );
    eprintln!("  -h, --help           Show this help");
    eprintln!();
    eprintln!("Environment:");
    eprintln!("  OIFS_PASSWORD        If set, opens (or creates) the image as encrypted.");
    eprintln!("                       Required to open an existing encrypted image.");
}

#[tokio::main]
async fn main() -> Result<()> {
    if std::env::args().skip(1).any(|a| a == "--print-schema") {
        let schema = OifsMcpServer::build_machine_schema();
        println!("{}", serde_json::to_string_pretty(&schema)?);
        return Ok(());
    }
    let mut image_path: Option<PathBuf> = None;
    let mut size_mb: u64 = DEFAULT_SIZE_MB;
    let mut journal = false;
    let mut storage_mode = StorageMode::Mmap;
    let mut read_only = false;
    let mut auto_grow = AutoGrowConfig::disabled();
    let mut dict_path: Option<PathBuf> = None;
    let mut cipher = EncryptionCipher::default();

    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        if let Some(cap_str) = arg.strip_prefix("--auto-grow=") {
            let max_mb: u64 = cap_str
                .parse()
                .map_err(|e| format!("--auto-grow cap '{}' invalid: {}", cap_str, e))?;
            let max_bytes = max_mb
                .checked_mul(1024 * 1024)
                .ok_or_else(|| format!("--auto-grow cap is too large: {} MB", max_mb))?;
            auto_grow = AutoGrowConfig::enabled().with_max_size_bytes(max_bytes);
            continue;
        }
        match arg.as_str() {
            "--size" => {
                let v = args.next().ok_or("--size requires a value (MB)")?;
                size_mb = v
                    .parse()
                    .map_err(|e| format!("--size value '{}' invalid: {}", v, e))?;
            }
            "--journal" => journal = true,
            "--no-mmap" => storage_mode = StorageMode::FileIo,
            "--read-only" => read_only = true,
            "--auto-grow" => auto_grow = AutoGrowConfig::enabled(),
            "--dict" => {
                let v = args
                    .next()
                    .ok_or("--dict requires a dictionary file path")?;
                dict_path = Some(PathBuf::from(v));
            }
            "--cipher" => {
                let v = args.next().ok_or("--cipher requires a cipher name")?;
                cipher = EncryptionCipher::parse(&v).map_err(|e| e.to_string())?;
            }
            "-h" | "--help" => {
                print_usage();
                return Ok(());
            }
            other if other.starts_with("--") => {
                return Err(format!("Unknown option: {}", other).into());
            }
            other if image_path.is_none() => {
                image_path = Some(PathBuf::from(other));
            }
            other => {
                return Err(format!("Unexpected positional argument: {}", other).into());
            }
        }
    }

    let image_path = image_path.unwrap_or_else(|| PathBuf::from(DEFAULT_IMAGE));
    // The multiplication used to overflow silently (a huge `--size`
    // wrapped around and produced a tiny image).
    let size_bytes = size_mb
        .checked_mul(1024)
        .and_then(|mb| mb.checked_mul(1024))
        .ok_or_else(|| format!("--size value is too large: {} MB", size_mb))?;
    let password = std::env::var("OIFS_PASSWORD").ok();

    eprintln!(
        "[oifs-mcp] image={} size={}MB encrypted={} cipher={} journal={} read_only={} auto_grow={}",
        image_path.display(),
        size_mb,
        password.is_some(),
        cipher,
        journal,
        read_only,
        auto_grow.enabled
    );

    let server = OifsMcpServer::new(OifsMcpConfig {
        image_path,
        size_bytes,
        password,
        journal,
        storage_mode,
        read_only,
        auto_grow,
        dict_path,
        cipher,
    })?;
    let service = server.serve(rmcp::transport::stdio()).await?;
    service.waiting().await?;

    Ok(())
}
