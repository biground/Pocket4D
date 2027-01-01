//! Pure-Rust rich Markdown rendering extensions (`WO-163`):
//! - Native ` ```mermaid ` diagram rendering (`mermaid-rs-renderer` + `resvg` 2x HiDPI BGRA + system CJK fonts);
//! - Native ` ```svg ` vector code-block rendering sharing the same hardened `resvg` + LRU + lightbox pipeline;
//! - GitHub Callouts / Alerts (`> [!NOTE]` / `[!TIP]` / `[!IMPORTANT]` / `[!WARNING]` / `[!CAUTION]`) via
//!   `gpui-base` `block_surface` plus titled/nested fallback, never interfering with ordinary blockquotes or
//!   `WO-161` blockquote LaTeX math (`> $$\n> x^2\n> $$`);
//! - Markdown footnote protection (`[^1]` / `[^1]: ...`) preventing silent drops for both paired footnotes
//!   (preserved natively by `gpui-base`) and unreferenced/standalone footnote definitions;
//! - ` ```diff ` / ` ```patch ` semantic line tinting (`+` green, `-` red, `@@` hunk accent) with monospace
//!   horizontal scroll and one-click patch copy.
//!
//! All newly rendered UI chrome strictly respects `wo_003` (`>= 15px` font size floor) and preserves
//! `WO-050` bidirectional selection/annotation byte offsets and `WO-161` LaTeX math & streaming `push_str`.

use std::collections::{HashMap, HashSet};
use std::ops::Range;
use std::sync::{Arc, Mutex, OnceLock};

use gpui::{
    App, AppContext as _, ClipboardItem, Context, Div, ElementId, Entity, FocusHandle, FontWeight,
    Hsla, InteractiveElement, IntoElement, KeyDownEvent, MouseButton, ObjectFit, ParentElement,
    Render, RenderImage, ScrollHandle, SharedString, StatefulInteractiveElement, Styled,
    StyledImage as _, WeakEntity, WeakFocusHandle, Window, div, img, point,
    prelude::FluentBuilder as _, px, svg, swap_rgba_pa_to_bgra,
};
use gpui_base::{
    FocusTrapElement as _, GlobalState, Scrollbar, ScrollbarAxis, ScrollbarHandle as _,
    ScrollbarMode, text::markdown_ast as mdast,
};
use gpui_component::text::{
    MarkdownExtensions, MarkdownNode, MarkdownParseContext, MarkdownPlugin, TextView, TextViewState,
};
use gpui_component::tooltip::Tooltip;
use gpui_kit_assets::IconName;
use mermaid_rs_renderer::{LayoutConfig, RenderOptions, Theme as MermaidTheme};
use resvg::{tiny_skia, usvg};
use workbench_core::theme::{MIN_FONT_SIZE_DIP, ThemeMode};

use crate::layout::WorkbenchShell;
use crate::theme::GpuiTheme;
use crate::thread::{math, table};

/// Stable custom block name for native Mermaid / SVG rendered diagram cards.
pub const WORKBENCH_DIAGRAM_BLOCK_NAME: &str = "workbench-diagram";

/// Stable custom block name for fallback titled/nested GitHub Callout blockquotes.
pub const WORKBENCH_CALLOUT_BLOCK_NAME: &str = "workbench-callout";

/// Stable custom block name for standalone `mdast::Node::FootnoteDefinition` nodes.
pub const WORKBENCH_FOOTNOTE_DEF_BLOCK_NAME: &str = "workbench-footnote-def";

/// Stable custom block name for semantically colored `diff` / `patch` fenced blocks.
pub const WORKBENCH_DIFF_BLOCK_NAME: &str = "workbench-diff";

/// Base parser revision namespace for WO-163 rich Markdown extension combinations.
pub const WORKBENCH_RICH_PARSER_REVISION_BASE: u64 = 163;

/// Default bounded LRU cache capacity for rasterized Mermaid & SVG diagrams.
pub const DEFAULT_DIAGRAM_CACHE_CAPACITY: usize = 64;

/// 2x HiDPI rasterization scale for crisp diagram & SVG output on HiDPI displays.
pub const DIAGRAM_HIDPI_SCALE: f32 = 2.0;

/// Maximum accepted raw Mermaid/SVG source payload size (64 KiB) to bound memory & CPU.
pub const MAX_DIAGRAM_SOURCE_BYTES: usize = 64 * 1024;

/// Maximum generated SVG byte size accepted from `mermaid-rs-renderer` before rasterization.
const MAX_GENERATED_MERMAID_SVG_BYTES: usize = 4 * 1024 * 1024;

/// Hard cap on any single rasterized texture dimension (width or height in device pixels).
pub const MAX_DIAGRAM_TEXTURE_DIM_PX: u32 = 4096;

/// Hard cap on total rasterized pixel count (8M pixels ≈ 32 MiB BGRA).
pub const MAX_DIAGRAM_TEXTURE_PIXELS: u64 = 8_000_000;

/// Maximum declared SVG logical width/height accepted for raw user ` ```svg ` blocks.
pub const MAX_SVG_DECLARED_DIM_PX: f32 = 16_384.0;

/// Maximum declared SVG logical area (`width * height`) accepted for raw user ` ```svg ` blocks.
pub const MAX_SVG_DECLARED_AREA: f32 = 64_000_000.0;

/// Maximum diff line count rendered by the custom semantic diff card (larger diffs fall back
/// cleanly to `gpui-base`'s native code block to keep layout latency bounded).
const MAX_CUSTOM_DIFF_LINES: usize = 2000;

const MAX_PENDING_DIAGRAM_GPU_DROPS: usize = 64;

// ============================================================================
// Fast-Path Detectors (zero allocation on plain-prose messages)
// ============================================================================

/// Fast-path check for whether `text` may contain a ` ```mermaid ` or ` ```svg ` block.
pub fn may_contain_diagram_block(text: &str) -> bool {
    if !text.contains("```") && !text.contains("~~~") {
        return false;
    }
    contains_ascii_case_insensitive(text, "mermaid") || contains_ascii_case_insensitive(text, "svg")
}

/// Fast-path check for whether `text` may contain a ` ```diff ` or ` ```patch ` block.
pub fn may_contain_diff_block(text: &str) -> bool {
    if !text.contains("```") && !text.contains("~~~") {
        return false;
    }
    contains_ascii_case_insensitive(text, "diff") || contains_ascii_case_insensitive(text, "patch")
}

/// Fast-path check for whether `text` may contain a GitHub Callout / Alert (`> [!NOTE]` etc.).
pub fn may_contain_github_callout(text: &str) -> bool {
    text.contains("[!")
}

/// Fast-path check for whether `text` may contain Markdown footnotes (`[^1]` / `[^1]: ...`).
pub fn may_contain_footnote(text: &str) -> bool {
    text.contains("[^")
}

/// Combined fast-path gate determining whether WO-163 / WO-208 rich Markdown plugins should be attached.
pub fn may_contain_rich_markdown(text: &str) -> bool {
    may_contain_diagram_block(text)
        || may_contain_diff_block(text)
        || may_contain_github_callout(text)
        || may_contain_footnote(text)
        || crate::thread::image_lightbox::may_contain_markdown_image(text)
}

fn contains_ascii_case_insensitive(haystack: &str, needle_lower: &str) -> bool {
    let h = haystack.as_bytes();
    let n = needle_lower.as_bytes();
    if n.is_empty() || h.len() < n.len() {
        return false;
    }
    h.windows(n.len()).any(|w| w.eq_ignore_ascii_case(n))
}

// ============================================================================
// Process-Wide System FontDB + CJK Font Selection (prevents Chinese □□□ tofu)
// ============================================================================

struct SharedSvgFontEnv {
    fontdb: Arc<usvg::fontdb::Database>,
    cjk_family: String,
    mermaid_font_stack: String,
}

fn find_installed_family(db: &usvg::fontdb::Database, candidates: &[&str]) -> Option<String> {
    for &candidate in candidates {
        for face in db.faces() {
            if let Some((exact, _)) = face
                .families
                .iter()
                .find(|(name, _)| name.eq_ignore_ascii_case(candidate))
            {
                return Some(exact.clone());
            }
        }
    }
    None
}

fn platform_cjk_font_candidates() -> &'static [&'static str] {
    #[cfg(target_os = "windows")]
    {
        &[
            "Microsoft YaHei",
            "Microsoft YaHei UI",
            "DengXian",
            "SimHei",
            "SimSun",
            "Noto Sans CJK SC",
            "Noto Sans SC",
            "Source Han Sans SC",
            "PingFang SC",
        ]
    }
    #[cfg(target_os = "macos")]
    {
        &[
            "PingFang SC",
            "Hiragino Sans GB",
            "STHeiti",
            "Songti SC",
            "Noto Sans CJK SC",
            "Noto Sans SC",
            "Source Han Sans SC",
            "Microsoft YaHei",
        ]
    }
    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    {
        &[
            "Noto Sans CJK SC",
            "Noto Sans SC",
            "Source Han Sans SC",
            "WenQuanYi Micro Hei",
            "WenQuanYi Zen Hei",
            "Droid Sans Fallback",
            "Microsoft YaHei",
            "PingFang SC",
        ]
    }
}

fn shared_svg_font_env() -> &'static SharedSvgFontEnv {
    static ENV: OnceLock<SharedSvgFontEnv> = OnceLock::new();
    ENV.get_or_init(|| {
        let mut db = usvg::fontdb::Database::new();
        db.load_system_fonts();

        let fallback_latin = &[
            "Segoe UI",
            "Helvetica Neue",
            "DejaVu Sans",
            "Liberation Sans",
            "Arial",
        ];

        let cjk_family = find_installed_family(&db, platform_cjk_font_candidates())
            .or_else(|| find_installed_family(&db, fallback_latin))
            .or_else(|| {
                db.faces()
                    .next()
                    .and_then(|face| face.families.first().map(|(name, _)| name.clone()))
            })
            .unwrap_or_else(|| "sans-serif".to_string());

        db.set_sans_serif_family(&cjk_family);
        db.set_serif_family(&cjk_family);

        let mermaid_font_stack = format!(
            "\"{cjk_family}\", \"Microsoft YaHei\", \"PingFang SC\", \"Noto Sans CJK SC\", \"Segoe UI\", sans-serif"
        );

        SharedSvgFontEnv {
            fontdb: Arc::new(db),
            cjk_family,
            mermaid_font_stack,
        }
    })
}

/// Returns the system CJK font family resolved from `usvg::fontdb::Database` at process init.
pub fn resolved_svg_cjk_font_family() -> &'static str {
    &shared_svg_font_env().cjk_family
}

/// Builds hardened `usvg::Options` backed by the shared process-wide system-font database
/// (CJK-aware, zero font reload) and a no-op external `ImageHrefResolver` so untrusted SVGs
/// cannot read local files.
pub(crate) fn shared_hardened_usvg_options(dpi: f32) -> usvg::Options<'static> {
    let env = shared_svg_font_env();
    let mut opts = usvg::Options::default();
    opts.dpi = dpi;
    opts.font_family = env.cjk_family.clone();
    opts.font_size = 15.0;
    opts.languages = vec!["zh-CN".to_string(), "zh".to_string(), "en".to_string()];
    opts.fontdb = Arc::clone(&env.fontdb);
    opts.image_href_resolver = usvg::ImageHrefResolver {
        resolve_data: usvg::ImageHrefResolver::default_data_resolver(),
        resolve_string: Box::new(|_, _| None),
    };
    opts
}

/// Builds hardened `usvg::Options` at standard 96 DPI for Mermaid & user SVG diagrams.
fn build_hardened_usvg_options() -> usvg::Options<'static> {
    shared_hardened_usvg_options(96.0)
}

// ============================================================================
// Diagram Kinds, SVG Safety Validation, Mermaid/SVG 2x HiDPI BGRA Rasterizer & LRU
// ============================================================================

/// Native diagram block kind handled by [`DiagramCodePlugin`] and [`DiagramLightbox`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DiagramKind {
    Mermaid,
    Svg,
}

impl DiagramKind {
    pub const fn label(self) -> &'static str {
        match self {
            Self::Mermaid => "Mermaid",
            Self::Svg => "SVG",
        }
    }

    pub fn from_code_lang(lang: Option<&str>) -> Option<Self> {
        let l = lang?.trim();
        if l.eq_ignore_ascii_case("mermaid") {
            Some(Self::Mermaid)
        } else if l.eq_ignore_ascii_case("svg") {
            Some(Self::Svg)
        } else {
            None
        }
    }
}

/// Computes a deterministic 128-bit FNV-1a pair for stable, collision-free cache keys.
fn hash_source_128(source: &str) -> (u64, u64) {
    let mut h1: u64 = 0xcbf2_9ce4_8422_2325;
    let mut h2: u64 = 0x8422_2325_cbf2_9ce4;
    for &b in source.as_bytes() {
        h1 ^= u64::from(b);
        h1 = h1.wrapping_mul(0x0000_0100_0000_01b3);
        h2 = h2.wrapping_mul(0x0000_0100_0000_01b3);
        h2 ^= u64::from(b).wrapping_add(0x9e37);
    }
    (h1, h2)
}

/// Bounded LRU cache key keyed by `(kind, source_hash, is_dark)`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct DiagramCacheKey {
    pub kind: DiagramKind,
    pub source_hash: u64,
    pub source_hash_hi: u64,
    pub source_len: usize,
    pub is_dark: bool,
}

impl DiagramCacheKey {
    pub fn new(kind: DiagramKind, source: &str, is_dark: bool) -> Self {
        let trimmed = source.trim();
        let (h1, h2) = hash_source_128(trimmed);
        Self {
            kind,
            source_hash: h1,
            source_hash_hi: h2,
            source_len: trimmed.len(),
            is_dark,
        }
    }
}

/// Rasterized 2x HiDPI BGRA diagram ready for GPUI `img(...)` and [`DiagramLightbox`].
#[derive(Clone, Debug)]
pub struct RenderedDiagram {
    pub image: Arc<RenderImage>,
    #[cfg_attr(not(test), allow(dead_code))]
    pub device_width: u32,
    #[cfg_attr(not(test), allow(dead_code))]
    pub device_height: u32,
    pub logical_width_px: f32,
    pub logical_height_px: f32,
}

fn is_external_uri_scheme(value: &str) -> bool {
    let v = value.trim();
    if v.is_empty() || v.starts_with('#') {
        return false;
    }
    let lower = v.to_ascii_lowercase();
    lower.starts_with("http://")
        || lower.starts_with("https://")
        || lower.starts_with("//")
        || lower.starts_with("file://")
        || lower.starts_with("ftp://")
        || lower.starts_with("ws://")
        || lower.starts_with("wss://")
        || lower.starts_with("javascript:")
}

/// Scans an SVG document for external network/file URI references in `href=`, `xlink:href=`,
/// `src=`, CSS `url(...)`, or `@import`, while preserving standard XML namespace declarations
/// (`xmlns="http://www.w3.org/2000/svg"`, `xmlns:xlink="http://www.w3.org/1999/xlink"`).
pub fn contains_external_svg_reference(svg: &str) -> bool {
    let lower = svg.to_ascii_lowercase();
    let bytes = lower.as_bytes();

    // 1. Check `@import` CSS rules.
    if lower.contains("@import") {
        return true;
    }

    // 2. Check CSS `url(...)` references (allow internal `#id` and inline `data:image/`).
    let mut scan = 0usize;
    while let Some(rel) = lower[scan..].find("url(") {
        let start = scan + rel + 4;
        if let Some(end_rel) = lower[start..].find(')') {
            let inner = lower[start..start + end_rel]
                .trim()
                .trim_matches(|c| c == '"' || c == '\'');
            if is_external_uri_scheme(inner) {
                return true;
            }
            scan = start + end_rel + 1;
        } else {
            break;
        }
    }

    // 3. Check `href=`, `xlink:href=`, and `src=` attribute values (skipping `xmlns` attributes).
    for attr in ["href", "src"] {
        let mut pos = 0usize;
        while let Some(rel) = lower[pos..].find(attr) {
            let abs = pos + rel;
            pos = abs + attr.len();
            // Ensure attribute name boundary: preceded by whitespace, `:`, or `<`.
            if abs > 0 {
                let prev = bytes[abs - 1];
                if !(prev.is_ascii_whitespace() || prev == b':') {
                    continue;
                }
            }
            let after_attr = lower[abs + attr.len()..].trim_start();
            let Some(after_eq) = after_attr.strip_prefix('=') else {
                continue;
            };
            let val_rest = after_eq.trim_start();
            let val = if let Some(q) = val_rest.as_bytes().first().copied().filter(|&b| b == b'"' || b == b'\'') {
                let inner = &val_rest[1..];
                let end = inner.find(q as char).unwrap_or(inner.len());
                &inner[..end]
            } else {
                let end = val_rest
                    .find(|c: char| c.is_ascii_whitespace() || c == '>' || c == '/')
                    .unwrap_or(val_rest.len());
                &val_rest[..end]
            };
            if is_external_uri_scheme(val) {
                return true;
            }
        }
    }

    false
}

/// Validates a raw user/LLM ` ```svg ` payload before parsing with `usvg`.
pub fn validate_raw_svg_source(svg: &str) -> Result<(), String> {
    let trimmed = svg.trim();
    if trimmed.is_empty() {
        return Err("empty svg source".into());
    }
    if trimmed.len() > MAX_DIAGRAM_SOURCE_BYTES {
        return Err(format!(
            "svg source {} bytes exceeds {} byte limit",
            trimmed.len(),
            MAX_DIAGRAM_SOURCE_BYTES
        ));
    }
    let lower = trimmed.to_ascii_lowercase();
    if !lower.contains("<svg") || !lower.contains("</svg>") {
        return Err("incomplete or missing <svg>...</svg> root".into());
    }
    if lower.contains("<script")
        || lower.contains("javascript:")
        || lower.contains("<!entity")
        || lower.contains("<foreignobject")
    {
        return Err("svg contains disallowed active or entity content".into());
    }
    if contains_external_svg_reference(trimmed) {
        return Err("svg contains disallowed external URI reference".into());
    }
    Ok(())
}

/// Builds a theme-matched [`MermaidTheme`] with system CJK font priority so Chinese labels
/// measure and render cleanly in both Dark and Light modes.
pub fn build_mermaid_theme(is_dark: bool) -> MermaidTheme {
    let env = shared_svg_font_env();
    if is_dark {
        let mut t = MermaidTheme::dark();
        t.font_family = env.mermaid_font_stack.clone();
        t.font_size = 15.0;
        t.background = "#16181f".to_string();
        t.primary_color = "#232734".to_string();
        t.primary_text_color = "#eef0f6".to_string();
        t.primary_border_color = "#5b647c".to_string();
        t.secondary_color = "#2c3244".to_string();
        t.tertiary_color = "#1e222d".to_string();
        t.line_color = "#9aa4bc".to_string();
        t.text_color = "#e6e9f2".to_string();
        t.edge_label_background = "#1d202b".to_string();
        t.cluster_background = "#1b1f2a".to_string();
        t.cluster_border = "#4a5368".to_string();
        t.sequence_actor_fill = "#232734".to_string();
        t.sequence_actor_border = "#5b647c".to_string();
        t.sequence_actor_line = "#8e99b3".to_string();
        t.sequence_note_fill = "#2c2820".to_string();
        t.sequence_note_border = "#7a6640".to_string();
        t
    } else {
        let mut t = MermaidTheme::modern();
        t.font_family = env.mermaid_font_stack.clone();
        t.font_size = 15.0;
        t.background = "#ffffff".to_string();
        t.primary_color = "#f4f6fb".to_string();
        t.primary_text_color = "#141824".to_string();
        t.primary_border_color = "#7f8ea8".to_string();
        t.secondary_color = "#e8edf6".to_string();
        t.tertiary_color = "#ffffff".to_string();
        t.line_color = "#4b5568".to_string();
        t.text_color = "#141824".to_string();
        t.edge_label_background = "#ffffff".to_string();
        t.cluster_background = "#f8fafc".to_string();
        t.cluster_border = "#cbd5e1".to_string();
        t
    }
}

