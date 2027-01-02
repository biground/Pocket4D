//! Chunked remote attachment upload staging, filename sanitization, SHA-256 verification,
//! and strict `SendMessage` remote attachment path jail (`WO-195`).
//!
//! Security guarantees:
//! - Chunk size is capped at [`MAX_REMOTE_UPLOAD_CHUNK_BYTES`] (`192 KiB`), matching `read_file_bytes`.
//! - Total payload is capped at `8 MiB` for `image` uploads and `16 MiB` for general `file` uploads.
//! - Uploaded general files are staged and atomically committed strictly inside
//!   `<attachments_dir>/remote-uploads/<upload_id>-<safe_name>` (outside any Git workspace so
//!   remote uploads NEVER pollute `git status`).
//! - Uploaded images are verified by SHA-256 and ingested via [`crate::model::ingest_image_bytes`]
//!   into `<attachments_dir>` with full dimension checks, thumbnail generation, and deduplication.
//! - `SendMessage` strictly jails every remote `ImageAttachment.rel_path` inside `<attachments_dir>`
//!   and every remote `FilePathAttachment.path` as a direct regular file inside
//!   `<attachments_dir>/remote-uploads/` (rejecting traversal, symlinks, Windows reparse points,
//!   directories, staging files, and arbitrary host paths).

use std::collections::HashMap;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use ring::digest::{Context as Sha256Context, SHA256};

use super::grant::constant_time_eq_ascii;
use super::identity::{encode_lower_hex, normalize_sha256_hex};
use super::rpc::RemoteUploadPurpose;
use super::scoped_fs::decode_standard_base64_strict;
use crate::model::{
    FilePathAttachment, ImageAttachment, MAX_IMAGE_ATTACHMENT_BYTES, MAX_IMAGES_PER_MESSAGE,
    format_byte_size, ingest_image_bytes, sha256_file_streaming as model_sha256_file_streaming,
    validate_image_attachments_batch, validate_relative_attachment_path,
};

#[cfg(windows)]
use std::os::windows::fs::MetadataExt;

#[cfg(windows)]
const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;

/// Maximum raw chunk size per `upload_attachment_chunk` call (192 KiB, matching `read_file_bytes`).
pub const MAX_REMOTE_UPLOAD_CHUNK_BYTES: usize = 192 * 1024;
/// Exact standard padded RFC 4648 base64 length of a full 192 KiB chunk (262,144 ASCII bytes).
pub const MAX_REMOTE_UPLOAD_CHUNK_BASE64_LEN: usize = MAX_REMOTE_UPLOAD_CHUNK_BYTES.div_ceil(3) * 4;
/// Maximum total byte size for remote `image` uploads (`8 MiB`).
pub const MAX_REMOTE_UPLOAD_IMAGE_BYTES: u64 = MAX_IMAGE_ATTACHMENT_BYTES as u64;
/// Maximum total byte size for remote general `file` uploads (`16 MiB`).
pub const MAX_REMOTE_UPLOAD_FILE_BYTES: u64 = 16 * 1024 * 1024;
/// Subdirectory under host `attachments_dir` holding committed remote non-image uploads.
pub const REMOTE_UPLOADS_SUBDIR: &str = "remote-uploads";
/// Hidden staging subdirectory under `<attachments_dir>/remote-uploads/` holding `.part` uploads.
pub const REMOTE_UPLOAD_STAGING_SUBDIR: &str = ".staging";
/// Hidden receipt subdirectory under `<attachments_dir>/remote-uploads/` recording committed SHA-256
/// and exact byte length per uploaded file for send-time integrity verification (`WO-211A`).
pub const REMOTE_UPLOAD_RECEIPTS_SUBDIR: &str = ".receipts";

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
struct RemoteFileUploadReceipt {
    upload_id: String,
    shared_workspace_id: String,
    caller_peer_id: String,
    sha256: String,
    byte_len: u64,
}

fn sha256_file_streaming(path: &Path) -> Result<(String, u64), RemoteUploadError> {
    model_sha256_file_streaming(path).map_err(|_| {
        RemoteUploadError::new(
            500,
            "fs_io_error",
            "failed to read attachment file for integrity verification",
        )
    })
}
/// Maximum number of concurrent in-flight upload sessions per caller peer.
pub const MAX_ACTIVE_UPLOADS_PER_CALLER: usize = 8;
/// Maximum total concurrent in-flight upload sessions across all peers.
pub const MAX_ACTIVE_UPLOADS_GLOBAL: usize = 32;
/// Idle timeout after which abandoned staging uploads are purged (10 minutes).
pub const REMOTE_UPLOAD_SESSION_TTL_MS: i64 = 10 * 60 * 1000;
/// Maximum number of file attachments permitted on a single remote `SendMessage` call.
pub const MAX_REMOTE_FILE_ATTACHMENTS_PER_MESSAGE: usize = 8;

const MAX_SANITIZED_FILENAME_BYTES: usize = 120;
const FALLBACK_UPLOAD_FILENAME: &str = "upload.bin";

const WINDOWS_RESERVED_DEVICE_NAMES: &[&str] = &[
    "CON", "PRN", "AUX", "NUL", "COM1", "COM2", "COM3", "COM4", "COM5", "COM6", "COM7", "COM8",
    "COM9", "LPT1", "LPT2", "LPT3", "LPT4", "LPT5", "LPT6", "LPT7", "LPT8", "LPT9",
];

static REMOTE_UPLOAD_SEQ: AtomicU64 = AtomicU64::new(1);

/// Structured error returned by remote upload staging and `SendMessage` attachment jail checks.
/// Never leaks host filesystem paths in `message`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteUploadError {
    pub status_code: u16,
    pub code: &'static str,
    pub message: String,
}

impl RemoteUploadError {
    pub fn new(status_code: u16, code: &'static str, message: impl Into<String>) -> Self {
        Self {
            status_code,
            code,
            message: message.into(),
        }
    }
}

impl std::fmt::Display for RemoteUploadError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "[{} {}] {}", self.status_code, self.code, self.message)
    }
}

impl std::error::Error for RemoteUploadError {}

/// Outcome produced when a chunked upload session commits successfully.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommittedRemoteUpload {
    pub upload_id: String,
    pub shared_workspace_id: String,
    pub purpose: RemoteUploadPurpose,
    pub sha256: String,
    pub byte_len: u64,
    pub image_attachment: Option<ImageAttachment>,
    pub file_attachment: Option<FilePathAttachment>,
}

