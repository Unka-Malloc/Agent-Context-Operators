use acop::{Body, Codec, Conversation, LineAddressing, RecordKind};
use acop_devin::{decode_session_bounded, list_session_summaries, CODEC};
use rusqlite::{params, Connection};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};

fn fixture(dir: &Path) -> (PathBuf, Connection) {
    let path = dir.join("sessions.db");
    let db = Connection::open(&path).unwrap();
    db.execute_batch("
        CREATE TABLE sessions(id TEXT PRIMARY KEY,working_directory TEXT,model TEXT,
            created_at INTEGER,last_activity_at INTEGER,title TEXT, main_chain_id INTEGER,hidden INTEGER);
        CREATE INDEX idx_sessions_activity ON sessions(last_activity_at DESC);
        CREATE TABLE message_nodes(row_id INTEGER PRIMARY KEY,session_id TEXT,node_id INTEGER,
            parent_node_id INTEGER,chat_message TEXT,created_at INTEGER);
        CREATE UNIQUE INDEX idx_message_nodes_session ON message_nodes(session_id,node_id);
        INSERT INTO sessions VALUES('example','/synthetic/project','invented',100,1750000000123,'Synthetic title',4,0),
            ('older',NULL,NULL,NULL,15,NULL,NULL,0),('hidden',NULL,NULL,NULL,2000000000000,NULL,NULL,1);
    ").unwrap();
    (path, db)
}

fn add(db: &Connection, id: i64, parent: Option<i64>, msg: Value) {
    db.execute(
        "INSERT INTO message_nodes(session_id,node_id,parent_node_id,chat_message,created_at)
        VALUES ('example',?1,?2,?3,100)",
        params![id, parent, msg.to_string()],
    )
    .unwrap();
}

#[test]
fn catalogs_visible_metadata_and_addresses_each_row() {
    let dir = tempfile::tempdir().unwrap();
    let (path, _db) = fixture(dir.path());
    let refs = CODEC.sessions_in_file(&path).unwrap();
    assert_eq!(
        refs.iter().map(|s| s.id.as_str()).collect::<Vec<_>>(),
        ["example", "older"]
    );
    for s in &refs {
        assert_eq!(s.path, path);
        assert_eq!(s.key.as_ref(), Some(&s.id));
        assert!(s.parent.is_none());
    }
    let one = list_session_summaries(&path, Some(1)).unwrap();
    assert_eq!(one.len(), 1);
    assert_eq!(one[0].title.as_deref(), Some("Synthetic title"));
    assert_eq!(one[0].last_activity_at, Some(1750000000123));
    assert_eq!(list_session_summaries(&path, None).unwrap().len(), 2);
    assert!(list_session_summaries(&path, Some(0)).unwrap().is_empty());
    for id in ["hidden", "missing"] {
        assert!(decode_session_bounded(&path, id, None).unwrap().is_none());
    }
    assert!(
        CODEC.decode(&path).is_err(),
        "ambiguous container must not select a row"
    );
}

#[test]
fn walks_only_main_branch_and_projects_native_node_metadata() {
    let dir = tempfile::tempdir().unwrap();
    let (path, db) = fixture(dir.path());
    add(
        &db,
        1,
        None,
        json!({"role":"user","message_id":"question","content":"invented question"}),
    );
    add(
        &db,
        2,
        Some(1),
        json!({"role":"assistant","content":"abandoned"}),
    );
    add(
        &db,
        3,
        Some(1),
        json!({"role":"assistant","metadata":{"generation_model":"example-model","metrics":{"input_tokens":13}},
        "content":[{"type":"thinking","thinking":"invented idea"},{"type":"text","text":"example reply"},
                   {"type":"tool_use","name":"example","id":"call1","input":{"value":3}}]}),
    );
    add(
        &db,
        4,
        Some(3),
        json!({"role":"tool","tool_call_id":"call1","content":"invented result"}),
    );
    add(
        &db,
        5,
        Some(1),
        json!({"role":"user","content":"other branch"}),
    );
    let s = CODEC.sessions_in_file(&path).unwrap().remove(0);
    let d = CODEC.decode_session(&s).unwrap();
    assert_eq!(d.addressing, LineAddressing::Items);
    assert_eq!(d.record_lines, [0, 1, 3, 3, 3, 3, 4]);
    let c = d.conversation;
    assert_eq!(c.session_id, "example");
    assert_eq!(c.agent.as_deref(), Some("devin"));
    assert_eq!(c.title.as_deref(), Some("Synthetic title"));
    assert_eq!(c.cwd.as_deref(), Some("/synthetic/project"));
    assert_eq!(c.created_at.as_deref(), Some("1970-01-01T00:01:40.000Z"));
    assert_eq!(c.updated_at.as_deref(), Some("2025-06-15T15:06:40.123Z"));
    assert_eq!(
        c.records.iter().map(|r| r.kind()).collect::<Vec<_>>(),
        [
            RecordKind::Meta,
            RecordKind::User,
            RecordKind::Reasoning,
            RecordKind::Assistant,
            RecordKind::ToolCall,
            RecordKind::Meta,
            RecordKind::ToolResult
        ]
    );
    assert_eq!(c.records[1].id.as_deref(), Some("question"));
    assert!(matches!(&c.records[3].body,Body::Assistant{model:Some(m),..} if m=="example-model"));
    assert!(
        matches!(&c.records[4].body,Body::ToolCall{call_id:Some(c),args,..} if c=="call1" && args["value"]==3)
    );
    assert!(
        matches!(&c.records[5].body,Body::Meta{subtype,data} if subtype=="usage" && data["usage"]["input_tokens"]==13)
    );
    assert!(
        matches!(&c.records[6].body,Body::ToolResult{call_id:Some(c),content,..} if c=="call1" && content=="invented result")
    );
    assert!(!c.to_json().contains("abandoned"));
    assert!(!c.to_json().contains("other branch"));
    let tail = decode_session_bounded(&path, "example", Some(2))
        .unwrap()
        .unwrap();
    assert_eq!(tail.record_lines, &[0, 3, 3, 3, 3, 4]);
}

#[test]
fn tail_never_materializes_old_payloads_with_or_without_a_head() {
    let dir = tempfile::tempdir().unwrap();
    let (path, db) = fixture(dir.path());
    // A BLOB cannot be read as the required TEXT. Even just fetching all
    // rows into Rust before trimming the tail would fail this fixture.
    db.execute_batch(
        "
        WITH RECURSIVE n(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM n WHERE i<50000)
        INSERT INTO message_nodes(session_id,node_id,parent_node_id,chat_message,created_at)
        SELECT 'example',i,NULLIF(i-1,0),CASE WHEN i<49998 THEN x'00' ELSE
            json_object('role','user','content',cast(i AS TEXT)) END,100 FROM n;
        UPDATE sessions SET main_chain_id=50000 WHERE id='example'",
    )
    .unwrap();
    assert_eq!(list_session_summaries(&path, Some(1)).unwrap().len(), 1);
    for head in [Some(50000), None, Some(50001)] {
        db.execute(
            "UPDATE sessions SET main_chain_id=? WHERE id='example'",
            [head],
        )
        .unwrap();
        let d = decode_session_bounded(&path, "example", Some(3))
            .unwrap()
            .unwrap();
        assert_eq!(
            d.conversation.records[1..]
                .iter()
                .map(|r| r.text())
                .collect::<Vec<_>>(),
            ["49998", "49999", "50000"]
        );
        assert_eq!(d.record_lines, [0, 49998, 49999, 50000]);
    }
    assert_eq!(
        decode_session_bounded(&path, "example", Some(0))
            .unwrap()
            .unwrap()
            .record_lines,
        [0]
    );
}

#[test]
fn cycles_and_dangling_ancestors_are_local_to_the_selected_session() {
    let dir = tempfile::tempdir().unwrap();
    let (path, db) = fixture(dir.path());
    add(
        &db,
        4,
        Some(9),
        json!({"role":"user","content":"root substitute"}),
    );
    db.execute(
        "INSERT INTO message_nodes(session_id,node_id,chat_message) VALUES('older',9,'{}')",
        [],
    )
    .unwrap();
    assert_eq!(
        decode_session_bounded(&path, "example", None)
            .unwrap()
            .unwrap()
            .record_lines,
        [0, 1]
    );
    add(&db, 9, Some(4), json!({"role":"system","content":"noise"}));
    let d = decode_session_bounded(&path, "example", None)
        .unwrap()
        .unwrap();
    assert_eq!(d.record_lines, [0, 1]);
    assert_eq!(d.skipped.len(), 1);
    assert_eq!(d.skipped[0].reason, "projection");
}

#[test]
fn refuses_foreign_or_missing_databases_and_cannot_write() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("sessions.db");
    assert!(CODEC.sessions_in_file(&path).is_err());
    assert!(!path.exists());
    Connection::open(&path)
        .unwrap()
        .execute("CREATE TABLE sessions(id)", [])
        .unwrap();
    assert!(CODEC.sessions_in_file(&path).is_err());
    assert!(!CODEC.capabilities().writable);
    assert!(CODEC.redact_line(&json!({}), "marker").is_none());
    let c = Conversation::new("id");
    assert!(CODEC.encode(&c).is_err());
    assert!(CODEC.store_path(dir.path(), &c).is_err());
}
