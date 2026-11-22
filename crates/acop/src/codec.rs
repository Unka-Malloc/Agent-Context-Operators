//! The codec contract between `acop` and per-agent `acop-<agent>` crates.
//!
//! A codec knows one agent's conversation store: where sessions live
//! (via the `a4aa-<agent>` card's `HistoryRoot`s), how to decode a native
//! session file into canonical records, how to encode canonical records
//! back into native lines for transform/import, how to redact one raw
//! line for edit, and where an imported session file must land.
//!
//! The capability matrix declares, per [`RecordKind`], what the native
//! format can carry. Projection never drops silently: every unsupported
//! record lands in the [`Projection`] report the operator surfaces.

use std::path::{Path, PathBuf};

use crate::model::{Conversation, Record, RecordKind};
use crate::store::HistoryRoot;
use crate::Result;

/// How one record kind survives the trip into a native format.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Capability {
    /// The format expresses this kind directly.
    Native,
    /// The format expresses it through a documented adaptation.
    Adapted,
    /// The format cannot carry it; projection reports the drop.
    Unsupported,
}

/// Per-kind support table for one codec.
#[derive(Debug)]
pub struct CapabilityMatrix {
    /// Records the format can persist at all (encode is implemented).
    pub writable: bool,
    kinds: [Capability; 7],
}

impl CapabilityMatrix {
    pub const fn new(writable: bool, kinds: [Capability; 7]) -> Self {
        Self { writable, kinds }
    }

    /// Read-only store: every kind declared unsupported for writing.
    pub const READ_ONLY: CapabilityMatrix =
        CapabilityMatrix::new(false, [Capability::Unsupported; 7]);

    pub fn of(&self, kind: RecordKind) -> Capability {
        self.kinds[kind as usize]
    }
}

/// What projection did to a conversation on the way into a format.
#[derive(Clone, Debug, Default)]
pub struct Projection {
    /// `(ordinal, kind)` records emitted through an adaptation.
    pub adapted: Vec<(u64, RecordKind)>,
    /// `(ordinal, kind)` records the format cannot carry.
    pub dropped: Vec<(u64, RecordKind)>,
}

impl Projection {
    pub fn is_clean(&self) -> bool {
        self.adapted.is_empty() && self.dropped.is_empty()
    }
}

/// A native line the decoder deliberately did not turn into a record.
#[derive(Clone, Debug)]
pub struct Skipped {
    pub line: usize,
    /// The native line type tag, when one was recognized.
    pub native_type: Option<String>,
    /// Why it was skipped (`projection`, `opaque`, `corrupt`).
    pub reason: String,
}

/// What `Decoded::record_lines` addresses.
///
/// The edit operator only rewrites physical text lines; a decoder that
/// reports array positions, container field offsets or no locator at all
/// must not be treated as line-addressed. Declaring the locator
/// explicitly keeps a document/sqlite index from being mistaken for a
/// source line (a minified two-message document has two items but one
/// physical line).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum LineAddressing {
    /// `record_lines[i]` is a 0-based physical line of the source text.
    Lines,
    /// `record_lines[i]` is an item/field index inside a container
    /// (JSON array position, SQLite column offset, …), not a text line.
    Items,
    /// The decoder reports no per-record locator.
    None,
}

/// Output of decoding one session file.
#[derive(Debug)]
pub struct Decoded {
    pub conversation: Conversation,
    /// `record_lines[i]` addresses the source location that produced
    /// `conversation.records[i]`; what it addresses is declared by
    /// `addressing`. A line may produce several records.
    pub record_lines: Vec<usize>,
    /// Total lines in the source file (physical lines for `Lines`).
    pub line_count: usize,
    pub addressing: LineAddressing,
    pub skipped: Vec<Skipped>,
}

impl Decoded {
    /// Whether `record_lines` can be applied by a line-oriented editor.
    pub fn is_line_addressed(&self) -> bool {
        self.addressing == LineAddressing::Lines
    }
}

/// One addressable session inside a store: a file for file-based
/// stores, a `(path, key)` pair for container stores such as SQLite
/// where one database holds many sessions (cursor `composerData:<id>`
/// rows, copilot `ChatSessions`, …).
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SessionRef {
    /// The store's own session identifier.
    pub id: String,
    /// The backing file (transcript for file stores, database for
    /// container stores).
    pub path: PathBuf,
    /// Container-internal key — table/row selector for SQLite stores;
    /// `None` when `path` *is* the session.
    pub key: Option<String>,
    /// Declared parent session, when the store records lineage at
    /// enumeration time (`parent_id`, `parentComposerId`). Consumers
    /// scoping to a root fold descendants through this edge.
    pub parent: Option<String>,
}

