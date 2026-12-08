//! Codec-level coverage for acop-grok over synthetic Grok Build artifacts.
//! Every id, path, token count and conversation string here is invented.

use acop::model::{Body, Conversation, RecordKind};
use acop::store::HistoryRoot;
use acop::StoreKind;
use serde_json::json;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

static ENV_LOCK: Mutex<()> = Mutex::new(());

fn session_dir(home: &Path) -> PathBuf {
    home.join(".grok/sessions/%2Ftmp%2Facop-synthetic/11111111-2222-3333-4444-555555555555")
}

fn write_fixture(home: &Path) -> PathBuf {
    let dir = session_dir(home);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("summary.json"),
        serde_json::to_string_pretty(&json!({
            "info": {
                "id": "11111111-2222-3333-4444-555555555555",
                "cwd": "/tmp/acop-synthetic"
            },
            "session_summary": "synthetic fallback title",
            "generated_title": "synthetic grok session",
            "created_at": "2026-01-01T00:00:00Z",
            "updated_at": "2026-01-01T00:04:00Z",
            "num_messages": 5,
            "num_chat_messages": 5,
            "current_model_id": "grok-synthetic-1",
            "parent_session_id": "00000000-0000-0000-0000-000000000000"
        }))
        .unwrap(),
    )
    .unwrap();
    let updates = [
        json!({"timestamp":1767225601,"method":"session/update","params":{"sessionId":"11111111-2222-3333-4444-555555555555","update":{"sessionUpdate":"user_message_chunk","content":{"type":"text","text":"summarize the synthetic release"}}}}),
        json!({"timestamp":1767225602,"method":"session/update","params":{"sessionId":"11111111-2222-3333-4444-555555555555","update":{"sessionUpdate":"agent_thought_chunk","content":{"type":"text","text":"compare the synthetic bullets"}}}}),
        json!({"timestamp":1767225603,"method":"session/update","params":{"sessionId":"11111111-2222-3333-4444-555555555555","update":{"sessionUpdate":"tool_call","toolCallId":"tool-1","title":"read","kind":"read","status":"pending","rawInput":{"path":"/tmp/acop-synthetic/notes.md"}}}}),
        json!({"timestamp":1767225604,"method":"session/update","params":{"sessionId":"11111111-2222-3333-4444-555555555555","update":{"sessionUpdate":"tool_call_update","toolCallId":"tool-1","status":"completed","rawOutput":"synthetic file body"}}}),
        json!({"timestamp":1767225605,"method":"session/update","params":{"sessionId":"11111111-2222-3333-4444-555555555555","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"synthetic summary complete"}}}}),
        json!({"timestamp":1767225606,"method":"_x.ai/session/update","params":{"sessionId":"11111111-2222-3333-4444-555555555555","update":{"sessionUpdate":"auto_compact_completed","tokens_after":100}}}),
    ];
    let path = dir.join("updates.jsonl");
    std::fs::write(
        &path,
        updates
            .iter()
            .map(serde_json::Value::to_string)
            .collect::<Vec<_>>()
            .join("\n")
            + "\n",
    )
    .unwrap();
    path
}

fn usage_fixture() -> String {
    json!({
        "sessionId": "11111111-2222-3333-4444-555555555555",
        "updatedAt": "2026-01-01T00:04:00Z",
        "session": {
            "inputTokens": 120,
            "outputTokens": 30,
            "cachedReadTokens": 40,
            "cacheCreationTokens": 10,
            "reasoningTokens": 5,
            "totalTokens": 150,
            "modelCalls": 2,
            "costUsdTicks": 250000000i64,
            "turnCount": 2,
            "primaryModelId": "grok-synthetic-1",
            "modelUsage": {
                "grok-synthetic-1": {
                    "inputTokens": 120,
                    "outputTokens": 30,
                    "cachedReadTokens": 40,
                    "cacheCreationTokens": 10,
                    "reasoningTokens": 5,
                    "totalTokens": 150,
                    "modelCalls": 2
                }
            }
        },
        "turns": [
            {
                "turnNumber": 1,
                "endedAt": "2026-01-01T00:02:00Z",
                "inputTokens": 50,
                "outputTokens": 10,
                "cachedReadTokens": 20,
                "cacheCreationTokens": 4,
                "totalTokens": 60,
                "modelCalls": 1,
                "primaryModelId": "grok-synthetic-1"
            },
            {
                "turnNumber": 2,
                "endedAt": "2026-01-01T00:04:00Z",
                "inputTokens": 70,
                "outputTokens": 20,
                "cachedReadTokens": 20,
                "cacheCreationTokens": 6,
                "totalTokens": 90,
                "modelCalls": 1,
                "primaryModelId": "grok-synthetic-1"
            }
        ]
    })
    .to_string()
}

#[test]
fn decode_projects_acp_updates_and_sidecar_metadata() {
    let home = tempfile::tempdir().unwrap();
    let path = write_fixture(home.path());
    let decoded = acop_grok::codec().decode(&path).unwrap();
    let conv = &decoded.conversation;
    assert_eq!(conv.session_id, "11111111-2222-3333-4444-555555555555");
    assert_eq!(conv.agent.as_deref(), Some("grok"));
    assert_eq!(conv.title.as_deref(), Some("synthetic grok session"));
    assert_eq!(conv.cwd.as_deref(), Some("/tmp/acop-synthetic"));
    assert_eq!(conv.created_at.as_deref(), Some("2026-01-01T00:00:00Z"));
    let kinds: Vec<RecordKind> = conv.records.iter().map(|record| record.kind()).collect();
    assert_eq!(
        kinds,
        [
            RecordKind::User,
            RecordKind::Reasoning,
            RecordKind::ToolCall,
            RecordKind::ToolResult,
            RecordKind::Assistant,
            RecordKind::Meta,
        ]
    );
    assert_eq!(decoded.record_lines, [0, 1, 2, 3, 4, 5]);
    match &conv.records[2].body {
        Body::ToolCall {
            call_id,
            name,
            args,
        } => {
            assert_eq!(call_id.as_deref(), Some("tool-1"));
            assert_eq!(name, "read");
            assert_eq!(args["path"], "/tmp/acop-synthetic/notes.md");
        }
        other => panic!("expected tool call, got {other:?}"),
    }
    match &conv.records[3].body {
        Body::ToolResult {
            content, is_error, ..
        } => {
            assert_eq!(content, "synthetic file body");
            assert!(!is_error);
        }
        other => panic!("expected tool result, got {other:?}"),
    }
    assert_eq!(
        conv.records[0].ts.as_deref(),
        Some("2026-01-01T00:00:01.000Z")
    );
}

#[test]
fn enumerate_uses_session_directories_and_parent_links() {
    let _guard = ENV_LOCK.lock().unwrap();
    let home = tempfile::tempdir().unwrap();
    write_fixture(home.path());
    let codec = acop_grok::codec();
    let root = codec
        .history()
        .into_iter()
        .find(|root: &HistoryRoot| root.kind == "grok-session-store")
        .unwrap();
    assert_eq!(root.store, StoreKind::Directory);
    let expanded = codec.expand_root(&root, home.path());
    let sessions = codec.enumerate(&root, &expanded).unwrap();
    assert_eq!(sessions.len(), 1);
    assert_eq!(sessions[0].id, "11111111-2222-3333-4444-555555555555");
    assert_eq!(
        sessions[0].parent.as_deref(),
        Some("00000000-0000-0000-0000-000000000000")
    );
    assert_eq!(sessions[0].path.file_name().unwrap(), "updates.jsonl");
}

#[test]
fn grok_home_env_relocates_session_root() {
    let _guard = ENV_LOCK.lock().unwrap();
    let home = tempfile::tempdir().unwrap();
    let grok_home = tempfile::tempdir().unwrap();
    let codec = acop_grok::codec();
    let root = codec
        .history()
        .into_iter()
        .find(|root| root.kind == "grok-session-store")
        .unwrap();
    std::env::set_var("GROK_HOME", grok_home.path());
    let expanded = codec.expand_root(&root, home.path());
    std::env::remove_var("GROK_HOME");
    assert_eq!(expanded, grok_home.path().join("sessions"));
}

#[test]
fn decode_accepts_legacy_raw_session_notifications() {
    let home = tempfile::tempdir().unwrap();
    let dir = session_dir(home.path());
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("updates.jsonl");
    std::fs::write(
        &path,
        concat!(
            r#"{"sessionId":"legacy-synthetic","update":{"sessionUpdate":"user_message_chunk","content":{"type":"text","text":"legacy synthetic prompt"}}}"#,
            "\n"
        ),
    )
    .unwrap();
    let decoded = acop_grok::codec().decode(&path).unwrap();
    assert_eq!(decoded.conversation.session_id, "legacy-synthetic");
    assert_eq!(decoded.conversation.records.len(), 1);
    assert_eq!(
        decoded.conversation.records[0].text(),
        "legacy synthetic prompt"
    );
    assert_eq!(decoded.record_lines, [0]);
}

#[test]
fn encode_roundtrips_native_acp_envelopes() {
    let home = tempfile::tempdir().unwrap();
    let path = write_fixture(home.path());
    let codec = acop_grok::codec();
    let conv = codec.decode(&path).unwrap().conversation;
    let encoded = codec.encode(&conv).unwrap();
    assert_eq!(encoded.projection.dropped.len(), 1); // xAI metadata is outside the fixed ACP vocabulary
    assert_eq!(encoded.lines.len(), 5);
    let lines: Vec<serde_json::Value> = encoded
        .lines
        .iter()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(lines[0]["method"], "session/update");
    assert_eq!(
        lines[0]["params"]["update"]["sessionUpdate"],
        "user_message_chunk"
    );
    assert_eq!(
        lines[1]["params"]["update"]["sessionUpdate"],
        "agent_thought_chunk"
    );
    assert_eq!(lines[2]["params"]["update"]["toolCallId"], "tool-1");
    assert_eq!(
        lines[3]["params"]["update"]["rawOutput"],
        "synthetic file body"
    );
    assert_eq!(
        lines[4]["params"]["update"]["content"]["text"],
        "synthetic summary complete"
    );
}

#[test]
fn store_path_uses_encoded_cwd_layout() {
    let _guard = ENV_LOCK.lock().unwrap();
    let home = tempfile::tempdir().unwrap();
    let mut conv = Conversation::new("22222222-3333-4444-5555-666666666666");
    conv.cwd = Some("/tmp/acop synthetic".to_string());
    let path = acop_grok::codec().store_path(home.path(), &conv).unwrap();
    assert_eq!(
        path,
        home.path().join(".grok/sessions/%2Ftmp%2Facop%20synthetic/22222222-3333-4444-5555-666666666666/updates.jsonl")
    );
}

#[test]
fn store_path_uses_hash_fallback_for_overlong_cwd() {
    let home = tempfile::tempdir().unwrap();
    let _guard = ENV_LOCK.lock().unwrap();
    let mut conv = Conversation::new("33333333-4444-5555-6666-777777777777");
    let cwd = format!("/tmp/{}", "中".repeat(80));
    conv.cwd = Some(cwd.clone());
    let path = acop_grok::codec().store_path(home.path(), &conv).unwrap();
    let encoded = path
        .components()
        .nth_back(2)
        .unwrap()
        .as_os_str()
        .to_str()
        .unwrap();
    assert!(encoded.len() <= 255);
    assert!(encoded.starts_with("workspace-"));
    let hash = blake3::hash(cwd.as_bytes()).to_hex();
    assert!(encoded.ends_with(&hash[..16]));
}

#[test]
fn redact_rewrites_streamed_text_and_tool_payloads() {
    let codec = acop_grok::codec();
    let line = json!({"timestamp":1,"method":"session/update","params":{"sessionId":"s","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"synthetic secret"}}}});
    let redacted = codec.redact_line(&line, "<redacted>").unwrap();
    assert_eq!(
        redacted["params"]["update"]["content"]["text"],
        "<redacted>"
    );
    let tool = json!({"timestamp":1,"method":"session/update","params":{"sessionId":"s","_meta":{"payloadMirror":"synthetic secret"},"update":{"sessionUpdate":"tool_call","toolCallId":"t","title":"read synthetic secret","rawInput":{"path":"/secret"},"locations":[{"path":"/secret"}]}}});
    let redacted = codec.redact_line(&tool, "<redacted>").unwrap();
    assert_eq!(redacted["params"]["update"]["title"], "<redacted>");
    assert_eq!(redacted["params"]["update"]["rawInput"], "<redacted>");
    assert_eq!(redacted["params"]["update"]["locations"], json!([]));
    assert_eq!(redacted["params"]["_meta"]["acopRedacted"], "<redacted>");

    let legacy = json!({"sessionId":"s","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"legacy synthetic secret"}}});
    let redacted = codec.redact_line(&legacy, "<redacted>").unwrap();
    assert_eq!(redacted["update"]["content"]["text"], "<redacted>");

    let diff = json!({"timestamp":1,"method":"session/update","params":{"sessionId":"s","update":{"sessionUpdate":"tool_call_update","toolCallId":"t","status":"completed","content":[{"type":"diff","path":"/synthetic","oldText":"old secret","newText":"new secret"}]}}});
    let redacted = codec.redact_line(&diff, "<redacted>").unwrap();
    assert_eq!(
        redacted["params"]["update"]["content"][0]["content"]["text"],
        "<redacted>"
    );
}

#[test]
fn usage_json_decodes_native_totals_and_turns() {
    let usage = acop_grok::decode_usage_json(&usage_fixture()).unwrap();
    assert_eq!(usage.session_id, "11111111-2222-3333-4444-555555555555");
    assert_eq!(usage.session.input_tokens, 120);
    assert_eq!(usage.session.cached_read_tokens, 40);
    assert_eq!(usage.session.cache_creation_tokens, 10);
    assert_eq!(usage.session.model_calls, 2);
    assert_eq!(usage.turns.len(), 2);
    assert_eq!(usage.turns[1].usage.output_tokens, 20);

    let encoded = acop_grok::encode_usage_json(&usage).unwrap();
    let roundtrip = acop_grok::decode_usage_json(&encoded).unwrap();
    assert_eq!(roundtrip, usage);
}

#[test]
fn usage_contract_projects_turn_details() {
    let usage = acop_grok::decode_usage_json(&usage_fixture()).unwrap();
    let contract = acop_grok::usage_session_contract(&usage);
    assert_eq!(contract.id, usage.session_id);
    assert_eq!(contract.model.as_deref(), Some("grok-synthetic-1"));
    assert_eq!(contract.tokens.input, Some(120));
    assert_eq!(contract.tokens.output, Some(30));
    assert_eq!(contract.tokens.cache_read, Some(40));
    assert_eq!(contract.tokens.cache_write, Some(10));
    assert_eq!(contract.requests, Some(2));
    assert_eq!(contract.details.len(), 2);
    assert_eq!(contract.details[0].key, "turn:1");
    assert_eq!(contract.details[0].requests, Some(1));
    assert!(!contract.details[0].time_inferred);
}

#[test]
fn usage_file_helper_points_at_sibling_artifact() {
    assert_eq!(
        acop_grok::usage_file_for_updates(Path::new("/synthetic/session/updates.jsonl")),
        PathBuf::from("/synthetic/session/usage.json")
    );
}
