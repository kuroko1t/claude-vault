use crate::fts;
use anyhow::{Context, Result};
use rusqlite::types::ValueRef;
use rusqlite::{
    params, Connection, DatabaseName, OptionalExtension, Row, Transaction, TransactionBehavior,
};
use std::collections::HashMap;
use std::path::Path;
use std::time::Duration;

/// Convert project directory names like "-home-murou-ghq-github-com-user-repo" to "user/repo"
pub fn format_project_name(raw: &str) -> String {
    let parts: Vec<&str> = raw.trim_start_matches('-').split('-').collect();

    // Try to find github-com pattern and extract user/repo
    for (i, part) in parts.iter().enumerate() {
        if *part == "github" && parts.get(i + 1) == Some(&"com") && i + 3 < parts.len() {
            let user = parts[i + 2];
            let repo = parts[i + 3..].join("-");
            if let Some(pos) = repo.find("--worktrees") {
                return format!("{user}/{}", &repo[..pos]);
            }
            return format!("{user}/{repo}");
        }
    }

    // Fallback: take last meaningful segments
    let meaningful: Vec<&str> = parts.iter().copied().filter(|p| !p.is_empty()).collect();
    if meaningful.len() > 2 {
        meaningful[meaningful.len() - 2..].join("/")
    } else {
        raw.to_string()
    }
}

pub fn open_db(path: &Path) -> Result<Connection> {
    let conn = Connection::open(path)
        .with_context(|| format!("Failed to open database: {}", path.display()))?;

    conn.execute_batch(
        "PRAGMA journal_mode=WAL;
         PRAGMA foreign_keys=ON;",
    )?;
    conn.busy_timeout(BUSY_TIMEOUT)?;

    init_schema(&conn)?;

    Ok(conn)
}

fn init_schema(conn: &Connection) -> Result<()> {
    if fts_up_to_date(conn)? {
        return create_schema(conn);
    }
    // The file or its directory cannot be written. Leave the schema as it is
    // so that reading still works; `search` then queries the old index.
    if conn.is_readonly(DatabaseName::Main)? {
        let version: i64 = conn.query_row("PRAGMA user_version", [], |row| row.get(0))?;
        if version < FIRST_CJK_INDEX_VERSION {
            eprintln!(
                "Warning: the database is read-only, so its search index cannot be updated; \
                 searching the old index (CJK text matches only as it did before 0.1.6)."
            );
        } else {
            eprintln!(
                "Warning: the database is read-only, so its search index cannot be updated; \
                 searching the existing index (some full-width text may not match)."
            );
        }
        return Ok(());
    }
    // Either this process rebuilds the index or it waits for another one that
    // is already doing so; both can take a while on a large database. A new,
    // empty database is set up instantly, so it stays quiet.
    if has_messages(conn)? {
        eprintln!("Updating search index (one-time, may take a while)...");
    }
    // Another process may be creating the schema or rebuilding the index and
    // hold the write lock for longer than BUSY_TIMEOUT; wait for it.
    conn.busy_timeout(MIGRATION_BUSY_TIMEOUT)?;
    let result = create_schema(conn);
    conn.busy_timeout(BUSY_TIMEOUT)?;
    result
}

fn create_schema(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        "
        CREATE TABLE IF NOT EXISTS sessions (
            session_id TEXT PRIMARY KEY,
            project    TEXT NOT NULL,
            started_at TEXT,
            imported_at TEXT NOT NULL DEFAULT (datetime('now'))
        );

        CREATE TABLE IF NOT EXISTS messages (
            id         INTEGER PRIMARY KEY AUTOINCREMENT,
            session_id TEXT NOT NULL,
            uuid       TEXT,
            role       TEXT NOT NULL,
            content    TEXT NOT NULL,
            timestamp  TEXT,
            FOREIGN KEY (session_id) REFERENCES sessions(session_id)
        );

        CREATE UNIQUE INDEX IF NOT EXISTS idx_messages_uuid
            ON messages(uuid) WHERE uuid IS NOT NULL;

        CREATE INDEX IF NOT EXISTS idx_messages_session
            ON messages(session_id, id);

        -- Per-file import progress, so `import` only reads bytes it has not
        -- seen. `offset` is the byte position just past the last fully
        -- imported line; `size`/`mtime_ns` are the file's stat at that time.
        CREATE TABLE IF NOT EXISTS import_state (
            path       TEXT PRIMARY KEY,
            size       INTEGER NOT NULL,
            mtime_ns   INTEGER NOT NULL,
            offset     INTEGER NOT NULL,
            session_id TEXT
        );
        ",
    )?;

    migrate_fts(conn)?;
    Ok(())
}

/// How long a statement waits for a lock held by another connection.
const BUSY_TIMEOUT: Duration = Duration::from_millis(5000);

/// How long to wait for locks while opening a database whose FTS index is out
/// of date. Rebuilding the index of a large database takes well over
/// `BUSY_TIMEOUT`.
const MIGRATION_BUSY_TIMEOUT: Duration = Duration::from_secs(120);

/// Bump when the tokenization rule or FTS schema changes; stored in
/// `PRAGMA user_version`. Databases from older versions are reindexed.
/// Version 1 was built from the main branch before 0.1.6 and splits text
/// almost like version 2, which adds full-width folding, CJK Extension G/H
/// and iteration marks.
const FTS_INDEX_VERSION: i64 = 2;

/// The first version whose index splits CJK text per character. Releases
/// before 0.1.6 left `user_version` at 0 and indexed with `porter unicode61`.
const FIRST_CJK_INDEX_VERSION: i64 = 1;

/// Bring the FTS index up to `FTS_INDEX_VERSION`, rebuilding it from `messages`
/// if needed. The index is contentless and holds `fts::index_text(content)`;
/// inserts write to it from Rust, deletes are handled by a trigger.
/// Returns whether this call rebuilt the index.
fn migrate_fts(conn: &Connection) -> Result<bool> {
    if fts_up_to_date(conn)? {
        return Ok(false);
    }

    // Take the write lock first and check again: another connection may have
    // rebuilt the index while we were waiting for it.
    let tx = Transaction::new_unchecked(conn, TransactionBehavior::Immediate)?;
    if fts_up_to_date(&tx)? {
        tx.commit()?;
        return Ok(false);
    }

    let message_count: i64 = tx.query_row("SELECT COUNT(*) FROM messages", [], |r| r.get(0))?;

    tx.execute_batch(
        "
        DROP TRIGGER IF EXISTS messages_ai;
        DROP TRIGGER IF EXISTS messages_ad;
        DROP TRIGGER IF EXISTS messages_au;
        DROP TABLE IF EXISTS messages_fts;

        CREATE VIRTUAL TABLE messages_fts USING fts5(
            content,
            content='',
            contentless_delete=1,
            tokenize='porter unicode61'
        );

        CREATE TRIGGER messages_ad AFTER DELETE ON messages BEGIN
            DELETE FROM messages_fts WHERE rowid = old.id;
        END;
        ",
    )?;
    {
        let mut read = tx.prepare("SELECT id, content FROM messages")?;
        let mut write = tx.prepare("INSERT INTO messages_fts(rowid, content) VALUES (?1, ?2)")?;
        let mut rows = read.query([])?;
        while let Some(row) = rows.next()? {
            let id: i64 = row.get(0)?;
            let content = content_lossy(row, 1)?;
            write.execute(params![id, fts::index_text(&content)])?;
        }
    }
    tx.execute_batch(&format!("PRAGMA user_version = {FTS_INDEX_VERSION}"))?;
    tx.commit()?;

    if message_count > 0 {
        eprintln!("Search index rebuilt ({message_count} messages).");
    }
    Ok(true)
}

