//! Right-panel `Library` asset gallery (`WO-051` / `WO-017` / `WO-179`) & `V3-17` read-only file preview:
//! - Automatic session asset aggregation (generated/modified files, `@` mentions, read tools,
//!   attached images, and generated HTML/report artifacts) with filter chips (`全部 / 已产生 /
//!   已引用 / 媒体 / 文件`).
//! - Semantic dual layout: previewable media & HTML assets (`PNG/JPG/WebP/GIF/SVG/HTML/音视频`,
//!   including external local non-UNC absolute paths) render in a 2-column 16:10 thumbnail grid
//!   with async image/HTML-snapshot decoding and full-window `LibraryLightbox`, while UNC/network
//!   paths, parent-traversal paths, and non-media files render in a compact, thumbnail-free
//!   single-column list without background thumbnail or snippet preloading.
//! - Zero-WebView HTML static snapshot cache keyed by `(path, mtime, len)` under system cache
//!   `thumbs/<hash>.png` with concurrency-throttled background capture and `HtmlSkeletonPreview`
//!   mini-card fallback, plus cross-platform "直接打开文件" / "打开所在位置" actions.
//! - Preserves `GitGroup`, `GitRow`, `GitSnapshot`, `CachedFilePreview`, and `RightPanelFilesState`
//!   fields/methods for zero-breaking compatibility with `layout/*` and `thread/annotations.rs`.

use std::collections::{BTreeMap, BTreeSet};
use std::hash::{Hash, Hasher};
use std::ops::{Range, RangeInclusive};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant, UNIX_EPOCH};

use gpui::{
    App, AppContext as _, Context, Entity, FocusHandle, Hsla, Image, ImageFormat,
    InteractiveElement, IntoElement, MouseButton, ObjectFit, ParentElement, Pixels, Point, Render,
    SharedString, StatefulInteractiveElement, Styled, StyledImage, Task, WeakEntity, Window, div,
    img, point, prelude::FluentBuilder as _, px, svg,
};
use gpui_base::TextSelection;
use gpui_component::text::{CaretAffinity, RangeHighlight, TextView, TextViewState};
use gpui_component::tooltip::Tooltip;
use gpui_component::tree::{TreeItem, TreeState};
use gpui_kit_assets::IconName;
use workbench_core::model::files::{
    LocalFileLink, is_markdown_path, is_trusted_agy_artifact_path, resolve_workspace_path,
};
use workbench_core::model::{
    DraftAnnotation, FileBrowseError, FilePreviewContent, FilePreviewDocument, FileTreeNodeKind,
    ImageAttachment, MAX_IMAGE_ATTACHMENT_BYTES, REMOTE_FILE_BROWSE_BLOCKED_MESSAGE,
    ThreadSummary, ToolPayload, TranscriptItem, UnifiedDiffFile, WorkspaceDirListing,
    extract_markdown_artifact_path, format_file_size_label, normalize_workspace_relative_path,
    sha256_hex,
};
use workbench_core::theme::{SignalPriority, ToolCategory};

use crate::layout::WorkbenchShell;
use crate::theme::{GpuiTheme, ToastTone};
use crate::thread::annotations::{AnnotatableSelection, SubmittedAnnotationSpan};

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub enum GitGroup {
    Conflict,
    Unstaged,
    Staged,
    Untracked,
}

impl GitGroup {
    pub const ALL: [Self; 4] = [
        Self::Conflict,
        Self::Unstaged,
        Self::Staged,
        Self::Untracked,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Self::Conflict => "冲突",
            Self::Unstaged => "未暂存",
            Self::Staged => "已暂存",
            Self::Untracked => "未跟踪",
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct GitRow {
    pub group: GitGroup,
    pub path: String,
    pub status: char,
}

#[derive(Debug, PartialEq)]
pub(crate) struct GitSnapshot {
    pub root: String,
    pub base: String,
    pub rows: Vec<GitRow>,
    pub patch: Option<Result<UnifiedDiffFile, String>>,
}

fn git(root: &str, args: &[&str]) -> Result<String, String> {
    let mut cmd = std::process::Command::new("git");
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x08000000);
    }
    let out = cmd
        .current_dir(root)
        .args(["--no-optional-locks", "--literal-pathspecs"])
        .args(args)
        .output()
        .map_err(|e| e.to_string())?;
    if !out.status.success() {
        return Err(String::from_utf8_lossy(&out.stderr).trim().to_owned());
    }
    String::from_utf8(out.stdout).map_err(|_| "无法以 UTF-8 读取 Git 输出".into())
}

fn relative_path(path: &str) -> bool {
    !path.is_empty()
        && std::path::Path::new(path)
            .components()
            .all(|part| matches!(part, std::path::Component::Normal(_)))
}

// -z leaves spaces, quotes and Unicode literal. --no-renames gives one path per record.
fn parse_status(raw: &str) -> Result<Vec<GitRow>, String> {
    use GitGroup::*;
    let mut rows = Vec::new();
    for rec in raw.split_terminator('\0') {
        let (xy, path) = rec.split_at_checked(3).ok_or("Git 状态记录不完整")?;
        if !relative_path(path) || !xy.ends_with(' ') {
            return Err("Git 路径无效".into());
        }
        let mut push = |group, status| {
            rows.push(GitRow {
                group,
                status,
                path: path.into(),
            })
        };
        match &xy[..2] {
            "??" => push(Untracked, '?'),
            "DD" | "AU" | "UD" | "UA" | "DU" | "AA" | "UU" => push(Conflict, 'U'),
            _ => {
                let x = xy.as_bytes()[0] as char;
                let y = xy.as_bytes()[1] as char;
                if y != ' ' {
                    push(Unstaged, y);
                }
                if x != ' ' {
                    push(Staged, x);
                }
            }
        }
    }
    rows.sort_by_key(|r| r.group);
    Ok(rows)
}

pub(crate) fn git_base(root: &str) -> Result<String, String> {
    // An unborn branch has an empty baseline, but a missing repository is an error.
    git(root, &["rev-parse", "--verify", "HEAD"])
        .map(|s| s.trim().into())
        .or_else(|_| git(root, &["symbolic-ref", "HEAD"]).map(|s| format!("空树 · {}", s.trim())))
}

pub(crate) fn git_patch(
    root: &str,
    group: GitGroup,
    path: &str,
) -> Result<UnifiedDiffFile, String> {
    if !relative_path(path) {
        return Err("无效的相对路径".into());
    }
    let raw = if group == GitGroup::Untracked {
        if git(
            root,
            &[
                "ls-files",
                "--others",
                "--exclude-standard",
                "-z",
                "--",
                path,
            ],
        )?
        .trim_end_matches('\0')
            != path
        {
            return Err("文件已移出未跟踪分组".into());
        }
        let full = std::path::Path::new(root).join(path);
        let meta = full.symlink_metadata().map_err(|e| e.to_string())?;
        if !meta.is_file()
            || meta.len() > 2 * 1024 * 1024
            || !full.canonicalize().map_err(|e| e.to_string())?.starts_with(
                std::path::Path::new(root)
                    .canonicalize()
                    .map_err(|e| e.to_string())?,
            )
        {
            return Err("仅预览工作树内不超过 2 MiB 的普通文本文件".into());
        }
        let text = std::fs::read_to_string(full).map_err(|e| e.to_string())?;
        if text.contains('\0') {
            return Err("二进制文件无法按行预览".into());
        }
        let mut raw = format!("@@ -0,0 +1,{} @@\n", text.lines().count());
        for line in text.lines() {
            raw.push('+');
            raw.push_str(line);
            raw.push('\n');
        }
        raw
    } else {
        let mut args = vec![
            "diff",
            "--no-color",
            "--no-ext-diff",
            "--no-textconv",
            "--no-renames",
            "--unified=3",
        ];
        match group {
            GitGroup::Staged => args.push("--cached"),
            GitGroup::Conflict => args.push("--ours"),
            _ => {}
        }
        args.extend(["--", path]);
        let output = git(root, &args)?;
        let start = output
            .match_indices("@@ ")
            .find(|(i, _)| *i == 0 || output.as_bytes()[i - 1] == b'\n')
            .map(|(i, _)| i)
            .ok_or("没有可显示的文本差异，请刷新状态")?;
        output[start..].to_string()
    };
    Ok(UnifiedDiffFile::from_unified_diff(path, &raw, false))
}

pub(crate) fn git_snapshot(dir: &str, selected: Option<&GitRow>) -> Result<GitSnapshot, String> {
    let root = git(dir, &["rev-parse", "--show-toplevel"])?
        .trim_end_matches(['\n', '\r'])
        .to_owned();
    let base = git_base(&root)?;
    let rows = parse_status(&git(
        &root,
        &[
            "status",
            "--porcelain=v1",
            "-z",
            "--no-renames",
            "--untracked-files=all",
        ],
    )?)?;
    let patch = selected.map(|row| {
        if rows
            .iter()
            .any(|r| r.group == row.group && r.path == row.path)
        {
            git_patch(&root, row.group, &row.path)
        } else {
            Err("文件状态已改变，请返回列表".into())
        }
    });
    Ok(GitSnapshot {
        root,
        base,
        rows,
        patch,
    })
}

const LAZY_PLACEHOLDER_PREFIX: &str = "__wb_lazy__:";
const EMPTY_PLACEHOLDER_PREFIX: &str = "__wb_empty__:";
const MAX_SNIPPET_READ_BYTES: usize = 6 * 1024;
const MAX_SVG_PREVIEW_BYTES: usize = 2 * 1024 * 1024;
const LIBRARY_THUMB_MAX_EDGE: u32 = 480;
const MAX_PREVIEW_DECODE_PIXELS: u64 = 64_000_000;
const MEDIA_THUMB_STAGE_PADDING_PX: f32 = 6.0;
const MEDIA_PLACEHOLDER_STAGE_MAX_H: f32 = 64.0;
const MAX_CONCURRENT_HTML_CAPTURES: usize = 2;
const HTML_CAPTURE_TIMEOUT: Duration = Duration::from_secs(8);
const PNG_SIGNATURE: &[u8; 8] = b"\x89PNG\r\n\x1a\n";

static TMP_CAPTURE_SEQ: AtomicU64 = AtomicU64::new(1);
static HEADLESS_BROWSER_BIN: OnceLock<Option<PathBuf>> = OnceLock::new();

// ============================================================================
// WO-051: Right-Panel Library Domain Types (Library Filters, Assets)
// ============================================================================

/// Top filter chips in the `Library` tab (`全部 / 已产生 / 已引用 / 媒体 / 文件`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum LibraryFilter {
    #[default]
    All,
    Produced,
    Referenced,
    Media,
    Files,
}

impl LibraryFilter {
    pub const ALL: [Self; 5] = [
        Self::All,
        Self::Produced,
        Self::Referenced,
        Self::Media,
        Self::Files,
    ];

    pub const fn label(self) -> &'static str {
        match self {
            Self::All => "全部",
            Self::Produced => "已产生",
            Self::Referenced => "已引用",
            Self::Media => "媒体",
            Self::Files => "文件",
        }
    }

    pub fn matches(self, asset: &SessionAsset) -> bool {
        match self {
            Self::All => true,
            Self::Produced => asset.origin != AssetOrigin::Referenced,
            Self::Referenced => asset.was_referenced,
            Self::Media => asset.is_media(),
            Self::Files => !asset.is_media(),
        }
    }
}

/// Display layout mode for a `Library` asset (`Grid` for media thumbnails, `List` for files).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum LibraryViewMode {
    #[default]
    Grid,
    List,
}

/// Provenance badge of a file asset within the current session.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum AssetOrigin {
    Referenced,
    Modified,
    Generated,
}

impl AssetOrigin {
    pub const fn label(self) -> &'static str {
        match self {
            Self::Generated => "生成",
            Self::Modified => "修改",
            Self::Referenced => "引用",
        }
    }
}

/// Coarse rendering category controlling whether a Library asset uses thumbnail grid or compact list.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AssetKind {
    Image,
    Video,
    Audio,
    Html,
    Code,
    Document,
    Other,
}

impl AssetKind {
    pub fn from_path(path: &str) -> Self {
        let ext = Path::new(path)
            .extension()
            .and_then(|e| e.to_str())
            .map(|s| s.to_ascii_lowercase());
        match ext.as_deref() {
            Some("png" | "jpg" | "jpeg" | "webp" | "gif" | "bmp" | "svg" | "ico") => Self::Image,
            Some("mp4" | "webm" | "mov" | "mkv" | "avi" | "m4v") => Self::Video,
            Some("mp3" | "wav" | "ogg" | "flac" | "m4a" | "aac") => Self::Audio,
            Some("html" | "htm") => Self::Html,
            Some(
                "rs" | "ts" | "tsx" | "js" | "jsx" | "mjs" | "cjs" | "py" | "go" | "c" | "cc"
                | "cpp" | "cxx" | "h" | "hpp" | "java" | "kt" | "cs" | "swift" | "sql" | "wgsl"
                | "glsl" | "hlsl" | "sh" | "bash" | "zsh" | "ps1" | "bat" | "cmd" | "toml"
                | "json" | "yaml" | "yml" | "css" | "scss" | "less" | "xml" | "vue" | "svelte",
            ) => Self::Code,
            Some("md" | "markdown" | "txt" | "rst" | "log" | "csv") => Self::Document,
            _ => Self::Other,
        }
    }

    /// Returns `true` for visual/media assets (`Image` / `Video` / `Audio` / `Html`) rendered in
    /// the thumbnail grid and grouped under the「媒体」filter (`WO-179`).
    pub const fn is_media(self) -> bool {
        matches!(self, Self::Image | Self::Video | Self::Audio | Self::Html)
    }

    /// Returns `true` when this asset kind supports async GPUI raster/SVG thumbnail decoding.
    pub const fn supports_image_thumbnail(self) -> bool {
        matches!(self, Self::Image)
    }

    /// Returns `true` when this asset kind supports async headless HTML snapshot thumbnails (`WO-179`).
    pub const fn supports_html_thumbnail(self) -> bool {
        matches!(self, Self::Html)
    }

    /// Semantic display mode: media & HTML assets use `Grid` + thumbnails, other files use `List`.
    pub const fn view_mode(self) -> LibraryViewMode {
        if self.is_media() {
            LibraryViewMode::Grid
        } else {
            LibraryViewMode::List
        }
    }

    pub fn image_format_for_path(path: &Path) -> Option<ImageFormat> {
        let ext = path
            .extension()
            .and_then(|e| e.to_str())
            .map(|s| s.to_ascii_lowercase())?;
        match ext.as_str() {
            "png" => Some(ImageFormat::Png),
            "jpg" | "jpeg" => Some(ImageFormat::Jpeg),
            "webp" => Some(ImageFormat::Webp),
            "gif" => Some(ImageFormat::Gif),
            "bmp" => Some(ImageFormat::Bmp),
            "svg" => Some(ImageFormat::Svg),
            "ico" => Some(ImageFormat::Ico),
            _ => None,
        }
    }

    pub const fn icon_name(self) -> IconName {
        match self {
            Self::Image | Self::Video | Self::Audio => IconName::Palette,
            Self::Html => IconName::Globe,
            Self::Code => IconName::Code,
            Self::Document | Self::Other => IconName::FileText,
        }
    }

    pub const fn short_type_tag(self) -> &'static str {
        match self {
            Self::Image => "图片",
            Self::Video => "视频",
            Self::Audio => "音频",
            Self::Html => "HTML",
            Self::Code => "代码",
            Self::Document => "文档",
            Self::Other => "文件",
        }
    }
}

/// Embedded SVG icon used for the Library "jump to source thread & latest reply" action (`WO-030`).
/// Guaranteed to exist in `crates/app/src/main.rs`'s `WorkbenchIcons` allowlist.
pub const LIBRARY_JUMP_TO_SOURCE_ICON: IconName = IconName::MessageSquare;

/// Embedded SVG icon used for the Library "built-in lightbox preview" action (`WO-171`).
/// Guaranteed to exist in `crates/app/src/main.rs`'s `WorkbenchIcons` allowlist.
pub const LIBRARY_LIGHTBOX_PREVIEW_ICON: IconName = IconName::Maximize2;

/// Provenance anchor pointing to the latest conversation thread and reply/item
/// that generated, modified, or referenced a Library asset (`WO-030`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AssetSourceLocation {
    pub source_thread_id: String,
    pub source_host_id: Option<String>,
    pub source_shared_workspace_id: Option<String>,
    pub source_thread_title: Option<String>,
    /// Specific reply/item ID when resolved from transcript history; `None` when only
    /// thread-level provenance is known (e.g. `turn_changes` snapshot with no resident
    /// matching transcript item).
    pub target_item_id: Option<String>,
    pub target_item_seq: Option<i64>,
}

impl AssetSourceLocation {
    pub fn is_valid(&self) -> bool {
        !self.source_thread_id.trim().is_empty()
    }

    pub fn has_item_anchor(&self) -> bool {
        self.target_item_id
            .as_deref()
            .map(str::trim)
            .is_some_and(|s| !s.is_empty())
    }

    /// Returns `true` when the Library jump button should be displayed for this asset (`WO-030`):
    /// - Always shown when an explicit reply/item anchor (`target_item_id`) exists;
    /// - For thread-only provenance (`target_item_id == None`), only shown when targeting a
    ///   different conversation than the currently active thread (cross-thread switch), hiding
    ///   it on the already-active thread so it never produces a dead/no-op click.
    pub fn should_show_jump_button(
        &self,
        active_thread_id: Option<&str>,
        active_remote_host_id: Option<&str>,
    ) -> bool {
        if !self.is_valid() {
            return false;
        }
        if self.has_item_anchor() {
            return true;
        }
        self.source_host_id.as_deref() != active_remote_host_id
            || active_thread_id != Some(self.source_thread_id.as_str())
    }

    pub fn tooltip_text(&self) -> String {
        let base = if self.has_item_anchor() {
            "跳转到对应会话与最新回复"
        } else {
            "跳转到对应会话"
        };
        match self
            .source_thread_title
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            Some(title) => format!("{base} · {title}"),
            None => base.to_string(),
        }
    }
}

/// One aggregated session file asset shown in the `Library` tab.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionAsset {
    pub key: String,
    pub name: String,
    pub display_path: String,
    pub resolved_path: Option<PathBuf>,
    pub origin: AssetOrigin,
    pub was_referenced: bool,
    pub kind: AssetKind,
    pub inline_excerpt: Option<String>,
    pub image_attachment: Option<ImageAttachment>,
    pub diff_stats: Option<(usize, usize)>,
    pub source: Option<AssetSourceLocation>,
}

impl SessionAsset {
    fn referenced(raw: &str, root: Option<&str>, is_remote: bool) -> Option<Self> {
        let (key, display_path, resolved_path) =
            normalize_asset_path_and_resolve(raw, root, is_remote)?;
        let name = Path::new(&display_path)
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or(&display_path)
            .to_owned();
        Some(Self {
            key,
            name,
            kind: AssetKind::from_path(&display_path),
            display_path,
            resolved_path,
            origin: AssetOrigin::Referenced,
            was_referenced: true,
            inline_excerpt: None,
            image_attachment: None,
            diff_stats: None,
            source: None,
        })
    }

    pub fn is_media(&self) -> bool {
        self.kind.is_media() || self.image_attachment.is_some()
    }

    fn is_unc_asset(&self) -> bool {
        self.resolved_path
            .as_deref()
            .is_some_and(is_unc_or_network_path)
            || is_unc_or_network_path(Path::new(&self.display_path))
    }

    fn has_parent_dir_escape(&self) -> bool {
        !self.is_workspace_relative()
            && self.resolved_path.as_deref().is_some_and(|p| {
                p.components()
                    .any(|c| matches!(c, std::path::Component::ParentDir))
            })
    }

    pub fn view_mode(&self) -> LibraryViewMode {
        if self.image_attachment.is_some() {
            LibraryViewMode::Grid
        } else if self.is_unc_asset() || self.has_parent_dir_escape() {
            // Keep UNC/network shares and parent-traversal paths in compact list rows so they
            // never render as broken grid tiles or trigger background network/disk I/O (`WO-143` / `WO-179`).
            LibraryViewMode::List
        } else {
            self.kind.view_mode()
        }
    }

    pub fn display_origin(&self, active_filter: LibraryFilter) -> AssetOrigin {
        if active_filter == LibraryFilter::Referenced && self.was_referenced {
            AssetOrigin::Referenced
        } else {
            self.origin
        }
    }

    pub fn is_workspace_relative(&self) -> bool {
        !self.display_path.is_empty()
            && !is_absolute_asset_path(&self.display_path)
            && self.image_attachment.is_none()
            && normalize_workspace_relative_path(Path::new(&self.display_path)).is_some()
    }

    /// Returns a safe local disk target for workspace-relative assets or local non-UNC absolute
    /// paths without parent-directory traversal (`WO-165` / `WO-179`).
    /// Strictly returns `None` for remote sessions, in-memory image attachments, UNC/network
    /// shares, and relative `..` escape paths.
    fn local_disk_media_target(
        &self,
        workspace_root: Option<&str>,
        is_remote: bool,
    ) -> Option<MediaDiskProbeTarget> {
        if is_remote || self.image_attachment.is_some() {
            return None;
        }
        if let Some(preview) = self.workspace_preview(workspace_root) {
            return Some(MediaDiskProbeTarget::Workspace(preview));
        }
        let resolved = self.resolved_path.as_ref()?;
        if !is_absolute_asset_path(&self.display_path)
            || is_unc_or_network_path(resolved)
            || is_unc_or_network_path(Path::new(&self.display_path))
            || resolved
                .components()
                .any(|c| matches!(c, std::path::Component::ParentDir))
        {
            return None;
        }
        Some(MediaDiskProbeTarget::LocalAbsolute(resolved.clone()))
    }

    // Lexical eligibility only. Actual reads must check canonical paths in the worker.
    fn allows_inline_preview(&self) -> bool {
        self.image_attachment.is_some()
            || self.is_workspace_relative()
            || (matches!(self.kind, AssetKind::Image | AssetKind::Html)
                && self.local_disk_media_target(None, false).is_some())
            || (is_markdown_path(&self.display_path)
                && self
                    .resolved_path
                    .as_deref()
                    .is_some_and(is_trusted_agy_artifact_path))
    }

    fn workspace_preview(&self, root: Option<&str>) -> Option<WorkspacePreview> {
        let root = root.filter(|r| !r.trim().is_empty())?;
        if !self.is_workspace_relative() {
            return None;
        }
        let path = self.resolved_path.as_deref()?.to_str()?;
        let (_, relative_path, _) = normalize_asset_path_and_resolve(path, Some(root), false)?;
        (relative_path == self.display_path).then(|| WorkspacePreview {
            root: PathBuf::from(root),
            relative_path,
        })
    }
}

/// A candidate, never a permission to read the raw chat path. Only resolve on a worker.
#[derive(Debug, Clone, PartialEq, Eq)]
struct WorkspacePreview {
    root: PathBuf,
    relative_path: String,
}

/// Result of probing a workspace-relative media file on a background thread (`WO-165`).
#[derive(Debug, Clone, PartialEq, Eq)]
enum WorkspaceMediaProbe {
    Present(PathBuf),
    Missing,
    Indeterminate,
}

/// Outcome of probing a local disk-backed media asset on a background thread (`WO-165`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiskMediaProbeOutcome {
    Present,
    Missing,
    Indeterminate,
}

/// Target descriptor for non-blocking background existence probing of a local media asset.
#[derive(Debug, Clone, PartialEq, Eq)]
enum MediaDiskProbeTarget {
    Workspace(WorkspacePreview),
    LocalAbsolute(PathBuf),
}

impl WorkspacePreview {
    fn probe_blocking(&self) -> WorkspaceMediaProbe {
        match resolve_workspace_path(&self.root, &self.relative_path, false) {
            Ok((path, _)) if path.is_file() => WorkspaceMediaProbe::Present(path),
            Ok(_) => WorkspaceMediaProbe::Indeterminate,
            Err(FileBrowseError::NotFound(_)) => {
                let joined = self.root.join(&self.relative_path);
                match std::fs::metadata(&joined) {
                    Err(err)
                        if matches!(
                            err.kind(),
                            std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
                        ) =>
                    {
                        WorkspaceMediaProbe::Missing
                    }
                    _ => WorkspaceMediaProbe::Indeterminate,
                }
            }
            Err(_) => WorkspaceMediaProbe::Indeterminate,
        }
    }

    #[cfg(test)]
    fn resolve_blocking(&self) -> Option<PathBuf> {
        match self.probe_blocking() {
            WorkspaceMediaProbe::Present(path) => Some(path),
            WorkspaceMediaProbe::Missing | WorkspaceMediaProbe::Indeterminate => None,
        }
    }
}

impl MediaDiskProbeTarget {
    fn probe_path_blocking(&self) -> WorkspaceMediaProbe {
        match self {
            Self::Workspace(preview) => preview.probe_blocking(),
            Self::LocalAbsolute(path) => {
                if is_unc_or_network_path(path)
                    || path
                        .components()
                        .any(|c| matches!(c, std::path::Component::ParentDir))
                {
                    return WorkspaceMediaProbe::Indeterminate;
                }
                match std::fs::metadata(path) {
                    Ok(meta) if meta.is_file() => WorkspaceMediaProbe::Present(path.clone()),
                    Ok(_) => WorkspaceMediaProbe::Indeterminate,
                    Err(err)
                        if matches!(
                            err.kind(),
                            std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
                        ) =>
                    {
                        WorkspaceMediaProbe::Missing
                    }
                    Err(_) => WorkspaceMediaProbe::Indeterminate,
                }
            }
        }
    }

    fn probe_blocking(&self) -> DiskMediaProbeOutcome {
        match self.probe_path_blocking() {
            WorkspaceMediaProbe::Present(_) => DiskMediaProbeOutcome::Present,
            WorkspaceMediaProbe::Missing => DiskMediaProbeOutcome::Missing,
            WorkspaceMediaProbe::Indeterminate => DiskMediaProbeOutcome::Indeterminate,
        }
    }

    fn display_disk_path(&self) -> PathBuf {
        match self {
            Self::Workspace(preview) => preview.root.join(&preview.relative_path),
            Self::LocalAbsolute(path) => path.clone(),
        }
    }
}

fn is_unc_or_network_path(path: &Path) -> bool {
    let cleaned = strip_windows_verbatim_prefix(path.to_path_buf());
    let raw = cleaned.to_string_lossy();
    raw.starts_with("//") || raw.starts_with(r"\\")
}

/// Returns `true` when `asset` is a local disk-backed media asset eligible for non-blocking disk
/// existence probing and automatic hiding when missing (`WO-165`).
///
/// Safety boundaries:
/// - Remote host sessions (`is_remote == true`) never probe or hide assets via local disk checks.
/// - In-memory image attachments (`image_attachment.is_some()`) are never hidden by disk checks.
/// - Non-media assets (`!asset.is_media()`) and unresolved paths are unaffected.
pub fn is_local_disk_backed_media_asset(asset: &SessionAsset, is_remote: bool) -> bool {
    !is_remote
        && asset.is_media()
        && asset.image_attachment.is_none()
        && asset.resolved_path.is_some()
}

/// Filters out local disk-backed media assets confirmed missing on disk (`WO-165`).
///
/// Always preserves remote host assets, in-memory image attachments (`image_attachment.is_some()`),
/// and non-media files.
#[cfg_attr(not(test), allow(dead_code))]
pub fn filter_existing_library_assets(
    assets: Vec<SessionAsset>,
    missing_media_keys: &BTreeSet<String>,
    is_remote: bool,
) -> Vec<SessionAsset> {
    if is_remote || missing_media_keys.is_empty() {
        return assets;
    }
    assets
        .into_iter()
        .filter(|asset| {
            !(is_local_disk_backed_media_asset(asset, is_remote)
                && missing_media_keys.contains(&asset.key))
        })
        .collect()
}

fn filter_existing_library_assets_ref(
    assets: &[SessionAsset],
    extra_revealed: Option<&SessionAsset>,
    missing_media_keys: &BTreeSet<String>,
    is_remote: bool,
) -> Vec<SessionAsset> {
    let keep = |asset: &SessionAsset| {
        is_remote
            || missing_media_keys.is_empty()
            || !(is_local_disk_backed_media_asset(asset, is_remote)
                && missing_media_keys.contains(&asset.key))
    };
    let mut out = Vec::with_capacity(assets.len() + usize::from(extra_revealed.is_some()));
    for asset in assets {
        if keep(asset) {
            out.push(asset.clone());
        }
    }
    if let Some(extra) = extra_revealed
        && keep(extra)
    {
        out.push(extra.clone());
    }
    out
}

/// Normalizes a local path into a Library `SessionAsset::key` when it refers to a media file
/// (`Image` / `Video` / `Audio`), returning `None` for non-media or unresolved paths (`WO-165`).
pub(crate) fn normalize_media_asset_key(
    raw_path: &str,
    workspace_root: Option<&str>,
) -> Option<String> {
    let (key, display_path, resolved_path) =
        normalize_asset_path_and_resolve(raw_path, workspace_root, false)?;
    resolved_path?;
    AssetKind::from_path(&display_path)
        .is_media()
        .then_some(key)
}

/// Computes a collision-free thread scope key distinguishing local vs remote sessions (`WO-165`).
pub(crate) fn library_thread_scope(store: &workbench_core::model::WorkbenchStore) -> String {
    if let Some(remote) = store.active_remote_thread.as_ref() {
        return format!("remote:{}:{}", remote.host_id, remote.summary.thread_id);
    }
    if let Some(draft) = store.remote_new_thread_draft.as_ref() {
        return format!("remote-draft:{}:{}", draft.host_id, draft.shared_workspace_id);
    }
    store
        .active_display_thread()
        .map(|t| format!("local:{}", t.id))
        .unwrap_or_else(|| "local:__draft__".to_string())
}

fn media_disk_probe_target(
    asset: &SessionAsset,
    workspace_root: Option<&str>,
    is_remote: bool,
) -> Option<MediaDiskProbeTarget> {
    if !is_local_disk_backed_media_asset(asset, is_remote) {
        return None;
    }
    asset.local_disk_media_target(workspace_root, is_remote)
}

/// Plans non-blocking background existence probes for local disk-backed media assets (`WO-165`).
/// Strictly skips remote sessions, in-memory attachments, non-media files, UNC/network paths,
/// parent traversal paths, and keys already checked or currently in flight.
fn plan_media_existence_probes(
    assets: &[SessionAsset],
    checked_keys: &BTreeSet<String>,
    in_flight_keys: &BTreeSet<String>,
    is_remote: bool,
    workspace_root: Option<&str>,
) -> Vec<(String, MediaDiskProbeTarget)> {
    if is_remote {
        return Vec::new();
    }
    let mut planned = Vec::new();
    let mut seen = BTreeSet::new();
    for asset in assets {
        if checked_keys.contains(&asset.key)
            || in_flight_keys.contains(&asset.key)
            || !seen.insert(asset.key.clone())
        {
            continue;
        }
        if let Some(target) = media_disk_probe_target(asset, workspace_root, is_remote) {
            planned.push((asset.key.clone(), target));
        }
    }
    planned
}

/// Executes a batch of media disk existence probes on a background worker thread (`WO-165`).
fn probe_media_disk_targets_blocking(
    targets: Vec<(String, MediaDiskProbeTarget)>,
) -> Vec<(String, DiskMediaProbeOutcome)> {
    targets
        .into_iter()
        .map(|(key, target)| (key, target.probe_blocking()))
        .collect()
}

/// A clicked file stays available even when it was outside the loaded transcript page.
pub(crate) struct FileReveal {
    pub asset: SessionAsset,
    pub lines: Option<RangeInclusive<usize>>,
}

impl FileReveal {
    pub fn from_link(link: LocalFileLink, root: Option<&str>) -> Option<Self> {
        let asset = SessionAsset::referenced(&link.path, root, false)?;
        asset.resolved_path.as_ref()?;
        Some(Self {
            asset,
            lines: link.lines,
        })
    }

    pub fn sub_tab(&self) -> super::FilesSubTab {
        if is_absolute_asset_path(&self.asset.display_path) {
            super::FilesSubTab::Library
        } else {
            super::FilesSubTab::WorkspaceTree
        }
    }

    /// Deduplication folds case. Only take provenance from the aggregate, never its
    /// path, type or attachment authorization.
    fn with_metadata(&self, other: &SessionAsset) -> Self {
        Self {
            asset: SessionAsset {
                origin: other.origin,
                was_referenced: other.was_referenced,
                diff_stats: other.diff_stats,
                source: other.source.clone(),
                ..self.asset.clone()
            },
            lines: self.lines.clone(),
        }
    }

    pub(crate) fn workspace_target(&self, selected: Option<&str>) -> Option<&str> {
        let path = self.asset.display_path.as_str();
        (self.sub_tab() == super::FilesSubTab::WorkspaceTree && selected == Some(path))
            .then_some(path)
    }

    pub fn needs_ignored_dirs(&self) -> bool {
        self.sub_tab() == super::FilesSubTab::WorkspaceTree
            && self
                .asset
                .display_path
                .rsplit('/')
                .skip(1)
                .any(workbench_core::model::is_ignored_workspace_dir)
    }
}

/// Partitioned Library render model separating media thumbnail grid items from non-media list rows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LibrarySectionLayout<'a> {
    pub media_grid: Vec<&'a SessionAsset>,
    pub file_list: Vec<&'a SessionAsset>,
    pub show_section_headers: bool,
}

impl<'a> LibrarySectionLayout<'a> {
    fn take_selected(&mut self, key: &str) -> Option<&'a SessionAsset> {
        let selected = [&mut self.file_list, &mut self.media_grid]
            .into_iter()
            .find_map(|section| {
                let ix = section.iter().position(|asset| asset.key == key)?;
                Some(section.remove(ix))
            });
        self.show_section_headers = !self.media_grid.is_empty() && !self.file_list.is_empty();
        selected
    }

    pub fn total_len(&self) -> usize {
        self.media_grid.len() + self.file_list.len()
    }

    pub fn is_empty(&self) -> bool {
        self.media_grid.is_empty() && self.file_list.is_empty()
    }
}

/// Applies the active filter chip & search query, then partitions matching assets into
/// `media_grid` (rendered with thumbnails) and `file_list` (rendered as compact rows).
pub fn partition_library_assets<'a>(
    assets: &'a [SessionAsset],
    filter: LibraryFilter,
    query: &str,
) -> LibrarySectionLayout<'a> {
    let q_lower = query.trim().to_ascii_lowercase();
    let mut media_grid = Vec::new();
    let mut file_list = Vec::new();
    for asset in assets {
        if !filter.matches(asset) {
            continue;
        }
        if !q_lower.is_empty()
            && !asset.name.to_ascii_lowercase().contains(&q_lower)
            && !asset.display_path.to_ascii_lowercase().contains(&q_lower)
        {
            continue;
        }
        match asset.view_mode() {
            LibraryViewMode::Grid => media_grid.push(asset),
            LibraryViewMode::List => file_list.push(asset),
        }
    }
    let show_section_headers = !media_grid.is_empty() && !file_list.is_empty();
    LibrarySectionLayout {
        media_grid,
        file_list,
        show_section_headers,
    }
}

/// Prefetch plan computed for the visible media viewport of the Library tab (`WO-017` / `WO-179`).
/// Queues visible image attachments, local images (workspace-relative and safe non-UNC absolute
/// paths), and concurrency-throttled local HTML snapshots; strictly skips UNC/network paths,
/// parent-traversal escapes, non-media files, and all remote sessions.
#[derive(Debug, Default, PartialEq, Eq)]
struct MediaThumbPrefetchPlan {
    attachments: Vec<(String, ImageAttachment)>,
    local_images: Vec<(String, MediaDiskProbeTarget)>,
    local_htmls: Vec<(String, MediaDiskProbeTarget)>,
}

fn plan_media_thumb_prefetch(
    media_grid: &[&SessionAsset],
    visible_start: usize,
    cached_keys: &BTreeSet<String>,
    in_flight_keys: &BTreeSet<String>,
    active_html_captures: usize,
    is_remote: bool,
    workspace_root: Option<&str>,
) -> MediaThumbPrefetchPlan {
    let mut plan = MediaThumbPrefetchPlan::default();
    if is_remote {
        return plan;
    }
    let mut remaining_html_slots =
        MAX_CONCURRENT_HTML_CAPTURES.saturating_sub(active_html_captures);
    let mut seen = BTreeSet::new();
    let window_start = visible_start.saturating_sub(2).min(media_grid.len());
    for asset in media_grid.iter().skip(window_start).take(24) {
        if cached_keys.contains(&asset.key)
            || in_flight_keys.contains(&asset.key)
            || !seen.insert(asset.key.clone())
        {
            continue;
        }
        if let Some(ref att) = asset.image_attachment {
            plan.attachments.push((asset.key.clone(), att.clone()));
            continue;
        }
        if asset.kind.supports_image_thumbnail()
            && let Some(target) = asset.local_disk_media_target(workspace_root, is_remote)
        {
            plan.local_images.push((asset.key.clone(), target));
            continue;
        }
        if asset.kind.supports_html_thumbnail()
            && remaining_html_slots > 0
            && let Some(target) = asset.local_disk_media_target(workspace_root, is_remote)
        {
            plan.local_htmls.push((asset.key.clone(), target));
            remaining_html_slots -= 1;
        }
    }
    plan
}

/// Concise secondary metadata text for non-media compact list rows (`类型 · 精简目录`).
pub fn format_file_list_meta(asset: &SessionAsset) -> String {
    let tag = asset.kind.short_type_tag();
    let parent = Path::new(&asset.display_path)
        .parent()
        .and_then(|p| p.to_str())
        .map(str::trim)
        .filter(|p| !p.is_empty() && *p != ".");
    match parent {
        Some(dir) => format!("{tag} · {dir}"),
        None if asset.display_path != asset.name && !asset.display_path.is_empty() => {
            format!("{tag} · {}", asset.display_path)
        }
        None => format!("{tag} · 根目录"),
    }
}

/// Lightweight parsed HTML structural summary used as immediate skeleton fallback when a headless
/// snapshot is uncached, in flight, or unavailable.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HtmlSkeletonPreview {
    pub title: String,
    pub headings: Vec<String>,
    pub lines: Vec<String>,
}

/// Parses `<title>`, headings, and clean text lines from raw HTML without allocating a WebView.
pub fn parse_html_skeleton(raw_html: &str, fallback_title: &str) -> HtmlSkeletonPreview {
    let title = extract_html_tag_inner(raw_html, "title")
        .map(|s| decode_basic_html_entities(s.trim()))
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| fallback_title.to_string());

    let mut headings = Vec::new();
    for tag in ["h1", "h2", "h3"] {
        if headings.len() >= 3 {
            break;
        }
        if let Some(inner) = extract_html_tag_inner(raw_html, tag) {
            let cleaned = strip_html_tags(&inner);
            let cleaned = cleaned.trim();
            if !cleaned.is_empty() && !headings.iter().any(|h| h == cleaned) {
                headings.push(cleaned.chars().take(64).collect());
            }
        }
    }

    let stripped = strip_script_and_style(raw_html);
    let plain = strip_html_tags(&stripped);
    let mut lines = Vec::new();
    for line in plain.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed == title {
            continue;
        }
        if lines.iter().any(|existing: &String| existing == trimmed) {
            continue;
        }
        lines.push(trimmed.chars().take(120).collect());
        if lines.len() >= 8 {
            break;
        }
    }

    HtmlSkeletonPreview {
        title,
        headings,
        lines,
    }
}

fn extract_html_tag_inner<'a>(html: &'a str, tag: &str) -> Option<&'a str> {
    let lower = html.to_ascii_lowercase();
    let open_pat = format!("<{tag}");
    let start_idx = lower.find(&open_pat)?;
    let after_open = &lower[start_idx + open_pat.len()..];
    let gt_rel = after_open.find('>')?;
    let content_start = start_idx + open_pat.len() + gt_rel + 1;
    let close_pat = format!("</{tag}");
    let close_rel = lower[content_start..].find(&close_pat)?;
    html.get(content_start..content_start + close_rel)
}

fn strip_script_and_style(html: &str) -> String {
    let mut current = html.to_string();
    for tag in ["script", "style", "svg"] {
        loop {
            let lower = current.to_ascii_lowercase();
            let open_pat = format!("<{tag}");
            let Some(start) = lower.find(&open_pat) else {
                break;
            };
            let close_pat = format!("</{tag}>");
            if let Some(end_rel) = lower[start..].find(&close_pat) {
                let end = start + end_rel + close_pat.len();
                current.replace_range(start..end, "\n");
            } else {
                current.truncate(start);
                break;
            }
        }
    }
    current
}

fn strip_html_tags(input: &str) -> String {
    let mut out = String::with_capacity(input.len().min(4096));
    let mut in_tag = false;
    for ch in input.chars() {
        match ch {
            '<' => {
                in_tag = true;
                if !out.ends_with('\n') {
                    out.push('\n');
                }
            }
            '>' => {
                in_tag = false;
            }
            _ if !in_tag => out.push(ch),
            _ => {}
        }
    }
    decode_basic_html_entities(&out)
}

fn decode_basic_html_entities(input: &str) -> String {
    input
        .replace("&nbsp;", " ")
        .replace("&amp;", "&")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
}

// ============================================================================
// Cross-platform Cache Dir, HTML Snapshot Keying, Headless Capture & OS Open
// ============================================================================

/// Resolves the system thumbnail cache directory `<cache_root>/p4d/thumbs`.
pub fn html_thumb_cache_dir() -> PathBuf {
    #[cfg(windows)]
    {
        if let Some(local) = std::env::var_os("LOCALAPPDATA")
            && !local.is_empty()
        {
            return PathBuf::from(local).join("p4d").join("thumbs");
        }
    }
    #[cfg(target_os = "macos")]
    if let Some(home) = std::env::home_dir() {
        return home.join("Library/Caches/p4d/thumbs");
    }
    #[cfg(not(any(windows, target_os = "macos")))]
    {
        if let Some(xdg) = std::env::var_os("XDG_CACHE_HOME")
            && !xdg.is_empty()
        {
            return PathBuf::from(xdg).join("p4d").join("thumbs");
        }
        if let Some(home) = std::env::var_os("HOME")
            && !home.is_empty()
        {
            return PathBuf::from(home)
                .join(".cache")
                .join("p4d")
                .join("thumbs");
        }
    }
    std::env::temp_dir().join("p4d").join("thumbs")
}

/// Computes deterministic cache hash from `(path, mtime, len)` for `thumbs/<hash>.png`.
pub fn html_snapshot_cache_key(
    path: &Path,
    mtime_secs: u64,
    mtime_nanos: u32,
    len: u64,
) -> String {
    let normalized = path.to_string_lossy().replace('\\', "/");
    let raw = format!("html-v1|{normalized}|{mtime_secs}.{mtime_nanos:09}|{len}");
    let full = sha256_hex(raw.as_bytes());
    full[..32.min(full.len())].to_string()
}

/// Builds the full `<cache_dir>/<hash>.png` path for a `(path, mtime, len)` tuple.
pub fn html_snapshot_cache_path(
    cache_dir: &Path,
    path: &Path,
    mtime_secs: u64,
    mtime_nanos: u32,
    len: u64,
) -> PathBuf {
    let key = html_snapshot_cache_key(path, mtime_secs, mtime_nanos, len);
    cache_dir.join(format!("{key}.png"))
}

/// Reads `(mtime_secs, mtime_nanos, len)` file metadata fingerprint for cache invalidation.
pub fn file_cache_fingerprint(path: &Path) -> Option<(u64, u32, u64)> {
    let meta = std::fs::metadata(path).ok()?;
    if !meta.is_file() {
        return None;
    }
    let dur = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .unwrap_or_default();
    Some((dur.as_secs(), dur.subsec_nanos(), meta.len()))
}

/// Converts a local filesystem path into a properly encoded `file:///` URL.
pub fn file_path_to_file_url(path: &Path) -> String {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let abs = std::fs::canonicalize(path)
        .map(strip_windows_verbatim_prefix)
        .unwrap_or_else(|_| strip_windows_verbatim_prefix(path.to_path_buf()));
    let raw = abs.to_string_lossy().replace('\\', "/");
    let mut encoded = String::with_capacity(raw.len() + 16);
    if raw.starts_with('/') {
        encoded.push_str("file://");
    } else {
        encoded.push_str("file:///");
    }
    for b in raw.bytes() {
        match b {
            // RFC 3986 unreserved (`A-Z`, `a-z`, `0-9`, `-`, `.`, `_`, `~`) plus path
            // delimiter `/` and drive-letter `:`; percent-encode all other bytes
            // (including spaces, `#`, `?`, `%`, `"`, `<`, `>`, `` ` ``, control chars,
            // and non-ASCII UTF-8 sequences such as Chinese paths).
            b'A'..=b'Z'
            | b'a'..=b'z'
            | b'0'..=b'9'
            | b'-'
            | b'.'
            | b'_'
            | b'~'
            | b'/'
            | b':' => encoded.push(b as char),
            _ => {
                encoded.push('%');
                encoded.push(HEX[(b >> 4) as usize] as char);
                encoded.push(HEX[(b & 0x0F) as usize] as char);
            }
        }
    }
    encoded
}

fn strip_windows_verbatim_prefix(path: PathBuf) -> PathBuf {
    let s = path.to_string_lossy();
    if let Some(stripped) = s.strip_prefix(r"\\?\") {
        // Preserve the share root. "UNC\server\share" alone is a relative path.
        if stripped
            .get(..4)
            .is_some_and(|s| s.eq_ignore_ascii_case(r"UNC\"))
        {
            return PathBuf::from(format!(r"\\{}", &stripped[4..]));
        }
        if stripped.as_bytes().get(1) == Some(&b':') {
            return PathBuf::from(stripped);
        }
    }
    path
}

/// Detects an installed local Edge / Chromium / Chrome executable once per process.
pub fn detect_headless_browser() -> Option<PathBuf> {
    HEADLESS_BROWSER_BIN
        .get_or_init(|| {
            #[cfg(windows)]
            {
                let mut candidates: Vec<PathBuf> = vec![
                    PathBuf::from(r"C:\Program Files (x86)\Microsoft\Edge\Application\msedge.exe"),
                    PathBuf::from(r"C:\Program Files\Microsoft\Edge\Application\msedge.exe"),
                    PathBuf::from(r"C:\Program Files\Google\Chrome\Application\chrome.exe"),
                    PathBuf::from(r"C:\Program Files (x86)\Google\Chrome\Application\chrome.exe"),
                ];
                if let Some(local_app) = std::env::var_os("LOCALAPPDATA") {
                    candidates.push(
                        PathBuf::from(&local_app)
                            .join("Google")
                            .join("Chrome")
                            .join("Application")
                            .join("chrome.exe"),
                    );
                    candidates.push(
                        PathBuf::from(&local_app)
                            .join("Microsoft")
                            .join("Edge")
                            .join("Application")
                            .join("msedge.exe"),
                    );
                }
                for cand in candidates {
                    if cand.is_file() {
                        return Some(cand);
                    }
                }
                find_in_path(&["msedge.exe", "chrome.exe", "chromium.exe"])
            }
            #[cfg(target_os = "macos")]
            {
                let user_apps = std::env::home_dir().map(|home| home.join("Applications"));
                for root in std::iter::once(PathBuf::from("/Applications")).chain(user_apps) {
                    for name in [
                        "Google Chrome",
                        "Microsoft Edge",
                        "Brave Browser",
                        "Chromium",
                    ] {
                        let bin = root.join(format!("{name}.app/Contents/MacOS/{name}"));
                        if bin.is_file() {
                            return Some(bin);
                        }
                    }
                }
                find_in_path(&[
                    "google-chrome",
                    "microsoft-edge",
                    "brave-browser",
                    "chromium",
                    "chromium-browser",
                    "google-chrome-stable",
                    "microsoft-edge-stable",
                    "Google Chrome",
                    "Microsoft Edge",
                    "Brave Browser",
                    "Chromium",
                ])
            }
            #[cfg(not(any(windows, target_os = "macos")))]
            {
                let candidates = [
                    "/usr/bin/chromium",
                    "/usr/bin/chromium-browser",
                    "/usr/bin/google-chrome",
                    "/usr/bin/google-chrome-stable",
                    "/usr/bin/microsoft-edge",
                    "/usr/bin/microsoft-edge-stable",
                    "/snap/bin/chromium",
                ];
                for cand in candidates {
                    let p = PathBuf::from(cand);
                    if p.is_file() {
                        return Some(p);
                    }
                }
                find_in_path(&[
                    "chromium",
                    "chromium-browser",
                    "google-chrome",
                    "google-chrome-stable",
                    "microsoft-edge",
                ])
            }
        })
        .clone()
}

fn find_in_path(names: &[&str]) -> Option<PathBuf> {
    let path_var = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path_var) {
        for name in names {
            let cand = dir.join(name);
            if cand.is_file() {
                return Some(cand);
            }
        }
    }
    None
}

/// Builds command arguments for capturing a `320×200` static PNG snapshot via headless Chromium/Edge.
pub fn build_headless_screenshot_args(
    headless_flag: &str,
    screenshot_out: &Path,
    profile_dir: &Path,
    file_url: &str,
) -> Vec<String> {
    vec![
        headless_flag.to_string(),
        "--disable-gpu".to_string(),
        "--hide-scrollbars".to_string(),
        "--no-first-run".to_string(),
        "--no-default-browser-check".to_string(),
        "--disable-extensions".to_string(),
        "--disable-background-networking".to_string(),
        "--disable-sync".to_string(),
        "--window-size=320,200".to_string(),
        "--force-device-scale-factor=1".to_string(),
        format!("--user-data-dir={}", profile_dir.display()),
        format!("--screenshot={}", screenshot_out.display()),
        file_url.to_string(),
    ]
}

fn is_valid_png_bytes(bytes: &[u8]) -> bool {
    bytes.len() > PNG_SIGNATURE.len() && bytes.starts_with(PNG_SIGNATURE)
}

/// Reads up to 24 KiB of a local HTML file on a background thread and extracts its lightweight
/// `HtmlSkeletonPreview` without loading huge HTML bundles entirely into memory (`WO-179`).
fn read_html_skeleton_blocking(html_path: &Path) -> Option<HtmlSkeletonPreview> {
    use std::io::Read as _;
    if is_unc_or_network_path(html_path) {
        return None;
    }
    let fallback_title = html_path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("index.html");
    let file = std::fs::File::open(html_path).ok()?;
    let mut buf = Vec::new();
    file.take((MAX_SNIPPET_READ_BYTES * 4) as u64)
        .read_to_end(&mut buf)
        .ok()?;
    let text = String::from_utf8_lossy(&buf);
    Some(parse_html_skeleton(&text, fallback_title))
}

/// Extracts the display title and up to 2 concise deduplicated structural preview lines for an
/// HTML grid card's `HtmlSkeletonPreview` fallback stage when headless capture is unavailable (`WO-179`).
fn html_skeleton_card_preview(skeleton: &HtmlSkeletonPreview) -> (String, Vec<String>) {
    let title = skeleton.title.trim().to_string();
    let mut lines: Vec<String> = Vec::new();
    for item in skeleton.headings.iter().chain(skeleton.lines.iter()) {
        let trimmed = item.trim();
        if trimmed.is_empty()
            || trimmed == title.as_str()
            || lines.iter().any(|existing| existing.as_str() == trimmed)
        {
            continue;
        }
        lines.push(trimmed.to_string());
        if lines.len() >= 2 {
            break;
        }
    }
    (title, lines)
}

/// Background-thread worker: checks disk cache `thumbs/<hash>.png` first (0ms hit), otherwise
/// spawns low-priority headless Edge/Chromium to capture a `320×200` PNG and caches it atomically.
fn load_or_capture_html_snapshot_blocking(
    html_path: &Path,
    force_refresh: bool,
) -> (Option<Vec<u8>>, bool, Option<HtmlSkeletonPreview>) {
    if is_unc_or_network_path(html_path) {
        return (None, false, None);
    }
    let skeleton = read_html_skeleton_blocking(html_path);

    let Some((mtime_secs, mtime_nanos, len)) = file_cache_fingerprint(html_path) else {
        return (None, false, skeleton);
    };
    let cache_dir = html_thumb_cache_dir();
    let cache_png = html_snapshot_cache_path(&cache_dir, html_path, mtime_secs, mtime_nanos, len);

    // Fast path: 0ms disk cache hit.
    if !force_refresh
        && cache_png.is_file()
        && let Ok(bytes) = std::fs::read(&cache_png)
        && is_valid_png_bytes(&bytes)
    {
        return (Some(bytes), true, skeleton);
    }

    let Some(browser_bin) = detect_headless_browser() else {
        return (None, false, skeleton);
    };
    if std::fs::create_dir_all(&cache_dir).is_err() {
        return (None, false, skeleton);
    }

    let seq = TMP_CAPTURE_SEQ.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id();
    let tmp_png = cache_dir.join(format!(".tmp-snap-{pid}-{seq}.png"));
    let tmp_profile = std::env::temp_dir().join(format!("wb-html-snap-profile-{pid}-{seq}"));
    let file_url = file_path_to_file_url(html_path);

    let mut captured: Option<Vec<u8>> = None;
    for headless_flag in ["--headless=new", "--headless"] {
        let _ = std::fs::remove_file(&tmp_png);
        let _ = std::fs::create_dir_all(&tmp_profile);
        let args =
            build_headless_screenshot_args(headless_flag, &tmp_png, &tmp_profile, &file_url);
        let mut cmd = std::process::Command::new(&browser_bin);
        cmd.args(&args)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null());
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            // CREATE_NO_WINDOW (0x08000000) | BELOW_NORMAL_PRIORITY_CLASS (0x00004000)
            cmd.creation_flags(0x0800_0000 | 0x0000_4000);
        }
        let Ok(mut child) = cmd.spawn() else {
            continue;
        };
        let deadline = Instant::now() + HTML_CAPTURE_TIMEOUT;
        let mut finished = false;
        while Instant::now() < deadline {
            match child.try_wait() {
                Ok(Some(_)) => {
                    finished = true;
                    break;
                }
                Ok(None) => std::thread::sleep(Duration::from_millis(60)),
                Err(_) => break,
            }
        }
        if !finished {
            let _ = child.kill();
            let _ = child.wait();
        }
        if tmp_png.is_file()
            && let Ok(bytes) = std::fs::read(&tmp_png)
            && is_valid_png_bytes(&bytes)
        {
            let _ = std::fs::rename(&tmp_png, &cache_png).or_else(|_| {
                let res = std::fs::write(&cache_png, &bytes);
                let _ = std::fs::remove_file(&tmp_png);
                res
            });
            captured = Some(bytes);
            break;
        }
    }

    let _ = std::fs::remove_file(&tmp_png);
    let _ = std::fs::remove_dir_all(&tmp_profile);
    (captured, false, skeleton)
}

pub enum RevealPlatform {
    Windows,
    MacOs,
    Xdg,
}

/// Pure command spec for revealing a file in the platform's file manager.
pub fn build_reveal_command_spec(path: &Path, platform: RevealPlatform) -> (String, Vec<String>) {
    match platform {
        RevealPlatform::MacOs => (
            "open".into(),
            vec!["-R".into(), path.to_string_lossy().into_owned()],
        ),
        RevealPlatform::Windows => {
            let cleaned = strip_windows_verbatim_prefix(path.to_path_buf());
            let win_path = cleaned.to_string_lossy().replace('/', "\\");
            if win_path.contains(',') {
                // `explorer.exe /select,<path>` splits on literal commas; fall back to opening
                // the directory directly so paths containing commas never fail or mis-target.
                let fallback = if cleaned.is_dir() {
                    win_path
                } else {
                    cleaned
                        .parent()
                        .filter(|p| !p.as_os_str().is_empty())
                        .map(|p| p.to_string_lossy().replace('/', "\\"))
                        .unwrap_or(win_path)
                };
                ("explorer.exe".to_string(), vec![fallback])
            } else {
                (
                    "explorer.exe".to_string(),
                    vec![format!("/select,{win_path}")],
                )
            }
        }
        RevealPlatform::Xdg => {
            let parent = if path.is_dir() {
                path.to_path_buf()
            } else {
                path.parent()
                    .filter(|p| !p.as_os_str().is_empty())
                    .map(Path::to_path_buf)
                    .unwrap_or_else(|| path.to_path_buf())
            };
            (
                "xdg-open".to_string(),
                vec![parent.to_string_lossy().to_string()],
            )
        }
    }
}

/// Opens a local file with the OS default application (zero shell interpolation).
pub fn open_file_in_os(path: &Path) -> Result<(), String> {
    if !path.exists() {
        return Err(format!("文件不存在：{}", path.display()));
    }
    let resolved = std::fs::canonicalize(path)
        .map(strip_windows_verbatim_prefix)
        .unwrap_or_else(|_| path.to_path_buf());
    #[cfg(windows)]
    {
        std::process::Command::new("explorer.exe")
            .arg(&resolved)
            .spawn()
            .map_err(|e| format!("打开文件失败：{e}"))?;
        Ok(())
    }
    #[cfg(not(windows))]
    {
        #[cfg(target_os = "macos")]
        let opener = "open";
        #[cfg(not(target_os = "macos"))]
        let opener = "xdg-open";
        let mut child = std::process::Command::new(opener)
            .arg(&resolved)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .map_err(|e| format!("打开文件失败：{e}"))?;
        std::thread::spawn(move || {
            let _ = child.wait();
        });
        Ok(())
    }
}

/// Selects a local file in Explorer or Finder, or opens its parent with xdg-open.
pub fn reveal_file_in_os(path: &Path) -> Result<(), String> {
    let target = if path.exists() {
        std::fs::canonicalize(path)
            .map(strip_windows_verbatim_prefix)
            .unwrap_or_else(|_| path.to_path_buf())
    } else if let Some(parent) = path.parent().filter(|p| p.exists()) {
        std::fs::canonicalize(parent)
            .map(strip_windows_verbatim_prefix)
            .unwrap_or_else(|_| parent.to_path_buf())
    } else {
        return Err(format!("路径不存在：{}", path.display()));
    };

    let platform = if cfg!(windows) {
        RevealPlatform::Windows
    } else if cfg!(target_os = "macos") {
        RevealPlatform::MacOs
    } else {
        RevealPlatform::Xdg
    };
    let (bin, args) = build_reveal_command_spec(&target, platform);
    #[cfg(windows)]
    {
        std::process::Command::new(bin)
            .args(args)
            .spawn()
            .map_err(|e| format!("打开所在位置失败：{e}"))?;
        Ok(())
    }
    #[cfg(not(windows))]
    {
        let mut child = std::process::Command::new(bin)
            .args(args)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .map_err(|e| format!("打开所在位置失败：{e}"))?;
        std::thread::spawn(move || {
            let _ = child.wait();
        });
        Ok(())
    }
}

// Even explicit OS actions can block on metadata for slow network paths.
enum FileAction {
    Open(PathBuf),
    Reveal(PathBuf),
    Play(WorkspacePreview),
}

enum FileActionError {
    NotFound(String),
    Other(String),
}

impl FileAction {
    fn run_blocking(self) -> Result<(), FileActionError> {
        match self {
            Self::Open(path) => match std::fs::metadata(&path) {
                Err(err)
                    if matches!(
                        err.kind(),
                        std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
                    ) =>
                {
                    Err(FileActionError::NotFound(format!(
                        "文件或目录不存在：{}",
                        path.display()
                    )))
                }
                _ => open_file_in_os(&path).map_err(FileActionError::Other),
            },
            Self::Reveal(path) => reveal_file_in_os(&path).map_err(FileActionError::Other),
            Self::Play(preview) => match preview.probe_blocking() {
                WorkspaceMediaProbe::Present(path) => {
                    open_file_in_os(&path).map_err(FileActionError::Other)
                }
                WorkspaceMediaProbe::Missing => Err(FileActionError::NotFound(format!(
                    "文件或目录不存在：{}",
                    preview.relative_path
                ))),
                WorkspaceMediaProbe::Indeterminate => Err(FileActionError::Other(
                    "无法预览工作区外或不存在的媒体文件".to_string(),
                )),
            },
        }
    }

    fn schedule(
        self,
        shell: &WorkbenchShell,
        success: Option<String>,
        preview_fallback: Option<String>,
        missing_media_key: Option<String>,
        cx: &mut Context<WorkbenchShell>,
    ) {
        if shell.store().is_remote_composer_target() {
            return;
        }
        let root = shell.eligible_local_files_root();
        let thread = shell.store().active_display_thread().map(|t| t.id.clone());
        let preview_fallback = preview_fallback.map(|path| (path, shell.file_preview_target(cx)));
        cx.spawn(async move |weak, cx| {
            let result = cx
                .background_executor()
                .spawn(async move { self.run_blocking() })
                .await;
            let _ = weak.update(cx, |shell, cx| {
                if shell.store().is_remote_composer_target()
                    || shell.eligible_local_files_root() != root
                    || shell.store().active_display_thread().map(|t| t.id.as_str())
                        != thread.as_deref()
                {
                    return;
                }
                match result {
                    Ok(()) => {
                        if let Some(message) = success {
                            shell.show_toast(ToastTone::Success, message, cx);
                        }
                    }
                    Err(FileActionError::NotFound(err)) => {
                        if let Some(key) = missing_media_key {
                            shell.mark_library_media_key_missing(&key, cx);
                            shell.show_toast(ToastTone::Error, err, cx);
                        } else if let Some((relative, target)) = preview_fallback
                            && shell.file_preview_target(cx) == target
                        {
                            shell.open_workspace_file_preview(relative, cx);
                        } else {
                            shell.show_toast(ToastTone::Error, err, cx);
                        }
                    }
                    Err(FileActionError::Other(err)) => {
                        if let Some((relative, target)) = preview_fallback
                            && shell.file_preview_target(cx) == target
                        {
                            shell.open_workspace_file_preview(relative, cx);
                        } else {
                            shell.show_toast(ToastTone::Error, err, cx);
                        }
                    }
                }
            });
        })
        .detach();
    }
}

// ============================================================================
// Session Asset Aggregation (Produced + Referenced + Media)
// ============================================================================

/// Extracts `@path/to/file.ext` file mentions from user messages and drafts.
pub fn extract_at_file_mentions(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let bytes = text.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'@' {
            let valid_before = i == 0 || bytes[i - 1].is_ascii_whitespace() || bytes[i - 1] == b'(';
            if valid_before {
                let start = i + 1;
                let mut end = start;
                while end < bytes.len() {
                    let ch = text[end..].chars().next().unwrap_or(' ');
                    if ch.is_whitespace()
                        || matches!(
                            ch,
                            '，' | '。'
                                | '；'
                                | '、'
                                | '：'
                                | '！'
                                | '？'
                                | '"'
                                | '\''
                                | '<'
                                | '>'
                                | ')'
                                | ']'
                                | ','
                                | ';'
                                | '`'
                        )
                    {
                        break;
                    }
                    end += ch.len_utf8();
                }
                let raw = text[start..end].trim_end_matches(['.', ':', ')']);
                if looks_like_file_path(raw) && !out.iter().any(|p| p == raw) {
                    out.push(raw.to_string());
                }
                i = end;
                continue;
            }
        }
        i += 1;
    }
    out
}

/// Extracts explicit local links, backticked paths and bare build output paths.
fn extract_explicit_file_paths(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut seen = BTreeSet::new();
    let mut add = |path: String| {
        if !path.is_empty() && !path.contains('\0') && seen.insert(path.clone()) {
            out.push(path);
        }
    };
    for (index, span) in text.split('`').enumerate() {
        let quoted = index % 2 == 1;
        for token in span.split(|c: char| {
            c.is_whitespace()
                || matches!(
                    c,
                    '(' | ')' | '"' | '\'' | '<' | '>' | '，' | '。' | '、' | '：' | '；'
                )
        }) {
            let token = token.trim_end_matches([',', ';', '.']);
            let file_uri = token
                .get(..7)
                .is_some_and(|s| s.eq_ignore_ascii_case("file://"));
            if !token.starts_with(['@', '['])
                && (file_uri || quoted || token.contains(['/', '\\']) || is_apk_path(token))
                && let Some(link) = LocalFileLink::parse(token)
                && (file_uri || looks_like_file_path(&link.path))
            {
                add(link.path);
            }
        }
    }
    // Markdown also permits a bare filename, or a destination containing spaces inside <...>.
    for destination in text.split("](").skip(1) {
        let Some((raw, _)) = destination.split_once(')') else {
            continue;
        };
        let raw = raw.trim().trim_matches(['<', '>']);
        if let Some(link) = LocalFileLink::parse(raw)
            && looks_like_file_path(&link.path)
        {
            add(link.path);
        }
    }
    out
}

fn is_apk_path(path: &str) -> bool {
    path.rsplit_once('.')
        .is_some_and(|(_, ext)| ext.eq_ignore_ascii_case("apk"))
}

fn looks_like_file_path(raw: &str) -> bool {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.len() > 260
        || trimmed.contains("://")
        || trimmed.starts_with("http")
        || trimmed.starts_with("thread:")
        || trimmed.starts_with("workbench:")
        || trimmed.starts_with("mailto:")
        || trimmed.contains('\n')
        || trimmed.contains('\r')
    {
        return false;
    }
    let Some(ext) = Path::new(trimmed).extension().and_then(|e| e.to_str()) else {
        return false;
    };
    (1..=12).contains(&ext.len()) && ext.chars().all(|c| c.is_ascii_alphanumeric())
}

fn strip_workspace_prefix<'a>(
    abs_norm: &'a str,
    root_trim: &str,
    ignore_ascii_case: bool,
) -> Option<&'a str> {
    let prefix = abs_norm.get(..root_trim.len())?;
    let matches = if ignore_ascii_case {
        prefix.eq_ignore_ascii_case(root_trim)
    } else {
        prefix == root_trim
    };
    if !matches {
        return None;
    }
    abs_norm[root_trim.len()..].strip_prefix('/')
}

fn is_absolute_asset_path(path: &str) -> bool {
    Path::new(path).is_absolute()
        || path.starts_with('/')
        || path.starts_with(r"\\")
        || matches!(path.as_bytes(), [drive, b':', b'/' | b'\\', ..] if drive.is_ascii_alphabetic())
}

fn normalize_asset_path_and_resolve(
    raw: &str,
    workspace_root: Option<&str>,
    is_remote: bool,
) -> Option<(String, String, Option<PathBuf>)> {
    let trimmed = raw
        .trim()
        .trim_matches(['"', '\'', '`'])
        .trim_start_matches("./");
    if trimmed.is_empty() || trimmed.contains('\0') {
        return None;
    }
    let path_obj = Path::new(trimmed);
    let absolute = is_absolute_asset_path(trimmed);
    let resolved = if is_remote {
        None
    } else if absolute {
        Some(path_obj.to_path_buf())
    } else {
        workspace_root
            .filter(|r| !r.trim().is_empty())
            .map(|root| PathBuf::from(root).join(trimmed))
    };

    // Prefer clean workspace-relative display path whenever the path lives inside workspace_root.
    let display_path = if let (Some(root), Some(abs)) = (
        workspace_root.filter(|r| !r.trim().is_empty()),
        resolved.as_ref(),
    ) {
        let root_clean = strip_windows_verbatim_prefix(PathBuf::from(root));
        let root_norm = root_clean.to_string_lossy().replace('\\', "/");
        let root_trim = root_norm.trim_end_matches('/');
        let abs_clean = strip_windows_verbatim_prefix(abs.clone());
        let abs_norm = abs_clean.to_string_lossy().replace('\\', "/");
        if let Some(rel) = strip_workspace_prefix(&abs_norm, root_trim, cfg!(windows)) {
            normalize_workspace_relative_path(Path::new(rel)).unwrap_or(abs_norm)
        } else if !absolute {
            normalize_workspace_relative_path(Path::new(trimmed))
                .unwrap_or_else(|| trimmed.replace('\\', "/"))
        } else {
            abs_norm
        }
    } else if !absolute {
        normalize_workspace_relative_path(Path::new(trimmed))
            .unwrap_or_else(|| trimmed.replace('\\', "/"))
    } else {
        trimmed.replace('\\', "/")
    };

    let key = display_path.to_ascii_lowercase();
    Some((key, display_path, resolved))
}

fn excerpt_from_diff_file(file: &UnifiedDiffFile) -> Option<String> {
    let mut lines = Vec::new();
    for hunk in &file.hunks {
        for line in &hunk.lines {
            if line.kind == workbench_core::model::DiffLineKind::Removed {
                continue;
            }
            lines.push(line.content.clone());
            if lines.len() >= 12 {
                return Some(lines.join("\n"));
            }
        }
    }
    (!lines.is_empty()).then(|| lines.join("\n"))
}

fn diff_file_origin(file: &UnifiedDiffFile) -> AssetOrigin {
    if file.deletions == 0
        && file.additions > 0
        && file
            .hunks
            .first()
            .is_some_and(|h| h.header.starts_with("@@ -0,0"))
    {
        AssetOrigin::Generated
    } else {
        AssetOrigin::Modified
    }
}

/// Resolves the best transcript target index for an item at `item_idx` (`WO-030`):
/// - For a `ToolCall`, prefers the latest completed `AssistantMessage` within the same turn
///   (scanning forward up to the next `UserMessage`), falling back to the `ToolCall` itself
///   when the turn has no completed assistant reply yet or is still streaming.
/// - For `AssistantMessage` / `UserMessage` and other items, anchors directly to `item_idx`.
pub fn resolve_turn_reply_anchor_index(transcript: &[TranscriptItem], item_idx: usize) -> usize {
    if !matches!(transcript.get(item_idx), Some(TranscriptItem::ToolCall(_))) {
        return item_idx;
    }
    let mut latest_reply_idx: Option<usize> = None;
    for (idx, item) in transcript.iter().enumerate().skip(item_idx + 1) {
        match item {
            TranscriptItem::UserMessage { .. } => break,
            TranscriptItem::AssistantMessage {
                content,
                blocks,
                is_streaming: false,
                ..
            } if !content.trim().is_empty() || !blocks.is_empty() => {
                latest_reply_idx = Some(idx);
            }
            _ => {}
        }
    }
    latest_reply_idx.unwrap_or(item_idx)
}

/// Provenance tier used to pick the most authoritative latest source anchor (`WO-030`).
/// Higher-tier provenance always supersedes lower-tier provenance; within the same tier,
/// later chronological occurrences supersede earlier ones.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum AssetSourcePriority {
    /// Thread-only provenance (e.g. `turn_changes` snapshot with no matching transcript item).
    ThreadOnly = 0,
    /// Explicit read/reference mention (user `@mention`, `ReadResult`, read tool, assistant code mention).
    ReferencedMention = 1,
    /// Assistant message text or command output mentioning a media/HTML path (no direct write tool).
    TextOrCommandMention = 2,
    /// Confirmed file write/edit tool (`ToolPayload::Diff` or succeeded `ToolCategory::Edit` tool).
    DirectWriteTool = 3,
}

/// Extracts file path candidates from a tool call's `summary` and `detail`, also recognizing
/// plain path summaries without backticks (e.g. `"src/app.rs"` or `"reports/latest.html"`).
fn extract_tool_file_paths(summary: &str, detail: &str) -> Vec<String> {
    let mut out = Vec::new();
    let trimmed_summary = summary.trim().trim_matches(['"', '\'', '`']);
    if !trimmed_summary.contains(' ') && looks_like_file_path(trimmed_summary) {
        out.push(trimmed_summary.to_string());
    }
    for cand in extract_explicit_file_paths(summary)
        .into_iter()
        .chain(extract_explicit_file_paths(detail))
    {
        if !out.iter().any(|existing| existing == &cand) {
            out.push(cand);
        }
    }
    out
}

/// Automatically aggregates all produced and referenced file assets in the current session.
pub fn collect_session_assets(
    store: &workbench_core::model::WorkbenchStore,
    workspace_root: Option<&str>,
) -> Vec<SessionAsset> {
    let is_remote = store.is_remote_composer_target();
    let remote_meta = store.active_remote_thread.as_ref().map(|r| {
        (
            r.host_id.clone(),
            r.shared_workspace_id.clone(),
            r.summary.title.clone(),
        )
    });
    let mut order: Vec<String> = Vec::new();
    let mut map: BTreeMap<String, SessionAsset> = BTreeMap::new();
    let mut best_sources: BTreeMap<String, (AssetSourcePriority, AssetSourceLocation)> =
        BTreeMap::new();

    let mut upsert = |raw_path: &str,
                      origin: AssetOrigin,
                      was_referenced: bool,
                      excerpt: Option<String>,
                      diff_stats: Option<(usize, usize)>,
                      image_attachment: Option<ImageAttachment>,
                      source: Option<(AssetSourcePriority, AssetSourceLocation)>| {
        let Some(asset) = SessionAsset::referenced(raw_path, workspace_root, is_remote) else {
            return;
        };
        let key = &asset.key;
        if let Some((priority, src)) = source
            && src.is_valid()
        {
            match best_sources.get(key) {
                Some((existing_prio, _)) if *existing_prio > priority => {}
                _ => {
                    best_sources.insert(key.clone(), (priority, src));
                }
            }
        }
        if let Some(existing) = map.get_mut(key) {
            if origin > existing.origin {
                existing.origin = origin;
            }
            existing.was_referenced |= was_referenced;
            if existing.inline_excerpt.is_none() && excerpt.is_some() {
                existing.inline_excerpt = excerpt;
            }
            if diff_stats.is_some() {
                existing.diff_stats = diff_stats;
            }
            if existing.image_attachment.is_none() && image_attachment.is_some() {
                existing.image_attachment = image_attachment;
                existing.kind = AssetKind::Image;
            }
        } else {
            order.push(key.clone());
            map.insert(
                key.clone(),
                SessionAsset {
                    origin,
                    was_referenced,
                    kind: if image_attachment.is_some() { AssetKind::Image } else { asset.kind },
                    inline_excerpt: excerpt,
                    image_attachment,
                    diff_stats,
                    ..asset
                },
            );
        }
    };

    if let Some(thread) = store.active_display_thread() {
        let source_thread_id = thread.id.clone();
        let source_host_id = remote_meta.as_ref().map(|(h, _, _)| h.clone());
        let source_shared_workspace_id = remote_meta.as_ref().map(|(_, ws, _)| ws.clone());
        let source_thread_title = (!thread.title.trim().is_empty())
            .then(|| thread.title.clone())
            .or_else(|| {
                remote_meta
                    .as_ref()
                    .map(|(_, _, t)| t.clone())
                    .filter(|t| !t.trim().is_empty())
            });

        let thread_only_source = AssetSourceLocation {
            source_thread_id: source_thread_id.clone(),
            source_host_id: source_host_id.clone(),
            source_shared_workspace_id: source_shared_workspace_id.clone(),
            source_thread_title: source_thread_title.clone(),
            target_item_id: None,
            target_item_seq: None,
        };

        // 1. Confirmed turn/diff file changes (highest-signal produced files).
        //    Attach honest thread-level provenance first; step 2 upgrades to exact item/seq
        //    whenever a matching transcript entry exists.
        for file in thread.confirmed_file_changes() {
            upsert(
                &file.path,
                diff_file_origin(&file),
                false,
                excerpt_from_diff_file(&file),
                Some((file.additions, file.deletions)),
                None,
                Some((AssetSourcePriority::ThreadOnly, thread_only_source.clone())),
            );
        }

        let make_source_for_slice =
            |items: &[TranscriptItem],
             item_idx: usize,
             is_resident_page: bool|
             -> Option<AssetSourceLocation> {
                let target_idx = resolve_turn_reply_anchor_index(items, item_idx);
                let target_item = items.get(target_idx)?;
                let target_item_id = target_item.id().to_string();
                let target_item_seq = if is_resident_page && !is_remote {
                    store
                        .active_thread_item_seqs
                        .get(&target_item_id)
                        .copied()
                        .or_else(|| {
                            thread
                                .earliest_loaded_seq
                                .map(|base| base.saturating_add(target_idx as i64))
                        })
                        .or_else(|| (!store.persistence_backed).then_some((target_idx as i64) + 1))
                } else {
                    None
                };
                Some(AssetSourceLocation {
                    source_thread_id: source_thread_id.clone(),
                    source_host_id: source_host_id.clone(),
                    source_shared_workspace_id: source_shared_workspace_id.clone(),
                    source_thread_title: source_thread_title.clone(),
                    target_item_id: Some(target_item_id),
                    target_item_seq,
                })
            };

        // 2. Chronological transcript scan: archived in-memory pages (oldest -> newest)
        //    followed by resident `thread.transcript`.
        let slices = thread
            .archived_history_pages
            .iter()
            .map(|page| (page.as_slice(), false))
            .chain(std::iter::once((thread.transcript.as_slice(), true)));

        for (items, is_resident_page) in slices {
            for (item_idx, item) in items.iter().enumerate() {
                let item_source = make_source_for_slice(items, item_idx, is_resident_page);
                let with_prio = |prio: AssetSourcePriority| {
                    item_source.clone().map(|src| (prio, src))
                };
                match item {
                    TranscriptItem::UserMessage {
                        content, images, ..
                    } => {
                        let (body, paths) =
                            workbench_core::model::split_trailing_file_paths(content);
                        for mention in extract_at_file_mentions(body)
                            .into_iter()
                            .chain(extract_explicit_file_paths(body))
                            .chain(
                                paths
                                    .into_iter()
                                    .filter(|file| file.can_reveal())
                                    .map(|file| file.path),
                            )
                        {
                            upsert(
                                &mention,
                                AssetOrigin::Referenced,
                                true,
                                None,
                                None,
                                None,
                                with_prio(AssetSourcePriority::ReferencedMention),
                            );
                        }
                        for att in images {
                            let rel = format!("attachments/{}", att.display_name());
                            upsert(
                                &rel,
                                AssetOrigin::Referenced,
                                true,
                                None,
                                None,
                                Some(att.clone()),
                                with_prio(AssetSourcePriority::ReferencedMention),
                            );
                        }
                    }
                    TranscriptItem::ToolCall(rec) => match &rec.payload {
                        ToolPayload::Diff { files } if rec.status.is_succeeded() => {
                            for file in files {
                                if file.confirmed {
                                    upsert(
                                        &file.path,
                                        diff_file_origin(file),
                                        false,
                                        excerpt_from_diff_file(file),
                                        Some((file.additions, file.deletions)),
                                        None,
                                        with_prio(AssetSourcePriority::DirectWriteTool),
                                    );
                                }
                            }
                        }
                        ToolPayload::ReadResult { path, preview, .. } => {
                            let excerpt = (!preview.trim().is_empty()).then(|| preview.clone());
                            upsert(
                                path,
                                AssetOrigin::Referenced,
                                true,
                                excerpt,
                                None,
                                None,
                                with_prio(AssetSourcePriority::ReferencedMention),
                            );
                        }
                        ToolPayload::Text { detail } => {
                            let is_edit =
                                rec.category == ToolCategory::Edit && rec.status.is_succeeded();
                            let is_read = rec.category == ToolCategory::Read;
                            if let Some(art_path) = extract_markdown_artifact_path(rec) {
                                let (orig, prio) = if is_edit {
                                    (AssetOrigin::Generated, AssetSourcePriority::DirectWriteTool)
                                } else {
                                    (
                                        AssetOrigin::Referenced,
                                        AssetSourcePriority::ReferencedMention,
                                    )
                                };
                                upsert(
                                    &art_path,
                                    orig,
                                    !is_edit,
                                    None,
                                    None,
                                    None,
                                    with_prio(prio),
                                );
                            }
                            if is_edit || is_read {
                                for cand in extract_tool_file_paths(&rec.summary, detail) {
                                    let (orig, prio) = if is_edit {
                                        let lower = rec.tool_name.to_ascii_lowercase();
                                        let o = if lower.contains("write")
                                            || lower.contains("create")
                                            || lower.contains("new")
                                        {
                                            AssetOrigin::Generated
                                        } else {
                                            AssetOrigin::Modified
                                        };
                                        (o, AssetSourcePriority::DirectWriteTool)
                                    } else {
                                        (
                                            AssetOrigin::Referenced,
                                            AssetSourcePriority::ReferencedMention,
                                        )
                                    };
                                    upsert(
                                        &cand,
                                        orig,
                                        is_read,
                                        None,
                                        None,
                                        None,
                                        with_prio(prio),
                                    );
                                }
                            }
                        }
                        ToolPayload::Command { output, .. } if rec.status.is_succeeded() => {
                            for cand in extract_explicit_file_paths(output) {
                                let kind = AssetKind::from_path(&cand);
                                if kind == AssetKind::Html || kind.is_media() || is_apk_path(&cand)
                                {
                                    upsert(
                                        &cand,
                                        AssetOrigin::Generated,
                                        false,
                                        None,
                                        None,
                                        None,
                                        with_prio(AssetSourcePriority::TextOrCommandMention),
                                    );
                                }
                            }
                        }
                        _ => {}
                    },
                    TranscriptItem::AssistantMessage { content, .. } => {
                        for cand in extract_explicit_file_paths(content)
                            .into_iter()
                            .chain(extract_at_file_mentions(content))
                        {
                            let kind = AssetKind::from_path(&cand);
                            // A reference survives even if a build is still running. Do not
                            // stat every link on the UI thread during each Library render.
                            let (origin, prio) = if kind == AssetKind::Html || kind.is_media() {
                                (
                                    AssetOrigin::Generated,
                                    AssetSourcePriority::TextOrCommandMention,
                                )
                            } else {
                                (
                                    AssetOrigin::Referenced,
                                    AssetSourcePriority::ReferencedMention,
                                )
                            };
                            upsert(
                                &cand,
                                origin,
                                origin == AssetOrigin::Referenced,
                                None,
                                None,
                                None,
                                with_prio(prio),
                            );
                        }
                    }
                    _ => {}
                }
            }
        }
    }

    // 3. Active composer draft `@` mentions & image attachments (unsent -> no transcript anchor).
    let draft_key = store.active_composer_draft_key();
    for mention in extract_at_file_mentions(store.draft_for(draft_key.as_deref())) {
        upsert(&mention, AssetOrigin::Referenced, true, None, None, None, None);
    }
    for att in store.draft_images_for(draft_key.as_deref()) {
        let rel = format!("attachments/{}", att.display_name());
        upsert(
            &rel,
            AssetOrigin::Referenced,
            true,
            None,
            None,
            Some(att.clone()),
            None,
        );
    }

    let mut assets: Vec<SessionAsset> = order
        .into_iter()
        .filter_map(|key| {
            let mut asset = map.remove(&key)?;
            asset.source = best_sources.remove(&key).map(|(_, src)| src);
            Some(asset)
        })
        .collect();
    // Surface media assets first, then produced files, then referenced files.
    assets.sort_by_key(|a| {
        let visual_rank = match a.kind {
            AssetKind::Image => 0u8,
            AssetKind::Video => 1,
            AssetKind::Audio => 2,
            AssetKind::Html => 3,
            AssetKind::Code => 4,
            AssetKind::Document => 5,
            AssetKind::Other => 6,
        };
        let origin_rank = match a.origin {
            AssetOrigin::Generated => 0u8,
            AssetOrigin::Modified => 1,
            AssetOrigin::Referenced => 2,
        };
        (origin_rank, visual_rank)
    });
    assets
}

// ============================================================================
// Library Async Cache State & Full-Window Darkroom Lightbox
// ============================================================================

#[derive(Clone)]
pub struct CachedThumbEntry {
    pub image: Option<Arc<Image>>,
    pub natural_width: Option<u32>,
    pub natural_height: Option<u32>,
    pub html_skeleton: Option<HtmlSkeletonPreview>,
    pub cache_hit: bool,
    pub failed: bool,
    pub owns_gpu_asset: bool,
}

/// Decoded thumbnail payload returned by [`load_preview_image_blocking`] (`WO-171`).
/// Preserves the original (post-EXIF-orientation) pixel dimensions even when oversized raster
/// images are downscaled to `<= LIBRARY_THUMB_MAX_EDGE` px on a background thread.
#[derive(Clone, Debug)]
struct LoadedPreviewImage {
    image: Arc<Image>,
    natural_width: Option<u32>,
    natural_height: Option<u32>,
}

/// Computes the CSS `object-fit: scale-down` logical display size `(width, height)` for an image
/// with natural pixel dimensions `(natural_w, natural_h)` inside a thumbnail stage `(stage_w, stage_h)`
/// (`WO-171`).
///
/// - Small images (`natural_w <= stage_w` and `natural_h <= stage_h`) stay at their exact natural
///   logical size and are never upscaled or blurred.
/// - Larger landscape/portrait/square images scale down proportionally so the full image fits
///   inside the stage without clipping.
pub fn compute_media_thumb_scale_down_size(
    natural_w: u32,
    natural_h: u32,
    stage_w: f32,
    stage_h: f32,
) -> Option<(f32, f32)> {
    if natural_w == 0
        || natural_h == 0
        || !stage_w.is_finite()
        || !stage_h.is_finite()
        || stage_w <= 0.0
        || stage_h <= 0.0
    {
        return None;
    }
    let nw = natural_w as f32;
    let nh = natural_h as f32;
    let scale = (stage_w / nw).min(stage_h / nh).min(1.0);
    let display_w = (nw * scale).min(stage_w).max(1.0);
    let display_h = (nh * scale).min(stage_h).max(1.0);
    Some((display_w, display_h))
}

/// Computes thumbnail stage height for a media grid card (`WO-171`).
/// Keeps full `thumb_h` while an image is displayed or loading (zero layout jitter), and uses
/// a restrained compact height for non-image or unpreviewable placeholder states.
fn media_card_stage_height(thumb_h: f32, has_loaded_image: bool, is_loading: bool) -> f32 {
    if has_loaded_image || is_loading {
        thumb_h
    } else {
        thumb_h.min(MEDIA_PLACEHOLDER_STAGE_MAX_H)
    }
}

/// Returns the optional lightweight corner badge for a media thumbnail card (`WO-171` / `WO-179`).
/// Suppresses redundant `PNG`/`JPG`/`WEBP`/`GIF`/`SVG` badges on regular image files while
/// keeping compact format tags for HTML, video, audio, or extensionless assets.
pub fn media_thumbnail_corner_badge(asset: &SessionAsset) -> Option<String> {
    let ext = asset
        .resolved_path
        .as_ref()
        .and_then(|p| p.extension())
        .and_then(|e| e.to_str())
        .or_else(|| {
            Path::new(&asset.display_path)
                .extension()
                .and_then(|e| e.to_str())
        })
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| s.to_ascii_uppercase());

    match asset.kind {
        AssetKind::Html => Some("HTML".to_string()),
        AssetKind::Video => Some(ext.unwrap_or_else(|| "VIDEO".to_string())),
        AssetKind::Audio => Some(ext.unwrap_or_else(|| "AUDIO".to_string())),
        AssetKind::Image => match ext {
            Some(_) => None,
            None => Some("IMG".to_string()),
        },
        _ => match ext {
            Some(_) => None,
            None => Some("FILE".to_string()),
        },
    }
}

/// Returns `true` when a media grid card should show the built-in lightbox preview action (`WO-179`).
fn grid_card_supports_lightbox(asset: &SessionAsset) -> bool {
    matches!(asset.kind, AssetKind::Image | AssetKind::Html) || asset.image_attachment.is_some()
}

/// Returns `true` when a media grid card has a loaded visual surface (decoded raster/SVG/HTML
/// snapshot image or parsed HTML skeleton mini-card) so the stage retains full 16:10 height (`WO-179`).
fn media_card_has_loaded_visual(
    asset: &SessionAsset,
    thumb_entry: Option<&CachedThumbEntry>,
) -> bool {
    grid_card_supports_lightbox(asset)
        && thumb_entry.is_some_and(|e| {
            e.image.is_some() || (asset.kind == AssetKind::Html && e.html_skeleton.is_some())
        })
}

/// Pure in-memory session progress fingerprint used to revalidate missing media files whenever
/// a tool completes, turn changes update, or a new reply finishes in the same thread (`WO-165`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct LibraryMediaProbeEpoch {
    thread_scope: String,
    workspace_root: Option<String>,
    changes_revision: u64,
    succeeded_tool_count: usize,
    completed_assistant_count: usize,
    transcript_len: usize,
}

fn build_library_media_probe_epoch(
    store: &workbench_core::model::WorkbenchStore,
    workspace_path: Option<&str>,
    changes_revision: u64,
    thread_scope: &str,
) -> LibraryMediaProbeEpoch {
    let (transcript_len, succeeded_tool_count, completed_assistant_count) = store
        .active_display_thread()
        .map(|thread| {
            let mut succeeded_tools = 0usize;
            let mut completed_assistants = 0usize;
            for item in &thread.transcript {
                match item {
                    TranscriptItem::ToolCall(rec) if rec.status.is_succeeded() => {
                        succeeded_tools += 1;
                    }
                    TranscriptItem::AssistantMessage {
                        is_streaming: false,
                        ..
                    } => {
                        completed_assistants += 1;
                    }
                    _ => {}
                }
            }
            (thread.transcript.len(), succeeded_tools, completed_assistants)
        })
        .unwrap_or((0, 0, 0));

    LibraryMediaProbeEpoch {
        thread_scope: thread_scope.to_string(),
        workspace_root: workspace_path.map(str::to_string),
        changes_revision,
        succeeded_tool_count,
        completed_assistant_count,
        transcript_len,
    }
}

enum ThumbLoadOutcome {
    Present(Option<LoadedPreviewImage>),
    Missing,
    Indeterminate,
}

enum HtmlThumbLoadOutcome {
    Present {
        loaded: Option<LoadedPreviewImage>,
        cache_hit: bool,
        skeleton: Option<HtmlSkeletonPreview>,
    },
    Missing,
    Indeterminate,
}

/// O(1) structural summary of one boundary/tail transcript item for caching `collect_session_assets`
/// without scanning full transcripts on every render frame (`WO-183`).
#[derive(Debug, Clone, PartialEq, Eq)]
struct LibraryItemSig {
    id: String,
    kind: u8,
    content_len: usize,
    aux_len: usize,
    flags: u8,
}

impl LibraryItemSig {
    fn from_item(item: &TranscriptItem) -> Self {
        let (kind, content_len, aux_len, flags) = Self::raw_fields(item);
        Self {
            id: item.id().to_string(),
            kind,
            content_len,
            aux_len,
            flags,
        }
    }

    fn raw_fields(item: &TranscriptItem) -> (u8, usize, usize, u8) {
        match item {
            TranscriptItem::UserMessage {
                content,
                images,
                annotations,
                ..
            } => (
                0,
                content.len(),
                images.len().saturating_mul(1024).saturating_add(annotations.len()),
                0,
            ),
            TranscriptItem::AssistantMessage {
                content,
                is_streaming,
                ..
            } => (1, content.len(), 0, u8::from(*is_streaming)),
            TranscriptItem::ToolCall(rec) => {
                let payload_len = match &rec.payload {
                    ToolPayload::Diff { files } => files.len(),
                    ToolPayload::ReadResult { path, preview, .. } => {
                        path.len().saturating_add(preview.len())
                    }
                    ToolPayload::Text { detail } => detail.len(),
                    ToolPayload::Command { output, .. } => output.len(),
                };
                let status_flag = match rec.status {
                    workbench_core::model::ToolStatus::Running => 1,
                    workbench_core::model::ToolStatus::Succeeded => 2,
                    workbench_core::model::ToolStatus::Failed => 3,
                };
                (2, rec.summary.len(), payload_len, status_flag)
            }
            TranscriptItem::Interaction { card, .. } => {
                (3, card.summary.len(), 0, u8::from(card.is_pending()))
            }
            TranscriptItem::SystemNotice { content, .. } => (4, content.len(), 0, 0),
        }
    }

    fn matches(&self, item: &TranscriptItem) -> bool {
        if self.id.as_str() != item.id() {
            return false;
        }
        let (kind, content_len, aux_len, flags) = Self::raw_fields(item);
        self.kind == kind
            && self.content_len == content_len
            && self.aux_len == aux_len
            && self.flags == flags
    }
}

fn hash_draft_text(text: &str) -> u64 {
    let mut h = std::collections::hash_map::DefaultHasher::new();
    text.len().hash(&mut h);
    text.hash(&mut h);
    h.finish()
}

fn hash_draft_images(images: &[ImageAttachment]) -> u64 {
    let mut h = std::collections::hash_map::DefaultHasher::new();
    images.len().hash(&mut h);
    for img in images {
        img.id.hash(&mut h);
        img.file_name.hash(&mut h);
    }
    h.finish()
}

fn thread_state_tag(state: &workbench_core::model::ThreadRunState) -> u8 {
    match state {
        workbench_core::model::ThreadRunState::Idle => 0,
        workbench_core::model::ThreadRunState::Running { .. } => 1,
        workbench_core::model::ThreadRunState::NeedsAttention => 2,
        workbench_core::model::ThreadRunState::Completed => 3,
    }
}

/// Strictly O(1) cache key for [`collect_session_assets`] + [`build_library_media_probe_epoch`]
/// (`WO-183`), covering `(thread_scope, workspace_path, changes_revision, transcript fingerprint,
/// archived pages, draft mentions/images, and manual refresh revision)`.
#[derive(Debug, Clone, PartialEq, Eq)]
struct LibraryAssetsFingerprint {
    thread_scope: String,
    workspace_root: Option<String>,
    transcript_revision: u64,
    changes_revision: u64,
    refresh_revision: u64,
    is_remote: bool,
    remote_meta: Option<(String, String, String, usize)>,
    thread_id: Option<String>,
    thread_title: Option<String>,
    updated_at_ms: i64,
    state_tag: u8,
    pending_interactions_len: usize,
    transcript_len: usize,
    total_transcript_items: usize,
    earliest_loaded_seq: Option<i64>,
    latest_loaded_seq: Option<i64>,
    archived_page_count: usize,
    archived_pages_len: usize,
    archived_first_page_len: usize,
    archived_first_item_id: Option<String>,
    archived_last_page_len: usize,
    archived_last_item_id: Option<String>,
    turn_changes_len: usize,
    turn_changes_last_sig: Option<(String, usize, usize, bool)>,
    active_item_seqs_len: usize,
    first_sig: Option<LibraryItemSig>,
    mid_sig: Option<LibraryItemSig>,
    tail_sigs: [Option<LibraryItemSig>; 4],
    draft_key: Option<String>,
    draft_text_len: usize,
    draft_text_hash: u64,
    draft_images_len: usize,
    draft_images_hash: u64,
}

impl LibraryAssetsFingerprint {
    fn from_store(
        store: &workbench_core::model::WorkbenchStore,
        workspace_path: Option<&str>,
        changes_revision: u64,
        refresh_revision: u64,
        thread_scope: &str,
    ) -> Self {
        let is_remote = store.is_remote_composer_target();
        let remote_meta = store.active_remote_thread.as_ref().map(|r| {
            (
                r.host_id.clone(),
                r.shared_workspace_id.clone(),
                r.summary.title.clone(),
                r.items_by_seq.len(),
            )
        });
        let draft_key = store.active_composer_draft_key();
        let draft_text = store.draft_for(draft_key.as_deref());
        let draft_images = store.draft_images_for(draft_key.as_deref());

        if let Some(thread) = store.active_display_thread() {
            let len = thread.transcript.len();
            let first_sig = thread.transcript.first().map(LibraryItemSig::from_item);
            let mid_sig = (len >= 3)
                .then(|| thread.transcript.get(len / 2))
                .flatten()
                .map(LibraryItemSig::from_item);
            let tail_start = len.saturating_sub(4);
            let mut tail_sigs: [Option<LibraryItemSig>; 4] = [None, None, None, None];
            for (slot, item) in thread.transcript[tail_start..].iter().enumerate() {
                tail_sigs[slot] = Some(LibraryItemSig::from_item(item));
            }
            let archived_first = thread.archived_history_pages.first();
            let archived_last = thread.archived_history_pages.last();
            Self {
                thread_scope: thread_scope.to_string(),
                workspace_root: workspace_path.map(str::to_string),
                transcript_revision: store.transcript_revision,
                changes_revision,
                refresh_revision,
                is_remote,
                remote_meta,
                thread_id: Some(thread.id.clone()),
                thread_title: Some(thread.title.clone()),
                updated_at_ms: thread.updated_at_ms,
                state_tag: thread_state_tag(&thread.state),
                pending_interactions_len: thread.pending_interactions.len(),
                transcript_len: len,
                total_transcript_items: thread.total_transcript_items,
                earliest_loaded_seq: thread.earliest_loaded_seq,
                latest_loaded_seq: thread.latest_loaded_seq,
                archived_page_count: thread.archived_history_page_count(),
                archived_pages_len: thread.archived_history_pages.len(),
                archived_first_page_len: archived_first.map_or(0, Vec::len),
                archived_first_item_id: archived_first
                    .and_then(|p| p.first())
                    .map(|it| it.id().to_string()),
                archived_last_page_len: archived_last.map_or(0, Vec::len),
                archived_last_item_id: archived_last
                    .and_then(|p| p.last())
                    .map(|it| it.id().to_string()),
                turn_changes_len: thread.turn_changes.len(),
                turn_changes_last_sig: thread.turn_changes.last().map(|f| {
                    (f.path.clone(), f.additions, f.deletions, f.confirmed)
                }),
                active_item_seqs_len: store.active_thread_item_seqs.len(),
                first_sig,
                mid_sig,
                tail_sigs,
                draft_key,
                draft_text_len: draft_text.len(),
                draft_text_hash: hash_draft_text(draft_text),
                draft_images_len: draft_images.len(),
                draft_images_hash: hash_draft_images(draft_images),
            }
        } else {
            Self {
                thread_scope: thread_scope.to_string(),
                workspace_root: workspace_path.map(str::to_string),
                transcript_revision: store.transcript_revision,
                changes_revision,
                refresh_revision,
                is_remote,
                remote_meta,
                thread_id: None,
                thread_title: None,
                updated_at_ms: 0,
                state_tag: 0,
                pending_interactions_len: 0,
                transcript_len: 0,
                total_transcript_items: 0,
                earliest_loaded_seq: None,
                latest_loaded_seq: None,
                archived_page_count: 0,
                archived_pages_len: 0,
                archived_first_page_len: 0,
                archived_first_item_id: None,
                archived_last_page_len: 0,
                archived_last_item_id: None,
                turn_changes_len: 0,
                turn_changes_last_sig: None,
                active_item_seqs_len: store.active_thread_item_seqs.len(),
                first_sig: None,
                mid_sig: None,
                tail_sigs: [None, None, None, None],
                draft_key,
                draft_text_len: draft_text.len(),
                draft_text_hash: hash_draft_text(draft_text),
                draft_images_len: draft_images.len(),
                draft_images_hash: hash_draft_images(draft_images),
            }
        }
    }

    fn matches(
        &self,
        store: &workbench_core::model::WorkbenchStore,
        workspace_path: Option<&str>,
        changes_revision: u64,
        refresh_revision: u64,
        thread_scope: &str,
    ) -> bool {
        if self.transcript_revision != store.transcript_revision
            || self.thread_scope != thread_scope
            || self.workspace_root.as_deref() != workspace_path
            || self.changes_revision != changes_revision
            || self.refresh_revision != refresh_revision
            || self.is_remote != store.is_remote_composer_target()
            || self.active_item_seqs_len != store.active_thread_item_seqs.len()
        {
            return false;
        }
        let remote_ok = match (&self.remote_meta, store.active_remote_thread.as_ref()) {
            (Some((h, ws, title, seq_len)), Some(r)) => {
                h == &r.host_id
                    && ws == &r.shared_workspace_id
                    && title == &r.summary.title
                    && *seq_len == r.items_by_seq.len()
            }
            (None, None) => true,
            _ => false,
        };
        if !remote_ok {
            return false;
        }
        let draft_key = store.active_composer_draft_key();
        if self.draft_key != draft_key {
            return false;
        }
        let draft_text = store.draft_for(draft_key.as_deref());
        let draft_images = store.draft_images_for(draft_key.as_deref());
        if self.draft_text_len != draft_text.len()
            || self.draft_images_len != draft_images.len()
            || self.draft_text_hash != hash_draft_text(draft_text)
            || self.draft_images_hash != hash_draft_images(draft_images)
        {
            return false;
        }
        let Some(thread) = store.active_display_thread() else {
            return self.thread_id.is_none();
        };
        let len = thread.transcript.len();
        if self.thread_id.as_deref() != Some(thread.id.as_str())
            || self.thread_title.as_deref() != Some(thread.title.as_str())
            || self.updated_at_ms != thread.updated_at_ms
            || self.state_tag != thread_state_tag(&thread.state)
            || self.pending_interactions_len != thread.pending_interactions.len()
            || self.transcript_len != len
            || self.total_transcript_items != thread.total_transcript_items
            || self.earliest_loaded_seq != thread.earliest_loaded_seq
            || self.latest_loaded_seq != thread.latest_loaded_seq
            || self.archived_page_count != thread.archived_history_page_count()
            || self.archived_pages_len != thread.archived_history_pages.len()
            || self.turn_changes_len != thread.turn_changes.len()
        {
            return false;
        }
        let archived_first = thread.archived_history_pages.first();
        let archived_last = thread.archived_history_pages.last();
        if self.archived_first_page_len != archived_first.map_or(0, Vec::len)
            || self.archived_first_item_id.as_deref()
                != archived_first.and_then(|p| p.first()).map(TranscriptItem::id)
            || self.archived_last_page_len != archived_last.map_or(0, Vec::len)
            || self.archived_last_item_id.as_deref()
                != archived_last.and_then(|p| p.last()).map(TranscriptItem::id)
        {
            return false;
        }
        let tc_ok = match (&self.turn_changes_last_sig, thread.turn_changes.last()) {
            (Some((p, a, d, c)), Some(f)) => {
                p == &f.path && *a == f.additions && *d == f.deletions && *c == f.confirmed
            }
            (None, None) => true,
            _ => false,
        };
        if !tc_ok {
            return false;
        }
        let matches_opt = |sig: &Option<LibraryItemSig>, item: Option<&TranscriptItem>| match (
            sig, item,
        ) {
            (Some(s), Some(it)) => s.matches(it),
            (None, None) => true,
            _ => false,
        };
        if !matches_opt(&self.first_sig, thread.transcript.first()) {
            return false;
        }
        let mid_item = (len >= 3).then(|| thread.transcript.get(len / 2)).flatten();
        if !matches_opt(&self.mid_sig, mid_item) {
            return false;
        }
        let tail_start = len.saturating_sub(4);
        let tail = &thread.transcript[tail_start..];
        for (slot, sig) in self.tail_sigs.iter().enumerate() {
            if !matches_opt(sig, tail.get(slot)) {
                return false;
            }
        }
        true
    }
}

pub(crate) struct CachedSessionAssets {
    fingerprint: LibraryAssetsFingerprint,
    assets: Arc<Vec<SessionAsset>>,
    probe_epoch: LibraryMediaProbeEpoch,
}

/// Interactive state for the right panel `Library` + `上下文` views, owned as a GPUI `Entity`
/// inside [`RightPanelFilesState`] so interactions and async snapshot loads work cleanly within
/// `right_panel/{mod.rs, files.rs}`.
#[derive(Default)]
pub struct LibraryPanelState {
    pub filter: LibraryFilter,
    pub query: String,
    pub selected_asset_key: Option<String>,
    pub visible_start: usize,
    pub scroll: gpui::ScrollHandle,
    pub html_detail_key: Option<String>,
    pub last_thread_key: Option<String>,
    pub(crate) last_probe_epoch: Option<LibraryMediaProbeEpoch>,
    pub(crate) session_assets_cache: Option<CachedSessionAssets>,
    pub(crate) session_assets_refresh_rev: u64,
    pub(crate) session_assets_rebuilds: u64,
    pub dismissed_context_keys: BTreeMap<String, BTreeSet<String>>,
    pub thumb_cache: BTreeMap<String, CachedThumbEntry>,
    pub in_flight_thumbs: BTreeSet<String>,
    pub missing_media_keys: BTreeSet<String>,
    pub checked_media_keys: BTreeSet<String>,
    pub in_flight_media_probes: BTreeSet<String>,
    pub probe_generation: u64,
    pub thumb_generation: u64,
    pub active_html_captures: usize,
    pub tasks: BTreeMap<String, Task<()>>,
}

impl LibraryPanelState {
    /// Returns cached `(Arc<Vec<SessionAsset>>, LibraryMediaProbeEpoch, cache_hit)` in strict O(1)
    /// when `(thread_scope, workspace_path, changes_revision, transcript fingerprint)` has not
    /// changed since the previous render (`WO-183`). Only runs [`collect_session_assets`] and
    /// [`build_library_media_probe_epoch`] on genuine cache miss.
    pub(crate) fn cached_or_collect_session_assets(
        &mut self,
        store: &workbench_core::model::WorkbenchStore,
        workspace_path: Option<&str>,
        changes_revision: u64,
        thread_scope: &str,
    ) -> (Arc<Vec<SessionAsset>>, LibraryMediaProbeEpoch, bool) {
        if let Some(cached) = self.session_assets_cache.as_ref()
            && cached.fingerprint.matches(
                store,
                workspace_path,
                changes_revision,
                self.session_assets_refresh_rev,
                thread_scope,
            )
        {
            return (Arc::clone(&cached.assets), cached.probe_epoch.clone(), true);
        }
        let fingerprint = LibraryAssetsFingerprint::from_store(
            store,
            workspace_path,
            changes_revision,
            self.session_assets_refresh_rev,
            thread_scope,
        );
        let assets = Arc::new(collect_session_assets(store, workspace_path));
        let probe_epoch = build_library_media_probe_epoch(
            store,
            workspace_path,
            changes_revision,
            thread_scope,
        );
        self.session_assets_cache = Some(CachedSessionAssets {
            fingerprint,
            assets: Arc::clone(&assets),
            probe_epoch: probe_epoch.clone(),
        });
        self.session_assets_rebuilds = self.session_assets_rebuilds.saturating_add(1);
        (assets, probe_epoch, false)
    }

    pub fn evict_gpu_images(&mut self, cx: &mut App) {
        for entry in self.thumb_cache.values_mut() {
            if entry.owns_gpu_asset
                && let Some(img) = entry.image.take()
            {
                img.remove_asset(cx);
            }
        }
        self.thumb_cache.clear();
        self.in_flight_thumbs.clear();
        self.missing_media_keys.clear();
        self.checked_media_keys.clear();
        self.in_flight_media_probes.clear();
        self.last_probe_epoch = None;
        self.session_assets_cache = None;
        self.probe_generation = self.probe_generation.wrapping_add(1);
        self.thumb_generation = self.thumb_generation.wrapping_add(1);
        self.active_html_captures = 0;
        self.tasks.clear();
        self.html_detail_key = None;
        self.selected_asset_key = None;
    }

    /// Resets per-session media probe state on thread/workspace/remote switches (`WO-165`).
    pub fn reset_media_probes(&mut self) {
        self.missing_media_keys.clear();
        self.checked_media_keys.clear();
        self.in_flight_media_probes.clear();
        self.last_probe_epoch = None;
        self.probe_generation = self.probe_generation.wrapping_add(1);
        self.tasks.retain(|k, _| !k.starts_with("probe:"));
    }

    /// Marks previously checked media keys stale for fresh background revalidation while keeping
    /// current `missing_media_keys` until the new probe confirms presence (avoiding flicker for
    /// still-missing files while recovering newly regenerated files, `WO-165`).
    pub fn revalidate_media_probes(&mut self) {
        self.checked_media_keys.clear();
        self.in_flight_media_probes.clear();
        self.probe_generation = self.probe_generation.wrapping_add(1);
        self.tasks.retain(|k, _| !k.starts_with("probe:"));
    }

    /// Manually re-probes local media assets and refreshes cached local image & HTML thumbnails (`WO-165` / `WO-179`).
    pub fn refresh_media_probes(&mut self, cx: &mut App) {
        self.revalidate_media_probes();
        self.session_assets_refresh_rev = self.session_assets_refresh_rev.wrapping_add(1);
        self.session_assets_cache = None;
        self.thumb_generation = self.thumb_generation.wrapping_add(1);
        let media_thumb_keys: Vec<String> = self
            .thumb_cache
            .iter()
            .filter_map(|(k, entry)| {
                (entry.owns_gpu_asset && AssetKind::from_path(k).is_media()).then(|| k.clone())
            })
            .collect();
        for key in media_thumb_keys {
            if let Some(mut entry) = self.thumb_cache.remove(&key)
                && let Some(img) = entry.image.take()
            {
                img.remove_asset(cx);
            }
            self.in_flight_thumbs.remove(&key);
            self.tasks.remove(&format!("img:{key}"));
            self.tasks.remove(&format!("html:{key}"));
        }
        let in_flight_media_keys: Vec<String> = self
            .in_flight_thumbs
            .iter()
            .filter(|k| {
                self.tasks.contains_key(&format!("img:{k}"))
                    || self.tasks.contains_key(&format!("html:{k}"))
            })
            .cloned()
            .collect();
        for key in in_flight_media_keys {
            self.in_flight_thumbs.remove(&key);
            self.tasks.remove(&format!("img:{key}"));
            self.tasks.remove(&format!("html:{key}"));
        }
        self.active_html_captures = 0;
    }

    /// Clears cached missing/checked state for a single key so clicking a fresh link re-probes it.
    pub fn clear_media_probe_for_key(&mut self, key: &str) {
        self.missing_media_keys.remove(key);
        self.checked_media_keys.remove(key);
        self.in_flight_media_probes.remove(key);
    }

    /// Pure state transition applying background media probe outcomes (`WO-165`).
    fn apply_media_probe_outcomes_raw(
        &mut self,
        expected_generation: u64,
        outcomes: &[(String, DiskMediaProbeOutcome)],
    ) -> (bool, Vec<Arc<Image>>) {
        if self.probe_generation != expected_generation {
            return (false, Vec::new());
        }
        let mut changed = false;
        let mut evicted_images = Vec::new();
        for (key, outcome) in outcomes {
            self.in_flight_media_probes.remove(key);
            self.checked_media_keys.insert(key.clone());
            match outcome {
                DiskMediaProbeOutcome::Missing => {
                    if self.missing_media_keys.insert(key.clone()) {
                        changed = true;
                    }
                    if let Some(prev) = self.thumb_cache.remove(key) {
                        if prev.owns_gpu_asset
                            && let Some(old_img) = prev.image
                        {
                            evicted_images.push(old_img);
                        }
                        changed = true;
                    }
                    if self.selected_asset_key.as_deref() == Some(key.as_str()) {
                        self.selected_asset_key = None;
                        changed = true;
                    }
                }
                DiskMediaProbeOutcome::Present => {
                    if self.missing_media_keys.remove(key) {
                        changed = true;
                    }
                    if self.thumb_cache.get(key).is_some_and(|e| e.failed)
                        && let Some(prev) = self.thumb_cache.remove(key)
                    {
                        if prev.owns_gpu_asset
                            && let Some(old_img) = prev.image
                        {
                            evicted_images.push(old_img);
                        }
                        changed = true;
                    }
                }
                DiskMediaProbeOutcome::Indeterminate => {}
            }
        }
        (changed, evicted_images)
    }

    /// Applies background media probe outcomes and releases any evicted GPU images (`WO-165`).
    pub fn apply_media_probe_outcomes(
        &mut self,
        expected_generation: u64,
        outcomes: &[(String, DiskMediaProbeOutcome)],
        cx: &mut App,
    ) -> bool {
        let (changed, evicted) = self.apply_media_probe_outcomes_raw(expected_generation, outcomes);
        for img in evicted {
            img.remove_asset(cx);
        }
        changed
    }

    /// Marks one local disk-backed media key as missing and releases any cached GPU thumbnail.
    pub fn mark_media_key_missing(&mut self, key: &str, cx: &mut App) -> bool {
        self.checked_media_keys.insert(key.to_string());
        self.in_flight_media_probes.remove(key);
        let mut changed = self.missing_media_keys.insert(key.to_string());
        if let Some(prev) = self.thumb_cache.remove(key) {
            if prev.owns_gpu_asset
                && let Some(old_img) = prev.image
            {
                old_img.remove_asset(cx);
            }
            changed = true;
        }
        if self.selected_asset_key.as_deref() == Some(key) {
            self.selected_asset_key = None;
            changed = true;
        }
        changed
    }

    /// Pure state transition handling preview `NotFound` errors (`WO-165`).
    /// Returns `(Some(hidden_key), evicted_gpu_images)` only for local disk-backed media paths.
    fn record_preview_not_found_raw(
        &mut self,
        raw_path: &str,
        workspace_root: Option<&str>,
        is_remote: bool,
    ) -> (Option<String>, Vec<Arc<Image>>) {
        if is_remote {
            return (None, Vec::new());
        }
        let Some(key) = normalize_media_asset_key(raw_path, workspace_root) else {
            return (None, Vec::new());
        };
        self.checked_media_keys.insert(key.clone());
        self.in_flight_media_probes.remove(&key);
        self.missing_media_keys.insert(key.clone());
        let mut evicted = Vec::new();
        if let Some(prev) = self.thumb_cache.remove(&key)
            && prev.owns_gpu_asset
            && let Some(old_img) = prev.image
        {
            evicted.push(old_img);
        }
        if self.selected_asset_key.as_deref() == Some(key.as_str()) {
            self.selected_asset_key = None;
        }
        (Some(key), evicted)
    }

    /// Fallback handler when opening/previewing a local media path triggers `FileBrowseError::NotFound`.
    pub(crate) fn record_preview_not_found(
        &mut self,
        raw_path: &str,
        workspace_root: Option<&str>,
        is_remote: bool,
        cx: &mut App,
    ) -> Option<String> {
        let (marked, evicted) = self.record_preview_not_found_raw(raw_path, workspace_root, is_remote);
        for img in evicted {
            img.remove_asset(cx);
        }
        marked
    }

    pub fn is_context_dismissed(&self, thread_scope: &str, item_key: &str) -> bool {
        self.dismissed_context_keys
            .get(thread_scope)
            .is_some_and(|set| set.contains(item_key))
    }

    pub fn dismiss_context_item(&mut self, thread_scope: String, item_key: String) {
        self.dismissed_context_keys
            .entry(thread_scope)
            .or_default()
            .insert(item_key);
    }

    fn schedule_media_existence_probes(
        &mut self,
        targets: Vec<(String, MediaDiskProbeTarget)>,
        expected_root: Option<String>,
        expected_thread: Option<String>,
        shell: WeakEntity<WorkbenchShell>,
        cx: &mut Context<Self>,
    ) {
        let batch: Vec<(String, MediaDiskProbeTarget)> = targets
            .into_iter()
            .filter(|(key, _)| {
                !self.checked_media_keys.contains(key) && !self.in_flight_media_probes.contains(key)
            })
            .collect();
        if batch.is_empty() {
            return;
        }
        for (key, _) in &batch {
            self.in_flight_media_probes.insert(key.clone());
        }
        let expected_gen = self.probe_generation;
        let task_seq = TMP_CAPTURE_SEQ.fetch_add(1, Ordering::Relaxed);
        let task_key = format!("probe:{expected_gen}:{task_seq}");
        let task_key_cb = task_key.clone();
        let task = cx.spawn(async move |weak, cx| {
            let outcomes = cx
                .background_executor()
                .spawn(async move { probe_media_disk_targets_blocking(batch) })
                .await;

            let _ = shell.update(cx, |shell_this, cx| {
                let scope_matches = !shell_this.store().is_remote_composer_target()
                    && shell_this.eligible_local_files_root() == expected_root
                    && shell_this
                        .store()
                        .active_display_thread()
                        .map(|t| t.id.as_str())
                        == expected_thread.as_deref();
                let mut needs_shell_notify = false;
                let mut missing_keys_to_clear: Vec<String> = Vec::new();
                let _ = weak.update(cx, |this, cx| {
                    this.tasks.remove(&task_key_cb);
                    if this.probe_generation != expected_gen {
                        return;
                    }
                    if !scope_matches {
                        for (key, _) in &outcomes {
                            this.in_flight_media_probes.remove(key);
                        }
                        return;
                    }
                    let changed = this.apply_media_probe_outcomes(expected_gen, &outcomes, cx);
                    if changed {
                        missing_keys_to_clear = outcomes
                            .iter()
                            .filter_map(|(k, out)| {
                                (*out == DiskMediaProbeOutcome::Missing).then(|| k.clone())
                            })
                            .collect();
                        needs_shell_notify = true;
                        cx.notify();
                    }
                });
                for key in missing_keys_to_clear {
                    shell_this.clear_revealed_file_if_key(&key);
                }
                if needs_shell_notify {
                    cx.notify();
                }
            });
        });
        self.tasks.insert(task_key, task);
    }

    fn schedule_image_thumb_load(
        &mut self,
        asset_key: String,
        target: MediaDiskProbeTarget,
        expected_root: Option<String>,
        expected_thread: Option<String>,
        shell: WeakEntity<WorkbenchShell>,
        cx: &mut Context<Self>,
    ) {
        if self.in_flight_thumbs.contains(&asset_key) || self.thumb_cache.contains_key(&asset_key) {
            return;
        }
        self.in_flight_thumbs.insert(asset_key.clone());
        let expected_probe_gen = self.probe_generation;
        let expected_thumb_gen = self.thumb_generation;
        let task_key = format!("img:{asset_key}");
        let key_cb = asset_key.clone();
        let task = cx.spawn(async move |weak, cx| {
            let outcome = cx
                .background_executor()
                .spawn(async move {
                    match target.probe_path_blocking() {
                        WorkspaceMediaProbe::Present(path) => {
                            ThumbLoadOutcome::Present(load_preview_image_blocking(&path))
                        }
                        WorkspaceMediaProbe::Missing => ThumbLoadOutcome::Missing,
                        WorkspaceMediaProbe::Indeterminate => ThumbLoadOutcome::Indeterminate,
                    }
                })
                .await;

            let _ = shell.update(cx, |shell_this, cx| {
                let scope_matches = !shell_this.store().is_remote_composer_target()
                    && shell_this.eligible_local_files_root() == expected_root
                    && shell_this
                        .store()
                        .active_display_thread()
                        .map(|t| t.id.as_str())
                        == expected_thread.as_deref();
                let mut clear_revealed_key: Option<String> = None;
                let _ = weak.update(cx, |this, cx| {
                    if this.thumb_generation != expected_thumb_gen {
                        return;
                    }
                    this.in_flight_thumbs.remove(&key_cb);
                    this.tasks.remove(&format!("img:{key_cb}"));
                    if !scope_matches {
                        return;
                    }
                    match outcome {
                        ThumbLoadOutcome::Missing => {
                            if this.probe_generation == expected_probe_gen {
                                this.mark_media_key_missing(&key_cb, cx);
                                clear_revealed_key = Some(key_cb.clone());
                            }
                        }
                        ThumbLoadOutcome::Present(loaded) => {
                            this.checked_media_keys.insert(key_cb.clone());
                            this.missing_media_keys.remove(&key_cb);
                            if let Some(prev) = this.thumb_cache.remove(&key_cb)
                                && prev.owns_gpu_asset
                                && let Some(old_img) = prev.image
                            {
                                old_img.remove_asset(cx);
                            }
                            let (image, natural_width, natural_height) = match loaded {
                                Some(loaded) => (
                                    Some(loaded.image),
                                    loaded.natural_width,
                                    loaded.natural_height,
                                ),
                                None => (None, None, None),
                            };
                            let failed = image.is_none();
                            this.thumb_cache.insert(
                                key_cb,
                                CachedThumbEntry {
                                    image,
                                    natural_width,
                                    natural_height,
                                    html_skeleton: None,
                                    cache_hit: false,
                                    failed,
                                    owns_gpu_asset: true,
                                },
                            );
                        }
                        ThumbLoadOutcome::Indeterminate => {
                            this.checked_media_keys.insert(key_cb.clone());
                            if let Some(prev) = this.thumb_cache.remove(&key_cb)
                                && prev.owns_gpu_asset
                                && let Some(old_img) = prev.image
                            {
                                old_img.remove_asset(cx);
                            }
                            this.thumb_cache.insert(
                                key_cb,
                                CachedThumbEntry {
                                    image: None,
                                    natural_width: None,
                                    natural_height: None,
                                    html_skeleton: None,
                                    cache_hit: false,
                                    failed: true,
                                    owns_gpu_asset: true,
                                },
                            );
                        }
                    }
                    cx.notify();
                });
                if let Some(key) = clear_revealed_key {
                    shell_this.clear_revealed_file_if_key(&key);
                }
                cx.notify();
            });
        });
        self.tasks.insert(task_key, task);
    }

    #[allow(clippy::too_many_arguments)]
    fn schedule_html_snapshot_load(
        &mut self,
        asset_key: String,
        target: MediaDiskProbeTarget,
        force_refresh: bool,
        expected_root: Option<String>,
        expected_thread: Option<String>,
        shell: WeakEntity<WorkbenchShell>,
        cx: &mut Context<Self>,
    ) {
        if self.in_flight_thumbs.contains(&asset_key) {
            return;
        }
        if !force_refresh && self.thumb_cache.contains_key(&asset_key) {
            return;
        }
        if self.active_html_captures >= MAX_CONCURRENT_HTML_CAPTURES {
            return;
        }
        self.in_flight_thumbs.insert(asset_key.clone());
        self.active_html_captures += 1;
        let expected_probe_gen = self.probe_generation;
        let expected_thumb_gen = self.thumb_generation;
        let task_key = format!("html:{asset_key}");
        let key_cb = asset_key.clone();
        let task = cx.spawn(async move |weak, cx| {
            let outcome = cx
                .background_executor()
                .spawn(async move {
                    match target.probe_path_blocking() {
                        WorkspaceMediaProbe::Present(path) => {
                            let (png_bytes, cache_hit, skeleton) =
                                load_or_capture_html_snapshot_blocking(&path, force_refresh);
                            let loaded = png_bytes
                                .and_then(|b| prepare_preview_image_bytes(ImageFormat::Png, b));
                            HtmlThumbLoadOutcome::Present {
                                loaded,
                                cache_hit,
                                skeleton,
                            }
                        }
                        WorkspaceMediaProbe::Missing => HtmlThumbLoadOutcome::Missing,
                        WorkspaceMediaProbe::Indeterminate => HtmlThumbLoadOutcome::Indeterminate,
                    }
                })
                .await;

            let _ = shell.update(cx, |shell_this, cx| {
                let scope_matches = !shell_this.store().is_remote_composer_target()
                    && shell_this.eligible_local_files_root() == expected_root
                    && shell_this
                        .store()
                        .active_display_thread()
                        .map(|t| t.id.as_str())
                        == expected_thread.as_deref();
                let mut clear_revealed_key: Option<String> = None;
                let _ = weak.update(cx, |this, cx| {
                    if this.thumb_generation != expected_thumb_gen {
                        return;
                    }
                    this.in_flight_thumbs.remove(&key_cb);
                    this.active_html_captures = this.active_html_captures.saturating_sub(1);
                    this.tasks.remove(&format!("html:{key_cb}"));
                    if !scope_matches {
                        cx.notify();
                        return;
                    }
                    match outcome {
                        HtmlThumbLoadOutcome::Missing => {
                            if this.probe_generation == expected_probe_gen {
                                this.mark_media_key_missing(&key_cb, cx);
                                clear_revealed_key = Some(key_cb.clone());
                            }
                        }
                        HtmlThumbLoadOutcome::Present {
                            loaded,
                            cache_hit,
                            skeleton,
                        } => {
                            this.checked_media_keys.insert(key_cb.clone());
                            this.missing_media_keys.remove(&key_cb);
                            if let Some(prev) = this.thumb_cache.remove(&key_cb)
                                && prev.owns_gpu_asset
                                && let Some(old_img) = prev.image
                            {
                                old_img.remove_asset(cx);
                            }
                            let (image, natural_width, natural_height) = match loaded {
                                Some(loaded) => (
                                    Some(loaded.image),
                                    loaded.natural_width,
                                    loaded.natural_height,
                                ),
                                None => (None, None, None),
                            };
                            let failed = image.is_none();
                            this.thumb_cache.insert(
                                key_cb,
                                CachedThumbEntry {
                                    image,
                                    natural_width,
                                    natural_height,
                                    html_skeleton: skeleton,
                                    cache_hit,
                                    failed,
                                    owns_gpu_asset: true,
                                },
                            );
                        }
                        HtmlThumbLoadOutcome::Indeterminate => {
                            this.checked_media_keys.insert(key_cb.clone());
                            if let Some(prev) = this.thumb_cache.remove(&key_cb)
                                && prev.owns_gpu_asset
                                && let Some(old_img) = prev.image
                            {
                                old_img.remove_asset(cx);
                            }
                            this.thumb_cache.insert(
                                key_cb,
                                CachedThumbEntry {
                                    image: None,
                                    natural_width: None,
                                    natural_height: None,
                                    html_skeleton: None,
                                    cache_hit: false,
                                    failed: true,
                                    owns_gpu_asset: true,
                                },
                            );
                        }
                    }
                    cx.notify();
                });
                if let Some(key) = clear_revealed_key {
                    shell_this.clear_revealed_file_if_key(&key);
                }
                cx.notify();
            });
        });
        self.tasks.insert(task_key, task);
    }
}

fn oriented_dimensions(
    width: u32,
    height: u32,
    orientation: image::metadata::Orientation,
) -> (u32, u32) {
    match orientation {
        image::metadata::Orientation::Rotate90
        | image::metadata::Orientation::Rotate270
        | image::metadata::Orientation::Rotate90FlipH
        | image::metadata::Orientation::Rotate270FlipH => (height, width),
        _ => (width, height),
    }
}

fn gpui_format_from_raster(fmt: image::ImageFormat) -> Option<ImageFormat> {
    match fmt {
        image::ImageFormat::Png => Some(ImageFormat::Png),
        image::ImageFormat::Jpeg => Some(ImageFormat::Jpeg),
        image::ImageFormat::WebP => Some(ImageFormat::Webp),
        image::ImageFormat::Gif => Some(ImageFormat::Gif),
        image::ImageFormat::Bmp => Some(ImageFormat::Bmp),
        _ => None,
    }
}

fn encode_downscaled_thumb_png(img: &image::DynamicImage, max_edge: u32) -> Option<Vec<u8>> {
    if max_edge == 0 || img.width() == 0 || img.height() == 0 {
        return None;
    }
    let resized = if img.width() > max_edge || img.height() > max_edge {
        img.resize(max_edge, max_edge, image::imageops::FilterType::Lanczos3)
    } else {
        img.clone()
    };
    let mut buf = Vec::new();
    if resized
        .write_to(&mut std::io::Cursor::new(&mut buf), image::ImageFormat::Png)
        .is_ok()
    {
        return Some(buf);
    }
    buf.clear();
    image::DynamicImage::ImageRgba8(resized.to_rgba8())
        .write_to(&mut std::io::Cursor::new(&mut buf), image::ImageFormat::Png)
        .ok()?;
    Some(buf)
}

fn prepare_preview_image_bytes(fmt: ImageFormat, bytes: Vec<u8>) -> Option<LoadedPreviewImage> {
    use image::{AnimationDecoder as _, ImageDecoder as _};

    if bytes.is_empty() {
        return None;
    }
    // Non-raster / vector / unsupported-by-image-crate formats pass through untouched.
    if matches!(fmt, ImageFormat::Svg | ImageFormat::Ico) {
        return Some(LoadedPreviewImage {
            image: Arc::new(Image::from_bytes(fmt, bytes)),
            natural_width: None,
            natural_height: None,
        });
    }

    // GIF: preserve multi-frame animated GIFs untouched; downscale oversized static 1-frame GIFs.
    if fmt == ImageFormat::Gif {
        let (raw_w, raw_h, is_animated, single_frame_rgba) = {
            let decoder =
                image::codecs::gif::GifDecoder::new(std::io::Cursor::new(bytes.as_slice())).ok()?;
            let (w, h) = decoder.dimensions();
            if w == 0
                || h == 0
                || u64::from(w).saturating_mul(u64::from(h)) > MAX_PREVIEW_DECODE_PIXELS
            {
                return None;
            }
            let mut frames = decoder.into_frames();
            let first = frames.next();
            let animated = frames.next().is_some();
            let rgba =
                if !animated && (w > LIBRARY_THUMB_MAX_EDGE || h > LIBRARY_THUMB_MAX_EDGE) {
                    first.and_then(Result::ok).map(image::Frame::into_buffer)
                } else {
                    None
                };
            (w, h, animated, rgba)
        };
        if !is_animated
            && let Some(rgba) = single_frame_rgba
            && let Some(encoded) = encode_downscaled_thumb_png(
                &image::DynamicImage::ImageRgba8(rgba),
                LIBRARY_THUMB_MAX_EDGE,
            )
        {
            return Some(LoadedPreviewImage {
                image: Arc::new(Image::from_bytes(ImageFormat::Png, encoded)),
                natural_width: Some(raw_w),
                natural_height: Some(raw_h),
            });
        }
        return Some(LoadedPreviewImage {
            image: Arc::new(Image::from_bytes(ImageFormat::Gif, bytes)),
            natural_width: Some(raw_w),
            natural_height: Some(raw_h),
        });
    }

    // Animated WebP: preserve animation frames untouched while recording natural dimensions.
    if fmt == ImageFormat::Webp {
        let animated_dims = if let Ok(mut decoder) =
            image::codecs::webp::WebPDecoder::new(std::io::Cursor::new(bytes.as_slice()))
            && decoder.has_animation()
        {
            let (raw_w, raw_h) = decoder.dimensions();
            let orientation = decoder
                .orientation()
                .unwrap_or(image::metadata::Orientation::NoTransforms);
            let (nat_w, nat_h) = oriented_dimensions(raw_w, raw_h, orientation);
            Some((nat_w, nat_h))
        } else {
            None
        };
        if let Some((nat_w, nat_h)) = animated_dims {
            return Some(LoadedPreviewImage {
                image: Arc::new(Image::from_bytes(ImageFormat::Webp, bytes)),
                natural_width: (nat_w > 0).then_some(nat_w),
                natural_height: (nat_h > 0).then_some(nat_h),
            });
        }
    }

    // Static raster images (PNG / JPEG / static WebP / BMP): inspect header first.
    let expected_raster_fmt = match fmt {
        ImageFormat::Png => image::ImageFormat::Png,
        ImageFormat::Jpeg => image::ImageFormat::Jpeg,
        ImageFormat::Webp => image::ImageFormat::WebP,
        ImageFormat::Bmp => image::ImageFormat::Bmp,
        _ => {
            return Some(LoadedPreviewImage {
                image: Arc::new(Image::from_bytes(fmt, bytes)),
                natural_width: None,
                natural_height: None,
            });
        }
    };

    let (actual_raster_fmt, effective_gpui_fmt, nat_w, nat_h, orientation) = {
        let direct = image::ImageReader::with_format(
            std::io::Cursor::new(bytes.as_slice()),
            expected_raster_fmt,
        )
        .into_decoder();
        match direct {
            Ok(mut decoder) => {
                let (raw_w, raw_h) = decoder.dimensions();
                let orientation = decoder
                    .orientation()
                    .unwrap_or(image::metadata::Orientation::NoTransforms);
                let (w, h) = oriented_dimensions(raw_w, raw_h, orientation);
                (expected_raster_fmt, fmt, w, h, orientation)
            }
            Err(_) => {
                let guessed_reader =
                    image::ImageReader::new(std::io::Cursor::new(bytes.as_slice()))
                        .with_guessed_format()
                        .ok()?;
                let guessed_fmt = guessed_reader.format()?;
                let gpui_fmt = gpui_format_from_raster(guessed_fmt)?;
                let mut decoder = guessed_reader.into_decoder().ok()?;
                let (raw_w, raw_h) = decoder.dimensions();
                let orientation = decoder
                    .orientation()
                    .unwrap_or(image::metadata::Orientation::NoTransforms);
                let (w, h) = oriented_dimensions(raw_w, raw_h, orientation);
                (guessed_fmt, gpui_fmt, w, h, orientation)
            }
        }
    };

    if nat_w == 0 || nat_h == 0 {
        return None;
    }

    // Small / already-bounded raster image: never upscale; forward original bytes directly.
    if nat_w <= LIBRARY_THUMB_MAX_EDGE && nat_h <= LIBRARY_THUMB_MAX_EDGE {
        return Some(LoadedPreviewImage {
            image: Arc::new(Image::from_bytes(effective_gpui_fmt, bytes)),
            natural_width: Some(nat_w),
            natural_height: Some(nat_h),
        });
    }

    if u64::from(nat_w).saturating_mul(u64::from(nat_h)) > MAX_PREVIEW_DECODE_PIXELS {
        return None;
    }

    // Oversized raster image: decode, apply EXIF orientation, high-quality Lanczos3 downscale
    // to long edge <= 480px, and re-encode as crisp PNG thumbnail.
    let decoder = image::ImageReader::with_format(
        std::io::Cursor::new(bytes.as_slice()),
        actual_raster_fmt,
    )
    .into_decoder()
    .ok()?;
    let mut dyn_img = image::DynamicImage::from_decoder(decoder).ok()?;
    dyn_img.apply_orientation(orientation);
    let encoded = encode_downscaled_thumb_png(&dyn_img, LIBRARY_THUMB_MAX_EDGE)?;
    Some(LoadedPreviewImage {
        image: Arc::new(Image::from_bytes(ImageFormat::Png, encoded)),
        natural_width: Some(nat_w),
        natural_height: Some(nat_h),
    })
}

fn load_preview_image_blocking(path: &Path) -> Option<LoadedPreviewImage> {
    if is_unc_or_network_path(path) {
        return None;
    }
    let fmt = AssetKind::image_format_for_path(path)?;
    let max_bytes = if fmt == ImageFormat::Svg {
        MAX_SVG_PREVIEW_BYTES
    } else {
        MAX_IMAGE_ATTACHMENT_BYTES
    };
    let len = std::fs::metadata(path).ok()?.len();
    if len == 0 || len > max_bytes as u64 {
        return None;
    }
    let bytes = std::fs::read(path).ok()?;
    prepare_preview_image_bytes(fmt, bytes)
}

fn load_original_image_blocking(path: &Path) -> Option<Arc<Image>> {
    if is_unc_or_network_path(path) {
        return None;
    }
    let fmt = AssetKind::image_format_for_path(path)?;
    let max_bytes = if fmt == ImageFormat::Svg {
        MAX_SVG_PREVIEW_BYTES
    } else {
        MAX_IMAGE_ATTACHMENT_BYTES
    };
    let len = std::fs::metadata(path).ok()?.len();
    if len == 0 || len > max_bytes as u64 {
        return None;
    }
    let bytes = std::fs::read(path).ok()?;
    Some(Arc::new(Image::from_bytes(fmt, bytes)))
}

// Only actual image attachments may use the application's private attachment store.
// Local images & HTML snapshots accept workspace-relative or safe local non-UNC absolute paths.
enum LightboxSource {
    LocalImage(MediaDiskProbeTarget),
    HtmlSnapshot(MediaDiskProbeTarget),
    Attachment(PathBuf),
}

enum LightboxLoadOutcome {
    LoadedImage(Option<Arc<Image>>),
    LoadedHtml {
        image: Option<Arc<Image>>,
        skeleton: Option<HtmlSkeletonPreview>,
    },
    MissingOnDisk,
}

struct LightboxMissingObserver {
    asset_key: String,
    expected_root: Option<String>,
    expected_thread: Option<String>,
    shell: WeakEntity<WorkbenchShell>,
}

/// Full-window darkroom lightbox for `Library` media & HTML assets (`PNG/JPG/WebP/GIF/SVG/HTML`).
#[derive(Default)]
pub struct LibraryLightbox {
    open: bool,
    source_attachment_id: Option<String>,
    title: String,
    display_path: String,
    resolved_path: Option<PathBuf>,
    image: Option<Arc<Image>>,
    html_skeleton: Option<HtmlSkeletonPreview>,
    owns_image_asset: bool,
    loading: bool,
    zoom: usize,
    pan: Point<Pixels>,
    drag: Option<Point<Pixels>>,
    focus: Option<FocusHandle>,
    restore_focus: Option<gpui::WeakFocusHandle>,
    load_task: Option<Task<()>>,
}

impl LibraryLightbox {
    pub fn is_open(&self) -> bool {
        self.open
    }

    pub fn open_draft_attachment(
        &mut self,
        attachment_id: String,
        title: String,
        display_path: String,
        resolved_path: Option<PathBuf>,
        fallback_image: Option<Arc<Image>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.open_path(
            title,
            display_path,
            resolved_path.map(LightboxSource::Attachment),
            fallback_image,
            None,
            None,
            window,
            cx,
        );
        self.source_attachment_id = Some(attachment_id);
        cx.notify();
    }

    pub fn close_if_attachment_id(&mut self, attachment_id: &str, cx: &mut Context<Self>) {
        if self.open && self.source_attachment_id.as_deref() == Some(attachment_id) {
            self.close(cx);
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn open_path(
        &mut self,
        title: String,
        display_path: String,
        source: Option<LightboxSource>,
        fallback_image: Option<Arc<Image>>,
        fallback_skeleton: Option<HtmlSkeletonPreview>,
        missing_observer: Option<LightboxMissingObserver>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.owns_image_asset
            && let Some(old) = self.image.take()
        {
            old.remove_asset(cx);
        }
        self.image = None;
        self.html_skeleton = fallback_skeleton;
        self.owns_image_asset = false;
        self.open = true;
        self.source_attachment_id = None;
        self.title = title;
        self.display_path = display_path;
        self.resolved_path = source.as_ref().map(|source| match source {
            LightboxSource::LocalImage(target) | LightboxSource::HtmlSnapshot(target) => {
                target.display_disk_path()
            }
            LightboxSource::Attachment(path) => path.clone(),
        });
        self.zoom = 0;
        self.pan = Default::default();
        self.drag = None;
        if self.restore_focus.is_none() {
            self.restore_focus = window.focused(cx).map(|h| h.downgrade());
        }
        let focus = self.focus.get_or_insert_with(|| cx.focus_handle()).clone();
        window.focus(&focus, cx);

        if let Some(source) = source {
            self.loading = true;
            self.image = fallback_image;
            self.owns_image_asset = false;
            self.load_task = Some(cx.spawn(async move |weak, cx| {
                let outcome = cx
                    .background_executor()
                    .spawn(async move {
                        match source {
                            LightboxSource::LocalImage(target) => {
                                match target.probe_path_blocking() {
                                    WorkspaceMediaProbe::Present(path) => {
                                        LightboxLoadOutcome::LoadedImage(
                                            load_original_image_blocking(&path),
                                        )
                                    }
                                    WorkspaceMediaProbe::Missing => {
                                        LightboxLoadOutcome::MissingOnDisk
                                    }
                                    WorkspaceMediaProbe::Indeterminate => {
                                        LightboxLoadOutcome::LoadedImage(None)
                                    }
                                }
                            }
                            LightboxSource::HtmlSnapshot(target) => {
                                match target.probe_path_blocking() {
                                    WorkspaceMediaProbe::Present(path) => {
                                        let (png_bytes, _cache_hit, skeleton) =
                                            load_or_capture_html_snapshot_blocking(&path, false);
                                        let image = png_bytes.map(|b| {
                                            Arc::new(Image::from_bytes(ImageFormat::Png, b))
                                        });
                                        LightboxLoadOutcome::LoadedHtml { image, skeleton }
                                    }
                                    WorkspaceMediaProbe::Missing => {
                                        LightboxLoadOutcome::MissingOnDisk
                                    }
                                    WorkspaceMediaProbe::Indeterminate => {
                                        LightboxLoadOutcome::LoadedHtml {
                                            image: None,
                                            skeleton: None,
                                        }
                                    }
                                }
                            }
                            LightboxSource::Attachment(path) => LightboxLoadOutcome::LoadedImage(
                                load_original_image_blocking(&path),
                            ),
                        }
                    })
                    .await;
                let mut mark_missing = false;
                let _ = weak.update(cx, |view, cx| {
                    view.loading = false;
                    view.load_task = None;
                    match outcome {
                        LightboxLoadOutcome::LoadedImage(Some(img)) => {
                            let prev_owned = view.owns_image_asset;
                            if let Some(old) = view.image.replace(img)
                                && prev_owned
                            {
                                old.remove_asset(cx);
                            }
                            view.owns_image_asset = true;
                        }
                        LightboxLoadOutcome::LoadedImage(None) => {}
                        LightboxLoadOutcome::LoadedHtml { image, skeleton } => {
                            if let Some(sk) = skeleton {
                                view.html_skeleton = Some(sk);
                            }
                            if let Some(img) = image {
                                let prev_owned = view.owns_image_asset;
                                if let Some(old) = view.image.replace(img)
                                    && prev_owned
                                {
                                    old.remove_asset(cx);
                                }
                                view.owns_image_asset = true;
                            }
                        }
                        LightboxLoadOutcome::MissingOnDisk => {
                            if let Some(old) = view.image.take()
                                && view.owns_image_asset
                            {
                                old.remove_asset(cx);
                            }
                            view.html_skeleton = None;
                            view.owns_image_asset = false;
                            mark_missing = true;
                        }
                    }
                    cx.notify();
                });
                if mark_missing
                    && let Some(observer) = missing_observer
                {
                    let _ = observer.shell.update(cx, |shell, cx| {
                        if shell.store().is_remote_composer_target()
                            || shell.eligible_local_files_root() != observer.expected_root
                            || shell
                                .store()
                                .active_display_thread()
                                .map(|t| t.id.as_str())
                                != observer.expected_thread.as_deref()
                        {
                            return;
                        }
                        shell.mark_library_media_key_missing(&observer.asset_key, cx);
                    });
                }
            }));
        } else {
            self.loading = false;
            self.image = fallback_image;
            self.owns_image_asset = false;
            self.load_task = None;
        }
        cx.notify();
    }

    pub fn close(&mut self, cx: &mut Context<Self>) {
        self.open = false;
        self.source_attachment_id = None;
        self.restore_focus = None;
        self.loading = false;
        self.load_task = None;
        self.drag = None;
        self.html_skeleton = None;
        if let Some(img) = self.image.take()
            && self.owns_image_asset
        {
            img.remove_asset(cx);
        }
        self.owns_image_asset = false;
        cx.notify();
    }

    /// Closes the lightbox and restores focus to the control that was focused before opening
    /// (`005` / F1+D5). Returns `true` if a live `WeakFocusHandle` was restored.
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
        if self.zoom != zoom || self.pan != Default::default() {
            self.zoom = zoom;
            self.pan = Default::default();
            cx.notify();
        }
    }
}

impl Render for LibraryLightbox {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if !self.open {
            return div().absolute().into_any_element();
        }
        let Some(focus) = self.focus.as_ref() else {
            return div().absolute().into_any_element();
        };
        let theme = cx.global::<GpuiTheme>().clone();
        let viewport = window.viewport_size();
        let vw = f32::from(viewport.width).max(320.);
        let vh = f32::from(viewport.height).max(240.);
        let factor = [1.0_f32, 1.35, 1.8, 2.4][self.zoom.min(3)];
        let box_w = ((vw - 96.).max(200.)) * factor;
        let box_h = ((vh - 140.).max(160.)) * factor;
        let open_path = self.resolved_path.clone();
        let reveal_path = self.resolved_path.clone();

        let overlay = div()
            .id("library-darkroom-lightbox")
            .track_focus(focus)
            .occlude()
            .relative()
            .w(viewport.width)
            .h(viewport.height)
            .overflow_hidden()
            .bg(gpui::rgba(0x07080be8))
            .on_key_down(cx.listener(|view, ev: &gpui::KeyDownEvent, window, cx| {
                cx.stop_propagation();
                match ev.keystroke.key.as_str() {
                    "escape" => {
                        let _ = view.close_and_restore_focus(window, cx);
                    }
                    "0" => view.set_zoom(0, cx),
                    "+" | "=" => view.set_zoom((view.zoom + 1).min(3), cx),
                    "-" => view.set_zoom(view.zoom.saturating_sub(1), cx),
                    _ => {}
                }
            }))
            .on_scroll(cx.listener(|view, ev: &gpui::ScrollEvent, _, cx| {
                cx.stop_propagation();
                let dy = ev.delta.pixel_delta(px(20.)).y;
                if dy > px(0.) {
                    view.set_zoom((view.zoom + 1).min(3), cx);
                } else if dy < px(0.) {
                    view.set_zoom(view.zoom.saturating_sub(1), cx);
                }
            }))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|view, e: &gpui::MouseDownEvent, _, cx| {
                    view.drag = Some(e.position - view.pan);
                    cx.stop_propagation();
                }),
            )
            .on_mouse_up(
                MouseButton::Left,
                cx.listener(|view, _, _, _| view.drag = None),
            )
            .on_mouse_move(cx.listener(move |view, e: &gpui::MouseMoveEvent, _, cx| {
                if e.pressed_button != Some(MouseButton::Left) {
                    view.drag = None;
                    return;
                }
                if let Some(from) = view.drag {
                    let mut pan = e.position - from;
                    let dx = px(((box_w - vw) / 2. + 48.).max(0.));
                    let dy = px(((box_h - vh) / 2. + 64.).max(0.));
                    pan.x = pan.x.clamp(-dx, dx);
                    pan.y = pan.y.clamp(-dy, dy);
                    if pan != view.pan {
                        view.pan = pan;
                        cx.notify();
                    }
                }
            }))
            .when_some(self.image.clone(), |el, image| {
                el.child(
                    img(image)
                        .absolute()
                        .left(px((vw - box_w) / 2.) + self.pan.x)
                        .top(px((vh - box_h) / 2. + 24.) + self.pan.y)
                        .w(px(box_w))
                        .h(px(box_h))
                        .object_fit(ObjectFit::Contain),
                )
            })
            .when(self.image.is_none(), |el| {
                if let Some(sk) = self.html_skeleton.clone() {
                    let card_w = (vw - 96.).clamp(280., 560.);
                    let card_h = (vh - 180.).clamp(180., 420.);
                    el.child(
                        div()
                            .id("library-lightbox-html-skeleton")
                            .absolute()
                            .left(px((vw - card_w) / 2.))
                            .top(px((vh - card_h) / 2. + 24.))
                            .w(px(card_w))
                            .max_h(px(card_h))
                            .rounded(px(12.))
                            .bg(theme.raised)
                            .border_1()
                            .border_color(theme.line_strong)
                            .shadow(theme.sh_floating.clone())
                            .p(px(18.))
                            .overflow_hidden()
                            .flex()
                            .flex_col()
                            .gap(px(10.))
                            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap(px(8.))
                                    .child(
                                        svg()
                                            .path(IconName::Globe.path())
                                            .size(px(16.))
                                            .flex_shrink_0()
                                            .text_color(theme.brand),
                                    )
                                    .child(
                                        div()
                                            .flex_1()
                                            .min_w(px(0.))
                                            .truncate()
                                            .text_size(theme.fonts.ui_sm())
                                            .font_weight(gpui::FontWeight::SEMIBOLD)
                                            .text_color(theme.text)
                                            .child(sk.title),
                                    ),
                            )
                            .children(sk.headings.into_iter().take(3).map(|h| {
                                div()
                                    .text_size(theme.fonts.caption())
                                    .font_weight(gpui::FontWeight::MEDIUM)
                                    .text_color(theme.text)
                                    .truncate()
                                    .child(h)
                            }))
                            .children(sk.lines.into_iter().take(6).map(|line| {
                                div()
                                    .text_size(theme.fonts.meta())
                                    .text_color(theme.text_muted)
                                    .truncate()
                                    .child(line)
                            }))
                            .child(
                                div()
                                    .pt(px(6.))
                                    .border_t_1()
                                    .border_color(theme.line)
                                    .text_size(theme.fonts.micro_label())
                                    .text_color(theme.text_faint)
                                    .child(if self.loading {
                                        "正在后台生成静态快照… 可点击右上角「直接打开」在浏览器查看完整页面"
                                    } else {
                                        "当前环境无可用无头浏览器快照，已展示 HTML 结构预览 · 点击右上角「直接打开」在浏览器查看"
                                    }),
                            ),
                    )
                } else {
                    el.child(
                        div()
                            .absolute()
                            .top(px(vh / 2.))
                            .w_full()
                            .flex()
                            .justify_center()
                            .text_size(theme.fonts.ui_sm())
                            .text_color(gpui::rgb(0xededef))
                            .child(if self.loading {
                                "正在异步解码原图…"
                            } else {
                                "图片文件缺失或暂不支持解码"
                            }),
                    )
                }
            })
            // Floating darkroom toolbar
            .child(
                div()
                    .absolute()
                    .top(px(16.))
                    .left(px(20.))
                    .right(px(20.))
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(px(10.))
                    .child(
                        div()
                            .max_w(px(360.))
                            .px(px(12.))
                            .py(px(7.))
                            .rounded(px(10.))
                            .bg(theme.raised)
                            .border_1()
                            .border_color(theme.line_strong)
                            .shadow(theme.sh_floating.clone())
                            .flex()
                            .flex_col()
                            .gap(px(2.))
                            .child(
                                div()
                                    .text_size(theme.fonts.caption())
                                    .font_weight(gpui::FontWeight::SEMIBOLD)
                                    .text_color(theme.text)
                                    .truncate()
                                    .child(self.title.clone()),
                            )
                            .child(
                                div()
                                    .font(theme.fonts.mono_font.clone())
                                    .text_size(theme.fonts.micro_label())
                                    .text_color(theme.text_faint)
                                    .truncate()
                                    .child(self.display_path.clone()),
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
                            .rounded(px(10.))
                            .p(px(4.))
                            .shadow(theme.sh_floating.clone())
                            .text_size(theme.fonts.meta())
                            .text_color(theme.text)
                            .children(["适配", "135%", "180%", "240%"].into_iter().enumerate().map(
                                |(i, label)| {
                                    div()
                                        .id(("lib-lightbox-zoom", i))
                                        .cursor_pointer()
                                        .rounded(px(6.))
                                        .px(px(8.))
                                        .py(px(5.))
                                        .when(i == self.zoom, |el| el.bg(theme.active))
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
                            .when_some(open_path, |bar, path| {
                                bar.child(
                                    div()
                                        .id("lib-lightbox-open-os")
                                        .cursor_pointer()
                                        .rounded(px(6.))
                                        .px(px(8.))
                                        .py(px(5.))
                                        .hover(|s| s.bg(theme.hover))
                                        .on_mouse_down(MouseButton::Left, |_, _, cx| {
                                            cx.stop_propagation()
                                        })
                                        .on_click(move |_, _, cx| {
                                            cx.stop_propagation();
                                            let path = path.clone();
                                            cx.background_executor()
                                                .spawn(async move {
                                                    let _ = open_file_in_os(&path);
                                                })
                                                .detach();
                                        })
                                        .child("直接打开"),
                                )
                            })
                            .when_some(reveal_path, |bar, path| {
                                bar.child(
                                    div()
                                        .id("lib-lightbox-reveal-os")
                                        .cursor_pointer()
                                        .rounded(px(6.))
                                        .px(px(8.))
                                        .py(px(5.))
                                        .hover(|s| s.bg(theme.hover))
                                        .on_mouse_down(MouseButton::Left, |_, _, cx| {
                                            cx.stop_propagation()
                                        })
                                        .on_click(move |_, _, cx| {
                                            cx.stop_propagation();
                                            let path = path.clone();
                                            cx.background_executor()
                                                .spawn(async move {
                                                    let _ = reveal_file_in_os(&path);
                                                })
                                                .detach();
                                        })
                                        .child("所在位置"),
                                )
                            })
                            .child(
                                div()
                                    .id("lib-lightbox-close")
                                    .cursor_pointer()
                                    .rounded(px(6.))
                                    .px(px(8.))
                                    .py(px(5.))
                                    .hover(|s| s.bg(theme.hover))
                                    .on_mouse_down(MouseButton::Left, |_, _, cx| {
                                        cx.stop_propagation()
                                    })
                                    .on_click(cx.listener(|view, _, window, cx| {
                                        cx.stop_propagation();
                                        let _ = view.close_and_restore_focus(window, cx);
                                    }))
                                    .child("关闭 · Esc"),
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
// V3-17 CachedFilePreview & RightPanelFilesState (100% API-compatible)
// ============================================================================

/// Cached read-only preview document and its GPUI `TextViewState` entity (`V3-17`).
pub struct CachedFilePreview {
    pub doc: FilePreviewDocument,
    pub text_view: Option<Entity<TextViewState>>,
    pub single_tilde_normalized: Option<crate::thread::rich_markdown::NormalizedSingleTildeMarkdown>,
    pub applied_highlight_sig: Vec<(usize, usize, u8)>,
}

impl CachedFilePreview {
    pub fn from_document(doc: FilePreviewDocument, cx: &mut App) -> Self {
        let single_tilde_normalized = if doc.is_markdown() {
            doc.text_view_markdown()
                .and_then(crate::thread::rich_markdown::normalize_single_tilde_strikethrough)
        } else {
            None
        };
        let text_view = doc.text_view_markdown().map(|md| {
            let owned = single_tilde_normalized
                .as_ref()
                .map(|norm| norm.display.clone())
                .unwrap_or_else(|| md.to_string());
            cx.new(|cx| {
                TextViewState::markdown(&owned, cx)
                    .selectable(true)
                    .hit_testable(true)
            })
        });
        Self {
            doc,
            text_view,
            single_tilde_normalized,
            applied_highlight_sig: Vec::new(),
        }
    }

    fn raw_to_display_range(&self, raw_range: Range<usize>) -> Range<usize> {
        match self.single_tilde_normalized.as_ref() {
            Some(norm) => norm.raw_to_display_range(raw_range),
            None => raw_range,
        }
    }

    fn display_to_raw_range(&self, display_range: Range<usize>) -> Range<usize> {
        let raw_len = self.doc.text_view_markdown().map_or(0, str::len);
        match self.single_tilde_normalized.as_ref() {
            Some(norm) => norm.display_to_raw_range(display_range, raw_len),
            None => display_range,
        }
    }

    pub fn annotation_target_id(&self) -> String {
        self.doc.annotation_target_id()
    }

    /// Synchronizes persistent V3-11 `RangeHighlight` overlays onto the previewed file/Artifact
    /// `TextViewState` for matching draft and submitted annotations.
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn sync_range_highlights(
        &mut self,
        thread: Option<&ThreadSummary>,
        draft_annotations: &[DraftAnnotation],
        focused_annotation_id: Option<&str>,
        theme: &GpuiTheme,
        cx: &mut App,
    ) {
        let target_id = self.annotation_target_id();
        let mut submitted_spans = Vec::new();
        if let Some(thread) = thread {
            for item in &thread.transcript {
                if let TranscriptItem::UserMessage { annotations, .. } = item {
                    for ann in annotations {
                        for (tid, range) in ann.all_spans() {
                            if tid == target_id.as_str() && range.start < range.end {
                                submitted_spans.push(SubmittedAnnotationSpan {
                                    annotation_id: ann.id.clone(),
                                    range,
                                });
                            }
                        }
                    }
                }
            }
        }
        self.sync_range_highlights_with_submitted(
            &submitted_spans,
            draft_annotations,
            focused_annotation_id,
            theme,
            cx,
        );
    }

    /// O(1)-indexed variant of [`Self::sync_range_highlights`] accepting pre-indexed submitted
    /// spans targeting `self.annotation_target_id()` so render never scans full transcripts (`WO-183`).
    pub fn sync_range_highlights_with_submitted(
        &mut self,
        submitted_spans: &[SubmittedAnnotationSpan],
        draft_annotations: &[DraftAnnotation],
        focused_annotation_id: Option<&str>,
        theme: &GpuiTheme,
        cx: &mut App,
    ) {
        let Some(tv_entity) = self.text_view.as_ref() else {
            return;
        };
        let target_id = self.annotation_target_id();
        let mut desired: Vec<(Range<usize>, u8, Hsla)> = Vec::new();

        for span in submitted_spans {
            if span.range.start < span.range.end {
                let is_focused = focused_annotation_id == Some(span.annotation_id.as_str());
                let (kind, color) = if is_focused {
                    (2, theme.annotation_focused_highlight())
                } else {
                    (0, theme.annotation_submitted_highlight())
                };
                desired.push((span.range.clone(), kind, color));
            }
        }

        for ann in draft_annotations {
            let is_focused = focused_annotation_id == Some(ann.id.as_str());
            let (kind, color) = if is_focused {
                (2, theme.annotation_focused_highlight())
            } else {
                (1, theme.annotation_draft_highlight())
            };
            for (tid, range) in ann.all_spans() {
                if tid == target_id.as_str() && range.start < range.end {
                    desired.push((range, kind, color));
                }
            }
        }

        let next_sig: Vec<(usize, usize, u8)> = desired
            .iter()
            .map(|(r, k, _)| (r.start, r.end, *k))
            .collect();
        if next_sig == self.applied_highlight_sig {
            return;
        }
        if next_sig.is_empty() {
            self.applied_highlight_sig.clear();
            tv_entity.update(cx, |tv, cx| tv.clear_range_highlights(cx));
            return;
        }

        let single_tilde_normalized = self.single_tilde_normalized.as_ref();
        let applied = tv_entity.update(cx, |tv, cx| {
            let rendered = tv.rendered_text();
            let mut highlights = Vec::with_capacity(desired.len());
            for (raw_range, _kind, color) in &desired {
                let display_range = match single_tilde_normalized {
                    Some(norm) => norm.raw_to_display_range(raw_range.clone()),
                    None => raw_range.clone(),
                };
                if let Some(rendered_range) = rendered.range_for_source(display_range) {
                    highlights.push(RangeHighlight::new(rendered_range, *color));
                }
            }
            if highlights.is_empty() {
                tv.clear_range_highlights(cx);
                false
            } else {
                tv.set_range_highlights(highlights, cx).is_ok()
            }
        });

        if applied {
            self.applied_highlight_sig = next_sig;
        } else {
            self.applied_highlight_sig.clear();
        }
    }

    /// Inspects active window-level `TextSelection` inside this preview `TextViewState`, enabling
    /// the exact same V3-11 floating "添加批注" workflow on Markdown Artifacts & workspace files.
    pub fn inspect_annotatable_selection(
        &self,
        window: &mut Window,
        cx: &mut App,
    ) -> Option<AnnotatableSelection> {
        let tv_entity = self.text_view.as_ref()?;
        if !TextSelection::has_selection(window, cx) {
            return None;
        }
        let tv = tv_entity.read(cx);
        if tv.is_selecting() {
            return None;
        }
        let display_range = tv.selected_source_range()?;
        if display_range.start >= display_range.end {
            return None;
        }
        let source_range = self.display_to_raw_range(display_range.clone());
        if source_range.start >= source_range.end {
            return None;
        }
        let selected_piece = tv.selected_text();
        let quote = selected_piece.trim().to_string();
        if quote.is_empty() {
            return None;
        }
        let caret_bounds = tv
            .bounds_for_source_offset(display_range.end, CaretAffinity::Upstream)
            .or_else(|| tv.bounds_for_source_offset(display_range.start, CaretAffinity::Downstream))
            .or_else(|| {
                let b = tv.bounds();
                (!b.is_empty()).then_some(b)
            })?;
        let anchor_point = point(caret_bounds.origin.x, caret_bounds.origin.y);
        Some(AnnotatableSelection {
            target_item_id: self.annotation_target_id(),
            source_range,
            extra_ranges: Vec::new(),
            quote,
            anchor_point,
        })
    }

    /// Calls `TextViewState::reveal_range` on this preview document.
    pub fn reveal_source_range(&self, source_range: Range<usize>, cx: &mut App) -> bool {
        let Some(tv_entity) = self.text_view.as_ref() else {
            return false;
        };
        let display_range = self.raw_to_display_range(source_range);
        tv_entity.update(cx, |tv, cx| {
            let rendered = tv.rendered_text();
            if let Some(rendered_range) = rendered.range_for_source(display_range) {
                tv.reveal_range(rendered_range, cx).is_ok()
            } else if !rendered.is_empty() {
                tv.reveal_range(0..0, cx).is_ok()
            } else {
                false
            }
        })
    }
}

/// Message shown in the right-panel Library tab when remote `read_files` grant is denied (`WO-119C-2`).
pub const REMOTE_FILES_PERMISSION_DENIED_MESSAGE: &str = "当前远端授权未开放文件浏览";

/// Returns `true` when an RPC error message indicates `403 permission_denied` / missing capability.
pub fn is_permission_denied_message(message: &str) -> bool {
    let lower = message.to_ascii_lowercase();
    lower.contains("403")
        || lower.contains("permission_denied")
        || lower.contains("allow_read_files")
        || lower.contains("allow_read_diff")
}

/// Sanitized metadata for an actively previewed remote read-only file (`WO-119C-2`).
#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(not(test), allow(dead_code))]
pub struct RemoteFilePreviewMeta {
    pub host_id: String,
    pub shared_workspace_id: String,
    pub relative_path: String,
    pub content: String,
    pub total_bytes: u64,
    pub truncated: bool,
    pub is_binary: bool,
}

/// Strictly `(host_id, shared_workspace_id)`-isolated state for remote read-only file browsing
/// and preview (`WO-119C-2`).
///
/// Switching host, switching workspace, returning to local mode, or revoking peer access clears
/// every cached directory listing and preview immediately so remote data never bleeds across hosts.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RemoteFileBrowserState {
    pub scope: Option<(String, String)>,
    pub current_dir: String,
    pub loaded_dirs: BTreeMap<String, Vec<workbench_core::peer::RemoteDirEntry>>,
    pub loading_dir: Option<String>,
    pub dir_error: Option<String>,
    pub permission_denied: bool,
    pub selected_file_path: Option<String>,
    pub preview_loading_path: Option<String>,
    pub preview_error: Option<String>,
    pub preview_file: Option<RemoteFilePreviewMeta>,
}

impl RemoteFileBrowserState {
    /// Clears all directory listings, preview state, and errors immediately.
    pub fn clear(&mut self) {
        self.scope = None;
        self.current_dir.clear();
        self.loaded_dirs.clear();
        self.loading_dir = None;
        self.dir_error = None;
        self.permission_denied = false;
        self.clear_preview();
    }

    /// Clears only the active remote file preview while keeping cached directory listings.
    pub fn clear_preview(&mut self) {
        self.selected_file_path = None;
        self.preview_loading_path = None;
        self.preview_error = None;
        self.preview_file = None;
    }

    /// Synchronizes the active `(host_id, shared_workspace_id)` scope.
    /// Returns `true` and immediately evicts all cached entries & preview whenever the scope changes.
    pub fn sync_scope(&mut self, next_scope: Option<(String, String)>) -> bool {
        let normalized = next_scope.and_then(|(h, sw)| {
            let h = h.trim().to_string();
            let sw = sw.trim().to_string();
            (!h.is_empty() && !sw.is_empty()).then_some((h, sw))
        });
        if self.scope == normalized {
            return false;
        }
        self.clear();
        self.scope = normalized;
        true
    }

    /// Evicts all remote file browser state if currently bound to `host_id` (e.g. on revoke/unpair).
    pub fn clear_if_host(&mut self, host_id: &str) -> bool {
        if self.scope.as_ref().is_some_and(|(h, _)| h == host_id) {
            self.clear();
            true
        } else {
            false
        }
    }

    pub fn matches_scope(&self, host_id: &str, shared_workspace_id: &str) -> bool {
        self.scope
            .as_ref()
            .is_some_and(|(h, sw)| h == host_id && sw == shared_workspace_id)
    }

    pub fn apply_dir_loaded(
        &mut self,
        host_id: &str,
        shared_workspace_id: &str,
        relative_path: String,
        entries: Vec<workbench_core::peer::RemoteDirEntry>,
    ) -> bool {
        self.apply_dir_loaded_with_source(
            host_id,
            shared_workspace_id,
            relative_path,
            entries,
            workbench_core::command::RemoteWorkspaceDirSource::RightPanel,
        )
    }

    pub fn apply_dir_loaded_with_source(
        &mut self,
        host_id: &str,
        shared_workspace_id: &str,
        relative_path: String,
        entries: Vec<workbench_core::peer::RemoteDirEntry>,
        source: workbench_core::command::RemoteWorkspaceDirSource,
    ) -> bool {
        if !self.matches_scope(host_id, shared_workspace_id) {
            return false;
        }
        // R2-P2-02 (`WO-211B`): Only `RightPanel` responses may clear the right panel's
        // `loading_dir`, `dir_error`, or navigate `current_dir`; `MentionAutocomplete` responses
        // populate the shared `loaded_dirs` cache without ending an in-flight panel load.
        if source == workbench_core::command::RemoteWorkspaceDirSource::RightPanel {
            let was_panel_loading = self.loading_dir.as_deref() == Some(relative_path.as_str());
            if was_panel_loading {
                self.loading_dir = None;
            }
            if self.current_dir == relative_path || was_panel_loading {
                self.dir_error = None;
            }
            self.permission_denied = false;
            if was_panel_loading || (relative_path.is_empty() && self.loaded_dirs.is_empty()) {
                self.current_dir = relative_path.clone();
            }
        }
        self.loaded_dirs.insert(relative_path, entries);
        true
    }

    /// Collects all cached non-directory relative paths across `loaded_dirs` for the active
    /// `(host_id, shared_workspace_id)` scope so `@file` completion reuses the remote `list_dir`
    /// RPC cache without ever reading local disk (`WO-211B`).
    pub fn collect_cached_file_paths(
        &self,
        host_id: &str,
        shared_workspace_id: &str,
    ) -> Vec<String> {
        if !self.matches_scope(host_id, shared_workspace_id) {
            return Vec::new();
        }
        let mut seen = BTreeSet::new();
        for entries in self.loaded_dirs.values() {
            for entry in entries {
                if !entry.is_dir && !entry.relative_path.trim().is_empty() {
                    seen.insert(entry.relative_path.clone());
                }
            }
        }
        seen.into_iter().collect()
    }

    /// Returns `true` when `dir_rel` (`""` for root, or `"src/app"`) is a known directory in the
    /// remote `list_dir` cache for `(host_id, shared_workspace_id)` (`WO-211B`).
    pub fn is_known_dir(&self, host_id: &str, shared_workspace_id: &str, dir_rel: &str) -> bool {
        if !self.matches_scope(host_id, shared_workspace_id) {
            return false;
        }
        if dir_rel.is_empty() {
            return true;
        }
        self.loaded_dirs
            .values()
            .any(|entries| entries.iter().any(|e| e.is_dir && e.relative_path == dir_rel))
    }

    #[allow(clippy::too_many_arguments)]
    pub fn apply_file_loaded(
        &mut self,
        host_id: &str,
        shared_workspace_id: &str,
        relative_path: String,
        content: String,
        total_bytes: u64,
        truncated: bool,
        is_binary: bool,
    ) -> bool {
        if !self.matches_scope(host_id, shared_workspace_id) {
            return false;
        }
        self.preview_loading_path = None;
        self.preview_error = None;
        self.selected_file_path = Some(relative_path.clone());
        self.preview_file = Some(RemoteFilePreviewMeta {
            host_id: host_id.to_string(),
            shared_workspace_id: shared_workspace_id.to_string(),
            relative_path,
            content,
            total_bytes,
            truncated,
            is_binary,
        });
        true
    }

    pub fn apply_dir_error(
        &mut self,
        host_id: &str,
        shared_workspace_id: &str,
        relative_path: &str,
        message: &str,
    ) -> bool {
        if !self.matches_scope(host_id, shared_workspace_id) {
            return false;
        }
        let matches_loading = self.loading_dir.as_deref() == Some(relative_path);
        let matches_current = self.current_dir == relative_path;
        if matches_loading {
            self.loading_dir = None;
        }
        if is_permission_denied_message(message) {
            self.loading_dir = None;
            self.permission_denied = true;
            self.dir_error = Some(REMOTE_FILES_PERMISSION_DENIED_MESSAGE.to_string());
            self.loaded_dirs.clear();
            self.clear_preview();
            true
        } else if matches_loading || matches_current {
            self.dir_error = Some(message.to_string());
            true
        } else {
            false
        }
    }

    pub fn apply_file_error(
        &mut self,
        host_id: &str,
        shared_workspace_id: &str,
        message: &str,
    ) -> bool {
        if !self.matches_scope(host_id, shared_workspace_id) {
            return false;
        }
        self.preview_loading_path = None;
        self.preview_file = None;
        if is_permission_denied_message(message) {
            self.permission_denied = true;
            self.preview_error = Some(REMOTE_FILES_PERMISSION_DENIED_MESSAGE.to_string());
        } else {
            self.preview_error = Some(message.to_string());
        }
        true
    }

    pub fn parent_dir(&self) -> Option<String> {
        if self.current_dir.is_empty() {
            return None;
        }
        match self.current_dir.rsplit_once('/') {
            Some((parent, _)) => Some(parent.to_string()),
            None => Some(String::new()),
        }
    }

    pub fn current_entries(&self) -> &[workbench_core::peer::RemoteDirEntry] {
        self.loaded_dirs
            .get(&self.current_dir)
            .map(Vec::as_slice)
            .unwrap_or(&[])
    }
}

/// A reveal loads one ancestor at a time. Ordinary expansions have their own tasks
/// and do not belong to this generation.
#[derive(Default)]
pub(crate) struct TreeRevealRequests {
    reveal_generation: u64,
    loading_dir: Option<String>,
    scroll: Option<RevealScroll>,
}

#[derive(Default)]
struct RevealScroll {
    pending_dirs: BTreeSet<String>,
    last_row: Option<usize>,
}

impl TreeRevealRequests {
    pub(crate) fn generation(&self) -> u64 {
        self.reveal_generation
    }

    pub(crate) fn track_refresh_dirs(&mut self, dirs: &[String]) {
        if let Some(scroll) = &mut self.scroll {
            scroll.pending_dirs.extend(dirs.iter().cloned());
        }
    }

    pub(crate) fn cancel_scroll(&mut self) {
        self.scroll = None;
    }

    // Retire each parallel refresh once. Before the target arrives its own callback
    // will account for all rows already inserted by earlier directories.
    pub(crate) fn finish_refresh_dir(&mut self, generation: u64, dir: &str) -> bool {
        self.reveal_generation == generation
            && self
                .scroll
                .as_mut()
                .is_some_and(|scroll| scroll.pending_dirs.remove(dir) && scroll.last_row.is_some())
    }

    fn scroll_index(&mut self, row: Option<usize>) -> Option<usize> {
        let scroll = self.scroll.as_mut()?;
        let next = row.filter(|_| row != scroll.last_row);
        scroll.last_row = row;
        if scroll.pending_dirs.is_empty() || row.is_none() {
            self.scroll = None;
        }
        next
    }

    pub(crate) fn start(&mut self, dir: &str) -> u64 {
        if dir.is_empty() {
            self.scroll = Some(RevealScroll::default());
        }
        self.loading_dir = Some(dir.to_owned());
        self.reveal_generation
    }

    fn invalidate(&mut self) -> Option<String> {
        self.reveal_generation = self.reveal_generation.wrapping_add(1);
        self.cancel_scroll();
        self.loading_dir.take()
    }

    pub(crate) fn finish(
        &mut self,
        generation: u64,
        dir: &str,
        expected_thread: Option<&str>,
        active_thread: Option<&str>,
    ) -> bool {
        if self.reveal_generation != generation
            || self.loading_dir.as_deref() != Some(dir)
            || expected_thread != active_thread
        {
            return false;
        }
        self.loading_dir = None;
        true
    }
}

/// Controller state for the right panel owned by [`WorkbenchShell`].
pub struct RightPanelFilesState {
    pub(crate) panel: super::PanelState,
    pub library: Entity<LibraryPanelState>,
    pub lightbox: Entity<LibraryLightbox>,
    pub tree_state: Entity<TreeState>,
    pub tree_scroll: gpui::ScrollHandle,
    pub show_ignored: bool,
    pub(crate) revealed_file: Option<FileReveal>,
    pub(crate) reveal_requests: TreeRevealRequests,
    pub workspace_root: Option<String>,
    pub loaded_dirs: BTreeMap<String, WorkspaceDirListing>,
    pub expanded_dirs: BTreeSet<String>,
    pub loading_dirs: BTreeSet<String>,
    pub root_error: Option<String>,
    pub dir_tasks: BTreeMap<String, Task<()>>,
    pub selected_path: Option<String>,
    pub preview_loading_path: Option<String>,
    pub preview_error: Option<String>,
    pub preview_task: Option<Task<()>>,
    pub preview: Option<CachedFilePreview>,
    pub tree_collapsed_for_preview: bool,
    pub pending_reveal_range: Option<(String, Range<usize>)>,
    pub remote_files: RemoteFileBrowserState,
    pub remote_preview: Option<CachedFilePreview>,
}

impl RightPanelFilesState {
    pub fn new(cx: &mut App) -> Self {
        let tree_state = cx.new(|cx| TreeState::new(cx));
        let library = cx.new(|_| LibraryPanelState::default());
        let lightbox = cx.new(|_| LibraryLightbox::default());
        Self {
            tree_state,
            tree_scroll: gpui::ScrollHandle::default(),
            show_ignored: false,
            revealed_file: None,
            reveal_requests: TreeRevealRequests::default(),
            library,
            lightbox,
            panel: Default::default(),
            workspace_root: None,
            loaded_dirs: BTreeMap::new(),
            expanded_dirs: BTreeSet::new(),
            loading_dirs: BTreeSet::new(),
            root_error: None,
            dir_tasks: BTreeMap::new(),
            selected_path: None,
            preview_loading_path: None,
            preview_error: None,
            preview_task: None,
            preview: None,
            tree_collapsed_for_preview: false,
            pending_reveal_range: None,
            remote_files: RemoteFileBrowserState::default(),
            remote_preview: None,
        }
    }

    /// Synchronizes remote file browser scope; immediately drops cached remote entries and
    /// `TextViewState` preview when switching host, workspace, or returning to local (`WO-119C-2`).
    pub fn sync_remote_scope(&mut self, next_scope: Option<(String, String)>) -> bool {
        if self.remote_files.sync_scope(next_scope) {
            self.remote_preview = None;
            true
        } else {
            false
        }
    }

    /// Drops the active remote file preview and its cached `Entity<TextViewState>`.
    pub fn clear_remote_preview(&mut self) {
        self.remote_files.clear_preview();
        self.remote_preview = None;
    }

    /// Immediately clears remote file browser & preview caches if currently bound to `host_id`.
    pub fn clear_remote_for_host(&mut self, host_id: &str) -> bool {
        if self.remote_files.clear_if_host(host_id) {
            self.remote_preview = None;
            true
        } else {
            false
        }
    }

    /// Applies a remote `read_file` response strictly when `(host_id, shared_workspace_id)`
    /// matches the currently active remote scope.
    #[allow(clippy::too_many_arguments)]
    pub fn apply_remote_file_preview(
        &mut self,
        host_id: &str,
        shared_workspace_id: &str,
        relative_path: String,
        content: String,
        total_bytes: u64,
        truncated: bool,
        is_binary: bool,
        cx: &mut App,
    ) -> bool {
        if !self.remote_files.apply_file_loaded(
            host_id,
            shared_workspace_id,
            relative_path.clone(),
            content.clone(),
            total_bytes,
            truncated,
            is_binary,
        ) {
            return false;
        }
        let doc = FilePreviewDocument::from_remote_preview(
            relative_path,
            content,
            total_bytes,
            truncated,
            is_binary,
        );
        self.remote_preview = Some(CachedFilePreview::from_document(doc, cx));
        true
    }

    #[cfg_attr(not(test), allow(dead_code))]
    pub fn has_preview_text_view(&self) -> bool {
        self.preview
            .as_ref()
            .is_some_and(|cached| cached.text_view.is_some())
    }

    #[cfg_attr(not(test), allow(dead_code))]
    pub fn has_loaded_tree_data(&self) -> bool {
        !self.loaded_dirs.is_empty() || !self.loading_dirs.is_empty()
    }

    /// Drops the active file preview & its `Entity<TextViewState>` cache cleanly.
    pub fn clear_preview(&mut self) {
        self.preview = None;
        self.preview_task = None;
        self.preview_loading_path = None;
        self.preview_error = None;
        self.selected_path = None;
        self.tree_collapsed_for_preview = false;
        self.pending_reveal_range = None;
    }

    pub(crate) fn invalidate_tree_reveal(&mut self) {
        if let Some(dir) = self.reveal_requests.invalidate() {
            self.dir_tasks.remove(&dir);
            self.loading_dirs.remove(&dir);
        }
    }

    /// Releases preview `Entity<TextViewState>` cache when switching active thread (`V3-17`).
    pub fn evict_preview_on_thread_switch(&mut self) {
        self.invalidate_tree_reveal();
        self.revealed_file = None;
        self.clear_preview();
        self.clear_remote_preview();
    }

    /// Resets directory tree, preview, and thumbnail GPU caches when switching local workspace
    /// or activating a remote host thread (`next_root = None`).
    pub fn reset_for_workspace_or_remote(&mut self, next_root: Option<String>, cx: &mut App) {
        let normalized = next_root
            .map(|p| p.trim().to_string())
            .filter(|p| !p.is_empty());
        if self.workspace_root == normalized && normalized.is_some() {
            return;
        }
        self.workspace_root = normalized;
        self.invalidate_tree_reveal();
        self.revealed_file = None;
        self.show_ignored = false;
        self.loaded_dirs.clear();
        self.expanded_dirs.clear();
        self.loading_dirs.clear();
        self.root_error = None;
        self.dir_tasks.clear();
        self.clear_preview();
        self.library.update(cx, |lib, cx| {
            lib.evict_gpu_images(cx);
        });
        self.lightbox.update(cx, |lb, cx| {
            lb.close(cx);
        });
        self.tree_state.update(cx, |state, cx| {
            state.set_items(Vec::new(), cx);
        });
    }

    /// Checks whether a local workspace root is eligible for loading. Returns `None` for remote
    /// sessions or empty workspace roots (strictly preventing any cross-host browse).
    pub fn eligible_local_root(is_remote: bool, workspace_path: Option<&str>) -> Option<String> {
        if is_remote {
            return None;
        }
        workspace_path
            .map(str::trim)
            .filter(|p| !p.is_empty())
            .map(str::to_string)
    }

    pub(crate) fn scroll_to_selected_file(&mut self) {
        if self.reveal_requests.scroll.is_none() {
            return;
        }
        let mut rows = Vec::new();
        collect_visible_local_tree_rows(self, "", 0, &mut rows);
        let index = rows
            .iter()
            .position(|row| Some(&row.1) == self.selected_path.as_ref());
        if let Some(ix) = self.reveal_requests.scroll_index(index) {
            self.tree_scroll.scroll_to_item(ix);
        }
    }

    /// Rebuilds the `gpui_component::tree::TreeState` item hierarchy from already-loaded single-level
    /// directory snapshots without touching the filesystem.
    pub fn sync_tree_items(&mut self, cx: &mut App) {
        let items = self.build_children_items("");
        let selected_id = self.selected_path.clone().map(SharedString::from);
        self.tree_state.update(cx, |state, cx| {
            state.set_items(items, cx);
            if let Some(ref target_id) = selected_id
                && let Some(ix) = state.index_of(target_id)
            {
                state.set_selected_index(Some(ix), cx);
            }
        });
    }

    fn build_children_items(&self, dir_rel: &str) -> Vec<TreeItem> {
        let Some(listing) = self.loaded_dirs.get(dir_rel) else {
            return Vec::new();
        };
        listing
            .entries
            .iter()
            .map(|entry| match entry.kind {
                FileTreeNodeKind::Directory => {
                    let is_expanded = self.expanded_dirs.contains(&entry.relative_path);
                    let children = if let Some(sub) = self.loaded_dirs.get(&entry.relative_path) {
                        if sub.entries.is_empty() {
                            vec![
                                TreeItem::new(
                                    format!("{EMPTY_PLACEHOLDER_PREFIX}{}", entry.relative_path),
                                    "（空目录）",
                                )
                                .disabled(true),
                            ]
                        } else {
                            self.build_children_items(&entry.relative_path)
                        }
                    } else {
                        let placeholder_label = if self.loading_dirs.contains(&entry.relative_path)
                        {
                            "加载中…"
                        } else {
                            "展开加载…"
                        };
                        vec![
                            TreeItem::new(
                                format!("{LAZY_PLACEHOLDER_PREFIX}{}", entry.relative_path),
                                placeholder_label,
                            )
                            .disabled(true),
                        ]
                    };
                    TreeItem::new(entry.relative_path.clone(), entry.name.clone())
                        .children(children)
                        .expanded(is_expanded)
                }
                FileTreeNodeKind::File => {
                    TreeItem::new(entry.relative_path.clone(), entry.name.clone())
                }
            })
            .collect()
    }

    pub fn is_placeholder_id(id: &str) -> bool {
        id.starts_with(LAZY_PLACEHOLDER_PREFIX) || id.starts_with(EMPTY_PLACEHOLDER_PREFIX)
    }

    #[allow(dead_code)]
    pub fn root_skipped_ignored_dirs(&self) -> usize {
        self.loaded_dirs
            .get("")
            .map_or(0, |listing| listing.skipped_ignored_dirs)
    }

    #[allow(dead_code)]
    pub fn root_truncated(&self) -> bool {
        self.loaded_dirs
            .get("")
            .is_some_and(|listing| listing.truncated)
    }
}

// ============================================================================
// Library Tab UI Renderer (2-Col 16:10 Grid + Compact List + Inline Previews)
// ============================================================================

pub struct LibraryTabRenderProps<'a> {
    pub store: &'a workbench_core::model::WorkbenchStore,
    pub is_remote: bool,
    pub remote_host_label: Option<&'a str>,
    pub workspace_path: Option<&'a str>,
    pub panel_width: f32,
    pub files: &'a RightPanelFilesState,
    pub library_search_input: &'a Entity<gpui_component::input::InputState>,
    pub shell: WeakEntity<WorkbenchShell>,
}

/// Backward-compatible wrapper signature kept intact for any direct callers.
#[allow(dead_code)]
pub struct FilesTabRenderProps<'a> {
    pub is_remote: bool,
    pub remote_host_label: Option<&'a str>,
    pub workspace_name: Option<&'a str>,
    pub workspace_path: Option<&'a str>,
    pub files: &'a RightPanelFilesState,
    pub shell: WeakEntity<WorkbenchShell>,
}

/// Renders the `工作区目录` sub-tab inside the unified `文件` tab (`WO-138`):
/// lazy single-level workspace directory tree (local or authorized remote) with click-to-preview
/// and `@` mention insertion into the main composer.
pub fn render_workspace_tree_tab(
    theme: &GpuiTheme,
    props: FilesTabRenderProps<'_>,
    cx: &mut Context<WorkbenchShell>,
) -> impl IntoElement {
    if props.is_remote {
        let has_remote_preview = props.files.remote_preview.is_some()
            || props.files.remote_files.preview_loading_path.is_some()
            || props.files.remote_files.preview_error.is_some();
        if has_remote_preview {
            return div()
                .id("right-panel-remote-tree-preview-wrap")
                .size_full()
                .p(px(12.))
                .flex()
                .flex_col()
                .child(render_remote_file_preview_pane(
                    theme,
                    props.files,
                    props.remote_host_label,
                    cx,
                ))
                .into_any_element();
        }
        return render_remote_workspace_tree_body(theme, props.files, props.remote_host_label, cx)
            .into_any_element();
    }

    let has_preview_area = props.files.preview.is_some()
        || props.files.preview_loading_path.is_some()
        || props.files.preview_error.is_some();
    if has_preview_area {
        return div()
            .id("right-panel-local-tree-preview-wrap")
            .size_full()
            .p(px(12.))
            .flex()
            .flex_col()
            .child(render_file_preview_pane(
                theme,
                props.files,
                props.workspace_path,
                cx,
            ))
            .into_any_element();
    }

    let Some(ws_path) = props.workspace_path.filter(|p| !p.trim().is_empty()) else {
        return render_no_workspace_state(theme).into_any_element();
    };

    let mut rows: Vec<(usize, String, String, bool, bool)> = Vec::new();
    collect_visible_local_tree_rows(props.files, "", 0, &mut rows);

    let show_ignored = props.files.show_ignored;
    let mut scroll = div()
        .id("workspace-tree-scroll")
        .track_scroll(&props.files.tree_scroll)
        .on_scroll(cx.listener(|this, _, _, _| this.cancel_file_tree_scroll()))
        .flex_1()
        .min_h(px(0.))
        .overflow_y_scroll()
        .px(px(12.))
        .py(px(10.))
        .flex()
        .flex_col()
        .gap(px(2.));

    let toolbar = div().px(px(12.)).pt(px(10.)).flex_shrink_0().child(
        div()
            .pb(px(8.))
            .mb(px(4.))
            .border_b_1()
            .border_color(theme.line)
            .flex()
            .items_center()
            .justify_between()
            .gap(px(8.))
            .child(
                div()
                    .flex_1()
                    .min_w(px(0.))
                    .truncate()
                    .text_size(theme.fonts.meta())
                    .text_color(theme.text_muted)
                    .child(
                        props
                            .workspace_name
                            .filter(|n| !n.trim().is_empty())
                            .unwrap_or(ws_path)
                            .to_string(),
                    ),
            )
            .child(
                div()
                    .id("btn-workspace-tree-show-ignored")
                    .h(px(26.))
                    .px(px(8.))
                    .rounded(theme.r_control)
                    .border_1()
                    .border_color(if show_ignored {
                        theme.brand
                    } else {
                        theme.line
                    })
                    .bg(if show_ignored {
                        theme.brand.opacity(0.14)
                    } else {
                        theme.raised
                    })
                    .text_color(if show_ignored {
                        theme.brand
                    } else {
                        theme.text_muted
                    })
                    .text_size(px(theme.typo.prose_size))
                    .flex_shrink_0()
                    .flex()
                    .items_center()
                    .cursor_pointer()
                    .hover(|s| s.bg(theme.hover))
                    .tooltip(|window, cx| {
                        Tooltip::new("显示或隐藏 dist、build、target 等忽略目录，仅展开时加载")
                            .build(window, cx)
                    })
                    .on_click(cx.listener(|this, _, _, cx| this.toggle_show_ignored_files(cx)))
                    .child(if show_ignored {
                        "✓ 显示忽略目录"
                    } else {
                        "显示忽略目录"
                    }),
            )
            .child(
                div()
                    .id("btn-workspace-tree-refresh")
                    .h(px(26.))
                    .px(px(8.))
                    .rounded(theme.r_control)
                    .bg(theme.raised)
                    .border_1()
                    .border_color(theme.line)
                    .cursor_pointer()
                    .hover(|s| s.bg(theme.hover))
                    .flex()
                    .items_center()
                    .gap(px(4.))
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.refresh_right_panel_files_tree(cx);
                    }))
                    .child(
                        svg()
                            .path(IconName::RotateCcw.path())
                            .size(px(13.))
                            .text_color(theme.text_muted),
                    )
                    .child(
                        div()
                            .text_size(theme.fonts.meta())
                            .text_color(theme.text_muted)
                            .child("刷新"),
                    ),
            ),
    );

    if let Some(err) = props.files.root_error.as_deref() {
        scroll = scroll.child(
            div()
                .p(px(10.))
                .rounded(theme.r_md)
                .bg(theme.inset)
                .text_size(theme.fonts.caption())
                .text_color(theme.bad)
                .child(err.to_string()),
        );
    } else if rows.is_empty() {
        scroll = scroll.child(
            div()
                .py(px(18.))
                .text_size(theme.fonts.caption())
                .text_color(theme.text_muted)
                .child(if props.files.loading_dirs.contains("") {
                    "正在加载工作区目录…"
                } else {
                    "工作区目录为空"
                }),
        );
    } else {
        for (ix, (depth, rel_path, name, is_dir, is_expanded)) in rows.into_iter().enumerate() {
            let indent = (depth as f32 * 14.0).min(84.0);
            let click_path = rel_path.clone();
            let mention_path = rel_path.clone();
            let is_selected = props.files.selected_path.as_deref() == Some(rel_path.as_str());
            scroll = scroll.child(
                div()
                    .id(("workspace-tree-row", ix))
                    .flex_shrink_0()
                    .h(px(32.))
                    .pl(px(8.0 + indent))
                    .pr(px(6.))
                    .rounded(theme.r_control)
                    .bg(if is_selected {
                        theme.brand.opacity(0.18)
                    } else {
                        theme.panel.opacity(0.0)
                    })
                    .cursor_pointer()
                    .hover(|s| s.bg(theme.hover))
                    .flex()
                    .items_center()
                    .gap(px(6.))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        if is_dir {
                            this.toggle_right_files_dir(click_path.clone(), cx);
                        } else {
                            this.open_workspace_file_preview(click_path.clone(), cx);
                        }
                    }))
                    .child(if is_dir {
                        svg()
                            .path(if is_expanded {
                                IconName::ChevronDown.path()
                            } else {
                                IconName::ChevronRight.path()
                            })
                            .size(px(13.))
                            .flex_shrink_0()
                            .text_color(theme.text_faint)
                            .into_any_element()
                    } else {
                        div().w(px(13.)).flex_shrink_0().into_any_element()
                    })
                    .child(
                        svg()
                            .path(if is_dir {
                                if is_expanded {
                                    IconName::FolderOpen.path()
                                } else {
                                    IconName::Folder.path()
                                }
                            } else {
                                AssetKind::from_path(&name).icon_name().path()
                            })
                            .size(px(14.))
                            .flex_shrink_0()
                            .text_color(if is_dir {
                                theme.brand
                            } else {
                                theme.text_muted
                            }),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w(px(0.))
                            .truncate()
                            .text_size(theme.fonts.caption())
                            .text_color(theme.text)
                            .child(name),
                    )
                    .when(!is_dir, |row| {
                        row.child(
                            div()
                                .id(("workspace-tree-at", ix))
                                .h(px(22.))
                                .px(px(6.))
                                .rounded(theme.r_chip)
                                .cursor_pointer()
                                .hover(|s| s.bg(theme.active))
                                .flex()
                                .items_center()
                                .tooltip(|window, cx| {
                                    Tooltip::new("插入 @文件路径 到主输入框").build(window, cx)
                                })
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    cx.stop_propagation();
                                    this.insert_file_path_mention_to_composer(
                                        mention_path.clone(),
                                        window,
                                        cx,
                                    );
                                }))
                                .child(
                                    div()
                                        .font(theme.fonts.mono_font.clone())
                                        .text_size(theme.fonts.meta())
                                        .text_color(theme.text_faint)
                                        .child("@"),
                                ),
                        )
                    }),
            );
        }
    }

    div()
        .size_full()
        .flex()
        .flex_col()
        .child(toolbar)
        .when_some(
            props
                .files
                .revealed_file
                .as_ref()
                .filter(|file| file.sub_tab() == super::FilesSubTab::WorkspaceTree),
            |panel, file| {
                panel.child(div().p(px(12.)).flex_shrink_0().child(render_revealed_file(
                    theme,
                    file,
                    props.files,
                    (None, None),
                    cx,
                )))
            },
        )
        .child(scroll)
        .into_any_element()
}

fn collect_visible_local_tree_rows(
    files: &RightPanelFilesState,
    dir_rel: &str,
    depth: usize,
    out: &mut Vec<(usize, String, String, bool, bool)>,
) {
    let Some(listing) = files.loaded_dirs.get(dir_rel) else {
        return;
    };
    for entry in &listing.entries {
        let is_dir = entry.kind == FileTreeNodeKind::Directory;
        let is_expanded = is_dir && files.expanded_dirs.contains(&entry.relative_path);
        out.push((
            depth,
            entry.relative_path.clone(),
            entry.name.clone(),
            is_dir,
            is_expanded,
        ));
        if is_expanded {
            collect_visible_local_tree_rows(files, &entry.relative_path, depth + 1, out);
        }
    }
}

fn render_remote_workspace_tree_body(
    theme: &GpuiTheme,
    files: &RightPanelFilesState,
    remote_host_label: Option<&str>,
    cx: &mut Context<WorkbenchShell>,
) -> gpui::Stateful<gpui::Div> {
    let rf = &files.remote_files;
    let cur = rf.current_dir.clone();
    let parent = Path::new(&cur)
        .parent()
        .and_then(|p| p.to_str())
        .map(|s| s.replace('\\', "/"));

    let mut scroll = div()
        .id("remote-workspace-tree-scroll")
        .flex_1()
        .min_h(px(0.))
        .overflow_y_scroll()
        .px(px(12.))
        .py(px(10.))
        .flex()
        .flex_col()
        .gap(px(4.));

    scroll = scroll.child(
        div()
            .pb(px(8.))
            .mb(px(4.))
            .border_b_1()
            .border_color(theme.line)
            .flex()
            .items_center()
            .justify_between()
            .gap(px(8.))
            .child(
                div()
                    .flex_1()
                    .min_w(px(0.))
                    .truncate()
                    .text_size(theme.fonts.meta())
                    .text_color(theme.text_muted)
                    .child(format!(
                        "{} · /{}",
                        remote_host_label.unwrap_or("远端工作区"),
                        cur
                    )),
            )
            .child(
                div()
                    .id("btn-remote-tree-refresh")
                    .h(px(26.))
                    .px(px(8.))
                    .rounded(theme.r_control)
                    .bg(theme.raised)
                    .border_1()
                    .border_color(theme.line)
                    .cursor_pointer()
                    .hover(|s| s.bg(theme.hover))
                    .flex()
                    .items_center()
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.refresh_remote_workspace_dir(cx);
                    }))
                    .child(
                        div()
                            .text_size(theme.fonts.meta())
                            .text_color(theme.text_muted)
                            .child("刷新"),
                    ),
            ),
    );

    if let Some(err) = rf.dir_error.as_deref() {
        return scroll.child(
            div()
                .p(px(10.))
                .rounded(theme.r_md)
                .bg(theme.inset)
                .text_size(theme.fonts.caption())
                .text_color(theme.text_muted)
                .child(err.to_string()),
        );
    }

    if !cur.is_empty() {
        let up = parent.unwrap_or_default();
        scroll = scroll.child(
            div()
                .id("btn-remote-tree-up")
                .h(px(30.))
                .px(px(8.))
                .rounded(theme.r_control)
                .cursor_pointer()
                .hover(|s| s.bg(theme.hover))
                .flex()
                .items_center()
                .gap(px(6.))
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.load_remote_workspace_dir(up.clone(), cx);
                }))
                .child(
                    div()
                        .text_size(theme.fonts.caption())
                        .text_color(theme.text_muted)
                        .child(".. 返回上级目录"),
                ),
        );
    }

    if let Some(entries) = rf.loaded_dirs.get(&cur) {
        if entries.is_empty() {
            scroll = scroll.child(
                div()
                    .py(px(16.))
                    .text_size(theme.fonts.caption())
                    .text_color(theme.text_muted)
                    .child("此远端目录为空"),
            );
        } else {
            for (ix, entry) in entries.iter().enumerate() {
                let is_dir = entry.is_dir;
                let rel = entry.relative_path.clone();
                scroll = scroll.child(
                    div()
                        .id(("remote-tree-row", ix))
                        .h(px(32.))
                        .px(px(8.))
                        .rounded(theme.r_control)
                        .cursor_pointer()
                        .hover(|s| s.bg(theme.hover))
                        .flex()
                        .items_center()
                        .gap(px(8.))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            if is_dir {
                                this.load_remote_workspace_dir(rel.clone(), cx);
                            } else {
                                this.open_remote_workspace_file_preview(rel.clone(), cx);
                            }
                        }))
                        .child(
                            svg()
                                .path(if is_dir {
                                    IconName::Folder.path()
                                } else {
                                    AssetKind::from_path(&entry.name).icon_name().path()
                                })
                                .size(px(14.))
                                .flex_shrink_0()
                                .text_color(if is_dir {
                                    theme.brand
                                } else {
                                    theme.text_muted
                                }),
                        )
                        .child(
                            div()
                                .flex_1()
                                .min_w(px(0.))
                                .truncate()
                                .text_size(theme.fonts.caption())
                                .text_color(theme.text)
                                .child(entry.name.clone()),
                        ),
                );
            }
        }
    } else {
        scroll = scroll.child(
            div()
                .py(px(16.))
                .text_size(theme.fonts.caption())
                .text_color(theme.text_muted)
                .child("正在加载远端工作区目录…"),
        );
    }

    scroll
}

#[allow(dead_code)]
pub fn render_files_tab(
    theme: &GpuiTheme,
    props: FilesTabRenderProps<'_>,
    cx: &mut Context<WorkbenchShell>,
) -> impl IntoElement {
    if props.is_remote {
        return render_remote_blocked_state(theme, props.remote_host_label).into_any_element();
    }
    let has_preview_area = props.files.preview.is_some()
        || props.files.preview_loading_path.is_some()
        || props.files.preview_error.is_some();
    if has_preview_area {
        return render_file_preview_pane(theme, props.files, props.workspace_path, cx)
            .into_any_element();
    }
    render_no_workspace_state(theme).into_any_element()
}

/// Renders the `Library` tab (`WO-051` / `WO-017` / `WO-179`):
/// - Media & HTML assets (`PNG/JPG/WebP/GIF/SVG/HTML/音视频`, including local non-UNC absolute
///   paths) render in a 2-column 16:10 thumbnail grid with async decoding/snapshot capture and
///   full-window `LibraryLightbox` preview;
/// - Non-media files (`代码 / 文档 / 其他`) and UNC/parent-escape paths render in a compact,
///   thumbnail-free single-column list without background thumbnail or text snippet preloading;
/// - Filter chips (`全部 / 已产生 / 已引用 / 媒体 / 文件`) and inline search keep both sections
///   consistent and hide empty sections automatically.
pub fn render_library_tab(
    theme: &GpuiTheme,
    props: LibraryTabRenderProps<'_>,
    cx: &mut Context<WorkbenchShell>,
) -> impl IntoElement {
    let library_entity = props.files.library.clone();
    let lightbox_entity = props.files.lightbox.clone();
    let thread_scope = library_thread_scope(props.store);

    // 1. If a read-only file preview is open (local or remote), render the full-height preview pane
    //    with `← 返回` navigation.
    if props.is_remote {
        let has_remote_preview = props.files.remote_preview.is_some()
            || props.files.remote_files.preview_loading_path.is_some()
            || props.files.remote_files.preview_error.is_some();
        if has_remote_preview {
            return div()
                .id("right-panel-remote-library-preview-wrap")
                .size_full()
                .p(px(12.))
                .flex()
                .flex_col()
                .child(render_remote_file_preview_pane(
                    theme,
                    props.files,
                    props.remote_host_label,
                    cx,
                ))
                .into_any_element();
        }
    } else {
        let has_preview_area = props.files.preview.is_some()
            || props.files.preview_loading_path.is_some()
            || props.files.preview_error.is_some();
        if has_preview_area {
            return div()
                .id("right-panel-library-preview-wrap")
                .size_full()
                .p(px(12.))
                .flex()
                .flex_col()
                .child(render_file_preview_pane(
                    theme,
                    props.files,
                    props.workspace_path,
                    cx,
                ))
                .into_any_element();
        }
    }

    // Reuse cached `Arc<Vec<SessionAsset>>` and `probe_epoch` in O(1) when the session fingerprint
    // is unchanged instead of rescanning the entire transcript + archived pages every frame (`WO-183`).
    let (raw_assets_arc, probe_epoch, _) = library_entity.update(cx, |lib, _| {
        lib.cached_or_collect_session_assets(
            props.store,
            props.workspace_path,
            props.files.panel.changes_revision,
            &thread_scope,
        )
    });
    let revealed = props
        .files
        .revealed_file
        .as_ref()
        .filter(|_| !props.is_remote);
    let extra_revealed = revealed.filter(|file| {
        !raw_assets_arc.iter().any(|a| a.key == file.asset.key)
    });

    // Snapshot state from LibraryPanelState without mutating during render.
    let (
        active_filter,
        query,
        selected_asset_key,
        stored_visible_start,
        scroll_handle,
        html_detail_key,
        last_thread_key,
        last_probe_epoch,
        missing_media_keys,
        checked_media_keys,
        in_flight_media_probes,
        cached_thumb_keys,
        in_flight_thumbs,
        active_html_captures,
    ) = {
        let lib = library_entity.read(cx);
        (
            lib.filter,
            lib.query.clone(),
            lib.selected_asset_key.clone(),
            lib.visible_start,
            lib.scroll.clone(),
            lib.html_detail_key.clone(),
            lib.last_thread_key.clone(),
            lib.last_probe_epoch.clone(),
            lib.missing_media_keys.clone(),
            lib.checked_media_keys.clone(),
            lib.in_flight_media_probes.clone(),
            lib.thumb_cache.keys().cloned().collect::<BTreeSet<String>>(),
            lib.in_flight_thumbs.clone(),
            lib.active_html_captures,
        )
    };
    let thread_changed = last_thread_key.as_deref() != Some(thread_scope.as_str());
    let epoch_changed = !thread_changed && last_probe_epoch.as_ref() != Some(&probe_epoch);

    let empty_keys = BTreeSet::new();
    let effective_missing = if thread_changed || props.is_remote {
        &empty_keys
    } else {
        &missing_media_keys
    };
    let effective_checked = if thread_changed || epoch_changed {
        &empty_keys
    } else {
        &checked_media_keys
    };
    let effective_in_flight_probes = if thread_changed || epoch_changed {
        &empty_keys
    } else {
        &in_flight_media_probes
    };

    // Plan non-blocking background disk existence probes on raw assets (before hiding
    // `effective_missing` so revalidation after regeneration or manual refresh can recover them).
    let mut probe_targets = plan_media_existence_probes(
        raw_assets_arc.as_slice(),
        effective_checked,
        effective_in_flight_probes,
        props.is_remote,
        props.workspace_path,
    );
    if let Some(extra) = extra_revealed {
        let extra_targets = plan_media_existence_probes(
            std::slice::from_ref(&extra.asset),
            effective_checked,
            effective_in_flight_probes,
            props.is_remote,
            props.workspace_path,
        );
        for (k, t) in extra_targets {
            if !probe_targets.iter().any(|(existing, _)| existing == &k) {
                probe_targets.push((k, t));
            }
        }
    }
    let all_assets = filter_existing_library_assets_ref(
        raw_assets_arc.as_slice(),
        extra_revealed.map(|f| &f.asset),
        effective_missing,
        props.is_remote,
    );

    // Exact 16:10 thumbnail height for the media grid derived from panel width.
    let inner_w = (props.panel_width - 32.0).max(240.0);
    let col_w = ((inner_w - 10.0) / 2.0).max(112.0);
    let thumb_h = (col_w * 10.0 / 16.0).round().clamp(72.0, 156.0);
    // Compute viewport-driven `visible_start` for the media grid from actual scroll offset so
    // scrolling past item 24 advances the lazy 24-item media thumbnail prefetch window.
    let scroll_y = (-f32::from(scroll_handle.offset().y)).max(0.0);
    let est_media_row_h = thumb_h + 52.0;
    let visible_start = ((scroll_y / est_media_row_h).floor() as usize).saturating_mul(2);
    if visible_start != stored_visible_start {
        let lib_sync = library_entity.clone();
        cx.defer(move |cx| {
            lib_sync.update(cx, |lib, _| {
                lib.visible_start = visible_start;
            });
        });
    }

    // 2. Inline HTML static-snapshot detail view (opened on-demand when clicking an HTML list row).
    if !thread_changed
        && let Some(ref detail_key) = html_detail_key
        && let Some(asset) = all_assets.iter().find(|a| &a.key == detail_key)
    {
        return render_html_detail_view(
            theme,
            asset,
            &library_entity,
            props.is_remote,
            props.shell.clone(),
            cx,
        )
        .into_any_element();
    }

    let mut layout = partition_library_assets(&all_assets, active_filter, &query);
    // Keep a chat selection visible above both sections, without duplicating it.
    let total_shown = layout.total_len();
    let pinned = revealed
        .filter(|file| selected_asset_key.as_ref() == Some(&file.asset.key))
        .and_then(|file| {
            layout
                .take_selected(&file.asset.key)
                .map(|asset| file.with_metadata(asset))
        });

    // Schedule lazy non-blocking thumbnail loads ONLY for visible media/HTML assets (max 24/batch,
    // with HTML snapshot concurrency capped at `MAX_CONCURRENT_HTML_CAPTURES`).
    // Non-media files (code/docs/other) and UNC paths never trigger background thumbnail reads.
    // Remote sessions strictly skip ALL local disk reads including attachment thumbnails.
    let thumb_prefetch = if !props.is_remote {
        plan_media_thumb_prefetch(
            &layout.media_grid,
            visible_start,
            &cached_thumb_keys,
            &in_flight_thumbs,
            active_html_captures,
            props.is_remote,
            props.workspace_path,
        )
    } else {
        MediaThumbPrefetchPlan::default()
    };

    let needs_defer = thread_changed
        || epoch_changed
        || !probe_targets.is_empty()
        || !thumb_prefetch.local_images.is_empty()
        || !thumb_prefetch.local_htmls.is_empty()
        || !thumb_prefetch.attachments.is_empty();
    if needs_defer {
        let lib_for_defer = library_entity.clone();
        let shell_for_defer = props.shell.clone();
        let expected_is_remote = props.is_remote;
        let expected_root =
            RightPanelFilesState::eligible_local_root(props.is_remote, props.workspace_path);
        let expected_thread = props.store.active_display_thread().map(|t| t.id.clone());
        let next_scope = thread_scope.clone();
        let next_epoch = probe_epoch;
        cx.defer(move |cx| {
            let _ = shell_for_defer.update(cx, |shell, cx| {
                let still_same_remote =
                    shell.store().is_remote_composer_target() == expected_is_remote;
                let still_same_thread = shell
                    .store()
                    .active_display_thread()
                    .map(|t| t.id.as_str())
                    == expected_thread.as_deref();
                let still_same_root = if expected_is_remote {
                    true
                } else {
                    shell.eligible_local_files_root() == expected_root
                };
                if !still_same_remote || !still_same_thread || !still_same_root {
                    return;
                }
                let weak = cx.weak_entity();
                let mut shell_notify = false;
                lib_for_defer.update(cx, |lib, cx| {
                    if thread_changed
                        && lib.last_thread_key.as_deref() != Some(next_scope.as_str())
                    {
                        lib.reset_media_probes();
                        lib.last_thread_key = Some(next_scope);
                        lib.last_probe_epoch = Some(next_epoch);
                        lib.html_detail_key = None;
                        lib.selected_asset_key = None;
                        shell_notify = true;
                    } else if epoch_changed && lib.last_probe_epoch.as_ref() != Some(&next_epoch) {
                        lib.revalidate_media_probes();
                        lib.last_probe_epoch = Some(next_epoch);
                    } else if lib.last_probe_epoch.is_none() {
                        lib.last_probe_epoch = Some(next_epoch);
                    }

                    if !expected_is_remote {
                        if !probe_targets.is_empty() {
                            lib.schedule_media_existence_probes(
                                probe_targets,
                                expected_root.clone(),
                                expected_thread.clone(),
                                weak.clone(),
                                cx,
                            );
                        }
                        if !thumb_prefetch.attachments.is_empty()
                            || !thumb_prefetch.local_images.is_empty()
                            || !thumb_prefetch.local_htmls.is_empty()
                        {
                            shell_notify = true;
                        }
                        for (key, attachment) in thumb_prefetch.attachments {
                            let image = shell.ensure_thread_thumbnail(&attachment);
                            let ok = image.is_some();
                            lib.thumb_cache.insert(
                                key,
                                CachedThumbEntry {
                                    image,
                                    natural_width: (attachment.width > 0)
                                        .then_some(attachment.width),
                                    natural_height: (attachment.height > 0)
                                        .then_some(attachment.height),
                                    html_skeleton: None,
                                    cache_hit: ok,
                                    failed: !ok,
                                    owns_gpu_asset: false,
                                },
                            );
                        }
                        for (key, target) in thumb_prefetch.local_images {
                            lib.schedule_image_thumb_load(
                                key,
                                target,
                                expected_root.clone(),
                                expected_thread.clone(),
                                weak.clone(),
                                cx,
                            );
                        }
                        for (key, target) in thumb_prefetch.local_htmls {
                            lib.schedule_html_snapshot_load(
                                key,
                                target,
                                false,
                                expected_root.clone(),
                                expected_thread.clone(),
                                weak.clone(),
                                cx,
                            );
                        }
                    }
                    cx.notify();
                });
                if shell_notify {
                    cx.notify();
                }
            });
        });
    }

    // Sticky top header: `会话文件` + `shown / total` + manual refresh + inline search + 5 chips.
    let has_library_query = !query.trim().is_empty();
    let header_bar = div()
        .id("library-head")
        .flex_shrink_0()
        .px(px(16.))
        .pt(px(14.))
        .pb(px(12.))
        .border_b_1()
        .border_color(theme.line)
        .bg(theme.panel)
        .flex()
        .flex_col()
        .gap(px(10.))
        .child(
            div()
                .flex()
                .items_center()
                .justify_between()
                .gap(px(8.))
                .child(
                    div()
                        .text_size(theme.fonts.ui_sm())
                        .font_weight(gpui::FontWeight::SEMIBOLD)
                        .text_color(theme.text)
                        .child("会话文件"),
                )
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(6.))
                        .child(
                            div()
                                .font(theme.fonts.mono_font.clone())
                                .font_features(theme.tabular_nums())
                                .text_size(theme.fonts.meta())
                                .text_color(theme.text_faint)
                                .child(format!("{} / {}", total_shown, all_assets.len())),
                        )
                        .when(!props.is_remote, |row| {
                            row.child(
                                div()
                                    .id("btn-library-refresh")
                                    .w(px(22.))
                                    .h(px(22.))
                                    .rounded(theme.r_control)
                                    .cursor_pointer()
                                    .hover(|s| s.bg(theme.hover))
                                    .active(|s| s.bg(theme.active))
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .tooltip(|window, cx| {
                                        Tooltip::new("重新检测会话资源库中的本机媒体文件")
                                            .build(window, cx)
                                    })
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.refresh_right_panel_library_media(cx);
                                    }))
                                    .child(
                                        svg()
                                            .path(IconName::RotateCcw.path())
                                            .size(px(12.))
                                            .text_color(theme.text_muted),
                                    ),
                            )
                        }),
                ),
        )
        .child(
            div()
                .id("library-search-box")
                .h(px(32.))
                .px(px(8.))
                .rounded(theme.r_control)
                .bg(theme.inset)
                .border_1()
                .border_color(theme.line)
                .flex()
                .items_center()
                .gap(px(6.))
                .child(
                    svg()
                        .path(IconName::Search.path())
                        .size(px(13.))
                        .flex_shrink_0()
                        .text_color(theme.text_faint),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w(px(0.))
                        .child(
                            gpui_component::input::Input::new(props.library_search_input)
                                .appearance(false)
                                .bordered(false)
                                .text_size(theme.fonts.caption())
                                .text_color(theme.text),
                        ),
                )
                .when(has_library_query, |row| {
                    let lib_clear = library_entity.clone();
                    row.child(
                        div()
                            .id("btn-clear-library-search")
                            .size(px(20.))
                            .rounded(theme.r_chip)
                            .cursor_pointer()
                            .hover(|s| s.bg(theme.hover))
                            .flex()
                            .items_center()
                            .justify_center()
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.library_search_input.update(cx, |inp, cx| {
                                    inp.set_value("", window, cx);
                                });
                                lib_clear.update(cx, |lib, cx| {
                                    lib.query.clear();
                                    lib.visible_start = 0;
                                    cx.notify();
                                });
                                cx.notify();
                            }))
                            .child(
                                svg()
                                    .path(IconName::X.path())
                                    .size(px(11.))
                                    .text_color(theme.text_faint),
                            ),
                    )
                }),
        )
        .child(
            div()
                .flex()
                .flex_wrap()
                .items_center()
                .gap(px(4.))
                .children(LibraryFilter::ALL.into_iter().enumerate().map(|(ix, f)| {
                    let active = f == active_filter;
                    let lib_click = library_entity.clone();
                    div()
                        .id(("btn-library-filter", ix))
                        .h(px(26.))
                        .px(px(8.))
                        .rounded(px(7.))
                        .border_1()
                        .border_color(if active {
                            theme.brand.opacity(0.38)
                        } else {
                            theme.line
                        })
                        .bg(if active {
                            theme.brand.opacity(0.14)
                        } else {
                            theme.panel.opacity(0.0)
                        })
                        .cursor_pointer()
                        .hover(|s| s.bg(theme.hover).text_color(theme.text))
                        .active(|s| s.bg(theme.active))
                        .flex()
                        .items_center()
                        .justify_center()
                        .text_size(theme.fonts.meta())
                        .font_weight(if active {
                            gpui::FontWeight::SEMIBOLD
                        } else {
                            gpui::FontWeight::NORMAL
                        })
                        .text_color(if active {
                            theme.brand
                        } else {
                            theme.text_muted
                        })
                        .on_click(cx.listener(move |_, _, _, cx| {
                            lib_click.update(cx, |lib, cx| {
                                lib.filter = f;
                                lib.visible_start = 0;
                                cx.notify();
                            });
                            cx.notify();
                        }))
                        .child(f.label())
                })),
        );

    // Snapshot cached media thumbnails into owned values so `cx` is not borrowed across listeners.
    let media_thumb_snapshots: Vec<(Option<CachedThumbEntry>, bool)> = {
        let lib_read = library_entity.read(cx);
        layout
            .media_grid
            .iter()
            .map(|asset| {
                (
                    lib_read.thumb_cache.get(&asset.key).cloned(),
                    lib_read.in_flight_thumbs.contains(&asset.key),
                )
            })
            .collect()
    };

    let active_jump_scope = (
        props.store.active_display_thread().map(|t| t.id.as_str()),
        props
            .store
            .active_remote_thread
            .as_ref()
            .map(|r| r.host_id.as_str()),
    );

    let body_content: gpui::AnyElement = if total_shown == 0 {
        render_library_empty_state(
            theme,
            all_assets.is_empty(),
            has_library_query,
            active_filter,
            props.is_remote,
        )
        .into_any_element()
    } else {
        let mut sections: Vec<gpui::AnyElement> = Vec::new();

        if let Some(file) = pinned {
            sections.push(
                render_revealed_file(theme, &file, props.files, active_jump_scope, cx)
                    .into_any_element(),
            );
        }

        // Section 1: Media assets -> 2-column thumbnail grid.
        if !layout.media_grid.is_empty() {
            let mut grid_rows = Vec::new();
            for (row_ix, chunk) in layout.media_grid.chunks(2).enumerate() {
                let left_idx = row_ix * 2;
                let (ref left_thumb, left_loading) = media_thumb_snapshots[left_idx];
                let left_selected = selected_asset_key.as_deref() == Some(chunk[0].key.as_str());
                let left_tile = render_media_grid_card(
                    theme,
                    chunk[0],
                    left_idx,
                    active_filter,
                    col_w,
                    thumb_h,
                    left_thumb.as_ref(),
                    left_loading,
                    left_selected,
                    &library_entity,
                    &lightbox_entity,
                    props.is_remote,
                    active_jump_scope,
                    props.shell.clone(),
                    cx,
                );
                let right_tile = if let Some(right_asset) = chunk.get(1) {
                    let right_idx = left_idx + 1;
                    let (ref right_thumb, right_loading) = media_thumb_snapshots[right_idx];
                    let right_selected =
                        selected_asset_key.as_deref() == Some(right_asset.key.as_str());
                    render_media_grid_card(
                        theme,
                        right_asset,
                        right_idx,
                        active_filter,
                        col_w,
                        thumb_h,
                        right_thumb.as_ref(),
                        right_loading,
                        right_selected,
                        &library_entity,
                        &lightbox_entity,
                        props.is_remote,
                        active_jump_scope,
                        props.shell.clone(),
                        cx,
                    )
                    .into_any_element()
                } else {
                    div().flex_1().min_w(px(0.)).into_any_element()
                };
                grid_rows.push(
                    div()
                        .id(("library-grid-row", row_ix))
                        .w_full()
                        .flex()
                        .flex_row()
                        .items_start()
                        .gap(px(10.))
                        .child(left_tile)
                        .child(right_tile),
                );
            }
            sections.push(
                div()
                    .id("library-media-section")
                    .w_full()
                    .flex()
                    .flex_col()
                    .gap(px(8.))
                    .when(layout.show_section_headers, |sec| {
                        sec.child(render_library_section_header(
                            theme,
                            "library-section-header-media",
                            IconName::Palette,
                            theme.brand,
                            "媒体",
                            layout.media_grid.len(),
                        ))
                    })
                    .child(
                        div()
                            .id("library-asset-grid")
                            .w_full()
                            .flex()
                            .flex_col()
                            .gap(px(10.))
                            .children(grid_rows),
                    )
                    .into_any_element(),
            );
        }

        // Section 2: Non-media files -> compact single-column list (no thumbnails).
        if !layout.file_list.is_empty() {
            sections.push(
                div()
                    .id("library-files-section")
                    .w_full()
                    .flex()
                    .flex_col()
                    .gap(px(6.))
                    .when(layout.show_section_headers, |sec| {
                        sec.child(render_library_section_header(
                            theme,
                            "library-section-header-files",
                            IconName::FileText,
                            theme.text_muted,
                            "文件",
                            layout.file_list.len(),
                        ))
                    })
                    .child(
                        div()
                            .id("library-asset-list")
                            .w_full()
                            .flex()
                            .flex_col()
                            .gap(px(2.))
                            .children(layout.file_list.iter().enumerate().map(|(ix, asset)| {
                                let is_selected =
                                    selected_asset_key.as_deref() == Some(asset.key.as_str());
                                render_file_list_row(
                                    theme,
                                    asset,
                                    ix,
                                    active_filter,
                                    is_selected,
                                    None,
                                    &library_entity,
                                    &lightbox_entity,
                                    props.is_remote,
                                    active_jump_scope,
                                    cx,
                                )
                            })),
                    )
                    .into_any_element(),
            );
        }

        div()
            .id("library-sections-container")
            .w_full()
            .flex()
            .flex_col()
            .gap(px(14.))
            .children(sections)
            .into_any_element()
    };

    div()
        .id("right-panel-library-tab")
        .size_full()
        .flex()
        .flex_col()
        .overflow_hidden()
        .child(header_bar)
        .child(
            div()
                .id("library-assets-scroll")
                .flex_1()
                .min_h(px(0.))
                .overflow_y_scroll()
                .track_scroll(&scroll_handle)
                .px(px(16.))
                .py(px(12.))
                .flex()
                .flex_col()
                .gap(px(12.))
                .when(props.is_remote, |col| {
                    col.child(render_remote_file_browser_section(
                        theme,
                        props.files,
                        props.remote_host_label,
                        cx,
                    ))
                })
                .when(!props.is_remote || !layout.is_empty(), |col| {
                    col.child(body_content)
                }),
        )
        .into_any_element()
}

fn render_library_section_header(
    theme: &GpuiTheme,
    id: &'static str,
    icon: IconName,
    icon_color: Hsla,
    title: &'static str,
    count: usize,
) -> impl IntoElement {
    div()
        .id(id)
        .w_full()
        .pb(px(4.))
        .border_b_1()
        .border_color(theme.line)
        .flex()
        .items_center()
        .justify_between()
        .gap(px(6.))
        .child(
            div()
                .flex()
                .items_center()
                .gap(px(5.))
                .child(
                    svg()
                        .path(icon.path())
                        .size(px(13.))
                        .text_color(icon_color),
                )
                .child(
                    div()
                        .text_size(theme.fonts.meta())
                        .font_weight(gpui::FontWeight::SEMIBOLD)
                        .text_color(theme.text_muted)
                        .child(title),
                ),
        )
        .child(
            div()
                .font(theme.fonts.mono_font.clone())
                .font_features(theme.tabular_nums())
                .text_size(theme.fonts.micro_label())
                .text_color(theme.text_faint)
                .child(format!("{count} 项")),
        )
}

struct GridLightboxAction {
    asset: SessionAsset,
    cached_image: Option<Arc<Image>>,
    library_entity: Entity<LibraryPanelState>,
    lightbox_entity: Entity<LibraryLightbox>,
    shell: WeakEntity<WorkbenchShell>,
}

/// Pure single-line path display model for the top `render_revealed_file` card (`WO-171`).
#[derive(Debug, Clone, PartialEq, Eq)]
struct RevealedFilePathDisplay {
    single_line_text: String,
    tooltip_text: String,
    single_line_truncate: bool,
}

fn build_revealed_file_path_display(file: &FileReveal) -> RevealedFilePathDisplay {
    let mut full_path = file
        .asset
        .resolved_path
        .as_deref()
        .unwrap_or_else(|| Path::new(&file.asset.display_path))
        .display()
        .to_string();
    if let Some(lines) = &file.lines {
        full_path.push_str(&format!("#L{}", lines.start()));
        if lines.start() != lines.end() {
            full_path.push_str(&format!("-L{}", lines.end()));
        }
    }
    let single_line_text = full_path.replace(['\r', '\n'], " ");
    RevealedFilePathDisplay {
        tooltip_text: full_path,
        single_line_text,
        single_line_truncate: true,
    }
}

fn open_library_asset_in_os(
    shell_this: &mut WorkbenchShell,
    asset: &SessionAsset,
    is_remote: bool,
    cx: &mut Context<WorkbenchShell>,
) {
    if is_remote || shell_this.store().is_remote_composer_target() {
        shell_this.show_toast(
            ToastTone::Info,
            format!("远端文件 {} 无法在本机直接打开", asset.name),
            cx,
        );
        return;
    }
    let open_path = asset
        .image_attachment
        .as_ref()
        .and_then(|att| shell_this.original_image_path(&att.rel_path))
        .or_else(|| asset.resolved_path.clone());
    let preview_fallback =
        (!asset.is_media() && asset.is_workspace_relative()).then(|| asset.display_path.clone());
    let missing_media_key =
        is_local_disk_backed_media_asset(asset, is_remote).then(|| asset.key.clone());

    if let Some(path) = open_path {
        FileAction::Open(path).schedule(
            shell_this,
            Some(format!("已调用系统应用打开 {}", asset.name)),
            preview_fallback,
            missing_media_key,
            cx,
        );
    } else if let Some(rel) = preview_fallback {
        shell_this.open_workspace_file_preview(rel, cx);
    } else {
        shell_this.show_toast(
            ToastTone::Info,
            format!("暂无本机路径可打开 {}", asset.name),
            cx,
        );
    }
}

fn reveal_library_asset_in_os(
    shell_this: &mut WorkbenchShell,
    asset: &SessionAsset,
    is_remote: bool,
    cx: &mut Context<WorkbenchShell>,
) {
    if is_remote || shell_this.store().is_remote_composer_target() {
        shell_this.show_toast(
            ToastTone::Info,
            format!("远端文件 {} 无法在本机定位", asset.name),
            cx,
        );
        return;
    }
    let reveal_path = asset
        .image_attachment
        .as_ref()
        .and_then(|att| shell_this.original_image_path(&att.rel_path))
        .or_else(|| asset.resolved_path.clone());
    if let Some(path) = reveal_path {
        FileAction::Reveal(path).schedule(
            shell_this,
            Some(format!("已打开所在位置：{}", asset.name)),
            None,
            None,
            cx,
        );
    } else {
        shell_this.show_toast(
            ToastTone::Info,
            format!("暂无本机路径可定位 {}", asset.name),
            cx,
        );
    }
}

#[allow(clippy::too_many_arguments)]
fn render_media_grid_card(
    theme: &GpuiTheme,
    asset: &SessionAsset,
    ix: usize,
    active_filter: LibraryFilter,
    thumb_w: f32,
    thumb_h: f32,
    thumb_entry: Option<&CachedThumbEntry>,
    is_loading: bool,
    is_selected: bool,
    library_entity: &Entity<LibraryPanelState>,
    lightbox_entity: &Entity<LibraryLightbox>,
    is_remote: bool,
    active_jump_scope: (Option<&str>, Option<&str>),
    shell: WeakEntity<WorkbenchShell>,
    cx: &mut Context<WorkbenchShell>,
) -> impl IntoElement + use<> {
    let origin = asset.display_origin(active_filter);
    let has_loaded_visual = media_card_has_loaded_visual(asset, thumb_entry);
    let is_loading_or_queued =
        is_loading || (!is_remote && asset.kind == AssetKind::Html && thumb_entry.is_none());
    let stage_h = media_card_stage_height(thumb_h, has_loaded_visual, is_loading_or_queued);

    let preview_surface = render_media_thumbnail_surface(
        theme,
        asset,
        thumb_w,
        stage_h,
        thumb_entry,
        is_loading,
        is_remote,
    );

    let card_asset = asset.clone();
    let card_lib = library_entity.clone();
    let lightbox_action = grid_card_supports_lightbox(asset).then(|| GridLightboxAction {
        asset: asset.clone(),
        cached_image: thumb_entry.and_then(|e| e.image.clone()),
        library_entity: library_entity.clone(),
        lightbox_entity: lightbox_entity.clone(),
        shell,
    });
    let name_tooltip = asset.display_path.clone();

    div()
        .id(("library-grid-card", ix))
        .flex_1()
        .min_w(px(0.))
        .rounded(px(8.))
        .bg(theme.panel)
        .border_1()
        .border_color(if is_selected {
            theme.brand.opacity(0.6)
        } else {
            theme.line
        })
        .shadow(theme.sh_xs.clone())
        .overflow_hidden()
        .cursor_pointer()
        .hover(|s| s.border_color(theme.line_strong))
        .on_click(cx.listener(move |this, _, _, cx| {
            let sel_key = card_asset.key.clone();
            card_lib.update(cx, |lib, cx| {
                lib.selected_asset_key = Some(sel_key);
                cx.notify();
            });
            open_library_asset_in_os(this, &card_asset, is_remote, cx);
        }))
        .flex()
        .flex_col()
        // Media thumbnail stage (clicking anywhere outside action buttons opens in OS default app)
        .child(
            div()
                .id(("library-tile-preview", ix))
                .relative()
                .w_full()
                .h(px(stage_h))
                .border_b_1()
                .border_color(theme.line)
                .overflow_hidden()
                .child(preview_surface),
        )
        // Compact card footer: filename + subordinate origin badge & 3 streamlined icon actions
        .child(
            div()
                .px(px(7.))
                .pt(px(5.))
                .pb(px(4.))
                .flex()
                .flex_col()
                .gap(px(2.))
                .child(
                    div()
                        .id(("library-tile-name", ix))
                        .w_full()
                        .min_w(px(0.))
                        .text_size(theme.fonts.meta())
                        .font_weight(gpui::FontWeight::MEDIUM)
                        .text_color(theme.text)
                        .truncate()
                        .tooltip(move |window, cx| {
                            Tooltip::new(name_tooltip.clone()).build(window, cx)
                        })
                        .child(asset.name.clone()),
                )
                .child(
                    div()
                        .h(px(20.))
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap(px(4.))
                        .child(render_origin_badge(theme, origin))
                        .child(render_asset_quick_actions(
                            theme,
                            asset,
                            ix,
                            "grid",
                            is_remote,
                            active_jump_scope,
                            lightbox_action,
                            cx,
                        )),
                ),
        )
}

fn render_revealed_file(
    theme: &GpuiTheme,
    file: &FileReveal,
    files: &RightPanelFilesState,
    active_jump_scope: (Option<&str>, Option<&str>),
    cx: &mut Context<WorkbenchShell>,
) -> impl IntoElement + use<> {
    let path_display = build_revealed_file_path_display(file);
    render_file_list_row(
        theme,
        &file.asset,
        usize::MAX,
        LibraryFilter::All,
        true,
        Some(path_display),
        &files.library,
        &files.lightbox,
        false,
        active_jump_scope,
        cx,
    )
}

#[allow(clippy::too_many_arguments)]
fn render_file_list_row(
    theme: &GpuiTheme,
    asset: &SessionAsset,
    ix: usize,
    active_filter: LibraryFilter,
    is_selected: bool,
    revealed_path: Option<RevealedFilePathDisplay>,
    library_entity: &Entity<LibraryPanelState>,
    lightbox_entity: &Entity<LibraryLightbox>,
    is_remote: bool,
    active_jump_scope: (Option<&str>, Option<&str>),
    cx: &mut Context<WorkbenchShell>,
) -> impl IntoElement + use<> {
    let origin = asset.display_origin(active_filter);
    let icon_color = match asset.kind {
        AssetKind::Image | AssetKind::Video | AssetKind::Audio => theme.brand,
        AssetKind::Html => theme.caution,
        AssetKind::Code => theme.signal(SignalPriority::Running).ink,
        AssetKind::Document | AssetKind::Other => theme.text_muted,
    };
    let show_path = revealed_path.is_some();
    let truncate_meta = revealed_path
        .as_ref()
        .is_none_or(|d| d.single_line_truncate);
    let meta_line = revealed_path
        .as_ref()
        .map(|d| d.single_line_text.clone())
        .unwrap_or_else(|| format_file_list_meta(asset));
    let path_tooltip = revealed_path.map(|d| d.tooltip_text).or_else(|| {
        asset
            .resolved_path
            .as_ref()
            .filter(|_| is_absolute_asset_path(&asset.display_path))
            .map(|p| p.display().to_string())
    });
    let diff_stats = asset.diff_stats;
    let click_asset = asset.clone();
    let click_lib = library_entity.clone();
    let click_lb = lightbox_entity.clone();
    let weak_shell = cx.weak_entity();

    div()
        .id(("library-list-row", ix))
        .w_full()
        .flex_shrink_0()
        .px(px(6.))
        .py(px(5.))
        .rounded(theme.r_control)
        .border_1()
        .border_color(if is_selected {
            theme.brand.opacity(0.35)
        } else {
            theme.panel.opacity(0.0)
        })
        .bg(if is_selected {
            theme.active
        } else {
            theme.panel.opacity(0.0)
        })
        .hover(|s| s.bg(theme.hover))
        .flex()
        .items_center()
        .gap(px(8.))
        .child(
            div()
                .id(("library-list-open", ix))
                .when_some(path_tooltip, |row, path| {
                    row.tooltip(move |window, cx| Tooltip::new(path.clone()).build(window, cx))
                })
                .flex_1()
                .min_w(px(0.))
                .cursor_pointer()
                .flex()
                .items_center()
                .gap(px(8.))
                .on_click(cx.listener(move |this, _, window, cx| {
                    let sel_key = click_asset.key.clone();
                    click_lib.update(cx, |lib, cx| {
                        lib.selected_asset_key = Some(sel_key);
                        cx.notify();
                    });
                    if show_path
                        && click_asset.kind == AssetKind::Html
                        && click_asset.is_workspace_relative()
                    {
                        this.open_workspace_file_preview(click_asset.display_path.clone(), cx);
                        return;
                    }
                    open_library_asset_preview(
                        this,
                        &click_asset,
                        None,
                        &click_lib,
                        &click_lb,
                        is_remote,
                        weak_shell.clone(),
                        window,
                        cx,
                    );
                }))
                .child(
                    div()
                        .w(px(26.))
                        .h(px(26.))
                        .flex_shrink_0()
                        .rounded(px(6.))
                        .bg(theme.inset)
                        .border_1()
                        .border_color(theme.line)
                        .flex()
                        .items_center()
                        .justify_center()
                        .child(
                            svg()
                                .path(asset.kind.icon_name().path())
                                .size(px(14.))
                                .text_color(icon_color),
                        ),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w(px(0.))
                        .flex()
                        .flex_col()
                        .gap(px(1.))
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap(px(5.))
                                .child(
                                    div()
                                        .min_w(px(0.))
                                        .text_size(theme.fonts.caption())
                                        .font_weight(gpui::FontWeight::MEDIUM)
                                        .text_color(theme.text)
                                        .truncate()
                                        .child(asset.name.clone()),
                                )
                                .child(render_origin_badge(theme, origin))
                                .when_some(diff_stats, |row, (add, del)| {
                                    row.child(
                                        div()
                                            .flex_shrink_0()
                                            .font(theme.fonts.mono_font.clone())
                                            .font_features(theme.tabular_nums())
                                            .text_size(theme.fonts.micro_label())
                                            .text_color(theme.text_faint)
                                            .child(format!("+{add} -{del}")),
                                    )
                                }),
                        )
                        .child(
                            div()
                                .id(("library-list-meta", ix))
                                .w_full()
                                .min_w(px(0.))
                                .font(theme.fonts.mono_font.clone())
                                .text_size(theme.fonts.micro_label())
                                .text_color(if show_path {
                                    theme.text_muted
                                } else {
                                    theme.text_faint
                                })
                                .when(truncate_meta, |line| line.truncate())
                                .child(meta_line),
                        ),
                ),
        )
        .child(render_asset_quick_actions(
            theme,
            asset,
            ix,
            "list",
            is_remote,
            active_jump_scope,
            None,
            cx,
        ))
}

fn render_media_thumbnail_surface(
    theme: &GpuiTheme,
    asset: &SessionAsset,
    stage_outer_w: f32,
    stage_outer_h: f32,
    thumb_entry: Option<&CachedThumbEntry>,
    is_loading: bool,
    is_remote: bool,
) -> gpui::AnyElement {
    let corner_badge = media_thumbnail_corner_badge(asset);

    if grid_card_supports_lightbox(asset)
        && let Some(image) = thumb_entry.and_then(|e| e.image.clone())
    {
        let (stage_bg, checker_color) = match theme.mode {
            workbench_core::theme::ThemeMode::Dark => (
                gpui::Hsla::from(gpui::rgb(0x202126)),
                gpui::Hsla::from(gpui::rgb(0xffffff)).opacity(0.055),
            ),
            workbench_core::theme::ThemeMode::Light => (
                gpui::Hsla::from(gpui::rgb(0xe8e5de)),
                gpui::Hsla::from(gpui::rgb(0x2a2c30)).opacity(0.065),
            ),
        };
        let stage_inner_w = (stage_outer_w - MEDIA_THUMB_STAGE_PADDING_PX * 2.0).max(1.0);
        let stage_inner_h = (stage_outer_h - MEDIA_THUMB_STAGE_PADDING_PX * 2.0).max(1.0);
        let image_el = if let Some((display_w, display_h)) = thumb_entry
            .and_then(|e| e.natural_width.zip(e.natural_height))
            .and_then(|(w, h)| {
                compute_media_thumb_scale_down_size(w, h, stage_inner_w, stage_inner_h)
            })
        {
            img(image)
                .w(px(display_w))
                .h(px(display_h))
                .max_w_full()
                .max_h_full()
                .object_fit(ObjectFit::Contain)
        } else {
            img(image).size_full().object_fit(ObjectFit::Contain)
        };

        return div()
            .relative()
            .size_full()
            .bg(stage_bg)
            .child(
                div()
                    .absolute()
                    .inset_0()
                    .bg(gpui::checkerboard(checker_color, 8.0)),
            )
            .child(
                div()
                    .relative()
                    .size_full()
                    .p(px(MEDIA_THUMB_STAGE_PADDING_PX))
                    .flex()
                    .items_center()
                    .justify_center()
                    .child(image_el),
            )
            .when_some(corner_badge, |stage, badge| {
                stage.child(render_corner_badge(theme, badge))
            })
            .into_any_element();
    }

    if asset.kind == AssetKind::Html
        && let Some(skeleton) = thumb_entry.and_then(|e| e.html_skeleton.as_ref())
    {
        let (title, preview_lines) = html_skeleton_card_preview(skeleton);
        let display_title = if title.is_empty() {
            asset.name.clone()
        } else {
            title
        };
        let has_preview_lines = !preview_lines.is_empty();
        return div()
            .relative()
            .size_full()
            .bg(theme.inset)
            .p(px(MEDIA_THUMB_STAGE_PADDING_PX))
            .flex()
            .flex_col()
            .child(
                div()
                    .size_full()
                    .rounded(px(5.))
                    .bg(theme.panel)
                    .border_1()
                    .border_color(theme.line)
                    .overflow_hidden()
                    .flex()
                    .flex_col()
                    .child(
                        div()
                            .h(px(16.))
                            .px(px(6.))
                            .bg(theme.subtle_fill())
                            .border_b_1()
                            .border_color(theme.line)
                            .flex_shrink_0()
                            .flex()
                            .items_center()
                            .gap(px(4.))
                            .child(
                                svg()
                                    .path(IconName::Globe.path())
                                    .size(px(10.))
                                    .flex_shrink_0()
                                    .text_color(theme.brand),
                            )
                            .child(
                                div()
                                    .flex_1()
                                    .min_w(px(0.))
                                    .truncate()
                                    .text_size(theme.fonts.engine_badge())
                                    .font_weight(gpui::FontWeight::SEMIBOLD)
                                    .text_color(theme.text)
                                    .child(display_title),
                            ),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_h(px(0.))
                            .px(px(6.))
                            .py(px(5.))
                            .overflow_hidden()
                            .flex()
                            .flex_col()
                            .gap(px(3.))
                            .children(preview_lines.into_iter().enumerate().map(|(i, line)| {
                                div()
                                    .w_full()
                                    .min_w(px(0.))
                                    .truncate()
                                    .text_size(theme.fonts.engine_badge())
                                    .font_weight(if i == 0 {
                                        gpui::FontWeight::MEDIUM
                                    } else {
                                        gpui::FontWeight::NORMAL
                                    })
                                    .text_color(if i == 0 {
                                        theme.text_muted
                                    } else {
                                        theme.text_faint
                                    })
                                    .child(line)
                            }))
                            .when(!has_preview_lines, |body| {
                                body.child(
                                    div()
                                        .text_size(theme.fonts.engine_badge())
                                        .text_color(theme.text_faint)
                                        .truncate()
                                        .child("点击在浏览器打开"),
                                )
                            }),
                    ),
            )
            .when_some(corner_badge, |stage, badge| {
                stage.child(render_corner_badge(theme, badge))
            })
            .into_any_element();
    }

    let (placeholder_icon, placeholder_label) = match asset.kind {
        AssetKind::Image => {
            if is_loading {
                (IconName::Palette, "加载中…")
            } else if is_remote {
                (IconName::Palette, "远端图片")
            } else if thumb_entry.is_some_and(|entry| entry.failed) {
                (IconName::EyeOff, "无法预览")
            } else {
                (IconName::Palette, "图片预览")
            }
        }
        AssetKind::Html => {
            if is_loading {
                (IconName::Globe, "生成快照…")
            } else if is_remote {
                (IconName::Globe, "远端 HTML")
            } else {
                (IconName::Globe, "HTML 页面")
            }
        }
        AssetKind::Video => (IconName::Palette, "视频文件"),
        AssetKind::Audio => (IconName::Palette, "音频文件"),
        _ => (IconName::FileText, "媒体文件"),
    };

    div()
        .relative()
        .size_full()
        .bg(theme.subtle_fill())
        .p(px(MEDIA_THUMB_STAGE_PADDING_PX))
        .flex()
        .items_center()
        .justify_center()
        .child(
            div()
                .px(px(8.))
                .py(px(4.))
                .rounded(px(6.))
                .bg(theme.panel.opacity(0.85))
                .border_1()
                .border_color(theme.line)
                .flex()
                .items_center()
                .gap(px(5.))
                .child(
                    svg()
                        .path(placeholder_icon.path())
                        .size(px(13.))
                        .flex_shrink_0()
                        .text_color(theme.text_faint),
                )
                .child(
                    div()
                        .text_size(theme.fonts.micro_label())
                        .text_color(theme.text_faint)
                        .child(placeholder_label),
                ),
        )
        .when_some(corner_badge, |stage, badge| {
            stage.child(render_corner_badge(theme, badge))
        })
        .into_any_element()
}

fn render_corner_badge(theme: &GpuiTheme, label: String) -> impl IntoElement {
    div()
        .absolute()
        .right(px(5.))
        .bottom(px(5.))
        .px(px(4.))
        .py(px(1.))
        .rounded(px(3.))
        .bg(theme.panel.opacity(0.84))
        .border_1()
        .border_color(theme.line)
        .text_size(theme.fonts.engine_badge())
        .text_color(theme.text_faint)
        .child(label)
}

fn render_origin_badge(theme: &GpuiTheme, origin: AssetOrigin) -> impl IntoElement {
    let (bg, ink) = match origin {
        AssetOrigin::Generated => (theme.good.opacity(0.14), theme.good_ink),
        AssetOrigin::Modified => (theme.brand.opacity(0.16), theme.brand),
        AssetOrigin::Referenced => (theme.hover, theme.text_muted),
    };
    div()
        .px(px(4.))
        .h(px(16.))
        .rounded(px(3.))
        .bg(bg)
        .flex_shrink_0()
        .flex()
        .items_center()
        .child(
            div()
                .text_size(theme.fonts.engine_badge())
                .font_weight(gpui::FontWeight::MEDIUM)
                .text_color(ink)
                .child(origin.label()),
        )
}

#[allow(clippy::too_many_arguments)]
fn render_asset_quick_actions(
    theme: &GpuiTheme,
    asset: &SessionAsset,
    ix: usize,
    scope: &'static str,
    is_remote: bool,
    active_jump_scope: (Option<&str>, Option<&str>),
    grid_lightbox: Option<GridLightboxAction>,
    cx: &mut Context<WorkbenchShell>,
) -> impl IntoElement + use<> {
    let (active_thread_id, active_remote_host_id) = active_jump_scope;
    let jump_source = asset
        .source
        .clone()
        .filter(|src| src.should_show_jump_button(active_thread_id, active_remote_host_id));
    let open_asset = asset.clone();
    let reveal_asset = asset.clone();
    let is_grid = scope == "grid";
    let btn_w = if is_grid { px(20.) } else { px(24.) };
    let btn_h = if is_grid { px(20.) } else { px(22.) };
    let btn_radius = if is_grid { px(4.) } else { px(5.) };
    let icon_size = if is_grid { px(12.) } else { px(13.) };

    div()
        .flex()
        .items_center()
        .gap(px(2.))
        .flex_shrink_0()
        // Action 0: Jump to source conversation & latest reply position (`WO-030`)
        .when_some(jump_source, |row, source| {
            let tip = source.tooltip_text();
            row.child(
                div()
                    .id(SharedString::from(format!("btn-asset-jump-{scope}-{ix}")))
                    .w(btn_w)
                    .h(btn_h)
                    .rounded(btn_radius)
                    .cursor_pointer()
                    .hover(|s| s.bg(theme.hover).text_color(theme.brand))
                    .active(|s| s.bg(theme.active))
                    .flex()
                    .items_center()
                    .justify_center()
                    .tooltip(move |window, cx| Tooltip::new(tip.clone()).build(window, cx))
                    .on_click(cx.listener(move |this, _, window, cx| {
                        cx.stop_propagation();
                        this.jump_to_library_asset_source(source.clone(), window, cx);
                    }))
                    .child(
                        svg()
                            .path(LIBRARY_JUMP_TO_SOURCE_ICON.path())
                            .size(icon_size)
                            .text_color(theme.text_muted),
                    ),
            )
        })
        // Grid-only Action: Built-in lightbox preview (`WO-171`)
        .when_some(grid_lightbox.filter(|_| is_grid), |row, lb_action| {
            row.child(
                div()
                    .id(SharedString::from(format!(
                        "btn-asset-lightbox-{scope}-{ix}"
                    )))
                    .w(btn_w)
                    .h(btn_h)
                    .rounded(btn_radius)
                    .cursor_pointer()
                    .hover(|s| s.bg(theme.hover).text_color(theme.brand))
                    .active(|s| s.bg(theme.active))
                    .flex()
                    .items_center()
                    .justify_center()
                    .tooltip(|window, cx| Tooltip::new("内置灯箱预览").build(window, cx))
                    .on_click(cx.listener(move |this, _, window, cx| {
                        cx.stop_propagation();
                        let sel_key = lb_action.asset.key.clone();
                        lb_action.library_entity.update(cx, |lib, cx| {
                            lib.selected_asset_key = Some(sel_key);
                            cx.notify();
                        });
                        open_library_asset_preview(
                            this,
                            &lb_action.asset,
                            lb_action.cached_image.clone(),
                            &lb_action.library_entity,
                            &lb_action.lightbox_entity,
                            is_remote,
                            lb_action.shell.clone(),
                            window,
                            cx,
                        );
                    }))
                    .child(
                        svg()
                            .path(LIBRARY_LIGHTBOX_PREVIEW_ICON.path())
                            .size(icon_size)
                            .text_color(theme.text_muted),
                    ),
            )
        })
        .when_some(
            asset
                .resolved_path
                .clone()
                .filter(|_| !is_remote && !is_grid),
            |row, path| {
                row.child(
                    div()
                        .id(SharedString::from(format!("btn-asset-copy-{scope}-{ix}")))
                        .w(btn_w)
                        .h(btn_h)
                        .rounded(btn_radius)
                        .cursor_pointer()
                        .hover(|s| s.bg(theme.hover))
                        .flex()
                        .items_center()
                        .justify_center()
                        .tooltip(|window, cx| Tooltip::new("复制完整路径").build(window, cx))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            cx.stop_propagation();
                            cx.write_to_clipboard(gpui::ClipboardItem::new_string(
                                path.display().to_string(),
                            ));
                            this.show_toast(ToastTone::Success, "已复制文件路径", cx);
                        }))
                        .child(
                            svg()
                                .path(IconName::Copy.path())
                                .size(icon_size)
                                .text_color(theme.text_muted),
                        ),
                )
            },
        )
        // List-only Action: Direct open file in OS default app (media grid cards open in OS
        // default app when clicking anywhere outside action buttons, `WO-171`).
        .when(!is_grid, |row| {
            row.child(
                div()
                    .id(SharedString::from(format!("btn-asset-open-{scope}-{ix}")))
                    .tooltip(|window, cx| Tooltip::new("使用系统默认应用打开").build(window, cx))
                    .w(btn_w)
                    .h(btn_h)
                    .rounded(btn_radius)
                    .cursor_pointer()
                    .hover(|s| s.bg(theme.hover).text_color(theme.brand))
                    .active(|s| s.bg(theme.active))
                    .flex()
                    .items_center()
                    .justify_center()
                    .on_click(cx.listener(move |this, _, _, cx| {
                        cx.stop_propagation();
                        open_library_asset_in_os(this, &open_asset, is_remote, cx);
                    }))
                    .child(
                        svg()
                            .path(IconName::ArrowUpRight.path())
                            .size(icon_size)
                            .text_color(theme.text_muted),
                    ),
            )
        })
        // Action: Reveal in OS folder (`explorer /select,<path>` on Windows, `xdg-open <parent>` on Linux)
        .child(
            div()
                .id(SharedString::from(format!("btn-asset-reveal-{scope}-{ix}")))
                .tooltip(|window, cx| Tooltip::new("在文件管理器中显示").build(window, cx))
                .w(btn_w)
                .h(btn_h)
                .rounded(btn_radius)
                .cursor_pointer()
                .hover(|s| s.bg(theme.hover).text_color(theme.brand))
                .active(|s| s.bg(theme.active))
                .flex()
                .items_center()
                .justify_center()
                .on_click(cx.listener(move |this, _, _, cx| {
                    cx.stop_propagation();
                    reveal_library_asset_in_os(this, &reveal_asset, is_remote, cx);
                }))
                .child(
                    svg()
                        .path(IconName::FolderOpen.path())
                        .size(icon_size)
                        .text_color(theme.text_muted),
                ),
        )
}

#[allow(clippy::too_many_arguments)]
fn open_library_asset_preview(
    shell_this: &mut WorkbenchShell,
    asset: &SessionAsset,
    cached_image: Option<Arc<Image>>,
    library_entity: &Entity<LibraryPanelState>,
    lightbox_entity: &Entity<LibraryLightbox>,
    is_remote: bool,
    shell_weak: WeakEntity<WorkbenchShell>,
    window: &mut Window,
    cx: &mut Context<WorkbenchShell>,
) {
    if is_remote || shell_this.store().is_remote_composer_target() {
        if asset.is_workspace_relative() && !asset.is_media() {
            shell_this.open_remote_workspace_file_preview(asset.display_path.clone(), cx);
        } else {
            shell_this.show_toast(ToastTone::Info, REMOTE_FILE_BROWSE_BLOCKED_MESSAGE, cx);
        }
        return;
    }

    let local_root = shell_this.eligible_local_files_root();
    let preview = asset.workspace_preview(local_root.as_deref());
    if !asset.allows_inline_preview() || (asset.is_workspace_relative() && preview.is_none()) {
        shell_this.show_toast(ToastTone::Info, "工作区外文件可通过右侧按钮定位或打开", cx);
        return;
    }
    let local_target = asset.local_disk_media_target(local_root.as_deref(), false);
    match asset.kind {
        AssetKind::Image => {
            let (source, missing_observer) = if let Some(attachment) = &asset.image_attachment {
                (
                    shell_this
                        .original_image_path(&attachment.rel_path)
                        .map(LightboxSource::Attachment),
                    None,
                )
            } else {
                let observer = local_target.as_ref().map(|_| LightboxMissingObserver {
                    asset_key: asset.key.clone(),
                    expected_root: local_root.clone(),
                    expected_thread: shell_this
                        .store()
                        .active_display_thread()
                        .map(|t| t.id.clone()),
                    shell: shell_weak.clone(),
                });
                (local_target.map(LightboxSource::LocalImage), observer)
            };
            lightbox_entity.update(cx, |lb, cx| {
                lb.open_path(
                    asset.name.clone(),
                    asset.display_path.clone(),
                    source,
                    cached_image,
                    None,
                    missing_observer,
                    window,
                    cx,
                );
            });
            cx.notify();
        }
        AssetKind::Video | AssetKind::Audio => {
            if let Some(preview) = preview {
                let missing_key =
                    is_local_disk_backed_media_asset(asset, is_remote).then(|| asset.key.clone());
                FileAction::Play(preview).schedule(
                    shell_this,
                    Some(format!("已调用系统应用打开 {}", asset.name)),
                    None,
                    missing_key,
                    cx,
                );
            }
        }
        AssetKind::Html => {
            let Some(target) = local_target else {
                shell_this.show_toast(ToastTone::Info, "工作区外文件可通过右侧按钮定位或打开", cx);
                return;
            };
            let fallback_skeleton = library_entity
                .read(cx)
                .thumb_cache
                .get(&asset.key)
                .and_then(|e| e.html_skeleton.clone());
            let observer = Some(LightboxMissingObserver {
                asset_key: asset.key.clone(),
                expected_root: local_root.clone(),
                expected_thread: shell_this
                    .store()
                    .active_display_thread()
                    .map(|t| t.id.clone()),
                shell: shell_weak.clone(),
            });
            lightbox_entity.update(cx, |lb, cx| {
                lb.open_path(
                    asset.name.clone(),
                    asset.display_path.clone(),
                    Some(LightboxSource::HtmlSnapshot(target)),
                    cached_image,
                    fallback_skeleton,
                    observer,
                    window,
                    cx,
                );
            });
            cx.notify();
        }
        AssetKind::Code | AssetKind::Document | AssetKind::Other => {
            if let Some(preview) = preview {
                shell_this.open_workspace_file_preview(preview.relative_path, cx);
            } else if let Some(ref p) = asset.resolved_path {
                shell_this.open_artifact_preview(p.to_string_lossy().to_string(), window, cx);
            }
        }
    }
}

fn render_html_detail_view(
    theme: &GpuiTheme,
    asset: &SessionAsset,
    library_entity: &Entity<LibraryPanelState>,
    is_remote: bool,
    shell: WeakEntity<WorkbenchShell>,
    cx: &mut Context<WorkbenchShell>,
) -> impl IntoElement {
    let (snap_image, skeleton, cache_hit, loading, has_entry) = {
        let lib_read = library_entity.read(cx);
        let entry = lib_read.thumb_cache.get(&asset.key);
        (
            entry.and_then(|e| e.image.clone()),
            entry.and_then(|e| e.html_skeleton.clone()),
            entry.is_some_and(|e| e.cache_hit),
            lib_read.in_flight_thumbs.contains(&asset.key),
            entry.is_some(),
        )
    };

    let lib_back = library_entity.clone();
    let lib_refresh = library_entity.clone();
    let refresh_asset = asset.clone();
    let open_path = asset.resolved_path.clone();
    let reveal_path = asset.resolved_path.clone();
    let name_open = asset.name.clone();
    let name_reveal = asset.name.clone();

    div()
        .id("library-html-detail")
        .size_full()
        .flex()
        .flex_col()
        .overflow_hidden()
        .child(
            div()
                .px(px(14.))
                .py(px(10.))
                .border_b_1()
                .border_color(theme.line)
                .bg(theme.panel)
                .flex()
                .items_center()
                .justify_between()
                .gap(px(8.))
                .child(
                    div()
                        .id("btn-html-detail-back")
                        .h(px(26.))
                        .px(px(8.))
                        .rounded(theme.r_control)
                        .bg(theme.inset)
                        .border_1()
                        .border_color(theme.line)
                        .cursor_pointer()
                        .hover(|s| s.bg(theme.hover))
                        .flex()
                        .items_center()
                        .text_size(theme.fonts.meta())
                        .text_color(theme.text_muted)
                        .on_click(cx.listener(move |_, _, _, cx| {
                            lib_back.update(cx, |lib, cx| {
                                lib.html_detail_key = None;
                                cx.notify();
                            });
                            cx.notify();
                        }))
                        .child("← 返回文件库"),
                )
                .when(
                    !is_remote && !asset.is_unc_asset() && !asset.has_parent_dir_escape(),
                    |bar| {
                        let sh = shell.clone();
                        bar.child(
                            div()
                                .id("btn-html-detail-refresh")
                                .h(px(26.))
                                .px(px(8.))
                                .rounded(theme.r_control)
                                .cursor_pointer()
                                .hover(|s| s.bg(theme.hover))
                                .flex()
                                .items_center()
                                .gap(px(4.))
                                .text_size(theme.fonts.meta())
                                .text_color(theme.text_muted)
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    let expected_root = this.eligible_local_files_root();
                                    let Some(target) = refresh_asset
                                        .local_disk_media_target(expected_root.as_deref(), false)
                                    else {
                                        return;
                                    };
                                    let expected_thread = this
                                        .store()
                                        .active_display_thread()
                                        .map(|t| t.id.clone());
                                    lib_refresh.update(cx, |lib, cx| {
                                        lib.schedule_html_snapshot_load(
                                            refresh_asset.key.clone(),
                                            target,
                                            true,
                                            expected_root,
                                            expected_thread,
                                            sh.clone(),
                                            cx,
                                        );
                                    });
                                    cx.notify();
                                }))
                                .child(
                                    svg()
                                        .path(IconName::RotateCcw.path())
                                        .size(px(12.))
                                        .text_color(theme.text_muted),
                                )
                                .child("重截快照"),
                        )
                    },
                ),
        )
        .child(
            div()
                .id("library-html-detail-scroll")
                .flex_1()
                .min_h(px(0.))
                .overflow_y_scroll()
                .px(px(16.))
                .py(px(14.))
                .flex()
                .flex_col()
                .gap(px(10.))
                .child(
                    div()
                        .text_size(px(15.))
                        .font_weight(gpui::FontWeight::SEMIBOLD)
                        .text_color(theme.text)
                        .child(asset.name.clone()),
                )
                .child(
                    div()
                        .font(theme.fonts.mono_font.clone())
                        .text_size(theme.fonts.meta())
                        .text_color(theme.text_faint)
                        .truncate()
                        .child(asset.display_path.clone()),
                )
                .child(
                    div()
                        .w_full()
                        .rounded(px(10.))
                        .bg(theme.inset)
                        .border_1()
                        .border_color(theme.line)
                        .p(px(10.))
                        .flex()
                        .flex_col()
                        .gap(px(10.))
                        .when_some(snap_image, |box_el, image| {
                            box_el.child(
                                img(image)
                                    .w_full()
                                    .h(px(190.))
                                    .rounded(px(6.))
                                    .object_fit(ObjectFit::Contain),
                            )
                        })
                        .when_some(skeleton, |box_el, sk| {
                            box_el
                                .child(
                                    div()
                                        .text_size(theme.fonts.caption())
                                        .font_weight(gpui::FontWeight::SEMIBOLD)
                                        .text_color(theme.text)
                                        .child(sk.title),
                                )
                                .children(sk.lines.into_iter().take(6).map(|line| {
                                    div()
                                        .text_size(theme.fonts.meta())
                                        .text_color(theme.text_muted)
                                        .child(line)
                                }))
                        })
                        .when(!has_entry || loading, |box_el| {
                            box_el.child(
                                div()
                                    .text_size(theme.fonts.meta())
                                    .text_color(theme.text_faint)
                                    .child(if loading {
                                        "正在后台低优先级生成 320×200 静态快照…"
                                    } else {
                                        "无 WebView 静态预览 · 点击下方可在默认浏览器打开完整页面"
                                    }),
                            )
                        }),
                )
                .child(
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap(px(6.))
                        .child(
                            div()
                                .text_size(theme.fonts.micro_label())
                                .text_color(theme.text_faint)
                                .child(if cache_hit {
                                    "静态快照缓存命中（0ms）"
                                } else {
                                    "静态快照缓存（零 WebView）"
                                }),
                        )
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap(px(6.))
                                .when_some(open_path, |row, p| {
                                    row.child(
                                        div()
                                            .id("btn-html-detail-open-os")
                                            .h(px(28.))
                                            .px(px(9.))
                                            .rounded(theme.r_control)
                                            .bg(theme.raised)
                                            .border_1()
                                            .border_color(theme.line_strong)
                                            .cursor_pointer()
                                            .hover(|s| s.bg(theme.hover))
                                            .flex()
                                            .items_center()
                                            .gap(px(4.))
                                            .text_size(theme.fonts.meta())
                                            .text_color(theme.text)
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                FileAction::Open(p.clone()).schedule(
                                                    this,
                                                    Some(format!("已在浏览器打开 {name_open}")),
                                                    None,
                                                    None,
                                                    cx,
                                                );
                                            }))
                                            .child(
                                                svg()
                                                    .path(IconName::ArrowUpRight.path())
                                                    .size(px(12.))
                                                    .text_color(theme.text_muted),
                                            )
                                            .child("直接打开"),
                                    )
                                })
                                .when_some(reveal_path, |row, p| {
                                    row.child(
                                        div()
                                            .id("btn-html-detail-reveal-os")
                                            .h(px(28.))
                                            .px(px(9.))
                                            .rounded(theme.r_control)
                                            .bg(theme.panel)
                                            .border_1()
                                            .border_color(theme.line)
                                            .cursor_pointer()
                                            .hover(|s| s.bg(theme.hover))
                                            .flex()
                                            .items_center()
                                            .gap(px(4.))
                                            .text_size(theme.fonts.meta())
                                            .text_color(theme.text_muted)
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                FileAction::Reveal(p.clone()).schedule(
                                                    this,
                                                    Some(format!("已打开所在位置：{name_reveal}")),
                                                    None,
                                                    None,
                                                    cx,
                                                );
                                            }))
                                            .child(
                                                svg()
                                                    .path(IconName::FolderOpen.path())
                                                    .size(px(12.))
                                                    .text_color(theme.text_muted),
                                            )
                                            .child("所在位置"),
                                    )
                                }),
                        ),
                ),
        )
}

fn render_library_empty_state(
    theme: &GpuiTheme,
    no_assets_at_all: bool,
    has_query: bool,
    filter: LibraryFilter,
    is_remote: bool,
) -> impl IntoElement {
    let title = if no_assets_at_all {
        "当前会话暂无文件资产"
    } else if has_query {
        "未找到匹配的文件资产"
    } else {
        match filter {
            LibraryFilter::All => "当前会话暂无文件资产",
            LibraryFilter::Produced => "暂无已产生的文件",
            LibraryFilter::Referenced => "暂无已引用的文件",
            LibraryFilter::Media => "暂无图片、HTML 或媒体文件",
            LibraryFilter::Files => "暂无文本或代码文件",
        }
    };
    let subtitle = if is_remote {
        "远端会话仅汇总消息与工具记录中的文件引用。"
    } else if no_assets_at_all {
        "会话中新建/修改的代码、文档、HTML 报告、媒体以及 @ 引用的文件都会自动汇集于此。"
    } else if has_query {
        "请调整搜索关键词或切换上方筛选芯片。"
    } else {
        "切换上方筛选芯片可查看其他类别的会话文件。"
    };
    div()
        .id("library-empty-state")
        .w_full()
        .px(px(16.))
        .py(px(28.))
        .rounded(theme.r_shell)
        .bg(theme.inset)
        .border_1()
        .border_color(theme.line)
        .flex()
        .flex_col()
        .items_center()
        .gap(px(6.))
        .child(
            svg()
                .path(IconName::Folder.path())
                .size(px(20.))
                .text_color(theme.text_faint),
        )
        .child(
            div()
                .text_size(theme.fonts.ui_sm())
                .font_weight(gpui::FontWeight::MEDIUM)
                .text_color(theme.text_muted)
                .child(title),
        )
        .child(
            div()
                .text_size(theme.fonts.meta())
                .text_color(theme.text_faint)
                .child(subtitle),
        )
}

fn render_file_preview_pane(
    theme: &GpuiTheme,
    files: &RightPanelFilesState,
    workspace_path: Option<&str>,
    cx: &mut Context<WorkbenchShell>,
) -> impl IntoElement {
    let header_path = files
        .preview
        .as_ref()
        .map(|p| p.doc.relative_path.clone())
        .or_else(|| files.preview_loading_path.clone())
        .unwrap_or_else(|| "文件预览".to_string());
    let badge_label = files.preview.as_ref().map(|p| p.doc.badge_label());
    let size_label = files
        .preview
        .as_ref()
        .map(|p| format_file_size_label(p.doc.total_bytes));
    let can_mention_rel = files
        .preview
        .as_ref()
        .filter(|p| p.doc.is_workspace_relative)
        .map(|p| p.doc.relative_path.clone());
    let is_truncated = files.preview.as_ref().is_some_and(|p| p.doc.truncated);
    let is_markdown = files.preview.as_ref().is_some_and(|p| p.doc.is_markdown());
    let resolved_disk_path = files.preview.as_ref().and_then(|p| {
        if Path::new(&p.doc.relative_path).is_absolute() {
            Some(PathBuf::from(&p.doc.relative_path))
        } else {
            workspace_path.map(|root| PathBuf::from(root).join(&p.doc.relative_path))
        }
    });

    div()
        .id("right-files-preview-pane")
        .w_full()
        .flex_1()
        .min_h(px(0.))
        .rounded(theme.r_shell)
        .bg(theme.raised)
        .border_1()
        .border_color(theme.line)
        .overflow_hidden()
        .flex()
        .flex_col()
        // Preview header bar (`← 返回` single-column navigation + path + @ mention + OS open/reveal)
        .child(
            div()
                .px(px(10.))
                .py(px(7.))
                .border_b_1()
                .border_color(theme.line)
                .bg(theme.panel)
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .gap(px(6.))
                .flex_shrink_0()
                .child(
                    div()
                        .id("btn-close-file-preview")
                        .h(px(26.))
                        .px(px(7.))
                        .rounded(theme.r_control)
                        .bg(theme.inset)
                        .border_1()
                        .border_color(theme.line)
                        .cursor_pointer()
                        .hover(|s| s.bg(theme.hover))
                        .active(|s| s.bg(theme.active))
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(3.))
                        .flex_shrink_0()
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.close_right_file_preview(window, cx);
                        }))
                        .child(
                            div()
                                .text_size(px(theme.typo.caption_size))
                                .font_weight(gpui::FontWeight::MEDIUM)
                                .text_color(theme.text_muted)
                                .child("← 返回"),
                        ),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w(px(0.))
                        .flex()
                        .flex_col()
                        .gap(px(2.))
                        .child(
                            div()
                                .font(theme.fonts.mono_font.clone())
                                .text_size(px(theme.typo.caption_size))
                                .font_weight(gpui::FontWeight::SEMIBOLD)
                                .text_color(theme.text)
                                .truncate()
                                .child(header_path),
                        )
                        .child(
                            div()
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap(px(5.))
                                .when_some(badge_label, |row, label| {
                                    row.child(
                                        div()
                                            .px(px(6.))
                                            .h(px(22.))
                                            .rounded(theme.r_chip)
                                            .bg(theme.inset)
                                            .border_1()
                                            .border_color(theme.line)
                                            .flex()
                                            .items_center()
                                            .child(
                                                div()
                                                    .text_size(theme.fonts.micro_label())
                                                    .font_weight(gpui::FontWeight::MEDIUM)
                                                    .text_color(theme.text_muted)
                                                    .child(label),
                                            ),
                                    )
                                })
                                .when_some(size_label, |row, sz| {
                                    row.child(
                                        div()
                                            .font(theme.fonts.mono_font.clone())
                                            .text_size(theme.fonts.micro_label())
                                            .text_color(theme.text_faint)
                                            .font_features(theme.tabular_nums())
                                            .child(sz),
                                    )
                                })
                                .when(is_markdown, |row| {
                                    row.child(
                                        div()
                                            .text_size(theme.fonts.micro_label())
                                            .text_color(theme.text_faint)
                                            .child("· 支持划词批注"),
                                    )
                                }),
                        ),
                )
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(4.))
                        .flex_shrink_0()
                        .when_some(can_mention_rel, |row, rel| {
                            row.child(
                                div()
                                    .id("btn-preview-mention-path")
                                    .h(px(26.))
                                    .px(px(7.))
                                    .rounded(theme.r_control)
                                    .bg(theme.panel)
                                    .border_1()
                                    .border_color(theme.line_strong)
                                    .cursor_pointer()
                                    .hover(|s| s.bg(theme.hover))
                                    .active(|s| s.bg(theme.active))
                                    .flex()
                                    .items_center()
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        this.insert_file_path_mention_to_composer(
                                            rel.clone(),
                                            window,
                                            cx,
                                        );
                                    }))
                                    .child(
                                        div()
                                            .text_size(theme.fonts.meta())
                                            .font_weight(gpui::FontWeight::MEDIUM)
                                            .text_color(theme.text)
                                            .child("@ 引用"),
                                    ),
                            )
                        })
                        .when_some(resolved_disk_path.clone(), |row, p| {
                            row.child(
                                div()
                                    .id("btn-preview-open-os")
                                    .w(px(24.))
                                    .h(px(24.))
                                    .rounded(theme.r_control)
                                    .cursor_pointer()
                                    .hover(|s| s.bg(theme.hover))
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        FileAction::Open(p.clone())
                                            .schedule(this, None, None, None, cx);
                                    }))
                                    .child(
                                        svg()
                                            .path(IconName::ArrowUpRight.path())
                                            .size(px(12.))
                                            .text_color(theme.text_muted),
                                    ),
                            )
                        })
                        .when_some(resolved_disk_path, |row, p| {
                            row.child(
                                div()
                                    .id("btn-preview-reveal-os")
                                    .w(px(24.))
                                    .h(px(24.))
                                    .rounded(theme.r_control)
                                    .cursor_pointer()
                                    .hover(|s| s.bg(theme.hover))
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        FileAction::Reveal(p.clone())
                                            .schedule(this, None, None, None, cx);
                                    }))
                                    .child(
                                        svg()
                                            .path(IconName::FolderOpen.path())
                                            .size(px(12.))
                                            .text_color(theme.text_muted),
                                    ),
                            )
                        }),
                ),
        )
        // Truncation banner when file exceeds safe 512 KiB preview limit
        .when(is_truncated, |pane| {
            let sig = theme.signal(SignalPriority::Pending);
            pane.child(
                div()
                    .px(px(10.))
                    .py(px(5.))
                    .bg(sig.bg)
                    .border_b_1()
                    .border_color(sig.border)
                    .text_size(px(theme.typo.caption_size))
                    .text_color(sig.ink)
                    .font_features(theme.tabular_nums())
                    .flex_shrink_0()
                    .child("文件超过 512 KiB 上限，仅只读预览前 512 KiB（已安全截断）"),
            )
        })
        // Scrollable preview content body
        .child(
            div()
                .id("right-files-preview-scroll")
                .flex_1()
                .min_h(px(0.))
                .w_full()
                .p(px(12.))
                .overflow_y_scroll()
                .child(if let Some(ref err) = files.preview_error {
                    let err_sig = theme.signal(SignalPriority::Error);
                    div()
                        .p(px(10.))
                        .rounded(theme.r_control)
                        .bg(err_sig.bg)
                        .border_1()
                        .border_color(err_sig.border)
                        .text_size(px(theme.typo.caption_size))
                        .text_color(err_sig.ink)
                        .child(err.clone())
                        .into_any_element()
                } else if files.preview_loading_path.is_some() && files.preview.is_none() {
                    div()
                        .py(px(18.))
                        .text_size(px(theme.typo.caption_size))
                        .text_color(theme.text_muted)
                        .child("正在异步加载只读预览…")
                        .into_any_element()
                } else if let Some(ref cached) = files.preview {
                    match &cached.doc.content {
                        FilePreviewContent::Binary { reason } => div()
                            .w_full()
                            .p(px(14.))
                            .rounded(theme.r_control)
                            .bg(theme.inset)
                            .border_1()
                            .border_color(theme.line)
                            .flex()
                            .flex_col()
                            .items_center()
                            .gap(px(6.))
                            .child(
                                svg()
                                    .path(IconName::ShieldAlert.path())
                                    .size(px(18.))
                                    .text_color(theme.text_faint),
                            )
                            .child(
                                div()
                                    .text_size(px(theme.typo.ui_sm_size))
                                    .font_weight(gpui::FontWeight::MEDIUM)
                                    .text_color(theme.text)
                                    .child("不可预览的二进制文件"),
                            )
                            .child(
                                div()
                                    .text_size(px(theme.typo.caption_size))
                                    .text_color(theme.text_muted)
                                    .child(reason.clone()),
                            )
                            .into_any_element(),
                        FilePreviewContent::Markdown { .. } => {
                            if let Some(ref tv_state) = cached.text_view {
                                div()
                                    .w_full()
                                    .text_size(px(theme.typo.ui_sm_size))
                                    .line_height(px(theme.typo.ui_sm_line_height))
                                    .text_color(theme.text)
                                    .child(
                                        TextView::new(tv_state)
                                            .selectable(true)
                                            .scrollable(false)
                                            .style(theme.markdown_text_view_style())
                                            .inline_code_style(theme.inline_code_text_view_style()),
                                    )
                                    .into_any_element()
                            } else {
                                div().into_any_element()
                            }
                        }
                        FilePreviewContent::Code { .. } | FilePreviewContent::PlainText { .. } => {
                            if let Some(ref tv_state) = cached.text_view {
                                div()
                                    .w_full()
                                    .text_size(px(theme.typo.code_size))
                                    .line_height(px(theme.typo.code_line_height))
                                    .text_color(theme.text)
                                    .child(
                                        TextView::new(tv_state)
                                            .selectable(true)
                                            .scrollable(false)
                                            .style(theme.code_preview_text_view_style())
                                            .inline_code_style(theme.inline_code_text_view_style()),
                                    )
                                    .into_any_element()
                            } else {
                                div().into_any_element()
                            }
                        }
                    }
                } else {
                    div().into_any_element()
                }),
        )
}

fn render_remote_file_browser_section(
    theme: &GpuiTheme,
    files: &RightPanelFilesState,
    remote_host_label: Option<&str>,
    cx: &mut Context<WorkbenchShell>,
) -> impl IntoElement {
    let rf = &files.remote_files;
    let host_badge = format!("@{} · 远端只读", remote_host_label.unwrap_or("远端主机"));
    let breadcrumb = if rf.current_dir.is_empty() {
        "/".to_string()
    } else {
        format!("/{}", rf.current_dir)
    };
    let parent_dir = rf.parent_dir();
    let entries = rf.current_entries();
    let is_loading = rf.loading_dir.is_some();

    let header = div()
        .px(px(10.))
        .py(px(8.))
        .border_b_1()
        .border_color(theme.line)
        .bg(theme.panel)
        .flex()
        .flex_col()
        .gap(px(6.))
        .child(
            div()
                .flex()
                .items_center()
                .justify_between()
                .gap(px(6.))
                .child(
                    div()
                        .px(px(6.))
                        .h(px(20.))
                        .rounded(theme.r_chip)
                        .bg(theme.brand.opacity(0.14))
                        .border_1()
                        .border_color(theme.brand.opacity(0.32))
                        .flex()
                        .items_center()
                        .child(
                            div()
                                .text_size(theme.fonts.micro_label())
                                .font_weight(gpui::FontWeight::SEMIBOLD)
                                .text_color(theme.brand)
                                .child(host_badge),
                        ),
                )
                .child(
                    div()
                        .id("btn-remote-files-refresh")
                        .h(px(22.))
                        .px(px(6.))
                        .rounded(theme.r_control)
                        .cursor_pointer()
                        .hover(|s| s.bg(theme.hover))
                        .active(|s| s.bg(theme.active))
                        .flex()
                        .items_center()
                        .gap(px(4.))
                        .text_size(theme.fonts.micro_label())
                        .text_color(theme.text_muted)
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.refresh_remote_workspace_dir(cx);
                        }))
                        .child(
                            svg()
                                .path(IconName::RotateCcw.path())
                                .size(px(11.))
                                .text_color(theme.text_muted),
                        )
                        .child("刷新"),
                ),
        )
        .child(
            div()
                .flex()
                .items_center()
                .justify_between()
                .gap(px(6.))
                .child(
                    div()
                        .flex_1()
                        .min_w(px(0.))
                        .font(theme.fonts.mono_font.clone())
                        .text_size(theme.fonts.meta())
                        .text_color(theme.text_muted)
                        .truncate()
                        .child(breadcrumb),
                )
                .when_some(parent_dir, |row, parent| {
                    row.child(
                        div()
                            .id("btn-remote-files-parent")
                            .h(px(22.))
                            .px(px(7.))
                            .rounded(theme.r_control)
                            .bg(theme.inset)
                            .border_1()
                            .border_color(theme.line)
                            .cursor_pointer()
                            .hover(|s| s.bg(theme.hover))
                            .active(|s| s.bg(theme.active))
                            .flex()
                            .items_center()
                            .text_size(theme.fonts.micro_label())
                            .text_color(theme.text)
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.load_remote_workspace_dir(parent.clone(), cx);
                            }))
                            .child("↑ 上级"),
                    )
                }),
        );

    let body: gpui::AnyElement = if rf.permission_denied {
        let warn_sig = theme.signal(SignalPriority::Pending);
        div()
            .id("remote-files-permission-denied")
            .p(px(14.))
            .flex()
            .flex_col()
            .items_center()
            .gap(px(6.))
            .child(
                svg()
                    .path(IconName::ShieldAlert.path())
                    .size(px(18.))
                    .text_color(warn_sig.ink),
            )
            .child(
                div()
                    .text_size(theme.fonts.ui_sm())
                    .font_weight(gpui::FontWeight::MEDIUM)
                    .text_color(theme.text)
                    .child(REMOTE_FILES_PERMISSION_DENIED_MESSAGE),
            )
            .child(
                div()
                    .text_size(theme.fonts.meta())
                    .text_color(theme.text_muted)
                    .child("当前配对授权未开启文件只读权限，已安全拦截。"),
            )
            .into_any_element()
    } else if let Some(ref err) = rf.dir_error {
        let err_sig = theme.signal(SignalPriority::Error);
        div()
            .id("remote-files-error")
            .p(px(12.))
            .flex()
            .flex_col()
            .gap(px(8.))
            .child(
                div()
                    .p(px(8.))
                    .rounded(theme.r_control)
                    .bg(err_sig.bg)
                    .border_1()
                    .border_color(err_sig.border)
                    .text_size(theme.fonts.meta())
                    .text_color(err_sig.ink)
                    .child(err.clone()),
            )
            .into_any_element()
    } else if is_loading && entries.is_empty() {
        div()
            .id("remote-files-loading")
            .p(px(14.))
            .text_size(theme.fonts.meta())
            .text_color(theme.text_muted)
            .child("正在加载远端授权工作区目录…")
            .into_any_element()
    } else if entries.is_empty() {
        div()
            .id("remote-files-empty")
            .p(px(14.))
            .text_size(theme.fonts.meta())
            .text_color(theme.text_faint)
            .child("当前远端目录为空")
            .into_any_element()
    } else {
        div()
            .id("remote-files-entry-list")
            .p(px(6.))
            .flex()
            .flex_col()
            .gap(px(2.))
            .children(entries.iter().enumerate().map(|(ix, entry)| {
                let rel = entry.relative_path.clone();
                let is_dir = entry.is_dir;
                let is_selected = rf.selected_file_path.as_deref() == Some(entry.relative_path.as_str());
                let size_text = entry.size_bytes.map(format_file_size_label);
                let icon = if is_dir {
                    IconName::Folder
                } else {
                    AssetKind::from_path(&entry.name).icon_name()
                };
                div()
                    .id(("remote-file-entry", ix))
                    .w_full()
                    .h(px(30.))
                    .px(px(8.))
                    .rounded(theme.r_control)
                    .bg(if is_selected {
                        theme.active
                    } else {
                        theme.panel.opacity(0.0)
                    })
                    .hover(|s| s.bg(theme.hover))
                    .active(|s| s.bg(theme.active))
                    .cursor_pointer()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(px(8.))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        if is_dir {
                            this.load_remote_workspace_dir(rel.clone(), cx);
                        } else {
                            this.open_remote_workspace_file_preview(rel.clone(), cx);
                        }
                    }))
                    .child(
                        div()
                            .flex_1()
                            .min_w(px(0.))
                            .flex()
                            .items_center()
                            .gap(px(6.))
                            .child(
                                svg()
                                    .path(icon.path())
                                    .size(px(13.))
                                    .flex_shrink_0()
                                    .text_color(if is_dir {
                                        theme.brand
                                    } else {
                                        theme.text_muted
                                    }),
                            )
                            .child(
                                div()
                                    .flex_1()
                                    .min_w(px(0.))
                                    .text_size(theme.fonts.caption())
                                    .text_color(theme.text)
                                    .truncate()
                                    .child(entry.name.clone()),
                            ),
                    )
                    .child(
                        div()
                            .flex_shrink_0()
                            .font(theme.fonts.mono_font.clone())
                            .font_features(theme.tabular_nums())
                            .text_size(theme.fonts.micro_label())
                            .text_color(theme.text_faint)
                            .child(if is_dir {
                                "›".to_string()
                            } else {
                                size_text.unwrap_or_default()
                            }),
                    )
            }))
            .into_any_element()
    };

    div()
        .id("right-panel-remote-file-browser")
        .w_full()
        .rounded(theme.r_shell)
        .bg(theme.raised)
        .border_1()
        .border_color(theme.line)
        .overflow_hidden()
        .flex()
        .flex_col()
        .child(header)
        .child(body)
}

fn render_remote_file_preview_pane(
    theme: &GpuiTheme,
    files: &RightPanelFilesState,
    remote_host_label: Option<&str>,
    cx: &mut Context<WorkbenchShell>,
) -> impl IntoElement {
    let rf = &files.remote_files;
    let header_path = files
        .remote_preview
        .as_ref()
        .map(|p| p.doc.relative_path.clone())
        .or_else(|| rf.preview_loading_path.clone())
        .or_else(|| rf.selected_file_path.clone())
        .unwrap_or_else(|| "远端文件预览".to_string());
    let host_badge = format!("@{} · 远端只读", remote_host_label.unwrap_or("远端主机"));
    let badge_label = files.remote_preview.as_ref().map(|p| p.doc.badge_label());
    let size_label = files
        .remote_preview
        .as_ref()
        .map(|p| format_file_size_label(p.doc.total_bytes));
    let can_mention_rel = files
        .remote_preview
        .as_ref()
        .filter(|p| p.doc.is_workspace_relative)
        .map(|p| p.doc.relative_path.clone());
    let is_truncated = files
        .remote_preview
        .as_ref()
        .is_some_and(|p| p.doc.truncated);

    div()
        .id("right-remote-files-preview-pane")
        .w_full()
        .flex_1()
        .min_h(px(0.))
        .rounded(theme.r_shell)
        .bg(theme.raised)
        .border_1()
        .border_color(theme.line)
        .overflow_hidden()
        .flex()
        .flex_col()
        .child(
            div()
                .px(px(10.))
                .py(px(7.))
                .border_b_1()
                .border_color(theme.line)
                .bg(theme.panel)
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .gap(px(6.))
                .flex_shrink_0()
                .child(
                    div()
                        .id("btn-close-remote-file-preview")
                        .h(px(26.))
                        .px(px(7.))
                        .rounded(theme.r_control)
                        .bg(theme.inset)
                        .border_1()
                        .border_color(theme.line)
                        .cursor_pointer()
                        .hover(|s| s.bg(theme.hover))
                        .active(|s| s.bg(theme.active))
                        .flex()
                        .items_center()
                        .flex_shrink_0()
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.close_remote_file_preview(window, cx);
                        }))
                        .child(
                            div()
                                .text_size(px(theme.typo.caption_size))
                                .font_weight(gpui::FontWeight::MEDIUM)
                                .text_color(theme.text_muted)
                                .child("← 返回"),
                        ),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w(px(0.))
                        .flex()
                        .flex_col()
                        .gap(px(2.))
                        .child(
                            div()
                                .font(theme.fonts.mono_font.clone())
                                .text_size(px(theme.typo.caption_size))
                                .font_weight(gpui::FontWeight::SEMIBOLD)
                                .text_color(theme.text)
                                .truncate()
                                .child(header_path),
                        )
                        .child(
                            div()
                                .flex()
                                .flex_wrap()
                                .items_center()
                                .gap(px(5.))
                                .child(
                                    div()
                                        .px(px(6.))
                                        .h(px(20.))
                                        .rounded(theme.r_chip)
                                        .bg(theme.brand.opacity(0.14))
                                        .border_1()
                                        .border_color(theme.brand.opacity(0.32))
                                        .flex()
                                        .items_center()
                                        .child(
                                            div()
                                                .text_size(theme.fonts.micro_label())
                                                .font_weight(gpui::FontWeight::SEMIBOLD)
                                                .text_color(theme.brand)
                                                .child(host_badge),
                                        ),
                                )
                                .when_some(badge_label, |row, label| {
                                    row.child(
                                        div()
                                            .px(px(6.))
                                            .h(px(20.))
                                            .rounded(theme.r_chip)
                                            .bg(theme.inset)
                                            .border_1()
                                            .border_color(theme.line)
                                            .flex()
                                            .items_center()
                                            .child(
                                                div()
                                                    .text_size(theme.fonts.micro_label())
                                                    .text_color(theme.text_muted)
                                                    .child(label),
                                            ),
                                    )
                                })
                                .when_some(size_label, |row, sz| {
                                    row.child(
                                        div()
                                            .font(theme.fonts.mono_font.clone())
                                            .text_size(theme.fonts.micro_label())
                                            .text_color(theme.text_faint)
                                            .font_features(theme.tabular_nums())
                                            .child(sz),
                                    )
                                }),
                        ),
                )
                .when_some(can_mention_rel, |bar, rel| {
                    bar.child(
                        div()
                            .id("btn-remote-preview-mention-path")
                            .h(px(26.))
                            .px(px(7.))
                            .rounded(theme.r_control)
                            .bg(theme.panel)
                            .border_1()
                            .border_color(theme.line_strong)
                            .cursor_pointer()
                            .hover(|s| s.bg(theme.hover))
                            .active(|s| s.bg(theme.active))
                            .flex()
                            .items_center()
                            .flex_shrink_0()
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.insert_file_path_mention_to_composer(rel.clone(), window, cx);
                            }))
                            .child(
                                div()
                                    .text_size(theme.fonts.meta())
                                    .font_weight(gpui::FontWeight::MEDIUM)
                                    .text_color(theme.text)
                                    .child("@ 引用"),
                            ),
                    )
                }),
        )
        .when(is_truncated, |pane| {
            let sig = theme.signal(SignalPriority::Pending);
            pane.child(
                div()
                    .px(px(10.))
                    .py(px(5.))
                    .bg(sig.bg)
                    .border_b_1()
                    .border_color(sig.border)
                    .text_size(px(theme.typo.caption_size))
                    .text_color(sig.ink)
                    .font_features(theme.tabular_nums())
                    .flex_shrink_0()
                    .child("远端文件超过只读预览上限，已安全截断展示前段内容"),
            )
        })
        .child(
            div()
                .id("right-remote-files-preview-scroll")
                .flex_1()
                .min_h(px(0.))
                .w_full()
                .p(px(12.))
                .overflow_y_scroll()
                .child(if let Some(ref err) = rf.preview_error {
                    let err_sig = theme.signal(SignalPriority::Error);
                    div()
                        .p(px(10.))
                        .rounded(theme.r_control)
                        .bg(err_sig.bg)
                        .border_1()
                        .border_color(err_sig.border)
                        .text_size(px(theme.typo.caption_size))
                        .text_color(err_sig.ink)
                        .child(err.clone())
                        .into_any_element()
                } else if rf.preview_loading_path.is_some() && files.remote_preview.is_none() {
                    div()
                        .py(px(18.))
                        .text_size(px(theme.typo.caption_size))
                        .text_color(theme.text_muted)
                        .child("正在从远端主机加载只读预览…")
                        .into_any_element()
                } else if let Some(ref cached) = files.remote_preview {
                    match &cached.doc.content {
                        FilePreviewContent::Binary { reason } => div()
                            .w_full()
                            .p(px(14.))
                            .rounded(theme.r_control)
                            .bg(theme.inset)
                            .border_1()
                            .border_color(theme.line)
                            .flex()
                            .flex_col()
                            .items_center()
                            .gap(px(6.))
                            .child(
                                svg()
                                    .path(IconName::ShieldAlert.path())
                                    .size(px(18.))
                                    .text_color(theme.text_faint),
                            )
                            .child(
                                div()
                                    .text_size(px(theme.typo.ui_sm_size))
                                    .font_weight(gpui::FontWeight::MEDIUM)
                                    .text_color(theme.text)
                                    .child("不可预览的远端二进制文件"),
                            )
                            .child(
                                div()
                                    .text_size(px(theme.typo.caption_size))
                                    .text_color(theme.text_muted)
                                    .child(reason.clone()),
                            )
                            .into_any_element(),
                        FilePreviewContent::Markdown { .. } => {
                            if let Some(ref tv_state) = cached.text_view {
                                div()
                                    .w_full()
                                    .text_size(px(theme.typo.ui_sm_size))
                                    .line_height(px(theme.typo.ui_sm_line_height))
                                    .text_color(theme.text)
                                    .child(
                                        TextView::new(tv_state)
                                            .selectable(true)
                                            .scrollable(false)
                                            .style(theme.markdown_text_view_style())
                                            .inline_code_style(theme.inline_code_text_view_style()),
                                    )
                                    .into_any_element()
                            } else {
                                div().into_any_element()
                            }
                        }
                        FilePreviewContent::Code { .. } | FilePreviewContent::PlainText { .. } => {
                            if let Some(ref tv_state) = cached.text_view {
                                div()
                                    .w_full()
                                    .text_size(px(theme.typo.code_size))
                                    .line_height(px(theme.typo.code_line_height))
                                    .text_color(theme.text)
                                    .child(
                                        TextView::new(tv_state)
                                            .selectable(true)
                                            .scrollable(false)
                                            .style(theme.code_preview_text_view_style())
                                            .inline_code_style(theme.inline_code_text_view_style()),
                                    )
                                    .into_any_element()
                            } else {
                                div().into_any_element()
                            }
                        }
                    }
                } else {
                    div().into_any_element()
                }),
        )
}

fn render_remote_blocked_state(
    theme: &GpuiTheme,
    remote_host_label: Option<&str>,
) -> impl IntoElement {
    let warn_sig = theme.signal(SignalPriority::Pending);
    div()
        .id("right-files-remote-blocked")
        .w_full()
        .p(px(16.))
        .rounded(theme.r_shell)
        .bg(theme.inset)
        .border_1()
        .border_color(warn_sig.border)
        .flex()
        .flex_col()
        .items_center()
        .gap(px(8.))
        .child(
            svg()
                .path(IconName::ShieldAlert.path())
                .size(px(20.))
                .text_color(warn_sig.ink),
        )
        .child(
            div()
                .text_size(px(theme.typo.ui_sm_size))
                .font_weight(gpui::FontWeight::SEMIBOLD)
                .text_color(theme.text)
                .child(REMOTE_FILE_BROWSE_BLOCKED_MESSAGE),
        )
        .child(
            div()
                .text_size(px(theme.typo.caption_size))
                .text_color(theme.text_muted)
                .child(match remote_host_label {
                    Some(host) => format!(
                        "当前处于远端主机（{host}）会话，已硬禁用跨机文件树浏览与文件读取。"
                    ),
                    None => "当前处于远端主机会话，已硬禁用跨机文件树浏览与文件读取。".to_string(),
                }),
        )
}

fn render_no_workspace_state(theme: &GpuiTheme) -> impl IntoElement {
    div()
        .id("right-files-no-workspace")
        .w_full()
        .p(px(18.))
        .rounded(theme.r_shell)
        .bg(theme.inset)
        .border_1()
        .border_color(theme.line)
        .flex()
        .flex_col()
        .items_center()
        .gap(px(6.))
        .child(
            svg()
                .path(IconName::Folder.path())
                .size(px(18.))
                .text_color(theme.text_faint),
        )
        .child(
            div()
                .text_size(px(theme.typo.ui_sm_size))
                .font_weight(gpui::FontWeight::MEDIUM)
                .text_color(theme.text)
                .child("尚未选择本机工作区"),
        )
        .child(
            div()
                .text_size(px(theme.typo.caption_size))
                .text_color(theme.text_muted)
                .child("在左侧「项目」打开本地目录后，会话文件资产将自动汇集于此。"),
        )
}

/// Verifies V3-17 headless GPUI behavior inside the process's single `gpui_platform::headless()`
/// session (Windows `gpui-pre-platform` cannot restart a second headless event loop after `cx.quit()`):
/// - `gpui-component` `syntect` feature installs the default code-block highlighter on `TextView`;
/// - Markdown Artifact preview reuses V3-11 `RangeHighlight` & `reveal_range`;
/// - Code file preview creates a `TextViewState` backed by a `syntect` fenced block;
/// - Thread switch, workspace switch, and remote-session switch all release cached `Entity<TextViewState>`.
#[cfg(test)]
pub(crate) fn verify_v3_17_headless_preview_and_cache_eviction(cx: &mut App) {
    use crate::theme::FontConfig;
    use workbench_core::model::{DEFAULT_MAX_FILE_PREVIEW_BYTES, read_workspace_file_preview};
    use workbench_core::theme::ThemeMode;

    assert!(
        gpui_base::TextViewDefaults::global(cx).has_code_block_highlighter(),
        "gpui-component `syntect` feature must install default code block highlighter"
    );

    let unique = format!(
        "wb-v3-17-app-evict-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos()
    );
    let root_a = std::env::temp_dir().join(format!("{unique}-a"));
    let root_b = std::env::temp_dir().join(format!("{unique}-b"));
    std::fs::create_dir_all(&root_a).unwrap();
    std::fs::create_dir_all(&root_b).unwrap();
    let md_body = "# Plan\n\nHello **V3-17** artifact.\n";
    std::fs::write(root_a.join("plan.md"), md_body).unwrap();
    std::fs::write(root_a.join("lib.rs"), "pub fn answer() -> u32 { 42 }\n").unwrap();

    let md_doc = read_workspace_file_preview(&root_a, "plan.md", DEFAULT_MAX_FILE_PREVIEW_BYTES)
        .expect("load markdown preview doc");
    let rs_doc = read_workspace_file_preview(&root_a, "lib.rs", DEFAULT_MAX_FILE_PREVIEW_BYTES)
        .expect("load rust preview doc");

    let theme = GpuiTheme::new(ThemeMode::Dark, FontConfig::detect(cx));
    let mut state = RightPanelFilesState::new(cx);
    state.workspace_root = Some(root_a.to_string_lossy().to_string());

    // 1. Markdown Artifact preview reuses V3-11 RangeHighlight & reveal_range.
    let mut md_cached = CachedFilePreview::from_document(md_doc.clone(), cx);
    assert!(md_cached.text_view.is_some());
    let ann = DraftAnnotation::new(
        "ann-art-1",
        md_cached.annotation_target_id(),
        0.."# Plan".len(),
        "# Plan",
        "补充里程碑说明",
    );
    md_cached.sync_range_highlights(
        None,
        std::slice::from_ref(&ann),
        Some("ann-art-1"),
        &theme,
        cx,
    );
    assert_eq!(md_cached.applied_highlight_sig.len(), 1);
    assert!(md_cached.reveal_source_range(ann.primary_range(), cx));

    // 2. Code file preview creates TextViewState backed by syntect fenced block.
    let rs_cached = CachedFilePreview::from_document(rs_doc, cx);
    assert!(rs_cached.text_view.is_some());

    state.preview = Some(md_cached);
    assert!(state.has_preview_text_view());

    // 3. Switching threads immediately evicts preview `Entity<TextViewState>`.
    let pending = state.reveal_requests.start("dist");
    state.loading_dirs.insert("dist".into());
    state.loading_dirs.insert("manual".into());
    state.evict_preview_on_thread_switch();
    assert!(!state.loading_dirs.contains("dist"));
    assert!(state.loading_dirs.contains("manual"));
    assert!(
        !state
            .reveal_requests
            .finish(pending, "dist", Some("t"), Some("t"))
    );
    assert!(!state.has_preview_text_view());
    assert!(state.preview.is_none());

    // 4. Switching workspace releases both tree listings and preview `Entity<TextViewState>`.
    state.loaded_dirs.insert(
        String::new(),
        WorkspaceDirListing {
            dir_relative_path: String::new(),
            entries: Vec::new(),
            skipped_ignored_dirs: 0,
            truncated: false,
        },
    );
    state.preview = Some(CachedFilePreview::from_document(md_doc.clone(), cx));
    assert!(state.has_preview_text_view());
    assert!(state.has_loaded_tree_data());

    state.reset_for_workspace_or_remote(Some(root_b.to_string_lossy().to_string()), cx);
    assert!(!state.has_preview_text_view());
    assert!(!state.has_loaded_tree_data());

    // 5. Activating remote session clears root & preview `Entity<TextViewState>`.
    state.preview = Some(CachedFilePreview::from_document(md_doc, cx));
    state.reset_for_workspace_or_remote(None, cx);
    assert_eq!(state.workspace_root, None);
    assert!(!state.has_preview_text_view());
    assert!(!state.has_loaded_tree_data());

    let _ = std::fs::remove_dir_all(&root_a);
    let _ = std::fs::remove_dir_all(&root_b);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::right_panel::RightPanelViewTab;
    use workbench_core::layout::{LayoutState, WindowChromeMode};
    use workbench_core::model::{ToolCallRecord, ToolStatus, WorkbenchStore};

    #[test]
    fn wo039_git_groups_keep_both_columns_and_literal_paths() {
        let rows = parse_status("MM src/a b.rs\0UU 冲突\0?? -x\0 D old\0A  new\0").unwrap();
        assert_eq!(rows.len(), 6);
        assert_eq!(rows[0].group, GitGroup::Conflict);
        assert_eq!(rows.iter().filter(|r| r.path == "src/a b.rs").count(), 2);
        assert_eq!(rows.last().unwrap().group, GitGroup::Untracked);
        assert!(parse_status("?? ../outside\0").is_err());
    }

    #[test]
    fn v3_17_remote_session_hard_disables_file_tree_and_three_tabs_preserve_zero_width_jitter() {
        assert_eq!(
            RightPanelFilesState::eligible_local_root(true, Some("D:/Projects/demo")),
            None
        );
        assert_eq!(
            RightPanelFilesState::eligible_local_root(false, Some("   ")),
            None
        );
        assert_eq!(
            RightPanelFilesState::eligible_local_root(false, Some("D:/Projects/demo")),
            Some("D:/Projects/demo".to_string())
        );

        assert!(RightPanelFilesState::is_placeholder_id("__wb_lazy__:src"));
        assert!(RightPanelFilesState::is_placeholder_id("__wb_empty__:docs"));
        assert!(!RightPanelFilesState::is_placeholder_id("src/main.rs"));

        assert_eq!(RightPanelViewTab::Review.index(), 0);
        assert_eq!(RightPanelViewTab::Changes, RightPanelViewTab::Review);
        assert_eq!(RightPanelViewTab::Files.index(), 1);
        assert_eq!(RightPanelViewTab::Session.index(), 2);
        assert_eq!(RightPanelViewTab::Scratchpad.index(), 3);
        assert_eq!(RightPanelViewTab::Review.label(), "审阅");
        assert_eq!(RightPanelViewTab::Files.label(), "文件");
        assert_eq!(RightPanelViewTab::Session.label(), "会话");
        assert_eq!(RightPanelViewTab::Scratchpad.label(), "草稿纸");

        let mut layout = LayoutState::new(WindowChromeMode::Custom);
        layout.set_right_panel_width(360.0, 1440.0);
        let m_session = layout.metrics(1440.0, 860.0);
        assert_eq!(m_session.right_panel_width, 360.0);
        assert!(m_session.right_panel_width >= 360.0);
        layout.set_right_panel_tab(RightPanelViewTab::Scratchpad);
        assert_eq!(layout.metrics(1440.0, 860.0).right_panel_width, 360.0);
    }

    #[test]
    fn wo051_html_snapshot_cache_key_changes_with_path_mtime_and_len() {
        let p1 = Path::new("/tmp/reports/v7-preview.html");
        let p2 = Path::new("/tmp/reports/other.html");
        let k_base = html_snapshot_cache_key(p1, 1_700_000_000, 123, 4096);
        assert_eq!(k_base.len(), 32);
        assert_eq!(
            k_base,
            html_snapshot_cache_key(p1, 1_700_000_000, 123, 4096)
        );
        assert_ne!(
            k_base,
            html_snapshot_cache_key(p1, 1_700_000_001, 123, 4096)
        );
        assert_ne!(
            k_base,
            html_snapshot_cache_key(p1, 1_700_000_000, 123, 4097)
        );
        assert_ne!(
            k_base,
            html_snapshot_cache_key(p2, 1_700_000_000, 123, 4096)
        );
        let cache_file =
            html_snapshot_cache_path(Path::new("/cache/thumbs"), p1, 1_700_000_000, 123, 4096);
        assert!(cache_file.to_string_lossy().ends_with(".png"));
    }

    #[test]
    fn wo_072_finder_reveals_the_file_as_one_argument() {
        let file = "/Users/dev/My Reports/预算,2026.html";
        let (bin, args) = build_reveal_command_spec(Path::new(file), RevealPlatform::MacOs);
        assert_eq!(bin, "open");
        assert_eq!(args, vec!["-R", file]);
    }

    #[test]
    fn wo051_reveal_command_spec_matches_windows_and_linux_conventions() {
        let (win_bin, win_args) =
            build_reveal_command_spec(Path::new("C:/Work/reports/preview.html"), RevealPlatform::Windows);
        assert_eq!(win_bin, "explorer.exe");
        assert_eq!(win_args, vec![r"/select,C:\Work\reports\preview.html"]);

        let (lin_bin, lin_args) =
            build_reveal_command_spec(Path::new("/home/dev/reports/preview.html"), RevealPlatform::Xdg);
        assert_eq!(lin_bin, "xdg-open");
        assert_eq!(lin_args, vec!["/home/dev/reports"]);
    }

    #[test]
    fn wo_143_stale_reveal_cannot_finish_a_newer_load_of_the_same_directory() {
        let mut requests = TreeRevealRequests::default();
        let a = requests.start("dist");
        assert_eq!(requests.invalidate().as_deref(), Some("dist"));
        let b = requests.start("dist");
        assert!(!requests.finish(a, "dist", Some("t"), Some("t")));
        assert!(requests.finish(b, "dist", Some("t"), Some("t")));
        assert!(!requests.finish(a, "dist", Some("t"), Some("t")));
        assert!(requests.invalidate().is_none());
    }

    #[test]
    fn wo_143_same_workspace_thread_switch_rejects_pending_reveal() {
        let mut requests = TreeRevealRequests::default();
        let old = requests.start("src");
        assert!(!requests.finish(old, "src", Some("first"), Some("second")));
        assert_eq!(requests.invalidate().as_deref(), Some("src"));
        let next = requests.start("src");
        assert!(!requests.finish(old, "src", Some("first"), Some("first")));
        assert!(requests.finish(next, "src", Some("second"), Some("second")));
    }

    #[test]
    fn wo_143_refresh_restarts_only_the_selected_workspace_reveal() {
        let target = "dist/android/app.apk";
        let link = LocalFileLink::parse(target).unwrap();
        let file = FileReveal::from_link(link, Some("C:/repo")).unwrap();
        assert_eq!(file.workspace_target(Some(target)), Some(target));
        assert_eq!(file.workspace_target(Some("src/other.rs")), None);
        assert_eq!(file.workspace_target(None), None);
        let outside = LocalFileLink::parse("file:///C:/other/app.apk").unwrap();
        let file = FileReveal::from_link(outside, Some("C:/repo")).unwrap();
        assert_eq!(file.workspace_target(Some(&file.asset.display_path)), None);
        let mut requests = TreeRevealRequests::default();
        let old = requests.start("dist");
        requests.invalidate();
        let refreshed = requests.start("");
        assert!(!requests.finish(old, "dist", None, None));
        assert!(requests.finish(refreshed, "", None, None));
    }

    #[test]
    fn wo_143_late_refresh_realigns_the_target_until_the_user_scrolls() {
        for user_scrolled in [false, true] {
            let mut requests = TreeRevealRequests::default();
            let generation = requests.start("");
            requests.track_refresh_dirs(&["aaa-large".into(), "zzz".into()]);
            assert!(requests.finish(generation, "", Some("t"), Some("t")));
            let mut rows = vec!["aaa-large", "dist", "dist/android", "dist/android/app.apk"];
            let index = |rows: &[&str]| rows.iter().position(|p| *p == "dist/android/app.apk");
            assert_eq!(requests.scroll_index(index(&rows)), Some(3));
            assert!(requests.finish_refresh_dir(generation, "zzz"));
            assert_eq!(requests.scroll_index(index(&rows)), None);
            assert!(!requests.finish_refresh_dir(generation.wrapping_sub(1), "aaa-large"));
            if user_scrolled {
                requests.cancel_scroll();
            }
            rows.splice(1..1, std::iter::repeat_n("aaa-large/entry", 300));
            let adjusted = if requests.finish_refresh_dir(generation, "aaa-large") {
                requests.scroll_index(index(&rows))
            } else {
                None
            };
            assert_eq!(adjusted, (!user_scrolled).then_some(303));
            assert!(requests.scroll.is_none());
            assert!(!requests.finish_refresh_dir(generation, "aaa-large"));
        }
    }

    #[test]
    fn wo_143_external_png_and_unc_are_not_thumb_candidates() {
        let links = extract_explicit_file_paths(
            "[图片](file:///C:/outside/private.png) [共享](file://server/share/x.png) [项目](img/local.png)",
        );
        assert_eq!(
            links,
            [
                "C:/outside/private.png",
                "//server/share/x.png",
                "img/local.png"
            ]
        );
        let mut assets: Vec<_> = links
            .iter()
            .map(|p| SessionAsset::referenced(p, Some("C:/repo"), false).unwrap())
            .collect();
        assets.push(SessionAsset::referenced("../private.png", Some("C:/repo"), false).unwrap());
        #[cfg(windows)]
        assets.push(
            SessionAsset::referenced(r"\\?\UNC\server\share\img.png", Some("C:/repo"), false)
                .unwrap(),
        );
        // WO-179: local non-UNC absolute images (`C:/outside/private.png`) and workspace images
        // (`img/local.png`) enter the thumbnail grid, while UNC shares and `..` traversal stay in
        // compact list rows and are strictly excluded from thumbnail prefetching.
        let layout = partition_library_assets(&assets, LibraryFilter::Media, "");
        assert_eq!(layout.media_grid.len(), 2);
        assert_eq!(layout.file_list.len(), assets.len() - 2);
        let grid_keys: Vec<&str> = layout.media_grid.iter().map(|a| a.key.as_str()).collect();
        assert_eq!(grid_keys, ["c:/outside/private.png", "img/local.png"]);

        // Verify the scheduler also rejects UNC & parent-traversal independently of view mode.
        let all: Vec<_> = assets.iter().collect();
        let plan = plan_media_thumb_prefetch(
            &all,
            0,
            &BTreeSet::new(),
            &BTreeSet::new(),
            0,
            false,
            Some("C:/repo"),
        );
        assert_eq!(plan.local_images.len(), 2);
        assert_eq!(plan.local_images[0].0, "c:/outside/private.png");
        assert_eq!(
            plan.local_images[0].1,
            MediaDiskProbeTarget::LocalAbsolute(PathBuf::from("C:/outside/private.png"))
        );
        assert_eq!(plan.local_images[1].0, "img/local.png");
        assert_eq!(
            plan.local_images[1].1,
            MediaDiskProbeTarget::Workspace(WorkspacePreview {
                root: PathBuf::from("C:/repo"),
                relative_path: "img/local.png".into(),
            })
        );
    }

    #[test]
    fn wo_143_external_html_and_media_offer_only_explicit_os_actions() {
        for name in ["audio.mp3", "movie.mp4", "app.apk", "plain.md"] {
            let link = LocalFileLink::parse(&format!("file:///C:/outside/{name}")).unwrap();
            let asset = FileReveal::from_link(link, Some("C:/repo")).unwrap().asset;
            assert!(!asset.allows_inline_preview(), "{name}");
            assert!(asset.workspace_preview(Some("C:/repo")).is_none(), "{name}");
        }
        // WO-179: external local non-UNC Image and HTML support safe inline thumbnail/lightbox
        // preview while remaining non-workspace paths (`workspace_preview == None`).
        for name in ["report.html", "secret.png"] {
            let link = LocalFileLink::parse(&format!("file:///C:/outside/{name}")).unwrap();
            let asset = FileReveal::from_link(link, Some("C:/repo")).unwrap().asset;
            assert!(asset.allows_inline_preview(), "{name}");
            assert!(asset.workspace_preview(Some("C:/repo")).is_none(), "{name}");
            assert!(
                asset
                    .local_disk_media_target(Some("C:/repo"), false)
                    .is_some(),
                "{name}"
            );
        }
        // UNC paths remain strictly blocked from inline preview and local disk targets.
        for unc in ["file://server/share/report.html", "file://server/share/secret.png"] {
            let link = LocalFileLink::parse(unc).unwrap();
            let asset = FileReveal::from_link(link, Some("C:/repo")).unwrap().asset;
            assert!(!asset.allows_inline_preview(), "{unc}");
            assert!(asset.workspace_preview(Some("C:/repo")).is_none(), "{unc}");
            assert!(
                asset
                    .local_disk_media_target(Some("C:/repo"), false)
                    .is_none(),
                "{unc}"
            );
        }
        let report = SessionAsset::referenced("reports/out.html", Some("C:/repo"), false).unwrap();
        assert!(report.workspace_preview(Some("C:/repo")).is_some());
        assert!(report.workspace_preview(None).is_none());
        assert!(report.workspace_preview(Some("C:/other")).is_none());
        let artifact =
            SessionAsset::referenced("C:/home/.gemini/antigravity/brain/id/plan.md", None, false)
                .unwrap();
        assert!(artifact.allows_inline_preview());
        assert!(artifact.workspace_preview(Some("C:/repo")).is_none());
    }

    #[test]
    fn wo_143_canonical_preview_rejects_symlink_escape_for_image_and_html() {
        let base = std::env::temp_dir().join(format!(
            "p4d-wo143-preview-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let root = base.join("workspace");
        let outside = base.join("outside");
        let link = root.join("linked");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::create_dir(&outside).unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(&outside, &link).unwrap();
        #[cfg(windows)]
        assert!(
            std::process::Command::new("cmd")
                .args(["/C", "mklink", "/J"])
                .arg(&link)
                .arg(&outside)
                .status()
                .unwrap()
                .success()
        );
        for file in ["image.png", "index.html"] {
            std::fs::write(root.join(file), b"local").unwrap();
            std::fs::write(outside.join(file), b"private").unwrap();
            let local = SessionAsset::referenced(file, root.to_str(), false).unwrap();
            let escaped =
                SessionAsset::referenced(&format!("linked/{file}"), root.to_str(), false).unwrap();
            assert_eq!(
                local
                    .workspace_preview(root.to_str())
                    .unwrap()
                    .resolve_blocking(),
                Some(root.join(file).canonicalize().unwrap())
            );
            assert_eq!(
                escaped
                    .workspace_preview(root.to_str())
                    .unwrap()
                    .resolve_blocking(),
                None
            );
        }
        #[cfg(unix)]
        std::fs::remove_file(link).unwrap();
        #[cfg(windows)]
        std::fs::remove_dir(link).unwrap();
        std::fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn wo_143_pinned_actions_use_the_clicked_file_even_on_key_collision() {
        let link = LocalFileLink::parse("file:///C:/Outside/Report.HTML#L20").unwrap();
        let clicked = FileReveal::from_link(link, Some("C:/repo")).unwrap();
        let mut other =
            SessionAsset::referenced("C:/outside/report.html", Some("C:/repo"), false).unwrap();
        other.origin = AssetOrigin::Generated;
        assert_eq!(clicked.asset.key, other.key);
        let pinned = clicked.with_metadata(&other);
        assert_eq!(pinned.asset.name, "Report.HTML");
        assert_eq!(pinned.asset.display_path, "C:/Outside/Report.HTML");
        assert_eq!(
            pinned.asset.resolved_path.as_deref().unwrap().to_str(),
            Some("C:/Outside/Report.HTML")
        );
        assert_eq!(pinned.lines, Some(20..=20));
        assert_eq!(pinned.asset.origin, AssetOrigin::Generated);
        assert!(pinned.asset.workspace_preview(Some("C:/repo")).is_none());
        assert!(pinned.asset.allows_inline_preview());

        // Non-media external file on key collision still never steals inline preview authorization.
        let md_link = LocalFileLink::parse("file:///C:/Outside/Notes.MD#L5").unwrap();
        let md_clicked = FileReveal::from_link(md_link, Some("C:/repo")).unwrap();
        let mut md_other =
            SessionAsset::referenced("C:/outside/notes.md", Some("C:/repo"), false).unwrap();
        md_other.origin = AssetOrigin::Generated;
        let md_pinned = md_clicked.with_metadata(&md_other);
        assert!(!md_pinned.asset.allows_inline_preview());
    }

    #[test]
    fn wo_143_explicit_links_keep_absolute_paths_and_decode_apk_names() {
        assert_eq!(
            extract_explicit_file_paths(
                "[包](file:///C:/dist/%E6%B5%8B%E8%AF%95%20app.apk#L10) \
                 <file:///tmp/app%23debug.apk> [APK](dist/android/debug.apk) \
                 [web](https://example.org/other.apk) `debug.apk`"
            ),
            [
                "C:/dist/测试 app.apk",
                "/tmp/app#debug.apk",
                "dist/android/debug.apk",
                "debug.apk"
            ]
        );
        assert_eq!(
            extract_explicit_file_paths("构建完成`dist/android/中文.apk`，或复制 app-release.APK"),
            ["dist/android/中文.apk", "app-release.APK"]
        );
    }

    #[test]
    fn wo_143_file_reveal_selects_workspace_chain_or_external_library_entry() {
        use crate::right_panel::FilesSubTab;
        let root = "C:/work/repo";
        let apk = "dist/android/p4d-android-arm64-debug.apk";
        let local = LocalFileLink::parse(&format!("file:///{root}/{apk}#L10-L20")).unwrap();
        let selected = FileReveal::from_link(local, Some(root)).unwrap();
        assert_eq!(selected.sub_tab(), FilesSubTab::WorkspaceTree);
        assert!(selected.needs_ignored_dirs());
        assert_eq!(selected.asset.display_path, apk);
        assert_eq!(
            selected.asset.resolved_path,
            Some(Path::new(root).join(apk))
        );
        assert_eq!(selected.lines, Some(10..=20));

        for workspace in [Some(root), None] {
            let outside = LocalFileLink::parse("file:///C:/work/repo2/app%20debug.apk").unwrap();
            let reveal = FileReveal::from_link(outside, workspace).unwrap();
            assert_eq!(reveal.sub_tab(), FilesSubTab::Library);
            assert_eq!(reveal.asset.name, "app debug.apk");
            assert_eq!(
                reveal.asset.resolved_path,
                Some(PathBuf::from("C:/work/repo2/app debug.apk"))
            );
            assert!(!reveal.asset.is_workspace_relative());
        }
        assert!(
            FileReveal::from_link(LocalFileLink::parse("file:///C:/bad%00name").unwrap(), None)
                .is_none()
        );
    }

    #[test]
    fn wo_143_revealed_asset_moves_out_of_its_section_without_losing_metadata() {
        let assets = vec![
            make_test_asset("photos/file.jpg", AssetOrigin::Generated, false),
            make_test_asset("dist/debug.apk", AssetOrigin::Modified, true),
        ];
        let mut layout = partition_library_assets(&assets, LibraryFilter::All, "");
        let apk = layout.take_selected(&assets[1].key).unwrap();
        assert_eq!(apk.origin, AssetOrigin::Modified);
        assert!(layout.file_list.is_empty());
        assert!(!layout.show_section_headers);
        assert_eq!(layout.take_selected(&assets[0].key), Some(&assets[0]));
        assert!(layout.is_empty());
        let mut filtered = partition_library_assets(&assets, LibraryFilter::Media, "");
        assert!(filtered.take_selected(&assets[1].key).is_none());
        assert_eq!(filtered.total_len(), 1);
    }

    #[test]
    fn wo_143_session_collects_ignored_apk_from_user_and_assistant() {
        let root = std::env::temp_dir().join(format!(
            "p4d-wo143-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let rel = "dist/android/p4d-android-arm64-debug.apk";
        let apk = root.join(rel);
        std::fs::create_dir_all(apk.parent().unwrap()).unwrap();
        std::fs::write(root.join(".gitignore"), "dist/\n").unwrap();
        std::fs::write(&apk, b"PK\0").unwrap();
        let root = strip_windows_verbatim_prefix(root.canonicalize().unwrap());
        let apk = root.join(rel);
        let mut store = WorkbenchStore::with_demo_data();
        let thread = store.active_thread_mut().unwrap();
        thread.transcript = vec![
            TranscriptItem::user(
                "user-apk",
                format!("查看 [APK]({rel}) 和 build/user.apk"),
                "10:00",
            ),
            TranscriptItem::AssistantMessage {
                id: "reply-apk".into(),
                content: format!("下载 [APK]({}#L10)", file_path_to_file_url(&apk)),
                timestamp: "10:01".into(),
                blocks: Vec::new(),
                is_streaming: false,
            },
        ];
        let assets = collect_session_assets(&store, root.to_str());
        assert!(
            assets
                .iter()
                .any(|a| a.display_path == "build/user.apk" && a.was_referenced)
        );
        let matches: Vec<_> = assets.iter().filter(|a| a.display_path == rel).collect();
        assert_eq!(matches.len(), 1);
        assert!(matches[0].was_referenced);
        assert_eq!(matches[0].resolved_path.as_deref(), Some(apk.as_path()));
        assert_eq!(
            matches[0]
                .source
                .as_ref()
                .unwrap()
                .target_item_id
                .as_deref(),
            Some("reply-apk")
        );
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn wo051_session_asset_aggregation_filters_and_skeleton_parser() {
        let mut store = WorkbenchStore::with_demo_data();
        if let Some(thread) = store.active_thread_mut() {
            thread.transcript.push(TranscriptItem::UserMessage {
                id: "u-wo051".into(),
                content: "请检查 @src/theme.rs 和 @assets/logo.svg 的效果".into(),
                timestamp: "10:00".into(),
                references: Vec::new(),
                annotations: Vec::new(),
                images: Vec::new(),
            });
            thread.transcript.push(TranscriptItem::ToolCall(ToolCallRecord {
                id: "t-read-wo051".into(),
                category: ToolCategory::Read,
                tool_name: "read_file".into(),
                summary: "docs/design.md".into(),
                status: ToolStatus::Succeeded,
                line_count: Some(20),
                duration_ms: Some(12),
                payload: ToolPayload::ReadResult {
                    path: "docs/design.md".into(),
                    line_range: Some("1-20".into()),
                    preview: "# 设计规范\n双列缩略图布局".into(),
                },
                expanded: false,
            }));
            thread.transcript.push(TranscriptItem::AssistantMessage {
                id: "a-wo051".into(),
                content: "已生成 `reports/layout-check.html`".into(),
                timestamp: "10:01".into(),
                blocks: Vec::new(),
                is_streaming: false,
            });
        }
        let assets = collect_session_assets(&store, Some("/repo"));
        assert!(assets.iter().any(|a| a.display_path == "src/theme.rs" && a.was_referenced));
        assert!(
            assets
                .iter()
                .any(|a| a.display_path == "assets/logo.svg" && a.kind == AssetKind::Image)
        );
        assert!(assets.iter().any(|a| {
            a.display_path == "reports/layout-check.html"
                && a.kind == AssetKind::Html
                && a.origin == AssetOrigin::Generated
        }));
        let media_only: Vec<_> = assets
            .iter()
            .filter(|a| LibraryFilter::Media.matches(a))
            .collect();
        assert!(media_only.iter().any(|a| a.display_path == "assets/logo.svg"));
        assert!(
            media_only
                .iter()
                .any(|a| a.display_path == "reports/layout-check.html")
        );
        assert!(
            media_only
                .iter()
                .all(|a| matches!(a.kind, AssetKind::Image | AssetKind::Html))
        );

        let sk = parse_html_skeleton(
            "<html><head><title>回归报告</title><style>body{color:red}</style></head><body><h1>布局通过</h1><p>1600x900 验收完成</p></body></html>",
            "fallback.html",
        );
        assert_eq!(sk.title, "回归报告");
        assert!(sk.headings.iter().any(|h| h == "布局通过"));
        assert!(sk.lines.iter().any(|l| l.contains("1600x900")));
    }

    fn make_test_asset(
        display_path: &str,
        origin: AssetOrigin,
        was_referenced: bool,
    ) -> SessionAsset {
        let name = Path::new(display_path)
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or(display_path)
            .to_string();
        let kind = AssetKind::from_path(display_path);
        SessionAsset {
            key: display_path.to_ascii_lowercase(),
            name,
            display_path: display_path.to_string(),
            resolved_path: Some(PathBuf::from("/repo").join(display_path)),
            origin,
            was_referenced,
            kind,
            inline_excerpt: None,
            image_attachment: None,
            diff_stats: None,
            source: None,
        }
    }

    #[test]
    fn wo017_media_vs_non_media_classification_and_view_mode_routing() {
        for media_path in [
            "assets/hero.png",
            "photos/shot.JPG",
            "ui/preview.webp",
            "anim/demo.gif",
            "icons/logo.svg",
            "clips/capture.mp4",
            "clips/walkthrough.webm",
            "audio/voice.mp3",
            "audio/beep.wav",
            "web/index.html",
            "pages/report.htm",
        ] {
            let kind = AssetKind::from_path(media_path);
            assert!(kind.is_media(), "{media_path} must be classified as media/grid");
            assert_eq!(kind.view_mode(), LibraryViewMode::Grid);
        }

        assert!(AssetKind::Image.supports_image_thumbnail());
        assert!(!AssetKind::Image.supports_html_thumbnail());
        assert!(AssetKind::Html.supports_html_thumbnail());
        assert!(!AssetKind::Html.supports_image_thumbnail());
        assert!(!AssetKind::Video.supports_image_thumbnail());
        assert!(!AssetKind::Audio.supports_image_thumbnail());

        for non_media_path in [
            "src/main.rs",
            "docs/README.md",
            "notes.txt",
            "config/app.toml",
            "data/report.csv",
            "archive/blob.bin",
        ] {
            let kind = AssetKind::from_path(non_media_path);
            assert!(
                !kind.is_media(),
                "{non_media_path} must be classified as non-media file"
            );
            assert!(!kind.supports_image_thumbnail());
            assert!(!kind.supports_html_thumbnail());
            assert_eq!(kind.view_mode(), LibraryViewMode::List);
        }
    }

    #[test]
    fn wo017_partition_and_filter_combinations_split_media_grid_and_file_list() {
        let assets = vec![
            make_test_asset("assets/banner.png", AssetOrigin::Generated, false),
            make_test_asset("media/demo.mp4", AssetOrigin::Referenced, true),
            make_test_asset("src/right_panel/files.rs", AssetOrigin::Modified, false),
            make_test_asset("docs/plan.md", AssetOrigin::Referenced, true),
            make_test_asset("reports/check.html", AssetOrigin::Generated, false),
        ];

        // 1. All filter: media/HTML and non-media files present -> split cleanly with section headers.
        let all = partition_library_assets(&assets, LibraryFilter::All, "");
        assert_eq!(all.media_grid.len(), 3);
        assert_eq!(all.file_list.len(), 2);
        assert!(all.show_section_headers);
        assert!(all.media_grid.iter().all(|a| a.view_mode() == LibraryViewMode::Grid));
        assert!(all.file_list.iter().all(|a| a.view_mode() == LibraryViewMode::List));

        // 2. Media filter: includes Image/Video/Audio/Html in Grid, empty file list.
        let media = partition_library_assets(&assets, LibraryFilter::Media, "");
        assert_eq!(media.media_grid.len(), 3);
        assert!(media.file_list.is_empty());
        assert!(!media.show_section_headers);

        // 3. Files filter: strictly non-media list (code/docs/other), empty media grid.
        let files = partition_library_assets(&assets, LibraryFilter::Files, "");
        assert!(files.media_grid.is_empty());
        assert_eq!(files.file_list.len(), 2);
        assert!(!files.show_section_headers);

        // 4. Produced filter: keeps produced media & HTML in grid and produced files in list.
        let produced = partition_library_assets(&assets, LibraryFilter::Produced, "");
        assert_eq!(produced.media_grid.len(), 2);
        assert_eq!(produced.media_grid[0].display_path, "assets/banner.png");
        assert_eq!(produced.media_grid[1].display_path, "reports/check.html");
        assert_eq!(produced.file_list.len(), 1);
        assert!(produced.show_section_headers);

        // 5. Search query narrowing to only non-media hides media section & section headers.
        let query_code = partition_library_assets(&assets, LibraryFilter::All, "files.rs");
        assert!(query_code.media_grid.is_empty());
        assert_eq!(query_code.file_list.len(), 1);
        assert!(!query_code.show_section_headers);

        // 6. Single-category asset list hides empty section cleanly even under `All`.
        let files_only_assets = vec![
            make_test_asset("README.md", AssetOrigin::Generated, false),
            make_test_asset("src/lib.rs", AssetOrigin::Modified, false),
        ];
        let files_only = partition_library_assets(&files_only_assets, LibraryFilter::All, "");
        assert!(files_only.media_grid.is_empty());
        assert_eq!(files_only.file_list.len(), 2);
        assert!(!files_only.show_section_headers);
    }

    #[test]
    fn wo017_prefetch_only_loads_visible_media_images_and_skips_non_media_and_remote() {
        let mut img_att = make_test_asset("attachments/paste.png", AssetOrigin::Referenced, true);
        img_att.image_attachment = Some(ImageAttachment {
            id: "att-1".into(),
            rel_path: "img-abc123.png".into(),
            file_name: Some("paste.png".into()),
            mime_type: "image/png".into(),
            byte_len: 128,
            sha256: "abc123".into(),
            width: 16,
            height: 16,
        });
        let assets = vec![
            img_att,
            make_test_asset("assets/a.png", AssetOrigin::Generated, false),
            make_test_asset("assets/b.svg", AssetOrigin::Referenced, true),
            make_test_asset("clips/movie.mp4", AssetOrigin::Generated, false),
            make_test_asset("src/app.rs", AssetOrigin::Modified, false),
            make_test_asset("reports/index.html", AssetOrigin::Generated, false),
        ];

        let layout = partition_library_assets(&assets, LibraryFilter::All, "");
        let cached: BTreeSet<String> = ["assets/b.svg".to_string()].into_iter().collect();
        let in_flight: BTreeSet<String> = BTreeSet::new();

        // Local session: queues uncached Image, attachment, and HTML; Video and non-media excluded.
        let plan = plan_media_thumb_prefetch(
            &layout.media_grid,
            0,
            &cached,
            &in_flight,
            0,
            false,
            Some("/repo"),
        );
        assert_eq!(plan.attachments.len(), 1);
        assert_eq!(plan.attachments[0].0, "attachments/paste.png");
        assert!(assets[0].allows_inline_preview());
        assert!(assets[0].workspace_preview(Some("/repo")).is_none());
        let clicked = FileReveal::from_link(
            LocalFileLink::parse("attachments/paste.png").unwrap(),
            Some("/repo"),
        )
        .unwrap();
        let pinned = clicked.with_metadata(&assets[0]);
        assert!(pinned.asset.image_attachment.is_none());
        assert_eq!(plan.local_images.len(), 1);
        assert_eq!(plan.local_images[0].0, "assets/a.png");
        assert_eq!(plan.local_htmls.len(), 1);
        assert_eq!(plan.local_htmls[0].0, "reports/index.html");

        // Remote session: strictly zero local disk/thumbnail prefetches.
        let remote_plan = plan_media_thumb_prefetch(
            &layout.media_grid,
            0,
            &BTreeSet::new(),
            &in_flight,
            0,
            true,
            Some("/repo"),
        );
        assert!(remote_plan.attachments.is_empty());
        assert!(remote_plan.local_images.is_empty());
        assert!(remote_plan.local_htmls.is_empty());

        // Compact list metadata formatting.
        assert_eq!(
            format_file_list_meta(&make_test_asset(
                "crates/app/src/right_panel/files.rs",
                AssetOrigin::Modified,
                false,
            )),
            "代码 · crates/app/src/right_panel"
        );
        assert_eq!(
            format_file_list_meta(&make_test_asset(
                "README.md",
                AssetOrigin::Referenced,
                true,
            )),
            "文档 · 根目录"
        );
    }

    #[test]
    fn wo_030_same_file_multiple_generations_picks_latest_turn_reply_and_falls_back_to_tool_call() {
        use crate::layout::{LibraryAssetJumpPlan, resolve_library_asset_jump_plan};
        use workbench_core::model::UnifiedDiffFile;

        let mut store = WorkbenchStore::with_demo_data();
        let active_tid = store.active_thread_id.clone().expect("active thread");
        let active_title = store
            .active_thread()
            .map(|t| t.title.clone())
            .expect("active thread title");

        let make_diff_tool = |id: &str, path: &str, raw: &str| {
            let file = UnifiedDiffFile::from_unified_diff(path, raw, true);
            TranscriptItem::ToolCall(ToolCallRecord {
                id: id.into(),
                category: ToolCategory::Edit,
                tool_name: "apply_patch".into(),
                summary: path.into(),
                status: ToolStatus::Succeeded,
                line_count: Some(2),
                duration_ms: Some(10),
                payload: ToolPayload::Diff { files: vec![file] },
                expanded: false,
            })
        };

        let media_att = ImageAttachment {
            id: "att-wo030".into(),
            rel_path: "img-wo030.png".into(),
            file_name: Some("diagram.png".into()),
            mime_type: "image/png".into(),
            byte_len: 256,
            sha256: "deadbeef".into(),
            width: 32,
            height: 32,
        };

        if let Some(thread) = store.active_thread_mut() {
            thread.transcript.clear();
            thread.turn_changes.clear();

            // Turn 1: attach media + first edit to `src/app.rs` + real write to `reports/latest.html` + reply `a1`.
            thread.transcript.push(TranscriptItem::UserMessage {
                id: "u1".into(),
                content: "请更新 @docs/guide.md 并修改 src/app.rs".into(),
                timestamp: "10:00".into(),
                references: Vec::new(),
                annotations: Vec::new(),
                images: vec![media_att],
            });
            thread.transcript.push(make_diff_tool(
                "t1-edit",
                "src/app.rs",
                "@@ -1,1 +1,2 @@\n fn a() {}\n+fn b() {}\n",
            ));
            thread.transcript.push(TranscriptItem::ToolCall(ToolCallRecord {
                id: "t1-write-html".into(),
                category: ToolCategory::Edit,
                tool_name: "write_file".into(),
                summary: "reports/latest.html".into(),
                status: ToolStatus::Succeeded,
                line_count: Some(10),
                duration_ms: Some(8),
                payload: ToolPayload::Text {
                    detail: "wrote `reports/latest.html`".into(),
                },
                expanded: false,
            }));
            thread.transcript.push(TranscriptItem::AssistantMessage {
                id: "a1".into(),
                content: "第一轮修改与报告生成完成".into(),
                timestamp: "10:01".into(),
                blocks: Vec::new(),
                is_streaming: false,
            });

            // Turn 2: second edit to `src/app.rs` with two completed assistant replies -> latest `a2-final` wins.
            // Also mentions `reports/latest.html` in plain assistant text & read-only command output —
            // MUST NOT clobber Turn 1's real write anchor `a1`!
            // Meanwhile `reports/mention_only.html` (never written by a write tool) falls back to `a2-final`.
            thread.transcript.push(TranscriptItem::UserMessage {
                id: "u2".into(),
                content: "再调整一次 src/app.rs 并复核报告".into(),
                timestamp: "10:02".into(),
                references: Vec::new(),
                annotations: Vec::new(),
                images: Vec::new(),
            });
            thread.transcript.push(make_diff_tool(
                "t2-edit",
                "src/app.rs",
                "@@ -1,2 +1,3 @@\n fn a() {}\n fn b() {}\n+fn c() {}\n",
            ));
            thread.transcript.push(TranscriptItem::ToolCall(ToolCallRecord {
                id: "t2-cmd-ls".into(),
                category: ToolCategory::Exec,
                tool_name: "run_command".into(),
                summary: "ls reports".into(),
                status: ToolStatus::Succeeded,
                line_count: Some(1),
                duration_ms: Some(5),
                payload: ToolPayload::Command {
                    command: "ls reports".into(),
                    cwd: Some("/repo".into()),
                    output: "checked `reports/latest.html`".into(),
                    exit_code: Some(0),
                },
                expanded: false,
            }));
            thread.transcript.push(TranscriptItem::AssistantMessage {
                id: "a2-mid".into(),
                content: "正在补充测试".into(),
                timestamp: "10:03".into(),
                blocks: Vec::new(),
                is_streaming: false,
            });
            thread.transcript.push(TranscriptItem::AssistantMessage {
                id: "a2-final".into(),
                content: "第二轮修改完成，已检查 `reports/latest.html`，另附 `reports/mention_only.html`".into(),
                timestamp: "10:04".into(),
                blocks: Vec::new(),
                is_streaming: false,
            });

            // Turn 3: incidental read/mention of `src/app.rs` must NOT clobber the latest generation reply `a2-final`,
            // while a referenced-only file (`docs/guide.md`) updates to its latest reference turn reply `a3`.
            thread.transcript.push(TranscriptItem::UserMessage {
                id: "u3".into(),
                content: "回看 @src/app.rs".into(),
                timestamp: "10:05".into(),
                references: Vec::new(),
                annotations: Vec::new(),
                images: Vec::new(),
            });
            thread.transcript.push(TranscriptItem::ToolCall(ToolCallRecord {
                id: "t3-read-app".into(),
                category: ToolCategory::Read,
                tool_name: "read_file".into(),
                summary: "src/app.rs".into(),
                status: ToolStatus::Succeeded,
                line_count: Some(3),
                duration_ms: Some(4),
                payload: ToolPayload::ReadResult {
                    path: "src/app.rs".into(),
                    line_range: Some("1-3".into()),
                    preview: "fn a() {}".into(),
                },
                expanded: false,
            }));
            thread.transcript.push(TranscriptItem::ToolCall(ToolCallRecord {
                id: "t3-read-guide".into(),
                category: ToolCategory::Read,
                tool_name: "read_file".into(),
                summary: "docs/guide.md".into(),
                status: ToolStatus::Succeeded,
                line_count: Some(5),
                duration_ms: Some(4),
                payload: ToolPayload::ReadResult {
                    path: "docs/guide.md".into(),
                    line_range: Some("1-5".into()),
                    preview: "# Guide".into(),
                },
                expanded: false,
            }));
            thread.transcript.push(TranscriptItem::AssistantMessage {
                id: "a3".into(),
                content: "已复核文档与源码".into(),
                timestamp: "10:06".into(),
                blocks: Vec::new(),
                is_streaming: false,
            });

            // Turn 4: file generated while assistant reply is still streaming -> fall back to tool call `t4-stream`.
            thread.transcript.push(TranscriptItem::UserMessage {
                id: "u4".into(),
                content: "生成新模块".into(),
                timestamp: "10:07".into(),
                references: Vec::new(),
                annotations: Vec::new(),
                images: Vec::new(),
            });
            thread.transcript.push(make_diff_tool(
                "t4-stream",
                "src/in_progress.rs",
                "@@ -0,0 +1,1 @@\n+pub fn pending() {}\n",
            ));
            thread.transcript.push(TranscriptItem::AssistantMessage {
                id: "a4-streaming".into(),
                content: "正在总结改动…".into(),
                timestamp: "10:08".into(),
                blocks: Vec::new(),
                is_streaming: true,
            });

            // Turn 5: file generated with no assistant reply yet -> fall back to tool call `t5-no-reply`.
            thread.transcript.push(TranscriptItem::UserMessage {
                id: "u5".into(),
                content: "导出另一份 HTML 报告".into(),
                timestamp: "10:09".into(),
                references: Vec::new(),
                annotations: Vec::new(),
                images: Vec::new(),
            });
            thread.transcript.push(TranscriptItem::ToolCall(ToolCallRecord {
                id: "t5-no-reply".into(),
                category: ToolCategory::Edit,
                tool_name: "write_file".into(),
                summary: "reports/draft.html".into(),
                status: ToolStatus::Succeeded,
                line_count: Some(10),
                duration_ms: Some(8),
                payload: ToolPayload::Text {
                    detail: "wrote `reports/draft.html`".into(),
                },
                expanded: false,
            }));
        }

        // Unsent draft-only `@` mention must have `source == None` (no dead jump button).
        store.set_draft(
            Some(&active_tid),
            "准备稍后检查 @src/only_in_draft.rs".to_string(),
        );

        let assets = collect_session_assets(&store, Some("/repo"));
        let by_path = |p: &str| {
            assets
                .iter()
                .find(|a| a.display_path == p)
                .unwrap_or_else(|| panic!("missing expected asset {p}"))
        };

        // 1. Multiple edits -> latest produced turn's latest completed reply (`a2-final`).
        let app_src = by_path("src/app.rs")
            .source
            .as_ref()
            .expect("src/app.rs must have source");
        assert_eq!(app_src.source_thread_id, active_tid);
        assert_eq!(app_src.source_host_id, None);
        assert_eq!(app_src.target_item_id.as_deref(), Some("a2-final"));
        assert_eq!(app_src.target_item_seq, Some(9));
        assert!(app_src.tooltip_text().contains(&active_title));
        // End-to-end: aggregated asset source feeds directly into jump plan -> exact row index!
        assert_eq!(
            resolve_library_asset_jump_plan(&store, false, app_src),
            LibraryAssetJumpPlan::RevealInActiveThread {
                thread_id: active_tid.clone(),
                item_id: "a2-final".into(),
                item_seq: Some(9),
                row_index: 8,
            }
        );

        // 2. P1 #2: Turn 1 real write (`t1-write-html` -> `a1`) MUST NOT be clobbered by Turn 2
        //    plain assistant text or read-only command mentioning `reports/latest.html`.
        let html_src = by_path("reports/latest.html")
            .source
            .as_ref()
            .expect("reports/latest.html must have source");
        assert_eq!(html_src.target_item_id.as_deref(), Some("a1"));
        assert_eq!(
            resolve_library_asset_jump_plan(&store, false, html_src),
            LibraryAssetJumpPlan::RevealInActiveThread {
                thread_id: active_tid.clone(),
                item_id: "a1".into(),
                item_seq: Some(4),
                row_index: 3,
            }
        );

        // 2b. Never-written HTML mentioned only in Turn 2 assistant text falls back to `a2-final`.
        let mention_html_src = by_path("reports/mention_only.html")
            .source
            .as_ref()
            .expect("reports/mention_only.html must have fallback mention source");
        assert_eq!(mention_html_src.target_item_id.as_deref(), Some("a2-final"));

        // 3. Referenced-only file -> latest reference turn reply (`a3`).
        let guide_src = by_path("docs/guide.md")
            .source
            .as_ref()
            .expect("docs/guide.md must have source");
        assert_eq!(guide_src.target_item_id.as_deref(), Some("a3"));

        // 4. Streaming turn -> falls back to generating tool call (`t4-stream`).
        let stream_src = by_path("src/in_progress.rs")
            .source
            .as_ref()
            .expect("src/in_progress.rs must have source");
        assert_eq!(stream_src.target_item_id.as_deref(), Some("t4-stream"));

        // 5. Turn without assistant reply yet -> falls back to generating tool call (`t5-no-reply`).
        let draft_html_src = by_path("reports/draft.html")
            .source
            .as_ref()
            .expect("reports/draft.html must have source");
        assert_eq!(draft_html_src.target_item_id.as_deref(), Some("t5-no-reply"));

        // 6. Attached media image in user message -> anchors to `u1`.
        let img_src = by_path("attachments/diagram.png")
            .source
            .as_ref()
            .expect("attachments/diagram.png must have source");
        assert_eq!(img_src.target_item_id.as_deref(), Some("u1"));

        // 7. Unsent draft-only mention -> `source` is `None`.
        assert_eq!(by_path("src/only_in_draft.rs").source, None);
    }

    #[test]
    fn wo_030_confirmed_file_changes_and_archived_history_close_end_to_end_jump_loop() {
        use crate::layout::{LibraryAssetJumpPlan, resolve_library_asset_jump_plan};
        use workbench_core::model::UnifiedDiffFile;

        let mut store = WorkbenchStore::with_demo_data();
        assert!(store.threads.len() >= 2);
        let tid_a = store.threads[0].id.clone();
        let tid_b = store.threads[1].id.clone();
        store.select_thread(&tid_a, None);

        let snap_diff = UnifiedDiffFile::from_unified_diff(
            "src/snapshot_only.rs",
            "@@ -0,0 +1,1 @@\n+pub fn snap() {}\n",
            true,
        );
        let arch_diff = UnifiedDiffFile::from_unified_diff(
            "src/archived_edit.rs",
            "@@ -1,1 +1,2 @@\n fn old() {}\n+fn newer() {}\n",
            true,
        );

        if let Some(thread) = store.active_thread_mut() {
            thread.turn_changes = vec![snap_diff, arch_diff.clone()];
            thread.transcript = vec![
                TranscriptItem::user("u-cur", "继续检查", "10:10"),
                TranscriptItem::assistant("a-cur", "当前页回复", "10:11", false),
            ];
            thread.archived_history_pages = vec![vec![
                TranscriptItem::user("u-old", "修改 archived_edit.rs", "09:50"),
                TranscriptItem::ToolCall(ToolCallRecord {
                    id: "t-old-diff".into(),
                    category: ToolCategory::Edit,
                    tool_name: "apply_patch".into(),
                    summary: "src/archived_edit.rs".into(),
                    status: ToolStatus::Succeeded,
                    line_count: Some(2),
                    duration_ms: Some(9),
                    payload: ToolPayload::Diff {
                        files: vec![arch_diff],
                    },
                    expanded: false,
                }),
                TranscriptItem::assistant("a-old-reply", "已完成 archived_edit 修改", "09:51", false),
            ]];
        }

        let assets = collect_session_assets(&store, Some("/repo"));

        // 1. Snapshot-only confirmed_file_changes entry gets honest thread-only provenance (no fabricated item_id/seq).
        let snap_src = assets
            .iter()
            .find(|a| a.display_path == "src/snapshot_only.rs")
            .and_then(|a| a.source.clone())
            .expect("confirmed_file_changes asset must bind honest thread provenance");
        assert_eq!(snap_src.source_thread_id, tid_a);
        assert_eq!(snap_src.target_item_id, None);
        assert_eq!(snap_src.target_item_seq, None);
        assert!(snap_src.is_valid());
        assert!(!snap_src.has_item_anchor());
        // On the already-active thread, thread-only provenance hides the jump button (no dead click).
        assert!(!snap_src.should_show_jump_button(Some(&tid_a), None));
        // On a different thread, thread-only provenance shows the jump button (switches threads).
        assert!(snap_src.should_show_jump_button(Some(&tid_b), None));
        assert!(snap_src.tooltip_text().starts_with("跳转到对应会话"));

        // Same active thread -> FocusActiveThread (no false Unavailable error).
        assert_eq!(
            resolve_library_asset_jump_plan(&store, false, &snap_src),
            LibraryAssetJumpPlan::FocusActiveThread {
                thread_id: tid_a.clone(),
            }
        );

        // 2. Confirmed change whose write tool lives in archived_history_pages resolves its real archived reply `a-old-reply`.
        let arch_src = assets
            .iter()
            .find(|a| a.display_path == "src/archived_edit.rs")
            .and_then(|a| a.source.clone())
            .expect("archived confirmed_file_changes asset must bind archived reply");
        assert_eq!(arch_src.target_item_id.as_deref(), Some("a-old-reply"));
        assert_eq!(
            resolve_library_asset_jump_plan(&store, false, &arch_src),
            LibraryAssetJumpPlan::LoadInMemoryHistoryInActiveThread {
                thread_id: tid_a.clone(),
                item_id: "a-old-reply".into(),
                item_seq: None,
            }
        );
        // After loading archived history, jump plan lands directly on `a-old-reply`.
        let prepended = store.load_earlier_history_until_item(&tid_a, "a-old-reply");
        assert_eq!(prepended, 3);
        assert_eq!(
            resolve_library_asset_jump_plan(&store, false, &arch_src),
            LibraryAssetJumpPlan::RevealInActiveThread {
                thread_id: tid_a.clone(),
                item_id: "a-old-reply".into(),
                item_seq: None,
                row_index: 2,
            }
        );

        // 3. After switching to another thread `tid_b`, jumping via the aggregated snapshot-only source
        //    switches cleanly back to `tid_a`.
        store.select_thread(&tid_b, None);
        assert_eq!(
            resolve_library_asset_jump_plan(&store, false, &snap_src),
            LibraryAssetJumpPlan::SwitchLocalThread {
                thread_id: tid_a,
                item_id: None,
                item_seq: None,
            }
        );
    }

    #[test]
    fn wo_030_jump_plan_handles_same_thread_older_history_and_cross_session_targets() {
        use crate::layout::{
            LibraryAssetJumpPlan, PendingLibraryAssetJump, resolve_library_asset_jump_plan,
        };

        let mut store = WorkbenchStore::with_demo_data();
        assert!(
            store.threads.len() >= 2,
            "demo store must contain at least two threads for cross-thread tests"
        );
        let tid_a = store.threads[0].id.clone();
        let tid_b = store.threads[1].id.clone();
        store.select_thread(&tid_a, None);

        if let Some(thread) = store.active_thread_mut() {
            thread.transcript = vec![
                TranscriptItem::user("u-10", "hello", "10:00"),
                TranscriptItem::assistant("a-11", "world", "10:01", false),
            ];
            thread.earliest_loaded_seq = Some(10);
            thread.has_older_history = true;
            thread.archived_history_pages = vec![vec![TranscriptItem::assistant(
                "a-older",
                "earlier reply",
                "09:50",
                false,
            )]];
        }
        store.active_thread_item_seqs.insert("u-10".into(), 10);
        store.active_thread_item_seqs.insert("a-11".into(), 11);

        // 1. Same active local thread, item already loaded -> immediate reveal.
        let loaded_source = AssetSourceLocation {
            source_thread_id: tid_a.clone(),
            source_host_id: None,
            source_shared_workspace_id: None,
            source_thread_title: Some("Thread A".into()),
            target_item_id: Some("a-11".into()),
            target_item_seq: Some(11),
        };
        assert_eq!(
            resolve_library_asset_jump_plan(&store, true, &loaded_source),
            LibraryAssetJumpPlan::RevealInActiveThread {
                thread_id: tid_a.clone(),
                item_id: "a-11".into(),
                item_seq: Some(11),
                row_index: 1,
            }
        );

        // 2. Same active local thread, unloaded earlier seq in SQLite mode -> LoadTranscriptUntilSeq.
        let older_source = AssetSourceLocation {
            source_thread_id: tid_a.clone(),
            source_host_id: None,
            source_shared_workspace_id: None,
            source_thread_title: Some("Thread A".into()),
            target_item_id: Some("a-older".into()),
            target_item_seq: Some(4),
        };
        assert_eq!(
            resolve_library_asset_jump_plan(&store, true, &older_source),
            LibraryAssetJumpPlan::LoadEarlierInActiveLocalThread {
                thread_id: tid_a.clone(),
                item_id: "a-older".into(),
                target_seq: 4,
                before_seq: 10,
            }
        );

        // 3. Same active local thread in pure in-memory mode -> LoadInMemoryHistoryInActiveThread.
        assert_eq!(
            resolve_library_asset_jump_plan(&store, false, &older_source),
            LibraryAssetJumpPlan::LoadInMemoryHistoryInActiveThread {
                thread_id: tid_a.clone(),
                item_id: "a-older".into(),
                item_seq: Some(4),
            }
        );

        // 4. Cross-thread jump to another local thread -> SwitchLocalThread.
        let cross_local = AssetSourceLocation {
            source_thread_id: tid_b.clone(),
            source_host_id: None,
            source_shared_workspace_id: None,
            source_thread_title: Some("Thread B".into()),
            target_item_id: Some("b-reply-9".into()),
            target_item_seq: Some(9),
        };
        assert_eq!(
            resolve_library_asset_jump_plan(&store, true, &cross_local),
            LibraryAssetJumpPlan::SwitchLocalThread {
                thread_id: tid_b,
                item_id: Some("b-reply-9".into()),
                item_seq: Some(9),
            }
        );

        // 5. Cross-thread jump to a remote host thread -> OpenRemoteThread.
        let cross_remote = AssetSourceLocation {
            source_thread_id: "remote-tid-1".into(),
            source_host_id: Some("peer-mac".into()),
            source_shared_workspace_id: Some("ws-shared".into()),
            source_thread_title: Some("Remote Session".into()),
            target_item_id: Some("rem-a-3".into()),
            target_item_seq: None,
        };
        assert_eq!(
            resolve_library_asset_jump_plan(&store, true, &cross_remote),
            LibraryAssetJumpPlan::OpenRemoteThread {
                host_id: "peer-mac".into(),
                thread_id: "remote-tid-1".into(),
                shared_workspace_id: Some("ws-shared".into()),
                item_id: Some("rem-a-3".into()),
                item_seq: None,
            }
        );

        // 6. PendingLibraryAssetJump scope matching prevents stale replay across remote/local switches.
        let pending_remote = PendingLibraryAssetJump {
            host_id: Some("peer-mac".into()),
            thread_id: "remote-tid-1".into(),
            item_id: Some("rem-a-3".into()),
        };
        assert!(pending_remote.matches_remote("peer-mac", "remote-tid-1"));
        assert!(!pending_remote.matches_remote("peer-mac", "remote-tid-2"));
        assert!(!pending_remote.matches_remote("peer-other", "remote-tid-1"));
        assert!(!pending_remote.matches_local("remote-tid-1"));
        // Closing or stream-erroring an unrelated remote A must NOT clear pending jump for remote B.
        assert!(!pending_remote.should_clear_on_rejected_operation("OpenRemoteThread(peer-other/remote-tid-9)"));
        assert!(!pending_remote.should_clear_on_rejected_operation("RemoteThreadStream(peer-mac/remote-tid-2)"));
        assert!(pending_remote.should_clear_on_rejected_operation("OpenRemoteThread(peer-mac/remote-tid-1)"));
        assert!(pending_remote.should_clear_on_rejected_operation("RemoteThreadStream(peer-mac/remote-tid-1)"));
        assert!(pending_remote.should_clear_on_rejected_operation("OpenRemoteThread"));
        assert!(!pending_remote.should_clear_on_rejected_operation("LoadTranscriptUntilSeq"));

        // 7. Missing thread in pure in-memory mode & empty thread_id -> Unavailable.
        let missing_local = AssetSourceLocation {
            source_thread_id: "deleted-thread".into(),
            source_host_id: None,
            source_shared_workspace_id: None,
            source_thread_title: None,
            target_item_id: Some("a-1".into()),
            target_item_seq: Some(1),
        };
        assert!(matches!(
            resolve_library_asset_jump_plan(&store, false, &missing_local),
            LibraryAssetJumpPlan::Unavailable(_)
        ));
        let empty_source = AssetSourceLocation {
            source_thread_id: "".into(),
            source_host_id: None,
            source_shared_workspace_id: None,
            source_thread_title: None,
            target_item_id: Some("a-1".into()),
            target_item_seq: None,
        };
        assert!(matches!(
            resolve_library_asset_jump_plan(&store, true, &empty_source),
            LibraryAssetJumpPlan::Unavailable(_)
        ));
    }

    #[test]
    fn wo_030_library_jump_button_icon_exists_in_workbench_icons_allowlist() {
        use gpui::AssetSource as _;

        for icon in [
            LIBRARY_JUMP_TO_SOURCE_ICON,
            IconName::ArrowUpRight,
            IconName::FolderOpen,
        ] {
            let path = icon.path();
            let bytes = crate::WorkbenchIcons
                .load(path.as_ref())
                .expect("WorkbenchIcons::load should not fail")
                .unwrap_or_else(|| {
                    panic!("WorkbenchIcons missing embedded SVG asset for {path}")
                });
            let svg_str = std::str::from_utf8(bytes.as_ref())
                .unwrap_or_else(|_| panic!("asset {path} must be valid UTF-8 SVG"));
            assert!(
                svg_str.contains("<svg") && svg_str.contains("</svg>"),
                "asset {path} must contain valid SVG markup"
            );
        }
    }

    #[test]
    fn wo053_strip_workspace_prefix_handles_windows_case_and_boundary() {
        // Case-insensitive match on Windows drive letter & directory casing.
        assert_eq!(
            strip_workspace_prefix("c:/repo/src/a.rs", "C:/Repo", true),
            Some("src/a.rs")
        );
        // Must respect `/` boundary so `C:/repo` never matches sibling `C:/repo2`.
        assert_eq!(
            strip_workspace_prefix("c:/repo2/src/a.rs", "C:/repo", true),
            None
        );
        // Exact root with no child path returns None.
        assert_eq!(strip_workspace_prefix("c:/repo", "C:/repo", true), None);
        // Drive root (`C:\` -> `C:`).
        assert_eq!(
            strip_workspace_prefix("c:/src/a.rs", "C:", true),
            Some("src/a.rs")
        );
        // Multi-byte UTF-8 boundary must never panic.
        assert_eq!(
            strip_workspace_prefix("c:/测a/b.rs", "C:/测试", true),
            None
        );
        // Unix mode stays case-sensitive.
        assert_eq!(
            strip_workspace_prefix("/repo/src/a.rs", "/Repo", false),
            None
        );
        assert_eq!(
            strip_workspace_prefix("/Repo/src/a.rs", "/Repo", false),
            Some("src/a.rs")
        );

        #[cfg(windows)]
        {
            let (_, display, resolved) =
                normalize_asset_path_and_resolve(r"c:\repo\src\a.rs", Some(r"C:\Repo"), false)
                    .expect("normalized asset");
            assert_eq!(display, "src/a.rs");
            assert_eq!(resolved, Some(PathBuf::from(r"c:\repo\src\a.rs")));
            let asset = make_test_asset(&display, AssetOrigin::Modified, false);
            assert!(asset.is_workspace_relative());

            let (_, outside_display, _) =
                normalize_asset_path_and_resolve(r"c:\repo2\src\a.rs", Some(r"C:\Repo"), false)
                    .expect("outside asset");
            assert_eq!(outside_display, "c:/repo2/src/a.rs");
            let outside_asset = make_test_asset(&outside_display, AssetOrigin::Modified, false);
            assert!(!outside_asset.is_workspace_relative());
        }
    }

    #[test]
    fn wo053_file_path_to_file_url_percent_encodes_utf8_and_reserved_chars() {
        let win_url = file_path_to_file_url(Path::new(
            r#"C:\Users\张三\my proj\a#b?c%d"e<f>g`h.html"#,
        ));
        assert_eq!(
            win_url,
            "file:///C:/Users/%E5%BC%A0%E4%B8%89/my%20proj/a%23b%3Fc%25d%22e%3Cf%3Eg%60h.html"
        );
        assert!(win_url.chars().all(|c| {
            c.is_ascii_alphanumeric() || matches!(c, '-' | '.' | '_' | '~' | '/' | '%' | ':')
        }));

        let unix_url = file_path_to_file_url(Path::new("/home/张三/demo report/index.html"));
        assert_eq!(
            unix_url,
            "file:///home/%E5%BC%A0%E4%B8%89/demo%20report/index.html"
        );
        assert!(unix_url.chars().all(|c| {
            c.is_ascii_alphanumeric() || matches!(c, '-' | '.' | '_' | '~' | '/' | '%' | ':')
        }));
    }

    #[test]
    fn wo053_reveal_command_spec_falls_back_to_parent_on_windows_comma_path() {
        let (bin, args) =
            build_reveal_command_spec(Path::new("C:/Work/a,b/report.html"), RevealPlatform::Windows);
        assert_eq!(bin, "explorer.exe");
        assert_eq!(args, vec![r"C:\Work\a,b"]);
    }

    fn make_wo165_temp_workspace(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "p4d-wo165-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        strip_windows_verbatim_prefix(dir.canonicalize().unwrap())
    }

    #[test]
    fn wo165_local_missing_media_hidden_with_counts_sections_and_empty_state() {
        let root = make_wo165_temp_workspace("missing-counts");
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::create_dir_all(root.join("docs")).unwrap();
        std::fs::write(root.join("src/main.rs"), "fn main() {}\n").unwrap();
        std::fs::write(root.join("docs/notes.md"), "# Notes\n").unwrap();

        let mut store = WorkbenchStore::with_demo_data();
        if let Some(thread) = store.active_thread_mut() {
            thread.turn_changes.clear();
            thread.archived_history_pages.clear();
            thread.transcript = vec![
                TranscriptItem::user(
                    "u-wo165-1",
                    "请检查 @src/main.rs 和 @docs/notes.md",
                    "10:00",
                ),
                TranscriptItem::assistant(
                    "a-wo165-1",
                    "参考截图 `runs/diag039/00_privacy_popup.png` 与录屏 `runs/diag039/clip.mp4`",
                    "10:01",
                    false,
                ),
            ];
        }

        let raw_assets = collect_session_assets(&store, root.to_str());
        assert_eq!(raw_assets.len(), 4);
        assert!(
            raw_assets
                .iter()
                .any(|a| a.display_path == "runs/diag039/00_privacy_popup.png")
        );
        assert!(
            raw_assets
                .iter()
                .any(|a| a.display_path == "runs/diag039/clip.mp4")
        );

        let mut lib = LibraryPanelState::default();
        lib.selected_asset_key = Some("runs/diag039/00_privacy_popup.png".to_string());

        let targets = plan_media_existence_probes(
            &raw_assets,
            &lib.checked_media_keys,
            &lib.in_flight_media_probes,
            false,
            root.to_str(),
        );
        let planned_keys: BTreeSet<String> = targets.iter().map(|(k, _)| k.clone()).collect();
        assert_eq!(
            planned_keys,
            [
                "runs/diag039/00_privacy_popup.png".to_string(),
                "runs/diag039/clip.mp4".to_string(),
            ]
            .into_iter()
            .collect(),
            "only disk-backed local media assets should be probed, never non-media code/docs"
        );

        let outcomes = probe_media_disk_targets_blocking(targets);
        assert!(
            outcomes
                .iter()
                .all(|(_, out)| *out == DiskMediaProbeOutcome::Missing)
        );
        let (changed, evicted) = lib.apply_media_probe_outcomes_raw(lib.probe_generation, &outcomes);
        assert!(changed);
        assert!(evicted.is_empty());
        assert_eq!(lib.selected_asset_key, None);
        assert!(lib.missing_media_keys.contains("runs/diag039/00_privacy_popup.png"));
        assert!(lib.missing_media_keys.contains("runs/diag039/clip.mp4"));

        // Subsequent planning skips already-checked missing keys without respawning probes.
        assert!(
            plan_media_existence_probes(
                &raw_assets,
                &lib.checked_media_keys,
                &lib.in_flight_media_probes,
                false,
                root.to_str(),
            )
            .is_empty()
        );

        // Hiding missing media updates counts, section headers, and Media filter empty state.
        let visible = filter_existing_library_assets(raw_assets, &lib.missing_media_keys, false);
        assert_eq!(visible.len(), 2);
        let all_layout = partition_library_assets(&visible, LibraryFilter::All, "");
        assert!(all_layout.media_grid.is_empty());
        assert_eq!(all_layout.file_list.len(), 2);
        assert_eq!(all_layout.total_len(), 2);
        assert!(
            !all_layout.show_section_headers,
            "section headers must collapse once media section becomes empty"
        );
        let media_layout = partition_library_assets(&visible, LibraryFilter::Media, "");
        assert!(media_layout.is_empty());
        assert_eq!(media_layout.total_len(), 0);

        // Media-only session transitions completely to empty state (`0 / 0`) when all media are missing.
        let media_only = vec![
            SessionAsset::referenced("runs/diag039/00_privacy_popup.png", root.to_str(), false)
                .unwrap(),
            SessionAsset::referenced("runs/diag039/clip.mp4", root.to_str(), false).unwrap(),
        ];
        let media_only_visible =
            filter_existing_library_assets(media_only, &lib.missing_media_keys, false);
        assert!(media_only_visible.is_empty());
        assert!(partition_library_assets(&media_only_visible, LibraryFilter::All, "").is_empty());

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn wo165_existing_local_media_and_memory_attachments_are_preserved() {
        let root = make_wo165_temp_workspace("preserve-existing-and-mem");
        std::fs::create_dir_all(root.join("assets")).unwrap();
        std::fs::create_dir_all(root.join("media")).unwrap();
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::write(root.join("assets/present.png"), PNG_SIGNATURE).unwrap();
        std::fs::write(root.join("media/present.mp4"), b"ftypmp42").unwrap();
        std::fs::write(root.join("src/app.rs"), "pub fn ok() {}\n").unwrap();

        let pasted_att = ImageAttachment {
            id: "att-wo165".into(),
            rel_path: "img-wo165-mem.png".into(),
            file_name: Some("pasted.png".into()),
            mime_type: "image/png".into(),
            byte_len: 64,
            sha256: "wo165sha".into(),
            width: 16,
            height: 16,
        };

        let mut store = WorkbenchStore::with_demo_data();
        if let Some(thread) = store.active_thread_mut() {
            thread.turn_changes.clear();
            thread.archived_history_pages.clear();
            thread.transcript = vec![
                TranscriptItem::UserMessage {
                    id: "u-wo165-mem".into(),
                    content: "看看粘贴图和 @src/app.rs".into(),
                    timestamp: "10:00".into(),
                    references: Vec::new(),
                    annotations: Vec::new(),
                    images: vec![pasted_att],
                },
                TranscriptItem::assistant(
                    "a-wo165-mem",
                    "有效截图 `assets/present.png`，有效视频 `media/present.mp4`，缺失截图 `runs/diag039/00_privacy_popup.png`",
                    "10:01",
                    false,
                ),
            ];
        }

        let raw_assets = collect_session_assets(&store, root.to_str());
        let pasted_asset = raw_assets
            .iter()
            .find(|a| a.display_path == "attachments/pasted.png")
            .expect("in-memory attachment must be collected");
        assert!(pasted_asset.image_attachment.is_some());
        assert!(!is_local_disk_backed_media_asset(pasted_asset, false));

        let mut lib = LibraryPanelState::default();
        let targets = plan_media_existence_probes(
            &raw_assets,
            &lib.checked_media_keys,
            &lib.in_flight_media_probes,
            false,
            root.to_str(),
        );
        assert!(
            !targets.iter().any(|(k, _)| k == "attachments/pasted.png"),
            "in-memory image attachment must never be probed against workspace disk"
        );
        assert_eq!(targets.len(), 3);

        let outcomes = probe_media_disk_targets_blocking(targets);
        let outcome_map: BTreeMap<String, DiskMediaProbeOutcome> = outcomes.iter().cloned().collect();
        assert_eq!(
            outcome_map.get("assets/present.png"),
            Some(&DiskMediaProbeOutcome::Present)
        );
        assert_eq!(
            outcome_map.get("media/present.mp4"),
            Some(&DiskMediaProbeOutcome::Present)
        );
        assert_eq!(
            outcome_map.get("runs/diag039/00_privacy_popup.png"),
            Some(&DiskMediaProbeOutcome::Missing)
        );

        let _ = lib.apply_media_probe_outcomes_raw(lib.probe_generation, &outcomes);
        // Even if the attachment key were somehow injected into `missing_media_keys`, the safety
        // guard must still preserve every `image_attachment.is_some()` asset.
        lib.missing_media_keys
            .insert("attachments/pasted.png".to_string());

        let visible = filter_existing_library_assets(raw_assets, &lib.missing_media_keys, false);
        assert_eq!(visible.len(), 4);
        assert!(
            !visible
                .iter()
                .any(|a| a.display_path == "runs/diag039/00_privacy_popup.png")
        );
        assert!(visible.iter().any(|a| a.display_path == "assets/present.png"));
        assert!(visible.iter().any(|a| a.display_path == "media/present.mp4"));
        assert!(
            visible
                .iter()
                .any(|a| a.display_path == "attachments/pasted.png")
        );

        let layout = partition_library_assets(&visible, LibraryFilter::All, "");
        assert_eq!(layout.media_grid.len(), 3);
        assert_eq!(layout.file_list.len(), 1);
        assert!(layout.show_section_headers);

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn wo165_preview_not_found_triggers_media_hide_and_skips_non_media_and_remote() {
        use workbench_core::model::{DEFAULT_MAX_FILE_PREVIEW_BYTES, read_workspace_file_preview};

        let root = make_wo165_temp_workspace("preview-not-found");
        let err = read_workspace_file_preview(
            &root,
            "runs/diag039/00_privacy_popup.png",
            DEFAULT_MAX_FILE_PREVIEW_BYTES,
        )
        .expect_err("missing media file must return NotFound");
        assert!(matches!(err, FileBrowseError::NotFound(_)));
        assert!(err.to_string().contains("文件或目录不存在"));

        let assets = vec![
            SessionAsset::referenced("runs/diag039/00_privacy_popup.png", root.to_str(), false)
                .unwrap(),
            SessionAsset::referenced("docs/missing.md", root.to_str(), false).unwrap(),
        ];

        let mut lib = LibraryPanelState::default();
        lib.selected_asset_key = Some("runs/diag039/00_privacy_popup.png".to_string());

        // Non-media NotFound must NOT be added to `missing_media_keys`.
        let (non_media_marked, _) =
            lib.record_preview_not_found_raw("docs/missing.md", root.to_str(), false);
        assert_eq!(non_media_marked, None);
        assert!(lib.missing_media_keys.is_empty());

        // Remote session NotFound must NEVER touch local `missing_media_keys`.
        let (remote_marked, _) = lib.record_preview_not_found_raw(
            "runs/diag039/00_privacy_popup.png",
            root.to_str(),
            true,
        );
        assert_eq!(remote_marked, None);
        assert!(lib.missing_media_keys.is_empty());

        // Local media NotFound (even with mixed case / backslashes) immediately marks & hides it.
        let (marked, _) = lib.record_preview_not_found_raw(
            r"Runs\Diag039\00_Privacy_Popup.PNG",
            root.to_str(),
            false,
        );
        assert_eq!(marked.as_deref(), Some("runs/diag039/00_privacy_popup.png"));
        assert_eq!(lib.selected_asset_key, None);
        assert!(lib.missing_media_keys.contains("runs/diag039/00_privacy_popup.png"));
        assert!(lib.checked_media_keys.contains("runs/diag039/00_privacy_popup.png"));

        let visible = filter_existing_library_assets(assets, &lib.missing_media_keys, false);
        assert_eq!(visible.len(), 1);
        assert_eq!(visible[0].display_path, "docs/missing.md");

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn wo165_remote_host_media_never_probed_or_hidden_by_local_disk() {
        use workbench_core::model::{
            ActiveRemoteThreadState, HarnessKind, ThreadRunState, TranscriptPage,
        };
        use workbench_core::peer::RemoteThreadSummary;

        let local_empty_root = make_wo165_temp_workspace("remote-guard");
        let mut store = WorkbenchStore::with_demo_data();
        let local_tid = store.active_thread_id.clone().expect("local active thread");
        let local_scope = library_thread_scope(&store);

        let mut remote_state = ActiveRemoteThreadState::from_opened(
            "peer-remote-1".into(),
            "Remote Mac".into(),
            RemoteThreadSummary {
                host_id: "peer-remote-1".into(),
                shared_workspace_id: "sw-1".into(),
                thread_id: local_tid.clone(),
                title: "Remote Session".into(),
                harness: HarnessKind::Codex,
                model_id: None,
                thinking_level: None,
                permission_mode: None,
                state: ThreadRunState::Idle,
                updated_label: "刚刚".into(),
                updated_at_ms: 0,
                total_transcript_items: 1,
                parent_thread_id: None,
                delegation_request_id: None,
                delegation_phase: None,
                pending_interaction_count: 0,
                is_pinned: false,
                scheduled_task_id: None,
                scheduled_task_name: None,
                archived_at_ms: None,
                active_watch_count: 0,
            },
            TranscriptPage {
                thread_id: local_tid,
                items: Vec::new(),
                earliest_seq: None,
                latest_seq: None,
                total_items: 0,
                has_more: false,
                has_newer: false,
                payload_blobs: Vec::new(),
            },
            1,
        );
        remote_state.thread.transcript = vec![TranscriptItem::assistant(
            "remote-a-1",
            "远端截图 `runs/diag039/00_privacy_popup.png`、视频 `clips/demo.mp4` 和源码 `src/lib.rs`",
            "10:05",
            false,
        )];
        store.active_remote_thread = Some(remote_state);

        assert!(store.is_remote_composer_target());
        assert_ne!(
            local_scope,
            library_thread_scope(&store),
            "remote and local sessions with identical thread_id must produce distinct scopes"
        );

        let assets = collect_session_assets(&store, local_empty_root.to_str());
        assert!(assets.iter().any(|a| {
            a.display_path == "runs/diag039/00_privacy_popup.png" && a.resolved_path.is_none()
        }));
        assert!(assets.iter().any(|a| {
            a.display_path == "clips/demo.mp4" && a.resolved_path.is_none()
        }));

        // Remote session MUST NEVER schedule local disk existence probes.
        let targets = plan_media_existence_probes(
            &assets,
            &BTreeSet::new(),
            &BTreeSet::new(),
            true,
            local_empty_root.to_str(),
        );
        assert!(targets.is_empty());
        assert!(
            assets
                .iter()
                .all(|a| !is_local_disk_backed_media_asset(a, true))
        );

        // Even if `missing_media_keys` contains the same relative keys, remote assets are kept.
        let stale_local_missing: BTreeSet<String> = [
            "runs/diag039/00_privacy_popup.png".to_string(),
            "clips/demo.mp4".to_string(),
        ]
        .into_iter()
        .collect();
        let visible = filter_existing_library_assets(assets, &stale_local_missing, true);
        let layout = partition_library_assets(&visible, LibraryFilter::All, "");
        assert_eq!(layout.media_grid.len(), 2);
        assert_eq!(layout.file_list.len(), 1);
        assert!(layout.show_section_headers);

        let _ = std::fs::remove_dir_all(&local_empty_root);
    }

    #[test]
    fn wo165_refresh_regeneration_thread_switch_recover_media_and_skip_unc() {
        use gpui::AssetSource as _;

        // Refresh button icon must remain in the embedded SVG allowlist.
        assert!(
            crate::WorkbenchIcons
                .load(IconName::RotateCcw.path().as_ref())
                .expect("load RotateCcw")
                .is_some()
        );

        let root = make_wo165_temp_workspace("recover-and-unc");
        let missing_rel = "runs/diag039/00_privacy_popup.png";
        let assets = vec![
            SessionAsset::referenced(missing_rel, root.to_str(), false).unwrap(),
            SessionAsset::referenced("//server/share/remote_unc.png", root.to_str(), false)
                .unwrap(),
            SessionAsset::referenced("../outside_escape.png", root.to_str(), false).unwrap(),
        ];

        // UNC and parent-traversal media paths must never be scheduled for local disk probing.
        let mut lib = LibraryPanelState::default();
        let first_targets = plan_media_existence_probes(
            &assets,
            &lib.checked_media_keys,
            &lib.in_flight_media_probes,
            false,
            root.to_str(),
        );
        assert_eq!(first_targets.len(), 1);
        assert_eq!(first_targets[0].0, missing_rel);

        let first_gen = lib.probe_generation;
        let first_outcomes = probe_media_disk_targets_blocking(first_targets);
        let (changed, _) = lib.apply_media_probe_outcomes_raw(first_gen, &first_outcomes);
        assert!(changed);
        assert!(lib.missing_media_keys.contains(missing_rel));
        assert!(
            !filter_existing_library_assets(assets.clone(), &lib.missing_media_keys, false)
                .iter()
                .any(|a| a.display_path == missing_rel)
        );

        // Recreate the media file on disk and trigger revalidation (same-thread regeneration / refresh).
        let disk_file = root.join(missing_rel);
        std::fs::create_dir_all(disk_file.parent().unwrap()).unwrap();
        std::fs::write(&disk_file, PNG_SIGNATURE).unwrap();

        lib.revalidate_media_probes();
        assert!(lib.checked_media_keys.is_empty());
        assert_ne!(lib.probe_generation, first_gen);
        // Existing `missing_media_keys` stays intact until fresh probe confirms presence (no flicker).
        assert!(lib.missing_media_keys.contains(missing_rel));

        // Stale outcome from the older generation must be rejected.
        let (stale_changed, _) = lib.apply_media_probe_outcomes_raw(
            first_gen,
            &[(missing_rel.to_string(), DiskMediaProbeOutcome::Missing)],
        );
        assert!(!stale_changed);

        // Fresh probe detects the regenerated file and restores it automatically.
        let retry_targets = plan_media_existence_probes(
            &assets,
            &lib.checked_media_keys,
            &lib.in_flight_media_probes,
            false,
            root.to_str(),
        );
        assert_eq!(retry_targets.len(), 1);
        let retry_outcomes = probe_media_disk_targets_blocking(retry_targets);
        assert_eq!(
            retry_outcomes,
            vec![(missing_rel.to_string(), DiskMediaProbeOutcome::Present)]
        );
        let (recovered, _) = lib.apply_media_probe_outcomes_raw(lib.probe_generation, &retry_outcomes);
        assert!(recovered);
        assert!(!lib.missing_media_keys.contains(missing_rel));
        assert!(
            filter_existing_library_assets(assets.clone(), &lib.missing_media_keys, false)
                .iter()
                .any(|a| a.display_path == missing_rel)
        );

        // Switching sessions (`reset_media_probes`) clears all missing/checked state immediately.
        lib.missing_media_keys.insert(missing_rel.to_string());
        lib.checked_media_keys.insert(missing_rel.to_string());
        lib.reset_media_probes();
        assert!(lib.missing_media_keys.is_empty());
        assert!(lib.checked_media_keys.is_empty());
        assert!(lib.last_probe_epoch.is_none());

        // Probe epoch ignores streaming deltas and advances when a tool succeeds.
        let mut store = WorkbenchStore::with_demo_data();
        if let Some(thread) = store.active_thread_mut() {
            thread.transcript = vec![
                TranscriptItem::ToolCall(ToolCallRecord {
                    id: "t-run".into(),
                    category: ToolCategory::Exec,
                    tool_name: "run_command".into(),
                    summary: "capture".into(),
                    status: ToolStatus::Running,
                    line_count: None,
                    duration_ms: None,
                    payload: ToolPayload::Text {
                        detail: String::new(),
                    },
                    expanded: false,
                }),
                TranscriptItem::assistant("a-stream", "partial", "10:00", true),
            ];
        }
        let scope = library_thread_scope(&store);
        let epoch_streaming_1 = build_library_media_probe_epoch(&store, root.to_str(), 1, &scope);
        if let Some(thread) = store.active_thread_mut()
            && let Some(TranscriptItem::AssistantMessage { content, .. }) =
                thread.transcript.get_mut(1)
        {
            content.push_str(" more tokens");
        }
        let epoch_streaming_2 = build_library_media_probe_epoch(&store, root.to_str(), 1, &scope);
        assert_eq!(
            epoch_streaming_1, epoch_streaming_2,
            "streaming token deltas must not trigger redundant re-probes"
        );
        if let Some(thread) = store.active_thread_mut()
            && let Some(TranscriptItem::ToolCall(rec)) = thread.transcript.get_mut(0)
        {
            rec.status = ToolStatus::Succeeded;
        }
        let epoch_tool_done = build_library_media_probe_epoch(&store, root.to_str(), 1, &scope);
        assert_ne!(
            epoch_streaming_2, epoch_tool_done,
            "completed tool execution must advance probe epoch to recover regenerated media"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn wo171_scale_down_preserves_small_images_and_fits_landscape_and_portrait_aspect_ratios() {
        // Small icons MUST NOT be upscaled beyond their natural logical pixel size.
        assert_eq!(
            compute_media_thumb_scale_down_size(24, 24, 148.0, 88.0),
            Some((24.0, 24.0))
        );
        assert_eq!(
            compute_media_thumb_scale_down_size(64, 32, 148.0, 88.0),
            Some((64.0, 32.0))
        );
        assert_eq!(
            compute_media_thumb_scale_down_size(148, 88, 148.0, 88.0),
            Some((148.0, 88.0))
        );

        // Wide landscape images scale down proportionally bounded by stage width.
        let (lw, lh) = compute_media_thumb_scale_down_size(1600, 400, 148.0, 88.0).unwrap();
        assert!((lw - 148.0).abs() < 1e-3);
        assert!((lh - 37.0).abs() < 1e-3);
        assert!((lw / lh - 4.0).abs() < 1e-3);

        let (hd_w, hd_h) = compute_media_thumb_scale_down_size(1920, 1080, 160.0, 100.0).unwrap();
        assert!((hd_w - 160.0).abs() < 1e-3);
        assert!((hd_h - 90.0).abs() < 1e-3);

        // Tall portrait images scale down proportionally bounded by stage height.
        let (pw, ph) = compute_media_thumb_scale_down_size(1080, 2400, 148.0, 88.0).unwrap();
        assert!((ph - 88.0).abs() < 1e-3);
        assert!((pw - 39.6).abs() < 1e-2);
        assert!((pw / ph - (1080.0 / 2400.0)).abs() < 1e-3);

        // Single-axis overflow still preserves aspect ratio without cropping.
        let (sw, sh) = compute_media_thumb_scale_down_size(200, 40, 148.0, 88.0).unwrap();
        assert!((sw - 148.0).abs() < 1e-3);
        assert!((sh - 29.6).abs() < 1e-2);

        let (tw, th) = compute_media_thumb_scale_down_size(40, 200, 148.0, 88.0).unwrap();
        assert!((th - 88.0).abs() < 1e-3);
        assert!((tw - 17.6).abs() < 1e-2);

        // Degenerate inputs cleanly return None.
        assert_eq!(compute_media_thumb_scale_down_size(0, 100, 148.0, 88.0), None);
        assert_eq!(compute_media_thumb_scale_down_size(100, 0, 148.0, 88.0), None);
        assert_eq!(compute_media_thumb_scale_down_size(100, 100, 0.0, 88.0), None);
        assert_eq!(
            compute_media_thumb_scale_down_size(100, 100, f32::NAN, 88.0),
            None
        );

        // Placeholder stage uses restrained compact height; loaded & loading images preserve full height.
        assert_eq!(media_card_stage_height(110.0, true, false), 110.0);
        assert_eq!(media_card_stage_height(110.0, false, true), 110.0);
        assert_eq!(
            media_card_stage_height(110.0, false, false),
            MEDIA_PLACEHOLDER_STAGE_MAX_H
        );
        assert_eq!(media_card_stage_height(56.0, false, false), 56.0);
    }

    #[test]
    fn wo171_load_preview_image_blocking_keeps_small_images_and_downscales_oversized_rasters() {
        let root = make_wo165_temp_workspace("wo171-thumb-decode");

        // 1. Small PNG (48x32) stays at original natural size and exact original bytes.
        let small_png_path = root.join("icon_small.png");
        let mut small_png_bytes = Vec::new();
        image::DynamicImage::ImageRgba8(image::RgbaImage::from_pixel(
            48,
            32,
            image::Rgba([24, 144, 255, 220]),
        ))
        .write_to(
            &mut std::io::Cursor::new(&mut small_png_bytes),
            image::ImageFormat::Png,
        )
        .unwrap();
        std::fs::write(&small_png_path, &small_png_bytes).unwrap();
        let small_loaded =
            load_preview_image_blocking(&small_png_path).expect("small png must load");
        assert_eq!(small_loaded.natural_width, Some(48));
        assert_eq!(small_loaded.natural_height, Some(32));
        assert_eq!(small_loaded.image.format(), ImageFormat::Png);
        assert_eq!(small_loaded.image.bytes(), small_png_bytes.as_slice());

        // 2. Oversized landscape PNG (1200x600) records natural (1200, 600) and downscales to 480x240.
        let big_png_path = root.join("landscape_big.png");
        let mut big_png_bytes = Vec::new();
        image::DynamicImage::ImageRgba8(image::RgbaImage::from_pixel(
            1200,
            600,
            image::Rgba([16, 185, 129, 255]),
        ))
        .write_to(
            &mut std::io::Cursor::new(&mut big_png_bytes),
            image::ImageFormat::Png,
        )
        .unwrap();
        std::fs::write(&big_png_path, &big_png_bytes).unwrap();
        let big_png = load_preview_image_blocking(&big_png_path).expect("big png must load");
        assert_eq!(big_png.natural_width, Some(1200));
        assert_eq!(big_png.natural_height, Some(600));
        assert_eq!(big_png.image.format(), ImageFormat::Png);
        let (tw, th) = image::ImageReader::with_format(
            std::io::Cursor::new(big_png.image.bytes()),
            image::ImageFormat::Png,
        )
        .into_dimensions()
        .unwrap();
        assert_eq!((tw, th), (480, 240));
        assert!(tw.max(th) <= LIBRARY_THUMB_MAX_EDGE);

        // 3. Oversized portrait JPEG (500x1000) records natural (500, 1000) and downscales to 240x480.
        let big_jpg_path = root.join("portrait_big.jpg");
        let mut big_jpg_bytes = Vec::new();
        image::DynamicImage::ImageRgb8(image::RgbImage::from_pixel(
            500,
            1000,
            image::Rgb([220, 90, 40]),
        ))
        .write_to(
            &mut std::io::Cursor::new(&mut big_jpg_bytes),
            image::ImageFormat::Jpeg,
        )
        .unwrap();
        std::fs::write(&big_jpg_path, &big_jpg_bytes).unwrap();
        let big_jpg = load_preview_image_blocking(&big_jpg_path).expect("big jpg must load");
        assert_eq!(big_jpg.natural_width, Some(500));
        assert_eq!(big_jpg.natural_height, Some(1000));
        assert_eq!(big_jpg.image.format(), ImageFormat::Png);
        let (jw, jh) = image::ImageReader::with_format(
            std::io::Cursor::new(big_jpg.image.bytes()),
            image::ImageFormat::Png,
        )
        .into_dimensions()
        .unwrap();
        assert_eq!((jw, jh), (240, 480));

        // 4. Oversized BMP (960x480) & static WebP (800x400) downscale cleanly to <= 480px.
        let big_bmp_path = root.join("wide_big.bmp");
        let mut big_bmp_bytes = Vec::new();
        image::DynamicImage::ImageRgb8(image::RgbImage::from_pixel(
            960,
            480,
            image::Rgb([90, 120, 210]),
        ))
        .write_to(
            &mut std::io::Cursor::new(&mut big_bmp_bytes),
            image::ImageFormat::Bmp,
        )
        .unwrap();
        std::fs::write(&big_bmp_path, &big_bmp_bytes).unwrap();
        let big_bmp = load_preview_image_blocking(&big_bmp_path).expect("big bmp must load");
        assert_eq!(big_bmp.natural_width, Some(960));
        assert_eq!(big_bmp.natural_height, Some(480));
        assert_eq!(
            image::ImageReader::with_format(
                std::io::Cursor::new(big_bmp.image.bytes()),
                image::ImageFormat::Png,
            )
            .into_dimensions()
            .unwrap(),
            (480, 240)
        );

        let big_webp_path = root.join("alpha_big.webp");
        let mut big_webp_bytes = Vec::new();
        image::DynamicImage::ImageRgba8(image::RgbaImage::from_pixel(
            800,
            400,
            image::Rgba([20, 180, 120, 180]),
        ))
        .write_to(
            &mut std::io::Cursor::new(&mut big_webp_bytes),
            image::ImageFormat::WebP,
        )
        .unwrap();
        std::fs::write(&big_webp_path, &big_webp_bytes).unwrap();
        let big_webp = load_preview_image_blocking(&big_webp_path).expect("big webp must load");
        assert_eq!(big_webp.natural_width, Some(800));
        assert_eq!(big_webp.natural_height, Some(400));
        assert_eq!(
            image::ImageReader::with_format(
                std::io::Cursor::new(big_webp.image.bytes()),
                image::ImageFormat::Png,
            )
            .into_dimensions()
            .unwrap(),
            (480, 240)
        );

        // 5. SVG passes through untouched without rasterization.
        let svg_path = root.join("vector_logo.svg");
        let svg_bytes = b"<svg xmlns=\"http://www.w3.org/2000/svg\" viewBox=\"0 0 800 600\"></svg>";
        std::fs::write(&svg_path, svg_bytes).unwrap();
        let loaded_svg = load_preview_image_blocking(&svg_path).expect("svg must load");
        assert_eq!(loaded_svg.image.format(), ImageFormat::Svg);
        assert_eq!(loaded_svg.natural_width, None);
        assert_eq!(loaded_svg.natural_height, None);
        assert_eq!(loaded_svg.image.bytes(), svg_bytes);

        // 6. Multi-frame animated GIF (> 480px) is preserved untouched as GIF (never flattened to PNG).
        let anim_gif_path = root.join("animated_big.gif");
        let mut gif_bytes = Vec::new();
        {
            let mut encoder = image::codecs::gif::GifEncoder::new_with_speed(&mut gif_bytes, 30);
            let f1 = image::Frame::new(image::RgbaImage::from_pixel(
                600,
                300,
                image::Rgba([255, 0, 0, 255]),
            ));
            let f2 = image::Frame::new(image::RgbaImage::from_pixel(
                600,
                300,
                image::Rgba([0, 0, 255, 255]),
            ));
            encoder.encode_frame(f1).unwrap();
            encoder.encode_frame(f2).unwrap();
        }
        std::fs::write(&anim_gif_path, &gif_bytes).unwrap();
        let loaded_gif = load_preview_image_blocking(&anim_gif_path).expect("animated gif loads");
        assert_eq!(loaded_gif.image.format(), ImageFormat::Gif);
        assert_eq!(loaded_gif.natural_width, Some(600));
        assert_eq!(loaded_gif.natural_height, Some(300));
        assert_eq!(loaded_gif.image.bytes(), gif_bytes.as_slice());

        // 7. Corrupt raster bytes fail cleanly so UI renders the compact unpreviewable state.
        let corrupt_path = root.join("broken.png");
        std::fs::write(&corrupt_path, b"not-a-valid-png").unwrap();
        assert!(load_preview_image_blocking(&corrupt_path).is_none());

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn wo171_revealed_file_single_line_path_corner_badges_and_lightbox_icon() {
        use gpui::AssetSource as _;

        // 1. Pinned revealed file path always formats for single-line truncation with full tooltip.
        let deep_link = LocalFileLink::parse(
            "file:///C:/Users/dev/WorkSpace/Very/Deep/Nested/Directory/Structure/preview_report.png#L12-L48",
        )
        .unwrap();
        let reveal_range = FileReveal::from_link(deep_link, Some("C:/other")).unwrap();
        let display_range = build_revealed_file_path_display(&reveal_range);
        assert!(display_range.single_line_truncate);
        assert!(!display_range.single_line_text.contains('\n'));
        assert!(!display_range.single_line_text.contains('\r'));
        assert!(
            display_range
                .tooltip_text
                .ends_with("preview_report.png#L12-L48")
        );
        assert_eq!(display_range.single_line_text, display_range.tooltip_text);

        let single_line_link =
            LocalFileLink::parse("crates/app/src/right_panel/files.rs#L7").unwrap();
        let reveal_single = FileReveal::from_link(single_line_link, Some("C:/repo")).unwrap();
        let display_single = build_revealed_file_path_display(&reveal_single);
        assert!(display_single.single_line_truncate);
        assert!(display_single.tooltip_text.ends_with("files.rs#L7"));
        assert!(!display_single.tooltip_text.contains("-L"));

        // 2. Regular image files drop redundant PNG/JPG/WebP/GIF/SVG corner badges;
        //    video, audio, and extensionless assets retain lightweight badges.
        for img_path in [
            "assets/hero.png",
            "photos/shot.JPG",
            "ui/preview.webp",
            "anim/demo.gif",
            "icons/logo.svg",
            "bitmaps/tile.bmp",
        ] {
            let asset = make_test_asset(img_path, AssetOrigin::Generated, false);
            assert_eq!(
                media_thumbnail_corner_badge(&asset),
                None,
                "{img_path} should not render a redundant corner badge"
            );
        }
        assert_eq!(
            media_thumbnail_corner_badge(&make_test_asset(
                "clips/capture.mp4",
                AssetOrigin::Generated,
                false,
            )),
            Some("MP4".to_string())
        );
        assert_eq!(
            media_thumbnail_corner_badge(&make_test_asset(
                "audio/voice.mp3",
                AssetOrigin::Referenced,
                true,
            )),
            Some("MP3".to_string())
        );

        let mut extless_img = make_test_asset("attachments/pasted_shot", AssetOrigin::Referenced, true);
        extless_img.kind = AssetKind::Image;
        assert_eq!(
            media_thumbnail_corner_badge(&extless_img),
            Some("IMG".to_string())
        );
        let mut extless_video = make_test_asset("clips/raw_stream", AssetOrigin::Generated, false);
        extless_video.kind = AssetKind::Video;
        assert_eq!(
            media_thumbnail_corner_badge(&extless_video),
            Some("VIDEO".to_string())
        );
        let mut extless_audio = make_test_asset("audio/raw_pcm", AssetOrigin::Generated, false);
        extless_audio.kind = AssetKind::Audio;
        assert_eq!(
            media_thumbnail_corner_badge(&extless_audio),
            Some("AUDIO".to_string())
        );

        // 3. All WO-171 icons (lightbox preview & unpreviewable placeholder) exist in WorkbenchIcons.
        for icon in [
            LIBRARY_LIGHTBOX_PREVIEW_ICON,
            LIBRARY_JUMP_TO_SOURCE_ICON,
            IconName::FolderOpen,
            IconName::EyeOff,
            IconName::Palette,
        ] {
            let path = icon.path();
            let bytes = crate::WorkbenchIcons
                .load(path.as_ref())
                .expect("WorkbenchIcons::load should not fail")
                .unwrap_or_else(|| {
                    panic!("WorkbenchIcons missing embedded SVG asset for {path}")
                });
            let svg_str = std::str::from_utf8(bytes.as_ref()).expect("valid UTF-8 SVG");
            assert!(svg_str.contains("<svg") && svg_str.contains("</svg>"));
        }
    }

    #[test]
    fn wo179_external_local_non_unc_images_enter_grid_prefetch_decode_and_hide_when_missing() {
        let workspace_root = make_wo165_temp_workspace("wo179-ws");
        let external_dir = make_wo165_temp_workspace("wo179-ext-temp");

        let present_ext_png = external_dir.join("capture_960x480.png");
        let missing_ext_png = external_dir.join("deleted_shot.png");
        let mut png_bytes = Vec::new();
        image::DynamicImage::ImageRgba8(image::RgbaImage::from_pixel(
            960,
            480,
            image::Rgba([64, 160, 255, 220]),
        ))
        .write_to(
            &mut std::io::Cursor::new(&mut png_bytes),
            image::ImageFormat::Png,
        )
        .unwrap();
        std::fs::write(&present_ext_png, &png_bytes).unwrap();

        let present_raw = present_ext_png.to_string_lossy().to_string();
        let missing_raw = missing_ext_png.to_string_lossy().to_string();
        let present_asset =
            SessionAsset::referenced(&present_raw, workspace_root.to_str(), false).unwrap();
        let missing_asset =
            SessionAsset::referenced(&missing_raw, workspace_root.to_str(), false).unwrap();

        // External local non-UNC images force Grid mode and allow inline lightbox preview
        // even without belonging to workspace_root (including when workspace_root is None).
        for asset in [&present_asset, &missing_asset] {
            assert!(!asset.is_workspace_relative());
            assert!(asset.workspace_preview(workspace_root.to_str()).is_none());
            assert!(asset.is_media());
            assert_eq!(asset.view_mode(), LibraryViewMode::Grid);
            assert!(asset.allows_inline_preview());
            assert!(is_local_disk_backed_media_asset(asset, false));
            assert!(!is_local_disk_backed_media_asset(asset, true));
        }
        let no_ws_asset = SessionAsset::referenced(&present_raw, None, false).unwrap();
        assert_eq!(no_ws_asset.view_mode(), LibraryViewMode::Grid);
        assert!(no_ws_asset.local_disk_media_target(None, false).is_some());

        let assets = vec![present_asset.clone(), missing_asset.clone()];
        let all_layout = partition_library_assets(&assets, LibraryFilter::All, "");
        assert_eq!(all_layout.media_grid.len(), 2);
        assert!(all_layout.file_list.is_empty());
        let media_layout = partition_library_assets(&assets, LibraryFilter::Media, "");
        assert_eq!(media_layout.media_grid.len(), 2);
        assert!(media_layout.file_list.is_empty());

        // Prefetch plan schedules safe LocalAbsolute targets for external local non-UNC PNGs.
        let plan = plan_media_thumb_prefetch(
            &all_layout.media_grid,
            0,
            &BTreeSet::new(),
            &BTreeSet::new(),
            0,
            false,
            workspace_root.to_str(),
        );
        assert_eq!(plan.local_images.len(), 2);
        assert_eq!(plan.local_images[0].0, present_asset.key);
        assert!(matches!(
            plan.local_images[0].1,
            MediaDiskProbeTarget::LocalAbsolute(_)
        ));
        assert_eq!(plan.local_images[1].0, missing_asset.key);

        // Present external PNG passes probe and runs WO-171 Lanczos3 <=480px downscale + natural dims.
        let present_path = match plan.local_images[0].1.probe_path_blocking() {
            WorkspaceMediaProbe::Present(p) => p,
            other => panic!("expected Present for external PNG, got {other:?}"),
        };
        let loaded = load_preview_image_blocking(&present_path).expect("external PNG must decode");
        assert_eq!(loaded.natural_width, Some(960));
        assert_eq!(loaded.natural_height, Some(480));
        let (tw, th) = image::ImageReader::with_format(
            std::io::Cursor::new(loaded.image.bytes()),
            image::ImageFormat::Png,
        )
        .into_dimensions()
        .unwrap();
        assert_eq!((tw, th), (480, 240));
        assert!(tw.max(th) <= LIBRARY_THUMB_MAX_EDGE);
        assert!(load_original_image_blocking(&present_path).is_some());

        // Missing external PNG reports Missing and triggers WO-165 automatic hiding.
        assert_eq!(
            plan.local_images[1].1.probe_path_blocking(),
            WorkspaceMediaProbe::Missing
        );
        let mut lib = LibraryPanelState::default();
        let probe_targets = plan_media_existence_probes(
            &assets,
            &lib.checked_media_keys,
            &lib.in_flight_media_probes,
            false,
            workspace_root.to_str(),
        );
        assert_eq!(probe_targets.len(), 2);
        let probe_outcomes = probe_media_disk_targets_blocking(probe_targets);
        let (changed, _) =
            lib.apply_media_probe_outcomes_raw(lib.probe_generation, &probe_outcomes);
        assert!(changed);
        assert!(!lib.missing_media_keys.contains(&present_asset.key));
        assert!(lib.missing_media_keys.contains(&missing_asset.key));
        let visible =
            filter_existing_library_assets(assets.clone(), &lib.missing_media_keys, false);
        assert_eq!(visible.len(), 1);
        assert_eq!(visible[0].key, present_asset.key);

        // Remote session strictly performs zero local disk prefetch or existence probing.
        let remote_plan = plan_media_thumb_prefetch(
            &all_layout.media_grid,
            0,
            &BTreeSet::new(),
            &BTreeSet::new(),
            0,
            true,
            workspace_root.to_str(),
        );
        assert!(remote_plan.attachments.is_empty());
        assert!(remote_plan.local_images.is_empty());
        assert!(remote_plan.local_htmls.is_empty());
        assert!(
            plan_media_existence_probes(
                &visible,
                &BTreeSet::new(),
                &BTreeSet::new(),
                true,
                workspace_root.to_str(),
            )
            .is_empty()
        );

        let _ = std::fs::remove_dir_all(&workspace_root);
        let _ = std::fs::remove_dir_all(&external_dir);
    }

    #[test]
    fn wo179_unc_network_and_parent_traversal_paths_strictly_blocked_from_grid_and_prefetch() {
        let unsafe_paths = [
            "//server/share/photo.png",
            "//server/share/report.html",
            r"\\server\share\shot.png",
            r"\\?\UNC\server\share\index.html",
            "../escape.png",
            "../escape.html",
        ];
        let assets: Vec<SessionAsset> = unsafe_paths
            .iter()
            .map(|p| SessionAsset::referenced(p, Some("C:/repo"), false).unwrap())
            .collect();

        for asset in &assets {
            assert_eq!(
                asset.view_mode(),
                LibraryViewMode::List,
                "{} must never enter thumbnail Grid",
                asset.display_path
            );
            assert!(
                !asset.allows_inline_preview(),
                "{} must not allow inline preview",
                asset.display_path
            );
            assert!(
                asset
                    .local_disk_media_target(Some("C:/repo"), false)
                    .is_none(),
                "{} must never yield a local disk target",
                asset.display_path
            );
        }

        let layout = partition_library_assets(&assets, LibraryFilter::All, "");
        assert!(layout.media_grid.is_empty());
        assert_eq!(layout.file_list.len(), assets.len());

        // Even if passed directly into the thumbnail/probe planners, UNC and `..` are rejected.
        let refs: Vec<&SessionAsset> = assets.iter().collect();
        let plan = plan_media_thumb_prefetch(
            &refs,
            0,
            &BTreeSet::new(),
            &BTreeSet::new(),
            0,
            false,
            Some("C:/repo"),
        );
        assert!(plan.attachments.is_empty());
        assert!(plan.local_images.is_empty());
        assert!(plan.local_htmls.is_empty());
        assert!(
            plan_media_existence_probes(
                &assets,
                &BTreeSet::new(),
                &BTreeSet::new(),
                false,
                Some("C:/repo"),
            )
            .is_empty()
        );

        // Direct blocking loaders also reject UNC paths before touching the filesystem/network.
        assert!(load_preview_image_blocking(Path::new("//server/share/photo.png")).is_none());
        assert!(load_original_image_blocking(Path::new(r"\\server\share\shot.png")).is_none());
        assert_eq!(
            load_or_capture_html_snapshot_blocking(Path::new("//server/share/report.html"), false),
            (None, false, None)
        );
        assert_eq!(
            MediaDiskProbeTarget::LocalAbsolute(PathBuf::from("//server/share/photo.png"))
                .probe_path_blocking(),
            WorkspaceMediaProbe::Indeterminate
        );
    }

    #[test]
    fn wo179_html_assets_match_image_grid_filter_badge_and_prefetch_behavior() {
        use gpui::AssetSource as _;

        let workspace_root = make_wo165_temp_workspace("wo179-html-ws");
        let external_dir = make_wo165_temp_workspace("wo179-html-ext");
        let ext_html = external_dir.join("summary.htm");
        std::fs::write(&ext_html, "<html><title>External Report</title></html>").unwrap();

        let ws_html =
            SessionAsset::referenced("reports/dashboard.html", workspace_root.to_str(), false)
                .unwrap();
        let ext_html_asset = SessionAsset::referenced(
            &ext_html.to_string_lossy(),
            workspace_root.to_str(),
            false,
        )
        .unwrap();
        let ws_png =
            SessionAsset::referenced("assets/shot.png", workspace_root.to_str(), false).unwrap();
        let ws_mp4 =
            SessionAsset::referenced("clips/demo.mp4", workspace_root.to_str(), false).unwrap();
        let ws_rs =
            SessionAsset::referenced("src/lib.rs", workspace_root.to_str(), false).unwrap();

        for html in [&ws_html, &ext_html_asset] {
            assert_eq!(html.kind, AssetKind::Html);
            assert!(html.is_media());
            assert_eq!(html.view_mode(), LibraryViewMode::Grid);
            assert!(html.allows_inline_preview());
            assert!(grid_card_supports_lightbox(html));
            assert_eq!(media_thumbnail_corner_badge(html), Some("HTML".to_string()));
            assert!(is_local_disk_backed_media_asset(html, false));
        }
        assert!(grid_card_supports_lightbox(&ws_png));
        assert_eq!(media_thumbnail_corner_badge(&ws_png), None);
        assert!(!grid_card_supports_lightbox(&ws_mp4));

        // HTML is included in both `All` and `Media` Grid sections and excluded from `Files`.
        let assets = vec![
            ws_html.clone(),
            ext_html_asset.clone(),
            ws_png.clone(),
            ws_rs.clone(),
        ];
        let all_layout = partition_library_assets(&assets, LibraryFilter::All, "");
        assert_eq!(all_layout.media_grid.len(), 3);
        assert_eq!(all_layout.file_list.len(), 1);
        assert!(all_layout.show_section_headers);

        let media_layout = partition_library_assets(&assets, LibraryFilter::Media, "");
        assert_eq!(media_layout.media_grid.len(), 3);
        assert!(media_layout.file_list.is_empty());

        let files_layout = partition_library_assets(&assets, LibraryFilter::Files, "");
        assert!(files_layout.media_grid.is_empty());
        assert_eq!(files_layout.file_list.len(), 1);
        assert_eq!(files_layout.file_list[0].display_path, "src/lib.rs");

        // Prefetch queues both workspace-relative and external local non-UNC HTML snapshots.
        let plan = plan_media_thumb_prefetch(
            &media_layout.media_grid,
            0,
            &BTreeSet::new(),
            &BTreeSet::new(),
            0,
            false,
            workspace_root.to_str(),
        );
        assert_eq!(plan.local_images.len(), 1);
        assert_eq!(plan.local_images[0].0, ws_png.key);
        assert_eq!(plan.local_htmls.len(), 2);
        assert_eq!(plan.local_htmls[0].0, ws_html.key);
        assert!(matches!(
            plan.local_htmls[0].1,
            MediaDiskProbeTarget::Workspace(_)
        ));
        assert_eq!(plan.local_htmls[1].0, ext_html_asset.key);
        assert!(matches!(
            plan.local_htmls[1].1,
            MediaDiskProbeTarget::LocalAbsolute(_)
        ));

        // Ensure HTML card icons (Globe + lightbox/jump/reveal) exist in WorkbenchIcons.
        for icon in [
            IconName::Globe,
            LIBRARY_LIGHTBOX_PREVIEW_ICON,
            LIBRARY_JUMP_TO_SOURCE_ICON,
            IconName::FolderOpen,
        ] {
            let bytes = crate::WorkbenchIcons
                .load(icon.path().as_ref())
                .expect("load icon")
                .expect("icon must be embedded");
            assert!(std::str::from_utf8(bytes.as_ref()).unwrap().contains("<svg"));
        }

        let _ = std::fs::remove_dir_all(&workspace_root);
        let _ = std::fs::remove_dir_all(&external_dir);
    }

    #[test]
    fn wo179_html_snapshot_concurrency_throttling_and_skeleton_fallback() {
        let workspace_root = make_wo165_temp_workspace("wo179-html-throttle");
        let external_dir = make_wo165_temp_workspace("wo179-html-throttle-ext");
        std::fs::create_dir_all(workspace_root.join("reports")).unwrap();

        let html_file = external_dir.join("audit_report.html");
        std::fs::write(
            &html_file,
            "<!doctype html><html><head><title>性能回归报告</title>\
             <style>body{background:#000}</style><script>console.log('ignore')</script></head>\
             <body><h1>首页渲染达标</h1><h2>首屏 42ms</h2><p>全部 18 项检查通过</p></body></html>",
        )
        .unwrap();

        // Build 5 HTML assets (4 workspace + 1 external local non-UNC) to verify concurrency cap.
        let assets = vec![
            SessionAsset::referenced("reports/p1.html", workspace_root.to_str(), false).unwrap(),
            SessionAsset::referenced("reports/p2.html", workspace_root.to_str(), false).unwrap(),
            SessionAsset::referenced("reports/p3.html", workspace_root.to_str(), false).unwrap(),
            SessionAsset::referenced("reports/p4.html", workspace_root.to_str(), false).unwrap(),
            SessionAsset::referenced(&html_file.to_string_lossy(), workspace_root.to_str(), false)
                .unwrap(),
        ];
        let refs: Vec<&SessionAsset> = assets.iter().collect();

        // 1. At 0 active captures, planner caps batch to MAX_CONCURRENT_HTML_CAPTURES (2).
        let batch_1 = plan_media_thumb_prefetch(
            &refs,
            0,
            &BTreeSet::new(),
            &BTreeSet::new(),
            0,
            false,
            workspace_root.to_str(),
        );
        assert_eq!(batch_1.local_htmls.len(), MAX_CONCURRENT_HTML_CAPTURES);
        assert_eq!(batch_1.local_htmls[0].0, assets[0].key);
        assert_eq!(batch_1.local_htmls[1].0, assets[1].key);

        // 2. At 1 active capture with p1 in-flight, only 1 slot remains -> queues p2 only.
        let in_flight_1: BTreeSet<String> = [assets[0].key.clone()].into_iter().collect();
        let batch_partial = plan_media_thumb_prefetch(
            &refs,
            0,
            &BTreeSet::new(),
            &in_flight_1,
            1,
            false,
            workspace_root.to_str(),
        );
        assert_eq!(batch_partial.local_htmls.len(), 1);
        assert_eq!(batch_partial.local_htmls[0].0, assets[1].key);

        // 3. When saturated (`active == MAX_CONCURRENT_HTML_CAPTURES`), queues 0 additional HTMLs.
        let batch_full = plan_media_thumb_prefetch(
            &refs,
            0,
            &BTreeSet::new(),
            &in_flight_1,
            MAX_CONCURRENT_HTML_CAPTURES,
            false,
            workspace_root.to_str(),
        );
        assert!(batch_full.local_htmls.is_empty());

        // 4. As earlier captures finish into `cached_keys`, remaining HTML cards drain cleanly.
        let cached_2: BTreeSet<String> = [assets[0].key.clone(), assets[1].key.clone()]
            .into_iter()
            .collect();
        let batch_2 = plan_media_thumb_prefetch(
            &refs,
            0,
            &cached_2,
            &BTreeSet::new(),
            0,
            false,
            workspace_root.to_str(),
        );
        assert_eq!(batch_2.local_htmls.len(), 2);
        assert_eq!(batch_2.local_htmls[0].0, assets[2].key);
        assert_eq!(batch_2.local_htmls[1].0, assets[3].key);

        let cached_4: BTreeSet<String> = assets[..4].iter().map(|a| a.key.clone()).collect();
        let batch_3 = plan_media_thumb_prefetch(
            &refs,
            0,
            &cached_4,
            &BTreeSet::new(),
            0,
            false,
            workspace_root.to_str(),
        );
        assert_eq!(batch_3.local_htmls.len(), 1);
        assert_eq!(batch_3.local_htmls[0].0, assets[4].key);

        // 5. Skeleton fallback extracts clean title & structural lines (excluding script/style)
        //    and preserves full 16:10 thumbnail stage height even when screenshot image is None.
        let skeleton = read_html_skeleton_blocking(&html_file).expect("skeleton must parse");
        assert_eq!(skeleton.title, "性能回归报告");
        let (card_title, card_lines) = html_skeleton_card_preview(&skeleton);
        assert_eq!(card_title, "性能回归报告");
        assert_eq!(card_lines.len(), 2);
        assert_eq!(card_lines[0], "首页渲染达标");
        assert_eq!(card_lines[1], "首屏 42ms");
        assert!(card_lines.iter().all(|l| !l.contains("console.log")));

        let skeleton_only_entry = CachedThumbEntry {
            image: None,
            natural_width: None,
            natural_height: None,
            html_skeleton: Some(skeleton),
            cache_hit: false,
            failed: true,
            owns_gpu_asset: true,
        };
        assert!(media_card_has_loaded_visual(
            &assets[4],
            Some(&skeleton_only_entry)
        ));
        assert_eq!(
            media_card_stage_height(
                110.0,
                media_card_has_loaded_visual(&assets[4], Some(&skeleton_only_entry)),
                false,
            ),
            110.0
        );

        // 6. When a 320x200 PNG snapshot IS cached, prepare_preview_image_bytes records exact
        //    natural dimensions so ObjectFit::Contain scale-down preserves 16:10 aspect ratio.
        let mut snap_png = Vec::new();
        image::DynamicImage::ImageRgba8(image::RgbaImage::from_pixel(
            320,
            200,
            image::Rgba([245, 245, 250, 255]),
        ))
        .write_to(
            &mut std::io::Cursor::new(&mut snap_png),
            image::ImageFormat::Png,
        )
        .unwrap();
        let decoded_snap = prepare_preview_image_bytes(ImageFormat::Png, snap_png)
            .expect("html snapshot png must prepare");
        assert_eq!(decoded_snap.natural_width, Some(320));
        assert_eq!(decoded_snap.natural_height, Some(200));
        let (sw, sh) = compute_media_thumb_scale_down_size(320, 200, 148.0, 88.0).unwrap();
        assert!((sh - 88.0).abs() < 1e-3);
        assert!((sw - 140.8).abs() < 1e-2);
        assert!((sw / sh - 1.6).abs() < 1e-3);

        let _ = std::fs::remove_dir_all(&workspace_root);
        let _ = std::fs::remove_dir_all(&external_dir);
    }

    #[test]
    fn wo183_session_assets_cache_400_turns_o1_hit_and_invalidation() {
        use workbench_core::model::{
            HarnessKind, ThreadRunState, ThreadSummary, ToolCallRecord, ToolStatus, TurnMetrics,
            WorkbenchStore,
        };

        let mut store = WorkbenchStore::empty_state();
        let mut transcript = Vec::with_capacity(1200);
        for turn in 0..400usize {
            let user_msg = if turn % 40 == 0 {
                format!("第 {turn} 轮请查看 @src/mod_{turn}.rs")
            } else {
                format!("第 {turn} 轮常规对话")
            };
            transcript.push(TranscriptItem::user(
                format!("u-{turn}"),
                user_msg,
                "10:00",
            ));
            transcript.push(TranscriptItem::tool_call(ToolCallRecord {
                id: format!("t-{turn}"),
                category: ToolCategory::Read,
                tool_name: "read_file".into(),
                summary: format!("读取 src/file_{turn}.rs"),
                status: ToolStatus::Succeeded,
                line_count: Some(20),
                duration_ms: Some(12),
                payload: ToolPayload::ReadResult {
                    path: format!("src/mod_{}.rs", turn % 10),
                    line_range: Some("1-20".into()),
                    preview: "fn main() {}".into(),
                },
                expanded: false,
            }));
            let asst_msg = if turn % 80 == 0 {
                format!("已生成图表 docs/chart_{turn}.png 供审阅。")
            } else {
                format!("第 {turn} 轮处理完成。")
            };
            transcript.push(TranscriptItem::assistant(
                format!("a-{turn}"),
                asst_msg,
                "10:01",
                false,
            ));
        }
        assert_eq!(transcript.len(), 1200);

        let thread = ThreadSummary {
            id: "thr-wo183-lib".into(),
            workspace_id: store.active_workspace_id.clone(),
            title: "400 轮资产库缓存压测".into(),
            harness: HarnessKind::Codex,
            native_session_id: None,
            model_id: None,
            thinking_level: None,
            state: ThreadRunState::Completed,
            updated_label: "刚刚".into(),
            updated_at_ms: 20_000,
            turn_metrics: TurnMetrics::default(),
            pending_interactions: Vec::new(),
            transcript,
            archived_history_pages: vec![vec![TranscriptItem::user(
                "u-arch-0",
                "更早归档引用 @docs/archive_spec.md",
                "09:00",
            )]],
            total_transcript_items: 1201,
            earliest_loaded_seq: Some(2),
            latest_loaded_seq: Some(1201),
            has_older_history: true,
            has_newer_history: false,
            transcript_loaded: true,
            turn_changes: Vec::new(),
            has_unread_changes: false,
            parent_thread_id: None,
            delegation_request_id: None,
            delegation_phase: None,
            permission_mode: None,
        };
        store.threads.push(thread);
        store.active_thread_id = Some("thr-wo183-lib".into());

        let scope = library_thread_scope(&store);
        let mut lib = LibraryPanelState::default();

        // First call computes raw assets + probe epoch once and matches full scan identically.
        let (assets_1, epoch_1, hit_1) =
            lib.cached_or_collect_session_assets(&store, Some("/repo"), 1, &scope);
        assert!(!hit_1);
        assert_eq!(lib.session_assets_rebuilds, 1);
        assert_eq!(
            assets_1.as_ref(),
            &collect_session_assets(&store, Some("/repo"))
        );
        assert_eq!(
            epoch_1,
            build_library_media_probe_epoch(&store, Some("/repo"), 1, &scope)
        );
        assert!(assets_1.iter().any(|a| a.display_path.ends_with("archive_spec.md")));

        // 30 steady-state frames hit O(1) cache and reuse the exact same Arc without rescanning.
        for _ in 0..30 {
            let (assets_n, epoch_n, hit_n) =
                lib.cached_or_collect_session_assets(&store, Some("/repo"), 1, &scope);
            assert!(hit_n, "steady-state library render must hit O(1) cache");
            assert!(
                Arc::ptr_eq(&assets_1, &assets_n),
                "cache hit must reuse Arc<Vec<SessionAsset>> without cloning"
            );
            assert_eq!(epoch_n, epoch_1);
        }
        assert_eq!(lib.session_assets_rebuilds, 1);

        // 1) Appending a new message referencing a new file invalidates cache & adds asset.
        store.threads[0].transcript.push(TranscriptItem::user(
            "u-400",
            "新增引用 @src/brand_new.rs",
            "10:15",
        ));
        let (assets_2, _, hit_2) =
            lib.cached_or_collect_session_assets(&store, Some("/repo"), 1, &scope);
        assert!(!hit_2);
        assert_eq!(lib.session_assets_rebuilds, 2);
        assert!(assets_2.iter().any(|a| a.display_path.ends_with("brand_new.rs")));
        assert_eq!(
            assets_2.as_ref(),
            &collect_session_assets(&store, Some("/repo"))
        );

        // 2) Streaming assistant update mentioning a generated image invalidates cache.
        store.threads[0].transcript.push(TranscriptItem::assistant(
            "a-400",
            "正在生成…",
            "10:16",
            true,
        ));
        let (_, _, hit_3) =
            lib.cached_or_collect_session_assets(&store, Some("/repo"), 1, &scope);
        assert!(!hit_3);
        store.threads[0]
            .transcript
            .last_mut()
            .unwrap()
            .append_assistant_delta(" 输出在 docs/streamed_plot.png");
        let (assets_4, _, hit_4) =
            lib.cached_or_collect_session_assets(&store, Some("/repo"), 1, &scope);
        assert!(!hit_4);
        assert!(
            assets_4
                .iter()
                .any(|a| a.display_path.ends_with("streamed_plot.png"))
        );

        // 3) Loading earlier archived history invalidates cache cleanly.
        assert_eq!(store.load_earlier_history("thr-wo183-lib"), 1);
        let (assets_5, _, hit_5) =
            lib.cached_or_collect_session_assets(&store, Some("/repo"), 1, &scope);
        assert!(!hit_5);
        assert_eq!(
            assets_5.as_ref(),
            &collect_session_assets(&store, Some("/repo"))
        );

        // 4) Editing composer draft with `@draft_ref.rs` or bumping changes_revision invalidates cache.
        let draft_key = store.active_composer_draft_key();
        let _ = store.set_draft(draft_key.as_deref(), "顺便看 @src/draft_ref.rs".into());
        let (assets_6, _, hit_6) =
            lib.cached_or_collect_session_assets(&store, Some("/repo"), 1, &scope);
        assert!(!hit_6);
        assert!(assets_6.iter().any(|a| a.display_path.ends_with("draft_ref.rs")));

        // 5) Switching workspace path invalidates cache even on the same thread.
        let (_, _, hit_7) =
            lib.cached_or_collect_session_assets(&store, Some("/other-repo"), 1, &scope);
        assert!(!hit_7);
        let (_, _, hit_8) =
            lib.cached_or_collect_session_assets(&store, Some("/other-repo"), 1, &scope);
        assert!(hit_8);
    }

    #[test]
    fn wo183_r1_mid_transcript_in_place_mutations_invalidate_library_assets_cache() {
        use workbench_core::model::{
            HarnessKind, PayloadBlobKind, PayloadSlice, PayloadSliceRange, SequencedTranscriptItem,
            ThreadRunState, ThreadSummary, ToolCallRecord, ToolStatus, TurnMetrics,
            WorkbenchStore,
        };

        let mut store = WorkbenchStore::empty_state();
        let mut transcript = Vec::with_capacity(1208);
        for turn in 0..400usize {
            let user_msg = if turn == 10 {
                "请检查历史引用 @src/a.rs 的实现".to_string()
            } else {
                format!("第 {turn} 轮对话")
            };
            transcript.push(TranscriptItem::user(
                format!("u-{turn}"),
                user_msg,
                "10:00",
            ));
            transcript.push(TranscriptItem::tool_call(ToolCallRecord {
                id: format!("t-{turn}"),
                category: ToolCategory::Read,
                tool_name: "read_file".into(),
                summary: format!("读取 src/base_{}.rs", turn % 4),
                status: ToolStatus::Succeeded,
                line_count: Some(10),
                duration_ms: Some(5),
                payload: ToolPayload::ReadResult {
                    path: format!("src/base_{}.rs", turn % 4),
                    line_range: Some("1-10".into()),
                    preview: "fn ok() {}".into(),
                },
                expanded: false,
            }));
            transcript.push(TranscriptItem::assistant(
                format!("a-{turn}"),
                format!("第 {turn} 轮完成。"),
                "10:01",
                false,
            ));
        }

        // Append 8 parallel tail tool calls so `t-parallel-slice` sits at `len - 8` and
        // `t-parallel-diff` sits at `len - 6` (strictly outside first / mid / last-4 sampling!).
        transcript.push(TranscriptItem::tool_call(ToolCallRecord {
            id: "t-parallel-slice".into(),
            category: ToolCategory::Exec,
            tool_name: "run_command".into(),
            summary: "运行导出脚本".into(),
            status: ToolStatus::Succeeded,
            line_count: None,
            duration_ms: Some(30),
            payload: ToolPayload::Command {
                command: "python export.py".into(),
                output: String::new(),
                exit_code: Some(0),
                cwd: None,
            },
            expanded: false,
        }));
        transcript.push(TranscriptItem::tool_call(ToolCallRecord {
            id: "t-parallel-pad-7".into(),
            category: ToolCategory::Read,
            tool_name: "read_file".into(),
            summary: "pad7".into(),
            status: ToolStatus::Succeeded,
            line_count: None,
            duration_ms: None,
            payload: ToolPayload::Text { detail: String::new() },
            expanded: false,
        }));
        transcript.push(TranscriptItem::tool_call(ToolCallRecord {
            id: "t-parallel-diff".into(),
            category: ToolCategory::Edit,
            tool_name: "edit_file".into(),
            summary: "编辑并行文件".into(),
            status: ToolStatus::Running,
            line_count: None,
            duration_ms: None,
            payload: ToolPayload::Diff { files: Vec::new() },
            expanded: false,
        }));
        for pad in 1..=5usize {
            transcript.push(TranscriptItem::tool_call(ToolCallRecord {
                id: format!("t-parallel-tail-{pad}"),
                category: ToolCategory::Read,
                tool_name: "read_file".into(),
                summary: format!("tail-{pad}"),
                status: ToolStatus::Running,
                line_count: None,
                duration_ms: None,
                payload: ToolPayload::Text { detail: String::new() },
                expanded: false,
            }));
        }
        let total_len = transcript.len();
        assert_eq!(total_len, 1208);
        assert_eq!(transcript[total_len - 6].id(), "t-parallel-diff");
        assert_eq!(transcript[total_len - 8].id(), "t-parallel-slice");

        let thread = ThreadSummary {
            id: "thr-wo183-r1-lib".into(),
            workspace_id: store.active_workspace_id.clone(),
            title: "R1 并行工具原地更新测试".into(),
            harness: HarnessKind::Codex,
            native_session_id: None,
            model_id: None,
            thinking_level: None,
            state: ThreadRunState::Running {
                action_summary: "并行执行工具中…".into(),
            },
            updated_label: "刚刚".into(),
            updated_at_ms: 50_000,
            turn_metrics: TurnMetrics::default(),
            pending_interactions: Vec::new(),
            transcript,
            archived_history_pages: Vec::new(),
            total_transcript_items: total_len,
            earliest_loaded_seq: Some(1),
            latest_loaded_seq: Some(total_len as i64),
            has_older_history: false,
            has_newer_history: false,
            transcript_loaded: true,
            turn_changes: Vec::new(),
            has_unread_changes: false,
            parent_thread_id: None,
            delegation_request_id: None,
            delegation_phase: None,
            permission_mode: None,
        };
        store.threads.push(thread);
        store.active_thread_id = Some("thr-wo183-r1-lib".into());

        let scope = library_thread_scope(&store);
        let mut lib = LibraryPanelState::default();
        let (assets_0, epoch_0, hit_0) =
            lib.cached_or_collect_session_assets(&store, Some("/repo"), 1, &scope);
        assert!(!hit_0);
        assert_eq!(lib.session_assets_rebuilds, 1);
        assert!(assets_0.iter().any(|a| a.display_path.ends_with("src/a.rs")));
        assert!(!assets_0.iter().any(|a| a.display_path.ends_with("src/parallel_done.rs")));

        // Steady-state hit before any mutation.
        let (assets_steady, _, hit_steady) =
            lib.cached_or_collect_session_assets(&store, Some("/repo"), 1, &scope);
        assert!(hit_steady);
        assert!(Arc::ptr_eq(&assets_0, &assets_steady));

        // 1) In-place upsert of tool at `len - 6` (Running -> Succeeded with confirmed Diff),
        //    preserving `transcript.len()` and `updated_at_ms`.
        let rev_before = store.transcript_revision;
        let diff_file = UnifiedDiffFile {
            path: "src/parallel_done.rs".into(),
            additions: 12,
            deletions: 3,
            confirmed: true,
            hunks: Vec::new(),
        };
        let upserted = SequencedTranscriptItem {
            item_seq: (total_len - 5) as i64,
            item: TranscriptItem::tool_call(ToolCallRecord {
                id: "t-parallel-diff".into(),
                category: ToolCategory::Edit,
                tool_name: "edit_file".into(),
                summary: "编辑并行文件".into(),
                status: ToolStatus::Succeeded,
                line_count: Some(15),
                duration_ms: Some(45),
                payload: ToolPayload::Diff {
                    files: vec![diff_file],
                },
                expanded: false,
            }),
        };
        let apply_res = store.apply_transcript_item_upserted("thr-wo183-r1-lib", upserted);
        assert!(apply_res.is_some());
        assert!(store.transcript_revision > rev_before);
        assert_eq!(store.threads[0].transcript.len(), total_len);
        assert_eq!(store.threads[0].updated_at_ms, 50_000);

        let (assets_1, epoch_1, hit_1) =
            lib.cached_or_collect_session_assets(&store, Some("/repo"), 1, &scope);
        assert!(!hit_1, "in-place tool completion at len-6 MUST invalidate Library cache");
        assert_eq!(lib.session_assets_rebuilds, 2);
        assert!(assets_1.iter().any(|a| a.display_path.ends_with("src/parallel_done.rs")));
        assert_eq!(epoch_1.succeeded_tool_count, epoch_0.succeeded_tool_count + 1);
        assert_eq!(assets_1.as_ref(), &collect_session_assets(&store, Some("/repo")));

        // 2) In-place `apply_payload_slice` at `len - 8` filling Command output with generated PNG.
        let slice_res = store.apply_payload_slice(PayloadSlice {
            thread_id: "thr-wo183-r1-lib".into(),
            item_id: "t-parallel-slice".into(),
            kind: PayloadBlobKind::CommandOutput,
            content: "Saved plot to docs/late_slice_chart.png\n".into(),
            range: PayloadSliceRange::Bytes {
                offset: 0,
                limit: 40,
            },
            next_cursor: 40,
            total_bytes: 40,
            total_lines: 1,
            has_more: false,
        });
        assert_eq!(slice_res, Some(total_len - 8));
        assert_eq!(store.threads[0].transcript.len(), total_len);

        let (assets_2, _, hit_2) =
            lib.cached_or_collect_session_assets(&store, Some("/repo"), 1, &scope);
        assert!(!hit_2, "apply_payload_slice at len-8 MUST invalidate Library cache");
        assert_eq!(lib.session_assets_rebuilds, 3);
        assert!(assets_2.iter().any(|a| a.display_path.ends_with("docs/late_slice_chart.png")));

        // 3) Equal-length in-place edit on historical UserMessage at index 30 (`@src/a.rs` -> `@src/b.rs`).
        if let TranscriptItem::UserMessage { content, .. } = &mut store.threads[0].transcript[30] {
            let before_len = content.len();
            *content = content.replace("@src/a.rs", "@src/b.rs");
            assert_eq!(content.len(), before_len);
        }
        store.bump_transcript_revision();

        let (assets_3, _, hit_3) =
            lib.cached_or_collect_session_assets(&store, Some("/repo"), 1, &scope);
        assert!(!hit_3, "equal-length historical UserMessage edit MUST invalidate Library cache");
        assert_eq!(lib.session_assets_rebuilds, 4);
        assert!(assets_3.iter().any(|a| a.display_path.ends_with("src/b.rs")));
        assert!(!assets_3.iter().any(|a| a.display_path.ends_with("src/a.rs")));

        // Subsequent steady-state frame hits O(1) cache again.
        let (assets_4, _, hit_4) =
            lib.cached_or_collect_session_assets(&store, Some("/repo"), 1, &scope);
        assert!(hit_4);
        assert!(Arc::ptr_eq(&assets_3, &assets_4));
    }
}