/// Sanitizes an untrusted remote filename for safe single-segment storage under `remote-uploads/`:
/// - Strips path separators (`/` and `\`), taking only the final non-empty segment
/// - Strips ASCII control characters, NUL, and Windows-illegal characters
/// - Eliminates all `..` traversal sequences
/// - Avoids Windows reserved device names (`CON`, `NUL`, `COM1`, ...)
/// - Clamps length safely on UTF-8 char boundaries
/// - Falls back to `upload.bin` when empty or dot-only
pub fn sanitize_remote_upload_filename(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return FALLBACK_UPLOAD_FILENAME.to_string();
    }

    // Reject trailing traversal segments (`foo/..` -> `..` -> fallback) rather than descending
    // into an earlier segment.
    let leaf = trimmed
        .rsplit(['/', '\\'])
        .find(|seg| !seg.is_empty())
        .unwrap_or("");
    if leaf.is_empty() || leaf == "." || leaf == ".." {
        return FALLBACK_UPLOAD_FILENAME.to_string();
    }

    let mut cleaned = String::with_capacity(leaf.len());
    for ch in leaf.chars() {
        if ch.is_control()
            || matches!(
                ch,
                '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|' | '\0'
            )
        {
            continue;
        }
        cleaned.push(ch);
    }

    // Eliminate every `..` occurrence so parent traversal can never appear in the filename.
    while cleaned.contains("..") {
        cleaned = cleaned.replace("..", "_");
    }

    // Strip leading/trailing dots and spaces (Windows forbids trailing dots/spaces; leading dots
    // would create hidden files like `.staging`).
    let cleaned = cleaned
        .trim_matches(|c: char| c == '.' || c.is_whitespace())
        .to_string();
    if cleaned.is_empty() || cleaned.chars().all(|c| c == '_' || c == '.') {
        return FALLBACK_UPLOAD_FILENAME.to_string();
    }

    // Guard against Windows reserved device names (`CON`, `CON.txt`, `NUL`, etc.).
    let stem = cleaned.split('.').next().unwrap_or("");
    let safe_reserved = if WINDOWS_RESERVED_DEVICE_NAMES
        .iter()
        .any(|res| res.eq_ignore_ascii_case(stem))
    {
        format!("file-{cleaned}")
    } else {
        cleaned
    };

    let bounded = truncate_filename_utf8_bytes(&safe_reserved, MAX_SANITIZED_FILENAME_BYTES);
    let final_trimmed = bounded
        .trim_matches(|c: char| c == '.' || c.is_whitespace())
        .to_string();
    if final_trimmed.is_empty() {
        FALLBACK_UPLOAD_FILENAME.to_string()
    } else {
        final_trimmed
    }
}

fn truncate_filename_utf8_bytes(name: &str, max_bytes: usize) -> String {
    if name.len() <= max_bytes {
        return name.to_string();
    }
    // Preserve a reasonable extension (<= 16 bytes) when truncating the stem.
    if let Some(dot) = name.rfind('.') {
        let ext = &name[dot..];
        if dot > 0 && ext.len() <= 16 && ext.len() + 1 < max_bytes {
            let stem_budget = max_bytes - ext.len();
            let stem_prefix = take_utf8_prefix(&name[..dot], stem_budget).trim_end_matches('.');
            if !stem_prefix.is_empty() {
                return format!("{stem_prefix}{ext}");
            }
        }
    }
    take_utf8_prefix(name, max_bytes).to_string()
}

