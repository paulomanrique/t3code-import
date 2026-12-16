use super::{T3Home, payload};
use anyhow::{Context, bail};
use rusqlite::{Connection, OpenFlags, OptionalExtension};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use sysinfo::{Pid, System};

const GITHUB_REPO: &str = "paulomanrique/t3code-import";
/// The only columns the importer's INSERTs write, per table. Everything else in
/// the database — other columns, indexes, triggers, other tables — is ignored:
/// a schema change matters only if it touches what those INSERTs write.
pub(super) const WRITE_COLUMNS: &[(&str, &[(&str, &str)])] = &[
    (
        "orchestration_events",
        &[
            ("event_id", "TEXT"),
            ("aggregate_kind", "TEXT"),
            ("stream_id", "TEXT"),
            ("stream_version", "INTEGER"),
            ("event_type", "TEXT"),
            ("occurred_at", "TEXT"),
            ("command_id", "TEXT"),
            ("causation_event_id", "TEXT"),
            ("correlation_id", "TEXT"),
            ("actor_kind", "TEXT"),
            ("payload_json", "TEXT"),
            ("metadata_json", "TEXT"),
            ("application_event_version", "INTEGER"),
        ],
    ),
    (
        "orchestration_v2_projection_threads",
        &[
            ("thread_id", "TEXT"),
            ("project_id", "TEXT"),
            ("title", "TEXT"),
            ("default_provider", "TEXT"),
            ("runtime_mode", "TEXT"),
            ("interaction_mode", "TEXT"),
            ("active_provider_thread_id", "TEXT"),
            ("created_at", "TEXT"),
            ("updated_at", "TEXT"),
            ("archived_at", "TEXT"),
            ("deleted_at", "TEXT"),
            ("payload_json", "TEXT"),
            ("provider_instance_id", "TEXT"),
        ],
    ),
    (
        "orchestration_v2_projection_messages",
        &[
            ("message_id", "TEXT"),
            ("thread_id", "TEXT"),
            ("run_id", "TEXT"),
            ("node_id", "TEXT"),
            ("role", "TEXT"),
            ("streaming", "INTEGER"),
            ("created_at", "TEXT"),
            ("updated_at", "TEXT"),
            ("payload_json", "TEXT"),
        ],
    ),
    (
        "orchestration_v2_projection_turn_items",
        &[
            ("turn_item_id", "TEXT"),
            ("thread_id", "TEXT"),
            ("run_id", "TEXT"),
            ("node_id", "TEXT"),
            ("provider_thread_id", "TEXT"),
            ("provider_turn_id", "TEXT"),
            ("parent_item_id", "TEXT"),
            ("ordinal", "INTEGER"),
            ("type", "TEXT"),
            ("status", "TEXT"),
            ("updated_at", "TEXT"),
            ("payload_json", "TEXT"),
        ],
    ),
    (
        "orchestration_v2_turn_item_positions",
        &[
            ("thread_id", "TEXT"),
            ("turn_item_id", "TEXT"),
            ("ordinal", "INTEGER"),
        ],
    ),
    (
        "orchestration_v2_projection_provider_threads",
        &[
            ("provider_thread_id", "TEXT"),
            ("thread_id", "TEXT"),
            ("owner_node_id", "TEXT"),
            ("provider", "TEXT"),
            ("provider_session_id", "TEXT"),
            ("status", "TEXT"),
            ("first_run_ordinal", "INTEGER"),
            ("last_run_ordinal", "INTEGER"),
            ("updated_at", "TEXT"),
            ("payload_json", "TEXT"),
            ("driver", "TEXT"),
            ("provider_instance_id", "TEXT"),
        ],
    ),
    (
        "provider_session_runtime",
        &[
            ("thread_id", "TEXT"),
            ("provider_name", "TEXT"),
            ("adapter_key", "TEXT"),
            ("runtime_mode", "TEXT"),
            ("status", "TEXT"),
            ("last_seen_at", "TEXT"),
            ("resume_cursor_json", "TEXT"),
            ("runtime_payload_json", "TEXT"),
            ("provider_instance_id", "TEXT"),
        ],
    ),
    (
        "orchestration_v2_projection_metadata",
        &[
            ("projection_name", "TEXT"),
            ("schema_version", "INTEGER"),
            ("last_sequence", "INTEGER"),
            ("updated_at", "TEXT"),
        ],
    ),
];
/// Top-level JSON keys the writer emits per sampled payload kind, derived from
/// the `json!` payloads in writer.rs. A key emitted only sometimes (some
/// providers, some rows) is still listed. Native sampling projects each row
/// onto its kind's list before validating, so a type change in a field the
/// importer never writes cannot block imports.
pub(super) const WRITTEN_KEYS: &[(&str, &[&str])] = &[
    (
        "thread",
        &[
            "createdBy",
            "creationSource",
            "id",
            "projectId",
            "title",
            "providerInstanceId",
            "modelSelection",
            "runtimeMode",
            "interactionMode",
            "branch",
            "worktreePath",
            "linkedPullRequest",
            "branchPullRequest",
            "activeProviderThreadId",
            "historyOrigin",
            "lineage",
            "forkedFrom",
            "createdAt",
            "updatedAt",
            "archivedAt",
            "settledOverride",
            "settledAt",
            "unsettledAt",
            "snoozedUntil",
            "snoozedAt",
            "pinnedAt",
            "pinOrderKey",
            "activeOrderKey",
            "lastVisitedAt",
            "deletedAt",
        ],
    ),
    (
        "message",
        &[
            "createdBy",
            "creationSource",
            "id",
            "threadId",
            "runId",
            "nodeId",
            "role",
            "text",
            "attachments",
            "streaming",
            "createdAt",
            "updatedAt",
        ],
    ),
    (
        "user_message",
        &[
            "id",
            "threadId",
            "runId",
            "nodeId",
            "providerThreadId",
            "providerTurnId",
            "nativeItemRef",
            "parentItemId",
            "ordinal",
            "status",
            "title",
            "startedAt",
            "completedAt",
            "updatedAt",
            "type",
            "messageId",
            "text",
            "createdBy",
            "creationSource",
            "inputIntent",
            "attachments",
        ],
    ),
    (
        "assistant_message",
        &[
            "id",
            "threadId",
            "runId",
            "nodeId",
            "providerThreadId",
            "providerTurnId",
            "nativeItemRef",
            "parentItemId",
            "ordinal",
            "status",
            "title",
            "startedAt",
            "completedAt",
            "updatedAt",
            "type",
            "messageId",
            "text",
            "streaming",
        ],
    ),
    (
        "provider-thread",
        &[
            "id",
            "driver",
            "providerInstanceId",
            "providerSessionId",
            "appThreadId",
            "ownerNodeId",
            "nativeThreadRef",
            "nativeConversationHeadRef",
            "status",
            "firstRunOrdinal",
            "lastRunOrdinal",
            "handoffIds",
            "forkedFrom",
            "pendingBackgroundTasks",
            "createdAt",
            "updatedAt",
            "contextUsage",
            "nativeMetadata",
            "goal",
        ],
    ),
    ("metadata", &["driver", "providerInstanceId"]),
    ("runtime", &["cwd", "importedTranscripts"]),
    ("claudeAgent", &["threadId", "resume"]),
    ("codex", &["threadId"]),
];
pub(super) fn readonly(home: &T3Home) -> anyhow::Result<Connection> {
    Connection::open_with_flags(home.db_path(), OpenFlags::SQLITE_OPEN_READ_ONLY)
        .context("open T3 database read-only")
}

