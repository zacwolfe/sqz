use std::collections::BTreeMap;
use std::path::Path;
use std::path::PathBuf;

use chrono::{DateTime, Utc};
use rusqlite::{params, Connection, OpenFlags};
use serde::{Deserialize, Serialize};

use crate::error::{Result, SqzError};
use crate::types::{CompressedContent, SessionId, SessionState};

/// A lightweight summary of a session for search results. Doesn't include
/// the full conversation — just enough to identify and filter sessions.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionSummary {
    pub id: SessionId,
    pub project_dir: PathBuf,
    pub compressed_summary: String,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

/// SQLite-backed persistent session and cache store with FTS5 full-text search.
///
/// Stores sessions, cache entries, compression logs, and known files in a
/// single SQLite database. Uses WAL mode for concurrent read access.
///
/// ```rust,no_run
/// use sqz_engine::SessionStore;
/// use std::path::Path;
///
/// let store = SessionStore::open_or_create(Path::new("~/.sqz/sessions.db")).unwrap();
/// let results = store.search("authentication refactor").unwrap();
/// for session in &results {
///     println!("{}: {}", session.id, session.compressed_summary);
/// }
/// ```
///
/// ## Purging fixture rows from an older local database
///
/// Before tests were isolated, running the suite could append synthetic
/// rows to a developer's real `~/.sqz/sessions.db`. Property tests replayed
/// fixture commands (`cargo test`, `curl`, `ls`, `npm install`, `pytest`,
/// `docker build`, `git diff`, `tail`) once per generated case, leaving a
/// `regret_log` with a small, fixed number of rows per command. Those rows
/// describe no real usage and can distort `sqz stats` and
/// `sqz discover`.
///
/// Back up the database first, preview the rows for the date of the polluted
/// test run, then delete that same selection. Run these only against a
/// database you have backed up, and not while an agent session is writing to
/// it:
///
/// ```sh
/// cp ~/.sqz/sessions.db ~/.sqz/sessions.db.bak
/// # Preview first; replace YYYY-MM-DD with the polluted day.
/// sqlite3 ~/.sqz/sessions.db \
///   "SELECT id, kind, cmd, created_at FROM regret_log
///      WHERE cmd IN ('cargo test','curl','ls','npm install',
///                    'pytest','docker build','git diff','tail')
///        AND date(created_at) = 'YYYY-MM-DD';"
/// sqlite3 ~/.sqz/sessions.db \
///   "DELETE FROM regret_log
///      WHERE cmd IN ('cargo test','curl','ls','npm install',
///                    'pytest','docker build','git diff','tail')
///        AND date(created_at) = 'YYYY-MM-DD';"
/// sqlite3 ~/.sqz/sessions.db "VACUUM;"
/// ```
///
/// Scope the `WHERE` to the polluted date. Deleting by command alone can
/// remove genuine rows from real `curl` or `git diff` usage.
pub struct SessionStore {
    db: Connection,
}

/// Log rows written by the verbatim MCP read tools whose output count
/// exceeds their input count. See [`SessionStore::inflated_rows`].
const INFLATED_ROW_FILTER: &str = "mode IN ('sqz_read_file', 'sqz_grep', 'sqz_list_dir') \
     AND tokens_compressed > tokens_original";

// ── Schema ────────────────────────────────────────────────────────────────────

const SCHEMA: &str = r#"
PRAGMA journal_mode = WAL;

CREATE TABLE IF NOT EXISTS sessions (
    id               TEXT PRIMARY KEY,
    project_dir      TEXT NOT NULL,
    compressed_summary TEXT NOT NULL,
    created_at       TEXT NOT NULL,
    updated_at       TEXT NOT NULL,
    data             BLOB NOT NULL
);

CREATE VIRTUAL TABLE IF NOT EXISTS sessions_fts USING fts5(
    id,
    project_dir,
    compressed_summary,
    content='sessions',
    content_rowid='rowid',
    tokenize='porter ascii'
);

CREATE TRIGGER IF NOT EXISTS sessions_ai AFTER INSERT ON sessions BEGIN
    INSERT INTO sessions_fts(rowid, id, project_dir, compressed_summary)
    VALUES (new.rowid, new.id, new.project_dir, new.compressed_summary);
END;

CREATE TRIGGER IF NOT EXISTS sessions_ad AFTER DELETE ON sessions BEGIN
    INSERT INTO sessions_fts(sessions_fts, rowid, id, project_dir, compressed_summary)
    VALUES ('delete', old.rowid, old.id, old.project_dir, old.compressed_summary);
END;

CREATE TRIGGER IF NOT EXISTS sessions_au AFTER UPDATE ON sessions BEGIN
    INSERT INTO sessions_fts(sessions_fts, rowid, id, project_dir, compressed_summary)
    VALUES ('delete', old.rowid, old.id, old.project_dir, old.compressed_summary);
    INSERT INTO sessions_fts(rowid, id, project_dir, compressed_summary)
    VALUES (new.rowid, new.id, new.project_dir, new.compressed_summary);
END;

