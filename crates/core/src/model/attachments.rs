//! Local image attachment domain model, bounded validation, on-disk storage,
//! and bounded thumbnail generation (`V3-14`).
//!
//! Design invariants:
//! - Original image binaries are NEVER stored in SQLite `payload_blobs` TEXT table;
//!   they live under the local `attachments/` directory alongside the SQLite database.
//! - Hard byte/dimension/pixel/count caps prevent 4K/oversized screenshots from blowing
//!   past the desktop 100 MiB working-set budget.
//! - Thumbnails are bounded to [`THUMBNAIL_MAX_EDGE`] pixels so UI rendering never decodes
//!   full-resolution 4K bitmaps into GPUI textures.

use std::io::Cursor;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use image::imageops::FilterType;
use image::{ImageFormat as RasterFormat, ImageReader};
use ring::digest::{Context as Sha256Context, SHA256, digest};
use serde::{Deserialize, Serialize};

/// Single image file size cap (`8 MiB`).
pub const MAX_IMAGE_ATTACHMENT_BYTES: usize = 8 * 1024 * 1024;
/// Single image max width or height (`16384 px`, supporting tall/wide screenshots while
/// [`MAX_IMAGE_ATTACHMENT_PIXELS`] caps total decoded area at 16 MP).
pub const MAX_IMAGE_ATTACHMENT_DIMENSION: u32 = 16384;
/// Single image max total pixel count (`4096 * 4096 = 16 MP`).
pub const MAX_IMAGE_ATTACHMENT_PIXELS: u64 = 16_777_216;
/// Maximum number of image attachments on a single message or draft.
pub const MAX_IMAGES_PER_MESSAGE: usize = 4;
/// Maximum aggregate byte size of all image attachments on one message or draft (`16 MiB`).
pub const MAX_TOTAL_IMAGE_ATTACHMENT_BYTES: usize = 16 * 1024 * 1024;
/// Maximum width/height (in pixels) of generated UI thumbnails.
pub const THUMBNAIL_MAX_EDGE: u32 = 240;
/// Strictly-jailed virtual path prefix used by Peer RPC `read_file_bytes` to read a thread's own
/// recorded [`ImageAttachment`] original or thumbnail bytes from host `attachments_dir` (`WO-208`).
pub const THREAD_ATTACHMENT_VIRTUAL_PREFIX: &str = ".p4d-thread-attachments";

static ATTACHMENT_ID_SEQ: AtomicU64 = AtomicU64::new(1);

/// Lightweight image attachment metadata stored in SQLite (`draft_attachments` / `message_attachments`)
/// and carried in `DraftPayload` / `TranscriptItem::UserMessage`.
///
/// Strictly metadata-only: raw image bytes live on disk under the local attachments root.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImageAttachment {
    pub id: String,
    /// Safe relative path under the local attachments directory (e.g. `img-<sha16>.png`).
    pub rel_path: String,
    /// Normalized MIME type (`image/png`, `image/jpeg`, `image/webp`, `image/gif`).
    pub mime_type: String,
    /// Persisted file size in bytes.
    pub byte_len: u64,
    pub width: u32,
    pub height: u32,
    /// Lowercase hex SHA-256 digest of the persisted image file bytes.
    pub sha256: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file_name: Option<String>,
}

/// Lightweight local file or directory path attachment dropped into the composer (`WO-012`).
///
/// Never reads file contents into memory: displays basename + icon as a composer chip and sends
/// the verbatim full path to the harness when submitted.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FilePathAttachment {
    /// Original full path as provided by the OS (preserved verbatim, never truncated or relativized).
    pub path: String,
    /// Whether the dropped path is a directory (used for folder vs. file icon rendering).
    #[serde(default)]
    pub is_dir: bool,
}

impl FilePathAttachment {
    /// Builds a [`FilePathAttachment`] from a local filesystem path without reading file contents.
    pub fn from_path(path: &Path) -> Option<Self> {
        let raw = path.to_string_lossy().into_owned();
        if raw.trim().is_empty() {
            return None;
        }
        Some(Self {
            path: raw,
            is_dir: path.is_dir(),
        })
    }

    /// Returns the basename for display inside composer attachment chips, falling back to the full
    /// path for filesystem roots such as `/` or `C:\`.
    pub fn display_name(&self) -> String {
        Path::new(&self.path)
            .file_name()
            .and_then(|n| n.to_str())
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| self.path.clone())
    }

    /// Transcript chips infer directory icons from extensions. Only an explicit trailing
    /// separator reliably marks a directory without I/O (e.g. LICENSE is a file).
    pub fn can_reveal(&self) -> bool {
        !self.path.is_empty() && !self.path.ends_with(['/', '\\'])
    }

    /// Returns `true` when two attachments refer to the same path for composer deduplication.
    pub fn matches_same_path(&self, other: &Self) -> bool {
        Self::matches_path_str(&self.path, &other.path)
    }

    /// Compares two path strings for composer deduplication.
    pub fn matches_path_str(a: &str, b: &str) -> bool {
        if cfg!(windows) {
            a.replace('/', "\\").eq_ignore_ascii_case(&b.replace('/', "\\"))
        } else {
            a == b
        }
    }
}

/// Composes final prompt text with any attached [`FilePathAttachment`] full paths (`WO-012`).
///
/// Preserves every path verbatim (spaces, Unicode, absolute prefix) one per line, never reading
/// file contents and never truncating or relativizing paths.
pub fn compose_prompt_with_file_paths(text: &str, files: &[FilePathAttachment]) -> String {
    if files.is_empty() {
        return text.to_string();
    }
    let paths_block = files
        .iter()
        .map(|f| f.path.as_str())
        .collect::<Vec<_>>()
        .join("\n");
    if text.trim().is_empty() {
        paths_block
    } else {
        format!("{}\n\n{paths_block}", text.trim_end())
    }
}

fn infer_is_dir_from_path_str(path: &str) -> bool {
    let trimmed = path.trim_end_matches(['/', '\\']);
    if trimmed.is_empty()
        || (trimmed.len() == 2
            && trimmed.as_bytes()[0].is_ascii_alphabetic()
            && trimmed.as_bytes()[1] == b':')
    {
        return true;
    }
    let base = trimmed.rsplit(['/', '\\']).next().unwrap_or(trimmed);
    Path::new(base).extension().is_none()
}

