use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use anyhow::Context;
use chrono::{DateTime, Utc};
use rusqlite::{Connection, OpenFlags, OptionalExtension};
use serde_json::Value;

use crate::model::{Message, Provider, Role, SessionSummary, Transcript};

use super::Scanner;
use super::util::{clean_recorded_title, file_mtime, title_from_text, unix_to_utc};

pub struct OpenCodeScanner {
    root: PathBuf,
}

impl OpenCodeScanner {
    pub fn new(root: PathBuf) -> Self {
        Self { root }
    }
}

impl Scanner for OpenCodeScanner {
    fn provider(&self) -> Provider {
        Provider::OpenCode
    }

    fn scan(&self) -> anyhow::Result<Vec<SessionSummary>> {
        let mut sessions = Vec::new();
        let mut seen = HashSet::new();
        let mut has_v2 = false;
        if let Some(db_path) = db_path(&self.root) {
            let (found, v2) = scan_db(&db_path)
                .with_context(|| format!("scan OpenCode database {}", db_path.display()))?;
            has_v2 = v2;
            for session in found {
                seen.insert(session.session_id.clone());
                sessions.push(session);
            }
        }
        for mut session in scan_storage(&self.root.join("storage"), &seen) {
            // V2 keeps old storage after migration; a missing V2 session may have
            // been deleted and cannot safely be claimed as resumable.
            if has_v2 {
                session.resumable = false;
            }
            sessions.push(session);
        }
        Ok(sessions)
    }

    fn load(&self, summary: &SessionSummary) -> anyhow::Result<Transcript> {
        if summary.source.file_name().and_then(|name| name.to_str()) == Some("opencode.db") {
            load_db(&summary.source, summary)
                .with_context(|| format!("load opencode session {}", summary.session_id))
        } else {
            load_storage(&summary.source, summary)
                .with_context(|| format!("load opencode session {}", summary.session_id))
        }
    }

    fn load_many(&self, summaries: &[SessionSummary]) -> anyhow::Result<Vec<Transcript>> {
        let mut databases: HashMap<PathBuf, SnapshotDb> = HashMap::new();
        let mut transcripts = Vec::with_capacity(summaries.len());
        for summary in summaries {
            let result =
                if summary.source.file_name().and_then(|n| n.to_str()) == Some("opencode.db") {
                    if !databases.contains_key(&summary.source) {
                        databases.insert(summary.source.clone(), snapshot_db(&summary.source)?);
                    }
                    load_db_connection(databases[&summary.source].connection(), summary)
                } else {
                    load_storage(&summary.source, summary)
                };
            transcripts.push(
                result.with_context(|| format!("load opencode session {}", summary.session_id))?,
            );
        }
        Ok(transcripts)
    }
}

#[cfg(feature = "gui")]
pub(crate) fn child_count(root: &Path, summary: &SessionSummary) -> anyhow::Result<usize> {
    const UNKNOWN: &str = "can't tell whether it has sub-agent sessions; delete it from OpenCode";
    anyhow::ensure!(
        summary.source.file_name().and_then(|n| n.to_str()) == Some("opencode.db"),
        "{UNKNOWN}"
    );
    let path = db_path(root).context(UNKNOWN)?;
    let db = snapshot_db(&path).context(UNKNOWN)?;
    let conn = db.connection();
    if is_v2_session(conn, &summary.session_id).context(UNKNOWN)? {
        anyhow::bail!("OpenCode 2 session deletion is not supported; delete it from OpenCode");
    }
    anyhow::ensure!(columns(conn, "session").contains("parent_id"), "{UNKNOWN}");
    conn.query_row(
        "SELECT COUNT(*) FROM session WHERE parent_id = ?1",
        [&summary.session_id],
        |row| row.get::<_, i64>(0),
    )
    .context(UNKNOWN)
    .and_then(|count| usize::try_from(count).context(UNKNOWN))
}

fn db_path(root: &Path) -> Option<PathBuf> {
    let path = root.join("opencode.db");
    path.is_file().then_some(path)
}

/// Owns the private copy of an OpenCode database. The connection is closed
/// before the directory is removed.
struct SnapshotDb {
    conn: Option<Connection>,
    dir: PathBuf,
}

impl SnapshotDb {
    fn connection(&self) -> &Connection {
        self.conn.as_ref().expect("snapshot connection open")
    }
}

