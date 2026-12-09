use acop::Body;
use serde_json::{json, Value};

/// Native chat_message payload, after SQLite has selected its branch.
pub(super) fn bodies(chat: &Value, fallback_model: Option<&str>) -> Vec<Body> {
    let model = chat
        .pointer("/metadata/generation_model")
        .and_then(Value::as_str)
        .or_else(|| chat["model"].as_str())
        .or(fallback_model)
        .map(str::to_owned);
    let role = chat["role"].as_str();
    let mut out = Vec::new();
    if role == Some("tool") {
        out.push(Body::ToolResult {
            call_id: chat["tool_call_id"].as_str().map(str::to_owned),
            name: chat["name"].as_str().map(str::to_owned),
            content: chat["content"].clone(),
            is_error: chat["is_error"].as_bool().unwrap_or(false),
        });
    } else if matches!(role, Some("user" | "assistant")) {
        let content = &chat["content"];
        let blocks = content
            .as_array()
            .map(Vec::as_slice)
            .unwrap_or_else(|| std::slice::from_ref(content));
        for b in blocks {
            if let Some(text) = b
                .as_str()
                .or_else(|| (b["type"] == "text").then(|| b["text"].as_str()).flatten())
                .filter(|s| !s.trim().is_empty())
            {
                out.push(if role == Some("user") {
                    Body::User {
                        text: text.into(),
                        model: model.clone(),
                        attachments: vec![],
                    }
                } else {
                    Body::Assistant {
                        text: text.into(),
                        model: model.clone(),
                    }
                });
                continue;
            }
            match b["type"].as_str() {
                Some("thinking" | "reasoning") => {
                    if let Some(text) = b["thinking"].as_str().or_else(|| b["text"].as_str()) {
                        out.push(Body::Reasoning { text: text.into() });
                    }
                }
                Some("tool_use" | "tool_call") => out.push(Body::ToolCall {
                    call_id: b["id"].as_str().map(str::to_owned),
                    name: b["name"].as_str().unwrap_or("tool").into(),
                    args: b
                        .get("input")
                        .or_else(|| b.get("arguments"))
                        .cloned()
                        .unwrap_or_default(),
                }),
                Some("tool_result") => out.push(Body::ToolResult {
                    call_id: b["tool_use_id"]
                        .as_str()
                        .or_else(|| b["tool_call_id"].as_str())
                        .map(str::to_owned),
                    name: b["name"].as_str().map(str::to_owned),
                    content: b["content"].clone(),
                    is_error: b["is_error"].as_bool().unwrap_or(false),
                }),
                _ => {}
            }
        }
        if let Some(calls) = chat["tool_calls"].as_array() {
            for call in calls {
                if let Some(name) = call.pointer("/function/name").and_then(Value::as_str) {
                    out.push(Body::ToolCall {
                        call_id: call["id"].as_str().map(str::to_owned),
                        name: name.into(),
                        args: call["function"]["arguments"].clone(),
                    });
                }
            }
        }
    }
    if let Some(usage) = chat
        .pointer("/metadata/metrics")
        .or_else(|| chat.get("usage"))
        .filter(|v| v.is_object())
    {
        out.push(Body::Meta {
            subtype: "usage".into(),
            data: json!({"usage":usage,"model":model}),
        });
    }
    out
}