/// Validates Mermaid syntax without allocating SVG output (panic-safe).
pub fn is_valid_mermaid_source(source: &str) -> bool {
    let trimmed = source.trim();
    if trimmed.is_empty() || trimmed.len() > MAX_DIAGRAM_SOURCE_BYTES {
        return false;
    }
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        mermaid_rs_renderer::parse_mermaid_strict(trimmed).is_ok()
    }))
    .unwrap_or(false)
}

/// Rasterizes an SVG document into a 2x HiDPI BGRA [`RenderedDiagram`] via `resvg` + system CJK fonts.
pub fn rasterize_svg_to_render_image(
    svg: &str,
    enforce_user_svg_policy: bool,
) -> Result<RenderedDiagram, String> {
    if enforce_user_svg_policy {
        validate_raw_svg_source(svg)?;
    } else {
        let trimmed = svg.trim();
        if trimmed.is_empty() || trimmed.len() > MAX_GENERATED_MERMAID_SVG_BYTES {
            return Err("generated svg empty or exceeds safety byte limit".into());
        }
    }

    let opts = build_hardened_usvg_options();
    let tree = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        usvg::Tree::from_str(svg.trim(), &opts)
    }))
    .map_err(|_| "usvg panicked while parsing svg".to_string())?
    .map_err(|e| format!("usvg parse error: {e}"))?;

    let svg_size = tree.size();
    let logical_w = svg_size.width();
    let logical_h = svg_size.height();
    if !logical_w.is_finite() || !logical_h.is_finite() || logical_w < 1.0 || logical_h < 1.0 {
        return Err(format!("invalid svg dimensions: {logical_w}x{logical_h}"));
    }
    if enforce_user_svg_policy
        && (logical_w > MAX_SVG_DECLARED_DIM_PX
            || logical_h > MAX_SVG_DECLARED_DIM_PX
            || (logical_w * logical_h) > MAX_SVG_DECLARED_AREA)
    {
        return Err(format!(
            "svg dimensions {logical_w}x{logical_h} exceed safety guard"
        ));
    }

    // Start at 2x HiDPI and scale down proportionally if exceeding dimension or pixel caps.
    let mut scale = DIAGRAM_HIDPI_SCALE;
    let dim_cap = MAX_DIAGRAM_TEXTURE_DIM_PX as f32;
    if logical_w * scale > dim_cap {
        scale = scale.min(dim_cap / logical_w);
    }
    if logical_h * scale > dim_cap {
        scale = scale.min(dim_cap / logical_h);
    }
    let projected_pixels = (logical_w * scale) * (logical_h * scale);
    let max_pixels_f32 = MAX_DIAGRAM_TEXTURE_PIXELS as f32;
    if projected_pixels > max_pixels_f32 {
        scale *= (max_pixels_f32 / projected_pixels).sqrt();
    }

    let dev_w = ((logical_w * scale).ceil() as u32).clamp(1, MAX_DIAGRAM_TEXTURE_DIM_PX);
    let dev_h = ((logical_h * scale).ceil() as u32).clamp(1, MAX_DIAGRAM_TEXTURE_DIM_PX);
    if (dev_w as u64).saturating_mul(dev_h as u64) > MAX_DIAGRAM_TEXTURE_PIXELS {
        return Err(format!(
            "rasterized diagram {dev_w}x{dev_h} exceeds pixel budget"
        ));
    }

    let mut pixmap = tiny_skia::Pixmap::new(dev_w, dev_h)
        .ok_or_else(|| format!("failed to allocate {dev_w}x{dev_h} pixmap"))?;
    let transform = tiny_skia::Transform::from_scale(
        dev_w as f32 / logical_w,
        dev_h as f32 / logical_h,
    );
    resvg::render(&tree, transform, &mut pixmap.as_mut());

    // `tiny-skia` outputs premultiplied RGBA; GPUI `RenderImage` expects straight BGRA.
    let mut bytes = pixmap.take();
    for chunk in bytes.chunks_exact_mut(4) {
        swap_rgba_pa_to_bgra(chunk);
    }
    let bgra = image::RgbaImage::from_raw(dev_w, dev_h, bytes)
        .ok_or_else(|| "failed to assemble BGRA RenderImage frame".to_string())?;
    let render_image = Arc::new(RenderImage::new(vec![image::Frame::new(bgra)]));

    Ok(RenderedDiagram {
        image: render_image,
        device_width: dev_w,
        device_height: dev_h,
        logical_width_px: logical_w,
        logical_height_px: logical_h,
    })
}

/// Renders a Mermaid diagram source to SVG via `mermaid-rs-renderer` and rasterizes it to a
/// 2x HiDPI BGRA [`RenderedDiagram`] via `resvg` with system CJK fonts.
pub fn render_mermaid_to_render_image(
    source: &str,
    is_dark: bool,
) -> Result<RenderedDiagram, String> {
    let trimmed = source.trim();
    if trimmed.is_empty() {
        return Err("empty mermaid diagram".into());
    }
    if trimmed.len() > MAX_DIAGRAM_SOURCE_BYTES {
        return Err(format!(
            "mermaid source {} bytes exceeds {} byte limit",
            trimmed.len(),
            MAX_DIAGRAM_SOURCE_BYTES
        ));
    }
    let opts = RenderOptions {
        theme: build_mermaid_theme(is_dark),
        layout: LayoutConfig::default(),
    };
    let svg = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        mermaid_rs_renderer::render_with_options(trimmed, opts)
    }))
    .map_err(|_| "mermaid renderer panicked".to_string())?
    .map_err(|e| format!("mermaid render error: {e}"))?;

    rasterize_svg_to_render_image(&svg, false)
}

struct DiagramCacheEntry {
    last_used: u64,
    value: Option<RenderedDiagram>,
}

/// Bounded LRU cache for rasterized Mermaid & SVG diagrams with explicit GPU atlas drop queue.
pub struct DiagramRenderCache {
    capacity: usize,
    clock: u64,
    entries: HashMap<DiagramCacheKey, DiagramCacheEntry>,
    pending_gpu_drops: Vec<Arc<RenderImage>>,
}

impl DiagramRenderCache {
    pub fn new(capacity: usize) -> Self {
        let cap = capacity.max(1);
        Self {
            capacity: cap,
            clock: 0,
            entries: HashMap::with_capacity(cap.min(128)),
            pending_gpu_drops: Vec::new(),
        }
    }

    #[cfg_attr(not(test), allow(dead_code))]
    pub fn capacity(&self) -> usize {
        self.capacity
    }

    #[cfg_attr(not(test), allow(dead_code))]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    #[cfg_attr(not(test), allow(dead_code))]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    #[cfg_attr(not(test), allow(dead_code))]
    pub fn contains_key(&self, key: &DiagramCacheKey) -> bool {
        self.entries.contains_key(key)
    }

    pub fn get_or_render(
        &mut self,
        kind: DiagramKind,
        source: &str,
        is_dark: bool,
    ) -> Option<RenderedDiagram> {
        let key = DiagramCacheKey::new(kind, source, is_dark);
        self.clock = self.clock.wrapping_add(1);
        let now = self.clock;

        if let Some(entry) = self.entries.get_mut(&key) {
            entry.last_used = now;
            return entry.value.clone();
        }

        let rendered = match kind {
            DiagramKind::Mermaid => render_mermaid_to_render_image(source, is_dark).ok(),
            DiagramKind::Svg => rasterize_svg_to_render_image(source, true).ok(),
        };

        if self.entries.len() >= self.capacity {
            self.evict_lru();
        }
        self.entries.insert(
            key,
            DiagramCacheEntry {
                last_used: now,
                value: rendered.clone(),
            },
        );
        rendered
    }

    fn evict_lru(&mut self) {
        let victim_key = self
            .entries
            .iter()
            .min_by_key(|(_, entry)| entry.last_used)
            .map(|(key, _)| *key);
        if let Some(key) = victim_key
            && let Some(evicted) = self.entries.remove(&key)
            && let Some(rendered) = evicted.value
        {
            if self.pending_gpu_drops.len() >= MAX_PENDING_DIAGRAM_GPU_DROPS {
                self.pending_gpu_drops.remove(0);
            }
            self.pending_gpu_drops.push(rendered.image);
        }
    }

    pub fn drain_evicted_images(&mut self) -> Vec<Arc<RenderImage>> {
        std::mem::take(&mut self.pending_gpu_drops)
    }
}

fn global_diagram_cache() -> &'static Mutex<DiagramRenderCache> {
    static CACHE: OnceLock<Mutex<DiagramRenderCache>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(DiagramRenderCache::new(DEFAULT_DIAGRAM_CACHE_CAPACITY)))
}

/// Fetches or rasterizes a Mermaid / SVG diagram from the global bounded 64-entry LRU cache.
pub fn render_diagram_cached(
    kind: DiagramKind,
    source: &str,
    is_dark: bool,
) -> Option<RenderedDiagram> {
    let mut cache = global_diagram_cache()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    cache.get_or_render(kind, source, is_dark)
}

/// Releases GPU atlas textures for diagram `RenderImage`s evicted from the global LRU cache.
pub fn drain_evicted_diagram_images(window: &mut Window) {
    let evicted = {
        let mut cache = global_diagram_cache()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        cache.drain_evicted_images()
    };
    for image in evicted {
        let _ = window.drop_image(image);
    }
}

// ============================================================================
// Diagram Lightbox Modal (fullscreen / large-viewport viewer for Mermaid & SVG)
// ============================================================================

/// Payload passed when opening a Mermaid or SVG diagram inside [`DiagramLightbox`].
#[derive(Clone, Debug)]
pub struct DiagramLightboxPayload {
    pub kind: DiagramKind,
    pub source: SharedString,
    pub rendered: RenderedDiagram,
}

/// Root-level darkroom lightbox for inspecting high-DPI Mermaid and SVG diagrams (`WO-163`).
#[derive(Default)]
pub struct DiagramLightbox {
    open: bool,
    payload: Option<DiagramLightboxPayload>,
    zoom_index: usize,
    scroll_handle: ScrollHandle,
    copied: bool,
    focus: Option<FocusHandle>,
    restore_focus: Option<WeakFocusHandle>,
}

impl DiagramLightbox {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn is_open(&self) -> bool {
        self.open
    }

    pub fn open_diagram(
        &mut self,
        payload: DiagramLightboxPayload,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.open = true;
        self.payload = Some(payload);
        self.zoom_index = 0;
        self.copied = false;
        self.scroll_handle.set_offset(point(px(0.), px(0.)));

        if self.restore_focus.is_none() {
            self.restore_focus = window.focused(cx).map(|h| h.downgrade());
        }
        let focus = self.focus.get_or_insert_with(|| cx.focus_handle()).clone();
        window.focus(&focus, cx);
        cx.notify();
    }

    pub fn close(&mut self, cx: &mut Context<Self>) {
        self.open = false;
        self.payload = None;
        self.restore_focus = None;
        self.zoom_index = 0;
        self.copied = false;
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

    fn set_zoom(&mut self, idx: usize, cx: &mut Context<Self>) {
        let clamped = idx.min(3);
        if self.zoom_index != clamped {
            self.zoom_index = clamped;
            self.scroll_handle.set_offset(point(px(0.), px(0.)));
            cx.notify();
        }
    }
}

impl Render for DiagramLightbox {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if !self.open {
            return div().absolute().into_any_element();
        }
        let (Some(payload), Some(focus)) = (self.payload.as_ref(), self.focus.as_ref()) else {
            return div().absolute().into_any_element();
        };

        let theme = cx.global::<GpuiTheme>().clone();
        let ui_px = px(theme.typo.ui_size.max(MIN_FONT_SIZE_DIP));
        let viewport = window.viewport_size();
        let vw = f32::from(viewport.width).max(360.0);
        let vh = f32::from(viewport.height).max(260.0);
        let panel_w = (vw - 64.0).clamp(320.0, 1720.0);
        let panel_h = (vh - 64.0).clamp(240.0, 1080.0);
        let canvas_w = (panel_w - 48.0).max(200.0);
        let canvas_h = (panel_h - 112.0).max(140.0);

        let nat_w = payload.rendered.logical_width_px.max(1.0);
        let nat_h = payload.rendered.logical_height_px.max(1.0);
        let fit_scale = (canvas_w / nat_w).min(canvas_h / nat_h).clamp(0.1, 3.0);
        let scale = match self.zoom_index {
            0 => fit_scale,
            1 => 1.0,
            2 => 1.5,
            _ => 2.0,
        };
        let display_w = (nat_w * scale).max(48.0);
        let display_h = (nat_h * scale).max(48.0);
        let title_label = format!("{} 高清视图", payload.kind.label());
        let dims_label = format!("{} × {} px", nat_w.round() as u32, nat_h.round() as u32);
        let copied = self.copied;
        let zoom_index = self.zoom_index;
        let image = payload.rendered.image.clone();
        let is_dark = theme.mode == ThemeMode::Dark;

        let overlay = div()
            .id("diagram-fullscreen-lightbox")
            .track_focus(focus)
            .focus_trap("diagram-fullscreen-lightbox-trap", focus)
            .occlude()
            .relative()
            .w(viewport.width)
            .h(viewport.height)
            .overflow_hidden()
            .flex()
            .items_center()
            .justify_center()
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
                match ev.keystroke.key.as_str() {
                    "escape" => {
                        let _ = view.close_and_restore_focus(window, cx);
                    }
                    "0" => view.set_zoom(0, cx),
                    "+" | "=" => view.set_zoom(view.zoom_index + 1, cx),
                    "-" => view.set_zoom(view.zoom_index.saturating_sub(1), cx),
                    _ => {}
                }
            }))
            .child(
                div()
                    .id("diagram-fullscreen-backdrop")
                    .absolute()
                    .inset_0()
                    .bg(gpui::rgba(0x07080be8))
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|view, _, window, cx| {
                            cx.stop_propagation();
                            let _ = view.close_and_restore_focus(window, cx);
                        }),
                    )
                    .on_scroll(|_, _, cx| {
                        cx.stop_propagation();
                    }),
            )
            .child(
                div()
                    .id("diagram-fullscreen-panel")
                    .relative()
                    .occlude()
                    .w(px(panel_w))
                    .h(px(panel_h))
                    .rounded(theme.r_lg)
                    .bg(theme.panel)
                    .border_1()
                    .border_color(theme.line_strong)
                    .shadow(theme.sh_floating.clone())
                    .flex()
                    .flex_col()
                    .overflow_hidden()
                    // Header bar (strictly >= 15px UI font size)
                    .child(
                        div()
                            .w_full()
                            .flex_shrink_0()
                            .px(px(16.))
                            .py(px(10.))
                            .bg(theme.raised)
                            .border_b_1()
                            .border_color(theme.line)
                            .flex()
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .gap(px(12.))
                            .child(
                                div()
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .gap(px(8.))
                                    .flex_1()
                                    .min_w_0()
                                    .child(
                                        svg()
                                            .path(IconName::Layers.path())
                                            .size(px(15.))
                                            .flex_shrink_0()
                                            .text_color(theme.text_muted),
                                    )
                                    .child(
                                        div()
                                            .text_size(ui_px)
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(theme.text)
                                            .truncate()
                                            .child(title_label),
                                    )
                                    .child(
                                        div()
                                            .flex_shrink_0()
                                            .px(px(8.))
                                            .py(px(2.))
                                            .rounded(theme.r_chip)
                                            .bg(theme.inset)
                                            .border_1()
                                            .border_color(theme.line)
                                            .text_size(ui_px)
                                            .text_color(theme.text_muted)
                                            .child(dims_label),
                                    ),
                            )
                            .child(
                                div()
                                    .flex_shrink_0()
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .gap(px(6.))
                                    .children(
                                        ["适配", "100%", "150%", "200%"]
                                            .into_iter()
                                            .enumerate()
                                            .map(|(ix, label)| {
                                                let active = ix == zoom_index;
                                                div()
                                                    .id(("diagram-lightbox-zoom", ix))
                                                    .focusable()
                                                    .tab_stop(true)
                                                    .h(px(30.))
                                                    .px(px(9.))
                                                    .rounded(theme.r_control)
                                                    .bg(if active {
                                                        theme.active
                                                    } else {
                                                        theme.panel
                                                    })
                                                    .border_1()
                                                    .border_color(if active {
                                                        theme.line_strong
                                                    } else {
                                                        theme.line
                                                    })
                                                    .cursor_pointer()
                                                    .hover(|s| s.bg(theme.hover))
                                                    .flex()
                                                    .items_center()
                                                    .on_mouse_down(MouseButton::Left, |_, _, cx| {
                                                        GlobalState::suppress_text_selection(cx);
                                                        cx.stop_propagation();
                                                    })
                                                    .on_click(cx.listener(move |view, _, _, cx| {
                                                        cx.stop_propagation();
                                                        view.set_zoom(ix, cx);
                                                    }))
                                                    .child(
                                                        div()
                                                            .text_size(ui_px)
                                                            .text_color(if active {
                                                                theme.text
                                                            } else {
                                                                theme.text_muted
                                                            })
                                                            .child(label),
                                                    )
                                            }),
                                    )
                                    .child(
                                        div()
                                            .id("diagram-lightbox-copy")
                                            .focusable()
                                            .tab_stop(true)
                                            .h(px(30.))
                                            .px(px(10.))
                                            .rounded(theme.r_control)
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
                                            .cursor_pointer()
                                            .hover(|s| s.bg(theme.hover))
                                            .flex()
                                            .flex_row()
                                            .items_center()
                                            .gap(px(5.))
                                            .on_mouse_down(MouseButton::Left, |_, _, cx| {
                                                GlobalState::suppress_text_selection(cx);
                                                cx.stop_propagation();
                                            })
                                            .on_click(cx.listener(|view, _, _, cx| {
                                                cx.stop_propagation();
                                                if let Some(p) = &view.payload {
                                                    cx.write_to_clipboard(
                                                        ClipboardItem::new_string(
                                                            p.source.to_string(),
                                                        ),
                                                    );
                                                    view.copied = true;
                                                    cx.notify();
                                                }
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
                                                        theme.text_muted
                                                    })
                                                    .child(if copied { "已复制" } else { "复制源码" }),
                                            ),
                                    )
                                    .child(
                                        div()
                                            .id("diagram-lightbox-close")
                                            .focusable()
                                            .tab_stop(true)
                                            .h(px(30.))
                                            .px(px(10.))
                                            .rounded(theme.r_control)
                                            .bg(theme.panel)
                                            .border_1()
                                            .border_color(theme.line)
                                            .cursor_pointer()
                                            .hover(|s| s.bg(theme.hover))
                                            .flex()
                                            .flex_row()
                                            .items_center()
                                            .gap(px(5.))
                                            .tooltip(|window, cx| {
                                                Tooltip::new("关闭 (Esc)").build(window, cx)
                                            })
                                            .on_mouse_down(MouseButton::Left, |_, _, cx| {
                                                GlobalState::suppress_text_selection(cx);
                                                cx.stop_propagation();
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
                                                    .text_color(theme.text_muted)
                                                    .child("关闭"),
                                            ),
                                    ),
                            ),
                    )
                    // Scrollable high-DPI diagram viewport
                    .child(
                        div()
                            .flex_1()
                            .min_h(px(0.))
                            .min_w_0()
                            .relative()
                            .bg(if is_dark {
                                gpui::Hsla::from(gpui::rgb(0x16181f))
                            } else {
                                gpui::Hsla::from(gpui::rgb(0xffffff))
                            })
                            .child(
                                div()
                                    .id("diagram-lightbox-scroll-viewport")
                                    .size_full()
                                    .overflow_scroll()
                                    .track_scroll(&self.scroll_handle)
                                    .child(
                                        div()
                                            .min_w_full()
                                            .min_h_full()
                                            .p(px(20.))
                                            .flex()
                                            .items_center()
                                            .justify_center()
                                            .child(
                                                img(image)
                                                    .w(px(display_w))
                                                    .h(px(display_h))
                                                    .flex_shrink_0()
                                                    .object_fit(ObjectFit::Contain),
                                            ),
                                    ),
                            )
                            .child(
                                div().absolute().inset_0().child(
                                    Scrollbar::new(&self.scroll_handle)
                                        .id("diagram-lightbox-scrollbar")
                                        .axis(ScrollbarAxis::Both)
                                        .mode(ScrollbarMode::Always),
                                ),
                            ),
                    ),
            );

        gpui::deferred(
            gpui::anchored()
                .position(gpui::point(px(0.), px(0.)))
                .child(overlay),
        )
        .with_priority(5)
        .into_any_element()
    }
}