impl Drop for SnapshotDb {
    fn drop(&mut self) {
        self.conn.take();
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// Copy `opencode.db` and `opencode.db-wal` (if present) once, then open the
/// copy. A read-only open of a live WAL database still creates and updates
/// `opencode.db-shm` next to the real file; the copy keeps uncheckpointed
/// frames and those writes stay in the temp directory.
fn snapshot_db(src: &Path) -> anyhow::Result<SnapshotDb> {
    let dir = unique_snapshot_dir()?;
    match copy_and_open(src, &dir) {
        Ok(conn) => Ok(SnapshotDb {
            conn: Some(conn),
            dir,
        }),
        Err(error) => {
            let _ = std::fs::remove_dir_all(&dir);
            Err(error)
        }
    }
}

fn unique_snapshot_dir() -> anyhow::Result<PathBuf> {
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let base = std::env::temp_dir();
    for _ in 0..1000 {
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = base.join(format!("t3-import-opencode-{}-{n}", std::process::id()));
        let mut builder = std::fs::DirBuilder::new();
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            builder.mode(0o700);
        }
        match builder.create(&dir) {
            Ok(()) => return Ok(dir),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(error) => {
                return Err(error).with_context(|| format!("create {}", dir.display()));
            }
        }
    }
    anyhow::bail!("could not create a private opencode snapshot directory")
}

fn copy_and_open(src: &Path, dir: &Path) -> anyhow::Result<Connection> {
    let file_name = src.file_name().context("opencode database file name")?;
    let dest = dir.join(file_name);
    let mut wal_name = file_name.to_os_string();
    wal_name.push("-wal");
    let wal_src = src.with_file_name(&wal_name);
    let before = (file_stamp(src)?, file_stamp(&wal_src)?);
    anyhow::ensure!(before.0.is_some(), "OpenCode database disappeared");
    std::fs::copy(src, &dest).with_context(|| format!("copy {}", src.display()))?;
    if before.1.is_some() {
        std::fs::copy(&wal_src, dir.join(&wal_name))
            .with_context(|| format!("copy {}", wal_src.display()))?;
    }
    anyhow::ensure!(
        before == (file_stamp(src)?, file_stamp(&wal_src)?),
        "OpenCode database changed while taking a snapshot; try again when it is idle"
    );
    open_readonly(&dest)
}

fn file_stamp(path: &Path) -> anyhow::Result<Option<(u64, std::time::SystemTime)>> {
    match std::fs::metadata(path) {
        Ok(metadata) => Ok(Some((metadata.len(), metadata.modified()?))),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error.into()),
    }
}

/// Opens the private copy made by the caller. Plain path, no URI: SQLite may
/// create its `-shm` next to the copy, which is ours to throw away.
fn open_readonly(path: &Path) -> anyhow::Result<Connection> {
    let conn = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)
        .with_context(|| format!("open {}", path.display()))?;
    let _ = conn.busy_timeout(std::time::Duration::from_millis(500));
    let _ = conn.pragma_update(None, "query_only", "ON");
    Ok(conn)
}

#[cfg(test)]
fn sqlite_uri(path: &Path, query: &str) -> String {
    let absolute = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
    let mut raw = absolute.to_string_lossy().replace('\\', "/");
    // Windows verbatim prefix from canonicalize: \\?\C:\x -> C:/x
    if let Some(rest) = raw.strip_prefix("//?/") {
        raw = rest.to_string();
    }
    let mut encoded = String::new();
    for ch in raw.chars() {
        match ch {
            '%' => encoded.push_str("%25"),
            '?' => encoded.push_str("%3f"),
            '#' => encoded.push_str("%23"),
            other => encoded.push(other),
        }
    }
    if !encoded.starts_with('/') {
        encoded.insert(0, '/'); // drive letter: file:///C:/x
    }
    format!("file://{encoded}?{query}")
}

fn columns(conn: &Connection, table: &str) -> HashSet<String> {
    let mut names = HashSet::new();
    let Ok(mut statement) = conn.prepare(&format!("PRAGMA table_info({table})")) else {
        return names;
    };
    let Ok(rows) = statement.query_map([], |row| row.get::<_, String>(1)) else {
        return names;
    };
    for name in rows.flatten() {
        names.insert(name);
    }
    names
}

fn scan_db(path: &Path) -> anyhow::Result<(Vec<SessionSummary>, bool)> {
    let db = snapshot_db(path)?;
    let conn = db.connection();
    let has_v2 = !columns(conn, "session_v2").is_empty();
    let mut sessions = scan_v2_db(conn, path)?;
    let seen: HashSet<_> = sessions.iter().map(|s| s.session_id.clone()).collect();
    sessions.extend(
        scan_legacy_db(conn, path)?
            .into_iter()
            .filter(|s| !seen.contains(&s.session_id))
            .map(|mut s| {
                if has_v2 {
                    s.resumable = false;
                }
                s
            }),
    );
    Ok((sessions, has_v2))
}

fn is_v2_session(conn: &Connection, id: &str) -> anyhow::Result<bool> {
    if columns(conn, "session_v2").is_empty() {
        return Ok(false);
    }
    Ok(conn
        .query_row("SELECT 1 FROM session_v2 WHERE id = ?1", [id], |_| Ok(()))
        .optional()?
        .is_some())
}