fn take_utf8_prefix(s: &str, max_bytes: usize) -> &str {
    if s.len() <= max_bytes {
        return s;
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

fn is_symlink_or_reparse(meta: &fs::Metadata) -> bool {
    if meta.file_type().is_symlink() {
        return true;
    }
    #[cfg(windows)]
    {
        if (meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) != 0 {
            return true;
        }
    }
    false
}

struct ActiveRemoteUpload {
    upload_id: String,
    caller_host_id: String,
    shared_workspace_id: String,
    purpose: RemoteUploadPurpose,
    safe_file_name: String,
    mime_type: Option<String>,
    total_bytes: u64,
    received_bytes: u64,
    staging_path: PathBuf,
    sha256_ctx: Sha256Context,
    updated_at_ms: i64,
}

/// Host-side in-memory registry of active chunked remote attachment uploads backed by temporary
/// `.part` files inside `<attachments_dir>/remote-uploads/.staging/`.
#[derive(Default)]
pub struct RemoteUploadStore {
    sessions: HashMap<String, ActiveRemoteUpload>,
}

impl Drop for RemoteUploadStore {
    fn drop(&mut self) {
        for (_, session) in self.sessions.drain() {
            let _ = fs::remove_file(&session.staging_path);
        }
    }
}

impl RemoteUploadStore {
    pub fn new() -> Self {
        Self {
            sessions: HashMap::new(),
        }
    }

    pub fn active_count(&self) -> usize {
        self.sessions.len()
    }

    fn prune_expired(&mut self, now_ms: i64) {
        let expired_ids: Vec<String> = self
            .sessions
            .iter()
            .filter(|(_, s)| now_ms.saturating_sub(s.updated_at_ms) > REMOTE_UPLOAD_SESSION_TTL_MS)
            .map(|(id, _)| id.clone())
            .collect();
        for id in expired_ids {
            if let Some(session) = self.sessions.remove(&id) {
                let _ = fs::remove_file(&session.staging_path);
            }
        }
    }

    /// Starts a new chunked upload session after verifying size caps and concurrency limits.
    #[allow(clippy::too_many_arguments)]
    pub fn begin(
        &mut self,
        attachments_dir: &Path,
        caller_host_id: &str,
        shared_workspace_id: &str,
        purpose: RemoteUploadPurpose,
        raw_file_name: &str,
        mime_type: Option<String>,
        total_bytes: u64,
        now_ms: i64,
    ) -> Result<(String, String), RemoteUploadError> {
        self.prune_expired(now_ms);

        let max_bytes = purpose.max_total_bytes();
        if purpose == RemoteUploadPurpose::Image && total_bytes == 0 {
            return Err(RemoteUploadError::new(
                400,
                "invalid_payload",
                "image upload total_bytes must be greater than 0",
            ));
        }
        if total_bytes > max_bytes {
            return Err(RemoteUploadError::new(
                413,
                "file_too_large",
                format!(
                    "{} upload size {} exceeds limit {}",
                    purpose.as_str(),
                    format_byte_size(total_bytes),
                    format_byte_size(max_bytes)
                ),
            ));
        }

        if self.sessions.len() >= MAX_ACTIVE_UPLOADS_GLOBAL {
            return Err(RemoteUploadError::new(
                503,
                "busy",
                "host concurrent upload limit reached; retry shortly",
            ));
        }
        let caller_active = self
            .sessions
            .values()
            .filter(|s| s.caller_host_id == caller_host_id)
            .count();
        if caller_active >= MAX_ACTIVE_UPLOADS_PER_CALLER {
            return Err(RemoteUploadError::new(
                503,
                "busy",
                "caller concurrent upload limit reached; finish or wait for active uploads",
            ));
        }

        let safe_file_name = sanitize_remote_upload_filename(raw_file_name);
        let seq = REMOTE_UPLOAD_SEQ.fetch_add(1, Ordering::Relaxed);
        let upload_id = format!("upl-{now_ms}-{seq:04}");

        let staging_dir = attachments_dir
            .join(REMOTE_UPLOADS_SUBDIR)
            .join(REMOTE_UPLOAD_STAGING_SUBDIR);
        fs::create_dir_all(&staging_dir).map_err(|_| {
            RemoteUploadError::new(500, "fs_io_error", "failed to prepare remote upload staging")
        })?;
        let staging_path = staging_dir.join(format!("{upload_id}.part"));
        OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&staging_path)
            .map_err(|_| {
                RemoteUploadError::new(500, "fs_io_error", "failed to create remote upload staging file")
            })?;

        let cleaned_mime = mime_type
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty() && s.len() <= 128 && !s.bytes().any(|b| b.is_ascii_control()))
            .map(str::to_string);

        self.sessions.insert(
            upload_id.clone(),
            ActiveRemoteUpload {
                upload_id: upload_id.clone(),
                caller_host_id: caller_host_id.to_string(),
                shared_workspace_id: shared_workspace_id.to_string(),
                purpose,
                safe_file_name: safe_file_name.clone(),
                mime_type: cleaned_mime,
                total_bytes,
                received_bytes: 0,
                staging_path,
                sha256_ctx: Sha256Context::new(&SHA256),
                updated_at_ms: now_ms,
            },
        );

        Ok((upload_id, safe_file_name))
    }

    /// Appends one sequential bounded chunk (<= 192 KiB raw) to an active upload session.
    #[allow(clippy::too_many_arguments)]
    pub fn append_chunk(
        &mut self,
        caller_host_id: &str,
        shared_workspace_id: &str,
        upload_id: &str,
        offset: u64,
        data_base64: &str,
        now_ms: i64,
    ) -> Result<(u64, u64), RemoteUploadError> {
        self.prune_expired(now_ms);

        let is_owner = self.sessions.get(upload_id).is_some_and(|s| {
            s.caller_host_id == caller_host_id && s.shared_workspace_id == shared_workspace_id
        });
        if !is_owner {
            return Err(RemoteUploadError::new(
                404,
                "not_found",
                "upload session not found",
            ));
        }

        if data_base64.len() > MAX_REMOTE_UPLOAD_CHUNK_BASE64_LEN {
            return Err(RemoteUploadError::new(
                413,
                "chunk_too_large",
                format!(
                    "encoded upload chunk exceeds maximum chunk size ({MAX_REMOTE_UPLOAD_CHUNK_BYTES} bytes)"
                ),
            ));
        }
        let decoded = decode_standard_base64_strict(data_base64).map_err(|_| {
            RemoteUploadError::new(400, "invalid_payload", "invalid base64 chunk payload")
        })?;
        if decoded.is_empty() {
            return Err(RemoteUploadError::new(
                400,
                "invalid_payload",
                "upload chunk must not be empty",
            ));
        }
        if decoded.len() > MAX_REMOTE_UPLOAD_CHUNK_BYTES {
            return Err(RemoteUploadError::new(
                413,
                "chunk_too_large",
                format!(
                    "upload chunk size {} exceeds limit {}",
                    decoded.len(),
                    MAX_REMOTE_UPLOAD_CHUNK_BYTES
                ),
            ));
        }

        let Some(session) = self.sessions.get_mut(upload_id) else {
            return Err(RemoteUploadError::new(
                404,
                "not_found",
                "upload session not found",
            ));
        };

        if offset != session.received_bytes {
            return Err(RemoteUploadError::new(
                409,
                "offset_mismatch",
                format!(
                    "chunk offset mismatch: expected {}, got {offset}",
                    session.received_bytes
                ),
            ));
        }

        let next_received = session
            .received_bytes
            .checked_add(decoded.len() as u64)
            .ok_or_else(|| RemoteUploadError::new(413, "file_too_large", "upload size overflow"))?;
        if next_received > session.total_bytes || next_received > session.purpose.max_total_bytes() {
            let staging_path = session.staging_path.clone();
            self.sessions.remove(upload_id);
            let _ = fs::remove_file(&staging_path);
            return Err(RemoteUploadError::new(
                413,
                "file_too_large",
                "uploaded byte count exceeded declared or allowed limit",
            ));
        }

        let mut file = OpenOptions::new()
            .append(true)
            .open(&session.staging_path)
            .map_err(|_| {
                RemoteUploadError::new(500, "fs_io_error", "failed to open remote upload staging file")
            })?;
        if file.write_all(&decoded).is_err() {
            let staging_path = session.staging_path.clone();
            self.sessions.remove(upload_id);
            let _ = fs::remove_file(&staging_path);
            return Err(RemoteUploadError::new(
                500,
                "fs_io_error",
                "failed to write remote upload chunk",
            ));
        }

        session.sha256_ctx.update(&decoded);
        session.received_bytes = next_received;
        session.updated_at_ms = now_ms;
        Ok((session.received_bytes, session.total_bytes))
    }

    /// Verifies completeness and SHA-256 integrity, then atomically commits the staged upload
    /// into either host `attachments_dir` (via `ingest_image_bytes`) or
    /// `<attachments_dir>/remote-uploads/<upload_id>-<safe_name>`.
    pub fn commit(
        &mut self,
        attachments_dir: &Path,
        caller_host_id: &str,
        shared_workspace_id: &str,
        upload_id: &str,
        expected_sha256: &str,
        now_ms: i64,
    ) -> Result<CommittedRemoteUpload, RemoteUploadError> {
        self.prune_expired(now_ms);

        let normalized_expected = normalize_sha256_hex(expected_sha256).map_err(|_| {
            RemoteUploadError::new(
                400,
                "invalid_payload",
                "expected_sha256 must be a valid 64-character hex digest",
            )
        })?;

        let is_owner = self.sessions.get(upload_id).is_some_and(|s| {
            s.caller_host_id == caller_host_id && s.shared_workspace_id == shared_workspace_id
        });
        if !is_owner {
            return Err(RemoteUploadError::new(
                404,
                "not_found",
                "upload session not found",
            ));
        }

        let session = self.sessions.remove(upload_id).ok_or_else(|| {
            RemoteUploadError::new(404, "not_found", "upload session not found")
        })?;

        struct StagingCleanupGuard {
            path: PathBuf,
            armed: bool,
        }
        impl Drop for StagingCleanupGuard {
            fn drop(&mut self) {
                if self.armed {
                    let _ = fs::remove_file(&self.path);
                }
            }
        }
        let mut cleanup = StagingCleanupGuard {
            path: session.staging_path.clone(),
            armed: true,
        };

        if session.received_bytes != session.total_bytes {
            return Err(RemoteUploadError::new(
                400,
                "incomplete_upload",
                format!(
                    "upload incomplete: received {} of {} bytes",
                    session.received_bytes, session.total_bytes
                ),
            ));
        }

        let meta = fs::symlink_metadata(&session.staging_path).map_err(|_| {
            RemoteUploadError::new(500, "fs_io_error", "staged upload file missing")
        })?;
        if is_symlink_or_reparse(&meta) || !meta.is_file() || meta.len() != session.total_bytes {
            return Err(RemoteUploadError::new(
                500,
                "fs_io_error",
                "staged upload file integrity check failed",
            ));
        }

        let actual_sha256 = encode_lower_hex(session.sha256_ctx.finish().as_ref());
        if !constant_time_eq_ascii(&actual_sha256, &normalized_expected) {
            return Err(RemoteUploadError::new(
                422,
                "sha256_mismatch",
                "SHA-256 verification failed: uploaded payload digest does not match expected_sha256",
            ));
        }

        match session.purpose {
            RemoteUploadPurpose::Image => {
                let raw_bytes = fs::read(&session.staging_path).map_err(|_| {
                    RemoteUploadError::new(500, "fs_io_error", "failed to read staged image upload")
                })?;
                // Drop staging file immediately (guard remains armed).
                let image_att = ingest_image_bytes(
                    attachments_dir,
                    &raw_bytes,
                    session.mime_type.as_deref(),
                    Some(&session.safe_file_name),
                    now_ms,
                )
                .map_err(|reason| RemoteUploadError::new(400, "invalid_image", reason))?;

                Ok(CommittedRemoteUpload {
                    upload_id: session.upload_id,
                    shared_workspace_id: session.shared_workspace_id,
                    purpose: RemoteUploadPurpose::Image,
                    sha256: actual_sha256,
                    byte_len: image_att.byte_len,
                    image_attachment: Some(image_att),
                    file_attachment: None,
                })
            }
            RemoteUploadPurpose::File => {
                let uploads_dir = attachments_dir.join(REMOTE_UPLOADS_SUBDIR);
                fs::create_dir_all(&uploads_dir).map_err(|_| {
                    RemoteUploadError::new(
                        500,
                        "fs_io_error",
                        "failed to prepare remote uploads directory",
                    )
                })?;
                let final_name = format!("{}-{}", session.upload_id, session.safe_file_name);
                let target_path = uploads_dir.join(&final_name);

                // P2-R2-02 (WO-211A): Protect the committed file under `remote-uploads/` until
                // its `.receipts/<final_name>.json` receipt has been durably written; any failure
                // while creating `.receipts/` or writing the receipt cleans up `target_path` too.
                let mut committed_cleanup = StagingCleanupGuard {
                    path: target_path.clone(),
                    armed: false,
                };

                // Atomic move inside the same parent directory (`remote-uploads/.staging` -> `remote-uploads/`).
                if fs::rename(&session.staging_path, &target_path).is_err() {
                    fs::copy(&session.staging_path, &target_path).map_err(|_| {
                        RemoteUploadError::new(
                            500,
                            "fs_io_error",
                            "failed to commit uploaded file into remote-uploads",
                        )
                    })?;
                    // Leave `cleanup` armed to delete `.part`, and arm `committed_cleanup` for `target_path`.
                    committed_cleanup.armed = true;
                } else {
                    cleanup.armed = false;
                    committed_cleanup.armed = true;
                }

                // Write persisted upload receipt for send-time integrity & workspace verification (`WO-211A`).
                let receipts_dir = uploads_dir.join(REMOTE_UPLOAD_RECEIPTS_SUBDIR);
                fs::create_dir_all(&receipts_dir).map_err(|_| {
                    RemoteUploadError::new(
                        500,
                        "fs_io_error",
                        "failed to prepare remote upload receipts directory",
                    )
                })?;
                let receipt = RemoteFileUploadReceipt {
                    upload_id: session.upload_id.clone(),
                    shared_workspace_id: session.shared_workspace_id.clone(),
                    caller_peer_id: session.caller_host_id.clone(),
                    sha256: actual_sha256.clone(),
                    byte_len: session.total_bytes,
                };
                let receipt_bytes = serde_json::to_vec(&receipt).map_err(|_| {
                    RemoteUploadError::new(
                        500,
                        "fs_io_error",
                        "failed to serialize remote upload receipt",
                    )
                })?;
                let receipt_path = receipts_dir.join(format!("{final_name}.json"));
                fs::write(&receipt_path, &receipt_bytes).map_err(|_| {
                    let _ = fs::remove_file(&receipt_path);
                    RemoteUploadError::new(
                        500,
                        "fs_io_error",
                        "failed to persist remote upload receipt",
                    )
                })?;
                committed_cleanup.armed = false;

                let file_att = FilePathAttachment {
                    path: target_path.to_string_lossy().into_owned(),
                    is_dir: false,
                };
                Ok(CommittedRemoteUpload {
                    upload_id: session.upload_id,
                    shared_workspace_id: session.shared_workspace_id,
                    purpose: RemoteUploadPurpose::File,
                    sha256: actual_sha256,
                    byte_len: session.total_bytes,
                    image_attachment: None,
                    file_attachment: Some(file_att),
                })
            }
        }
    }
}

