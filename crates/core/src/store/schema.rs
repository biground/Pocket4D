//! SQLite schema definition, WAL/foreign-key PRAGMA configuration, and versioned migrations
//! for M1-02 local persistence.

use rusqlite::{Connection, Transaction};

/// Current SQLite schema migration version.
pub const CURRENT_SCHEMA_VERSION: i64 = 29;

const MIGRATION_001_SQL: &str = r#"
CREATE TABLE IF NOT EXISTS projects (
    id TEXT PRIMARY KEY,
    name TEXT NOT NULL,
    path TEXT NOT NULL UNIQUE COLLATE NOCASE,
    short_badge TEXT NOT NULL,
    last_active_at_ms INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_projects_last_active
    ON projects (last_active_at_ms DESC);

CREATE TABLE IF NOT EXISTS threads (
    id TEXT PRIMARY KEY,
    project_id TEXT NOT NULL REFERENCES projects(id) ON DELETE CASCADE,
    title TEXT NOT NULL,
    harness TEXT NOT NULL,
    native_session_id TEXT,
    model_id TEXT,
    thinking_level TEXT,
    status_kind TEXT NOT NULL,
    status_summary TEXT,
    pending_interactions_json TEXT NOT NULL DEFAULT '[]',
    pending_count INTEGER NOT NULL DEFAULT 0,
    elapsed_secs INTEGER,
    context_used_tokens INTEGER,
    context_window_tokens INTEGER,
    created_at_ms INTEGER NOT NULL,
    updated_at_ms INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_threads_project_updated
    ON threads (project_id, updated_at_ms DESC);
CREATE INDEX IF NOT EXISTS idx_threads_updated
    ON threads (updated_at_ms DESC);
CREATE INDEX IF NOT EXISTS idx_threads_pending_updated
    ON threads (pending_count, updated_at_ms DESC);
CREATE INDEX IF NOT EXISTS idx_threads_title
    ON threads (title COLLATE NOCASE);

CREATE TABLE IF NOT EXISTS transcript_items (
    thread_id TEXT NOT NULL REFERENCES threads(id) ON DELETE CASCADE,
    item_seq INTEGER NOT NULL,
    item_id TEXT NOT NULL,
    item_kind TEXT NOT NULL,
    payload_json TEXT NOT NULL,
    created_at_ms INTEGER NOT NULL,
    PRIMARY KEY (thread_id, item_seq),
    UNIQUE (thread_id, item_id)
);
CREATE INDEX IF NOT EXISTS idx_transcript_items_thread_item_id
    ON transcript_items (thread_id, item_id);

CREATE TABLE IF NOT EXISTS payload_blobs (
    thread_id TEXT NOT NULL REFERENCES threads(id) ON DELETE CASCADE,
    item_id TEXT NOT NULL,
    kind TEXT NOT NULL,
    content TEXT NOT NULL,
    byte_len INTEGER NOT NULL,
    line_count INTEGER NOT NULL,
    updated_at_ms INTEGER NOT NULL,
    PRIMARY KEY (thread_id, item_id)
);
CREATE INDEX IF NOT EXISTS idx_payload_blobs_thread
    ON payload_blobs (thread_id);

CREATE TABLE IF NOT EXISTS event_journal (
    seq INTEGER PRIMARY KEY AUTOINCREMENT,
    thread_id TEXT REFERENCES threads(id) ON DELETE CASCADE,
    event_type TEXT NOT NULL,
    payload_json TEXT NOT NULL,
    created_at_ms INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_event_journal_thread_seq
    ON event_journal (thread_id, seq);

CREATE TABLE IF NOT EXISTS drafts (
    draft_key TEXT PRIMARY KEY,
    text TEXT NOT NULL,
    updated_at_ms INTEGER NOT NULL
);
"#;

const MIGRATION_002_SQL: &str = r#"
ALTER TABLE threads ADD COLUMN turn_changes_json TEXT NOT NULL DEFAULT '[]';
ALTER TABLE threads ADD COLUMN has_unread_changes INTEGER NOT NULL DEFAULT 0;
"#;

const MIGRATION_003_SQL: &str = r#"
ALTER TABLE threads ADD COLUMN native_session_file TEXT;
"#;

const MIGRATION_004_SQL: &str = r#"
ALTER TABLE threads ADD COLUMN parent_thread_id TEXT REFERENCES threads(id) ON DELETE SET NULL;
ALTER TABLE threads ADD COLUMN delegation_request_id TEXT;
CREATE INDEX IF NOT EXISTS idx_threads_parent
    ON threads (parent_thread_id, updated_at_ms DESC);

ALTER TABLE drafts ADD COLUMN version INTEGER NOT NULL DEFAULT 0;
ALTER TABLE drafts ADD COLUMN references_json TEXT NOT NULL DEFAULT '[]';

CREATE TABLE IF NOT EXISTS delegation_requests (
    id TEXT PRIMARY KEY,
    caller_principal TEXT NOT NULL,
    request_id TEXT NOT NULL,
    payload_hash TEXT NOT NULL,
    parent_thread_id TEXT,
    child_thread_id TEXT,
    target_host_id TEXT,
    workspace_id TEXT NOT NULL,
    harness TEXT NOT NULL,
    phase TEXT NOT NULL,
    native_acceptance_json TEXT,
    result_cursor_seq INTEGER,
    error_message TEXT,
    created_at_ms INTEGER NOT NULL,
    updated_at_ms INTEGER NOT NULL,
    UNIQUE (caller_principal, request_id)
);
CREATE INDEX IF NOT EXISTS idx_delegation_requests_phase_updated
    ON delegation_requests (phase, updated_at_ms DESC);
CREATE INDEX IF NOT EXISTS idx_delegation_requests_parent
    ON delegation_requests (parent_thread_id, updated_at_ms DESC);
CREATE INDEX IF NOT EXISTS idx_delegation_requests_child
    ON delegation_requests (child_thread_id);
"#;

const MIGRATION_005_SQL: &str = r#"
CREATE TABLE IF NOT EXISTS delegation_watches (
    id TEXT PRIMARY KEY,
    delegation_request_id TEXT,
    target_thread_id TEXT NOT NULL,
    target_host_id TEXT,
    notify_thread_id TEXT NOT NULL,
    state TEXT NOT NULL,
    terminal_outcome TEXT,
    result_cursor_seq INTEGER,
    failure_reason TEXT,
    delivery_acceptance_json TEXT,
    created_at_ms INTEGER NOT NULL,
    expires_at_ms INTEGER NOT NULL,
    updated_at_ms INTEGER NOT NULL,
    delivered_at_ms INTEGER
);
CREATE INDEX IF NOT EXISTS idx_delegation_watches_target_state
    ON delegation_watches (target_thread_id, state);
CREATE INDEX IF NOT EXISTS idx_delegation_watches_notify_state
    ON delegation_watches (notify_thread_id, state, created_at_ms ASC);
CREATE INDEX IF NOT EXISTS idx_delegation_watches_state_expires
    ON delegation_watches (state, expires_at_ms ASC);
CREATE INDEX IF NOT EXISTS idx_delegation_watches_delegation
    ON delegation_watches (delegation_request_id);
"#;

const MIGRATION_006_SQL: &str = r#"
CREATE TABLE IF NOT EXISTS app_preferences (
    key TEXT PRIMARY KEY,
    value TEXT NOT NULL,
    updated_at_ms INTEGER NOT NULL
);
"#;

const MIGRATION_007_SQL: &str = r#"
CREATE TABLE IF NOT EXISTS paired_peers (
    host_id TEXT PRIMARY KEY,
    display_name TEXT NOT NULL,
    cert_sha256 TEXT NOT NULL UNIQUE,
    endpoints_json TEXT NOT NULL,
    relay_url TEXT,
    paired_at_ms INTEGER NOT NULL,
    revoked INTEGER NOT NULL DEFAULT 0,
    updated_at_ms INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_paired_peers_revoked_updated
    ON paired_peers (revoked, updated_at_ms DESC);

CREATE TABLE IF NOT EXISTS shared_workspaces (
    shared_workspace_id TEXT PRIMARY KEY,
    project_id TEXT NOT NULL UNIQUE REFERENCES projects(id) ON DELETE CASCADE,
    enabled INTEGER NOT NULL DEFAULT 1,
    updated_at_ms INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_shared_workspaces_enabled
    ON shared_workspaces (enabled, updated_at_ms DESC);
"#;

const MIGRATION_008_SQL: &str = r#"
DROP TABLE IF EXISTS payload_blobs_v8;
CREATE TABLE payload_blobs_v8 (
    thread_id TEXT NOT NULL REFERENCES threads(id) ON DELETE CASCADE,
    item_id TEXT NOT NULL,
    kind TEXT NOT NULL,
    content TEXT NOT NULL,
    byte_len INTEGER NOT NULL,
    line_count INTEGER NOT NULL,
    updated_at_ms INTEGER NOT NULL,
    PRIMARY KEY (thread_id, item_id)
);
INSERT INTO payload_blobs_v8 (
    thread_id, item_id, kind, content, byte_len, line_count, updated_at_ms
)
SELECT
    thread_id, item_id, kind, content, byte_len, line_count, updated_at_ms
FROM payload_blobs;
DROP TABLE payload_blobs;
ALTER TABLE payload_blobs_v8 RENAME TO payload_blobs;
CREATE INDEX IF NOT EXISTS idx_payload_blobs_thread
    ON payload_blobs (thread_id);
"#;

const MIGRATION_009_SQL: &str = r#"
ALTER TABLE projects ADD COLUMN worktree_policy TEXT NOT NULL DEFAULT 'allow';
ALTER TABLE threads ADD COLUMN worktree_path TEXT;
ALTER TABLE threads ADD COLUMN worktree_branch TEXT;
ALTER TABLE threads ADD COLUMN worktree_base_ref TEXT;
ALTER TABLE delegation_requests ADD COLUMN worktree_branch TEXT;
ALTER TABLE delegation_requests ADD COLUMN worktree_base_ref TEXT;
ALTER TABLE delegation_requests ADD COLUMN worktree_path TEXT;
"#;

const MIGRATION_010_SQL: &str = r#"
CREATE TABLE IF NOT EXISTS draft_attachments (
    draft_key TEXT NOT NULL REFERENCES drafts(draft_key) ON DELETE CASCADE,
    ordinal INTEGER NOT NULL,
    attachment_id TEXT NOT NULL,
    rel_path TEXT NOT NULL,
    mime_type TEXT NOT NULL,
    byte_len INTEGER NOT NULL,
    width INTEGER NOT NULL,
    height INTEGER NOT NULL,
    sha256 TEXT NOT NULL,
    file_name TEXT,
    created_at_ms INTEGER NOT NULL,
    PRIMARY KEY (draft_key, ordinal),
    UNIQUE (draft_key, attachment_id)
);
CREATE INDEX IF NOT EXISTS idx_draft_attachments_key
    ON draft_attachments (draft_key, ordinal);

CREATE TABLE IF NOT EXISTS message_attachments (
    thread_id TEXT NOT NULL REFERENCES threads(id) ON DELETE CASCADE,
    item_id TEXT NOT NULL,
    ordinal INTEGER NOT NULL,
    attachment_id TEXT NOT NULL,
    rel_path TEXT NOT NULL,
    mime_type TEXT NOT NULL,
    byte_len INTEGER NOT NULL,
    width INTEGER NOT NULL,
    height INTEGER NOT NULL,
    sha256 TEXT NOT NULL,
    file_name TEXT,
    created_at_ms INTEGER NOT NULL,
    PRIMARY KEY (thread_id, item_id, ordinal),
    UNIQUE (thread_id, item_id, attachment_id),
    FOREIGN KEY (thread_id, item_id) REFERENCES transcript_items(thread_id, item_id) ON DELETE CASCADE
);
CREATE INDEX IF NOT EXISTS idx_message_attachments_thread_item
    ON message_attachments (thread_id, item_id, ordinal);
"#;

const MIGRATION_011_SQL: &str = r#"
CREATE VIRTUAL TABLE IF NOT EXISTS transcript_fts USING fts5(
    thread_id UNINDEXED,
    item_seq UNINDEXED,
    item_id UNINDEXED,
    role UNINDEXED,
    content,
    tokenize = 'trigram'
);

CREATE TRIGGER IF NOT EXISTS trg_transcript_items_after_delete
AFTER DELETE ON transcript_items
BEGIN
    DELETE FROM transcript_fts WHERE rowid = OLD.rowid;
END;
"#;

const MIGRATION_012_SQL: &str = r#"
ALTER TABLE threads ADD COLUMN forked_from_thread_id TEXT REFERENCES threads(id) ON DELETE SET NULL;
ALTER TABLE threads ADD COLUMN forked_from_item_seq INTEGER;
ALTER TABLE threads ADD COLUMN forked_from_title TEXT;
ALTER TABLE threads ADD COLUMN fork_mode TEXT;
CREATE INDEX IF NOT EXISTS idx_threads_forked_from
    ON threads (forked_from_thread_id, updated_at_ms DESC);

ALTER TABLE transcript_items ADD COLUMN native_message_id TEXT;
CREATE INDEX IF NOT EXISTS idx_transcript_items_native_msg
    ON transcript_items (thread_id, native_message_id);
"#;

const MIGRATION_013_SQL: &str = r#"
ALTER TABLE threads ADD COLUMN title_locked INTEGER NOT NULL DEFAULT 0;
ALTER TABLE threads ADD COLUMN archived_at_ms INTEGER;
CREATE INDEX IF NOT EXISTS idx_threads_archived_updated
    ON threads (archived_at_ms, updated_at_ms DESC);
"#;

const MIGRATION_016_SQL: &str = r#"
CREATE TABLE IF NOT EXISTS peer_invites (
    invite_id TEXT PRIMARY KEY,
    secret_hash TEXT NOT NULL,
    issuer_host_id TEXT NOT NULL,
    issuer_fp TEXT NOT NULL,
    grant_snapshot_json TEXT NOT NULL,
    grant_digest TEXT NOT NULL,
    expires_at_ms INTEGER NOT NULL,
    status TEXT NOT NULL,
    redeemed_peer_id TEXT,
    redeemed_fp TEXT,
    redeemed_at_ms INTEGER,
    created_at_ms INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_peer_invites_status_expires
    ON peer_invites (status, expires_at_ms DESC);

CREATE TABLE IF NOT EXISTS peer_grants (
    peer_id TEXT PRIMARY KEY REFERENCES paired_peers(host_id) ON DELETE CASCADE,
    grant_id TEXT NOT NULL UNIQUE,
    bound_fp TEXT NOT NULL,
    version INTEGER NOT NULL DEFAULT 1,
    source_invite_id TEXT,
    capabilities_json TEXT NOT NULL,
    allowed_harnesses_json TEXT NOT NULL,
    allowed_models_json TEXT NOT NULL,
    expires_at_ms INTEGER,
    revoked_at_ms INTEGER,
    updated_at_ms INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_peer_grants_updated
    ON peer_grants (updated_at_ms DESC);

CREATE TABLE IF NOT EXISTS peer_grant_workspaces (
    grant_id TEXT NOT NULL REFERENCES peer_grants(grant_id) ON DELETE CASCADE,
    shared_workspace_id TEXT NOT NULL,
    project_id TEXT NOT NULL,
    root_identity TEXT NOT NULL,
    root_version INTEGER NOT NULL DEFAULT 1,
    PRIMARY KEY (grant_id, shared_workspace_id)
);
CREATE INDEX IF NOT EXISTS idx_peer_grant_workspaces_sw
    ON peer_grant_workspaces (shared_workspace_id);
CREATE INDEX IF NOT EXISTS idx_peer_grant_workspaces_project
    ON peer_grant_workspaces (project_id);
"#;

const MIGRATION_017_SQL: &str = r#"
CREATE TABLE IF NOT EXISTS mcp_event_subscriptions (
    subscription_id TEXT PRIMARY KEY,
    event_name TEXT NOT NULL,
    filter_json TEXT NOT NULL,
    callback_url TEXT NOT NULL,
    secret TEXT NOT NULL,
    created_at_ms INTEGER NOT NULL,
    expires_at_ms INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_mcp_event_subscriptions_event_expires
    ON mcp_event_subscriptions (event_name, expires_at_ms DESC);
CREATE INDEX IF NOT EXISTS idx_mcp_event_subscriptions_expires
    ON mcp_event_subscriptions (expires_at_ms ASC);
"#;

const MIGRATION_018_SQL: &str = r#"
CREATE TABLE IF NOT EXISTS global_scratchpad_drafts (
    id TEXT PRIMARY KEY,
    content TEXT NOT NULL DEFAULT '',
    images_json TEXT NOT NULL DEFAULT '[]',
    files_json TEXT NOT NULL DEFAULT '[]',
    source_thread_title TEXT,
    created_at_ms INTEGER NOT NULL,
    updated_at_ms INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_global_scratchpad_drafts_updated
    ON global_scratchpad_drafts (updated_at_ms DESC, created_at_ms DESC);
"#;

/// Applies WAL journal mode, foreign-key enforcement, and safe durability pragmas.
///
/// Returns the active SQLite journal mode reported by the engine (`"wal"` for file-backed DBs,
/// `"memory"` for in-memory DBs).
pub fn apply_pragmas(conn: &Connection) -> rusqlite::Result<String> {
    conn.pragma_update(None, "foreign_keys", "ON")?;
    let journal_mode: String =
        conn.query_row("PRAGMA journal_mode = WAL", [], |row| row.get(0))?;
    conn.pragma_update(None, "synchronous", "NORMAL")?;
    conn.pragma_update(None, "busy_timeout", 5000_i64)?;
    conn.pragma_update(None, "temp_store", "MEMORY")?;
    Ok(journal_mode.to_ascii_lowercase())
}

/// Ensures `schema_migrations` exists and applies all pending schema versions transactionally.
pub fn migrate(conn: &mut Connection, now_ms: i64) -> rusqlite::Result<i64> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS schema_migrations (
            version INTEGER PRIMARY KEY,
            name TEXT NOT NULL,
            applied_at_ms INTEGER NOT NULL
        );",
    )?;

    let mut current: i64 = conn.query_row(
        "SELECT COALESCE(MAX(version), 0) FROM schema_migrations",
        [],
        |row| row.get(0),
    )?;

    if current > CURRENT_SCHEMA_VERSION {
        return Err(rusqlite::Error::SqliteFailure(
            rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_MISMATCH),
            Some(format!(
                "database schema version v{current} is newer than this Pocket4D binary (supports up to v{CURRENT_SCHEMA_VERSION}); please upgrade both Desktop and p4d-cli"
            )),
        ));
    }

    if current < 1 {
        let tx = conn.transaction()?;
        tx.execute_batch(MIGRATION_001_SQL)?;
        tx.execute(
            "INSERT INTO schema_migrations (version, name, applied_at_ms) VALUES (?1, ?2, ?3)",
            rusqlite::params![1_i64, "001_initial_m1_schema", now_ms],
        )?;
        tx.commit()?;
        current = 1;
    }

    if current < 2 {
        let tx = conn.transaction()?;
        tx.execute_batch(MIGRATION_002_SQL)?;
        tx.execute(
            "INSERT INTO schema_migrations (version, name, applied_at_ms) VALUES (?1, ?2, ?3)",
            rusqlite::params![2_i64, "002_turn_changes_and_unread_flag", now_ms],
        )?;
        tx.commit()?;
        current = 2;
    }

    if current < 3 {
        let tx = conn.transaction()?;
        tx.execute_batch(MIGRATION_003_SQL)?;
        tx.execute(
            "INSERT INTO schema_migrations (version, name, applied_at_ms) VALUES (?1, ?2, ?3)",
            rusqlite::params![3_i64, "003_native_session_file", now_ms],
        )?;
        tx.commit()?;
        current = 3;
    }

    if current < 4 {
        let tx = conn.transaction()?;
        tx.execute_batch(MIGRATION_004_SQL)?;
        tx.execute(
            "INSERT INTO schema_migrations (version, name, applied_at_ms) VALUES (?1, ?2, ?3)",
            rusqlite::params![4_i64, "004_delegation_state_machine_and_lineage", now_ms],
        )?;
        tx.commit()?;
        current = 4;
    }

    if current < 5 {
        let tx = conn.transaction()?;
        tx.execute_batch(MIGRATION_005_SQL)?;
        tx.execute(
            "INSERT INTO schema_migrations (version, name, applied_at_ms) VALUES (?1, ?2, ?3)",
            rusqlite::params![5_i64, "005_delegation_watches", now_ms],
        )?;
        tx.commit()?;
        current = 5;
    }

    if current < 6 {
        let tx = conn.transaction()?;
        tx.execute_batch(MIGRATION_006_SQL)?;
        tx.execute(
            "INSERT INTO schema_migrations (version, name, applied_at_ms) VALUES (?1, ?2, ?3)",
            rusqlite::params![6_i64, "006_app_preferences", now_ms],
        )?;
        tx.commit()?;
        current = 6;
    }

    if current < 7 {
        let tx = conn.transaction()?;
        tx.execute_batch(MIGRATION_007_SQL)?;
        tx.execute(
            "INSERT INTO schema_migrations (version, name, applied_at_ms) VALUES (?1, ?2, ?3)",
            rusqlite::params![7_i64, "007_paired_peers_and_shared_workspaces", now_ms],
        )?;
        tx.commit()?;
        current = 7;
    }

    if current < 8 {
        let tx = conn.transaction()?;
        tx.execute_batch(MIGRATION_008_SQL)?;
        tx.execute(
            "INSERT INTO schema_migrations (version, name, applied_at_ms) VALUES (?1, ?2, ?3)",
            rusqlite::params![8_i64, "008_payload_blobs_composite_pk", now_ms],
        )?;
        tx.commit()?;
        current = 8;
    }

    if current < 9 {
        let tx = conn.transaction()?;
        tx.execute_batch(MIGRATION_009_SQL)?;
        tx.execute(
            "INSERT INTO schema_migrations (version, name, applied_at_ms) VALUES (?1, ?2, ?3)",
            rusqlite::params![
                9_i64,
                "009_worktree_policy_and_thread_worktree_metadata",
                now_ms
            ],
        )?;
        tx.commit()?;
        current = 9;
    }

    if current < 10 {
        let tx = conn.transaction()?;
        tx.execute_batch(MIGRATION_010_SQL)?;
        tx.execute(
            "INSERT INTO schema_migrations (version, name, applied_at_ms) VALUES (?1, ?2, ?3)",
            rusqlite::params![
                10_i64,
                "010_local_image_attachment_indexes",
                now_ms
            ],
        )?;
        tx.commit()?;
        current = 10;
    }

    if current < 11 {
        let tx = conn.transaction()?;
        tx.execute_batch(MIGRATION_011_SQL)?;
        super::search::backfill_transcript_fts_in_tx(&tx)?;
        tx.execute(
            "INSERT INTO schema_migrations (version, name, applied_at_ms) VALUES (?1, ?2, ?3)",
            rusqlite::params![
                11_i64,
                "011_transcript_fts5_full_text_search",
                now_ms
            ],
        )?;
        tx.commit()?;
        current = 11;
    }

    if current < 12 {
        let tx = conn.transaction()?;
        tx.execute_batch(MIGRATION_012_SQL)?;
        tx.execute(
            "INSERT INTO schema_migrations (version, name, applied_at_ms) VALUES (?1, ?2, ?3)",
            rusqlite::params![
                12_i64,
                "012_thread_fork_metadata_and_native_message_id",
                now_ms
            ],
        )?;
        tx.commit()?;
        current = 12;
    }

    if current < 13 {
        let tx = conn.transaction()?;
        tx.execute_batch(MIGRATION_013_SQL)?;
        tx.execute(
            "INSERT INTO schema_migrations (version, name, applied_at_ms) VALUES (?1, ?2, ?3)",
            rusqlite::params![
                13_i64,
                "013_thread_title_lock_and_archive",
                now_ms
            ],
        )?;
        tx.commit()?;
        current = 13;
    }

    if current < 14 {
        let tx = conn.transaction()?;
        let has_permission_mode: bool = {
            let mut stmt = tx.prepare("PRAGMA table_info(threads)")?;
            let rows = stmt.query_map([], |row| row.get::<_, String>(1))?;
            let mut found = false;
            for name in rows {
                if name?.eq_ignore_ascii_case("permission_mode") {
                    found = true;
                    break;
                }
            }
            found
        };
        if !has_permission_mode {
            tx.execute_batch("ALTER TABLE threads ADD COLUMN permission_mode TEXT;")?;
        }
        tx.execute(
            "INSERT INTO schema_migrations (version, name, applied_at_ms) VALUES (?1, ?2, ?3)",
            rusqlite::params![14_i64, "014_thread_permission_mode", now_ms],
        )?;
        tx.commit()?;
        current = 14;
    }

    if current < 15 {
        let tx = conn.transaction()?;
        let has_usage_metrics_json: bool = {
            let mut stmt = tx.prepare("PRAGMA table_info(threads)")?;
            let rows = stmt.query_map([], |row| row.get::<_, String>(1))?;
            let mut found = false;
            for name in rows {
                if name?.eq_ignore_ascii_case("usage_metrics_json") {
                    found = true;
                    break;
                }
            }
            found
        };
        if !has_usage_metrics_json {
            tx.execute_batch("ALTER TABLE threads ADD COLUMN usage_metrics_json TEXT;")?;
        }
        tx.execute(
            "INSERT INTO schema_migrations (version, name, applied_at_ms) VALUES (?1, ?2, ?3)",
            rusqlite::params![15_i64, "015_thread_usage_metrics_json", now_ms],
        )?;
        tx.commit()?;
        current = 15;
    }

    if current < 16 {
        let tx = conn.transaction()?;
        tx.execute_batch(MIGRATION_016_SQL)?;
        tx.execute(
            "INSERT INTO schema_migrations (version, name, applied_at_ms) VALUES (?1, ?2, ?3)",
            rusqlite::params![16_i64, "016_peer_invites_and_grants", now_ms],
        )?;
        tx.commit()?;
        current = 16;
    }

    if current < 17 {
        let tx = conn.transaction()?;
        tx.execute_batch(MIGRATION_017_SQL)?;
        tx.execute(
            "INSERT INTO schema_migrations (version, name, applied_at_ms) VALUES (?1, ?2, ?3)",
            rusqlite::params![17_i64, "017_mcp_event_subscriptions", now_ms],
        )?;
        tx.commit()?;
        current = 17;
    }

    if current < 18 {
        let tx = conn.transaction()?;
        tx.execute_batch(MIGRATION_018_SQL)?;
        tx.execute(
            "INSERT INTO schema_migrations (version, name, applied_at_ms) VALUES (?1, ?2, ?3)",
            rusqlite::params![18_i64, "018_global_scratchpad_drafts", now_ms],
        )?;
        tx.commit()?;
        current = 18;
    }

    if current < 19 {
        let tx = conn.transaction()?;
        apply_migration_019_in_tx(&tx)?;
        tx.execute(
            "INSERT INTO schema_migrations (version, name, applied_at_ms) VALUES (?1, ?2, ?3)",
            rusqlite::params![
                19_i64,
                "019_thread_creation_origin_and_automation_keys",
                now_ms
            ],
        )?;
        tx.commit()?;
        current = 19;
    }

    if current < 20 {
        let tx = conn.transaction()?;
        apply_migration_020_in_tx(&tx)?;
        tx.execute(
            "INSERT INTO schema_migrations (version, name, applied_at_ms) VALUES (?1, ?2, ?3)",
            rusqlite::params![20_i64, "020_cross_harness_handoff_chain", now_ms],
        )?;
        tx.commit()?;
        current = 20;
    }

    if current < 21 {
        let tx = conn.transaction()?;
        tx.execute_batch(MIGRATION_021_SQL)?;
        tx.execute(
            "INSERT INTO schema_migrations (version, name, applied_at_ms) VALUES (?1, ?2, ?3)",
            rusqlite::params![21_i64, "021_system_scheduled_tasks", now_ms],
        )?;
        tx.commit()?;
        current = 21;
    }

    // Idempotently backfill `owner_pid` on development DBs created before R-1 (`WO-159`).
    if current >= 21 {
        let tx = conn.transaction()?;
        if !table_has_column(&tx, "scheduled_task_runs", "owner_pid")? {
            tx.execute(
                "ALTER TABLE scheduled_task_runs ADD COLUMN owner_pid INTEGER",
                [],
            )?;
        }
        tx.commit()?;
    }

    if current < 22 {
        let tx = conn.transaction()?;
        apply_migration_022_in_tx(&tx)?;
        tx.execute(
            "INSERT INTO schema_migrations (version, name, applied_at_ms) VALUES (?1, ?2, ?3)",
            rusqlite::params![22_i64, "022_scheduled_tasks_fallback_chain", now_ms],
        )?;
        tx.commit()?;
        current = 22;
    }

    if current < 23 {
        let tx = conn.transaction()?;
        apply_migration_023_in_tx(&tx)?;
        tx.execute(
            "INSERT INTO schema_migrations (version, name, applied_at_ms) VALUES (?1, ?2, ?3)",
            rusqlite::params![
                23_i64,
                "023_context_rewrite_facts_routes_and_verifications",
                now_ms
            ],
        )?;
        tx.commit()?;
        current = 23;
    }

    if current < 24 {
        let tx = conn.transaction()?;
        apply_migration_024_in_tx(&tx)?;
        tx.execute(
            "INSERT INTO schema_migrations (version, name, applied_at_ms) VALUES (?1, ?2, ?3)",
            rusqlite::params![
                24_i64,
                "024_context_proposals_and_topic_timeline",
                now_ms
            ],
        )?;
        tx.commit()?;
        current = 24;
    }

    if current < 25 {
        let tx = conn.transaction()?;
        apply_migration_025_in_tx(&tx)?;
        tx.execute(
            "INSERT INTO schema_migrations (version, name, applied_at_ms) VALUES (?1, ?2, ?3)",
            rusqlite::params![25_i64, "025_peer_grants_allow_all_workspaces", now_ms],
        )?;
        tx.commit()?;
        current = 25;
    }

    if current < 26 {
        let tx = conn.transaction()?;
        apply_migration_026_in_tx(&tx, now_ms)?;
        tx.execute(
            "INSERT INTO schema_migrations (version, name, applied_at_ms) VALUES (?1, ?2, ?3)",
            rusqlite::params![
                26_i64,
                "026_backfill_shared_workspaces_and_legacy_allow_all_grants",
                now_ms
            ],
        )?;
        tx.commit()?;
        current = 26;
    }

    if current < 27 {
        let tx = conn.transaction()?;
        apply_migration_027_in_tx(&tx)?;
        tx.execute(
            "INSERT INTO schema_migrations (version, name, applied_at_ms) VALUES (?1, ?2, ?3)",
            rusqlite::params![
                27_i64,
                "027_transcript_items_thread_kind_seq_index",
                now_ms
            ],
        )?;
        tx.commit()?;
        current = 27;
    }

    if current < 28 {
        let tx = conn.transaction()?;
        apply_migration_028_in_tx(&tx)?;
        tx.execute(
            "INSERT INTO schema_migrations (version, name, applied_at_ms) VALUES (?1, ?2, ?3)",
            rusqlite::params![28_i64, "028_thread_pinned_outputs", now_ms],
        )?;
        tx.commit()?;
        current = 28;
    }

    if current < 29 {
        let tx = conn.transaction()?;
        apply_migration_029_in_tx(&tx)?;
        tx.execute(
            "INSERT INTO schema_migrations (version, name, applied_at_ms) VALUES (?1, ?2, ?3)",
            rusqlite::params![29_i64, "029_thread_timers", now_ms],
        )?;
        tx.commit()?;
        current = 29;
    }

    Ok(current)
}

const MIGRATION_021_SQL: &str = r#"
CREATE TABLE IF NOT EXISTS scheduled_tasks (
    id TEXT PRIMARY KEY,
    workspace_id TEXT NOT NULL REFERENCES projects(id) ON DELETE CASCADE,
    name TEXT NOT NULL,
    prompt TEXT NOT NULL,
    harness TEXT NOT NULL,
    model_id TEXT,
    thinking_level TEXT,
    permission_mode TEXT,
    schedule_kind TEXT NOT NULL,
    schedule_spec_json TEXT NOT NULL,
    enabled INTEGER NOT NULL DEFAULT 1,
    next_run_at_ms INTEGER,
    last_run_id TEXT,
    last_thread_id TEXT REFERENCES threads(id) ON DELETE SET NULL,
    last_run_status TEXT,
    last_run_at_ms INTEGER,
    last_finished_at_ms INTEGER,
    last_error TEXT,
    last_result_summary TEXT,
    consecutive_failures INTEGER NOT NULL DEFAULT 0,
    os_scheduler_backend TEXT NOT NULL DEFAULT 'none',
    os_scheduler_task_id TEXT,
    os_sync_state TEXT NOT NULL DEFAULT 'pending',
    os_sync_error TEXT,
    os_synced_at_ms INTEGER,
    created_at_ms INTEGER NOT NULL,
    updated_at_ms INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_scheduled_tasks_enabled_next
    ON scheduled_tasks (enabled, next_run_at_ms ASC);
CREATE INDEX IF NOT EXISTS idx_scheduled_tasks_workspace
    ON scheduled_tasks (workspace_id, updated_at_ms DESC);

CREATE TABLE IF NOT EXISTS scheduled_task_runs (
    run_id TEXT PRIMARY KEY,
    task_id TEXT NOT NULL REFERENCES scheduled_tasks(id) ON DELETE CASCADE,
    thread_id TEXT REFERENCES threads(id) ON DELETE SET NULL,
    trigger_source TEXT NOT NULL,
    status TEXT NOT NULL,
    started_at_ms INTEGER NOT NULL,
    finished_at_ms INTEGER,
    error_summary TEXT,
    result_summary TEXT,
    owner_pid INTEGER
);
CREATE INDEX IF NOT EXISTS idx_scheduled_task_runs_task_started
    ON scheduled_task_runs (task_id, started_at_ms DESC);
CREATE INDEX IF NOT EXISTS idx_scheduled_task_runs_thread
    ON scheduled_task_runs (thread_id);
"#;

pub const MIGRATION_022_SQL: &str = r#"
ALTER TABLE scheduled_tasks ADD COLUMN fallback_models_json TEXT NOT NULL DEFAULT '[]';
ALTER TABLE scheduled_tasks ADD COLUMN fallback_triggers_json TEXT NOT NULL DEFAULT '["rate_limit","quota_exhausted","unavailable","startup_timeout"]';
"#;

/// Applies Schema v22 fallback chain columns onto `scheduled_tasks` idempotently (`WO-223`).
pub fn apply_migration_022_in_tx(tx: &Transaction<'_>) -> rusqlite::Result<()> {
    let has_models = table_has_column(tx, "scheduled_tasks", "fallback_models_json")?;
    let has_triggers = table_has_column(tx, "scheduled_tasks", "fallback_triggers_json")?;
    if !has_models && !has_triggers {
        tx.execute_batch(MIGRATION_022_SQL)?;
    } else {
        if !has_models {
            tx.execute_batch(
                "ALTER TABLE scheduled_tasks ADD COLUMN fallback_models_json TEXT NOT NULL DEFAULT '[]';",
            )?;
        }
        if !has_triggers {
            tx.execute_batch(
                "ALTER TABLE scheduled_tasks ADD COLUMN fallback_triggers_json TEXT NOT NULL DEFAULT '[\"rate_limit\",\"quota_exhausted\",\"unavailable\",\"startup_timeout\"]';",
            )?;
        }
    }
    Ok(())
}

pub const MIGRATION_023_TABLES_SQL: &str = r#"
CREATE TABLE IF NOT EXISTS session_prompt_prefixes (
    prefix_hash      TEXT PRIMARY KEY,
    harness          TEXT NOT NULL,
    template_version INTEGER NOT NULL,
    content          TEXT NOT NULL,
    byte_len         INTEGER NOT NULL,
    created_at_ms    INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS thread_context_states (
    thread_id                            TEXT PRIMARY KEY REFERENCES threads(id) ON DELETE CASCADE,
    native_session_id                    TEXT,
    native_epoch                         INTEGER NOT NULL DEFAULT 1,
    frozen_prefix_hash                   TEXT REFERENCES session_prompt_prefixes(prefix_hash) ON DELETE SET NULL,
    template_version                     INTEGER NOT NULL DEFAULT 1,
    compaction_generation                INTEGER NOT NULL DEFAULT 0,
    max_observed_agy_compaction_step     INTEGER,
    agy_bootstrap_delivered_epoch        INTEGER,
    agy_bootstrap_delivered_generation   INTEGER,
    agy_billing_provenance               TEXT NOT NULL DEFAULT 'default_agent_clean',
    observability_mode                   TEXT NOT NULL DEFAULT 'native_event',
    thread_facts_revision                INTEGER NOT NULL DEFAULT 0,
    delivered_facts_revision             INTEGER NOT NULL DEFAULT 0,
    delivered_project_facts_revision     INTEGER NOT NULL DEFAULT 0,
    delivered_project_profile_revision   INTEGER NOT NULL DEFAULT 0,
    delivered_effective_digest           TEXT,
    sidecar_synced_epoch                 INTEGER,
    sidecar_synced_native_session_id     TEXT,
    sidecar_synced_digest                TEXT,
    pi_last_leaf_id                      TEXT,
    native_prefix_invalidated_reason     TEXT,
    delivery_status                      TEXT NOT NULL DEFAULT 'pending',
    pending_relay_excerpt                TEXT,
    pending_relay_epoch                  INTEGER,
    updated_at_ms                        INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_thread_context_states_native
    ON thread_context_states (native_session_id)
    WHERE native_session_id IS NOT NULL;

CREATE TABLE IF NOT EXISTS thread_compaction_events (
    thread_id             TEXT NOT NULL REFERENCES threads(id) ON DELETE CASCADE,
    native_epoch          INTEGER NOT NULL,
    event_key             TEXT NOT NULL,
    source_kind           TEXT NOT NULL,
    native_turn_id        TEXT,
    native_item_id        TEXT,
    native_notified_id    TEXT,
    paired_dual_source    INTEGER NOT NULL DEFAULT 0,
    is_baseline_watermark INTEGER NOT NULL DEFAULT 0,
    native_step_index     INTEGER,
    window_start_ms       INTEGER,
    window_end_ms         INTEGER,
    compaction_generation INTEGER NOT NULL,
    created_at_ms         INTEGER NOT NULL,
    PRIMARY KEY (thread_id, native_epoch, event_key)
);
CREATE INDEX IF NOT EXISTS idx_thread_compaction_events_lookup
    ON thread_compaction_events (thread_id, native_epoch, compaction_generation DESC);
CREATE INDEX IF NOT EXISTS idx_thread_compaction_events_turn_pair
    ON thread_compaction_events (thread_id, native_epoch, native_turn_id, paired_dual_source)
    WHERE native_turn_id IS NOT NULL;
CREATE UNIQUE INDEX IF NOT EXISTS idx_thread_compaction_events_native_item
    ON thread_compaction_events (thread_id, native_epoch, native_item_id)
    WHERE native_item_id IS NOT NULL;
CREATE UNIQUE INDEX IF NOT EXISTS idx_thread_compaction_events_notified_id
    ON thread_compaction_events (thread_id, native_epoch, native_notified_id)
    WHERE native_notified_id IS NOT NULL;

CREATE TABLE IF NOT EXISTS pinned_facts (
    fact_id               TEXT PRIMARY KEY,
    scope_kind            TEXT NOT NULL CHECK (scope_kind IN ('thread', 'project')),
    thread_id             TEXT REFERENCES threads(id) ON DELETE CASCADE,
    project_id            TEXT REFERENCES projects(id) ON DELETE CASCADE,
    revision              INTEGER NOT NULL DEFAULT 1,
    fact_kind             TEXT NOT NULL,
    content               TEXT NOT NULL,
    byte_len              INTEGER NOT NULL,
    source_item_id        TEXT,
    source_item_seq       INTEGER,
    status                TEXT NOT NULL DEFAULT 'active' CHECK (status IN ('active', 'superseded', 'revoked')),
    superseded_by_fact_id TEXT,
    created_at_ms         INTEGER NOT NULL,
    updated_at_ms         INTEGER NOT NULL,
    CHECK (
        (scope_kind = 'thread'  AND thread_id  IS NOT NULL AND project_id IS NULL)
        OR
        (scope_kind = 'project' AND project_id IS NOT NULL AND thread_id  IS NULL)
    )
);
CREATE INDEX IF NOT EXISTS idx_pinned_facts_thread_status
    ON pinned_facts (thread_id, status, updated_at_ms ASC)
    WHERE thread_id IS NOT NULL;
CREATE INDEX IF NOT EXISTS idx_pinned_facts_project_status
    ON pinned_facts (project_id, status, updated_at_ms ASC)
    WHERE project_id IS NOT NULL;

CREATE TABLE IF NOT EXISTS fact_delivery_receipts (
    receipt_id               TEXT PRIMARY KEY,
    thread_id                TEXT NOT NULL REFERENCES threads(id) ON DELETE CASCADE,
    native_epoch             INTEGER NOT NULL,
    native_session_id        TEXT,
    attempt_id               TEXT NOT NULL,
    connection_generation    INTEGER,
    compaction_generation    INTEGER NOT NULL,
    thread_facts_revision    INTEGER NOT NULL,
    project_facts_revision   INTEGER NOT NULL DEFAULT 0,
    project_profile_revision INTEGER NOT NULL DEFAULT 0,
    effective_digest         TEXT NOT NULL,
    fact_ids_json            TEXT NOT NULL,
    payload_sha256           TEXT NOT NULL,
    payload_bytes            INTEGER NOT NULL,
    channel                  TEXT NOT NULL,
    request_ref              TEXT,
    native_message_id        TEXT,
    state                    TEXT NOT NULL CHECK (state IN ('staged', 'dispatched', 'accepted', 'accepted_stale', 'unknown', 'failed', 'superseded')),
    created_at_ms            INTEGER NOT NULL,
    updated_at_ms            INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_fact_delivery_receipts_thread_epoch
    ON fact_delivery_receipts (thread_id, native_epoch DESC, compaction_generation DESC, updated_at_ms DESC);

CREATE TABLE IF NOT EXISTS project_context_profiles (
    project_id                 TEXT PRIMARY KEY REFERENCES projects(id) ON DELETE CASCADE,
    conventions_text           TEXT NOT NULL DEFAULT '',
    conventions_revision       INTEGER NOT NULL DEFAULT 0,
    project_facts_revision     INTEGER NOT NULL DEFAULT 0,
    guides_revision            INTEGER NOT NULL DEFAULT 0,
    worktree_policy_revision   INTEGER NOT NULL DEFAULT 0,
    override_delegation_routes INTEGER NOT NULL DEFAULT 0,
    execute_route_json         TEXT,
    review_route_json          TEXT,
    updated_at_ms              INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS project_credential_guides (
    guide_id             TEXT PRIMARY KEY,
    project_id           TEXT NOT NULL REFERENCES projects(id) ON DELETE CASCADE,
    alias                TEXT NOT NULL,
    purpose              TEXT NOT NULL,
    allowed_actions_json TEXT NOT NULL DEFAULT '[]',
    usage_hint           TEXT NOT NULL DEFAULT '',
    require_approval     INTEGER NOT NULL DEFAULT 1,
    revoked_at_ms        INTEGER,
    created_at_ms        INTEGER NOT NULL,
    updated_at_ms        INTEGER NOT NULL,
    UNIQUE (project_id, alias)
);
CREATE INDEX IF NOT EXISTS idx_project_credential_guides_project
    ON project_credential_guides (project_id, revoked_at_ms, alias ASC);

CREATE TABLE IF NOT EXISTS delegation_briefs (
    brief_id                 TEXT PRIMARY KEY,
    workspace_id             TEXT NOT NULL REFERENCES projects(id) ON DELETE CASCADE,
    owner_thread_id          TEXT REFERENCES threads(id) ON DELETE SET NULL,
    bound_delegation_id      TEXT REFERENCES delegation_requests(id) ON DELETE SET NULL,
    child_thread_id          TEXT REFERENCES threads(id) ON DELETE SET NULL,
    route_kind               TEXT NOT NULL,
    revision                 INTEGER NOT NULL DEFAULT 1,
    title                    TEXT NOT NULL,
    content                  TEXT NOT NULL,
    acceptance_criteria_json TEXT NOT NULL DEFAULT '[]',
    content_sha256           TEXT NOT NULL,
    revoked_at_ms            INTEGER,
    created_at_ms            INTEGER NOT NULL,
    updated_at_ms            INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_delegation_briefs_owner
    ON delegation_briefs (owner_thread_id, created_at_ms DESC);
CREATE INDEX IF NOT EXISTS idx_delegation_briefs_child
    ON delegation_briefs (child_thread_id);

CREATE TABLE IF NOT EXISTS delegation_verifications (
    verification_id                 TEXT PRIMARY KEY,
    execution_delegation_id         TEXT NOT NULL REFERENCES delegation_requests(id) ON DELETE CASCADE,
    execution_thread_id             TEXT NOT NULL REFERENCES threads(id) ON DELETE CASCADE,
    execution_cwd                   TEXT NOT NULL,
    execution_worktree_branch       TEXT,
    execution_result_cursor_seq     INTEGER NOT NULL,
    execution_result_item_id        TEXT NOT NULL,
    execution_result_sha256         TEXT NOT NULL,
    execution_turn_ref              TEXT,
    requirements_revision           INTEGER NOT NULL,
    brief_id                        TEXT REFERENCES delegation_briefs(brief_id) ON DELETE SET NULL,
    brief_digest                    TEXT,
    workspace_content_fingerprint   TEXT NOT NULL,
    review_delegation_id            TEXT REFERENCES delegation_requests(id) ON DELETE SET NULL,
    review_thread_id                TEXT REFERENCES threads(id) ON DELETE SET NULL,
    actual_execution_model          TEXT,
    actual_review_model             TEXT,
    require_distinct_model          INTEGER NOT NULL DEFAULT 0,
    candidate_verdict_status        TEXT CHECK (candidate_verdict_status IN ('passed', 'failed')),
    candidate_verdict_summary       TEXT,
    candidate_verdict_evidence_json TEXT,
    candidate_submitted_by          TEXT,
    candidate_submitted_at_ms       INTEGER,
    candidate_review_turn_id        TEXT,
    candidate_review_connection_gen INTEGER,
    candidate_frozen_at_ms          INTEGER,
    tripwire_reason                 TEXT,
    verdict_status                  TEXT NOT NULL DEFAULT 'pending'
                                    CHECK (verdict_status IN ('pending', 'passed', 'failed', 'stale', 'unchecked')),
    verdict_summary                 TEXT,
    verdict_evidence_json           TEXT,
    verdict_submitted_by            TEXT,
    verdict_finalized_at_ms         INTEGER,
    created_at_ms                   INTEGER NOT NULL,
    updated_at_ms                   INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_delegation_verifications_exec
    ON delegation_verifications (execution_delegation_id, updated_at_ms DESC);
CREATE INDEX IF NOT EXISTS idx_delegation_verifications_review
    ON delegation_verifications (review_delegation_id);
"#;

/// Applies Schema v23 context-rewrite tables, additive columns, and conservative Agy provenance
/// backfill idempotently inside `tx` (`WO-160`).
pub fn apply_migration_023_in_tx(tx: &Transaction<'_>) -> rusqlite::Result<()> {
    tx.execute_batch(MIGRATION_023_TABLES_SQL)?;

    // 1. `threads` additive column.
    if !table_has_column(tx, "threads", "capability_profile")? {
        tx.execute_batch(
            "ALTER TABLE threads ADD COLUMN capability_profile TEXT NOT NULL DEFAULT 'standard';",
        )?;
    }

    // 2. `delegation_requests` additive columns (13 columns).
    for (col, ddl) in [
        ("intent_hash", "ALTER TABLE delegation_requests ADD COLUMN intent_hash TEXT;"),
        (
            "resolved_execution_snapshot_json",
            "ALTER TABLE delegation_requests ADD COLUMN resolved_execution_snapshot_json TEXT;",
        ),
        (
            "route_kind",
            "ALTER TABLE delegation_requests ADD COLUMN route_kind TEXT NOT NULL DEFAULT 'execute';",
        ),
        (
            "resolved_source",
            "ALTER TABLE delegation_requests ADD COLUMN resolved_source TEXT;",
        ),
        (
            "requested_model_id",
            "ALTER TABLE delegation_requests ADD COLUMN requested_model_id TEXT;",
        ),
        (
            "requested_thinking_level",
            "ALTER TABLE delegation_requests ADD COLUMN requested_thinking_level TEXT;",
        ),
        (
            "actual_model_id",
            "ALTER TABLE delegation_requests ADD COLUMN actual_model_id TEXT;",
        ),
        (
            "read_only_requested",
            "ALTER TABLE delegation_requests ADD COLUMN read_only_requested INTEGER NOT NULL DEFAULT 0;",
        ),
        (
            "read_only_enforced",
            "ALTER TABLE delegation_requests ADD COLUMN read_only_enforced INTEGER NOT NULL DEFAULT 0;",
        ),
        (
            "brief_id",
            "ALTER TABLE delegation_requests ADD COLUMN brief_id TEXT;",
        ),
        (
            "settled_result_item_id",
            "ALTER TABLE delegation_requests ADD COLUMN settled_result_item_id TEXT;",
        ),
        (
            "settled_result_sha256",
            "ALTER TABLE delegation_requests ADD COLUMN settled_result_sha256 TEXT;",
        ),
        (
            "settled_turn_ref",
            "ALTER TABLE delegation_requests ADD COLUMN settled_turn_ref TEXT;",
        ),
    ] {
        if !table_has_column(tx, "delegation_requests", col)? {
            tx.execute_batch(ddl)?;
        }
    }

    // 3. `thread_handoffs` additive columns (non-fact body + target window + RateLimitRetry input).
    for (col, ddl) in [
        (
            "pending_non_fact_body",
            "ALTER TABLE thread_handoffs ADD COLUMN pending_non_fact_body TEXT;",
        ),
        (
            "pending_target_window_tokens",
            "ALTER TABLE thread_handoffs ADD COLUMN pending_target_window_tokens INTEGER;",
        ),
        (
            "pending_replay_user_input_json",
            "ALTER TABLE thread_handoffs ADD COLUMN pending_replay_user_input_json TEXT;",
        ),
    ] {
        if !table_has_column(tx, "thread_handoffs", col)? {
            tx.execute_batch(ddl)?;
        }
    }

    // 4. Conservative backfill of pre-existing Agy threads with a persisted native_session_id.
    tx.execute_batch(
        "INSERT OR IGNORE INTO thread_context_states (
            thread_id, native_session_id, native_epoch, template_version, compaction_generation,
            agy_billing_provenance, observability_mode, delivery_status, updated_at_ms
         )
         SELECT
            id, native_session_id, 1, 0, 0,
            'legacy_custom_prompt_unknown', 'manual_only', 'unknown', updated_at_ms
         FROM threads
         WHERE LOWER(harness) = 'agy'
           AND TRIM(COALESCE(native_session_id, '')) != '';",
    )?;

    Ok(())
}

pub const MIGRATION_024_TABLES_SQL: &str = r#"
CREATE UNIQUE INDEX IF NOT EXISTS ux_pinned_facts_active_thread_topic
    ON pinned_facts (thread_id, topic_key)
    WHERE scope_kind = 'thread'
      AND status = 'active'
      AND topic_key IS NOT NULL;

CREATE UNIQUE INDEX IF NOT EXISTS ux_pinned_facts_active_project_topic
    ON pinned_facts (project_id, topic_key)
    WHERE scope_kind = 'project'
      AND status = 'active'
      AND topic_key IS NOT NULL;

CREATE TABLE IF NOT EXISTS context_proposals (
    proposal_id               TEXT PRIMARY KEY,
    thread_id                 TEXT NOT NULL REFERENCES threads(id) ON DELETE CASCADE,
    project_id                TEXT NOT NULL REFERENCES projects(id) ON DELETE CASCADE,
    request_id                TEXT NOT NULL,
    proposal_kind             TEXT NOT NULL CHECK (proposal_kind IN ('fact', 'credential_guide')),
    merge_key                 TEXT NOT NULL,
    suggested_scope           TEXT NOT NULL CHECK (suggested_scope IN ('thread', 'project')),
    payload_json              TEXT NOT NULL,
    source_item_id            TEXT,
    source_item_seq           INTEGER,
    proposal_seq              INTEGER NOT NULL UNIQUE,
    status                    TEXT NOT NULL CHECK (status IN ('pending', 'approved', 'ignored', 'superseded', 'expired')),
    superseded_by_proposal_id TEXT,
    resolved_kind             TEXT,
    resolved_scope            TEXT,
    resolved_record_id        TEXT,
    resolved_revision         INTEGER,
    created_at_ms             INTEGER NOT NULL,
    updated_at_ms             INTEGER NOT NULL,
    resolved_at_ms            INTEGER,
    UNIQUE (thread_id, request_id),
    CHECK (
        proposal_kind <> 'credential_guide'
        OR suggested_scope = 'project'
    )
);

CREATE UNIQUE INDEX IF NOT EXISTS ux_context_proposals_pending_thread
    ON context_proposals (thread_id, proposal_kind, merge_key)
    WHERE status = 'pending';

CREATE UNIQUE INDEX IF NOT EXISTS ux_context_proposals_pending_project
    ON context_proposals (project_id, proposal_kind, merge_key)
    WHERE status = 'pending'
      AND suggested_scope = 'project';

CREATE INDEX IF NOT EXISTS ix_context_proposals_thread_timeline
    ON context_proposals (thread_id, proposal_seq DESC);

CREATE INDEX IF NOT EXISTS ix_context_proposals_project_timeline
    ON context_proposals (project_id, proposal_kind, merge_key, proposal_seq DESC);
"#;

/// Applies Schema v24 timeline-keyed facts, credential revisions, approval rule stop flag,
/// Codex dynamic-tool SID tracking, and `context_proposals` idempotently inside `tx` (`WO-164`).
pub fn apply_migration_024_in_tx(tx: &Transaction<'_>) -> rusqlite::Result<()> {
    for (table, col, ddl) in [
        (
            "pinned_facts",
            "topic_key",
            "ALTER TABLE pinned_facts ADD COLUMN topic_key TEXT;",
        ),
        (
            "pinned_facts",
            "content_seq",
            "ALTER TABLE pinned_facts ADD COLUMN content_seq INTEGER NOT NULL DEFAULT 0;",
        ),
        (
            "project_credential_guides",
            "revision",
            "ALTER TABLE project_credential_guides ADD COLUMN revision INTEGER NOT NULL DEFAULT 1;",
        ),
        (
            "project_credential_guides",
            "content_seq",
            "ALTER TABLE project_credential_guides ADD COLUMN content_seq INTEGER NOT NULL DEFAULT 0;",
        ),
        (
            "thread_context_states",
            "approval_stop_pending",
            "ALTER TABLE thread_context_states ADD COLUMN approval_stop_pending INTEGER NOT NULL DEFAULT 0;",
        ),
        (
            "thread_context_states",
            "codex_context_tool_sid",
            "ALTER TABLE thread_context_states ADD COLUMN codex_context_tool_sid TEXT;",
        ),
    ] {
        if !table_has_column(tx, table, col)? {
            tx.execute_batch(ddl)?;
        }
    }

    tx.execute_batch(MIGRATION_024_TABLES_SQL)?;
    Ok(())
}

/// Applies Schema v25 dynamic all-workspaces authorization columns onto `peer_grants` and
/// `peer_invites` idempotently inside `tx` (`WO-177`).
///
/// Pre-existing restricted grants and invites default to `allow_all_workspaces = 0` (`false`)
/// with zero data loss.
pub fn apply_migration_025_in_tx(tx: &Transaction<'_>) -> rusqlite::Result<()> {
    if !table_has_column(tx, "peer_grants", "allow_all_workspaces")? {
        tx.execute_batch(
            "ALTER TABLE peer_grants ADD COLUMN allow_all_workspaces INTEGER NOT NULL DEFAULT 0;",
        )?;
    }
    if !table_has_column(tx, "peer_invites", "allow_all_workspaces")? {
        tx.execute_batch(
            "ALTER TABLE peer_invites ADD COLUMN allow_all_workspaces INTEGER NOT NULL DEFAULT 0;",
        )?;
    }
    Ok(())
}

/// Applies Schema v26 idempotently inside `tx` (`WO-181`):
/// 1. BEFORE backfilling `shared_workspaces`, safely upgrades legacy pre-v0.1.17 unrestricted
///    `peer_grants` (`allow_all_workspaces = 0`, active/unrevoked/unexpired) ONLY when:
///    - at least one pre-migration `shared_workspaces` row with `enabled = 1` exists,
///    - the grant's active `peer_grant_workspaces` bindings are non-empty and cover EVERY
///      pre-migration `enabled = 1` shared workspace, AND
///    - the grant carries full default Browse + Execute capabilities (`PeerCapabilities::all()`
///      modulo opt-in `allow_read_file_bytes`).
///    Explicitly restricted workspace subsets and read-only grants strictly remain
///    `allow_all_workspaces = 0`.
/// 2. Backfills every existing `projects` row lacking a `shared_workspaces` entry with
///    `INSERT OR IGNORE` (`enabled = 1`), strictly preserving any explicit `enabled = 0` opt-out.
pub fn apply_migration_026_in_tx(tx: &Transaction<'_>, now_ms: i64) -> rusqlite::Result<()> {
    // Step 1: Collect pre-migration enabled shared workspaces and upgrade qualifying legacy
    // unrestricted full-capability grants before new projects are backfilled.
    let pre_enabled_sw_ids: std::collections::BTreeSet<String> = {
        let mut stmt = tx.prepare(
            "SELECT shared_workspace_id FROM shared_workspaces WHERE enabled = 1",
        )?;
        let rows = stmt.query_map([], |row| row.get::<_, String>(0))?;
        let mut set = std::collections::BTreeSet::new();
        for row in rows {
            set.insert(row?);
        }
        set
    };

    if !pre_enabled_sw_ids.is_empty() {
        let candidate_grants: Vec<(String, String)> = {
            let mut stmt = tx.prepare(
                "SELECT grant_id, capabilities_json
                 FROM peer_grants
                 WHERE allow_all_workspaces = 0
                   AND revoked_at_ms IS NULL
                   AND (expires_at_ms IS NULL OR expires_at_ms > ?1)",
            )?;
            let rows = stmt.query_map(rusqlite::params![now_ms], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })?;
            let mut out = Vec::new();
            for row in rows {
                out.push(row?);
            }
            out
        };

        let mut ws_stmt = tx.prepare(
            "SELECT pgw.shared_workspace_id
             FROM peer_grant_workspaces pgw
             INNER JOIN shared_workspaces sw
                 ON sw.shared_workspace_id = pgw.shared_workspace_id
                AND sw.project_id = pgw.project_id
                AND sw.enabled = 1
             WHERE pgw.grant_id = ?1",
        )?;

        for (grant_id, capabilities_json) in candidate_grants {
            let Ok(caps) = serde_json::from_str::<crate::peer::PeerCapabilities>(&capabilities_json)
            else {
                continue;
            };
            if caps.wire_compat_projection() != crate::peer::PeerCapabilities::all() {
                continue;
            }
            let grant_sw_ids: std::collections::BTreeSet<String> = {
                let rows = ws_stmt.query_map(rusqlite::params![&grant_id], |row| {
                    row.get::<_, String>(0)
                })?;
                let mut set = std::collections::BTreeSet::new();
                for row in rows {
                    set.insert(row?);
                }
                set
            };
            if !grant_sw_ids.is_empty() && pre_enabled_sw_ids.is_subset(&grant_sw_ids) {
                tx.execute(
                    "UPDATE peer_grants
                     SET allow_all_workspaces = 1,
                         version = version + 1,
                         updated_at_ms = CASE WHEN updated_at_ms < ?1 THEN ?1 ELSE updated_at_ms END
                     WHERE grant_id = ?2 AND allow_all_workspaces = 0",
                    rusqlite::params![now_ms, grant_id],
                )?;
            }
        }
    }

    // Step 2: Idempotently backfill every project without a `shared_workspaces` row (`enabled = 1`),
    // never overwriting any existing row (including explicit `enabled = 0`).
    let missing_project_ids: Vec<String> = {
        let mut stmt = tx.prepare(
            "SELECT p.id
             FROM projects p
             WHERE NOT EXISTS (
                 SELECT 1 FROM shared_workspaces sw WHERE sw.project_id = p.id
             )
             ORDER BY p.id ASC",
        )?;
        let rows = stmt.query_map([], |row| row.get::<_, String>(0))?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        out
    };

    for project_id in missing_project_ids {
        let shared_workspace_id = super::next_unique_id("sws", now_ms);
        tx.execute(
            "INSERT OR IGNORE INTO shared_workspaces (
                shared_workspace_id, project_id, enabled, updated_at_ms
             ) VALUES (?1, ?2, 1, ?3)",
            rusqlite::params![shared_workspace_id, project_id, now_ms],
        )?;
    }

    Ok(())
}

pub const MIGRATION_027_SQL: &str = r#"
CREATE INDEX IF NOT EXISTS idx_transcript_items_thread_kind_seq
    ON transcript_items (thread_id, item_kind, item_seq);
"#;

/// Applies Schema v27 composite `(thread_id, item_kind, item_seq)` index onto `transcript_items`
/// idempotently inside `tx` (`WO-186`) to eliminate full-thread scans in user prompt anchors,
/// tail-to-latest-user backfill, and user-only in-thread transcript search.
pub fn apply_migration_027_in_tx(tx: &Transaction<'_>) -> rusqlite::Result<()> {
    tx.execute_batch(MIGRATION_027_SQL)
}

pub const MIGRATION_028_SQL: &str = r#"
CREATE TABLE IF NOT EXISTS thread_pinned_outputs (
    thread_id TEXT NOT NULL REFERENCES threads(id) ON DELETE CASCADE,
    item_id TEXT NOT NULL,
    item_seq INTEGER NOT NULL,
    preview_text TEXT NOT NULL,
    pinned_at_ms INTEGER NOT NULL,
    PRIMARY KEY (thread_id, item_id)
);
CREATE INDEX IF NOT EXISTS idx_thread_pinned_outputs_thread_seq
    ON thread_pinned_outputs (thread_id, item_seq ASC);
"#;

/// Applies Schema v28 `thread_pinned_outputs` table and `(thread_id, item_seq ASC)` index
/// idempotently inside `tx` (`WO-190`) for per-thread local AI output reading bookmarks.
pub fn apply_migration_028_in_tx(tx: &Transaction<'_>) -> rusqlite::Result<()> {
    tx.execute_batch(MIGRATION_028_SQL)
}

pub const MIGRATION_029_SQL: &str = r#"
CREATE TABLE IF NOT EXISTS thread_timers (
    id TEXT PRIMARY KEY,
    thread_id TEXT NOT NULL REFERENCES threads(id) ON DELETE CASCADE,
    request_id TEXT,
    message TEXT NOT NULL,
    next_fire_at_ms INTEGER NOT NULL,
    state TEXT NOT NULL CHECK (
        state IN (
            'armed',
            'pending_delivery',
            'delivering',
            'delivered',
            'missed',
            'undeliverable',
            'cancelled'
        )
    ),
    retry_count INTEGER NOT NULL DEFAULT 0,
    retry_after_ms INTEGER,
    last_error TEXT,
    created_at_ms INTEGER NOT NULL,
    updated_at_ms INTEGER NOT NULL
);
CREATE UNIQUE INDEX IF NOT EXISTS ux_thread_timers_thread_request
    ON thread_timers (thread_id, request_id)
    WHERE request_id IS NOT NULL;
CREATE INDEX IF NOT EXISTS idx_thread_timers_state_fire
    ON thread_timers (state, next_fire_at_ms);
CREATE INDEX IF NOT EXISTS idx_thread_timers_thread_state
    ON thread_timers (thread_id, state);
"#;

/// Applies Schema v29 `thread_timers` table and indexes idempotently inside `tx` (`WO-192`)
/// for asynchronous non-blocking in-session wake timers.
pub fn apply_migration_029_in_tx(tx: &Transaction<'_>) -> rusqlite::Result<()> {
    tx.execute_batch(MIGRATION_029_SQL)
}

fn table_has_column(tx: &Transaction<'_>, table: &str, column: &str) -> rusqlite::Result<bool> {
    let mut stmt = tx.prepare(&format!("PRAGMA table_info({table})"))?;
    let rows = stmt.query_map([], |row| row.get::<_, String>(1))?;
    for name in rows {
        if name?.eq_ignore_ascii_case(column) {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Applies Schema v19 columns, indexes, and conservative historical `creation_origin` backfill
/// idempotently inside `tx` (`WO-142A`).
pub fn apply_migration_019_in_tx(tx: &Transaction<'_>) -> rusqlite::Result<usize> {
    if !table_has_column(tx, "threads", "creation_origin")? {
        tx.execute_batch(
            "ALTER TABLE threads ADD COLUMN creation_origin TEXT NOT NULL DEFAULT 'unknown';",
        )?;
    }
    if !table_has_column(tx, "threads", "automation_id")? {
        tx.execute_batch("ALTER TABLE threads ADD COLUMN automation_id TEXT;")?;
    }
    if !table_has_column(tx, "threads", "automation_run_id")? {
        tx.execute_batch("ALTER TABLE threads ADD COLUMN automation_run_id TEXT;")?;
    }
    tx.execute_batch(
        "CREATE INDEX IF NOT EXISTS idx_threads_creation_origin
            ON threads (creation_origin, updated_at_ms DESC);
         CREATE UNIQUE INDEX IF NOT EXISTS idx_threads_project_automation_run
            ON threads (project_id, automation_id, automation_run_id)
            WHERE automation_id IS NOT NULL AND automation_run_id IS NOT NULL;",
    )?;
    backfill_thread_creation_origins_in_tx(tx)
}

/// Conservatively backfills `threads.creation_origin` ONLY for rows currently marked `unknown`
/// (or blank) without modifying `title`, `updated_at_ms`, `transcript_items`, `archived_at_ms`,
/// or existing parent/delegation lineage. Safe to execute repeatedly (strictly idempotent).
pub fn backfill_thread_creation_origins_in_tx(tx: &Transaction<'_>) -> rusqlite::Result<usize> {
    struct LegacyThreadCandidate {
        id: String,
        parent_thread_id: Option<String>,
        delegation_request_id: Option<String>,
        forked_from_thread_id: Option<String>,
        fork_mode: Option<String>,
        has_local_delegation_child: bool,
    }

    let candidates: Vec<LegacyThreadCandidate> = {
        let mut stmt = tx.prepare(
            "SELECT
                t.id,
                t.parent_thread_id,
                t.delegation_request_id,
                t.forked_from_thread_id,
                t.fork_mode,
                EXISTS(
                    SELECT 1 FROM delegation_requests dr
                    WHERE dr.target_host_id IS NULL
                      AND dr.child_thread_id = t.id
                )
             FROM threads t
             WHERE TRIM(COALESCE(t.creation_origin, '')) IN ('', 'unknown')
             ORDER BY t.id ASC",
        )?;
        let rows = stmt.query_map([], |row| {
            Ok(LegacyThreadCandidate {
                id: row.get(0)?,
                parent_thread_id: row.get(1)?,
                delegation_request_id: row.get(2)?,
                forked_from_thread_id: row.get(3)?,
                fork_mode: row.get(4)?,
                has_local_delegation_child: row.get::<_, i64>(5)? != 0,
            })
        })?;
        let mut list = Vec::new();
        for row in rows {
            list.push(row?);
        }
        list
    };

    let mut journal_stmt = tx.prepare(
        "SELECT payload_json
         FROM event_journal
         WHERE thread_id = ?1 AND event_type = 'prompt.submitted'
         ORDER BY seq ASC",
    )?;
    let mut update_stmt = tx.prepare(
        "UPDATE threads
         SET creation_origin = ?1
         WHERE id = ?2 AND TRIM(COALESCE(creation_origin, '')) IN ('', 'unknown')",
    )?;

    let mut updated = 0usize;
    for cand in candidates {
        let has_parent = cand
            .parent_thread_id
            .as_deref()
            .is_some_and(|s| !s.trim().is_empty());
        let has_delegation_id = cand
            .delegation_request_id
            .as_deref()
            .is_some_and(|s| !s.trim().is_empty());

        // Priority 1 & 2: Explicit local parent edge, delegation_request_id, or local child record.
        if has_parent || has_delegation_id || cand.has_local_delegation_child {
            updated += update_stmt.execute(rusqlite::params!["delegated", cand.id])?;
            continue;
        }

        // Inspect unique `prompt.submitted` creation event (if unambiguous and valid JSON).
        let mut creation_event_origin: Option<&'static str> = None;
        let mut creation_event_count = 0usize;
        let mut malformed_creation_evidence = false;
        let payloads = journal_stmt.query_map(rusqlite::params![&cand.id], |row| {
            row.get::<_, String>(0)
        })?;
        for raw_res in payloads {
            let raw = raw_res?;
            let Ok(val) = serde_json::from_str::<serde_json::Value>(&raw) else {
                malformed_creation_evidence = true;
                break;
            };
            if val.get("created_new_thread").and_then(|v| v.as_bool()) != Some(true) {
                continue;
            }
            creation_event_count += 1;
            if creation_event_count > 1 {
                malformed_creation_evidence = true;
                break;
            }
            let Some(origin_obj) = val.get("origin").and_then(|v| v.as_object()) else {
                malformed_creation_evidence = true;
                break;
            };
            match origin_obj.get("kind").and_then(|v| v.as_str()) {
                Some("user") => {
                    creation_event_origin = Some("user_local");
                }
                Some("delegation") => {
                    let req_non_empty = origin_obj
                        .get("request_id")
                        .and_then(|v| v.as_str())
                        .is_some_and(|s| !s.trim().is_empty());
                    let parent_non_empty = origin_obj
                        .get("parent_thread_id")
                        .and_then(|v| v.as_str())
                        .is_some_and(|s| !s.trim().is_empty());
                    if req_non_empty || parent_non_empty {
                        creation_event_origin = Some("delegated");
                    } else {
                        // Legacy remote create_thread compatibility path (empty request_id &
                        // empty parent_thread_id): insufficient proof, stays `unknown`.
                        creation_event_origin = None;
                    }
                }
                _ => {
                    creation_event_origin = None;
                }
            }
        }

        if !malformed_creation_evidence
            && creation_event_count == 1
            && let Some(origin_code) = creation_event_origin
        {
            updated += update_stmt.execute(rusqlite::params![origin_code, cand.id])?;
            continue;
        }

        // Priority 4 (explicit manual fork metadata).
        let is_fork = cand
            .forked_from_thread_id
            .as_deref()
            .is_some_and(|s| !s.trim().is_empty())
            || cand
                .fork_mode
                .as_deref()
                .is_some_and(|s| !s.trim().is_empty());
        if is_fork {
            updated += update_stmt.execute(rusqlite::params!["user_fork", cand.id])?;
        }
    }

    Ok(updated)
}

/// Applies Schema v20 cross-harness handoff chain columns, indexes, and `thread_handoffs` table
/// idempotently inside `tx` (`WO-154`).
pub fn apply_migration_020_in_tx(tx: &Transaction<'_>) -> rusqlite::Result<()> {
    if !table_has_column(tx, "threads", "handoff_chain_id")? {
        tx.execute_batch("ALTER TABLE threads ADD COLUMN handoff_chain_id TEXT;")?;
    }
    if !table_has_column(tx, "threads", "is_handoff_head")? {
        tx.execute_batch(
            "ALTER TABLE threads ADD COLUMN is_handoff_head INTEGER NOT NULL DEFAULT 1;",
        )?;
    }
    tx.execute_batch(
        "CREATE INDEX IF NOT EXISTS idx_threads_handoff_chain
            ON threads (handoff_chain_id, is_handoff_head, updated_at_ms DESC)
            WHERE handoff_chain_id IS NOT NULL;

        CREATE TABLE IF NOT EXISTS thread_handoffs (
            id                  TEXT PRIMARY KEY,
            chain_id            TEXT NOT NULL REFERENCES threads(id) ON DELETE CASCADE,
            ordinal             INTEGER NOT NULL,
            from_thread_id      TEXT NOT NULL REFERENCES threads(id) ON DELETE CASCADE,
            from_item_seq       INTEGER NOT NULL,
            to_thread_id        TEXT NOT NULL REFERENCES threads(id) ON DELETE CASCADE,
            to_start_item_seq   INTEGER NOT NULL,
            trigger_kind        TEXT NOT NULL,
            handoff_mode        TEXT NOT NULL,
            source_user_item_id TEXT,
            from_cwd            TEXT,
            from_git_branch     TEXT,
            from_git_head_sha   TEXT,
            carried_bytes       INTEGER NOT NULL DEFAULT 0,
            omitted_turns       INTEGER NOT NULL DEFAULT 0,
            drift_summary       TEXT,
            carried_preview     TEXT,
            created_at_ms       INTEGER NOT NULL,
            UNIQUE (chain_id, ordinal)
        );
        CREATE INDEX IF NOT EXISTS idx_thread_handoffs_to
            ON thread_handoffs (to_thread_id, ordinal DESC);
        CREATE INDEX IF NOT EXISTS idx_thread_handoffs_from
            ON thread_handoffs (from_thread_id, ordinal DESC);",
    )?;
    Ok(())
}