/// Read a message body whatever its stored type. Rows written by other tools
/// may hold invalid UTF-8 or a non-TEXT value; such a row must not make the
/// index rebuild or a command fail, so bytes are decoded lossily, NULL becomes
/// an empty string and numbers are formatted.
fn content_lossy(row: &Row, idx: usize) -> rusqlite::Result<String> {
    Ok(match row.get_ref(idx)? {
        ValueRef::Text(b) | ValueRef::Blob(b) => String::from_utf8_lossy(b).into_owned(),
        ValueRef::Null => String::new(),
        ValueRef::Integer(i) => i.to_string(),
        ValueRef::Real(f) => f.to_string(),
    })
}

/// Whether the database already holds messages. Reads only, so it does not
/// wait for a connection that holds the write lock.
fn has_messages(conn: &Connection) -> Result<bool> {
    let table_exists: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'messages')",
        [],
        |row| row.get(0),
    )?;
    if !table_exists {
        return Ok(false);
    }
    Ok(
        conn.query_row("SELECT EXISTS(SELECT 1 FROM messages)", [], |row| {
            row.get(0)
        })?,
    )
}

/// Releases before the CJK index recreate their `messages_ai`/`messages_au`
/// triggers whenever they open the database. If one did, rows it inserted
/// were indexed without per-character splitting, so the index is rebuilt
/// (which also drops those triggers) even though `user_version` is current.
fn fts_up_to_date(conn: &Connection) -> Result<bool> {
    let version: i64 = conn.query_row("PRAGMA user_version", [], |row| row.get(0))?;
    if version != FTS_INDEX_VERSION {
        return Ok(false);
    }
    let legacy_triggers: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'trigger'
            AND (name IN ('messages_ai', 'messages_au')
                 OR (name = 'messages_ad' AND sql LIKE '%''delete''%')))",
        [],
        |row| row.get(0),
    )?;
    Ok(!legacy_triggers)
}

pub fn upsert_session(
    conn: &Connection,
    session_id: &str,
    project: &str,
    started_at: Option<&str>,
) -> Result<()> {
    // Keep the earliest known start time. Incremental imports and subagent
    // files that share a parent sessionId report later first-timestamps,
    // which must not overwrite the true session start.
    conn.prepare_cached(
        "INSERT INTO sessions (session_id, project, started_at)
         VALUES (?1, ?2, ?3)
         ON CONFLICT(session_id) DO UPDATE SET
            project = excluded.project,
            started_at = CASE
                WHEN sessions.started_at IS NULL THEN excluded.started_at
                WHEN excluded.started_at IS NULL THEN sessions.started_at
                ELSE MIN(sessions.started_at, excluded.started_at)
            END",
    )?
    .execute(params![session_id, project, started_at])?;
    Ok(())
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImportState {
    pub size: i64,
    pub mtime_ns: i64,
    pub offset: i64,
    pub session_id: Option<String>,
}

/// Load every file's import progress in one query (no write lock taken).
pub fn load_import_states(conn: &Connection) -> Result<HashMap<String, ImportState>> {
    let mut stmt =
        conn.prepare("SELECT path, size, mtime_ns, offset, session_id FROM import_state")?;
    let rows = stmt.query_map([], |row| {
        Ok((
            row.get::<_, String>(0)?,
            ImportState {
                size: row.get(1)?,
                mtime_ns: row.get(2)?,
                offset: row.get(3)?,
                session_id: row.get(4)?,
            },
        ))
    })?;
    let mut map = HashMap::new();
    for row in rows {
        let (path, state) = row?;
        map.insert(path, state);
    }
    Ok(map)
}

pub fn get_import_state(conn: &Connection, path: &str) -> Result<Option<ImportState>> {
    conn.prepare_cached(
        "SELECT size, mtime_ns, offset, session_id FROM import_state WHERE path = ?1",
    )?
    .query_row(params![path], |row| {
        Ok(ImportState {
            size: row.get(0)?,
            mtime_ns: row.get(1)?,
            offset: row.get(2)?,
            session_id: row.get(3)?,
        })
    })
    .optional()
    .map_err(Into::into)
}

pub fn set_import_state(conn: &Connection, path: &str, state: &ImportState) -> Result<()> {
    conn.prepare_cached(
        "INSERT INTO import_state (path, size, mtime_ns, offset, session_id)
         VALUES (?1, ?2, ?3, ?4, ?5)
         ON CONFLICT(path) DO UPDATE SET
            size = excluded.size,
            mtime_ns = excluded.mtime_ns,
            offset = excluded.offset,
            session_id = excluded.session_id",
    )?
    .execute(params![
        path,
        state.size,
        state.mtime_ns,
        state.offset,
        state.session_id
    ])?;
    Ok(())
}

/// Insert a message and its FTS row. Callers that need the two writes to be
/// atomic must run this inside their own transaction (the importer does).
pub fn insert_message(
    conn: &Connection,
    session_id: &str,
    uuid: Option<&str>,
    role: &str,
    content: &str,
    timestamp: Option<&str>,
) -> Result<bool> {
    // Skip if uuid already exists
    if let Some(uuid_val) = uuid {
        let exists: bool = conn
            .prepare_cached("SELECT EXISTS(SELECT 1 FROM messages WHERE uuid = ?1)")?
            .query_row(params![uuid_val], |row| row.get(0))?;
        if exists {
            return Ok(false);
        }
    }

    conn.prepare_cached(
        "INSERT INTO messages (session_id, uuid, role, content, timestamp)
         VALUES (?1, ?2, ?3, ?4, ?5)",
    )?
    .execute(params![session_id, uuid, role, content, timestamp])?;
    conn.prepare_cached("INSERT INTO messages_fts(rowid, content) VALUES (?1, ?2)")?
        .execute(params![conn.last_insert_rowid(), fts::index_text(content)])?;
    Ok(true)
}

pub struct SearchResult {
    pub session_id: String,
    pub project: String,
    pub role: String,
    pub content: String,
    pub timestamp: Option<String>,
}

/// Normalize a project filter so that "user/repo" also matches raw dir names like
/// "-home-foo-ghq-github-com-user-repo". Replaces "/" with "-" for LIKE matching.
/// Whether a date bound names a whole day: a valid date written exactly as
/// `YYYY-MM-DD`.
pub fn is_whole_day(value: &str) -> bool {
    let b = value.as_bytes();
    b.len() == 10
        && b.iter().enumerate().all(|(i, c)| {
            if i == 4 || i == 7 {
                *c == b'-'
            } else {
                c.is_ascii_digit()
            }
        })
        && chrono::NaiveDate::parse_from_str(value, "%Y-%m-%d").is_ok()
}

/// SQL condition for an upper date bound on `column`, bound to `?idx`.
/// A whole day (`YYYY-MM-DD`) includes everything on that day (UTC); a
/// date-time is compared as a string, inclusively.
fn until_condition(column: &str, idx: usize, value: &str) -> String {
    if is_whole_day(value) {
        format!("{column} < date(?{idx}, '+1 day')")
    } else {
        format!("{column} <= ?{idx}")
    }
}

fn normalize_project_filter(filter: &str) -> String {
    let normalized = filter.replace('/', "-");
    format!("%{normalized}%")
}

/// Optional restrictions for [`search_with`].
#[derive(Default, Clone, Copy)]
pub struct SearchFilter<'a> {
    pub project: Option<&'a str>,
    pub role: Option<&'a str>,
    pub since: Option<&'a str>,
    pub until: Option<&'a str>,
}