/// Strictly validates remote `ImageAttachment` references supplied on `SendMessage`:
/// - Every `rel_path` must be a single clean filename directly inside `attachments_dir`
///   (no traversal, no nested subdirs, no symlinks/reparse points, canonical parent == `attachments_dir`).
/// - Reuses `validate_image_attachments_batch` for count, MIME, dimension, and total size bounds.
pub fn validate_remote_send_image_attachments(
    attachments_dir: &Path,
    images: &[ImageAttachment],
) -> Result<Vec<ImageAttachment>, RemoteUploadError> {
    if images.is_empty() {
        return Ok(Vec::new());
    }
    if images.len() > MAX_IMAGES_PER_MESSAGE {
        return Err(RemoteUploadError::new(
            400,
            "invalid_payload",
            format!("too many image attachments (max {MAX_IMAGES_PER_MESSAGE})"),
        ));
    }

    let canonical_root = fs::canonicalize(attachments_dir).map_err(|_| {
        RemoteUploadError::new(
            403,
            "path_traversal_forbidden",
            "referenced image attachment is outside host attachments directory",
        )
    })?;

    for img in images {
        // P1-R3-02 (WO-211A): Reject non-canonical leading/trailing whitespace so validation,
        // SQLite persistence, and downstream file reads strictly agree on the exact `rel_path`.
        if img.rel_path != img.rel_path.trim() {
            return Err(RemoteUploadError::new(
                403,
                "path_traversal_forbidden",
                "image attachment rel_path must not contain leading or trailing whitespace",
            ));
        }
        validate_relative_attachment_path(&img.rel_path).map_err(|_| {
            RemoteUploadError::new(
                403,
                "path_traversal_forbidden",
                "image attachment rel_path contains forbidden path syntax",
            )
        })?;
        // Remote image attachments must address a direct ingested file in `attachments_dir` root
        // (e.g. `img-<sha24>.png`), never `remote-uploads/`, `thumbs/`, or nested paths.
        let rel = Path::new(&img.rel_path);
        let mut comps = rel.components();
        match (comps.next(), comps.next()) {
            (Some(Component::Normal(_)), None) => {}
            _ => {
                return Err(RemoteUploadError::new(
                    403,
                    "path_traversal_forbidden",
                    "image attachment rel_path must be a single filename inside attachments_dir",
                ));
            }
        }

        let candidate = attachments_dir.join(rel);
        let meta = fs::symlink_metadata(&candidate).map_err(|_| {
            RemoteUploadError::new(
                403,
                "path_traversal_forbidden",
                "referenced image attachment does not exist in host attachments directory",
            )
        })?;
        if is_symlink_or_reparse(&meta) || !meta.is_file() {
            return Err(RemoteUploadError::new(
                403,
                "path_traversal_forbidden",
                "referenced image attachment must be a regular file inside attachments_dir",
            ));
        }

        let canonical_candidate = fs::canonicalize(&candidate).map_err(|_| {
            RemoteUploadError::new(
                403,
                "path_traversal_forbidden",
                "failed to verify canonical image attachment path",
            )
        })?;
        if canonical_candidate.parent() != Some(canonical_root.as_path()) {
            return Err(RemoteUploadError::new(
                403,
                "path_traversal_forbidden",
                "referenced image attachment escapes host attachments directory",
            ));
        }

        // P1-03 + P2-R2-01 (WO-211A): Verify on-disk image byte length & real SHA-256 strictly
        // match descriptor in a single streaming pass (avoiding duplicate full-file reads).
        if meta.len() != img.byte_len {
            return Err(RemoteUploadError::new(
                422,
                "integrity_mismatch",
                "referenced image attachment byte_len does not match file on disk",
            ));
        }
        if img.byte_len == 0 || img.byte_len > MAX_IMAGE_ATTACHMENT_BYTES as u64 {
            return Err(RemoteUploadError::new(
                400,
                "invalid_payload",
                format!(
                    "referenced image attachment '{}' byte_len out of allowed bounds",
                    img.display_name()
                ),
            ));
        }
        let expected_sha = normalize_sha256_hex(&img.sha256).map_err(|_| {
            RemoteUploadError::new(
                400,
                "invalid_payload",
                "image attachment sha256 must be a valid 64-char hex digest",
            )
        })?;
        let (actual_sha, actual_len) = sha256_file_streaming(&canonical_candidate)?;
        if actual_len != img.byte_len {
            return Err(RemoteUploadError::new(
                422,
                "integrity_mismatch",
                "referenced image attachment size changed during integrity verification",
            ));
        }
        if !constant_time_eq_ascii(&actual_sha, &expected_sha) {
            return Err(RemoteUploadError::new(
                422,
                "sha256_mismatch",
                "referenced image attachment SHA-256 does not match file content on disk",
            ));
        }
    }

    // Metadata/count/MIME/dimensions/total-size validation only (`None`) because every file's
    // path jail, regular-file check, byte_len, and streaming SHA-256 were already verified above.
    validate_image_attachments_batch(images, None)
        .map_err(|reason| RemoteUploadError::new(400, "invalid_payload", reason))?;

    Ok(images.to_vec())
}

