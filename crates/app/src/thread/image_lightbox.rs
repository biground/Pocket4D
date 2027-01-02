//! In-chat local image thumbnail cache, pure-Rust cross-platform system clipboard image copy
//! (Win32 `PNG` + `CF_DIBV5` + `CF_DIB` on Windows; GPUI `ClipboardItem::new_image` elsewhere),
//! Markdown local image plugins (`![alt](file:///...)` / local paths), and full-size darkroom
//! [`ChatImageLightbox`] with right-click "复制图片" context menu (`WO-208`).

use std::collections::HashMap;
use std::io::Cursor;
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, UNIX_EPOCH};

use gpui::{
    App, AppContext as _, Context, ElementId, FocusHandle, FontWeight, Image, ImageFormat,
    InteractiveElement, IntoElement, KeyDownEvent, MouseButton, MouseDownEvent, MouseMoveEvent,
    ObjectFit, ParentElement, Pixels, Point, ScrollEvent, SharedString,
    StatefulInteractiveElement, Styled, StyledImage as _, Task, WeakEntity, WeakFocusHandle,
    Window, div, img, point, prelude::FluentBuilder as _, px, svg,
};
use gpui_base::{FocusTrapElement as _, GlobalState, text::markdown_ast as mdast};
use gpui_component::text::{MarkdownNode, MarkdownParseContext, MarkdownPlugin};
use gpui_component::tooltip::Tooltip;
use gpui_kit_assets::IconName;
use image::{DynamicImage, ImageFormat as RasterFormat, ImageReader};
use workbench_core::model::files::LocalFileLink;
use workbench_core::model::{
    ImageAttachment, MAX_IMAGE_ATTACHMENT_BYTES, MAX_IMAGE_ATTACHMENT_DIMENSION,
    MAX_IMAGE_ATTACHMENT_PIXELS, THUMBNAIL_MAX_EDGE, format_byte_size,
    is_supported_image_file_extension, sha256_hex, validate_image_dimensions,
};
use workbench_core::theme::MIN_FONT_SIZE_DIP;

use crate::layout::WorkbenchShell;
use crate::theme::{GpuiTheme, ToastTone};

/// Stable custom Markdown block name for standalone local image paragraphs (`WO-208`).
pub const WORKBENCH_LOCAL_IMAGE_BLOCK_NAME: &str = "workbench-local-image-block";

/// Stable custom Markdown inline name for inline local image nodes (`WO-208`).
pub const WORKBENCH_LOCAL_IMAGE_INLINE_NAME: &str = "workbench-local-image-inline";

/// Hard upper bound for previewing / copying arbitrary local images referenced in assistant Markdown (`16 MiB`).
pub const MAX_LOCAL_MARKDOWN_IMAGE_BYTES: u64 = 16 * 1024 * 1024;

/// Maximum pixel edge for cached in-chat local image thumbnails (`2x` HiDPI of 220 DIP).
const LOCAL_THUMB_MAX_EDGE_PX: u32 = THUMBNAIL_MAX_EDGE * 2;

/// Maximum number of local Markdown image thumbnails held in the process-wide LRU cache.
const LOCAL_THUMB_CACHE_CAPACITY: usize = 64;

/// Toast shown after copying an image to the system clipboard.
pub const COPIED_IMAGE_TOAST_MESSAGE: &str = "已复制图片到剪贴板";

/// Fast-path detector for whether Markdown prose may contain an image reference (`![alt](...)`).
pub fn may_contain_markdown_image(text: &str) -> bool {
    text.contains("![")
}

/// Computes aspect-preserving display dimensions `(width_dip, height_dip)` bounded by
/// `(max_w, max_h)` while guaranteeing clickable visibility for non-empty images (`WO-208`).
pub fn compute_aspect_thumbnail_size(
    width: u32,
    height: u32,
    max_w: f32,
    max_h: f32,
) -> (f32, f32) {
    if width == 0 || height == 0 || max_w <= 1.0 || max_h <= 1.0 {
        return (max_w.min(180.0).max(64.0), max_h.min(120.0).max(64.0));
    }
    let nat_w = width as f32;
    let nat_h = height as f32;
    let scale = (max_w / nat_w).min(max_h / nat_h).min(1.0);
    let disp_w = (nat_w * scale).clamp(40.0_f32.min(max_w), max_w);
    let disp_h = (nat_h * scale).clamp(40.0_f32.min(max_h), max_h);
    (disp_w.round(), disp_h.round())
}

/// Returns `true` when `raw_url` looks like a local image path or `file://` image URL
/// (explicitly excluding `http://`, `https://`, `data:`, `mailto:`, `thread://`, etc.).
pub fn is_local_markdown_image_url(raw_url: &str) -> bool {
    let trimmed = raw_url.trim();
    if trimmed.is_empty() || trimmed.contains('\0') {
        return false;
    }
    let lower = trimmed.to_ascii_lowercase();
    if lower.starts_with("http://")
        || lower.starts_with("https://")
        || lower.starts_with("data:")
        || lower.starts_with("mailto:")
        || lower.starts_with("thread://")
        || lower.starts_with("p4d://")
        || lower.starts_with("sb://")
        || lower.starts_with("workbench://")
    {
        return false;
    }
    let Some(link) = LocalFileLink::parse(trimmed) else {
        return false;
    };
    is_supported_image_file_extension(Path::new(&link.path))
}

/// Resolves a Markdown local image URL (`file:///...`, absolute path, or workspace-relative path)
/// into a local filesystem [`PathBuf`].
///
/// Relative paths require `workspace_root` and reject parent directory traversal (`..`) that
/// attempts to escape `workspace_root`.
pub fn resolve_local_markdown_image_path(
    raw_url: &str,
    workspace_root: Option<&Path>,
) -> Option<PathBuf> {
    if !is_local_markdown_image_url(raw_url) {
        return None;
    }
    let link = LocalFileLink::parse(raw_url)?;
    let parsed_path = PathBuf::from(&link.path);
    if !is_supported_image_file_extension(&parsed_path) {
        return None;
    }

    if parsed_path.is_absolute() {
        return Some(parsed_path);
    }

    let root = workspace_root?;
    if root.as_os_str().is_empty() {
        return None;
    }
    let mut rel_clean = PathBuf::new();
    for comp in parsed_path.components() {
        match comp {
            Component::Normal(seg) => rel_clean.push(seg),
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => return None,
        }
    }
    if rel_clean.as_os_str().is_empty() {
        return None;
    }
    Some(root.join(rel_clean))
}

/// Extracts all local image URLs referenced via Markdown image syntax `![alt](url)` from `markdown`.
#[cfg_attr(not(test), allow(dead_code))]
pub fn extract_local_markdown_image_urls(markdown: &str) -> Vec<(String, String)> {
    let mut out = Vec::new();
    let bytes = markdown.as_bytes();
    let mut i = 0usize;
    while i + 4 < bytes.len() {
        if bytes[i] == b'!' && bytes[i + 1] == b'[' {
            let alt_start = i + 2;
            if let Some(alt_rel) = markdown[alt_start..].find(']') {
                let alt_end = alt_start + alt_rel;
                if bytes.get(alt_end + 1) == Some(&b'(') {
                    let url_start = alt_end + 2;
                    if let Some(url_rel) = markdown[url_start..].find(')') {
                        let url_end = url_start + url_rel;
                        let alt = markdown[alt_start..alt_end].trim().to_string();
                        let raw_dest = markdown[url_start..url_end].trim();
                        let dest = raw_dest
                            .strip_prefix('<')
                            .and_then(|s| s.strip_suffix('>'))
                            .unwrap_or_else(|| {
                                raw_dest.split_whitespace().next().unwrap_or(raw_dest)
                            });
                        if is_local_markdown_image_url(dest) {
                            out.push((alt, dest.to_string()));
                        }
                        i = url_end + 1;
                        continue;
                    }
                }
            }
        }
        i += 1;
    }
    out
}

fn friendly_image_title(alt: &str, url: &str, resolved_path: Option<&Path>) -> String {
    if let Some(name) = resolved_path
        .and_then(|p| p.file_name())
        .and_then(|n| n.to_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return name.to_string();
    }
    if let Some(link) = LocalFileLink::parse(url)
        && let Some(name) = Path::new(&link.path)
            .file_name()
            .and_then(|n| n.to_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
    {
        return name.to_string();
    }
    let clean_alt = alt.trim();
    if !clean_alt.is_empty() {
        clean_alt.to_string()
    } else {
        "图片".to_string()
    }
}

// ============================================================================
// Bounded LRU Local Image Thumbnail Cache
// ============================================================================

#[derive(Clone, Debug)]
struct CachedLocalThumb {
    image: Arc<Image>,
    width: u32,
    height: u32,
    byte_len: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct LocalThumbCacheKey {
    path: PathBuf,
    byte_len: u64,
    mtime_nanos: u128,
}

struct LocalThumbCacheEntry {
    last_used: u64,
    value: Option<CachedLocalThumb>,
}

struct LocalThumbCache {
    capacity: usize,
    clock: u64,
    entries: HashMap<LocalThumbCacheKey, LocalThumbCacheEntry>,
    pending_removals: Vec<Arc<Image>>,
}

impl LocalThumbCache {
    fn new() -> Self {
        Self::new_with_capacity(LOCAL_THUMB_CACHE_CAPACITY)
    }

    fn new_with_capacity(capacity: usize) -> Self {
        let cap = capacity.max(1);
        Self {
            capacity: cap,
            clock: 0,
            entries: HashMap::with_capacity(cap),
            pending_removals: Vec::new(),
        }
    }

    fn contains_image_id(&self, id: u64) -> bool {
        self.entries
            .values()
            .any(|entry| entry.value.as_ref().is_some_and(|t| t.image.id() == id))
    }

    fn collect_evicted(&self, candidates: Vec<Arc<Image>>) -> Vec<Arc<Image>> {
        let mut seen = std::collections::HashSet::new();
        candidates
            .into_iter()
            .filter(|img| {
                let id = img.id();
                !self.contains_image_id(id) && seen.insert(id)
            })
            .collect()
    }

    fn evict_stale_entries_for_path(
        &mut self,
        path: &Path,
        keep_key: Option<&LocalThumbCacheKey>,
        candidates: &mut Vec<Arc<Image>>,
    ) {
        let stale_keys: Vec<LocalThumbCacheKey> = self
            .entries
            .keys()
            .filter(|k| k.path == path && keep_key != Some(*k))
            .cloned()
            .collect();
        for stale in stale_keys {
            if let Some(removed) = self.entries.remove(&stale)
                && let Some(thumb) = removed.value
            {
                candidates.push(thumb.image);
            }
        }
    }

    fn get_or_load(&mut self, path: &Path) -> (Option<CachedLocalThumb>, Vec<Arc<Image>>) {
        let mut candidates = Vec::new();
        let Ok(meta) = std::fs::metadata(path) else {
            self.evict_stale_entries_for_path(path, None, &mut candidates);
            let evicted = self.collect_evicted(candidates);
            return (None, evicted);
        };
        if !meta.is_file() {
            self.evict_stale_entries_for_path(path, None, &mut candidates);
            let evicted = self.collect_evicted(candidates);
            return (None, evicted);
        }
        let byte_len = meta.len();
        if byte_len == 0 || byte_len > MAX_LOCAL_MARKDOWN_IMAGE_BYTES {
            self.evict_stale_entries_for_path(path, None, &mut candidates);
            let evicted = self.collect_evicted(candidates);
            return (None, evicted);
        }
        let mtime_nanos = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let key = LocalThumbCacheKey {
            path: path.to_path_buf(),
            byte_len,
            mtime_nanos,
        };
        self.clock = self.clock.wrapping_add(1);
        let now = self.clock;
        if let Some(entry) = self.entries.get_mut(&key) {
            entry.last_used = now;
            return (entry.value.clone(), Vec::new());
        }

        // Evict any previous revision of the same file path before inserting the new revision.
        self.evict_stale_entries_for_path(path, Some(&key), &mut candidates);

        let loaded = decode_local_image_thumbnail(path, byte_len);
        while self.entries.len() >= self.capacity {
            let Some(victim) = self
                .entries
                .iter()
                .min_by_key(|(_, e)| e.last_used)
                .map(|(k, _)| k.clone())
            else {
                break;
            };
            if let Some(removed) = self.entries.remove(&victim)
                && let Some(thumb) = removed.value
            {
                candidates.push(thumb.image);
            }
        }
        self.entries.insert(
            key,
            LocalThumbCacheEntry {
                last_used: now,
                value: loaded.clone(),
            },
        );
        let evicted = self.collect_evicted(candidates);
        (loaded, evicted)
    }

    fn clear(&mut self) -> Vec<Arc<Image>> {
        let mut candidates: Vec<Arc<Image>> = self
            .entries
            .drain()
            .filter_map(|(_, entry)| entry.value.map(|thumb| thumb.image))
            .collect();
        candidates.append(&mut self.pending_removals);
        self.collect_evicted(candidates)
    }

    fn defer_removal(&mut self, image: Arc<Image>) {
        let id = image.id();
        if !self.contains_image_id(id) && !self.pending_removals.iter().any(|p| p.id() == id) {
            self.pending_removals.push(image);
        }
    }

    fn take_deferred_removals(&mut self, protected_image_id: Option<u64>) -> Vec<Arc<Image>> {
        let mut ready = Vec::new();
        let mut still_pending = Vec::new();
        let mut seen = std::collections::HashSet::new();
        let pending = std::mem::take(&mut self.pending_removals);
        for img in pending {
            let id = img.id();
            if self.contains_image_id(id) || !seen.insert(id) {
                continue;
            }
            if Some(id) == protected_image_id {
                still_pending.push(img);
            } else {
                ready.push(img);
            }
        }
        self.pending_removals = still_pending;
        ready
    }
}

fn global_local_thumb_cache() -> &'static Mutex<LocalThumbCache> {
    static CACHE: OnceLock<Mutex<LocalThumbCache>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(LocalThumbCache::new()))
}

