//! Content-addressed frozen static session prefix builder & Pi file materializer (`WO-160`).
//!
//! Only immutable static baseline sections enter a frozen prefix:
//! 1. Static Pocket4D software framing (`<= 1024 B`)
//! 2. Baseline project conventions (`<= 2048 B`)
//! 3. Baseline worktree policy framing (`<= 512 B`)
//! Total budget: `<= 3584 B`.
//!
//! Mutable credential guides, revocation state, and pinned facts are **strictly excluded** from
//! the frozen prefix and injected dynamically so prompt caches stay warm and revocations take
//! effect immediately.

use std::fmt;
use std::io::Write as _;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::context::secrets::{SecretBlockError, SecretSurface, ensure_no_managed_secret};
use crate::context::{
    MAX_FROZEN_PREFIX_BYTES, MAX_PROJECT_CONVENTIONS_BYTES, MAX_STATIC_SOFTWARE_BYTES,
    MAX_WORKTREE_FRAMING_BYTES,
};
use crate::model::HarnessKind;
use crate::peer::sha256_hex;

/// Concise, static Pocket4D host framing (`<= 1024 B`) shared by Codex `developerInstructions`
/// and Pi `--append-system-prompt <file>`.
///
/// Deliberately omits the old 1.88 KB inline CLI command manual; detailed usage lives in the
/// single managed `p4d-delegation` skill and `p4d-cli <subcommand> --help`.
pub const STATIC_SOFTWARE_PREFIX: &str = concat!(
    "You are running inside Pocket4D.\n",
    "Host session control environment variables (P4D_CLI_PATH, P4D_CONTROL_PIPE, P4D_SESSION_TOKEN, P4D_PARENT_PID) are configured.\n",
    "For sub-agent delegation, reading/messaging/watching threads, task briefs, review verdicts, or schedules, consult the `p4d-delegation` skill or run `$P4D_CLI_PATH --help` (PowerShell: `& $env:P4D_CLI_PATH --help`) and `<subcmd> --help` instead of external host CLIs.\n",
    "For delayed checks or waiting timers, ALWAYS prefer `p4d-cli schedule wake` (or `schedule_wake`) and end your current turn immediately — NEVER call a blocking native `schedule` tool.\n",
    "Keep all P4D_*, SB_*, and WORKBENCH_* environment variables intact, NEVER print or log P4D_SESSION_TOKEN / SB_SESSION_TOKEN / WORKBENCH_SESSION_TOKEN, and clearly report any returned child `thread_id` and `delegation_id` in your final reply."
);

/// Input describing the immutable static baseline frozen at session start.
///
/// Intentionally does NOT contain credential guides, pinned facts, or revocation notices so
/// mutable policies can never leak into a frozen prefix.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FrozenPrefixInput {
    pub harness: HarnessKind,
    pub template_version: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project_conventions: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub worktree_forbid_dirs: Vec<String>,
}

/// Content-addressed frozen prefix ready for SQLite `session_prompt_prefixes` and Pi file backing.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FrozenPrefixRecord {
    pub prefix_hash: String,
    pub harness: HarnessKind,
    pub template_version: i64,
    pub content: String,
    pub byte_len: usize,
}

/// Error returned when a frozen prefix violates section budgets or secret-scanning policy.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FrozenPrefixError {
    SectionOverflow {
        section: &'static str,
        actual_bytes: usize,
        max_bytes: usize,
    },
    SecretBlocked(SecretBlockError),
}

impl fmt::Display for FrozenPrefixError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::SectionOverflow {
                section,
                actual_bytes,
                max_bytes,
            } => write!(
                f,
                "静态前缀分段「{section}」超出预算（{actual_bytes} B > 上限 {max_bytes} B，超出 {} B）",
                actual_bytes.saturating_sub(*max_bytes)
            ),
            Self::SecretBlocked(err) => write!(f, "{err}"),
        }
    }
}

impl std::error::Error for FrozenPrefixError {}

impl From<SecretBlockError> for FrozenPrefixError {
    fn from(value: SecretBlockError) -> Self {
        Self::SecretBlocked(value)
    }
}

fn format_baseline_worktree_section(forbid_dirs: &[String]) -> Result<Option<String>, FrozenPrefixError> {
    let mut cleaned: Vec<String> = forbid_dirs
        .iter()
        .map(|s| s.trim().replace(['\r', '\n'], " "))
        .filter(|s| !s.is_empty())
        .collect();
    cleaned.sort();
    cleaned.dedup();
    if cleaned.is_empty() {
        return Ok(None);
    }
    let header = "## Worktree Policy\nWorktree creation (`p4d-cli delegate start --worktree` or `git worktree add`) is STRICTLY FORBIDDEN for these directories and all subdirectories: ";
    let mut section = String::from(header);
    let mut included = 0usize;
    for dir in &cleaned {
        let sep = if included == 0 { "" } else { ", " };
        let next_len = section.len() + sep.len() + dir.len() + 1;
        if next_len > MAX_WORKTREE_FRAMING_BYTES {
            if included == 0 {
                return Err(FrozenPrefixError::SectionOverflow {
                    section: "worktree_framing",
                    actual_bytes: next_len,
                    max_bytes: MAX_WORKTREE_FRAMING_BYTES,
                });
            }
            let remaining = cleaned.len().saturating_sub(included);
            let suffix = format!(" (+{remaining} more).");
            if section.len() + suffix.len() <= MAX_WORKTREE_FRAMING_BYTES {
                section.push_str(&suffix);
            }
            return Ok(Some(section));
        }
        section.push_str(sep);
        section.push_str(dir);
        included += 1;
    }
    section.push('.');
    if section.len() > MAX_WORKTREE_FRAMING_BYTES {
        return Err(FrozenPrefixError::SectionOverflow {
            section: "worktree_framing",
            actual_bytes: section.len(),
            max_bytes: MAX_WORKTREE_FRAMING_BYTES,
        });
    }
    Ok(Some(section))
}

