//! Typed command/event protocol, launch factories, runtime config, and sequence guard
//! for [`super::CoreRuntime`].

use std::collections::BTreeMap;
use std::fmt;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use super::{DEFAULT_COMMAND_CHANNEL_CAPACITY, DEFAULT_EVENT_CHANNEL_CAPACITY};
use crate::delegation::DelegationRecord;
use crate::harness::HarnessError;
use crate::harness::agy::{AgyClient, AgyLaunchConfig};
use crate::harness::agy_background::{
    DEFAULT_AGY_WAKE_EXPECT_TIMEOUT, DEFAULT_AGY_WAKE_POLL_INTERVAL,
};
use crate::harness::codex::{CodexClient, CodexLaunchConfig};
use crate::harness::pi::{PiClient, PiLaunchConfig};
use crate::lifecycle::{
    DEFAULT_AGY_IDLE_RECLAIM_TIMEOUT, DEFAULT_PI_IDLE_RECLAIM_TIMEOUT, ProcessReclaimReport,
};
use crate::watch::{DEFAULT_CHILD_STALL_CHECK_TIMEOUT, DEFAULT_STALL_OBSERVATION_WINDOW};
pub use crate::watch::{
    WatchdogAlertEntry, WatchdogConfig, WatchdogEntryPhase, WatchdogJudgeConfig,
};
use crate::model::{
    AgyBackgroundStatus, AgyModeOption, AgyPlanSnapshot, AgyQuotaSnapshot, AgySlashCommand,
    ArchivedThreadRecord,
    CodexRateLimitsSnapshot, DraftAnnotation, DraftPayload, HandoffChainSnapshot, HandoffMode,
    HandoffTriggerKind, HarnessDefaultConfig, HarnessKind, InitialStoreSnapshot,
    InteractionResolution, LocalSessionImportItem, LocalSessionImportOutcome,
    LocalSessionScanRoots, LocalSessionScanSummary, LongSessionPhase, LongSessionPolicyConfig,
    ModelOption, PayloadBlobKind, PayloadBlobMeta, PayloadSlice, PayloadSliceRange,
    PeerConnectionStatus, PeerTransportKind, PendingInteractionRef, PinnedMessageCandidate,
    QuestionPromptAnswer,
    QuotaRecoveredBannerState, QuotaWindowUsageSample, RateLimitNoticeState,
    SequencedTranscriptItem, SessionUsageSnapshot, SlashPromptTemplate, StitchedEpisodeData,
    StopTurnOutcome, SubmitOrigin, ThinkingLevel, ThreadForkInfo, ThreadHandoffEdge,
    ThreadPinnedOutput, ThreadPromptAnchor, ThreadReference, ThreadReferenceExcerpt,
    ThreadRunState, ThreadSearchPage, ThreadSummary, ThreadTranscriptMatch, ThreadWorktreeInfo,
    TranscriptItem, TranscriptPage, TurnMetrics, UnifiedDiffFile, WorkspaceProject, WorktreePolicy,
};
use crate::peer::{
    HostIdentitySummary, IssuedPairingCode, PairedPeerRecord, PeerGrantDraft, PeerPermissionGrant,
    RelayTlsConfig, RemoteCapabilitiesResponse, RemoteChangeSummary, RemoteContextProposalDecision,
    RemoteDirEntry, RemoteHostThreadsPage, RemoteInteractionAction, RemotePendingInteraction,
    RemotePinnedOutputAction, RemoteResyncReason, RemoteScheduledTaskSummary, RemoteThreadSummary,
    RemoteThreadViewUpdate, SharedWorkspaceRecord,
};
use crate::process::ProcessTreeTelemetry;

/// Opaque wrapper around a raw pairing code string (`p4dpair2:...`) whose `Debug`
/// implementation strictly redacts the embedded one-time secret (`WO-162`).
#[derive(Clone, PartialEq, Eq)]
pub struct RedactedPairingCode(String);

impl RedactedPairingCode {
    pub fn new(code: impl Into<String>) -> Self {
        Self(code.into())
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl From<String> for RedactedPairingCode {
    fn from(value: String) -> Self {
        Self(value)
    }
}

impl From<&str> for RedactedPairingCode {
    fn from(value: &str) -> Self {
        Self(value.to_string())
    }
}

impl fmt::Debug for RedactedPairingCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("RedactedPairingCode(<redacted>)")
    }
}

/// Terminal outcome of an asynchronous desktop `p4dpair2:` invite redemption (`WO-162`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PermissionedPairingOutcome {
    /// Remote redemption, strict response verification, SQLite persistence, and live trust-store
    /// sync all succeeded; an independent online probe is dispatched immediately afterward.
    Succeeded {
        peer: PairedPeerRecord,
        grant_version: i64,
        transport: PeerTransportKind,
    },
    /// User cancelled waiting for an in-flight pairing attempt. When `request_already_sent` is
    /// `true`, the remote host may have already redeemed the single-use invite.
    Cancelled {
        request_already_sent: bool,
        message: String,
    },
    /// Pairing failed with a sanitized user-facing error (never containing secret/code/token).
    Failed {
        error_code: String,
        message: String,
        /// `true` when failure happened after transmitting the redemption request or after remote
        /// acceptance (do NOT blindly retry the same one-time invite).
        outcome_uncertain: bool,
    },
}

/// Factory used by [`CoreRuntime`] to lazily create a [`CodexClient`] on first demand.
pub type CodexClientFactory = Arc<dyn Fn() -> Result<CodexClient, HarnessError> + Send + Sync>;

/// Per-session launch parameters passed to [`PiClientFactory`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PiSessionLaunchRequest {
    pub local_thread_id: String,
    pub cwd: Option<PathBuf>,
    pub session_file: Option<PathBuf>,
    /// Native system instructions (raw text or frozen `.md` file path) passed via `--append-system-prompt` (`WO-031`/`WO-160`).
    pub append_system_prompt: Option<String>,
    /// Optional managed Pi extension paths passed via `--extension <path>` (`WO-160`).
    pub extension_paths: Vec<PathBuf>,
    /// Optional isolated test skill paths passed via `--skill <path>` (production leaves empty so
    /// Pi auto-discovers single-dir `~/.agents/skills/p4d-delegation/SKILL.md` with zero collision).
    pub skill_paths: Vec<PathBuf>,
    /// Per-session control-plane environment variables (`P4D_CONTROL_PIPE`,
    /// `P4D_SESSION_TOKEN`, `P4D_CLI_PATH`, `P4D_PARENT_PID`, plus Pi sidecar env).
    pub env: Vec<(String, String)>,
}

/// Factory used by [`CoreRuntime`] to spawn one isolated [`PiClient`] per Pi session (`M2-01`).
pub type PiClientFactory =
    Arc<dyn Fn(&PiSessionLaunchRequest) -> Result<PiClient, HarnessError> + Send + Sync>;

/// Per-session launch parameters passed to [`AgyClientFactory`] (`M3-01`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgySessionLaunchRequest {
    pub local_thread_id: String,
    pub cwd: Option<PathBuf>,
    /// Per-session control-plane environment variables (`WORKBENCH_CONTROL_PIPE`,
    /// `WORKBENCH_SESSION_TOKEN`, `WORKBENCH_CLI_PATH`, `WORKBENCH_PARENT_PID`).
    pub env: Vec<(String, String)>,
    /// Ensures the spawned `agy acp --stdio` process carries `--dangerously-skip-permissions`
    /// when starting or cold-resuming a session persisted in `dangerously-skip-permissions` mode (`WO-026`).
    pub require_skip_permissions: bool,
}

/// Factory used by [`CoreRuntime`] to spawn one isolated [`AgyClient`] per agy session (`M3-01`).
pub type AgyClientFactory =
    Arc<dyn Fn(&AgySessionLaunchRequest) -> Result<AgyClient, HarnessError> + Send + Sync>;

/// Controls how [`CoreRuntime`] lazily spawns `codex app-server --stdio`.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum CoreCodexMode {
    /// Persistence-only mode: never spawns Codex on `SubmitPrompt` (preserves pure SQLite tests).
    #[default]
    Disabled,
    /// Production lazy mode: discovers `codex.exe` (`override_path` -> `WORKBENCH_CODEX_PATH`
    /// -> `PATH` -> WindowsApps -> plugin-appserver) only on the first Codex prompt or `RefreshModels`.
    AutoDiscover { override_path: Option<PathBuf> },
    /// Explicit launch command (for custom binaries or subprocess integration fixtures).
    CustomLaunch(CodexLaunchConfig),
}

/// Controls how [`CoreRuntime`] lazily spawns per-session `pi --mode rpc` processes (`M2-01`).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum CorePiMode {
    /// Persistence-only mode: never spawns Pi on `SubmitPrompt`.
    #[default]
    Disabled,
    /// Production lazy mode: discovers `pi` (`--pi-path` -> `WORKBENCH_PI_PATH` -> `PATH`
    /// -> `%APPDATA%\npm\pi.cmd|pi.exe`) per session on demand.
    AutoDiscover { override_path: Option<PathBuf> },
    /// Explicit launch command (for custom binaries or subprocess integration fixtures).
    CustomLaunch(PiLaunchConfig),
}

/// Controls how [`CoreRuntime`] lazily spawns per-session `agy acp --stdio` processes (`M3-01`).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum CoreAgyMode {
    /// Persistence-only mode: never spawns agy on `SubmitPrompt`.
    #[default]
    Disabled,
    /// Production lazy mode: discovers `agy.EXE` (`--agy-path` -> `WORKBENCH_AGY_PATH` -> `PATH`
    /// -> `%LOCALAPPDATA%\agy\bin\agy.EXE`) per session on demand.
    AutoDiscover { override_path: Option<PathBuf> },
    /// Explicit launch command (for custom binaries or subprocess integration fixtures).
    CustomLaunch(AgyLaunchConfig),
}

/// Controls how [`CoreRuntime`] lazily spawns per-session `opencode acp` processes (`WO-204`).
pub type CoreOpenCodeMode = CoreAgyMode;

/// Configuration for [`CoreRuntime`] bounded channel capacities and lazy Harness launch modes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CoreRuntimeConfig {
    pub command_channel_capacity: usize,
    pub event_channel_capacity: usize,
    /// Subscribe at startup for receiver() callers. Explicit-only UIs can opt out.
    pub primary_subscription: bool,
    pub codex_mode: CoreCodexMode,
    pub pi_mode: CorePiMode,
    pub agy_mode: CoreAgyMode,
    pub opencode_mode: CoreOpenCodeMode,
    pub qwen_mode: CoreAgyMode,
    pub kilo_mode: CoreAgyMode,
    pub omp_mode: CoreAgyMode,
    pub cline_mode: CoreAgyMode,
    /// Optional automatic idle-reclaim threshold for per-session Pi processes (`M2-04`).
    /// Defaults to 5 minutes (`DEFAULT_PI_IDLE_RECLAIM_TIMEOUT`); set `None` to disable auto reclaim
    /// or a short duration (e.g. 100–200ms) in deterministic tests.
    pub pi_idle_reclaim_timeout: Option<Duration>,
    /// Optional automatic idle-reclaim threshold for per-session agy ACP processes (`M3-04`).
    /// Defaults to 5 minutes (`DEFAULT_AGY_IDLE_RECLAIM_TIMEOUT`); set `None` to disable auto reclaim
    /// or a short duration in deterministic tests.
    pub agy_idle_reclaim_timeout: Option<Duration>,
    /// None disables the watchdog. Durations preserve sub-second test overrides.
    pub child_stall_check_timeout: Option<Duration>,
    pub stall_observation_window: Duration,
    pub watchdog_judge: Option<WatchdogJudgeConfig>,
    pub auto_wake_parent: bool,
    /// Opt-in legacy policy for auto-terminating stalled child sessions; defaults to `false` (`WO-151`).
    pub auto_terminate_stalled_child: bool,
    /// Optional override for agy's native home directory containing `.gemini/antigravity-cli`
    /// (`conversation_summaries.db`, `brain/<sid>/.system_generated/logs/transcript.jsonl`).
    pub agy_native_home: Option<PathBuf>,
    /// Poll interval for agy detached background task logs and native wake transcript fingerprints.
    pub agy_wake_poll_interval: Duration,
    /// Maximum wait window holding an agy session alive between background settlement and autonomous wake.
    pub agy_wake_expect_timeout: Duration,
    /// Whether `CoreRuntime` starts the local pipe or Unix socket control server (`M4-04`).
    pub enable_control_pipe: bool,
    /// Optional directory storing the persisted Ed25519 host identity & self-signed X.509 cert (`M6-01`).
    /// When `None`, file-backed runtimes use `<db_parent>/peer_identity` and in-memory runtimes
    /// generate an ephemeral identity.
    pub peer_identity_dir: Option<PathBuf>,
    /// Optional peer mTLS RPC listen address started automatically on runtime boot (`M6-04`).
    /// Validated strictly through `tailnet::validate_peer_bind_addr`.
    pub peer_listen_addr: Option<SocketAddr>,
    /// Permits binding `peer_listen_addr` on loopback (`127.0.0.1`/`::1`) exclusively in tests.
    pub allow_loopback_peer_for_test: bool,
    /// Optional default cloud Relay WSS URL applied on startup (overrides DB `peer_relay_url` if set, `M7-03`).
    pub peer_relay_url: Option<String>,
    /// Outer TLS trust configuration for outbound WSS Relay connections (`M7-03`).
    pub peer_relay_tls: RelayTlsConfig,
    /// When `true`, skips all direct TCP endpoints and forces outbound peer RPCs over Relay (`M7-04`).
    pub peer_disable_direct_for_test: bool,
    /// When `true`, `CoreRuntime` synchronizes persisted scheduled tasks with the host OS native
    /// task scheduler (`schtasks` / `launchd` / `systemd` / `crontab`, `WO-159`).
    /// Defaults to `false` so unit/integration tests never mutate the developer's OS scheduler.
    pub enable_os_scheduler_sync: bool,
    /// When `true`, file-backed `CoreRuntime` publishes `schedule-endpoint.json` beside the DB
    /// so OS-triggered `p4d-cli schedule trigger` calls route into this long-lived desktop instance.
    /// MUST stay `false` for short-lived headless `p4d-cli` workers so concurrent offline triggers
    /// never attach to or terminate each other (`WO-159` P1-3).
    pub publish_schedule_endpoint: bool,
    /// When `true`, `CoreRuntime` installs/syncs the single-directory managed `p4d-delegation`
    /// skill under `~/.agents/skills/p4d-delegation/SKILL.md` (or `managed_skill_root`).
    /// Defaults to `false` so unit/integration tests never mutate the developer's home directory (`WO-160`).
    pub enable_managed_skill_sync: bool,
    /// When `true`, `CoreRuntime` enables the zero-IPC Pi context sidecar guard extension (`WO-160`).
    /// Defaults to `false` in tests unless explicitly enabled.
    pub enable_managed_pi_extension: bool,
    /// Optional isolated root directory overriding `~/.agents/skills` for managed skill installation.
    pub managed_skill_root: Option<PathBuf>,
}