/// Output of encoding a conversation into one format.
#[derive(Debug)]
pub struct Encoded {
    /// Native file lines (JSONL).
    pub lines: Vec<String>,
    pub projection: Projection,
}

/// How a forked artifact came to be.
#[derive(Clone, Copy, Debug, Eq, PartialEq, serde::Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum ForkMode {
    /// The codec wrote a native-shaped derivation (e.g. DSH
    /// `inheritedEventCount` headers).
    Native,
    /// The source artifact was copied verbatim with only the session id
    /// rewritten — the agent sees a history byte-identical to the
    /// parent's own.
    Verbatim,
    /// The conversation was re-encoded through the canonical model;
    /// `Projection` reports what the target format could not carry.
    Canonical,
}

/// One agent's conversation-store knowledge.
pub trait Codec {
    /// Agent id, identical to the a4aa card/dialect id (`codex`, …).
    fn id(&self) -> &'static str;

    /// The agent's declared history surface — the codec owns it. a4aa's
    /// card projects these same constants back for runtime consumers, so
    /// `acop` core carries no agent knowledge and stays dependency-free
    /// for re-export through `a4aa`.
    fn history(&self) -> Vec<HistoryRoot>;

    /// Where token counters appear in this store's persisted records, if
    /// the agent reports any. A usage consumer decodes through ACOP and
    /// applies this spec — it never needs a parallel store adapter.
    fn transcript_usage(&self) -> Option<crate::store::TranscriptUsage> {
        None
    }