/// OpenCode 2 stores message bodies separately from session metadata. In
/// particular, the assistant's `content` in session_message is often empty;
/// its text parts live in session_part ordered by ordinal.
fn scan_v2_db(conn: &Connection, path: &Path) -> anyhow::Result<Vec<SessionSummary>> {
    if columns(conn, "session_v2").is_empty() {
        return Ok(Vec::new());
    }
    for (table, required) in [
        (
            "session_message",
            &["id", "session_id", "type", "seq", "time_created", "data"][..],
        ),
        (
            "session_part",
            &["message_id", "session_id", "ordinal", "type", "data"][..],
        ),
    ] {
        let found = columns(conn, table);
        anyhow::ensure!(
            required.iter().all(|name| found.contains(*name)),
            "unsupported OpenCode 2 {table} schema"
        );
    }
    // Counting text requires parsing every message and part, including potentially
    // huge tool transcripts. Compute an exact count only when loading a session.
    let mut stmt = conn
        .prepare("SELECT id, directory, title, time_created, time_updated, model FROM session_v2")
        .context("unsupported OpenCode 2 session schema")?;
    let rows = stmt.query_map([], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, Option<String>>(2)?,
            row.get::<_, i64>(3)?,
            row.get::<_, i64>(4)?,
            row.get::<_, Option<String>>(5)?,
        ))
    })?;
    let mut sessions = Vec::new();
    for row in rows {
        let (id, directory, title, created, updated, model) = row?;
        if id.trim().is_empty() {
            continue;
        }
        sessions.push(SessionSummary {
            provider: Provider::OpenCode,
            session_id: id.clone(),
            cwd: PathBuf::from(directory),
            title: title
                .as_deref()
                .and_then(clean_recorded_title)
                .unwrap_or_else(|| "Untitled".into()),
            created_at: unix_to_utc(created),
            updated_at: unix_to_utc(updated),
            message_count: None,
            model: model.as_deref().and_then(normalize_v2_model),
            source: path.to_path_buf(),
            resumable: true,
        });
    }
    Ok(sessions)
}

fn normalize_v2_model(raw: &str) -> Option<String> {
    let model: Value = serde_json::from_str(raw).ok()?;
    let id = model.get("id")?.as_str()?.trim();
    let provider = model.get("providerID")?.as_str()?.trim();
    if id.is_empty() || provider.is_empty() {
        return None;
    }
    Some(format!("{provider}/{id}"))
}

fn scan_legacy_db(conn: &Connection, path: &Path) -> anyhow::Result<Vec<SessionSummary>> {
    let session_cols = columns(conn, "session");
    if !session_cols.contains("id") || !session_cols.contains("directory") {
        return Ok(Vec::new());
    }
    let model_sql = if session_cols.contains("model") {
        "model"
    } else {
        "NULL"
    };
    let exclude_v2 = if columns(conn, "session_v2").contains("id") {
        " WHERE NOT EXISTS (SELECT 1 FROM session_v2 v WHERE v.id = session.id)"
    } else {
        ""
    };
    let sql = format!(
        "SELECT id, directory, title, time_created, time_updated, {model_sql} FROM session{exclude_v2}"
    );
    let mut statement = conn.prepare(&sql)?;
    let mut rows = statement.query([])?;
    let mut raw_rows = Vec::new();
    while let Some(row) = rows.next()? {
        raw_rows.push((
            row.get::<_, Option<String>>(0)?,
            row.get::<_, Option<String>>(1)?,
            row.get::<_, Option<String>>(2)?,
            row.get::<_, Option<i64>>(3)?,
            row.get::<_, Option<i64>>(4)?,
            row.get::<_, Option<String>>(5)?,
        ));
    }
    drop(rows);
    drop(statement);
    if raw_rows.is_empty() {
        return Ok(Vec::new());
    }
    let counts = message_counts(conn)?;
    let mut sessions = Vec::new();
    for (id, directory, title, created, updated, model) in raw_rows {
        let Some(id) = id.filter(|id| !id.trim().is_empty()) else {
            continue;
        };
        let directory = directory.unwrap_or_default();
        let created = created.unwrap_or(0);
        let updated = updated.unwrap_or(created);
        let recorded = clean_recorded_title(title.as_deref().unwrap_or(""));
        let title = match recorded {
            Some(title) => title,
            None => match first_user_text(conn, &id)? {
                Some(text) => title_from_text(&text),
                None => "Untitled".to_string(),
            },
        };
        let model = match model.as_deref().and_then(normalize_model) {
            Some(model) => Some(model),
            None => last_message_model(conn, &id)?,
        };
        sessions.push(SessionSummary {
            provider: Provider::OpenCode,
            session_id: id.clone(),
            cwd: PathBuf::from(directory),
            title,
            created_at: unix_to_utc(created),
            updated_at: unix_to_utc(updated),
            message_count: counts.get(&id).copied(),
            model,
            source: path.to_path_buf(),
            resumable: true,
        });
    }
    Ok(sessions)
}

fn message_counts(conn: &Connection) -> anyhow::Result<HashMap<String, usize>> {
    let mut statement = conn.prepare(
        "
        SELECT m.session_id, m.id, m.data, p.data
        FROM message m
        JOIN part p ON p.message_id = m.id
        ",
    )?;
    let mut rows = statement.query([])?;
    let mut seen: HashMap<String, HashSet<String>> = HashMap::new();
    while let Some(row) = rows.next()? {
        let session_id: String = row.get(0)?;
        let message_id: String = row.get(1)?;
        let message_data: String = row.get(2)?;
        let part_data: String = row.get(3)?;
        let Some(message) = parse_data(&message_data) else {
            continue;
        };
        let Some(part) = parse_data(&part_data) else {
            continue;
        };
        let role = message.get("role").and_then(Value::as_str);
        if role != Some("user") && role != Some("assistant") {
            continue;
        }
        if text_part(&part).is_none() {
            continue;
        }
        seen.entry(session_id).or_default().insert(message_id);
    }
    Ok(seen
        .into_iter()
        .map(|(session_id, ids)| (session_id, ids.len()))
        .collect())
}