impl Default for CoreRuntimeConfig {
    fn default() -> Self {
        Self {
            command_channel_capacity: DEFAULT_COMMAND_CHANNEL_CAPACITY,
            event_channel_capacity: DEFAULT_EVENT_CHANNEL_CAPACITY,
            primary_subscription: true,
            codex_mode: CoreCodexMode::Disabled,
            pi_mode: CorePiMode::Disabled,
            agy_mode: CoreAgyMode::Disabled,
            opencode_mode: CoreOpenCodeMode::Disabled,
            qwen_mode: CoreAgyMode::Disabled,
            kilo_mode: CoreAgyMode::Disabled,
            omp_mode: CoreAgyMode::Disabled,
            cline_mode: CoreAgyMode::Disabled,
            pi_idle_reclaim_timeout: Some(DEFAULT_PI_IDLE_RECLAIM_TIMEOUT),
            agy_idle_reclaim_timeout: Some(DEFAULT_AGY_IDLE_RECLAIM_TIMEOUT),
            child_stall_check_timeout: Some(DEFAULT_CHILD_STALL_CHECK_TIMEOUT),
            stall_observation_window: DEFAULT_STALL_OBSERVATION_WINDOW,
            watchdog_judge: None,
            auto_wake_parent: true,
            auto_terminate_stalled_child: false,
            agy_native_home: None,
            agy_wake_poll_interval: DEFAULT_AGY_WAKE_POLL_INTERVAL,
            agy_wake_expect_timeout: DEFAULT_AGY_WAKE_EXPECT_TIMEOUT,
            enable_control_pipe: cfg!(any(windows, unix)),
            peer_identity_dir: None,
            peer_listen_addr: None,
            allow_loopback_peer_for_test: false,
            peer_relay_url: None,
            peer_relay_tls: RelayTlsConfig::SystemRoots,
            peer_disable_direct_for_test: false,
            enable_os_scheduler_sync: false,
            publish_schedule_endpoint: false,
            enable_managed_skill_sync: false,
            enable_managed_pi_extension: false,
            managed_skill_root: None,
        }
    }
}

impl CoreRuntimeConfig {
    pub fn with_codex_auto(mut self, override_path: Option<PathBuf>) -> Self {
        self.codex_mode = CoreCodexMode::AutoDiscover { override_path };
        self
    }

    pub fn with_codex_launch(mut self, launch: CodexLaunchConfig) -> Self {
        self.codex_mode = CoreCodexMode::CustomLaunch(launch);
        self
    }

    pub fn with_pi_auto(mut self, override_path: Option<PathBuf>) -> Self {
        self.pi_mode = CorePiMode::AutoDiscover { override_path };
        self
    }

    pub fn with_pi_launch(mut self, launch: PiLaunchConfig) -> Self {
        self.pi_mode = CorePiMode::CustomLaunch(launch);
        self
    }

    pub fn with_agy_auto(mut self, override_path: Option<PathBuf>) -> Self {
        self.agy_mode = CoreAgyMode::AutoDiscover { override_path };
        self
    }

    pub fn with_agy_launch(mut self, launch: AgyLaunchConfig) -> Self {
        self.agy_mode = CoreAgyMode::CustomLaunch(launch);
        self
    }

    pub fn with_opencode_auto(mut self, override_path: Option<PathBuf>) -> Self {
        self.opencode_mode = CoreOpenCodeMode::AutoDiscover { override_path };
        self
    }

    pub fn with_opencode_launch(mut self, launch: AgyLaunchConfig) -> Self {
        self.opencode_mode = CoreOpenCodeMode::CustomLaunch(launch);
        self
    }

    pub fn with_qwen_auto(mut self, override_path: Option<PathBuf>) -> Self {
        self.qwen_mode = CoreAgyMode::AutoDiscover { override_path };
        self
    }

    pub fn with_qwen_launch(mut self, launch: AgyLaunchConfig) -> Self {
        self.qwen_mode = CoreAgyMode::CustomLaunch(launch);
        self
    }

    pub fn with_kilo_auto(mut self, override_path: Option<PathBuf>) -> Self {
        self.kilo_mode = CoreAgyMode::AutoDiscover { override_path };
        self
    }

    pub fn with_kilo_launch(mut self, launch: AgyLaunchConfig) -> Self {
        self.kilo_mode = CoreAgyMode::CustomLaunch(launch);
        self
    }

    pub fn with_omp_auto(mut self, override_path: Option<PathBuf>) -> Self {
        self.omp_mode = CoreAgyMode::AutoDiscover { override_path };
        self
    }

    pub fn with_omp_launch(mut self, launch: AgyLaunchConfig) -> Self {
        self.omp_mode = CoreAgyMode::CustomLaunch(launch);
        self
    }

    pub fn with_cline_auto(mut self, override_path: Option<PathBuf>) -> Self {
        self.cline_mode = CoreAgyMode::AutoDiscover { override_path };
        self
    }

    pub fn with_cline_launch(mut self, launch: AgyLaunchConfig) -> Self {
        self.cline_mode = CoreAgyMode::CustomLaunch(launch);
        self
    }

    pub fn with_pi_idle_reclaim_timeout(mut self, timeout: Option<Duration>) -> Self {
        self.pi_idle_reclaim_timeout = timeout;
        self
    }

    pub fn with_agy_idle_reclaim_timeout(mut self, timeout: Option<Duration>) -> Self {
        self.agy_idle_reclaim_timeout = timeout;
        self
    }

    pub fn with_child_stall_check_timeout(mut self, timeout: Option<Duration>) -> Self {
        self.child_stall_check_timeout = timeout;
        self
    }

    pub fn with_stall_observation_window(mut self, window: Duration) -> Self {
        self.stall_observation_window = window;
        self
    }

    pub fn with_watchdog_config(mut self, config: WatchdogConfig) -> Self {
        self.child_stall_check_timeout = config.timeout_secs.map(Duration::from_secs);
        self.stall_observation_window = Duration::from_secs(config.observation_secs);
        self.watchdog_judge = config.judge;
        self.auto_wake_parent = config.auto_wake_parent;
        self.auto_terminate_stalled_child = config.auto_terminate_stalled_child;
        self
    }

    pub fn with_agy_native_home(mut self, home: Option<PathBuf>) -> Self {
        self.agy_native_home = home;
        self
    }

    pub fn with_agy_wake_poll_interval(mut self, interval: Duration) -> Self {
        self.agy_wake_poll_interval = interval;
        self
    }

    pub fn with_control_pipe(mut self, enabled: bool) -> Self {
        self.enable_control_pipe = enabled;
        self
    }

    pub fn with_agy_wake_expect_timeout(mut self, timeout: Duration) -> Self {
        self.agy_wake_expect_timeout = timeout;
        self
    }

    pub fn with_peer_identity_dir(mut self, dir: Option<PathBuf>) -> Self {
        self.peer_identity_dir = dir;
        self
    }

    pub fn with_peer_listen_addr(
        mut self,
        addr: Option<SocketAddr>,
        allow_loopback_for_test: bool,
    ) -> Self {
        self.peer_listen_addr = addr;
        self.allow_loopback_peer_for_test = allow_loopback_for_test;
        self
    }

    pub fn with_peer_relay_url(
        mut self,
        relay_url: Option<String>,
        relay_tls: RelayTlsConfig,
    ) -> Self {
        self.peer_relay_url = relay_url;
        self.peer_relay_tls = relay_tls;
        self
    }

    pub fn with_peer_disable_direct_for_test(mut self, disable: bool) -> Self {
        self.peer_disable_direct_for_test = disable;
        self
    }

    pub fn with_os_scheduler_sync(mut self, enabled: bool) -> Self {
        self.enable_os_scheduler_sync = enabled;
        self
    }

    pub fn with_publish_schedule_endpoint(mut self, enabled: bool) -> Self {
        self.publish_schedule_endpoint = enabled;
        self
    }

    pub fn with_managed_skill_sync(mut self, enabled: bool) -> Self {
        self.enable_managed_skill_sync = enabled;
        self
    }

    pub fn with_managed_pi_extension(mut self, enabled: bool) -> Self {
        self.enable_managed_pi_extension = enabled;
        self
    }

    pub fn with_managed_skill_root(mut self, root: Option<PathBuf>) -> Self {
        self.managed_skill_root = root;
        self
    }
}

pub use UiCommand as CoreCommand;

/// Caller surface originating a remote `list_dir` RPC so `@file` autocomplete failures never
/// disturb the right-hand file browser panel (`WO-211B` P1-05).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum RemoteWorkspaceDirSource {
    #[default]
    RightPanel,
    MentionAutocomplete,
}

