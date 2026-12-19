//! acop codec: the `pi` (Pi coding agent) conversation store.
//!
//! Sessions live as JSONL transcripts under `~/.pi/agent/sessions`
//! (`PI_CODING_AGENT_SESSION_DIR` relocates the root the way pi's own
//! tooling honors). Each transcript opens with a `{"type":"session"}`
//! header (`id`, `timestamp`, `cwd`), optionally names itself via
//! `{"type":"session_info","name"}`, and carries one `message` object
//! per event whose `content` blocks hold text, `thinking` and
//! `toolCall` payloads; `toolResult` messages return tool output.

use std::fs::File;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};

use acop::codec::{Capability, CapabilityMatrix, Codec, Decoded, Encoded, SessionRef, Skipped};
use acop::model::{Body, Conversation, Record, RecordKind};
use acop::store::HistoryRoot;
use acop::Result;

/// The codec instance acop's registry hands out.
pub struct PiCodec;

const CAPABILITIES: CapabilityMatrix = CapabilityMatrix::new(
    true,
    [
        Capability::Native,      // user
        Capability::Native,      // assistant
        Capability::Native,      // reasoning
        Capability::Native,      // tool-call
        Capability::Native,      // tool-result
        Capability::Unsupported, // system — pi records no harness events
        Capability::Adapted,     // meta — usage rides inside message objects
    ],
);

/// One codec instance for the registry.
pub fn codec() -> &'static dyn Codec {
    &PiCodec
}

