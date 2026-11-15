//! Codec-level coverage for acop-codex over a fully synthetic rollout
//! file. Nothing here is real user data.

use acop::{Body, RecordKind};
use std::io::Write;

fn fixture() -> String {
    let lines = [
        serde_json::json!({"timestamp":"2026-01-01T00:00:00Z","type":"session_meta","payload":{"id":"11111111-2222-3333-4444-555555555555","timestamp":"2026-01-01T00:00:00Z","cwd":"/tmp/proj","originator":"codex_cli"}}),
        serde_json::json!({"timestamp":"2026-01-01T00:00:01Z","type":"turn_context","payload":{"cwd":"/tmp/proj"}}),
        serde_json::json!({"timestamp":"2026-01-01T00:00:02Z","type":"response_item","payload":{"type":"message","id":"msg_u1","role":"user","content":[{"type":"input_text","text":"hello agent"}]}}),
        serde_json::json!({"timestamp":"2026-01-01T00:00:03Z","type":"response_item","payload":{"type":"reasoning","id":"rs_1","summary":[{"type":"summary_text","text":"think about it"}],"encrypted_content":"blob"}}),
        serde_json::json!({"timestamp":"2026-01-01T00:00:04Z","type":"response_item","payload":{"type":"custom_tool_call","id":"ctc_1","call_id":"call_1","name":"exec","input":"echo hi"}}),
        serde_json::json!({"timestamp":"2026-01-01T00:00:05Z","type":"response_item","payload":{"type":"custom_tool_call_output","id":"ctco_1","call_id":"call_1","output":[{"type":"input_text","text":"hi"}]}}),
        serde_json::json!({"timestamp":"2026-01-01T00:00:06Z","type":"response_item","payload":{"type":"message","id":"msg_a1","role":"assistant","content":[{"type":"output_text","text":"done"}]}}),
        serde_json::json!({"timestamp":"2026-01-01T00:00:07Z","type":"event_msg","payload":{"type":"token_count","info":{"total":42}}}),
        serde_json::json!({"timestamp":"2026-01-01T00:00:08Z","type":"response_item","payload":{"type":"message","id":"msg_d1","role":"developer","content":[{"type":"input_text","text":"be good"}]}}),
    ];
    lines
        .iter()
        .map(serde_json::Value::to_string)
        .collect::<Vec<_>>()
        .join("\n")
        + "\n"
}

fn write_fixture(dir: &std::path::Path) -> std::path::PathBuf {
    let path = dir.join("rollout-2026-01-01T00-00-00-11111111-2222-3333-4444-555555555555.jsonl");
    let mut f = std::fs::File::create(&path).unwrap();
    f.write_all(fixture().as_bytes()).unwrap();
    path
}

#[test]
fn decode_maps_all_record_kinds() {
    let dir = tempfile::tempdir().unwrap();
    let path = write_fixture(dir.path());
    let d = acop_codex::codec().decode(&path).unwrap();
    let kinds: Vec<RecordKind> = d.conversation.records.iter().map(|r| r.kind()).collect();
    assert_eq!(
        kinds,
        vec![
            RecordKind::Meta, // session_meta
            RecordKind::Meta, // turn_context
            RecordKind::User,
            RecordKind::Reasoning,
            RecordKind::ToolCall,
            RecordKind::ToolResult,
            RecordKind::Assistant,
            RecordKind::Meta,   // event:token_count
            RecordKind::System, // developer message
        ]
    );
    assert_eq!(
        d.conversation.session_id,
        "11111111-2222-3333-4444-555555555555"
    );
    assert_eq!(d.conversation.cwd.as_deref(), Some("/tmp/proj"));
    assert_eq!(d.record_lines.len(), 9);
    assert_eq!(d.record_lines[2], 2); // user record ↔ its line index
    match &d.conversation.records[4].body {
        Body::ToolCall { call_id, name, .. } => {
            assert_eq!(call_id.as_deref(), Some("call_1"));
            assert_eq!(name, "exec");
        }
        other => panic!("expected tool-call, got {other:?}"),
    }
}