/// Explicitly typed commands dispatched from GPUI to the Rust core runtime.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UiCommand {
    LoadInitialState {
        thread_page_size: usize,
    },
    /// Hydrates lightweight summaries for user-pinned local threads (and their active descendants)
    /// that may fall outside page 0 of sidebar pagination (`WO-018`).
    HydratePinnedThreads {
        thread_ids: Vec<String>,
    },
    OpenWorkspace {
        path: String,
    },
    /// Opens or creates the built-in「未分类」default workspace (`WO-113`).
    OpenUncategorizedWorkspace,
    /// Atomically migrates all threads (active & archived) under `project_id` to
    /// `ws-uncategorized` and removes the workspace row without deleting history (`WO-118`).
    RemoveWorkspaceMigrateToUncategorized {
        project_id: String,
    },
    /// Updates a local project's `worktree_policy` (`allow` / `prefer` / `forbid`) in SQLite (`V3-07`).
    SetProjectWorktreePolicy {
        project_id: String,
        policy: WorktreePolicy,
    },
    CreateThread {
        workspace_id: String,
        title: String,
        harness: HarnessKind,
        model_id: Option<String>,
        thinking_level: Option<ThinkingLevel>,
        native_session_id: Option<String>,
    },
    SelectThread {
        thread_id: String,
        tail_limit: usize,
    },
    /// Selects a local thread and loads a transcript window guaranteed to cover `target_seq`
    /// (used when jumping from a full-text search hit to an older message, `V3-16`).
    SelectThreadAtSeq {
        thread_id: String,
        target_seq: i64,
        tail_limit: usize,
    },
    SearchThreads {
        query: String,
        inbox_only: bool,
        page: usize,
        page_size: usize,
    },
    LoadOlderTranscriptPage {
        thread_id: String,
        before_seq: i64,
        limit: usize,
    },
    /// Loads up to `limit` newer transcript items strictly following `after_seq` (`WO-115`).
    LoadNewerTranscriptPage {
        thread_id: String,
        after_seq: i64,
        limit: usize,
    },
    /// Loads all transcript items in `[target_seq, before_seq)` in one batch so clicking an
    /// unloaded prompt anchor prepends the complete history cleanly (`WO-028`).
    LoadTranscriptUntilSeq {
        thread_id: String,
        target_seq: i64,
        before_seq: i64,
    },
    /// Searches the full persisted transcript of one local thread for in-thread `Ctrl+F` search,
    /// including unloaded historical pages (`WO-184`).
    SearchThreadTranscript {
        thread_id: String,
        query: String,
        case_sensitive: bool,
        user_only: bool,
        request_id: u64,
    },
    /// Loads the lightweight full list of real user-prompt anchors for `thread_id` (`WO-028`).
    LoadThreadPromptAnchors {
        thread_id: String,
    },
    /// Pins one finalized AI assistant output as a local reading-jump bookmark (`WO-190`).
    PinThreadOutput {
        thread_id: String,
        item_id: String,
        item_seq: i64,
        preview_text: String,
    },
    /// Unpins one pinned AI assistant output bookmark (`WO-190`).
    UnpinThreadOutput {
        thread_id: String,
        item_id: String,
    },
    /// Clears all pinned AI assistant output bookmarks for `thread_id` (`WO-190`).
    ClearThreadPinnedOutputs {
        thread_id: String,
    },
    /// Cancels one active (`armed` / `pending_delivery`) in-session wake timer from desktop UI (`WO-192`).
    CancelThreadTimer {
        thread_id: String,
        timer_id: String,
    },
    /// Synchronizes the UI composer's pending user-queued message count for `thread_id` so
    /// background timer wakes strictly yield to queued user messages (`WO-192`).
    SetThreadQueuedMessageCount {
        thread_id: String,
        queued_count: usize,
    },
    LoadPayloadChunk {
        thread_id: String,
        item_id: String,
        range: PayloadSliceRange,
    },
    /// Collapsible command: under channel backpressure, only the highest `version` for the same
    /// `draft_key` is retained in the coalesced map (`M4-06`).
    SaveDraft {
        payload: DraftPayload,
    },
    UpdateThreadConfig {
        thread_id: String,
        model_id: Option<String>,
        thinking_level: Option<ThinkingLevel>,
    },
    UpdateNativeSessionId {
        thread_id: String,
        native_session_id: Option<String>,
    },
    SubmitPrompt {
        /// Explicit local Composer opt-in for this submission only.
        request_next_prompts: bool,
        workspace_id: String,
        thread_id: Option<String>,
        content: String,
        harness: HarnessKind,
        model_id: Option<String>,
        thinking_level: Option<ThinkingLevel>,
        origin: SubmitOrigin,
        references: Vec<ThreadReference>,
    },
    /// Submits a user prompt together with inline draft annotations (`V3-11`), packing escaped
    /// `[#1]`/`[#2]` blocks only into the Harness prompt while keeping SQLite `UserMessage.content`
    /// strictly clean (zero FTS5 / `thread read` pollution).
    SubmitAnnotatedPrompt {
        workspace_id: String,
        thread_id: Option<String>,
        content: String,
        harness: HarnessKind,
        model_id: Option<String>,
        thinking_level: Option<ThinkingLevel>,
        origin: SubmitOrigin,
        references: Vec<ThreadReference>,
        annotations: Vec<DraftAnnotation>,
    },
    /// Submits a user prompt with optional text, thread references, inline annotations, and
    /// local image attachments (`V3-14`, supports image-only submissions with empty text).
    SubmitMediaPrompt {
        workspace_id: String,
        thread_id: Option<String>,
        content: String,
        harness: HarnessKind,
        model_id: Option<String>,
        thinking_level: Option<ThinkingLevel>,
        origin: SubmitOrigin,
        references: Vec<ThreadReference>,
        annotations: Vec<DraftAnnotation>,
        images: Vec<crate::model::ImageAttachment>,
    },
    SetWatchdogConfig {
        config: WatchdogConfig,
    },
    DismissWatchdogAlert {
        thread_id: String,
    },
    StopTurn {
        thread_id: String,
    },
    ResolveApproval {
        thread_id: String,
        interaction_id: String,
        approved: bool,
        note: Option<String>,
    },
    /// Approves an interactive request for the remainder of the session (`acceptForSession` /
    /// MCP `_meta: { persist: "session" }`, `WO-088`, `C-03`).
    ResolveApprovalForSession {
        thread_id: String,
        interaction_id: String,
        note: Option<String>,
    },
    ResolveQuestion {
        thread_id: String,
        interaction_id: String,
        selected_options: Vec<String>,
        free_text: Option<String>,
    },
    ResolveMultiQuestion {
        thread_id: String,
        interaction_id: String,
        answers: Vec<QuestionPromptAnswer>,
    },
    CancelQuestion {
        thread_id: String,
        interaction_id: String,
    },
    AppendTranscriptItem {
        thread_id: String,
        item: Box<TranscriptItem>,
    },
    PutPayloadBlob {
        thread_id: String,
        item_id: String,
        kind: PayloadBlobKind,
        content: String,
    },
    /// Clears the unread-changes badge for `thread_id` in SQLite once viewed on the right "改动" tab.
    MarkChangesRead {
        thread_id: String,
    },
    /// Lazily initializes `harness` (if needed) and fetches its live model catalog (`model/list`).
    RefreshModels {
        harness: HarnessKind,
    },
    /// Samples `app.exe` and any managed Job Object descendant processes without spawning a Harness.
    SampleMemoryTelemetry,
    /// Evaluates the idle reclaim gate for `harness` and tears down managed process tree(s)
    /// when hosted session(s) satisfy all 5 safety gates (`M1-08` Codex / `M2-04` Pi).
    ReclaimIdleProcess {
        harness: HarnessKind,
    },
    /// Lazily spawns or cold-resumes a Pi thread's native `pi --mode rpc` session without sending
    /// a user message (persisting/restoring empty JSONL v3 session identity & config, `M2-03`/`M2-04`).
    PreparePiSession {
        thread_id: String,
    },
    /// Reconnects to Codex and queries `thread/read(includeTurns: true)` to verify whether an
    /// interrupted/disconnected prompt was already accepted by native history (`M1-09`).
    CheckDisconnectRecovery {
        thread_id: String,
    },
    /// Explicitly resends the unconfirmed prompt after `thread/read` confirmed it was not recorded (`M1-09`).
    ConfirmDisconnectRetry {
        thread_id: String,
    },
    /// Dismisses a pending disconnect check or retry prompt without resending (`M1-09`).
    DismissDisconnectRetry {
        thread_id: String,
    },
    /// Switches the active ACP operational mode for an agy thread (`session/set_mode`, `M3-01`).
    SetAgySessionMode {
        thread_id: String,
        mode_id: String,
    },
    /// Sets the local Codex thread permission mode (`codex-ask` / `codex-auto` / `codex-full-access`);
    /// persists to SQLite and takes effect on the next `turn/start` without sending RPC (`WO-088`, `C-01`).
    SetThreadPermissionMode {
        thread_id: String,
        mode_id: String,
    },
    /// Stages the preferred permission mode for a brand-new Codex thread draft; consumed when
    /// the subsequent `SubmitPrompt*` creates the Codex thread (`WO-088`, `C-01`).
    StageNewCodexThreadPermission {
        mode_id: Option<String>,
    },
    /// Stages the preferred safe initial execution/permission mode for a brand-new ACP thread
    /// draft (`agy` or non-`agy` ACP harness); consumed when the subsequent `SubmitPrompt*`
    /// creates the matching harness thread so Turn 1 applies the chosen mode cleanly.
    ///
    /// - For native `agy`: rejects `auto` before ACP confirmation and allows `--dangerously-skip-permissions`.
    /// - For non-`agy` ACP harnesses: allows valid harness modes (including Qwen Code `auto`) and
    ///   rejects `agy`-exclusive `dangerously-skip-permissions`.
    StageNewAgyThreadPermission {
        harness: HarnessKind,
        mode_id: Option<String>,
    },
    /// Edits a previous user message in a local idle `agy` thread by cloning & truncating its
    /// native SQLite history (or starting a fresh session for Turn 1), truncating Workbench SQLite
    /// from that message onwards, and immediately rerunning with `new_content` (`WO-029`).
    EditAndRerunAgyMessage {
        thread_id: String,
        item_id: String,
        new_content: String,
    },
    /// Reads workspace-cached `agy` slash commands from SQLite `app_preferences` without ever
    /// spawning `agy.EXE` (`V3-10`).
    LoadWorkspaceAgyCommands {
        workspace_id: String,
    },
    /// Creates or updates a local `/` 3-field prompt template persisted in `app_preferences` (`V3-10`).
    UpsertSlashTemplate {
        template: SlashPromptTemplate,
    },
    /// Deletes a local `/` prompt template by name from `app_preferences` (`V3-10`).
    DeleteSlashTemplate {
        name: String,
    },
    /// Persists the default model & default thinking level for a single `harness` in SQLite
    /// `app_preferences` so `delegate start` and new threads can inherit it authoritatively (`WO-012`).
    SetHarnessDefaults {
        harness: HarnessKind,
        model_id: Option<String>,
        thinking_level: Option<ThinkingLevel>,
    },
    /// Replaces all per-harness default model & thinking level settings in SQLite `app_preferences` (`WO-012`).
    SyncAllHarnessDefaults {
        defaults: BTreeMap<HarnessKind, HarnessDefaultConfig>,
    },
    /// Read-only lookup of recent pinnable messages (`item_seq`) across current and historical
    /// local threads for the composer `@` completion popover (`V3-15`, zero schema changes).
    LoadMentionPinnedMessages {
        workspace_id: Option<String>,
        active_thread_id: Option<String>,
        limit: usize,
    },
    /// Extracts a strictly byte-bounded read-only excerpt from a referenced thread for manual
    /// insertion into the composer draft when the source is offline or tool-less (`M4-09`).
    ExtractThreadReferenceExcerpt {
        target_draft_key: String,
        reference: ThreadReference,
        max_bytes: usize,
    },
    /// Persists and toggles optional close-to-tray background host mode (`M5-04`).
    SetBackgroundHostMode {
        enabled: bool,
    },
    /// Normalizes, persists, and broadcasts the long-session auto-maintenance parameters (`WO-125`).
    UpdateLongSessionPolicy(LongSessionPolicyConfig),
    /// Enables or disables long-session auto-maintenance for a single local thread (`WO-127`).
    SetThreadLongSessionEnabled {
        thread_id: String,
        enabled: bool,
    },
    /// Manually triggers an in-place seamless native session relay for an idle local thread
    /// (`WO-126`), preserving the logical thread, transcript history, and armed watches.
    SeamlessRelayThread {
        thread_id: String,
    },
    /// Commit-on-Send cross-engine in-place handoff (`WO-154`): atomically creates or re-activates
    /// the target physical thread inside the same `handoff_chain_id`, inherits Worktree metadata,
    /// migrates armed `delegation_watches`, packs deterministic 12/16 KiB carried context, and
    /// dispatches the user's message on the target harness.
    HandoffAndSubmitPrompt {
        source_thread_id: String,
        target_harness: HarnessKind,
        model_id: Option<String>,
        thinking_level: Option<ThinkingLevel>,
        handoff_mode: HandoffMode,
        trigger_kind: HandoffTriggerKind,
        content: String,
        origin: SubmitOrigin,
        references: Vec<ThreadReference>,
        annotations: Vec<DraftAnnotation>,
        images: Vec<crate::model::ImageAttachment>,
    },
    /// Executes one-click rate-limit replay (`ReplayCleanTurn`) or partial continuation
    /// (`ContinueFromPartial`) on a backup engine without duplicating user bubbles or rolling back
    /// disk files (`WO-154`).
    HandoffRateLimitTurn {
        source_thread_id: String,
        target_harness: HarnessKind,
        model_id: Option<String>,
        thinking_level: Option<ThinkingLevel>,
        handoff_mode: HandoffMode,
    },
    /// Dismisses an active stream-tail rate-limit notice card without handing off (`WO-154`).
    DismissRateLimitNotice {
        thread_id: String,
    },
    /// Silences a Composer top-cap quota recovery reminder for the current reset cycle (`WO-154`).
    DismissQuotaRecoveredBanner {
        chain_id: String,
        cycle_key: String,
    },
    /// Reads the local host's Ed25519 `host_id` and DER X.509 `cert_sha256` summary (`M6-01`).
    GetLocalHostIdentity,
    /// Generates an out-of-band one-time pairing code (`wbpair1:...`) backed by a single-use nonce (`M6-01`).
    GeneratePairingCode {
        display_name: String,
        endpoints: Vec<String>,
        relay_url: Option<String>,
        ttl_ms: Option<i64>,
    },
    /// Generates a permissioned one-time `p4dpair2:` pairing code persisted in `peer_invites` (`WO-119A-1`/`WO-136`).
    GeneratePermissionedPairingCode {
        draft: PeerGrantDraft,
        ttl_ms: Option<i64>,
        endpoints_override: Option<Vec<String>>,
        relay_url_override: Option<Option<String>>,
    },
    /// Cancels an active one-time permissioned pairing invite (`WO-119A-1`).
    CancelPeerInvite {
        invite_id: String,
    },
    /// Creates (`expected_version == 0`) or optimistically updates a peer's inbound permission grant (`WO-119A-1`).
    UpdatePeerGrant {
        peer_id: String,
        expected_version: i64,
        draft: PeerGrantDraft,
    },
    /// Revokes a peer's inbound permission grant immediately without removing outbound peer trust (`WO-119A-1`).
    RevokePeerGrant {
        peer_id: String,
    },
    /// Lists all persisted inbound peer permission grants (`WO-119A-1`).
    ListPeerGrants,
    /// Validates and consumes a remote peer's v1 pairing code into SQLite `paired_peers` (`M6-01`).
    ConsumePairingCode {
        code: String,
    },
    /// Asynchronously redeems a `p4dpair2:` (or legacy `sbpair2:`/`wbpair2:`) permissioned pairing
    /// code over `sb-pair/1` TLS 1.3 (direct-first with Relay fallback), validates the response,
    /// persists trust, and dispatches an independent online probe (`WO-162`).
    ConsumePermissionedPairingCode {
        request_id: String,
        code: RedactedPairingCode,
    },
    /// Cancels an in-flight desktop outbound `p4dpair2:` pairing attempt (`WO-162`).
    /// Distinct from [`UiCommand::CancelPeerInvite`], which cancels an invite issued by this host.
    CancelPairingAttempt {
        request_id: String,
    },
    /// Performs an independent mTLS reachability & capability probe (`list_shared_workspaces` ->
    /// `get_capabilities` -> conditional `list_threads`) so peers without `ListThreads` still
    /// report Online cleanly (`WO-162`).
    ProbePairedPeer {
        host_id: String,
    },
    /// Lists persisted paired remote hosts (`M6-01`).
    ListPairedPeers {
        include_revoked: bool,
    },
    /// Revokes or restores a paired remote host and refreshes the live mTLS trust store (`M6-01`/`M6-02`).
    SetPairedPeerRevoked {
        host_id: String,
        revoked: bool,
    },
    /// Permanently removes a paired remote host, revokes its live mTLS trust, and closes any active
    /// remote view bound to that host (`M6-06`, clears `R-025` #4).
    RemovePairedPeer {
        host_id: String,
    },
    /// Enables or disables a local project in the `shared_workspaces` whitelist (`M6-03`).
    SetSharedWorkspaceEnabled {
        project_id: String,
        shared_workspace_id: Option<String>,
        enabled: bool,
    },
    /// Lists persisted shared workspace whitelist entries (`M6-03`).
    ListSharedWorkspaces {
        only_enabled: bool,
    },
    /// Starts the local mTLS Peer RPC listener on `addr` (`M6-04`).
    StartPeerServer {
        addr: SocketAddr,
        allow_loopback_for_test: bool,
    },
    /// Stops the local mTLS Peer RPC listener (`M6-04`).
    StopPeerServer,
    /// Persists and applies the local host's default cloud Relay WSS URL (`M7-03`).
    SetPeerRelayUrl {
        relay_url: Option<String>,
    },
    /// Atomically persists and applies both self-hosted Relay URL and optional access token (`WO-156`).
    SetPeerRelayConfig {
        relay_url: Option<String>,
        relay_token: Option<String>,
    },
    /// On-demand paginated thread listing for an expanded remote host or search query (`M6-05`).
    LoadRemoteHostThreads {
        host_id: String,
        shared_workspace_id: Option<String>,
        search: Option<String>,
        cursor: Option<String>,
        limit: usize,
    },
    /// Opens a single remote thread view and subscribes to its live incremental event stream (`M6-05`).
    OpenRemoteThread {
        host_id: String,
        thread_id: String,
        shared_workspace_id: Option<String>,
        tail_limit: usize,
        stream_queue_capacity: Option<usize>,
    },
    /// Creates a new ordinary thread in a remote shared workspace and subscribes to it (`WO-119C-1`, `WO-211A`).
    CreateRemoteThread {
        host_id: String,
        shared_workspace_id: String,
        harness: HarnessKind,
        model_id: Option<String>,
        thinking_level: Option<ThinkingLevel>,
        permission_mode: Option<String>,
        first_prompt: String,
        references: Vec<ThreadReference>,
        annotations: Vec<DraftAnnotation>,
        images: Vec<crate::model::ImageAttachment>,
        files: Vec<crate::model::FilePathAttachment>,
        submission_id: String,
    },
    /// Stops an actively running turn on a remote paired host without affecting local threads (`WO-119C-1`).
    StopRemoteThread {
        host_id: String,
        thread_id: String,
    },
    /// Queries caller-scoped harnesses, models, and capabilities from a remote paired host (`WO-119C-1`, `WO-206`, `WO-211B`).
    /// When `refresh == true`, asks a WO-206+ host to trigger a live catalog refresh before responding.
    LoadRemoteCapabilities {
        host_id: String,
        shared_workspace_id: Option<String>,
        refresh: bool,
    },
    /// Updates model/thinking/permission config on an existing remote thread without touching local defaults (`WO-119C-1`, `WO-211A`).
    UpdateRemoteThreadConfig {
        host_id: String,
        thread_id: String,
        shared_workspace_id: Option<String>,
        model_id: Option<String>,
        thinking_level: Option<ThinkingLevel>,
        permission_mode: Option<String>,
    },
    /// Fetches a remote thread's recorded image attachment thumbnail or full-res original bytes
    /// via WO-208 Peer RPC `read_file_bytes` on `.p4d-thread-attachments/<thread_id>/<rel_path>` (`WO-211A`).
    LoadRemoteThreadAttachmentBytes {
        host_id: String,
        shared_workspace_id: String,
        thread_id: String,
        /// Original `ImageAttachment.rel_path` (cache key on Desktop UI).
        attachment_rel_path: String,
        /// `true` requests bounded thumbnail PNG bytes; `false` requests full-res original bytes.
        thumbnail: bool,
        /// Relative path inside host `attachments_dir` to request (`rel_path` or `thumbnail_rel_path()`).
        request_rel_path: String,
        /// Expected SHA-256 hex digest of the full-res original image (verified when `thumbnail == false`).
        expected_sha256: Option<String>,
        /// Expected byte length of the full-res original image (verified when `thumbnail == false`).
        expected_byte_len: Option<u64>,
    },
    /// Loads an older (`before_seq`) or newer (`after_seq`) transcript page for the active remote thread (`WO-119C-1`).
    LoadRemoteTranscriptPage {
        host_id: String,
        thread_id: String,
        shared_workspace_id: Option<String>,
        before_seq: Option<i64>,
        after_seq: Option<i64>,
        limit: usize,
    },
    /// Lists direct entries of a scoped directory inside an authorized remote shared workspace (`WO-119C-2`, `WO-211B` P1-05).
    LoadRemoteWorkspaceDir {
        host_id: String,
        shared_workspace_id: String,
        relative_path: Option<String>,
        source: RemoteWorkspaceDirSource,
    },
    /// Reads a bounded read-only file preview inside an authorized remote shared workspace (`WO-119C-2`).
    ReadRemoteWorkspaceFile {
        host_id: String,
        shared_workspace_id: String,
        relative_path: String,
    },
    /// Loads confirmed file change summaries & diff previews for a remote thread (`WO-119C-2`).
    LoadRemoteThreadChanges {
        host_id: String,
        thread_id: String,
        shared_workspace_id: Option<String>,
    },
    /// Closes the active remote thread view, unsubscribes on the peer, and evicts its cache (`M6-05`).
    CloseRemoteThread,
    /// Sends a follow-up user prompt (with optional cross-host thread references) to an open remote
    /// thread over mTLS `thread_send` (`M6-06`, `WO-211B`).
    SendRemoteThreadPrompt {
        host_id: String,
        thread_id: String,
        shared_workspace_id: Option<String>,
        content: String,
        references: Vec<ThreadReference>,
        steer: bool,
        draft_key: String,
        draft_version: u64,
        submission_id: String,
    },
    /// Sends a follow-up user prompt with inline annotations to an open remote thread (`V3-11`, `WO-211B`).
    SendRemoteAnnotatedPrompt {
        host_id: String,
        thread_id: String,
        shared_workspace_id: Option<String>,
        content: String,
        references: Vec<ThreadReference>,
        annotations: Vec<DraftAnnotation>,
        steer: bool,
        draft_key: String,
        draft_version: u64,
        submission_id: String,
    },
    /// Cross-host media & file prompt variant: uploads local images/files via WO-195 chunked RPCs
    /// before dispatching `thread_send` (fails cleanly if remote host lacks `attachment_upload_v1`,
    /// NEVER silently drops images or files, `WO-211A`, `WO-211B`).
    SendRemoteMediaPrompt {
        host_id: String,
        thread_id: String,
        shared_workspace_id: Option<String>,
        content: String,
        references: Vec<ThreadReference>,
        annotations: Vec<DraftAnnotation>,
        images: Vec<crate::model::ImageAttachment>,
        files: Vec<crate::model::FilePathAttachment>,
        steer: bool,
        draft_key: String,
        draft_version: u64,
        submission_id: String,
    },
    /// Loads pending context retention proposals for an authorized remote thread (`WO-207`, `WO-211B`).
    LoadRemoteContextProposals {
        host_id: String,
        thread_id: String,
        shared_workspace_id: Option<String>,
        view_generation: Option<u64>,
        request_seq: u64,
    },
    /// Resolves (approve fact / approve credential guide / ignore) a pending context proposal on
    /// an authorized remote thread (`WO-207`, `WO-211B`).
    ResolveRemoteContextProposal {
        operation_id: String,
        host_id: String,
        thread_id: String,
        shared_workspace_id: Option<String>,
        proposal_id: String,
        decision: RemoteContextProposalDecision,
        view_generation: Option<u64>,
        request_seq: u64,
    },
    /// Loads pinned reading-bookmark outputs for an authorized remote thread (`WO-209`, `WO-211B`).
    LoadRemotePinnedOutputs {
        host_id: String,
        thread_id: String,
        shared_workspace_id: Option<String>,
        view_generation: Option<u64>,
        request_seq: u64,
    },
    /// Pins, unpins, or clears pinned reading-bookmark outputs on an authorized remote thread (`WO-209`, `WO-211B`).
    SetRemotePinnedOutput {
        operation_id: String,
        host_id: String,
        thread_id: String,
        shared_workspace_id: Option<String>,
        action: RemotePinnedOutputAction,
        view_generation: Option<u64>,
        request_seq: u64,
    },
    /// Resolves a pending approval or structured question on a paired remote host over mTLS
    /// `resolve_interaction` RPC (`V3-06`). Strictly manual desktop UI click only; NEVER exposed
    /// to Codex `dynamicTools`, `workbench-cli`, or any AI-callable control channel.
    ResolveRemoteInteraction {
        host_id: String,
        thread_id: String,
        shared_workspace_id: Option<String>,
        interaction_id: String,
        action: RemoteInteractionAction,
    },
    /// Reconciles in-flight `Dispatching` delegations targeting `host_id` via `delegate_reconcile`
    /// without ever automatically re-running unconfirmed attempts (`M6-04`).
    ReconcileRemoteDelegations {
        host_id: String,
    },
    /// Renames a remote thread and locks its title over Peer RPC `rename_thread` (`WO-181`).
    RemoteRenameThread {
        host_id: String,
        thread_id: String,
        shared_workspace_id: Option<String>,
        title: String,
    },
    /// Cascade-archives a remote thread and its descendants over Peer RPC `archive_thread` (`WO-181`).
    RemoteArchiveThread {
        host_id: String,
        thread_id: String,
        shared_workspace_id: Option<String>,
    },
    /// Restores an archived remote thread over Peer RPC `unarchive_thread` (`WO-181`).
    RemoteUnarchiveThread {
        host_id: String,
        thread_id: String,
        shared_workspace_id: Option<String>,
        include_descendants: bool,
    },
    /// Syncs pinned state for a remote thread in host `app_preferences["pinned_threads"]` (`WO-181`).
    RemoteSetThreadPinned {
        host_id: String,
        thread_id: String,
        shared_workspace_id: Option<String>,
        pinned: bool,
    },
    /// Forks a remote thread over Peer RPC `fork_thread` and returns the new thread summary (`WO-181`).
    RemoteForkThread {
        host_id: String,
        source_thread_id: String,
        shared_workspace_id: Option<String>,
        fork_from_item_seq: Option<i64>,
        fork_from_item_id: Option<String>,
    },
    /// Lists authorized scheduled tasks on a paired remote host (`WO-181`).
    LoadRemoteScheduledTasks {
        host_id: String,
        shared_workspace_id: Option<String>,
    },
    /// Triggers an immediate run of an authorized remote scheduled task (`WO-181`).
    RemoteRunScheduledTask {
        host_id: String,
        task_id: String,
        shared_workspace_id: Option<String>,
    },
    /// Enables or disables an authorized remote scheduled task (`WO-181`).
    RemoteToggleScheduledTask {
        host_id: String,
        task_id: String,
        shared_workspace_id: Option<String>,
        enabled: bool,
    },
    /// Branches a local thread from its latest message or a specific completed message (`V3-19`).
    ForkThread {
        source_thread_id: String,
        fork_from_item_seq: Option<i64>,
        fork_from_item_id: Option<String>,
        remote_host_id: Option<String>,
    },
    /// Manually renames a local thread and locks its title against automatic overwrites (`WO-007`).
    RenameThread {
        thread_id: String,
        title: String,
    },
    /// Queries the authoritative SQLite count of active (`archived_at_ms IS NULL`) recursive
    /// descendant sub-threads beneath `thread_id` for the archive confirmation dialog (`WO-007`, B-1).
    CountThreadDescendants {
        thread_id: String,
    },
    /// Recursively archives a local thread together with all descendant sub-threads (`WO-007`).
    ArchiveThread {
        thread_id: String,
    },
    /// Restores an archived local thread (and optionally its archived descendants) to the sidebar (`WO-007`).
    UnarchiveThread {
        thread_id: String,
        include_descendants: bool,
    },
    /// Loads all persisted archived local threads for the Settings "已归档" view (`WO-007`).
    ListArchivedThreads,
    /// Permanently deletes all archived local threads (`archived_at_ms IS NOT NULL`) inside a
    /// single SQLite transaction, leaving active threads untouched (`WO-118`).
    PurgeAllArchivedThreads,
    /// Read-only scan of external local Harness sessions (Codex / Antigravity `agy` / Pi).
    ScanLocalSessions {
        roots: Option<LocalSessionScanRoots>,
    },
    /// Idempotently imports selected external local Harness sessions into Workbench SQLite.
    ImportLocalSessions {
        items: Vec<LocalSessionImportItem>,
        roots: Option<LocalSessionScanRoots>,
    },
    /// Asynchronously queries `agy --print=/usage --output-format stream-json` for account quota
    /// without blocking `CoreWorker` (respects cooldown unless `force == true`).
    RefreshAgyQuota {
        force: bool,
    },
    /// Persists freshly sampled quota window back-calculation values into SQLite (`WO-152`).
    SaveQuotaBackcalcSamples {
        samples: BTreeMap<String, QuotaWindowUsageSample>,
    },
    /// Runs an isolated, read-only `/btw` sidebar explanation request (`WO-120B`).
    /// Never writes SQLite `threads` / `transcript_items` and never touches active main sessions.
    AskBtwSideExplain {
        request_id: String,
        thread_id: String,
        workspace_path: Option<String>,
        harness: HarnessKind,
        model_id: Option<String>,
        prompt: String,
    },
    /// Cancels an in-flight `/btw` sidebar explanation request by terminating its isolated process (`WO-120B`).
    CancelBtwSideExplain {
        request_id: String,
    },
    /// Requests an isolated, lightweight `dsh-predict`-style sideband next-prompt prediction (`WO-166`).
    /// Runs without tools/MCP, with thinking off/lowest, 20s hard timeout, and 64-entry LRU cache.
    RequestComposerPrediction {
        thread_id: String,
        harness: Option<HarnessKind>,
        model_id: Option<String>,
    },
    /// Immediately cancels any in-flight sideband composer prediction for `thread_id`
    /// (or all threads when `thread_id` is `None`) (`WO-166`).
    CancelComposerPrediction {
        thread_id: Option<String>,
    },
    /// Updates Pocket4D external MCP gateway settings and hot-reloads the listener (`WO-137A`).
    ConfigureMcpBridge {
        enabled: Option<bool>,
        port: Option<u16>,
        allow_user_turn_trigger: Option<bool>,
    },
    /// Rotates the MCP gateway's 256-bit CSPRNG Bearer token immediately (`WO-137A`).
    RotateMcpBridgeToken,
    /// Removes a persisted MCP webhook event subscription by ID (`WO-137A`).
    RemoveMcpBridgeSubscription {
        subscription_id: String,
    },
    /// Creates or updates a system-level scheduled task in SQLite and syncs the OS scheduler (`WO-159`).
    UpsertScheduledTask {
        draft: crate::schedule::ScheduledTaskDraft,
    },
    /// Creates or updates a system-level scheduled task with optional immediate first run and
    /// emits [`CoreEvent::ScheduledTaskUpserted`] carrying real OS sync state (`WO-223`).
    UpsertScheduledTaskWithOptions {
        draft: crate::schedule::ScheduledTaskDraft,
        run_immediately: bool,
    },
    /// Enables or disables a scheduled task and registers/removes it from the OS scheduler (`WO-159`).
    SetScheduledTaskEnabled {
        task_id: String,
        enabled: bool,
    },
    /// Deletes a scheduled task from SQLite and removes its OS scheduler job (`WO-159`).
    DeleteScheduledTask {
        task_id: String,
    },
    /// Immediately triggers a scheduled task run in the background (`WO-159`).
    RunScheduledTaskNow {
        task_id: String,
    },
    /// Loads recent execution run history for `task_id` (`WO-159`).
    LoadScheduledTaskRuns {
        task_id: String,
        limit: usize,
    },
    /// Reconciles all persisted scheduled tasks bidirectionally with the OS native scheduler (`WO-159`).
    SyncScheduledTasksWithOs,
    /// Loads global host delegation route defaults (`WO-160`).
    LoadGlobalDelegationRoutes,
    /// Persists global host delegation route defaults (`WO-160`).
    SaveGlobalDelegationRoutes {
        routes: crate::context::GlobalDelegationRoutes,
    },
    /// Loads project conventions, delegation override, credential usage guides, and project facts (`WO-160`).
    LoadProjectContext {
        project_id: String,
    },
    /// Saves project conventions text (<= 2048 B, secret-scanned) and delegation override (`WO-160`).
    SaveProjectContextProfile {
        project_id: String,
        conventions_text: String,
        delegation_override: crate::context::ProjectDelegationOverride,
    },
    /// Creates or updates a metadata-only credential usage guide card (zero plaintext secrets, `WO-160`).
    UpsertProjectCredentialGuide {
        project_id: String,
        alias: String,
        purpose: String,
        allowed_actions: Vec<String>,
        usage_hint: String,
        require_approval: bool,
    },
    /// Revokes a project credential usage guide card (`WO-160`).
    RevokeProjectCredentialGuide {
        guide_id: String,
        project_id: String,
    },
    /// Loads live read-only context inspector snapshot & active pinned facts for a local thread (`WO-160`).
    LoadThreadContextInspector {
        thread_id: String,
    },
    /// Pins a durable fact (thread or project scoped; secret-scanned & 4096 B budgeted, `WO-160`).
    AddPinnedFact {
        scope_kind: crate::context::FactScopeKind,
        thread_id: Option<String>,
        project_id: Option<String>,
        fact_kind: crate::context::FactKind,
        content: String,
        source_item_id: Option<String>,
        source_item_seq: Option<i64>,
    },
    /// Revokes an active pinned fact (never blocked by budget overflow, `WO-160`).
    RevokePinnedFact {
        fact_id: String,
        thread_id: Option<String>,
        project_id: Option<String>,
    },
    /// Applies a human decision (approve with optional edits, or ignore) to a pending context
    /// proposal (`WO-164` §7.1).
    ResolveContextProposal {
        operation_id: String,
        thread_id: String,
        proposal_id: String,
        expected_proposal_seq: i64,
        expected_target: crate::context::ExpectedContextTarget,
        decision: crate::context::ContextProposalDecision,
    },
    /// Optimistically edits an active archived pinned fact in place (`WO-164` §7.1).
    UpdatePinnedFact {
        operation_id: String,
        fact_id: String,
        expected_revision: i64,
        topic_key: Option<String>,
        fact_kind: crate::context::FactKind,
        content: String,
    },
    /// Optimistically edits an active project credential usage guide in place by `guide_id`
    /// (`WO-164` §7.1).
    UpdateProjectCredentialGuide {
        operation_id: String,
        guide_id: String,
        expected_revision: i64,
        alias: String,
        purpose: String,
        allowed_actions: Vec<String>,
        usage_hint: String,
        require_approval: bool,
    },
    Shutdown,
}