/// Inverse of [`compose_prompt_with_file_paths`] for transcript display only (`WO-027`).
///
/// Splits the trailing paragraph (after the last `\n\n`, or the entire content when no `\n\n`
/// exists) into [`FilePathAttachment`] chips only when every line in that trailing block is an
/// absolute Unix or Windows path. Infers `is_dir` purely from the path extension without disk I/O.
pub fn split_trailing_file_paths(content: &str) -> (&str, Vec<FilePathAttachment>) {
    let (body, tail) = match content.rfind("\n\n") {
        Some(ix) => (&content[..ix], &content[ix + 2..]),
        None => ("", content),
    };
    let is_abs = |l: &str| {
        l == "/"
            || (l.starts_with('/') && !l.starts_with("//"))
            || (l.starts_with("\\\\") && l.len() > 2)
            || (l.len() > 2
                && l.as_bytes()[0].is_ascii_alphabetic()
                && l.as_bytes()[1] == b':'
                && matches!(l.as_bytes()[2], b'\\' | b'/'))
    };
    if tail.is_empty() || !tail.lines().all(is_abs) {
        return (content, Vec::new());
    }
    let files = tail
        .lines()
        .map(|p| FilePathAttachment {
            path: p.to_string(),
            is_dir: infer_is_dir_from_path_str(p),
        })
        .collect();
    (body, files)
}

impl ImageAttachment {
    /// Human-readable display name for composer chips and message badges.
    pub fn display_name(&self) -> String {
        if let Some(name) = self
            .file_name
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            return name.to_string();
        }
        Path::new(&self.rel_path)
            .file_name()
            .and_then(|n| n.to_str())
            .map(str::to_string)
            .unwrap_or_else(|| format!("截图 {}", &self.sha256[..self.sha256.len().min(8)]))
    }

    /// Compact human-readable byte size (`12.4 KB`, `1.2 MB`).
    pub fn format_size(&self) -> String {
        format_byte_size(self.byte_len)
    }

    /// Relative path of the bounded PNG thumbnail inside the attachments root.
    pub fn thumbnail_rel_path(&self) -> String {
        let prefix = &self.sha256[..self.sha256.len().min(24)];
        format!("thumbs/{prefix}.png")
    }
}

/// Formats a byte count cleanly for UI labels and error messages.
pub fn format_byte_size(bytes: u64) -> String {
    const KIB: u64 = 1024;
    const MIB: u64 = 1024 * 1024;
    if bytes >= MIB {
        format!("{:.1} MiB", (bytes as f64) / (MIB as f64))
    } else if bytes >= KIB {
        format!("{:.1} KiB", (bytes as f64) / (KIB as f64))
    } else {
        format!("{bytes} B")
    }
}

/// Computes the canonical sibling `attachments/` directory for a SQLite database file path.
pub fn attachments_dir_for_db_path(db_path: &Path) -> PathBuf {
    match db_path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent.join("attachments"),
        _ => PathBuf::from("attachments"),
    }
}

/// Computes lowercase hex SHA-256 for arbitrary bytes using `ring`.
pub fn sha256_hex(bytes: &[u8]) -> String {
    let d = digest(&SHA256, bytes);
    let mut hex = String::with_capacity(d.as_ref().len() * 2);
    for b in d.as_ref() {
        use std::fmt::Write as _;
        let _ = write!(&mut hex, "{b:02x}");
    }
    hex
}

/// Computes lowercase hex SHA-256 and exact byte length for a file on disk using streaming I/O
/// (fixed 64 KiB buffer, avoiding full-file heap reads).
pub fn sha256_file_streaming(path: &Path) -> std::io::Result<(String, u64)> {
    use std::io::Read as _;
    let mut file = std::fs::File::open(path)?;
    let mut ctx = Sha256Context::new(&SHA256);
    let mut buf = [0u8; 64 * 1024];
    let mut total = 0u64;
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        ctx.update(&buf[..n]);
        total = total.saturating_add(n as u64);
    }
    let digest_val = ctx.finish();
    let mut hex = String::with_capacity(digest_val.as_ref().len() * 2);
    for b in digest_val.as_ref() {
        use std::fmt::Write as _;
        let _ = write!(&mut hex, "{b:02x}");
    }
    Ok((hex, total))
}

/// Computes lowercase hex SHA-256 for a file on disk.
pub fn sha256_hex_file(path: &Path) -> Result<String, String> {
    sha256_file_streaming(path)
        .map(|(hex, _)| hex)
        .map_err(|err| format!("读取本地图片附件失败（{}）：{err}", path.display()))
}

/// Rejects empty, absolute, drive-prefixed, or parent-traversing relative paths.
pub fn validate_relative_attachment_path(rel_path: &str) -> Result<(), String> {
    let trimmed = rel_path.trim();
    if trimmed.is_empty() {
        return Err("图片附件相对路径不能为空".to_string());
    }
    if trimmed.contains('\0') {
        return Err("图片附件相对路径包含非法空字符".to_string());
    }
    let path = Path::new(trimmed);
    if path.is_absolute() {
        return Err(format!("图片附件必须使用相对路径：{trimmed}"));
    }
    let mut has_normal = false;
    for comp in path.components() {
        match comp {
            Component::Normal(_) => has_normal = true,
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err(format!("图片附件路径存在非法越界片段：{trimmed}"));
            }
        }
    }
    if !has_normal {
        return Err(format!("图片附件路径无效：{trimmed}"));
    }
    Ok(())
}

/// Safely resolves a validated relative path under `attachments_root`.
pub fn resolve_attachment_path(attachments_root: &Path, rel_path: &str) -> Result<PathBuf, String> {
    validate_relative_attachment_path(rel_path)?;
    Ok(attachments_root.join(rel_path))
}

/// Returns `true` when `relative_path` targets the virtual thread-attachment namespace
/// (`.p4d-thread-attachments/...`), even if malformed or containing traversal segments, so callers
/// never fall back to workspace file serving (`WO-208`).
pub fn is_thread_attachment_virtual_request(relative_path: &str) -> bool {
    let trimmed = relative_path.trim();
    if trimmed.is_empty() {
        return false;
    }
    let normalized = trimmed.replace('\\', "/");
    let first = normalized
        .split('/')
        .find(|seg| !seg.is_empty() && *seg != ".")
        .unwrap_or("");
    first == THREAD_ATTACHMENT_VIRTUAL_PREFIX
}

/// Builds a canonical virtual `read_file_bytes` relative path for one thread's image attachment or
/// thumbnail (`WO-208`): `.p4d-thread-attachments/<thread_id>/<rel_path>`.
pub fn build_thread_attachment_virtual_path(
    thread_id: &str,
    rel_path: &str,
) -> Result<String, String> {
    let tid = thread_id.trim();
    if tid.is_empty()
        || tid == "."
        || tid == ".."
        || tid.contains('/')
        || tid.contains('\\')
        || tid.contains(':')
        || tid.contains('\0')
        || tid.bytes().any(|b| b < 0x20 || b == 0x7f)
    {
        return Err("非法的会话 ID".to_string());
    }
    validate_relative_attachment_path(rel_path)?;
    let clean_rel = rel_path.trim().replace('\\', "/");
    Ok(format!("{THREAD_ATTACHMENT_VIRTUAL_PREFIX}/{tid}/{clean_rel}"))
}