// ============================================================================
// DiagramCodePlugin (` ```mermaid ` and ` ```svg ` blocks)
// ============================================================================

/// Checks whether a fenced code block source actually carries a closing fence line,
/// keeping unclosed streaming Mermaid / SVG blocks as ordinary code blocks until complete.
pub fn is_closed_fenced_code_source(node_source: Option<&str>) -> bool {
    let Some(src) = node_source else {
        return true;
    };
    let trimmed = src.trim_end_matches(['\r', '\n']);
    let mut lines = trimmed.lines();
    let Some(first_raw) = lines.next() else {
        return false;
    };
    let Some(last_raw) = lines.next_back() else {
        return false;
    };

    fn strip_prefix(line: &str) -> &str {
        let mut rest = line;
        loop {
            let t = rest.trim_start_matches([' ', '\t']);
            if let Some(after) = t.strip_prefix('>') {
                rest = after;
            } else {
                return t;
            }
        }
    }

    let first = strip_prefix(first_raw);
    let Some(&fence_ch) = first.as_bytes().first() else {
        return false;
    };
    if fence_ch != b'`' && fence_ch != b'~' {
        return false;
    }
    let open_len = first.bytes().take_while(|&b| b == fence_ch).count();
    if open_len < 3 {
        return false;
    }

    let last = strip_prefix(last_raw).trim_end_matches([' ', '\t', '\r']);
    let close_len = last.bytes().take_while(|&b| b == fence_ch).count();
    close_len >= open_len && close_len == last.len()
}

#[derive(Debug, Clone)]
struct ParsedDiagramBlock {
    kind: DiagramKind,
    source: SharedString,
}

#[derive(Default)]
struct DiagramCardUiState {
    show_source: bool,
}

struct DiagramCodePlugin {
    item_id: String,
    available_width_px: f32,
    shell: Option<WeakEntity<WorkbenchShell>>,
}

impl MarkdownPlugin for DiagramCodePlugin {
    fn is_block(&self) -> bool {
        true
    }

    fn name(&self) -> &str {
        WORKBENCH_DIAGRAM_BLOCK_NAME
    }

    fn parse(
        &self,
        node: &mdast::Node,
        parse_cx: &MarkdownParseContext<'_>,
    ) -> Option<MarkdownNode> {
        let mdast::Node::Code(code) = node else {
            return None;
        };
        let kind = DiagramKind::from_code_lang(code.lang.as_deref())?;
        let raw_source = parse_cx.node_source(node);
        // Never attempt diagram rendering on unclosed streaming code fences.
        if !is_closed_fenced_code_source(raw_source) {
            return None;
        }
        let body = code.value.trim();
        if body.is_empty() || body.len() > MAX_DIAGRAM_SOURCE_BYTES {
            return None;
        }
        match kind {
            DiagramKind::Mermaid => {
                if !is_valid_mermaid_source(body) {
                    return None;
                }
            }
            DiagramKind::Svg => {
                if validate_raw_svg_source(body).is_err() {
                    return None;
                }
            }
        }

        let source_shared = SharedString::from(code.value.clone());
        let markdown_raw = SharedString::from(
            raw_source
                .map(ToString::to_string)
                .unwrap_or_else(|| format!("```{}\n{}\n```", kind.label().to_ascii_lowercase(), code.value)),
        );
        Some(
            MarkdownNode::new(
                WORKBENCH_DIAGRAM_BLOCK_NAME,
                ParsedDiagramBlock {
                    kind,
                    source: source_shared.clone(),
                },
            )
            .text(source_shared)
            .markdown(markdown_raw),
        )
    }

    fn render(&self, node: &MarkdownNode, window: &mut Window, cx: &mut App) -> impl IntoElement {
        drain_evicted_diagram_images(window);

        let Some(parsed) = node.data::<ParsedDiagramBlock>() else {
            return div().into_any_element();
        };

        let theme = cx.global::<GpuiTheme>().clone();
        let is_dark = theme.mode == ThemeMode::Dark;
        let ui_px = px(theme.typo.ui_size.max(MIN_FONT_SIZE_DIP));
        let code_px = px(theme.typo.code_size.max(MIN_FONT_SIZE_DIP));
        let span_key = node.source_range().map(|r| r.start as u64).unwrap_or(0);
        let block_key = SharedString::from(format!("msg-diagram-{}-{span_key}", self.item_id));
        let copy_fb_key = format!("diagram:{}:{span_key}", self.item_id);
        let is_copied = self
            .shell
            .as_ref()
            .and_then(WeakEntity::upgrade)
            .is_some_and(|sh| sh.read(cx).copied_feedback_key() == Some(copy_fb_key.as_str()));

        let rendered = render_diagram_cached(parsed.kind, parsed.source.as_ref(), is_dark);

        let ui_state = window.use_keyed_state(
            ElementId::Name(SharedString::from(format!("{block_key}-ui"))),
            cx,
            |_, _| DiagramCardUiState::default(),
        );
        let show_source = ui_state.read(cx).show_source || rendered.is_none();

        let toggle_state = ui_state.clone();
        let copy_shell = self.shell.clone();
        let source_for_copy = parsed.source.to_string();
        let zoom_shell = self.shell.clone();
        let zoom_payload = rendered.as_ref().map(|r| DiagramLightboxPayload {
            kind: parsed.kind,
            source: parsed.source.clone(),
            rendered: r.clone(),
        });
        let click_zoom_shell = self.shell.clone();
        let click_zoom_payload = zoom_payload.clone();

        let avail_w = (self.available_width_px - 28.0).max(160.0);

        div()
            .id(ElementId::Name(SharedString::from(format!(
                "{block_key}-card"
            ))))
            .w_full()
            .min_w_0()
            .rounded(theme.r_lg)
            .bg(theme.inset)
            .border_1()
            .border_color(theme.line)
            .overflow_hidden()
            .flex()
            .flex_col()
            // Top bar (`wo_003`: >= 15px UI font size)
            .child(
                div()
                    .w_full()
                    .min_w_0()
                    .px(px(12.))
                    .py(px(7.))
                    .bg(theme.raised)
                    .border_b_1()
                    .border_color(theme.line)
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .gap(px(8.))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(6.))
                            .child(
                                svg()
                                    .path(IconName::Layers.path())
                                    .size(px(14.))
                                    .flex_shrink_0()
                                    .text_color(theme.accent_ink),
                            )
                            .child(
                                div()
                                    .text_size(ui_px)
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(theme.text)
                                    .truncate()
                                    .child(parsed.kind.label()),
                            ),
                    )
                    .child(
                        div()
                            .flex_shrink_0()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(6.))
                            .when(rendered.is_some(), |row| {
                                row.child(
                                    div()
                                        .id(ElementId::Name(SharedString::from(format!(
                                            "{block_key}-toggle"
                                        ))))
                                        .h(px(28.))
                                        .px(px(9.))
                                        .rounded(theme.r_control)
                                        .bg(theme.panel)
                                        .border_1()
                                        .border_color(theme.line)
                                        .cursor_pointer()
                                        .hover(|s| s.bg(theme.hover).border_color(theme.line_strong))
                                        .active(|s| s.bg(theme.active))
                                        .flex()
                                        .flex_row()
                                        .items_center()
                                        .gap(px(4.))
                                        .on_mouse_down(MouseButton::Left, |_, _, cx| {
                                            GlobalState::suppress_text_selection(cx);
                                            cx.stop_propagation();
                                        })
                                        .on_click(move |_, _, cx| {
                                            cx.stop_propagation();
                                            toggle_state.update(cx, |s, cx| {
                                                s.show_source = !s.show_source;
                                                cx.notify();
                                            });
                                        })
                                        .child(
                                            svg()
                                                .path(if show_source {
                                                    IconName::Layers.path()
                                                } else {
                                                    IconName::Code.path()
                                                })
                                                .size(px(14.))
                                                .text_color(theme.text_muted),
                                        )
                                        .child(
                                            div()
                                                .text_size(ui_px)
                                                .text_color(theme.text_muted)
                                                .child(if show_source { "图表" } else { "源码" }),
                                        ),
                                )
                            })
                            .child(
                                div()
                                    .id(ElementId::Name(SharedString::from(format!(
                                        "{block_key}-copy"
                                    ))))
                                    .h(px(28.))
                                    .px(px(9.))
                                    .rounded(theme.r_control)
                                    .bg(if is_copied {
                                        theme.signal_success.opacity(0.12)
                                    } else {
                                        theme.panel
                                    })
                                    .border_1()
                                    .border_color(if is_copied {
                                        theme.signal_success.opacity(0.42)
                                    } else {
                                        theme.line
                                    })
                                    .cursor_pointer()
                                    .hover(|s| s.bg(theme.hover).border_color(theme.line_strong))
                                    .active(|s| s.bg(theme.active))
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .gap(px(4.))
                                    .on_mouse_down(MouseButton::Left, |_, _, cx| {
                                        GlobalState::suppress_text_selection(cx);
                                        cx.stop_propagation();
                                    })
                                    .on_click(move |_, _, cx| {
                                        cx.stop_propagation();
                                        if let Some(sh) =
                                            copy_shell.as_ref().and_then(WeakEntity::upgrade)
                                        {
                                            sh.update(cx, |this, cx| {
                                                this.copy_text_to_clipboard(
                                                    copy_fb_key.clone(),
                                                    source_for_copy.clone(),
                                                    cx,
                                                );
                                            });
                                        } else {
                                            cx.write_to_clipboard(ClipboardItem::new_string(
                                                source_for_copy.clone(),
                                            ));
                                        }
                                    })
                                    .child(
                                        svg()
                                            .path(if is_copied {
                                                IconName::Check.path()
                                            } else {
                                                IconName::Copy.path()
                                            })
                                            .size(px(14.))
                                            .text_color(if is_copied {
                                                theme.good_ink
                                            } else {
                                                theme.text_muted
                                            }),
                                    )
                                    .child(
                                        div()
                                            .text_size(ui_px)
                                            .text_color(if is_copied {
                                                theme.good_ink
                                            } else {
                                                theme.text_muted
                                            })
                                            .child(if is_copied { "已复制" } else { "复制" }),
                                    ),
                            )
                            .when_some(
                                zoom_payload.filter(|_| !show_source),
                                |row, payload| {
                                    row.child(
                                        div()
                                            .id(ElementId::Name(SharedString::from(format!(
                                                "{block_key}-zoom"
                                            ))))
                                            .h(px(28.))
                                            .px(px(9.))
                                            .rounded(theme.r_control)
                                            .bg(theme.panel)
                                            .border_1()
                                            .border_color(theme.line)
                                            .cursor_pointer()
                                            .hover(|s| {
                                                s.bg(theme.hover).border_color(theme.line_strong)
                                            })
                                            .active(|s| s.bg(theme.active))
                                            .flex()
                                            .flex_row()
                                            .items_center()
                                            .gap(px(4.))
                                            .tooltip(|window, cx| {
                                                Tooltip::new("放大查看高清原图").build(window, cx)
                                            })
                                            .on_mouse_down(MouseButton::Left, |_, _, cx| {
                                                GlobalState::suppress_text_selection(cx);
                                                cx.stop_propagation();
                                            })
                                            .on_click(move |_, window, cx| {
                                                cx.stop_propagation();
                                                if let Some(sh) = zoom_shell
                                                    .as_ref()
                                                    .and_then(WeakEntity::upgrade)
                                                {
                                                    sh.update(cx, |this, cx| {
                                                        this.open_diagram_lightbox(
                                                            payload.clone(),
                                                            window,
                                                            cx,
                                                        );
                                                    });
                                                }
                                            })
                                            .child(
                                                svg()
                                                    .path(IconName::Maximize2.path())
                                                    .size(px(14.))
                                                    .text_color(theme.text_muted),
                                            )
                                            .child(
                                                div()
                                                    .text_size(ui_px)
                                                    .text_color(theme.text_muted)
                                                    .child("放大"),
                                            ),
                                    )
                                },
                            ),
                    ),
            )
            // Body: either responsive fitted diagram image or monospace source code
            .map(|card| {
                if !show_source
                    && let Some(ref r) = rendered
                {
                    let nat_w = r.logical_width_px.max(1.0);
                    let nat_h = r.logical_height_px.max(1.0);
                    let scale = (avail_w / nat_w).min(1.0).min(640.0 / nat_h);
                    let disp_w = (nat_w * scale).max(48.0);
                    let disp_h = (nat_h * scale).max(48.0);

                    card.child(
                        div()
                            .id(ElementId::Name(SharedString::from(format!(
                                "{block_key}-canvas"
                            ))))
                            .w_full()
                            .min_w_0()
                            .overflow_hidden()
                            .p(px(12.))
                            .bg(if is_dark {
                                gpui::Hsla::from(gpui::rgb(0x16181f))
                            } else {
                                gpui::Hsla::from(gpui::rgb(0xffffff))
                            })
                            .flex()
                            .justify_center()
                            .items_center()
                            .cursor_pointer()
                            .on_mouse_down(MouseButton::Left, |_, _, cx| {
                                GlobalState::suppress_text_selection(cx);
                                cx.stop_propagation();
                            })
                            .on_click(move |_, window, cx| {
                                cx.stop_propagation();
                                if let (Some(sh), Some(payload)) = (
                                    click_zoom_shell.as_ref().and_then(WeakEntity::upgrade),
                                    click_zoom_payload.clone(),
                                ) {
                                    sh.update(cx, |this, cx| {
                                        this.open_diagram_lightbox(payload, window, cx);
                                    });
                                }
                            })
                            .child(
                                img(r.image.clone())
                                    .w(px(disp_w))
                                    .max_w_full()
                                    .h(px(disp_h))
                                    .object_fit(ObjectFit::Contain),
                            ),
                    )
                } else {
                    card.child(
                        div()
                            .w_full()
                            .min_w_0()
                            .p(px(12.))
                            .font(theme.fonts.mono_font.clone())
                            .text_size(code_px)
                            .line_height(px(theme.typo.code_line_height.max(22.0)))
                            .text_color(theme.text)
                            .child(parsed.source.clone()),
                    )
                }
            })
            .into_any_element()
    }
}

// ============================================================================
// GitHub Callouts / Alerts (`> [!NOTE]` / `TIP` / `IMPORTANT` / `WARNING` / `CAUTION`)
// ============================================================================

/// The 5 standard GitHub Flavored Markdown Callout / Alert types.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum CalloutKind {
    Note,
    Tip,
    Important,
    Warning,
    Caution,
}

impl CalloutKind {
    pub const ALL: [Self; 5] = [
        Self::Note,
        Self::Tip,
        Self::Important,
        Self::Warning,
        Self::Caution,
    ];

    pub const fn surface_name(self) -> &'static str {
        match self {
            Self::Note => "note",
            Self::Tip => "tip",
            Self::Important => "important",
            Self::Warning => "warning",
            Self::Caution => "caution",
        }
    }

    pub const fn default_title(self) -> &'static str {
        match self {
            Self::Note => "说明 · Note",
            Self::Tip => "技巧 · Tip",
            Self::Important => "重要 · Important",
            Self::Warning => "警告 · Warning",
            Self::Caution => "注意 · Caution",
        }
    }

    pub const fn icon(self) -> IconName {
        match self {
            Self::Note => IconName::Info,
            Self::Tip => IconName::Sparkles,
            Self::Important => IconName::Zap,
            Self::Warning => IconName::CircleAlert,
            Self::Caution => IconName::Flame,
        }
    }

    /// Parses a bare `[!NOTE]` / `[!TIP]` / `[!IMPORTANT]` / `[!WARNING]` / `[!CAUTION]` token
    /// (ASCII case-insensitive).
    pub fn from_marker(marker: &str) -> Option<Self> {
        let inner = marker.trim().strip_prefix("[!")?.strip_suffix(']')?;
        match inner.to_ascii_lowercase().as_str() {
            "note" => Some(Self::Note),
            "tip" => Some(Self::Tip),
            "important" => Some(Self::Important),
            "warning" => Some(Self::Warning),
            "caution" => Some(Self::Caution),
            _ => None,
        }
    }

    fn colors(self, theme: &GpuiTheme) -> (Hsla, Hsla, Hsla, Hsla) {
        let dark = theme.mode == ThemeMode::Dark;
        let bg_alpha = if dark { 0.12 } else { 0.08 };
        let border_alpha = if dark { 0.30 } else { 0.28 };
        match self {
            Self::Note => (
                theme.brand,
                theme.accent_ink,
                theme.brand.opacity(bg_alpha),
                theme.brand.opacity(border_alpha),
            ),
            Self::Tip => (
                theme.good,
                theme.good_ink,
                theme.good.opacity(bg_alpha),
                theme.good.opacity(border_alpha),
            ),
            Self::Important => {
                let accent = theme.aside_accent();
                (
                    accent,
                    accent,
                    accent.opacity(bg_alpha),
                    accent.opacity(border_alpha),
                )
            }
            Self::Warning => (
                theme.caution,
                theme.signal_pending_ink,
                theme.caution.opacity(bg_alpha),
                theme.caution.opacity(border_alpha),
            ),
            Self::Caution => (
                theme.signal_error,
                theme.signal_error_ink,
                theme.signal_error.opacity(bg_alpha),
                theme.signal_error.opacity(border_alpha),
            ),
        }
    }
}