#[test]
fn encode_decode_roundtrip() {
    let dir = tempfile::tempdir().unwrap();
    let path = write_fixture(dir.path());
    let codec = acop_codex::codec();
    let conv = codec.decode(&path).unwrap().conversation;
    let enc = codec.encode(&conv).unwrap();
    // session_meta + 6 projectable records (3 meta kinds dropped)
    assert_eq!(enc.lines.len(), 7);
    assert_eq!(enc.projection.dropped.len(), 3); // both meta + event meta
    let tmp = dir.path().join("roundtrip.jsonl");
    std::fs::write(&tmp, enc.lines.join("\n")).unwrap();
    let re = codec.decode(&tmp).unwrap();
    let kinds: Vec<RecordKind> = re.conversation.records.iter().map(|r| r.kind()).collect();
    assert_eq!(
        kinds,
        vec![
            RecordKind::Meta, // regenerated session_meta
            RecordKind::User,
            RecordKind::Reasoning,
            RecordKind::ToolCall,
            RecordKind::ToolResult,
            RecordKind::Assistant,
            RecordKind::System,
        ]
    );
}

#[test]
fn latest_schema_roundtrips_reasoning_tools_and_reports_meta() {
    let dir = tempfile::tempdir().unwrap();
    let fixture = concat!(
        r#"{"timestamp":"2026-01-01T00:00:00Z","type":"session_meta","payload":{"id":"11111111-2222-3333-4444-555555555555","timestamp":"2026-01-01T00:00:00Z","cwd":"/tmp/proj","forked_from_id":"00000000-0000-0000-0000-000000000000","parent_thread_id":"00000000-0000-0000-0000-000000000000"}}"#,
        "\n",
        r#"{"timestamp":"2026-01-01T00:00:01Z","type":"response_item","payload":{"type":"reasoning","id":"rs_1","summary":[{"type":"summary_text","text":"think"}],"encrypted_content":"blob"}}"#,
        "\n",
        r#"{"timestamp":"2026-01-01T00:00:02Z","type":"response_item","payload":{"type":"custom_tool_call","id":"ctc_1","call_id":"call_1","name":"exec","input":"{\"cmd\":\"ls\"}"}}"#,
        "\n",
        r#"{"timestamp":"2026-01-01T00:00:03Z","type":"response_item","payload":{"type":"function_call","id":"fc_1","call_id":"call_2","name":"read","arguments":"{\"path\":\"/a\"}"}}"#,
        "\n",
        r#"{"timestamp":"2026-01-01T00:00:04Z","type":"response_item","payload":{"type":"custom_tool_call_output","id":"ctco_1","call_id":"call_1","output":[{"type":"input_text","text":"ok"}]}}"#,
        "\n",
        r#"{"timestamp":"2026-01-01T00:00:05Z","type":"compacted","payload":{"message":"","replacement_history":[{"type":"message","role":"user","content":[{"type":"input_text","text":"summary"}]}]}}"#,
        "\n",
    );
    let path = dir.path().join("rollout-latest.jsonl");
    std::fs::write(&path, fixture).unwrap();

    let codec = acop_codex::codec();
    let decoded = codec.decode(&path).unwrap();
    let kinds: Vec<RecordKind> = decoded
        .conversation
        .records
        .iter()
        .map(|record| record.kind())
        .collect();
    assert_eq!(
        kinds,
        [
            RecordKind::Meta, // session_meta (fork provenance)
            RecordKind::Reasoning,
            RecordKind::ToolCall,
            RecordKind::ToolCall,
            RecordKind::ToolResult,
            RecordKind::Meta, // compacted boundary
        ]
    );
    let meta = match &decoded.conversation.records[0].body {
        Body::Meta { data, .. } => data,
        other => panic!("expected session meta, got {other:?}"),
    };
    assert_eq!(
        meta["forked_from_id"],
        "00000000-0000-0000-0000-000000000000"
    );
    assert!(decoded.conversation.records.iter().any(|record| matches!(
        &record.body,
        Body::Meta { subtype, .. } if subtype == "codex:compacted"
    )));

    let encoded = codec.encode(&decoded.conversation).unwrap();
    // session_meta and compacted are store metadata the wire cannot carry
    // as conversation; the drop is reported, not silent.
    assert_eq!(encoded.projection.dropped.len(), 2);
    assert!(encoded
        .projection
        .dropped
        .iter()
        .all(|(_, kind)| *kind == RecordKind::Meta));
    assert!(encoded
        .projection
        .adapted
        .iter()
        .any(|(_, kind)| *kind == RecordKind::Reasoning));

    let back_path = dir.path().join("roundtrip-latest.jsonl");
    std::fs::write(&back_path, encoded.lines.join("\n")).unwrap();
    let back = codec.decode(&back_path).unwrap().conversation;
    let back_kinds: Vec<RecordKind> = back.records.iter().map(|record| record.kind()).collect();
    assert_eq!(
        back_kinds,
        [
            RecordKind::Meta,
            RecordKind::Reasoning,
            RecordKind::ToolCall,
            RecordKind::ToolCall,
            RecordKind::ToolResult,
        ]
    );
    match &back.records[1].body {
        Body::Reasoning { text } => assert_eq!(text, "think"),
        other => panic!("expected reasoning, got {other:?}"),
    }
    match &back.records[2].body {
        Body::ToolCall { name, args, .. } => {
            assert_eq!(name, "exec");
            assert_eq!(args, &serde_json::json!("{\"cmd\":\"ls\"}"));
        }
        other => panic!("expected tool call, got {other:?}"),
    }
}