fn first_user_text(conn: &Connection, session_id: &str) -> anyhow::Result<Option<String>> {
    let mut statement = conn.prepare(
        "
        SELECT m.data, p.data
        FROM message m
        JOIN part p ON p.message_id = m.id
        WHERE m.session_id = ?1
        ORDER BY m.time_created, m.id, p.time_created, p.id
        ",
    )?;
    let mut rows = statement.query([session_id])?;
    while let Some(row) = rows.next()? {
        let message_data: String = row.get(0)?;
        let part_data: String = row.get(1)?;
        let Some(message) = parse_data(&message_data) else {
            continue;
        };
        if message.get("role").and_then(Value::as_str) != Some("user") {
            continue;
        }
        let Some(part) = parse_data(&part_data) else {
            continue;
        };
        if let Some(text) = text_part(&part) {
            return Ok(Some(text));
        }
    }
    Ok(None)
}

fn last_message_model(conn: &Connection, session_id: &str) -> anyhow::Result<Option<String>> {
    let mut statement = conn.prepare(
        "
        SELECT data
        FROM message
        WHERE session_id = ?1
        ORDER BY time_created DESC, id DESC
        ",
    )?;
    let mut rows = statement.query([session_id])?;
    while let Some(row) = rows.next()? {
        let data: String = row.get(0)?;
        let Some(value) = parse_data(&data) else {
            continue;
        };
        if value.get("role").and_then(Value::as_str) != Some("assistant") {
            continue;
        }
        let Some(model) = value.get("modelID").and_then(Value::as_str) else {
            continue;
        };
        let model = model.trim();
        if !model.is_empty() {
            return Ok(Some(model.to_string()));
        }
    }
    Ok(None)
}

fn parse_data(raw: &str) -> Option<Value> {
    serde_json::from_str(raw).ok()
}

fn text_part(value: &Value) -> Option<String> {
    if value.get("type").and_then(Value::as_str) != Some("text") {
        return None;
    }
    let text = value.get("text").and_then(Value::as_str)?;
    if text.trim().is_empty() {
        None
    } else {
        Some(text.to_string())
    }
}

fn normalize_model(raw: &str) -> Option<String> {
    let raw = raw.trim();
    if raw.is_empty() {
        return None;
    }
    if raw.starts_with('{') {
        let value: Value = serde_json::from_str(raw).ok()?;
        let id = value.get("id").and_then(Value::as_str)?.trim();
        if id.is_empty() {
            None
        } else {
            Some(id.to_string())
        }
    } else {
        Some(raw.to_string())
    }
}

fn load_db(path: &Path, summary: &SessionSummary) -> anyhow::Result<Transcript> {
    let db = snapshot_db(path)?;
    load_db_connection(db.connection(), summary)
}

fn load_db_connection(conn: &Connection, summary: &SessionSummary) -> anyhow::Result<Transcript> {
    if is_v2_session(conn, &summary.session_id)? {
        return load_v2_db(conn, summary);
    }
    anyhow::ensure!(
        !summary.resumable || columns(conn, "session_v2").is_empty(),
        "OpenCode 2 session no longer exists; scan again"
    );
    let mut messages_meta = Vec::new();
    {
        let mut statement = conn.prepare(
            "
            SELECT id, time_created, data
            FROM message
            WHERE session_id = ?1
            ORDER BY time_created, id
            ",
        )?;
        let mut rows = statement.query([&summary.session_id])?;
        while let Some(row) = rows.next()? {
            let id: String = row.get(0)?;
            let created: i64 = row.get(1)?;
            let data: String = row.get(2)?;
            let Some(value) = parse_data(&data) else {
                continue;
            };
            let role = value
                .get("role")
                .and_then(Value::as_str)
                .map(str::to_string);
            messages_meta.push((id, created, role));
        }
    }
    let mut parts: HashMap<String, Vec<String>> = HashMap::new();
    {
        let mut statement = conn.prepare(
            "
            SELECT message_id, data
            FROM part
            WHERE session_id = ?1
            ORDER BY time_created, id
            ",
        )?;
        let mut rows = statement.query([&summary.session_id])?;
        while let Some(row) = rows.next()? {
            let message_id: String = row.get(0)?;
            let data: String = row.get(1)?;
            let Some(value) = parse_data(&data) else {
                continue;
            };
            let Some(text) = text_part(&value) else {
                continue;
            };
            parts.entry(message_id).or_default().push(text);
        }
    }
    let mut messages = Vec::new();
    let mut model = summary.model.clone();
    for (id, created, role) in messages_meta {
        let role = match role.as_deref() {
            Some("user") => Role::User,
            Some("assistant") => Role::Assistant,
            _ => continue,
        };
        let Some(chunks) = parts.get(&id) else {
            continue;
        };
        let text = chunks.join("\n");
        if text.trim().is_empty() {
            continue;
        }
        messages.push(Message {
            role,
            text,
            created_at: unix_to_utc(created),
        });
    }
    if model.is_none() {
        model = last_message_model(conn, &summary.session_id)?;
    }
    let mut summary = summary.clone();
    if summary.title.trim().is_empty() || summary.title == "Untitled" {
        if let Some(text) = messages.iter().find(|message| message.role == Role::User) {
            summary.title = title_from_text(&text.text);
        }
    }
    summary.model = model;
    summary.message_count = Some(messages.len());
    Ok(Transcript { summary, messages })
}