CREATE TABLE IF NOT EXISTS cache_entries (
    hash        TEXT PRIMARY KEY,
    data        TEXT NOT NULL,
    accessed_at TEXT NOT NULL,
    -- Raw pre-compression bytes so `sqz expand <prefix>` can serve
    -- truly uncompressed content to agents that cannot parse
    -- `§ref:…§` dedup tokens. Nullable because the column was added
    -- in an additive migration; rows written before that migration
    -- (or via callers that don't have the original bytes) have NULL.
    original    BLOB,
    -- Pinned entries bypass the TTL freshness check. Used for stable
    -- knowledge-base content (a wiki, project documentation, system
    -- prompts) that's persistently re-injected into every agent and
    -- therefore never gets compacted out of the LLM's context. See
    -- `sqz pin` for the user-facing CLI.
    pinned      INTEGER NOT NULL DEFAULT 0
);

CREATE TABLE IF NOT EXISTS compression_log (
    id               INTEGER PRIMARY KEY AUTOINCREMENT,
    tokens_original  INTEGER NOT NULL,
    tokens_compressed INTEGER NOT NULL,
    stages_applied   TEXT NOT NULL,
    mode             TEXT NOT NULL DEFAULT 'auto',
    created_at       TEXT NOT NULL,
    -- Full, uncapped caller label. `mode` is capped for display and
    -- grouping; this preserves the original command for debugging.
    -- NULL on rows written before this column existed.
    cmd_full         TEXT
);

-- Compression-regret signals. A 'rerun' row means the agent re-produced
-- byte-identical output within a short window of last seeing it (the
-- repeat bought no new information); an 'expand' row means a §ref:…§
-- token was expanded back to its original bytes (a recovery round trip).
-- Both are proxies for "compression dropped something the agent needed",
-- surfaced by `sqz stats` so aggressiveness can be judged per command.
CREATE TABLE IF NOT EXISTS regret_log (
    id          INTEGER PRIMARY KEY AUTOINCREMENT,
    kind        TEXT NOT NULL,
    cmd         TEXT NOT NULL,
    hash        TEXT NOT NULL,
    gap_secs    REAL NOT NULL,
    created_at  TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS known_files (
    path        TEXT PRIMARY KEY,
    added_at    TEXT NOT NULL
);

-- Small key/value store for engine-wide state that needs to persist across
-- short-lived sqz processes (each shell-hook invocation is a new process).
-- Initially used only for the last_compaction_at marker: cache entries with
-- `accessed_at < last_compaction_at` are treated as stale even if still
-- within the normal TTL. See cache_manager.rs for the freshness model.
CREATE TABLE IF NOT EXISTS metadata (
    key         TEXT PRIMARY KEY,
    value       TEXT NOT NULL
);

-- Full-text search over everything that flowed through sqz: cached
-- command output (kind='output', ref_hash expandable via `sqz expand`)
-- and session summaries (kind='session', ref_hash = session id). Lets
-- agents re-find content they have already seen instead of re-running
-- commands or re-reading files. BM25-ranked via FTS5.
CREATE VIRTUAL TABLE IF NOT EXISTS recall_index USING fts5(
    content,
    ref_hash UNINDEXED,
    kind UNINDEXED,
    created_at UNINDEXED
);

-- Read-dedup bookkeeping (opt-in via `SQZ_READ_DEDUP`). One row per
-- (session, agent, file, range) Read, holding the content hash last seen
-- for that key and whether the reply was stubbed as unchanged. Rows older
-- than seven days are deleted by the next upsert; see
-- `SessionStore::read_seen_upsert`.
CREATE TABLE IF NOT EXISTS read_seen (
    session_id TEXT NOT NULL,
    agent_id   TEXT NOT NULL,
    path       TEXT NOT NULL,
    offset_n   INTEGER NOT NULL,
    limit_n    INTEGER NOT NULL,
    sha256     TEXT NOT NULL,
    stubbed    INTEGER NOT NULL DEFAULT 0,
    seen_at    TEXT NOT NULL,
    PRIMARY KEY (session_id, agent_id, path, offset_n, limit_n)
);"#;

// ── Helpers ───────────────────────────────────────────────────────────────────

pub(crate) fn apply_schema(conn: &Connection) -> rusqlite::Result<()> {
    conn.execute_batch(SCHEMA)?;
    // Additive migration: add `original` BLOB column to cache_entries if
    // it does not yet exist. Stores the raw pre-compression bytes so
    // `sqz expand <prefix>` can return truly uncompressed content when
    // an agent cannot parse `§ref:…§` tokens (reported on-list by
    // SquireNed for GLM 5.1). `NULL` for rows written by older sqz
    // versions — `expand` treats those as "original unavailable, fall
    // back to the compressed blob" so users don't get spurious errors
    // on pre-migration data.
    //
    // Using pragma_table_info rather than a version table because the
    // rest of sqz does the same — this is the first additive migration.
    let has_original: bool = conn
        .prepare("SELECT 1 FROM pragma_table_info('cache_entries') WHERE name = 'original'")?
        .query_row([], |_| Ok(()))
        .is_ok();
    if !has_original {
        conn.execute("ALTER TABLE cache_entries ADD COLUMN original BLOB", [])?;
    }

    // Additive migration: add `project_dir` TEXT column to compression_log.
    // Enables per-project stats filtering (issue #13). NULL for rows
    // written by older sqz versions — aggregate queries treat those as
    // "unknown project".
    let has_project_dir: bool = conn
        .prepare("SELECT 1 FROM pragma_table_info('compression_log') WHERE name = 'project_dir'")?
        .query_row([], |_| Ok(()))
        .is_ok();
    if !has_project_dir {
        conn.execute("ALTER TABLE compression_log ADD COLUMN project_dir TEXT", [])?;
    }

    // Additive migration: add `cmd_full` TEXT column to compression_log.
    // `mode` is capped so an overlong caller label cannot bloat per-command
    // stats; `cmd_full` keeps the original command. NULL for rows written
    // by older sqz versions.
    let has_cmd_full: bool = conn
        .prepare("SELECT 1 FROM pragma_table_info('compression_log') WHERE name = 'cmd_full'")?
        .query_row([], |_| Ok(()))
        .is_ok();
    if !has_cmd_full {
        conn.execute("ALTER TABLE compression_log ADD COLUMN cmd_full TEXT", [])?;
    }

    // Additive migration: record the `§ref:…§` content hash for dedup and
    // slice rows so an `expand` of that ref can be attributed to a command.
    let has_content_hash: bool = conn
        .prepare(
            "SELECT 1 FROM pragma_table_info('compression_log') \
             WHERE name = 'content_hash'",
        )?
        .query_row([], |_| Ok(()))
        .is_ok();
    if !has_content_hash {
        conn.execute("ALTER TABLE compression_log ADD COLUMN content_hash TEXT", [])?;
    }

    // Additive migration: compression_log lookups filter by content hash.
    conn.execute(
        "CREATE INDEX IF NOT EXISTS idx_compression_log_content_hash \
         ON compression_log(content_hash)",
        [],
    )?;

    // Additive migration: add `pinned` flag to cache_entries. Pinned
    // entries bypass the TTL freshness check so stable wiki / knowledge
    // base content stays dedup-able forever.
    let has_pinned: bool = conn
        .prepare("SELECT 1 FROM pragma_table_info('cache_entries') WHERE name = 'pinned'")?
        .query_row([], |_| Ok(()))
        .is_ok();
    if !has_pinned {
        conn.execute(
            "ALTER TABLE cache_entries ADD COLUMN pinned INTEGER NOT NULL DEFAULT 0",
            [],
        )?;
    }

    Ok(())
}

/// Maximum display width (in chars) stored in `compression_log.mode`.
pub const MAX_MODE_LABEL_CHARS: usize = 120;

/// A label used for callers whose "command" carries no information: the
/// bare `true`/`false`/`:` shell no-ops and empty strings. Shell hooks can
/// pass those through verbatim (`SQZ_CMD` / `--cmd`), which pollutes
/// per-command stats and turns rerun-regret into noise.
pub const NOOP_LABEL: &str = "noop";

/// Map an informational-noise label to [`NOOP_LABEL`]. Every real label is
/// returned unchanged so compression behaviour and existing stats keys stay
/// byte-identical.
pub fn normalize_mode_label(label: &str) -> &str {
    let trimmed = label.trim();
    if trimmed.is_empty() || matches!(trimmed, "true" | "false" | ":") {
        NOOP_LABEL
    } else {
        label
    }
}

/// Cap a caller-supplied label for the `mode` column. Short labels are
/// returned byte-identical. Longer labels are whitespace-collapsed and
/// truncated on a char boundary to [`MAX_MODE_LABEL_CHARS`], ending in `…`.
fn cap_mode_label(label: &str) -> String {
    if label.chars().count() <= MAX_MODE_LABEL_CHARS {
        return label.to_string();
    }
    let collapsed = label.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut capped: String = collapsed.chars().take(MAX_MODE_LABEL_CHARS - 1).collect();
    capped.push('…');
    capped
}

fn open_connection(path: &Path) -> rusqlite::Result<Connection> {
    let conn = Connection::open(path)?;
    apply_schema(&conn)?;
    Ok(conn)
}

fn row_to_summary(
    id: String,
    project_dir: String,
    compressed_summary: String,
    created_at: String,
    updated_at: String,
) -> Result<SessionSummary> {
    let created_at = created_at
        .parse::<DateTime<Utc>>()
        .map_err(|e| SqzError::Other(format!("invalid created_at timestamp: {e}")))?;
    let updated_at = updated_at
        .parse::<DateTime<Utc>>()
        .map_err(|e| SqzError::Other(format!("invalid updated_at timestamp: {e}")))?;
    Ok(SessionSummary {
        id,
        project_dir: PathBuf::from(project_dir),
        compressed_summary,
        created_at,
        updated_at,
    })
}

// ── SessionStore ──────────────────────────────────────────────────────────────

/// The row [`SessionStore::read_seen_get`] returns: the content hash
/// last seen for a Read key, and whether the reply for that read was
/// stubbed as unchanged.
pub struct ReadSeenRow {
    pub sha256: String,
    pub stubbed: bool,
}

impl SessionStore {
    /// Construct a `SessionStore` from an already-open `Connection`.
    /// Intended for testing (e.g., in-memory databases).
    #[cfg(test)]
    pub(crate) fn from_connection(conn: Connection) -> Self {
        Self { db: conn }
    }

    /// Open an existing database at `path`. Returns an error if the file does
    /// not exist or cannot be opened.
    pub fn open(path: &Path) -> Result<Self> {
        let conn = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
        apply_schema(&conn)?;
        Ok(Self { db: conn })
    }

    /// Open the database at `path`, creating it if it does not exist.
    /// If the database is corrupted, a fresh database is created at the same
    /// path and a warning is logged to stderr.
    pub fn open_or_create(path: &Path) -> Result<Self> {
        match open_connection(path) {
            Ok(conn) => Ok(Self { db: conn }),
            Err(e) => {
                eprintln!(
                    "sqz warning: session store at '{}' is corrupted or inaccessible ({e}). \
                     Creating a new database. Prior session data has been lost.",
                    path.display()
                );
                // Remove the corrupted file so we can start fresh.
                if path.exists() {
                    let _ = std::fs::remove_file(path);
                }
                let conn = open_connection(path)
                    .map_err(|e2| SqzError::Other(format!("failed to create new session store: {e2}")))?;
                Ok(Self { db: conn })
            }
        }
    }

    // ── Session CRUD ──────────────────────────────────────────────────────────

    /// Persist a session. Returns the session id.
    pub fn save_session(&self, session: &SessionState) -> Result<SessionId> {
        let data = serde_json::to_vec(session)?;
        let project_dir = session.project_dir.to_string_lossy().to_string();
        let created_at = session.created_at.to_rfc3339();
        let updated_at = session.updated_at.to_rfc3339();

        self.db.execute(
            r#"INSERT INTO sessions (id, project_dir, compressed_summary, created_at, updated_at, data)
               VALUES (?1, ?2, ?3, ?4, ?5, ?6)
               ON CONFLICT(id) DO UPDATE SET
                   project_dir        = excluded.project_dir,
                   compressed_summary = excluded.compressed_summary,
                   created_at         = excluded.created_at,
                   updated_at         = excluded.updated_at,
                   data               = excluded.data"#,
            params![
                session.id,
                project_dir,
                session.compressed_summary,
                created_at,
                updated_at,
                data,
            ],
        )?;
        if !session.compressed_summary.is_empty() {
            self.recall_index_upsert(
                &session.id,
                "session",
                session.compressed_summary.as_bytes(),
            );
        }

        Ok(session.id.clone())
    }

    /// Save a lightweight session from just an id and summary for dashboard use.
    pub fn save_dashboard_session(&self, id: &str, summary: &str) -> Result<()> {
        let now = Utc::now().to_rfc3339();
        let project_dir = std::env::current_dir()
            .unwrap_or_else(|_| std::path::PathBuf::from("."))
            .to_string_lossy()
            .to_string();
        let empty_data = serde_json::to_vec(&serde_json::json!({"conversation":[]}))?;

        self.db
            .execute(
                "INSERT INTO sessions (id, project_dir, compressed_summary, created_at, updated_at, data) \
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6) \
                 ON CONFLICT(id) DO UPDATE SET \
                 compressed_summary = excluded.compressed_summary, \
                 updated_at = excluded.updated_at",
                params![id, project_dir, summary, now, now, empty_data],
            )
            .map_err(SqzError::SessionStore)?;
        Ok(())
    }

    /// Load a session by id.
    pub fn load_session(&self, id: SessionId) -> Result<SessionState> {
        let data: Vec<u8> = self.db.query_row(
            "SELECT data FROM sessions WHERE id = ?1",
            params![id],
            |row| row.get(0),
        )?;
        let session: SessionState = serde_json::from_slice(&data)?;
        Ok(session)
    }

    // ── Search ────────────────────────────────────────────────────────────────

    /// Full-text search using FTS5 (porter stemmer, ASCII tokenizer).
    pub fn search(&self, query: &str) -> Result<Vec<SessionSummary>> {
        let mut stmt = self.db.prepare(
            r#"SELECT s.id, s.project_dir, s.compressed_summary, s.created_at, s.updated_at
               FROM sessions s
               JOIN sessions_fts f ON s.rowid = f.rowid
               WHERE sessions_fts MATCH ?1
               ORDER BY rank"#,
        )?;

        let rows = stmt.query_map(params![query], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, String>(4)?,
            ))
        })?;

        let mut results = Vec::new();
        for row in rows {
            let (id, project_dir, compressed_summary, created_at, updated_at) = row?;
            results.push(row_to_summary(id, project_dir, compressed_summary, created_at, updated_at)?);
        }
        Ok(results)
    }

    /// Query sessions whose `updated_at` falls within `[from, to]`.
    pub fn search_by_date(
        &self,
        from: DateTime<Utc>,
        to: DateTime<Utc>,
    ) -> Result<Vec<SessionSummary>> {
        let mut stmt = self.db.prepare(
            r#"SELECT id, project_dir, compressed_summary, created_at, updated_at
               FROM sessions
               WHERE updated_at >= ?1 AND updated_at <= ?2
               ORDER BY updated_at DESC"#,
        )?;

        let rows = stmt.query_map(params![from.to_rfc3339(), to.to_rfc3339()], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, String>(4)?,
            ))
        })?;

        let mut results = Vec::new();
        for row in rows {
            let (id, project_dir, compressed_summary, created_at, updated_at) = row?;
            results.push(row_to_summary(id, project_dir, compressed_summary, created_at, updated_at)?);
        }
        Ok(results)
    }

    /// Return the most recently updated session, or `None` if no sessions exist.
    pub fn latest_session(&self) -> Result<Option<SessionSummary>> {
        let mut stmt = self.db.prepare(
            r#"SELECT id, project_dir, compressed_summary, created_at, updated_at
               FROM sessions
               ORDER BY updated_at DESC
               LIMIT 1"#,
        ).map_err(SqzError::SessionStore)?;

        let rows = stmt.query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, String>(4)?,
            ))
        }).map_err(SqzError::SessionStore)?;

        for row in rows {
            let (id, project_dir, compressed_summary, created_at, updated_at) =
                row.map_err(SqzError::SessionStore)?;
            return Ok(Some(row_to_summary(id, project_dir, compressed_summary, created_at, updated_at)?));
        }
        Ok(None)
    }

    /// Query sessions whose `project_dir` matches `dir` exactly.
    pub fn search_by_project(&self, dir: &Path) -> Result<Vec<SessionSummary>> {
        let dir_str = dir.to_string_lossy().to_string();
        let mut stmt = self.db.prepare(
            r#"SELECT id, project_dir, compressed_summary, created_at, updated_at
               FROM sessions
               WHERE project_dir = ?1
               ORDER BY updated_at DESC"#,
        )?;

        let rows = stmt.query_map(params![dir_str], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, String>(4)?,
            ))
        })?;

        let mut results = Vec::new();
        for row in rows {
            let (id, project_dir, compressed_summary, created_at, updated_at) = row?;
            results.push(row_to_summary(id, project_dir, compressed_summary, created_at, updated_at)?);
        }
        Ok(results)
    }

    // ── Cache entries ─────────────────────────────────────────────────────────

    /// Persist a cache entry keyed by content hash.
    ///
    /// Stores both the compressed JSON (`data`) used for dedup-hit
    /// responses AND the raw uncompressed bytes (`original`) so that
    /// `sqz expand <prefix>` can serve truly uncompressed content. See
    /// [`save_cache_entry_with_original`](Self::save_cache_entry_with_original)
    /// for the original-aware version; this convenience wrapper exists for
    /// callers that do not (yet) have the pre-compression bytes handy. Rows
    /// written through this path leave `original` as `NULL`, and `expand`
    /// will degrade to returning the compressed blob with a note.
    pub fn save_cache_entry(&self, hash: &str, compressed: &CompressedContent) -> Result<()> {
        self.save_cache_entry_with_original(hash, compressed, None)
    }

    /// Persist a cache entry with both compressed and original content.
    ///
    /// `original` must be the exact bytes that produced `compressed`, so
    /// that `expand` is a true inverse of dedup. We store the raw bytes
    /// (not the UTF-8 string) because command output may include
    /// non-UTF-8 sequences — storing the text would lose them.
    pub fn save_cache_entry_with_original(
        &self,
        hash: &str,
        compressed: &CompressedContent,
        original: Option<&[u8]>,
    ) -> Result<()> {
        let data = serde_json::to_string(compressed)?;
        let now = Utc::now().to_rfc3339();
        self.db.execute(
            r#"INSERT INTO cache_entries (hash, data, accessed_at, original)
               VALUES (?1, ?2, ?3, ?4)
               ON CONFLICT(hash) DO UPDATE
                   SET data = excluded.data,
                       accessed_at = excluded.accessed_at,
                       -- Don't overwrite a previously-stored `original`
                       -- with NULL. Older callers (that go through
                       -- save_cache_entry rather than the _with_original
                       -- variant) shouldn't erase the expand-able bytes.
                       original = COALESCE(excluded.original, original)"#,
            params![hash, data, now, original],
        )?;
        if let Some(bytes) = original {
            self.recall_index_upsert(hash, "output", bytes);
        }
        Ok(())
    }

    /// Index content for `sqz recall`. Binary content (NUL bytes) and
    /// empty content are skipped; oversized content is indexed up to a
    /// cap so one giant log can't bloat the index.
    fn recall_index_upsert(&self, ref_hash: &str, kind: &str, content: &[u8]) {
        const MAX_INDEXED_BYTES: usize = 262_144;
        if content.is_empty() || content.contains(&0) {
            return;
        }
        let text = String::from_utf8_lossy(content);
        let capped: &str = if text.len() > MAX_INDEXED_BYTES {
            let mut end = MAX_INDEXED_BYTES;
            while !text.is_char_boundary(end) {
                end -= 1;
            }
            &text[..end]
        } else {
            &text
        };
        let now = Utc::now().to_rfc3339();
        let _ = self.db.execute(
            "DELETE FROM recall_index WHERE ref_hash = ?1",
            params![ref_hash],
        );
        let _ = self.db.execute(
            "INSERT INTO recall_index (content, ref_hash, kind, created_at) VALUES (?1, ?2, ?3, ?4)",
            params![capped, ref_hash, kind, now],
        );
    }

    /// BM25-ranked full-text search over indexed content. Returns the
    /// best `limit` hits with a highlighted snippet each.
    pub fn recall_search(&self, query: &str, limit: u32) -> Result<Vec<RecallHit>> {
        let match_expr = fts_query(query);
        if match_expr.is_empty() {
            return Ok(Vec::new());
        }
        let mut stmt = self.db.prepare(
            "SELECT ref_hash, kind, snippet(recall_index, 0, '>>', '<<', ' … ', 24), created_at \
             FROM recall_index WHERE recall_index MATCH ?1 \
             ORDER BY bm25(recall_index) LIMIT ?2",
        ).map_err(SqzError::SessionStore)?;
        let rows = stmt.query_map(params![match_expr, limit], |row| {
            Ok(RecallHit {
                ref_hash: row.get(0)?,
                kind: row.get(1)?,
                snippet: row.get(2)?,
                created_at: row.get(3)?,
            })
        }).map_err(SqzError::SessionStore)?;
        let mut hits = Vec::new();
        for row in rows {
            hits.push(row.map_err(SqzError::SessionStore)?);
        }
        Ok(hits)
    }

    /// First and last compression timestamps (RFC 3339), or `None` when
    /// nothing has been logged yet.
    pub fn compression_period(&self) -> Result<Option<(String, String)>> {
        let row: Option<(Option<String>, Option<String>)> = self
            .db
            .query_row(
                "SELECT MIN(created_at), MAX(created_at) FROM compression_log",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .ok();
        Ok(match row {
            Some((Some(a), Some(b))) => Some((a, b)),
            _ => None,
        })
    }

    /// Retrieve the stored original bytes for a cached hash, if the
    /// caller populated them via `save_cache_entry_with_original`.
    ///
    /// Returns `Ok(None)` for missing entries AND for entries that were
    /// saved by an older call site that did not pass `original`. The
    /// caller should fall back to the compressed blob in the latter case
    /// and surface a note to the user so they know this specific entry
    /// wasn't round-trippable.
    pub fn get_cache_entry_original(&self, hash: &str) -> Result<Option<Vec<u8>>> {
        let result: rusqlite::Result<Option<Vec<u8>>> = self.db.query_row(
            "SELECT original FROM cache_entries WHERE hash = ?1",
            params![hash],
            |row| row.get(0),
        );
        match result {
            Ok(v) => Ok(v),
            Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
            Err(e) => Err(SqzError::SessionStore(e)),
        }
    }

    /// Most recently accessed entries that still hold their original bytes
    /// and are at least `min_len` bytes long, newest first. Candidates for
    /// slice matching: a ranged re-read can only be a slice of something
    /// larger than itself.
    pub fn recent_originals(&self, min_len: usize, limit: usize) -> Result<Vec<SliceCandidate>> {
        let mut stmt = self.db.prepare(
            "SELECT hash, original, data FROM cache_entries \
             WHERE original IS NOT NULL AND length(original) > ?1 \
             ORDER BY accessed_at DESC LIMIT ?2",
        )?;
        let rows = stmt.query_map(params![min_len as i64, limit as i64], |row| {
            Ok(SliceCandidate {
                hash: row.get(0)?,
                original: row.get(1)?,
                data_json: row.get(2)?,
            })
        })?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    /// Delete a cache entry by content hash.
    pub fn delete_cache_entry(&self, hash: &str) -> Result<()> {
        self.db.execute(
            "DELETE FROM cache_entries WHERE hash = ?1",
            params![hash],
        )?;
        let _ = self.db.execute(
            "DELETE FROM recall_index WHERE ref_hash = ?1",
            params![hash],
        );
        Ok(())
    }

    /// Return all cache entries ordered by `accessed_at` ASC (oldest first),
    /// as `(hash, size_bytes)` pairs where `size_bytes` is the total stored
    /// size of the row: the byte length of the stored JSON `data` plus the
    /// byte length of the raw `original` blob when present. Both columns are
    /// real on-disk payload, so reporting only `length(data)` understated a
    /// typical cache by roughly half.
    pub fn list_cache_entries_lru(&self) -> Result<Vec<(String, u64)>> {
        let mut stmt = self.db.prepare(
            "SELECT hash, length(data) + COALESCE(length(original), 0) \
             FROM cache_entries ORDER BY accessed_at ASC",
        )?;
        let rows = stmt.query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
        })?;
        let mut entries = Vec::new();
        for row in rows {
            let (hash, size) = row?;
            entries.push((hash, size as u64));
        }
        Ok(entries)
    }

    /// Return the same `(hash, size_bytes)` pairs as
    /// [`list_cache_entries_lru`](Self::list_cache_entries_lru), but only for
    /// entries that are eligible for eviction (i.e. not pinned), oldest
    /// accessed first. Pinned entries are exempt from the cache budget and
    /// must never be deleted by LRU eviction.
    pub fn list_evictable_cache_entries_lru(&self) -> Result<Vec<(String, u64)>> {
        let mut stmt = self.db.prepare(
            "SELECT hash, length(data) + COALESCE(length(original), 0) \
             FROM cache_entries WHERE pinned = 0 ORDER BY accessed_at ASC",
        )?;
        let rows = stmt.query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
        })?;
        let mut entries = Vec::new();
        for row in rows {
            let (hash, size) = row?;
            entries.push((hash, size as u64));
        }
        Ok(entries)
    }

    /// Retrieve a cache entry by content hash, updating `accessed_at`.
    pub fn get_cache_entry(&self, hash: &str) -> Result<Option<CompressedContent>> {
        let result: rusqlite::Result<String> = self.db.query_row(
            "SELECT data FROM cache_entries WHERE hash = ?1",
            params![hash],
            |row| row.get(0),
        );

        match result {
            Ok(data) => {
                // Touch accessed_at for LRU tracking.
                let now = Utc::now().to_rfc3339();
                let _ = self.db.execute(
                    "UPDATE cache_entries SET accessed_at = ?1 WHERE hash = ?2",
                    params![now, hash],
                );
                let entry: CompressedContent = serde_json::from_str(&data)?;
                Ok(Some(entry))
            }
            Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
            Err(e) => Err(SqzError::SessionStore(e)),
        }
    }

    /// Look up a cache entry by a **prefix** of the content hash.
    ///
    /// The inline dedup refs we hand to the LLM carry only the first 16
    /// hex chars of the SHA-256 (`§ref:<16-hex>§`), so when an agent runs
    /// `sqz expand <prefix>` we need to resolve those 16 chars back to the
    /// full 64-char key. Uses `LIKE 'prefix%'` with an index-friendly
    /// anchored pattern so the query stays O(log n) on the primary key.
    ///
    /// Returns `Ok(Some((full_hash, entry)))` on unique match.
    /// Returns `Ok(None)` if no entries match.
    /// Returns `Err(_)` if the prefix is ambiguous (2+ matches) — the
    /// caller should tell the user to use a longer prefix. 16-hex
    /// collisions are astronomically unlikely (one in 2^64) but we
    /// refuse to guess rather than quietly serve a surprise file.
    ///
    /// The prefix is validated as lowercase hex. Non-hex input returns
    /// `None` without touching the database — this is how we handle the
    /// common user-error case of pasting the ref with the `§` markers
    /// still attached (they get rejected before we query SQLite).
    pub fn get_cache_entry_by_prefix(
        &self,
        prefix: &str,
    ) -> Result<Option<(String, CompressedContent)>> {
        // Reject anything that isn't pure lowercase hex. The inline refs
        // we emit are always lowercase so there's no reason to case-fold
        // here; accidentally matching uppercase input would also match
        // unrelated entries if someone hand-crafted a collision.
        if prefix.is_empty() || !prefix.chars().all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase()) {
            return Ok(None);
        }
        let pattern = format!("{prefix}%");
        let mut stmt = self
            .db
            .prepare("SELECT hash, data FROM cache_entries WHERE hash LIKE ?1 LIMIT 2")?;
        let mut rows = stmt.query(params![pattern])?;

        let first = match rows.next()? {
            Some(r) => {
                let hash: String = r.get(0)?;
                let data: String = r.get(1)?;
                (hash, data)
            }
            None => return Ok(None),
        };

        // Two or more hits — refuse. Prefix ambiguity is user-recoverable:
        // rerun with a longer prefix. Matching one arbitrarily would be
        // a silent data surprise.
        if rows.next()?.is_some() {
            return Err(SqzError::Other(format!(
                "cache: prefix '{prefix}' matches multiple entries — use a longer prefix"
            )));
        }
        drop(rows);
        drop(stmt);

        // Touch accessed_at for LRU tracking — symmetric with get_cache_entry.
        let now = Utc::now().to_rfc3339();
        let _ = self.db.execute(
            "UPDATE cache_entries SET accessed_at = ?1 WHERE hash = ?2",
            params![now, first.0],
        );
        let entry: CompressedContent = serde_json::from_str(&first.1)?;
        Ok(Some((first.0, entry)))
    }

    /// Read the `accessed_at` timestamp for a cached hash without updating
    /// it. Returns `None` if the hash is not cached.
    ///
    /// Used by the dedup freshness check: if `accessed_at` is recent, the
    /// LLM likely still has the original content in its context window, so
    /// returning a ref is safe. If it's old, re-send the full content.
    pub fn get_cache_entry_accessed_at(&self, hash: &str) -> Result<Option<DateTime<Utc>>> {
        let result: rusqlite::Result<String> = self.db.query_row(
            "SELECT accessed_at FROM cache_entries WHERE hash = ?1",
            params![hash],
            |row| row.get(0),
        );
        match result {
            Ok(s) => {
                let ts = s
                    .parse::<DateTime<Utc>>()
                    .map_err(|e| SqzError::Other(format!("invalid accessed_at: {e}")))?;
                Ok(Some(ts))
            }
            Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
            Err(e) => Err(SqzError::SessionStore(e)),
        }
    }

    /// Check if a cache entry exists without updating `accessed_at`.
    pub fn cache_entry_exists(&self, hash: &str) -> Result<bool> {
        let result: rusqlite::Result<i64> = self.db.query_row(
            "SELECT 1 FROM cache_entries WHERE hash = ?1",
            params![hash],
            |row| row.get(0),
        );
        match result {
            Ok(_) => Ok(true),
            Err(rusqlite::Error::QueryReturnedNoRows) => Ok(false),
            Err(e) => Err(SqzError::SessionStore(e)),
        }
    }

    /// Update `accessed_at` for a cached hash to the current time. Called by
    /// the cache manager when a ref is served so the next staleness check
    /// sees the recent send.
    pub fn touch_cache_entry(&self, hash: &str) -> Result<()> {
        let now = Utc::now().to_rfc3339();
        self.db.execute(
            "UPDATE cache_entries SET accessed_at = ?1 WHERE hash = ?2",
            params![now, hash],
        )?;
        Ok(())
    }

    /// Resolve a hash prefix (or full hash) to the unique full hash of
    /// the matching cache entry. Returns `Ok(None)` for non-existent
    /// entries. Returns an error if the prefix is ambiguous (matches
    /// more than one entry) so the caller can ask for a longer prefix.
    /// Does not touch `accessed_at`.
    pub fn resolve_cache_hash_by_prefix(&self, prefix: &str) -> Result<Option<String>> {
        if prefix.is_empty()
            || !prefix
                .chars()
                .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase())
        {
            return Ok(None);
        }
        let pattern = format!("{prefix}%");
        let mut stmt = self
            .db
            .prepare("SELECT hash FROM cache_entries WHERE hash LIKE ?1 LIMIT 2")?;
        let mut rows = stmt.query(params![pattern])?;
        let first: Option<String> = match rows.next()? {
            Some(r) => Some(r.get(0)?),
            None => None,
        };
        if rows.next()?.is_some() {
            return Err(SqzError::Other(format!(
                "cache: prefix '{prefix}' matches multiple entries — use a longer prefix"
            )));
        }
        Ok(first)
    }

    /// Mark a cache entry as pinned so it bypasses the TTL freshness
    /// check. Returns `Ok(true)` if a row was updated, `Ok(false)` if the
    /// hash is not in the cache.
    pub fn pin_cache_entry(&self, hash: &str) -> Result<bool> {
        let n = self.db.execute(
            "UPDATE cache_entries SET pinned = 1 WHERE hash = ?1",
            params![hash],
        )?;
        Ok(n > 0)
    }

    /// Unpin a cache entry so it returns to normal TTL-based freshness.
    /// Returns `Ok(true)` if a row was updated, `Ok(false)` otherwise.
    pub fn unpin_cache_entry(&self, hash: &str) -> Result<bool> {
        let n = self.db.execute(
            "UPDATE cache_entries SET pinned = 0 WHERE hash = ?1",
            params![hash],
        )?;
        Ok(n > 0)
    }

    /// Unpin every cache entry. Returns the count of rows that were
    /// previously pinned.
    pub fn unpin_all_cache_entries(&self) -> Result<usize> {
        let n = self
            .db
            .execute("UPDATE cache_entries SET pinned = 0 WHERE pinned = 1", [])?;
        Ok(n)
    }

    /// Whether the given hash is pinned. Returns `false` for unpinned
    /// entries AND for hashes not in the cache.
    pub fn is_cache_entry_pinned(&self, hash: &str) -> Result<bool> {
        let result: rusqlite::Result<i64> = self.db.query_row(
            "SELECT pinned FROM cache_entries WHERE hash = ?1",
            params![hash],
            |row| row.get(0),
        );
        match result {
            Ok(v) => Ok(v != 0),
            Err(rusqlite::Error::QueryReturnedNoRows) => Ok(false),
            Err(e) => Err(SqzError::SessionStore(e)),
        }
    }

    /// List every pinned cache entry. Returns `(hash, accessed_at, size_bytes)`
    /// tuples so the CLI can render a useful table. `size_bytes` covers both
    /// stored columns (`data` plus `original`) so it matches the cache-size
    /// accounting used by `sqz stats`.
    pub fn list_pinned_cache_entries(
        &self,
    ) -> Result<Vec<(String, DateTime<Utc>, u64)>> {
        let mut stmt = self
            .db
            .prepare(
                "SELECT hash, accessed_at, \
                 length(data) + COALESCE(length(original), 0) FROM cache_entries \
                 WHERE pinned = 1 ORDER BY accessed_at DESC",
            )
            .map_err(SqzError::SessionStore)?;
        let rows = stmt
            .query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, i64>(2)? as u64,
                ))
            })
            .map_err(SqzError::SessionStore)?;
        let mut out = Vec::new();
        for row in rows {
            let (hash, accessed_at_str, size) = row?;
            let accessed_at = accessed_at_str.parse::<DateTime<Utc>>().map_err(|e| {
                SqzError::Other(format!("invalid accessed_at on pinned entry: {e}"))
            })?;
            out.push((hash, accessed_at, size));
        }
        Ok(out)
    }

    /// Set a metadata key/value. Persists across sqz process boundaries
    /// (each shell-hook invocation is a short-lived process).
    pub fn set_metadata(&self, key: &str, value: &str) -> Result<()> {
        self.db.execute(
            "INSERT INTO metadata (key, value) VALUES (?1, ?2)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            params![key, value],
        )?;
        Ok(())
    }

    /// Get a metadata value. Returns `None` if the key has never been set.
    pub fn get_metadata(&self, key: &str) -> Result<Option<String>> {
        let result: rusqlite::Result<String> = self.db.query_row(
            "SELECT value FROM metadata WHERE key = ?1",
            params![key],
            |row| row.get(0),
        );
        match result {
            Ok(v) => Ok(Some(v)),
            Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
            Err(e) => Err(SqzError::SessionStore(e)),
        }
    }

    /// Log a compression event for cumulative stats tracking.
    pub fn log_compression(
        &self,
        tokens_original: u32,
        tokens_compressed: u32,
        stages: &[String],
        mode: &str,
    ) -> Result<()> {
        self.log_compression_with_project(tokens_original, tokens_compressed, stages, mode, None)
    }

    /// Log a compression event tagged with a project directory.
    pub fn log_compression_with_project(
        &self,
        tokens_original: u32,
        tokens_compressed: u32,
        stages: &[String],
        mode: &str,
        project_dir: Option<&str>,
    ) -> Result<()> {
        // Delegate to the new hashed version for content hash tracking
        self.log_compression_hashed(
            tokens_original,
            tokens_compressed,
            stages,
            mode,
            project_dir,
            None,
        )
    }

    /// Like [`Self::log_compression_with_project`], but also records the
    /// content hash when the row came from a cache hit, so an `expand` of
    /// that ref can be attributed to a command.
    pub fn log_compression_hashed(
        &self,
        tokens_original: u32,
        tokens_compressed: u32,
        stages: &[String],
        mode: &str,
        project_dir: Option<&str>,
        content_hash: Option<&str>,
    ) -> Result<()> {
        let now = Utc::now().to_rfc3339();
        let stages_str = stages.join(",");
        // Keep the full original label for debugging, but normalize the
        // noise labels and cap the display/grouping column.
        let cmd_full = mode;
        let mode = normalize_mode_label(mode);
        let mode = cap_mode_label(mode);
        self.db.execute(
            "INSERT INTO compression_log (tokens_original, tokens_compressed, stages_applied, \
             mode, created_at, project_dir, cmd_full, content_hash) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            params![
                tokens_original,
                tokens_compressed,
                stages_str,
                mode,
                now,
                project_dir,
                cmd_full,
                content_hash,
            ],
        ).map_err(SqzError::SessionStore)?;
        Ok(())
    }

    /// Command label of the most recent compression row that served
    /// `hash` (full SHA-256 or a unique prefix). `None` when unknown.
    pub fn command_for_hash(&self, hash: &str) -> Result<Option<String>> {
        if hash.is_empty() {
            return Ok(None);
        }
        // Hashes are stored as lowercase hex ({:x}), so a caller-supplied
        // uppercase prefix has to be folded before the range comparison.
        let lower = hash.to_ascii_lowercase();
        let mut stmt = self.db.prepare(
            "SELECT cmd_full FROM compression_log \
             WHERE content_hash >= ?1 AND content_hash < ?1 || char(0xFF) \
             AND cmd_full IS NOT NULL \
             ORDER BY id DESC LIMIT 1",
        )?;
        match stmt.query_row(params![lower], |row| row.get::<_, String>(0)) {
            Ok(cmd) => Ok(Some(cmd)),
            Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
            Err(e) => Err(SqzError::SessionStore(e)),
        }
    }

    /// Log a compression-regret signal. `kind` is `"rerun"` (byte-identical
    /// output re-produced within the regret window) or `"expand"` (a
    /// `§ref:…§` token expanded back to original bytes). `gap_secs` is the
    /// time since the content was last seen; 0.0 when unknown.
    pub fn log_regret(&self, kind: &str, cmd: &str, hash: &str, gap_secs: f64) -> Result<()> {
        let now = Utc::now().to_rfc3339();
        self.db.execute(
            "INSERT INTO regret_log (kind, cmd, hash, gap_secs, created_at) VALUES (?1, ?2, ?3, ?4, ?5)",
            params![kind, cmd, hash, gap_secs, now],
        ).map_err(SqzError::SessionStore)?;
        Ok(())
    }

    /// Like [`log_regret`](Self::log_regret), but skips the insert when an
    /// identical `(kind, cmd, hash)` row was already written within
    /// `dedupe_secs`. Repeated reruns of the same content in a tight loop
    /// describe one regret, not N.
    pub fn log_regret_deduped(
        &self,
        kind: &str,
        cmd: &str,
        hash: &str,
        gap_secs: f64,
        dedupe_secs: f64,
    ) -> Result<()> {
        let cutoff = (Utc::now()
            - chrono::Duration::milliseconds((dedupe_secs * 1000.0) as i64))
        .to_rfc3339();
        let exists = self
            .db
            .prepare(
                "SELECT 1 FROM regret_log WHERE kind = ?1 AND cmd = ?2 AND hash = ?3 AND created_at >= ?4 LIMIT 1",
            )?
            .query_row(params![kind, cmd, hash, cutoff], |_| Ok(()))
            .is_ok();
        if exists {
            return Ok(());
        }
        self.log_regret(kind, cmd, hash, gap_secs)
    }

    /// Aggregate regret counts for `sqz stats`.
    pub fn regret_stats(&self) -> Result<RegretStats> {
        let mut stmt = self.db.prepare(
            "SELECT \
               COALESCE(SUM(CASE WHEN kind = 'rerun' THEN 1 ELSE 0 END), 0), \
               COALESCE(SUM(CASE WHEN kind = 'expand' THEN 1 ELSE 0 END), 0), \
               COALESCE(AVG(CASE WHEN kind = 'rerun' THEN gap_secs END), 0.0) \
             FROM regret_log",
        ).map_err(SqzError::SessionStore)?;
        let stats = stmt.query_row([], |row| {
            Ok(RegretStats {
                reruns: row.get::<_, u32>(0)?,
                expands: row.get::<_, u32>(1)?,
                avg_rerun_gap_secs: row.get::<_, f64>(2)?,
            })
        }).map_err(SqzError::SessionStore)?;
        Ok(stats)
    }

    /// Command families where compression is barely helping: meaningful
    /// volume, under 25% reduction, ranked by tokens that still reached
    /// the model. This is the formatter backlog, computed from real
    /// history instead of guesses. Dedup rows are excluded (a ref is
    /// already the best possible outcome).
    pub fn formatter_gaps(&self, days: u32, limit: u32) -> Result<Vec<CommandStats>> {
        let offset = format!("-{days} days");
        let mut stmt = self.db.prepare(
            "SELECT mode, COUNT(*), SUM(tokens_original), SUM(tokens_compressed) \
             FROM compression_log \
             WHERE created_at >= date('now', ?1) AND mode NOT IN ('dedup', 'slice') \
             GROUP BY mode \
             HAVING SUM(tokens_original) >= 500 \
                AND (SUM(tokens_original) - SUM(tokens_compressed)) * 100.0 \
                    / SUM(tokens_original) < 25.0 \
             ORDER BY SUM(tokens_compressed) DESC \
             LIMIT ?2",
        ).map_err(SqzError::SessionStore)?;
        let rows = stmt.query_map(params![offset, limit], |row| {
            let tokens_in: u64 = row.get(2)?;
            let tokens_out: u64 = row.get(3)?;
            Ok(CommandStats {
                command: row.get(0)?,
                invocations: row.get(1)?,
                tokens_in,
                tokens_out,
                tokens_saved: tokens_in.saturating_sub(tokens_out),
            })
        }).map_err(SqzError::SessionStore)?;
        let mut results = Vec::new();
        for row in rows {
            results.push(row.map_err(SqzError::SessionStore)?);
        }
        Ok(results)
    }

    /// Rerun-regret counts grouped by command, most regretted first.
    pub fn regret_by_command(&self, limit: u32) -> Result<Vec<(String, u32)>> {
        let mut stmt = self.db.prepare(
            "SELECT cmd, COUNT(*) FROM regret_log \
             WHERE kind = 'rerun' AND cmd != '' \
             GROUP BY cmd ORDER BY COUNT(*) DESC LIMIT ?1",
        ).map_err(SqzError::SessionStore)?;
        let rows = stmt.query_map(params![limit], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, u32>(1)?))
        }).map_err(SqzError::SessionStore)?;
        let mut results = Vec::new();
        for row in rows {
            results.push(row.map_err(SqzError::SessionStore)?);
        }
        Ok(results)
    }

    /// Get cumulative compression stats from the log.
    pub fn compression_stats(&self) -> Result<CompressionStats> {
        let mut stmt = self.db.prepare(
            "SELECT COUNT(*), COALESCE(SUM(tokens_original), 0), COALESCE(SUM(tokens_compressed), 0) FROM compression_log",
        ).map_err(SqzError::SessionStore)?;

        let stats = stmt.query_row([], |row| {
            Ok(CompressionStats {
                total_compressions: row.get::<_, u32>(0)?,
                total_tokens_in: row.get::<_, u64>(1)?,
                total_tokens_out: row.get::<_, u64>(2)?,
            })
        }).map_err(SqzError::SessionStore)?;

        Ok(stats)
    }

    /// Rows from the MCP read tools that record their output as larger
    /// than their input. Those tools serve content verbatim, so this can't
    /// be real: sqz-mcp before 1.8.0 counted the input with chars/4 and the
    /// output with the BPE tokenizer. The output count is the accurate one.
    /// Returns (rows, tokens by which they understate the saved total).
    pub fn inflated_rows(&self) -> Result<(u32, u64)> {
        let sql = format!(
            "SELECT COUNT(*), COALESCE(SUM(tokens_compressed - tokens_original), 0) \
             FROM compression_log WHERE {INFLATED_ROW_FILTER}"
        );
        let (count, inflation): (u32, i64) = self
            .db
            .query_row(&sql, [], |row| Ok((row.get(0)?, row.get(1)?)))
            .map_err(SqzError::SessionStore)?;
        Ok((count, inflation.max(0) as u64))
    }

    /// Write a consistent copy of the database to `dest`. Unlike copying the
    /// file, this includes transactions still sitting in the WAL. Fails if
    /// `dest` already exists.
    pub fn backup_to(&self, dest: &Path) -> Result<()> {
        self.db
            .execute("VACUUM INTO ?1", params![dest.to_string_lossy()])
            .map_err(SqzError::SessionStore)?;
        Ok(())
    }

    /// Correct the rows [`inflated_rows`](Self::inflated_rows) reports, in
    /// place: raise the input count to the output count. The call keeps its
    /// real volume and is recorded as saving nothing, which is what a
    /// verbatim read saves.
    /// Returns the number of rows changed.
    pub fn clamp_inflated_rows(&self) -> Result<usize> {
        let sql = format!(
            "UPDATE compression_log SET tokens_original = tokens_compressed \
             WHERE {INFLATED_ROW_FILTER}"
        );
        self.db.execute(&sql, []).map_err(SqzError::SessionStore)
    }

    /// Get daily compression gains for the last N days.
    pub fn daily_gains(&self, days: u32) -> Result<Vec<DailyGain>> {
        let mut stmt = self.db.prepare(
            "SELECT date(created_at) as d, COUNT(*), SUM(tokens_original), SUM(tokens_compressed) \
             FROM compression_log \
             WHERE created_at >= date('now', ?1) \
             GROUP BY d ORDER BY d",
        ).map_err(SqzError::SessionStore)?;

        let offset = format!("-{days} days");
        let rows = stmt.query_map(params![offset], |row| {
            let tokens_in: u64 = row.get(2)?;
            let tokens_out: u64 = row.get(3)?;
            Ok(DailyGain {
                date: row.get(0)?,
                compressions: row.get(1)?,
                tokens_in,
                tokens_saved: tokens_in.saturating_sub(tokens_out),
            })
        }).map_err(SqzError::SessionStore)?;

        let mut gains = Vec::new();
        for row in rows {
            gains.push(row.map_err(SqzError::SessionStore)?);
        }
        Ok(gains)
    }

    /// Get cumulative compression stats for a specific project directory.
    pub fn compression_stats_for_project(&self, project_dir: &str) -> Result<CompressionStats> {
        let mut stmt = self.db.prepare(
            "SELECT COUNT(*), COALESCE(SUM(tokens_original), 0), COALESCE(SUM(tokens_compressed), 0) \
             FROM compression_log WHERE project_dir = ?1",
        ).map_err(SqzError::SessionStore)?;

        let stats = stmt.query_row(params![project_dir], |row| {
            Ok(CompressionStats {
                total_compressions: row.get::<_, u32>(0)?,
                total_tokens_in: row.get::<_, u64>(1)?,
                total_tokens_out: row.get::<_, u64>(2)?,
            })
        }).map_err(SqzError::SessionStore)?;

        Ok(stats)
    }

    /// Get daily compression gains for a specific project directory.
    pub fn daily_gains_for_project(&self, days: u32, project_dir: &str) -> Result<Vec<DailyGain>> {
        let mut stmt = self.db.prepare(
            "SELECT date(created_at) as d, COUNT(*), SUM(tokens_original), SUM(tokens_compressed) \
             FROM compression_log \
             WHERE created_at >= date('now', ?1) AND project_dir = ?2 \
             GROUP BY d ORDER BY d",
        ).map_err(SqzError::SessionStore)?;

        let offset = format!("-{days} days");
        let rows = stmt.query_map(params![offset, project_dir], |row| {
            let tokens_in: u64 = row.get(2)?;
            let tokens_out: u64 = row.get(3)?;
            Ok(DailyGain {
                date: row.get(0)?,
                compressions: row.get(1)?,
                tokens_in,
                tokens_saved: tokens_in.saturating_sub(tokens_out),
            })
        }).map_err(SqzError::SessionStore)?;

        let mut gains = Vec::new();
        for row in rows {
            gains.push(row.map_err(SqzError::SessionStore)?);
        }
        Ok(gains)
    }

    /// List distinct project directories that have compression data.
    pub fn list_projects(&self) -> Result<Vec<(String, u32, u64)>> {
        let mut stmt = self.db.prepare(
            "SELECT project_dir, COUNT(*), COALESCE(SUM(tokens_original) - SUM(tokens_compressed), 0) \
             FROM compression_log \
             WHERE project_dir IS NOT NULL \
             GROUP BY project_dir \
             ORDER BY COUNT(*) DESC",
        ).map_err(SqzError::SessionStore)?;

        let rows = stmt.query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, u32>(1)?,
                row.get::<_, i64>(2)?.max(0) as u64,
            ))
        }).map_err(SqzError::SessionStore)?;

        let mut projects = Vec::new();
        for row in rows {
            projects.push(row.map_err(SqzError::SessionStore)?);
        }
        Ok(projects)
    }

    /// Per-command breakdown of token usage. Returns top N commands by
    /// total tokens consumed, with compression stats for each.
    /// Used by `sqz stats --breakdown` to show where tokens are going.
    pub fn command_breakdown(&self, limit: u32) -> Result<Vec<CommandStats>> {
        let mut stmt = self.db.prepare(
            "SELECT mode, COUNT(*), SUM(tokens_original), SUM(tokens_compressed) \
             FROM compression_log \
             GROUP BY mode \
             ORDER BY SUM(tokens_original) DESC \
             LIMIT ?1",
        ).map_err(SqzError::SessionStore)?;

        let rows = stmt.query_map(params![limit], |row| {
            let tokens_in: u64 = row.get(2)?;
            let tokens_out: u64 = row.get(3)?;
            Ok(CommandStats {
                command: row.get(0)?,
                invocations: row.get(1)?,
                tokens_in,
                tokens_out,
                tokens_saved: tokens_in.saturating_sub(tokens_out),
            })
        }).map_err(SqzError::SessionStore)?;

        let mut results = Vec::new();
        for row in rows {
            results.push(row.map_err(SqzError::SessionStore)?);
        }
        Ok(results)
    }

    /// Per-command breakdown filtered to a specific project.
    pub fn command_breakdown_for_project(&self, limit: u32, project_dir: &str) -> Result<Vec<CommandStats>> {
        let mut stmt = self.db.prepare(
            "SELECT mode, COUNT(*), SUM(tokens_original), SUM(tokens_compressed) \
             FROM compression_log \
             WHERE project_dir = ?1 \
             GROUP BY mode \
             ORDER BY SUM(tokens_original) DESC \
             LIMIT ?2",
        ).map_err(SqzError::SessionStore)?;

        let rows = stmt.query_map(params![project_dir, limit], |row| {
            let tokens_in: u64 = row.get(2)?;
            let tokens_out: u64 = row.get(3)?;
            Ok(CommandStats {
                command: row.get(0)?,
                invocations: row.get(1)?,
                tokens_in,
                tokens_out,
                tokens_saved: tokens_in.saturating_sub(tokens_out),
            })
        }).map_err(SqzError::SessionStore)?;

        let mut results = Vec::new();
        for row in rows {
            results.push(row.map_err(SqzError::SessionStore)?);
        }
        Ok(results)
    }

    /// Get the total tokens injected in the current session (since last
    /// compaction or start). Used by the adaptive pressure system to
    /// decide whether to escalate compression intensity.
    pub fn session_pressure(&self, since_minutes: u32) -> Result<u64> {
        // `julianday` on both sides, not a string comparison: `created_at` is
        // RFC 3339 ("2026-11-16T02:55:25.378324+00:00") and `datetime('now')`
        // returns "2026-11-16 02:25:54". The `T` sorts above the space, so a
        // string compare counted every row from the same calendar day and the
        // window silently became "since midnight UTC".
        let mut stmt = self.db.prepare(
            "SELECT COALESCE(SUM(tokens_compressed), 0) \
             FROM compression_log \
             WHERE julianday(created_at) >= julianday('now', ?1)",
        ).map_err(SqzError::SessionStore)?;

        let offset = format!("-{since_minutes} minutes");
        let total: u64 = stmt.query_row(params![offset], |row| {
            row.get(0)
        }).map_err(SqzError::SessionStore)?;

        Ok(total)
    }

    // ── Known files (persistent cross-command context tracking) ───────────

    /// Record a file path as "known" (its content is in the dedup cache).
    /// Used by cross-command context refs to annotate error messages.
    pub fn add_known_file(&self, path: &str) -> Result<()> {
        let now = Utc::now().to_rfc3339();
        self.db.execute(
            "INSERT OR REPLACE INTO known_files (path, added_at) VALUES (?1, ?2)",
            params![path, now],
        ).map_err(SqzError::SessionStore)?;
        Ok(())
    }

    /// Load all known file paths from the persistent store.
    pub fn known_files(&self) -> Result<Vec<String>> {
        let mut stmt = self.db.prepare(
            "SELECT path FROM known_files ORDER BY added_at DESC",
        ).map_err(SqzError::SessionStore)?;

        let rows = stmt.query_map([], |row| {
            row.get::<_, String>(0)
        }).map_err(SqzError::SessionStore)?;

        let mut files = Vec::new();
        for row in rows {
            files.push(row.map_err(SqzError::SessionStore)?);
        }
        Ok(files)
    }
    /// Clear all known files (e.g. on session reset).
    pub fn clear_known_files(&self) -> Result<()> {
        self.db
            .execute("DELETE FROM known_files", [])
            .map_err(SqzError::SessionStore)?;
        Ok(())
    }

    /// Number of entries currently in the dedup cache.
    pub fn cache_entry_count(&self) -> Result<u64> {
        self.db.query_row(
            "SELECT COUNT(*) FROM cache_entries", [],
            |row| row.get(0),
        ).map_err(SqzError::SessionStore)
    }

    /// Increment the cache-hit counter (persisted in metadata).
    pub fn record_cache_hit(&self) -> Result<()> {
        let count: u64 = self.db.query_row(
            "SELECT value FROM metadata WHERE key = 'cache_hits'", [],
            |row| row.get::<_, String>(0).map(|s| s.parse::<u64>().unwrap_or(0)),
        ).unwrap_or(0);
        let new = count + 1;
        self.db.execute(
            "INSERT OR REPLACE INTO metadata (key, value) VALUES ('cache_hits', ?1)",
            params![new.to_string()],
        )?;
        Ok(())
    }

    /// Increment the cache-miss counter (persisted in metadata).
    pub fn record_cache_miss(&self) -> Result<()> {
        let count: u64 = self.db.query_row(
            "SELECT value FROM metadata WHERE key = 'cache_misses'", [],
            |row| row.get::<_, String>(0).map(|s| s.parse::<u64>().unwrap_or(0)),
        ).unwrap_or(0);
        let new = count + 1;
        self.db.execute(
            "INSERT OR REPLACE INTO metadata (key, value) VALUES ('cache_misses', ?1)",
            params![new.to_string()],
        )?;
        Ok(())
    }

    /// Return (cache_hits, cache_misses) from metadata counters.
    pub fn cache_hit_miss_counts(&self) -> Result<(u64, u64)> {
        let hits: u64 = self.db.query_row(
            "SELECT value FROM metadata WHERE key = 'cache_hits'", [],
            |row| row.get::<_, String>(0).map(|s| s.parse::<u64>().unwrap_or(0)),
        ).unwrap_or(0);
        let misses: u64 = self.db.query_row(
            "SELECT value FROM metadata WHERE key = 'cache_misses'", [],
            |row| row.get::<_, String>(0).map(|s| s.parse::<u64>().unwrap_or(0)),
        ).unwrap_or(0);
        Ok((hits, misses))
    }

    /// Clear the dedup cache. After this, all future reads will be treated
    /// as cache misses and compressed fresh. Does NOT clear compression
    /// stats or session history.
    pub fn clear_cache(&self) -> Result<u64> {
        let count: u64 = self.db.query_row(
            "SELECT COUNT(*) FROM cache_entries", [],
            |row| row.get(0),
        ).unwrap_or(0);
        self.db.execute("DELETE FROM cache_entries", [])
            .map_err(SqzError::SessionStore)?;
        let _ = self.db.execute(
            "DELETE FROM recall_index WHERE kind = 'output'", [],
        );
        // Also clear the compaction marker so freshness checks don't
        // reference timestamps from the deleted entries.
        let _ = self.db.execute(
            "DELETE FROM metadata WHERE key = 'last_compaction_at'", [],
        );
        Ok(count)
    }

    /// Hashes of the cache entries whose original bytes `matches` flags.
    pub fn cache_hashes_where(&self, matches: impl Fn(&[u8]) -> bool) -> Result<Vec<String>> {
        let mut stmt = self.db.prepare("SELECT hash, original FROM cache_entries WHERE original IS NOT NULL")?;
        let mut rows = stmt.query([])?;
        let mut hashes = Vec::new();
        while let Some(row) = rows.next()? {
            let original: Vec<u8> = row.get(1)?;
            if matches(&original) {
                hashes.push(row.get(0)?);
            }
        }
        Ok(hashes)
    }

    /// Delete the given cache entries, then rebuild the recall index and
    /// the file so their bytes leave the disk, not just the tables.
    pub fn purge_cache_entries(&self, hashes: &[String]) -> Result<()> {
        for hash in hashes {
            self.delete_cache_entry(hash)?;
        }
        self.db
            .execute("INSERT INTO recall_index(recall_index) VALUES('optimize')", [])
            .map_err(SqzError::SessionStore)?;
        self.db.execute("VACUUM", []).map_err(SqzError::SessionStore)?;
        self.db
            .query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |_| Ok(()))
            .map_err(SqzError::SessionStore)?;
        Ok(())
    }

    /// Clear compression stats (the `compression_log` table). After this,
    /// `sqz stats` and `sqz gain` will show zero until new compressions
    /// happen.
    pub fn clear_stats(&self) -> Result<u64> {
        let count: u64 = self.db.query_row(
            "SELECT COUNT(*) FROM compression_log", [],
            |row| row.get(0),
        ).unwrap_or(0);
        self.db.execute("DELETE FROM compression_log", [])
            .map_err(SqzError::SessionStore)?;
        Ok(count)
    }

    /// Clear compression stats for a specific project directory only.
    pub fn clear_stats_for_project(&self, project_dir: &str) -> Result<u64> {
        let count: u64 = self.db.query_row(
            "SELECT COUNT(*) FROM compression_log WHERE project_dir = ?1",
            rusqlite::params![project_dir],
            |row| row.get(0),
        ).unwrap_or(0);
        self.db.execute(
            "DELETE FROM compression_log WHERE project_dir = ?1",
            rusqlite::params![project_dir],
        ).map_err(SqzError::SessionStore)?;
        Ok(count)
    }

    /// Look up the read-dedup row for one (session, agent, file, range)
    /// key. `None` when the key has not been seen in this conversation.
    pub fn read_seen_get(
        &self,
        session_id: &str,
        agent_id: &str,
        path: &str,
        offset: i64,
        limit: i64,
    ) -> Result<Option<ReadSeenRow>> {
        let mut stmt = self
            .db
            .prepare(
                "SELECT sha256, stubbed FROM read_seen \
                 WHERE session_id = ?1 AND agent_id = ?2 AND path = ?3 \
                   AND offset_n = ?4 AND limit_n = ?5",
            )
            .map_err(SqzError::SessionStore)?;
        match stmt.query_row(
            params![session_id, agent_id, path, offset, limit],
            |row| {
                Ok(ReadSeenRow {
                    sha256: row.get(0)?,
                    stubbed: row.get(1)?,
                })
            },
        ) {
            Ok(row) => Ok(Some(row)),
            Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
            Err(e) => Err(SqzError::SessionStore(e)),
        }
    }

    /// Record (or refresh) the read-dedup row for one key: the content
    /// hash last seen and whether the reply was stubbed. Also deletes rows
    /// whose `seen_at` is older than seven days, so the table cannot grow
    /// without bound across long-lived and abandoned conversations.
    pub fn read_seen_upsert(
        &self,
        session_id: &str,
        agent_id: &str,
        path: &str,
        offset: i64,
        limit: i64,
        sha256: &str,
        stubbed: bool,
    ) -> Result<()> {
        let now = Utc::now();
        // String comparison is safe here: every `seen_at` is written by
        // chrono as RFC 3339 in UTC, which sorts lexicographically.
        let cutoff = (now - chrono::Duration::days(7)).to_rfc3339();
        self.db
            .execute("DELETE FROM read_seen WHERE seen_at < ?1", params![cutoff])
            .map_err(SqzError::SessionStore)?;
        self.db
            .execute(
                "INSERT INTO read_seen \
                 (session_id, agent_id, path, offset_n, limit_n, sha256, stubbed, seen_at) \
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8) \
                 ON CONFLICT (session_id, agent_id, path, offset_n, limit_n) \
                 DO UPDATE SET sha256 = excluded.sha256, \
                               stubbed = excluded.stubbed, \
                               seen_at = excluded.seen_at",
                params![
                    session_id,
                    agent_id,
                    path,
                    offset,
                    limit,
                    sha256,
                    stubbed,
                    now.to_rfc3339()
                ],
            )
            .map_err(SqzError::SessionStore)?;
        Ok(())
    }

    /// Delete read-dedup rows for one session, or every session's rows
    /// when `session_id` is `None`. Called by the PreCompact hook: after
    /// compaction the model may no longer hold the text a stub points at,
    /// so the next Read of each file must be full again.
    pub fn clear_read_seen(&self, session_id: Option<&str>) -> Result<()> {
        match session_id {
            Some(id) => self.db.execute(
                "DELETE FROM read_seen WHERE session_id = ?1",
                params![id],
            ),
            None => self.db.execute("DELETE FROM read_seen", params![]),
        }
        .map_err(SqzError::SessionStore)?;
        Ok(())
    }

    /// Full reset: clear cache, stats, sessions, known files, and metadata.
    /// Equivalent to deleting sessions.db and letting sqz recreate it.
    pub fn reset_all(&self) -> Result<()> {
        self.db.execute("DELETE FROM cache_entries", []).map_err(SqzError::SessionStore)?;
        self.db.execute("DELETE FROM compression_log", []).map_err(SqzError::SessionStore)?;
        self.db.execute("DELETE FROM sessions", []).map_err(SqzError::SessionStore)?;
        self.db.execute("DELETE FROM known_files", []).map_err(SqzError::SessionStore)?;
        self.db.execute("DELETE FROM metadata", []).map_err(SqzError::SessionStore)?;
        let _ = self.db.execute("DELETE FROM recall_index", []);
        // VACUUM to reclaim disk space.
        let _ = self.db.execute("VACUUM", []);
        Ok(())
    }

    /// Return all sessions ordered by most recently updated, limited to `limit`.
    pub fn list_sessions(&self, limit: u32) -> Result<Vec<SessionSummary>> {
        let mut stmt = self
            .db
            .prepare(
                "SELECT id, project_dir, compressed_summary, created_at, updated_at \
             FROM sessions ORDER BY updated_at DESC LIMIT ?1",
            )
            .map_err(SqzError::SessionStore)?;

        let rows = stmt
            .query_map(params![limit], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, String>(3)?,
                    row.get::<_, String>(4)?,
                ))
            })
            .map_err(SqzError::SessionStore)?;

        let mut results = Vec::new();
        for row in rows {
            let (id, project_dir, compressed_summary, created_at, updated_at) = row?;
            results.push(row_to_summary(
                id,
                project_dir,
                compressed_summary,
                created_at,
                updated_at,
            )?);
        }
        Ok(results)
    }

    /// Per-tool breakdown: group compression_log by stages_applied (comma-split).
    pub fn per_tool_breakdown(&self) -> Result<Vec<(String, u64, u64, u32)>> {
        let mut stmt = self
            .db
            .prepare(
                "SELECT stages_applied, SUM(tokens_original), SUM(tokens_compressed), COUNT(*) \
             FROM compression_log GROUP BY stages_applied ORDER BY COUNT(*) DESC LIMIT 20",
            )
            .map_err(SqzError::SessionStore)?;

        let rows = stmt
            .query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, u64>(1)?,
                    row.get::<_, u64>(2)?,
                    row.get::<_, u32>(3)?,
                ))
            })
            .map_err(SqzError::SessionStore)?;

        let mut tool_map: std::collections::HashMap<String, (u64, u64, u32)> =
            std::collections::HashMap::new();
        for row in rows {
            let (stages, tokens_in, tokens_out, count) = row?;
            for stage in stages.split(',') {
                let stage = stage.trim();
                if stage.is_empty() {
                    continue;
                }
                let entry = tool_map.entry(stage.to_string()).or_default();
                entry.0 += tokens_in;
                entry.1 += tokens_out;
                entry.2 += count;
            }
        }

        let mut result: Vec<_> = tool_map.into_iter().collect();
        result.sort_by(|a, b| b.1 .2.cmp(&a.1 .2));
        Ok(result
            .into_iter()
            .map(|(name, (tin, tout, cnt))| (name, tin, tout, cnt))
            .collect())
    }

    /// Per-stage breakdown from `compression_log.stages_applied`.
    ///
    /// `stages_applied` is a comma-joined list, and a row is credited in
    /// full to every stage it ran. The per-stage token totals therefore
    /// overlap by construction: they describe which stages do the work,
    /// and MUST NOT be summed into a grand total. Rows with no recorded
    /// stage are skipped.
    ///
    /// Returns `(stage, tokens_in, tokens_out, rows)` sorted by row count.
    pub fn stage_breakdown(&self) -> Result<Vec<(String, u64, u64, u32)>> {
        self.stage_breakdown_inner(None)
    }

    /// [`stage_breakdown`](Self::stage_breakdown) filtered to one project.
    pub fn stage_breakdown_for_project(
        &self,
        project_dir: &str,
    ) -> Result<Vec<(String, u64, u64, u32)>> {
        self.stage_breakdown_inner(Some(project_dir))
    }

    fn stage_breakdown_inner(
        &self,
        project_dir: Option<&str>,
    ) -> Result<Vec<(String, u64, u64, u32)>> {
        // Group in SQLite first so only distinct stage strings cross into
        // Rust; splitting those in memory is cheaper than recursing in SQL.
        let sql = if project_dir.is_some() {
            "SELECT stages_applied, SUM(tokens_original), SUM(tokens_compressed), COUNT(*) \
             FROM compression_log WHERE project_dir = ?1 \
             GROUP BY stages_applied ORDER BY COUNT(*) DESC LIMIT 50"
        } else {
            "SELECT stages_applied, SUM(tokens_original), SUM(tokens_compressed), COUNT(*) \
             FROM compression_log GROUP BY stages_applied ORDER BY COUNT(*) DESC LIMIT 50"
        };
        let mut stmt = self.db.prepare(sql).map_err(SqzError::SessionStore)?;

        let mut stages: std::collections::HashMap<String, (u64, u64, u32)> =
            std::collections::HashMap::new();
        let collect = |row: &rusqlite::Row<'_>| {
            let stages_str: String = row.get(0)?;
            let tokens_in: u64 = row.get(1)?;
            let tokens_out: u64 = row.get(2)?;
            let count: u32 = row.get(3)?;
            Ok((stages_str, tokens_in, tokens_out, count))
        };

        if let Some(dir) = project_dir {
            let rows = stmt
                .query_map(params![dir], |row| collect(row))
                .map_err(SqzError::SessionStore)?;
            for row in rows {
                let (stages_str, tokens_in, tokens_out, count) =
                    row.map_err(SqzError::SessionStore)?;
                add_stage_row(&mut stages, &stages_str, tokens_in, tokens_out, count);
            }
        } else {
            let rows = stmt
                .query_map([], |row| collect(row))
                .map_err(SqzError::SessionStore)?;
            for row in rows {
                let (stages_str, tokens_in, tokens_out, count) =
                    row.map_err(SqzError::SessionStore)?;
                add_stage_row(&mut stages, &stages_str, tokens_in, tokens_out, count);
            }
        }

        let mut result: Vec<_> = stages
            .into_iter()
            .map(|(name, (tin, tout, cnt))| (name, tin, tout, cnt))
            .collect();
        result.sort_by(|a, b| b.3.cmp(&a.3).then_with(|| a.0.cmp(&b.0)));
        Ok(result)
    }

    /// Per-command breakdown, grouped by the recorded command label
    /// (via `COALESCE(cmd_full, mode, 'auto')`) and then folded through
    /// `group_key` to aggregate similar commands.
    pub fn per_command_breakdown(&self) -> Result<Vec<(String, u64, u64, u32)>> {
        let mut stmt = self
            .db
            .prepare(
                "SELECT COALESCE(cmd_full, mode, 'auto') AS label, SUM(tokens_original), \
                 SUM(tokens_compressed), COUNT(*) \
                 FROM compression_log GROUP BY label",
            )
            .map_err(SqzError::SessionStore)?;

        let rows = stmt
            .query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, u64>(1)?,
                    row.get::<_, u64>(2)?,
                    row.get::<_, u32>(3)?,
                ))
            })
            .map_err(SqzError::SessionStore)?;

        let mut aggregated: BTreeMap<String, (u64, u64, u32)> =
            BTreeMap::new();
        for row in rows {
            let (label, tin, tout, cnt) =
                row.map_err(SqzError::SessionStore)?;
            let key = crate::shell_scan::group_key(&label);
            // A no-op label (`true`, `false`, `:`, or an empty string) has no
            // command to group under, so `group_key` folds it into `(unknown)`.
            // Keep it under its own key: the row is real, it just has no
            // command identity, and `(unknown)` is reserved for unparseable
            // labels.
            let key = if key == "(unknown)"
                && crate::session_store::normalize_mode_label(&label) == NOOP_LABEL
            {
                NOOP_LABEL.to_string()
            } else {
                key
            };
            let entry = aggregated.entry(key).or_default();
            entry.0 += tin;
            entry.1 += tout;
            entry.2 += cnt;
        }

        let mut result: Vec<_> = aggregated
            .into_iter()
            .map(|(name, (tin, tout, cnt))| (name, tin, tout, cnt))
            .collect();

        result.sort_by(|a, b| b.3.cmp(&a.3).then_with(|| a.0.cmp(&b.0)));
        result.truncate(20);
        Ok(result)
    }
}