/// [`search_with`] keeping every hit.
#[cfg(test)]
pub fn search(
    conn: &Connection,
    query: &str,
    limit: usize,
    project_filter: Option<&str>,
    role_filter: Option<&str>,
    since: Option<&str>,
    until: Option<&str>,
) -> Result<Vec<SearchResult>> {
    let filter = SearchFilter {
        project: project_filter,
        role: role_filter,
        since,
        until,
    };
    search_with(conn, query, limit, &filter, |_| true)
}

/// Search in rank order, passing each hit to `keep`, which may rewrite it.
/// Hits for which `keep` returns false are dropped and do not count toward
/// `limit`, so up to `limit` kept results are returned.
pub fn search_with(
    conn: &Connection,
    query: &str,
    limit: usize,
    filter: &SearchFilter,
    mut keep: impl FnMut(&mut SearchResult) -> bool,
) -> Result<Vec<SearchResult>> {
    // A read-only database may still have the index of an older release.
    // A version 1 index splits text like the current one except for a few
    // characters, so it is queried the current way.
    let version: i64 = conn.query_row("PRAGMA user_version", [], |row| row.get(0))?;
    let escaped = if version < FIRST_CJK_INDEX_VERSION {
        fts::legacy_match_query(query)
    } else {
        fts::match_query(query)
    };
    if escaped.is_empty() || limit == 0 {
        return Ok(vec![]);
    }

    // Only ids are sorted; rows are read one at a time until enough are kept,
    // so dropped hits cost little and no LIMIT has to be guessed in advance.
    let mut sql = String::from(
        "SELECT m.id
         FROM messages_fts f
         JOIN messages m ON m.id = f.rowid
         JOIN sessions s ON s.session_id = m.session_id
         WHERE messages_fts MATCH ?1",
    );
    let mut params_vec: Vec<Box<dyn rusqlite::types::ToSql>> = vec![Box::new(escaped)];

    if let Some(proj) = filter.project {
        params_vec.push(Box::new(normalize_project_filter(proj)));
        sql.push_str(&format!(" AND s.project LIKE ?{}", params_vec.len()));
    }
    if let Some(role) = filter.role {
        params_vec.push(Box::new(role.to_string()));
        sql.push_str(&format!(" AND m.role = ?{}", params_vec.len()));
    }
    if let Some(s) = filter.since {
        params_vec.push(Box::new(s.to_string()));
        sql.push_str(&format!(" AND m.timestamp >= ?{}", params_vec.len()));
    }
    if let Some(u) = filter.until {
        params_vec.push(Box::new(u.to_string()));
        sql.push_str(" AND ");
        sql.push_str(&until_condition("m.timestamp", params_vec.len(), u));
    }
    sql.push_str(" ORDER BY rank");

    let mut ids = conn.prepare(&sql)?;
    let mut row_by_id = conn.prepare(
        "SELECT m.session_id, s.project, m.role, m.content, m.timestamp
         FROM messages m
         JOIN sessions s ON s.session_id = m.session_id
         WHERE m.id = ?1",
    )?;

    let param_refs: Vec<&dyn rusqlite::types::ToSql> =
        params_vec.iter().map(|p| p.as_ref()).collect();
    let mut rows = ids.query(param_refs.as_slice())?;

    let mut results = Vec::new();
    while let Some(row) = rows.next()? {
        let id: i64 = row.get(0)?;
        let mut result = row_by_id.query_row([id], |row| {
            Ok(SearchResult {
                session_id: row.get(0)?,
                project: row.get(1)?,
                role: row.get(2)?,
                content: content_lossy(row, 3)?,
                timestamp: row.get(4)?,
            })
        })?;
        if keep(&mut result) {
            results.push(result);
            if results.len() >= limit {
                break;
            }
        }
    }

    Ok(results)
}

pub fn stats(conn: &Connection) -> Result<(i64, i64)> {
    let session_count: i64 =
        conn.query_row("SELECT COUNT(*) FROM sessions", [], |row| row.get(0))?;
    let message_count: i64 =
        conn.query_row("SELECT COUNT(*) FROM messages", [], |row| row.get(0))?;
    Ok((session_count, message_count))
}

/// Resolve a session ID prefix to a full session ID.
/// Returns an error if the prefix matches zero or multiple sessions.
pub fn resolve_session_id(conn: &Connection, prefix: &str) -> Result<String> {
    let mut stmt =
        conn.prepare("SELECT session_id FROM sessions WHERE session_id LIKE ?1 || '%'")?;
    let matches: Vec<String> = stmt
        .query_map(params![prefix], |row| row.get(0))?
        .collect::<Result<Vec<_>, _>>()?;

    match matches.len() {
        0 => anyhow::bail!("No session found matching: {prefix}"),
        1 => Ok(matches.into_iter().next().unwrap()),
        n => {
            let previews: Vec<String> = matches.iter().take(5).cloned().collect();
            anyhow::bail!(
                "Ambiguous prefix '{prefix}' matches {n} sessions:\n  {}",
                previews.join("\n  ")
            );
        }
    }
}

pub fn get_session_messages(conn: &Connection, session_id: &str) -> Result<Vec<SearchResult>> {
    let mut stmt = conn.prepare(
        "SELECT m.session_id, s.project, m.role, m.content, m.timestamp
         FROM messages m
         JOIN sessions s ON s.session_id = m.session_id
         WHERE m.session_id = ?1
         ORDER BY m.id ASC",
    )?;

    let results = stmt
        .query_map(params![session_id], |row| {
            Ok(SearchResult {
                session_id: row.get(0)?,
                project: row.get(1)?,
                role: row.get(2)?,
                content: content_lossy(row, 3)?,
                timestamp: row.get(4)?,
            })
        })?
        .collect::<Result<Vec<_>, _>>()?;

    Ok(results)
}

/// Get the Nth most recent session ID (0-indexed).
pub fn nth_recent_session_id(conn: &Connection, n: usize) -> Result<String> {
    conn.query_row(
        "SELECT session_id FROM sessions
         ORDER BY COALESCE(started_at, imported_at) DESC
         LIMIT 1 OFFSET ?1",
        params![n as i64],
        |row| row.get(0),
    )
    .with_context(|| format!("No session found at position {}", n + 1))
}

pub struct SessionSummary {
    pub session_id: String,
    pub project: String,
    pub started_at: Option<String>,
    pub message_count: i64,
    pub first_user_message: Option<String>,
}

