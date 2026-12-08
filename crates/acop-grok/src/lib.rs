//! acop codec: the `grok` (Grok Build) conversation store.
//!
//! Grok 1.0.92 stores one session per directory under
//! `~/.grok/sessions/<encoded-cwd>/<session-id>/`. `updates.jsonl` is the
//! authoritative append-only conversation log; each line is a timestamped
//! JSON-RPC-shaped envelope around either an ACP `session/update` or an xAI
//! `_x.ai/session/update` notification. `summary.json` is the session index
//! entry and `usage.json` the persisted per-turn token/cost ledger. This
//! codec reads the two small sidecars only as metadata/usage artifacts —
//! conversation content always comes from `updates.jsonl`.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use acop::codec::{Capability, CapabilityMatrix, Codec, Decoded, Encoded, SessionRef, Skipped};
use acop::model::{Attachment, Body, Conversation, Record};
use acop::store::{Coverage, HistoryRoot, ReportedTokens, UsageDetail, UsageSession};
use acop::{Error, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

const SESSION_KINDS: &[&str] = &["grok-session-store"];
const UPDATES_FILE: &str = "updates.jsonl";
const SUMMARY_FILE: &str = "summary.json";
const USAGE_FILE: &str = "usage.json";
const MAX_DIRNAME_BYTES: usize = 255;

static CAPABILITIES: CapabilityMatrix = CapabilityMatrix::new(
    true,
    [
        Capability::Adapted, // user — text is native; generic attachments project onto content blocks
        Capability::Native,  // assistant
        Capability::Native,  // reasoning — agent_thought_chunk
        Capability::Adapted, // tool-call — canonical name+args ride in title/rawInput
        Capability::Adapted, // tool-result — canonical content rides in rawOutput/content
        Capability::Unsupported, // system — xAI lifecycle updates are a fixed event vocabulary
        Capability::Unsupported, // meta — usage and session indexes live outside updates.jsonl
    ],
);

/// The codec instance acop's registry hands out.
pub struct GrokCodec;

/// The one codec instance for the registry.
pub fn codec() -> &'static dyn Codec {
    &GrokCodec
}