/// Parses a strictly-canonicalized virtual thread-attachment path
/// `.p4d-thread-attachments/<thread_id>/<rel_path>` into `(thread_id, rel_path)` (`WO-208`).
///
/// Rejects traversal (`..`), empty segments, colons, backslashes, NUL/control bytes, and
/// single-segment paths.
pub fn parse_thread_attachment_virtual_path(relative_path: &str) -> Option<(&str, &str)> {
    if relative_path.contains('\\')
        || relative_path.contains(':')
        || relative_path.contains('\0')
        || relative_path.bytes().any(|b| b < 0x20 || b == 0x7f)
    {
        return None;
    }
    let rest = relative_path.strip_prefix(THREAD_ATTACHMENT_VIRTUAL_PREFIX)?;
    let rest = rest.strip_prefix('/')?;
    let (thread_id, inner_rel) = rest.split_once('/')?;
    if thread_id.is_empty() || thread_id == "." || thread_id == ".." || inner_rel.is_empty() {
        return None;
    }
    if inner_rel
        .split('/')
        .any(|seg| seg.is_empty() || seg == "." || seg == "..")
    {
        return None;
    }
    validate_relative_attachment_path(inner_rel).ok()?;
    Some((thread_id, inner_rel))
}

/// Normalizes supported image MIME types (`image/png`, `image/jpeg`, `image/webp`, `image/gif`).
pub fn normalize_supported_mime_type(mime: &str) -> Option<&'static str> {
    match mime.trim().to_ascii_lowercase().as_str() {
        "image/png" => Some("image/png"),
        "image/jpeg" | "image/jpg" => Some("image/jpeg"),
        "image/webp" => Some("image/webp"),
        "image/gif" => Some("image/gif"),
        _ => None,
    }
}

/// Maps a file extension (case-insensitive) to a supported raster format hint.
pub fn is_supported_image_file_extension(path: &Path) -> bool {
    let Some(ext) = path.extension().and_then(|e| e.to_str()) else {
        return false;
    };
    matches!(
        ext.to_ascii_lowercase().as_str(),
        "png" | "jpg" | "jpeg" | "webp" | "bmp" | "gif"
    )
}

fn format_from_hint(hint: Option<&str>) -> Option<RasterFormat> {
    match hint.map(|s| s.trim().to_ascii_lowercase()).as_deref() {
        Some("image/png") | Some("png") => Some(RasterFormat::Png),
        Some("image/jpeg") | Some("image/jpg") | Some("jpeg") | Some("jpg") => {
            Some(RasterFormat::Jpeg)
        }
        Some("image/webp") | Some("webp") => Some(RasterFormat::WebP),
        Some("image/bmp") | Some("image/x-ms-bmp") | Some("bmp") => Some(RasterFormat::Bmp),
        Some("image/gif") | Some("gif") => Some(RasterFormat::Gif),
        _ => None,
    }
}

fn format_to_mime_and_ext(fmt: RasterFormat) -> Option<(&'static str, &'static str)> {
    match fmt {
        RasterFormat::Png => Some(("image/png", "png")),
        RasterFormat::Jpeg => Some(("image/jpeg", "jpg")),
        RasterFormat::WebP => Some(("image/webp", "webp")),
        RasterFormat::Gif => Some(("image/gif", "gif")),
        _ => None,
    }
}

/// Validates image dimensions & pixel budget against hard caps.
pub fn validate_image_dimensions(width: u32, height: u32) -> Result<(), String> {
    if width == 0 || height == 0 {
        return Err("图片尺寸无效（宽或高为 0）".to_string());
    }
    if width > MAX_IMAGE_ATTACHMENT_DIMENSION || height > MAX_IMAGE_ATTACHMENT_DIMENSION {
        return Err(format!(
            "图片分辨率超限（{width}×{height}，单边上限 {MAX_IMAGE_ATTACHMENT_DIMENSION}px）"
        ));
    }
    let pixels = u64::from(width) * u64::from(height);
    if pixels > MAX_IMAGE_ATTACHMENT_PIXELS {
        return Err(format!(
            "图片像素总量超限（{width}×{height}，上限 {MAX_IMAGE_ATTACHMENT_PIXELS} 像素）"
        ));
    }
    Ok(())
}