#[derive(Debug, Clone)]
pub struct GuardFinding {
    /// Table, column or payload field that differs.
    pub location: String,
    pub expected: String,
    pub actual: String,
}

#[derive(Debug, Clone, Default)]
pub struct GuardReport {
    /// T3 server/app/service processes for this home that are still alive.
    pub t3_running: Vec<String>,
    pub findings: Vec<GuardFinding>,
    /// Rows sampled per table for the payload-shape check.
    pub sampled: Vec<(String, usize)>,
    pub warnings: Vec<String>,
    /// Prefilled GitHub "new issue" URL when there are findings.
    pub issue_url: Option<String>,
}

impl GuardReport {
    pub fn ok(&self) -> bool {
        self.t3_running.is_empty() && self.findings.is_empty()
    }
}

pub fn check(home: &T3Home) -> anyhow::Result<GuardReport> {
    let db = readonly(home)?;
    check_connection(home, &db)
}

pub(super) fn running(home: &T3Home) -> anyhow::Result<Vec<String>> {
    #[cfg(test)]
    if let Some(inventory) = TEST_PROCESSES.with(|v| v.borrow().clone()) {
        return Ok(inventory);
    }
    Ok(running_pids(home, &System::new_all())?.into_values().collect())
}

/// PIDs of T3 processes using `home`, with a description safe to show.
pub(super) fn running_pids(home: &T3Home, processes: &System) -> anyhow::Result<BTreeMap<u64, String>> {
    let mut found = BTreeMap::new();
    for path in [
        home.userdata().join("server-runtime.json"),
        home.base.join("server-runtime.json"),
    ] {
        match std::fs::read(&path) {
            Ok(raw) => {
                let runtime: serde_json::Value = serde_json::from_slice(&raw)
                    .context("invalid server-runtime.json; cannot establish maintenance window")?;
                let pid = runtime
                    .get("pid")
                    .and_then(|p| p.as_u64())
                    .context("server-runtime.json missing pid")?;
                if processes
                    .process(Pid::from_u32(
                        pid.try_into().context("invalid runtime pid")?,
                    ))
                    .is_some()
                {
                    found.insert(pid, format!("PID {pid} recorded in server-runtime.json"));
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        }
    }
    let default_home = dirs::home_dir().map(|p| p.join(".t3")).map(|p| {
        p.canonicalize()
            .map(|c| super::home::plain(&c))
            .unwrap_or(p)
    });
    for (pid, process) in processes.processes() {
        let pid = u64::from(pid.as_u32());
        if pid == u64::from(std::process::id()) {
            continue;
        }
        let argv: Vec<String> = process
            .cmd()
            .iter()
            .map(|s| s.to_string_lossy().into_owned())
            .collect();
        if process_for_home(process.exe(), &argv, home, default_home.as_deref()) {
            // Do not include arbitrary command arguments in reports (they may contain secrets).
            found.entry(pid).or_insert_with(|| {
                format!(
                    "PID {pid}: T3 server/app/service for {}",
                    home.base.display()
                )
            });
        }
    }
    Ok(found)
}

/// T3 processes for `home` recognised by their executable and arguments, with
/// their start time. Unlike [`running_pids`], a PID that only appears in
/// server-runtime.json is not included: that file can be stale and its PID reused,
/// so it may block an import but never justifies stopping a process.
pub(super) fn t3_processes(home: &T3Home, processes: &System) -> BTreeMap<u64, u64> {
    let default_home = dirs::home_dir().map(|p| p.join(".t3")).map(|p| {
        p.canonicalize()
            .map(|c| super::home::plain(&c))
            .unwrap_or(p)
    });
    processes
        .processes()
        .iter()
        .filter(|(pid, _)| pid.as_u32() != std::process::id())
        .filter(|(_, process)| {
            let argv: Vec<String> = process.cmd().iter().map(|s| s.to_string_lossy().into_owned()).collect();
            process_for_home(process.exe(), &argv, home, default_home.as_deref())
        })
        .map(|(pid, process)| (u64::from(pid.as_u32()), process.start_time()))
        .collect()
}

/// Custom T3CODE_HOME environments without --base-dir are detected only through
/// server-runtime.json: process environments are not read by this inventory.
pub(super) fn process_for_home(
    exe: Option<&std::path::Path>,
    argv: &[String],
    home: &T3Home,
    default_home: Option<&std::path::Path>,
) -> bool {
    let executable = exe
        .map(|p| p.to_string_lossy().into_owned())
        .or_else(|| argv.first().cloned())
        .unwrap_or_default()
        .to_ascii_lowercase()
        .replace('\\', "/");
    let name = executable.rsplit(['/', '\\']).next().unwrap_or("");
    // The installed shell launcher execs Electron with T3's bin.mjs before
    // the user's CLI arguments. Treat that as a CLI, even though exe is the app.
    let script = argv.iter().position(|arg| {
        let arg = arg.to_ascii_lowercase().replace('\\', "/");
        arg.ends_with("/apps/server/dist/bin.mjs") || arg.ends_with("/apps/server/src/bin.ts")
    });
    let cli = matches!(name, "t3" | "t3.exe") || script.is_some();
    let desktop = executable.contains("/t3 code.app/")
        || executable.contains("/t3 code (nightly).app/")
        || executable.contains("/t3code.app/")
        || matches!(
            name,
            "t3-code"
                | "t3code"
                | "t3-code.exe"
                | "t3code.exe"
                | "t3 code.exe"
                | "t3 code (nightly).exe"
        );
    let server = matches!(
        name,
        "node" | "bun" | "electron" | "node.exe" | "bun.exe" | "electron.exe"
    ) && argv.iter().skip(1).any(|arg| {
        let arg = arg.to_ascii_lowercase().replace('\\', "/");
        (arg.contains("t3code")
            || arg.contains("t3-code")
            || arg.contains("t3 code.app")
            || arg.contains("/t3 code/")
            || arg.contains("/t3/"))
            && (arg.contains("server") || arg.contains("app.asar"))
    });
    // Parse positional CLI tokens, excluding option values such as paths named "project".
    let mut tokens = Vec::new();
    let mut args = argv.iter().skip(script.map_or(1, |i| i + 1));
    while let Some(arg) = args.next() {
        if matches!(arg.as_str(), "--help" | "-h" | "--version" | "-v") && cli {
            return false;
        }
        if matches!(arg.as_str(), "--base-dir" | "--host" | "--port") {
            args.next();
            continue;
        }
        if !arg.starts_with('-') {
            tokens.push(arg.as_str());
        }
    }
    let cli_server = cli
        && match tokens.as_slice() {
            [] | ["serve", ..] | ["server", ..] | ["start", ..] => true,
            [
                "service",
                "run" | "start" | "restart" | "install" | "update",
                ..,
            ] => true,
            _ => false,
        };
    if cli && !cli_server {
        return false;
    }
    if !(desktop
        || server
        || matches!(
            name,
            "t3-server" | "t3code-server" | "t3-server.exe" | "t3code-server.exe"
        )
        || cli_server)
    {
        return false;
    }
    for (i, arg) in argv.iter().enumerate() {
        let path = if arg == "--base-dir" {
            argv.get(i + 1).map(String::as_str)
        } else {
            arg.strip_prefix("--base-dir=")
        };
        if let Some(path) = path {
            // `home.base` is plain (no `\\?\`), so compare the plain form.
            return std::path::Path::new(path)
                .canonicalize()
                .map(|c| super::home::plain(&c))
                .unwrap_or_else(|_| path.into())
                == home.base;
        }
    }
    default_home.is_some_and(|p| p == home.base)
}

fn declared_type(value: &rusqlite::types::Value) -> String {
    match value {
        rusqlite::types::Value::Text(t) => t.clone(),
        rusqlite::types::Value::Null => String::new(),
        rusqlite::types::Value::Integer(i) => i.to_string(),
        rusqlite::types::Value::Real(x) => x.to_string(),
        rusqlite::types::Value::Blob(b) => String::from_utf8_lossy(b).into_owned(),
    }
}

/// SQLite column affinity from a declared type, in SQLite's rule order.
fn affinity_of(declared: &str) -> &'static str {
    let upper = declared.to_ascii_uppercase();
    if upper.contains("INT") {
        "INTEGER"
    } else if upper.contains("CHAR") || upper.contains("CLOB") || upper.contains("TEXT") {
        "TEXT"
    } else if upper.contains("BLOB") || declared.trim().is_empty() {
        "BLOB"
    } else if upper.contains("REAL") || upper.contains("FLOA") || upper.contains("DOUB") {
        "REAL"
    } else {
        "NUMERIC"
    }
}

/// A default of SQL NULL counts as no default, whatever its spelling or case.
fn is_null_default(dflt: &rusqlite::types::Value) -> bool {
    match dflt {
        rusqlite::types::Value::Null => true,
        rusqlite::types::Value::Text(t) => {
            let mut text = t.trim();
            loop {
                let stripped = text
                    .strip_prefix('(')
                    .and_then(|s| s.strip_suffix(')'))
                    .map(str::trim);
                match stripped {
                    Some(inner) => text = inner,
                    None => break,
                }
            }
            text.eq_ignore_ascii_case("NULL")
        }
        _ => false,
    }
}

/// `None` for an ordinary table, otherwise the finding's `actual` text.
fn table_kind_actual(db: &Connection, table: &str) -> anyhow::Result<Option<String>> {
    let row: Option<(String, Option<String>)> = db
        .query_row(
            "SELECT type, sql FROM sqlite_master WHERE name=?1",
            [table],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    Ok(match row {
        None => Some("missing".into()),
        Some((kind, _sql)) if kind != "table" => Some(kind),
        Some((_, sql)) => {
            let sql = sql.unwrap_or_default();
            if sql.trim_start().to_ascii_uppercase().starts_with("CREATE VIRTUAL TABLE") {
                Some("virtual table".into())
            } else {
                None
            }
        }
    })
}

/// In a WITHOUT ROWID table an INTEGER PRIMARY KEY is not a rowid alias:
/// SQLite doesn't assign it.
fn without_rowid(db: &Connection, table: &str) -> anyhow::Result<bool> {
    // Ask SQLite rather than parsing the DDL (comments and string literals).
    let wr: Option<i64> = db
        .query_row(
            "SELECT wr FROM pragma_table_list WHERE schema='main' AND name=?1",
            [table],
            |r| r.get(0),
        )
        .optional()?;
    Ok(wr == Some(1))
}

pub(super) fn check_connection(home: &T3Home, db: &Connection) -> anyhow::Result<GuardReport> {
    let mut report = GuardReport {
        t3_running: running(home)?,
        ..Default::default()
    };
    // Footprint check: only what the INSERTs write. A missing table or written
    // column, or a new NOT NULL column without a default that we don't write,
    // would make an INSERT fail — everything else is ignored entirely.
    let mut footprint: Vec<(String, Vec<(i64, String, rusqlite::types::Value, i64, rusqlite::types::Value, i64, i64)>)> =
        Vec::new();
    for (table, columns) in WRITE_COLUMNS {
        if let Some(actual) = table_kind_actual(db, table)? {
            report.findings.push(GuardFinding {
                location: (*table).into(),
                expected: "table".into(),
                actual,
            });
            footprint.push(((*table).into(), Vec::new()));
            continue;
        }
        let mut stmt = db.prepare(&format!(
            "PRAGMA table_xinfo(\"{}\")",
            table.replace('"', "\"\"")
        ))?;
        let rows: Vec<(i64, String, rusqlite::types::Value, i64, rusqlite::types::Value, i64, i64)> = stmt
            .query_map([], |r| {
                Ok((
                    r.get(0)?,
                    r.get(1)?,
                    r.get(2)?,
                    r.get(3)?,
                    r.get(4)?,
                    r.get(5)?,
                    r.get(6)?,
                ))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        if rows.is_empty() {
            report.findings.push(GuardFinding {
                location: (*table).into(),
                expected: "table".into(),
                actual: "missing".into(),
            });
            footprint.push(((*table).into(), rows));
            continue;
        }
        let written: std::collections::BTreeSet<&str> =
            columns.iter().map(|(c, _)| *c).collect();
        let pk_columns: Vec<&String> = rows
            .iter()
            .filter(|r| r.5 > 0)
            .map(|r| &r.1)
            .collect();
        for (column, expected_affinity) in *columns {
            let Some(row) = rows.iter().find(|r| r.1 == *column) else {
                report.findings.push(GuardFinding {
                    location: format!("{table}.{column}"),
                    expected: "column".into(),
                    actual: "missing".into(),
                });
                continue;
            };
            if row.6 != 0 {
                report.findings.push(GuardFinding {
                    location: format!("{table}.{column}"),
                    expected: "writable column".into(),
                    actual: "generated column".into(),
                });
            }
            let declared = declared_type(&row.2);
            let actual_affinity = affinity_of(&declared);
            if actual_affinity != *expected_affinity {
                report.findings.push(GuardFinding {
                    location: format!("{table}.{column}"),
                    expected: format!("{expected_affinity} column"),
                    actual: format!("{declared} ({actual_affinity})"),
                });
            }
        }
        let has_rowid = !without_rowid(db, table)?;
        for row in &rows {
            let (_, name, ty, notnull, dflt, pk, hidden) = row;
            let rowid_alias = has_rowid
                && pk_columns.len() == 1
                && *pk > 0
                && declared_type(ty).trim().eq_ignore_ascii_case("INTEGER");
            if *notnull == 1
                && is_null_default(dflt)
                && *hidden == 0
                && !written.contains(name.as_str())
                && !rowid_alias
            {
                report.findings.push(GuardFinding {
                    location: format!("{table}.{name}"),
                    expected: "nullable or with a default (t3-import doesn't write it)".into(),
                    actual: "NOT NULL without default".into(),
                });
            }
        }
        if *table == "orchestration_events" {
            let sequence = rows.iter().find(|r| r.1 == "sequence");
            let ok = sequence.is_some_and(|r| {
                has_rowid
                    && pk_columns.len() == 1
                    && r.5 > 0
                    && declared_type(&r.2).trim().eq_ignore_ascii_case("INTEGER")
            });
            if !ok {
                let actual = match sequence {
                    Some(r) => format!("{} (pk={})", declared_type(&r.2), r.5),
                    None => "missing (pk=0)".into(),
                };
                report.findings.push(GuardFinding {
                    location: "orchestration_events.sequence".into(),
                    expected: "INTEGER PRIMARY KEY (assigned by SQLite)".into(),
                    actual,
                });
            }
        }
        footprint.push(((*table).into(), rows));
    }
    if report.findings.is_empty() {
        let version: Option<i64> = db.query_row("SELECT schema_version FROM orchestration_v2_projection_metadata WHERE projection_name='thread-projections'", [], |r| r.get(0)).optional()?;
        if version != Some(2) {
            report.findings.push(GuardFinding {
                location: "projection_metadata.schema_version".into(),
                expected: "2".into(),
                actual: format!("{version:?}"),
            });
        }
        sample_payloads(db, &mut report)?;
    }
    if !report.findings.is_empty() {
        let fingerprint = hex::encode(Sha256::digest(format!("{footprint:?}").as_bytes()));
        let findings = report
            .findings
            .iter()
            .map(|f| {
                format!(
                    "{}: expected {}; found {}",
                    f.location, f.expected, f.actual
                )
            })
            .collect::<Vec<_>>()
            .join("\n");
        let body = format!(
            "T3 version: {}\nFootprint fingerprint: {fingerprint}\n\n{findings}",
            t3_version(home)
        );
        report.issue_url = Some(format!(
            "https://github.com/{GITHUB_REPO}/issues/new?title={}&body={}",
            urlencoding::encode("T3 database compatibility mismatch"),
            urlencoding::encode(&body)
        ));
    }
    Ok(report)
}

fn t3_version(home: &T3Home) -> String {
    // Reading bundle metadata avoids executing the CLI during compatibility checks.
    let mut candidates = Vec::new();
    let system = System::new_all();
    let runtime_pids: Vec<u64> = [
        home.userdata().join("server-runtime.json"),
        home.base.join("server-runtime.json"),
    ]
    .iter()
    .filter_map(|p| std::fs::read(p).ok())
    .filter_map(|raw| serde_json::from_slice::<serde_json::Value>(&raw).ok())
    .filter_map(|v| v.get("pid").and_then(|p| p.as_u64()))
    .collect();
    let default_home = dirs::home_dir().map(|p| p.join(".t3")).map(|p| {
        p.canonicalize()
            .map(|c| super::home::plain(&c))
            .unwrap_or(p)
    });
    for (pid, process) in system.processes() {
        let argv: Vec<String> = process
            .cmd()
            .iter()
            .map(|s| s.to_string_lossy().into_owned())
            .collect();
        if runtime_pids.contains(&u64::from(pid.as_u32()))
            || process_for_home(process.exe(), &argv, home, default_home.as_deref())
        {
            if let Some(exe) = process.exe() {
                for ancestor in exe.ancestors().collect::<Vec<_>>().into_iter().rev() {
                    if ancestor.extension().is_some_and(|x| x == "app") {
                        candidates.push(ancestor.join("Contents/Info.plist"));
                    }
                }
            }
        }
    }
    if let Some(cli) = home.cli().and_then(|p| p.canonicalize().ok()) {
        for ancestor in cli.ancestors().collect::<Vec<_>>().into_iter().rev() {
            if ancestor.extension().is_some_and(|x| x == "app") {
                candidates.push(ancestor.join("Contents/Info.plist"));
            }
        }
        // T3's installed launcher is a shell file, not a symlink into the bundle.
        // Read its quoted app assignment without executing it or changing this home.
        if let Ok(text) = std::fs::read_to_string(&cli) {
            for line in text.lines() {
                if let Some(app) = line.trim().strip_prefix("app=") {
                    let app = app.trim();
                    let path = app
                        .strip_prefix('\'')
                        .and_then(|s| s.strip_suffix('\''))
                        .or_else(|| app.strip_prefix('"').and_then(|s| s.strip_suffix('"')));
                    if let Some(path) = path {
                        for ancestor in std::path::Path::new(path)
                            .ancestors()
                            .collect::<Vec<_>>()
                            .into_iter()
                            .rev()
                        {
                            if ancestor.extension().is_some_and(|x| x == "app") {
                                candidates.push(ancestor.join("Contents/Info.plist"));
                            }
                        }
                    }
                }
            }
        }
    }
    candidates.push("/Applications/T3 Code.app/Contents/Info.plist".into());
    for path in candidates {
        if let Ok(text) = std::fs::read_to_string(path) {
            if let Some((_, tail)) = text.split_once("<key>CFBundleShortVersionString</key>") {
                if let Some((_, tail)) = tail.split_once("<string>") {
                    if let Some((version, _)) = tail.split_once("</string>") {
                        return version.to_owned();
                    }
                }
            }
        }
    }
    "unknown".into()
}

/// First key path present in `input` but missing from `output`, if any.
/// Paths name keys only, never values.
fn missing_key_path(
    input: &serde_json::Value,
    output: &serde_json::Value,
    path: &str,
) -> Option<String> {
    match (input, output) {
        (serde_json::Value::Object(inp), serde_json::Value::Object(outp)) => {
            for (key, value) in inp {
                let child = if path.is_empty() {
                    key.clone()
                } else {
                    format!("{path}.{key}")
                };
                match outp.get(key) {
                    None => return Some(child),
                    Some(out_value) => {
                        if let Some(missing) = missing_key_path(value, out_value, &child) {
                            return Some(missing);
                        }
                    }
                }
            }
            None
        }
        (serde_json::Value::Array(inp), serde_json::Value::Array(outp)) => {
            for (i, value) in inp.iter().enumerate() {
                let child = format!("{path}[{i}]");
                match outp.get(i) {
                    None => return Some(child),
                    Some(out_value) => {
                        if let Some(missing) = missing_key_path(value, out_value, &child) {
                            return Some(missing);
                        }
                    }
                }
            }
            None
        }
        (serde_json::Value::Object(inp), _) => Some(match inp.keys().next() {
            Some(key) if path.is_empty() => key.clone(),
            Some(key) => format!("{path}.{key}"),
            None => path.to_owned(),
        }),
        (serde_json::Value::Array(inp), _) if !inp.is_empty() => Some(format!("{path}[0]")),
        _ => None,
    }
}

/// Fail if decoding `input` through a model and re-encoding it dropped any key.
pub(super) fn check_lossless(
    input: &serde_json::Value,
    output: &serde_json::Value,
) -> anyhow::Result<()> {
    match missing_key_path(input, output, "") {
        Some(path) => bail!("encoded payload lost key: {path}"),
        None => Ok(()),
    }
}

// Diagnostics describe types and field names only, never offending values or transcripts.
pub(super) fn validate(kind: &str, raw: &str) -> anyhow::Result<()> {
    validate_inner(kind, raw, false)
}

/// Like [`validate`], plus the lossless check for payloads we wrote ourselves:
/// re-encoding the decoded model must keep every key present in `raw`.
pub(super) fn validate_written(kind: &str, raw: &str) -> anyhow::Result<()> {
    validate_inner(kind, raw, true)
}

fn validate_inner(kind: &str, raw: &str, lossless: bool) -> anyhow::Result<()> {
    fn decode<T: serde::de::DeserializeOwned + serde::Serialize>(
        raw: &str,
        lossless: bool,
    ) -> anyhow::Result<()> {
        let typed = serde_json::from_str::<T>(raw).map_err(|e| {
            let msg = e.to_string();
            let safe = if msg.starts_with("unknown field") || msg.starts_with("missing field") {
                msg.split(',').next().unwrap_or("field mismatch").to_owned()
            } else {
                "JSON type or shape mismatch".to_owned()
            };
            anyhow::anyhow!(safe)
        })?;
        if lossless {
            let input: serde_json::Value = serde_json::from_str(raw)
                .map_err(|_| anyhow::anyhow!("invalid JSON"))?;
            let output = serde_json::to_value(&typed)
                .map_err(|_| anyhow::anyhow!("JSON type or shape mismatch"))?;
            check_lossless(&input, &output)?;
        }
        Ok(())
    }
    let value: serde_json::Value =
        serde_json::from_str(raw).map_err(|_| anyhow::anyhow!("invalid JSON"))?;
    if let Some(selection) = value.get("modelSelection") {
        anyhow::ensure!(
            selection
                .get("model")
                .and_then(|v| v.as_str())
                .is_some_and(|m| !m.is_empty() && m == m.trim()),
            "modelSelection.model must be nonempty and trimmed"
        );
        let routed = selection
            .get("instanceId")
            .or_else(|| selection.get("provider"));
        anyhow::ensure!(
            routed
                .and_then(|v| v.as_str())
                .is_some_and(|v| !v.trim().is_empty()),
            "modelSelection missing required instanceId/provider"
        );
    }
    match kind {
        "thread" => decode::<payload::Thread>(raw, lossless),
        "message" => decode::<payload::Message>(raw, lossless),
        "user_message" => decode::<payload::UserItem>(raw, lossless),
        "assistant_message" => decode::<payload::AssistantItem>(raw, lossless),
        "provider-thread" => decode::<payload::ProviderThread>(raw, lossless),
        "metadata" => decode::<payload::Metadata>(raw, lossless),
        "runtime" => decode::<payload::Runtime>(raw, lossless),
        "claudeAgent" => decode::<payload::ClaudeCursor>(raw, lossless),
        "codex" => decode::<payload::CodexCursor>(raw, lossless),
        "opencode" => decode::<payload::OpenCodeCursor>(raw, lossless),
        _ => bail!("unsupported payload model"),
    }
}

fn sample_payloads(db: &Connection, report: &mut GuardReport) -> anyhow::Result<()> {
    for (table, kind, filter, order) in [
        (
            "orchestration_v2_projection_threads",
            "thread",
            "1",
            "updated_at DESC",
        ),
        (
            "orchestration_v2_projection_messages",
            "message",
            "1",
            "updated_at DESC",
        ),
        (
            "orchestration_v2_projection_turn_items",
            "user_message",
            "type='user_message'",
            "updated_at DESC",
        ),
        (
            "orchestration_v2_projection_turn_items",
            "assistant_message",
            "type='assistant_message'",
            "updated_at DESC",
        ),
        (
            "orchestration_v2_projection_provider_threads",
            "provider-thread",
            "1",
            "updated_at DESC",
        ),
    ] {
        sample(
            db,
            report,
            &format!("{table}.{kind}"),
            &format!(
                "SELECT payload_json FROM {table} WHERE {filter} ORDER BY {order}, rowid DESC LIMIT 200"
            ),
            kind,
        )?;
    }
    for (event, kind) in [
        ("thread.created", "thread"),
        ("message.updated", "message"),
        ("provider-thread.updated", "provider-thread"),
    ] {
        let filter = format!("application_event_version=2 AND event_type='{event}'");
        sample(
            db,
            report,
            &format!("events.{event}.payload"),
            &format!(
                "SELECT payload_json FROM orchestration_events WHERE {filter} ORDER BY sequence DESC LIMIT 200"
            ),
            kind,
        )?;
        sample(
            db,
            report,
            &format!("events.{event}.metadata"),
            &format!(
                "SELECT metadata_json FROM orchestration_events WHERE {filter} ORDER BY sequence DESC LIMIT 200"
            ),
            "metadata",
        )?;
    }
    for kind in ["user_message", "assistant_message"] {
        let filter = format!(
            "application_event_version=2 AND event_type='turn-item.updated' AND json_extract(payload_json,'$.type')='{kind}'"
        );
        sample(
            db,
            report,
            &format!("events.turn-item.{kind}"),
            &format!(
                "SELECT payload_json FROM orchestration_events WHERE {filter} ORDER BY sequence DESC LIMIT 200"
            ),
            kind,
        )?;
    }
    sample(
        db,
        report,
        "events.turn-item.metadata",
        "SELECT metadata_json FROM orchestration_events WHERE application_event_version=2 AND event_type='turn-item.updated' ORDER BY sequence DESC LIMIT 200",
        "metadata",
    )?;
    sample(
        db,
        report,
        "runtime.payload",
        "SELECT runtime_payload_json FROM provider_session_runtime WHERE runtime_payload_json IS NOT NULL ORDER BY last_seen_at DESC LIMIT 200",
        "runtime",
    )?;
    // No "opencode" cursor: the writer never writes one (OpenCode gets no
    // legacy cursor), so native OpenCode cursors are not sampled.
    for driver in ["claudeAgent", "codex"] {
        sample(
            db,
            report,
            &format!("runtime.{driver}.resume"),
            &format!(
                "SELECT resume_cursor_json FROM provider_session_runtime WHERE provider_name='{driver}' AND resume_cursor_json IS NOT NULL AND resume_cursor_json!='null' ORDER BY last_seen_at DESC LIMIT 200"
            ),
            driver,
        )?;
    }
    Ok(())
}
fn sample(
    db: &Connection,
    report: &mut GuardReport,
    location: &str,
    query: &str,
    kind: &str,
) -> anyhow::Result<()> {
    let result = (|| -> rusqlite::Result<Vec<String>> {
        db.prepare(query)?.query_map([], |r| r.get(0))?.collect()
    })();
    let rows = match result {
        Ok(rows) => rows,
        Err(_) => {
            report.findings.push(GuardFinding {
                location: location.into(),
                expected: "readable JSON rows".into(),
                actual: "query failed (possibly malformed JSON)".into(),
            });
            return Ok(());
        }
    };
    report.sampled.push((location.into(), rows.len()));
    if rows.is_empty() {
        report
            .warnings
            .push(format!("No payload samples at {location}; structure only"));
    }
    for (i, row) in rows.iter().enumerate() {
        // Project onto the keys the writer emits for this kind (nested values
        // of kept keys stay whole), then run the lenient validate on that.
        // A row that isn't a JSON object, or doesn't parse, falls through to
        // validate as-is and fails exactly as before.
        let projected = WRITTEN_KEYS
            .iter()
            .find(|(k, _)| *k == kind)
            .and_then(|(_, keys)| {
                let mut value: serde_json::Value = serde_json::from_str(row).ok()?;
                let serde_json::Value::Object(map) = &mut value else {
                    return None;
                };
                map.retain(|key, _| keys.contains(&key.as_str()));
                Some(serde_json::to_string(&value).ok()?)
            });
        if let Err(e) = validate(kind, projected.as_deref().unwrap_or(row)) {
            report.findings.push(GuardFinding {
                location: format!("{location}.sample[{i}]"),
                expected: format!("strict {kind} encoded contract"),
                actual: e.to_string(),
            });
        }
    }
    Ok(())
}

pub(super) fn require_ok(report: GuardReport) -> anyhow::Result<()> {
    if !report.ok() {
        bail!(
            "T3 import refused. Close T3 and its background service. Processes: {}. Compatibility findings: {}. {}",
            report.t3_running.join("; "),
            report
                .findings
                .iter()
                .map(|f| format!("{}: {}", f.location, f.actual))
                .collect::<Vec<_>>()
                .join("; "),
            report.issue_url.unwrap_or_default()
        );
    }
    Ok(())
}

#[cfg(test)]
thread_local! {
    pub(super) static TEST_PROCESSES: std::cell::RefCell<Option<Vec<String>>> = const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
mod process_tests {
    use super::*;
    fn matches(exe: &str, args: &[&str], home: &T3Home, default: bool) -> bool {
        let argv = std::iter::once(exe)
            .chain(args.iter().copied())
            .map(str::to_owned)
            .collect::<Vec<_>>();
        process_for_home(
            Some(std::path::Path::new(exe)),
            &argv,
            home,
            default.then_some(home.base.as_path()),
        )
    }
    #[test]
    fn base_dir_of_a_real_folder_matches_the_detected_home() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("userdata")).unwrap();
        std::fs::write(dir.path().join("userdata/statev2.sqlite"), "").unwrap();
        let home = T3Home::detect(Some(dir.path().into())).unwrap();
        let given = dir.path().to_string_lossy().into_owned();
        assert!(matches(
            "/usr/local/bin/t3",
            &["service", "run", "--base-dir", &given],
            &home,
            false
        ));
        #[cfg(windows)]
        {
            let verbatim = dir.path().canonicalize().unwrap();
            assert!(verbatim.to_string_lossy().starts_with(r"\\?\"));
            assert!(matches(
                "/usr/local/bin/t3",
                &["service", "run", "--base-dir", &verbatim.to_string_lossy()],
                &home,
                false
            ));
        }
    }
    #[test]
    fn detects_server_service_app_and_respects_home() {
        let home = T3Home {
            base: "/tmp/t3 test".into(),
        };
        assert!(matches(
            "/usr/local/bin/t3",
            &["service", "run", "--base-dir", "/tmp/t3 test"],
            &home,
            false
        ));
        assert!(matches(
            "/usr/bin/node",
            &[
                "/opt/t3code/apps/server/dist/index.js",
                "--base-dir=/tmp/t3 test"
            ],
            &home,
            false
        ));
        assert!(!matches(
            "/usr/local/bin/t3",
            &["service", "run", "--base-dir", "/tmp/other"],
            &home,
            false
        ));
        assert!(!matches(
            "/usr/local/bin/t3",
            &["project", "add", "/tmp/t3 test"],
            &home,
            true
        ));
        assert!(matches(
            "/usr/local/bin/t3",
            &["--base-dir", "/tmp/project settings", "service", "run"],
            &T3Home {
                base: "/tmp/project settings".into()
            },
            false
        ));
        assert!(!matches(
            "/usr/local/bin/python",
            &["script.py", "t3code server"],
            &home,
            true
        ));
        assert!(matches(
            "/Users/test/Applications/T3 Code.app/Contents/MacOS/T3 Code",
            &[],
            &home,
            true
        ));
        assert!(!matches(
            "/Users/test/Applications/T3 Code.app/Contents/MacOS/T3 Code",
            &[],
            &home,
            false
        ));
        assert!(!matches(
            "/Users/test/Applications/T3 Code.app/Contents/MacOS/T3 Code",
            &[
                "/Users/test/Applications/T3 Code.app/Contents/Resources/app.asar/apps/server/dist/bin.mjs",
                "project",
                "add",
                "/tmp/t3 test"
            ],
            &home,
            true
        ));
        assert!(matches(
            "/Users/test/Applications/T3 Code.app/Contents/MacOS/T3 Code",
            &[
                "/Users/test/Applications/T3 Code.app/Contents/Resources/app.asar/apps/server/dist/bin.mjs",
                "--base-dir",
                "/tmp/t3 test"
            ],
            &home,
            false
        ));
        assert!(!matches(
            "C:\\Apps\\t3.exe",
            &["service", "status"],
            &home,
            true
        ));
        assert!(matches(
            "C:\\Apps\\t3.exe",
            &["service", "run"],
            &home,
            true
        ));
    }

    #[cfg(unix)]
    #[test]
    fn version_prefers_this_homes_launcher_bundle() -> anyhow::Result<()> {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir()?;
        let home = T3Home {
            base: dir.path().into(),
        };
        let app = dir.path().join("My T3 Code.app");
        std::fs::create_dir_all(app.join("Contents"))?;
        std::fs::write(
            app.join("Contents/Info.plist"),
            "<key>CFBundleShortVersionString</key><string>fixture-version</string>",
        )?;
        std::fs::create_dir(home.base.join("bin"))?;
        let cli = home.base.join("bin/t3");
        std::fs::write(
            &cli,
            format!(
                "#!/bin/sh\napp='{}'\n",
                app.join("Contents/MacOS/T3 Code").display()
            ),
        )?;
        std::fs::set_permissions(&cli, std::fs::Permissions::from_mode(0o700))?;
        assert_eq!(t3_version(&home), "fixture-version");
        Ok(())
    }
}