fn extension_of(path: &Path) -> String {
    path.extension()
        .and_then(|e| e.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase()
}

impl Codec for PiCodec {
    fn id(&self) -> &'static str {
        "pi"
    }

    fn history(&self) -> Vec<HistoryRoot> {
        a4aa_pi::card().history.to_vec()
    }

    fn session_kinds(&self) -> &'static [&'static str] {
        &["pi-session-store"]
    }

    fn capabilities(&self) -> &'static CapabilityMatrix {
        &CAPABILITIES
    }

    /// `PI_CODING_AGENT_SESSION_DIR` (or `PI_CODING_AGENT_DIR/sessions`)
    /// relocates the whole session root.
    fn expand_root(&self, root: &HistoryRoot, home: &Path) -> PathBuf {
        if root.kind == "pi-session-store" {
            if let Some(dir) = std::env::var("PI_CODING_AGENT_SESSION_DIR")
                .ok()
                .filter(|v| !v.trim().is_empty())
            {
                return PathBuf::from(dir.trim());
            }
            if let Some(dir) = std::env::var("PI_CODING_AGENT_DIR")
                .ok()
                .filter(|v| !v.trim().is_empty())
            {
                return PathBuf::from(dir.trim()).join("sessions");
            }
        }
        acop::util::expand_home(root.path, home)
    }

    /// Native session id lives in the header line; fall back to the
    /// filename's `<name>_<id>` suffix the way pi names its files.
    fn session_id(&self, path: &Path) -> String {
        if let Some(id) = session_header(path).id {
            return id;
        }
        path.file_stem()
            .and_then(|s| s.to_str())
            .and_then(|stem| stem.rsplit_once('_').map(|(_, id)| id.to_string()))
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "pi-session".to_string())
    }

    /// `.json` artifacts decode through the shared document lane —
    /// pi transcripts are `.jsonl`, so a `.json` file is a generic
    /// document hosted under the pi adapter.
    fn decode(&self, path: &Path) -> Result<Decoded> {
        if extension_of(path) == "json" {
            return acop::generic::decode_json_document(path, "pi");
        }
        let file = File::open(path).map_err(acop::Error::io(path))?;
        let mut session_id = path
            .file_stem()
            .and_then(|s| s.to_str())
            .and_then(|stem| stem.rsplit_once('_').map(|(_, id)| id.to_string()))
            .unwrap_or_else(|| "pi-session".to_string());
        let mut conv = Conversation::new(session_id.clone());
        conv.agent = Some("pi".to_string());
        let mut records = Vec::new();
        let mut record_lines = Vec::new();
        let mut skipped = Vec::new();
        let mut line_count = 0;

        for (index, line) in BufReader::new(file).lines().enumerate() {
            line_count = index + 1;
            let Ok(line) = line else { continue };
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            let Ok(value) = serde_json::from_str::<serde_json::Value>(trimmed) else {
                skipped.push(Skipped {
                    line: index,
                    native_type: None,
                    reason: "corrupt".to_string(),
                });
                continue;
            };
            let before = records.len();
            let line_id = value.get("id").and_then(|v| v.as_str()).map(str::to_string);
            let line_parent = value
                .get("parentId")
                .or_else(|| value.get("parent_id"))
                .and_then(|v| v.as_str())
                .map(str::to_string);
            match value.get("type").and_then(|t| t.as_str()).unwrap_or("") {
                "session" => {
                    if let Some(id) = value.get("id").and_then(|v| v.as_str()) {
                        session_id = id.to_string();
                        conv.session_id = session_id.clone();
                    }
                    conv.created_at = value
                        .get("timestamp")
                        .and_then(|v| v.as_str())
                        .map(str::to_string)
                        .or(conv.created_at);
                    conv.cwd = value
                        .get("cwd")
                        .and_then(|v| v.as_str())
                        .map(str::to_string)
                        .or(conv.cwd);
                }
                "session_info" => {
                    conv.title = value
                        .get("name")
                        .and_then(|v| v.as_str())
                        .filter(|n| !n.trim().is_empty())
                        .map(str::to_string)
                        .or(conv.title);
                }
                "message" => {
                    let Some(message) = value.get("message") else {
                        continue;
                    };
                    let ts = value
                        .get("timestamp")
                        .and_then(|v| v.as_str())
                        .map(str::to_string);
                    let role = message.get("role").and_then(|r| r.as_str()).unwrap_or("");
                    let first = records.len();
                    match role {
                        "user" => {
                            if let Some(text) = content_text(message) {
                                push(
                                    &mut records,
                                    &mut record_lines,
                                    index,
                                    ts,
                                    Body::User {
                                        text,
                                        model: None,
                                        attachments: Vec::new(),
                                    },
                                );
                            }
                        }
                        "assistant" => {
                            if let Some(blocks) = message.get("content").and_then(|c| c.as_array())
                            {
                                for block in blocks {
                                    match block.get("type").and_then(|t| t.as_str()) {
                                        Some("thinking") => {
                                            if let Some(text) =
                                                block.get("thinking").and_then(|v| v.as_str())
                                            {
                                                push(
                                                    &mut records,
                                                    &mut record_lines,
                                                    index,
                                                    ts.clone(),
                                                    Body::Reasoning {
                                                        text: text.to_string(),
                                                    },
                                                );
                                            }
                                        }
                                        Some("toolCall") => {
                                            push(
                                                &mut records,
                                                &mut record_lines,
                                                index,
                                                ts.clone(),
                                                Body::ToolCall {
                                                    call_id: block
                                                        .get("id")
                                                        .and_then(|v| v.as_str())
                                                        .map(str::to_string),
                                                    name: block
                                                        .get("name")
                                                        .and_then(|v| v.as_str())
                                                        .unwrap_or("tool")
                                                        .to_string(),
                                                    args: block
                                                        .get("arguments")
                                                        .or_else(|| block.get("input"))
                                                        .cloned()
                                                        .unwrap_or(serde_json::json!({})),
                                                },
                                            );
                                        }
                                        _ => {
                                            if let Some(text) = block_text(block) {
                                                push(
                                                    &mut records,
                                                    &mut record_lines,
                                                    index,
                                                    ts.clone(),
                                                    Body::Assistant {
                                                        text,
                                                        model: message
                                                            .get("model")
                                                            .and_then(|value| value.as_str())
                                                            .map(str::to_owned),
                                                    },
                                                );
                                            }
                                        }
                                    }
                                }
                            } else if let Some(text) = content_text(message) {
                                push(
                                    &mut records,
                                    &mut record_lines,
                                    index,
                                    ts.clone(),
                                    Body::Assistant {
                                        text,
                                        model: message
                                            .get("model")
                                            .and_then(|value| value.as_str())
                                            .map(str::to_owned),
                                    },
                                );
                            }
                            usage_meta(&value, message).into_iter().for_each(|body| {
                                push(&mut records, &mut record_lines, index, ts.clone(), body)
                            });
                        }
                        "toolResult" => {
                            push(
                                &mut records,
                                &mut record_lines,
                                index,
                                ts,
                                Body::ToolResult {
                                    call_id: message
                                        .get("toolCallId")
                                        .or_else(|| message.get("id"))
                                        .and_then(|v| v.as_str())
                                        .map(str::to_string),
                                    name: message
                                        .get("toolName")
                                        .and_then(|v| v.as_str())
                                        .map(str::to_string),
                                    content: message
                                        .get("content")
                                        .cloned()
                                        .unwrap_or(serde_json::Value::Null),
                                    is_error: message
                                        .get("isError")
                                        .and_then(|v| v.as_bool())
                                        .unwrap_or(false),
                                },
                            );
                        }
                        _ => {
                            if first == records.len() {
                                skipped.push(Skipped {
                                    line: index,
                                    native_type: Some(format!("message:{role}")),
                                    reason: "projection".to_string(),
                                });
                            }
                        }
                    }
                }
                "compaction" => {
                    records.push(Record {
                        id: line_id.clone(),
                        parent: line_parent.clone(),
                        ts: value
                            .get("timestamp")
                            .and_then(|v| v.as_str())
                            .map(str::to_string),
                        ordinal: 0,
                        body: Body::Meta {
                            subtype: "compaction".to_string(),
                            data: value.clone(),
                        },
                    });
                    record_lines.push(index);
                }
                other => {
                    skipped.push(Skipped {
                        line: index,
                        native_type: if other.is_empty() {
                            None
                        } else {
                            Some(other.to_string())
                        },
                        reason: "projection".to_string(),
                    });
                }
            }
            // pi records node identity on the event wrapper, above the
            // message object; every fanned record shares it.
            for record in &mut records[before..] {
                if record.id.is_none() {
                    record.id = line_id.clone();
                }
                if record.parent.is_none() {
                    record.parent = line_parent.clone();
                }
            }
        }
        conv.updated_at = records
            .last()
            .and_then(|r| r.ts.clone())
            .or(conv.created_at.clone());
        for (ordinal, rec) in records.iter_mut().enumerate() {
            rec.ordinal = ordinal as u64;
        }
        conv.records = records;
        Ok(Decoded {
            conversation: conv,
            record_lines,
            addressing: acop::LineAddressing::Lines,
            line_count,
            skipped,
        })
    }

    /// A `.json` document holding `sessions[]` items or a `.jsonl`
    /// transcript declaring several session groups enumerates one ref
    /// per unit; everything else stays one session per file.
    fn sessions_in_file(&self, path: &Path) -> Result<Vec<SessionRef>> {
        match extension_of(path).as_str() {
            "json" => {
                let refs = acop::generic::json_document_session_refs(path);
                if !refs.is_empty() {
                    return Ok(refs);
                }
            }
            "jsonl" | "ndjson" => {
                let refs = acop::generic::jsonl_session_refs(path);
                if !refs.is_empty() {
                    return Ok(refs);
                }
            }
            _ => {}
        }
        Ok(vec![SessionRef {
            id: self.session_id(path),
            path: path.to_path_buf(),
            key: None,
            parent: None,
        }])
    }

    /// `key = Some` selects one container unit — a `sessions[]` item or
    /// a declared session group; `key = None` decodes the file.
    fn decode_session(&self, session: &SessionRef) -> Result<Decoded> {
        match session.key.as_deref() {
            None => self.decode(&session.path),
            Some(key) => match extension_of(&session.path).as_str() {
                "json" => acop::generic::decode_json_document_session(&session.path, key, "pi"),
                "jsonl" | "ndjson" => acop::generic::decode_jsonl_session(&session.path, key, "pi"),
                _ => self.decode(&session.path),
            },
        }
    }

    fn encode(&self, conversation: &Conversation) -> Result<Encoded> {
        let (kept, mut projection) = self.project(conversation);
        let mut lines = Vec::new();
        lines.push(
            serde_json::json!({
                "type": "session",
                "id": conversation.session_id,
                "timestamp": conversation.created_at,
                "cwd": conversation.cwd,
            })
            .to_string(),
        );
        if let Some(title) = &conversation.title {
            lines.push(serde_json::json!({"type": "session_info", "name": title}).to_string());
        }
        let mut pending: Vec<&Record> = Vec::new();
        for rec in kept {
            match rec.kind() {
                RecordKind::Assistant | RecordKind::Reasoning | RecordKind::ToolCall => {
                    pending.push(rec)
                }
                RecordKind::Meta => match &rec.body {
                    Body::Meta { subtype, .. } if subtype == "usage" => pending.push(rec),
                    Body::Meta { subtype, .. } if subtype == "compaction" => {
                        flush_assistant(&mut pending, &mut lines);
                        lines.push(compaction_line(rec));
                    }
                    _ => {
                        projection.dropped.push((rec.ordinal, rec.kind()));
                    }
                },
                RecordKind::User => {
                    flush_assistant(&mut pending, &mut lines);
                    lines.push(
                        serde_json::json!({
                            "type": "message",
                            "id": rec.id,
                            "parentId": rec.parent,
                            "timestamp": rec.ts,
                            "message": {"role": "user", "content": record_text(rec)},
                        })
                        .to_string(),
                    );
                }
                RecordKind::ToolResult => {
                    flush_assistant(&mut pending, &mut lines);
                    if let Body::ToolResult {
                        call_id,
                        name,
                        content,
                        is_error,
                    } = &rec.body
                    {
                        lines.push(
                            serde_json::json!({
                                "type": "message",
                                "id": rec.id,
                                "parentId": rec.parent,
                                "timestamp": rec.ts,
                                "message": {
                                    "role": "toolResult",
                                    "toolCallId": call_id,
                                    "toolName": name,
                                    "content": content,
                                    "isError": is_error,
                                },
                            })
                            .to_string(),
                        );
                    }
                }
                RecordKind::System => {}
            }
        }
        flush_assistant(&mut pending, &mut lines);
        Ok(Encoded { lines, projection })
    }

    fn store_path(&self, home: &Path, conversation: &Conversation) -> Result<PathBuf> {
        let root = self
            .history()
            .into_iter()
            .find(|r| r.kind == "pi-session-store")
            .map(|r| self.expand_root(&r, home))
            .ok_or_else(|| acop::Error::Usage("pi session root undeclared".to_string()))?;
        Ok(root.join(format!("{}.jsonl", conversation.session_id)))
    }

    fn redact_line(&self, line: &serde_json::Value, marker: &str) -> Option<serde_json::Value> {
        if line.get("type").and_then(|t| t.as_str()) != Some("message") {
            return None;
        }
        let mut out = line.clone();
        let message = out.get_mut("message")?;
        let mut touched = false;
        if let Some(blocks) = message.get_mut("content").and_then(|c| c.as_array_mut()) {
            for block in blocks {
                for key in ["text", "thinking"] {
                    if block.get(key).and_then(|v| v.as_str()).is_some() {
                        block[key] = serde_json::json!(marker);
                        touched = true;
                    }
                }
            }
        } else if message.get("content").and_then(|c| c.as_str()).is_some() {
            message["content"] = serde_json::json!(marker);
            touched = true;
        }
        touched.then_some(out)
    }
}