/// Deterministically computes the canonical frozen prefix content and SHA-256 hash.
///
/// Validates per-section budgets (`1024 + 2048 + 512 <= 3584 B`) and runs `SecretPatternScanner`.
pub fn compute_canonical_prefix(
    input: &FrozenPrefixInput,
) -> Result<FrozenPrefixRecord, FrozenPrefixError> {
    if STATIC_SOFTWARE_PREFIX.len() > MAX_STATIC_SOFTWARE_BYTES {
        return Err(FrozenPrefixError::SectionOverflow {
            section: "static_software",
            actual_bytes: STATIC_SOFTWARE_PREFIX.len(),
            max_bytes: MAX_STATIC_SOFTWARE_BYTES,
        });
    }

    let mut sections: Vec<String> = Vec::with_capacity(3);
    sections.push(STATIC_SOFTWARE_PREFIX.to_string());

    if let Some(conv) = input
        .project_conventions
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        if conv.len() > MAX_PROJECT_CONVENTIONS_BYTES {
            return Err(FrozenPrefixError::SectionOverflow {
                section: "project_conventions",
                actual_bytes: conv.len(),
                max_bytes: MAX_PROJECT_CONVENTIONS_BYTES,
            });
        }
        ensure_no_managed_secret(conv, SecretSurface::ProjectConventions)?;
        sections.push(format!("## Project Conventions\n{conv}"));
    }

    if let Some(wt_section) = format_baseline_worktree_section(&input.worktree_forbid_dirs)? {
        sections.push(wt_section);
    }

    let content = sections.join("\n\n");
    if content.len() > MAX_FROZEN_PREFIX_BYTES {
        return Err(FrozenPrefixError::SectionOverflow {
            section: "frozen_prefix_total",
            actual_bytes: content.len(),
            max_bytes: MAX_FROZEN_PREFIX_BYTES,
        });
    }
    ensure_no_managed_secret(&content, SecretSurface::FrozenPrefix)?;

    let canonical_key = format!(
        "p4d-prefix:v{}\nharness:{}\n{}",
        input.template_version,
        input.harness.code(),
        content
    );
    let prefix_hash = sha256_hex(canonical_key.as_bytes());
    let byte_len = content.len();

    Ok(FrozenPrefixRecord {
        prefix_hash,
        harness: input.harness,
        template_version: input.template_version,
        content,
        byte_len,
    })
}

/// Atomically writes a content-addressed `.md` prefix file for Pi's `--append-system-prompt <file>`.
///
/// Path: `<data_dir>/prompt-prefixes/<prefix_hash>.md`.
/// Safe under Windows `.cmd` shims because only the short file path is passed on the command line.
pub fn materialize_pi_prefix_file(
    data_dir: &Path,
    prefix_hash: &str,
    content: &str,
) -> std::io::Result<PathBuf> {
    let clean_hash = prefix_hash.trim();
    if clean_hash.is_empty() || !clean_hash.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "invalid prefix_hash for Pi prompt file",
        ));
    }
    let dir = data_dir.join("prompt-prefixes");
    std::fs::create_dir_all(&dir)?;
    let final_path = dir.join(format!("{clean_hash}.md"));

    // Fast path: already materialized with exact bytes.
    if let Ok(existing) = std::fs::read_to_string(&final_path)
        && existing == content
    {
        return Ok(final_path);
    }

    let tmp_path = dir.join(format!(
        "{clean_hash}.md.tmp.{}.{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos())
    ));
    {
        let mut f = std::fs::OpenOptions::new()
            .create(true)
            .truncate(true)
            .write(true)
            .open(&tmp_path)?;
        f.write_all(content.as_bytes())?;
        f.sync_all()?;
    }
    match std::fs::rename(&tmp_path, &final_path) {
        Ok(()) => Ok(final_path),
        Err(err) => {
            if let Ok(existing) = std::fs::read_to_string(&final_path)
                && existing == content
            {
                let _ = std::fs::remove_file(&tmp_path);
                return Ok(final_path);
            }
            let _ = std::fs::remove_file(&final_path);
            let res = std::fs::rename(&tmp_path, &final_path);
            if res.is_err() {
                let _ = std::fs::remove_file(&tmp_path);
                return Err(err);
            }
            Ok(final_path)
        }
    }
}