fn decode_local_image_thumbnail(path: &Path, byte_len: u64) -> Option<CachedLocalThumb> {
    let raw = std::fs::read(path).ok()?;
    if raw.is_empty() || raw.len() as u64 > MAX_LOCAL_MARKDOWN_IMAGE_BYTES {
        return None;
    }
    let detected = ImageReader::new(Cursor::new(&raw))
        .with_guessed_format()
        .ok()?
        .format()?;
    let (width, height) = ImageReader::with_format(Cursor::new(&raw), detected)
        .into_dimensions()
        .ok()?;
    validate_image_dimensions(width, height).ok()?;

    // Fast path: if already small PNG/JPEG/WebP/GIF within thumbnail edge cap, reuse original bytes directly.
    if width <= LOCAL_THUMB_MAX_EDGE_PX && height <= LOCAL_THUMB_MAX_EDGE_PX {
        let gpui_fmt = match detected {
            RasterFormat::Png => Some(ImageFormat::Png),
            RasterFormat::Jpeg => Some(ImageFormat::Jpeg),
            RasterFormat::WebP => Some(ImageFormat::Webp),
            RasterFormat::Gif => Some(ImageFormat::Gif),
            _ => None,
        };
        if let Some(fmt) = gpui_fmt {
            return Some(CachedLocalThumb {
                image: Arc::new(Image::from_bytes(fmt, raw)),
                width,
                height,
                byte_len,
            });
        }
    }

    let decoded = ImageReader::with_format(Cursor::new(&raw), detected)
        .decode()
        .ok()?;
    let (tw, th) =
        workbench_core::model::attachments::bounded_thumbnail_dimensions(
            width,
            height,
            LOCAL_THUMB_MAX_EDGE_PX,
        )?;
    let resized = if tw != width || th != height {
        decoded.resize_exact(tw, th, image::imageops::FilterType::Triangle)
    } else {
        decoded
    };
    let mut png_buf = Vec::new();
    resized
        .write_to(&mut Cursor::new(&mut png_buf), RasterFormat::Png)
        .ok()?;
    Some(CachedLocalThumb {
        image: Arc::new(Image::from_bytes(ImageFormat::Png, png_buf)),
        width,
        height,
        byte_len,
    })
}

fn remove_evicted_local_thumb_assets(
    evicted: Vec<Arc<Image>>,
    protected_image_id: Option<u64>,
    cx: &mut App,
) {
    if evicted.is_empty() {
        return;
    }
    let mut to_remove = Vec::with_capacity(evicted.len());
    let mut to_defer = Vec::new();
    for img in evicted {
        if Some(img.id()) == protected_image_id {
            to_defer.push(img);
        } else {
            to_remove.push(img);
        }
    }
    if !to_defer.is_empty() {
        let mut cache = global_local_thumb_cache()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        for img in to_defer {
            cache.defer_removal(img);
        }
    }
    for img in to_remove {
        img.remove_asset(cx);
    }
}

fn load_local_image_thumb_cached(
    path: &Path,
    active_lightbox_image_id: Option<u64>,
    cx: &mut App,
) -> Option<CachedLocalThumb> {
    let (loaded, evicted) = {
        let mut cache = global_local_thumb_cache()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let (loaded, mut evicted) = cache.get_or_load(path);
        evicted.extend(cache.take_deferred_removals(active_lightbox_image_id));
        (loaded, evicted)
    };
    remove_evicted_local_thumb_assets(evicted, active_lightbox_image_id, cx);
    loaded
}

/// Clears the process-wide local Markdown thumbnail cache and releases decoded GPUI assets
/// (matching `evict_inactive_thumbnail_caches`), deferring any image still displayed in an active
/// [`ChatImageLightbox`].
pub fn clear_local_image_thumb_cache(active_lightbox_image_id: Option<u64>, cx: &mut App) {
    let evicted = {
        let mut cache = global_local_thumb_cache()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        cache.clear()
    };
    remove_evicted_local_thumb_assets(evicted, active_lightbox_image_id, cx);
}

/// Releases previously evicted local thumbnail GPUI assets that were deferred while an active
/// [`ChatImageLightbox`] held them as fallback.
pub fn flush_deferred_local_thumb_removals(active_lightbox_image_id: Option<u64>, cx: &mut App) {
    let ready = {
        let mut cache = global_local_thumb_cache()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        cache.take_deferred_removals(active_lightbox_image_id)
    };
    for img in ready {
        img.remove_asset(cx);
    }
}

fn local_thumb_cache_contains_image_id(id: u64) -> bool {
    let cache = global_local_thumb_cache()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    cache.contains_image_id(id)
}

// ============================================================================
// Pure-Rust Clipboard Image Encoders & System Clipboard Writer (WO-208)
// ============================================================================

/// Encodes a [`DynamicImage`] to lossless PNG bytes.
pub fn encode_png_bytes(img: &DynamicImage) -> Result<Vec<u8>, String> {
    let mut out = Vec::new();
    img.write_to(&mut Cursor::new(&mut out), RasterFormat::Png)
        .map_err(|err| format!("编码 PNG 失败：{err}"))?;
    Ok(out)
}

/// Encodes a [`DynamicImage`] as a Win32 `CF_DIB` payload (`BITMAPINFOHEADER` 40 bytes +
/// bottom-up 24bpp `BI_RGB` BGR rows padded to 4-byte boundaries, compositing alpha over white
/// so apps like MS Paint and WeChat Desktop never render transparent backgrounds as solid black).
pub fn encode_win32_dib_24(img: &DynamicImage) -> Result<Vec<u8>, String> {
    let rgba = img.to_rgba8();
    let width = rgba.width();
    let height = rgba.height();
    validate_image_dimensions(width, height)?;
    let row_bytes = (width as usize)
        .checked_mul(3)
        .ok_or_else(|| "图片行宽溢出".to_string())?;
    let stride = (row_bytes + 3) & !3;
    let pixel_bytes = stride
        .checked_mul(height as usize)
        .ok_or_else(|| "图片像素缓存溢出".to_string())?;
    let image_size_u32 =
        u32::try_from(pixel_bytes).map_err(|_| "图片体积超出 DIB 尺寸上限".to_string())?;
    let width_i32 = i32::try_from(width).map_err(|_| "图片宽度超出 DIB 上限".to_string())?;
    let height_i32 = i32::try_from(height).map_err(|_| "图片高度超出 DIB 上限".to_string())?;

    let mut out = Vec::with_capacity(40 + pixel_bytes);
    // BITMAPINFOHEADER (40 bytes)
    out.extend_from_slice(&40u32.to_le_bytes()); // biSize
    out.extend_from_slice(&width_i32.to_le_bytes()); // biWidth
    out.extend_from_slice(&height_i32.to_le_bytes()); // biHeight (>0 = bottom-up)
    out.extend_from_slice(&1u16.to_le_bytes()); // biPlanes
    out.extend_from_slice(&24u16.to_le_bytes()); // biBitCount
    out.extend_from_slice(&0u32.to_le_bytes()); // biCompression = BI_RGB
    out.extend_from_slice(&image_size_u32.to_le_bytes()); // biSizeImage
    out.extend_from_slice(&0i32.to_le_bytes()); // biXPelsPerMeter
    out.extend_from_slice(&0i32.to_le_bytes()); // biYPelsPerMeter
    out.extend_from_slice(&0u32.to_le_bytes()); // biClrUsed
    out.extend_from_slice(&0u32.to_le_bytes()); // biClrImportant

    let pad = stride - row_bytes;
    let raw = rgba.as_raw();
    for y in (0..height as usize).rev() {
        let row_start = y * (width as usize) * 4;
        for x in 0..width as usize {
            let px = &raw[row_start + x * 4..row_start + x * 4 + 4];
            let a = u16::from(px[3]);
            let inv_a = 255u16 - a;
            let r = ((u16::from(px[0]) * a + 255 * inv_a + 127) / 255) as u8;
            let g = ((u16::from(px[1]) * a + 255 * inv_a + 127) / 255) as u8;
            let b = ((u16::from(px[2]) * a + 255 * inv_a + 127) / 255) as u8;
            out.push(b);
            out.push(g);
            out.push(r);
        }
        out.resize(out.len() + pad, 0);
    }
    Ok(out)
}