/// Emit one assistant `message` line for a run of assistant-side records:
/// text/thinking/toolCall become `content` blocks, a trailing `usage`
/// meta lands on the message object the way pi persists it.
fn flush_assistant(pending: &mut Vec<&Record>, lines: &mut Vec<String>) {
    if pending.is_empty() {
        return;
    }
    let mut usage = None;
    let id = pending.iter().find_map(|rec| rec.id.clone());
    let parent = pending.iter().find_map(|rec| rec.parent.clone());
    let blocks: Vec<serde_json::Value> = pending
        .iter()
        .filter_map(|rec| match &rec.body {
            Body::Reasoning { text } => {
                Some(serde_json::json!({"type": "thinking", "thinking": text}))
            }
            Body::ToolCall {
                call_id,
                name,
                args,
            } => Some(serde_json::json!({
                "type": "toolCall",
                "id": call_id,
                "name": name,
                "arguments": args,
            })),
            Body::Assistant { text, .. } => Some(serde_json::json!({"type": "text", "text": text})),
            Body::Meta { subtype, data } if subtype == "usage" => {
                usage = Some(data.clone());
                None
            }
            _ => None,
        })
        .collect();
    lines.push(
        serde_json::json!({
            "type": "message",
            "id": id,
            "parentId": parent,
            "timestamp": pending.first().and_then(|r| r.ts.clone()),
            "message": {"role": "assistant", "content": blocks, "usage": usage},
        })
        .to_string(),
    );
    pending.clear();
}