impl Codec for GrokCodec {
    fn id(&self) -> &'static str {
        "grok"
    }

    /// Store locations come from the `a4aa-grok` card; the descriptor
    /// remains the single authority for the store root.
    fn history(&self) -> Vec<HistoryRoot> {
        a4aa_grok::card().history.to_vec()
    }

    fn transcript_usage(&self) -> Option<acop::TranscriptUsage> {
        a4aa_grok::card().usage.transcript
    }

    fn session_kinds(&self) -> &'static [&'static str] {
        SESSION_KINDS
    }

    fn capabilities(&self) -> &'static CapabilityMatrix {
        &CAPABILITIES
    }

    /// `GROK_HOME` relocates Grok's base directory the way the CLI's own
    /// storage layer resolves it; the session root is `<GROK_HOME>/sessions`.
    fn expand_root(&self, root: &HistoryRoot, home: &Path) -> PathBuf {
        if root.kind == "grok-session-store" {
            if let Some(grok_home) = std::env::var("GROK_HOME")
                .ok()
                .filter(|value| !value.trim().is_empty())
            {
                return PathBuf::from(grok_home).join("sessions");
            }
        }
        acop::util::expand_home(root.path, home)
    }

    /// Session ids are the session directory names, not the constant
    /// `updates` file stem. Other explicit paths keep their file stem.
    fn session_id(&self, path: &Path) -> String {
        if path.file_name().and_then(|n| n.to_str()) == Some(UPDATES_FILE) {
            if let Some(id) = path
                .parent()
                .and_then(|dir| dir.file_name())
                .and_then(|name| name.to_str())
                .filter(|name| !name.trim().is_empty())
            {
                return id.to_string();
            }
        }
        path.file_stem()
            .map(|stem| stem.to_string_lossy().into_owned())
            .unwrap_or_else(|| "grok-session".to_string())
    }

    /// Only the authoritative update log is a session artifact. Sidecars
    /// (`summary.json`, `usage.json`, plan/state files) and compaction
    /// checkpoints never enumerate as independent sessions.
    fn select_session_files(&self, files: Vec<PathBuf>) -> Vec<PathBuf> {
        files
            .into_iter()
            .filter(|path| path.file_name().and_then(|n| n.to_str()) == Some(UPDATES_FILE))
            .collect()
    }

    fn sessions_in_file(&self, path: &Path) -> Result<Vec<SessionRef>> {
        Ok(vec![SessionRef {
            id: self.session_id(path),
            path: path.to_path_buf(),
            key: None,
            parent: read_summary(path.parent().unwrap_or(path))
                .and_then(|summary| string_field(&summary, "parent_session_id")),
        }])
    }

    /// `.json` explicit inputs decode through the shared canonical-document
    /// lane; native Grok conversation artifacts are the JSONL update stream.
    fn decode(&self, path: &Path) -> Result<Decoded> {
        if path
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|ext| ext.eq_ignore_ascii_case("json"))
        {
            return acop::generic::decode_json_document(path, "grok");
        }

        let text = std::fs::read_to_string(path).map_err(Error::io(path))?;
        let mut conv = Conversation::new(self.session_id(path));
        conv.agent = Some("grok".to_string());
        apply_summary(&mut conv, path.parent().unwrap_or(path));

        let mut records = Vec::new();
        let mut record_lines = Vec::new();
        let mut skipped = Vec::new();
        let mut line_count = 0usize;

        for (index, raw) in text.lines().enumerate() {
            line_count = index + 1;
            if raw.trim().is_empty() {
                continue;
            }
            let line: Value = serde_json::from_str(raw).map_err(|error| Error::Decode {
                path: path.to_path_buf(),
                line: index + 1,
                message: error.to_string(),
            })?;
            // Grok 1.x accepts both the timestamped envelope and the legacy
            // raw SessionNotification shape written before the envelope existed.
            let legacy_notification = line.get("method").is_none();
            let params = if legacy_notification {
                &line
            } else {
                let Some(params) = line.get("params") else {
                    skipped.push(Skipped {
                        line: index,
                        native_type: line
                            .get("method")
                            .and_then(Value::as_str)
                            .map(str::to_string),
                        reason: "opaque".to_string(),
                    });
                    continue;
                };
                params
            };
            if let Some(session_id) = params.get("sessionId").and_then(Value::as_str) {
                conv.session_id = session_id.to_string();
            }
            let Some(update) = params.get("update") else {
                skipped.push(Skipped {
                    line: index,
                    native_type: line
                        .get("method")
                        .and_then(Value::as_str)
                        .map(str::to_string),
                    reason: "opaque".to_string(),
                });
                continue;
            };
            let timestamp = envelope_timestamp(&line, params, update);
            let method = line
                .get("method")
                .and_then(Value::as_str)
                .unwrap_or("session/update");
            let before = records.len();
            match method {
                // Grok's own replay path treats every non-xAI method as an
                // ACP notification for forward compatibility.
                "_x.ai/session/update" => {
                    decode_xai_update(update, timestamp, &mut records, &mut record_lines, index)
                }
                _ => decode_acp_update(update, timestamp, &mut records, &mut record_lines, index),
            }
            if records.len() == before {
                skipped.push(Skipped {
                    line: index,
                    native_type: update
                        .get("sessionUpdate")
                        .and_then(Value::as_str)
                        .map(str::to_string),
                    reason: "projection".to_string(),
                });
            }
        }

        conv.records = records;
        Ok(Decoded {
            conversation: conv,
            record_lines,
            line_count,
            skipped,
        })
    }

    /// Emit the durable JSONL envelope shape documented for Grok sessions.
    /// Canonical kinds the fixed ACP/xAI vocabulary cannot express are
    /// reported through the projection rather than silently dropped.
    fn encode(&self, conversation: &Conversation) -> Result<Encoded> {
        let (kept, projection) = self.project(conversation);
        let mut lines = Vec::new();
        for record in kept {
            match &record.body {
                Body::User {
                    text, attachments, ..
                } => {
                    if !text.is_empty() {
                        lines.push(envelope_line(
                            &conversation.session_id,
                            "session/update",
                            json!({
                                "sessionUpdate": "user_message_chunk",
                                "content": {"type": "text", "text": text},
                            }),
                        ));
                    }
                    for attachment in attachments {
                        lines.push(envelope_line(
                            &conversation.session_id,
                            "session/update",
                            json!({
                                "sessionUpdate": "user_message_chunk",
                                "content": attachment_block(attachment),
                            }),
                        ));
                    }
                }
                Body::Assistant { text, .. } => lines.push(envelope_line(
                    &conversation.session_id,
                    "session/update",
                    json!({
                        "sessionUpdate": "agent_message_chunk",
                        "content": {"type": "text", "text": text},
                    }),
                )),
                Body::Reasoning { text } => lines.push(envelope_line(
                    &conversation.session_id,
                    "session/update",
                    json!({
                        "sessionUpdate": "agent_thought_chunk",
                        "content": {"type": "text", "text": text},
                    }),
                )),
                Body::ToolCall {
                    call_id,
                    name,
                    args,
                } => lines.push(envelope_line(
                    &conversation.session_id,
                    "session/update",
                    json!({
                        "sessionUpdate": "tool_call",
                        "toolCallId": call_id.clone().unwrap_or_else(|| format!("call-{}", record.ordinal)),
                        "title": name,
                        "status": "pending",
                        "rawInput": args,
                    }),
                )),
                Body::ToolResult {
                    call_id,
                    content,
                    is_error,
                    ..
                } => lines.push(envelope_line(
                    &conversation.session_id,
                    "session/update",
                    json!({
                        "sessionUpdate": "tool_call_update",
                        "toolCallId": call_id.clone().unwrap_or_else(|| format!("call-{}", record.ordinal)),
                        "status": if *is_error { "failed" } else { "completed" },
                        "rawOutput": content,
                    }),
                )),
                Body::System { .. } | Body::Meta { .. } => {}
            }
        }
        Ok(Encoded { lines, projection })
    }

    /// Imports land in Grok's documented layout:
    /// `<grok-home>/sessions/<url-encoded-cwd>/<session-id>/updates.jsonl`.
    fn store_path(&self, home: &Path, conversation: &Conversation) -> Result<PathBuf> {
        let root = self
            .history()
            .into_iter()
            .find(|root| root.kind == "grok-session-store")
            .map(|root| self.expand_root(&root, home))
            .ok_or_else(|| Error::Usage("grok session root undeclared".to_string()))?;
        let cwd = conversation.cwd.as_deref().unwrap_or("/");
        Ok(root
            .join(encode_cwd_dirname(cwd))
            .join(&conversation.session_id)
            .join(UPDATES_FILE))
    }

    /// Rewrite streamed text and tool payload content in one update line.
    fn redact_line(&self, line: &Value, marker: &str) -> Option<Value> {
        let mut out = line.clone();
        let update = if out.get("method").is_some() {
            out.pointer_mut("/params/update")?
        } else {
            out.get_mut("update")?
        };
        let tag = update.get("sessionUpdate").and_then(Value::as_str)?;
        let mut touched = false;
        match tag {
            "user_message_chunk" | "agent_message_chunk" | "agent_thought_chunk" => {
                if let Some(content) = update.get_mut("content") {
                    // Content `_meta` can duplicate the command/prompt it
                    // annotates, so redaction replaces the whole block with
                    // one valid text block rather than only its text field.
                    *content = json!({"type": "text", "text": marker});
                    touched = true;
                }
            }
            "tool_call" => {
                if let Some(raw) = update.get_mut("rawInput") {
                    *raw = json!(marker);
                    touched = true;
                }
                if let Some(title) = update.get_mut("title") {
                    *title = json!(marker);
                    touched = true;
                }
                if let Some(locations) = update.get_mut("locations") {
                    *locations = json!([]);
                    touched = true;
                }
            }
            "tool_call_update" => {
                if let Some(raw) = update.get_mut("rawOutput") {
                    *raw = json!(marker);
                    touched = true;
                }
                if let Some(content) = update.get_mut("content") {
                    *content = json!([{
                        "type": "content",
                        "content": {"type": "text", "text": marker},
                    }]);
                    touched = true;
                }
                if let Some(locations) = update.get_mut("locations") {
                    *locations = json!([]);
                    touched = true;
                }
            }
            _ => {}
        }
        if touched {
            // Notification metadata is extensible and may mirror payload
            // text. Once the record itself is redacted, its metadata must
            // not keep a second copy of the same content.
            if let Some(meta) = out.pointer_mut("/params/_meta") {
                *meta = json!({"acopRedacted": marker});
            }
            if out.get("method").is_none() {
                if let Some(meta) = out.get_mut("_meta") {
                    *meta = json!({"acopRedacted": marker});
                }
            }
        }
        touched.then_some(out)
    }
}