/// Validates raw clipboard/file image bytes, normalizes BMP (Windows `CF_DIB`) to PNG,
/// writes the original file into `attachments_root`, generates a bounded thumbnail under
/// `attachments_root/thumbs/`, and returns lightweight [`ImageAttachment`] metadata.
pub fn ingest_image_bytes(
    attachments_root: &Path,
    raw_bytes: &[u8],
    hinted_mime: Option<&str>,
    file_name: Option<&str>,
    now_ms: i64,
) -> Result<ImageAttachment, String> {
    if raw_bytes.is_empty() {
        return Err("剪贴板或图片文件内容为空".to_string());
    }

    // Raw uncompressed BMP from Windows `CF_DIB` can exceed 8 MiB before PNG compression
    // (e.g. a 3840x2160 32-bit DIB is ~33 MiB raw but compresses to ~1-3 MiB PNG).
    // Allow up to 64 MiB raw BMP input prior to header check + PNG re-encode, while
    // strictly enforcing `MAX_IMAGE_ATTACHMENT_BYTES` on compressed formats and final output.
    const MAX_RAW_BMP_INPUT_BYTES: usize = 64 * 1024 * 1024;
    let hinted_format = format_from_hint(hinted_mime);
    let detected_format = ImageReader::new(Cursor::new(raw_bytes))
        .with_guessed_format()
        .map_err(|err| format!("识别图片格式失败：{err}"))?
        .format()
        .or(hinted_format)
        .ok_or_else(|| "不支持的图片格式（仅支持 PNG / JPEG / WebP / GIF / BMP 截图）".to_string())?;

    let is_bmp = detected_format == RasterFormat::Bmp;
    let raw_cap = if is_bmp {
        MAX_RAW_BMP_INPUT_BYTES
    } else {
        MAX_IMAGE_ATTACHMENT_BYTES
    };
    if raw_bytes.len() > raw_cap {
        return Err(format!(
            "单张图片体积超限（{}，上限 {}）",
            format_byte_size(raw_bytes.len() as u64),
            format_byte_size(MAX_IMAGE_ATTACHMENT_BYTES as u64)
        ));
    }

    // Read dimensions from header BEFORE allocating full RGBA decode buffer (prevents OOM bomb).
    let (width, height) = ImageReader::with_format(Cursor::new(raw_bytes), detected_format)
        .into_dimensions()
        .map_err(|err| format!("读取图片尺寸失败：{err}"))?;
    validate_image_dimensions(width, height)?;

    // Decode raster once for validation, BMP->PNG normalization, and bounded thumbnail generation.
    let decoded = ImageReader::with_format(Cursor::new(raw_bytes), detected_format)
        .decode()
        .map_err(|err| format!("解码图片失败：{err}"))?;

    let (persisted_bytes, mime_type, ext) = if let Some((mime, ext)) =
        format_to_mime_and_ext(detected_format)
    {
        (raw_bytes.to_vec(), mime, ext)
    } else {
        // BMP / Windows CF_DIB -> normalize to lossless PNG on disk.
        let mut png_buf = Vec::new();
        decoded
            .write_to(&mut Cursor::new(&mut png_buf), RasterFormat::Png)
            .map_err(|err| format!("转换剪贴板位图为 PNG 失败：{err}"))?;
        (png_buf, "image/png", "png")
    };

    if persisted_bytes.len() > MAX_IMAGE_ATTACHMENT_BYTES {
        return Err(format!(
            "单张图片体积超限（{}，上限 {}）",
            format_byte_size(persisted_bytes.len() as u64),
            format_byte_size(MAX_IMAGE_ATTACHMENT_BYTES as u64)
        ));
    }

    let sha256 = sha256_hex(&persisted_bytes);
    let sha_prefix = &sha256[..24.min(sha256.len())];
    let rel_path = format!("img-{sha_prefix}.{ext}");
    let target_path = resolve_attachment_path(attachments_root, &rel_path)?;

    std::fs::create_dir_all(attachments_root)
        .map_err(|err| format!("创建本地附件目录失败（{}）：{err}", attachments_root.display()))?;
    if !target_path.exists() {
        let tmp_name = format!(
            ".tmp-{}-{}.{}",
            std::process::id(),
            ATTACHMENT_ID_SEQ.fetch_add(1, Ordering::Relaxed),
            ext
        );
        let tmp_path = attachments_root.join(tmp_name);
        std::fs::write(&tmp_path, &persisted_bytes)
            .map_err(|err| format!("写入图片附件失败（{}）：{err}", target_path.display()))?;
        if let Err(err) = std::fs::rename(&tmp_path, &target_path) {
            // Concurrent duplicate write on Windows may fail rename; clean up temp if target exists.
            let _ = std::fs::remove_file(&tmp_path);
            if !target_path.exists() {
                return Err(format!("落盘图片附件失败（{}）：{err}", target_path.display()));
            }
        }
    }

    // Generate bounded thumbnail (<= THUMBNAIL_MAX_EDGE px) so UI never decodes 4K originals.
    let thumb_rel = format!("thumbs/{sha_prefix}.png");
    let thumb_path = resolve_attachment_path(attachments_root, &thumb_rel)?;
    if !thumb_path.exists() {
        if let Some(parent) = thumb_path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let thumb_bytes = encode_bounded_thumbnail_png(&decoded)?;
        let _ = std::fs::write(&thumb_path, thumb_bytes);
    }

    let id = format!(
        "img-{now_ms}-{:04}",
        ATTACHMENT_ID_SEQ.fetch_add(1, Ordering::Relaxed)
    );
    let cleaned_name = file_name
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .or_else(|| Some(format!("screenshot-{}.{}", &sha256[..8], ext)));

    Ok(ImageAttachment {
        id,
        rel_path,
        mime_type: mime_type.to_string(),
        byte_len: persisted_bytes.len() as u64,
        width,
        height,
        sha256,
        file_name: cleaned_name,
    })
}

/// Computes aspect-preserving thumbnail dimensions bounded by `max_edge`, guaranteeing both
/// output dimensions are at least `1px` even for extreme long-screenshot aspect ratios
/// (e.g. `1200×4335`, `100×16000`, or `10×16384`).
pub fn bounded_thumbnail_dimensions(width: u32, height: u32, max_edge: u32) -> Option<(u32, u32)> {
    if width == 0 || height == 0 || max_edge == 0 {
        return None;
    }
    if width <= max_edge && height <= max_edge {
        return Some((width, height));
    }
    let scale = f64::from(max_edge) / f64::from(width.max(height));
    let target_w = ((f64::from(width) * scale).round() as u32).clamp(1, max_edge);
    let target_h = ((f64::from(height) * scale).round() as u32).clamp(1, max_edge);
    Some((target_w, target_h))
}

/// Encodes a [`image::DynamicImage`] into a bounded-edge (`<= THUMBNAIL_MAX_EDGE`) PNG thumbnail.
pub fn encode_bounded_thumbnail_png(img: &image::DynamicImage) -> Result<Vec<u8>, String> {
    let (target_w, target_h) =
        bounded_thumbnail_dimensions(img.width(), img.height(), THUMBNAIL_MAX_EDGE)
            .ok_or_else(|| "图片尺寸无效（宽或高为 0）".to_string())?;
    let resized = if target_w != img.width() || target_h != img.height() {
        img.resize_exact(target_w, target_h, FilterType::Triangle)
    } else {
        img.clone()
    };
    let mut buf = Vec::new();
    resized
        .write_to(&mut Cursor::new(&mut buf), RasterFormat::Png)
        .map_err(|err| format!("生成图片缩略图失败：{err}"))?;
    Ok(buf)
}

/// Loads (or lazily generates) bounded PNG thumbnail bytes for UI display.
pub fn load_thumbnail_png_bytes(
    attachments_root: &Path,
    attachment: &ImageAttachment,
) -> Result<Vec<u8>, String> {
    let thumb_path = resolve_attachment_path(attachments_root, &attachment.thumbnail_rel_path())?;
    if thumb_path.is_file()
        && let Ok(bytes) = std::fs::read(&thumb_path)
        && !bytes.is_empty()
    {
        return Ok(bytes);
    }

    let orig_path = resolve_attachment_path(attachments_root, &attachment.rel_path)?;
    let raw = std::fs::read(&orig_path).map_err(|err| {
        format!(
            "本地图片附件文件缺失或不可读（{}）：{err}",
            attachment.rel_path
        )
    })?;
    if raw.len() > MAX_IMAGE_ATTACHMENT_BYTES {
        return Err(format!(
            "图片附件体积超限（{}）",
            format_byte_size(raw.len() as u64)
        ));
    }
    let decoded = ImageReader::new(Cursor::new(&raw))
        .with_guessed_format()
        .map_err(|err| format!("识别图片附件格式失败：{err}"))?
        .decode()
        .map_err(|err| format!("解码图片附件失败：{err}"))?;
    let thumb_bytes = encode_bounded_thumbnail_png(&decoded)?;
    if let Some(parent) = thumb_path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let _ = std::fs::write(&thumb_path, &thumb_bytes);
    Ok(thumb_bytes)
}