/// Strictly validates remote `FilePathAttachment` references supplied on `SendMessage` / `CreateThread`.
pub fn validate_remote_send_file_attachments(
    attachments_dir: &Path,
    files: &[FilePathAttachment],
) -> Result<Vec<FilePathAttachment>, RemoteUploadError> {
    validate_remote_send_file_attachments_for_workspace(attachments_dir, None, files)
}

/// Strictly validates remote `FilePathAttachment` references supplied on `SendMessage` / `CreateThread`:
/// - Rejects directories (`is_dir == true`), NUL/control characters, `..` traversal components,
///   symlinks/reparse points, staging/receipt files, and ANY path whose canonical parent is not strictly
///   `<attachments_dir>/remote-uploads/`.
/// - Verifies the committed upload receipt under `remote-uploads/.receipts/<file_name>.json`
///   (optional workspace match, exact on-disk `byte_len`, and real streaming SHA-256 match, `WO-211A`).
pub fn validate_remote_send_file_attachments_for_workspace(
    attachments_dir: &Path,
    expected_shared_workspace_id: Option<&str>,
    files: &[FilePathAttachment],
) -> Result<Vec<FilePathAttachment>, RemoteUploadError> {
    if files.is_empty() {
        return Ok(Vec::new());
    }
    if files.len() > MAX_REMOTE_FILE_ATTACHMENTS_PER_MESSAGE {
        return Err(RemoteUploadError::new(
            400,
            "invalid_payload",
            format!("too many file attachments (max {MAX_REMOTE_FILE_ATTACHMENTS_PER_MESSAGE})"),
        ));
    }

    let uploads_dir = attachments_dir.join(REMOTE_UPLOADS_SUBDIR);
    let canonical_uploads_dir = fs::canonicalize(&uploads_dir).map_err(|_| {
        RemoteUploadError::new(
            403,
            "path_traversal_forbidden",
            "referenced file attachment is outside host remote-uploads directory",
        )
    })?;

    let mut validated = Vec::with_capacity(files.len());
    for file_att in files {
        if file_att.is_dir {
            return Err(RemoteUploadError::new(
                403,
                "path_traversal_forbidden",
                "directory attachments are forbidden over remote peer RPC",
            ));
        }
        let raw = file_att.path.trim();
        if raw.is_empty() || raw.bytes().any(|b| b == 0 || b < 0x20 || b == 0x7F) {
            return Err(RemoteUploadError::new(
                403,
                "path_traversal_forbidden",
                "file attachment path contains invalid or control characters",
            ));
        }
        let candidate = Path::new(raw);
        if candidate
            .components()
            .any(|c| matches!(c, Component::ParentDir))
        {
            return Err(RemoteUploadError::new(
                403,
                "path_traversal_forbidden",
                "file attachment path contains forbidden parent traversal",
            ));
        }
        if !candidate.is_absolute() {
            return Err(RemoteUploadError::new(
                403,
                "path_traversal_forbidden",
                "file attachment path must refer to an uploaded host file inside remote-uploads",
            ));
        }

        let meta = fs::symlink_metadata(candidate).map_err(|_| {
            RemoteUploadError::new(
                403,
                "path_traversal_forbidden",
                "referenced file attachment is missing or outside remote-uploads",
            )
        })?;
        if is_symlink_or_reparse(&meta) || !meta.is_file() {
            return Err(RemoteUploadError::new(
                403,
                "path_traversal_forbidden",
                "referenced file attachment must be a regular file inside remote-uploads",
            ));
        }

        let canonical_candidate = fs::canonicalize(candidate).map_err(|_| {
            RemoteUploadError::new(
                403,
                "path_traversal_forbidden",
                "referenced file attachment failed canonical jail verification",
            )
        })?;
        if canonical_candidate.parent() != Some(canonical_uploads_dir.as_path()) {
            return Err(RemoteUploadError::new(
                403,
                "path_traversal_forbidden",
                "referenced file attachment escapes host remote-uploads directory",
            ));
        }

        let Some(file_name) = canonical_candidate.file_name() else {
            return Err(RemoteUploadError::new(
                403,
                "path_traversal_forbidden",
                "referenced file attachment has no valid file name",
            ));
        };
        let Some(file_name_str) = file_name.to_str() else {
            return Err(RemoteUploadError::new(
                403,
                "path_traversal_forbidden",
                "referenced file attachment name is not valid UTF-8",
            ));
        };

        // P1-03 (WO-211A): Require a committed upload receipt and verify workspace scope, exact
        // byte length, and real on-disk SHA-256 against the committed upload digest.
        let receipt_path = uploads_dir
            .join(REMOTE_UPLOAD_RECEIPTS_SUBDIR)
            .join(format!("{file_name_str}.json"));
        let receipt_raw = fs::read(&receipt_path).map_err(|_| {
            RemoteUploadError::new(
                403,
                "upload_receipt_missing",
                "referenced file attachment lacks a valid committed upload receipt",
            )
        })?;
        let receipt: RemoteFileUploadReceipt = serde_json::from_slice(&receipt_raw).map_err(|_| {
            RemoteUploadError::new(
                422,
                "integrity_mismatch",
                "referenced file attachment upload receipt is malformed",
            )
        })?;
        if let Some(expected_sw) = expected_shared_workspace_id
            .map(str::trim)
            .filter(|s| !s.is_empty())
            && receipt.shared_workspace_id != expected_sw
        {
            return Err(RemoteUploadError::new(
                403,
                "workspace_scope_mismatch",
                "referenced file attachment was uploaded for a different shared workspace",
            ));
        }
        if meta.len() != receipt.byte_len || meta.len() > MAX_REMOTE_UPLOAD_FILE_BYTES {
            return Err(RemoteUploadError::new(
                422,
                "integrity_mismatch",
                "referenced file attachment byte_len does not match committed upload receipt",
            ));
        }
        let expected_sha = normalize_sha256_hex(&receipt.sha256).map_err(|_| {
            RemoteUploadError::new(
                422,
                "integrity_mismatch",
                "committed upload receipt contains invalid sha256 digest",
            )
        })?;
        let (actual_sha, actual_len) = sha256_file_streaming(&canonical_candidate)?;
        if actual_len != receipt.byte_len {
            return Err(RemoteUploadError::new(
                422,
                "integrity_mismatch",
                "referenced file attachment size changed during integrity verification",
            ));
        }
        if !constant_time_eq_ascii(&actual_sha, &expected_sha) {
            return Err(RemoteUploadError::new(
                422,
                "sha256_mismatch",
                "referenced file attachment SHA-256 does not match committed upload digest",
            ));
        }

        let host_clean_path = uploads_dir.join(file_name);
        validated.push(FilePathAttachment {
            path: host_clean_path.to_string_lossy().into_owned(),
            is_dir: false,
        });
    }

    Ok(validated)
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;

    use base64::Engine as _;
    use base64::engine::general_purpose::STANDARD;
    use image::{ImageFormat as RasterFormat, Rgba, RgbaImage};

    use super::*;
    use crate::model::{load_thumbnail_png_bytes, sha256_hex};

    fn make_temp_attachments_dir(tag: &str) -> PathBuf {
        let seq = REMOTE_UPLOAD_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "p4d-wo195-upload-{tag}-{}-{seq}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("create attachments dir");
        dir
    }

    fn make_test_png(width: u32, height: u32, fill: [u8; 4]) -> Vec<u8> {
        let img = RgbaImage::from_fn(width, height, |x, y| {
            Rgba([
                fill[0].wrapping_add((x % 251) as u8),
                fill[1].wrapping_add((y % 251) as u8),
                fill[2].wrapping_add(((x ^ y) % 251) as u8),
                fill[3],
            ])
        });
        let mut buf = Vec::new();
        image::DynamicImage::ImageRgba8(img)
            .write_to(&mut Cursor::new(&mut buf), RasterFormat::Png)
            .expect("encode png");
        buf
    }

    #[test]
    fn wo195_sanitize_filename_strips_traversal_separators_control_and_reserved_names() {
        assert_eq!(sanitize_remote_upload_filename("photo.png"), "photo.png");
        assert_eq!(sanitize_remote_upload_filename("../../etc/passwd"), "passwd");
        assert_eq!(
            sanitize_remote_upload_filename(r"C:\Users\alice\Documents\report (1).pdf"),
            "report (1).pdf"
        );
        assert_eq!(sanitize_remote_upload_filename(".."), "upload.bin");
        assert_eq!(sanitize_remote_upload_filename("foo/.."), "upload.bin");
        assert_eq!(sanitize_remote_upload_filename("///\\\\"), "upload.bin");
        assert_eq!(sanitize_remote_upload_filename("   ...  "), "upload.bin");
        assert_eq!(
            sanitize_remote_upload_filename("bad\0\r\nname:*.txt"),
            "badname.txt"
        );
        assert_eq!(
            sanitize_remote_upload_filename("a..b..c.log"),
            "a_b_c.log"
        );
        assert_eq!(sanitize_remote_upload_filename("CON.txt"), "file-CON.txt");
        assert_eq!(sanitize_remote_upload_filename("nul"), "file-nul");
        assert_eq!(
            sanitize_remote_upload_filename("中文测试报告.docx"),
            "中文测试报告.docx"
        );
    }

    #[test]
    fn wo195_chunked_image_upload_ingests_dedups_and_rejects_sha_mismatch_and_size_cap() {
        let dir = make_temp_attachments_dir("img");
        let mut store = RemoteUploadStore::new();

        // Reject > 8 MiB image immediately at begin.
        let cap_err = store
            .begin(
                &dir,
                "wb-peer-1",
                "sws-1",
                RemoteUploadPurpose::Image,
                "huge.png",
                Some("image/png".into()),
                MAX_REMOTE_UPLOAD_IMAGE_BYTES + 1,
                1_750_000_000_000,
            )
            .expect_err("image over 8 MiB must fail");
        assert_eq!(cap_err.status_code, 413);
        assert_eq!(cap_err.code, "file_too_large");

        // Multi-chunk PNG (> 192 KiB to verify real chunk assembly).
        let png = make_test_png(600, 600, [40, 120, 200, 255]);
        assert!(
            png.len() > MAX_REMOTE_UPLOAD_CHUNK_BYTES,
            "test png should span multiple 192 KiB chunks (len={})",
            png.len()
        );
        let expected_sha = sha256_hex(&png);

        let (upload_id, safe_name) = store
            .begin(
                &dir,
                "wb-peer-1",
                "sws-1",
                RemoteUploadPurpose::Image,
                "../../evil/shot.png",
                Some("image/png".into()),
                png.len() as u64,
                1_750_000_000_010,
            )
            .expect("begin image upload");
        assert_eq!(safe_name, "shot.png");

        let mut offset = 0usize;
        while offset < png.len() {
            let end = (offset + MAX_REMOTE_UPLOAD_CHUNK_BYTES).min(png.len());
            let b64 = STANDARD.encode(&png[offset..end]);
            let (rx, total) = store
                .append_chunk(
                    "wb-peer-1",
                    "sws-1",
                    &upload_id,
                    offset as u64,
                    &b64,
                    1_750_000_000_020,
                )
                .expect("append image chunk");
            assert_eq!(rx, end as u64);
            assert_eq!(total, png.len() as u64);
            offset = end;
        }

        // Commit succeeds -> ingested into host attachments_dir with thumbnail.
        let committed = store
            .commit(
                &dir,
                "wb-peer-1",
                "sws-1",
                &upload_id,
                &expected_sha,
                1_750_000_000_030,
            )
            .expect("commit image upload");
        assert_eq!(committed.purpose, RemoteUploadPurpose::Image);
        assert_eq!(committed.sha256, expected_sha);
        assert!(committed.file_attachment.is_none());
        let img_att = committed.image_attachment.expect("image attachment");
        assert_eq!(img_att.sha256, expected_sha);
        assert_eq!(img_att.width, 600);
        assert_eq!(img_att.height, 600);
        assert_eq!(img_att.file_name.as_deref(), Some("shot.png"));
        assert!(dir.join(&img_att.rel_path).is_file());
        let thumb = load_thumbnail_png_bytes(&dir, &img_att).expect("thumbnail created");
        assert!(!thumb.is_empty());

        // Second upload with wrong SHA-256 must fail with 422 sha256_mismatch and delete staging file.
        let (bad_id, _) = store
            .begin(
                &dir,
                "wb-peer-1",
                "sws-1",
                RemoteUploadPurpose::Image,
                "bad.png",
                Some("image/png".into()),
                png.len() as u64,
                1_750_000_000_040,
            )
            .expect("begin bad sha upload");
        let mut offset2 = 0usize;
        while offset2 < png.len() {
            let end = (offset2 + MAX_REMOTE_UPLOAD_CHUNK_BYTES).min(png.len());
            store
                .append_chunk(
                    "wb-peer-1",
                    "sws-1",
                    &bad_id,
                    offset2 as u64,
                    &STANDARD.encode(&png[offset2..end]),
                    1_750_000_000_050,
                )
                .unwrap();
            offset2 = end;
        }
        let wrong_sha = "0".repeat(64);
        let sha_err = store
            .commit(
                &dir,
                "wb-peer-1",
                "sws-1",
                &bad_id,
                &wrong_sha,
                1_750_000_000_060,
            )
            .expect_err("sha mismatch must fail");
        assert_eq!(sha_err.status_code, 422);
        assert_eq!(sha_err.code, "sha256_mismatch");
        assert!(
            !dir.join(REMOTE_UPLOADS_SUBDIR)
                .join(REMOTE_UPLOAD_STAGING_SUBDIR)
                .join(format!("{bad_id}.part"))
                .exists(),
            "failed commit must delete staging file"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn wo195_chunked_file_upload_commits_to_remote_uploads_and_enforces_16mib_cap() {
        let dir = make_temp_attachments_dir("file");
        let mut store = RemoteUploadStore::new();

        // Reject > 16 MiB file at begin.
        let cap_err = store
            .begin(
                &dir,
                "wb-peer-1",
                "sws-1",
                RemoteUploadPurpose::File,
                "too-big.bin",
                Some("application/octet-stream".into()),
                MAX_REMOTE_UPLOAD_FILE_BYTES + 1,
                1_750_000_001_000,
            )
            .expect_err("file over 16 MiB must fail");
        assert_eq!(cap_err.status_code, 413);
        assert_eq!(cap_err.code, "file_too_large");

        // Multi-chunk 450 KiB binary payload across 3 chunks.
        let payload: Vec<u8> = (0..(450 * 1024)).map(|i| ((i * 31 + 7) % 256) as u8).collect();
        let expected_sha = sha256_hex(&payload);
        let (upload_id, safe_name) = store
            .begin(
                &dir,
                "wb-peer-1",
                "sws-1",
                RemoteUploadPurpose::File,
                r"..\..\nested\spec..v2.pdf",
                Some("application/pdf".into()),
                payload.len() as u64,
                1_750_000_001_010,
            )
            .expect("begin file upload");
        assert_eq!(safe_name, "spec_v2.pdf");

        let mut offset = 0usize;
        while offset < payload.len() {
            let end = (offset + MAX_REMOTE_UPLOAD_CHUNK_BYTES).min(payload.len());
            store
                .append_chunk(
                    "wb-peer-1",
                    "sws-1",
                    &upload_id,
                    offset as u64,
                    &STANDARD.encode(&payload[offset..end]),
                    1_750_000_001_020,
                )
                .expect("append file chunk");
            offset = end;
        }

        let committed = store
            .commit(
                &dir,
                "wb-peer-1",
                "sws-1",
                &upload_id,
                &expected_sha,
                1_750_000_001_030,
            )
            .expect("commit file upload");
        assert_eq!(committed.purpose, RemoteUploadPurpose::File);
        assert!(committed.image_attachment.is_none());
        let file_att = committed.file_attachment.expect("file attachment");
        assert!(!file_att.is_dir);
        let saved_path = PathBuf::from(&file_att.path);
        assert!(saved_path.is_file());
        assert_eq!(
            saved_path.parent(),
            Some(dir.join(REMOTE_UPLOADS_SUBDIR).as_path())
        );
        assert_eq!(
            saved_path.file_name().and_then(|n| n.to_str()),
            Some(format!("{upload_id}-spec_v2.pdf").as_str())
        );
        assert_eq!(fs::read(&saved_path).unwrap(), payload);

        // Validated by SendMessage path jail cleanly.
        let jailed =
            validate_remote_send_file_attachments(&dir, std::slice::from_ref(&file_att))
                .expect("legitimate uploaded file must pass jail");
        assert_eq!(jailed.len(), 1);
        assert_eq!(PathBuf::from(&jailed[0].path), saved_path);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn wo195_send_message_path_jail_rejects_forged_file_and_image_paths() {
        let dir = make_temp_attachments_dir("jail");
        let uploads_dir = dir.join(REMOTE_UPLOADS_SUBDIR);
        let staging_dir = uploads_dir.join(REMOTE_UPLOAD_STAGING_SUBDIR);
        fs::create_dir_all(&staging_dir).unwrap();

        let outside_file = dir.join("outside-secret.txt");
        fs::write(&outside_file, b"secret").unwrap();
        let staged_part = staging_dir.join("upl-1.part");
        fs::write(&staged_part, b"staging").unwrap();

        let forged_cases = [
            FilePathAttachment {
                path: r"C:\Windows\System32\drivers\etc\hosts".into(),
                is_dir: false,
            },
            FilePathAttachment {
                path: "../../etc/passwd".into(),
                is_dir: false,
            },
            FilePathAttachment {
                path: outside_file.to_string_lossy().into_owned(),
                is_dir: false,
            },
            FilePathAttachment {
                path: staged_part.to_string_lossy().into_owned(),
                is_dir: false,
            },
            FilePathAttachment {
                path: uploads_dir
                    .join("..")
                    .join("outside-secret.txt")
                    .to_string_lossy()
                    .into_owned(),
                is_dir: false,
            },
            FilePathAttachment {
                path: uploads_dir.to_string_lossy().into_owned(),
                is_dir: true,
            },
        ];

        for forged in forged_cases {
            let err = validate_remote_send_file_attachments(&dir, &[forged.clone()])
                .expect_err(&format!("forged file attachment must be rejected: {forged:?}"));
            assert_eq!(err.status_code, 403);
            assert_eq!(err.code, "path_traversal_forbidden");
        }

        // Forged ImageAttachment rel_path pointing outside attachments_dir or into subdirs.
        let forged_img = ImageAttachment {
            id: "img-forged".into(),
            rel_path: "../outside-secret.txt".into(),
            mime_type: "image/png".into(),
            byte_len: 6,
            width: 10,
            height: 10,
            sha256: "a".repeat(64),
            file_name: Some("evil.png".into()),
        };
        let img_err = validate_remote_send_image_attachments(&dir, &[forged_img])
            .expect_err("forged image traversal must be rejected");
        assert_eq!(img_err.status_code, 403);
        assert_eq!(img_err.code, "path_traversal_forbidden");

        // P1-R3-02: Valid ingested image with non-canonical leading/trailing whitespace in
        // `rel_path` MUST be rejected instead of passing via `.trim()` and persisting un-trimmed.
        let valid_png = make_test_png(16, 16, [40, 120, 200, 255]);
        let ingested = ingest_image_bytes(
            &dir,
            &valid_png,
            Some("image/png"),
            Some("clean.png"),
            1_750_000_001_500,
        )
        .expect("ingest clean png");
        assert!(
            validate_remote_send_image_attachments(&dir, std::slice::from_ref(&ingested)).is_ok()
        );
        for non_canonical in [
            format!(" {}", ingested.rel_path),
            format!("{} ", ingested.rel_path),
            format!("\t{}\n", ingested.rel_path),
        ] {
            let mut padded = ingested.clone();
            padded.rel_path = non_canonical;
            let ws_err = validate_remote_send_image_attachments(&dir, &[padded])
                .expect_err("non-canonical whitespace rel_path must be rejected");
            assert_eq!(ws_err.status_code, 403);
            assert_eq!(ws_err.code, "path_traversal_forbidden");
        }

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn wo211a_p2_r2_02_file_upload_receipt_failure_cleans_up_committed_file() {
        let dir = make_temp_attachments_dir("p2-r2-02-receipt-fail");
        let uploads_dir = dir.join(REMOTE_UPLOADS_SUBDIR);
        let staging_dir = uploads_dir.join(REMOTE_UPLOAD_STAGING_SUBDIR);
        let mut store = RemoteUploadStore::new();

        // Case A: `.receipts` blocked by a regular file so `create_dir_all(&receipts_dir)` fails
        // AFTER `fs::rename` already moved the file into `remote-uploads/`.
        let payload_a = b"receipt-dir-fail-payload".to_vec();
        let sha_a = sha256_hex(&payload_a);
        let (upload_id_a, safe_name_a) = store
            .begin(
                &dir,
                "wb-peer-1",
                "sws-1",
                RemoteUploadPurpose::File,
                "report-a.txt",
                Some("text/plain".into()),
                payload_a.len() as u64,
                1_750_000_002_000,
            )
            .expect("begin upload a");
        store
            .append_chunk(
                "wb-peer-1",
                "sws-1",
                &upload_id_a,
                0,
                &STANDARD.encode(&payload_a),
                1_750_000_002_010,
            )
            .expect("append chunk a");
        let receipts_blocker = uploads_dir.join(REMOTE_UPLOAD_RECEIPTS_SUBDIR);
        fs::write(&receipts_blocker, b"not-a-directory").unwrap();

        let err_a = store
            .commit(
                &dir,
                "wb-peer-1",
                "sws-1",
                &upload_id_a,
                &sha_a,
                1_750_000_002_020,
            )
            .expect_err("commit must fail when receipts dir cannot be created");
        assert_eq!(err_a.status_code, 500);
        assert_eq!(err_a.code, "fs_io_error");
        let final_a = uploads_dir.join(format!("{upload_id_a}-{safe_name_a}"));
        let staged_a = staging_dir.join(format!("{upload_id_a}.part"));
        assert!(
            !final_a.exists(),
            "committed file must be cleaned up when `.receipts` dir creation fails"
        );
        assert!(!staged_a.exists(), "staging file must not linger");

        // Case B: `.receipts/<final_name>.json` blocked by a directory so `fs::write(&receipt_path)`
        // fails AFTER `fs::rename` already moved the file into `remote-uploads/`.
        fs::remove_file(&receipts_blocker).unwrap();
        let payload_b = b"receipt-write-fail-payload".to_vec();
        let sha_b = sha256_hex(&payload_b);
        let (upload_id_b, safe_name_b) = store
            .begin(
                &dir,
                "wb-peer-1",
                "sws-1",
                RemoteUploadPurpose::File,
                "report-b.txt",
                Some("text/plain".into()),
                payload_b.len() as u64,
                1_750_000_002_100,
            )
            .expect("begin upload b");
        store
            .append_chunk(
                "wb-peer-1",
                "sws-1",
                &upload_id_b,
                0,
                &STANDARD.encode(&payload_b),
                1_750_000_002_110,
            )
            .expect("append chunk b");
        let receipt_path_blocker = uploads_dir
            .join(REMOTE_UPLOAD_RECEIPTS_SUBDIR)
            .join(format!("{upload_id_b}-{safe_name_b}.json"));
        fs::create_dir_all(&receipt_path_blocker).unwrap();

        let err_b = store
            .commit(
                &dir,
                "wb-peer-1",
                "sws-1",
                &upload_id_b,
                &sha_b,
                1_750_000_002_120,
            )
            .expect_err("commit must fail when receipt file write fails");
        assert_eq!(err_b.status_code, 500);
        assert_eq!(err_b.code, "fs_io_error");
        let final_b = uploads_dir.join(format!("{upload_id_b}-{safe_name_b}"));
        let staged_b = staging_dir.join(format!("{upload_id_b}.part"));
        assert!(
            !final_b.exists(),
            "committed file must be cleaned up when receipt write fails"
        );
        assert!(!staged_b.exists(), "staging file must not linger");

        let _ = fs::remove_dir_all(&dir);
    }
}

