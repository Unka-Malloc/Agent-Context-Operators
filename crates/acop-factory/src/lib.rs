//! Factory's line-addressed session transcripts. Discovery considers only
//! JSONL; an explicitly selected JSON document uses the core document reader.

use std::fs::File;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};

use acop::codec::SessionRef;
use acop::{
    Attachment, Body, Capability, CapabilityMatrix, Codec, Conversation, Decoded, Encoded, Error,
    HistoryRoot, LineAddressing, Record, Result, Skipped,
};
use serde_json::{json, Value};

mod encode;
mod header;
pub use header::{probe_session_header, FactorySessionHeader};

pub struct FactoryCodec;
pub const CODEC: FactoryCodec = FactoryCodec;
pub fn codec() -> &'static dyn Codec {
    &CODEC
}

// Session headers are native metadata; the encoder reports other metadata
// subtypes individually. The transcript has no general system-event writer.
const CAPS: CapabilityMatrix = CapabilityMatrix::new(
    true,
    [
        Capability::Native,
        Capability::Native,
        Capability::Native,
        Capability::Native,
        Capability::Native,
        Capability::Unsupported,
        Capability::Native,
    ],
);

impl Codec for FactoryCodec {
    fn id(&self) -> &'static str {
        "factory"
    }
    fn history(&self) -> Vec<HistoryRoot> {
        a4aa_factory::card().history.to_vec()
    }
    fn transcript_usage(&self) -> Option<acop::TranscriptUsage> {
        a4aa_factory::card().usage.transcript
    }
    fn session_kinds(&self) -> &'static [&'static str] {
        &["factory-session-store"]
    }
    fn capabilities(&self) -> &'static CapabilityMatrix {
        &CAPS
    }

    fn sessions_in_file(&self, path: &Path) -> Result<Vec<SessionRef>> {
        let id = match path.extension().and_then(|s| s.to_str()) {
            Some("jsonl") => probe_session_header(path)?
                .and_then(|h| h.id)
                .unwrap_or_else(|| self.session_id(path)),
            Some("json") => {
                let refs = acop::generic::json_document_session_refs(path);
                if !refs.is_empty() {
                    return Ok(refs);
                }
                self.session_id(path)
            }
            _ => return Ok(vec![]),
        };
        Ok(vec![SessionRef {
            id,
            path: path.to_owned(),
            key: None,
            parent: None,
        }])
    }
    fn decode_session(&self, s: &SessionRef) -> Result<Decoded> {
        if let Some(key) = &s.key {
            return acop::generic::decode_json_document_session(&s.path, key, self.id());
        }
        self.decode(&s.path)
    }
    fn decode(&self, path: &Path) -> Result<Decoded> {
        match path.extension().and_then(|ext| ext.to_str()) {
            Some("json") => return acop::generic::decode_json_document(path, self.id()),
            Some("jsonl") => {}
            _ => {
                return Err(Error::Usage(
                    "expected a Factory JSONL transcript or JSON document".into(),
                ))
            }
        }
        let file = File::open(path).map_err(Error::io(path))?;
        let mut out = Decoded {
            conversation: Conversation::new(self.session_id(path)),
            addressing: LineAddressing::Lines,
            record_lines: vec![],
            line_count: 0,
            skipped: vec![],
        };
        let mut header = FactorySessionHeader::default();
        for (i, raw) in BufReader::new(file).lines().enumerate() {
            out.line_count = i + 1;
            let raw = raw.map_err(Error::io(path))?;
            if raw.trim().is_empty() {
                continue;
            }
            let Ok(row) = serde_json::from_str::<Value>(&raw) else {
                out.skipped.push(Skipped {
                    line: i,
                    native_type: None,
                    reason: "corrupt".into(),
                });
                continue;
            };
            let kind = row["type"].as_str();
            let mut skipped = None;
            let bodies = match kind {
                Some("session_start") => {
                    header.observe_start(&row);
                    vec![Body::Meta {
                        subtype: "session_start".into(),
                        data: row.clone(),
                    }]
                }
                Some("message") => match visible_message(&row) {
                    Ok(msg) => {
                        let (bodies, partial) = message_bodies(msg);
                        if partial || bodies.is_empty() {
                            skipped = Some("projection");
                        }
                        if !bodies.is_empty() {
                            header.observe_time(&row);
                        }
                        bodies
                    }
                    Err(reason) => {
                        skipped = Some(reason);
                        vec![]
                    }
                },
                _ => {
                    skipped = Some("projection");
                    vec![]
                }
            };
            if let Some(reason) = skipped {
                out.skipped.push(Skipped {
                    line: i,
                    native_type: kind.map(str::to_owned),
                    reason: reason.into(),
                });
            }
            for body in bodies {
                out.record_lines.push(i);
                out.conversation.records.push(Record {
                    id: row["id"].as_str().map(str::to_owned),
                    parent: row["parentId"].as_str().map(str::to_owned),
                    ts: row["timestamp"].as_str().map(str::to_owned),
                    ordinal: out.conversation.records.len() as u64,
                    body,
                });
            }
        }
        let c = &mut out.conversation;
        c.agent = Some(self.id().into());
        if let Some(id) = header.id {
            c.session_id = id;
        }
        c.cwd = header.cwd;
        c.title = header.title;
        c.created_at = header.first_timestamp;
        c.updated_at = header.last_timestamp;
        Ok(out)
    }
    fn encode(&self, c: &Conversation) -> Result<Encoded> {
        Ok(encode::transcript(c))
    }

    fn store_path(&self, home: &Path, conv: &Conversation) -> Result<PathBuf> {
        let id = &conv.session_id;
        if id.is_empty()
            || id.len() > 240
            || !id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
        {
            return Err(Error::Usage("expected one safe Factory session id".into()));
        }
        let slug = conv
            .cwd
            .as_deref()
            .filter(|s| {
                acop::util::recorded_absolute(s)
                    && s.len() <= 240
                    && !s.chars().any(char::is_control)
            })
            .map(|s| {
                s.chars()
                    .map(|c| {
                        if c.is_ascii_alphanumeric() || c == '_' {
                            c
                        } else {
                            '-'
                        }
                    })
                    .collect::<String>()
            })
            .unwrap_or_else(|| "-acop-imported".into());
        let root = self
            .history()
            .into_iter()
            .find(|r| r.kind == "factory-session-store")
            .ok_or_else(|| Error::Usage("Factory session root undeclared".into()))?;
        Ok(self
            .expand_root(&root, home)
            .join(slug)
            .join(format!("{id}.jsonl")))
    }
    fn redact_line(&self, line: &Value, marker: &str) -> Option<Value> {
        let mut out = line.clone();
        match out["type"].as_str()? {
            "session_start" => {
                let mut changed = false;
                for key in ["title", "cwd"] {
                    if out[key].is_string() {
                        out[key] = json!(marker);
                        changed = true;
                    }
                }
                changed.then_some(out)
            }
            "message" => {
                let content = out.get_mut("message")?.get_mut("content")?;
                let parts = match content {
                    Value::String(_) => {
                        *content = json!(marker);
                        return Some(out);
                    }
                    Value::Array(parts) => parts,
                    _ => return None,
                };
                let mut changed = false;
                for part in parts {
                    if part.is_string() {
                        *part = json!(marker);
                        changed = true;
                        continue;
                    }
                    let fields: &[&str] = match part["type"].as_str() {
                        Some("text") => &["text"],
                        Some("thinking") => &["thinking", "signature"],
                        Some("tool_use") => &["input"],
                        Some("tool_result") => &["content"],
                        Some("image") => &["source"],
                        _ => continue,
                    };
                    for key in fields {
                        if let Some(v) = part.get_mut(*key) {
                            *v = json!(marker);
                            changed = true;
                        }
                    }
                }
                changed.then_some(out)
            }
            _ => None,
        }
    }
}