/// Validates a full batch of [`ImageAttachment`]s before persistence or Harness dispatch.
///
/// When `attachments_root` is `Some`, also verifies every file exists on disk, stays within
/// bounds, and is readable — returning a clear error so callers NEVER silently drop images.
pub fn validate_image_attachments_batch(
    attachments: &[ImageAttachment],
    attachments_root: Option<&Path>,
) -> Result<Vec<PathBuf>, String> {
    if attachments.len() > MAX_IMAGES_PER_MESSAGE {
        return Err(format!(
            "单条消息最多附加 {MAX_IMAGES_PER_MESSAGE} 张图片（当前 {} 张）",
            attachments.len()
        ));
    }

    let mut total_bytes: u64 = 0;
    let mut resolved_paths = Vec::with_capacity(attachments.len());

    for att in attachments {
        validate_relative_attachment_path(&att.rel_path)?;
        if normalize_supported_mime_type(&att.mime_type).is_none() {
            return Err(format!("不支持的图片 MIME 类型：{}", att.mime_type));
        }
        validate_image_dimensions(att.width, att.height)?;
        if att.byte_len == 0 {
            return Err(format!("图片附件 '{}' 大小为 0 字节", att.display_name()));
        }
        if att.byte_len > MAX_IMAGE_ATTACHMENT_BYTES as u64 {
            return Err(format!(
                "单张图片 '{}' 体积超限（{}，上限 {}）",
                att.display_name(),
                format_byte_size(att.byte_len),
                format_byte_size(MAX_IMAGE_ATTACHMENT_BYTES as u64)
            ));
        }

        let effective_len = if let Some(root) = attachments_root {
            let abs = resolve_attachment_path(root, &att.rel_path)?;
            let meta = std::fs::metadata(&abs).map_err(|_| {
                format!(
                    "本地图片附件文件缺失：{}（路径：{}）",
                    att.display_name(),
                    att.rel_path
                )
            })?;
            if !meta.is_file() {
                return Err(format!("本地图片附件不是有效文件：{}", att.rel_path));
            }
            let actual_len = meta.len();
            if actual_len == 0 {
                return Err(format!("本地图片附件文件为空：{}", att.display_name()));
            }
            if actual_len > MAX_IMAGE_ATTACHMENT_BYTES as u64 {
                return Err(format!(
                    "本地图片附件 '{}' 实际体积超限（{}，上限 {}）",
                    att.display_name(),
                    format_byte_size(actual_len),
                    format_byte_size(MAX_IMAGE_ATTACHMENT_BYTES as u64)
                ));
            }
            if actual_len != att.byte_len {
                return Err(format!(
                    "本地图片附件 '{}' 文件大小与描述符不一致（磁盘 {}，声明 {}）",
                    att.display_name(),
                    format_byte_size(actual_len),
                    format_byte_size(att.byte_len)
                ));
            }
            let (actual_sha, read_len) = sha256_file_streaming(&abs).map_err(|err| {
                format!(
                    "读取本地图片附件失败（{}）：{err}",
                    att.display_name()
                )
            })?;
            if read_len != att.byte_len {
                return Err(format!(
                    "本地图片附件 '{}' 校验期间文件大小发生变化",
                    att.display_name()
                ));
            }
            if !actual_sha.eq_ignore_ascii_case(att.sha256.trim()) {
                return Err(format!(
                    "本地图片附件 '{}' 内容 SHA-256 与描述符不匹配，文件可能已被篡改",
                    att.display_name()
                ));
            }
            resolved_paths.push(abs);
            actual_len
        } else {
            att.byte_len
        };

        total_bytes = total_bytes.saturating_add(effective_len);
        if total_bytes > MAX_TOTAL_IMAGE_ATTACHMENT_BYTES as u64 {
            return Err(format!(
                "单条消息图片总大小超限（{}，上限 {}）",
                format_byte_size(total_bytes),
                format_byte_size(MAX_TOTAL_IMAGE_ATTACHMENT_BYTES as u64)
            ));
        }
    }

    Ok(resolved_paths)
}

/// Validates a full batch of [`ImageAttachment`]s and reads each image file from disk **once**,
/// verifying path safety, regular-file metadata, exact `byte_len`, and real SHA-256 on the very
/// same in-memory byte buffer returned to the caller (`WO-211A`, P2-R3-01).
///
/// Eliminates duplicate full-file `fs::read` passes and TOCTOU windows in Harness base64 encoders
/// (`ACP` / `Pi`) while preserving 100% of [`validate_image_attachments_batch`] invariants.
pub fn read_and_validate_image_attachments_batch(
    attachments: &[ImageAttachment],
    attachments_root: &Path,
) -> Result<Vec<(PathBuf, Vec<u8>)>, String> {
    validate_image_attachments_batch(attachments, None)?;
    let mut results = Vec::with_capacity(attachments.len());
    let mut total_bytes: u64 = 0;

    for att in attachments {
        let abs = resolve_attachment_path(attachments_root, &att.rel_path)?;
        let meta = std::fs::metadata(&abs).map_err(|_| {
            format!(
                "本地图片附件文件缺失：{}（路径：{}）",
                att.display_name(),
                att.rel_path
            )
        })?;
        if !meta.is_file() {
            return Err(format!("本地图片附件不是有效文件：{}", att.rel_path));
        }
        let actual_len = meta.len();
        if actual_len == 0 {
            return Err(format!("本地图片附件文件为空：{}", att.display_name()));
        }
        if actual_len > MAX_IMAGE_ATTACHMENT_BYTES as u64 {
            return Err(format!(
                "本地图片附件 '{}' 实际体积超限（{}，上限 {}）",
                att.display_name(),
                format_byte_size(actual_len),
                format_byte_size(MAX_IMAGE_ATTACHMENT_BYTES as u64)
            ));
        }
        if actual_len != att.byte_len {
            return Err(format!(
                "本地图片附件 '{}' 文件大小与描述符不一致（磁盘 {}，声明 {}）",
                att.display_name(),
                format_byte_size(actual_len),
                format_byte_size(att.byte_len)
            ));
        }
        let raw_bytes = std::fs::read(&abs).map_err(|err| {
            format!(
                "读取本地图片附件失败（{}）：{err}",
                att.display_name()
            )
        })?;
        if raw_bytes.len() as u64 != att.byte_len {
            return Err(format!(
                "本地图片附件 '{}' 校验期间文件大小发生变化",
                att.display_name()
            ));
        }
        let actual_sha = sha256_hex(&raw_bytes);
        if !actual_sha.eq_ignore_ascii_case(att.sha256.trim()) {
            return Err(format!(
                "本地图片附件 '{}' 内容 SHA-256 与描述符不匹配，文件可能已被篡改",
                att.display_name()
            ));
        }
        total_bytes = total_bytes.saturating_add(raw_bytes.len() as u64);
        if total_bytes > MAX_TOTAL_IMAGE_ATTACHMENT_BYTES as u64 {
            return Err(format!(
                "单条消息图片总大小超限（{}，上限 {}）",
                format_byte_size(total_bytes),
                format_byte_size(MAX_TOTAL_IMAGE_ATTACHMENT_BYTES as u64)
            ));
        }
        results.push((abs, raw_bytes));
    }

    Ok(results)
}

