//! acop codec: the `antigravity` (Antigravity CLI) conversation store.
//!
//! The a4aa card declares one session root — `~/.gemini/antigravity-cli`
//! (`antigravity-cli-session-store`, a plain directory). Antigravity has
//! no bespoke wire format: session artifacts land as
//! JSONL/NDJSON event logs, single JSON documents, markdown or plaintext
//! transcripts, and SQLite databases (`*.sqlite`/`*.sqlite3`/`*.db`/
//! `*.vscdb`), so every artifact decodes through the shared
//! [`acop::generic`] lane. This codec contributes the store facts only:
//! the accepted extension set with its exclusions, container
//! enumeration as one [`SessionRef`] per stored session key, and the
//! `<session-id>.jsonl` import path under the store root.

use std::path::{Path, PathBuf};

use acop::codec::{Capability, CapabilityMatrix, Codec, Decoded, Encoded, SessionRef};
use acop::model::Conversation;
use acop::store::HistoryRoot;
use acop::{Error, Result};
use serde_json::Value;

/// Extensions the `antigravity` codec accepts as
/// session-shaped artifacts under the store root.
const ACCEPTED_EXTENSIONS: &[&str] = &[
    "jsonl", "ndjson", "json", "md", "txt", "log", "sqlite", "sqlite3", "db", "vscdb",
];

/// Extensions that open as SQLite containers — one database can hold
/// many sessions keyed by row.
const SQLITE_EXTENSIONS: &[&str] = &["sqlite", "sqlite3", "db", "vscdb"];

/// The generic wire shape's capability table: user, assistant,
/// reasoning, tool-call and tool-result are native; `system` rides an
/// adapted `{"type":"system"}` event line and `meta{usage}` rides an
/// assistant message's `usage` field — other meta subtypes are reported
/// dropped by the encoder's projection.
const CAPABILITIES: CapabilityMatrix = CapabilityMatrix::new(
    true,
    [
        Capability::Native,  // user
        Capability::Native,  // assistant
        Capability::Native,  // reasoning
        Capability::Native,  // tool-call
        Capability::Native,  // tool-result
        Capability::Adapted, // system — {"type":"system"} event line
        Capability::Adapted, // meta — usage rides message.usage; other subtypes drop
    ],
);

/// The codec instance acop's registry hands out.
pub struct AntigravityCodec;

/// One codec instance for the registry.
pub fn codec() -> &'static dyn Codec {
    &AntigravityCodec
}