/// Encodes a [`DynamicImage`] as a Win32 `CF_DIBV5` payload (`BITMAPV5HEADER` 124 bytes +
/// bottom-up 32bpp BGRA pixels with explicit `BI_BITFIELDS` RGBA channel masks and sRGB profile).
pub fn encode_win32_dibv5_32(img: &DynamicImage) -> Result<Vec<u8>, String> {
    let rgba = img.to_rgba8();
    let width = rgba.width();
    let height = rgba.height();
    validate_image_dimensions(width, height)?;
    let pixel_bytes = (width as usize)
        .checked_mul(height as usize)
        .and_then(|n| n.checked_mul(4))
        .ok_or_else(|| "图片像素缓存溢出".to_string())?;
    let image_size_u32 =
        u32::try_from(pixel_bytes).map_err(|_| "图片体积超出 DIBV5 尺寸上限".to_string())?;
    let width_i32 = i32::try_from(width).map_err(|_| "图片宽度超出 DIBV5 上限".to_string())?;
    let height_i32 = i32::try_from(height).map_err(|_| "图片高度超出 DIBV5 上限".to_string())?;

    let mut out = Vec::with_capacity(124 + pixel_bytes);
    // BITMAPV5HEADER (124 bytes)
    out.extend_from_slice(&124u32.to_le_bytes()); // bV5Size
    out.extend_from_slice(&width_i32.to_le_bytes()); // bV5Width
    out.extend_from_slice(&height_i32.to_le_bytes()); // bV5Height (>0 = bottom-up)
    out.extend_from_slice(&1u16.to_le_bytes()); // bV5Planes
    out.extend_from_slice(&32u16.to_le_bytes()); // bV5BitCount
    out.extend_from_slice(&3u32.to_le_bytes()); // bV5Compression = BI_BITFIELDS
    out.extend_from_slice(&image_size_u32.to_le_bytes()); // bV5SizeImage
    out.extend_from_slice(&0i32.to_le_bytes()); // bV5XPelsPerMeter
    out.extend_from_slice(&0i32.to_le_bytes()); // bV5YPelsPerMeter
    out.extend_from_slice(&0u32.to_le_bytes()); // bV5ClrUsed
    out.extend_from_slice(&0u32.to_le_bytes()); // bV5ClrImportant
    out.extend_from_slice(&0x00FF_0000u32.to_le_bytes()); // bV5RedMask
    out.extend_from_slice(&0x0000_FF00u32.to_le_bytes()); // bV5GreenMask
    out.extend_from_slice(&0x0000_00FFu32.to_le_bytes()); // bV5BlueMask
    out.extend_from_slice(&0xFF00_0000u32.to_le_bytes()); // bV5AlphaMask
    out.extend_from_slice(&0x7352_4742u32.to_le_bytes()); // bV5CSType = LCS_sRGB ("sRGB")
    out.extend_from_slice(&[0u8; 36]); // bV5Endpoints (CIEXYZTRIPLE)
    out.extend_from_slice(&0u32.to_le_bytes()); // bV5GammaRed
    out.extend_from_slice(&0u32.to_le_bytes()); // bV5GammaGreen
    out.extend_from_slice(&0u32.to_le_bytes()); // bV5GammaBlue
    out.extend_from_slice(&4u32.to_le_bytes()); // bV5Intent = LCS_GM_IMAGES
    out.extend_from_slice(&0u32.to_le_bytes()); // bV5ProfileData
    out.extend_from_slice(&0u32.to_le_bytes()); // bV5ProfileSize
    out.extend_from_slice(&0u32.to_le_bytes()); // bV5Reserved
    debug_assert_eq!(out.len(), 124);

    let raw = rgba.as_raw();
    for y in (0..height as usize).rev() {
        let row_start = y * (width as usize) * 4;
        for x in 0..width as usize {
            let px = &raw[row_start + x * 4..row_start + x * 4 + 4];
            out.push(px[2]); // B
            out.push(px[1]); // G
            out.push(px[0]); // R
            out.push(px[3]); // A
        }
    }
    Ok(out)
}

/// Decodes raw encoded image bytes safely (enforcing header bounds before pixel allocation)
/// and produces `(png_bytes, dibv5_bytes, dib24_bytes)`.
pub fn prepare_clipboard_image_payloads(
    raw_bytes: &[u8],
) -> Result<(Vec<u8>, Vec<u8>, Vec<u8>), String> {
    if raw_bytes.is_empty() {
        return Err("图片内容为空，无法复制".to_string());
    }
    if raw_bytes.len() as u64 > MAX_LOCAL_MARKDOWN_IMAGE_BYTES {
        return Err(format!(
            "图片体积超限（{}），无法复制到剪贴板",
            format_byte_size(raw_bytes.len() as u64)
        ));
    }
    let detected = ImageReader::new(Cursor::new(raw_bytes))
        .with_guessed_format()
        .map_err(|err| format!("识别图片格式失败：{err}"))?
        .format()
        .ok_or_else(|| "不支持的图片格式，无法复制到剪贴板".to_string())?;
    let (w, h) = ImageReader::with_format(Cursor::new(raw_bytes), detected)
        .into_dimensions()
        .map_err(|err| format!("读取图片尺寸失败：{err}"))?;
    validate_image_dimensions(w, h)?;
    let decoded = ImageReader::with_format(Cursor::new(raw_bytes), detected)
        .decode()
        .map_err(|err| format!("解码图片失败：{err}"))?;
    let png = if detected == RasterFormat::Png {
        raw_bytes.to_vec()
    } else {
        encode_png_bytes(&decoded)?
    };
    let dibv5 = encode_win32_dibv5_32(&decoded)?;
    let dib24 = encode_win32_dib_24(&decoded)?;
    Ok((png, dibv5, dib24))
}

#[cfg(windows)]
fn write_windows_clipboard_image(
    png_bytes: &[u8],
    dibv5_bytes: &[u8],
    dib24_bytes: &[u8],
) -> Result<(), String> {
    use windows::Win32::Foundation::HANDLE;
    use windows::Win32::System::DataExchange::{
        CloseClipboard, EmptyClipboard, OpenClipboard, RegisterClipboardFormatW, SetClipboardData,
    };
    use windows::Win32::System::Memory::{GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalUnlock};
    use windows::Win32::System::Ole::{CF_DIB, CF_DIBV5};
    use windows::core::{Owned, w};

    struct ClipboardGuard;
    impl Drop for ClipboardGuard {
        fn drop(&mut self) {
            unsafe {
                let _ = CloseClipboard();
            }
        }
    }

    let mut opened = false;
    for attempt in 0..5 {
        if unsafe { OpenClipboard(None) }.is_ok() {
            opened = true;
            break;
        }
        if attempt < 4 {
            std::thread::sleep(Duration::from_millis(12));
        }
    }
    if !opened {
        return Err("系统剪贴板正被其他应用占用，请稍后重试".to_string());
    }
    let _guard = ClipboardGuard;

    unsafe {
        EmptyClipboard().map_err(|err| format!("清空剪贴板失败：{err}"))?;
    }

    unsafe fn set_bytes(format: u32, data: &[u8]) -> Result<(), String> {
        let global = unsafe {
            Owned::new(
                GlobalAlloc(GMEM_MOVEABLE, data.len())
                    .map_err(|err| format!("分配剪贴板内存失败：{err}"))?,
            )
        };
        let ptr = unsafe { GlobalLock(*global) };
        if ptr.is_null() {
            return Err("锁定剪贴板内存失败".to_string());
        }
        unsafe {
            std::ptr::copy_nonoverlapping(data.as_ptr(), ptr.cast::<u8>(), data.len());
            let _ = GlobalUnlock(*global);
        }
        let raw_handle = HANDLE((*global).0);
        unsafe {
            SetClipboardData(format, Some(raw_handle))
                .map_err(|err| format!("写入剪贴板数据失败：{err}"))?;
        }
        // System now owns the HGLOBAL memory handle after SetClipboardData succeeds.
        std::mem::forget(global);
        Ok(())
    }

    let png_fmt = unsafe { RegisterClipboardFormatW(w!("PNG")) };
    if png_fmt != 0 {
        unsafe { set_bytes(png_fmt, png_bytes)? };
    }
    unsafe {
        set_bytes(CF_DIBV5.0 as u32, dibv5_bytes)?;
        set_bytes(CF_DIB.0 as u32, dib24_bytes)?;
    }
    Ok(())
}

/// Copies encoded image bytes to the OS clipboard as a real image (`PNG` + `CF_DIBV5` + `CF_DIB`
/// on Windows so pasting into WeChat, MS Paint, Chrome/Edge, Word, etc. works natively;
/// `ClipboardItem::new_image` on macOS/Linux).
#[allow(dead_code)]
pub fn copy_image_bytes_to_clipboard(raw_bytes: &[u8], cx: &mut App) -> Result<(), String> {
    let (png, dibv5, dib24) = prepare_clipboard_image_payloads(raw_bytes)?;
    #[cfg(windows)]
    {
        let _ = cx;
        write_windows_clipboard_image(&png, &dibv5, &dib24)
    }
    #[cfg(not(windows))]
    {
        let _ = (dibv5, dib24);
        let img = Image::from_bytes(ImageFormat::Png, png);
        cx.write_to_clipboard(gpui::ClipboardItem::new_image(&img));
        Ok(())
    }
}

/// Reads an image file from `path` (enforcing bounded size) and writes it to the OS clipboard.
#[allow(dead_code)]
pub fn copy_image_path_to_clipboard(path: &Path, cx: &mut App) -> Result<(), String> {
    let meta = std::fs::metadata(path)
        .map_err(|err| format!("读取本地图片失败（{}）：{err}", path.display()))?;
    if !meta.is_file() {
        return Err("目标路径不是有效的图片文件".to_string());
    }
    if meta.len() == 0 || meta.len() > MAX_LOCAL_MARKDOWN_IMAGE_BYTES {
        return Err("图片文件为空或超过 16 MiB 上限".to_string());
    }
    let bytes = std::fs::read(path).map_err(|err| format!("读取图片字节失败：{err}"))?;
    copy_image_bytes_to_clipboard(&bytes, cx)
}

// ============================================================================
// Chat Image Lightbox State Model & Modal Overlay (WO-208)
// ============================================================================

/// Pure state transitions for [`ChatImageLightbox`] (unit-testable without a GPUI window).
#[derive(Debug, Clone, PartialEq)]
pub struct LightboxViewState {
    pub open: bool,
    pub zoom_index: usize,
    pub context_menu_pos: Option<(f32, f32)>,
}

impl Default for LightboxViewState {
    fn default() -> Self {
        Self {
            open: false,
            zoom_index: 0,
            context_menu_pos: None,
        }
    }
}

impl LightboxViewState {
    pub fn open_fresh(&mut self) {
        self.open = true;
        self.zoom_index = 0;
        self.context_menu_pos = None;
    }

    pub fn close(&mut self) {
        self.open = false;
        self.zoom_index = 0;
        self.context_menu_pos = None;
    }

    pub fn set_zoom(&mut self, zoom_index: usize) -> bool {
        let clamped = zoom_index.min(3);
        let changed = self.zoom_index != clamped || self.context_menu_pos.is_some();
        self.zoom_index = clamped;
        self.context_menu_pos = None;
        changed
    }

    pub fn open_context_menu(&mut self, x: f32, y: f32, viewport_w: f32, viewport_h: f32) {
        if !self.open {
            return;
        }
        const MENU_W: f32 = 168.0;
        const MENU_H: f32 = 46.0;
        let max_x = (viewport_w - MENU_W - 12.0).max(12.0);
        let max_y = (viewport_h - MENU_H - 12.0).max(12.0);
        self.context_menu_pos = Some((x.clamp(12.0, max_x), y.clamp(12.0, max_y)));
    }

    pub fn dismiss_context_menu(&mut self) -> bool {
        self.context_menu_pos.take().is_some()
    }

    /// Handles Escape key: closes an open context menu first, otherwise requests closing the lightbox.
    /// Returns `true` when the lightbox itself should close.
    pub fn handle_escape(&mut self) -> bool {
        if self.dismiss_context_menu() {
            false
        } else {
            self.close();
            true
        }
    }
}