pub fn list_sessions(
    conn: &Connection,
    limit: usize,
    project_filter: Option<&str>,
    since: Option<&str>,
    until: Option<&str>,
) -> Result<Vec<SessionSummary>> {
    let mut sql = String::from(
        "SELECT s.session_id, s.project, s.started_at,
                (SELECT COUNT(*) FROM messages m WHERE m.session_id = s.session_id) as msg_count,
                NULL as first_msg
         FROM sessions s",
    );
    let mut conditions = Vec::new();
    let mut param_idx = 1;
    if project_filter.is_some() {
        conditions.push(format!("s.project LIKE ?{param_idx}"));
        param_idx += 1;
    }
    if since.is_some() {
        conditions.push(format!(
            "COALESCE(s.started_at, s.imported_at) >= ?{param_idx}"
        ));
        param_idx += 1;
    }
    if let Some(u) = until {
        conditions.push(until_condition(
            "COALESCE(s.started_at, s.imported_at)",
            param_idx,
            u,
        ));
        param_idx += 1;
    }
    if !conditions.is_empty() {
        sql.push_str(" WHERE ");
        sql.push_str(&conditions.join(" AND "));
    }
    sql.push_str(&format!(
        " ORDER BY COALESCE(s.started_at, s.imported_at) DESC LIMIT ?{param_idx}"
    ));

    let mut stmt = conn.prepare(&sql)?;

    let mut params_vec: Vec<Box<dyn rusqlite::types::ToSql>> = Vec::new();
    if let Some(proj) = project_filter {
        params_vec.push(Box::new(normalize_project_filter(proj)));
    }
    if let Some(s) = since {
        params_vec.push(Box::new(s.to_string()));
    }
    if let Some(u) = until {
        params_vec.push(Box::new(u.to_string()));
    }
    params_vec.push(Box::new(limit as i64));
    let param_refs: Vec<&dyn rusqlite::types::ToSql> =
        params_vec.iter().map(|p| p.as_ref()).collect();

    let mut sessions: Vec<SessionSummary> = stmt
        .query_map(param_refs.as_slice(), |row| {
            Ok(SessionSummary {
                session_id: row.get(0)?,
                project: row.get(1)?,
                started_at: row.get(2)?,
                message_count: row.get(3)?,
                first_user_message: None,
            })
        })?
        .collect::<Result<Vec<_>, _>>()?;

    // Fetch first meaningful user message for each session
    let mut user_stmt = conn.prepare(
        "SELECT substr(content, 1, 200) FROM messages
         WHERE session_id = ?1 AND role = 'user'
         ORDER BY id ASC LIMIT 10",
    )?;
    // Fallback: first assistant message
    let mut asst_stmt = conn.prepare(
        "SELECT substr(content, 1, 200) FROM messages
         WHERE session_id = ?1 AND role = 'assistant'
         ORDER BY id ASC LIMIT 3",
    )?;

    for session in &mut sessions {
        let candidates: Vec<String> = user_stmt
            .query_map(params![&session.session_id], |row| content_lossy(row, 0))?
            .collect::<Result<Vec<_>, _>>()?;

        session.first_user_message = candidates.into_iter().find(|c| is_meaningful_preview(c));

        // If no meaningful user message found, try assistant messages
        if session.first_user_message.is_none() {
            let asst_candidates: Vec<String> = asst_stmt
                .query_map(params![&session.session_id], |row| content_lossy(row, 0))?
                .collect::<Result<Vec<_>, _>>()?;
            session.first_user_message = asst_candidates
                .into_iter()
                .find(|c| is_meaningful_preview(c));
        }
    }

    Ok(sessions)
}

/// Check if a message is suitable as a session preview in `recent`.
/// Skips tool_result artifacts and system meta-messages.
fn is_meaningful_preview(content: &str) -> bool {
    let trimmed = content.trim();
    if trimmed.len() < 5 {
        return false;
    }
    // Skip messages starting with JSON/XML/path characters (likely tool output)
    let first_char = trimmed.chars().next().unwrap_or(' ');
    if matches!(first_char, '{' | '[' | '<') {
        return false;
    }
    // System/meta messages that are never human input
    let noise_prefixes = [
        "Tool loaded",
        "This session is being continued",
        "Your task is to create a detailed summary",
    ];
    for prefix in &noise_prefixes {
        if trimmed.starts_with(prefix) {
            return false;
        }
    }
    true
}

pub fn delete_session(conn: &Connection, session_id: &str) -> Result<u64> {
    let msg_deleted = conn.execute(
        "DELETE FROM messages WHERE session_id = ?1",
        params![session_id],
    )?;
    conn.execute(
        "DELETE FROM sessions WHERE session_id = ?1",
        params![session_id],
    )?;
    Ok(msg_deleted as u64)
}