/// Parses the opening line of a blockquote for a GitHub Callout marker.
///
/// Accepts both bare GitHub alerts (`[!NOTE]`) and Obsidian-style titled alerts (`[!NOTE] Title`).
/// Rejects escaped markers (`\[!NOTE]`), unknown markers (`[!OTHER]`), ordinary text, and LaTeX math (`$$`).
pub fn parse_callout_marker_line(first_line: &str) -> Option<(CalloutKind, Option<String>)> {
    let trimmed = first_line.trim();
    if !trimmed.starts_with("[!") {
        return None;
    }
    let close_idx = trimmed.find(']')?;
    let marker = &trimmed[..=close_idx];
    let kind = CalloutKind::from_marker(marker)?;
    let rest = trimmed[close_idx + 1..].trim();
    if rest.is_empty() {
        Some((kind, None))
    } else {
        // Require whitespace separation after `]` so `[!NOTE]foo` stays ordinary text.
        let after_bracket = &trimmed[close_idx + 1..];
        if !after_bracket.starts_with(char::is_whitespace) {
            return None;
        }
        Some((kind, Some(rest.to_string())))
    }
}

/// Parsed representation of a GitHub Callout blockquote.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedCalloutBlock {
    pub kind: CalloutKind,
    pub custom_title: Option<String>,
    pub body_markdown: SharedString,
    pub plain_text: SharedString,
}

fn collect_node_plain_text(node: &mdast::Node, out: &mut String) {
    match node {
        mdast::Node::Text(v) => out.push_str(&v.value),
        mdast::Node::InlineCode(v) => out.push_str(&v.value),
        mdast::Node::InlineMath(v) => out.push_str(&v.value),
        mdast::Node::Math(v) => out.push_str(&v.value),
        mdast::Node::Code(v) => out.push_str(&v.value),
        mdast::Node::Break(_) => out.push('\n'),
        mdast::Node::Image(v) => out.push_str(&v.alt),
        mdast::Node::FootnoteReference(v) => {
            out.push('[');
            out.push_str(v.label.as_deref().unwrap_or(&v.identifier));
            out.push(']');
        }
        _ => {
            if let Some(children) = node.children() {
                for (i, child) in children.iter().enumerate() {
                    if i > 0 && matches!(child, mdast::Node::Paragraph(_) | mdast::Node::List(_)) {
                        out.push('\n');
                    }
                    collect_node_plain_text(child, out);
                }
            }
        }
    }
}

/// Strips one leading blockquote level (`> `) from every line of a blockquote source slice.
fn strip_one_blockquote_level(raw: &str) -> String {
    raw.lines()
        .map(|line| {
            let trimmed = line.trim_start_matches([' ', '\t']);
            if let Some(after) = trimmed.strip_prefix('>') {
                after.strip_prefix(' ').unwrap_or(after)
            } else {
                line
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// Detects whether an `mdast::Blockquote` is a GitHub Callout (`> [!NOTE]` .. `> [!CAUTION]`)
/// without ever misclassifying ordinary blockquotes or `WO-161` blockquote LaTeX math (`> $$\n> x^2\n> $$`).
pub fn parse_callout_from_mdast_blockquote(
    blockquote: &mdast::Blockquote,
    raw_source: Option<&str>,
) -> Option<ParsedCalloutBlock> {
    let mdast::Node::Paragraph(first_para) = blockquote.children.first()? else {
        return None;
    };
    let mdast::Node::Text(first_text) = first_para.children.first()? else {
        return None;
    };
    let (first_line, _rest_in_text) = match first_text.value.split_once('\n') {
        Some((l, r)) => (l.strip_suffix('\r').unwrap_or(l), Some(r)),
        None => (first_text.value.as_str(), None),
    };
    // Guard against escaped `\[!NOTE]` when raw source is available.
    if let Some(raw) = raw_source {
        let stripped = strip_one_blockquote_level(raw);
        let first_raw_line = stripped.lines().next().unwrap_or("").trim_start();
        if first_raw_line.starts_with("\\[") {
            return None;
        }
    }

    let (kind, custom_title) = parse_callout_marker_line(first_line)?;

    // Reconstruct inner body Markdown (everything after the marker line) and clean plain text
    // from the parsed AST so cross-block copy never exposes Markdown escape sequences (`WO-170`).
    let mut ast_plain_buf = String::new();
    if let Some((_, rest)) = first_text.value.split_once('\n') {
        ast_plain_buf.push_str(rest);
    }
    for child in first_para.children.iter().skip(1) {
        collect_node_plain_text(child, &mut ast_plain_buf);
    }
    for child in blockquote.children.iter().skip(1) {
        if !ast_plain_buf.is_empty() {
            ast_plain_buf.push('\n');
        }
        collect_node_plain_text(child, &mut ast_plain_buf);
    }
    let ast_plain_body = ast_plain_buf.trim().to_string();

    let body_markdown = if let Some(raw) = raw_source {
        let stripped = strip_one_blockquote_level(raw);
        let mut lines = stripped.lines();
        let _marker_line = lines.next();
        lines.collect::<Vec<_>>().join("\n").trim().to_string()
    } else {
        ast_plain_body.clone()
    };

    let title_str = custom_title
        .as_deref()
        .unwrap_or_else(|| kind.default_title());
    let plain_body = if ast_plain_body.is_empty() {
        body_markdown.as_str()
    } else {
        ast_plain_body.as_str()
    };
    let plain_text = if plain_body.is_empty() {
        title_str.to_string()
    } else {
        format!("{title_str}\n{plain_body}")
    };

    Some(ParsedCalloutBlock {
        kind,
        custom_title,
        body_markdown: SharedString::from(body_markdown),
        plain_text: SharedString::from(plain_text),
    })
}

/// Renders the visual container for a GitHub Callout (used by both native `block_surface` and
/// titled/nested fallback). Strictly obeys `wo_003` (`>= 15px`).
fn build_callout_container(theme: &GpuiTheme, kind: CalloutKind, title: String) -> Div {
    let (accent, accent_ink, bg_tint, border_tint) = kind.colors(theme);
    let ui_px = px(theme.typo.ui_size.max(MIN_FONT_SIZE_DIP));

    div()
        .relative()
        .w_full()
        .min_w_0()
        .overflow_hidden()
        .rounded(theme.r_md)
        .bg(bg_tint)
        .border_1()
        .border_color(border_tint)
        .pl(px(16.))
        .pr(px(14.))
        .py(px(10.))
        .flex()
        .flex_col()
        // Crisp semantic left bar
        .child(
            div()
                .absolute()
                .top_0()
                .bottom_0()
                .left_0()
                .w(px(3.5))
                .bg(accent),
        )
        // Header row (icon + semantic title)
        .child(
            div()
                .w_full()
                .min_w_0()
                .pb(px(6.))
                .flex()
                .flex_row()
                .items_center()
                .gap(px(7.))
                .child(
                    svg()
                        .path(kind.icon().path())
                        .size(px(15.))
                        .flex_shrink_0()
                        .text_color(accent_ink),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .text_size(ui_px)
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(accent_ink)
                        .child(title),
                ),
        )
}

struct TitledCalloutBlockState {
    markdown: SharedString,
    text_view: Entity<TextViewState>,
}

/// Fallback plugin for titled (`> [!NOTE] 自定义标题`) or nested GitHub Callouts that
/// `gpui-base`'s top-level bare `block_surface` leaves as `mdast::Node::Blockquote`.
///
/// Ordinary blockquotes and `WO-161` blockquote LaTeX math (`> $$\n> x^2\n> $$`) always
/// return `None` untouched.
struct TitledCalloutPlugin {
    item_id: String,
    allow_anchor_links: bool,
    shell: Option<WeakEntity<WorkbenchShell>>,
    single_tilde_escapes: Option<SharedSingleTildeEscapeMap>,
}

impl MarkdownPlugin for TitledCalloutPlugin {
    fn is_block(&self) -> bool {
        true
    }

    fn name(&self) -> &str {
        WORKBENCH_CALLOUT_BLOCK_NAME
    }

    fn parse(
        &self,
        node: &mdast::Node,
        parse_cx: &MarkdownParseContext<'_>,
    ) -> Option<MarkdownNode> {
        let mdast::Node::Blockquote(bq) = node else {
            return None;
        };
        let span = node
            .position()
            .map(|pos| (parse_cx.offset() + pos.start.offset)..(parse_cx.offset() + pos.end.offset));
        let raw_src = parse_cx.node_source(node);
        let restored_src = raw_src.and_then(|src| {
            self.single_tilde_escapes
                .as_ref()
                .and_then(|map| map.restore_node_source(span.clone(), src))
        });
        let clean_src = restored_src.as_deref().or(raw_src);
        let parsed = parse_callout_from_mdast_blockquote(bq, clean_src)?;
        let plain = parsed.plain_text.clone();
        let md = SharedString::from(clean_src.unwrap_or(parsed.plain_text.as_ref()).to_string());
        Some(
            MarkdownNode::new(WORKBENCH_CALLOUT_BLOCK_NAME, parsed)
                .text(plain)
                .markdown(md),
        )
    }

    fn render(&self, node: &MarkdownNode, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let Some(parsed) = node.data::<ParsedCalloutBlock>() else {
            return div().into_any_element();
        };
        let theme = cx.global::<GpuiTheme>().clone();
        let title = parsed
            .custom_title
            .clone()
            .unwrap_or_else(|| parsed.kind.default_title().to_string());
        let container = build_callout_container(&theme, parsed.kind, title);

        if parsed.body_markdown.is_empty() {
            return container.into_any_element();
        }

        let span_key = node.source_range().map(|r| r.start as u64).unwrap_or(0);
        let block_key = SharedString::from(format!("msg-callout-{}-{span_key}", self.item_id));
        let body_md = normalize_single_tilde_strikethrough(parsed.body_markdown.as_ref())
            .map(|norm| SharedString::from(norm.display))
            .unwrap_or_else(|| parsed.body_markdown.clone());

        let state = window.use_keyed_state(
            ElementId::Name(SharedString::from(format!("{block_key}-state"))),
            cx,
            |_, cx| TitledCalloutBlockState {
                markdown: body_md.clone(),
                text_view: cx.new(|cx| {
                    TextViewState::markdown(&body_md, cx)
                        .selectable(true)
                        .hit_testable(true)
                }),
            },
        );
        let tv_state = {
            if state.read(cx).markdown != body_md {
                let next_md = body_md.clone();
                state.update(cx, |s, cx| {
                    s.markdown = next_md.clone();
                    s.text_view.update(cx, |tv, cx| tv.set_text(&next_md, cx));
                });
            }
            state.read(cx).text_view.clone()
        };

        if let Some(reg_shell) = self.shell.clone() {
            let reg_item_id = self.item_id.clone();
            let reg_span = node.source_range();
            let reg_tv = tv_state.downgrade();
            cx.defer(move |cx| {
                let _ = reg_shell.update(cx, |this, _| {
                    this.register_nested_message_text_view(&reg_item_id, reg_span, reg_tv);
                });
            });
        }

        let mut inner_tv = TextView::new(&tv_state)
            .selectable(true)
            .scrollable(false)
            .w_full()
            .min_w_0()
            .style(theme.markdown_text_view_style())
            .inline_code_style(theme.inline_code_text_view_style());
        if let Some(shell) = self.shell.clone() {
            inner_tv = inner_tv.on_link_click(super::transcript_link_handler(
                shell,
                self.allow_anchor_links,
            ));
        }
        if math::may_contain_latex_math(&body_md) {
            inner_tv = inner_tv.markdown_extensions(math::transcript_math_markdown_extensions(
                format!("{}-callout-{span_key}", self.item_id),
                self.shell.clone(),
            ));
        }

        container
            .child(
                div()
                    .w_full()
                    .min_w_0()
                    .text_size(px(theme.typo.prose_size.max(MIN_FONT_SIZE_DIP)))
                    .line_height(px(theme.typo.prose_line_height_dip()))
                    .text_color(theme.text)
                    .child(inner_tv),
            )
            .into_any_element()
    }
}

// ============================================================================
// Markdown Footnotes (`[^1]` / `[^1]: ...`) — Zero Silent Drops
// ============================================================================

/// Lossless byte-offset edit record produced by [`normalize_unreferenced_footnotes`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FootnoteDisplayReplacement {
    pub raw_start: usize,
    pub raw_end: usize,
    pub display_start: usize,
    pub display_end: usize,
}

/// Lossless normalized Markdown preserving unreferenced footnote definitions (`[^id]: ...`)
/// that `gpui-base 0.13.0` would otherwise strip via `take_footnote_definitions`, while leaving
/// paired footnotes (`[^1]` + `[^1]: ...`) untouched for native superscript & click-to-jump rendering.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NormalizedFootnoteMarkdown {
    pub display: String,
    pub replacements: Vec<FootnoteDisplayReplacement>,
}

impl NormalizedFootnoteMarkdown {
    fn raw_to_display_offset_inner(&self, raw_offset: usize, prefer_end: bool) -> usize {
        let mut last_raw_end = 0usize;
        let mut last_display_end = 0usize;
        for rep in &self.replacements {
            if raw_offset <= rep.raw_start {
                return (last_display_end + (raw_offset - last_raw_end)).min(self.display.len());
            }
            if raw_offset < rep.raw_end {
                let target = if prefer_end {
                    rep.display_end
                } else {
                    rep.display_start
                };
                return target.min(self.display.len());
            }
            last_raw_end = rep.raw_end;
            last_display_end = rep.display_end;
        }
        (last_display_end + raw_offset.saturating_sub(last_raw_end)).min(self.display.len())
    }

    fn display_to_raw_offset_inner(
        &self,
        display_offset: usize,
        raw_len: usize,
        prefer_end: bool,
    ) -> usize {
        let mut last_raw_end = 0usize;
        let mut last_display_end = 0usize;
        for rep in &self.replacements {
            if display_offset <= rep.display_start {
                return (last_raw_end + (display_offset - last_display_end)).min(raw_len);
            }
            if display_offset < rep.display_end {
                let target = if prefer_end {
                    rep.raw_end
                } else {
                    rep.raw_start
                };
                return target.min(raw_len);
            }
            last_raw_end = rep.raw_end;
            last_display_end = rep.display_end;
        }
        (last_raw_end + display_offset.saturating_sub(last_display_end)).min(raw_len)
    }

    pub fn raw_to_display_range(&self, raw_range: Range<usize>) -> Range<usize> {
        let start = self.raw_to_display_offset_inner(raw_range.start, false);
        let end = self.raw_to_display_offset_inner(raw_range.end, true);
        start..end.max(start)
    }

    pub fn display_to_raw_range(&self, display_range: Range<usize>, raw_len: usize) -> Range<usize> {
        let start = self.display_to_raw_offset_inner(display_range.start, raw_len, false);
        let end = self.display_to_raw_offset_inner(display_range.end, raw_len, true);
        start..end.max(start)
    }
}

fn normalize_footnote_id(id: &str) -> String {
    id.trim().to_ascii_lowercase()
}

/// Checks if a line starts a fenced code opener (` ``` ` or `~~~`, len >= 3).
fn parse_line_fence(line: &str) -> Option<(u8, usize)> {
    let trimmed = line.trim_start_matches([' ', '\t']);
    let trimmed = trimmed.trim_start_matches('>').trim_start_matches([' ', '\t']);
    let first = *trimmed.as_bytes().first()?;
    if first != b'`' && first != b'~' {
        return None;
    }
    let len = trimmed.bytes().take_while(|&b| b == first).count();
    if len < 3 {
        return None;
    }
    if first == b'`' && trimmed[len..].contains('`') {
        return None;
    }
    Some((first, len))
}

fn is_line_fence_close(line: &str, ch: u8, open_len: usize) -> bool {
    let trimmed = line.trim_start_matches([' ', '\t']);
    let trimmed = trimmed.trim_start_matches('>').trim_start_matches([' ', '\t']);
    let len = trimmed.bytes().take_while(|&b| b == ch).count();
    len >= open_len && trimmed[len..].bytes().all(|b| matches!(b, b' ' | b'\t' | b'\r'))
}

/// Parses a GFM footnote definition prefix `[^label]:` at the start of `line` (ignoring up to
/// 3 leading spaces and optional blockquote `>` markers). Returns `(bracket_byte_offset_in_line, normalized_id)`.
fn parse_footnote_definition_prefix(line: &str) -> Option<(usize, String)> {
    let bytes = line.as_bytes();
    let mut i = 0usize;
    loop {
        let mut spaces = 0usize;
        while i + spaces < bytes.len() && bytes[i + spaces] == b' ' && spaces < 3 {
            spaces += 1;
        }
        i += spaces;
        if bytes.get(i) == Some(&b'>') {
            i += 1;
            if bytes.get(i) == Some(&b' ') {
                i += 1;
            }
            continue;
        }
        break;
    }
    if bytes.get(i) != Some(&b'[') || bytes.get(i + 1) != Some(&b'^') {
        return None;
    }
    let label_start = i + 2;
    let mut j = label_start;
    while j < bytes.len() && bytes[j] != b']' {
        if matches!(bytes[j], b'\n' | b'\r' | b' ' | b'\t' | b'[') {
            return None;
        }
        j += 1;
    }
    if j == label_start || bytes.get(j) != Some(&b']') || bytes.get(j + 1) != Some(&b':') {
        return None;
    }
    let id = normalize_footnote_id(&line[label_start..j]);
    if id.is_empty() {
        return None;
    }
    Some((i, id))
}

/// Collects all `[^id]` footnote references (not followed by `:`) inside `line`, skipping inline code spans.
fn collect_footnote_references_in_line(line: &str, out: &mut HashSet<String>) {
    let bytes = line.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'\\' && i + 1 < bytes.len() {
            i += 2;
            continue;
        }
        if bytes[i] == b'`' {
            let ticks = bytes[i..].iter().take_while(|&&b| b == b'`').count();
            i += ticks;
            while i < bytes.len() {
                if bytes[i] == b'`' {
                    let close = bytes[i..].iter().take_while(|&&b| b == b'`').count();
                    i += close;
                    if close == ticks {
                        break;
                    }
                } else {
                    i += 1;
                }
            }
            continue;
        }
        if bytes[i] == b'[' && bytes.get(i + 1) == Some(&b'^') {
            let start = i + 2;
            let mut j = start;
            while j < bytes.len() && bytes[j] != b']' {
                if matches!(bytes[j], b'\n' | b'\r' | b' ' | b'\t' | b'[') {
                    break;
                }
                j += 1;
            }
            if j > start && bytes.get(j) == Some(&b']') && bytes.get(j + 1) != Some(&b':') {
                out.insert(normalize_footnote_id(&line[start..j]));
                i = j + 1;
                continue;
            }
        }
        i += 1;
    }
}

/// Protects unreferenced footnote definitions (`[^id]: ...` with no matching `[^id]` reference)
/// from being silently dropped by `gpui-base 0.13.0`, escaping only their leading `[` to `\[`
/// with lossless bidirectional byte-offset tracking (`WO-050` safe).
///
/// Paired footnotes (`[^1]` + `[^1]: ...`) return `None` (zero edits) so `gpui-base` renders
/// native superscript links and the ordered footnote list with `↩` return links.
pub fn normalize_unreferenced_footnotes(raw: &str) -> Option<NormalizedFootnoteMarkdown> {
    if !may_contain_footnote(raw) {
        return None;
    }

    let mut active_fence: Option<(u8, usize)> = None;
    let mut defs: Vec<(usize, String)> = Vec::new();
    let mut refs: HashSet<String> = HashSet::new();
    let mut offset = 0usize;

    for raw_line in raw.split_inclusive('\n') {
        let line = raw_line.trim_end_matches(['\r', '\n']);
        if let Some((fch, flen)) = active_fence {
            if is_line_fence_close(line, fch, flen) {
                active_fence = None;
            }
            offset += raw_line.len();
            continue;
        }
        if let Some(fence) = parse_line_fence(line) {
            active_fence = Some(fence);
            offset += raw_line.len();
            continue;
        }

        if let Some((bracket_rel, id)) = parse_footnote_definition_prefix(line) {
            defs.push((offset + bracket_rel, id));
            // Also scan the definition body itself for cross-footnote references (`[^a]: see [^b]`).
            let after_colon = line[bracket_rel..]
                .find("]:")
                .map(|p| bracket_rel + p + 2)
                .unwrap_or(line.len());
            collect_footnote_references_in_line(&line[after_colon..], &mut refs);
        } else {
            collect_footnote_references_in_line(line, &mut refs);
        }
        offset += raw_line.len();
    }

    let unreferenced_positions: Vec<usize> = defs
        .into_iter()
        .filter(|(_, id)| !refs.contains(id))
        .map(|(pos, _)| pos)
        .collect();

    if unreferenced_positions.is_empty() {
        return None;
    }

    let mut display = String::with_capacity(raw.len() + unreferenced_positions.len());
    let mut replacements = Vec::with_capacity(unreferenced_positions.len());
    let mut cursor = 0usize;

    for pos in unreferenced_positions {
        if pos < cursor || pos >= raw.len() {
            continue;
        }
        display.push_str(&raw[cursor..pos]);
        let display_start = display.len();
        display.push_str("\\[");
        let display_end = display.len();
        replacements.push(FootnoteDisplayReplacement {
            raw_start: pos,
            raw_end: pos + 1,
            display_start,
            display_end,
        });
        cursor = pos + 1;
    }
    display.push_str(&raw[cursor..]);

    Some(NormalizedFootnoteMarkdown {
        display,
        replacements,
    })
}

// ============================================================================
// Single-Tilde Strikethrough Guard (`WO-170`)
// ============================================================================

/// Lossless byte-offset edit record produced by [`normalize_single_tilde_strikethrough`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SingleTildeDisplayReplacement {
    pub raw_start: usize,
    pub raw_end: usize,
    pub display_start: usize,
    pub display_end: usize,
}