/// Remote thread attachment identity for loading full-resolution original bytes over WO-208 Peer
/// RPC `read_file_bytes` inside [`ChatImageLightbox`] (`WO-211A`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RemoteImageSource {
    pub host_id: String,
    pub shared_workspace_id: String,
    pub thread_id: String,
    pub rel_path: String,
}

/// Payload used to open [`ChatImageLightbox`] from either a user `ImageAttachment` (local or
/// remote) or an assistant Markdown local image reference.
#[derive(Clone, Debug)]
pub struct ChatImageLightboxPayload {
    pub title: String,
    pub disk_path: Option<PathBuf>,
    pub remote_source: Option<RemoteImageSource>,
    pub expected_sha256: Option<String>,
    pub expected_byte_len: Option<u64>,
    pub known_dimensions: Option<(u32, u32)>,
    pub known_byte_len: Option<u64>,
    pub fallback_image: Option<Arc<Image>>,
}

impl ChatImageLightboxPayload {
    pub fn from_attachment(
        attachment: &ImageAttachment,
        disk_path: Option<PathBuf>,
        fallback_image: Option<Arc<Image>>,
    ) -> Self {
        Self {
            title: attachment.display_name(),
            disk_path,
            remote_source: None,
            expected_sha256: Some(attachment.sha256.clone()),
            expected_byte_len: Some(attachment.byte_len),
            known_dimensions: (attachment.width > 0 && attachment.height > 0)
                .then_some((attachment.width, attachment.height)),
            known_byte_len: Some(attachment.byte_len),
            fallback_image,
        }
    }

    pub fn from_remote_attachment(
        attachment: &ImageAttachment,
        remote_source: RemoteImageSource,
        fallback_image: Option<Arc<Image>>,
    ) -> Self {
        Self {
            title: attachment.display_name(),
            disk_path: None,
            remote_source: Some(remote_source),
            expected_sha256: Some(attachment.sha256.clone()),
            expected_byte_len: Some(attachment.byte_len),
            known_dimensions: (attachment.width > 0 && attachment.height > 0)
                .then_some((attachment.width, attachment.height)),
            known_byte_len: Some(attachment.byte_len),
            fallback_image,
        }
    }

    pub fn from_local_path(
        title: String,
        disk_path: PathBuf,
        known_dimensions: Option<(u32, u32)>,
        known_byte_len: Option<u64>,
        fallback_image: Option<Arc<Image>>,
    ) -> Self {
        Self {
            title,
            disk_path: Some(disk_path),
            remote_source: None,
            expected_sha256: None,
            expected_byte_len: None,
            known_dimensions,
            known_byte_len,
            fallback_image,
        }
    }
}

struct LoadedFullImage {
    image: Arc<Image>,
    raw_bytes: Arc<Vec<u8>>,
    width: u32,
    height: u32,
    byte_len: u64,
}

/// Root-level full-resolution darkroom image lightbox for in-chat user attachments and assistant
/// Markdown local images (`WO-208`).
pub struct ChatImageLightbox {
    shell: WeakEntity<WorkbenchShell>,
    state: LightboxViewState,
    title: String,
    disk_path: Option<PathBuf>,
    remote_source: Option<RemoteImageSource>,
    expected_sha256: Option<String>,
    expected_byte_len: Option<u64>,
    image: Option<Arc<Image>>,
    owns_image_asset: bool,
    raw_bytes: Option<Arc<Vec<u8>>>,
    dimensions: Option<(u32, u32)>,
    byte_len: Option<u64>,
    loading: bool,
    load_error: Option<String>,
    copied_recently: bool,
    pan: Point<Pixels>,
    drag: Option<Point<Pixels>>,
    focus: Option<FocusHandle>,
    restore_focus: Option<WeakFocusHandle>,
    load_task: Option<Task<()>>,
    copy_task: Option<Task<()>>,
    copied_reset_task: Option<Task<()>>,
}

impl ChatImageLightbox {
    pub fn new(shell: WeakEntity<WorkbenchShell>) -> Self {
        Self {
            shell,
            state: LightboxViewState::default(),
            title: String::new(),
            disk_path: None,
            remote_source: None,
            expected_sha256: None,
            expected_byte_len: None,
            image: None,
            owns_image_asset: false,
            raw_bytes: None,
            dimensions: None,
            byte_len: None,
            loading: false,
            load_error: None,
            copied_recently: false,
            pan: Default::default(),
            drag: None,
            focus: None,
            restore_focus: None,
            load_task: None,
            copy_task: None,
            copied_reset_task: None,
        }
    }

    pub fn is_open(&self) -> bool {
        self.state.open
    }

    pub fn active_image_id(&self) -> Option<u64> {
        self.state
            .open
            .then(|| self.image.as_ref().map(|img| img.id()))
            .flatten()
    }

    fn can_copy(&self) -> bool {
        can_copy_lightbox_image(
            self.load_error.is_some(),
            self.raw_bytes.is_some(),
            self.disk_path.is_some(),
        )
    }

    #[cfg(test)]
    pub(crate) fn is_loading(&self) -> bool {
        self.loading
    }

    #[cfg(test)]
    pub(crate) fn load_error(&self) -> Option<&str> {
        self.load_error.as_deref()
    }

    #[cfg(test)]
    pub(crate) fn can_copy_for_test(&self) -> bool {
        self.can_copy()
    }

    #[cfg(test)]
    pub(crate) fn has_raw_bytes(&self) -> bool {
        self.raw_bytes.is_some()
    }

    #[allow(dead_code)]
    pub fn open_image(
        &mut self,
        payload: ChatImageLightboxPayload,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.open_image_with_remote_dispatch(payload, None, window, cx);
    }

    /// Opens an image in the lightbox.
    ///
    /// When invoked from [`WorkbenchShell::open_chat_image_lightbox`], the outer shell dispatches
    /// the remote full-res fetch directly and passes `remote_dispatch` so this method NEVER
    /// re-entrantly updates `WorkbenchShell` (avoiding GPUI `double_lease_panic`, `WO-211A`).
    /// Standalone callers passing `None` fall back to a deferred `cx.defer` dispatch.
    pub fn open_image_with_remote_dispatch(
        &mut self,
        payload: ChatImageLightboxPayload,
        remote_dispatch: Option<Result<(), String>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let next_fallback_id = payload.fallback_image.as_ref().map(|img| img.id());
        if self.owns_image_asset
            && let Some(old) = self.image.take()
            && Some(old.id()) != next_fallback_id
            && !local_thumb_cache_contains_image_id(old.id())
        {
            old.remove_asset(cx);
        }
        self.state.open_fresh();
        self.title = payload.title;
        self.disk_path = payload.disk_path.clone();
        self.remote_source = payload.remote_source.clone();
        self.expected_sha256 = payload.expected_sha256.clone();
        self.expected_byte_len = payload.expected_byte_len;
        self.image = payload.fallback_image;
        self.owns_image_asset = false;
        self.raw_bytes = None;
        self.dimensions = payload.known_dimensions;
        self.byte_len = payload.known_byte_len;
        self.load_error = None;
        self.copied_recently = false;
        self.pan = Default::default();
        self.drag = None;
        self.copy_task = None;
        self.copied_reset_task = None;
        flush_deferred_local_thumb_removals(self.active_image_id(), cx);

        if self.restore_focus.is_none() {
            self.restore_focus = window.focused(cx).map(|h| h.downgrade());
        }
        let focus = self.focus.get_or_insert_with(|| cx.focus_handle()).clone();
        window.focus(&focus, cx);

        if let Some(remote) = payload.remote_source {
            self.load_task = None;
            match remote_dispatch {
                Some(Ok(())) => {
                    self.loading = true;
                }
                Some(Err(err)) => {
                    self.loading = false;
                    self.load_error = Some(err);
                }
                None => {
                    self.loading = true;
                    let shell = self.shell.clone();
                    let weak_lb = cx.entity().downgrade();
                    let expected_source = self.remote_source.clone();
                    let expected_sha256 = payload.expected_sha256;
                    let expected_byte_len = payload.expected_byte_len;
                    cx.defer(move |cx| {
                        let res = match shell.upgrade() {
                            Some(sh) => sh.update(cx, |this, _| {
                                this.request_remote_thread_attachment_bytes(
                                    remote.host_id,
                                    remote.shared_workspace_id,
                                    remote.thread_id,
                                    remote.rel_path.clone(),
                                    false,
                                    remote.rel_path,
                                    expected_sha256,
                                    expected_byte_len,
                                )
                            }),
                            None => Err("远端连接未就绪，无法加载原图".to_string()),
                        };
                        if let Err(err) = res {
                            let _ = weak_lb.update(cx, |view, cx| {
                                if view.state.open && view.remote_source == expected_source {
                                    view.loading = false;
                                    view.load_error = Some(err);
                                    cx.notify();
                                }
                            });
                        }
                    });
                }
            }
            cx.notify();
            return;
        }

        let Some(path) = payload.disk_path else {
            self.loading = false;
            self.load_error = Some("原图路径不可用".to_string());
            self.load_task = None;
            cx.notify();
            return;
        };

        self.loading = true;
        let expected_sha256 = payload.expected_sha256;
        let expected_byte_len = payload.expected_byte_len;
        let read_task = cx.background_spawn(async move {
            load_full_image_blocking(&path, expected_sha256.as_deref(), expected_byte_len)
        });
        self.load_task = Some(cx.spawn(async move |weak, cx| {
            let outcome = read_task.await;
            let _ = weak.update(cx, |view, cx| {
                view.loading = false;
                view.load_task = None;
                match outcome {
                    Ok(loaded) => {
                        let loaded_id = loaded.image.id();
                        let prev_owned = view.owns_image_asset;
                        if let Some(old) = view.image.replace(loaded.image)
                            && prev_owned
                            && old.id() != loaded_id
                            && !local_thumb_cache_contains_image_id(old.id())
                        {
                            old.remove_asset(cx);
                        }
                        view.owns_image_asset = true;
                        view.raw_bytes = Some(loaded.raw_bytes);
                        view.dimensions = Some((loaded.width, loaded.height));
                        view.byte_len = Some(loaded.byte_len);
                        view.load_error = None;
                        flush_deferred_local_thumb_removals(view.active_image_id(), cx);
                        let shell = view.shell.clone();
                        cx.defer(move |cx| {
                            if let Some(sh) = shell.upgrade() {
                                let _ = sh.update(cx, |this, cx| this.flush_remote_thumb_removals(cx));
                            }
                        });
                    }
                    Err(err) => {
                        view.load_error = Some(err);
                        view.state.dismiss_context_menu();
                    }
                }
                cx.notify();
            });
        }));
        cx.notify();
    }

    pub fn close(&mut self, cx: &mut Context<Self>) {
        self.state.close();
        self.restore_focus = None;
        self.loading = false;
        self.load_error = None;
        self.load_task = None;
        self.copy_task = None;
        self.copied_reset_task = None;
        self.copied_recently = false;
        self.raw_bytes = None;
        self.disk_path = None;
        self.remote_source = None;
        self.expected_sha256 = None;
        self.expected_byte_len = None;
        self.drag = None;
        self.pan = Default::default();
        if let Some(img) = self.image.take()
            && self.owns_image_asset
            && !local_thumb_cache_contains_image_id(img.id())
        {
            img.remove_asset(cx);
        }
        self.owns_image_asset = false;
        flush_deferred_local_thumb_removals(None, cx);
        let shell = self.shell.clone();
        cx.defer(move |cx| {
            if let Some(sh) = shell.upgrade() {
                let _ = sh.update(cx, |this, cx| this.flush_remote_thumb_removals(cx));
            }
        });
        cx.notify();
    }

