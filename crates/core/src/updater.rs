//! Blocking GitCode / GitHub release checks and downloads. Call off the UI thread.

use std::cmp::Ordering;
use std::fs::{self, File};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use ring::digest::{Context, SHA256};
use serde::{Deserialize, Serialize};

pub const GITHUB_REPO: &str = "biground/Pocket4D";
pub const LATEST_RELEASE_API_URL: &str =
    "https://api.github.com/repos/biground/Pocket4D/releases/latest";
pub const LATEST_RELEASE_WEB_URL: &str =
    "https://github.com/biground/Pocket4D/releases/latest";
pub const RELEASE_DOWNLOAD_BASE_URL: &str =
    "https://github.com/biground/Pocket4D/releases/download";
pub const RELEASE_TAG_BASE_URL: &str =
    "https://github.com/biground/Pocket4D/releases/tag";

pub const GITCODE_LATEST_RELEASE_API_URL: &str =
    "https://api.gitcode.com/api/v5/repos/biground/Pocket4D/releases/latest";
pub const GITCODE_RELEASE_TAG_BASE_URL: &str =
    "https://gitcode.com/biground/Pocket4D/releases/tag";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum UpdateSource {
    #[default]
    Auto,
    #[serde(rename = "gitcode")]
    GitCode,
    #[serde(rename = "github")]
    GitHub,
}

impl UpdateSource {
    pub const ALL: [Self; 3] = [Self::Auto, Self::GitCode, Self::GitHub];