impl Codec for AntigravityCodec {
    fn id(&self) -> &'static str {
        "antigravity"
    }

    fn history(&self) -> Vec<HistoryRoot> {
        a4aa_antigravity::card().history.to_vec()
    }

    /// The card declares no transcript-usage surface (`transcript:
    /// None`); usage counters a persisted line carries still decode as
    /// `meta{usage}` records.
    fn transcript_usage(&self) -> Option<acop::TranscriptUsage> {
        a4aa_antigravity::card().usage.transcript
    }

    fn session_kinds(&self) -> &'static [&'static str] {
        &["antigravity-cli-session-store"]
    }

    fn capabilities(&self) -> &'static CapabilityMatrix {
        &CAPABILITIES
    }

    /// A UUID-bearing directory component names the session where the
    /// layout carries one; otherwise the file stem — the generic
    /// identity rule.
    fn session_id(&self, path: &Path) -> String {
        acop::generic::session_id(path)
    }

    /// The accepted extension set for the `antigravity`
    /// store, minus the global exclusions (`*.backup`,
    /// `codebase-external.sqlite`).
    fn select_session_files(&self, files: Vec<PathBuf>) -> Vec<PathBuf> {
        files
            .into_iter()
            .filter(|p| {
                !rejected_file_name(p) && ACCEPTED_EXTENSIONS.contains(&extension_of(p).as_str())
            })
            .collect()
    }

    /// A database file enumerates one [`SessionRef`] per stored session
    /// key; every other accepted artifact stays one session per file.
    fn sessions_in_file(&self, path: &Path) -> Result<Vec<SessionRef>> {
        let ext = extension_of(path);
        if SQLITE_EXTENSIONS.contains(&ext.as_str()) && !rejected_file_name(path) {
            return acop::generic::sqlite_session_refs(path);
        }
        if ext == "json" {
            let refs = acop::generic::json_document_session_refs(path);
            if !refs.is_empty() {
                return Ok(refs);
            }
        }
        if matches!(ext.as_str(), "jsonl" | "ndjson") {
            let refs = acop::generic::jsonl_session_refs(path);
            if !refs.is_empty() {
                return Ok(refs);
            }
        }
        Ok(vec![SessionRef {
            id: self.session_id(path),
            path: path.to_path_buf(),
            key: None,
            parent: None,
        }])
    }

    /// `key = Some(..)` reads that container session; `key = None`
    /// falls through to the file decoder.
    fn decode_session(&self, session: &SessionRef) -> Result<Decoded> {
        match &session.key {
            Some(key) => match extension_of(&session.path).as_str() {
                ext if SQLITE_EXTENSIONS.contains(&ext) => {
                    acop::generic::decode_sqlite(&session.path, Some(key), self.id())
                }
                "jsonl" | "ndjson" => {
                    acop::generic::decode_jsonl_session(&session.path, key, self.id())
                }
                _ => acop::generic::decode_json_document_session(&session.path, key, self.id()),
            },
            None => self.decode(&session.path),
        }
    }

    /// Database artifacts decode through the shared container probe
    /// (`key = None`); every file format dispatches by extension.
    fn decode(&self, path: &Path) -> Result<Decoded> {
        if SQLITE_EXTENSIONS.contains(&extension_of(path).as_str()) {
            return acop::generic::decode_sqlite(path, None, self.id());
        }
        acop::generic::dispatch(path, self.id())
    }

    fn encode(&self, conversation: &Conversation) -> Result<Encoded> {
        acop::generic::encode_jsonl(conversation)
    }

    /// Imported sessions land as `<session-id>.jsonl` directly under
    /// the store root.
    fn store_path(&self, home: &Path, conversation: &Conversation) -> Result<PathBuf> {
        let root = self
            .history()
            .into_iter()
            .find(|root| root.kind == "antigravity-cli-session-store")
            .map(|root| self.expand_root(&root, home))
            .ok_or_else(|| Error::Usage("antigravity session root undeclared".to_string()))?;
        Ok(root.join(format!("{}.jsonl", conversation.session_id)))
    }

    fn redact_line(&self, line: &Value, marker: &str) -> Option<Value> {
        acop::generic::redact_line(line, marker)
    }
}

/// File names excluded before extension matching.
fn rejected_file_name(path: &Path) -> bool {
    path.file_name()
        .and_then(|name| name.to_str())
        .map(|name| name.ends_with(".backup") || name == "codebase-external.sqlite")
        .unwrap_or(false)
}

fn extension_of(path: &Path) -> String {
    path.extension()
        .and_then(|e| e.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase()
}

const MIN_CONVERSATION_ID_LEN: usize = 8;
const MAX_CONVERSATION_ID_LEN: usize = 128;

/// Whether `session_id` satisfies Antigravity's bounded conversation identifier syntax.
pub fn valid_conversation_id(session_id: &str) -> bool {
    let len = session_id.len();
    (MIN_CONVERSATION_ID_LEN..=MAX_CONVERSATION_ID_LEN).contains(&len)
        && session_id
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '_' | '-'))
}

/// Resolve `<home>/.gemini/antigravity-cli/brain/<session_id>` only when
/// `session_id` is a valid Antigravity conversation identifier.
pub fn brain_conversation_dir(home: &Path, session_id: &str) -> Option<PathBuf> {
    let trimmed = session_id.trim();
    if !valid_conversation_id(trimmed) {
        return None;
    }
    Some(
        home.join(".gemini")
            .join("antigravity-cli")
            .join("brain")
            .join(trimmed),
    )
}

#[cfg(test)]
mod identity_tests {
    use super::*;

    #[test]
    fn validates_conversation_id_and_brain_dir() {
        assert!(valid_conversation_id(
            "11111111-2222-3333-4444-555555555555"
        ));
        assert!(!valid_conversation_id("short"));
        assert!(!valid_conversation_id("../escape-attempt"));
        assert_eq!(
            brain_conversation_dir(Path::new("/tmp/h"), "conv_12345678"),
            Some(PathBuf::from(
                "/tmp/h/.gemini/antigravity-cli/brain/conv_12345678"
            ))
        );
    }
}