#[test]
fn redact_scrubs_text() {
    let codec = acop_codex::codec();
    let line: serde_json::Value = serde_json::from_str(
        r#"{"timestamp":"t","type":"response_item","payload":{"type":"message","role":"assistant","content":[{"type":"output_text","text":"secret"}]}}"#,
    )
    .unwrap();
    let red = codec.redact_line(&line, "<x>").unwrap();
    assert_eq!(
        red["payload"]["content"][0]["text"].as_str().unwrap(),
        "<x>"
    );
    // Reasoning: encrypted blob must also be cleared.
    let rs: serde_json::Value = serde_json::from_str(
        r#"{"timestamp":"t","type":"response_item","payload":{"type":"reasoning","summary":[{"type":"summary_text","text":"s"}],"encrypted_content":"blob"}}"#,
    )
    .unwrap();
    let red = codec.redact_line(&rs, "<x>").unwrap();
    assert!(red["payload"]["encrypted_content"].is_null());
    assert_eq!(red["payload"]["summary"][0]["text"], "<x>");
}

#[test]
fn store_path_layout() {
    let home = tempfile::tempdir().unwrap();
    let mut conv = acop::Conversation::new("abcdefab-0000-0000-0000-000000000000");
    conv.cwd = Some("/tmp/proj".into());
    let p = acop_codex::codec().store_path(home.path(), &conv).unwrap();
    let mut parts = p.strip_prefix(home.path()).unwrap().components();
    assert_eq!(parts.next().unwrap().as_os_str(), ".codex");
    assert_eq!(parts.next().unwrap().as_os_str(), "sessions");
    assert!(p
        .file_name()
        .unwrap()
        .to_string_lossy()
        .starts_with("rollout-"));
    assert!(p
        .file_name()
        .unwrap()
        .to_string_lossy()
        .ends_with("-abcdefab-0000-0000-0000-000000000000.jsonl"));
}

#[test]
fn archive_session_moves_rollout_into_archived_sessions() {
    let home = tempfile::tempdir().unwrap();
    let dir = home.path().join(".codex/sessions/2026/01/01");
    std::fs::create_dir_all(&dir).unwrap();
    let rollout =
        dir.join("rollout-2026-01-01T00-00-00-abcdefab-1234-5678-9abc-def012345678.jsonl");
    std::fs::write(&rollout, "{\"type\":\"session_meta\",\"payload\":{\"id\":\"abcdefab-1234-5678-9abc-def012345678\"}}\n").unwrap();
    let codec = acop_codex::codec();
    let session = acop::codec::SessionRef {
        id: "abcdefab-1234-5678-9abc-def012345678".into(),
        path: rollout.clone(),
        key: None,
        parent: None,
    };

    // dry-run reports the marker applies without moving anything.
    assert!(codec.archive_session(&session, home.path(), true).unwrap());
    assert!(rollout.exists());

    // The real archive relocates the rollout under the archived root.
    assert!(codec.archive_session(&session, home.path(), false).unwrap());
    assert!(!rollout.exists());
    let archived = home
        .path()
        .join(".codex/archived_sessions")
        .join(rollout.file_name().unwrap());
    assert!(archived.exists());

    // Re-archiving an already-archived file is a no-op success.
    let session2 = acop::codec::SessionRef {
        path: archived,
        ..session.clone()
    };
    assert!(codec
        .archive_session(&session2, home.path(), false)
        .unwrap());

    // A container-keyed session has no file to move.
    let keyed = acop::codec::SessionRef {
        key: Some("row:1".into()),
        ..session
    };
    assert!(!codec.archive_session(&keyed, home.path(), false).unwrap());
}