impl UiCommand {
    pub const fn kind_name(&self) -> &'static str {
        match self {
            Self::LoadInitialState { .. } => "LoadInitialState",
            Self::HydratePinnedThreads { .. } => "HydratePinnedThreads",
            Self::OpenWorkspace { .. } => "OpenWorkspace",
            Self::OpenUncategorizedWorkspace => "OpenUncategorizedWorkspace",
            Self::RemoveWorkspaceMigrateToUncategorized { .. } => {
                "RemoveWorkspaceMigrateToUncategorized"
            }
            Self::SetProjectWorktreePolicy { .. } => "SetProjectWorktreePolicy",
            Self::CreateThread { .. } => "CreateThread",
            Self::SelectThread { .. } => "SelectThread",
            Self::SelectThreadAtSeq { .. } => "SelectThreadAtSeq",
            Self::SearchThreads { .. } => "SearchThreads",
            Self::LoadOlderTranscriptPage { .. } => "LoadOlderTranscriptPage",
            Self::LoadNewerTranscriptPage { .. } => "LoadNewerTranscriptPage",
            Self::LoadTranscriptUntilSeq { .. } => "LoadTranscriptUntilSeq",
            Self::SearchThreadTranscript { .. } => "SearchThreadTranscript",
            Self::LoadThreadPromptAnchors { .. } => "LoadThreadPromptAnchors",
            Self::PinThreadOutput { .. } => "PinThreadOutput",
            Self::UnpinThreadOutput { .. } => "UnpinThreadOutput",
            Self::ClearThreadPinnedOutputs { .. } => "ClearThreadPinnedOutputs",
            Self::CancelThreadTimer { .. } => "CancelThreadTimer",
            Self::SetThreadQueuedMessageCount { .. } => "SetThreadQueuedMessageCount",
            Self::LoadPayloadChunk { .. } => "LoadPayloadChunk",
            Self::SaveDraft { .. } => "SaveDraft",
            Self::UpdateThreadConfig { .. } => "UpdateThreadConfig",
            Self::UpdateNativeSessionId { .. } => "UpdateNativeSessionId",
            Self::SubmitPrompt { .. }
            | Self::SubmitAnnotatedPrompt { .. }
            | Self::SubmitMediaPrompt { .. } => "SubmitPrompt",
            Self::SetWatchdogConfig { .. } => "SetWatchdogConfig",
            Self::DismissWatchdogAlert { .. } => "DismissWatchdogAlert",
            Self::StopTurn { .. } => "StopTurn",
            Self::ResolveApproval { .. } => "ResolveApproval",
            Self::ResolveApprovalForSession { .. } => "ResolveApprovalForSession",
            Self::ResolveQuestion { .. } => "ResolveQuestion",
            Self::ResolveMultiQuestion { .. } => "ResolveMultiQuestion",
            Self::CancelQuestion { .. } => "CancelQuestion",
            Self::AppendTranscriptItem { .. } => "AppendTranscriptItem",
            Self::PutPayloadBlob { .. } => "PutPayloadBlob",
            Self::MarkChangesRead { .. } => "MarkChangesRead",
            Self::RefreshModels { .. } => "RefreshModels",
            Self::SampleMemoryTelemetry => "SampleMemoryTelemetry",
            Self::ReclaimIdleProcess { .. } => "ReclaimIdleProcess",
            Self::PreparePiSession { .. } => "PreparePiSession",
            Self::CheckDisconnectRecovery { .. } => "CheckDisconnectRecovery",
            Self::ConfirmDisconnectRetry { .. } => "ConfirmDisconnectRetry",
            Self::DismissDisconnectRetry { .. } => "DismissDisconnectRetry",
            Self::SetAgySessionMode { .. } => "SetAgySessionMode",
            Self::SetThreadPermissionMode { .. } => "SetThreadPermissionMode",
            Self::StageNewCodexThreadPermission { .. } => "StageNewCodexThreadPermission",
            Self::StageNewAgyThreadPermission { .. } => "StageNewAgyThreadPermission",
            Self::EditAndRerunAgyMessage { .. } => "EditAndRerunAgyMessage",
            Self::LoadWorkspaceAgyCommands { .. } => "LoadWorkspaceAgyCommands",
            Self::UpsertSlashTemplate { .. } => "UpsertSlashTemplate",
            Self::DeleteSlashTemplate { .. } => "DeleteSlashTemplate",
            Self::SetHarnessDefaults { .. } => "SetHarnessDefaults",
            Self::SyncAllHarnessDefaults { .. } => "SyncAllHarnessDefaults",
            Self::LoadMentionPinnedMessages { .. } => "LoadMentionPinnedMessages",
            Self::ExtractThreadReferenceExcerpt { .. } => "ExtractThreadReferenceExcerpt",
            Self::SetBackgroundHostMode { .. } => "SetBackgroundHostMode",
            Self::UpdateLongSessionPolicy(_) => "UpdateLongSessionPolicy",
            Self::SetThreadLongSessionEnabled { .. } => "SetThreadLongSessionEnabled",
            Self::SeamlessRelayThread { .. } => "SeamlessRelayThread",
            Self::HandoffAndSubmitPrompt { .. } => "HandoffAndSubmitPrompt",
            Self::HandoffRateLimitTurn { .. } => "HandoffRateLimitTurn",
            Self::DismissRateLimitNotice { .. } => "DismissRateLimitNotice",
            Self::DismissQuotaRecoveredBanner { .. } => "DismissQuotaRecoveredBanner",
            Self::GetLocalHostIdentity => "GetLocalHostIdentity",
            Self::GeneratePairingCode { .. } => "GeneratePairingCode",
            Self::GeneratePermissionedPairingCode { .. } => "GeneratePermissionedPairingCode",
            Self::CancelPeerInvite { .. } => "CancelPeerInvite",
            Self::UpdatePeerGrant { .. } => "UpdatePeerGrant",
            Self::RevokePeerGrant { .. } => "RevokePeerGrant",
            Self::ListPeerGrants => "ListPeerGrants",
            Self::ConsumePairingCode { .. } => "ConsumePairingCode",
            Self::ConsumePermissionedPairingCode { .. } => "ConsumePermissionedPairingCode",
            Self::CancelPairingAttempt { .. } => "CancelPairingAttempt",
            Self::ProbePairedPeer { .. } => "ProbePairedPeer",
            Self::ListPairedPeers { .. } => "ListPairedPeers",
            Self::SetPairedPeerRevoked { .. } => "SetPairedPeerRevoked",
            Self::RemovePairedPeer { .. } => "RemovePairedPeer",
            Self::SetSharedWorkspaceEnabled { .. } => "SetSharedWorkspaceEnabled",
            Self::ListSharedWorkspaces { .. } => "ListSharedWorkspaces",
            Self::StartPeerServer { .. } => "StartPeerServer",
            Self::StopPeerServer => "StopPeerServer",
            Self::SetPeerRelayUrl { .. } => "SetPeerRelayUrl",
            Self::SetPeerRelayConfig { .. } => "SetPeerRelayConfig",
            Self::LoadRemoteHostThreads { .. } => "LoadRemoteHostThreads",
            Self::OpenRemoteThread { .. } => "OpenRemoteThread",
            Self::CreateRemoteThread { .. } => "CreateRemoteThread",
            Self::StopRemoteThread { .. } => "StopRemoteThread",
            Self::LoadRemoteCapabilities { .. } => "LoadRemoteCapabilities",
            Self::UpdateRemoteThreadConfig { .. } => "UpdateRemoteThreadConfig",
            Self::LoadRemoteThreadAttachmentBytes { .. } => "LoadRemoteThreadAttachmentBytes",
            Self::LoadRemoteTranscriptPage { .. } => "LoadRemoteTranscriptPage",
            Self::LoadRemoteWorkspaceDir { .. } => "LoadRemoteWorkspaceDir",
            Self::ReadRemoteWorkspaceFile { .. } => "ReadRemoteWorkspaceFile",
            Self::LoadRemoteThreadChanges { .. } => "LoadRemoteThreadChanges",
            Self::CloseRemoteThread => "CloseRemoteThread",
            Self::SendRemoteThreadPrompt { .. }
            | Self::SendRemoteAnnotatedPrompt { .. }
            | Self::SendRemoteMediaPrompt { .. } => {
                "SendRemoteThreadPrompt"
            }
            Self::LoadRemoteContextProposals { .. } => "LoadRemoteContextProposals",
            Self::ResolveRemoteContextProposal { .. } => "ResolveRemoteContextProposal",
            Self::LoadRemotePinnedOutputs { .. } => "LoadRemotePinnedOutputs",
            Self::SetRemotePinnedOutput { .. } => "SetRemotePinnedOutput",
            Self::ResolveRemoteInteraction { .. } => "ResolveRemoteInteraction",
            Self::ReconcileRemoteDelegations { .. } => "ReconcileRemoteDelegations",
            Self::RemoteRenameThread { .. } => "RemoteRenameThread",
            Self::RemoteArchiveThread { .. } => "RemoteArchiveThread",
            Self::RemoteUnarchiveThread { .. } => "RemoteUnarchiveThread",
            Self::RemoteSetThreadPinned { .. } => "RemoteSetThreadPinned",
            Self::RemoteForkThread { .. } => "RemoteForkThread",
            Self::LoadRemoteScheduledTasks { .. } => "LoadRemoteScheduledTasks",
            Self::RemoteRunScheduledTask { .. } => "RemoteRunScheduledTask",
            Self::RemoteToggleScheduledTask { .. } => "RemoteToggleScheduledTask",
            Self::ForkThread { .. } => "ForkThread",
            Self::RenameThread { .. } => "RenameThread",
            Self::CountThreadDescendants { .. } => "CountThreadDescendants",
            Self::ArchiveThread { .. } => "ArchiveThread",
            Self::UnarchiveThread { .. } => "UnarchiveThread",
            Self::ListArchivedThreads => "ListArchivedThreads",
            Self::PurgeAllArchivedThreads => "PurgeAllArchivedThreads",
            Self::ScanLocalSessions { .. } => "ScanLocalSessions",
            Self::ImportLocalSessions { .. } => "ImportLocalSessions",
            Self::RefreshAgyQuota { .. } => "RefreshAgyQuota",
            Self::SaveQuotaBackcalcSamples { .. } => "SaveQuotaBackcalcSamples",
            Self::AskBtwSideExplain { .. } => "AskBtwSideExplain",
            Self::CancelBtwSideExplain { .. } => "CancelBtwSideExplain",
            Self::RequestComposerPrediction { .. } => "RequestComposerPrediction",
            Self::CancelComposerPrediction { .. } => "CancelComposerPrediction",
            Self::ConfigureMcpBridge { .. } => "ConfigureMcpBridge",
            Self::RotateMcpBridgeToken => "RotateMcpBridgeToken",
            Self::RemoveMcpBridgeSubscription { .. } => "RemoveMcpBridgeSubscription",
            Self::UpsertScheduledTask { .. } => "UpsertScheduledTask",
            Self::UpsertScheduledTaskWithOptions { .. } => "UpsertScheduledTaskWithOptions",
            Self::SetScheduledTaskEnabled { .. } => "SetScheduledTaskEnabled",
            Self::DeleteScheduledTask { .. } => "DeleteScheduledTask",
            Self::RunScheduledTaskNow { .. } => "RunScheduledTaskNow",
            Self::LoadScheduledTaskRuns { .. } => "LoadScheduledTaskRuns",
            Self::SyncScheduledTasksWithOs => "SyncScheduledTasksWithOs",
            Self::LoadGlobalDelegationRoutes => "LoadGlobalDelegationRoutes",
            Self::SaveGlobalDelegationRoutes { .. } => "SaveGlobalDelegationRoutes",
            Self::LoadProjectContext { .. } => "LoadProjectContext",
            Self::SaveProjectContextProfile { .. } => "SaveProjectContextProfile",
            Self::UpsertProjectCredentialGuide { .. } => "UpsertProjectCredentialGuide",
            Self::RevokeProjectCredentialGuide { .. } => "RevokeProjectCredentialGuide",
            Self::LoadThreadContextInspector { .. } => "LoadThreadContextInspector",
            Self::AddPinnedFact { .. } => "AddPinnedFact",
            Self::RevokePinnedFact { .. } => "RevokePinnedFact",
            Self::ResolveContextProposal { .. } => "ResolveContextProposal",
            Self::UpdatePinnedFact { .. } => "UpdatePinnedFact",
            Self::UpdateProjectCredentialGuide { .. } => "UpdateProjectCredentialGuide",
            Self::Shutdown => "Shutdown",
        }
    }
}