fn load_v2_db(conn: &Connection, summary: &SessionSummary) -> anyhow::Result<Transcript> {
    let mut parts: HashMap<String, Vec<String>> = HashMap::new();
    let mut stmt = conn.prepare(
        "SELECT message_id, data FROM session_part WHERE session_id = ?1 AND type = 'text' ORDER BY message_id, ordinal"
    )?;
    let rows = stmt.query_map([&summary.session_id], |r| {
        Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
    })?;
    for row in rows {
        let (id, raw) = row?;
        let value: Value = serde_json::from_str(&raw).context("invalid OpenCode 2 text part")?;
        anyhow::ensure!(
            value.get("type").and_then(Value::as_str) == Some("text"),
            "unsupported OpenCode 2 text part type"
        );
        let text = value
            .get("text")
            .and_then(Value::as_str)
            .context("OpenCode 2 text part is missing text")?;
        if !text.trim().is_empty() {
            parts.entry(id).or_default().push(text.to_owned());
        }
    }
    let mut stmt = conn.prepare(
        "SELECT id, type, time_created, data FROM session_message WHERE session_id = ?1 AND type IN ('user', 'assistant') ORDER BY seq, id"
    )?;
    let rows = stmt.query_map([&summary.session_id], |r| {
        Ok((
            r.get::<_, String>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, i64>(2)?,
            r.get::<_, String>(3)?,
        ))
    })?;
    let mut messages = Vec::new();
    let mut model = summary.model.clone();
    for row in rows {
        let (id, kind, created, raw) = row?;
        let value: Value = serde_json::from_str(&raw).context("invalid OpenCode 2 message")?;
        let (role, text) = if kind == "user" {
            (
                Role::User,
                value
                    .get("text")
                    .and_then(Value::as_str)
                    .context("OpenCode 2 user message is missing text")?
                    .to_owned(),
            )
        } else {
            if summary.model.is_none() {
                if let Some(found) = value
                    .get("model")
                    .and_then(|v| normalize_v2_model(&v.to_string()))
                {
                    model = Some(found);
                }
            }
            let chunks = parts.remove(&id).unwrap_or_else(|| {
                value
                    .get("content")
                    .and_then(Value::as_array)
                    .map(|items| items.iter().filter_map(text_part).collect())
                    .unwrap_or_default()
            });
            (Role::Assistant, chunks.join("\n"))
        };
        if !text.trim().is_empty() {
            messages.push(Message {
                role,
                text,
                created_at: unix_to_utc(created),
            });
        }
    }
    let mut summary = summary.clone();
    if summary.title == "Untitled" {
        if let Some(message) = messages.iter().find(|m| m.role == Role::User) {
            summary.title = title_from_text(&message.text);
        }
    }
    summary.model = model;
    summary.message_count = Some(messages.len());
    Ok(Transcript { summary, messages })
}

fn scan_storage(storage: &Path, seen: &HashSet<String>) -> Vec<SessionSummary> {
    let mut sessions = Vec::new();
    let session_root = storage.join("session");
    let Ok(projects) = std::fs::read_dir(&session_root) else {
        return sessions;
    };
    for project in projects.flatten() {
        let Ok(kind) = project.file_type() else {
            continue;
        };
        if !kind.is_dir() {
            continue;
        }
        let Ok(files) = std::fs::read_dir(project.path()) else {
            continue;
        };
        for file in files.flatten() {
            let path = file.path();
            if path.extension().and_then(|ext| ext.to_str()) != Some("json") {
                continue;
            }
            let Some(session) = scan_storage_session(&path, storage, seen) else {
                continue;
            };
            sessions.push(session);
        }
    }
    sessions
}

