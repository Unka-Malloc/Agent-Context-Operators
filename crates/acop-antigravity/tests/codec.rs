use acop::model::{Body, Conversation, RecordKind};
use std::path::PathBuf;

const AG_ID: &str = "12345678-1234-1234-1234-123456789abc";

/// Real transcripts live at `brain/<conversation-uuid>/transcript.jsonl`;
/// the directory uuid is every line's session group and the `session`
/// header redeclares the same id.
fn jsonl_fixture(dir: &tempfile::TempDir) -> PathBuf {
    let session_dir = dir.path().join("brain").join(AG_ID);
    std::fs::create_dir_all(&session_dir).unwrap();
    let path = session_dir.join("transcript.jsonl");
    std::fs::write(
        &path,
        concat!(
            r#"{"type":"session","id":"12345678-1234-1234-1234-123456789abc","cwd":"/work/proj","timestamp":"2026-01-01T10:00:00Z"}"#,
            "\n",
            r#"{"role":"user","text":"hello agent","timestamp":"2026-01-01T10:00:01Z"}"#,
            "\n",
            r#"{"type":"message","timestamp":"2026-01-01T10:00:02Z","message":{"role":"assistant","model":"m-1","content":[{"type":"thinking","thinking":"pondering"},{"type":"text","text":"working on it"}],"usage":{"promptTokens":10,"completionTokens":5}}}"#,
            "\n",
            "not json\n",
        ),
    )
    .unwrap();
    path
}

#[test]
fn decode_jsonl_through_the_generic_lane() {
    let dir = tempfile::tempdir().unwrap();
    let decoded = acop_antigravity::codec()
        .decode(&jsonl_fixture(&dir))
        .unwrap();
    let conv = &decoded.conversation;
    assert_eq!(conv.session_id, AG_ID);
    assert_eq!(conv.agent.as_deref(), Some("antigravity"));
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
fn decode_json_document_and_markdown() {
    let dir = tempfile::tempdir().unwrap();
    let json = dir.path().join("doc.json");
    std::fs::write(
        &json,
        serde_json::json!({
            "id": "ag-doc",
            "title": "synthetic conversation",
            "cwd": "/work/doc",
            "messages": [
                {"role": "user", "content": "question one"},
                {"role": "assistant", "content": [{"type": "text", "text": "answer one"}]},
            ]
        })
        .to_string(),
    )
    .unwrap();
    let decoded = acop_antigravity::codec().decode(&json).unwrap();
    assert_eq!(decoded.conversation.session_id, "ag-doc");
    assert_eq!(
        decoded.conversation.title.as_deref(),
        Some("synthetic conversation")
    );
    let kinds: Vec<RecordKind> = decoded
        .conversation
        .records
        .iter()
        .map(|r| r.kind())
        .collect();
    assert_eq!(kinds, [RecordKind::User, RecordKind::Assistant]);

    let md = dir.path().join("notes.md");
    std::fs::write(&md, "# Title\n\nuser: first\n\nassistant: second\n").unwrap();
    let decoded = acop_antigravity::codec().decode(&md).unwrap();
    assert_eq!(decoded.conversation.title.as_deref(), Some("Title"));
    let kinds: Vec<RecordKind> = decoded
        .conversation
        .records
        .iter()
        .map(|r| r.kind())
        .collect();
    assert_eq!(kinds, [RecordKind::User, RecordKind::Assistant]);
}

#[test]
fn session_id_uses_uuid_layout_then_stem() {
    let codec = acop_antigravity::codec();
    let dir = tempfile::tempdir().unwrap();
    let nested = dir
        .path()
        .join("brain/01234567-89ab-cdef-0123-456789abcdef/transcript.jsonl");
    std::fs::create_dir_all(nested.parent().unwrap()).unwrap();
    std::fs::write(&nested, r#"{"role":"user","text":"x"}"#).unwrap();
    assert_eq!(
        codec.session_id(&nested),
        "01234567-89ab-cdef-0123-456789abcdef"
    );
    let flat = dir.path().join("chat-9.jsonl");
    std::fs::write(&flat, r#"{"role":"user","text":"x"}"#).unwrap();
    assert_eq!(codec.session_id(&flat), "chat-9");
}

#[test]
fn select_session_files_accepts_the_declared_extension_set() {
    let codec = acop_antigravity::codec();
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
            "i.db",
            "j.vscdb"
        ]
    );
}

#[test]
fn encode_store_path_and_redact_pass_through() {
    let dir = tempfile::tempdir().unwrap();
    let codec = acop_antigravity::codec();

    let decoded = codec.decode(&jsonl_fixture(&dir)).unwrap();
    let encoded = codec.encode(&decoded.conversation).unwrap();
    assert!(!encoded.lines.is_empty());
    let first: serde_json::Value = serde_json::from_str(&encoded.lines[0]).unwrap();
    assert_eq!(first["type"], "system");

    let conv = Conversation::new("sess-1");
    let path = codec.store_path(dir.path(), &conv).unwrap();
    assert_eq!(
        path,
        dir.path().join(".gemini/antigravity-cli/sess-1.jsonl")
    );

    let line: serde_json::Value = serde_json::from_str(
        r#"{"type":"message","message":{"role":"assistant","content":[{"type":"text","text":"secret"}]}}"#,
    )
    .unwrap();
    let out = codec.redact_line(&line, "[redacted]").unwrap();
    assert_eq!(out["message"]["content"][0]["text"], "[redacted]");
    let header: serde_json::Value = serde_json::from_str(r#"{"type":"session","id":"x"}"#).unwrap();
    assert!(codec.redact_line(&header, "[redacted]").is_none());
}

#[test]
fn history_comes_from_the_card() {
    let codec = acop_antigravity::codec();
    let history = codec.history();
    assert_eq!(
        history
            .iter()
            .map(|root| (root.kind, root.path))
            .collect::<Vec<_>>(),
        [(
            "antigravity-cli-session-store",
            "{home}/.gemini/antigravity-cli"
        )]
    );
    assert_eq!(codec.session_kinds(), &["antigravity-cli-session-store"]);
    assert_eq!(codec.id(), "antigravity");
}

/// Container files enumerate one `SessionRef` per stored session key
/// through `acop::generic::sqlite_session_keys`.
#[test]
fn sqlite_file_enumerates_session_keys() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("store.sqlite");
    let connection = rusqlite::Connection::open(&db).unwrap();
    connection
        .execute_batch(
            "CREATE TABLE history (key TEXT, value TEXT);
             INSERT INTO history VALUES ('conv-1', '{\"role\":\"user\",\"text\":\"hi\"}');
             INSERT INTO history VALUES ('conv-1', '{\"role\":\"assistant\",\"text\":\"hello\"}');",
        )
        .unwrap();
    let sessions = acop_antigravity::codec().sessions_in_file(&db).unwrap();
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
    let codec = acop_antigravity::codec();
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