/// Lossless normalized Markdown escaping isolated single `~` characters (such as Chinese ranges
/// `每 2~3 天带 4~6 份`) to `\~` so `gpui-base`'s `ParseOptions::gfm()` (`gfm_strikethrough_single_tilde = true`)
/// never misparses them as strikethrough, while keeping standard `~~...~~` strikethrough,
/// fenced/inline code, LaTeX math, URLs/autolinks, and already-escaped `\~` untouched (`WO-170`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NormalizedSingleTildeMarkdown {
    pub display: String,
    pub replacements: Vec<SingleTildeDisplayReplacement>,
}

impl NormalizedSingleTildeMarkdown {
    fn raw_to_display_offset_inner(&self, raw_offset: usize, prefer_end: bool) -> usize {
        let mut last_raw_end = 0usize;
        let mut last_display_end = 0usize;
        for rep in &self.replacements {
            if raw_offset <= rep.raw_start {
                return (last_display_end + (raw_offset - last_raw_end)).min(self.display.len());
            }
            if raw_offset < rep.raw_end {
                let target = if prefer_end {
                    rep.display_end
                } else {
                    rep.display_start
                };
                return target.min(self.display.len());
            }
            last_raw_end = rep.raw_end;
            last_display_end = rep.display_end;
        }
        (last_display_end + raw_offset.saturating_sub(last_raw_end)).min(self.display.len())
    }

    #[cfg_attr(not(test), allow(dead_code))]
    pub fn raw_to_display_offset(&self, raw_offset: usize) -> usize {
        self.raw_to_display_offset_inner(raw_offset, false)
    }

    fn display_to_raw_offset_inner(
        &self,
        display_offset: usize,
        raw_len: usize,
        prefer_end: bool,
    ) -> usize {
        let mut last_raw_end = 0usize;
        let mut last_display_end = 0usize;
        for rep in &self.replacements {
            if display_offset <= rep.display_start {
                return (last_raw_end + (display_offset - last_display_end)).min(raw_len);
            }
            if display_offset < rep.display_end {
                let target = if prefer_end {
                    rep.raw_end
                } else {
                    rep.raw_start
                };
                return target.min(raw_len);
            }
            last_raw_end = rep.raw_end;
            last_display_end = rep.display_end;
        }
        (last_raw_end + display_offset.saturating_sub(last_display_end)).min(raw_len)
    }

    #[cfg_attr(not(test), allow(dead_code))]
    pub fn display_to_raw_offset(&self, display_offset: usize, raw_len: usize) -> usize {
        self.display_to_raw_offset_inner(display_offset, raw_len, false)
    }

    pub fn raw_to_display_range(&self, raw_range: Range<usize>) -> Range<usize> {
        let start = self.raw_to_display_offset_inner(raw_range.start, false);
        let end = self.raw_to_display_offset_inner(raw_range.end, true);
        start..end.max(start)
    }

    pub fn display_to_raw_range(&self, display_range: Range<usize>, raw_len: usize) -> Range<usize> {
        let start = self.display_to_raw_offset_inner(display_range.start, raw_len, false);
        let end = self.display_to_raw_offset_inner(display_range.end, raw_len, true);
        start..end.max(start)
    }
}

/// Restores ONLY the synthetic `\~` escapes recorded in `replacements` within `display_span`
/// back to literal `~`, leaving user-written literal `\~`, inline code `\~`, math, and URLs
/// completely untouched (`WO-170`).
pub fn restore_inserted_single_tildes(
    node_source: &str,
    display_span: Range<usize>,
    replacements: &[SingleTildeDisplayReplacement],
) -> Option<String> {
    if replacements.is_empty()
        || display_span.start >= display_span.end
        || node_source.len() != display_span.len()
    {
        return None;
    }
    let start_ix = replacements.partition_point(|rep| rep.display_end <= display_span.start);
    let mut out: Option<String> = None;
    let mut cursor = 0usize;

    for rep in &replacements[start_ix..] {
        if rep.display_start >= display_span.end {
            break;
        }
        if rep.display_start < display_span.start || rep.display_end > display_span.end {
            continue;
        }
        let rel_start = rep.display_start - display_span.start;
        let rel_end = rep.display_end - display_span.start;
        if rel_start < cursor || node_source.get(rel_start..rel_end) != Some("\\~") {
            return None;
        }
        let buf = out.get_or_insert_with(|| String::with_capacity(node_source.len()));
        buf.push_str(&node_source[cursor..rel_start]);
        buf.push('~');
        cursor = rel_end;
    }

    let mut buf = out?;
    buf.push_str(&node_source[cursor..]);
    Some(buf)
}

#[derive(Debug, Default)]
struct SingleTildeEscapeSnapshot {
    display_len: usize,
    replacements: Vec<SingleTildeDisplayReplacement>,
}

/// Thread-safe handle shared between `CachedMessageTextView` and background-safe Markdown block
/// parsers (`Table`, `TitledCallout`, `FootnoteDefinition`) so `MarkdownNode::markdown` and
/// `TableLightbox` "复制 Markdown" restore only our synthetic `\~` escapes back to `~` (`WO-170`).
#[derive(Debug, Default, Clone)]
pub struct SharedSingleTildeEscapeMap {
    inner: Arc<Mutex<SingleTildeEscapeSnapshot>>,
}

impl SharedSingleTildeEscapeMap {
    pub fn from_normalized(normalized: Option<&NormalizedSingleTildeMarkdown>) -> Self {
        let map = Self::default();
        map.sync(normalized);
        map
    }

    pub fn sync(&self, normalized: Option<&NormalizedSingleTildeMarkdown>) {
        let mut guard = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(norm) = normalized {
            guard.display_len = norm.display.len();
            guard.replacements.clear();
            guard.replacements.extend_from_slice(&norm.replacements);
        } else {
            guard.display_len = 0;
            guard.replacements.clear();
        }
    }

    pub fn extend_display_len(&self, delta_len: usize) {
        if delta_len == 0 {
            return;
        }
        let mut guard = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if !guard.replacements.is_empty() {
            guard.display_len = guard.display_len.saturating_add(delta_len);
        }
    }

    pub fn restore_node_source(
        &self,
        display_span: Option<Range<usize>>,
        node_source: &str,
    ) -> Option<String> {
        let span = display_span?;
        let guard = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if guard.replacements.is_empty() || span.end > guard.display_len {
            return None;
        }
        restore_inserted_single_tildes(node_source, span, &guard.replacements)
    }
}

/// Zero-allocation fast-path gate for whether `text` contains any `~` byte (`WO-170`).
pub fn may_contain_single_tilde(text: &str) -> bool {
    text.as_bytes().contains(&b'~')
}

/// Returns `true` when a streaming delta could introduce a single `~`, merge a prior single `~`
/// into `~~`/`~~~`, or open/close a code/math/autolink/link boundary affecting `~` escaping.
pub fn delta_may_affect_single_tilde(delta: &str) -> bool {
    delta
        .as_bytes()
        .iter()
        .any(|&b| matches!(b, b'~' | b'`' | b'\n' | b'$' | b')' | b']' | b'>'))
}

fn line_bounds_for_tilde(bytes: &[u8], line_start: usize) -> (usize, usize) {
    let mut i = line_start;
    while i < bytes.len() && bytes[i] != b'\n' {
        i += 1;
    }
    let content_end = if i > line_start && bytes[i - 1] == b'\r' {
        i - 1
    } else {
        i
    };
    let next_start = if i < bytes.len() { i + 1 } else { i };
    (content_end, next_start)
}

fn strip_bq_and_indent_for_fence(mut line: &str) -> (usize, &str) {
    let mut depth = 0usize;
    loop {
        let trimmed = line.trim_start_matches([' ', '\t']);
        if let Some(after_gt) = trimmed.strip_prefix('>') {
            depth += 1;
            line = after_gt;
        } else {
            return (depth, trimmed);
        }
    }
}

fn parse_tilde_scan_fence_open(line: &str) -> Option<(usize, u8, usize)> {
    let (depth, trimmed) = strip_bq_and_indent_for_fence(line);
    let first = *trimmed.as_bytes().first()?;
    if first != b'`' && first != b'~' {
        return None;
    }
    let len = trimmed.bytes().take_while(|&b| b == first).count();
    if len < 3 {
        return None;
    }
    if first == b'`' && trimmed[len..].contains('`') {
        return None;
    }
    Some((depth, first, len))
}

fn is_tilde_scan_fence_close(trimmed_inner: &str, ch: u8, open_len: usize) -> bool {
    let len = trimmed_inner.bytes().take_while(|&b| b == ch).count();
    len >= open_len
        && trimmed_inner[len..]
            .bytes()
            .all(|b| matches!(b, b' ' | b'\t' | b'\r'))
}

fn is_blank_line_after_nl(bytes: &[u8], nl_pos: usize) -> bool {
    let mut j = nl_pos + 1;
    while j < bytes.len() && matches!(bytes[j], b' ' | b'\t' | b'\r') {
        j += 1;
    }
    j < bytes.len() && bytes[j] == b'\n'
}

fn find_inline_code_end_for_tilde(text: &str, content_start: usize, ticks: usize) -> Option<usize> {
    let bytes = text.as_bytes();
    let mut i = content_start;
    while i < bytes.len() {
        if bytes[i] == b'\n' {
            if is_blank_line_after_nl(bytes, i) {
                return None;
            }
            let next_line = i + 1;
            let (line_end, _) = line_bounds_for_tilde(bytes, next_line);
            if parse_tilde_scan_fence_open(&text[next_line..line_end]).is_some() {
                return None;
            }
            i += 1;
            continue;
        }
        if bytes[i] == b'`' {
            let run = bytes[i..].iter().take_while(|&&b| b == b'`').count();
            if run == ticks {
                return Some(i + run);
            }
            i += run;
            continue;
        }
        i += 1;
    }
    None
}

/// Checks for a Markdown link reference definition (`[label]: destination`) at line start
/// (excluding footnote definitions `[^id]: ...`) and returns the exclusive byte end of its
/// URL destination inside `raw` if present.
fn find_link_ref_def_destination_end(raw: &str, line_start: usize, line_end: usize) -> Option<usize> {
    let line = &raw[line_start..line_end];
    let (_, trimmed) = strip_bq_and_indent_for_fence(line);
    let rel_base = line.len() - trimmed.len();
    if !trimmed.starts_with('[') || trimmed.starts_with("[^") {
        return None;
    }
    let bytes = trimmed.as_bytes();
    let mut i = 1usize;
    while i < bytes.len() {
        if bytes[i] == b'\\' && i + 1 < bytes.len() {
            i += 2;
            continue;
        }
        if bytes[i] == b']' {
            break;
        }
        if bytes[i] == b'[' {
            return None;
        }
        i += 1;
    }
    if i <= 1 || bytes.get(i) != Some(&b']') || bytes.get(i + 1) != Some(&b':') {
        return None;
    }
    let mut j = i + 2;
    while j < bytes.len() && matches!(bytes[j], b' ' | b'\t') {
        j += 1;
    }
    if j >= bytes.len() {
        return None;
    }
    if bytes[j] == b'<' {
        let mut k = j + 1;
        while k < bytes.len() && bytes[k] != b'>' {
            if matches!(bytes[k], b'<' | b'\n' | b'\r') {
                return None;
            }
            k += 1;
        }
        if k < bytes.len() && bytes[k] == b'>' {
            return Some(line_start + rel_base + k + 1);
        }
        return None;
    }
    let dest_start = j;
    while j < bytes.len() && !matches!(bytes[j], b' ' | b'\t' | b'\r' | b'\n') {
        j += 1;
    }
    (j > dest_start).then_some(line_start + rel_base + j)
}

fn is_valid_autolink_scheme(scheme: &str) -> bool {
    let bytes = scheme.as_bytes();
    if !(2..=32).contains(&bytes.len()) || !bytes[0].is_ascii_alphabetic() {
        return false;
    }
    bytes[1..]
        .iter()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'.' | b'-'))
}

/// Detects an angle-bracket autolink (`<https://...>`, `<mailto:...>`, `<user~1@host>`,
/// `<~/path>`), HTML comment (`<!--...-->`), or inline HTML tag (`<a href="...~...">`) starting
/// at `start` (`bytes[start] == b'<'`), returning the exclusive byte end if matched.
///
/// Rejects prose comparisons such as `x < 5 ... y > 10` or `a<b 且每 2~3 天，c>d`.
fn find_angle_autolink_or_html_tag_end(raw: &str, start: usize) -> Option<usize> {
    let bytes = raw.as_bytes();
    if bytes.get(start) != Some(&b'<') || start + 2 >= bytes.len() {
        return None;
    }

    // 1. HTML comment `<!-- ... -->`.
    if raw[start..].starts_with("<!--")
        && let Some(rel) = raw[start + 4..].find("-->")
    {
        return Some(start + 4 + rel + 3);
    }

    // 2. Angle-bracket autolink `<...>` with zero whitespace/control chars and no nested `<`.
    {
        let mut j = start + 1;
        let mut valid_autolink_chars = true;
        while j < bytes.len() && bytes[j] != b'>' {
            let c = bytes[j];
            if c <= 0x20 || c == 0x7f || c == b'<' {
                valid_autolink_chars = false;
                break;
            }
            j += 1;
        }
        if valid_autolink_chars && j < bytes.len() && bytes[j] == b'>' && j > start + 1 {
            let inner = &raw[start + 1..j];
            let is_uri = inner
                .find(':')
                .is_some_and(|colon| is_valid_autolink_scheme(&inner[..colon]));
            let is_email = inner.find('@').is_some_and(|at| {
                at > 0 && at + 1 < inner.len() && inner[at + 1..].contains('.')
            });
            let is_path_like = inner.contains('/') || inner.starts_with('~');
            if is_uri || is_email || is_path_like {
                return Some(j + 1);
            }
        }
    }

    // 3. Inline HTML tag (`<tag ...>` or `</tag>`): ASCII tag name + ASCII unquoted attribute
    //    syntax (quotes may hold arbitrary URLs or text), never crossing blank lines.
    let mut p = start + 1;
    let is_closing = bytes[p] == b'/';
    if is_closing {
        p += 1;
    }
    if p >= bytes.len() || !bytes[p].is_ascii_alphabetic() {
        return None;
    }
    while p < bytes.len() && (bytes[p].is_ascii_alphanumeric() || bytes[p] == b'-') {
        p += 1;
    }
    if p >= bytes.len() {
        return None;
    }
    if bytes[p] == b'>' {
        return Some(p + 1);
    }
    if is_closing {
        while p < bytes.len() && matches!(bytes[p], b' ' | b'\t') {
            p += 1;
        }
        return (bytes.get(p) == Some(&b'>')).then_some(p + 1);
    }
    if !matches!(bytes[p], b' ' | b'\t' | b'/') {
        return None;
    }

    let mut quote: Option<u8> = None;
    while p < bytes.len() {
        let c = bytes[p];
        if let Some(q) = quote {
            if c == q {
                quote = None;
            } else if c == b'\n' && is_blank_line_after_nl(bytes, p) {
                return None;
            }
            p += 1;
            continue;
        }
        match c {
            b'>' => return Some(p + 1),
            b'"' | b'\'' => {
                quote = Some(c);
                p += 1;
            }
            b'<' => return None,
            b'\n' => {
                if is_blank_line_after_nl(bytes, p) {
                    return None;
                }
                p += 1;
            }
            b' ' | b'\t' | b'\r' | b'/' | b'=' | b':' | b'-' | b'_' | b'.' => {
                p += 1;
            }
            _ if c.is_ascii_alphanumeric() => {
                p += 1;
            }
            _ => return None,
        }
    }
    None
}

/// Detects a bare URL (`http://`, `https://`, `ftp://`, `file://`, `mailto:`, `www.`) starting at
/// `start`, returning its exclusive byte end. Stops at whitespace, ASCII delimiters, unbalanced
/// `)` / `]`, `|`, and non-ASCII characters so trailing CJK punctuation or prose like
/// `https://example.com/~alice（每 2~3 天）` never swallows `2~3`.
fn find_bare_url_end(raw: &str, start: usize) -> Option<usize> {
    let bytes = raw.as_bytes();
    let tail = &raw[start..];

    let prev = start.checked_sub(1).map(|ix| bytes[ix]);
    let prefix_len = if prev.is_none_or(|b| !b.is_ascii_alphanumeric()) {
        if tail
            .as_bytes()
            .get(..8)
            .is_some_and(|p| p.eq_ignore_ascii_case(b"https://"))
        {
            Some(8)
        } else if tail
            .as_bytes()
            .get(..7)
            .is_some_and(|p| p.eq_ignore_ascii_case(b"http://") || p.eq_ignore_ascii_case(b"file://"))
        {
            Some(7)
        } else if tail
            .as_bytes()
            .get(..6)
            .is_some_and(|p| p.eq_ignore_ascii_case(b"ftp://"))
        {
            Some(6)
        } else if tail
            .as_bytes()
            .get(..7)
            .is_some_and(|p| p.eq_ignore_ascii_case(b"mailto:"))
        {
            Some(7)
        } else if prev.is_none_or(|b| !matches!(b, b'.' | b'/'))
            && tail
                .as_bytes()
                .get(..4)
                .is_some_and(|p| p.eq_ignore_ascii_case(b"www."))
        {
            Some(4)
        } else {
            None
        }
    } else {
        None
    }?;

    let mut j = start + prefix_len;
    let mut paren_depth = 0usize;
    let mut bracket_depth = 0usize;
    while j < bytes.len() {
        let c = bytes[j];
        if c >= 0x80 || c <= 0x20 || c == 0x7f {
            break;
        }
        match c {
            b'<' | b'>' | b'"' | b'\'' | b'`' | b'{' | b'}' | b'|' | b'^' | b'\\' => break,
            b'(' => paren_depth += 1,
            b')' => {
                if paren_depth == 0 {
                    break;
                }
                paren_depth -= 1;
            }
            b'[' => bracket_depth += 1,
            b']' => {
                if bracket_depth == 0 {
                    break;
                }
                bracket_depth -= 1;
            }
            _ => {}
        }
        j += 1;
    }

    if j <= start + prefix_len {
        return None;
    }
    if prefix_len == 4 && !raw[start + 4..j].contains('.') {
        return None;
    }
    Some(j)
}