/// Checks whether adding `candidate` to `existing` stays within draft count and total byte limits.
pub fn validate_draft_image_addition(
    existing: &[ImageAttachment],
    candidate: &ImageAttachment,
) -> Result<(), String> {
    if existing.len() >= MAX_IMAGES_PER_MESSAGE {
        return Err(format!(
            "单条消息最多附加 {MAX_IMAGES_PER_MESSAGE} 张图片，请先移除已有图片"
        ));
    }
    validate_image_dimensions(candidate.width, candidate.height)?;
    if candidate.byte_len > MAX_IMAGE_ATTACHMENT_BYTES as u64 {
        return Err(format!(
            "单张图片体积超限（{}，上限 {}）",
            format_byte_size(candidate.byte_len),
            format_byte_size(MAX_IMAGE_ATTACHMENT_BYTES as u64)
        ));
    }
    let existing_total: u64 = existing.iter().map(|i| i.byte_len).sum();
    let new_total = existing_total.saturating_add(candidate.byte_len);
    if new_total > MAX_TOTAL_IMAGE_ATTACHMENT_BYTES as u64 {
        return Err(format!(
            "单条消息图片总大小超限（{}，上限 {}）",
            format_byte_size(new_total),
            format_byte_size(MAX_TOTAL_IMAGE_ATTACHMENT_BYTES as u64)
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::{Rgba, RgbaImage};

    fn make_png_bytes(width: u32, height: u32) -> Vec<u8> {
        let img = RgbaImage::from_pixel(width, height, Rgba([24, 144, 255, 255]));
        let mut buf = Vec::new();
        image::DynamicImage::ImageRgba8(img)
            .write_to(&mut Cursor::new(&mut buf), RasterFormat::Png)
            .expect("encode test png");
        buf
    }

    fn make_jpeg_bytes(width: u32, height: u32) -> Vec<u8> {
        let img = image::RgbImage::from_pixel(width, height, image::Rgb([24, 144, 255]));
        let mut buf = Vec::new();
        image::DynamicImage::ImageRgb8(img)
            .write_to(&mut Cursor::new(&mut buf), RasterFormat::Jpeg)
            .expect("encode test jpeg");
        buf
    }

    fn make_bmp_header_bytes(width: i32, height: i32) -> Vec<u8> {
        let mut bmp = Vec::with_capacity(54);
        bmp.extend_from_slice(b"BM");
        bmp.extend_from_slice(&54u32.to_le_bytes());
        bmp.extend_from_slice(&[0u8; 4]);
        bmp.extend_from_slice(&54u32.to_le_bytes());
        bmp.extend_from_slice(&40u32.to_le_bytes());
        bmp.extend_from_slice(&width.to_le_bytes());
        bmp.extend_from_slice(&height.to_le_bytes());
        bmp.extend_from_slice(&1u16.to_le_bytes());
        bmp.extend_from_slice(&24u16.to_le_bytes());
        bmp.extend_from_slice(&[0u8; 24]);
        bmp
    }

    fn make_bmp_bytes(width: u32, height: u32) -> Vec<u8> {
        let img = RgbaImage::from_pixel(width, height, Rgba([220, 60, 80, 255]));
        let mut buf = Vec::new();
        image::DynamicImage::ImageRgba8(img)
            .write_to(&mut Cursor::new(&mut buf), RasterFormat::Bmp)
            .expect("encode test bmp");
        buf
    }

    #[test]
    fn ingest_normalizes_bmp_to_png_and_generates_bounded_thumbnail() {
        let dir = std::env::temp_dir().join(format!(
            "wb-att-test-bmp-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);

        let bmp = make_bmp_bytes(640, 320);
        let att = ingest_image_bytes(&dir, &bmp, Some("image/bmp"), Some("error.bmp"), 1_700_000_000_000)
            .expect("ingest bmp");
        assert_eq!(att.mime_type, "image/png");
        assert_eq!(att.width, 640);
        assert_eq!(att.height, 320);
        assert!(att.rel_path.ends_with(".png"));
        assert_eq!(att.sha256.len(), 64);
        assert!(dir.join(&att.rel_path).is_file());

        let thumb = load_thumbnail_png_bytes(&dir, &att).expect("load thumbnail");
        let (tw, th) = ImageReader::new(Cursor::new(&thumb))
            .with_guessed_format()
            .unwrap()
            .into_dimensions()
            .unwrap();
        assert!(tw <= THUMBNAIL_MAX_EDGE && th <= THUMBNAIL_MAX_EDGE);
        assert_eq!(tw, THUMBNAIL_MAX_EDGE);
        assert_eq!(th, 120);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn rejects_oversized_dimensions_and_path_traversal() {
        let dir = std::env::temp_dir().join(format!(
            "wb-att-test-limits-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);

        assert_eq!(MAX_IMAGE_ATTACHMENT_DIMENSION, 16384);

        let huge_png = make_png_bytes(MAX_IMAGE_ATTACHMENT_DIMENSION + 1, 16);
        let err = ingest_image_bytes(&dir, &huge_png, Some("image/png"), None, 100)
            .expect_err("oversized dimension must fail");
        assert!(err.contains("分辨率超限"), "unexpected error: {err}");
        assert!(err.contains("16384px"), "error must report 16384px cap: {err}");

        let tall_over_edge = make_bmp_header_bytes(16, (MAX_IMAGE_ATTACHMENT_DIMENSION + 1) as i32);
        let err_tall = ingest_image_bytes(&dir, &tall_over_edge, Some("image/bmp"), None, 101)
            .expect_err("oversized height must fail");
        assert!(err_tall.contains("分辨率超限"), "unexpected error: {err_tall}");

        // Edges <= 16384 but total pixels > 16_777_216 (4097*4097 and 1200*14000) must still fail
        // at header check before decode allocation (OOM-bomb protection).
        let over_pixels_square = make_bmp_header_bytes(4097, 4097);
        let err_pixels =
            ingest_image_bytes(&dir, &over_pixels_square, Some("image/bmp"), None, 102)
                .expect_err("over 16 MP square image must fail");
        assert!(
            err_pixels.contains("像素总量超限"),
            "unexpected pixel cap error: {err_pixels}"
        );
        let err_tall_pixels = validate_image_dimensions(1200, 14_000)
            .expect_err("1200x14000 exceeds 16 MP pixel cap");
        assert!(
            err_tall_pixels.contains("像素总量超限"),
            "unexpected tall pixel cap error: {err_tall_pixels}"
        );

        assert!(validate_relative_attachment_path("../secret.png").is_err());
        assert!(validate_relative_attachment_path("/abs/path.png").is_err());
        assert!(validate_relative_attachment_path("img-abc.png").is_ok());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn wo_194_tall_long_screenshot_png_and_jpeg_ingest_and_generate_non_zero_thumbnails() {
        let dir = std::env::temp_dir().join(format!(
            "wb-att-test-wo194-long-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);

        // 1. Typical WeChat / mobile long screenshot: 1200x4335 PNG & JPEG.
        let tall_png = make_png_bytes(1200, 4335);
        let att_png = ingest_image_bytes(
            &dir,
            &tall_png,
            Some("image/png"),
            Some("wechat-long.png"),
            1_700_000_001_000,
        )
        .expect("1200x4335 PNG must succeed");
        assert_eq!(att_png.width, 1200);
        assert_eq!(att_png.height, 4335);
        assert_eq!(att_png.mime_type, "image/png");
        let thumb_png = load_thumbnail_png_bytes(&dir, &att_png).expect("load PNG thumbnail");
        let (tw, th) = ImageReader::new(Cursor::new(&thumb_png))
            .with_guessed_format()
            .unwrap()
            .into_dimensions()
            .unwrap();
        assert!(tw >= 1 && th >= 1, "thumbnail must be non-zero: {tw}x{th}");
        assert!(tw <= THUMBNAIL_MAX_EDGE && th <= THUMBNAIL_MAX_EDGE);
        assert_eq!((tw, th), (66, THUMBNAIL_MAX_EDGE));

        let tall_jpg = make_jpeg_bytes(1200, 4335);
        let att_jpg = ingest_image_bytes(
            &dir,
            &tall_jpg,
            Some("image/jpeg"),
            Some("wechat-long.jpg"),
            1_700_000_002_000,
        )
        .expect("1200x4335 JPEG must succeed");
        assert_eq!(att_jpg.width, 1200);
        assert_eq!(att_jpg.height, 4335);
        assert_eq!(att_jpg.mime_type, "image/jpeg");
        let thumb_jpg = load_thumbnail_png_bytes(&dir, &att_jpg).expect("load JPEG thumbnail");
        let (jtw, jth) = ImageReader::new(Cursor::new(&thumb_jpg))
            .with_guessed_format()
            .unwrap()
            .into_dimensions()
            .unwrap();
        assert_eq!((jtw, jth), (66, THUMBNAIL_MAX_EDGE));

        // 2. Extreme aspect ratios must clamp thin axis to >= 1px and never panic.
        assert_eq!(bounded_thumbnail_dimensions(100, 16_000, THUMBNAIL_MAX_EDGE), Some((2, 240)));
        assert_eq!(bounded_thumbnail_dimensions(10, 16_384, THUMBNAIL_MAX_EDGE), Some((1, 240)));
        assert_eq!(bounded_thumbnail_dimensions(16_384, 10, THUMBNAIL_MAX_EDGE), Some((240, 1)));
        assert_eq!(bounded_thumbnail_dimensions(0, 100, THUMBNAIL_MAX_EDGE), None);

        let extreme_tall = make_png_bytes(100, 16_000);
        let att_extreme = ingest_image_bytes(
            &dir,
            &extreme_tall,
            Some("image/png"),
            Some("extreme-tall.png"),
            1_700_000_003_000,
        )
        .expect("100x16000 PNG must succeed");
        let thumb_extreme =
            load_thumbnail_png_bytes(&dir, &att_extreme).expect("load extreme tall thumbnail");
        let (etw, eth) = ImageReader::new(Cursor::new(&thumb_extreme))
            .with_guessed_format()
            .unwrap()
            .into_dimensions()
            .unwrap();
        assert!(etw >= 1 && eth >= 1);
        assert_eq!((etw, eth), (2, THUMBNAIL_MAX_EDGE));

        let razor_thin = make_png_bytes(10, 16_384);
        let att_razor = ingest_image_bytes(
            &dir,
            &razor_thin,
            Some("image/png"),
            Some("razor-tall.png"),
            1_700_000_004_000,
        )
        .expect("10x16384 PNG must succeed");
        let thumb_razor =
            load_thumbnail_png_bytes(&dir, &att_razor).expect("load razor tall thumbnail");
        let (rtw, rth) = ImageReader::new(Cursor::new(&thumb_razor))
            .with_guessed_format()
            .unwrap()
            .into_dimensions()
            .unwrap();
        assert_eq!((rtw, rth), (1, THUMBNAIL_MAX_EDGE));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn batch_validation_enforces_count_total_size_and_missing_file() {
        let dir = std::env::temp_dir().join(format!(
            "wb-att-test-batch-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);

        let png = make_png_bytes(64, 64);
        let att = ingest_image_bytes(&dir, &png, Some("image/png"), Some("ok.png"), 200)
            .expect("ingest png");
        assert!(validate_image_attachments_batch(std::slice::from_ref(&att), Some(&dir)).is_ok());

        // Missing file must error explicitly.
        let mut missing = att.clone();
        missing.rel_path = "img-does-not-exist.png".into();
        let err = validate_image_attachments_batch(&[missing], Some(&dir))
            .expect_err("missing file must error");
        assert!(err.contains("缺失"), "unexpected error: {err}");

        // Over count limit must error explicitly.
        let five = vec![att.clone(); MAX_IMAGES_PER_MESSAGE + 1];
        let err_count = validate_image_attachments_batch(&five, None)
            .expect_err("over count must error");
        assert!(err_count.contains("最多附加"), "unexpected error: {err_count}");

        // Over total byte limit must error explicitly.
        let mut big = att.clone();
        big.byte_len = MAX_IMAGE_ATTACHMENT_BYTES as u64;
        let three_big = vec![big.clone(), big.clone(), big];
        let err_total = validate_image_attachments_batch(&three_big, None)
            .expect_err("over total bytes must error");
        assert!(err_total.contains("总大小超限"), "unexpected error: {err_total}");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn wo012_file_path_attachment_display_dedup_and_prompt_composition() {
        let f1 = FilePathAttachment {
            path: "/tmp/项目 目录/report final.pdf".into(),
            is_dir: false,
        };
        let f2 = FilePathAttachment {
            path: "/tmp/项目 目录/assets".into(),
            is_dir: true,
        };
        assert_eq!(f1.display_name(), "report final.pdf");
        assert_eq!(f2.display_name(), "assets");
        assert!(f1.matches_same_path(&f1.clone()));
        assert!(!f1.matches_same_path(&f2));

        let root = FilePathAttachment {
            path: "/".into(),
            is_dir: true,
        };
        assert_eq!(root.display_name(), "/");

        assert_eq!(compose_prompt_with_file_paths("原样文本", &[]), "原样文本");
        assert_eq!(
            compose_prompt_with_file_paths("   ", std::slice::from_ref(&f1)),
            "/tmp/项目 目录/report final.pdf"
        );
        assert_eq!(
            compose_prompt_with_file_paths("", &[f1.clone(), f2.clone()]),
            "/tmp/项目 目录/report final.pdf\n/tmp/项目 目录/assets"
        );
        assert_eq!(
            compose_prompt_with_file_paths("请审查这些文件  ", &[f1, f2]),
            "请审查这些文件\n\n/tmp/项目 目录/report final.pdf\n/tmp/项目 目录/assets"
        );
    }

    #[test]
    fn wo_143_extensionless_attachment_paths_can_be_revealed() {
        let (_, paths) = split_trailing_file_paths(
            "查看\n\nC:\\repo\\Dockerfile\n/repo/LICENSE\n/repo/Makefile\n/repo/custom\n/repo/folder/\nC:\\",
        );
        assert_eq!(paths.len(), 6);
        assert!(paths[..4].iter().all(FilePathAttachment::can_reveal));
        assert!(paths[4..].iter().all(|p| !p.can_reveal()));
    }

    #[test]
    fn wo_027_split_trailing_file_paths_roundtrips_and_guards_non_paths() {
        let unix_file = FilePathAttachment {
            path: "/tmp/项目 目录/report final.pdf".into(),
            is_dir: false,
        };
        let unix_dir = FilePathAttachment {
            path: "/tmp/项目 目录/assets".into(),
            is_dir: true,
        };
        let win_file = FilePathAttachment {
            path: r"C:\Users\demo\v1.0\需求说明 v2.docx".into(),
            is_dir: false,
        };
        let win_dir = FilePathAttachment {
            path: r"C:\Users\demo\v1.0\assets".into(),
            is_dir: true,
        };
        let unc_file = FilePathAttachment {
            path: r"\\fileserver\share\spec.md".into(),
            is_dir: false,
        };

        // Round-trip body + mixed Unix / Windows / UNC paths.
        let all_files = vec![
            unix_file.clone(),
            unix_dir.clone(),
            win_file.clone(),
            win_dir.clone(),
            unc_file.clone(),
        ];
        let composed = compose_prompt_with_file_paths("按这份需求文档改一下目录结构", &all_files);
        let (body, parsed) = split_trailing_file_paths(&composed);
        assert_eq!(body, "按这份需求文档改一下目录结构");
        assert_eq!(parsed, all_files);

        // Paths-only message (empty body).
        let paths_only = compose_prompt_with_file_paths("", &[unix_file.clone(), unix_dir.clone()]);
        let (body_only, parsed_only) = split_trailing_file_paths(&paths_only);
        assert_eq!(body_only, "");
        assert_eq!(parsed_only, vec![unix_file, unix_dir]);

        // Root paths detected as directories.
        let (root_body, root_files) = split_trailing_file_paths("检查根目录\n\n/\nC:\\");
        assert_eq!(root_body, "检查根目录");
        assert_eq!(root_files.len(), 2);
        assert!(root_files[0].is_dir);
        assert!(root_files[1].is_dir);

        // Trailing paragraph with any non-path line is left untouched.
        let mixed_tail = "请看这两个：\n\n/tmp/a.rs\n不是路径的一行";
        assert_eq!(split_trailing_file_paths(mixed_tail), (mixed_tail, Vec::new()));

        // C++/Rust double-slash comments must NOT be mistaken for Unix paths.
        let comment_tail = "参考注释\n\n// TODO: refactor this";
        assert_eq!(
            split_trailing_file_paths(comment_tail),
            (comment_tail, Vec::new())
        );

        // Regular prose untouched.
        let prose = "fix\n\n此会话卡住的原因，以及修复方案";
        assert_eq!(split_trailing_file_paths(prose), (prose, Vec::new()));
    }

    #[test]
    fn wo208_thread_attachment_virtual_path_validation() {
        let built = build_thread_attachment_virtual_path("thr-42", "img-abcdef0123456789.png")
            .expect("valid original virtual path");
        assert_eq!(
            built,
            ".p4d-thread-attachments/thr-42/img-abcdef0123456789.png"
        );
        assert!(is_thread_attachment_virtual_request(&built));
        assert_eq!(
            parse_thread_attachment_virtual_path(&built),
            Some(("thr-42", "img-abcdef0123456789.png"))
        );

        let thumb = build_thread_attachment_virtual_path("thr-42", "thumbs/abcdef0123456789.png")
            .expect("valid thumbnail virtual path");
        assert_eq!(
            parse_thread_attachment_virtual_path(&thumb),
            Some(("thr-42", "thumbs/abcdef0123456789.png"))
        );

        // Traversal & malformed virtual paths must be detected as virtual requests and rejected.
        for bad in [
            ".p4d-thread-attachments/../workbench.db",
            ".p4d-thread-attachments/thr-42/../secret.png",
            ".p4d-thread-attachments/thr-42/thumbs/../../secret.png",
            ".p4d-thread-attachments/thr-42/C:/Windows/win.ini",
            ".p4d-thread-attachments/thr-42/",
            ".p4d-thread-attachments/thr-42",
            ".p4d-thread-attachments//img.png",
            ".p4d-thread-attachments/thr-42/a\\b.png",
        ] {
            assert!(
                is_thread_attachment_virtual_request(bad),
                "must recognize virtual prefix for {bad}"
            );
            assert!(
                parse_thread_attachment_virtual_path(bad).is_none(),
                "must reject malformed virtual path: {bad}"
            );
        }

        // Normal workspace paths must not be classified as thread attachment virtual paths.
        assert!(!is_thread_attachment_virtual_request("docs/diagram.png"));
        assert!(!is_thread_attachment_virtual_request("src/main.rs"));
    }
}