/// Read-only per-thread context inspector snapshot emitted to the session-bottom popover
/// and in-thread approval card tray (`WO-160`, `WO-164`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ThreadContextInspectorSnapshot {
    pub thread_id: String,
    pub workspace_id: String,
    pub harness: HarnessKind,
    pub capability_profile: crate::context::CapabilityProfile,
    pub agy_billing_provenance: crate::store::AgyBillingProvenance,
    pub compaction_generation: i64,
    pub delivery_status: crate::store::ContextDeliveryStatus,
    pub frozen_prefix_hash: Option<String>,
    pub delivered_effective_digest: Option<String>,
    pub active_facts: Vec<crate::context::PinnedFact>,
    /// Unmerged active pinned facts across both this thread and its project (including records
    /// shadowed in `active_facts` by a newer cross-scope winner on the same `topic_key`), used
    /// for accurate optimistic-concurrency `ExpectedContextTarget` resolution (`WO-164` P1-1).
    pub scope_active_facts: Vec<crate::context::PinnedFact>,
    pub active_facts_bytes: usize,
    pub max_facts_bytes: usize,
    /// True when Long-Session Optimization (and therefore the host fixed approval rule) is enabled.
    pub approval_rule_enabled: bool,
    /// Pending context retention proposals for this thread, newest (`proposal_seq DESC`) first.
    pub pending_proposals: Vec<crate::context::ContextProposal>,
    /// Active metadata-only credential usage guides for this thread's project.
    pub credential_guides: Vec<crate::context::CredentialGuideSummary>,
    /// True when the active engine session can submit `context_propose` proposals (false for
    /// legacy Codex native sessions resumed without `context_propose` registered yet).
    pub context_proposal_tool_ready: bool,
}