/// When positioned at `](` of an inline Markdown link `[label](destination)`, returns the exclusive
/// byte end of the URL destination token (e.g. `/~alice/doc.md`, `../~bak/a.md`, `path/a~b`) so
/// relative link destinations containing `~` are never escaped, while ordinary prose such as
/// `[步骤一](每 2~3 天带 4~6 份)` is left alone so `2~3` and `4~6` still get escaped.
fn find_markdown_link_dest_token_end(raw: &str, close_bracket: usize) -> Option<usize> {
    let bytes = raw.as_bytes();
    if bytes.get(close_bracket) != Some(&b']') || bytes.get(close_bracket + 1) != Some(&b'(') {
        return None;
    }
    let mut j = close_bracket + 2;
    while j < bytes.len() && matches!(bytes[j], b' ' | b'\t') {
        j += 1;
    }
    if j >= bytes.len() {
        return None;
    }
    if bytes[j] == b'<' {
        let mut k = j + 1;
        while k < bytes.len() && bytes[k] != b'>' {
            if matches!(bytes[k], b'<' | b'\n' | b'\r') {
                return None;
            }
            k += 1;
        }
        if k < bytes.len() && bytes[k] == b'>' {
            let after_gt = k + 1;
            let mut m = after_gt;
            while m < bytes.len() && matches!(bytes[m], b' ' | b'\t') {
                m += 1;
            }
            if matches!(bytes.get(m), Some(b')' | b'"' | b'\'')) {
                return Some(after_gt);
            }
        }
        return None;
    }
    let dest_start = j;
    let mut paren_depth = 0usize;
    while j < bytes.len() {
        let c = bytes[j];
        if c >= 0x80 || c <= 0x20 || c == 0x7f {
            break;
        }
        match c {
            b'\\' if j + 1 < bytes.len() && bytes[j + 1].is_ascii_punctuation() => {
                j += 2;
                continue;
            }
            b'(' => paren_depth += 1,
            b')' => {
                if paren_depth == 0 {
                    break;
                }
                paren_depth -= 1;
            }
            _ => {}
        }
        j += 1;
    }
    if j == dest_start {
        return None;
    }
    let dest = &raw[dest_start..j];
    // Require destination to terminate cleanly with `)` or optional title (` "..."` / ` '...'`) + `)`.
    let after = bytes.get(j).copied();
    let valid_tail = match after {
        Some(b')') => true,
        Some(b' ' | b'\t') => {
            let mut k = j;
            while k < bytes.len() && matches!(bytes[k], b' ' | b'\t') {
                k += 1;
            }
            match bytes.get(k).copied() {
                Some(b')') => true,
                Some(q @ (b'"' | b'\'')) => {
                    k += 1;
                    let mut closed = false;
                    while k < bytes.len() && !matches!(bytes[k], b'\n' | b'\r') {
                        if bytes[k] == b'\\' && k + 1 < bytes.len() {
                            k += 2;
                            continue;
                        }
                        if bytes[k] == q {
                            k += 1;
                            while k < bytes.len() && matches!(bytes[k], b' ' | b'\t') {
                                k += 1;
                            }
                            closed = bytes.get(k) == Some(&b')');
                            break;
                        }
                        k += 1;
                    }
                    closed
                }
                _ => false,
            }
        }
        _ => false,
    };
    if !valid_tail {
        return None;
    }
    let looks_like_dest = dest.contains('/')
        || dest.contains(':')
        || dest.starts_with('~')
        || dest.starts_with('#')
        || dest.contains('.');
    looks_like_dest.then_some(j)
}

/// Escapes isolated single `~` characters in prose to `\~` with lossless bidirectional UTF-8
/// byte-offset tracking (`WO-170`), returning `None` on the zero-allocation fast path whenever no
/// edits are required.
///
/// Strict invariants:
/// - Consecutive `~` runs of length `>= 2` (`~~...~~` strikethrough, `~~~` fences) stay untouched;
/// - Fenced code blocks (`` ``` `` and `~~~`), inline code spans (`` `...` ``), LaTeX math spans
///   (`$...$`, `$$...$$`, `\(...\)`, `\[...\]`), URLs/autolinks (`http://`, `https://`, `<...>`,
///   link destinations), and already-escaped `\~` are skipped verbatim;
/// - Idempotent: calling this function again on its own `display` output always returns `None`.
pub fn normalize_single_tilde_strikethrough(raw: &str) -> Option<NormalizedSingleTildeMarkdown> {
    if !may_contain_single_tilde(raw) {
        return None;
    }

    let bytes = raw.as_bytes();
    let math_spans = math::scan_latex_math_spans(raw);
    let mut math_ix = 0usize;

    let mut display = String::with_capacity(raw.len() + 8);
    let mut replacements: Vec<SingleTildeDisplayReplacement> = Vec::new();
    let mut i = 0usize;
    let mut at_line_start = true;
    // Active fenced code block: `(blockquote_depth, fence_byte, open_len)`.
    let mut active_fence: Option<(usize, u8, usize)> = None;

    while i < bytes.len() {
        while math_ix < math_spans.len() && math_spans[math_ix].range.start < i {
            math_ix += 1;
        }

        if at_line_start {
            let (line_end, next_line) = line_bounds_for_tilde(bytes, i);
            let line = &raw[i..line_end];

            if let Some((fence_bq_depth, fch, flen)) = active_fence {
                let (cur_bq_depth, inner) = strip_bq_and_indent_for_fence(line);
                if fence_bq_depth > 0 && cur_bq_depth < fence_bq_depth {
                    active_fence = None;
                } else {
                    display.push_str(&raw[i..next_line]);
                    if is_tilde_scan_fence_close(inner, fch, flen) {
                        active_fence = None;
                    }
                    i = next_line;
                    at_line_start = true;
                    continue;
                }
            }

            if let Some(fence) = parse_tilde_scan_fence_open(line) {
                active_fence = Some(fence);
                display.push_str(&raw[i..next_line]);
                i = next_line;
                at_line_start = true;
                continue;
            }

            if let Some(dest_end) = find_link_ref_def_destination_end(raw, i, line_end) {
                display.push_str(&raw[i..dest_end]);
                i = dest_end;
                at_line_start = false;
                continue;
            }

            at_line_start = false;
        }

        // Skip validated LaTeX math spans verbatim (`$...$`, `$$...$$`, `\(...\)`, `\[...\]`).
        if let Some(span) = math_spans.get(math_ix)
            && span.range.start == i
        {
            display.push_str(&raw[i..span.range.end]);
            at_line_start = span.range.end > 0 && bytes[span.range.end - 1] == b'\n';
            i = span.range.end;
            math_ix += 1;
            continue;
        }

        let b = bytes[i];
        if b == b'\n' {
            display.push('\n');
            i += 1;
            at_line_start = true;
            continue;
        }

        // Preserve CommonMark backslash escapes (`\~`, `\\`, `` \` ``, `\$`, `\<`, `\[`, ...).
        if b == b'\\' && i + 1 < bytes.len() && bytes[i + 1].is_ascii_punctuation() {
            display.push_str(&raw[i..i + 2]);
            i += 2;
            continue;
        }

        // Skip CommonMark inline code spans (`...`, ``...``, ...).
        if b == b'`' {
            let ticks = bytes[i..].iter().take_while(|&&c| c == b'`').count();
            if let Some(code_end) = find_inline_code_end_for_tilde(raw, i + ticks, ticks) {
                display.push_str(&raw[i..code_end]);
                at_line_start = code_end > 0 && bytes[code_end - 1] == b'\n';
                i = code_end;
            } else {
                display.push_str(&raw[i..i + ticks]);
                i += ticks;
            }
            continue;
        }

        // Skip angle-bracket autolinks (`<https://...>`, `<user~1@host>`), HTML comments, and HTML tags.
        if b == b'<'
            && let Some(tag_end) = find_angle_autolink_or_html_tag_end(raw, i)
        {
            display.push_str(&raw[i..tag_end]);
            at_line_start = tag_end > 0 && bytes[tag_end - 1] == b'\n';
            i = tag_end;
            continue;
        }

        // Skip bare URLs (`http://`, `https://`, `ftp://`, `file://`, `mailto:`, `www.`).
        if matches!(b, b'h' | b'H' | b'f' | b'F' | b'm' | b'M' | b'w' | b'W')
            && let Some(url_end) = find_bare_url_end(raw, i)
        {
            display.push_str(&raw[i..url_end]);
            i = url_end;
            continue;
        }

        // Preserve relative/root-relative inline Markdown link destinations `[label](dest)`.
        if b == b']'
            && let Some(dest_end) = find_markdown_link_dest_token_end(raw, i)
        {
            display.push_str(&raw[i..dest_end]);
            i = dest_end;
            continue;
        }

        // Isolated single `~` -> `\~`; runs of `>= 2` tildes (`~~...~~`, `~~~`) stay verbatim.
        if b == b'~' {
            let run = bytes[i..].iter().take_while(|&&c| c == b'~').count();
            if run >= 2 {
                display.push_str(&raw[i..i + run]);
                i += run;
            } else {
                let display_start = display.len();
                display.push_str("\\~");
                let display_end = display.len();
                replacements.push(SingleTildeDisplayReplacement {
                    raw_start: i,
                    raw_end: i + 1,
                    display_start,
                    display_end,
                });
                i += 1;
            }
            continue;
        }

        if b < 0x80 {
            display.push(b as char);
            i += 1;
        } else {
            let ch = raw[i..].chars().next().expect("valid utf-8 char boundary");
            display.push(ch);
            i += ch.len_utf8();
        }
    }

    if replacements.is_empty() {
        return None;
    }

    Some(NormalizedSingleTildeMarkdown {
        display,
        replacements,
    })
}

/// Parsed standalone `mdast::Node::FootnoteDefinition` handled by [`FootnoteDefinitionPlugin`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedFootnoteDefinition {
    pub label: SharedString,
    pub body_text: SharedString,
}

/// Parses an `mdast::Node::FootnoteDefinition` into a [`ParsedFootnoteDefinition`] so it is
/// never discarded as `BlockNode::Unknown`.
pub fn parse_footnote_definition_node(
    node: &mdast::Node,
    raw_source: Option<&str>,
) -> Option<ParsedFootnoteDefinition> {
    let mdast::Node::FootnoteDefinition(def) = node else {
        return None;
    };
    let label = def
        .label
        .as_deref()
        .unwrap_or(&def.identifier)
        .trim()
        .to_string();
    let mut body = String::new();
    for (idx, child) in def.children.iter().enumerate() {
        if idx > 0 {
            body.push('\n');
        }
        collect_node_plain_text(child, &mut body);
    }
    let body = body.trim().to_string();
    let body_text = if !body.is_empty() {
        body
    } else {
        raw_source.unwrap_or("").trim().to_string()
    };
    if label.is_empty() && body_text.is_empty() {
        return None;
    }
    Some(ParsedFootnoteDefinition {
        label: SharedString::from(label),
        body_text: SharedString::from(body_text),
    })
}

struct FootnoteDefinitionPlugin {
    single_tilde_escapes: Option<SharedSingleTildeEscapeMap>,
}

impl MarkdownPlugin for FootnoteDefinitionPlugin {
    fn is_block(&self) -> bool {
        true
    }

    fn name(&self) -> &str {
        WORKBENCH_FOOTNOTE_DEF_BLOCK_NAME
    }

    fn parse(
        &self,
        node: &mdast::Node,
        parse_cx: &MarkdownParseContext<'_>,
    ) -> Option<MarkdownNode> {
        let span = node
            .position()
            .map(|pos| (parse_cx.offset() + pos.start.offset)..(parse_cx.offset() + pos.end.offset));
        let raw_src = parse_cx.node_source(node);
        let restored_src = raw_src.and_then(|src| {
            self.single_tilde_escapes
                .as_ref()
                .and_then(|map| map.restore_node_source(span.clone(), src))
        });
        let clean_src = restored_src.as_deref().or(raw_src);
        let parsed = parse_footnote_definition_node(node, clean_src)?;
        let plain = SharedString::from(format!("[{}] {}", parsed.label, parsed.body_text));
        let md = SharedString::from(
            clean_src
                .map(ToString::to_string)
                .unwrap_or_else(|| format!("[^{}]: {}", parsed.label, parsed.body_text)),
        );
        Some(
            MarkdownNode::new(WORKBENCH_FOOTNOTE_DEF_BLOCK_NAME, parsed)
                .text(plain)
                .markdown(md),
        )
    }

    fn render(&self, node: &MarkdownNode, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        let Some(parsed) = node.data::<ParsedFootnoteDefinition>() else {
            return div().into_any_element();
        };
        let theme = cx.global::<GpuiTheme>().clone();
        let ui_px = px(theme.typo.ui_size.max(MIN_FONT_SIZE_DIP));
        let prose_px = px(theme.typo.prose_size.max(MIN_FONT_SIZE_DIP));

        div()
            .w_full()
            .min_w_0()
            .px(px(10.))
            .py(px(6.))
            .rounded(theme.r_control)
            .bg(theme.inset)
            .border_1()
            .border_color(theme.line)
            .flex()
            .flex_row()
            .items_start()
            .gap(px(8.))
            .child(
                div()
                    .flex_shrink_0()
                    .px(px(7.))
                    .py(px(1.))
                    .rounded(theme.r_chip)
                    .bg(theme.accent_soft)
                    .text_size(ui_px)
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(theme.accent_ink)
                    .child(format!("[{}]", parsed.label)),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .text_size(prose_px)
                    .line_height(px(theme.typo.prose_line_height_dip()))
                    .text_color(theme.text_muted)
                    .child(parsed.body_text.clone()),
            )
            .into_any_element()
    }
}

// ============================================================================
// Unified Diff / Patch Block (` ```diff ` / ` ```patch `) Semantic Coloring
// ============================================================================

/// Semantic category for one line inside a ` ```diff ` or ` ```patch ` code block.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiffLineKind {
    FileHeader,
    HunkHeader,
    Addition,
    Deletion,
    Context,
}

