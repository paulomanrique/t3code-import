use super::*;
use crate::model::{Message, Role, SessionSummary};
use chrono::{TimeZone, Utc};
use rusqlite::{Connection, OpenFlags, params};
use serde_json::{Value, json};

// Tests never open the user's database for writing and never launch the T3 app.
fn database_copy() -> anyhow::Result<Option<(tempfile::TempDir, T3Home)>> {
    let Some(real) = dirs::home_dir()
        .map(|p| p.join(".t3/userdata/statev2.sqlite"))
        .filter(|p| p.is_file())
    else {
        no_database()?;
        return Ok(None);
    };
    let dir = tempfile::tempdir()?;
    std::fs::create_dir(dir.path().join("userdata"))?;
    let source = Connection::open_with_flags(real, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    let path = dir.path().join("userdata/statev2.sqlite");
    // Pin a read snapshot so a live T3 writer cannot repeatedly restart the online backup.
    source.execute_batch("BEGIN DEFERRED; SELECT name FROM sqlite_master LIMIT 1;")?;
    writer::backup(&source, &path)?;
    source.execute_batch("ROLLBACK")?;
    let home = T3Home::detect(Some(dir.path().into()))?;
    Ok(Some((dir, home)))
}
// The fixture uses the captured T3 schema (testdata/t3_schema.toml), with only
// the read-only project catalog added separately (T3's project projection is
// outside the tables the import writes).
fn fixture_database() -> anyhow::Result<(tempfile::TempDir, T3Home)> {
    let dir = tempfile::tempdir()?;
    std::fs::create_dir(dir.path().join("userdata"))?;
    let home = T3Home {
        base: super::home::plain(&dir.path().canonicalize()?),
    };
    let db = Connection::open(home.db_path())?;
    let known: toml::Value = toml::from_str(include_str!("testdata/t3_schema.toml"))?;
    let objects = known["objects"].as_array().unwrap();
    for kind in ["table", "index"] {
        for object in objects {
            let sql = object["sql"].as_str().unwrap();
            if object["type"].as_str() == Some(kind) && !sql.is_empty() {
                db.execute_batch(sql)?;
            }
        }
    }
    // Triggers last: T3 0.1.6's keep the FTS5 search table (created above) in sync.
    // The count triggers reference the runs projection, which the fixture doesn't load.
    db.execute_batch("CREATE TABLE orchestration_v2_projection_runs(run_id TEXT PRIMARY KEY);")?;
    for object in objects {
        if object["type"].as_str() == Some("trigger") {
            db.execute_batch(object["sql"].as_str().unwrap())?;
        }
    }
    db.execute_batch("CREATE TABLE projection_projects(project_id TEXT PRIMARY KEY,title TEXT NOT NULL,workspace_root TEXT NOT NULL,deleted_at TEXT);
        INSERT INTO orchestration_v2_projection_metadata VALUES ('thread-projections',2,0,'2026-10-01T12:00:00.000Z');")?;
    let root = home.base.join("project");
    std::fs::create_dir(&root)?;
    db.execute(
        "INSERT INTO projection_projects VALUES ('fixture-project','Fixture',?,NULL)",
        [root.to_string_lossy()],
    )?;
    drop(db);
    // Populate valid payloads through the normal writer, so tests can also exercise
    // drift detection and native-session deduplication without a local T3 install.
    let req = request(&home, Provider::Codex, "fixture-seed")?;
    let report = import(&home, vec![req], &ImportOptions::default(), &mut |_| {})?;
    if let Some(backup) = report.backup {
        std::fs::remove_file(backup)?;
    }
    Ok((dir, home))
}
fn database_for_tests() -> anyhow::Result<Option<(tempfile::TempDir, T3Home)>> {
    if dirs::home_dir().is_some_and(|p| p.join(".t3/userdata/statev2.sqlite").is_file()) {
        database_copy()
    } else {
        fixture_database().map(Some)
    }
}
#[test]
fn reproducible_fixture_imports_without_installed_t3() -> anyhow::Result<()> {
    let _closed = ClosedInventory::new();
    let (_dir, home) = fixture_database()?;
    assert!(check(&home)?.ok());
    let req = request(&home, Provider::Grok, "fixture-import")?;
    let report = import(
        &home,
        vec![req.clone()],
        &ImportOptions::default(),
        &mut |_| {},
    )?;
    assert_eq!(
        report.imported,
        vec![thread_id_for("grok", "fixture-import")]
    );
    assert!(report.backup.as_ref().unwrap().is_file());
    let again = import(&home, vec![req], &ImportOptions::default(), &mut |_| {})?;
    assert!(again.imported.is_empty());
    assert_eq!(again.skipped.len(), 1);
    Ok(())
}
fn no_database() -> anyhow::Result<()> {
    eprintln!("SKIP: no T3 database");
    anyhow::ensure!(
        std::env::var("T3IMPORT_REQUIRE_DB").as_deref() != Ok("1"),
        "T3IMPORT_REQUIRE_DB=1 but no T3 database"
    );
    Ok(())
}
struct ClosedInventory;
impl ClosedInventory {
    fn new() -> Self {
        guard::TEST_PROCESSES.with(|v| *v.borrow_mut() = Some(vec![]));
        Self
    }
}
impl Drop for ClosedInventory {
    fn drop(&mut self) {
        guard::TEST_PROCESSES.with(|v| *v.borrow_mut() = None);
    }
}
fn request(home: &T3Home, provider: Provider, session: &str) -> anyhow::Result<ImportRequest> {
    let state = snapshot(home)?;
    let project = state.projects.first().expect("real DB has projects");
    let source = home
        .base
        .join(format!("synthetic-{}.jsonl", session.replace('/', "_")));
    std::fs::write(&source, b"synthetic transcript\n")?;
    let at = Utc.with_ymd_and_hms(2026, 10, 1, 12, 0, 0).unwrap();
    Ok(ImportRequest {
        provider_instance_id: provider.driver().into(),
        placement: Placement {
            workspace_root: project.workspace_root.clone(),
            worktree_path: None,
            branch: Some("test-branch".into()),
            worktree_missing: false,
        },
        transcript: crate::model::Transcript {
            summary: SessionSummary {
                provider,
                session_id: session.into(),
                cwd: project.workspace_root.clone(),
                title: "Synthetic transcript".into(),
                created_at: at,
                updated_at: at + chrono::Duration::seconds(2),
                message_count: Some(2),
                model: Some("test-model".into()),
                source,
                resumable: true,
            },
            messages: vec![
                Message {
                    role: Role::User,
                    text: "Synthetic user text".into(),
                    created_at: at,
                },
                Message {
                    role: Role::Assistant,
                    text: "Synthetic assistant text".into(),
                    created_at: at + chrono::Duration::seconds(1),
                },
            ],
        },
    })
}
fn findings(report: &GuardReport) -> String {
    report
        .findings
        .iter()
        .map(|f| format!("{}: {}", f.location, f.actual))
        .take(15)
        .collect::<Vec<_>>()
        .join("\n")
}
#[test]
fn real_copy_guard_accepts_current_contract() -> anyhow::Result<()> {
    let _closed = ClosedInventory::new();
    let Some((_dir, home)) = database_copy()? else {
        return Ok(());
    };
    let report = check(&home)?;
    assert!(report.ok(), "{}", findings(&report));
    std::fs::write(home.userdata().join("settings.json"), br#"{"providerInstances":{"claudeAgent":{"driver":"claudeAgent","enabled":false},"work-claude":{"driver":"claudeAgent","enabled":true},"codex":{"driver":"codex","enabled":true},"spare-codex":{"driver":"codex","enabled":true}}}"#)?;
    let state = snapshot(&home)?;
    assert_eq!(
        state.provider_instances[&Provider::Claude],
        vec!["work-claude"]
    );
    assert_eq!(
        state.provider_instances[&Provider::Codex],
        vec!["codex", "spare-codex"]
    );
    assert_eq!(state.provider_instances[&Provider::Grok], vec!["grok"]);
    assert!(state.thread_ids.iter().any(|id| id.starts_with("import:")));
    Ok(())
}
#[test]
fn imports_match_native_rows_and_reimport_skips() -> anyhow::Result<()> {
    let _closed = ClosedInventory::new();
    let Some((_dir, home)) = database_copy()? else {
        return Ok(());
    };
    assert!(check(&home)?.ok());
    let claude = request(
        &home,
        Provider::Claude,
        "a8a31111-1111-4111-8111-111111111111",
    )?;
    let mut grok = request(&home, Provider::Grok, "synthetic:grok/session")?;
    grok.transcript.summary.model = Some("  test-model  ".into());
    let requests = vec![claude.clone(), grok.clone()];
    let db = guard::readonly(&home)?;
    // A V1-only history for this ID must not force V2 stream_version back to zero.
    drop(db);
    {
        let db = Connection::open(home.db_path())?;
        db.execute("INSERT INTO orchestration_events(event_id,aggregate_kind,stream_id,stream_version,event_type,occurred_at,command_id,actor_kind,payload_json,metadata_json,application_event_version) VALUES ('synthetic-v1','thread',?1,201,'thread.created','2026-10-01T12:00:00.000Z',NULL,'client','{}','{}',1)", [thread_id_for(&claude.provider_instance_id,&claude.transcript.summary.session_id)])?;
    }
    let report = import(
        &home,
        requests.clone(),
        &ImportOptions::default(),
        &mut |_| {},
    )?;
    assert_eq!(report.imported.len(), 2);
    assert!(report.backup.as_ref().unwrap().is_file());
    assert!(report.projects_created.is_empty());
    let checked = check(&home)?;
    assert!(checked.ok(), "{}", findings(&checked));
    let db = guard::readonly(&home)?;
    for request in &requests {
        let id = thread_id_for(
            &request.provider_instance_id,
            &request.transcript.summary.session_id,
        );
        let expected_provider = match request.transcript.summary.provider {
            Provider::Claude => {
                "provider-thread:provider:claudeAgent:provider-instance:claudeAgent:native-thread:a8a31111-1111-4111-8111-111111111111"
            }
            Provider::Grok => {
                "provider-thread:provider:grok:provider-instance:grok:native-thread:synthetic%3Agrok%2Fsession"
            }
            _ => unreachable!(),
        };
        let provider_id: String = db.query_row("SELECT provider_thread_id FROM orchestration_v2_projection_provider_threads WHERE thread_id=?", [&id], |r| r.get(0))?;
        assert_eq!(provider_id, expected_provider);
        let active: String = db.query_row("SELECT active_provider_thread_id FROM orchestration_v2_projection_threads WHERE thread_id=?", [&id], |r| r.get(0))?;
        assert_eq!(active, expected_provider);
        let branch: Option<String> = db.query_row("SELECT json_extract(payload_json,'$.branch') FROM orchestration_v2_projection_threads WHERE thread_id=?", [&id], |r| r.get(0))?;
        assert_eq!(branch, None);
        let raw: String = db.query_row(
            "SELECT payload_json FROM orchestration_v2_projection_threads WHERE thread_id=?",
            [&id],
            |r| r.get(0),
        )?;
        let mut payload: Value = serde_json::from_str(&raw)?;
        assert_eq!(payload["modelSelection"]["model"], "test-model");
        for invalid in ["", "   ", " untrimmed", "untrimmed "] {
            payload["modelSelection"]["model"] = json!(invalid);
            assert!(guard::validate("thread", &serde_json::to_string(&payload)?).is_err());
        }
        assert_native_shapes(&db, &id)?;
        let versions: Vec<i64> = db.prepare("SELECT stream_version FROM orchestration_events WHERE stream_id=? AND application_event_version=2 ORDER BY sequence")?.query_map([&id], |r| r.get(0))?.collect::<rusqlite::Result<_>>()?;
        let start = if request.transcript.summary.provider == Provider::Claude {
            202
        } else {
            0
        };
        assert_eq!(versions, (start..start + 6).collect::<Vec<_>>());
        let cursor: Option<String> = db.query_row(
            "SELECT resume_cursor_json FROM provider_session_runtime WHERE thread_id=?",
            [&id],
            |r| r.get(0),
        )?;
        if request.transcript.summary.provider == Provider::Claude {
            assert_eq!(
                cursor.unwrap(),
                format!(
                    r#"{{"threadId":"{id}","resume":"{}"}}"#,
                    request.transcript.summary.session_id
                )
            );
        } else {
            assert!(cursor.is_none());
        }
        let runtime: String = db.query_row(
            "SELECT runtime_payload_json FROM provider_session_runtime WHERE thread_id=?",
            [&id],
            |r| r.get(0),
        )?;
        let value: Value = serde_json::from_str(&runtime)?;
        assert_eq!(value["cwd"], json!(request.placement.workspace_root));
        if request.transcript.summary.provider == Provider::Claude {
            let native: String = db.query_row("SELECT runtime_payload_json FROM provider_session_runtime WHERE thread_id LIKE 'import:claudeAgent:%' AND thread_id!=? AND json_array_length(runtime_payload_json,'$.importedTranscripts')>0 LIMIT 1", [&id], |r| r.get(0))?;
            assert_relative_key_order(&key_order(&runtime)?, &key_order(&native)?);
            let native: Value = serde_json::from_str(&native)?;
            let ours: Vec<String> = object_keys(&value["importedTranscripts"][0])
                .iter()
                .map(|k| k.to_string())
                .collect();
            let native_keys: Vec<String> = object_keys(&native["importedTranscripts"][0])
                .iter()
                .map(|k| k.to_string())
                .collect();
            assert_relative_key_order(&ours, &native_keys);
        } else {
            assert_eq!(object_keys(&value), vec!["cwd"]);
        }
    }
    let metadata: i64 = db.query_row("SELECT last_sequence FROM orchestration_v2_projection_metadata WHERE projection_name='thread-projections'",[],|r|r.get(0))?;
    let latest: i64 = db.query_row("SELECT max(sequence) FROM orchestration_events WHERE application_event_version=2 AND aggregate_kind='thread'",[],|r|r.get(0))?;
    assert_eq!(metadata, latest);
    assert!(home.userdata().join("t3-import-provenance.json").is_file());
    let before: i64 = db.query_row("SELECT count(*) FROM orchestration_events", [], |r| {
        r.get(0)
    })?;
    drop(db);
    let again = import(&home, requests, &ImportOptions::default(), &mut |_| {})?;
    assert_eq!(again.skipped.len(), 2);
    assert!(again.imported.is_empty());
    assert!(again.backup.is_none());
    assert_eq!(
        guard::readonly(&home)?.query_row(
            "SELECT count(*) FROM orchestration_events",
            [],
            |r| r.get::<_, i64>(0)
        )?,
        before
    );
    Ok(())
}
fn object_keys(v: &Value) -> Vec<&str> {
    v.as_object().unwrap().keys().map(String::as_str).collect()
}
// serde_json's ordinary Value sorts keys: this visitor preserves the raw wire order.
fn key_order(raw: &str) -> anyhow::Result<Vec<String>> {
    struct Keys;
    impl<'de> serde::de::Visitor<'de> for Keys {
        type Value = Vec<String>;
        fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
            f.write_str("object")
        }
        fn visit_map<A: serde::de::MapAccess<'de>>(
            self,
            mut map: A,
        ) -> Result<Self::Value, A::Error> {
            let mut keys = Vec::new();
            while let Some((key, _)) = map.next_entry::<String, Value>()? {
                keys.push(key);
            }
            Ok(keys)
        }
    }
    use serde::Deserializer;
    Ok(serde_json::Deserializer::from_str(raw).deserialize_map(Keys)?)
}
// Every key we write must exist in the native payload, in the same relative
// order; the native row may carry extra optional keys we don't write.
fn assert_relative_key_order(ours: &[String], native: &[String]) {
    let mut start = 0;
    for key in ours {
        let Some(pos) = native[start..].iter().position(|n| n == key).map(|p| p + start) else {
            panic!("written key {key} missing or out of order in native payload: {native:?}");
        };
        start = pos + 1;
    }
}
fn assert_native_shapes(db: &Connection, id: &str) -> anyhow::Result<()> {
    let events: Vec<(String,String,String)> = db.prepare("SELECT event_type,payload_json,metadata_json FROM orchestration_events WHERE stream_id=? AND application_event_version=2 ORDER BY sequence")?.query_map([id], |r| Ok((r.get(0)?,r.get(1)?,r.get(2)?)))?.collect::<rusqlite::Result<_>>()?;
    assert_eq!(events.len(), 6);
    for (kind, raw, metadata) in events {
        let value: Value = serde_json::from_str(&raw)?;
        let item_type = value["type"].as_str();
        let native: String = db.query_row("SELECT payload_json FROM orchestration_events WHERE application_event_version=2 AND event_type=?1 AND event_id LIKE 'agent-session-import:v2:%' AND stream_id!=?2 AND (?3 IS NULL OR json_extract(payload_json,'$.type')=?3) AND (?4 IS NULL OR json_extract(payload_json,'$.role')=?4) ORDER BY sequence DESC LIMIT 1", params![kind,id,item_type,value.get("role").and_then(Value::as_str)], |r| r.get(0))?;
        assert_relative_key_order(&key_order(&raw)?, &key_order(&native)?);
        // Our payload, decoded and re-encoded through the model, must reproduce its own
        // bytes (canonical key order and encoding). Native parity is the key-order check
        // above; native-only optional keys (e.g. `opens`) are left out of the template.
        let mut template: Value = serde_json::from_str(&native)?;
        template
            .as_object_mut()
            .unwrap()
            .retain(|key, _| value.get(key).is_some());
        for key in object_keys(&value) {
            template[key] = value[key].clone();
        }
        let canonical = match kind.as_str() {
            "thread.created" => {
                serde_json::to_string(&serde_json::from_value::<payload::Thread>(template)?)?
            }
            "message.updated" => {
                serde_json::to_string(&serde_json::from_value::<payload::Message>(template)?)?
            }
            "turn-item.updated" if item_type == Some("user_message") => {
                serde_json::to_string(&serde_json::from_value::<payload::UserItem>(template)?)?
            }
            "turn-item.updated" => {
                serde_json::to_string(&serde_json::from_value::<payload::AssistantItem>(template)?)?
            }
            "provider-thread.updated" => serde_json::to_string(&serde_json::from_value::<
                payload::ProviderThread,
            >(template)?)?,
            _ => panic!("unexpected event"),
        };
        assert_eq!(raw, canonical);
        let instance: String = db.query_row("SELECT provider_instance_id FROM orchestration_v2_projection_threads WHERE thread_id=?",[id],|r|r.get(0))?;
        let expected = match kind.as_str() {
            "thread.created" => format!(r#"{{"providerInstanceId":"{instance}"}}"#),
            "provider-thread.updated" => {
                format!(r#"{{"driver":"{instance}","providerInstanceId":"{instance}"}}"#)
            }
            _ => "{}".into(),
        };
        assert_eq!(metadata, expected);
        let (table, key, entity) = match kind.as_str() {
            "thread.created" => (
                "orchestration_v2_projection_threads",
                "thread_id",
                id.to_owned(),
            ),
            "message.updated" => (
                "orchestration_v2_projection_messages",
                "message_id",
                value["id"].as_str().unwrap().into(),
            ),
            "turn-item.updated" => (
                "orchestration_v2_projection_turn_items",
                "turn_item_id",
                value["id"].as_str().unwrap().into(),
            ),
            "provider-thread.updated" => (
                "orchestration_v2_projection_provider_threads",
                "provider_thread_id",
                value["id"].as_str().unwrap().into(),
            ),
            _ => unreachable!(),
        };
        let native_value: Value = serde_json::from_str(&native)?;
        let native_id = native_value["id"].as_str().unwrap();
        assert_sql_row_shape(db, table, key, &entity, native_id)?;
        let projection: String = db.query_row(
            &format!("SELECT payload_json FROM {table} WHERE {key}=?"),
            [&entity],
            |r| r.get(0),
        )?;
        let mut expected_projection = value.clone();
        if kind == "provider-thread.updated" {
            for key in ["contextUsage", "nativeMetadata", "goal"] {
                expected_projection[key] = Value::Null;
            }
        }
        assert_eq!(
            serde_json::from_str::<Value>(&projection)?,
            expected_projection
        );
        if kind == "turn-item.updated" {
            let ordinal:i64=db.query_row("SELECT ordinal FROM orchestration_v2_turn_item_positions WHERE thread_id=?1 AND turn_item_id=?2",params![id,entity],|r|r.get(0))?;
            assert_eq!(ordinal, value["ordinal"].as_i64().unwrap());
        }
    }
    let rows: i64=db.query_row("SELECT count(*) FROM orchestration_events WHERE stream_id=? AND application_event_version=2 AND (aggregate_kind!='thread' OR actor_kind!='server' OR command_id IS NOT NULL OR causation_event_id IS NOT NULL OR correlation_id IS NOT NULL)",[id],|r|r.get(0))?;
    assert_eq!(rows, 0);
    Ok(())
}
#[test]
fn replaced_message_search_definition_is_ignored() -> anyhow::Result<()> {
    let _closed = ClosedInventory::new();
    let (_dir, home) = fixture_database()?;
    let db = Connection::open(home.db_path())?;
    // The import never writes this table directly (T3's triggers do), so its
    // definition is outside the footprint check: a different definition is
    // ignored entirely. A trigger that rejects a row fails the INSERT, which
    // the surrounding transaction already handles.
    for replacement in [
        "CREATE TABLE orchestration_v2_message_search(text TEXT)",
        "CREATE VIRTUAL TABLE orchestration_v2_message_search USING fts5(text, tokenize = 'unicode61')",
    ] {
        db.execute_batch(&format!(
            "DROP TABLE orchestration_v2_message_search; {replacement};"
        ))?;
        let report = check(&home)?;
        assert!(report.ok(), "{replacement}: {}", findings(&report));
    }
    Ok(())
}

#[test]
fn structure_and_payload_drift_fail_closed() -> anyhow::Result<()> {
    let _closed = ClosedInventory::new();
    let (_dir, home) = fixture_database()?;
    let db = Connection::open(home.db_path())?;
    // Unknown future keys in a native payload are ignored: T3 adds optional
    // fields often, and a new key can't be one T3 requires of older rows.
    db.execute(
        "UPDATE orchestration_v2_projection_threads SET updated_at='2099-01-01T00:00:00.000Z',payload_json=json_set(payload_json,'$.unexpectedFutureKey','PRIVATE-THREAD-CONTENT') WHERE thread_id=(SELECT thread_id FROM orchestration_v2_projection_threads LIMIT 1)",
        [],
    )?;
    let report = check(&home)?;
    assert!(report.ok(), "{}", findings(&report));
    // A type change on a field we write still fails closed. Put the private
    // string in a written numeric field (a turn item's `ordinal`), where serde's
    // own error would quote the value: the finding must describe the mismatch
    // without ever echoing it.
    let (item_id, raw): (String, String) = db.query_row(
        "SELECT turn_item_id,payload_json FROM orchestration_v2_projection_turn_items WHERE type='user_message' LIMIT 1",
        [],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    let mut payload: Value = serde_json::from_str(&raw)?;
    payload["ordinal"] = json!("PRIVATE-THREAD-CONTENT");
    db.execute(
        "UPDATE orchestration_v2_projection_turn_items SET updated_at='2099-01-01T00:00:00.000Z',payload_json=? WHERE turn_item_id=?",
        params![serde_json::to_string(&payload)?, item_id],
    )?;
    let report = check(&home)?;
    assert!(!report.ok());
    assert!(
        report
            .findings
            .iter()
            .any(|f| f.location.contains("orchestration_v2_projection_turn_items.user_message")),
        "{}",
        findings(&report)
    );
    assert!(
        report.findings.iter().all(|f| !f.location.contains("PRIVATE-THREAD-CONTENT")
            && !f.expected.contains("PRIVATE-THREAD-CONTENT")
            && !f.actual.contains("PRIVATE-THREAD-CONTENT")),
        "{}",
        findings(&report)
    );
    let url = report.issue_url.unwrap();
    assert!(url.contains("issues/new"));
    assert!(!url.contains("PRIVATE-THREAD-CONTENT"));
    Ok(())
}

#[test]
fn unwritten_native_field_drift_is_ignored_but_written_field_drift_fails() -> anyhow::Result<()> {
    let _closed = ClosedInventory::new();
    let (_dir, home) = fixture_database()?;
    let db = Connection::open(home.db_path())?;
    // `opens` is never written by the importer, so a native row carrying it
    // with the wrong type must not block the check: sampling projects it away.
    db.execute(
        "UPDATE orchestration_v2_projection_threads SET updated_at='2099-01-01T00:00:00.000Z',payload_json=json_set(payload_json,'$.opens',5) WHERE thread_id=(SELECT thread_id FROM orchestration_v2_projection_threads LIMIT 1)",
        [],
    )?;
    let report = check(&home)?;
    assert!(report.ok(), "{}", findings(&report));
    // A written field with the wrong type still fails: `createdAt` is an ISO
    // date string, not a number.
    db.execute(
        "UPDATE orchestration_v2_projection_threads SET updated_at='2099-01-01T00:00:00.000Z',payload_json=json_set(payload_json,'$.createdAt',5) WHERE thread_id=(SELECT thread_id FROM orchestration_v2_projection_threads LIMIT 1)",
        [],
    )?;
    let report = check(&home)?;
    assert!(!report.ok(), "{}", findings(&report));
    assert!(
        report
            .findings
            .iter()
            .any(|f| f.location.contains("orchestration_v2_projection_threads.thread")),
        "{}",
        findings(&report)
    );
    Ok(())
}

#[test]
fn written_keys_match_what_the_fixture_imports_write() -> anyhow::Result<()> {
    let _closed = ClosedInventory::new();
    // fixture_database already imports a Codex seed thread; add a Claude one
    // (and another Codex) so both cursor kinds and both providers' payloads
    // are exercised.
    let (_dir, home) = fixture_database()?;
    let claude = request(&home, Provider::Claude, "b8b32222-2222-4222-8222-222222222222")?;
    let codex = request(&home, Provider::Codex, "written-keys-codex")?;
    let grok = request(&home, Provider::Grok, "written-keys-grok")?;
    let opencode = request(&home, Provider::OpenCode, "written-keys-opencode")?;
    import(
        &home,
        vec![claude, codex, grok, opencode],
        &ImportOptions::default(),
        &mut |_| {},
    )?;
    let db = guard::readonly(&home)?;
    let mut observed: std::collections::BTreeMap<&str, std::collections::BTreeSet<String>> =
        std::collections::BTreeMap::new();
    let mut collect = |kind: &'static str, raws: Vec<String>| -> anyhow::Result<()> {
        for raw in &raws {
            let value: Value = serde_json::from_str(raw)?;
            if let Some(map) = value.as_object() {
                observed
                    .entry(kind)
                    .or_default()
                    .extend(map.keys().cloned());
            }
        }
        Ok(())
    };
    let rows_of = |query: &str| -> anyhow::Result<Vec<String>> {
        Ok(db
            .prepare(query)?
            .query_map([], |r| r.get(0))?
            .collect::<rusqlite::Result<_>>()?)
    };
    // Projection tables.
    collect(
        "thread",
        rows_of("SELECT payload_json FROM orchestration_v2_projection_threads")?,
    )?;
    collect(
        "message",
        rows_of("SELECT payload_json FROM orchestration_v2_projection_messages")?,
    )?;
    collect(
        "user_message",
        rows_of(
            "SELECT payload_json FROM orchestration_v2_projection_turn_items WHERE type='user_message'",
        )?,
    )?;
    collect(
        "assistant_message",
        rows_of(
            "SELECT payload_json FROM orchestration_v2_projection_turn_items WHERE type='assistant_message'",
        )?,
    )?;
    collect(
        "provider-thread",
        rows_of("SELECT payload_json FROM orchestration_v2_projection_provider_threads")?,
    )?;
    // Event payloads and metadata.
    collect(
        "thread",
        rows_of(
            "SELECT payload_json FROM orchestration_events WHERE application_event_version=2 AND event_type='thread.created'",
        )?,
    )?;
    collect(
        "message",
        rows_of(
            "SELECT payload_json FROM orchestration_events WHERE application_event_version=2 AND event_type='message.updated'",
        )?,
    )?;
    collect(
        "provider-thread",
        rows_of(
            "SELECT payload_json FROM orchestration_events WHERE application_event_version=2 AND event_type='provider-thread.updated'",
        )?,
    )?;
    for kind in ["user_message", "assistant_message"] {
        collect(
            kind,
            rows_of(&format!(
                "SELECT payload_json FROM orchestration_events WHERE application_event_version=2 AND event_type='turn-item.updated' AND json_extract(payload_json,'$.type')='{kind}'"
            ))?,
        )?;
    }
    collect(
        "metadata",
        rows_of(
            "SELECT metadata_json FROM orchestration_events WHERE application_event_version=2",
        )?,
    )?;
    // Runtime payload and resume cursors.
    collect(
        "runtime",
        rows_of(
            "SELECT runtime_payload_json FROM provider_session_runtime WHERE runtime_payload_json IS NOT NULL",
        )?,
    )?;
    // Every non-null cursor, keyed by its driver, so a cursor for a driver
    // WRITTEN_KEYS doesn't list shows up as an unexpected kind below.
    let cursors: Vec<(String, String)> = db
        .prepare("SELECT provider_name,resume_cursor_json FROM provider_session_runtime WHERE resume_cursor_json IS NOT NULL AND resume_cursor_json!='null'")?
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<rusqlite::Result<_>>()?;
    for (driver, raw) in cursors {
        let kind: &'static str = match driver.as_str() {
            "claudeAgent" => "claudeAgent",
            "codex" => "codex",
            other => panic!("unexpected resume cursor written for driver {other}"),
        };
        collect(kind, vec![raw])?;
    }
    // Keys in WRITTEN_KEYS emitted only for other providers (Grok/OpenCode),
    // which this fixture never imports, so they cannot be observed here.
    // Currently none: every provider emits the same thread/message/
    // provider-thread keys, and `importedTranscripts` is emitted for both
    // Claude and Codex. Keep the list explicit so a future provider-only key
    // lands here instead of silently widening what sampling checks.
    let allowance: &[(&str, &[&str])] = &[
        ("thread", &[]),
        ("message", &[]),
        ("user_message", &[]),
        ("assistant_message", &[]),
        ("provider-thread", &[]),
        ("metadata", &[]),
        ("runtime", &[]),
        ("claudeAgent", &[]),
        ("codex", &[]),
    ];
    for (kind, keys) in guard::WRITTEN_KEYS {
        let written: std::collections::BTreeSet<String> =
            keys.iter().map(|k| (*k).to_owned()).collect();
        let mut expected = observed.get(kind).cloned().unwrap_or_default();
        let allowed: &[&str] = allowance
            .iter()
            .find(|(k, _)| k == kind)
            .map(|(_, v)| *v)
            .unwrap_or(&[]);
        expected.extend(allowed.iter().map(|k| (*k).to_owned()));
        assert_eq!(
            expected, written,
            "{kind}: fixture import wrote different top-level keys than WRITTEN_KEYS \
             (observed {:?}, allowance {:?})",
            observed.get(kind),
            allowed
        );
    }
    // Compare the whole map, not just the declared kinds: a kind the import
    // writes but WRITTEN_KEYS lacks (or the reverse) must fail too.
    let declared: std::collections::BTreeSet<&str> =
        guard::WRITTEN_KEYS.iter().map(|(k, _)| *k).collect();
    let seen: std::collections::BTreeSet<&str> = observed.keys().copied().collect();
    assert_eq!(declared, seen, "kinds written vs WRITTEN_KEYS");
    Ok(())
}
#[test]
fn dry_run_does_not_write_and_limit_keeps_newest() -> anyhow::Result<()> {
    let _closed = ClosedInventory::new();
    let Some((_dir, home)) = database_for_tests()? else {
        return Ok(());
    };
    let mut request = request(&home, Provider::Grok, "dry-run")?;
    let before = std::fs::read(home.db_path())?;
    request.placement.workspace_root = home.base.join("missing-project");
    std::fs::create_dir(&request.placement.workspace_root)?;
    guard::TEST_PROCESSES.with(|v| *v.borrow_mut() = Some(vec!["PID 123: T3 service".into()]));
    let report = import(
        &home,
        vec![request.clone()],
        &ImportOptions {
            dry_run: true,
            max_messages: Some(1),
        },
        &mut |_| {},
    )?;
    assert_eq!(report.imported.len(), 1);
    assert!(report.warnings.iter().any(|w| w.contains("T3 running")));
    guard::TEST_PROCESSES.with(|v| *v.borrow_mut() = Some(vec![]));
    assert_eq!(std::fs::read(home.db_path())?, before);
    assert_eq!(std::fs::read_dir(home.userdata())?.count(), 1);
    request.placement.workspace_root = snapshot(&home)?.projects[0].workspace_root.clone();
    import(
        &home,
        vec![request.clone()],
        &ImportOptions {
            dry_run: false,
            max_messages: Some(1),
        },
        &mut |_| {},
    )?;
    let db = guard::readonly(&home)?;
    let raw: String = db.query_row(
        "SELECT payload_json FROM orchestration_v2_projection_messages WHERE thread_id=?",
        [thread_id_for("grok", "dry-run")],
        |r| r.get(0),
    )?;
    assert_eq!(
        serde_json::from_str::<Value>(&raw)?["text"],
        "Synthetic assistant text"
    );
    Ok(())
}
#[test]
fn placement_reads_linked_worktree_and_head() -> anyhow::Result<()> {
    let temp = tempfile::tempdir()?;
    let main = temp.path().join("main");
    let work = temp.path().join("work");
    std::fs::create_dir_all(main.join(".git/worktrees/work"))?;
    std::fs::create_dir(&work)?;
    std::fs::write(
        work.join(".git"),
        format!("gitdir: {}\n", main.join(".git/worktrees/work").display()),
    )?;
    std::fs::write(main.join(".git/worktrees/work/commondir"), "../..\n")?;
    std::fs::write(
        main.join(".git/worktrees/work/HEAD"),
        "ref: refs/heads/feature/test\n",
    )?;
    let p = resolve_placement(&work);
    assert_eq!(p.workspace_root, super::home::plain(&main.canonicalize()?));
    assert_eq!(
        p.worktree_path,
        Some(super::home::plain(&work.canonicalize()?))
    );
    #[cfg(windows)]
    {
        assert!(!p.workspace_root.to_string_lossy().starts_with(r"\\?\"));
        assert!(
            !p.worktree_path
                .as_ref()
                .unwrap()
                .to_string_lossy()
                .starts_with(r"\\?\")
        );
    }
    assert_eq!(p.branch.as_deref(), Some("feature/test"));
    assert!(resolve_placement(&temp.path().join("gone")).worktree_missing);
    Ok(())
}
#[test]
fn required_nullable_and_unknown_nested_keys() {
    assert!(
        serde_json::from_value::<payload::Lineage>(
            json!({"relationshipToParent":null,"rootThreadId":"t"})
        )
        .is_err()
    );
    // Unknown keys are ignored; a type change on a modelled field still fails.
    assert!(guard::validate("codex", r#"{"threadId":"t","extra":1}"#).is_ok());
    assert!(guard::validate("codex", r#"{"threadId":123}"#).is_err());
    // The untagged enums still discriminate their variants without
    // deny_unknown_fields: required fields and JSON kind separate them.
    let source: payload::AttachmentSource =
        serde_json::from_value(json!({"_tag": "pasted"})).unwrap();
    assert!(matches!(source, payload::AttachmentSource::Pasted(_)));
    let source: payload::AttachmentSource = serde_json::from_value(json!({
        "kind": "snapshot",
        "capturedAt": "2026-10-01T12:00:00.000Z",
        "appName": "App",
        "windowTitle": "Title"
    }))
    .unwrap();
    assert!(matches!(source, payload::AttachmentSource::Snapshot(_)));
    let options: payload::SelectionOptions =
        serde_json::from_value(json!([{"id": "a", "value": 1}])).unwrap();
    assert!(matches!(options, payload::SelectionOptions::Canonical(_)));
    let options: payload::SelectionOptions = serde_json::from_value(json!({"a": 1})).unwrap();
    assert!(matches!(options, payload::SelectionOptions::Legacy(_)));
}

#[test]
fn runtime_inode_forms() -> anyhow::Result<()> {
    for inode in [r#""123""#, "123", "null"] {
        let runtime = format!(
            r#"{{"cwd":"/w","importedTranscripts":[{{"provider":"codex","providerInstanceId":"codex","providerSessionId":"s","filePath":"/f","size":1,"mtimeMs":1,"device":0,"inode":{inode},"birthtimeMs":1}}]}}"#
        );
        guard::validate_written("runtime", &runtime)?;
        assert_eq!(
            serde_json::to_string(&serde_json::from_str::<payload::Runtime>(&runtime)?)?,
            runtime
        );
    }
    Ok(())
}

#[test]
fn imported_source_writes_inode_as_t3_does() -> anyhow::Result<()> {
    let _closed = ClosedInventory::new();
    let (_dir, home) = fixture_database()?;
    let req = request(&home, Provider::Grok, "inode-form")?;
    import(&home, vec![req], &ImportOptions::default(), &mut |_| {})?;
    let db = Connection::open(home.db_path())?;
    let raw: String = db.query_row(
        "SELECT runtime_payload_json FROM provider_session_runtime WHERE thread_id=?",
        [thread_id_for("grok", "inode-form")],
        |r| r.get(0),
    )?;
    let inode = &serde_json::from_str::<Value>(&raw)?["importedTranscripts"][0]["inode"];
    #[cfg(unix)]
    assert!(
        inode.as_str().is_some_and(|s| s.parse::<u64>().is_ok()),
        "{inode}"
    );
    #[cfg(not(unix))]
    assert!(inode.is_null(), "{inode}");
    Ok(())
}

#[test]
fn readonly_contract_diagnostics() -> anyhow::Result<()> {
    let _closed = ClosedInventory::new();
    let Some(base) = dirs::home_dir()
        .map(|p| p.join(".t3"))
        .filter(|p| p.join("userdata/statev2.sqlite").is_file())
    else {
        no_database()?;
        return Ok(());
    };
    let home = T3Home { base };
    let report = guard::check(&home)?;
    assert!(report.ok(), "{}", findings(&report));
    Ok(())
}

fn assert_sql_row_shape(
    db: &Connection,
    table: &str,
    key: &str,
    id: &str,
    native_id: &str,
) -> anyhow::Result<()> {
    use rusqlite::types::Value as SqlValue;
    let mut query = db.prepare(&format!("SELECT * FROM {table} WHERE {key}=?"))?;
    let columns = query
        .column_names()
        .iter()
        .map(|c| c.to_string())
        .collect::<Vec<_>>();
    let read = |row: &rusqlite::Row<'_>| -> rusqlite::Result<Vec<SqlValue>> {
        (0..columns.len()).map(|i| row.get(i)).collect()
    };
    let actual = query.query_row([id], read)?;
    let native = query.query_row([native_id], read)?;
    assert_eq!(actual.len(), native.len());
    for ((column, actual), native) in columns.iter().zip(actual).zip(native) {
        assert_eq!(
            std::mem::discriminant(&actual),
            std::mem::discriminant(&native),
            "{table}.{column}"
        );
        if column == "payload_json" {
            let (SqlValue::Text(actual), SqlValue::Text(native)) = (actual, native) else {
                panic!("JSON text required");
            };
            assert_relative_key_order(&key_order(&actual)?, &key_order(&native)?);
        } else if [
            "runtime_mode",
            "interaction_mode",
            "role",
            "streaming",
            "status",
            "owner_node_id",
            "run_id",
            "node_id",
            "provider_session_id",
            "provider_thread_id",
            "provider_turn_id",
            "parent_item_id",
            "first_run_ordinal",
            "last_run_ordinal",
            "archived_at",
            "deleted_at",
        ]
        .contains(&column.as_str())
            && column != key
        {
            assert_eq!(actual, native, "{table}.{column}");
        }
    }
    Ok(())
}
#[test]
fn transaction_rolls_back_all_threads_on_late_failure() -> anyhow::Result<()> {
    let _closed = ClosedInventory::new();
    let Some((_dir, home)) = database_for_tests()? else {
        return Ok(());
    };
    let first = request(&home, Provider::Grok, "rollback-first")?;
    let mut second = request(
        &home,
        Provider::Claude,
        "b8b32222-2222-4222-8222-222222222222",
    )?;
    second.transcript.summary.source = home.base.join("nonexistent-source");
    let before = guard::readonly(&home)?.query_row(
        "SELECT count(*) FROM orchestration_events",
        [],
        |r| r.get::<_, i64>(0),
    )?;
    let error = import(
        &home,
        vec![first, second],
        &ImportOptions::default(),
        &mut |_| {},
    )
    .unwrap_err();
    let failure = error
        .downcast_ref::<writer::ImportFailure>()
        .expect("typed recovery details");
    assert!(failure.backup.as_ref().unwrap().is_file());
    assert!(failure.projects_created.is_empty());
    let db = guard::readonly(&home)?;
    assert_eq!(
        db.query_row("SELECT count(*) FROM orchestration_events", [], |r| r
            .get::<_, i64>(0))?,
        before
    );
    assert!(
        !snapshot(&home)?
            .thread_ids
            .contains(&thread_id_for("grok", "rollback-first"))
    );
    assert!(check(&home)?.ok());
    Ok(())
}
#[test]
fn running_process_refuses_before_backup() -> anyhow::Result<()> {
    let _closed = ClosedInventory::new();
    let Some((_dir, home)) = database_for_tests()? else {
        return Ok(());
    };
    let request = request(&home, Provider::Grok, "running")?;
    guard::TEST_PROCESSES.with(|v| *v.borrow_mut() = Some(vec!["PID 123: T3 service".into()]));
    assert!(import(&home, vec![request], &ImportOptions::default(), &mut |_| {}).is_err());
    assert_eq!(std::fs::read_dir(home.userdata())?.count(), 1);
    Ok(())
}

#[test]
fn missing_worktree_requires_registered_owner() -> anyhow::Result<()> {
    let temp = tempfile::tempdir()?;
    let main = temp.path().join("main");
    let cwd = main.join("gone");
    let admin = main.join(".git/worktrees/gone");
    std::fs::create_dir_all(&admin)?;
    std::fs::write(main.join(".git/HEAD"), "ref: refs/heads/unrelated\n")?;
    let unowned = resolve_placement(&cwd);
    assert!(unowned.worktree_missing);
    assert_eq!(unowned.worktree_path, None);
    assert_eq!(unowned.branch, None);
    std::fs::write(
        admin.join("gitdir"),
        format!("{}\n", cwd.join(".git").display()),
    )?;
    std::fs::write(admin.join("HEAD"), "ref: refs/heads/deleted-worktree\n")?;
    let owned = resolve_placement(&cwd);
    assert_eq!(owned.workspace_root, main);
    assert_eq!(owned.worktree_path, Some(cwd.clone()));
    assert_eq!(owned.branch.as_deref(), Some("deleted-worktree"));
    assert!(owned.worktree_missing);
    std::fs::remove_file(admin.join("HEAD"))?;
    assert_eq!(resolve_placement(&cwd).branch, None);
    assert_eq!(resolve_placement(&main).branch, None);
    Ok(())
}

#[test]
fn missing_unowned_folder_skips_without_project_add() -> anyhow::Result<()> {
    let _closed = ClosedInventory::new();
    let Some((_dir, home)) = database_for_tests()? else {
        return Ok(());
    };
    let mut req = request(&home, Provider::Grok, "gone-folder")?;
    req.transcript.summary.cwd = home.base.join("gone");
    req.placement = resolve_placement(&req.transcript.summary.cwd);
    let before = std::fs::read(home.db_path())?;
    let report = import(&home, vec![req], &ImportOptions::default(), &mut |p| {
        assert!(!matches!(p, Progress::CreatingProject(_)));
    })?;
    assert_eq!(
        report.skipped[0].1,
        format!(
            "folder no longer exists: {}",
            home.base.join("gone").display()
        )
    );
    assert!(report.backup.is_none());
    assert_eq!(std::fs::read(home.db_path())?, before);
    Ok(())
}

#[test]
fn native_session_started_by_t3_is_skipped() -> anyhow::Result<()> {
    let _closed = ClosedInventory::new();
    let Some((_dir, home)) = database_for_tests()? else {
        return Ok(());
    };
    let db = Connection::open(home.db_path())?;
    let (provider_id, raw): (String, String) = db.query_row("SELECT provider_thread_id,payload_json FROM orchestration_v2_projection_provider_threads WHERE thread_id IS NOT NULL LIMIT 1", [], |r| Ok((r.get(0)?,r.get(1)?)))?;
    let mut payload: Value = serde_json::from_str(&raw)?;
    payload["nativeThreadRef"] =
        json!({"driver":"grok","nativeId":"native-t3-session","strength":"strong"});
    db.execute("UPDATE orchestration_v2_projection_provider_threads SET payload_json=? WHERE provider_thread_id=?", params![serde_json::to_string(&payload)?,provider_id])?;
    let owner: String = db.query_row("SELECT thread_id FROM orchestration_v2_projection_provider_threads WHERE provider_thread_id=?", [&provider_id], |r| r.get(0))?;
    let snap = snapshot(&home)?;
    assert!(snap.has_native(Provider::Grok, "native-t3-session"));
    assert!(!snap.has_native(Provider::Codex, "native-t3-session"));
    let req = request(&home, Provider::Grok, "native-t3-session")?;
    let before: i64 = db.query_row("SELECT count(*) FROM orchestration_events", [], |r| {
        r.get(0)
    })?;
    let report = import(&home, vec![req], &ImportOptions::default(), &mut |_| {})?;
    assert_eq!(
        report.skipped[0].1,
        format!("already in T3 as thread {owner}")
    );
    assert!(report.imported.is_empty());
    assert!(report.backup.is_none());
    assert_eq!(
        db.query_row("SELECT count(*) FROM orchestration_events", [], |r| r
            .get::<_, i64>(0))?,
        before
    );
    Ok(())
}

#[test]
fn existing_runtime_merges_cwd_and_deduplicates_sources() -> anyhow::Result<()> {
    let _closed = ClosedInventory::new();
    let Some((_dir, home)) = database_for_tests()? else {
        return Ok(());
    };
    let mut req = request(&home, Provider::Codex, "runtime-merge")?;
    req.transcript.summary.model = Some("   ".into());
    let id = thread_id_for("codex", "runtime-merge");
    let source = json!({"provider":"codex","providerInstanceId":"codex","providerSessionId":"runtime-merge","filePath":req.transcript.summary.source,"size":0,"mtimeMs":null,"device":0,"inode":null,"birthtimeMs":null});
    let other = json!({"provider":"codex","providerInstanceId":"codex","providerSessionId":"other","filePath":"/other","size":0,"mtimeMs":null,"device":0,"inode":null,"birthtimeMs":null});
    let db = Connection::open(home.db_path())?;
    db.execute("INSERT INTO provider_session_runtime(thread_id,provider_name,adapter_key,runtime_mode,status,last_seen_at,runtime_payload_json,provider_instance_id) VALUES (?1,'codex','codex','full-access','stopped','2026-10-01T12:00:00.000Z',?2,'codex')", params![id,serde_json::to_string(&json!({"cwd":"/old","importedTranscripts":[source,other]}))?])?;
    let expected_cwd = snapshot(&home)?.projects[0].workspace_root.clone();
    // Resolve through an alias, but keep the stored project's spelling in runtime.cwd.
    #[cfg(unix)]
    {
        let alias = home.base.join("project-alias");
        std::os::unix::fs::symlink(&expected_cwd, &alias)?;
        req.placement.workspace_root = alias;
    }
    import(&home, vec![req], &ImportOptions::default(), &mut |_| {})?;
    let raw: String = db.query_row(
        "SELECT runtime_payload_json FROM provider_session_runtime WHERE thread_id=?",
        [&id],
        |r| r.get(0),
    )?;
    let runtime: Value = serde_json::from_str(&raw)?;
    assert_eq!(runtime["cwd"], json!(expected_cwd));
    assert_eq!(runtime["importedTranscripts"].as_array().unwrap().len(), 2);
    let model: String = db.query_row("SELECT json_extract(payload_json,'$.modelSelection.model') FROM orchestration_v2_projection_threads WHERE thread_id=?", [&id], |r| r.get(0))?;
    assert_eq!(model, "gpt-6-astra");
    Ok(())
}

#[test]
fn registered_missing_worktree_imports_under_owning_project() -> anyhow::Result<()> {
    let _closed = ClosedInventory::new();
    let Some((_dir, home)) = database_for_tests()? else {
        return Ok(());
    };
    let main = home.base.join("main");
    let cwd = main.join("gone");
    let admin = main.join(".git/worktrees/gone");
    std::fs::create_dir_all(&admin)?;
    std::fs::write(
        admin.join("gitdir"),
        format!("{}\n", cwd.join(".git").display()),
    )?;
    std::fs::write(admin.join("HEAD"), "ref: refs/heads/feature/gone\n")?;
    let project = snapshot(&home)?.projects[0].id.clone();
    let db = Connection::open(home.db_path())?;
    db.execute(
        "UPDATE projection_projects SET workspace_root=? WHERE project_id=?",
        params![main.to_string_lossy(), project],
    )?;
    let mut req = request(&home, Provider::Grok, "registered-gone")?;
    req.transcript.summary.cwd = cwd.clone();
    req.placement = resolve_placement(&cwd);
    let report = import(&home, vec![req], &ImportOptions::default(), &mut |p| {
        assert!(!matches!(p, Progress::CreatingProject(_)));
    })?;
    assert_eq!(report.imported.len(), 1);
    assert!(report.projects_created.is_empty());
    assert!(report.warnings.iter().any(|w| w.contains("missing")));
    let raw: String = db.query_row("SELECT payload_json FROM orchestration_v2_projection_threads WHERE thread_id='import:grok:registered-gone'", [], |r| r.get(0))?;
    let thread: Value = serde_json::from_str(&raw)?;
    assert_eq!(thread["projectId"], project);
    assert_eq!(thread["branch"], "feature/gone");
    assert_eq!(thread["worktreePath"], json!(cwd));
    Ok(())
}

#[test]
fn linked_worktree_path_is_written_plain() -> anyhow::Result<()> {
    let _closed = ClosedInventory::new();
    let Some((_dir, home)) = database_for_tests()? else {
        return Ok(());
    };
    let main = home.base.join("main");
    let work = home.base.join("work");
    std::fs::create_dir_all(main.join(".git/worktrees/work"))?;
    std::fs::create_dir(&work)?;
    std::fs::write(
        work.join(".git"),
        format!("gitdir: {}\n", main.join(".git/worktrees/work").display()),
    )?;
    std::fs::write(main.join(".git/worktrees/work/commondir"), "../..\n")?;
    std::fs::write(
        main.join(".git/worktrees/work/HEAD"),
        "ref: refs/heads/feature/live\n",
    )?;
    let project = snapshot(&home)?.projects[0].id.clone();
    let db = Connection::open(home.db_path())?;
    db.execute(
        "UPDATE projection_projects SET workspace_root=? WHERE project_id=?",
        params![main.to_string_lossy(), project],
    )?;
    let mut req = request(&home, Provider::Grok, "linked-live")?;
    req.transcript.summary.cwd = work.clone();
    req.placement = resolve_placement(&work);
    let report = import(&home, vec![req], &ImportOptions::default(), &mut |p| {
        assert!(!matches!(p, Progress::CreatingProject(_)));
    })?;
    assert_eq!(report.imported.len(), 1);
    let raw: String = db.query_row("SELECT payload_json FROM orchestration_v2_projection_threads WHERE thread_id='import:grok:linked-live'", [], |r| r.get(0))?;
    let thread: Value = serde_json::from_str(&raw)?;
    assert_eq!(thread["projectId"], project);
    assert_eq!(thread["branch"], "feature/live");
    assert_eq!(thread["worktreePath"], json!(work));
    #[cfg(windows)]
    assert!(
        !thread["worktreePath"]
            .as_str()
            .unwrap()
            .starts_with(r"\\?\")
    );
    Ok(())
}

// Payload of one existing row of `table`, mutated and re-run through the guard.
fn mutated_payload(
    db: &Connection,
    table: &str,
    filter: &str,
    kind: &str,
    mutate: impl FnOnce(&mut Value),
) -> anyhow::Result<anyhow::Result<()>> {
    let raw: String = db.query_row(
        &format!("SELECT payload_json FROM {table} WHERE {filter} LIMIT 1"),
        [],
        |r| r.get(0),
    )?;
    let mut value: Value = serde_json::from_str(&raw)?;
    assert!(guard::validate(kind, &raw).is_ok());
    mutate(&mut value);
    Ok(guard::validate(kind, &value.to_string()))
}

#[test]
fn t3_0_1_6_payload_fields_are_accepted_exactly_as_observed() -> anyhow::Result<()> {
    let _closed = ClosedInventory::new();
    let (_dir, home) = fixture_database()?;
    let db = Connection::open(home.db_path())?;
    let thread = |m: &dyn Fn(&mut Value)| {
        mutated_payload(
            &db,
            "orchestration_v2_projection_threads",
            "1=1",
            "thread",
            |v| m(v),
        )
    };
    assert!(thread(&|v| v["guestShare"] = json!(null))?.is_ok());
    assert!(thread(&|v| v["guestShare"] = json!({"id":"x"}))?.is_err());
    assert!(thread(&|v| v["guestShare"] = json!("x"))?.is_err());
    for score in [json!(1), json!(10.22)] {
        assert!(
            thread(&|v| v["opens"] = json!({"openedAt":1793000000000u64,"score":score,"picks":[]}))?
                .is_ok()
        );
    }
    assert!(thread(&|v| v["opens"] = json!({"openedAt":1,"score":1,"picks":["x"]}))?.is_err());
    // Present-but-null is observed on native thread.created events.
    assert!(thread(&|v| v["opens"] = json!(null))?.is_ok());
    assert!(thread(&|v| v["opens"] = json!({"openedAt":1,"score":1,"picks":[{"at":2,"query":"q"}]}))?.is_ok());
    // Unknown keys are ignored now (T3 adds optional fields often).
    assert!(thread(&|v| v["opens"] = json!({"openedAt":1,"score":1,"picks":[],"x":1}))?.is_ok());
    assert!(thread(&|v| v["opens"] = json!({"openedAt":1,"picks":[]}))?.is_err());
    // 0.1.6-nightly.20261030: a PR link keeps its last watch as `endedWatch`.
    let watch = json!({"startedAt":"2026-10-30T14:34:16.726Z","headSha":"1b571f8","failedChecks":[],
        "passed":true,"passedChecks":["CodeRabbit"],"owedChecks":[],"remarksThrough":"2026-10-30T14:39:12Z",
        "remarkIds":["IC_x"],"conflicting":false,"wakes":0,"checksAwaitedSince":null});
    let link = |extra: Value| {
        let mut link = json!({"host":"github.com","repository":"o/r","number":1,"url":"https://github.com/o/r/pull/1",
            "source":"created","linkedAt":"2026-10-30T13:53:50.542Z","snapshot":null,"stack":null});
        link.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
        json!([link])
    };
    assert!(thread(&|v| v["pullRequests"] = link(json!({"endedWatch":watch.clone()})))?.is_ok());
    assert!(thread(&|v| v["pullRequests"] = link(json!({"watch":watch.clone()})))?.is_ok());
    let mut awaited = watch.clone();
    awaited["checksAwaitedSince"] = json!("2026-10-30T14:35:00.000Z");
    awaited["owedChecks"] = json!(["CodeRabbit"]);
    assert!(thread(&|v| v["pullRequests"] = link(json!({"endedWatch":awaited.clone()})))?.is_ok());
    assert!(thread(&|v| v["pullRequests"] = link(json!({"endedWatch":null})))?.is_err());
    let mut extra = watch.clone();
    extra["surprise"] = json!(1);
    assert!(thread(&|v| v["pullRequests"] = link(json!({"endedWatch":extra.clone()})))?.is_ok());
    let mut bad = watch.clone();
    bad["owedChecks"] = json!([1]);
    assert!(thread(&|v| v["pullRequests"] = link(json!({"endedWatch":bad.clone()})))?.is_err());

    let provider = |m: &dyn Fn(&mut Value)| {
        mutated_payload(
            &db,
            "orchestration_v2_projection_provider_threads",
            "1=1",
            "provider-thread",
            |v| m(v),
        )
    };
    assert!(provider(&|v| v["nativeMetadata"] = json!(null))?.is_ok());
    let budget = json!({"claudeAttachmentBudget":{"bytesUsed":10,"pagesUsed":2}});
    assert!(provider(&|v| v["nativeMetadata"] = budget.clone())?.is_ok());
    assert!(
        provider(&|v| v["nativeMetadata"] = json!({"claudeAttachmentBudget":{"bytesUsed":10}}))?
            .is_err()
    );
    assert!(
        provider(&|v| v["nativeMetadata"] =
            json!({"claudeAttachmentBudget":{"bytesUsed":1,"pagesUsed":2,"x":1}}))?
        .is_ok()
    );
    let task = json!({"taskId":"budvw28ku","description":"d","awaited":true,"kind":"command"});
    assert!(provider(&|v| v["pendingBackgroundTasks"] = json!([task.clone()]))?.is_ok());
    assert!(
        provider(&|v| v["pendingBackgroundTasks"] =
            json!([{"taskId":"t","kind":"command","awaited":"yes"}]))?
        .is_err()
    );
    // A task started by a subagent names its parent (0.1.6-nightly.20261030).
    assert!(
        provider(&|v| v["pendingBackgroundTasks"] =
            json!([{"taskId":"t","description":"d","parentTaskId":"a0922cf627e9fd1dd","kind":"command"}]))?
        .is_ok()
    );
    for parent in [json!(null), json!(1)] {
        assert!(
            provider(&|v| v["pendingBackgroundTasks"] =
                json!([{"taskId":"t","parentTaskId":parent,"kind":"command"}]))?
            .is_err()
        );
    }

    let message = |m: &dyn Fn(&mut Value)| {
        mutated_payload(
            &db,
            "orchestration_v2_projection_messages",
            "1=1",
            "message",
            |v| m(v),
        )
    };
    assert!(message(&|v| v["workflowScript"] = json!(false))?.is_ok());
    assert!(message(&|v| v["workflowScript"] = json!("no"))?.is_err());
    let item = |m: &dyn Fn(&mut Value)| {
        mutated_payload(
            &db,
            "orchestration_v2_projection_turn_items",
            "type = 'user_message'",
            "user_message",
            |v| m(v),
        )
    };
    assert!(item(&|v| v["workflowScript"] = json!(false))?.is_ok());
    assert!(item(&|v| v["workflowScript"] = json!(null))?.is_err());
    Ok(())
}

#[test]
fn import_populates_message_search_through_triggers() -> anyhow::Result<()> {
    let _closed = ClosedInventory::new();
    let (_dir, home) = fixture_database()?;
    let db = Connection::open(home.db_path())?;
    let messages: i64 = db.query_row(
        "SELECT count(*) FROM orchestration_v2_projection_messages WHERE role IN ('user','assistant')",
        [],
        |r| r.get(0),
    )?;
    assert!(
        messages >= 2,
        "fixture should import user and assistant messages"
    );
    let indexed: i64 = db.query_row(
        "SELECT count(*) FROM orchestration_v2_message_search",
        [],
        |r| r.get(0),
    )?;
    assert_eq!(indexed, messages);
    let missing: i64 = db.query_row(
        "SELECT count(*) FROM orchestration_v2_projection_messages m
         WHERE m.role IN ('user','assistant')
           AND NOT EXISTS (SELECT 1 FROM orchestration_v2_message_search WHERE rowid = m.rowid)",
        [],
        |r| r.get(0),
    )?;
    assert_eq!(missing, 0);
    let (rowid, text): (i64, String) = db.query_row(
        "SELECT rowid, json_extract(payload_json,'$.text') FROM orchestration_v2_projection_messages
         WHERE role='user' LIMIT 1",
        [],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    let word: String = text
        .split_whitespace()
        .find(|w| w.chars().count() >= 3)
        .unwrap()
        .into();
    let hit: i64 = db.query_row(
        "SELECT count(*) FROM orchestration_v2_message_search WHERE orchestration_v2_message_search MATCH ?1 AND rowid = ?2",
        params![format!("\"{}\"", word.replace('"', "")), rowid],
        |r| r.get(0),
    )?;
    assert_eq!(hit, 1);
    Ok(())
}

// Rebuild `table` from its PRAGMA definitions, optionally omitting one column
// or adding a NOT NULL column without a default. SQLite refuses the latter via
// ALTER TABLE ADD COLUMN on a populated table, hence the rebuild.
fn rebuild_table(
    db: &Connection,
    table: &str,
    omit: Option<&str>,
    extra_required: Option<&str>,
) -> anyhow::Result<()> {
    let columns: Vec<(String, String, i64, Option<rusqlite::types::Value>, i64, i64)> = {
        let mut stmt = db.prepare(&format!("PRAGMA table_xinfo(\"{table}\")"))?;
        let rows = stmt
            .query_map([], |r| {
                Ok((r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?, r.get(6)?))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        rows
    };
    let kept: Vec<_> = columns
        .iter()
        .filter(|(name, _, _, _, _, hidden)| *hidden == 0 && Some(name.as_str()) != omit)
        .collect();
    let pk: Vec<&str> = kept
        .iter()
        .filter(|(_, _, _, _, pk, _)| *pk > 0)
        .map(|(name, _, _, _, _, _)| name.as_str())
        .collect();
    let mut defs: Vec<String> = kept
        .iter()
        .map(|(name, ty, notnull, dflt, _, _)| {
            let mut def = format!("\"{name}\" {ty}");
            if *notnull == 1 {
                def.push_str(" NOT NULL");
            }
            match dflt {
                None | Some(rusqlite::types::Value::Null) => {}
                Some(rusqlite::types::Value::Text(t)) => def.push_str(&format!(" DEFAULT {t}")),
                Some(rusqlite::types::Value::Integer(i)) => {
                    def.push_str(&format!(" DEFAULT {i}"))
                }
                Some(rusqlite::types::Value::Real(x)) => {
                    def.push_str(&format!(" DEFAULT {x}"))
                }
                Some(_) => {}
            }
            if pk.len() == 1 && pk[0] == name {
                def.push_str(" PRIMARY KEY");
            }
            def
        })
        .collect();
    if pk.len() > 1 {
        defs.push(format!(
            "PRIMARY KEY ({})",
            pk.iter().map(|c| format!("\"{c}\"")).collect::<Vec<_>>().join(",")
        ));
    }
    if let Some(extra) = extra_required {
        defs.push(format!("\"{extra}\" TEXT NOT NULL"));
    }
    let names = kept
        .iter()
        .map(|(name, _, _, _, _, _)| format!("\"{name}\""))
        .collect::<Vec<_>>()
        .join(",");
    let replacement = format!("{table}_replacement");
    // The copy supplies a value for the new column explicitly: it has no
    // default, which is exactly the property under test.
    let (insert_names, select_names) = match extra_required {
        Some(extra) => (
            format!("{names},\"{extra}\""),
            format!("{names},''"),
        ),
        None => (names.clone(), names),
    };
    // legacy_alter_table: the rename must not revalidate triggers on other
    // tables that reference `{table}` while it is dropped between the two.
    db.execute_batch(&format!(
        "PRAGMA legacy_alter_table=ON; DROP TABLE IF EXISTS {replacement}; \
         CREATE TABLE {replacement}({}); \
         INSERT INTO {replacement}({insert_names}) SELECT {select_names} FROM {table}; \
         DROP TABLE {table}; ALTER TABLE {replacement} RENAME TO {table}; \
         PRAGMA legacy_alter_table=OFF;",
        defs.join(",")
    ))?;
    Ok(())
}

#[test]
fn new_required_column_fails_unless_it_has_a_default() -> anyhow::Result<()> {
    let _closed = ClosedInventory::new();
    let (_dir, home) = fixture_database()?;
    let db = Connection::open(home.db_path())?;
    // A new column we don't write is fine when every INSERT gets a value for it.
    db.execute(
        "ALTER TABLE orchestration_v2_projection_threads ADD COLUMN x_fixture TEXT NOT NULL DEFAULT ''",
        [],
    )?;
    let report = check(&home)?;
    assert!(report.ok(), "{}", findings(&report));
    db.execute(
        "ALTER TABLE orchestration_v2_projection_threads DROP COLUMN x_fixture",
        [],
    )?;
    // Without a default the INSERT would fail, so the check must refuse.
    rebuild_table(&db, "orchestration_v2_projection_threads", None, Some("x_required"))?;
    let report = check(&home)?;
    assert!(!report.ok());
    assert!(
        report
            .findings
            .iter()
            .any(|f| f.location == "orchestration_v2_projection_threads.x_required"
                && f.actual == "NOT NULL without default"),
        "{}",
        findings(&report)
    );
    Ok(())
}

#[test]
fn unrelated_schema_additions_pass() -> anyhow::Result<()> {
    let _closed = ClosedInventory::new();
    let (_dir, home) = fixture_database()?;
    let db = Connection::open(home.db_path())?;
    // None of these touch what the INSERTs write, so none of them may stop an
    // import: a new nullable column, new indexes (expression and partial alike),
    // a new trigger and a new unrelated table.
    db.execute_batch(
        "ALTER TABLE orchestration_v2_projection_messages ADD COLUMN extra_nullable TEXT;\
         CREATE INDEX synthetic_expression_index ON orchestration_v2_projection_messages(json_extract(payload_json, '$.text'));\
         CREATE INDEX synthetic_partial_index ON orchestration_v2_projection_messages(role) WHERE role = 'user';\
         CREATE TABLE unrelated_fixture_table(value TEXT);\
         CREATE TRIGGER synthetic_fixture_trigger AFTER INSERT ON orchestration_v2_projection_messages \
           BEGIN INSERT INTO unrelated_fixture_table VALUES (new.message_id); END;",
    )?;
    let report = check(&home)?;
    assert!(report.ok(), "{}", findings(&report));
    Ok(())
}

#[test]
fn missing_written_column_fails() -> anyhow::Result<()> {
    let _closed = ClosedInventory::new();
    let (_dir, home) = fixture_database()?;
    let db = Connection::open(home.db_path())?;
    rebuild_table(
        &db,
        "provider_session_runtime",
        Some("provider_instance_id"),
        None,
    )?;
    let report = check(&home)?;
    assert!(!report.ok());
    assert!(
        report
            .findings
            .iter()
            .any(|f| f.location == "provider_session_runtime.provider_instance_id"
            && f.expected == "column"
            && f.actual == "missing"),
        "{}",
        findings(&report)
    );
    Ok(())
}

#[test]
fn import_fills_search_and_count_tables_through_triggers() -> anyhow::Result<()> {
    let _closed = ClosedInventory::new();
    let (_dir, home) = fixture_database()?;
    let req = request(&home, Provider::Grok, "fixture-counts")?;
    import(&home, vec![req], &ImportOptions::default(), &mut |_| {})?;
    let id = thread_id_for("grok", "fixture-counts");
    let db = guard::readonly(&home)?;
    let searched: i64 = db.query_row(
        "SELECT count(*) FROM orchestration_v2_message_search s \
         JOIN orchestration_v2_projection_messages m ON m.rowid = s.rowid \
         WHERE m.thread_id = ?1",
        [&id],
        |r| r.get(0),
    )?;
    assert_eq!(searched, 2);
    let per_run: i64 = db.query_row(
        "SELECT item_count FROM orchestration_v2_projection_turn_item_counts \
         WHERE thread_id = ?1 AND run_key = ''",
        [&id],
        |r| r.get(0),
    )?;
    assert_eq!(per_run, 2);
    let per_thread: i64 = db.query_row(
        "SELECT item_count FROM orchestration_v2_projection_thread_item_counts WHERE thread_id = ?1",
        [&id],
        |r| r.get(0),
    )?;
    assert_eq!(per_thread, 2);
    Ok(())
}

// Rebuild the small positions table with the given column definitions, copying
// rows with the given insert columns / select expressions.
fn replace_positions(
    db: &Connection,
    columns_sql: &str,
    insert_columns: &str,
    select_exprs: &str,
) -> anyhow::Result<()> {
    db.execute_batch(&format!(
        "PRAGMA legacy_alter_table=ON; \
         DROP TABLE IF EXISTS orchestration_v2_turn_item_positions_replacement; \
         CREATE TABLE orchestration_v2_turn_item_positions_replacement({columns_sql}); \
         INSERT INTO orchestration_v2_turn_item_positions_replacement({insert_columns}) \
           SELECT {select_exprs} FROM orchestration_v2_turn_item_positions; \
         DROP TABLE orchestration_v2_turn_item_positions; \
         ALTER TABLE orchestration_v2_turn_item_positions_replacement \
           RENAME TO orchestration_v2_turn_item_positions; \
         PRAGMA legacy_alter_table=OFF;"
    ))?;
    Ok(())
}

#[test]
fn missing_write_table_fails() -> anyhow::Result<()> {
    let _closed = ClosedInventory::new();
    let (_dir, home) = fixture_database()?;
    let db = Connection::open(home.db_path())?;
    db.execute("DROP TABLE provider_session_runtime", [])?;
    drop(db);
    let report = check(&home)?;
    assert!(!report.ok());
    assert!(
        report.findings.iter().any(|f| f.location == "provider_session_runtime"
            && f.expected == "table"
            && f.actual == "missing"),
        "{}",
        findings(&report)
    );
    Ok(())
}

#[test]
fn view_in_place_of_write_table_fails() -> anyhow::Result<()> {
    let _closed = ClosedInventory::new();
    let (_dir, home) = fixture_database()?;
    let db = Connection::open(home.db_path())?;
    db.execute_batch(
        "DROP TABLE provider_session_runtime; \
         CREATE VIEW provider_session_runtime AS SELECT 'x' AS thread_id;",
    )?;
    drop(db);
    let report = check(&home)?;
    assert!(!report.ok());
    assert!(
        report.findings.iter().any(|f| f.location == "provider_session_runtime"
            && f.expected == "table"
            && f.actual == "view"),
        "{}",
        findings(&report)
    );
    Ok(())
}

#[test]
fn generated_written_column_fails() -> anyhow::Result<()> {
    let _closed = ClosedInventory::new();
    let (_dir, home) = fixture_database()?;
    let db = Connection::open(home.db_path())?;
    replace_positions(
        &db,
        "\"thread_id\" TEXT NOT NULL, \"turn_item_id\" TEXT NOT NULL, \
         \"ordinal\" INTEGER GENERATED ALWAYS AS (1) VIRTUAL, \
         PRIMARY KEY (\"thread_id\", \"turn_item_id\")",
        "\"thread_id\",\"turn_item_id\"",
        "\"thread_id\",\"turn_item_id\"",
    )?;
    drop(db);
    let report = check(&home)?;
    assert!(
        report.findings.iter().any(|f| {
            f.location == "orchestration_v2_turn_item_positions.ordinal"
                && f.expected == "writable column"
                && f.actual == "generated column"
        }),
        "{}",
        findings(&report)
    );
    Ok(())
}

#[test]
fn not_null_default_null_column_fails() -> anyhow::Result<()> {
    let _closed = ClosedInventory::new();
    let (_dir, home) = fixture_database()?;
    let db = Connection::open(home.db_path())?;
    replace_positions(
        &db,
        "\"thread_id\" TEXT NOT NULL, \"turn_item_id\" TEXT NOT NULL, \
         \"ordinal\" INTEGER NOT NULL, \
         \"x_null_default\" TEXT NOT NULL DEFAULT (NULL), \
         PRIMARY KEY (\"thread_id\", \"turn_item_id\"), UNIQUE (\"thread_id\", \"ordinal\")",
        "\"thread_id\",\"turn_item_id\",\"ordinal\",\"x_null_default\"",
        "\"thread_id\",\"turn_item_id\",\"ordinal\",''",
    )?;
    drop(db);
    let report = check(&home)?;
    assert!(
        report.findings.iter().any(|f| {
            f.location == "orchestration_v2_turn_item_positions.x_null_default"
                && f.actual == "NOT NULL without default"
        }),
        "{}",
        findings(&report)
    );
    Ok(())
}

#[test]
fn rowid_alias_primary_key_not_reported() -> anyhow::Result<()> {
    let _closed = ClosedInventory::new();
    let (_dir, home) = fixture_database()?;
    let db = Connection::open(home.db_path())?;
    replace_positions(
        &db,
        "\"thread_id\" TEXT NOT NULL, \"turn_item_id\" TEXT NOT NULL, \
         \"ordinal\" INTEGER NOT NULL, \"x_alias\" INTEGER PRIMARY KEY NOT NULL",
        "\"thread_id\",\"turn_item_id\",\"ordinal\",\"x_alias\"",
        "\"thread_id\",\"turn_item_id\",\"ordinal\",rowid",
    )?;
    drop(db);
    let report = check(&home)?;
    assert!(
        !report
            .findings
            .iter()
            .any(|f| f.location == "orchestration_v2_turn_item_positions.x_alias"),
        "{}",
        findings(&report)
    );
    assert!(report.ok(), "{}", findings(&report));
    Ok(())
}

#[test]
fn written_column_affinity_mismatch_fails() -> anyhow::Result<()> {
    let _closed = ClosedInventory::new();
    let (_dir, home) = fixture_database()?;
    let db = Connection::open(home.db_path())?;
    replace_positions(
        &db,
        "\"thread_id\" TEXT NOT NULL, \"turn_item_id\" TEXT NOT NULL, \
         \"ordinal\" TEXT NOT NULL, \
         PRIMARY KEY (\"thread_id\", \"turn_item_id\"), UNIQUE (\"thread_id\", \"ordinal\")",
        "\"thread_id\",\"turn_item_id\",\"ordinal\"",
        "\"thread_id\",\"turn_item_id\",\"ordinal\"",
    )?;
    drop(db);
    let report = check(&home)?;
    assert!(
        report.findings.iter().any(|f| {
            f.location == "orchestration_v2_turn_item_positions.ordinal"
                && f.expected == "INTEGER column"
                && f.actual == "TEXT (TEXT)"
        }),
        "{}",
        findings(&report)
    );
    Ok(())
}

#[test]
fn event_sequence_not_primary_key_fails() -> anyhow::Result<()> {
    let _closed = ClosedInventory::new();
    let (_dir, home) = fixture_database()?;
    let db = Connection::open(home.db_path())?;
    db.execute_batch(
        "PRAGMA legacy_alter_table=ON; \
         DROP TABLE IF EXISTS orchestration_events_replacement; \
         CREATE TABLE orchestration_events_replacement( \
           sequence INTEGER, event_id TEXT NOT NULL UNIQUE, aggregate_kind TEXT NOT NULL, \
           stream_id TEXT NOT NULL, stream_version INTEGER NOT NULL, event_type TEXT NOT NULL, \
           occurred_at TEXT NOT NULL, command_id TEXT, causation_event_id TEXT, \
           correlation_id TEXT, actor_kind TEXT NOT NULL, payload_json TEXT NOT NULL, \
           metadata_json TEXT NOT NULL, application_event_version INTEGER NOT NULL DEFAULT 1); \
         INSERT INTO orchestration_events_replacement \
           SELECT sequence,event_id,aggregate_kind,stream_id,stream_version,event_type, \
             occurred_at,command_id,causation_event_id,correlation_id,actor_kind, \
             payload_json,metadata_json,application_event_version FROM orchestration_events; \
         DROP TABLE orchestration_events; \
         ALTER TABLE orchestration_events_replacement RENAME TO orchestration_events; \
         PRAGMA legacy_alter_table=OFF;",
    )?;
    drop(db);
    let report = check(&home)?;
    assert!(
        report.findings.iter().any(|f| {
            f.location == "orchestration_events.sequence"
                && f.expected == "INTEGER PRIMARY KEY (assigned by SQLite)"
                && f.actual == "INTEGER (pk=0)"
        }),
        "{}",
        findings(&report)
    );
    Ok(())
}

#[test]
fn event_sequence_in_without_rowid_table_fails() -> anyhow::Result<()> {
    let _closed = ClosedInventory::new();
    let (_dir, home) = fixture_database()?;
    let db = Connection::open(home.db_path())?;
    db.execute_batch(
        "PRAGMA legacy_alter_table=ON; \
         CREATE TABLE orchestration_events_replacement( \
           sequence INTEGER PRIMARY KEY, event_id TEXT NOT NULL UNIQUE, aggregate_kind TEXT NOT NULL, \
           stream_id TEXT NOT NULL, stream_version INTEGER NOT NULL, event_type TEXT NOT NULL, \
           occurred_at TEXT NOT NULL, command_id TEXT, causation_event_id TEXT, \
           correlation_id TEXT, actor_kind TEXT NOT NULL, payload_json TEXT NOT NULL, \
           metadata_json TEXT NOT NULL, application_event_version INTEGER NOT NULL DEFAULT 1) \
           WITHOUT ROWID; \
         INSERT INTO orchestration_events_replacement \
           SELECT sequence,event_id,aggregate_kind,stream_id,stream_version,event_type, \
             occurred_at,command_id,causation_event_id,correlation_id,actor_kind, \
             payload_json,metadata_json,application_event_version FROM orchestration_events; \
         DROP TABLE orchestration_events; \
         ALTER TABLE orchestration_events_replacement RENAME TO orchestration_events; \
         PRAGMA legacy_alter_table=OFF;",
    )?;
    drop(db);
    let report = check(&home)?;
    // Without a rowid, SQLite doesn't assign `sequence`.
    assert!(
        report
            .findings
            .iter()
            .any(|f| f.location == "orchestration_events.sequence"),
        "{}",
        findings(&report)
    );
    Ok(())
}

#[test]
fn without_rowid_text_in_a_default_is_not_misread() -> anyhow::Result<()> {
    let _closed = ClosedInventory::new();
    let (_dir, home) = fixture_database()?;
    Connection::open(home.db_path())?.execute_batch(
        "ALTER TABLE orchestration_events ADD COLUMN note TEXT DEFAULT 'WITHOUT ROWID'",
    )?;
    let report = check(&home)?;
    assert!(report.ok(), "{}", findings(&report));
    Ok(())
}

#[test]
fn encoded_rejects_misspelled_key() {
    let err = writer::encoded::<payload::Metadata>(json!({"providerInstaceId":"secret-value"}))
        .unwrap_err();
    assert!(err.to_string().contains("providerInstaceId"), "{err}");
    assert!(!err.to_string().contains("secret-value"), "{err}");
}

#[test]
fn runtime_merge_preserves_t3_unknown_keys() -> anyhow::Result<()> {
    let _closed = ClosedInventory::new();
    let (_dir, home) = fixture_database()?;
    let req = request(&home, Provider::Codex, "runtime-unknown-keys")?;
    let id = thread_id_for("codex", "runtime-unknown-keys");
    let existing_entry = json!({
        "provider":"codex","providerInstanceId":"codex","providerSessionId":"other-session",
        "filePath":"/other","size":0,"mtimeMs":null,"device":0,"inode":null,
        "birthtimeMs":null,"futureEntryKey":"keep-me-entry"
    });
    let existing = json!({
        "cwd":"/old","futureTopKey":"keep-me-top","importedTranscripts":[existing_entry]
    });
    let db = Connection::open(home.db_path())?;
    db.execute(
        "INSERT INTO provider_session_runtime(thread_id,provider_name,adapter_key,runtime_mode,status,last_seen_at,resume_cursor_json,runtime_payload_json,provider_instance_id) VALUES (?1,'codex','codex','full-access','stopped','2026-10-01T12:00:00.000Z',?2,?3,'codex')",
        params![
            id,
            r#"{"threadId":"t3-cursor","futureCursorKey":1}"#,
            serde_json::to_string(&existing)?
        ],
    )?;
    drop(db);
    let report = import(&home, vec![req], &ImportOptions::default(), &mut |_| {})?;
    assert_eq!(report.imported, vec![id.clone()]);
    let db = Connection::open(home.db_path())?;
    let raw: String = db.query_row(
        "SELECT runtime_payload_json FROM provider_session_runtime WHERE thread_id=?",
        [&id],
        |r| r.get(0),
    )?;
    let runtime: Value = serde_json::from_str(&raw)?;
    // The upsert keeps T3's own cursor; a key our model lacks must not fail verification.
    let cursor: String = db.query_row(
        "SELECT resume_cursor_json FROM provider_session_runtime WHERE thread_id=?",
        [&id],
        |r| r.get(0),
    )?;
    assert_eq!(cursor, r#"{"threadId":"t3-cursor","futureCursorKey":1}"#);
    assert_eq!(runtime["futureTopKey"], "keep-me-top");
    let entries = runtime["importedTranscripts"].as_array().unwrap();
    assert_eq!(entries.len(), 2);
    assert_eq!(entries[0]["futureEntryKey"], "keep-me-entry");
    assert!(
        entries
            .iter()
            .any(|e| e["providerSessionId"] == "runtime-unknown-keys"),
        "{runtime}"
    );
    Ok(())
}