    /// Receives asynchronously fetched full-resolution remote attachment bytes, verifies SHA-256
    /// & dimensions off-thread, swaps in the full-res GPUI texture, and unlocks right-click
    /// "复制图片" & `Ctrl+C` clipboard copy (`WO-211A`).
    pub fn on_remote_image_bytes_loaded(
        &mut self,
        host_id: &str,
        thread_id: &str,
        rel_path: &str,
        bytes: Option<Vec<u8>>,
        error: Option<String>,
        cx: &mut Context<Self>,
    ) {
        if !self.state.open {
            return;
        }
        let matches = self.remote_source.as_ref().is_some_and(|src| {
            src.host_id == host_id && src.thread_id == thread_id && src.rel_path == rel_path
        });
        if !matches {
            return;
        }
        let Some(raw) = bytes.filter(|b| !b.is_empty()) else {
            self.loading = false;
            self.load_task = None;
            self.load_error = Some(error.unwrap_or_else(|| "加载远端原图失败".to_string()));
            self.state.dismiss_context_menu();
            cx.notify();
            return;
        };

        let expected_sha256 = self.expected_sha256.clone();
        let expected_byte_len = self.expected_byte_len;
        let expected_source = self.remote_source.clone();
        let decode_task = cx.background_spawn(async move {
            load_full_image_from_bytes_blocking(raw, expected_sha256.as_deref(), expected_byte_len)
        });
        self.load_task = Some(cx.spawn(async move |weak, cx| {
            let outcome = decode_task.await;
            let _ = weak.update(cx, |view, cx| {
                if !view.state.open || view.remote_source != expected_source {
                    return;
                }
                view.loading = false;
                view.load_task = None;
                match outcome {
                    Ok(loaded) => {
                        let loaded_id = loaded.image.id();
                        let prev_owned = view.owns_image_asset;
                        if let Some(old) = view.image.replace(loaded.image)
                            && prev_owned
                            && old.id() != loaded_id
                            && !local_thumb_cache_contains_image_id(old.id())
                        {
                            old.remove_asset(cx);
                        }
                        view.owns_image_asset = true;
                        view.raw_bytes = Some(loaded.raw_bytes);
                        view.dimensions = Some((loaded.width, loaded.height));
                        view.byte_len = Some(loaded.byte_len);
                        view.load_error = None;
                        flush_deferred_local_thumb_removals(view.active_image_id(), cx);
                        let shell = view.shell.clone();
                        cx.defer(move |cx| {
                            if let Some(sh) = shell.upgrade() {
                                let _ = sh.update(cx, |this, cx| this.flush_remote_thumb_removals(cx));
                            }
                        });
                    }
                    Err(err) => {
                        view.load_error = Some(err);
                        view.state.dismiss_context_menu();
                    }
                }
                cx.notify();
            });
        }));
        cx.notify();
    }

    pub fn close_and_restore_focus(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let prior = self.restore_focus.take();
        self.close(cx);
        if let Some(handle) = prior.and_then(|w| w.upgrade()) {
            handle.focus(window, cx);
            true
        } else {
            false
        }
    }

    fn set_zoom(&mut self, zoom: usize, cx: &mut Context<Self>) {
        if self.state.set_zoom(zoom) || self.pan != Default::default() {
            self.pan = Default::default();
            cx.notify();
        }
    }

    fn trigger_copy_image(&mut self, cx: &mut Context<Self>) {
        self.state.dismiss_context_menu();
        let shell = self.shell.clone();

        if !self.can_copy() {
            let reason = self
                .load_error
                .as_deref()
                .map(|err| format!("原图校验或加载失败，无法复制：{err}"))
                .unwrap_or_else(|| "原图尚未加载或文件不可读，无法复制".to_string());
            if shell.upgrade().is_some() {
                cx.defer(move |cx| {
                    if let Some(sh) = shell.upgrade() {
                        sh.update(cx, |this, cx| {
                            this.show_toast(ToastTone::Error, reason, cx);
                        });
                    }
                });
            }
            cx.notify();
            return;
        }

        let raw_bytes = self.raw_bytes.clone();
        let disk_path = self.disk_path.clone();
        let expected_sha256 = self.expected_sha256.clone();
        let expected_byte_len = self.expected_byte_len;

        let prep = cx.background_spawn(async move {
            let bytes = if let Some(b) = raw_bytes {
                (*b).clone()
            } else if let Some(path) = disk_path {
                read_validated_image_file_blocking(
                    &path,
                    expected_sha256.as_deref(),
                    expected_byte_len,
                )?
                .0
            } else {
                return Err("原图不可用".to_string());
            };
            prepare_clipboard_image_payloads(&bytes)
        });

        self.copy_task = Some(cx.spawn(async move |weak, cx| {
            let prepared = prep.await;
            let _ = weak.update(cx, |view, cx| {
                view.copy_task = None;
                let write_res: Result<(), String> = match prepared {
                    Ok((png, dibv5, dib24)) => {
                        #[cfg(windows)]
                        {
                            write_windows_clipboard_image(&png, &dibv5, &dib24)
                        }
                        #[cfg(not(windows))]
                        {
                            let _ = (dibv5, dib24);
                            let img = Image::from_bytes(ImageFormat::Png, png);
                            cx.write_to_clipboard(gpui::ClipboardItem::new_image(&img));
                            Ok(())
                        }
                    }
                    Err(err) => Err(err),
                };

                match write_res {
                    Ok(()) => {
                        view.copied_recently = true;
                        view.copied_reset_task = Some(cx.spawn(async move |weak, cx| {
                            cx.background_executor()
                                .timer(Duration::from_millis(1600))
                                .await;
                            let _ = weak.update(cx, |v, cx| {
                                v.copied_recently = false;
                                v.copied_reset_task = None;
                                cx.notify();
                            });
                        }));
                        let toast_shell = view.shell.clone();
                        cx.defer(move |cx| {
                            if let Some(sh) = toast_shell.upgrade() {
                                sh.update(cx, |this, cx| {
                                    this.show_toast(
                                        ToastTone::Success,
                                        COPIED_IMAGE_TOAST_MESSAGE,
                                        cx,
                                    );
                                });
                            }
                        });
                    }
                    Err(err) => {
                        let toast_shell = view.shell.clone();
                        cx.defer(move |cx| {
                            if let Some(sh) = toast_shell.upgrade() {
                                sh.update(cx, |this, cx| {
                                    this.show_toast(
                                        ToastTone::Error,
                                        format!("复制图片失败：{err}"),
                                        cx,
                                    );
                                });
                            }
                        });
                    }
                }
                cx.notify();
            });
        }));
        cx.notify();
    }
}

fn can_copy_lightbox_image(
    has_load_error: bool,
    has_raw_bytes: bool,
    has_disk_path: bool,
) -> bool {
    !has_load_error && (has_raw_bytes || has_disk_path)
}

/// Reads and validates an image file from disk using identical size-cap, optional `expected_byte_len`,
/// and optional `expected_sha256` checks for both full-size lightbox display and clipboard copy fallback.
fn read_validated_image_file_blocking(
    path: &Path,
    expected_sha256: Option<&str>,
    expected_byte_len: Option<u64>,
) -> Result<(Vec<u8>, u64), String> {
    let meta = std::fs::metadata(path).map_err(|_| "图片文件缺失或不可读".to_string())?;
    if !meta.is_file() {
        return Err("路径不是有效的图片文件".to_string());
    }
    let size = meta.len();
    let max_cap = if expected_sha256.is_some() {
        MAX_IMAGE_ATTACHMENT_BYTES as u64
    } else {
        MAX_LOCAL_MARKDOWN_IMAGE_BYTES
    };
    if size == 0 || size > max_cap {
        return Err(format!(
            "图片体积超出预览上限（{}）",
            format_byte_size(size)
        ));
    }
    if let Some(exp_len) = expected_byte_len
        && size != exp_len
    {
        return Err("原图文件已变更或校验失败".to_string());
    }
    let bytes = std::fs::read(path).map_err(|_| "读取图片文件失败".to_string())?;
    if bytes.len() as u64 != size {
        return Err("原图文件在读取期间发生变更".to_string());
    }
    if let Some(exp_sha) = expected_sha256
        && sha256_hex(&bytes) != exp_sha
    {
        return Err("原图 SHA-256 校验未通过".to_string());
    }
    Ok((bytes, size))
}

fn load_full_image_from_bytes_blocking(
    bytes: Vec<u8>,
    expected_sha256: Option<&str>,
    expected_byte_len: Option<u64>,
) -> Result<LoadedFullImage, String> {
    let size = bytes.len() as u64;
    let max_cap = if expected_sha256.is_some() {
        MAX_IMAGE_ATTACHMENT_BYTES as u64
    } else {
        MAX_LOCAL_MARKDOWN_IMAGE_BYTES
    };
    if size == 0 || size > max_cap {
        return Err(format!(
            "图片体积超出预览上限（{}）",
            format_byte_size(size)
        ));
    }
    if let Some(exp_len) = expected_byte_len
        && size != exp_len
    {
        return Err("原图体积与元数据不一致或校验失败".to_string());
    }
    if let Some(exp_sha) = expected_sha256.map(str::trim).filter(|s| !s.is_empty())
        && !sha256_hex(&bytes).eq_ignore_ascii_case(exp_sha)
    {
        return Err("原图 SHA-256 校验未通过".to_string());
    }
    let detected = ImageReader::new(Cursor::new(&bytes))
        .with_guessed_format()
        .map_err(|_| "无法识别图片格式".to_string())?
        .format()
        .ok_or_else(|| "不支持的图片格式".to_string())?;
    let (width, height) = ImageReader::with_format(Cursor::new(&bytes), detected)
        .into_dimensions()
        .map_err(|_| "无法读取图片分辨率".to_string())?;
    if width == 0
        || height == 0
        || width > MAX_IMAGE_ATTACHMENT_DIMENSION
        || height > MAX_IMAGE_ATTACHMENT_DIMENSION
        || u64::from(width) * u64::from(height) > MAX_IMAGE_ATTACHMENT_PIXELS
    {
        return Err(format!("图片分辨率超限（{width}×{height}）"));
    }

    let (gpui_fmt, display_bytes) = match detected {
        RasterFormat::Png => (ImageFormat::Png, bytes.clone()),
        RasterFormat::Jpeg => (ImageFormat::Jpeg, bytes.clone()),
        RasterFormat::WebP => (ImageFormat::Webp, bytes.clone()),
        RasterFormat::Gif => (ImageFormat::Gif, bytes.clone()),
        RasterFormat::Bmp => {
            let decoded = ImageReader::with_format(Cursor::new(&bytes), RasterFormat::Bmp)
                .decode()
                .map_err(|_| "BMP 图片解码失败".to_string())?;
            let png = encode_png_bytes(&decoded)?;
            (ImageFormat::Png, png)
        }
        _ => return Err("暂不支持该图片格式".to_string()),
    };

    Ok(LoadedFullImage {
        image: Arc::new(Image::from_bytes(gpui_fmt, display_bytes)),
        raw_bytes: Arc::new(bytes),
        width,
        height,
        byte_len: size,
    })
}

fn load_full_image_blocking(
    path: &Path,
    expected_sha256: Option<&str>,
    expected_byte_len: Option<u64>,
) -> Result<LoadedFullImage, String> {
    let (bytes, _size) =
        read_validated_image_file_blocking(path, expected_sha256, expected_byte_len)?;
    load_full_image_from_bytes_blocking(bytes, expected_sha256, expected_byte_len)
}