/// Re-emit a decoded compaction row verbatim (summary, kept-entry
/// pointer, token counters and node identity) under the record's own
/// timestamp.
fn compaction_line(rec: &Record) -> String {
    let mut row = match &rec.body {
        Body::Meta { data, .. } => data.as_object().cloned().unwrap_or_default(),
        _ => serde_json::Map::new(),
    };
    row.insert("type".to_string(), serde_json::json!("compaction"));
    if !row.contains_key("id") {
        if let Some(id) = &rec.id {
            row.insert("id".to_string(), serde_json::json!(id));
        }
    }
    if !row.contains_key("parentId") {
        if let Some(parent) = &rec.parent {
            row.insert("parentId".to_string(), serde_json::json!(parent));
        }
    }
    if let Some(ts) = &rec.ts {
        row.insert("timestamp".to_string(), serde_json::json!(ts));
    }
    serde_json::Value::Object(row).to_string()
}

fn push(
    records: &mut Vec<Record>,
    lines: &mut Vec<usize>,
    line: usize,
    ts: Option<String>,
    body: Body,
) {
    records.push(Record {
        id: None,
        parent: None,
        ts,
        ordinal: 0,
        body,
    });
    lines.push(line);
}

/// pi `content` may be a plain string or an array of text blocks.
fn content_text(message: &serde_json::Value) -> Option<String> {
    match message.get("content")? {
        serde_json::Value::String(s) if !s.trim().is_empty() => Some(s.clone()),
        serde_json::Value::Array(blocks) => {
            let text: String = blocks
                .iter()
                .filter_map(|b| b.get("text").and_then(|v| v.as_str()))
                .collect::<Vec<_>>()
                .join("\n");
            (!text.trim().is_empty()).then_some(text)
        }
        _ => None,
    }
}