/// Cumulative compression statistics.
#[derive(Debug, Clone, Default)]
pub struct CompressionStats {
    pub total_compressions: u32,
    pub total_tokens_in: u64,
    pub total_tokens_out: u64,
}

impl CompressionStats {
    pub fn tokens_saved(&self) -> u64 {
        self.total_tokens_in.saturating_sub(self.total_tokens_out)
    }

    /// True when the logged output exceeds the logged input in aggregate.
    /// `tokens_saved` saturates to 0 in that case, which reads as "sqz did
    /// nothing" when the real story is "the log has bad rows".
    pub fn is_net_negative(&self) -> bool {
        self.total_tokens_out > self.total_tokens_in
    }

    pub fn reduction_pct(&self) -> f64 {
        if self.total_tokens_in == 0 {
            0.0
        } else {
            (1.0 - self.total_tokens_out as f64 / self.total_tokens_in as f64) * 100.0
        }
    }
}

/// A single day's compression gain.
#[derive(Debug, Clone)]
pub struct DailyGain {
    pub date: String,
    pub compressions: u32,
    pub tokens_saved: u64,
    pub tokens_in: u64,
}

/// Per-command token usage breakdown.
#[derive(Debug, Clone)]
pub struct CommandStats {
    pub command: String,
    pub invocations: u32,
    pub tokens_in: u64,
    pub tokens_out: u64,
    pub tokens_saved: u64,
}