fn visible_message(row: &Value) -> std::result::Result<&Value, &'static str> {
    if row.get("hookEventName").is_some() {
        return Err("projection");
    }
    let msg = &row["message"];
    if msg["visibility"] == "hidden" {
        return Err("hidden");
    }
    if !matches!(msg["role"].as_str(), Some("user" | "assistant")) {
        return Err("projection");
    }
    Ok(msg)
}

fn parts(msg: &Value) -> &[Value] {
    let content = &msg["content"];
    content
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or_else(|| std::slice::from_ref(content))
}

/// Lightweight shared discriminator: a header probe need not clone image
/// or tool payloads to decide whether a timestamp belongs to a visible turn.
enum Part<'a> {
    Text(&'a str),
    Thinking(&'a str),
    Call,
    Result,
    Image,
}

fn part(value: &Value) -> Option<Part<'_>> {
    match value["type"].as_str() {
        Some("thinking") => value["thinking"].as_str().map(Part::Thinking),
        Some("tool_use") => Some(Part::Call),
        Some("tool_result") => Some(Part::Result),
        Some("image") => Some(Part::Image),
        Some("text") => value["text"]
            .as_str()
            .filter(|s| !s.trim().is_empty())
            .map(Part::Text),
        _ => value
            .as_str()
            .filter(|s| !s.trim().is_empty())
            .map(Part::Text),
    }
}

fn message_bodies(msg: &Value) -> (Vec<Body>, bool) {
    let user = msg["role"] == "user";
    let model = msg["model"].as_str().map(str::to_owned);
    let mut bodies = vec![];
    let mut images = vec![];
    let mut partial = false;
    for p in parts(msg) {
        match part(p) {
            Some(Part::Text(text)) if user => bodies.push(Body::User {
                text: text.into(),
                model: model.clone(),
                attachments: vec![],
            }),
            Some(Part::Text(text)) => bodies.push(Body::Assistant {
                text: text.into(),
                model: model.clone(),
            }),
            Some(Part::Thinking(text)) => bodies.push(Body::Reasoning { text: text.into() }),
            Some(Part::Call) => bodies.push(Body::ToolCall {
                call_id: p["id"].as_str().map(str::to_owned),
                name: p["name"].as_str().unwrap_or("tool").into(),
                args: p["input"].clone(),
            }),
            Some(Part::Result) => bodies.push(Body::ToolResult {
                call_id: p["tool_use_id"].as_str().map(str::to_owned),
                name: p["name"].as_str().map(str::to_owned),
                content: p["content"].clone(),
                is_error: p["is_error"].as_bool().unwrap_or(false),
            }),
            Some(Part::Image) if user => images.push(Attachment {
                kind: "image".into(),
                media_type: p
                    .pointer("/source/media_type")
                    .and_then(Value::as_str)
                    .map(str::to_owned),
                data: p.clone(),
            }),
            Some(Part::Image) => bodies.push(Body::Meta {
                subtype: "part:image".into(),
                data: p.clone(),
            }),
            None => partial = true,
        }
    }
    if !images.is_empty() {
        match bodies.iter_mut().find(|b| matches!(b, Body::User { .. })) {
            Some(Body::User { attachments, .. }) => *attachments = images,
            _ => bodies.push(Body::User {
                text: String::new(),
                model,
                attachments: images,
            }),
        }
    }
    (bodies, partial)
}
