use acop::model::{Body, Conversation, RecordKind};
use std::path::PathBuf;

fn jsonl_fixture(dir: &tempfile::TempDir) -> PathBuf {
    let path = dir.path().join("transcript.ndjson");
    std::fs::write(
        &path,
        concat!(
            r#"{"type":"session","id":"claw-42","cwd":"/work/proj","timestamp":"2026-01-01T10:00:00Z"}"#,
            "\n",
            r#"{"sessionId":"claw-42","role":"user","text":"hello agent","timestamp":"2026-01-01T10:00:01Z"}"#,
            "\n",
            r#"{"sessionId":"claw-42","type":"message","timestamp":"2026-01-01T10:00:02Z","message":{"role":"assistant","model":"m-1","content":[{"type":"thinking","thinking":"pondering"},{"type":"text","text":"working on it"}],"usage":{"promptTokens":10,"completionTokens":5}}}"#,
            "\n",
            "not json\n",
        ),
    )
    .unwrap();
    path
}

#[test]
fn decode_ndjson_through_the_generic_lane() {
    let dir = tempfile::tempdir().unwrap();
    let decoded = acop_openclaw::codec().decode(&jsonl_fixture(&dir)).unwrap();
    let conv = &decoded.conversation;
    assert_eq!(conv.session_id, "claw-42");
    assert_eq!(conv.agent.as_deref(), Some("openclaw"));
    assert_eq!(conv.cwd.as_deref(), Some("/work/proj"));
    let kinds: Vec<RecordKind> = conv.records.iter().map(|r| r.kind()).collect();
    assert_eq!(
        kinds,
        [
            RecordKind::System, // the {"type":"session"} header event
            RecordKind::User,
            RecordKind::Reasoning,
            RecordKind::Assistant,
            RecordKind::Meta, // usage on the assistant line
        ]
    );
    assert!(decoded.skipped.iter().any(|s| s.reason == "corrupt"));
}

#[test]
fn decode_json_document_and_log() {
    let dir = tempfile::tempdir().unwrap();
    let json = dir.path().join("doc.json");
    std::fs::write(
        &json,
        serde_json::json!([
            {"role": "user", "text": "hi"},
            {"role": "agent", "text": "hello", "model": "m-1"},
        ])
        .to_string(),
    )
    .unwrap();
    let decoded = acop_openclaw::codec().decode(&json).unwrap();
    let kinds: Vec<RecordKind> = decoded
        .conversation
        .records
        .iter()
        .map(|r| r.kind())
        .collect();
    assert_eq!(kinds, [RecordKind::User, RecordKind::Assistant]);

    let log = dir.path().join("run.log");
    std::fs::write(&log, "user: first\n\nassistant: second\n").unwrap();
    let decoded = acop_openclaw::codec().decode(&log).unwrap();
    let kinds: Vec<RecordKind> = decoded
        .conversation
        .records
        .iter()
        .map(|r| r.kind())
        .collect();
    assert_eq!(kinds, [RecordKind::User, RecordKind::Assistant]);
}

#[test]
fn select_session_files_accepts_the_declared_extension_set() {
    let codec = acop_openclaw::codec();
    let files = vec![
        PathBuf::from("a.jsonl"),
        PathBuf::from("b.ndjson"),
        PathBuf::from("c.json"),
        PathBuf::from("d.md"),
        PathBuf::from("e.txt"),
        PathBuf::from("f.log"),
        PathBuf::from("g.sqlite"),
        PathBuf::from("h.sqlite3"),
        PathBuf::from("i.db"),
        PathBuf::from("j.vscdb"),
        PathBuf::from("k.jsonl.backup"),
        PathBuf::from("codebase-external.sqlite"),
        PathBuf::from("l.png"),
    ];
    let names: Vec<String> = codec
        .select_session_files(files)
        .iter()
        .map(|p| p.file_name().unwrap().to_string_lossy().into_owned())
        .collect();
    assert_eq!(
        names,
        [
            "a.jsonl",
            "b.ndjson",
            "c.json",
            "d.md",
            "e.txt",
            "f.log",
            "g.sqlite",
            "h.sqlite3",
            "i.db"
        ]
    );
}

#[test]
fn encode_store_path_and_redact_pass_through() {
    let dir = tempfile::tempdir().unwrap();
    let codec = acop_openclaw::codec();

    let decoded = codec.decode(&jsonl_fixture(&dir)).unwrap();
    let encoded = codec.encode(&decoded.conversation).unwrap();
    assert!(!encoded.lines.is_empty());

    let conv = Conversation::new("sess-1");
    let path = codec.store_path(dir.path(), &conv).unwrap();
    assert_eq!(path, dir.path().join(".openclaw/sess-1.jsonl"));

    let line: serde_json::Value = serde_json::from_str(
        r#"{"type":"message","message":{"role":"assistant","content":[{"type":"text","text":"secret"}]}}"#,
    )
    .unwrap();
    let out = codec.redact_line(&line, "[redacted]").unwrap();
    assert_eq!(out["message"]["content"][0]["text"], "[redacted]");
}