pub fn verify(conn: &Connection) -> Result<()> {
    println!("=== 1. Messages by role ===");
    let mut stmt = conn.prepare("SELECT role, COUNT(*) FROM messages GROUP BY role")?;
    let rows = stmt.query_map([], |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
    })?;
    for row in rows {
        let (role, count) = row?;
        println!("  {role}: {count}");
    }

    println!("\n=== 2. Sessions and projects ===");
    let session_count: i64 = conn.query_row("SELECT COUNT(*) FROM sessions", [], |r| r.get(0))?;
    let project_count: i64 =
        conn.query_row("SELECT COUNT(DISTINCT project) FROM sessions", [], |r| {
            r.get(0)
        })?;
    println!("  Sessions: {session_count}, Projects: {project_count}");

    println!("\n=== 3. Top 5 projects by message count ===");
    let mut stmt = conn.prepare(
        "SELECT s.project, COUNT(*) as cnt FROM messages m
         JOIN sessions s ON s.session_id = m.session_id
         GROUP BY s.project ORDER BY cnt DESC LIMIT 5",
    )?;
    let rows = stmt.query_map([], |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
    })?;
    for row in rows {
        let (proj, count) = row?;
        println!("  {}: {count}", format_project_name(&proj));
    }

    println!("\n=== 4. FTS index integrity ===");
    let msg_count: i64 = conn.query_row("SELECT COUNT(*) FROM messages", [], |r| r.get(0))?;
    let fts_count: i64 = conn.query_row("SELECT COUNT(*) FROM messages_fts", [], |r| r.get(0))?;
    let fts_ok = msg_count == fts_count;
    println!("  messages: {msg_count} rows");
    println!("  messages_fts: {fts_count} rows");
    println!("  Match: {}", if fts_ok { "OK" } else { "FAIL" });

    println!("\n=== 5. UUID deduplication ===");
    let dup_count: i64 = conn.query_row(
        "SELECT COUNT(*) FROM (SELECT uuid, COUNT(*) as cnt FROM messages WHERE uuid IS NOT NULL GROUP BY uuid HAVING cnt > 1)",
        [],
        |r| r.get(0),
    )?;
    let dup_ok = dup_count == 0;
    println!(
        "  Duplicate UUIDs: {dup_count} {}",
        if dup_ok { "OK" } else { "FAIL" }
    );

    println!("\n=== 6. Recent message samples ===");
    let mut stmt = conn.prepare(
        "SELECT m.role, substr(m.content, 1, 120), m.timestamp
         FROM messages m JOIN sessions s ON s.session_id = m.session_id
         ORDER BY m.timestamp DESC LIMIT 10",
    )?;
    let rows = stmt.query_map([], |row| {
        Ok((
            row.get::<_, String>(0)?,
            content_lossy(row, 1)?,
            row.get::<_, Option<String>>(2)?,
        ))
    })?;
    for row in rows {
        let (role, content, ts) = row?;
        let content = content.replace('\n', " ");
        println!("  [{role}] {} | {content}", ts.as_deref().unwrap_or("?"));
    }

    println!("\n=== 7. FTS5 search test ===");
    for query in ["import", "SQLite", "cargo"] {
        let count: i64 = conn.query_row(
            "SELECT COUNT(*) FROM messages_fts WHERE messages_fts MATCH ?1",
            params![query],
            |r| r.get(0),
        )?;
        println!("  \"{query}\": {count} hits");
    }

    if !fts_ok || !dup_ok {
        anyhow::bail!("Verification failed");
    }
    println!("\nAll checks passed.");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Barrier};
    use std::thread;
    use tempfile::NamedTempFile;

    fn setup_db() -> (Connection, NamedTempFile) {
        let tmp = NamedTempFile::new().unwrap();
        let conn = open_db(tmp.path()).unwrap();
        (conn, tmp)
    }

    #[test]
    fn test_open_and_init() {
        let (_conn, _tmp) = setup_db();
    }

    #[test]
    fn test_has_messages() {
        let tmp = NamedTempFile::new().unwrap();
        let raw = Connection::open(tmp.path()).unwrap();
        assert!(!has_messages(&raw).unwrap());
        drop(raw);

        let (conn, _tmp) = db_with(&[]);
        assert!(!has_messages(&conn).unwrap());
        let (conn, _tmp) = db_with(&["hello"]);
        assert!(has_messages(&conn).unwrap());
    }

    #[test]
    fn test_upsert_session() {
        let (conn, _tmp) = setup_db();
        upsert_session(&conn, "sess-1", "my-project", Some("2024-01-01T00:00:00Z")).unwrap();
        upsert_session(&conn, "sess-1", "my-project", None).unwrap();

        let project: String = conn
            .query_row(
                "SELECT project FROM sessions WHERE session_id = 'sess-1'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(project, "my-project");
    }

    #[test]
    fn test_insert_and_search() {
        let (conn, _tmp) = setup_db();
        upsert_session(&conn, "sess-1", "proj", None).unwrap();
        insert_message(
            &conn,
            "sess-1",
            Some("u1"),
            "user",
            "hello world",
            Some("2024-01-01T00:00:00Z"),
        )
        .unwrap();
        insert_message(
            &conn,
            "sess-1",
            Some("u2"),
            "assistant",
            "hi there",
            Some("2024-01-01T00:00:01Z"),
        )
        .unwrap();

        let results = search(&conn, "hello", 10, None, None, None, None).unwrap();
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].role, "user");
        assert_eq!(results[0].content, "hello world");
    }

    #[test]
    fn test_porter_stemming() {
        let (conn, _tmp) = setup_db();
        upsert_session(&conn, "s1", "proj", None).unwrap();
        insert_message(
            &conn,
            "s1",
            Some("u1"),
            "user",
            "the server is running fine",
            None,
        )
        .unwrap();
        insert_message(
            &conn,
            "s1",
            Some("u2"),
            "user",
            "configure the database settings",
            None,
        )
        .unwrap();

        // "run" should match "running" via stemming
        let results = search(&conn, "run", 10, None, None, None, None).unwrap();
        assert_eq!(results.len(), 1);
        assert!(results[0].content.contains("running"));

        // "configuration" should match "configure" via stemming
        let results = search(&conn, "configuration", 10, None, None, None, None).unwrap();
        assert_eq!(results.len(), 1);
        assert!(results[0].content.contains("configure"));
    }

    fn search_all(conn: &Connection, q: &str) -> Vec<SearchResult> {
        search(conn, q, 100, None, None, None, None).unwrap()
    }

    fn db_with(messages: &[&str]) -> (Connection, NamedTempFile) {
        let (conn, tmp) = setup_db();
        upsert_session(&conn, "s1", "proj", None).unwrap();
        for (i, m) in messages.iter().enumerate() {
            insert_message(&conn, "s1", Some(&format!("u{i}")), "user", m, None).unwrap();
        }
        (conn, tmp)
    }

    #[test]
    fn test_chinese_substring_search() {
        let (conn, _tmp) = db_with(&["本月預算對照表已完成"]);
        for q in ["預算", "對照表", "算對"] {
            assert_eq!(search_all(&conn, q).len(), 1, "query {q}");
        }
        assert!(search_all(&conn, "預估").is_empty());
    }

    #[test]
    fn test_japanese_substring_search() {
        let (conn, _tmp) = db_with(&["データベースの設定を変更"]);
        assert_eq!(search_all(&conn, "設定").len(), 1);
    }

    #[test]
    fn test_japanese_mixed_script_search() {
        let (conn, _tmp) = db_with(&[
            "東京都のデータベースを取り込み済み",
            "ｶﾀｶﾅのﾃﾞｰﾀﾍﾞｰｽ",
            "各々testを実行",
            "𠮷𠮷野家",
        ]);
        for q in [
            "取り込み",
            "ベース",
            "京都",
            "スを取",
            "ﾃﾞｰﾀ",
            "ﾍﾞｰｽ",
            "各々",
            "test",
            "𠮷野",
        ] {
            assert_eq!(search_all(&conn, q).len(), 1, "query {q}");
        }
        for q in ["取り込む", "大阪", "ﾃﾞｰﾀﾍﾞｰｽ化"] {
            assert!(search_all(&conn, q).is_empty(), "query {q}");
        }
    }

    #[test]
    fn test_fullwidth_and_halfwidth_alphanumerics_match() {
        let (conn, _tmp) = db_with(&[
            "ＡＰＩキーを設定した",
            "the API is ready",
            "ｍｄファイルを１０個",
            "R6EXCEL report",
        ]);
        for (q, n) in [
            ("API", 2),
            ("ＡＰＩ", 2),
            ("api", 2),
            ("ＡＰＩキー", 1),
            ("APIキー", 1),
            ("キーを設定", 1),
            ("md", 1),
            ("10", 1),
            ("１０個", 1),
            ("Ｒ６ＥＸＣＥＬ", 1),
            ("\"the ＡＰＩ\"", 1),
        ] {
            assert_eq!(search_all(&conn, q).len(), n, "query {q}");
        }
        // Results show the stored text, not the folded index text.
        assert_eq!(
            search_all(&conn, "APIキー")[0].content,
            "ＡＰＩキーを設定した"
        );
    }

    #[test]
    fn test_mixed_token_and_explicit_syntax() {
        let (conn, _tmp) = db_with(&["SRM預算對照", "只有月結", "unrelated"]);
        assert_eq!(search_all(&conn, "SRM預算").len(), 1);
        assert_eq!(search_all(&conn, "預算 OR 月結").len(), 2);
    }

    #[test]
    fn test_quoted_string_next_to_cjk_is_a_separate_term() {
        let (conn, _tmp) = db_with(&["docker の設定を変更", "設定 only", "docker only"]);
        for q in ["\"docker\"設定", "設定\"docker\"", "\"docker\" 設定"] {
            assert_eq!(search_all(&conn, q).len(), 1, "query: {q}");
        }
        assert_eq!(search_all(&conn, "\"設定\"変更").len(), 1);
    }

    #[test]
    fn test_deleted_session_not_searchable() {
        let (conn, _tmp) = db_with(&["本月預算對照表", "english words"]);
        delete_session(&conn, "s1").unwrap();
        assert!(search_all(&conn, "預算").is_empty());
        assert!(search_all(&conn, "english").is_empty());
    }

    /// A database as written by releases before the CJK index, with one message.
    const LEGACY_SCHEMA: &str = "
        CREATE TABLE sessions (
            session_id TEXT PRIMARY KEY, project TEXT NOT NULL, started_at TEXT,
            imported_at TEXT NOT NULL DEFAULT (datetime('now')));
        CREATE TABLE messages (
            id INTEGER PRIMARY KEY AUTOINCREMENT, session_id TEXT NOT NULL, uuid TEXT,
            role TEXT NOT NULL, content TEXT NOT NULL, timestamp TEXT);
        CREATE VIRTUAL TABLE messages_fts USING fts5(
            content, content_rowid='id', content='messages', tokenize='porter unicode61');
        CREATE TRIGGER messages_ai AFTER INSERT ON messages BEGIN
            INSERT INTO messages_fts(rowid, content) VALUES (new.id, new.content);
        END;
        CREATE TRIGGER messages_ad AFTER DELETE ON messages BEGIN
            INSERT INTO messages_fts(messages_fts, rowid, content) VALUES('delete', old.id, old.content);
        END;
        CREATE TRIGGER messages_au AFTER UPDATE ON messages BEGIN
            INSERT INTO messages_fts(messages_fts, rowid, content) VALUES('delete', old.id, old.content);
            INSERT INTO messages_fts(rowid, content) VALUES (new.id, new.content);
        END;
        INSERT INTO sessions(session_id, project) VALUES ('s1', 'proj');
        INSERT INTO messages(session_id, uuid, role, content)
            VALUES ('s1', 'u1', 'user', '本月預算對照表 running');
    ";

    #[test]
    fn test_read_only_legacy_database_is_searched_without_migrating() {
        use std::os::unix::fs::PermissionsExt;

        let tmp = NamedTempFile::new().unwrap();
        {
            let old = Connection::open(tmp.path()).unwrap();
            old.execute_batch("PRAGMA journal_mode=WAL;").unwrap();
            old.execute_batch(LEGACY_SCHEMA).unwrap();
        }
        std::fs::set_permissions(tmp.path(), std::fs::Permissions::from_mode(0o444)).unwrap();
        if std::fs::OpenOptions::new()
            .write(true)
            .open(tmp.path())
            .is_ok()
        {
            return; // permissions are not enforced (e.g. running as root)
        }

        let conn = open_db(tmp.path()).unwrap();
        assert!(conn.is_readonly(DatabaseName::Main).unwrap());
        let version: i64 = conn
            .query_row("PRAGMA user_version", [], |r| r.get(0))
            .unwrap();
        assert_eq!(version, 0, "not migrated");
        // Queried the way earlier releases did: words and whole CJK runs match.
        assert_eq!(search_all(&conn, "run").len(), 1);
        assert_eq!(search_all(&conn, "本月預算對照表").len(), 1);
        assert!(search_all(&conn, "預算").is_empty());
        assert_eq!(stats(&conn).unwrap(), (1, 1));
    }

    #[test]
    fn test_migrates_legacy_porter_index() {
        let tmp = NamedTempFile::new().unwrap();
        {
            let old = Connection::open(tmp.path()).unwrap();
            old.execute_batch(LEGACY_SCHEMA).unwrap();
            let hits: i64 = old
                .query_row(
                    "SELECT COUNT(*) FROM messages_fts WHERE messages_fts MATCH '預算'",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(hits, 0, "legacy index cannot find the substring");
        }

        let conn = open_db(tmp.path()).unwrap();
        assert_eq!(search_all(&conn, "預算").len(), 1);
        assert_eq!(search_all(&conn, "run").len(), 1);

        // Reopening must not reindex: a row removed from the index stays removed.
        conn.execute("DELETE FROM messages_fts WHERE rowid = 1", [])
            .unwrap();
        drop(conn);
        let conn = open_db(tmp.path()).unwrap();
        assert!(search_all(&conn, "預算").is_empty());
        insert_message(&conn, "s1", Some("u2"), "user", "新預算", None).unwrap();
        assert_eq!(search_all(&conn, "預算").len(), 1);
    }

    #[test]
    fn test_migrates_rows_with_invalid_utf8_or_non_text_content() {
        let tmp = NamedTempFile::new().unwrap();
        {
            let old = Connection::open(tmp.path()).unwrap();
            old.execute_batch(LEGACY_SCHEMA).unwrap();
            old.execute_batch(
                "INSERT INTO messages(session_id, uuid, role, content)
                     VALUES ('s1', 'u2', 'user', CAST(x'626164ff20776f7264' AS TEXT));
                 INSERT INTO messages(session_id, uuid, role, content)
                     VALUES ('s1', 'u3', 'user', x'626c6f62ff20627974657320');
                 INSERT INTO messages(session_id, uuid, role, content)
                     VALUES ('s1', 'u4', 'assistant', 42);",
            )
            .unwrap();
        }

        let conn = open_db(tmp.path()).unwrap();
        assert_eq!(search_all(&conn, "預算").len(), 1);
        assert_eq!(search_all(&conn, "run").len(), 1);
        let hits = search_all(&conn, "word");
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].content, "bad\u{FFFD} word");
        assert_eq!(search_all(&conn, "bytes")[0].content, "blob\u{FFFD} bytes ");
        assert_eq!(search_all(&conn, "42")[0].content, "42");

        let messages = get_session_messages(&conn, "s1").unwrap();
        assert_eq!(messages.len(), 4);
        let sessions = list_sessions(&conn, 10, None, None, None).unwrap();
        assert_eq!(sessions.len(), 1);
    }

    #[test]
    fn test_concurrent_open_rebuilds_index_once() {
        let tmp = NamedTempFile::new().unwrap();
        let old = Connection::open(tmp.path()).unwrap();
        old.execute_batch("PRAGMA journal_mode=WAL;").unwrap();
        old.execute_batch(LEGACY_SCHEMA).unwrap();
        // Hold the write lock so both connections see the old version and
        // then queue for the lock.
        old.execute_batch("BEGIN IMMEDIATE").unwrap();

        let barrier = Arc::new(Barrier::new(3));
        let handles: Vec<_> = (0..2)
            .map(|_| {
                let path = tmp.path().to_path_buf();
                let barrier = Arc::clone(&barrier);
                thread::spawn(move || {
                    let conn = Connection::open(&path).unwrap();
                    conn.busy_timeout(Duration::from_secs(5)).unwrap();
                    barrier.wait();
                    migrate_fts(&conn).unwrap()
                })
            })
            .collect();
        barrier.wait();
        thread::sleep(Duration::from_millis(200));
        old.execute_batch("COMMIT").unwrap();

        let rebuilds = handles
            .into_iter()
            .map(|h| h.join().unwrap())
            .filter(|&rebuilt| rebuilt)
            .count();
        assert_eq!(rebuilds, 1);

        let conn = open_db(tmp.path()).unwrap();
        assert_eq!(search_all(&conn, "預算").len(), 1);
    }

    #[test]
    fn test_open_waits_for_a_long_rebuild_by_another_connection() {
        let tmp = NamedTempFile::new().unwrap();
        let old = Connection::open(tmp.path()).unwrap();
        old.execute_batch("PRAGMA journal_mode=WAL;").unwrap();
        old.execute_batch(LEGACY_SCHEMA).unwrap();
        // Stand-in for a rebuild that holds the write lock past BUSY_TIMEOUT.
        old.execute_batch("BEGIN IMMEDIATE").unwrap();
        let holder = thread::spawn(move || {
            thread::sleep(BUSY_TIMEOUT + Duration::from_millis(500));
            old.execute_batch("COMMIT").unwrap();
        });

        let conn = open_db(tmp.path()).unwrap();
        holder.join().unwrap();
        assert_eq!(search_all(&conn, "預算").len(), 1);
        let timeout: i64 = conn
            .query_row("PRAGMA busy_timeout", [], |r| r.get(0))
            .unwrap();
        assert_eq!(timeout, BUSY_TIMEOUT.as_millis() as i64);
    }

    /// A database whose index was built with the version 1 rule, which did not
    /// fold full-width letters: stands in for one made by the main branch
    /// before 0.1.6.
    fn version_1_db() -> NamedTempFile {
        let tmp = NamedTempFile::new().unwrap();
        let conn = open_db(tmp.path()).unwrap();
        upsert_session(&conn, "s1", "proj", None).unwrap();
        insert_message(&conn, "s1", Some("u1"), "user", "ＡＰＩ 本月預算", None).unwrap();
        conn.execute_batch(
            "DELETE FROM messages_fts;
             INSERT INTO messages_fts(rowid, content)
                SELECT id, 'ＡＰＩ 本 月 預 算' FROM messages;
             PRAGMA user_version = 1;",
        )
        .unwrap();
        assert!(search_all(&conn, "API").is_empty());
        tmp
    }

    #[test]
    fn test_reindexes_version_1_db() {
        let tmp = version_1_db();
        let conn = open_db(tmp.path()).unwrap();
        let version: i64 = conn
            .query_row("PRAGMA user_version", [], |r| r.get(0))
            .unwrap();
        assert_eq!(version, FTS_INDEX_VERSION);
        assert_eq!(search_all(&conn, "API").len(), 1);
        assert_eq!(search_all(&conn, "ＡＰＩ").len(), 1);
        assert_eq!(search_all(&conn, "預算").len(), 1);
    }

    #[test]
    fn test_read_only_version_1_db_is_queried_the_current_way() {
        use std::os::unix::fs::PermissionsExt;

        let tmp = version_1_db();
        std::fs::set_permissions(tmp.path(), std::fs::Permissions::from_mode(0o444)).unwrap();
        if std::fs::OpenOptions::new()
            .write(true)
            .open(tmp.path())
            .is_ok()
        {
            return; // permissions are not enforced (e.g. running as root)
        }

        let conn = open_db(tmp.path()).unwrap();
        assert!(conn.is_readonly(DatabaseName::Main).unwrap());
        // Per-character CJK matching still works; the legacy query would
        // need the whole run.
        assert_eq!(search_all(&conn, "預算").len(), 1);
    }

    #[test]
    fn test_reindexes_after_legacy_release_reopened_db() {
        let tmp = NamedTempFile::new().unwrap();
        let conn = open_db(tmp.path()).unwrap();
        upsert_session(&conn, "s1", "proj", None).unwrap();
        insert_message(&conn, "s1", Some("u1"), "user", "本月預算對照表", None).unwrap();

        // What an older release does on open and import: recreate its
        // triggers (messages_ad already exists) and insert raw content.
        conn.execute_batch(
            "CREATE TRIGGER IF NOT EXISTS messages_ai AFTER INSERT ON messages BEGIN
                INSERT INTO messages_fts(rowid, content) VALUES (new.id, new.content);
             END;
             CREATE TRIGGER IF NOT EXISTS messages_au AFTER UPDATE ON messages BEGIN
                INSERT INTO messages_fts(messages_fts, rowid, content) VALUES('delete', old.id, old.content);
                INSERT INTO messages_fts(rowid, content) VALUES (new.id, new.content);
             END;
             INSERT INTO messages(session_id, uuid, role, content)
                VALUES ('s1', 'u2', 'user', '新的預算計畫');",
        )
        .unwrap();
        assert_eq!(search_all(&conn, "預算").len(), 1);
        drop(conn);

        let conn = open_db(tmp.path()).unwrap();
        assert_eq!(search_all(&conn, "預算").len(), 2);
        let triggers: Vec<String> = conn
            .prepare("SELECT name FROM sqlite_master WHERE type = 'trigger' ORDER BY name")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        assert_eq!(triggers, ["messages_ad"]);

        // Inserts after the rebuild are indexed once, by Rust only.
        insert_message(&conn, "s1", Some("u3"), "user", "預算 again", None).unwrap();
        assert_eq!(search_all(&conn, "預算").len(), 3);
        assert!(!migrate_fts(&conn).unwrap());
    }

    #[test]
    fn test_duplicate_uuid_skipped() {
        let (conn, _tmp) = setup_db();
        upsert_session(&conn, "sess-1", "proj", None).unwrap();
        let inserted = insert_message(&conn, "sess-1", Some("u1"), "user", "first", None).unwrap();
        assert!(inserted);
        let inserted =
            insert_message(&conn, "sess-1", Some("u1"), "user", "duplicate", None).unwrap();
        assert!(!inserted);

        let (_, msg_count) = stats(&conn).unwrap();
        assert_eq!(msg_count, 1);
    }

    #[test]
    fn test_stats() {
        let (conn, _tmp) = setup_db();
        upsert_session(&conn, "s1", "p1", None).unwrap();
        upsert_session(&conn, "s2", "p2", None).unwrap();
        insert_message(&conn, "s1", Some("u1"), "user", "msg1", None).unwrap();
        insert_message(&conn, "s1", Some("u2"), "assistant", "msg2", None).unwrap();
        insert_message(&conn, "s2", Some("u3"), "user", "msg3", None).unwrap();

        let (sessions, messages) = stats(&conn).unwrap();
        assert_eq!(sessions, 2);
        assert_eq!(messages, 3);
    }

    #[test]
    fn test_search_no_results() {
        let (conn, _tmp) = setup_db();
        upsert_session(&conn, "s1", "proj", None).unwrap();
        insert_message(&conn, "s1", Some("u1"), "user", "hello", None).unwrap();

        let results = search(&conn, "nonexistent", 10, None, None, None, None).unwrap();
        assert!(results.is_empty());
    }

    #[test]
    fn test_search_with_date_filter() {
        let (conn, _tmp) = setup_db();
        upsert_session(&conn, "s1", "proj", None).unwrap();
        insert_message(
            &conn,
            "s1",
            Some("u1"),
            "user",
            "early message",
            Some("2024-01-01T00:00:00Z"),
        )
        .unwrap();
        insert_message(
            &conn,
            "s1",
            Some("u2"),
            "user",
            "late message",
            Some("2024-06-01T00:00:00Z"),
        )
        .unwrap();

        let results = search(&conn, "message", 10, None, None, Some("2024-03-01"), None).unwrap();
        assert_eq!(results.len(), 1);
        assert!(results[0].content.contains("late"));

        let results = search(&conn, "message", 10, None, None, None, Some("2024-03-01")).unwrap();
        assert_eq!(results.len(), 1);
        assert!(results[0].content.contains("early"));
    }

    #[test]
    fn test_search_until_whole_day_includes_that_day() {
        let (conn, _tmp) = setup_db();
        upsert_session(&conn, "s1", "proj", None).unwrap();
        for (uuid, ts) in [
            ("u1", "2024-06-29T23:59:59.999Z"),
            ("u2", "2024-06-30T00:00:00.000Z"),
            ("u3", "2024-06-30T23:59:59.999Z"),
            ("u4", "2024-07-01T00:00:00.000Z"),
        ] {
            insert_message(&conn, "s1", Some(uuid), "user", "message", Some(ts)).unwrap();
        }
        let day = Some("2024-06-30");
        assert_eq!(
            search(&conn, "message", 10, None, None, day, day)
                .unwrap()
                .len(),
            2
        );
        let until = search(&conn, "message", 10, None, None, None, day).unwrap();
        assert_eq!(until.len(), 3);
        // A date-time bound is inclusive and compared as before.
        let until = Some("2024-06-30T00:00:00.000Z");
        assert_eq!(
            search(&conn, "message", 10, None, None, None, until)
                .unwrap()
                .len(),
            2
        );
    }

    #[test]
    fn test_search_empty_query() {
        let (conn, _tmp) = setup_db();
        upsert_session(&conn, "s1", "proj", None).unwrap();
        insert_message(&conn, "s1", Some("u1"), "user", "hello", None).unwrap();

        let results = search(&conn, "", 10, None, None, None, None).unwrap();
        assert!(results.is_empty());

        let results = search(&conn, "   ", 10, None, None, None, None).unwrap();
        assert!(results.is_empty());
    }

    #[test]
    fn test_project_filter_with_slash() {
        let (conn, _tmp) = setup_db();
        upsert_session(&conn, "s1", "-home-user-ghq-github-com-owner-repo", None).unwrap();
        insert_message(&conn, "s1", Some("u1"), "user", "test msg", None).unwrap();

        // Filter with formatted name "owner/repo"
        let results = search(&conn, "test", 10, Some("owner/repo"), None, None, None).unwrap();
        assert_eq!(results.len(), 1);

        // Filter with just "repo"
        let results = search(&conn, "test", 10, Some("repo"), None, None, None).unwrap();
        assert_eq!(results.len(), 1);
    }

    #[test]
    fn test_search_with_fills_limit_after_dropping_hits() {
        // Short rows rank first; they are the ones the filter drops.
        let mut messages = vec!["[tool_use: Bash] sqlite"; 5];
        messages.extend([
            "notes about sqlite and other things",
            "more sqlite notes here",
        ]);
        let (conn, _tmp) = db_with(&messages);
        let keep = |r: &mut SearchResult| !r.content.starts_with("[tool_use: ");
        let filter = SearchFilter::default();

        let all = search(&conn, "sqlite", 5, None, None, None, None).unwrap();
        assert!(all.iter().all(|r| r.content.starts_with("[tool_use: ")));

        let results = search_with(&conn, "sqlite", 2, &filter, keep).unwrap();
        assert_eq!(results.len(), 2);
        assert!(results.iter().all(|r| r.content.contains("notes")));
        assert_eq!(
            search_with(&conn, "sqlite", 1, &filter, keep)
                .unwrap()
                .len(),
            1
        );
        assert_eq!(
            search_with(&conn, "sqlite", 10, &filter, keep)
                .unwrap()
                .len(),
            2
        );
        assert!(search_with(&conn, "sqlite", 0, &filter, keep)
            .unwrap()
            .is_empty());

        // `keep` may rewrite the hit it returns.
        let results = search_with(&conn, "notes", 10, &filter, |r| {
            r.content = r.content.to_uppercase();
            true
        })
        .unwrap();
        assert!(results.iter().all(|r| r.content.contains("NOTES")));
    }

    #[test]
    fn test_delete_session() {
        let (conn, _tmp) = setup_db();
        upsert_session(&conn, "s1", "proj", None).unwrap();
        insert_message(&conn, "s1", Some("u1"), "user", "msg1", None).unwrap();
        insert_message(&conn, "s1", Some("u2"), "assistant", "msg2", None).unwrap();

        let deleted = delete_session(&conn, "s1").unwrap();
        assert_eq!(deleted, 2);

        let (sessions, messages) = stats(&conn).unwrap();
        assert_eq!(sessions, 0);
        assert_eq!(messages, 0);
    }

    #[test]
    fn test_list_sessions_with_date_filter() {
        let (conn, _tmp) = setup_db();
        upsert_session(&conn, "s1", "proj", Some("2024-01-15T00:00:00Z")).unwrap();
        upsert_session(&conn, "s2", "proj", Some("2024-06-15T00:00:00Z")).unwrap();
        insert_message(&conn, "s1", Some("u1"), "user", "old session", None).unwrap();
        insert_message(&conn, "s2", Some("u2"), "user", "new session", None).unwrap();

        let sessions = list_sessions(&conn, 100, None, Some("2024-03-01"), None).unwrap();
        assert_eq!(sessions.len(), 1);
        assert_eq!(sessions[0].session_id, "s2");

        let sessions = list_sessions(&conn, 100, None, None, Some("2024-03-01")).unwrap();
        assert_eq!(sessions.len(), 1);
        assert_eq!(sessions[0].session_id, "s1");

        let day = Some("2024-06-15");
        let sessions = list_sessions(&conn, 100, None, day, day).unwrap();
        assert_eq!(sessions.len(), 1);
        assert_eq!(sessions[0].session_id, "s2");
        let sessions = list_sessions(&conn, 100, None, None, Some("2024-01-15")).unwrap();
        assert_eq!(sessions.len(), 1);
        assert_eq!(sessions[0].session_id, "s1");
    }

    #[test]
    fn test_insert_without_uuid() {
        let (conn, _tmp) = setup_db();
        upsert_session(&conn, "s1", "proj", None).unwrap();
        let inserted = insert_message(&conn, "s1", None, "user", "msg1", None).unwrap();
        assert!(inserted);
        // Without uuid, duplicate check is skipped, so second insert also succeeds
        let inserted = insert_message(&conn, "s1", None, "user", "msg2", None).unwrap();
        assert!(inserted);

        let (_, count) = stats(&conn).unwrap();
        assert_eq!(count, 2);
    }
}
