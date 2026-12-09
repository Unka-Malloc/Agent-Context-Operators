use acop::{Body, Codec, Conversation, LineAddressing, Record, RecordKind};
use acop_factory::{probe_session_header, CODEC};
use serde_json::{json, Value};
use std::fs;
use std::path::Path;

fn fixture(path: &Path) {
    let rows = [
        json!({"type":"session_start","id":"native-id","cwd":"/synthetic/demo","title":"Sample session","version":1,"timestamp":"2025-01-01T00:00:00Z"}),
        json!({"type":"message","id":"u","timestamp":"2025-01-01T00:00:01Z","message":{"role":"user","content":"a question"}}),
        json!({"type":"message","id":"a","parentId":"u","timestamp":"2025-01-01T00:00:02Z","message":{"role":"assistant","model":"sample-model","content":[{"type":"thinking","thinking":"an idea"},{"type":"text","text":"a reply"},{"type":"tool_use","id":"t","name":"sample_tool","input":{"count":1}}]}}),
        json!({"type":"message","id":"r","timestamp":"2025-01-01T00:00:03Z","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"t","content":[{"type":"text","text":"example error"}],"is_error":true}]}}),
        json!({"type":"message","id":"i","timestamp":"2025-01-01T00:00:04Z","message":{"role":"user","content":[{"type":"image","source":{"type":"base64","media_type":"image/png","data":"AAAA"}},"example image"]}}),
        json!({"type":"message","hookEventName":null,"timestamp":"2025-01-01T00:00:05Z","message":{"role":"user","content":"hook content"}}),
        json!({"type":"message","timestamp":"2025-01-01T00:00:06Z","message":{"role":"assistant","visibility":"hidden","content":"hidden content"}}),
        json!({"type":"message","timestamp":"2025-01-01T00:00:07Z","message":{"role":"assistant","content":"  "}}),
    ];
    let mut lines = rows.iter().map(Value::to_string).collect::<Vec<_>>();
    lines.insert(1, String::new());
    lines.push("{".into());
    fs::write(path, lines.join("\n")).unwrap();
}

#[test]
fn decodes_visible_blocks_and_preserves_physical_line_numbers() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("different.jsonl");
    fixture(&path);
    let sessions = CODEC.sessions_in_file(&path).unwrap();
    assert_eq!(sessions[0].id, "native-id");
    assert!(sessions[0].key.is_none());
    let d = CODEC.decode_session(&sessions[0]).unwrap();
    assert_eq!(d.addressing, LineAddressing::Lines);
    assert_eq!(d.line_count, 10);
    assert_eq!(d.record_lines, [0, 2, 3, 3, 3, 4, 5]);
    assert_eq!(
        d.skipped
            .iter()
            .map(|s| (s.line, s.reason.as_str()))
            .collect::<Vec<_>>(),
        [
            (6, "projection"),
            (7, "hidden"),
            (8, "projection"),
            (9, "corrupt")
        ]
    );
    let c = d.conversation;
    assert_eq!(c.session_id, "native-id");
    assert_eq!(c.agent.as_deref(), Some("factory"));
    assert!(
        matches!(&c.records[0].body,Body::Meta{subtype,data} if subtype=="session_start" && data["title"]=="Sample session" && data["cwd"]=="/synthetic/demo")
    );
    assert!(
        matches!(&c.records[6].body,Body::User{text,attachments,..} if text=="example image" && attachments.len()==1 && attachments[0].media_type.as_deref()==Some("image/png"))
    );
    assert!(matches!(&c.records[3].body,Body::Assistant{model:Some(m),..} if m=="sample-model"));
    assert_eq!(c.records[2].id.as_deref(), Some("a"));
    assert_eq!(c.records[2].parent.as_deref(), Some("u"));
    assert_eq!(c.records[3].ts.as_deref(), Some("2025-01-01T00:00:02Z"));
    assert!(
        matches!(&c.records[4].body,Body::ToolCall{call_id:Some(id),name,args} if id=="t" && name=="sample_tool" && args["count"]==1)
    );
    assert!(
        matches!(&c.records[5].body,Body::ToolResult{is_error:true,call_id:Some(id),content,..} if id=="t" && content[0]["text"]=="example error")
    );
    assert!(!c.to_json().contains("hidden content"));
    assert!(!c.to_json().contains("hook content"));
    let h = probe_session_header(&path).unwrap().unwrap();
    assert_eq!(h.id, Some(c.session_id));
    assert_eq!(h.title, c.title);
    assert_eq!(h.cwd, c.cwd);
    assert_eq!(h.first_timestamp, c.created_at);
    assert_eq!(h.last_timestamp, c.updated_at);
    assert_eq!(h.first_timestamp.as_deref(), Some("2025-01-01T00:00:01Z"));
    assert_eq!(h.last_timestamp.as_deref(), Some("2025-01-01T00:00:04Z"));
}

#[test]
fn reencodes_grouped_messages_and_regenerates_the_header_identity() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("source.jsonl");
    fixture(&path);
    let mut c = CODEC.decode(&path).unwrap().conversation;
    c.session_id = "new-id".into();
    let encoded = CODEC.encode(&c).unwrap();
    assert!(encoded.projection.is_clean());
    assert_eq!(encoded.lines.len(), 5);
    let h: Value = serde_json::from_str(&encoded.lines[0]).unwrap();
    assert_eq!(h["id"], "new-id");
    assert_eq!(h["version"], 1);
    let target = CODEC.store_path(dir.path(), &c).unwrap();
    assert_eq!(
        target,
        dir.path()
            .join(".factory/sessions/-synthetic-demo/new-id.jsonl")
    );
    fs::create_dir_all(target.parent().unwrap()).unwrap();
    fs::write(&target, encoded.lines.join("\n")).unwrap();
    let r = CODEC.decode(&target).unwrap().conversation;
    assert_eq!(r.session_id, "new-id");
    assert_eq!(r.title, c.title);
    assert_eq!(r.cwd, c.cwd);
    assert_eq!(
        serde_json::to_value(&r.records[1..]).unwrap(),
        serde_json::to_value(&c.records[1..]).unwrap()
    );
    for body in [
        Body::Meta {
            subtype: "other".into(),
            data: Value::Null,
        },
        Body::System {
            subtype: "unsupported".into(),
            text: "sample".into(),
        },
    ] {
        c.records.push(Record {
            id: None,
            parent: None,
            ts: None,
            ordinal: c.records.len() as u64,
            body,
        });
    }
    let drops = CODEC.encode(&c).unwrap().projection.dropped;
    assert!(drops.contains(&(7, RecordKind::Meta)));
    assert!(drops.contains(&(8, RecordKind::System)));
}