impl gpui::Render for ChatImageLightbox {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if !self.state.open {
            return div().absolute().into_any_element();
        }
        let Some(focus) = self.focus.as_ref() else {
            return div().absolute().into_any_element();
        };

        let theme = cx.global::<GpuiTheme>().clone();
        let ui_px = px(theme.typo.ui_size.max(MIN_FONT_SIZE_DIP));
        let viewport = window.viewport_size();
        let vw = f32::from(viewport.width).max(360.0);
        let vh = f32::from(viewport.height).max(260.0);
        let native = 1.0 / window.scale_factor().max(0.5);

        let (nat_w, nat_h) = self
            .dimensions
            .map(|(w, h)| (w.max(1) as f32, h.max(1) as f32))
            .unwrap_or(((vw - 120.0).max(240.0), (vh - 160.0).max(180.0)));
        let fit = ((vw - 80.0).max(120.0) / nat_w).min((vh - 140.0).max(120.0) / nat_h);
        let scale = match self.state.zoom_index {
            0 => fit,
            1 => native,
            2 => 1.5 * native,
            _ => 2.0 * native,
        };
        let iw = (nat_w * scale).max(48.0);
        let ih = (nat_h * scale).max(48.0);
        let img_left = (vw - iw) / 2.0;
        let img_top = (vh - ih) / 2.0 + 24.0;

        let meta_label = match (self.dimensions, self.byte_len) {
            (Some((w, h)), Some(b)) => format!("{w} × {h} px · {}", format_byte_size(b)),
            (Some((w, h)), None) => format!("{w} × {h} px"),
            (None, Some(b)) => format_byte_size(b),
            (None, None) => "原图预览".to_string(),
        };

        let zoom_index = self.state.zoom_index;
        let copied = self.copied_recently;
        let can_copy = self.can_copy();
        let menu_pos = can_copy.then_some(self.state.context_menu_pos).flatten();

        let overlay = div()
            .id("chat-image-lightbox")
            .track_focus(focus)
            .focus_trap("chat-image-lightbox-trap", focus)
            .occlude()
            .relative()
            .w(viewport.width)
            .h(viewport.height)
            .overflow_hidden()
            .on_key_down(cx.listener(|view, ev: &KeyDownEvent, window, cx| {
                let mods = &ev.keystroke.modifiers;
                if ev.keystroke.key.eq_ignore_ascii_case("tab")
                    && !mods.control
                    && !mods.alt
                    && !mods.platform
                {
                    return;
                }
                cx.stop_propagation();
                if (mods.control || mods.platform)
                    && !mods.alt
                    && ev.keystroke.key.eq_ignore_ascii_case("c")
                {
                    view.trigger_copy_image(cx);
                    return;
                }
                match ev.keystroke.key.as_str() {
                    "escape" => {
                        if view.state.handle_escape() {
                            let _ = view.close_and_restore_focus(window, cx);
                        } else {
                            cx.notify();
                        }
                    }
                    "0" => view.set_zoom(0, cx),
                    "+" | "=" => view.set_zoom(view.state.zoom_index + 1, cx),
                    "-" => view.set_zoom(view.state.zoom_index.saturating_sub(1), cx),
                    _ => {}
                }
            }))
            .on_scroll(cx.listener(|view, ev: &ScrollEvent, _, cx| {
                cx.stop_propagation();
                let dy = ev.delta.pixel_delta(px(20.)).y;
                if dy > px(0.) {
                    view.set_zoom(view.state.zoom_index + 1, cx);
                } else if dy < px(0.) {
                    view.set_zoom(view.state.zoom_index.saturating_sub(1), cx);
                }
            }))
            .on_mouse_up(
                MouseButton::Left,
                cx.listener(|view, _, _, _| {
                    view.drag = None;
                }),
            )
            .on_mouse_move(cx.listener(move |view, e: &MouseMoveEvent, _, cx| {
                if e.pressed_button != Some(MouseButton::Left) {
                    view.drag = None;
                    return;
                }
                if let Some(from) = view.drag {
                    let mut pan = e.position - from;
                    let dx = px(((iw - vw) / 2.0 + 36.0).max(0.0));
                    let dy = px(((ih - vh) / 2.0 + 64.0).max(0.0));
                    pan.x = pan.x.clamp(-dx, dx);
                    pan.y = pan.y.clamp(-dy, dy);
                    if pan != view.pan {
                        view.pan = pan;
                        cx.notify();
                    }
                }
            }))
            // Backdrop: left-click closes context menu first, or dismisses lightbox cleanly.
            .child(
                div()
                    .id("chat-image-lightbox-backdrop")
                    .absolute()
                    .inset_0()
                    .bg(gpui::rgba(0x07080be8))
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|view, _, window, cx| {
                            cx.stop_propagation();
                            if view.state.dismiss_context_menu() {
                                cx.notify();
                            } else {
                                let _ = view.close_and_restore_focus(window, cx);
                            }
                        }),
                    )
                    .on_mouse_down(
                        MouseButton::Right,
                        cx.listener(|view, _, _, cx| {
                            cx.stop_propagation();
                            if view.state.dismiss_context_menu() {
                                cx.notify();
                            }
                        }),
                    ),
            )
            // Full-resolution image surface (left-drag to pan, right-click for Copy Image menu)
            .when_some(self.image.clone(), |el, image| {
                el.child(
                    div()
                        .id("chat-image-lightbox-canvas")
                        .absolute()
                        .left(px(img_left) + self.pan.x)
                        .top(px(img_top) + self.pan.y)
                        .w(px(iw))
                        .h(px(ih))
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(|view, e: &MouseDownEvent, _, cx| {
                                cx.stop_propagation();
                                if view.state.dismiss_context_menu() {
                                    cx.notify();
                                    return;
                                }
                                view.drag = Some(e.position - view.pan);
                            }),
                        )
                        .on_mouse_down(
                            MouseButton::Right,
                            cx.listener(move |view, e: &MouseDownEvent, _, cx| {
                                cx.stop_propagation();
                                view.drag = None;
                                if view.can_copy() {
                                    view.state.open_context_menu(
                                        f32::from(e.position.x),
                                        f32::from(e.position.y),
                                        vw,
                                        vh,
                                    );
                                } else {
                                    view.state.dismiss_context_menu();
                                }
                                cx.notify();
                            }),
                        )
                        .child(
                            img(image)
                                .w(px(iw))
                                .h(px(ih))
                                .object_fit(ObjectFit::Contain),
                        ),
                )
            })
            // Loading or error placeholder when no image bitmap is available
            .when(self.image.is_none(), |el| {
                let status_text = if self.loading {
                    "正在加载高清原图…".to_string()
                } else {
                    self.load_error
                        .clone()
                        .unwrap_or_else(|| "原图缺失或无法解码".to_string())
                };
                el.child(
                    div()
                        .absolute()
                        .top(px(vh / 2.0 - 12.0))
                        .w_full()
                        .flex()
                        .justify_center()
                        .text_size(ui_px)
                        .text_color(gpui::rgb(0xededef))
                        .child(status_text),
                )
            })
            // Top floating header bar (filename/dimensions + zoom controls + Copy Image + Close)
            .child(
                div()
                    .absolute()
                    .top(px(16.))
                    .left(px(20.))
                    .right(px(20.))
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(px(12.))
                    .child(
                        div()
                            .max_w(px(420.))
                            .px(px(12.))
                            .py(px(7.))
                            .rounded(theme.r_md)
                            .bg(theme.raised)
                            .border_1()
                            .border_color(theme.line_strong)
                            .shadow(theme.sh_floating.clone())
                            .flex()
                            .flex_col()
                            .gap(px(2.))
                            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                            .child(
                                div()
                                    .text_size(ui_px)
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(theme.text)
                                    .truncate()
                                    .child(self.title.clone()),
                            )
                            .child(
                                div()
                                    .font(theme.fonts.mono_font.clone())
                                    .text_size(px(theme.typo.caption_size))
                                    .text_color(theme.text_muted)
                                    .truncate()
                                    .child(meta_label),
                            ),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(4.))
                            .bg(theme.raised)
                            .border_1()
                            .border_color(theme.line_strong)
                            .rounded(theme.r_md)
                            .p(px(4.))
                            .shadow(theme.sh_floating.clone())
                            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                            .children(["适配", "100%", "150%", "200%"].into_iter().enumerate().map(
                                |(i, label)| {
                                    let active = i == zoom_index;
                                    div()
                                        .id(("chat-image-lightbox-zoom", i))
                                        .cursor_pointer()
                                        .rounded(theme.r_control)
                                        .px(px(9.))
                                        .py(px(5.))
                                        .text_size(ui_px)
                                        .text_color(if active {
                                            theme.text
                                        } else {
                                            theme.text_muted
                                        })
                                        .when(active, |el| el.bg(theme.active))
                                        .hover(|s| s.bg(theme.hover))
                                        .on_mouse_down(MouseButton::Left, |_, _, cx| {
                                            cx.stop_propagation()
                                        })
                                        .on_click(cx.listener(move |view, _, _, cx| {
                                            cx.stop_propagation();
                                            view.set_zoom(i, cx);
                                        }))
                                        .child(label)
                                },
                            ))
                            .when(can_copy, |bar| {
                                bar.child(
                                    div()
                                        .id("chat-image-lightbox-copy-btn")
                                        .cursor_pointer()
                                        .rounded(theme.r_control)
                                        .px(px(10.))
                                        .py(px(5.))
                                        .bg(if copied {
                                            theme.signal_success.opacity(0.14)
                                        } else {
                                            theme.panel
                                        })
                                        .border_1()
                                        .border_color(if copied {
                                            theme.signal_success.opacity(0.45)
                                        } else {
                                            theme.line
                                        })
                                        .hover(|s| s.bg(theme.hover))
                                        .flex()
                                        .items_center()
                                        .gap(px(5.))
                                        .on_mouse_down(MouseButton::Left, |_, _, cx| {
                                            cx.stop_propagation()
                                        })
                                        .on_click(cx.listener(|view, _, _, cx| {
                                            cx.stop_propagation();
                                            view.trigger_copy_image(cx);
                                        }))
                                        .child(
                                            svg()
                                                .path(if copied {
                                                    IconName::Check.path()
                                                } else {
                                                    IconName::Copy.path()
                                                })
                                                .size(px(14.))
                                                .text_color(if copied {
                                                    theme.good_ink
                                                } else {
                                                    theme.text_muted
                                                }),
                                        )
                                        .child(
                                            div()
                                                .text_size(ui_px)
                                                .text_color(if copied {
                                                    theme.good_ink
                                                } else {
                                                    theme.text
                                                })
                                                .child(if copied { "已复制" } else { "复制图片" }),
                                        ),
                                )
                            })
                            .child(
                                div()
                                    .id("chat-image-lightbox-close")
                                    .cursor_pointer()
                                    .rounded(theme.r_control)
                                    .px(px(10.))
                                    .py(px(5.))
                                    .hover(|s| s.bg(theme.hover))
                                    .flex()
                                    .items_center()
                                    .gap(px(4.))
                                    .on_mouse_down(MouseButton::Left, |_, _, cx| {
                                        cx.stop_propagation()
                                    })
                                    .on_click(cx.listener(|view, _, window, cx| {
                                        cx.stop_propagation();
                                        let _ = view.close_and_restore_focus(window, cx);
                                    }))
                                    .child(
                                        svg()
                                            .path(IconName::X.path())
                                            .size(px(14.))
                                            .text_color(theme.text_muted),
                                    )
                                    .child(
                                        div()
                                            .text_size(ui_px)
                                            .text_color(theme.text)
                                            .child("关闭 · Esc"),
                                    ),
                            ),
                    ),
            )
            // Subtle bottom hint badge
            .when(self.image.is_some(), |el| {
                el.child(
                    div()
                        .absolute()
                        .bottom(px(16.))
                        .w_full()
                        .flex()
                        .justify_center()
                        .child(
                            div()
                                .px(px(12.))
                                .py(px(5.))
                                .rounded(theme.r_chip)
                                .bg(theme.raised.opacity(0.90))
                                .border_1()
                                .border_color(theme.line)
                                .text_size(px(theme.typo.caption_size))
                                .text_color(theme.text_muted)
                                .child("右键图片可复制 · 滚轮缩放 · 点击背景或按 Esc 关闭"),
                        ),
                )
            })
            // Floating right-click context menu at cursor with "复制图片"
            .when_some(menu_pos, |el, (mx, my)| {
                el.child(
                    div()
                        .id("chat-image-lightbox-context-menu")
                        .absolute()
                        .left(px(mx))
                        .top(px(my))
                        .w(px(164.))
                        .p(px(5.))
                        .rounded(theme.r_md)
                        .bg(theme.floating)
                        .border_1()
                        .border_color(theme.line_strong)
                        .shadow(theme.sh_floating.clone())
                        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                        .on_mouse_down(MouseButton::Right, |_, _, cx| cx.stop_propagation())
                        .child(
                            div()
                                .id("chat-image-context-copy")
                                .w_full()
                                .px(px(10.))
                                .py(px(7.))
                                .rounded(theme.r_control)
                                .cursor_pointer()
                                .hover(|s| s.bg(theme.hover))
                                .active(|s| s.bg(theme.active))
                                .flex()
                                .items_center()
                                .gap(px(8.))
                                .on_click(cx.listener(|view, _, _, cx| {
                                    cx.stop_propagation();
                                    view.trigger_copy_image(cx);
                                }))
                                .child(
                                    svg()
                                        .path(IconName::Copy.path())
                                        .size(px(15.))
                                        .text_color(theme.text_muted),
                                )
                                .child(
                                    div()
                                        .text_size(ui_px)
                                        .text_color(theme.text)
                                        .child("复制图片"),
                                ),
                        ),
                )
            });

        gpui::deferred(
            gpui::anchored()
                .position(point(px(0.), px(0.)))
                .child(overlay),
        )
        .with_priority(5)
        .into_any_element()
    }
}