// ---------------------------------------------------------------------------
// Native usage.json contract
// ---------------------------------------------------------------------------

/// The persisted `usage.json` envelope printed by `grok usage <session-id>`.
/// Field names mirror Grok's camelCase JSON contract; unknown additive
/// fields are ignored by serde rather than rejected.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GrokUsageFile {
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub session_id: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub updated_at: String,
    #[serde(default)]
    pub session: GrokUsageSummary,
    #[serde(default)]
    pub turns: Vec<GrokTurnUsage>,
}

/// One token/cost totals row in Grok's usage ledger.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GrokUsageSummary {
    #[serde(default)]
    pub input_tokens: u64,
    #[serde(default)]
    pub output_tokens: u64,
    #[serde(default)]
    pub cached_read_tokens: u64,
    #[serde(default)]
    pub cache_creation_tokens: u64,
    #[serde(default)]
    pub reasoning_tokens: u64,
    #[serde(default)]
    pub total_tokens: u64,
    #[serde(default)]
    pub model_calls: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cost_usd_ticks: Option<i64>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub cost_is_partial: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub usage_is_incomplete: bool,
    #[serde(default, skip_serializing_if = "is_zero_u64")]
    pub turn_count: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub primary_model_id: Option<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub model_usage: BTreeMap<String, GrokUsageSummary>,
}