fn block_text(block: &serde_json::Value) -> Option<String> {
    block
        .get("text")
        .and_then(|v| v.as_str())
        .filter(|s| !s.trim().is_empty())
        .map(str::to_string)
}

fn record_text(rec: &Record) -> String {
    rec.body.text()
}

/// Usage counters ride inside assistant `message` objects (and their
/// wrapper) as a `usage` object; project them as a trailing meta record.
fn usage_meta(event: &serde_json::Value, message: &serde_json::Value) -> Option<Body> {
    let usage = message
        .get("usage")
        .or_else(|| event.get("usage"))
        .filter(|u| u.is_object())?;
    Some(Body::Meta {
        subtype: "usage".to_string(),
        data: usage.clone(),
    })
}

/// Header facts for `session_id` without a full decode.
struct Header {
    id: Option<String>,
}

fn session_header(path: &Path) -> Header {
    let id = File::open(path)
        .ok()
        .and_then(|f| BufReader::new(f).lines().next())
        .and_then(|l| l.ok())
        .and_then(|l| serde_json::from_str::<serde_json::Value>(&l).ok())
        .filter(|v| v.get("type").and_then(|t| t.as_str()) == Some("session"))
        .and_then(|v| v.get("id").and_then(|i| i.as_str()).map(str::to_string));
    Header { id }
}

const MAX_SESSION_HEADER_BYTES: usize = 64 * 1024;

/// Failure while locating an exact Pi session file from its opening header.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SessionPathError {
    MissingId,
    HeaderTooLarge,
    Ambiguous,
    NotFound,
}

/// Whether a single opening JSONL row is a Pi session header matching `expected_id`.
pub fn session_header_has_id(line: &str, expected_id: &str) -> bool {
    serde_json::from_str::<serde_json::Value>(line.trim_end_matches('\r'))
        .ok()
        .is_some_and(|header| {
            header.get("type").and_then(serde_json::Value::as_str) == Some("session")
                && header.get("id").and_then(serde_json::Value::as_str) == Some(expected_id)
        })
}

/// Active Pi session directory roots in precedence order:
/// `PI_CODING_AGENT_SESSION_DIR` -> `PI_CODING_AGENT_DIR/sessions` -> `~/.pi/agent/sessions`.
pub fn session_roots() -> Vec<PathBuf> {
    let session_dir = std::env::var("PI_CODING_AGENT_SESSION_DIR").ok();
    let agent_dir = std::env::var("PI_CODING_AGENT_DIR").ok();
    let home = std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from);
    session_roots_from_sources(session_dir.as_deref(), agent_dir.as_deref(), home)
}