// ============================================================================
// Markdown Local Image Plugins (Block + Inline) for Assistant Transcripts
// ============================================================================

#[derive(Debug, Clone)]
struct ParsedLocalImageRef {
    alt: String,
    url: String,
}

#[derive(Debug, Clone)]
struct ParsedLocalImageGroup {
    images: Vec<ParsedLocalImageRef>,
}

fn render_single_local_markdown_image(
    key_prefix: &str,
    idx: usize,
    image_ref: &ParsedLocalImageRef,
    max_w: f32,
    max_h: f32,
    shell: &Option<WeakEntity<WorkbenchShell>>,
    cx: &mut App,
) -> gpui::AnyElement {
    let theme = cx.global::<GpuiTheme>().clone();
    let ui_px = px(theme.typo.ui_size.max(MIN_FONT_SIZE_DIP));
    let (workspace_root, active_lightbox_image_id): (Option<PathBuf>, Option<u64>) = shell
        .as_ref()
        .and_then(WeakEntity::upgrade)
        .map(|sh| {
            let s = sh.read(cx);
            let root = if s.store().is_remote_composer_target() {
                None
            } else {
                s.eligible_local_files_root().map(PathBuf::from)
            };
            let lb_img_id = s.active_chat_image_lightbox_image_id(cx);
            (root, lb_img_id)
        })
        .unwrap_or((None, None));

    let resolved_path = resolve_local_markdown_image_path(&image_ref.url, workspace_root.as_deref());
    let title = friendly_image_title(&image_ref.alt, &image_ref.url, resolved_path.as_deref());
    let cached = resolved_path
        .as_deref()
        .and_then(|p| load_local_image_thumb_cached(p, active_lightbox_image_id, cx));

    if let (Some(disk_path), Some(thumb)) = (resolved_path, cached) {
        let (disp_w, disp_h) =
            compute_aspect_thumbnail_size(thumb.width, thumb.height, max_w, max_h);
        let tooltip_text = format!(
            "{title} · {}×{} · {}（点击查看大图）",
            thumb.width,
            thumb.height,
            format_byte_size(thumb.byte_len)
        );
        let open_shell = shell.clone();
        let payload = ChatImageLightboxPayload::from_local_path(
            title.clone(),
            disk_path,
            Some((thumb.width, thumb.height)),
            Some(thumb.byte_len),
            Some(thumb.image.clone()),
        );

        return div()
            .id(ElementId::Name(SharedString::from(format!(
                "{key_prefix}-thumb-{idx}"
            ))))
            .cursor_pointer()
            .rounded(theme.r_md)
            .bg(theme.inset)
            .border_1()
            .border_color(theme.line)
            .hover(|s| s.border_color(theme.brand.opacity(0.55)))
            .overflow_hidden()
            .tooltip(move |window, cx| Tooltip::new(tooltip_text.clone()).build(window, cx))
            .on_mouse_down(MouseButton::Left, |_, _, cx| {
                GlobalState::suppress_text_selection(cx);
                cx.stop_propagation();
            })
            .on_click(move |_, window, cx| {
                cx.stop_propagation();
                if let Some(sh) = open_shell.as_ref().and_then(WeakEntity::upgrade) {
                    sh.update(cx, |this, cx| {
                        this.open_chat_image_lightbox(payload.clone(), window, cx);
                    });
                }
            })
            .child(
                img(thumb.image)
                    .w(px(disp_w))
                    .h(px(disp_h))
                    .object_fit(ObjectFit::Contain),
            )
            .into_any_element();
    }

    // Graceful fallback link when the local image file is missing or unreadable.
    let link_shell = shell.clone();
    let link_url = image_ref.url.clone();
    let fallback_label = if !image_ref.alt.trim().is_empty() && image_ref.alt.trim() != title {
        format!("{} ({title})", image_ref.alt.trim())
    } else {
        title
    };
    let tooltip_url = image_ref.url.clone();
    div()
        .id(ElementId::Name(SharedString::from(format!(
            "{key_prefix}-fallback-{idx}"
        ))))
        .flex()
        .items_center()
        .gap(px(5.))
        .px(px(8.))
        .py(px(3.))
        .rounded(theme.r_chip)
        .bg(theme.inset)
        .border_1()
        .border_color(theme.line)
        .cursor_pointer()
        .hover(|s| s.bg(theme.hover).border_color(theme.line_strong))
        .tooltip(move |window, cx| Tooltip::new(tooltip_url.clone()).build(window, cx))
        .on_mouse_down(MouseButton::Left, |_, _, cx| {
            GlobalState::suppress_text_selection(cx);
            cx.stop_propagation();
        })
        .on_click(move |_, window, cx| {
            cx.stop_propagation();
            if let Some(sh) = link_shell.as_ref().and_then(WeakEntity::upgrade) {
                sh.update(cx, |this, cx| {
                    this.open_transcript_link(&link_url, true, window, cx);
                });
            }
        })
        .child(
            svg()
                .path(IconName::Image.path())
                .size(px(14.))
                .flex_shrink_0()
                .text_color(theme.text_muted),
        )
        .child(
            div()
                .text_size(ui_px)
                .text_color(theme.accent_ink)
                .child(fallback_label),
        )
        .into_any_element()
}

/// Block plugin for standalone paragraphs consisting purely of local Markdown images
/// (`![alt](file:///...)` / `![alt](docs/foo.png)`).
pub struct LocalImageBlockPlugin {
    pub item_id: String,
    pub shell: Option<WeakEntity<WorkbenchShell>>,
}

impl MarkdownPlugin for LocalImageBlockPlugin {
    fn is_block(&self) -> bool {
        true
    }

    fn name(&self) -> &str {
        WORKBENCH_LOCAL_IMAGE_BLOCK_NAME
    }

    fn parse(
        &self,
        node: &mdast::Node,
        parse_cx: &MarkdownParseContext<'_>,
    ) -> Option<MarkdownNode> {
        let mdast::Node::Paragraph(para) = node else {
            return None;
        };
        if para.children.is_empty() {
            return None;
        }
        let mut images = Vec::new();
        for child in &para.children {
            match child {
                mdast::Node::Image(img) if is_local_markdown_image_url(&img.url) => {
                    images.push(ParsedLocalImageRef {
                        alt: img.alt.clone(),
                        url: img.url.clone(),
                    });
                }
                mdast::Node::Text(t) if t.value.trim().is_empty() => {}
                mdast::Node::Break(_) => {}
                _ => return None,
            }
        }
        if images.is_empty() {
            return None;
        }
        let plain_text = images
            .iter()
            .map(|i| {
                if !i.alt.trim().is_empty() {
                    i.alt.trim().to_string()
                } else {
                    friendly_image_title(&i.alt, &i.url, None)
                }
            })
            .collect::<Vec<_>>()
            .join(" ");
        let raw_md = parse_cx
            .node_source(node)
            .map(ToString::to_string)
            .unwrap_or_else(|| {
                images
                    .iter()
                    .map(|i| format!("![{}]({})", i.alt, i.url))
                    .collect::<Vec<_>>()
                    .join(" ")
            });
        Some(
            MarkdownNode::new(
                WORKBENCH_LOCAL_IMAGE_BLOCK_NAME,
                ParsedLocalImageGroup { images },
            )
            .text(plain_text)
            .markdown(raw_md),
        )
    }

    fn render(&self, node: &MarkdownNode, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        let Some(group) = node.data::<ParsedLocalImageGroup>() else {
            return div().into_any_element();
        };
        let span_key = node.source_range().map(|r| r.start as u64).unwrap_or(0);
        let key_prefix = format!("md-local-img-blk-{}-{span_key}", self.item_id);
        let (max_w, max_h) = if group.images.len() == 1 {
            (220.0, 180.0)
        } else {
            (172.0, 140.0)
        };

        div()
            .id(ElementId::Name(SharedString::from(key_prefix.clone())))
            .w_full()
            .py(px(4.))
            .flex()
            .flex_row()
            .flex_wrap()
            .items_start()
            .gap(px(8.))
            .children(group.images.iter().enumerate().map(|(idx, img_ref)| {
                render_single_local_markdown_image(
                    &key_prefix,
                    idx,
                    img_ref,
                    max_w,
                    max_h,
                    &self.shell,
                    cx,
                )
            }))
            .into_any_element()
    }
}

/// Inline plugin for local Markdown images embedded inside mixed prose paragraphs.
pub struct LocalImageInlinePlugin {
    pub item_id: String,
    pub shell: Option<WeakEntity<WorkbenchShell>>,
}

impl MarkdownPlugin for LocalImageInlinePlugin {
    fn is_block(&self) -> bool {
        false
    }

    fn name(&self) -> &str {
        WORKBENCH_LOCAL_IMAGE_INLINE_NAME
    }