/// A cache entry with its original bytes and the served form (JSON
/// `CompressedContent`), as returned by [`SessionStore::recent_originals`].
#[derive(Debug, Clone)]
pub struct SliceCandidate {
    pub hash: String,
    pub original: Vec<u8>,
    pub data_json: String,
}

/// Add one `stages_applied` group to a stage breakdown map. A row is
/// credited in full to every stage it ran, matching the comma-joined
/// storage format.
fn add_stage_row(
    stages: &mut std::collections::HashMap<String, (u64, u64, u32)>,
    stages_str: &str,
    tokens_in: u64,
    tokens_out: u64,
    count: u32,
) {
    for stage in stages_str.split(',') {
        let stage = stage.trim();
        if stage.is_empty() {
            continue;
        }
        let entry = stages.entry(stage.to_string()).or_default();
        entry.0 += tokens_in;
        entry.1 += tokens_out;
        entry.2 += count;
    }
}

/// One `sqz recall` search hit.
#[derive(Debug, Clone)]
pub struct RecallHit {
    /// Content hash (kind `output`, expandable via `sqz expand`) or
    /// session id (kind `session`).
    pub ref_hash: String,
    pub kind: String,
    /// Match context with `>>`/`<<` around matched terms.
    pub snippet: String,
    pub created_at: String,
}