/// Pure helper resolving Pi session directory roots from explicit environment/home inputs.
pub fn session_roots_from_sources(
    session_dir: Option<&str>,
    agent_dir: Option<&str>,
    home: Option<PathBuf>,
) -> Vec<PathBuf> {
    if let Some(dir) = session_dir {
        let trimmed = dir.trim();
        if !trimmed.is_empty() {
            return vec![PathBuf::from(trimmed)];
        }
    }
    if let Some(dir) = agent_dir {
        let trimmed = dir.trim();
        if !trimmed.is_empty() {
            return vec![PathBuf::from(trimmed).join("sessions")];
        }
    }
    if let Some(home) = home.filter(|path| !path.as_os_str().is_empty()) {
        return vec![home.join(".pi").join("agent").join("sessions")];
    }
    Vec::new()
}

/// Resolve an exact Pi `.jsonl` transcript file by bounded header identity across configured roots.
pub fn resolve_session_path(session_id: &str) -> std::result::Result<PathBuf, SessionPathError> {
    resolve_session_path_in_roots(session_id, &session_roots())
}

/// Resolve an exact Pi `.jsonl` transcript file by bounded header identity across `roots`.
/// Refuses stem/substring fallbacks and ambiguous duplicates.
pub fn resolve_session_path_in_roots(
    session_id: &str,
    roots: &[PathBuf],
) -> std::result::Result<PathBuf, SessionPathError> {
    let trimmed = session_id.trim();
    if trimmed.is_empty() {
        return Err(SessionPathError::MissingId);
    }
    let mut matches = Vec::new();
    for root in roots {
        find_session_files(root, trimmed, &mut matches)?;
        if matches.len() > 1 {
            return Err(SessionPathError::Ambiguous);
        }
    }
    matches.pop().ok_or(SessionPathError::NotFound)
}

fn find_session_files(
    root: &Path,
    session_id: &str,
    matches: &mut Vec<PathBuf>,
) -> std::result::Result<(), SessionPathError> {
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        if matches.len() > 1 {
            return Ok(());
        }
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let Ok(file_type) = entry.file_type() else {
                continue;
            };
            if file_type.is_dir() {
                stack.push(path);
                continue;
            }
            if !file_type.is_file() {
                continue;
            }
            let Some(name) = path.file_name().and_then(|value| value.to_str()) else {
                continue;
            };
            if !name.ends_with(".jsonl") {
                continue;
            }
            if session_header_matches(&path, session_id)? {
                matches.push(path);
                if matches.len() > 1 {
                    return Ok(());
                }
            }
        }
    }
    Ok(())
}

fn session_header_matches(
    path: &Path,
    session_id: &str,
) -> std::result::Result<bool, SessionPathError> {
    use std::io::Read;
    let Ok(file) = File::open(path) else {
        return Ok(false);
    };
    let mut bytes = Vec::with_capacity(4096);
    let mut reader = BufReader::new(file).take((MAX_SESSION_HEADER_BYTES + 1) as u64);
    if reader.read_until(b'\n', &mut bytes).is_err() {
        return Ok(false);
    }
    if bytes.len() > MAX_SESSION_HEADER_BYTES {
        return Err(SessionPathError::HeaderTooLarge);
    }
    if bytes.last() == Some(&b'\n') {
        bytes.pop();
        if bytes.last() == Some(&b'\r') {
            bytes.pop();
        }
    }
    let Ok(line) = std::str::from_utf8(&bytes) else {
        return Ok(false);
    };
    Ok(session_header_has_id(line, session_id))
}

#[cfg(test)]
mod path_resolution_tests {
    use super::*;

    #[test]
    fn resolves_unique_header_and_rejects_ambiguous_or_missing() {
        let dir = std::env::temp_dir().join(format!("acop-pi-path-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("sub")).unwrap();
        let first = dir.join("sub/2026_abc-123.jsonl");
        std::fs::write(&first, "{\"type\":\"session\",\"id\":\"abc-123\"}\n").unwrap();
        assert_eq!(
            resolve_session_path_in_roots("abc-123", std::slice::from_ref(&dir)),
            Ok(first)
        );
        assert_eq!(
            resolve_session_path_in_roots("missing", std::slice::from_ref(&dir)),
            Err(SessionPathError::NotFound)
        );
        std::fs::write(
            dir.join("dup.jsonl"),
            "{\"type\":\"session\",\"id\":\"abc-123\"}\n",
        )
        .unwrap();
        assert_eq!(
            resolve_session_path_in_roots("abc-123", std::slice::from_ref(&dir)),
            Err(SessionPathError::Ambiguous)
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