impl ThreadContextInspectorSnapshot {
    /// Returns all unmerged per-scope active facts when populated, falling back to `active_facts`
    /// for synthetic or legacy snapshots (`WO-164` P1-1).
    pub fn target_lookup_facts(&self) -> &[crate::context::PinnedFact] {
        if self.scope_active_facts.is_empty() {
            &self.active_facts
        } else {
            &self.scope_active_facts
        }
    }
}

impl Default for ThreadContextInspectorSnapshot {
    fn default() -> Self {
        Self {
            thread_id: String::new(),
            workspace_id: String::new(),
            harness: HarnessKind::Codex,
            capability_profile: crate::context::CapabilityProfile::Standard,
            agy_billing_provenance: crate::store::AgyBillingProvenance::DefaultAgentClean,
            compaction_generation: 0,
            delivery_status: crate::store::ContextDeliveryStatus::Pending,
            frozen_prefix_hash: None,
            delivered_effective_digest: None,
            active_facts: Vec::new(),
            scope_active_facts: Vec::new(),
            active_facts_bytes: 0,
            max_facts_bytes: crate::context::MAX_PINNED_FACTS_BYTES,
            approval_rule_enabled: false,
            pending_proposals: Vec::new(),
            credential_guides: Vec::new(),
            context_proposal_tool_ready: true,
        }
    }
}