fn scan_storage_session(
    path: &Path,
    storage: &Path,
    seen: &HashSet<String>,
) -> Option<SessionSummary> {
    let value: Value = serde_json::from_str(&std::fs::read_to_string(path).ok()?).ok()?;
    let id = value
        .get("id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|id| !id.is_empty())?;
    if seen.contains(id) {
        return None;
    }
    let directory = value.get("directory").and_then(Value::as_str).unwrap_or("");
    let created = value
        .pointer("/time/created")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let updated = value
        .pointer("/time/updated")
        .and_then(Value::as_i64)
        .unwrap_or(created);
    let messages = storage_messages(storage, id, unix_to_utc(created));
    let recorded = value
        .get("title")
        .and_then(Value::as_str)
        .and_then(clean_recorded_title);
    let title = recorded.unwrap_or_else(|| {
        messages
            .iter()
            .find(|message| message.role == Role::User)
            .map(|message| title_from_text(&message.text))
            .unwrap_or_else(|| "Untitled".to_string())
    });
    let model = messages_model(storage, id);
    let mtime = file_mtime(path);
    Some(SessionSummary {
        provider: Provider::OpenCode,
        session_id: id.to_string(),
        cwd: PathBuf::from(directory),
        title,
        created_at: if created == 0 {
            mtime
        } else {
            unix_to_utc(created)
        },
        updated_at: if updated == 0 {
            mtime
        } else {
            unix_to_utc(updated)
        },
        message_count: Some(messages.len()),
        model,
        source: path.to_path_buf(),
        resumable: true,
    })
}

fn load_storage(path: &Path, summary: &SessionSummary) -> anyhow::Result<Transcript> {
    let storage = path
        .parent()
        .and_then(|parent| parent.parent())
        .and_then(|parent| parent.parent())
        .context("opencode storage session path")?
        .to_path_buf();
    // storage/session/<project>/<id>.json → storage is three parents up.
    let messages = storage_messages(&storage, &summary.session_id, summary.created_at);
    let mut summary = summary.clone();
    summary.message_count = Some(messages.len());
    if summary.model.is_none() {
        summary.model = messages_model(&storage, &summary.session_id);
    }
    if let Some(text) = messages.iter().find(|message| message.role == Role::User) {
        if summary.title == "Untitled" {
            summary.title = title_from_text(&text.text);
        }
    }
    Ok(Transcript { summary, messages })
}

fn storage_messages(storage: &Path, session_id: &str, fallback: DateTime<Utc>) -> Vec<Message> {
    let message_dir = storage.join("message").join(session_id);
    let Ok(entries) = std::fs::read_dir(&message_dir) else {
        return Vec::new();
    };
    let mut metas = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|ext| ext.to_str()) != Some("json") {
            continue;
        }
        let Ok(text) = std::fs::read_to_string(&path) else {
            continue;
        };
        let Ok(value) = serde_json::from_str::<Value>(&text) else {
            continue;
        };
        let Some(id) = value.get("id").and_then(Value::as_str).map(str::to_string) else {
            continue;
        };
        let role = value
            .get("role")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let created = value
            .pointer("/time/created")
            .and_then(Value::as_i64)
            .unwrap_or(0);
        metas.push((created, id, role));
    }
    metas.sort();
    let mut messages = Vec::new();
    for (created, id, role) in metas {
        let role = match role.as_str() {
            "user" => Role::User,
            "assistant" => Role::Assistant,
            _ => continue,
        };
        let text = storage_part_text(storage, &id);
        if text.trim().is_empty() {
            continue;
        }
        let at = if created == 0 {
            fallback
        } else {
            unix_to_utc(created)
        };
        messages.push(Message {
            role,
            text,
            created_at: at,
        });
    }
    messages
}

fn storage_part_text(storage: &Path, message_id: &str) -> String {
    let dir = storage.join("part").join(message_id);
    let Ok(entries) = std::fs::read_dir(&dir) else {
        return String::new();
    };
    let mut parts = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|ext| ext.to_str()) != Some("json") {
            continue;
        }
        let Ok(text) = std::fs::read_to_string(&path) else {
            continue;
        };
        let Ok(value) = serde_json::from_str::<Value>(&text) else {
            continue;
        };
        if value.get("type").and_then(Value::as_str) != Some("text") {
            continue;
        }
        let Some(body) = value.get("text").and_then(Value::as_str) else {
            continue;
        };
        if body.trim().is_empty() {
            continue;
        }
        let order = value
            .pointer("/time/start")
            .and_then(Value::as_i64)
            .unwrap_or(0);
        let name = path
            .file_stem()
            .and_then(|stem| stem.to_str())
            .unwrap_or("")
            .to_string();
        parts.push((order, name, body.to_string()));
    }
    parts.sort();
    parts
        .into_iter()
        .map(|(_, _, text)| text)
        .collect::<Vec<_>>()
        .join("\n")
}