/// One per-turn row; the usage fields are flattened into the row exactly as
/// `grok usage <session-id> [turn]` prints them.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GrokTurnUsage {
    pub turn_number: u32,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub ended_at: String,
    #[serde(flatten)]
    pub usage: GrokUsageSummary,
}

/// Parse a native `usage.json` document. No filesystem discovery or host
/// state is involved; callers pass only the artifact text they chose to read.
pub fn decode_usage_json(text: &str) -> Result<GrokUsageFile> {
    serde_json::from_str(text).map_err(|error| Error::Document(error.to_string()))
}

/// Serialize a native `usage.json` document in the same camelCase contract.
pub fn encode_usage_json(file: &GrokUsageFile) -> Result<String> {
    serde_json::to_string_pretty(file).map_err(|error| Error::Document(error.to_string()))
}

/// Read and parse a native `usage.json` artifact.
pub fn decode_usage_file(path: &Path) -> Result<GrokUsageFile> {
    let text = std::fs::read_to_string(path).map_err(Error::io(path))?;
    decode_usage_json(&text)
}

/// Project Grok's native per-turn ledger into the shared `acop-usage-core`
/// session/detail vocabulary. Grok's `inputTokens` is the full prompt input
/// including cache reads; cache creation is reported separately as
/// `cache_write`. Turn rows are the details because they are the native
/// granularity of the `grok usage` contract.
pub fn usage_session_contract(file: &GrokUsageFile) -> UsageSession {
    let updated = timestamp_seconds(&file.updated_at).unwrap_or(0.0);
    let details = file
        .turns
        .iter()
        .map(|turn| {
            let end = timestamp_seconds(&turn.ended_at);
            UsageDetail {
                key: format!("turn:{}", turn.turn_number),
                model: turn
                    .usage
                    .primary_model_id
                    .clone()
                    .or_else(|| file.session.primary_model_id.clone()),
                task: "turn".to_string(),
                first_seen: end.unwrap_or(updated),
                last_seen: end.unwrap_or(updated),
                time_inferred: end.is_none(),
                tokens: reported_tokens(&turn.usage),
                requests: Some(turn.usage.model_calls),
                coverage: Coverage::Included,
            }
        })
        .collect::<Vec<_>>();
    let started = details
        .first()
        .map(|detail| detail.first_seen)
        .unwrap_or(updated);
    UsageSession {
        id: file.session_id.clone(),
        model: file.session.primary_model_id.clone(),
        started_at: started,
        last_activity_at: updated,
        tokens: reported_tokens(&file.session),
        requests: Some(file.session.model_calls),
        details,
    }
}