/// Classifies one line of a unified diff / patch payload cleanly.
pub fn classify_diff_line(line: &str) -> DiffLineKind {
    if line.starts_with("diff --git ")
        || line.starts_with("index ")
        || line.starts_with("+++ ")
        || line == "+++"
        || line.starts_with("--- ")
        || line == "---"
        || line.starts_with("new file mode ")
        || line.starts_with("deleted file mode ")
        || line.starts_with("rename from ")
        || line.starts_with("rename to ")
    {
        DiffLineKind::FileHeader
    } else if line.starts_with("@@") {
        DiffLineKind::HunkHeader
    } else if line.starts_with('+') {
        DiffLineKind::Addition
    } else if line.starts_with('-') {
        DiffLineKind::Deletion
    } else {
        DiffLineKind::Context
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedDiffLine {
    pub kind: DiffLineKind,
    pub text: SharedString,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedDiffBlock {
    pub lang: SharedString,
    pub raw_code: SharedString,
    pub lines: Vec<ParsedDiffLine>,
    pub additions: usize,
    pub deletions: usize,
    pub max_line_chars: usize,
}

/// Parses a `diff` or `patch` fenced code payload into classified semantic lines.
pub fn parse_diff_code_block(lang: Option<&str>, code: &str) -> Option<ParsedDiffBlock> {
    let l = lang?.trim();
    if !(l.eq_ignore_ascii_case("diff") || l.eq_ignore_ascii_case("patch")) {
        return None;
    }
    let line_count = code.lines().count();
    if line_count == 0 || line_count > MAX_CUSTOM_DIFF_LINES {
        return None;
    }

    let mut lines = Vec::with_capacity(line_count);
    let mut additions = 0usize;
    let mut deletions = 0usize;
    let mut max_line_chars = 0usize;

    for raw_line in code.lines() {
        let clean = raw_line.strip_suffix('\r').unwrap_or(raw_line);
        let kind = classify_diff_line(clean);
        match kind {
            DiffLineKind::Addition => additions += 1,
            DiffLineKind::Deletion => deletions += 1,
            _ => {}
        }
        max_line_chars = max_line_chars.max(clean.chars().count());
        lines.push(ParsedDiffLine {
            kind,
            text: SharedString::from(clean.to_string()),
        });
    }

    Some(ParsedDiffBlock {
        lang: SharedString::from(l.to_ascii_lowercase()),
        raw_code: SharedString::from(code.to_string()),
        lines,
        additions,
        deletions,
        max_line_chars,
    })
}

struct DiffBlockUiState {
    scroll_handle: ScrollHandle,
}

struct DiffCodePlugin {
    item_id: String,
    shell: Option<WeakEntity<WorkbenchShell>>,
}

impl MarkdownPlugin for DiffCodePlugin {
    fn is_block(&self) -> bool {
        true
    }

    fn name(&self) -> &str {
        WORKBENCH_DIFF_BLOCK_NAME
    }

    fn parse(
        &self,
        node: &mdast::Node,
        parse_cx: &MarkdownParseContext<'_>,
    ) -> Option<MarkdownNode> {
        let mdast::Node::Code(code) = node else {
            return None;
        };
        let parsed = parse_diff_code_block(code.lang.as_deref(), &code.value)?;
        let plain = parsed.raw_code.clone();
        let md = SharedString::from(
            parse_cx
                .node_source(node)
                .map(ToString::to_string)
                .unwrap_or_else(|| format!("```{}\n{}\n```", parsed.lang, parsed.raw_code)),
        );
        Some(
            MarkdownNode::new(WORKBENCH_DIFF_BLOCK_NAME, parsed)
                .text(plain)
                .markdown(md),
        )
    }

    fn render(&self, node: &MarkdownNode, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let Some(parsed) = node.data::<ParsedDiffBlock>() else {
            return div().into_any_element();
        };

        let theme = cx.global::<GpuiTheme>().clone();
        let is_dark = theme.mode == ThemeMode::Dark;
        let ui_px = px(theme.typo.ui_size.max(MIN_FONT_SIZE_DIP));
        let code_px_f32 = theme.typo.code_size.max(MIN_FONT_SIZE_DIP);
        let code_px = px(code_px_f32);
        let line_h = px(theme.typo.code_line_height.max(code_px_f32 * 1.45));

        let span_key = node.source_range().map(|r| r.start as u64).unwrap_or(0);
        let block_key = SharedString::from(format!("msg-diff-{}-{span_key}", self.item_id));
        let copy_fb_key = format!("diff:{}:{span_key}", self.item_id);
        let is_copied = self
            .shell
            .as_ref()
            .and_then(WeakEntity::upgrade)
            .is_some_and(|sh| sh.read(cx).copied_feedback_key() == Some(copy_fb_key.as_str()));

        let block_state = window.use_keyed_state(
            ElementId::Name(SharedString::from(format!("{block_key}-state"))),
            cx,
            |_, _| DiffBlockUiState {
                scroll_handle: ScrollHandle::default(),
            },
        );
        let scroll_handle = block_state.read(cx).scroll_handle.clone();
        let is_overflowing = f32::from(
            (scroll_handle.content_size().width - scroll_handle.viewport_bounds().size.width)
                .max(px(0.)),
        ) > 0.5;

        let estimated_track_w = ((parsed.max_line_chars as f32) * (code_px_f32 * 0.64) + 32.0)
            .max(240.0)
            .ceil();

        let add_bg = theme.good.opacity(if is_dark { 0.16 } else { 0.13 });
        let del_bg = theme.bad.opacity(if is_dark { 0.16 } else { 0.13 });
        let hunk_bg = theme.brand.opacity(if is_dark { 0.15 } else { 0.10 });
        let hdr_bg = theme.panel.opacity(0.75);

        let copy_shell = self.shell.clone();
        let diff_for_copy = parsed.raw_code.to_string();
        let header_label = if parsed.lang.as_ref() == "patch" {
            "Patch"
        } else {
            "Diff"
        };

        div()
            .id(ElementId::Name(SharedString::from(format!(
                "{block_key}-card"
            ))))
            .w_full()
            .min_w_0()
            .rounded(theme.r_lg)
            .bg(theme.inset)
            .border_1()
            .border_color(theme.line)
            .overflow_hidden()
            .flex()
            .flex_col()
            // Top bar (`wo_003`: >= 15px UI font size)
            .child(
                div()
                    .w_full()
                    .min_w_0()
                    .px(px(12.))
                    .py(px(7.))
                    .bg(theme.raised)
                    .border_b_1()
                    .border_color(theme.line)
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .gap(px(8.))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(8.))
                            .child(
                                svg()
                                    .path(IconName::FileDiff.path())
                                    .size(px(14.))
                                    .flex_shrink_0()
                                    .text_color(theme.text_muted),
                            )
                            .child(
                                div()
                                    .text_size(ui_px)
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(theme.text)
                                    .child(header_label),
                            )
                            .when(parsed.additions > 0, |row| {
                                row.child(
                                    div()
                                        .font(theme.fonts.mono_font.clone())
                                        .text_size(ui_px)
                                        .text_color(theme.good_ink)
                                        .child(format!("+{}", parsed.additions)),
                                )
                            })
                            .when(parsed.deletions > 0, |row| {
                                row.child(
                                    div()
                                        .font(theme.fonts.mono_font.clone())
                                        .text_size(ui_px)
                                        .text_color(theme.signal_error_ink)
                                        .child(format!("-{}", parsed.deletions)),
                                )
                            }),
                    )
                    .child(
                        div()
                            .id(ElementId::Name(SharedString::from(format!(
                                "{block_key}-copy"
                            ))))
                            .flex_shrink_0()
                            .h(px(28.))
                            .px(px(9.))
                            .rounded(theme.r_control)
                            .bg(if is_copied {
                                theme.signal_success.opacity(0.12)
                            } else {
                                theme.panel
                            })
                            .border_1()
                            .border_color(if is_copied {
                                theme.signal_success.opacity(0.42)
                            } else {
                                theme.line
                            })
                            .cursor_pointer()
                            .hover(|s| s.bg(theme.hover).border_color(theme.line_strong))
                            .active(|s| s.bg(theme.active))
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(4.))
                            .on_mouse_down(MouseButton::Left, |_, _, cx| {
                                GlobalState::suppress_text_selection(cx);
                                cx.stop_propagation();
                            })
                            .on_click(move |_, _, cx| {
                                cx.stop_propagation();
                                if let Some(sh) = copy_shell.as_ref().and_then(WeakEntity::upgrade)
                                {
                                    sh.update(cx, |this, cx| {
                                        this.copy_text_to_clipboard(
                                            copy_fb_key.clone(),
                                            diff_for_copy.clone(),
                                            cx,
                                        );
                                    });
                                } else {
                                    cx.write_to_clipboard(ClipboardItem::new_string(
                                        diff_for_copy.clone(),
                                    ));
                                }
                            })
                            .child(
                                svg()
                                    .path(if is_copied {
                                        IconName::Check.path()
                                    } else {
                                        IconName::Copy.path()
                                    })
                                    .size(px(14.))
                                    .text_color(if is_copied {
                                        theme.good_ink
                                    } else {
                                        theme.text_muted
                                    }),
                            )
                            .child(
                                div()
                                    .text_size(ui_px)
                                    .text_color(if is_copied {
                                        theme.good_ink
                                    } else {
                                        theme.text_muted
                                    })
                                    .child(if is_copied { "已复制" } else { "复制代码" }),
                            ),
                    ),
            )
            // Horizontally scrollable monospace diff body
            .child(
                div()
                    .w_full()
                    .min_w_0()
                    .relative()
                    .child(
                        div()
                            .id(ElementId::Name(SharedString::from(format!(
                                "{block_key}-viewport"
                            ))))
                            .w_full()
                            .min_w_0()
                            .overflow_hidden()
                            .track_scroll(&scroll_handle)
                            .when(is_overflowing, |el| el.pb(px(12.)))
                            .child(
                                div()
                                    .min_w_full()
                                    .w(px(estimated_track_w))
                                    .py(px(6.))
                                    .flex()
                                    .flex_col()
                                    .font(theme.fonts.mono_font.clone())
                                    .text_size(code_px)
                                    .line_height(line_h)
                                    .children(parsed.lines.iter().map(|line| {
                                        let (row_bg, fg, bar_color, bold) = match line.kind {
                                            DiffLineKind::Addition => {
                                                (Some(add_bg), theme.good_ink, Some(theme.good), false)
                                            }
                                            DiffLineKind::Deletion => (
                                                Some(del_bg),
                                                theme.signal_error_ink,
                                                Some(theme.bad),
                                                false,
                                            ),
                                            DiffLineKind::HunkHeader => {
                                                (Some(hunk_bg), theme.accent_ink, Some(theme.brand), true)
                                            }
                                            DiffLineKind::FileHeader => {
                                                (Some(hdr_bg), theme.text_muted, None, true)
                                            }
                                            DiffLineKind::Context => (None, theme.text, None, false),
                                        };
                                        let display_line = if line.text.is_empty() {
                                            SharedString::from(" ")
                                        } else {
                                            line.text.clone()
                                        };
                                        div()
                                            .relative()
                                            .w_full()
                                            .px(px(12.))
                                            .when_some(row_bg, |r, bg| r.bg(bg))
                                            .text_color(fg)
                                            .when(bold, |r| r.font_weight(FontWeight::MEDIUM))
                                            .whitespace_nowrap()
                                            .when_some(bar_color, |r, c| {
                                                r.child(
                                                    div()
                                                        .absolute()
                                                        .top_0()
                                                        .bottom_0()
                                                        .left_0()
                                                        .w(px(2.5))
                                                        .bg(c),
                                                )
                                            })
                                            .child(display_line)
                                    })),
                            ),
                    )
                    .child(table::horizontal_wheel_area(
                        ElementId::Name(SharedString::from(format!("{block_key}-wheel"))),
                        &scroll_handle,
                    ))
                    .when(is_overflowing, |box_el| {
                        box_el.child(
                            div().absolute().inset_0().child(
                                Scrollbar::horizontal(&scroll_handle)
                                    .id(ElementId::Name(SharedString::from(format!(
                                        "{block_key}-scrollbar"
                                    ))))
                                    .mode(ScrollbarMode::Always)
                                    .viewport_from_layout(),
                            ),
                        )
                    }),
            )
            .into_any_element()
    }
}

// ============================================================================
// Unified `MarkdownExtensions` Attachment Helper
// ============================================================================

/// Attaches all WO-163 rich Markdown plugins and native GitHub Callout surfaces onto `extensions`.
pub fn attach_rich_markdown_extensions(
    mut extensions: MarkdownExtensions,
    item_id: String,
    allow_anchor_links: bool,
    available_width_px: f32,
    shell: Option<WeakEntity<WorkbenchShell>>,
    single_tilde_escapes: Option<SharedSingleTildeEscapeMap>,
) -> MarkdownExtensions {
    // 1. Native `block_surface` for all 5 GitHub Alerts (`> [!NOTE]` .. `> [!CAUTION]`)
    //    preserving inline selection, WO-050 range highlights, and WO-161 LaTeX math.
    for kind in CalloutKind::ALL {
        extensions = extensions.block_surface(kind.surface_name(), move |_window, cx| {
            let theme = cx.global::<GpuiTheme>().clone();
            build_callout_container(&theme, kind, kind.default_title().to_string())
        });
    }

    // 2. Fallback plugin for titled/nested Callouts, Mermaid & SVG diagrams, FootnoteDefinition,
    //    unified diff/patch semantic blocks, and WO-208 local Markdown image thumbnails.
    extensions
        .plugin(TitledCalloutPlugin {
            item_id: item_id.clone(),
            allow_anchor_links,
            shell: shell.clone(),
            single_tilde_escapes: single_tilde_escapes.clone(),
        })
        .plugin(DiagramCodePlugin {
            item_id: item_id.clone(),
            available_width_px,
            shell: shell.clone(),
        })
        .plugin(FootnoteDefinitionPlugin {
            single_tilde_escapes,
        })
        .plugin(DiffCodePlugin {
            item_id: item_id.clone(),
            shell: shell.clone(),
        })
        .plugin(crate::thread::image_lightbox::LocalImageBlockPlugin {
            item_id: item_id.clone(),
            shell: shell.clone(),
        })
        .plugin(crate::thread::image_lightbox::LocalImageInlinePlugin { item_id, shell })
}

#[cfg(test)]
pub(crate) fn verify_wo163_rich_markdown_headless(cx: &mut App) {
    // 1. Paired footnotes render cleanly via `TextViewState::markdown` without dropping content.
    let paired_md = "正文引用了第一条脚注[^1]与第二条[^note]。\n\n[^1]: 第一条脚注完整内容。\n[^note]: 第二条脚注说明。";
    let tv_paired = cx.new(|cx| TextViewState::markdown(paired_md, cx));
    let rendered_paired = tv_paired.read(cx).rendered_text().as_str().to_string();
    assert!(
        rendered_paired.contains("第一条脚注完整内容"),
        "paired footnote definition must be rendered, got: {rendered_paired:?}"
    );
    assert!(
        rendered_paired.contains("第二条脚注说明"),
        "named footnote definition must be rendered, got: {rendered_paired:?}"
    );

    // 2. Unreferenced footnote definitions protected via `normalize_unreferenced_footnotes` never drop.
    let orphan_md = "主正文。\n\n[^orphan]: 独立脚注条目不能被静默吞掉。";
    let norm = normalize_unreferenced_footnotes(orphan_md)
        .expect("unreferenced footnote definition must be protected");
    let tv_orphan = cx.new(|cx| TextViewState::markdown(&norm.display, cx));
    let rendered_orphan = tv_orphan.read(cx).rendered_text().as_str().to_string();
    assert!(
        rendered_orphan.contains("独立脚注条目不能被静默吞掉"),
        "unreferenced footnote content must remain visible, got: {rendered_orphan:?}"
    );

    // 3. DiagramLightbox initializes closed and closes cleanly.
    let lb = cx.new(|_| DiagramLightbox::new());
    assert!(!lb.read(cx).is_open());
    lb.update(cx, |view, cx| view.close(cx));
    assert!(!lb.read(cx).is_open());
}

#[cfg(test)]
mod tests {
    use super::*;

    fn assert_valid_diagram_image(rendered: &RenderedDiagram, label: &str) {
        assert!(rendered.device_width > 0, "{label}: device_width must be > 0");
        assert!(rendered.device_height > 0, "{label}: device_height must be > 0");
        assert!(
            rendered.device_width <= MAX_DIAGRAM_TEXTURE_DIM_PX
                && rendered.device_height <= MAX_DIAGRAM_TEXTURE_DIM_PX,
            "{label}: dimensions {}x{} exceed cap",
            rendered.device_width,
            rendered.device_height
        );
        assert!(
            (rendered.device_width as u64) * (rendered.device_height as u64)
                <= MAX_DIAGRAM_TEXTURE_PIXELS,
            "{label}: pixel count exceeds cap"
        );
        assert!(
            rendered.logical_width_px >= 1.0 && rendered.logical_height_px >= 1.0,
            "{label}: logical dimensions must be >= 1"
        );
        let size = rendered.image.size(0);
        assert_eq!(size.width.0 as u32, rendered.device_width, "{label}: frame width");
        assert_eq!(size.height.0 as u32, rendered.device_height, "{label}: frame height");
        let bytes = rendered
            .image
            .as_bytes(0)
            .expect("RenderImage frame 0 must expose BGRA bytes");
        assert_eq!(
            bytes.len(),
            (rendered.device_width as usize) * (rendered.device_height as usize) * 4,
            "{label}: BGRA buffer byte length"
        );
        let non_empty_pixels = bytes.chunks_exact(4).filter(|px| px[3] > 0).count();
        assert!(
            non_empty_pixels > 0,
            "{label}: rendered diagram must contain visible non-transparent pixels"
        );
    }

    #[test]
    fn wo163_mermaid_renders_cjk_flowchart_to_dark_light_bgra_render_image() {
        let cjk_flowchart = r#"flowchart TD
    A["1. 数据来源（你在 UI / CLI 里配的东西）"] --> B["2. 规则解析与校验"]
    B -->|通过| C["3. 渲染引擎输出"]
    B -->|失败| D["4. 平滑回退源码"]"#;

        assert!(may_contain_diagram_block(&format!(
            "```mermaid\n{cjk_flowchart}\n```"
        )));
        assert!(is_valid_mermaid_source(cjk_flowchart));
        assert!(
            !resolved_svg_cjk_font_family().is_empty(),
            "system fontdb must resolve a non-empty font family"
        );

        // Dark and Light themes both produce valid, non-empty BGRA RenderImages with distinct pixels.
        let dark = render_mermaid_to_render_image(cjk_flowchart, true)
            .expect("Dark mode CJK flowchart must render");
        let light = render_mermaid_to_render_image(cjk_flowchart, false)
            .expect("Light mode CJK flowchart must render");
        assert_valid_diagram_image(&dark, "mermaid/dark");
        assert_valid_diagram_image(&light, "mermaid/light");
        assert_ne!(
            dark.image.as_bytes(0),
            light.image.as_bytes(0),
            "Dark and Light Mermaid renders must adapt palette rather than producing identical frames"
        );

        // Unclosed streaming code fence stays excluded until closing ``` arrives.
        assert!(!is_closed_fenced_code_source(Some("```mermaid\nflowchart TD\nA-->B")));
        assert!(is_closed_fenced_code_source(Some("```mermaid\nflowchart TD\nA-->B\n```")));

        // Bounded LRU cache hits reuse exact Arc<RenderImage> and evict oldest entry over capacity.
        let mut cache = DiagramRenderCache::new(2);
        assert_eq!(cache.capacity(), 2);
        assert!(cache.is_empty());

        let m1 = "flowchart LR\nA[入口] --> B[处理]";
        let m2 = "flowchart LR\nC[队列] --> D[归档]";
        let m3 = "flowchart LR\nE[完成] --> F[通知]";

        let k1 = DiagramCacheKey::new(DiagramKind::Mermaid, m1, true);
        let k2 = DiagramCacheKey::new(DiagramKind::Mermaid, m2, true);
        let k3 = DiagramCacheKey::new(DiagramKind::Mermaid, m3, true);

        let r1 = cache
            .get_or_render(DiagramKind::Mermaid, m1, true)
            .expect("m1 render");
        let _r2 = cache
            .get_or_render(DiagramKind::Mermaid, m2, true)
            .expect("m2 render");
        assert_eq!(cache.len(), 2);

        // Cache hit on m1 refreshes its recency and returns identical RenderImage pointer.
        let r1_hit = cache
            .get_or_render(DiagramKind::Mermaid, m1, true)
            .expect("m1 cache hit");
        assert!(Arc::ptr_eq(&r1.image, &r1_hit.image));

        // Inserting m3 evicts m2 (least recently used) and queues its GPU atlas drop.
        let _r3 = cache
            .get_or_render(DiagramKind::Mermaid, m3, true)
            .expect("m3 render");
        assert_eq!(cache.len(), 2);
        assert!(cache.contains_key(&k1));
        assert!(!cache.contains_key(&k2), "LRU entry m2 must be evicted");
        assert!(cache.contains_key(&k3));
        assert_eq!(
            cache.drain_evicted_images().len(),
            1,
            "evicted diagram image must be queued for window.drop_image"
        );
        assert!(cache.drain_evicted_images().is_empty());
    }

    #[test]
    fn wo163_svg_block_rasterizes_and_rejects_oversized_or_invalid_safely() {
        // 1. Valid SVG with standard XML namespace + solid red rect verifies BGRA byte order.
        let valid_svg = r##"<svg xmlns="http://www.w3.org/2000/svg" width="120" height="60" viewBox="0 0 120 60">
            <rect x="4" y="4" width="112" height="52" rx="8" fill="#dc322f"/>
            <text x="60" y="36" text-anchor="middle" fill="#ffffff" font-size="16">中文矢量</text>
        </svg>"##;
        assert!(validate_raw_svg_source(valid_svg).is_ok());
        assert!(!contains_external_svg_reference(valid_svg));

        let rendered = rasterize_svg_to_render_image(valid_svg, true)
            .expect("valid SVG must rasterize to 2x HiDPI BGRA RenderImage");
        assert_valid_diagram_image(&rendered, "svg/valid");
        assert_eq!(rendered.device_width, 240);
        assert_eq!(rendered.device_height, 120);

        // Verify BGRA ordering on solid red fill (#dc322f -> R=220, G=50, B=47 => BGRA [47, 50, 220, 255]).
        let bytes = rendered.image.as_bytes(0).unwrap();
        let has_bgra_red = bytes.chunks_exact(4).any(|px| {
            px[3] == 255
                && px[0].abs_diff(0x2f) <= 3
                && px[1].abs_diff(0x32) <= 3
                && px[2].abs_diff(0xdc) <= 3
        });
        assert!(has_bgra_red, "SVG red fill must convert cleanly into BGRA byte order");

        // 2. Malformed / unclosed / script / external-URI / oversized SVGs fail safely with Err (zero panic).
        let rejected_cases = [
            ("empty", ""),
            ("unclosed_stream", "<svg width=\"100\" height=\"100\"><rect"),
            ("invalid_xml", "<svg><broken></svg>"),
            (
                "script_tag",
                "<svg xmlns=\"http://www.w3.org/2000/svg\" width=\"100\" height=\"100\"><script>alert(1)</script></svg>",
            ),
            (
                "external_image_href",
                "<svg xmlns=\"http://www.w3.org/2000/svg\" width=\"100\" height=\"100\"><image href=\"https://evil.example/a.png\" width=\"10\" height=\"10\"/></svg>",
            ),
            (
                "external_file_href",
                "<svg xmlns=\"http://www.w3.org/2000/svg\" width=\"100\" height=\"100\"><image xlink:href=\"file:///etc/passwd\" width=\"10\" height=\"10\"/></svg>",
            ),
            (
                "css_external_url",
                "<svg xmlns=\"http://www.w3.org/2000/svg\" width=\"100\" height=\"100\"><rect style=\"fill:url(https://evil.example/x)\" width=\"10\" height=\"10\"/></svg>",
            ),
            (
                "oversized_dimensions",
                "<svg xmlns=\"http://www.w3.org/2000/svg\" width=\"50000\" height=\"50000\"><rect width=\"50000\" height=\"50000\" fill=\"#000\"/></svg>",
            ),
        ];

        for (case_name, svg) in rejected_cases {
            assert!(
                rasterize_svg_to_render_image(svg, true).is_err(),
                "SVG security/bounds case `{case_name}` must be rejected cleanly"
            );
        }

        // Source payload > MAX_DIAGRAM_SOURCE_BYTES is rejected before XML parsing.
        let huge_svg = format!(
            "<svg xmlns=\"http://www.w3.org/2000/svg\" width=\"10\" height=\"10\"><!-- {} --></svg>",
            "a".repeat(MAX_DIAGRAM_SOURCE_BYTES + 128)
        );
        assert!(rasterize_svg_to_render_image(&huge_svg, true).is_err());
    }