/// Build a safe FTS5 MATCH expression from free-form user input: each
/// whitespace-separated term becomes a quoted phrase (implicit AND), so
/// FTS5 operator characters in the input can't break the query syntax.
fn fts_query(raw: &str) -> String {
    raw.split_whitespace()
        .filter_map(|term| {
            let cleaned = term.replace('"', "");
            if cleaned.is_empty() {
                None
            } else {
                Some(format!("\"{cleaned}\""))
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// Aggregated compression-regret signals (see `regret_log`).
#[derive(Debug, Clone, Default)]
pub struct RegretStats {
    /// Byte-identical output re-produced within the regret window.
    pub reruns: u32,
    /// `§ref:…§` tokens expanded back to original bytes.
    pub expands: u32,
    /// Mean seconds between last sighting and the rerun.
    pub avg_rerun_gap_secs: f64,
}

impl CommandStats {
    pub fn reduction_pct(&self) -> f64 {
        if self.tokens_in == 0 {
            0.0
        } else {
            (1.0 - self.tokens_out as f64 / self.tokens_in as f64) * 100.0
        }
    }
}

// ── Tests ─────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{BudgetState, CorrectionLog, ModelFamily, SessionState};
    use chrono::Utc;
    use proptest::prelude::*;
    use std::path::PathBuf;

    fn make_session(id: &str, project_dir: &str, summary: &str) -> SessionState {
        let now = Utc::now();
        SessionState {
            id: id.to_string(),
            project_dir: PathBuf::from(project_dir),
            conversation: vec![],
            corrections: CorrectionLog::default(),
            pins: vec![],
            learnings: vec![],
            compressed_summary: summary.to_string(),
            budget: BudgetState {
                window_size: 200_000,
                consumed: 0,
                pinned: 0,
                model_family: ModelFamily::AnthropicClaude,
            },
            tool_usage: vec![],
            created_at: now,
            updated_at: now,
        }
    }

    fn in_memory_store() -> SessionStore {
        let conn = Connection::open_in_memory().unwrap();
        apply_schema(&conn).unwrap();
        SessionStore { db: conn }
    }

    fn test_content(data: &str) -> CompressedContent {
        CompressedContent {
            data: data.to_string(),
            tokens_compressed: 1,
            tokens_original: 2,
            stages_applied: vec![],
            compression_ratio: 0.5,
            provenance: crate::types::Provenance::default(),
            verify: None,
        }
    }

    #[test]
    fn per_command_breakdown_groups_by_key() {
        let store = in_memory_store();
        // "cd repo && cargo test" and "cargo build" both map to "cargo"
        store
            .log_compression(100, 50, &[], "cd repo && cargo test")
            .unwrap();
        store.log_compression(200, 100, &[], "cargo build").unwrap();

        let breakdown = store.per_command_breakdown().unwrap();
        assert_eq!(breakdown.len(), 1);
        assert_eq!(breakdown[0], ("cargo".to_string(), 300, 150, 2));
    }

    #[test]
    fn per_command_breakdown_keeps_noop_rows() {
        let store = in_memory_store();
        // A bare `true` label carries no command, so `group_key` maps it to
        // "(unknown)"; the breakdown must still show the noop row, because
        // the row records real traffic.
        store.log_compression(100, 50, &[], "true").unwrap();
        store.log_compression(200, 100, &[], "cargo build").unwrap();

        let breakdown = store.per_command_breakdown().unwrap();
        assert!(
            breakdown.iter().any(|(label, ..)| label == NOOP_LABEL),
            "expected a noop row, got {breakdown:?}"
        );
        assert!(
            !breakdown.iter().any(|(label, ..)| label == "true"),
            "`true` must never be a grouping key"
        );
    }

    #[test]
    fn per_command_breakdown_falls_back_to_mode() {
        let store = in_memory_store();
        // cmd_full is NULL, mode is "safe"
        store.db
            .execute(
                "INSERT INTO compression_log \
                 (tokens_original, tokens_compressed, stages_applied, \
                  mode, created_at) \
                 VALUES (
                    100, 50, '', 'safe',
                    strftime('%Y-%m-%dT%H:%M:%f+00:00', 'now')
                )",
                [],
            )
            .unwrap();

        let breakdown = store.per_command_breakdown().unwrap();
        assert_eq!(breakdown.len(), 1);
        assert_eq!(breakdown[0], ("safe".to_string(), 100, 50, 1));
    }

    #[test]
    fn long_labels_are_capped_but_cmd_full_is_retained() {
        let store = in_memory_store();
        let long = format!("git log --oneline {}", "x".repeat(300));
        store.log_compression(100, 40, &[], &long).unwrap();
        let (mode, full): (String, Option<String>) = store
            .db
            .query_row(
                "SELECT mode, cmd_full FROM compression_log ORDER BY id DESC LIMIT 1",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(mode.chars().count(), MAX_MODE_LABEL_CHARS);
        assert!(mode.ends_with('…'), "capped label must end in an ellipsis: {mode}");
        assert_eq!(full.as_deref(), Some(long.as_str()), "cmd_full must keep the original");
    }

    #[test]
    fn short_labels_stay_byte_identical_and_noise_labels_normalize() {
        let store = in_memory_store();
        store.log_compression(100, 40, &[], "cargo test").unwrap();
        store.log_compression(100, 40, &[], " true ").unwrap();
        store.log_compression(100, 40, &[], "dedup").unwrap();
        let modes: Vec<String> = store
            .db
            .prepare("SELECT mode FROM compression_log ORDER BY id")
            .unwrap()
            .query_map([], |row| row.get(0))
            .unwrap()
            .map(|r| r.unwrap())
            .collect();
        assert_eq!(modes, vec!["cargo test", "noop", "dedup"]);
    }

    #[test]
    fn deduped_regret_logs_one_row_per_window() {
        let store = in_memory_store();
        store.log_regret_deduped("rerun", "git log", "abc", 5.0, 120.0).unwrap();
        store.log_regret_deduped("rerun", "git log", "abc", 6.0, 120.0).unwrap();
        // A different hash is a distinct regret.
        store.log_regret_deduped("rerun", "git log", "def", 7.0, 120.0).unwrap();
        assert_eq!(store.regret_stats().unwrap().reruns, 2);
    }

    #[test]
    fn pressure_window_is_relative_not_calendar() {
        let store = in_memory_store();
        // 400 tokens just now, 600 tokens 40 minutes ago. Only the first is
        // inside a 30-minute window; the string comparison this used to do
        // counted both, because both carry today's date.
        store.log_compression(1000, 400, &[], "auto").unwrap();
        store
            .db
            .execute(
                "INSERT INTO compression_log \
                 (tokens_original, tokens_compressed, stages_applied, \
                  mode, created_at) \
                 VALUES (1000, 600, '', 'auto', strftime('%Y-%m-%dT%H:%M:%f+00:00', 'now', '-40 minutes'))",
                [],
            )
            .unwrap();

        assert_eq!(store.session_pressure(30).unwrap(), 400);
        assert_eq!(store.session_pressure(60).unwrap(), 1000);
    }

    #[test]
    fn stage_breakdown_credits_each_stage_a_row_ran() {
        let store = in_memory_store();
        store
            .log_compression(
                1000,
                400,
                &["condense".to_string(), "path_shorten".to_string()],
                "git",
            )
            .unwrap();
        store
            .log_compression(500, 100, &["condense".to_string()], "cargo")
            .unwrap();
        store.log_compression(200, 200, &[], "auto").unwrap();
        store
            .log_compression(300, 30, &["dedup".to_string()], "dedup")
            .unwrap();

        let rows = store.stage_breakdown().unwrap();
        let find = |name: &str| rows.iter().find(|(n, ..)| n == name).cloned();

        assert_eq!(
            find("condense").unwrap(),
            ("condense".to_string(), 1500, 500, 2)
        );
        // Credited in full to every stage the row ran, not split between them.
        assert_eq!(
            find("path_shorten").unwrap(),
            ("path_shorten".to_string(), 1000, 400, 1)
        );
        assert_eq!(
            find("dedup").unwrap(),
            ("dedup".to_string(), 300, 30, 1)
        );
        assert_eq!(rows.len(), 3, "rows without a recorded stage are skipped");

        // The overlap is the point: summed stage totals exceed the real total.
        let stage_in_sum: u64 = rows.iter().map(|r| r.1).sum();
        assert!(stage_in_sum > store.compression_stats().unwrap().total_tokens_in);
    }

    #[test]
    fn backup_to_captures_wal_contents() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("live.db");
        let store = SessionStore::open_or_create(&db).unwrap();
        store.log_compression(900, 100, &[], "auto").unwrap();
        // The row may still be in the WAL; a plain file copy can miss it.
        let backup = dir.path().join("live.db.bak");
        store.backup_to(&backup).unwrap();
        let restored = SessionStore::open_or_create(&backup).unwrap();
        assert_eq!(restored.compression_stats().unwrap().total_tokens_in, 900);
        assert!(store.backup_to(&backup).is_err(), "never overwrites an existing file");
    }

    #[test]
    fn inflated_rows_are_clamped_not_deleted() {
        let store = in_memory_store();
        // Normal compression.
        store.log_compression(1000, 400, &[], "auto").unwrap();
        // A 13-token ref replacing a 5-token output really is larger, and
        // comes from a mode that compresses, so it stays as recorded.
        store.log_compression(5, 13, &[], "dedup").unwrap();
        store.log_compression(300, 340, &[], "auto").unwrap();
        // The pre-1.8 MCP read-tool pattern: verbatim output logged larger.
        store.log_compression(200, 230, &[], "sqz_read_file").unwrap();
        store.log_compression(655_870, 1_091_993, &[], "sqz_grep").unwrap();
        store.log_compression(38_382, 60_919, &[], "sqz_grep").unwrap();
        // A verbatim read logged correctly is left alone.
        store.log_compression(500, 500, &[], "sqz_list_dir").unwrap();

        let (count, inflation) = store.inflated_rows().unwrap();
        assert_eq!(count, 3);
        assert_eq!(inflation, 30 + (1_091_993 - 655_870) + (60_919 - 38_382));

        let stats = store.compression_stats().unwrap();
        assert!(stats.is_net_negative(), "garbage rows push the total negative");
        assert_eq!(stats.tokens_saved(), 0, "saturating_sub hides it as zero");

        assert_eq!(store.clamp_inflated_rows().unwrap(), 3);
        assert_eq!(store.inflated_rows().unwrap(), (0, 0));
        assert_eq!(store.clamp_inflated_rows().unwrap(), 0, "idempotent");

        let stats = store.compression_stats().unwrap();
        assert!(!stats.is_net_negative());
        assert_eq!(stats.total_compressions, 7, "no row is deleted");
        // The real volume of the big grep stays in the totals.
        assert_eq!(
            stats.total_tokens_in,
            1000 + 5 + 300 + 230 + 1_091_993 + 60_919 + 500
        );
        assert_eq!(stats.tokens_saved(), (1000 - 400) + (300 + 5) - (340 + 13));
    }

    #[test]
    fn recall_indexes_cache_originals_and_searches() {
        let store = in_memory_store();
        let content = test_content("compressed");
        store
            .save_cache_entry_with_original(
                "hash-auth",
                &content,
                Some(b"error: auth middleware rejected the session token"),
            )
            .unwrap();
        store
            .save_cache_entry_with_original(
                "hash-build",
                &content,
                Some(b"cargo build finished in 32s with zero warnings"),
            )
            .unwrap();

        let hits = store.recall_search("auth middleware", 5).unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].ref_hash, "hash-auth");
        assert_eq!(hits[0].kind, "output");
        assert!(hits[0].snippet.contains(">>auth<<"), "snippet: {}", hits[0].snippet);

        // Re-saving the same hash must not duplicate index rows.
        store
            .save_cache_entry_with_original(
                "hash-auth",
                &content,
                Some(b"error: auth middleware rejected the session token"),
            )
            .unwrap();
        assert_eq!(store.recall_search("middleware", 5).unwrap().len(), 1);
    }

    #[test]
    fn recall_skips_binary_and_survives_odd_queries() {
        let store = in_memory_store();
        let content = test_content("c");
        store
            .save_cache_entry_with_original("hash-bin", &content, Some(b"binary\x00payload"))
            .unwrap();
        assert!(store.recall_search("binary", 5).unwrap().is_empty());

        // FTS5 operator characters in the query must not error.
        for q in ["NOT AND OR", "\"unbalanced", "col:umn", "wild*", "(paren", "-", ""] {
            let _ = store.recall_search(q, 5).unwrap();
        }
    }

    #[test]
    fn recall_deletion_and_clear_coherence() {
        let store = in_memory_store();
        let content = test_content("c");
        store
            .save_cache_entry_with_original("hash-x", &content, Some(b"kubectl rollout restarted deployment"))
            .unwrap();
        assert_eq!(store.recall_search("rollout", 5).unwrap().len(), 1);

        store.delete_cache_entry("hash-x").unwrap();
        assert!(store.recall_search("rollout", 5).unwrap().is_empty());

        // clear_cache drops output entries but keeps session summaries.
        store
            .save_cache_entry_with_original("hash-y", &content, Some(b"terraform plan shows three changes"))
            .unwrap();
        let session = make_session("sess-recall", "/tmp/p", "refactored the billing retry loop");
        store.save_session(&session).unwrap();
        store.clear_cache().unwrap();
        assert!(store.recall_search("terraform", 5).unwrap().is_empty());
        let session_hits = store.recall_search("billing retry", 5).unwrap();
        assert_eq!(session_hits.len(), 1);
        assert_eq!(session_hits[0].kind, "session");
        assert_eq!(session_hits[0].ref_hash, "sess-recall");

        store.reset_all().unwrap();
        assert!(store.recall_search("billing", 5).unwrap().is_empty());
    }

    #[test]
    fn purged_entries_leave_the_database_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("store.db");
        let store = SessionStore::open_or_create(&path).unwrap();
        let content = test_content("c");
        store
            .save_cache_entry_with_original("hash-secret", &content, Some(b"API_KEY=sk_test_abc123\n"))
            .unwrap();
        store
            .save_cache_entry_with_original("hash-plain", &content, Some(b"build ok in 2.1s\n"))
            .unwrap();

        let hashes = store.cache_hashes_where(|original| original.starts_with(b"API_KEY=")).unwrap();
        assert_eq!(hashes, ["hash-secret"]);
        let _other_process = SessionStore::open_or_create(&path).unwrap();
        store.purge_cache_entries(&hashes).unwrap();
        assert!(store.get_cache_entry("hash-secret").unwrap().is_none());
        assert!(store.get_cache_entry("hash-plain").unwrap().is_some());
        assert!(store.recall_search("sk_test_abc123", 5).unwrap().is_empty());
        assert_eq!(store.recall_search("build", 5).unwrap().len(), 1);

        for file in [path.clone(), dir.path().join("store.db-wal")] {
            let bytes = std::fs::read(&file).unwrap_or_default();
            assert!(!bytes.windows(14).any(|w| w == b"sk_test_abc123"), "{}", file.display());
        }
    }

    #[test]
    fn recall_ranks_better_matches_first() {
        let store = in_memory_store();
        let content = test_content("c");
        store
            .save_cache_entry_with_original(
                "hash-dense",
                &content,
                Some(b"panic unwrap panic unwrap panic in worker thread"),
            )
            .unwrap();
        store
            .save_cache_entry_with_original(
                "hash-sparse",
                &content,
                Some(format!("{} panic once at the end", "filler line of ordinary words\n".repeat(50)).as_bytes()),
            )
            .unwrap();
        let hits = store.recall_search("panic", 5).unwrap();
        assert_eq!(hits.len(), 2);
        assert_eq!(hits[0].ref_hash, "hash-dense", "bm25 should rank the denser match first");
    }

    #[test]
    fn formatter_gaps_ranks_low_reduction_high_volume() {
        let store = in_memory_store();
        // High volume, terrible reduction: a gap.
        for _ in 0..4 {
            store.log_compression(1_000, 950, &[], "xcodebuild").unwrap();
        }
        // High volume, great reduction: not a gap.
        for _ in 0..4 {
            store.log_compression(1_000, 100, &[], "cargo test").unwrap();
        }
        // Low volume, bad reduction: filtered by the 500-token floor.
        store.log_compression(100, 95, &[], "tiny-cmd").unwrap();
        // Dedup rows never count as gaps.
        store.log_compression(5_000, 13, &["dedup".to_string()], "dedup").unwrap();

        let gaps = store.formatter_gaps(7, 10).unwrap();
        assert_eq!(gaps.len(), 1, "{gaps:?}");
        assert_eq!(gaps[0].command, "xcodebuild");
        assert_eq!(gaps[0].invocations, 4);
        assert!(gaps[0].reduction_pct() < 25.0);
    }

    #[test]
    fn regret_log_roundtrip() {
        let store = in_memory_store();
        // Empty DB: zero everything.
        let empty = store.regret_stats().unwrap();
        assert_eq!(empty.reruns, 0);
        assert_eq!(empty.expands, 0);
        assert_eq!(empty.avg_rerun_gap_secs, 0.0);

        store.log_regret("rerun", "git log", "aaaa", 10.0).unwrap();
        store.log_regret("rerun", "git log", "bbbb", 30.0).unwrap();
        store.log_regret("rerun", "cargo test", "cccc", 20.0).unwrap();
        store.log_regret("expand", "", "dddd", 0.0).unwrap();

        let stats = store.regret_stats().unwrap();
        assert_eq!(stats.reruns, 3);
        assert_eq!(stats.expands, 1);
        assert!((stats.avg_rerun_gap_secs - 20.0).abs() < 1e-9);

        let top = store.regret_by_command(10).unwrap();
        assert_eq!(top[0], ("git log".to_string(), 2));
        assert_eq!(top[1], ("cargo test".to_string(), 1));
        // Expand rows carry an empty cmd and must not appear.
        assert_eq!(top.len(), 2);
    }

    #[test]
    fn test_save_and_load_session() {
        let store = in_memory_store();
        let session = make_session("sess-1", "/home/user/project", "REST API refactor");

        let id = store.save_session(&session).unwrap();
        assert_eq!(id, "sess-1");

        let loaded = store.load_session("sess-1".to_string()).unwrap();
        assert_eq!(loaded.id, session.id);
        assert_eq!(loaded.compressed_summary, session.compressed_summary);
        assert_eq!(loaded.project_dir, session.project_dir);
    }

    #[test]
    fn test_save_session_upsert() {
        let store = in_memory_store();
        let mut session = make_session("sess-2", "/proj", "initial summary");
        store.save_session(&session).unwrap();

        session.compressed_summary = "updated summary".to_string();
        store.save_session(&session).unwrap();

        let loaded = store.load_session("sess-2".to_string()).unwrap();
        assert_eq!(loaded.compressed_summary, "updated summary");
    }

    #[test]
    fn test_load_nonexistent_session_errors() {
        let store = in_memory_store();
        let result = store.load_session("does-not-exist".to_string());
        assert!(result.is_err());
    }

    #[test]
    fn test_search_fts() {
        let store = in_memory_store();
        store.save_session(&make_session("s1", "/proj", "REST API refactor with authentication")).unwrap();
        store.save_session(&make_session("s2", "/proj", "database migration postgres")).unwrap();

        let results = store.search("authentication").unwrap();
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].id, "s1");
    }

    #[test]
    fn test_search_by_date() {
        let store = in_memory_store();
        let now = Utc::now();
        let past = now - chrono::Duration::hours(2);
        let future = now + chrono::Duration::hours(2);

        store.save_session(&make_session("s1", "/proj", "recent session")).unwrap();

        let results = store.search_by_date(past, future).unwrap();
        assert!(!results.is_empty());
        assert!(results.iter().any(|r| r.id == "s1"));
    }

    #[test]
    fn test_search_by_project() {
        let store = in_memory_store();
        store.save_session(&make_session("s1", "/home/user/alpha", "alpha project")).unwrap();
        store.save_session(&make_session("s2", "/home/user/beta", "beta project")).unwrap();

        let results = store.search_by_project(Path::new("/home/user/alpha")).unwrap();
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].id, "s1");
    }

    #[test]
    fn test_cache_entry_round_trip() {
        let store = in_memory_store();
        let entry = CompressedContent {
            data: "compressed data".to_string(),
            tokens_compressed: 10,
            tokens_original: 50,
            stages_applied: vec!["strip_nulls".to_string()],
            compression_ratio: 0.2,
            provenance: crate::types::Provenance::default(),
            verify: None,
        };

        store.save_cache_entry("abc123", &entry).unwrap();

        let loaded = store.get_cache_entry("abc123").unwrap().unwrap();
        assert_eq!(loaded.data, entry.data);
        assert_eq!(loaded.tokens_compressed, entry.tokens_compressed);
        assert_eq!(loaded.tokens_original, entry.tokens_original);
    }

    #[test]
    fn cache_size_accounting_includes_original_bytes() {
        let store = in_memory_store();
        let entry = CompressedContent {
            data: "compressed payload".to_string(),
            tokens_compressed: 3,
            tokens_original: 12,
            stages_applied: vec![],
            compression_ratio: 0.25,
            provenance: crate::types::Provenance::default(),
            verify: None,
        };
        // `save_cache_entry_with_original` stores the serialized struct in
        // `data`, so the expected row size is that JSON plus the raw blob.
        let data_bytes = serde_json::to_string(&entry).unwrap().len() as u64;
        let original = b"raw uncompressed output bytes";

        store
            .save_cache_entry_with_original("hash-sized", &entry, Some(original))
            .unwrap();
        // A legacy-style row with no original still counts its `data` bytes.
        store.save_cache_entry("hash-legacy", &entry).unwrap();

        let entries = store.list_cache_entries_lru().unwrap();
        let size_of = |hash: &str| {
            entries
                .iter()
                .find(|(h, _)| h == hash)
                .unwrap_or_else(|| panic!("missing {hash}"))
                .1
        };

        assert_eq!(size_of("hash-sized"), data_bytes + original.len() as u64);
        assert_eq!(size_of("hash-legacy"), data_bytes);
        let total: u64 = entries.iter().map(|(_, size)| size).sum();
        assert_eq!(total, data_bytes * 2 + original.len() as u64);
    }

    #[test]
    fn test_get_cache_entry_missing_returns_none() {
        let store = in_memory_store();
        let result = store.get_cache_entry("nonexistent").unwrap();
        assert!(result.is_none());
    }

    #[test]
    fn test_open_or_create_corrupted_db() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("store.db");

        // Write garbage bytes to simulate a corrupted database.
        std::fs::write(&path, b"this is not a valid sqlite database").unwrap();

        // Should succeed by creating a fresh database.
        let store = SessionStore::open_or_create(&path).unwrap();
        let session = make_session("s1", "/proj", "after corruption");
        store.save_session(&session).unwrap();
        let loaded = store.load_session("s1".to_string()).unwrap();
        assert_eq!(loaded.id, "s1");
    }

    /// How many indexes named `idx_compression_log_content_hash` exist.
    /// Used to prove the migration ran and that re-running it is safe.
    fn content_hash_index_count(store: &SessionStore) -> i32 {
        store
            .db
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master \
                 WHERE type='index' \
                 AND name = 'idx_compression_log_content_hash'",
                [],
                |row| row.get(0),
            )
            .unwrap()
    }

    #[test]
    fn compression_log_index_exists_and_is_idempotent() {
        let store = in_memory_store();
        assert_eq!(content_hash_index_count(&store), 1);

        // Re-applying the schema must not fail or duplicate the index.
        apply_schema(&store.db).unwrap();

        assert_eq!(content_hash_index_count(&store), 1);
    }

    /// command_for_hash resolves a full hash and a unique prefix, folds a
    /// caller-supplied uppercase prefix, and answers from the content hash
    /// index instead of scanning the whole log.
    #[test]
    fn command_for_hash_uses_the_content_hash_index() {
        let store = in_memory_store();
        let hash = "ab12cd34ef56ab12cd34ef56ab12cd34ef56ab12cd34ef56ab12cd34ef56ab12";
        store
            .log_compression_hashed(100, 40, &[], "cargo test", None, Some(hash))
            .unwrap();

        assert_eq!(store.command_for_hash(hash).unwrap().as_deref(), Some("cargo test"));
        assert_eq!(store.command_for_hash("ab12").unwrap().as_deref(), Some("cargo test"));
        assert_eq!(store.command_for_hash("AB12").unwrap().as_deref(), Some("cargo test"));
        assert_eq!(store.command_for_hash("").unwrap(), None);
        assert_eq!(store.command_for_hash("ffff").unwrap(), None);

        let mut stmt = store
            .db
            .prepare(
                "EXPLAIN QUERY PLAN SELECT cmd_full FROM compression_log \
                 WHERE content_hash >= ?1 AND content_hash < ?1 || char(0xFF) \
                 AND cmd_full IS NOT NULL \
                 ORDER BY id DESC LIMIT 1",
            )
            .unwrap();
        let plan: Vec<String> = stmt
            .query_map(params!["ab12"], |row| row.get::<_, String>(3))
            .unwrap()
            .map(|r| r.unwrap())
            .collect();
        let plan = plan.join("\n");
        assert!(
            plan.contains("USING INDEX idx_compression_log_content_hash"),
            "expected an index scan, got plan: {plan}"
        );
    }

    // ── Property-based tests ──────────────────────────────────────────────────


    /// Build a `SessionState` with a specific `updated_at` timestamp.
    fn make_session_at(id: &str, summary: &str, updated_at: DateTime<Utc>) -> SessionState {
        let now = Utc::now();
        SessionState {
            id: id.to_string(),
            project_dir: PathBuf::from("/proj"),
            conversation: vec![],
            corrections: CorrectionLog::default(),
            pins: vec![],
            learnings: vec![],
            compressed_summary: summary.to_string(),
            budget: BudgetState {
                window_size: 200_000,
                consumed: 0,
                pinned: 0,
                model_family: ModelFamily::AnthropicClaude,
            },
            tool_usage: vec![],
            created_at: now,
            updated_at,
        }
    }

    // ── Property 26: Session store search correctness ─────────────────────────
    // **Validates: Requirements 20.2, 20.3, 20.4**
    //
    // For any set of sessions saved to the store, a keyword search SHALL return
    // all sessions whose compressed_summary contains the keyword, and no
    // sessions that don't contain it.

    proptest! {
        /// **Validates: Requirements 20.2, 20.3, 20.4**
        ///
        /// For any set of sessions saved to the store, a keyword search SHALL
        /// return all sessions whose `compressed_summary` contains the keyword,
        /// and no sessions that don't contain it.
        #[test]
        fn prop_search_correctness(
            // A simple ASCII keyword: 5-8 lowercase letters, no common English
            // words that the porter stemmer might conflate with other terms.
            keyword in "[b-df-hj-np-tv-z]{5,8}",
            // 1-6 summaries that embed the keyword
            matching_suffixes in proptest::collection::vec("[a-z ]{4,20}", 1..=6usize),
            // 1-6 summaries that do NOT contain the keyword
            non_matching in proptest::collection::vec("[a-z ]{8,30}", 1..=6usize),
        ) {
            // Ensure the keyword doesn't accidentally appear in non-matching summaries.
            for s in &non_matching {
                prop_assume!(!s.contains(keyword.as_str()));
            }

            let store = in_memory_store();

            // Save matching sessions (summary = "<suffix> <keyword> <suffix>")
            let mut matching_ids: std::collections::HashSet<String> = std::collections::HashSet::new();
            for (i, suffix) in matching_suffixes.iter().enumerate() {
                let id = format!("match-{i}");
                let summary = format!("{} {} end", suffix, keyword);
                store.save_session(&make_session(&id, "/proj", &summary)).unwrap();
                matching_ids.insert(id);
            }

            // Save non-matching sessions
            let mut non_matching_ids: std::collections::HashSet<String> = std::collections::HashSet::new();
            for (i, summary) in non_matching.iter().enumerate() {
                let id = format!("nomatch-{i}");
                store.save_session(&make_session(&id, "/proj", summary)).unwrap();
                non_matching_ids.insert(id);
            }

            let results = store.search(&keyword).unwrap();
            let result_ids: std::collections::HashSet<String> =
                results.iter().map(|r| r.id.clone()).collect();

            // Every matching session must appear in results.
            for id in &matching_ids {
                prop_assert!(
                    result_ids.contains(id),
                    "matching session '{}' not found in search results for keyword '{}'",
                    id, keyword
                );
            }

            // No non-matching session may appear in results.
            for id in &non_matching_ids {
                prop_assert!(
                    !result_ids.contains(id),
                    "non-matching session '{}' incorrectly appeared in search results for keyword '{}'",
                    id, keyword
                );
            }
        }
    }

    // ── Property: search_by_date correctness ─────────────────────────────────
    // **Validates: Requirements 20.4**
    //
    // For any set of sessions with different timestamps, searching by a date
    // range SHALL return exactly the sessions whose `updated_at` falls within
    // [from, to], and no sessions outside that range.

    proptest! {
        /// **Validates: Requirements 20.4**
        ///
        /// For any set of sessions with distinct timestamps, `search_by_date`
        /// SHALL return exactly the sessions whose `updated_at` is within
        /// `[from, to]`, and no sessions outside that range.
        #[test]
        fn prop_search_by_date_correctness(
            // Generate 2-8 offsets in seconds from epoch (spread over a wide range)
            offsets in proptest::collection::vec(0i64..=86400i64 * 365, 2..=8usize),
            // The search window: start and end offsets (relative to the minimum offset)
            window_start_delta in 0i64..=3600i64,
            window_end_delta   in 3600i64..=7200i64,
        ) {
            use chrono::TimeZone;

            // Deduplicate offsets so each session has a unique timestamp.
            let mut unique_offsets: Vec<i64> = offsets.clone();
            unique_offsets.sort_unstable();
            unique_offsets.dedup();
            prop_assume!(unique_offsets.len() >= 2);

            let base_offset = unique_offsets[0];
            let from_offset = base_offset + window_start_delta;
            let to_offset   = base_offset + window_end_delta;

            let from = Utc.timestamp_opt(from_offset, 0).unwrap();
            let to   = Utc.timestamp_opt(to_offset,   0).unwrap();

            let store = in_memory_store();

            let mut in_range_ids:  std::collections::HashSet<String> = std::collections::HashSet::new();
            let mut out_range_ids: std::collections::HashSet<String> = std::collections::HashSet::new();

            for (i, &offset) in unique_offsets.iter().enumerate() {
                let ts = Utc.timestamp_opt(offset, 0).unwrap();
                let id = format!("sess-{i}");
                let session = make_session_at(&id, "some summary", ts);
                store.save_session(&session).unwrap();

                if ts >= from && ts <= to {
                    in_range_ids.insert(id);
                } else {
                    out_range_ids.insert(id);
                }
            }

            let results = store.search_by_date(from, to).unwrap();
            let result_ids: std::collections::HashSet<String> =
                results.iter().map(|r| r.id.clone()).collect();

            // Every in-range session must appear.
            for id in &in_range_ids {
                prop_assert!(
                    result_ids.contains(id),
                    "in-range session '{}' missing from search_by_date results",
                    id
                );
            }

            // No out-of-range session may appear.
            for id in &out_range_ids {
                prop_assert!(
                    !result_ids.contains(id),
                    "out-of-range session '{}' incorrectly appeared in search_by_date results",
                    id
                );
            }
        }
    }

    #[test]
    fn list_projects_keeps_projects_with_negative_savings() {
        let store = in_memory_store();
        store
            .log_compression_with_project(1000, 200, &[], "cli", Some("/proj/positive"))
            .unwrap();
        store
            .log_compression_with_project(100, 400, &[], "cli", Some("/proj/negative"))
            .unwrap();
        let projects = store.list_projects().unwrap();
        let dirs: Vec<&str> = projects.iter().map(|(d, _, _)| d.as_str()).collect();
        assert!(dirs.contains(&"/proj/positive"), "{dirs:?}");
        assert!(dirs.contains(&"/proj/negative"), "{dirs:?}");
        let negative = projects
            .iter()
            .find(|(d, _, _)| d == "/proj/negative")
            .unwrap();
        assert_eq!(negative.2, 0, "negative savings clamp to zero");
    }

    #[test]
    fn read_seen_round_trips_get_upsert_clear() {
        let store = in_memory_store();
        // Unknown key returns None.
        assert!(store.read_seen_get("s1", "", "/a.rs", -1, -1).unwrap().is_none());

        // Upsert then get returns the stored hash and stubbed flag.
        store.read_seen_upsert("s1", "", "/a.rs", -1, -1, "abc123", false).unwrap();
        let row = store.read_seen_get("s1", "", "/a.rs", -1, -1).unwrap().unwrap();
        assert_eq!(row.sha256, "abc123");
        assert!(!row.stubbed);

        // Upsert on the same key updates in place rather than duplicating.
        store.read_seen_upsert("s1", "", "/a.rs", -1, -1, "def456", true).unwrap();
        let row = store.read_seen_get("s1", "", "/a.rs", -1, -1).unwrap().unwrap();
        assert_eq!(row.sha256, "def456");
        assert!(row.stubbed);

        // A different range is a distinct key, unaffected by the upsert.
        assert!(store.read_seen_get("s1", "", "/a.rs", 10, 20).unwrap().is_none());

        // Clearing one session leaves other sessions' rows intact.
        store.read_seen_upsert("s2", "", "/a.rs", -1, -1, "xyz789", false).unwrap();
        store.clear_read_seen(Some("s1")).unwrap();
        assert!(store.read_seen_get("s1", "", "/a.rs", -1, -1).unwrap().is_none());
        assert!(store.read_seen_get("s2", "", "/a.rs", -1, -1).unwrap().is_some());

        // Clearing with None wipes every session.
        store.clear_read_seen(None).unwrap();
        assert!(store.read_seen_get("s2", "", "/a.rs", -1, -1).unwrap().is_none());
    }

    #[test]
    fn read_seen_upsert_purges_rows_older_than_seven_days() {
        let store = in_memory_store();
        // Seed a stale row directly with an old seen_at timestamp.
        let stale = (Utc::now() - chrono::Duration::days(8)).to_rfc3339();
        store
            .db
            .execute(
                "INSERT INTO read_seen \
                 (session_id, agent_id, path, offset_n, limit_n, sha256, stubbed, seen_at) \
                 VALUES ('s1', '', '/old.rs', -1, -1, 'stale', 0, ?1)",
                rusqlite::params![stale],
            )
            .unwrap();
        assert!(store.read_seen_get("s1", "", "/old.rs", -1, -1).unwrap().is_some());

        // Any upsert triggers the prune, removing the stale row.
        store.read_seen_upsert("s1", "", "/new.rs", -1, -1, "fresh", false).unwrap();
        assert!(
            store.read_seen_get("s1", "", "/old.rs", -1, -1).unwrap().is_none(),
            "row older than seven days must be purged by the next upsert"
        );
        // The fresh row survives.
        assert!(store.read_seen_get("s1", "", "/new.rs", -1, -1).unwrap().is_some());
    }
}