fn reported_tokens(summary: &GrokUsageSummary) -> ReportedTokens {
    ReportedTokens {
        input: Some(summary.input_tokens),
        output: Some(summary.output_tokens),
        cache_read: Some(summary.cached_read_tokens),
        cache_write: Some(summary.cache_creation_tokens),
    }
}

fn timestamp_seconds(timestamp: &str) -> Option<f64> {
    acop::util::rfc3339_to_epoch_ms(timestamp).map(|ms| ms as f64 / 1000.0)
}

fn is_false(value: &bool) -> bool {
    !value
}

fn is_zero_u64(value: &u64) -> bool {
    *value == 0
}

// ---------------------------------------------------------------------------
// Decode helpers
// ---------------------------------------------------------------------------

fn decode_acp_update(
    update: &Value,
    timestamp: Option<String>,
    records: &mut Vec<Record>,
    record_lines: &mut Vec<usize>,
    line: usize,
) {
    let tag = update
        .get("sessionUpdate")
        .and_then(Value::as_str)
        .unwrap_or("");
    match tag {
        "user_message_chunk" => {
            let content = update.get("content").cloned().unwrap_or(Value::Null);
            let text = content_text(&content).unwrap_or_default();
            let attachments = content_attachments(&content);
            if !text.is_empty() || !attachments.is_empty() {
                push_record(
                    records,
                    record_lines,
                    line,
                    timestamp,
                    Body::User {
                        text,
                        model: None,
                        attachments,
                    },
                );
            }
        }
        "agent_message_chunk" => {
            if let Some(text) = update
                .get("content")
                .and_then(content_text)
                .filter(|text| !text.is_empty())
            {
                push_record(
                    records,
                    record_lines,
                    line,
                    timestamp,
                    Body::Assistant { text, model: None },
                );
            }
        }
        "agent_thought_chunk" => {
            if let Some(text) = update
                .get("content")
                .and_then(content_text)
                .filter(|text| !text.is_empty())
            {
                push_record(
                    records,
                    record_lines,
                    line,
                    timestamp,
                    Body::Reasoning { text },
                );
            }
        }
        "tool_call" => {
            let name = update
                .get("title")
                .and_then(Value::as_str)
                .or_else(|| update.get("kind").and_then(Value::as_str))
                .unwrap_or("tool")
                .to_string();
            let args = update.get("rawInput").cloned().unwrap_or_else(|| {
                let mut object = serde_json::Map::new();
                for key in ["kind", "status", "locations"] {
                    if let Some(value) = update.get(key) {
                        object.insert(key.to_string(), value.clone());
                    }
                }
                Value::Object(object)
            });
            push_record(
                records,
                record_lines,
                line,
                timestamp,
                Body::ToolCall {
                    call_id: update
                        .get("toolCallId")
                        .and_then(Value::as_str)
                        .map(str::to_string),
                    name,
                    args,
                },
            );
        }
        "tool_call_update" => {
            let status = update.get("status").and_then(Value::as_str).unwrap_or("");
            let finished = matches!(status, "completed" | "failed")
                || update.get("rawOutput").is_some()
                || update.get("content").is_some();
            if finished {
                push_record(
                    records,
                    record_lines,
                    line,
                    timestamp,
                    Body::ToolResult {
                        call_id: update
                            .get("toolCallId")
                            .and_then(Value::as_str)
                            .map(str::to_string),
                        name: None,
                        content: tool_result_content(update),
                        is_error: status == "failed",
                    },
                );
            } else {
                push_record(
                    records,
                    record_lines,
                    line,
                    timestamp,
                    Body::System {
                        subtype: "acp-tool-call-status".to_string(),
                        text: status.to_string(),
                    },
                );
            }
        }
        "session_info_update" | "usage_update" => push_record(
            records,
            record_lines,
            line,
            timestamp,
            Body::Meta {
                subtype: format!("acp-{tag}"),
                data: update.clone(),
            },
        ),
        "plan" | "available_commands_update" | "current_mode_update" | "config_option_update" => {
            push_record(
                records,
                record_lines,
                line,
                timestamp,
                Body::System {
                    subtype: format!("acp-{tag}"),
                    text: update.to_string(),
                },
            )
        }
        _ => push_record(
            records,
            record_lines,
            line,
            timestamp,
            Body::Meta {
                subtype: if tag.is_empty() {
                    "acp-unknown-update".to_string()
                } else {
                    format!("acp-{tag}")
                },
                data: update.clone(),
            },
        ),
    }
}