    pub const fn key(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::GitCode => "gitcode",
            Self::GitHub => "github",
        }
    }

    pub fn from_key(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "auto" => Some(Self::Auto),
            "gitcode" => Some(Self::GitCode),
            "github" => Some(Self::GitHub),
            _ => None,
        }
    }

    pub const fn label(self) -> &'static str {
        match self {
            Self::Auto => "自动",
            Self::GitCode => "GitCode 国内镜像",
            Self::GitHub => "GitHub 官方",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum UpdateMirror {
    #[serde(rename = "gitcode")]
    GitCode,
    #[default]
    #[serde(rename = "github")]
    GitHub,
}

impl UpdateMirror {
    pub const fn key(self) -> &'static str {
        match self {
            Self::GitCode => "gitcode",
            Self::GitHub => "github",
        }
    }

    pub const fn label(self) -> &'static str {
        match self {
            Self::GitCode => "GitCode 国内镜像",
            Self::GitHub => "GitHub 官方",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SemVer {
    pub major: u64,
    pub minor: u64,
    pub patch: u64,
    pub prerelease: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReleaseAssetInfo {
    pub name: String,
    #[serde(alias = "browser_download_url")]
    pub download_url: String,
    #[serde(alias = "size", default)]
    pub size_bytes: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpdateReleaseInfo {
    pub tag_name: String,
    pub name: String,
    pub body: String,
    pub html_url: String,
    pub published_at: String,
    pub target_asset: Option<ReleaseAssetInfo>,
    pub checksums_asset: Option<ReleaseAssetInfo>,
    pub is_installer: bool,
    #[serde(default)]
    pub source: UpdateMirror,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UpdateCheckOutcome {
    UpToDate {
        current: String,
        latest: String,
    },
    UpdateAvailable {
        current: String,
        release: UpdateReleaseInfo,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UpdateInstallAction {
    LaunchedInstallerAndShouldExit {
        installer_path: PathBuf,
    },
    OpenedDownloadFolder {
        file_path: PathBuf,
        instruction: String,
    },
}

fn numeric(id: &str) -> bool {
    !id.is_empty() && id.bytes().all(|b| b.is_ascii_digit())
}

fn valid_identifiers(value: &str, prerelease: bool) -> bool {
    value.split('.').all(|id| {
        !id.is_empty()
            && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
            && !(prerelease && numeric(id) && id.len() > 1 && id.starts_with('0'))
    })
}

pub fn parse_semver(raw: &str) -> Option<SemVer> {
    let raw = raw.trim();
    if let Some(revision) = raw.strip_prefix("dev-") {
        return valid_identifiers(revision, false).then(|| SemVer {
            major: 0,
            minor: 0,
            patch: 0,
            prerelease: Some("dev".into()),
        });
    }
    let mut version = raw.strip_prefix('v').unwrap_or(raw);
    if let Some((base, build)) = version.split_once('+') {
        if !valid_identifiers(build, false) {
            return None;
        }
        version = base;
    }
    let prerelease = if let Some((base, pre)) = version.split_once('-') {
        if !valid_identifiers(pre, true) {
            return None;
        }
        version = base;
        Some(pre.to_owned())
    } else {
        None
    };
    let mut parts = version.split('.');
    let mut next_number = || {
        let id = parts.next()?;
        if !numeric(id) || (id.len() > 1 && id.starts_with('0')) {
            return None;
        }
        id.parse::<u64>().ok()
    };
    let parsed = SemVer {
        major: next_number()?,
        minor: next_number()?,
        patch: next_number()?,
        prerelease,
    };
    parts.next().is_none().then_some(parsed)
}

// Numeric identifiers precede text. Compare digit counts first to avoid integer overflow.
fn prerelease_key(id: &str) -> (bool, usize, &str) {
    if numeric(id) {
        (false, id.len(), id)
    } else {
        (true, 0, id)
    }
}

pub fn is_version_newer(current: &str, latest: &str) -> bool {
    let (Some(a), Some(b)) = (parse_semver(current), parse_semver(latest)) else {
        return false;
    };
    match (a.major, a.minor, a.patch).cmp(&(b.major, b.minor, b.patch)) {
        Ordering::Less => true,
        Ordering::Greater => false,
        Ordering::Equal => match (a.prerelease, b.prerelease) {
            (Some(_), None) => true,
            (Some(x), Some(y)) => x
                .split('.')
                .map(prerelease_key)
                .cmp(y.split('.').map(prerelease_key))
                .is_lt(),
            _ => false,
        },
    }
}

pub fn select_platform_asset(
    assets: &[ReleaseAssetInfo],
    target_os: &str,
    target_arch: &str,
) -> (Option<ReleaseAssetInfo>, bool) {
    let find = |prefix: &str, suffix: &str| {
        assets.iter().find(|asset| {
            let name = &asset.name;
            name.starts_with(prefix)
                && name.ends_with(suffix)
                && name.len() > prefix.len() + suffix.len()
        })
    };
    let selected = match (target_os, target_arch) {
        ("windows", "x86_64") => {
            for prefix in ["p4d-windows-x64-", "sb-windows-x64-"] {
                if let Some(exe) = find(prefix, "-setup.exe").or_else(|| find(prefix, ".exe")) {
                    return (Some(exe.clone()), true);
                }
            }
            find("p4d-windows-x64-", ".zip").or_else(|| find("sb-windows-x64-", ".zip"))
        }
        ("macos", "aarch64" | "x86_64") => {
            let (primary, legacy) = if target_arch == "aarch64" {
                ("p4d-macos-arm64-", "sb-macos-arm64-")
            } else {
                ("p4d-macos-x64-", "sb-macos-x64-")
            };
            find(primary, ".zip")
                .or_else(|| find(primary, ".tar.gz"))
                .or_else(|| find(legacy, ".zip"))
                .or_else(|| find(legacy, ".tar.gz"))
        }
        ("linux", "x86_64") => find("p4d_", "_amd64.deb")
            .or_else(|| find("p4d-linux-x64-", ".deb"))
            .or_else(|| find("p4d-linux-x64-", ".tar.gz"))
            .or_else(|| find("sb_", "_amd64.deb"))
            .or_else(|| find("sb-linux-x64-", ".deb"))
            .or_else(|| find("sb-linux-x64-", ".tar.gz")),
        _ => None,
    };
    (selected.cloned(), false)
}

fn parse_https_host_and_path(url: &str) -> Option<(&str, &str)> {
    let trimmed = url.trim();
    if trimmed.is_empty() || trimmed.chars().any(|ch| ch.is_whitespace() || ch.is_control()) {
        return None;
    }
    let rest = strip_ascii_prefix(trimmed, "https://")?;
    let (authority, path) = match rest.find(['/', '?', '#']) {
        Some(idx) => (&rest[..idx], &rest[idx..]),
        None => (rest, ""),
    };
    if authority.is_empty() || authority.contains('@') {
        return None;
    }
    let host = if let Some((h, port)) = authority.split_once(':') {
        if port != "443" {
            return None;
        }
        h
    } else {
        authority
    };
    if host.is_empty()
        || host.starts_with('.')
        || host.ends_with('.')
        || host.contains("..")
        || !host
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'.')
    {
        return None;
    }
    Some((host, path))
}

fn is_https_url(url: &str) -> bool {
    parse_https_host_and_path(url).is_some()
}

fn is_allowed_download_host(host: &str) -> bool {
    let lower = host.to_ascii_lowercase();
    lower == "github.com"
        || lower == "api.github.com"
        || lower.ends_with(".githubusercontent.com")
        || lower == "gitcode.com"
        || lower == "api.gitcode.com"
        || lower == "raw.gitcode.com"
        || lower.ends_with(".gitcode.com")
        || lower == "myhuaweicloud.com"
        || lower.ends_with(".myhuaweicloud.com")
}

pub fn validate_download_url(url: &str) -> Result<(), String> {
    let Some((host, _)) = parse_https_host_and_path(url) else {
        return Err(format!("仅允许使用 HTTPS 更新下载地址：{url}"));
    };
    if !is_allowed_download_host(host) {
        return Err(format!("拒绝不受信任的更新下载域名：{host}"));
    }
    Ok(())
}

fn is_gitcode_source_archive_url(url: &str) -> bool {
    let Some((host, path)) = parse_https_host_and_path(url) else {
        return false;
    };
    host.eq_ignore_ascii_case("raw.gitcode.com")
        && path.to_ascii_lowercase().contains("/archive/")
}

pub fn parse_release_json_for_mirror(
    json_str: &str,
    target_os: &str,
    target_arch: &str,
    mirror: UpdateMirror,
) -> Result<UpdateReleaseInfo, String> {
    #[derive(Deserialize)]
    struct RawReleaseAsset {
        name: String,
        #[serde(alias = "browser_download_url")]
        download_url: String,
        #[serde(alias = "size", default)]
        size_bytes: u64,
        #[serde(rename = "type", default)]
        asset_type: Option<String>,
    }

    #[derive(Deserialize)]
    struct RawRelease {
        tag_name: String,
        name: Option<String>,
        body: Option<String>,
        #[serde(default)]
        html_url: Option<String>,
        published_at: Option<String>,
        created_at: Option<String>,
        #[serde(default)]
        assets: Vec<RawReleaseAsset>,
    }

    let mirror_name = match mirror {
        UpdateMirror::GitCode => "GitCode",
        UpdateMirror::GitHub => "GitHub",
    };
    let release: RawRelease = serde_json::from_str(json_str)
        .map_err(|err| format!("无法解析 {mirror_name} 发布信息：{err}"))?;
    let assets: Vec<ReleaseAssetInfo> = release
        .assets
        .into_iter()
        .filter(|asset| {
            !asset
                .asset_type
                .as_deref()
                .is_some_and(|t| t.eq_ignore_ascii_case("source"))
                && !is_gitcode_source_archive_url(&asset.download_url)
                && is_https_url(&asset.download_url)
        })
        .map(|asset| ReleaseAssetInfo {
            name: asset.name,
            download_url: asset.download_url,
            size_bytes: asset.size_bytes,
        })
        .collect();
    let (target_asset, is_installer) = select_platform_asset(&assets, target_os, target_arch);
    let checksums_asset = assets
        .into_iter()
        .find(|asset| asset.name.eq_ignore_ascii_case("SHA256SUMS.txt"));
    let html_url = release
        .html_url
        .as_deref()
        .map(str::trim)
        .filter(|url| !url.is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| {
            let base = match mirror {
                UpdateMirror::GitCode => GITCODE_RELEASE_TAG_BASE_URL,
                UpdateMirror::GitHub => RELEASE_TAG_BASE_URL,
            };
            format!("{base}/{}", release.tag_name)
        });
    let published_at = release
        .published_at
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or_else(|| {
            release
                .created_at
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
        })
        .unwrap_or_default()
        .to_owned();
    let name = release
        .name
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| release.tag_name.clone());
    Ok(UpdateReleaseInfo {
        name,
        tag_name: release.tag_name,
        body: release.body.unwrap_or_default(),
        html_url,
        published_at,
        target_asset,
        checksums_asset,
        is_installer,
        source: mirror,
    })
}

pub fn parse_github_release_json(
    json_str: &str,
    target_os: &str,
    target_arch: &str,
) -> Result<UpdateReleaseInfo, String> {
    parse_release_json_for_mirror(json_str, target_os, target_arch, UpdateMirror::GitHub)
}

pub fn parse_gitcode_release_json(
    json_str: &str,
    target_os: &str,
    target_arch: &str,
) -> Result<UpdateReleaseInfo, String> {
    parse_release_json_for_mirror(json_str, target_os, target_arch, UpdateMirror::GitCode)
}

fn strip_ascii_prefix<'a>(value: &'a str, prefix: &str) -> Option<&'a str> {
    let (head, tail) = value.split_at_checked(prefix.len())?;
    head.eq_ignore_ascii_case(prefix).then_some(tail)
}

fn is_safe_asset_filename(name: &str) -> bool {
    !name.is_empty()
        && name.trim() == name
        && !matches!(name, "." | "..")
        && !name.contains(['/', '\\', ':', '\0'])
        && !name.chars().any(char::is_control)
}

fn is_safe_release_tag(tag: &str) -> bool {
    !tag.is_empty()
        && !tag.contains(['/', '\\'])
        && !tag.contains("..")
        && !tag.chars().any(|ch| ch.is_whitespace() || ch.is_control())
        && parse_semver(tag).is_some()
}

pub fn extract_release_tag_from_location(location: &str) -> Option<String> {
    let location = location.trim();
    let rest = strip_ascii_prefix(location, RELEASE_TAG_BASE_URL)
        .and_then(|s| s.strip_prefix('/'))
        .or_else(|| {
            location
                .strip_prefix('/')
                .and_then(|s| strip_ascii_prefix(s, GITHUB_REPO))
                .and_then(|s| strip_ascii_prefix(s, "/releases/tag/"))
        })?;
    let raw_tag = rest.split(['?', '#']).next()?;
    let tag = raw_tag.strip_suffix('/').unwrap_or(raw_tag);
    is_safe_release_tag(tag).then(|| tag.to_owned())
}

pub fn extract_release_tag_from_headers(headers: &str) -> Result<String, String> {
    let location = headers
        .lines()
        .filter_map(|line| {
            let (name, value) = line.split_once(':')?;
            if name.trim().eq_ignore_ascii_case("location") {
                Some(value.trim())
            } else {
                None
            }
        })
        .next_back()
        .ok_or_else(|| "GitHub Release 页面响应头中缺少 Location 重定向地址".to_owned())?;
    extract_release_tag_from_location(location)
        .ok_or_else(|| format!("GitHub Release 重定向地址无效：{location}"))
}

pub fn parse_sha256sums_entries(sums_text: &str) -> Vec<(String, String)> {
    sums_text
        .lines()
        .filter_map(|line| {
            let (hash, rest) = line.split_once(' ')?;
            let name = rest.strip_prefix(' ').or_else(|| rest.strip_prefix('*'))?;
            (hash.len() == 64
                && hash.bytes().all(|b| b.is_ascii_hexdigit())
                && is_safe_asset_filename(name))
            .then(|| (hash.to_ascii_lowercase(), name.to_owned()))
        })
        .collect()
}

pub fn parse_sha256sums_for_file(sums_text: &str, filename: &str) -> Option<String> {
    parse_sha256sums_entries(sums_text)
        .into_iter()
        .find_map(|(hash, name)| name.eq_ignore_ascii_case(filename).then_some(hash))
}

pub fn parse_release_from_sha256sums(
    tag: &str,
    sums_text: &str,
    target_os: &str,
    target_arch: &str,
) -> Result<UpdateReleaseInfo, String> {
    if !is_safe_release_tag(tag) {
        return Err(format!("无效的发布版本标签：{tag}"));
    }
    let entries = parse_sha256sums_entries(sums_text);
    if entries.is_empty() {
        return Err(format!(
            "无法解析 {tag} 的 SHA256SUMS.txt：未找到有效的校验项"
        ));
    }
    let assets: Vec<ReleaseAssetInfo> = entries
        .into_iter()
        .map(|(_, filename)| ReleaseAssetInfo {
            download_url: format!("{RELEASE_DOWNLOAD_BASE_URL}/{tag}/{filename}"),
            name: filename,
            size_bytes: 0,
        })
        .collect();
    let (target_asset, is_installer) = select_platform_asset(&assets, target_os, target_arch);
    let checksums_asset = Some(ReleaseAssetInfo {
        name: "SHA256SUMS.txt".to_owned(),
        download_url: format!("{RELEASE_DOWNLOAD_BASE_URL}/{tag}/SHA256SUMS.txt"),
        size_bytes: 0,
    });
    Ok(UpdateReleaseInfo {
        tag_name: tag.to_owned(),
        name: tag.to_owned(),
        body: String::new(),
        html_url: format!("{RELEASE_TAG_BASE_URL}/{tag}"),
        published_at: String::new(),
        target_asset,
        checksums_asset,
        is_installer,
        source: UpdateMirror::GitHub,
    })
}

pub fn compute_file_sha256_hex(path: &Path) -> Result<String, String> {
    use std::fmt::Write as _;
    let read_error = |err| format!("无法读取更新包 {}：{err}", path.display());
    let mut file = File::open(path).map_err(read_error)?;
    let mut context = Context::new(&SHA256);
    let mut buffer = [0u8; 64 * 1024];
    loop {
        let count = file.read(&mut buffer).map_err(read_error)?;
        if count == 0 {
            break;
        }
        context.update(&buffer[..count]);
    }
    let mut hex = String::with_capacity(64);
    for byte in context.finish().as_ref() {
        write!(&mut hex, "{byte:02x}").unwrap();
    }
    Ok(hex)
}

fn curl_request(
    url: &str,
    current_version: &str,
    extra_args: &[&str],
    follow_redirects: bool,
    output: Option<File>,
) -> Result<Vec<u8>, String> {
    let mut command = Command::new("curl");
    crate::harness::apply_sanitized_harness_env(&mut command, &[]);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        command.creation_flags(CREATE_NO_WINDOW);
    }
    // Ignore local curlrc options and disallow non-HTTPS requests or redirects.
    command
        .args([
            "-q",
            if follow_redirects { "-fsSL" } else { "-fsS" },
            "--connect-timeout",
            "15",
            "--proto",
            "=https",
            "--proto-redir",
            "=https",
            "--globoff",
        ])
        .args(extra_args)
        .arg("--user-agent")
        .arg(format!("Pocket4D/{current_version}"))
        .arg("--")
        .arg(url);
    if let Some(file) = output {
        command.stdout(Stdio::from(file));
    }
    let response = command
        .output()
        .map_err(|err| format!("无法启动 curl：{err}"))?;
    if !response.status.success() {
        return Err(format!(
            "请求更新失败（{}）：{}",
            response.status,
            String::from_utf8_lossy(&response.stderr).trim()
        ));
    }
    Ok(response.stdout)
}

fn curl(url: &str, current_version: &str, output: Option<File>) -> Result<Vec<u8>, String> {
    curl_request(url, current_version, &[], true, output)
}

fn curl_text(url: &str, version: &str) -> Result<String, String> {
    String::from_utf8(curl(url, version, None)?)
        .map_err(|err| format!("更新信息不是有效的 UTF-8 文本：{err}"))
}

fn curl_api_text(url: &str, version: &str) -> Result<String, String> {
    let bytes = curl_request(
        url,
        version,
        &[
            "-H",
            "Accept: application/vnd.github+json",
            "-H",
            "X-GitHub-Api-Version: 2022-11-28",
        ],
        true,
        None,
    )?;
    String::from_utf8(bytes).map_err(|err| format!("更新信息不是有效的 UTF-8 文本：{err}"))
}

fn curl_gitcode_api_text(url: &str, version: &str) -> Result<String, String> {
    let bytes = curl_request(url, version, &["-H", "Accept: application/json"], true, None)?;
    String::from_utf8(bytes).map_err(|err| format!("更新信息不是有效的 UTF-8 文本：{err}"))
}

fn curl_head_headers(url: &str, version: &str) -> Result<String, String> {
    let bytes = curl_request(url, version, &["--head"], false, None)?;
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

fn format_combined_check_error(api_err: &str, fallback_err: &str) -> String {
    if api_err.contains("403") {
        format!(
            "GitHub API 限流（403），且零限流降级通道检查失败：{fallback_err}（API 原始错误：{api_err}）"
        )
    } else {
        format!("GitHub API 检查失败：{api_err}；降级通道亦失败：{fallback_err}")
    }
}

fn is_release_complete(release: &UpdateReleaseInfo) -> bool {
    release.target_asset.is_some() && release.checksums_asset.is_some()
}

fn resolve_latest_release(
    fetch_api: impl FnOnce() -> Result<UpdateReleaseInfo, String>,
    fetch_fallback: impl FnOnce() -> Result<UpdateReleaseInfo, String>,
) -> Result<UpdateReleaseInfo, String> {
    match fetch_api() {
        Ok(release) => Ok(release),
        Err(api_err) => fetch_fallback()
            .map_err(|fallback_err| format_combined_check_error(&api_err, &fallback_err)),
    }
}

fn resolve_release_for_source(
    source: UpdateSource,
    current_version: &str,
    fetch_gitcode: impl FnOnce() -> Result<UpdateReleaseInfo, String>,
    fetch_github: impl FnOnce() -> Result<UpdateReleaseInfo, String>,
) -> Result<UpdateReleaseInfo, String> {
    match source {
        UpdateSource::GitCode => fetch_gitcode(),
        UpdateSource::GitHub => fetch_github(),
        UpdateSource::Auto => match fetch_gitcode() {
            Ok(gitcode_release) if is_release_complete(&gitcode_release) => {
                if is_version_newer(current_version, &gitcode_release.tag_name) {
                    Ok(gitcode_release)
                } else {
                    match fetch_github() {
                        Ok(github_release)
                            if is_release_complete(&github_release)
                                && is_version_newer(
                                    &gitcode_release.tag_name,
                                    &github_release.tag_name,
                                ) =>
                        {
                            Ok(github_release)
                        }
                        _ => Ok(gitcode_release),
                    }
                }
            }
            Ok(incomplete_gitcode) => match fetch_github() {
                Ok(github_release) => Ok(github_release),
                Err(_) => Ok(incomplete_gitcode),
            },
            Err(gitcode_err) => fetch_github().map_err(|github_err| {
                format!(
                    "GitCode 国内镜像检查失败：{gitcode_err}；已自动回退 GitHub 但仍失败：{github_err}"
                )
            }),
        },
    }
}

fn fetch_latest_release_via_gitcode(
    current_version: &str,
    target_os: &str,
    target_arch: &str,
) -> Result<UpdateReleaseInfo, String> {
    let json = curl_gitcode_api_text(GITCODE_LATEST_RELEASE_API_URL, current_version)?;
    parse_gitcode_release_json(&json, target_os, target_arch)
}

fn fetch_latest_release_via_api(
    current_version: &str,
    target_os: &str,
    target_arch: &str,
) -> Result<UpdateReleaseInfo, String> {
    let json = curl_api_text(LATEST_RELEASE_API_URL, current_version)?;
    parse_github_release_json(&json, target_os, target_arch)
}

fn fetch_latest_release_via_web_fallback(
    current_version: &str,
    target_os: &str,
    target_arch: &str,
) -> Result<UpdateReleaseInfo, String> {
    let headers = curl_head_headers(LATEST_RELEASE_WEB_URL, current_version)?;
    let tag = extract_release_tag_from_headers(&headers)?;
    let checksums_url = format!("{RELEASE_DOWNLOAD_BASE_URL}/{tag}/SHA256SUMS.txt");
    let sums_text = curl_text(&checksums_url, current_version)?;
    parse_release_from_sha256sums(&tag, &sums_text, target_os, target_arch)
}

fn fetch_latest_release_via_github(
    current_version: &str,
    target_os: &str,
    target_arch: &str,
) -> Result<UpdateReleaseInfo, String> {
    resolve_latest_release(
        || fetch_latest_release_via_api(current_version, target_os, target_arch),
        || fetch_latest_release_via_web_fallback(current_version, target_os, target_arch),
    )
}

pub fn check_latest_release_with_source(
    current_version: &str,
    source: UpdateSource,
) -> Result<UpdateCheckOutcome, String> {
    let target_os = std::env::consts::OS;
    let target_arch = std::env::consts::ARCH;
    let release = resolve_release_for_source(
        source,
        current_version,
        || fetch_latest_release_via_gitcode(current_version, target_os, target_arch),
        || fetch_latest_release_via_github(current_version, target_os, target_arch),
    )?;
    let current = current_version.to_owned();
    if is_version_newer(&current, &release.tag_name) {
        Ok(UpdateCheckOutcome::UpdateAvailable { current, release })
    } else {
        Ok(UpdateCheckOutcome::UpToDate {
            current,
            latest: release.tag_name,
        })
    }
}

pub fn check_latest_release(current_version: &str) -> Result<UpdateCheckOutcome, String> {
    check_latest_release_with_source(current_version, UpdateSource::Auto)
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

// Only publish complete files. Never truncate an existing package or follow a stale .part symlink.
fn stage_download(
    path: &Path,
    expected: Option<&str>,
    download: impl FnOnce(File) -> Result<(), String>,
) -> Result<(), String> {
    let part = path.with_added_extension(format!("{}.part", std::process::id()));
    let file = File::create_new(&part)
        .map_err(|err| format!("无法创建临时文件 {}：{err}", part.display()))?;
    let result = download(file).and_then(|()| {
        if let Some(expected) = expected {
            let actual = compute_file_sha256_hex(&part)?;
            if !constant_time_eq(actual.as_bytes(), expected.as_bytes()) {
                return Err(format!(
                    "更新包 SHA-256 校验失败，预期 {expected}，实际 {actual}"
                ));
            }
        }
        fs::rename(&part, path).map_err(|err| format!("无法保存更新包 {}：{err}", path.display()))
    });
    result.map_err(|error| match fs::remove_file(&part) {
        Ok(()) => error,
        Err(err) => format!("{error}；无法删除临时文件 {}：{err}", part.display()),
    })
}

pub fn github_fallback_release(release: &UpdateReleaseInfo) -> Option<UpdateReleaseInfo> {
    if !is_safe_release_tag(&release.tag_name) {
        return None;
    }
    let asset = release.target_asset.as_ref()?;
    if !is_safe_asset_filename(&asset.name) {
        return None;
    }
    let tag = &release.tag_name;
    Some(UpdateReleaseInfo {
        tag_name: release.tag_name.clone(),
        name: release.name.clone(),
        body: release.body.clone(),
        html_url: format!("{RELEASE_TAG_BASE_URL}/{tag}"),
        published_at: release.published_at.clone(),
        target_asset: Some(ReleaseAssetInfo {
            name: asset.name.clone(),
            download_url: format!("{RELEASE_DOWNLOAD_BASE_URL}/{tag}/{}", asset.name),
            size_bytes: asset.size_bytes,
        }),
        checksums_asset: Some(ReleaseAssetInfo {
            name: "SHA256SUMS.txt".to_owned(),
            download_url: format!("{RELEASE_DOWNLOAD_BASE_URL}/{tag}/SHA256SUMS.txt"),
            size_bytes: 0,
        }),
        is_installer: release.is_installer,
        source: UpdateMirror::GitHub,
    })
}

pub fn download_and_verify_release(
    release: &UpdateReleaseInfo,
    dest_dir: &Path,
) -> Result<PathBuf, String> {
    let asset = release
        .target_asset
        .as_ref()
        .ok_or("此版本没有适用于当前平台的更新包")?;
    let name = asset.name.as_str();
    if !is_safe_asset_filename(name) {
        return Err(format!("更新包文件名无效：{name}"));
    }
    let checksums = release
        .checksums_asset
        .as_ref()
        .ok_or("发布页缺少 SHA256SUMS.txt，无法校验更新包")?;
    validate_download_url(&asset.download_url)?;
    validate_download_url(&checksums.download_url)?;
    fs::create_dir_all(dest_dir)
        .map_err(|err| format!("无法创建下载目录 {}：{err}", dest_dir.display()))?;
    // P4D_APP_VERSION is scoped to the app crate. The release job supplies the same tag to core.
    let version = option_env!("RELEASE_TAG")
        .map(str::trim)
        .filter(|tag| !tag.is_empty())
        .unwrap_or(env!("CARGO_PKG_VERSION"));
    let sums = curl_text(&checksums.download_url, version)?;
    let expected = parse_sha256sums_for_file(&sums, name)
        .ok_or_else(|| format!("SHA256SUMS.txt 中没有 {name} 的有效 SHA-256 校验值"))?;
    let path = dest_dir.join(name);
    stage_download(&path, Some(&expected), |file| {
        curl(&asset.download_url, version, Some(file)).map(|_| ())
    })?;
    Ok(path)
}

pub fn download_and_verify_release_with_source(
    release: &UpdateReleaseInfo,
    dest_dir: &Path,
    source: UpdateSource,
) -> Result<(PathBuf, UpdateMirror), String> {
    match download_and_verify_release(release, dest_dir) {
        Ok(path) => Ok((path, release.source)),
        Err(gitcode_err)
            if source == UpdateSource::Auto && release.source == UpdateMirror::GitCode =>
        {
            let Some(fallback) = github_fallback_release(release) else {
                return Err(gitcode_err);
            };
            download_and_verify_release(&fallback, dest_dir)
                .map(|path| (path, UpdateMirror::GitHub))
                .map_err(|github_err| {
                    format!(
                        "GitCode 国内镜像下载失败：{gitcode_err}；已自动回退 GitHub 但仍失败：{github_err}"
                    )
                })
        }
        Err(err) => Err(err),
    }
}

pub fn launch_downloaded_update(
    file_path: &Path,
    is_installer: bool,
) -> Result<UpdateInstallAction, String> {
    let path = std::path::absolute(file_path).map_err(|err| format!("更新包路径无效：{err}"))?;
    if !path.is_file() {
        return Err(format!("找不到更新包：{}", path.display()));
    }
    #[cfg(windows)]
    if is_installer {
        Command::new(&path)
            .args(["/SILENT", "/CLOSEAPPLICATIONS", "/RESTARTAPPLICATIONS"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|err| format!("无法启动更新安装程序：{err}"))?;
        return Ok(UpdateInstallAction::LaunchedInstallerAndShouldExit {
            installer_path: path,
        });
    }
    #[cfg(not(windows))]
    let _ = is_installer;

    let instruction = reveal_download(&path).map_err(|err| format!("无法打开下载目录：{err}"))?;
    Ok(UpdateInstallAction::OpenedDownloadFolder {
        file_path: path,
        instruction: instruction.to_owned(),
    })
}

#[cfg(windows)]
fn reveal_download(path: &Path) -> std::io::Result<&'static str> {
    let mut explorer = Command::new("explorer.exe");
    if path.as_os_str().as_encoded_bytes().contains(&b',') {
        explorer.arg(path.parent().unwrap_or(path));
    } else {
        explorer.arg("/select,").arg(path);
    }
    explorer.spawn()?;
    Ok("请退出应用，解压下载的 ZIP 包，替换原便携版文件后运行 p4d.exe。")
}

#[cfg(target_os = "macos")]
fn reveal_download(path: &Path) -> std::io::Result<&'static str> {
    if !Command::new("open").arg("-R").arg(path).status()?.success() {
        return Err(std::io::Error::other("Finder 未能显示更新包"));
    }
    if path.extension().is_some_and(|ext| ext == "zip") {
        Ok("请退出应用，解压后将 Pocket4D.app 拖入“应用程序”并替换旧版。")
    } else {
        Ok("请退出应用，解压下载的压缩包并替换旧版可执行文件。")
    }
}

#[cfg(not(any(windows, target_os = "macos")))]
fn reveal_download(path: &Path) -> std::io::Result<&'static str> {
    let parent = path
        .parent()
        .ok_or_else(|| std::io::Error::other("找不到下载目录"))?;
    if !Command::new("xdg-open").arg(parent).status()?.success() {
        return Err(std::io::Error::other("xdg-open 未能打开下载目录"));
    }
    if path.extension().is_some_and(|ext| ext == "deb") {
        Ok("请退出应用，双击下载的 .deb 安装包并按提示升级。")
    } else {
        Ok("请退出应用，解压后在新目录中运行 ./install.sh 完成升级。")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    const ABC_SHA256: &str = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";

    #[test]
    fn parses_release_tags_and_rejects_invalid_versions() {
        assert_eq!(parse_semver("v0.1.0"), parse_semver("0.1.0"));
        assert_eq!(
            parse_semver("v1.2.3-rc.1+build.9"),
            Some(SemVer {
                major: 1,
                minor: 2,
                patch: 3,
                prerelease: Some("rc.1".into()),
            })
        );
        assert!(is_version_newer("dev-7e20a7f", "v0.1.0"));
        for bad in [
            "",
            "v",
            "1.2",
            "1.2.3.4",
            "01.2.3",
            "1.2.3-rc..1",
            "1.2.3-01",
            "1.2.3+",
        ] {
            assert_eq!(parse_semver(bad), None);
            assert!(!is_version_newer(bad, "v2.0.0"));
            assert!(!is_version_newer("v1.0.0", bad));
        }
    }

    #[test]
    fn compares_semver_precedence_ignoring_build_metadata() {
        let versions = [
            "1.9.9",
            "2.0.0-alpha",
            "2.0.0-alpha.1",
            "2.0.0-alpha.beta",
            "2.0.0-rc.2",
            "2.0.0-rc.10",
            "v2.0.0",
            "2.0.1",
            "2.1.0",
            "10.0.0",
        ];
        for pair in versions.windows(2) {
            assert!(is_version_newer(pair[0], pair[1]));
            assert!(!is_version_newer(pair[1], pair[0]));
        }
        assert!(!is_version_newer("v1.2.3+1", "1.2.3+2"));
    }

    fn asset(name: &str) -> ReleaseAssetInfo {
        ReleaseAssetInfo {
            name: name.into(),
            download_url: format!("https://example.org/{name}"),
            size_bytes: 3,
        }
    }

    #[test]
    fn windows_prefers_setup_then_exe_then_zip() {
        let zip = asset("p4d-windows-x64-v1.zip");
        let exe = asset("p4d-windows-x64-v1.exe");
        let setup = asset("p4d-windows-x64-v1-setup.exe");
        let assets = [zip.clone(), exe.clone(), setup.clone()];
        let select = |items: &[ReleaseAssetInfo]| select_platform_asset(items, "windows", "x86_64");
        assert_eq!(select(&assets), (Some(setup.clone()), true));
        assert_eq!(select(&assets[..2]), (Some(exe), true));
        assert_eq!(select(&assets[..1]), (Some(zip), false));
        assert_eq!(
            select_platform_asset(&assets, "windows", "aarch64"),
            (None, false)
        );
        // Legacy sb-* fallback still recognized during transition; p4d-* takes precedence.
        let legacy_setup = asset("sb-windows-x64-v1-setup.exe");
        assert_eq!(
            select(std::slice::from_ref(&legacy_setup)),
            (Some(legacy_setup.clone()), true)
        );
        assert_eq!(select(&[legacy_setup, setup.clone()]), (Some(setup), true));
    }

    #[test]
    fn macos_prefers_zip_for_the_requested_architecture() {
        let tar = asset("p4d-macos-arm64-v1.tar.gz");
        let intel = asset("p4d-macos-x64-v1.zip");
        let arm = asset("p4d-macos-arm64-v1.zip");
        let assets = [tar.clone(), intel.clone(), arm.clone()];
        assert_eq!(
            select_platform_asset(&assets, "macos", "aarch64"),
            (Some(arm), false)
        );
        assert_eq!(
            select_platform_asset(&assets[..2], "macos", "aarch64"),
            (Some(tar), false)
        );
        assert_eq!(
            select_platform_asset(&assets, "macos", "x86_64"),
            (Some(intel), false)
        );
        // Legacy sb-* fallback remains supported during transition.
        let legacy_arm = asset("sb-macos-arm64-v1.zip");
        assert_eq!(
            select_platform_asset(std::slice::from_ref(&legacy_arm), "macos", "aarch64"),
            (Some(legacy_arm), false)
        );
    }

    #[test]
    fn linux_prefers_either_deb_naming_scheme_to_tar() {
        let tar = asset("p4d-linux-x64-v1.tar.gz");
        for name in ["p4d_1.0.0_amd64.deb", "p4d-linux-x64-v1.deb"] {
            let deb = asset(name);
            let assets = [tar.clone(), deb.clone()];
            assert_eq!(
                select_platform_asset(&assets, "linux", "x86_64"),
                (Some(deb), false)
            );
        }
        assert_eq!(
            select_platform_asset(std::slice::from_ref(&tar), "linux", "x86_64"),
            (Some(tar), false)
        );
        // Legacy sb_* deb fallback remains supported during transition.
        let legacy_deb = asset("sb_1.0.0_amd64.deb");
        assert_eq!(
            select_platform_asset(std::slice::from_ref(&legacy_deb), "linux", "x86_64"),
            (Some(legacy_deb), false)
        );
    }

    #[test]
    fn parses_github_release_and_locates_checksums() {
        let json = r#"{
            "tag_name":"v1.2.3", "name":"Pocket4D", "body":"notes", "html_url":"https://example.org",
            "published_at":"2026-01-01T00:00:00Z",
            "assets":[
                {"name":"SHA256SUMS.txt","browser_download_url":"https://example.org/SHA256SUMS.txt","size":3},
                {"name":"p4d-windows-x64-v1.2.3-setup.exe","browser_download_url":"https://example.org/p4d-windows-x64-v1.2.3-setup.exe","size":3}
            ]
        }"#;
        let info = parse_github_release_json(json, "windows", "x86_64").unwrap();
        assert_eq!(info.tag_name, "v1.2.3");
        assert_eq!(info.body, "notes");
        assert_eq!(
            info.target_asset,
            Some(asset("p4d-windows-x64-v1.2.3-setup.exe"))
        );
        assert!(info.is_installer);
        assert_eq!(info.checksums_asset, Some(asset("SHA256SUMS.txt")));
        assert!(parse_github_release_json("{}", "linux", "x86_64").is_err());
    }

    #[test]
    fn parses_text_and_binary_checksums_with_exact_names() {
        let sums = format!(
            "{}  P4D.zip\r\n{ABC_SHA256} *setup.exe\n",
            ABC_SHA256.to_uppercase()
        );
        for name in ["p4d.zip", "setup.exe"] {
            assert_eq!(
                parse_sha256sums_for_file(&sums, name).as_deref(),
                Some(ABC_SHA256)
            );
        }
        assert_eq!(parse_sha256sums_for_file(&sums, "up.exe"), None);
        assert_eq!(
            parse_sha256sums_for_file(&format!("{}  x", "z".repeat(64)), "x"),
            None
        );
        assert_eq!(parse_sha256sums_for_file("abc  x", "x"), None);
    }

    #[test]
    fn rejects_missing_or_unsafe_assets_before_downloading() {
        let mut info = parse_github_release_json(
            r#"{"tag_name":"v1.0.0","name":null,"body":null,"assets":[]}"#,
            "linux",
            "x86_64",
        )
        .unwrap();
        assert_eq!(info.name, "v1.0.0");
        assert!(info.target_asset.is_none());
        assert!(info.checksums_asset.is_none());
        let dest = std::env::temp_dir();
        assert!(
            download_and_verify_release(&info, &dest)
                .unwrap_err()
                .contains("当前平台")
        );
        for name in ["../p4d.zip", r"..\p4d.zip", "C:p4d.zip"] {
            info.target_asset = Some(asset(name));
            assert!(
                download_and_verify_release(&info, &dest)
                    .unwrap_err()
                    .contains("文件名")
            );
        }
    }

    #[test]
    fn publishes_verified_file_and_discards_tampered_download() {
        let dir = std::env::temp_dir().join(format!("p4d-update-test-{}", std::process::id()));
        fs::create_dir(&dir).unwrap();
        let path = dir.join("p4d.zip");
        let save = |data: &[u8]| {
            stage_download(&path, Some(ABC_SHA256), |mut file| {
                file.write_all(data).map_err(|err| err.to_string())
            })
        };
        save(b"abc").unwrap();
        assert_eq!(compute_file_sha256_hex(&path).unwrap(), ABC_SHA256);
        assert!(save(b"abd").unwrap_err().contains("SHA-256"));
        let interrupted = stage_download(&path, None, |mut file| {
            file.write_all(b"incomplete").unwrap();
            Err("interrupted".into())
        });
        assert_eq!(interrupted, Err("interrupted".into()));
        assert_eq!(fs::read(&path).unwrap().as_slice(), b"abc");
        fs::remove_file(path).unwrap();
        fs::remove_dir(dir).unwrap(); // Fails if any partial file was left behind.
    }

    #[test]
    fn extracts_release_tag_from_web_redirect_headers() {
        let proxy_headers = concat!(
            "HTTP/1.1 200 Connection established\r\n\r\n",
            "HTTP/1.1 302 Found\r\n",
            "Location: https://github.com/biground/Pocket4D/releases/tag/v0.1.2\r\n",
            "Content-Length: 0\r\n"
        );
        assert_eq!(
            extract_release_tag_from_headers(proxy_headers).as_deref(),
            Ok("v0.1.2")
        );

        let http2_headers = "HTTP/2 302\nlocation: https://github.com/biground/Pocket4D/releases/tag/v1.2.3-rc.1/?ref=latest#notes\n";
        assert_eq!(
            extract_release_tag_from_headers(http2_headers).as_deref(),
            Ok("v1.2.3-rc.1")
        );

        let relative_headers = "HTTP/1.1 302 Found\r\nLocation: /biground/Pocket4D/releases/tag/v0.2.0/\r\n";
        assert_eq!(
            extract_release_tag_from_headers(relative_headers).as_deref(),
            Ok("v0.2.0")
        );

        let multi_hop = concat!(
            "HTTP/1.1 301 Moved Permanently\r\n",
            "Location: https://github.com/biground/Pocket4D/releases/latest\r\n\r\n",
            "HTTP/1.1 302 Found\r\n",
            "Location: https://github.com/biground/Pocket4D/releases/tag/v0.3.0\r\n"
        );
        assert_eq!(
            extract_release_tag_from_headers(multi_hop).as_deref(),
            Ok("v0.3.0")
        );

        assert!(extract_release_tag_from_headers("HTTP/1.1 200 OK\r\nContent-Length: 0\r\n").is_err());

        for bad_location in [
            "https://evil.com/biground/Pocket4D/releases/tag/v0.1.2",
            "https://github.com.evil.com/biground/Pocket4D/releases/tag/v0.1.2",
            "http://github.com/biground/Pocket4D/releases/tag/v0.1.2",
            "https://github.com/other/repo/releases/tag/v0.1.2",
            "https://github.com/biground/Pocket4D/releases",
            "https://github.com/biground/Pocket4D/releases/tag/",
            "https://github.com/biground/Pocket4D/releases/tag/..",
            "https://github.com/biground/Pocket4D/releases/tag/v0.1.2/extra",
            "https://github.com/biground/Pocket4D/releases/tag/v0.1.2//",
            r"https://github.com/biground/Pocket4D/releases/tag/v0.1.2\..\x",
            "https://github.com/biground/Pocket4D/releases/tag/not-semver",
            "https://github.com/biground/Pocket4D/releases/tag/ v0.1.2",
            "https://github.com/biground/Pocket4D/releases/tag/v0.1.2\t?x=1",
        ] {
            assert_eq!(
                extract_release_tag_from_location(bad_location),
                None,
                "expected rejection for {bad_location:?}"
            );
        }
    }

    #[test]
    fn parses_sha256sums_entries_and_filters_unsafe_filenames() {
        let sums = format!(
            "{}  p4d-windows-x64-v0.1.2-setup.exe\r\n\
             {ABC_SHA256} *p4d-windows-x64-v0.1.2.zip\n\
             {ABC_SHA256}  \n\
             {ABC_SHA256}   leading-space.zip\n\
             {ABC_SHA256}  .\n\
             {ABC_SHA256}  ..\n\
             {ABC_SHA256}  ../evil.zip\n\
             {ABC_SHA256}  ..\\evil.zip\n\
             {ABC_SHA256}  dir/nested.zip\n\
             {ABC_SHA256}  C:drive.zip\n\
             {ABC_SHA256}  nul\0byte.zip\n\
             {ABC_SHA256}  tab\tchar.zip\n\
             short  valid.zip\n\
             {}  nonhex.zip\n",
            ABC_SHA256.to_uppercase(),
            "g".repeat(64),
        );
        let entries = parse_sha256sums_entries(&sums);
        assert_eq!(
            entries,
            vec![
                (
                    ABC_SHA256.to_owned(),
                    "p4d-windows-x64-v0.1.2-setup.exe".to_owned(),
                ),
                (
                    ABC_SHA256.to_owned(),
                    "p4d-windows-x64-v0.1.2.zip".to_owned(),
                ),
            ]
        );
    }

    #[test]
    fn builds_release_info_from_sha256sums_fallback() {
        let sums = format!(
            "{ABC_SHA256}  p4d-linux-x64-v0.1.2.tar.gz\n\
             {ABC_SHA256}  p4d-windows-x64-v0.1.2-setup.exe\n\
             {ABC_SHA256}  p4d-windows-x64-v0.1.2.zip\n\
             {ABC_SHA256}  p4d_0.1.2_amd64.deb\n"
        );

        let win = parse_release_from_sha256sums("v0.1.2", &sums, "windows", "x86_64").unwrap();
        assert_eq!(win.tag_name, "v0.1.2");
        assert_eq!(win.name, "v0.1.2");
        assert_eq!(win.body, "");
        assert_eq!(win.published_at, "");
        assert_eq!(
            win.html_url,
            "https://github.com/biground/Pocket4D/releases/tag/v0.1.2"
        );
        assert!(win.is_installer);
        assert_eq!(
            win.target_asset,
            Some(ReleaseAssetInfo {
                name: "p4d-windows-x64-v0.1.2-setup.exe".into(),
                download_url: "https://github.com/biground/Pocket4D/releases/download/v0.1.2/p4d-windows-x64-v0.1.2-setup.exe".into(),
                size_bytes: 0,
            })
        );
        assert_eq!(
            win.checksums_asset,
            Some(ReleaseAssetInfo {
                name: "SHA256SUMS.txt".into(),
                download_url: "https://github.com/biground/Pocket4D/releases/download/v0.1.2/SHA256SUMS.txt".into(),
                size_bytes: 0,
            })
        );

        let linux = parse_release_from_sha256sums("v0.1.2", &sums, "linux", "x86_64").unwrap();
        assert!(!linux.is_installer);
        assert_eq!(
            linux.target_asset.as_ref().map(|a| a.name.as_str()),
            Some("p4d_0.1.2_amd64.deb")
        );

        let mac = parse_release_from_sha256sums("v0.1.2", &sums, "macos", "aarch64").unwrap();
        assert_eq!(mac.target_asset, None);
        assert!(!mac.is_installer);
        assert!(mac.checksums_asset.is_some());

        assert!(parse_release_from_sha256sums("../v0.1.2", &sums, "windows", "x86_64").is_err());
        assert!(parse_release_from_sha256sums("v0.1.2", "<html>not sums</html>", "windows", "x86_64").is_err());
    }

    #[test]
    fn resolves_latest_release_with_fallback_and_merged_errors() {
        let api_release = UpdateReleaseInfo {
            tag_name: "v0.1.2".into(),
            name: "v0.1.2".into(),
            body: "release notes".into(),
            html_url: "https://github.com/biground/Pocket4D/releases/tag/v0.1.2".into(),
            published_at: "2026-12-22T00:00:00Z".into(),
            target_asset: None,
            checksums_asset: None,
            is_installer: false,
            source: UpdateMirror::GitHub,
        };
        let fallback_release = UpdateReleaseInfo {
            body: String::new(),
            published_at: String::new(),
            ..api_release.clone()
        };

        let ok = resolve_latest_release(
            || Ok(api_release.clone()),
            || unreachable!("fallback should not run when API succeeds"),
        )
        .unwrap();
        assert_eq!(ok, api_release);

        let recovered = resolve_latest_release(
            || Err("请求更新失败（exit code: 22）：curl: (22) The requested URL returned error: 403".into()),
            || Ok(fallback_release.clone()),
        )
        .unwrap();
        assert_eq!(recovered, fallback_release);

        let rate_limit_both_failed = resolve_latest_release(
            || Err("请求更新失败（exit code: 22）：curl: (22) The requested URL returned error: 403".into()),
            || Err("请求更新失败（exit code: 28）：timeout".into()),
        )
        .unwrap_err();
        assert!(rate_limit_both_failed.contains("403"));
        assert!(rate_limit_both_failed.contains("限流"));
        assert!(rate_limit_both_failed.contains("timeout"));

        let network_both_failed = resolve_latest_release(
            || Err("dns failure".into()),
            || Err("connection refused".into()),
        )
        .unwrap_err();
        assert!(network_both_failed.contains("dns failure"));
        assert!(network_both_failed.contains("connection refused"));
        assert!(!network_both_failed.contains("限流"));
    }

    #[test]
    fn wo203_parses_gitcode_release_json_missing_size_html_url_and_ignores_archives() {
        let gitcode_json = r#"{
            "tag_name": "v0.2.3",
            "target_commitish": "5751f95fc3279418dd506670824798107291508e",
            "prerelease": false,
            "name": "v0.2.3",
            "body": "Pocket4D v0.2.3 中文发布说明",
            "created_at": "2027-01-01T01:57:36+08:00",
            "assets": [
                {
                    "browser_download_url": "https://raw.gitcode.com/biground/Pocket4D/archive/refs/heads/v0.2.3.zip",
                    "name": "p4d-windows-x64-v0.2.3.zip",
                    "type": "source"
                },
                {
                    "browser_download_url": "https://raw.gitcode.com/biground/Pocket4D/archive/refs/tags/v0.2.3.tar.gz",
                    "name": "p4d-linux-x64-v0.2.3.tar.gz"
                },
                {
                    "browser_download_url": "https://gitcode.com/biground/Pocket4D/releases/download/v0.2.3/p4d-windows-x64-v0.2.3-setup.exe",
                    "name": "p4d-windows-x64-v0.2.3-setup.exe",
                    "type": "attach"
                },
                {
                    "browser_download_url": "https://gitcode.com/biground/Pocket4D/releases/download/v0.2.3/SHA256SUMS.txt",
                    "name": "SHA256SUMS.txt",
                    "type": "attach"
                }
            ]
        }"#;

        let win = parse_gitcode_release_json(gitcode_json, "windows", "x86_64").unwrap();
        assert_eq!(win.tag_name, "v0.2.3");
        assert_eq!(win.name, "v0.2.3");
        assert_eq!(win.body, "Pocket4D v0.2.3 中文发布说明");
        assert_eq!(
            win.html_url,
            "https://gitcode.com/biground/Pocket4D/releases/tag/v0.2.3"
        );
        assert_eq!(win.published_at, "2027-01-01T01:57:36+08:00");
        assert_eq!(win.source, UpdateMirror::GitCode);
        assert!(win.is_installer);
        let target = win.target_asset.as_ref().unwrap();
        assert_eq!(target.name, "p4d-windows-x64-v0.2.3-setup.exe");
        assert_eq!(target.size_bytes, 0);
        assert_eq!(
            target.download_url,
            "https://gitcode.com/biground/Pocket4D/releases/download/v0.2.3/p4d-windows-x64-v0.2.3-setup.exe"
        );
        let sums = win.checksums_asset.as_ref().unwrap();
        assert_eq!(sums.name, "SHA256SUMS.txt");
        assert_eq!(sums.size_bytes, 0);

        // Source archive at raw.gitcode.com/.../archive/... must be ignored even if filename matches platform pattern.
        let linux = parse_gitcode_release_json(gitcode_json, "linux", "x86_64").unwrap();
        assert_eq!(linux.target_asset, None);
    }

    #[test]
    fn wo203_auto_fallback_order_and_source_selection() {
        let mk = |tag: &str, mirror: UpdateMirror, has_target: bool, has_sums: bool| {
            let base = match mirror {
                UpdateMirror::GitCode => "https://gitcode.com/biground/Pocket4D/releases/download",
                UpdateMirror::GitHub => RELEASE_DOWNLOAD_BASE_URL,
            };
            UpdateReleaseInfo {
                tag_name: tag.into(),
                name: tag.into(),
                body: String::new(),
                html_url: format!(
                    "{}/{tag}",
                    match mirror {
                        UpdateMirror::GitCode => GITCODE_RELEASE_TAG_BASE_URL,
                        UpdateMirror::GitHub => RELEASE_TAG_BASE_URL,
                    }
                ),
                published_at: String::new(),
                target_asset: has_target.then(|| ReleaseAssetInfo {
                    name: format!("p4d-windows-x64-{tag}-setup.exe"),
                    download_url: format!("{base}/{tag}/p4d-windows-x64-{tag}-setup.exe"),
                    size_bytes: 0,
                }),
                checksums_asset: has_sums.then(|| ReleaseAssetInfo {
                    name: "SHA256SUMS.txt".into(),
                    download_url: format!("{base}/{tag}/SHA256SUMS.txt"),
                    size_bytes: 0,
                }),
                is_installer: has_target,
                source: mirror,
            }
        };

        // 1. Auto + GitCode complete & newer -> uses GitCode without calling GitHub.
        let gc = mk("v0.2.3", UpdateMirror::GitCode, true, true);
        let chosen = resolve_release_for_source(
            UpdateSource::Auto,
            "0.2.2",
            || Ok(gc.clone()),
            || unreachable!("GitHub should not be called when GitCode has a newer complete release"),
        )
        .unwrap();
        assert_eq!(chosen.source, UpdateMirror::GitCode);
        assert_eq!(chosen.tag_name, "v0.2.3");

        // 2. Auto + GitCode network error -> falls back to GitHub.
        let gh = mk("v0.2.3", UpdateMirror::GitHub, true, true);
        let chosen = resolve_release_for_source(
            UpdateSource::Auto,
            "0.2.2",
            || Err("gitcode timeout".into()),
            || Ok(gh.clone()),
        )
        .unwrap();
        assert_eq!(chosen.source, UpdateMirror::GitHub);

        // 3. Auto + GitCode missing checksums -> falls back to GitHub.
        let gc_no_sums = mk("v0.2.3", UpdateMirror::GitCode, true, false);
        let chosen = resolve_release_for_source(
            UpdateSource::Auto,
            "0.2.2",
            || Ok(gc_no_sums),
            || Ok(gh.clone()),
        )
        .unwrap();
        assert_eq!(chosen.source, UpdateMirror::GitHub);
        assert!(chosen.checksums_asset.is_some());

        // 4. Auto + GitCode older than GitHub when current == GitCode -> picks newer GitHub.
        let gh_newer = mk("v0.2.4", UpdateMirror::GitHub, true, true);
        let chosen = resolve_release_for_source(
            UpdateSource::Auto,
            "0.2.3",
            || Ok(gc.clone()),
            || Ok(gh_newer.clone()),
        )
        .unwrap();
        assert_eq!(chosen.source, UpdateMirror::GitHub);
        assert_eq!(chosen.tag_name, "v0.2.4");

        // 5. Auto + GitCode up-to-date and GitHub unreachable -> stays UpToDate cleanly via GitCode.
        let chosen = resolve_release_for_source(
            UpdateSource::Auto,
            "0.2.3",
            || Ok(gc.clone()),
            || Err("github unreachable".into()),
        )
        .unwrap();
        assert_eq!(chosen.source, UpdateMirror::GitCode);

        // 6. Auto + both fail -> merged error mentioning both mirrors.
        let err = resolve_release_for_source(
            UpdateSource::Auto,
            "0.2.2",
            || Err("gc dns error".into()),
            || Err("gh timeout".into()),
        )
        .unwrap_err();
        assert!(err.contains("gc dns error"));
        assert!(err.contains("gh timeout"));

        // 7. Explicit GitCode / GitHub modes never call the other mirror.
        let gc_only = resolve_release_for_source(
            UpdateSource::GitCode,
            "0.2.2",
            || Ok(gc.clone()),
            || unreachable!("GitHub must not be called in GitCode-only mode"),
        )
        .unwrap();
        assert_eq!(gc_only.source, UpdateMirror::GitCode);

        let gh_only = resolve_release_for_source(
            UpdateSource::GitHub,
            "0.2.2",
            || unreachable!("GitCode must not be called in GitHub-only mode"),
            || Ok(gh.clone()),
        )
        .unwrap();
        assert_eq!(gh_only.source, UpdateMirror::GitHub);
    }

    #[test]
    fn wo203_enforces_https_only_allowed_hosts_and_mandatory_sha256() {
        for ok_url in [
            "https://gitcode.com/biground/Pocket4D/releases/download/v0.2.3/p4d-windows-x64-v0.2.3-setup.exe",
            "https://raw.gitcode.com/biground/Pocket4D/raw/main/SHA256SUMS.txt",
            "https://obs.cn-north-4.myhuaweicloud.com/gitcode-bucket/p4d.exe",
            "https://myhuaweicloud.com/p4d.exe",
            "https://github.com/biground/Pocket4D/releases/download/v0.2.3/SHA256SUMS.txt",
            "https://objects.githubusercontent.com/github-production-release-asset/foo",
        ] {
            assert!(
                validate_download_url(ok_url).is_ok(),
                "expected allowed HTTPS URL: {ok_url}"
            );
        }

        for bad_url in [
            "http://gitcode.com/biground/Pocket4D/releases/download/v0.2.3/SHA256SUMS.txt",
            "http://github.com/biground/Pocket4D/releases/download/v0.2.3/SHA256SUMS.txt",
            "https://evil.com/biground/Pocket4D/releases/download/v0.2.3/p4d.exe",
            "https://gitcode.com.evil.com/p4d.exe",
            "https://gitcode.com@evil.com/p4d.exe",
            "https://gitcode.com:8443/p4d.exe",
            "file:///C:/Windows/System32/calc.exe",
        ] {
            assert!(
                validate_download_url(bad_url).is_err(),
                "expected rejection for URL: {bad_url}"
            );
        }

        // Missing SHA256SUMS.txt must be rejected before downloading for all mirrors.
        let dest = std::env::temp_dir();
        let no_sums = UpdateReleaseInfo {
            tag_name: "v0.2.3".into(),
            name: "v0.2.3".into(),
            body: String::new(),
            html_url: "https://gitcode.com/biground/Pocket4D/releases/tag/v0.2.3".into(),
            published_at: String::new(),
            target_asset: Some(ReleaseAssetInfo {
                name: "p4d-windows-x64-v0.2.3-setup.exe".into(),
                download_url: "https://gitcode.com/biground/Pocket4D/releases/download/v0.2.3/p4d-windows-x64-v0.2.3-setup.exe".into(),
                size_bytes: 100,
            }),
            checksums_asset: None,
            is_installer: true,
            source: UpdateMirror::GitCode,
        };
        assert!(
            download_and_verify_release(&no_sums, &dest)
                .unwrap_err()
                .contains("SHA256SUMS.txt")
        );

        // Plain HTTP asset URL must be rejected before downloading.
        let mut http_asset = no_sums;
        http_asset.checksums_asset = Some(ReleaseAssetInfo {
            name: "SHA256SUMS.txt".into(),
            download_url: "http://gitcode.com/biground/Pocket4D/releases/download/v0.2.3/SHA256SUMS.txt".into(),
            size_bytes: 64,
        });
        assert!(
            download_and_verify_release(&http_asset, &dest)
                .unwrap_err()
                .contains("HTTPS")
        );

        // UpdateSource serde & key roundtrip + UpdateReleaseInfo serde default source=GitHub.
        for src in UpdateSource::ALL {
            assert_eq!(UpdateSource::from_key(src.key()), Some(src));
            let json = serde_json::to_string(&src).unwrap();
            assert_eq!(serde_json::from_str::<UpdateSource>(&json).unwrap(), src);
        }
        let legacy_release_json = r#"{
            "tag_name":"v0.2.2","name":"v0.2.2","body":"","html_url":"",
            "published_at":"","target_asset":null,"checksums_asset":null,"is_installer":false
        }"#;
        let legacy_parsed: UpdateReleaseInfo = serde_json::from_str(legacy_release_json).unwrap();
        assert_eq!(legacy_parsed.source, UpdateMirror::GitHub);
    }
}
