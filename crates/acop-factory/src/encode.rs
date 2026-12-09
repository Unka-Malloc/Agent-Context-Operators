use super::CODEC;
use acop::{Body, Codec, Conversation, Encoded, Record, RecordKind};
use serde_json::{json, Value};

pub(super) fn transcript(conv: &Conversation) -> Encoded {
    let (records, mut projection) = CODEC.project(conv);
    let mut lines = Vec::new();
    let mut header = None;
    let mut messages = Vec::new();
    for rec in records {
        match &rec.body {
            Body::Meta { subtype, data }
                if subtype == "session_start" && data.is_object() && header.is_none() =>
            {
                header = Some(data.clone());
            }
            Body::Meta { subtype, data } if subtype == "part:image" && data["type"] == "image" => {
                messages.push(rec)
            }
            Body::Meta { .. } => projection.dropped.push((rec.ordinal, rec.kind())),
            _ => messages.push(rec),
        }
    }
    let mut header = header.unwrap_or_else(|| json!({}));
    header["type"] = json!("session_start");
    // The import operator has already regenerated this id; never replay the
    // source id from an exported header.
    header["id"] = json!(conv.session_id);
    for (key, value) in [("cwd", &conv.cwd), ("title", &conv.title)] {
        if let Some(value) = value {
            header[key] = json!(value);
        }
    }
    if header.get("timestamp").is_none() {
        if let Some(ts) = &conv.created_at {
            header["timestamp"] = json!(ts);
        }
    }
    lines.push(header.to_string());
    let mut pending = None::<(Value, &Record)>;
    for rec in messages {
        let role = if matches!(rec.body, Body::User { .. } | Body::ToolResult { .. }) {
            "user"
        } else {
            "assistant"
        };
        let model = match &rec.body {
            Body::User { model, .. } | Body::Assistant { model, .. } => model.as_deref(),
            _ => None,
        };
        // Only fan-out records carrying the same native identity belong on
        // the same line. Anonymous canonical turns stay separate.
        let merge = pending.as_ref().is_some_and(|(row, prev)| {
            rec.id.is_some()
                && rec.id == prev.id
                && rec.parent == prev.parent
                && rec.ts == prev.ts
                && row["message"]["role"] == role
                && model.is_none_or(|m| row["message"]["model"].as_str().is_none_or(|p| p == m))
        });
        if !merge {
            if let Some((row, _)) = pending.take() {
                lines.push(row.to_string());
            }
            let mut row = json!({"type":"message","message":{"role":role,"content":[]}});
            row["id"] = rec.id.as_ref().map_or_else(
                || json!(format!("acop-message-{}", rec.ordinal)),
                |id| json!(id),
            );
            if let Some(ts) = &rec.ts {
                row["timestamp"] = json!(ts);
            }
            if let Some(parent) = &rec.parent {
                row["parentId"] = json!(parent);
            }
            pending = Some((row, rec));
        }
        let (row, _) = pending.as_mut().expect("started message");
        if let Some(m) = model {
            row["message"]["model"] = json!(m);
        }
        let blocks = row["message"]["content"]
            .as_array_mut()
            .expect("message content array");
        match &rec.body {
            Body::User {
                text, attachments, ..
            } => {
                if !text.is_empty() || attachments.is_empty() {
                    blocks.push(json!({"type":"text","text":text}));
                }
                let mut adapted = false;
                for a in attachments {
                    if a.kind == "image" && a.data["type"] == "image" {
                        blocks.push(a.data.clone());
                    } else {
                        adapted = true;
                        blocks.push(json!({"type":"text","text":serde_json::to_string(a).expect("attachment serializes")}));
                    }
                }
                if adapted {
                    projection.adapted.push((rec.ordinal, RecordKind::User));
                }
            }
            Body::Assistant { text, .. } => blocks.push(json!({"type":"text","text":text})),
            Body::Reasoning { text } => blocks.push(json!({"type":"thinking","thinking":text})),
            Body::Meta { data, .. } => blocks.push(data.clone()), // assistant image
            Body::ToolCall {
                call_id,
                name,
                args,
            } => blocks.push(json!({"type":"tool_use","id":call_id,"name":name,"input":args})),
            Body::ToolResult {
                call_id,
                name,
                content,
                is_error,
            } => {
                let mut b = json!({"type":"tool_result","tool_use_id":call_id,"content":content,"is_error":is_error});
                if let Some(name) = name {
                    b["name"] = json!(name);
                }
                blocks.push(b);
            }
            _ => unreachable!("projected message kind"),
        }
    }
    if let Some((row, _)) = pending {
        lines.push(row.to_string());
    }
    Encoded { lines, projection }
}