fn decode_xai_update(
    update: &Value,
    timestamp: Option<String>,
    records: &mut Vec<Record>,
    record_lines: &mut Vec<usize>,
    line: usize,
) {
    let tag = update
        .get("sessionUpdate")
        .and_then(Value::as_str)
        .unwrap_or("unknown");
    push_record(
        records,
        record_lines,
        line,
        timestamp,
        Body::Meta {
            subtype: format!("xai-{tag}"),
            data: update.clone(),
        },
    );
}

fn push_record(
    records: &mut Vec<Record>,
    record_lines: &mut Vec<usize>,
    line: usize,
    timestamp: Option<String>,
    body: Body,
) {
    let ordinal = records.len() as u64;
    records.push(Record {
        id: None,
        parent: None,
        ts: timestamp,
        ordinal,
        body,
    });
    record_lines.push(line);
}

fn envelope_timestamp(line: &Value, params: &Value, update: &Value) -> Option<String> {
    line.get("timestamp")
        .and_then(Value::as_u64)
        .filter(|seconds| *seconds > 0)
        .map(|seconds| acop::util::epoch_ms_rfc3339(seconds.saturating_mul(1000)))
        .or_else(|| {
            params
                .get("_meta")
                .and_then(|meta| meta.get("timestamp"))
                .and_then(Value::as_str)
                .map(str::to_string)
        })
        .or_else(|| {
            update
                .get("_meta")
                .and_then(|meta| meta.get("timestamp"))
                .and_then(Value::as_str)
                .map(str::to_string)
        })
}

fn content_text(content: &Value) -> Option<String> {
    if content.get("type").and_then(Value::as_str) == Some("text") {
        return content
            .get("text")
            .and_then(Value::as_str)
            .map(str::to_string);
    }
    None
}

fn content_attachments(content: &Value) -> Vec<Attachment> {
    match content.get("type").and_then(Value::as_str) {
        Some("text") | None => Vec::new(),
        Some(kind) => vec![Attachment {
            kind: kind.to_string(),
            media_type: content
                .get("mimeType")
                .and_then(Value::as_str)
                .map(str::to_string),
            data: content.clone(),
        }],
    }
}

fn tool_result_content(update: &Value) -> Value {
    if let Some(raw) = update.get("rawOutput") {
        return raw.clone();
    }
    let Some(content) = update.get("content").and_then(Value::as_array) else {
        return Value::Null;
    };
    let texts = content
        .iter()
        .filter_map(|item| {
            item.get("content")
                .and_then(content_text)
                .or_else(|| content_text(item))
        })
        .collect::<Vec<_>>();
    if !texts.is_empty() {
        Value::String(texts.join(""))
    } else {
        Value::Array(content.clone())
    }
}