    fn parse(
        &self,
        node: &mdast::Node,
        parse_cx: &MarkdownParseContext<'_>,
    ) -> Option<MarkdownNode> {
        let mdast::Node::Image(img) = node else {
            return None;
        };
        if !is_local_markdown_image_url(&img.url) {
            return None;
        }
        let plain = if !img.alt.trim().is_empty() {
            img.alt.trim().to_string()
        } else {
            friendly_image_title(&img.alt, &img.url, None)
        };
        let raw_md = parse_cx
            .node_source(node)
            .map(ToString::to_string)
            .unwrap_or_else(|| format!("![{}]({})", img.alt, img.url));
        Some(
            MarkdownNode::new(
                WORKBENCH_LOCAL_IMAGE_INLINE_NAME,
                ParsedLocalImageRef {
                    alt: img.alt.clone(),
                    url: img.url.clone(),
                },
            )
            .text(plain)
            .markdown(raw_md),
        )
    }

    fn render(&self, node: &MarkdownNode, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        let Some(img_ref) = node.data::<ParsedLocalImageRef>() else {
            return div().into_any_element();
        };
        let span_key = node.source_range().map(|r| r.start as u64).unwrap_or(0);
        let key_prefix = format!("md-local-img-inl-{}-{span_key}", self.item_id);
        render_single_local_markdown_image(&key_prefix, 0, img_ref, 200.0, 160.0, &self.shell, cx)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::{Rgba, RgbaImage};

    #[test]
    fn wo208_local_markdown_image_url_extraction_and_path_resolution() {
        let md = "查看架构图 ![arch](file:///C:/repo/docs/arch.png) 以及相对路径 ![shot](assets/ui.webp) 和外链 ![web](https://example.com/a.png) 和普通文档 [readme](README.md)。";
        let extracted = extract_local_markdown_image_urls(md);
        assert_eq!(
            extracted,
            vec![
                ("arch".to_string(), "file:///C:/repo/docs/arch.png".to_string()),
                ("shot".to_string(), "assets/ui.webp".to_string()),
            ]
        );

        let root = PathBuf::from(if cfg!(windows) {
            r"C:\workspace\project"
        } else {
            "/workspace/project"
        });
        assert!(resolve_local_markdown_image_path("https://a.com/x.png", Some(&root)).is_none());
        assert!(resolve_local_markdown_image_path("data:image/png;base64,abc", Some(&root)).is_none());
        assert!(resolve_local_markdown_image_path("../secret.png", Some(&root)).is_none());
        assert!(resolve_local_markdown_image_path("docs/readme.md", Some(&root)).is_none());

        let rel = resolve_local_markdown_image_path("assets/ui.webp", Some(&root))
            .expect("relative image inside workspace must resolve");
        assert_eq!(rel, root.join("assets").join("ui.webp"));

        let file_url = if cfg!(windows) {
            "file:///C:/Users/demo/screen%201.png"
        } else {
            "file:///tmp/screen%201.png"
        };
        let abs = resolve_local_markdown_image_path(file_url, None)
            .expect("file:/// image URL must resolve");
        assert!(abs.to_string_lossy().contains("screen 1.png"));
    }

    #[test]
    fn wo208_clipboard_dib_and_dibv5_encoding_and_alpha_compositing() {
        // 2x2 RGBA image: top-left red opaque, top-right transparent (should composite white in CF_DIB),
        // bottom-left green opaque, bottom-right blue 50% alpha.
        let mut rgba = RgbaImage::new(2, 2);
        rgba.put_pixel(0, 0, Rgba([255, 0, 0, 255]));
        rgba.put_pixel(1, 0, Rgba([0, 0, 0, 0]));
        rgba.put_pixel(0, 1, Rgba([0, 255, 0, 255]));
        rgba.put_pixel(1, 1, Rgba([0, 0, 255, 128]));
        let dyn_img = DynamicImage::ImageRgba8(rgba);

        let png = encode_png_bytes(&dyn_img).expect("encode png");
        assert!(png.starts_with(b"\x89PNG\r\n\x1a\n"));

        let dib24 = encode_win32_dib_24(&dyn_img).expect("encode CF_DIB 24bpp");
        // 40-byte header + 2 rows * 8 bytes (2 pixels * 3 = 6, padded to 8)
        assert_eq!(dib24.len(), 40 + 16);
        assert_eq!(u32::from_le_bytes(dib24[0..4].try_into().unwrap()), 40);
        assert_eq!(i32::from_le_bytes(dib24[4..8].try_into().unwrap()), 2);
        assert_eq!(i32::from_le_bytes(dib24[8..12].try_into().unwrap()), 2);
        assert_eq!(u16::from_le_bytes(dib24[14..16].try_into().unwrap()), 24);
        // Bottom row (y=1) comes first in bottom-up DIB: (0,1) green => BGR(0,255,0)
        assert_eq!(&dib24[40..43], &[0, 255, 0]);
        // Top row (y=0) comes second: (0,0) red => BGR(0,0,255); (1,0) transparent => white(255,255,255)
        assert_eq!(&dib24[48..51], &[0, 0, 255]);
        assert_eq!(&dib24[51..54], &[255, 255, 255]);

        let dibv5 = encode_win32_dibv5_32(&dyn_img).expect("encode CF_DIBV5 32bpp");
        assert_eq!(dibv5.len(), 124 + 16);
        assert_eq!(u32::from_le_bytes(dibv5[0..4].try_into().unwrap()), 124);
        assert_eq!(u16::from_le_bytes(dibv5[14..16].try_into().unwrap()), 32);
        // Top-right pixel (1,0) preserves full alpha = 0 in CF_DIBV5
        assert_eq!(&dibv5[124 + 12..124 + 16], &[0, 0, 0, 0]);
    }

    #[test]
    fn wo208_lightbox_state_transitions_and_aspect_sizing() {
        let mut st = LightboxViewState::default();
        assert!(!st.open);

        st.open_fresh();
        assert!(st.open);
        assert_eq!(st.zoom_index, 0);
        assert!(st.context_menu_pos.is_none());

        // Right-click menu coordinates are clamped inside viewport bounds.
        st.open_context_menu(1200.0, 900.0, 1280.0, 720.0);
        let (mx, my) = st.context_menu_pos.expect("menu opened");
        assert!(mx <= 1280.0 - 168.0 - 12.0 + 0.1);
        assert!(my <= 720.0 - 46.0 - 12.0 + 0.1);

        // First Esc closes context menu without closing lightbox.
        assert!(!st.handle_escape());
        assert!(st.open);
        assert!(st.context_menu_pos.is_none());

        // Zoom changes clamp at 3 and clear any menu.
        st.open_context_menu(200.0, 200.0, 1280.0, 720.0);
        assert!(st.set_zoom(99));
        assert_eq!(st.zoom_index, 3);
        assert!(st.context_menu_pos.is_none());

        // Second Esc closes lightbox.
        assert!(st.handle_escape());
        assert!(!st.open);

        // Aspect ratio sizing stays bounded within 220x180.
        let (w_wide, h_wide) = compute_aspect_thumbnail_size(1920, 1080, 220.0, 180.0);
        assert_eq!((w_wide, h_wide), (220.0, 124.0));
        let (w_tall, h_tall) = compute_aspect_thumbnail_size(600, 1200, 220.0, 180.0);
        assert_eq!((w_tall, h_tall), (90.0, 180.0));
    }

    #[test]
    fn wo208_copy_guard_and_disk_fallback_sha256_validation() {
        assert!(!can_copy_lightbox_image(true, false, true));
        assert!(!can_copy_lightbox_image(true, true, true));
        assert!(!can_copy_lightbox_image(false, false, false));
        assert!(can_copy_lightbox_image(false, true, false));
        assert!(can_copy_lightbox_image(false, false, true));

        let temp_dir = std::env::temp_dir().join(format!(
            "wo208_validate_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        std::fs::create_dir_all(&temp_dir).expect("create temp dir");
        let img_path = temp_dir.join("sample.png");
        let mut rgba = RgbaImage::new(2, 2);
        rgba.put_pixel(0, 0, Rgba([10, 20, 30, 255]));
        let png = encode_png_bytes(&DynamicImage::ImageRgba8(rgba)).expect("encode png");
        std::fs::write(&img_path, &png).expect("write png");

        let expected_sha = sha256_hex(&png);
        let expected_len = png.len() as u64;

        let (read_bytes, read_len) = read_validated_image_file_blocking(
            &img_path,
            Some(expected_sha.as_str()),
            Some(expected_len),
        )
        .expect("matching sha256 + byte_len must pass");
        assert_eq!(read_bytes, png);
        assert_eq!(read_len, expected_len);

        // Mismatched byte_len must be rejected.
        let len_err = read_validated_image_file_blocking(
            &img_path,
            Some(expected_sha.as_str()),
            Some(expected_len + 1),
        )
        .expect_err("wrong byte_len must fail");
        assert!(len_err.contains("校验") || len_err.contains("变更"));

        // Mismatched sha256 (tampered content of identical length) must be rejected.
        let sha_err = read_validated_image_file_blocking(
            &img_path,
            Some("0000000000000000000000000000000000000000000000000000000000000000"),
            Some(expected_len),
        )
        .expect_err("wrong sha256 must fail");
        assert!(sha_err.contains("SHA-256"));

        let _ = std::fs::remove_dir_all(&temp_dir);
    }

    #[test]
    fn wo208_local_thumb_cache_eviction_and_deferred_lightbox_protection() {
        let temp_dir = std::env::temp_dir().join(format!(
            "wo208_thumb_evict_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        std::fs::create_dir_all(&temp_dir).expect("create temp dir");

        let write_unique_png = |name: &str, r: u8| -> PathBuf {
            let p = temp_dir.join(name);
            let mut rgba = RgbaImage::new(4, 4);
            rgba.put_pixel(0, 0, Rgba([r, 128, 64, 255]));
            let bytes = encode_png_bytes(&DynamicImage::ImageRgba8(rgba)).expect("encode png");
            std::fs::write(&p, bytes).expect("write png");
            p
        };

        let p1 = write_unique_png("a.png", 10);
        let p2 = write_unique_png("b.png", 90);
        let p3 = write_unique_png("c.png", 200);

        let mut cache = LocalThumbCache::new_with_capacity(2);
        let (t1, ev1) = cache.get_or_load(&p1);
        let id1 = t1.expect("load p1").image.id();
        assert!(ev1.is_empty());

        let (t2, ev2) = cache.get_or_load(&p2);
        let id2 = t2.expect("load p2").image.id();
        assert!(ev2.is_empty());
        assert_ne!(id1, id2);

        // Loading p3 must evict LRU p1 and return its Arc<Image> for GPUI remove_asset.
        let (t3, ev3) = cache.get_or_load(&p3);
        let id3 = t3.expect("load p3").image.id();
        assert_eq!(ev3.len(), 1);
        assert_eq!(ev3[0].id(), id1);

        // Deferring p1 while active lightbox displays id1 keeps it protected until lightbox clears.
        cache.defer_removal(ev3[0].clone());
        assert!(cache.take_deferred_removals(Some(id1)).is_empty());
        let released = cache.take_deferred_removals(None);
        assert_eq!(released.len(), 1);
        assert_eq!(released[0].id(), id1);

        // Clearing cache returns remaining cached images (p2, p3) for GPUI remove_asset.
        let cleared = cache.clear();
        let cleared_ids: std::collections::HashSet<u64> =
            cleared.into_iter().map(|img| img.id()).collect();
        assert_eq!(cleared_ids.len(), 2);
        assert!(cleared_ids.contains(&id2));
        assert!(cleared_ids.contains(&id3));

        let _ = std::fs::remove_dir_all(&temp_dir);
    }
}