fn messages_model(storage: &Path, session_id: &str) -> Option<String> {
    let message_dir = storage.join("message").join(session_id);
    let entries = std::fs::read_dir(&message_dir).ok()?;
    let mut found = None;
    let mut best = i64::MIN;
    for entry in entries.flatten() {
        let Ok(text) = std::fs::read_to_string(entry.path()) else {
            continue;
        };
        let Ok(value) = serde_json::from_str::<Value>(&text) else {
            continue;
        };
        if value.get("role").and_then(Value::as_str) != Some("assistant") {
            continue;
        }
        let Some(model) = value.get("modelID").and_then(Value::as_str) else {
            continue;
        };
        if model.trim().is_empty() {
            continue;
        }
        let created = value
            .pointer("/time/created")
            .and_then(Value::as_i64)
            .unwrap_or(0);
        if created >= best {
            best = created;
            found = Some(model.to_string());
        }
    }
    found
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture() -> OpenCodeScanner {
        OpenCodeScanner::new(
            PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/opencode"),
        )
    }

    fn by_id(sessions: &[SessionSummary], id: &str) -> SessionSummary {
        sessions
            .iter()
            .find(|session| session.session_id == id)
            .cloned()
            .unwrap_or_else(|| panic!("missing {id}"))
    }

    #[test]
    fn scans_database_and_legacy_storage() {
        let sessions = fixture().scan().unwrap();
        let ids: Vec<_> = sessions
            .iter()
            .map(|session| session.session_id.as_str())
            .collect();
        assert_eq!(ids.iter().filter(|id| **id == "ses_db1").count(), 1);
        assert!(ids.contains(&"ses_notitle"));
        assert!(ids.contains(&"ses_legacy"));

        let db = by_id(&sessions, "ses_db1");
        assert_eq!(db.title, "Database session");
        assert_eq!(db.cwd, PathBuf::from("/tmp/opencode-db"));
        assert_eq!(db.model.as_deref(), Some("gpt-6.1-sol"));
        assert_eq!(db.message_count, Some(2));
        assert!(db.resumable);
        assert!(db.source.ends_with("opencode.db"));

        let untitled = by_id(&sessions, "ses_notitle");
        assert_eq!(untitled.title, "Name this session from the prompt");
        assert_eq!(untitled.model.as_deref(), Some("muse-spark"));
        assert_eq!(untitled.message_count, Some(1));

        let legacy = by_id(&sessions, "ses_legacy");
        assert_eq!(legacy.title, "Legacy storage session");
        assert_eq!(legacy.cwd, PathBuf::from("/tmp/opencode-legacy"));
        assert_eq!(legacy.message_count, Some(2));
        assert!(legacy.source.ends_with("ses_legacy.json"));
    }

    #[test]
    fn loads_text_parts_only() {
        let scanner = fixture();
        let sessions = scanner.scan().unwrap();
        let db = scanner.load(&by_id(&sessions, "ses_db1")).unwrap();
        let texts: Vec<_> = db
            .messages
            .iter()
            .map(|message| (message.role, message.text.as_str()))
            .collect();
        assert_eq!(
            texts,
            vec![
                (Role::User, "Hello from the database"),
                (Role::Assistant, "Hi there")
            ]
        );
        assert_eq!(db.messages[0].created_at, unix_to_utc(1_700_000_001_000));

        let legacy = scanner.load(&by_id(&sessions, "ses_legacy")).unwrap();
        let texts: Vec<_> = legacy
            .messages
            .iter()
            .map(|message| (message.role, message.text.as_str()))
            .collect();
        assert_eq!(
            texts,
            vec![
                (Role::User, "Hello from storage"),
                (Role::Assistant, "Stored reply")
            ]
        );
    }

    #[test]
    fn v2_uses_inline_and_part_text_and_takes_precedence_over_v1() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("opencode.db");
        let db = Connection::open(&path)?;
        db.execute_batch(r#"
            CREATE TABLE session (id TEXT, directory TEXT, title TEXT, time_created INTEGER, time_updated INTEGER, model TEXT);
            CREATE TABLE message (id TEXT, session_id TEXT, time_created INTEGER, data TEXT);
            CREATE TABLE part (id TEXT, message_id TEXT, session_id TEXT, time_created INTEGER, data TEXT);
            INSERT INTO session VALUES ('ses_overlap', '/old', 'Old', 1, 1, NULL);
            INSERT INTO session VALUES ('ses_orphan', '/old', 'Orphan', 1, 1, NULL);
            CREATE TABLE session_v2 (id TEXT, directory TEXT, title TEXT, time_created INTEGER, time_updated INTEGER, model TEXT);
            CREATE TABLE session_message (id TEXT, session_id TEXT, type TEXT, seq INTEGER, time_created INTEGER, data TEXT);
            CREATE TABLE session_part (message_id TEXT, session_id TEXT, ordinal INTEGER, type TEXT, data TEXT);
            INSERT INTO session_v2 VALUES ('ses_overlap', '/new', 'New', 10, 20, '{"id":"model","providerID":"provider"}');
            INSERT INTO session_v2 VALUES ('ses_v2', '/new', NULL, 10, 20, NULL);
            INSERT INTO session_message VALUES ('m1', 'ses_overlap', 'user', 1, 10, '{"text":"question"}');
            INSERT INTO session_message VALUES ('m2', 'ses_overlap', 'assistant', 2, 11, '{"content":[{"type":"text","text":"inline"},{"type":"reasoning","text":"hidden"}]}');
            INSERT INTO session_message VALUES ('m3', 'ses_overlap', 'assistant', 3, 12, '{"content":[]}');
            INSERT INTO session_part VALUES ('m3', 'ses_overlap', 2, 'text', '{"type":"text","text":"second"}');
            INSERT INTO session_part VALUES ('m3', 'ses_overlap', 1, 'text', '{"type":"text","text":"first"}');
            INSERT INTO session_part VALUES ('m3', 'ses_overlap', 0, 'tool', '{"type":"tool","text":"hidden"}');
            INSERT INTO session_message VALUES ('m4', 'ses_overlap', 'synthetic', 4, 13, '{"text":"hidden"}');
        "#)?;
        drop(db);
        let scanner = OpenCodeScanner::new(dir.path().into());
        let sessions = scanner.scan()?;
        assert_eq!(sessions.len(), 3);
        assert!(!by_id(&sessions, "ses_orphan").resumable);
        let summary = by_id(&sessions, "ses_overlap");
        assert_eq!(summary.cwd, PathBuf::from("/new"));
        assert_eq!(summary.model.as_deref(), Some("provider/model"));
        assert_eq!(summary.message_count, None);
        let transcript = scanner.load(&summary)?;
        assert_eq!(
            transcript
                .messages
                .iter()
                .map(|m| m.text.as_str())
                .collect::<Vec<_>>(),
            vec!["question", "inline", "first\nsecond"]
        );
        assert_eq!(transcript.summary.message_count, Some(3));
        let batch = scanner.load_many(&[summary.clone(), by_id(&sessions, "ses_v2")])?;
        assert_eq!(batch.len(), 2);
        assert_eq!(batch[0].messages.len(), 3);
        assert!(batch[1].messages.is_empty());
        let db = Connection::open(&path)?;
        db.execute("DELETE FROM session_v2 WHERE id='ses_overlap'", [])?;
        drop(db);
        assert!(format!("{:#}", scanner.load(&summary).unwrap_err()).contains("no longer exists"));
        Ok(())
    }

    #[test]
    fn unsupported_v2_schema_is_not_silently_ignored() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let db = Connection::open(dir.path().join("opencode.db"))?;
        db.execute_batch("CREATE TABLE session_v2 (id TEXT);")?;
        drop(db);
        assert!(OpenCodeScanner::new(dir.path().into()).scan().is_err());
        Ok(())
    }

    #[test]
    fn missing_home_is_empty() {
        assert!(
            OpenCodeScanner::new(PathBuf::from("/no/such/opencode-home"))
                .scan()
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn skips_malformed_json_without_dropping_later_rows() {
        let scanner = OpenCodeScanner::new(
            PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/opencode-bad-json"),
        );
        let sessions = scanner.scan().unwrap();
        let summary = by_id(&sessions, "ses_badjson");
        assert_eq!(summary.message_count, Some(3));
        assert_eq!(summary.model.as_deref(), Some("after-model"));
        assert_eq!(summary.title, "Malformed rows");
        let transcript = scanner.load(&summary).unwrap();
        let texts: Vec<_> = transcript
            .messages
            .iter()
            .map(|message| (message.role, message.text.as_str()))
            .collect();
        assert_eq!(
            texts,
            vec![
                (Role::User, "kept before"),
                (Role::Assistant, "kept after"),
                (Role::User, "second prompt"),
            ]
        );
    }

    #[test]
    fn reads_uncheckpointed_wal_without_writing_beside_the_source() {
        let root =
            std::env::temp_dir().join(format!("t3-import-opencode-wal-src-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let source = root.join("opencode.db");
        let scratch = root.join("scratch.db");
        {
            let conn = Connection::open(&scratch).unwrap();
            conn.execute_batch(
                "
                PRAGMA journal_mode=WAL;
                PRAGMA wal_autocheckpoint=0;
                CREATE TABLE session (
                  id TEXT PRIMARY KEY,
                  directory TEXT NOT NULL,
                  title TEXT NOT NULL,
                  time_created INTEGER NOT NULL,
                  time_updated INTEGER NOT NULL,
                  model TEXT
                );
                CREATE TABLE message (
                  id TEXT PRIMARY KEY,
                  session_id TEXT NOT NULL,
                  time_created INTEGER NOT NULL,
                  data TEXT NOT NULL
                );
                CREATE TABLE part (
                  id TEXT PRIMARY KEY,
                  session_id TEXT NOT NULL,
                  message_id TEXT NOT NULL,
                  time_created INTEGER NOT NULL,
                  data TEXT NOT NULL
                );
                INSERT INTO session VALUES (
                  'ses_base', '/tmp/wal', 'Base', 1, 1, NULL
                );
                INSERT INTO message VALUES (
                  'msg_base', 'ses_base', 1, '{\"role\":\"user\"}'
                );
                INSERT INTO part VALUES (
                  'prt_base', 'ses_base', 'msg_base', 1,
                  '{\"type\":\"text\",\"text\":\"already checkpointed\"}'
                );
                ",
            )
            .unwrap();
            conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")
                .unwrap();
            conn.execute_batch(
                "
                INSERT INTO session VALUES (
                  'ses_wal', '/tmp/wal', 'Only in the wal', 2, 2, NULL
                );
                INSERT INTO message VALUES (
                  'msg_wal', 'ses_wal', 2, '{\"role\":\"user\"}'
                );
                INSERT INTO part VALUES (
                  'prt_wal', 'ses_wal', 'msg_wal', 2,
                  '{\"type\":\"text\",\"text\":\"uncheckpointed reply\"}'
                );
                ",
            )
            .unwrap();
            std::fs::copy(&scratch, &source).unwrap();
            let wal = scratch.with_file_name("scratch.db-wal");
            assert!(wal.is_file());
            assert!(wal.metadata().unwrap().len() > 0);
            std::fs::copy(&wal, root.join("opencode.db-wal")).unwrap();
        }
        let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_URI;
        let immutable =
            Connection::open_with_flags(sqlite_uri(&source, "mode=ro&immutable=1"), flags).unwrap();
        let visible: i64 = immutable
            .query_row(
                "SELECT COUNT(*) FROM session WHERE id = 'ses_wal'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(visible, 0, "ses_wal must live only in the copied wal");
        drop(immutable);

        let before = std::fs::read(&source).unwrap();
        let wal_before = std::fs::read(root.join("opencode.db-wal")).unwrap();
        assert!(!root.join("opencode.db-shm").exists());

        let (sessions, _) = scan_db(&source).unwrap();
        assert!(
            sessions
                .iter()
                .any(|session| session.session_id == "ses_wal")
        );
        assert!(
            sessions
                .iter()
                .any(|session| session.session_id == "ses_base")
        );
        let summary = sessions
            .iter()
            .find(|session| session.session_id == "ses_wal")
            .unwrap();
        assert_eq!(summary.message_count, Some(1));
        let transcript = load_db(&source, summary).unwrap();
        assert_eq!(transcript.messages.len(), 1);
        assert_eq!(transcript.messages[0].text, "uncheckpointed reply");

        assert_eq!(std::fs::read(&source).unwrap(), before);
        assert_eq!(
            std::fs::read(root.join("opencode.db-wal")).unwrap(),
            wal_before
        );
        assert!(!root.join("opencode.db-shm").exists());
        let _ = std::fs::remove_dir_all(&root);
    }
}