#[test]
fn history_comes_from_the_card() {
    let codec = acop_openclaw::codec();
    let history = codec.history();
    assert_eq!(
        history
            .iter()
            .map(|root| (root.kind, root.path))
            .collect::<Vec<_>>(),
        [("openclaw-store", "{home}/.openclaw")]
    );
    assert_eq!(codec.session_kinds(), &["openclaw-store"]);
    assert_eq!(codec.id(), "openclaw");
}

/// Container files enumerate one `SessionRef` per stored session key
/// through `acop::generic::sqlite_session_keys`.
#[test]
fn sqlite_file_enumerates_session_keys() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("store.db");
    let connection = rusqlite::Connection::open(&db).unwrap();
    connection
        .execute_batch(
            "CREATE TABLE history (key TEXT, value TEXT);
             INSERT INTO history VALUES ('conv-1', '{\"role\":\"user\",\"text\":\"hi\"}');
             INSERT INTO history VALUES ('conv-1', '{\"role\":\"assistant\",\"text\":\"hello\"}');",
        )
        .unwrap();
    let sessions = acop_openclaw::codec().sessions_in_file(&db).unwrap();
    assert!(!sessions.is_empty());
    assert!(sessions.iter().all(|s| s.key.is_some() && s.path == db));
}

#[test]
fn latest_schema_roundtrips_reasoning_tools_branch_and_compaction() {
    let dir = tempfile::tempdir().unwrap();
    let id = "12345678-1234-1234-1234-123456789abc";
    let path = dir.path().join("transcript.jsonl");
    std::fs::write(
        &path,
        concat!(
            r#"{"type":"session","sessionId":"12345678-1234-1234-1234-123456789abc","id":"12345678-1234-1234-1234-123456789abc","cwd":"/work/proj","timestamp":"2026-01-01T10:00:00Z"}"#,
            "\n",
            r#"{"sessionId":"12345678-1234-1234-1234-123456789abc","role":"user","id":"u1","parentId":null,"text":"hello agent","timestamp":"2026-01-01T10:00:01Z"}"#,
            "\n",
            r#"{"sessionId":"12345678-1234-1234-1234-123456789abc","type":"message","id":"a1","parentId":"u1","timestamp":"2026-01-01T10:00:02Z","message":{"role":"assistant","model":"m-1","content":[{"type":"thinking","thinking":"chain of thought"},{"type":"toolCall","id":"c1","name":"read","arguments":{"path":"/a"}},{"type":"text","text":"answer"}]}}"#,
            "\n",
            r#"{"sessionId":"12345678-1234-1234-1234-123456789abc","type":"compaction","id":"k1","parentId":"a1","summary":"compressed summary","timestamp":"2026-01-01T10:00:03Z"}"#,
            "\n",
        ),
    )
    .unwrap();
    let codec = acop_openclaw::codec();
    let decoded = codec.decode(&path).unwrap();
    assert_eq!(decoded.conversation.session_id, id);
    let kinds: Vec<RecordKind> = decoded
        .conversation
        .records
        .iter()
        .map(|record| record.kind())
        .collect();
    assert_eq!(
        kinds,
        [
            RecordKind::System, // session header
            RecordKind::User,
            RecordKind::Reasoning,
            RecordKind::ToolCall,
            RecordKind::Assistant,
            RecordKind::System, // compaction boundary
        ]
    );
    match &decoded.conversation.records[2].body {
        Body::Reasoning { text } => assert_eq!(text, "chain of thought"),
        other => panic!("expected reasoning, got {other:?}"),
    }
    assert_eq!(decoded.conversation.records[2].id.as_deref(), Some("a1"));
    assert_eq!(
        decoded.conversation.records[2].parent.as_deref(),
        Some("u1")
    );
    assert_eq!(decoded.conversation.records[3].id.as_deref(), Some("a1"));
    assert_eq!(
        decoded.conversation.records[5].parent.as_deref(),
        Some("a1")
    );

    let encoded = codec.encode(&decoded.conversation).unwrap();
    let lines: Vec<serde_json::Value> = encoded
        .lines
        .iter()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    // The assistant run keeps one node identity; the compaction line
    // keeps its branch edge.
    assert!(lines
        .iter()
        .any(|line| line["id"] == "a1" && line["parentId"] == "u1"));
    assert!(lines
        .iter()
        .any(|line| line["id"] == "k1" && line["parentId"] == "a1"));

    let back_path = dir.path().join("roundtrip.jsonl");
    std::fs::write(&back_path, encoded.lines.join("\n")).unwrap();
    let back = codec.decode(&back_path).unwrap().conversation;
    let back_kinds: Vec<RecordKind> = back.records.iter().map(|record| record.kind()).collect();
    assert_eq!(back_kinds, kinds);
    assert!(back.records.iter().any(|record| matches!(
        &record.body,
        Body::System { subtype, text } if subtype == "compaction" && text == "compressed summary"
    )));
    match back
        .records
        .iter()
        .find(|record| record.kind() == RecordKind::ToolCall)
        .map(|record| &record.body)
    {
        Some(Body::ToolCall { args, .. }) => assert_eq!(args["path"], "/a"),
        other => panic!("expected tool call, got {other:?}"),
    }
}