/// Structured events emitted by the Rust core runtime back to GPUI.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CoreEvent {
    /// Ephemeral local-only Composer events. Never project into Peer or MCP.
    NextPromptsReady {
        thread_id: String,
        user_item_id: String,
        user_item_seq: i64,
        candidates: Vec<String>,
    },
    PredictionTailPending {
        thread_id: String,
        pending: bool,
    },
    /// Indicates whether an isolated sideband composer prediction call is currently running (`WO-166`).
    ComposerPredictionPending {
        thread_id: String,
        last_item_seq: i64,
        pending: bool,
    },
    /// Result of one isolated sideband composer prediction call (`WO-166`).
    ComposerPredictionReady {
        thread_id: String,
        last_item_seq: i64,
        suggestion: Option<String>,
        harness: HarnessKind,
        model_id: Option<String>,
        cached: bool,
    },
    WatchdogStatusUpdated {
        alerts: Vec<WatchdogAlertEntry>,
    },
    InitialStateLoaded(InitialStoreSnapshot),
    /// Lightweight summaries hydrated for pinned local threads residing outside page 0 (`WO-018`).
    PinnedThreadsHydrated {
        threads: Vec<ThreadSummary>,
    },
    WorkspaceOpened {
        project: WorkspaceProject,
        projects: Vec<WorkspaceProject>,
    },
    /// A local workspace was removed after atomically migrating all its threads to
    /// `ws-uncategorized` (`WO-118`).
    WorkspaceRemoved {
        project_id: String,
        migrated_threads: usize,
        projects: Vec<WorkspaceProject>,
        shared_workspaces: Vec<SharedWorkspaceRecord>,
    },
    ThreadCreated {
        thread: ThreadSummary,
        tail_page: TranscriptPage,
    },
    ThreadSelected {
        thread: ThreadSummary,
        tail_page: TranscriptPage,
        draft: Option<DraftPayload>,
        usage: Option<SessionUsageSnapshot>,
    },
    /// Refreshed transcript tail page emitted after an in-place thread rollback/truncation (`WO-029`).
    ThreadTailPageLoaded {
        thread: ThreadSummary,
        tail_page: TranscriptPage,
    },
    SearchResults(ThreadSearchPage),
    OlderTranscriptPageLoaded(TranscriptPage),
    /// Newer transcript page loaded via `LoadNewerTranscriptPage` (`WO-115`).
    NewerTranscriptPageLoaded(TranscriptPage),
    /// Full lightweight list of real user-prompt navigation anchors for `thread_id` (`WO-028`).
    ThreadPromptAnchorsLoaded {
        thread_id: String,
        anchors: Vec<ThreadPromptAnchor>,
    },
    /// Authoritative pinned AI output bookmarks for `thread_id`, sorted `item_seq ASC` (`WO-190`).
    ThreadPinnedOutputsUpdated {
        thread_id: String,
        pinned_outputs: Vec<ThreadPinnedOutput>,
    },
    /// Full-thread occurrence matches returned by [`UiCommand::SearchThreadTranscript`] (`WO-184`).
    ThreadTranscriptSearchResults {
        thread_id: String,
        request_id: u64,
        query: String,
        case_sensitive: bool,
        user_only: bool,
        matches: Vec<ThreadTranscriptMatch>,
    },
    PayloadChunkLoaded(PayloadSlice),
    DraftSaved {
        draft_key: String,
        version: u64,
        saved_len: usize,
        applied: bool,
    },
    ThreadConfigUpdated {
        thread_id: String,
        model_id: Option<String>,
        thinking_level: Option<ThinkingLevel>,
    },
    NativeSessionUpdated {
        thread_id: String,
        native_session_id: Option<String>,
    },
    /// Native session file path persisted for a thread (e.g. Pi JSONL v3 `sessionFile`).
    NativeSessionFileUpdated {
        thread_id: String,
        native_session_file: Option<String>,
    },
    /// Thread title updated by a Harness (e.g. agy ACP `session_info_update`).
    ThreadTitleUpdated {
        thread_id: String,
        title: String,
    },
    /// Local thread pinned state updated in SQLite `app_preferences["pinned_threads"]` (`WO-181`).
    ThreadPinnedUpdated {
        thread_id: String,
        is_pinned: bool,
    },
    /// Operational session mode updated by a Harness (e.g. agy ACP `current_mode_update` / `session/set_mode`).
    SessionModeUpdated {
        thread_id: String,
        mode_id: String,
    },
    /// Live `agy` ACP `availableModes` list reported by `session/new` or `session/load` (`V3-09`).
    AgyModesLoaded {
        modes: Vec<AgyModeOption>,
    },
    PromptSubmitted {
        thread: ThreadSummary,
        user_item: SequencedTranscriptItem,
        created_new_thread: bool,
        origin: SubmitOrigin,
    },
    TurnStopped {
        updated_thread: ThreadSummary,
        outcome: StopTurnOutcome,
        notice_item: SequencedTranscriptItem,
    },
    InteractionRequested {
        updated_thread: ThreadSummary,
        item: SequencedTranscriptItem,
    },
    InteractionResolved {
        updated_thread: ThreadSummary,
        interaction_id: String,
        resolution: InteractionResolution,
    },
    /// Confirmed turn-level unified file changes projected from Codex (`turn/diff/updated` or
    /// succeeded `item/fileChange`) and persisted in SQLite for the right-panel "改动" tab.
    TurnChangesUpdated {
        thread_id: String,
        changes: Vec<UnifiedDiffFile>,
    },
    TranscriptItemAppended {
        thread_id: String,
        item: SequencedTranscriptItem,
    },
    PayloadBlobStored {
        meta: PayloadBlobMeta,
    },
    /// Live model list returned by `model/list` (Codex) or `get_available_models` (Pi).
    ModelsLoaded {
        harness: HarnessKind,
        models: Vec<ModelOption>,
    },
    /// Live thinking-level list returned by a Harness (e.g. Pi `get_available_thinking_levels`).
    ThinkingLevelsLoaded {
        harness: HarnessKind,
        levels: Vec<ThinkingLevel>,
    },
    /// Real Windows private working set breakdown for `app.exe` + managed Job Object process tree.
    MemoryTelemetryUpdated(ProcessTreeTelemetry),
    /// Manual/auto idle-reclaim gate evaluation, teardown progress, and cold-resume latency (`M1-08`/`M2-04`/`M3-04`).
    ProcessReclaimUpdated(ProcessReclaimReport),
    /// Live agy detached background tasks, running subagents, wake-observer & native-status keepalive telemetry (`M3-03`/`M3-04`).
    AgyBackgroundStatusUpdated {
        thread_id: String,
        status: AgyBackgroundStatus,
    },
    /// Latest read-only agy execution plan snapshot (overwrites in-place; never blocks Gate-4 reclaim, `V3-12`).
    AgyPlanUpdated {
        thread_id: String,
        plan: AgyPlanSnapshot,
    },
    /// Native `agy` slash commands updated from live ACP `available_commands_update` or workspace
    /// cache (`thread_id == None` when loaded from workspace cache without spawning `agy.EXE`, `V3-10`).
    AgyCommandsUpdated {
        workspace_id: String,
        thread_id: Option<String>,
        commands: Vec<AgySlashCommand>,
    },
    /// Full sorted list of persisted local `/` 3-field prompt templates after upsert/delete (`V3-10`).
    SlashTemplatesUpdated {
        templates: Vec<SlashPromptTemplate>,
    },
    /// Updated authoritative per-harness default model & thinking level map from `app_preferences` (`WO-012`).
    HarnessDefaultsUpdated {
        defaults: BTreeMap<HarnessKind, HarnessDefaultConfig>,
    },
    /// Recent pinnable message candidates (`item_seq`) returned for `@` completion (`V3-15`).
    MentionPinnedMessagesLoaded {
        workspace_id: Option<String>,
        messages: Vec<PinnedMessageCandidate>,
    },
    /// Emitted when an in-flight turn suffers an abnormal disconnect; awaits `thread/read` check (`M1-09`).
    DisconnectCheckPending {
        thread_id: String,
        native_session_id: String,
        prompt_text: String,
        expected_turn_id: Option<String>,
        reason: String,
    },
    /// Emitted after `thread/read` confirms native history does NOT contain the disconnected turn;
    /// UI presents explicit "重试发送 / 放弃" controls (`M1-09`).
    DisconnectRetryPrompt {
        thread_id: String,
        prompt_text: String,
        reason: String,
    },
    /// Emitted when disconnect recovery finishes (either synced from native history, retried, or dismissed).
    DisconnectRecoveryResolved {
        thread_id: String,
        accepted_by_native: bool,
        message: String,
    },
    /// Live run state + turn metrics transition persisted to SQLite.
    ThreadStateUpdated {
        thread_id: String,
        state: ThreadRunState,
        turn_metrics: TurnMetrics,
    },
    /// Authoritative count of active (`Armed` / `PendingDelivery`) watches waiting to notify
    /// `thread_id` (`WO-151`), driving the independent "监听中 (Watching)" parent status.
    ThreadWatchCountUpdated {
        thread_id: String,
        active_watch_count: usize,
    },
    /// Authoritative list of active (`armed` / `pending_delivery`) in-session wake timers for
    /// `thread_id`, sorted by earliest `next_fire_at_ms ASC` (`WO-192`).
    ThreadTimersUpdated {
        thread_id: String,
        timers: Vec<crate::store::ThreadTimerRecord>,
    },
    /// Incremental elapsed-time or token-usage update for the 11 DIP composer status row.
    TurnMetricsUpdated {
        thread_id: String,
        turn_metrics: TurnMetrics,
    },
    /// Per-thread rich usage, performance (TTFT / tok/s / duration), cache, and cost snapshot.
    ThreadUsageUpdated {
        thread_id: String,
        usage: SessionUsageSnapshot,
    },
    /// Cached `agy` account quota snapshot and refresh status.
    AgyQuotaUpdated {
        quota: Option<AgyQuotaSnapshot>,
        refreshing: bool,
        error: Option<String>,
    },
    /// Started or completed transcript item persisted/upserted in SQLite.
    TranscriptItemUpserted {
        thread_id: String,
        item: SequencedTranscriptItem,
    },
    /// Streaming assistant prose delta (`item/agentMessage/delta`).
    StreamTextDelta {
        thread_id: String,
        item_id: String,
        delta: String,
    },
    /// Streaming reasoning summary or raw text delta.
    ReasoningDelta {
        thread_id: String,
        item_id: String,
        delta: String,
        is_summary: bool,
    },
    /// Streaming command or file-change tool output delta.
    ToolOutputDelta {
        thread_id: String,
        item_id: String,
        delta: String,
    },
    /// Bounded excerpt prepared by `CoreWorker` for manual composer draft insertion (`M4-09`).
    ThreadReferenceExcerptReady(ThreadReferenceExcerpt),
    /// Persisted close-to-tray background host mode preference updated (`M5-04`).
    BackgroundHostModeChanged {
        enabled: bool,
    },
    /// Persisted long-session auto-maintenance policy updated (`WO-125`).
    LongSessionPolicyUpdated(LongSessionPolicyConfig),
    /// Per-thread long-session auto-maintenance toggle persisted (`WO-127`).
    ThreadLongSessionEnabledUpdated {
        thread_id: String,
        enabled: bool,
    },
    /// Per-thread long-session safe-point maintenance phase updated (`WO-125`).
    LongSessionPhaseUpdated {
        thread_id: String,
        phase: LongSessionPhase,
        compaction_count: u32,
    },
    /// Atomic cross-engine handoff committed (`WO-154`): swaps active head in-place while
    /// preserving full stitched history across independent physical threads.
    ThreadHandoffCommitted {
        previous_head_thread_id: String,
        chain: HandoffChainSnapshot,
        edge: ThreadHandoffEdge,
        new_head_thread: ThreadSummary,
        user_item: Option<SequencedTranscriptItem>,
        tail_page: TranscriptPage,
        stitched_prefix_episodes: Vec<StitchedEpisodeData>,
        migrated_watch_count: usize,
        worktree: Option<ThreadWorktreeInfo>,
        degraded_to_fresh: bool,
        origin: Option<SubmitOrigin>,
    },
    /// Stitched historical episodes hydrated alongside `ThreadSelected` for a handoff chain head (`WO-154`).
    HandoffChainViewLoaded {
        thread_id: String,
        chain: HandoffChainSnapshot,
        stitched_prefix_episodes: Vec<StitchedEpisodeData>,
    },
    /// Six-gate stream-tail rate-limit notice card state updated or cleared (`WO-154`).
    RateLimitNoticeUpdated {
        thread_id: String,
        notice: Option<RateLimitNoticeState>,
    },
    /// Composer top-cap quota recovery reminder banner updated or cleared (`WO-154`).
    QuotaRecoveredBannerUpdated {
        chain_id: String,
        banner: Option<QuotaRecoveredBannerState>,
    },
    /// Local host Ed25519 cryptographic identity summary (`M6-01`).
    LocalHostIdentityLoaded(HostIdentitySummary),
    /// Newly issued one-time out-of-band pairing code (`M6-01`).
    PairingCodeGenerated(IssuedPairingCode),
    /// Newly issued permissioned one-time `wbpair2:` pairing code (`WO-119A-1`).
    PermissionedPairingCodeGenerated {
        invite_id: String,
        code: String,
        expires_at_ms: i64,
        grant_digest: String,
    },
    /// Result of cancelling a persisted `wbpair2:` invite (`WO-119A-1`).
    PeerInviteCancelled {
        invite_id: String,
        cancelled: bool,
    },
    /// Inbound peer permission grant created or updated (`WO-119A-1`).
    PeerGrantUpdated {
        grant: PeerPermissionGrant,
    },
    /// Inbound peer permission grant revoked (`WO-119A-1`).
    PeerGrantRevoked {
        peer_id: String,
    },
    /// Snapshot of persisted inbound peer permission grants (`WO-119A-1`).
    PeerGrantsLoaded {
        grants: Vec<PeerPermissionGrant>,
    },
    /// Remote peer paired and persisted into SQLite `paired_peers` (`M6-01`).
    PeerPaired {
        peer: PairedPeerRecord,
        peers: Vec<PairedPeerRecord>,
    },
    /// Correlated terminal result for an asynchronous [`UiCommand::ConsumePermissionedPairingCode`]
    /// or [`UiCommand::CancelPairingAttempt`] (`WO-162`).
    PermissionedPairingFinished {
        request_id: String,
        invite_id: Option<String>,
        issuer_host_id: Option<String>,
        outcome: PermissionedPairingOutcome,
    },
    /// Independent live reachability status update for a paired remote host (`WO-162`).
    PeerHostStatusUpdated {
        host_id: String,
        status: PeerConnectionStatus,
        last_error: Option<String>,
    },
    /// Snapshot of persisted paired remote hosts (`M6-01`).
    PairedPeersLoaded(Vec<PairedPeerRecord>),
    /// Paired peer revocation state updated in SQLite and live mTLS trust store (`M6-01`/`M6-02`).
    PairedPeerRevocationUpdated {
        host_id: String,
        revoked: bool,
        peers: Vec<PairedPeerRecord>,
    },
    /// Paired remote host permanently removed from SQLite and live mTLS trust store (`M6-06`).
    PairedPeerRemoved {
        host_id: String,
        peers: Vec<PairedPeerRecord>,
    },
    /// Persisted `worktree_policy` updated for a local workspace project (`V3-07`).
    ProjectWorktreePolicyUpdated {
        project: WorkspaceProject,
        projects: Vec<WorkspaceProject>,
    },
    /// Managed Git worktree bound to a delegated local thread (`V3-07`).
    ThreadWorktreeUpdated {
        thread_id: String,
        worktree: ThreadWorktreeInfo,
    },
    /// Shared workspace whitelist entry created or toggled (`M6-03`).
    SharedWorkspaceUpdated {
        workspace: SharedWorkspaceRecord,
        workspaces: Vec<SharedWorkspaceRecord>,
    },
    /// Snapshot of persisted shared workspace whitelist entries (`M6-03`).
    SharedWorkspacesLoaded(Vec<SharedWorkspaceRecord>),
    /// Local mTLS Peer RPC listener bound and ready (`M6-04`).
    PeerServerStarted {
        host_id: String,
        listen_addr: String,
    },
    /// Persisted local cloud Relay WSS URL updated (`M7-03`).
    PeerRelayConfigUpdated {
        relay_url: Option<String>,
    },
    /// Persisted local self-hosted Relay URL and optional access token updated (`WO-156`).
    PeerRelayAuthUpdated {
        relay_url: Option<String>,
        relay_token: Option<String>,
    },
    /// Live local host Relay `/register` daemon status update (`M7-03`).
    PeerRelayStatusUpdated {
        relay_url: Option<String>,
        connected: bool,
        message: String,
    },
    /// Observed active transport path for a paired remote host (`TailscaleDirect`/`Direct`/`Relay`, `M7-03`).
    PeerTransportUpdated {
        host_id: String,
        transport: PeerTransportKind,
    },
    /// On-demand single page of remote host threads loaded (`M6-05`).
    RemoteHostThreadsLoaded(RemoteHostThreadsPage),
    /// Active remote thread view opened with initial transcript snapshot and live stream (`M6-05`).
    RemoteThreadOpened {
        host_id: String,
        thread: RemoteThreadSummary,
        snapshot: TranscriptPage,
        pending_interactions: Vec<PendingInteractionRef>,
        subscription_id: u64,
        view_generation: u64,
    },
    /// Live incremental update applied to the currently open remote thread view (`M6-05`).
    RemoteThreadUpdated {
        host_id: String,
        thread_id: String,
        update: RemoteThreadViewUpdate,
        latest_seq: Option<i64>,
    },
    /// Active remote thread view resynchronized via `item_seq` snapshot after `Lagged` or reconnect (`M6-05`).
    RemoteThreadResynced {
        host_id: String,
        thread_id: String,
        items: Vec<SequencedTranscriptItem>,
        latest_seq: Option<i64>,
        thread: Option<RemoteThreadSummary>,
        pending_interactions: Vec<PendingInteractionRef>,
        reason: RemoteResyncReason,
    },
    /// Active remote thread view closed, unsubscribed on peer, and local cache evicted (`M6-05`).
    RemoteThreadClosed {
        host_id: String,
        thread_id: String,
    },
    /// Prompt accepted by remote peer over mTLS `thread_send` (`M6-06`, `WO-211A`).
    RemotePromptSubmitted {
        host_id: String,
        thread_id: String,
        draft_key: String,
        draft_version: u64,
        submission_id: String,
    },
    /// Prompt rejected or failed over mTLS `thread_send`, tagged with exact `submission_id` so UI
    /// correlates direct vs queued submissions without FIFO guessing (`WO-211A`, `WO-211B` R5-P1-03).
    /// `is_unconfirmed_timeout` is `true` only when the prompt/steer was already dispatched and
    /// confirmation timed out (`504` / `steer_timeout_unconfirmed` / post-dispatch `rpc_timeout`),
    /// so UI routes it to manual-only `UnconfirmedTimeout` recovery instead of confirmed rollback.
    RemotePromptFailed {
        host_id: String,
        thread_id: String,
        draft_key: String,
        submission_id: String,
        message: String,
        is_transport_error: bool,
        is_unconfirmed_timeout: bool,
    },
    /// New remote thread created authoritatively on the peer host, decoupled from subsequent live
    /// view subscription (`WO-211A`).
    RemoteThreadCreated {
        host_id: String,
        shared_workspace_id: String,
        thread_id: String,
        submission_id: String,
    },
    /// Remote `create_thread` RPC failed before Turn 1 execution, tagged with exact `submission_id`
    /// so UI rolls back or preserves only the originating draft (`WO-211A`).
    RemoteThreadCreateFailed {
        host_id: String,
        shared_workspace_id: String,
        submission_id: String,
        message: String,
        is_transport_error: bool,
    },
    /// Remote `thread_cancel` accepted for `(host_id, thread_id)` (`WO-119C-1`).
    RemoteThreadStopped {
        host_id: String,
        thread_id: String,
    },
    /// Caller-scoped effective capabilities loaded from a remote paired host (`WO-119C-1`, `WO-211B` R2-P2-04).
    RemoteCapabilitiesLoaded {
        capabilities: RemoteCapabilitiesResponse,
        refresh_epoch: u64,
    },
    /// Remote thread model/thinking/permission configuration updated authoritatively on the callee (`WO-119C-1`, `WO-211A`).
    RemoteThreadConfigUpdated {
        host_id: String,
        thread_id: String,
        model_id: Option<String>,
        thinking_level: Option<ThinkingLevel>,
        permission_mode: Option<String>,
    },
    /// Remote thread image attachment thumbnail or full-res original bytes fetched & verified (`WO-211A`).
    RemoteThreadAttachmentBytesLoaded {
        host_id: String,
        thread_id: String,
        attachment_rel_path: String,
        thumbnail: bool,
        mime_type: String,
        bytes: Option<Vec<u8>>,
        error: Option<String>,
    },
    /// Scoped directory listing loaded from an authorized remote shared workspace (`WO-119C-2`, `WO-211B` P1-05).
    RemoteWorkspaceDirLoaded {
        host_id: String,
        shared_workspace_id: String,
        relative_path: String,
        entries: Vec<RemoteDirEntry>,
        source: RemoteWorkspaceDirSource,
    },
    /// Scoped directory listing failed for an authorized remote shared workspace (`WO-211B` P1-05).
    RemoteWorkspaceDirFailed {
        host_id: String,
        shared_workspace_id: String,
        relative_path: String,
        source: RemoteWorkspaceDirSource,
        message: String,
    },
    /// Bounded read-only file preview loaded from an authorized remote shared workspace (`WO-119C-2`).
    RemoteWorkspaceFileLoaded {
        host_id: String,
        shared_workspace_id: String,
        relative_path: String,
        content: String,
        total_bytes: u64,
        truncated: bool,
        is_binary: bool,
    },
    /// Confirmed file change summaries loaded for a remote thread (`WO-119C-2`).
    RemoteThreadChangesLoaded {
        host_id: String,
        thread_id: String,
        changes: Vec<RemoteChangeSummary>,
    },
    /// Pending approvals/questions synced from a paired remote host for local sidebar inbox (`V3-06`).
    RemoteHostPendingInteractionsSynced {
        host_id: String,
        is_append: bool,
        pending_interactions: Vec<RemotePendingInteraction>,
    },
    /// Confirmed result of a manual desktop UI `ResolveRemoteInteraction` RPC (`V3-06`).
    RemoteInteractionResolved {
        host_id: String,
        thread_id: String,
        interaction_id: String,
        resolved: bool,
        already_resolved: bool,
        resolution: Option<InteractionResolution>,
        state: ThreadRunState,
        pending_interactions: Vec<PendingInteractionRef>,
    },
    /// Remote delegations reconciled after disconnect via `(caller_id, request_id)` + `payload_hash` (`M6-04`).
    RemoteDelegationsReconciled {
        host_id: String,
        updated: Vec<DelegationRecord>,
    },
    /// Remote thread renamed on paired host (`WO-181`).
    RemoteThreadRenamed {
        host_id: String,
        shared_workspace_id: String,
        thread_id: String,
        title: String,
    },
    /// Remote thread and descendants cascade-archived on paired host (`WO-181`).
    RemoteThreadArchived {
        host_id: String,
        shared_workspace_id: String,
        root_thread_id: String,
        archived_thread_ids: Vec<String>,
        archived_at_ms: i64,
    },
    /// Archived remote thread(s) restored on paired host (`WO-181`).
    RemoteThreadUnarchived {
        host_id: String,
        shared_workspace_id: String,
        root_thread_id: String,
        restored_threads: Vec<RemoteThreadSummary>,
    },
    /// Remote thread pinned state synced with host `app_preferences["pinned_threads"]` (`WO-181`).
    RemoteThreadPinnedUpdated {
        host_id: String,
        shared_workspace_id: String,
        thread_id: String,
        is_pinned: bool,
    },
    /// Remote thread forked on paired host (`WO-181`).
    RemoteThreadForked {
        host_id: String,
        shared_workspace_id: String,
        thread: RemoteThreadSummary,
        fork_info: ThreadForkInfo,
        excerpt_draft_text: Option<String>,
    },
    /// Authorized scheduled tasks loaded from a paired remote host (`WO-181`).
    /// When talking to a legacy host that lacks `list_scheduled_tasks`, `supported == false`
    /// with an empty `tasks` vector (graceful degradation without error/crash).
    RemoteScheduledTasksLoaded {
        host_id: String,
        tasks: Vec<RemoteScheduledTaskSummary>,
        supported: bool,
    },
    /// Remote scheduled task triggered on paired host (`WO-181`).
    RemoteScheduledTaskTriggered {
        host_id: String,
        task: RemoteScheduledTaskSummary,
        run_id: String,
        thread_id: Option<String>,
        status: crate::schedule::ScheduledRunStatus,
    },
    /// Remote scheduled task enabled/disabled on paired host (`WO-181`).
    RemoteScheduledTaskToggled {
        host_id: String,
        task: RemoteScheduledTaskSummary,
    },
    /// Graceful degradation notice emitted when an older remote host does not support a newer
    /// Peer RPC method (`404 unknown_method` / `method_not_found`, `WO-181`).
    RemoteRpcUnsupported {
        host_id: String,
        method: String,
        message: String,
    },
    /// Pending context retention proposals loaded for a remote thread (`WO-207`, `WO-211B`).
    /// When talking to a legacy host lacking `context_proposals_v1`, `supported == false` with empty list.
    RemoteContextProposalsLoaded {
        host_id: String,
        thread_id: String,
        pending_proposals: Vec<crate::context::ContextProposal>,
        supported: bool,
        view_generation: Option<u64>,
        request_seq: u64,
    },
    /// Correlated outcome of resolving a pending context retention proposal on a remote host (`WO-207`, `WO-211B`).
    RemoteContextProposalResolved {
        operation_id: String,
        host_id: String,
        thread_id: String,
        proposal_id: String,
        ok: bool,
        already_resolved: bool,
        pending_proposals: Vec<crate::context::ContextProposal>,
        error_message: Option<String>,
        view_generation: Option<u64>,
        request_seq: u64,
    },
    /// Pinned reading-bookmark outputs loaded for a remote thread (`WO-209`, `WO-211B`).
    /// When talking to a legacy host lacking `pinned_outputs_v1`, `supported == false` with empty list.
    RemotePinnedOutputsLoaded {
        host_id: String,
        thread_id: String,
        pinned_outputs: Vec<ThreadPinnedOutput>,
        supported: bool,
        view_generation: Option<u64>,
        request_seq: u64,
    },
    /// Authoritative remote pinned outputs updated after a `set_pinned_output` RPC (`WO-209`, `WO-211B`).
    RemotePinnedOutputsUpdated {
        operation_id: Option<String>,
        host_id: String,
        thread_id: String,
        pinned_outputs: Vec<ThreadPinnedOutput>,
        view_generation: Option<u64>,
        request_seq: u64,
    },
    /// Correlated failure of a `set_pinned_output` RPC so the UI rolls back optimistic pin/unpin/clear state (`WO-211B` P1-04).
    RemotePinnedOutputFailed {
        operation_id: String,
        host_id: String,
        thread_id: String,
        message: String,
        unsupported: bool,
        view_generation: Option<u64>,
        request_seq: u64,
    },
    /// A local thread was branched via native harness fork or explicit excerpt fallback (`V3-19`).
    ThreadForked {
        thread: ThreadSummary,
        fork_info: ThreadForkInfo,
        excerpt_draft_text: Option<String>,
        worktree: Option<ThreadWorktreeInfo>,
    },
    /// Authoritative SQLite count of active (`archived_at_ms IS NULL`) recursive descendant
    /// sub-threads beneath `thread_id` (`WO-007`, B-1).
    ThreadDescendantCount {
        thread_id: String,
        active_descendant_count: usize,
    },
    /// A local thread and all of its recursive descendant sub-threads were archived (`WO-007`).
    ThreadArchived {
        root_thread_id: String,
        archived_thread_ids: Vec<String>,
        archived_threads: Vec<ArchivedThreadRecord>,
        native_archive_synced_count: usize,
    },
    /// One or more archived local threads were restored back to the active sidebar (`WO-007`).
    ThreadUnarchived {
        root_thread_id: String,
        restored_threads: Vec<ThreadSummary>,
        archived_threads: Vec<ArchivedThreadRecord>,
    },
    /// Snapshot of all archived local threads for the Settings "已归档" page (`WO-007`).
    ArchivedThreadsLoaded(Vec<ArchivedThreadRecord>),
    /// All archived local threads were permanently deleted (`WO-118`).
    ArchivedThreadsPurged {
        deleted_count: usize,
        deleted_thread_ids: Vec<String>,
        archived_threads: Vec<ArchivedThreadRecord>,
    },
    /// Result of a read-only local external session scan (`WO-006`).
    LocalSessionsScanned(LocalSessionScanSummary),
    /// Result of a batch idempotent local external session import (`WO-006`).
    LocalSessionsImported(LocalSessionImportOutcome),
    /// Non-persisted static Codex configuration warning downgraded from transcript notice (`WO-057`).
    CodexConfigWarning {
        message: String,
    },
    /// Live Codex account rate-limit snapshot updated (`account/rateLimits/updated`) or cleared
    /// (`account/updated`) (`WO-088`, `C-05`).
    CodexRateLimitsUpdated(Option<CodexRateLimitsSnapshot>),
    /// Persisted quota window back-calculation samples updated on quota refresh or turn settlement (`WO-152`).
    QuotaBackcalcUpdated(BTreeMap<String, QuotaWindowUsageSample>),
    /// Streaming text chunk for an isolated `/btw` sidebar explanation request (`WO-120B`).
    BtwExplainDelta {
        request_id: String,
        thread_id: String,
        delta: String,
    },
    /// Terminal completion signal for an isolated `/btw` sidebar explanation request (`WO-120B`).
    BtwExplainFinished {
        request_id: String,
        thread_id: String,
        ok: bool,
        error: Option<String>,
    },
    /// Live status snapshot of the external MCP gateway after startup or control-plane updates (`WO-137A`).
    McpBridgeStatusUpdated(crate::mcp_bridge::McpBridgeStatusSnapshot),
    /// Full authoritative list of persisted system-level scheduled tasks (`WO-159`).
    ScheduledTasksUpdated {
        tasks: Vec<crate::schedule::ScheduledTaskRecord>,
    },
    /// Authoritative confirmation emitted after saving a scheduled task and running single-task
    /// OS scheduler sync, carrying the freshly read `ScheduledTaskRecord` (`WO-223`).
    ScheduledTaskUpserted {
        task: crate::schedule::ScheduledTaskRecord,
        triggered_run: Option<crate::schedule::ScheduledTaskRunRecord>,
        trigger_error: Option<String>,
    },
    /// Recent execution history for one scheduled task (`WO-159`).
    ScheduledTaskRunsUpdated {
        task_id: String,
        runs: Vec<crate::schedule::ScheduledTaskRunRecord>,
    },
    /// Result of bidirectional SQLite <-> OS native task scheduler reconciliation (`WO-159`).
    ScheduledTaskSyncCompleted {
        report: crate::schedule::ScheduledTaskSyncReport,
    },
    /// Updated global host delegation execution/review routing defaults (`WO-160`).
    GlobalDelegationRoutesUpdated(crate::context::GlobalDelegationRoutes),
    /// Authoritative project context profile, metadata-only credential usage guides, and project facts (`WO-160`).
    ProjectContextLoaded {
        project_id: String,
        profile: crate::store::ProjectContextProfileRecord,
        credential_guides: Vec<crate::context::CredentialGuideSummary>,
        project_facts: Vec<crate::context::PinnedFact>,
    },
    /// Read-only per-thread context & pinned-facts inspector snapshot (`WO-160`, `WO-164`).
    ThreadContextInspectorLoaded(ThreadContextInspectorSnapshot),
    /// Correlated result for a human context proposal / fact / credential edit command (`WO-164`).
    ContextMutationResult {
        operation_id: String,
        thread_id: Option<String>,
        project_id: Option<String>,
        ok: bool,
        error_code: Option<String>,
        message: Option<String>,
    },
    Error {
        operation: String,
        message: String,
    },
    ShutdownComplete,
}