#[test]
fn image_only_turns_remain_on_their_original_side() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("images.jsonl");
    let image =
        json!({"type":"image","source":{"type":"base64","data":"AAAA","media_type":"image/png"}});
    let turns = ["user", "assistant"].map(|role| {
        json!({"type":"message","message":{"role":role,"content":[image]}}).to_string()
    });
    fs::write(&path, turns.join("\n")).unwrap();
    let conv = CODEC.decode(&path).unwrap().conversation;
    assert!(
        matches!(&conv.records[0].body,Body::User{text,attachments,..} if text.is_empty() && attachments[0].data==image)
    );
    assert!(
        matches!(&conv.records[1].body,Body::Meta{subtype,data} if subtype=="part:image" && data==&image)
    );
    let encoded = CODEC.encode(&conv).unwrap();
    assert!(encoded.projection.is_clean());
    for (index, role) in ["user", "assistant"].iter().enumerate() {
        let row: Value = serde_json::from_str(&encoded.lines[index + 1]).unwrap();
        assert_eq!(row["message"]["role"], *role);
        assert_eq!(row["message"]["content"], json!([image]));
    }
}

#[test]
fn redaction_covers_strings_images_thinking_and_tool_payloads() {
    for content in [
        json!("invented"),
        json!(["invented",{"type":"text","text":"invented"},
        {"type":"thinking","thinking":"invented","signature":"invented"},
        {"type":"image","source":{"data":"invented"}},{"type":"tool_use","id":"call","input":{"x":"invented"}},
        {"type":"tool_result","tool_use_id":"call","content":[{"text":"invented"}]}]),
    ] {
        let row = json!({"type":"message","id":"kept","message":{"role":"user","content":content}});
        let redacted = CODEC.redact_line(&row, "removed").unwrap();
        assert_eq!(redacted["id"], "kept");
        assert!(!redacted.to_string().contains("invented"));
        assert!(redacted.to_string().contains("removed"));
    }
    assert!(CODEC
        .redact_line(&json!({"type":"opaque"}), "removed")
        .is_none());
}

#[test]
fn bounds_import_components_and_keeps_json_documents_item_addressed() {
    let dir = tempfile::tempdir().unwrap();
    let mut c = Conversation::new("safe");
    c.cwd = Some("/../../synthetic/test".into());
    let root = dir.path().join(".factory/sessions");
    let path = CODEC.store_path(dir.path(), &c).unwrap();
    assert_eq!(path.parent().unwrap().parent(), Some(root.as_path()));
    for id in ["../outside", "/absolute", "a\\b", ""] {
        c.session_id = id.into();
        assert!(CODEC.store_path(dir.path(), &c).is_err());
    }
    let document = dir.path().join("example.json");
    fs::write(
        &document,
        r#"{"messages":[{"role":"user","content":"sample"}]}"#,
    )
    .unwrap();
    assert_eq!(
        CODEC.decode(&document).unwrap().addressing,
        LineAddressing::Items
    );
    let empty = dir.path().join("empty.jsonl");
    fs::write(&empty, "{}\n").unwrap();
    assert!(probe_session_header(&empty).unwrap().is_none());
}