fn read_summary(dir: &Path) -> Option<Value> {
    serde_json::from_str(&std::fs::read_to_string(dir.join(SUMMARY_FILE)).ok()?).ok()
}

fn apply_summary(conv: &mut Conversation, dir: &Path) {
    let Some(summary) = read_summary(dir) else {
        return;
    };
    if let Some(id) = summary
        .get("info")
        .and_then(|info| info.get("id"))
        .and_then(Value::as_str)
    {
        conv.session_id = id.to_string();
    }
    conv.cwd = summary
        .get("info")
        .and_then(|info| info.get("cwd"))
        .and_then(Value::as_str)
        .map(str::to_string)
        .or(conv.cwd.take());
    conv.created_at = string_field(&summary, "created_at").or(conv.created_at.take());
    conv.updated_at = string_field(&summary, "updated_at").or(conv.updated_at.take());
    conv.title = string_field(&summary, "generated_title")
        .or_else(|| string_field(&summary, "session_summary"))
        .filter(|title| !title.trim().is_empty())
        .or(conv.title.take());
}

fn string_field(value: &Value, key: &str) -> Option<String> {
    value
        .get(key)
        .and_then(Value::as_str)
        .filter(|text| !text.trim().is_empty())
        .map(str::to_string)
}

// ---------------------------------------------------------------------------
// Encode/path helpers
// ---------------------------------------------------------------------------

fn envelope_line(session_id: &str, method: &str, update: Value) -> String {
    let seconds = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or(0);
    json!({
        "timestamp": seconds,
        "method": method,
        "params": {
            "sessionId": session_id,
            "update": update,
        }
    })
    .to_string()
}

fn attachment_block(attachment: &Attachment) -> Value {
    if attachment
        .data
        .get("type")
        .and_then(Value::as_str)
        .is_some()
    {
        return attachment.data.clone();
    }
    let text = match &attachment.data {
        Value::String(text) => text.clone(),
        other => other.to_string(),
    };
    json!({"type": "text", "text": text})
}

/// Grok's sessions layout uses `urlencoding::encode` for short names and
/// `<slug>-<blake3-16>` plus a `.cwd` sidecar for over-long names. Import
/// path calculation only needs the directory name; Grok itself owns writing
/// the `.cwd` recovery sidecar when it creates such a bucket.
fn encode_cwd_dirname(cwd: &str) -> String {
    let encoded = percent_encode(cwd);
    if encoded.len() <= MAX_DIRNAME_BYTES {
        return encoded;
    }
    let hash = blake3::hash(cwd.as_bytes()).to_hex();
    let leaf = Path::new(cwd)
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("workspace");
    let mut slug = String::new();
    let mut previous_dash = false;
    for character in leaf.to_lowercase().chars() {
        if character.is_ascii_alphanumeric() {
            slug.push(character);
            previous_dash = false;
        } else if !previous_dash {
            slug.push('-');
            previous_dash = true;
        }
    }
    let slug = slug.trim_matches('-').chars().take(40).collect::<String>();
    let slug = if slug.is_empty() { "workspace" } else { &slug };
    format!("{slug}-{}", &hash[..16])
}

fn percent_encode(input: &str) -> String {
    let mut out = String::new();
    for byte in input.as_bytes() {
        if byte.is_ascii_alphanumeric() || matches!(*byte, b'-' | b'.' | b'_' | b'~') {
            out.push(*byte as char);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

/// The sibling usage artifact path for a decoded `updates.jsonl` session.
/// This is a pure path helper for consumers; it performs no host discovery.
pub fn usage_file_for_updates(path: &Path) -> PathBuf {
    path.parent()
        .unwrap_or_else(|| Path::new("."))
        .join(USAGE_FILE)
}