/// Core event stamped with a strictly monotonically increasing sequence number (`>= 1`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SequencedEvent {
    pub seq: u64,
    pub event: CoreEvent,
}

/// Thread-safe strictly monotonic sequence number generator (`1, 2, 3, ...`).
#[derive(Debug, Default)]
pub struct SeqGenerator {
    next: AtomicU64,
}

impl SeqGenerator {
    pub const fn new() -> Self {
        Self {
            next: AtomicU64::new(1),
        }
    }

    pub fn next_seq(&self) -> u64 {
        self.next.fetch_add(1, Ordering::Relaxed)
    }

    pub fn current(&self) -> u64 {
        self.next.load(Ordering::Relaxed).saturating_sub(1)
    }
}

/// View-side state synchronization guard rejecting duplicate or out-of-order events (`seq <= last_applied_seq`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct EventSeqGuard {
    last_applied_seq: u64,
    dropped_out_of_order: u64,
}

impl EventSeqGuard {
    pub const fn new() -> Self {
        Self {
            last_applied_seq: 0,
            dropped_out_of_order: 0,
        }
    }

    /// Accepts `event` iff `event.seq > self.last_applied_seq`; otherwise increments
    /// `dropped_out_of_order` and returns `None`.
    pub fn accept(&mut self, event: SequencedEvent) -> Option<SequencedEvent> {
        if self.accept_seq(event.seq) {
            Some(event)
        } else {
            None
        }
    }

    /// Low-level check accepting strictly increasing non-zero `seq` numbers.
    pub fn accept_seq(&mut self, seq: u64) -> bool {
        if seq == 0 || seq <= self.last_applied_seq {
            self.dropped_out_of_order = self.dropped_out_of_order.saturating_add(1);
            false
        } else {
            self.last_applied_seq = seq;
            true
        }
    }

    pub const fn last_applied_seq(&self) -> u64 {
        self.last_applied_seq
    }

    pub const fn dropped_out_of_order(&self) -> u64 {
        self.dropped_out_of_order
    }
}