    #[test]
    fn wo163_github_callout_parses_all_five_variants_without_breaking_quotes_or_math() {
        let make_blockquote = |text: &str| mdast::Blockquote {
            children: vec![mdast::Node::Paragraph(mdast::Paragraph {
                children: vec![mdast::Node::Text(mdast::Text {
                    value: text.to_string(),
                    position: None,
                })],
                position: None,
            })],
            position: None,
        };

        // 1. All 5 variants parse case-insensitively with preserved body text and optional custom title.
        let variants = [
            ("[!NOTE]\n补充说明与 **加粗**", CalloutKind::Note, None),
            ("[!tip]\n小技巧提示", CalloutKind::Tip, None),
            ("[!Important]\n关键注意事项", CalloutKind::Important, None),
            ("[!WARNING] 自定义标题\n潜在风险说明", CalloutKind::Warning, Some("自定义标题")),
            ("[!caution]\n危险操作确认", CalloutKind::Caution, None),
        ];
        for (body, expected_kind, expected_title) in variants {
            let bq = make_blockquote(body);
            let parsed = parse_callout_from_mdast_blockquote(&bq, None)
                .unwrap_or_else(|| panic!("callout variant {expected_kind:?} must parse"));
            assert_eq!(parsed.kind, expected_kind);
            assert_eq!(parsed.custom_title.as_deref(), expected_title);
            assert!(
                !parsed.body_markdown.is_empty(),
                "callout body must be retained for {expected_kind:?}"
            );
        }

        // 2. Ordinary blockquotes, unknown markers, and escaped markers MUST NOT trigger Callout.
        let non_callouts = [
            ("普通引用段落\n第二行引用", Some("> 普通引用段落\n> 第二行引用")),
            ("[!UNKNOWN]\n未知标签保持普通引用", Some("> [!UNKNOWN]\n> 未知标签保持普通引用")),
            ("[!NOTE]\n转义标记不触发", Some("> \\[!NOTE]\n> 转义标记不触发")),
            ("[!NOTE]紧贴无空格", Some("> [!NOTE]紧贴无空格")),
        ];
        for (text, raw) in non_callouts {
            let bq = make_blockquote(text);
            assert!(
                parse_callout_from_mdast_blockquote(&bq, raw).is_none(),
                "non-callout blockquote must remain ordinary quote: {text:?}"
            );
        }

        // 3. WO-161 blockquote LaTeX display math (`> $$\n> x^2\n> $$`) is NEVER intercepted as Callout.
        let math_blockquote = mdast::Blockquote {
            children: vec![mdast::Node::Math(mdast::Math {
                value: "x^2".to_string(),
                position: None,
                meta: None,
            })],
            position: None,
        };
        assert!(
            parse_callout_from_mdast_blockquote(&math_blockquote, Some("> $$\n> x^2\n> $$"))
                .is_none(),
            "WO-161 blockquote LaTeX math must never be intercepted by Callout parser"
        );
        assert_eq!(
            math::parse_latex_segments("> $$\n> x^2\n> $$"),
            vec![
                math::MathSegment::Text("> ".into()),
                math::MathSegment::Display {
                    latex: "x^2".into(),
                    raw: "$$\n> x^2\n> $$".into(),
                },
            ]
        );
    }

    #[test]
    fn wo163_footnotes_and_diff_blocks_do_not_drop_content() {
        // 1. Paired footnotes require zero rewriting (handled natively by gpui-base with superscript + list).
        let paired = "结论详见脚注[^1]与补充[^ref-a]。\n\n[^1]: 第一条脚注内容。\n[^ref-a]: 第二条脚注内容。";
        assert!(may_contain_footnote(paired));
        assert!(
            normalize_unreferenced_footnotes(paired).is_none(),
            "paired footnotes must pass through untouched for native superscript & jump links"
        );

        // 2. Unreferenced footnote definitions are losslessly protected from silent dropping with exact WO-050 offsets.
        let unreferenced = "正文不含引用。\n\n[^orphan]: 这段独立脚注绝对不能被吞掉。";
        let norm = normalize_unreferenced_footnotes(unreferenced)
            .expect("unreferenced footnote definition must be escaped to stay visible");
        assert!(norm.display.contains(r"\[^orphan]: 这段独立脚注绝对不能被吞掉。"));
        let tail = "这段独立脚注绝对不能被吞掉。";
        let raw_start = unreferenced.find(tail).unwrap();
        let raw_end = raw_start + tail.len();
        let disp_range = norm.raw_to_display_range(raw_start..raw_end);
        assert_eq!(&norm.display[disp_range.clone()], tail);
        assert_eq!(
            norm.display_to_raw_range(disp_range, unreferenced.len()),
            raw_start..raw_end
        );

        // 3. Direct mdast::Node::FootnoteDefinition parses into a visible non-Unknown block node.
        let fn_def_node = mdast::Node::FootnoteDefinition(mdast::FootnoteDefinition {
            identifier: "1".to_string(),
            label: Some("1".to_string()),
            position: None,
            children: vec![mdast::Node::Paragraph(mdast::Paragraph {
                children: vec![mdast::Node::Text(mdast::Text {
                    value: "来自 AST 的脚注正文".to_string(),
                    position: None,
                })],
                position: None,
            })],
        });
        let parsed_def = parse_footnote_definition_node(&fn_def_node, Some("[^1]: 来自 AST 的脚注正文"))
            .expect("FootnoteDefinition must parse instead of becoming Unknown");
        assert_eq!(parsed_def.label.as_ref(), "1");
        assert_eq!(parsed_def.body_text.as_ref(), "来自 AST 的脚注正文");

        // 4. Unified diff / patch line classification (add / del / hunk / file header / context).
        let sample_diff = "\
diff --git a/src/app.rs b/src/app.rs
--- a/src/app.rs
+++ b/src/app.rs
@@ -10,4 +10,5 @@ fn render() {
 let unchanged = 1;
-let old_val = 2;
+let new_val = 3;
+let extra = 4;
";
        assert!(may_contain_diff_block(&format!("```diff\n{sample_diff}```")));
        let parsed_diff =
            parse_diff_code_block(Some("diff"), sample_diff).expect("diff block must parse");
        assert_eq!(parsed_diff.additions, 2);
        assert_eq!(parsed_diff.deletions, 1);

        let kinds: Vec<DiffLineKind> = parsed_diff.lines.iter().map(|l| l.kind).collect();
        assert_eq!(
            kinds,
            vec![
                DiffLineKind::FileHeader, // diff --git
                DiffLineKind::FileHeader, // --- a/src/app.rs
                DiffLineKind::FileHeader, // +++ b/src/app.rs
                DiffLineKind::HunkHeader, // @@ ... @@
                DiffLineKind::Context,    //  let unchanged = 1;
                DiffLineKind::Deletion,   // -let old_val = 2;
                DiffLineKind::Addition,   // +let new_val = 3;
                DiffLineKind::Addition,   // +let extra = 4;
            ]
        );
        assert!(parse_diff_code_block(Some("patch"), sample_diff).is_some());
        assert!(parse_diff_code_block(Some("rust"), sample_diff).is_none());
    }

    #[test]
    fn wo170_single_tilde_escape_rules_and_skips() {
        // 1. Zero-allocation fast path on text without `~`.
        assert!(!may_contain_single_tilde("普通中文正文，不含波浪号。"));
        assert!(normalize_single_tilde_strikethrough("普通中文正文，不含波浪号。").is_none());

        // 2. Repro sentence: isolated single `~` in Chinese numeric ranges escaped to `\~`.
        let repro = "携带节奏（完美贴合每 2~3 天带 4~6 份）：";
        let norm_repro = normalize_single_tilde_strikethrough(repro)
            .expect("single-tilde Chinese range must be escaped");
        assert_eq!(norm_repro.display, r"携带节奏（完美贴合每 2\~3 天带 4\~6 份）：");
        assert_eq!(norm_repro.replacements.len(), 2);
        // Strictly idempotent.
        assert!(
            normalize_single_tilde_strikethrough(&norm_repro.display).is_none(),
            "normalizer must be strictly idempotent"
        );

        // 3. Standard double-tilde strikethrough & >= 2 tilde runs stay completely untouched.
        assert!(normalize_single_tilde_strikethrough("这是 ~~删除线~~ 文本").is_none());
        assert!(normalize_single_tilde_strikethrough("三个 ~~~波浪号~~~ 不动").is_none());

        // 4. Mixed prose: single `~` escaped while `~~旧方案~~` stays intact.
        let mixed = "每 2~3 天 ~~旧方案~~ 4~6 份";
        let norm_mixed =
            normalize_single_tilde_strikethrough(mixed).expect("mixed prose must escape single ~");
        assert_eq!(norm_mixed.display, r"每 2\~3 天 ~~旧方案~~ 4\~6 份");
        assert!(normalize_single_tilde_strikethrough(&norm_mixed.display).is_none());

        // 5. Fenced code blocks (``` and ~~~, including blockquoted & indented) skipped verbatim.
        let fenced_backtick = "```bash\ncd ~/work\necho 2~3\n```";
        assert!(normalize_single_tilde_strikethrough(fenced_backtick).is_none());
        let fenced_tilde = "~~~txt\n每 2~3 天带 4~6 份\n~~~";
        assert!(normalize_single_tilde_strikethrough(fenced_tilde).is_none());
        let fenced_then_prose = "> ~~~rust\n> let x = ~1;\n> ~~~\n\n每 2~3 天带 4~6 份";
        let norm_fenced = normalize_single_tilde_strikethrough(fenced_then_prose)
            .expect("prose after tilde fence must still be escaped");
        assert_eq!(
            norm_fenced.display,
            "> ~~~rust\n> let x = ~1;\n> ~~~\n\n每 2\\~3 天带 4\\~6 份"
        );

        // 6. Inline code spans skipped verbatim (single/double backticks), unmatched backtick does not swallow prose.
        let inline_code = "路径 `~/config` 与 ``2~3`` 不变，正文每 2~3 天带 4~6 份";
        let norm_code = normalize_single_tilde_strikethrough(inline_code).unwrap();
        assert_eq!(
            norm_code.display,
            r"路径 `~/config` 与 ``2~3`` 不变，正文每 2\~3 天带 4\~6 份"
        );
        let unmatched_tick = "这里的 ` 不是代码，每 2~3 天带 4~6 份";
        assert_eq!(
            normalize_single_tilde_strikethrough(unmatched_tick)
                .unwrap()
                .display,
            r"这里的 ` 不是代码，每 2\~3 天带 4\~6 份"
        );

        // 7. LaTeX math ($...$, $$...$$, \(...\), \[...\]) skipped while currency $100~200 still escapes.
        let math_doc =
            "公式 $a ~ b$、$$c ~ d$$、\\(e ~ f\\)、\\[g ~ h\\] 不变，预算 $100~200，每 2~3 天";
        let norm_math = normalize_single_tilde_strikethrough(math_doc).unwrap();
        assert_eq!(
            norm_math.display,
            r"公式 $a ~ b$、$$c ~ d$$、\(e ~ f\)、\[g ~ h\] 不变，预算 $100\~200，每 2\~3 天"
        );
        let bq_math = "> $$\n> a ~ b\n> $$\n\n每 2~3 天";
        assert_eq!(
            normalize_single_tilde_strikethrough(bq_math).unwrap().display,
            "> $$\n> a ~ b\n> $$\n\n每 2\\~3 天"
        );

        // 8. URLs, autolinks (<...>), Markdown link destinations, HTML tags skipped; prose < > not misclassified.
        let url_doc = concat!(
            "详见 https://example.com/~alice/a~b（每 2~3 天），",
            "以及 http://127.0.0.1:8080/~dev 和 <https://example.com/~bob> 与 <user~1@example.com>，",
            "[每 2~3 天更新](/~alice/doc.md) 和 [空格](<../my docs/~a.md>)，",
            "<a href=\"https://example.com/~tag\">每 4~6 份</a>；",
            "当 x < 5 时，每 2~3 天带 4~6 份，直到 y > 10。"
        );
        let norm_url = normalize_single_tilde_strikethrough(url_doc).unwrap();
        assert_eq!(
            norm_url.display,
            concat!(
                r"详见 https://example.com/~alice/a~b（每 2\~3 天），",
                r"以及 http://127.0.0.1:8080/~dev 和 <https://example.com/~bob> 与 <user~1@example.com>，",
                r"[每 2\~3 天更新](/~alice/doc.md) 和 [空格](<../my docs/~a.md>)，",
                r#"<a href="https://example.com/~tag">每 4\~6 份</a>；"#,
                r"当 x < 5 时，每 2\~3 天带 4\~6 份，直到 y > 10。"
            )
        );
        assert!(normalize_single_tilde_strikethrough("[home]: /~alice/index.html").is_none());
        // Footnote definitions are prose (not link reference defs), so ranges inside them DO escape.
        assert_eq!(
            normalize_single_tilde_strikethrough("[^1]: 每 2~3 天带 4~6 份")
                .unwrap()
                .display,
            r"[^1]: 每 2\~3 天带 4\~6 份"
        );

        // 9. Already-escaped `\~` preserved untouched; `\\~` escapes the unescaped trailing `~`.
        assert!(normalize_single_tilde_strikethrough(r"已转义 2\~3 与 4\~6").is_none());
        assert!(normalize_single_tilde_strikethrough(r"三个反斜杠 \\\~ 不重复转义").is_none());
        assert_eq!(
            normalize_single_tilde_strikethrough(r"双反斜杠 \\~ 后的单波浪号")
                .unwrap()
                .display,
            r"双反斜杠 \\\~ 后的单波浪号"
        );
    }

    #[test]
    fn wo170_single_tilde_bidirectional_offset_mapping_roundtrip() {
        let raw = "携带节奏（完美贴合每 2~3 天 ~~旧方案~~ 4~6 份）：";
        let norm = normalize_single_tilde_strikethrough(raw).expect("normalized");
        assert_eq!(norm.display, r"携带节奏（完美贴合每 2\~3 天 ~~旧方案~~ 4\~6 份）：");

        // Every UTF-8 char boundary in `raw` maps forward to a valid boundary in `display` and back identically.
        for (raw_pos, _) in raw.char_indices().chain(std::iter::once((raw.len(), '\0'))) {
            let disp_pos = norm.raw_to_display_offset(raw_pos);
            assert!(
                norm.display.is_char_boundary(disp_pos),
                "display offset {disp_pos} for raw {raw_pos} must be a UTF-8 char boundary"
            );
            assert_eq!(
                norm.display_to_raw_offset(disp_pos, raw.len()),
                raw_pos,
                "roundtrip mismatch at raw offset {raw_pos}"
            );
        }

        // Verify range roundtrips before, across, between, and after escaped tildes.
        for phrase in [
            "携带节奏",
            "2~3",
            "每 2~3 天",
            "~~旧方案~~",
            "4~6 份",
            "份）：",
            raw,
        ] {
            let raw_start = raw.find(phrase).expect("phrase in raw");
            let raw_end = raw_start + phrase.len();
            let disp_range = norm.raw_to_display_range(raw_start..raw_end);
            assert_eq!(
                norm.display_to_raw_range(disp_range.clone(), raw.len()),
                raw_start..raw_end,
                "range roundtrip failed for {phrase:?}"
            );
            if !phrase.contains('~') || phrase == "~~旧方案~~" {
                assert_eq!(&norm.display[disp_range], phrase);
            }
        }

        // Titled callout AST plain text must not leak `\~` into clipboard copy text.
        let callout_bq = mdast::Blockquote {
            children: vec![mdast::Node::Paragraph(mdast::Paragraph {
                children: vec![mdast::Node::Text(mdast::Text {
                    value: "[!NOTE] 携带节奏\n每 2~3 天带 4~6 份".to_string(),
                    position: None,
                })],
                position: None,
            })],
            position: None,
        };
        let parsed = parse_callout_from_mdast_blockquote(
            &callout_bq,
            Some("> [!NOTE] 携带节奏\n> 每 2\\~3 天带 4\\~6 份"),
        )
        .expect("titled callout parses");
        assert_eq!(parsed.plain_text.as_ref(), "携带节奏\n每 2~3 天带 4~6 份");
        assert_eq!(parsed.body_markdown.as_ref(), r"每 2\~3 天带 4\~6 份");
    }

    #[test]
    fn wo170_shared_escape_map_restores_table_callout_and_footnote_markdown_losslessly() {
        let raw_callout = concat!(
            "> [!NOTE] 携带节奏\n",
            "> 每 2~3 天带 4~6 份 ~~旧方案~~，原文 7\\~8，代码 `a\\~b`，双斜杠 \\\\~9"
        );
        let raw_footnote = "[^1]: 每 2~3 天复盘 4~6 次，原转义 7\\~8 与 `c\\~d`";
        let raw_doc = format!("引文每 1~2 天。\n\n{raw_callout}\n\n{raw_footnote}");

        let norm = normalize_single_tilde_strikethrough(&raw_doc)
            .expect("doc with single tildes must normalize");
        let escape_map = SharedSingleTildeEscapeMap::from_normalized(Some(&norm));

        // 1. Titled callout source restores ONLY synthetic `\~` -> `~`, preserving user `7\~8`,
        //    inline code `` `a\~b` ``, `\\~9`, and `~~旧方案~~`.
        let c_start = norm.display.find("> [!NOTE]").unwrap();
        let c_end = norm.display.find("\n\n[^1]:").unwrap();
        let disp_callout = &norm.display[c_start..c_end];
        assert!(disp_callout.contains(r"2\~3"));
        let restored_callout = escape_map
            .restore_node_source(Some(c_start..c_end), disp_callout)
            .expect("callout source must restore synthetic \\~");
        assert_eq!(restored_callout, raw_callout);

        // 2. Footnote definition source restores ONLY synthetic `\~` -> `~`, preserving user `7\~8`
        //    and inline code `` `c\~d` ``.
        let f_start = norm.display.find("[^1]:").unwrap();
        let f_end = norm.display.len();
        let disp_footnote = &norm.display[f_start..f_end];
        assert!(disp_footnote.contains(r"2\~3"));
        let restored_footnote = escape_map
            .restore_node_source(Some(f_start..f_end), disp_footnote)
            .expect("footnote source must restore synthetic \\~");
        assert_eq!(restored_footnote, raw_footnote);

        // 3. Streaming append extends `display_len` cleanly without losing earlier restoration.
        escape_map.extend_display_len(12);
        assert_eq!(
            escape_map
                .restore_node_source(Some(f_start..f_end), disp_footnote)
                .as_deref(),
            Some(raw_footnote)
        );

        // 4. Stale / mismatched source bytes refuse to mutate and return None safely.
        assert!(
            escape_map
                .restore_node_source(Some(f_start..f_end), &"x".repeat(disp_footnote.len()))
                .is_none()
        );
    }
}