    /// The sqlite usage store the agent's descriptor declares, if any —
    /// counters kept in database tables rather than transcript records,
    /// read through `store::sqlite_usage`.
    fn stored_usage(&self) -> Option<&'static crate::store::SqliteUsageSpec> {
        None
    }

    /// History kinds from `card().history` that hold *sessions* this
    /// codec reads (e.g. `codex-session-store`). Other declared roots —
    /// prompt history, memory files, indexes — are stores ACOP reports
    /// but does not treat as conversations.
    fn session_kinds(&self) -> &'static [&'static str];

    fn capabilities(&self) -> &'static CapabilityMatrix;

    /// The session's store identifier for `--session` lookup — the file
    /// stem by default (codex `rollout-…-<uuid>`, claude `<uuid>`).
    fn session_id(&self, path: &Path) -> String {
        path.file_stem()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_default()
    }

    /// Resolve one declared root's `{home}` template to a concrete path.
    /// Codecs whose store honors a home-env override (`DSH_HOME`,
    /// `PI_CODING_AGENT_SESSION_DIR`, `KIMI_CODE_HOME`, …) apply the
    /// override here — it is the same location fact the card declares,
    /// resolved the way the agent's own tooling resolves it.
    fn expand_root(&self, root: &HistoryRoot, home: &Path) -> PathBuf {
        crate::util::expand_home(root.path, home)
    }

    /// Which files under a session-holding root are session artifacts —
    /// and, where the store versions them, which generation wins. The
    /// scan hands every file it finds; the codec returns the
    /// authoritative set. Default: every `*.jsonl` file.
    fn select_session_files(&self, files: Vec<PathBuf>) -> Vec<PathBuf> {
        files
            .into_iter()
            .filter(|p| p.extension().and_then(|e| e.to_str()) == Some("jsonl"))
            .collect()
    }

    /// Sessions carried by one session-candidate file. Default: the
    /// file *is* the session. Container-store codecs (SQLite) override
    /// to emit one [`SessionRef`] per stored row — this hook lets a
    /// host that walks files itself (privacy-pruned discovery) still
    /// reach row-level sessions without calling [`Codec::enumerate`].
    fn sessions_in_file(&self, path: &Path) -> Result<Vec<SessionRef>> {
        Ok(vec![SessionRef {
            id: self.session_id(path),
            path: path.to_path_buf(),
            key: None,
            parent: None,
        }])
    }

    /// Enumerate the sessions one concrete root holds. Default:
    /// `select_session_files` over the recursive walk (or the single
    /// file, for `JsonlFile` roots), then [`Codec::sessions_in_file`]
    /// per candidate. File codecs keep the default; container codecs
    /// override `sessions_in_file` (or this for store-level listing).
    fn enumerate(&self, root: &HistoryRoot, path: &Path) -> Result<Vec<SessionRef>> {
        match root.store {
            crate::store::StoreKind::JsonlFile
            | crate::store::StoreKind::JsonlDir
            | crate::store::StoreKind::Directory => {}
            other => {
                return Err(crate::Error::Usage(format!(
                    "store kind {other:?} needs a codec-level enumerator"
                )))
            }
        }
        let files = if path.is_file() {
            vec![path.to_path_buf()]
        } else {
            crate::store::collect_files(path)?
        };
        let mut sessions = Vec::new();
        for file in self.select_session_files(files) {
            sessions.extend(self.sessions_in_file(&file)?);
        }
        Ok(sessions)
    }

    /// Decode one enumerated session. Default delegates to [`Codec::decode`]
    /// on `session.path`; container codecs read `session.key` instead.
    fn decode_session(&self, session: &SessionRef) -> Result<Decoded> {
        self.decode(&session.path)
    }

    /// Decode one native session file.
    fn decode(&self, path: &Path) -> Result<Decoded>;

    /// Encode canonical records into native lines. Implementations must
    /// consult `capabilities()` and fill `Encoded::projection` honestly.
    fn encode(&self, conversation: &Conversation) -> Result<Encoded>;

    /// Where an imported conversation lands inside the agent's store.
    /// `conversation.session_id` has already been regenerated by the
    /// import operator; the codec derives directory layout and filename.
    fn store_path(&self, home: &Path, conversation: &Conversation) -> Result<PathBuf>;

    /// Optional native-fork hook for `ops::fork` (same-agent forks only).
    /// Write a derived artifact of `source` to `dest` under session id
    /// `new_id`, keeping at most `keep_lines` leading lines when set.
    /// `Ok(Some(mode))` reports the artifact was produced; `Ok(None)`
    /// declines and the caller falls back to verbatim/canonical paths.
    /// Under `dry_run` the hook reports its mode without writing.
    /// The default declines — codecs opt in only where the format has a
    /// genuine derivation shape (DSH `inheritedEventCount`, …).
    fn fork_session(
        &self,
        _source: &SessionRef,
        _dest: &Path,
        _new_id: &str,
        _keep_lines: Option<usize>,
        _dry_run: bool,
    ) -> Result<Option<ForkMode>> {
        Ok(None)
    }

    /// Archive/hide `session` in the agent's own store where the store
    /// has such a flag (opencode `time_archived`, codex's
    /// `archived_sessions/` move). `Ok(true)` reports the marker was
    /// applied (or would be, under `dry_run`); `Ok(false)` means the
    /// store offers no archive marker and nothing was touched —
    /// reported honestly rather than inventing store layout the agent
    /// does not have. The default reports no marker.
    fn archive_session(&self, _session: &SessionRef, _home: &Path, _dry_run: bool) -> Result<bool> {
        Ok(false)
    }

    /// Rewrite one raw line with its textual content replaced by
    /// `marker`. `None` means the line holds no redactable text; the
    /// edit operator then skips it for `--redact`.
    fn redact_line(&self, line: &serde_json::Value, marker: &str) -> Option<serde_json::Value>;

    /// Mask credential-shaped spans in one raw line, leaving ordinary
    /// conversation text intact. `None` means no credential shape was
    /// found; the edit operator then skips the line for `--scrub`.
    ///
    /// The default walks every string field, which covers native header,
    /// environment and tool-argument payloads uniformly. Codecs override
    /// only when their line is not a JSON object or needs narrower scope.
    fn scrub_line(&self, line: &serde_json::Value, marker: &str) -> Option<serde_json::Value> {
        crate::redact::redact_line(line, marker)
    }

    /// Kinds projected through this codec — helper for projection fills.
    fn project<'a>(&self, conversation: &'a Conversation) -> (Vec<&'a Record>, Projection) {
        let mut kept = Vec::new();
        let mut proj = Projection::default();
        for rec in &conversation.records {
            match self.capabilities().of(rec.kind()) {
                Capability::Native => kept.push(rec),
                Capability::Adapted => {
                    kept.push(rec);
                    proj.adapted.push((rec.ordinal, rec.kind()));
                }
                Capability::Unsupported => proj.dropped.push((rec.ordinal, rec.kind())),
            }
        }
        (kept, proj)
    }
}
