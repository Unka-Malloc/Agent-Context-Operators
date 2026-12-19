//! Bounded context operators over A4AA artifact operators.
//!
//! These operators never discover stores, open paths or read files. The
//! caller supplies one pinned scope, the A4AA [`ArtifactOps`] operator, and
//! the already-authorized [`ArtifactSource`] snapshot; every read is bounded
//! by [`ReadBounds`] before materializing, projected to visible text only,
//! scrubbed before matching or pagination, and returned under a serialized
//! JSON byte cap.
//!
//! - [`read_page`] projects one A4AA [`ArtifactPage`] into a scrubbed page;
//! - [`search`] runs literal matching over scrubbed record text and paginates
//!   hits under the byte cap;
//! - [`slice`] preserves canonical record indices across kind filtering with
//!   the same scrubbing and byte bounds, fragmenting oversized records only
//!   at UTF-8 character boundaries;
//! - [`tree`] orders native [`ParentEdge`] lineage iteratively (deduplicating,
//!   rejecting cycles and unproven parents) and computes coverage-aware usage
//!   rollups from [`acop_usage_core::Coverage`]: `Included` children are
//!   already in the parent figure, `Additional` children are summed once, and
//!   any `Unknown` overlap withholds the total.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::fmt::Write as _;
use std::sync::OnceLock;

use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

pub use a4aa::artifact::{
    ArtifactError, ArtifactKind, ArtifactOps, ArtifactPage, ArtifactRecord, ArtifactSource,
    EdgeEvidence, ParentEdge, ReadBounds,
};
pub use acop_usage_core::{Coverage as Accounting, ReportedTokens};

/// Default serialized page budget for search and slice results.
pub const DEFAULT_PAGE_BYTES: usize = 16 * 1024;
/// Smallest serialized page budget a caller may request.
pub const MIN_PAGE_BYTES: usize = 1024;
/// Largest serialized page budget a caller may request.
pub const MAX_PAGE_BYTES: usize = 32 * 1024;
/// Largest literal search query, in bytes.
pub const MAX_QUERY_BYTES: usize = 256;
/// Largest number of search hits in one page.
pub const MAX_SEARCH_HITS: usize = 50;
/// Largest index span one slice request may cover.
pub const MAX_SLICE_SPAN: usize = 200;
/// Largest node count one lineage composition may contain.
pub const MAX_LINEAGE_NODES: usize = 64;
/// Nodes carried by one lineage tree page.
pub const TREE_PAGE_NODES: usize = 32;

const MAX_CURSOR_BYTES: usize = 200;
const REDACTED: &str = "[REDACTED]";

/// Why a bounded context request could not be served.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ContextError {
    /// The authorized snapshot is unavailable or internally inconsistent.
    Unavailable,
    /// The request or snapshot falls outside the authorized scope.
    ScopeDenied,
    /// A source, snapshot, row or page budget was exceeded.
    Budget,
    /// A continuation cursor does not match the current scope or filter.
    StaleCursor,
    /// The caller supplied a malformed or contradictory query.
    InvalidQuery,
    /// The backing artifact operator does not support this surface.
    Unsupported,
}

impl ContextError {
    /// Stable generic code for host error mapping.
    pub fn code(self) -> &'static str {
        match self {
            Self::Unavailable => "context_unavailable",
            Self::ScopeDenied => "context_scope_denied",
            Self::Budget => "context_budget_exhausted",
            Self::StaleCursor => "context_cursor_stale",
            Self::InvalidQuery => "context_query_invalid",
            Self::Unsupported => "context_unsupported",
        }
    }
}

impl std::fmt::Display for ContextError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(self.code())
    }
}

impl std::error::Error for ContextError {}

impl From<ArtifactError> for ContextError {
    fn from(error: ArtifactError) -> Self {
        match error {
            ArtifactError::Budget => Self::Budget,
            ArtifactError::Identity => Self::ScopeDenied,
            ArtifactError::Unavailable => Self::Unavailable,
            ArtifactError::Unsupported => Self::Unsupported,
        }
    }
}

/// One pinned, caller-authorized session revision.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ContextScope {
    /// Native session identity the backing operator validates on read.
    pub session: String,
    /// Host-pinned snapshot revision bound into every continuation cursor.
    pub revision: String,
}

impl ContextScope {
    pub fn new(session: impl Into<String>, revision: impl Into<String>) -> Self {
        Self {
            session: session.into(),
            revision: revision.into(),
        }
    }

    pub fn validate(&self) -> Result<(), ContextError> {
        for id in [&self.session, &self.revision] {
            if id.trim().is_empty() || id.len() > 256 || id.contains('\0') {
                return Err(ContextError::Unavailable);
            }
        }
        Ok(())
    }
}

/// Conversation record kind a context operator may expose.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum BodyKind {
    User,
    Assistant,
    ToolCall,
    ToolResult,
}

impl BodyKind {
    pub const ALL: [BodyKind; 4] = [
        BodyKind::User,
        BodyKind::Assistant,
        BodyKind::ToolCall,
        BodyKind::ToolResult,
    ];

    pub fn name(self) -> &'static str {
        match self {
            Self::User => "user",
            Self::Assistant => "assistant",
            Self::ToolCall => "tool-call",
            Self::ToolResult => "tool-result",
        }
    }
}

impl From<ArtifactKind> for BodyKind {
    fn from(kind: ArtifactKind) -> Self {
        match kind {
            ArtifactKind::User => Self::User,
            ArtifactKind::Assistant => Self::Assistant,
            ArtifactKind::ToolCall => Self::ToolCall,
            ArtifactKind::ToolResult => Self::ToolResult,
        }
    }
}

/// One projected visible record; `text` is already scrubbed.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Record {
    pub kind: BodyKind,
    pub text: String,
}

/// One bounded, projected A4AA artifact page for a pinned scope.
#[derive(Clone, Debug)]
pub struct ContextPage {
    pub session: String,
    pub revision: String,
    /// Native parent edge evidence reported by A4AA, when the store has one.
    pub parent: Option<ParentEdge>,
    pub records: Vec<Record>,
    /// Reported token readings for this snapshot, in source order.
    pub usage: Vec<ReportedTokens>,
    pub bytes_read: usize,
}

/// Token counters for one node or rollup; absent fields stay absent.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Usage {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_read: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_write: Option<u64>,
}

impl Usage {
    pub fn is_empty(self) -> bool {
        self.input.is_none()
            && self.output.is_none()
            && self.cache_read.is_none()
            && self.cache_write.is_none()
    }
}

/// Lifecycle state of one lineage node.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum NodeState {
    Running,
    Completed,
    Failed,
    Unknown,
}

impl NodeState {
    pub fn name(self) -> &'static str {
        match self {
            Self::Running => "running",
            Self::Completed => "completed",
            Self::Failed => "failed",
            Self::Unknown => "unknown",
        }
    }
}

/// Evidence quality for one lineage node.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum NodeCoverage {
    Observed,
    Unverified,
    Unsupported,
}

impl NodeCoverage {
    pub fn name(self) -> &'static str {
        match self {
            Self::Observed => "observed",
            Self::Unverified => "unverified",
            Self::Unsupported => "unsupported",
        }
    }
}

/// One lineage node participating in a tree composition.
#[derive(Clone, Debug)]
pub struct LineageMember {
    pub page: ContextPage,
    pub state: NodeState,
    pub coverage: NodeCoverage,
    /// Whether this node's own usage is already accounted for by its parent,
    /// additional to it, or possibly overlapping.
    pub accounting: Accounting,
}

/// A literal search over scrubbed record text within one pinned page.
#[derive(Clone, Debug)]
pub struct SearchQuery {
    pub text: String,
    pub kinds: BTreeSet<BodyKind>,
    pub max_bytes: usize,
    pub limit: usize,
    pub cursor: Option<String>,
}

impl SearchQuery {
    pub fn new(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            kinds: BodyKind::ALL.into_iter().collect(),
            max_bytes: DEFAULT_PAGE_BYTES,
            limit: 10,
            cursor: None,
        }
    }
}

/// One literal search hit.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SearchHit {
    pub index: usize,
    pub kind: &'static str,
    pub excerpt: String,
}

/// One bounded page of literal search hits.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SearchPage {
    pub hits: Vec<SearchHit>,
    pub truncated: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_cursor: Option<String>,
}

/// A slice of canonical records within one pinned page.
#[derive(Clone, Debug)]
pub struct SliceQuery {
    pub kinds: BTreeSet<BodyKind>,
    pub max_bytes: usize,
    pub start_index: Option<usize>,
    pub end_index: Option<usize>,
    pub cursor: Option<String>,
}

impl Default for SliceQuery {
    fn default() -> Self {
        Self {
            kinds: BodyKind::ALL.into_iter().collect(),
            max_bytes: DEFAULT_PAGE_BYTES,
            start_index: None,
            end_index: None,
            cursor: None,
        }
    }
}

impl SliceQuery {
    pub fn new() -> Self {
        Self::default()
    }
}

/// One record inside a slice page; `index` is its canonical ordinal before
/// kind filtering.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SliceRecord {
    pub index: usize,
    pub kind: &'static str,
    pub text: String,
}

/// One bounded page of canonical records.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SlicePage {
    pub records: Vec<SliceRecord>,
    pub truncated: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_cursor: Option<String>,
}

/// One lineage node in a tree page. Ids are opaque snapshot-local ids.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TreeNode {
    pub id: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parent_id: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parent_evidence: Option<&'static str>,
    pub state: &'static str,
    pub coverage: &'static str,
    pub label: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub usage: Option<Usage>,
}

/// One bounded page of the native lineage tree with a coverage-aware rollup.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TreePage {
    pub coverage: &'static str,
    pub revision: String,
    pub nodes: Vec<TreeNode>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rollup: Option<Usage>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_cursor: Option<String>,
}

fn validate_bounds(bounds: ReadBounds) -> Result<(), ContextError> {
    let ceiling = ReadBounds::default();
    if bounds.max_bytes == 0
        || bounds.max_row_bytes == 0
        || bounds.max_records == 0
        || bounds.max_bytes > ceiling.max_bytes
        || bounds.max_row_bytes > ceiling.max_row_bytes
        || bounds.max_records > ceiling.max_records
    {
        return Err(ContextError::Budget);
    }
    Ok(())
}

fn project_body(kind: ArtifactKind, body: &Value) -> String {
    match kind {
        ArtifactKind::User | ArtifactKind::Assistant => body
            .as_str()
            .map(str::to_owned)
            .unwrap_or_else(|| body.to_string()),
        ArtifactKind::ToolCall => {
            let name = body.get("name").and_then(Value::as_str).unwrap_or("tool");
            let arguments = body.get("arguments").unwrap_or(&Value::Null);
            format!("{name} {arguments}")
        }
        ArtifactKind::ToolResult => body
            .as_str()
            .map(str::to_owned)
            .unwrap_or_else(|| body.to_string()),
    }
}

/// Read and project one bounded A4AA artifact page.
///
/// Runs the A4AA operator with the caller's bounds, verifies the returned
/// snapshot identity and byte bounds, projects only visible bodies, scrubs
/// every string before returning, and charges the projected bytes against
/// the same budget.
pub fn read_page(
    ops: &dyn ArtifactOps,
    scope: &ContextScope,
    source: ArtifactSource<'_>,
    bounds: ReadBounds,
) -> Result<ContextPage, ContextError> {
    scope.validate()?;
    validate_bounds(bounds)?;
    let page = ops.read(&scope.session, source, bounds)?;
    if page.session != scope.session {
        return Err(ContextError::ScopeDenied);
    }
    if page.bytes_read > bounds.max_bytes || page.records.len() > bounds.max_records {
        return Err(ContextError::Budget);
    }
    let mut total = 0usize;
    let mut records = Vec::with_capacity(page.records.len());
    for record in page.records {
        let projected = project_body(record.kind, &record.body);
        if projected.len() > bounds.max_row_bytes {
            return Err(ContextError::Budget);
        }
        let text = scrub(&projected, scope);
        if text.len() > bounds.max_row_bytes {
            return Err(ContextError::Budget);
        }
        total = total.checked_add(text.len()).ok_or(ContextError::Budget)?;
        if total > bounds.max_bytes {
            return Err(ContextError::Budget);
        }
        records.push(Record {
            kind: record.kind.into(),
            text,
        });
    }
    Ok(ContextPage {
        session: scope.session.clone(),
        revision: scope.revision.clone(),
        parent: page.parent,
        records,
        usage: page.usage,
        bytes_read: page.bytes_read,
    })
}

/// Literal search over scrubbed records in one pinned A4AA page.
pub fn search(
    ops: &dyn ArtifactOps,
    scope: &ContextScope,
    source: ArtifactSource<'_>,
    bounds: ReadBounds,
    query: &SearchQuery,
) -> Result<SearchPage, ContextError> {
    scope.validate()?;
    validate_bounds(bounds)?;
    let needle = query.text.as_str();
    if needle.trim().is_empty() || needle.len() > MAX_QUERY_BYTES || needle.contains('\0') {
        return Err(ContextError::InvalidQuery);
    }
    if query.kinds.is_empty()
        || !(MIN_PAGE_BYTES..=MAX_PAGE_BYTES).contains(&query.max_bytes)
        || !(1..=MAX_SEARCH_HITS).contains(&query.limit)
    {
        return Err(ContextError::InvalidQuery);
    }
    let position = match query.cursor.as_deref() {
        Some(raw) => Position::decode(raw, scope, "search", Some(needle), &query.kinds, bounds)?,
        None => Position {
            start: 0,
            end: bounds.max_records,
            index: 0,
            offset: 0,
        },
    };
    let page = read_page(ops, scope, source, bounds)?;
    let mut selected = Vec::new();
    for (index, row) in page
        .records
        .into_iter()
        .enumerate()
        .take(position.end)
        .skip(position.index)
    {
        if !query.kinds.contains(&row.kind) || !row.text.contains(needle) {
            continue;
        }
        selected.push(Item {
            index,
            kind: row.kind.name(),
            text: row.text,
        });
        if selected.len() > query.limit {
            break;
        }
    }
    if query.cursor.is_some()
        && !selected.first().is_some_and(|row| {
            row.index == position.index && row.text.is_char_boundary(position.offset)
        })
    {
        return Err(ContextError::StaleCursor);
    }
    build_search_page(query, scope, bounds, &selected, position)
}

/// Slice of canonical records in one pinned A4AA page, preserving indices.
pub fn slice(
    ops: &dyn ArtifactOps,
    scope: &ContextScope,
    source: ArtifactSource<'_>,
    bounds: ReadBounds,
    query: &SliceQuery,
) -> Result<SlicePage, ContextError> {
    scope.validate()?;
    validate_bounds(bounds)?;
    if query.kinds.is_empty() || !(MIN_PAGE_BYTES..=MAX_PAGE_BYTES).contains(&query.max_bytes) {
        return Err(ContextError::InvalidQuery);
    }
    let position = match query.cursor.as_deref() {
        Some(raw) => {
            if query.start_index.is_some() || query.end_index.is_some() {
                return Err(ContextError::InvalidQuery);
            }
            Position::decode(raw, scope, "slice", None, &query.kinds, bounds)?
        }
        None => {
            let start = query.start_index.unwrap_or(0);
            let end = query.end_index.unwrap_or_else(|| start.saturating_add(50));
            if end < start || end - start > MAX_SLICE_SPAN {
                return Err(ContextError::InvalidQuery);
            }
            Position {
                start,
                end,
                index: start,
                offset: 0,
            }
        }
    };
    let page = read_page(ops, scope, source, bounds)?;
    let mut selected = Vec::new();
    for (index, row) in page
        .records
        .into_iter()
        .enumerate()
        .take(position.end)
        .skip(position.index)
    {
        if !query.kinds.contains(&row.kind) {
            continue;
        }
        selected.push(Item {
            index,
            kind: row.kind.name(),
            text: row.text,
        });
        if selected.len() > MAX_SLICE_SPAN {
            break;
        }
    }
    if query.cursor.is_some()
        && !selected.first().is_some_and(|row| {
            row.index == position.index && row.text.is_char_boundary(position.offset)
        })
    {
        return Err(ContextError::StaleCursor);
    }
    build_slice_page(query, scope, bounds, &selected, position)
}

struct Item {
    index: usize,
    kind: &'static str,
    text: String,
}

#[derive(Clone, Copy)]
struct Position {
    start: usize,
    end: usize,
    index: usize,
    offset: usize,
}

impl Position {
    fn tag(
        self,
        scope: &ContextScope,
        domain: &str,
        query: Option<&str>,
        kinds: &BTreeSet<BodyKind>,
        bounds: ReadBounds,
    ) -> String {
        let kinds: Vec<&'static str> = kinds.iter().map(|kind| kind.name()).collect();
        let material = json!([
            domain,
            &scope.session,
            &scope.revision,
            bounds.max_bytes,
            bounds.max_row_bytes,
            bounds.max_records,
            self.start,
            self.end,
            self.index,
            self.offset,
            query,
            kinds,
        ]);
        let bytes = serde_json::to_vec(&material).expect("cursor material serializes");
        let digest = Sha256::digest(&bytes);
        let mut tag = String::with_capacity(32);
        for byte in &digest[..16] {
            let _ = write!(tag, "{byte:02x}");
        }
        tag
    }

    fn encode(
        self,
        scope: &ContextScope,
        domain: &str,
        query: Option<&str>,
        kinds: &BTreeSet<BodyKind>,
        bounds: ReadBounds,
    ) -> String {
        let tag = self.tag(scope, domain, query, kinds, bounds);
        format!(
            "{}.{}.{}.{}.{tag}",
            self.start, self.end, self.index, self.offset
        )
    }

    fn decode(
        raw: &str,
        scope: &ContextScope,
        domain: &str,
        query: Option<&str>,
        kinds: &BTreeSet<BodyKind>,
        bounds: ReadBounds,
    ) -> Result<Self, ContextError> {
        if raw.is_empty() || raw.len() > MAX_CURSOR_BYTES {
            return Err(ContextError::StaleCursor);
        }
        let mut fields = raw.split('.');
        let mut number = || {
            fields
                .next()
                .and_then(|part| part.parse::<usize>().ok())
                .ok_or(ContextError::StaleCursor)
        };
        let position = Self {
            start: number()?,
            end: number()?,
            index: number()?,
            offset: number()?,
        };
        let tag = fields.next().ok_or(ContextError::StaleCursor)?;
        if fields.next().is_some() || tag != position.tag(scope, domain, query, kinds, bounds) {
            return Err(ContextError::StaleCursor);
        }
        Ok(position)
    }
}

/// Smallest UTF-8 character boundary at or after `index` (the MSRV of this
/// workspace predates `str::ceil_char_boundary`).
fn ceil_char_boundary(text: &str, index: usize) -> usize {
    let mut end = index.min(text.len());
    while end < text.len() && !text.is_char_boundary(end) {
        end += 1;
    }
    end
}

fn serialized_len<T: Serialize>(value: &T) -> Result<usize, ContextError> {
    serde_json::to_vec(value)
        .map(|bytes| bytes.len())
        .map_err(|_| ContextError::Unavailable)
}

fn build_search_page(
    query: &SearchQuery,
    scope: &ContextScope,
    bounds: ReadBounds,
    items: &[Item],
    position: Position,
) -> Result<SearchPage, ContextError> {
    let max_bytes = query.max_bytes;
    let base = SearchPage {
        hits: Vec::new(),
        truncated: false,
        next_cursor: None,
    };
    if serialized_len(&base)? > max_bytes {
        return Err(ContextError::Budget);
    }
    let mut result = base;
    for (i, item) in items.iter().take(query.limit).enumerate() {
        let offset = if i == 0 { position.offset } else { 0 };
        if offset > item.text.len() || !item.text.is_char_boundary(offset) {
            return Err(ContextError::StaleCursor);
        }
        let candidate = |end: usize| -> Result<SearchPage, ContextError> {
            let next = if end < item.text.len() {
                Some((item.index, end))
            } else {
                items.get(i + 1).map(|next| (next.index, 0))
            };
            let mut page = result.clone();
            page.hits.push(SearchHit {
                index: item.index,
                kind: item.kind,
                excerpt: item.text[offset..end].to_owned(),
            });
            page.truncated = next.is_some();
            page.next_cursor = next.map(|(index, offset)| {
                Position {
                    index,
                    offset,
                    ..position
                }
                .encode(scope, "search", Some(&query.text), &query.kinds, bounds)
            });
            Ok(page)
        };
        if item.text.len() - offset <= max_bytes {
            let page = candidate(item.text.len())?;
            if serialized_len(&page)? <= max_bytes {
                result = page;
                continue;
            }
        }
        if i > 0 {
            break;
        }
        // Only fragment a record that cannot fit by itself, measuring the
        // escaped JSON and the real continuation rather than the raw length.
        let mut lo = offset;
        let mut hi = item.text.len().min(offset.saturating_add(max_bytes));
        while lo < hi {
            let mid = (lo + hi).div_ceil(2);
            let end = ceil_char_boundary(&item.text, mid);
            let page = candidate(end)?;
            if serialized_len(&page)? <= max_bytes {
                lo = end;
            } else {
                hi = mid - 1;
            }
        }
        if lo <= offset {
            return Err(ContextError::Budget);
        }
        return candidate(lo);
    }
    Ok(result)
}

fn build_slice_page(
    query: &SliceQuery,
    scope: &ContextScope,
    bounds: ReadBounds,
    items: &[Item],
    position: Position,
) -> Result<SlicePage, ContextError> {
    let max_bytes = query.max_bytes;
    let base = SlicePage {
        records: Vec::new(),
        truncated: false,
        next_cursor: None,
    };
    if serialized_len(&base)? > max_bytes {
        return Err(ContextError::Budget);
    }
    let mut result = base;
    for (i, item) in items.iter().take(MAX_SLICE_SPAN).enumerate() {
        let offset = if i == 0 { position.offset } else { 0 };
        if offset > item.text.len() || !item.text.is_char_boundary(offset) {
            return Err(ContextError::StaleCursor);
        }
        let candidate = |end: usize| -> Result<SlicePage, ContextError> {
            let next = if end < item.text.len() {
                Some((item.index, end))
            } else {
                items.get(i + 1).map(|next| (next.index, 0))
            };
            let mut page = result.clone();
            page.records.push(SliceRecord {
                index: item.index,
                kind: item.kind,
                text: item.text[offset..end].to_owned(),
            });
            page.truncated = next.is_some();
            page.next_cursor = next.map(|(index, offset)| {
                Position {
                    index,
                    offset,
                    ..position
                }
                .encode(scope, "slice", None, &query.kinds, bounds)
            });
            Ok(page)
        };
        if item.text.len() - offset <= max_bytes {
            let page = candidate(item.text.len())?;
            if serialized_len(&page)? <= max_bytes {
                result = page;
                continue;
            }
        }
        if i > 0 {
            break;
        }
        let mut lo = offset;
        let mut hi = item.text.len().min(offset.saturating_add(max_bytes));
        while lo < hi {
            let mid = (lo + hi).div_ceil(2);
            let end = ceil_char_boundary(&item.text, mid);
            let page = candidate(end)?;
            if serialized_len(&page)? <= max_bytes {
                lo = end;
            } else {
                hi = mid - 1;
            }
        }
        if lo <= offset {
            return Err(ContextError::Budget);
        }
        return candidate(lo);
    }
    Ok(result)
}

fn sum_field(
    readings: &[ReportedTokens],
    field: fn(&ReportedTokens) -> Option<u64>,
) -> Option<u64> {
    let mut total: Option<u64> = None;
    for reading in readings {
        if let Some(value) = field(reading) {
            total = Some(match total {
                Some(acc) => acc.checked_add(value)?,
                None => value,
            });
        }
    }
    total
}

fn reported_usage(readings: &[ReportedTokens]) -> Usage {
    Usage {
        input: sum_field(readings, |r| r.input),
        output: sum_field(readings, |r| r.output),
        cache_read: sum_field(readings, |r| r.cache_read),
        cache_write: sum_field(readings, |r| r.cache_write),
    }
}

/// Add two usages component-wise. A field present on only one side stays
/// unknown; an overflow makes that field unknown rather than saturating.
fn add_usage(a: Usage, b: Usage) -> Usage {
    fn field(x: Option<u64>, y: Option<u64>) -> Option<u64> {
        x?.checked_add(y?)
    }
    Usage {
        input: field(a.input, b.input),
        output: field(a.output, b.output),
        cache_read: field(a.cache_read, b.cache_read),
        cache_write: field(a.cache_write, b.cache_write),
    }
}

fn edge_name(evidence: EdgeEvidence) -> &'static str {
    match evidence {
        EdgeEvidence::ThreadSpawn => "thread-spawn",
        EdgeEvidence::DelegatedTranscript => "delegated-transcript",
        EdgeEvidence::SessionParent => "session-parent",
    }
}

/// Paginated native lineage tree with a coverage-aware usage rollup.
///
/// The caller supplies already-read, bounded pages with their native A4AA
/// [`ParentEdge`] evidence and per-node state/coverage/accounting. Parents
/// must be present in the member set; duplicate identical members are
/// deduplicated, conflicting duplicates or cycles fail closed.
pub fn tree(members: &[LineageMember], cursor: Option<&str>) -> Result<TreePage, ContextError> {
    if members.is_empty() {
        return Err(ContextError::Unavailable);
    }
    if members.len() > MAX_LINEAGE_NODES {
        return Err(ContextError::Budget);
    }
    // Deduplicate members by native session identity.
    let mut unique: Vec<&LineageMember> = Vec::new();
    let mut by_session: BTreeMap<&str, usize> = BTreeMap::new();
    for member in members {
        let scope = ContextScope::new(member.page.session.clone(), member.page.revision.clone());
        scope.validate()?;
        if let Some(&index) = by_session.get(member.page.session.as_str()) {
            let existing = unique[index];
            let same = existing.page.parent == member.page.parent
                && existing.page.revision == member.page.revision
                && existing.state == member.state
                && existing.coverage == member.coverage
                && existing.accounting == member.accounting
                && reported_usage(&existing.page.usage) == reported_usage(&member.page.usage);
            if !same {
                return Err(ContextError::Unavailable);
            }
            continue;
        }
        by_session.insert(member.page.session.as_str(), unique.len());
        unique.push(member);
    }
    if unique.len() > MAX_LINEAGE_NODES {
        return Err(ContextError::Budget);
    }
    // A tree has exactly one root, identified by the absence of a parent edge.
    let roots: Vec<usize> = unique
        .iter()
        .enumerate()
        .filter(|(_, member)| member.page.parent.is_none())
        .map(|(index, _)| index)
        .collect();
    if roots.len() != 1 {
        return Err(ContextError::Unavailable);
    }
    let root = roots[0];
    let mut children: BTreeMap<usize, Vec<usize>> = BTreeMap::new();
    for (index, member) in unique.iter().enumerate() {
        if let Some(parent) = &member.page.parent {
            let Some(&parent_index) = by_session.get(parent.parent.as_str()) else {
                return Err(ContextError::Unavailable);
            };
            if parent_index == index {
                return Err(ContextError::Unavailable);
            }
            children.entry(parent_index).or_default().push(index);
        }
    }
    for list in children.values_mut() {
        list.sort_by(|a, b| unique[*a].page.session.cmp(&unique[*b].page.session));
    }
    // Iterative breadth-first ordering assigns snapshot-local ids and rejects
    // cycles or disconnected components.
    let mut order: Vec<usize> = Vec::with_capacity(unique.len());
    let mut ids: Vec<Option<u64>> = vec![None; unique.len()];
    let mut queue = VecDeque::from([root]);
    while let Some(index) = queue.pop_front() {
        if ids[index].is_some() {
            return Err(ContextError::Unavailable);
        }
        ids[index] = Some(order.len() as u64);
        order.push(index);
        if let Some(next) = children.get(&index) {
            for &child in next {
                if ids[child].is_some() {
                    return Err(ContextError::Unavailable);
                }
                queue.push_back(child);
            }
        }
    }
    if order.len() != unique.len() {
        return Err(ContextError::Unavailable);
    }
    // Stable digest over the ordered lineage binds continuations to identity,
    // parent edges and usage evidence without exposing native ids.
    let digest = lineage_digest(&unique, &order, &ids, &by_session);
    let start = match cursor {
        Some(raw) => {
            if raw.len() > MAX_CURSOR_BYTES {
                return Err(ContextError::StaleCursor);
            }
            let (offset, tag) = raw.split_once('.').ok_or(ContextError::StaleCursor)?;
            if tag != digest {
                return Err(ContextError::StaleCursor);
            }
            let offset = offset
                .parse::<usize>()
                .map_err(|_| ContextError::StaleCursor)?;
            if offset >= order.len() || offset % TREE_PAGE_NODES != 0 {
                return Err(ContextError::StaleCursor);
            }
            offset
        }
        None => 0,
    };
    let usages: Vec<(usize, Usage)> = order
        .iter()
        .map(|&index| (index, reported_usage(&unique[index].page.usage)))
        .collect();
    let mut rollup = usages[0].1;
    let mut partial = false;
    let mut overlap = false;
    for (position, (index, usage)) in usages.iter().enumerate() {
        let member = unique[*index];
        if member.coverage != NodeCoverage::Observed {
            partial = true;
        }
        if position != 0 {
            match member.accounting {
                Accounting::Included => {}
                Accounting::Additional => rollup = add_usage(rollup, *usage),
                Accounting::Unknown => overlap = true,
            }
        }
    }
    let coverage = if unique[root].coverage == NodeCoverage::Unsupported {
        "unsupported"
    } else if partial || overlap {
        "partial"
    } else {
        "observed"
    };
    let mut nodes = Vec::with_capacity(TREE_PAGE_NODES);
    let end = order.len().min(start.saturating_add(TREE_PAGE_NODES));
    for position in start..end {
        let index = order[position];
        let member = unique[index];
        let parent_id = member
            .page
            .parent
            .as_ref()
            .map(|parent| {
                by_session
                    .get(parent.parent.as_str())
                    .and_then(|parent_index| ids[*parent_index])
                    .ok_or(ContextError::Unavailable)
            })
            .transpose()?;
        let usage = usages[position].1;
        nodes.push(TreeNode {
            id: position as u64,
            parent_id,
            parent_evidence: member
                .page
                .parent
                .as_ref()
                .map(|parent| edge_name(parent.evidence)),
            state: member.state.name(),
            coverage: member.coverage.name(),
            label: if member.page.parent.is_some() {
                "Task"
            } else {
                "Session"
            },
            usage: (!usage.is_empty()).then_some(usage),
        });
    }
    let mut page = TreePage {
        coverage,
        revision: digest.clone(),
        nodes,
        rollup: (!overlap && !rollup.is_empty()).then_some(rollup),
        next_cursor: None,
    };
    if end < order.len() {
        page.next_cursor = Some(format!("{end}.{digest}"));
    }
    if serialized_len(&page)? > MAX_PAGE_BYTES {
        return Err(ContextError::Budget);
    }
    Ok(page)
}

fn lineage_digest(
    unique: &[&LineageMember],
    order: &[usize],
    ids: &[Option<u64>],
    by_session: &BTreeMap<&str, usize>,
) -> String {
    let mut entries = Vec::with_capacity(order.len());
    for &index in order {
        let member = unique[index];
        let parent = member.page.parent.as_ref().map(|parent| {
            (
                &parent.parent,
                by_session
                    .get(parent.parent.as_str())
                    .and_then(|parent_index| ids[*parent_index]),
                edge_name(parent.evidence),
            )
        });
        let usage = reported_usage(&member.page.usage);
        entries.push(json!([
            &member.page.session,
            &member.page.revision,
            parent,
            member.state.name(),
            member.coverage.name(),
            match member.accounting {
                Accounting::Included => "included",
                Accounting::Additional => "additional",
                Accounting::Unknown => "unknown",
            },
            [
                usage.input,
                usage.output,
                usage.cache_read,
                usage.cache_write
            ],
        ]));
    }
    let bytes = serde_json::to_vec(&entries).expect("lineage digest material serializes");
    let digest = Sha256::digest(&bytes);
    let mut tag = String::with_capacity(32);
    for byte in &digest[..16] {
        let _ = write!(tag, "{byte:02x}");
    }
    tag
}

fn scrub(text: &str, scope: &ContextScope) -> String {
    static PRIVATE: OnceLock<Regex> = OnceLock::new();
    let marker = REDACTED;
    let mut value = Value::String(text.to_owned());
    crate::redact::redact_value(&mut value, marker);
    let mut scrubbed = crate::redact::redact_text(value.as_str().unwrap_or_default(), marker).text;
    for id in [&scope.session, &scope.revision] {
        if !id.is_empty() {
            scrubbed = scrubbed.replace(id.as_str(), marker);
        }
    }
    PRIVATE
        .get_or_init(|| {
            Regex::new(concat!(
                r#"(?i)(?:\b(?:[\w.-]*[_-])?(?:authorization|bearer|password|passwd|secret|credential|cookie|"#,
                r#"(?:access|refresh|session|auth|api|private|client)?[_-]?(?:token|key|secret)|"#,
                r#"(?:native|session|turn)[_-]?id)\b["']?[ \t]*[:= ][^\r\n]*|"#,
                r#"(?:[a-z]:[\\/]|~/|/)[^\s"']+)"#
            ))
            .expect("valid private field pattern")
        })
        .replace_all(&scrubbed, marker)
        .into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;
    use a4aa::{
        AgentCard, AgentSurface, AttachmentSupport, DetectSurface, Dialect, FeatureSurface,
        InstructionChannel, ModelCatalog, UsageSurface,
    };
    use std::path::Path;

    static TEST_DIALECT: Dialect = Dialect::generic();
    static TEST_CARD: AgentCard = AgentCard {
        id: "synthetic",
        label: "Synthetic",
        dialect: &TEST_DIALECT,
        surface: AgentSurface::Serve { spawn_args: &[] },
        alternates: &[],
        detect: DetectSurface {
            binaries: &[],
            processes: &[],
            binary_dirs: &[],
            config: &[],
            detection: &[],
            apps: &[],
            sources: &[],
        },
        features: FeatureSurface {
            instructions: InstructionChannel::Compose,
            execution_modes: &[],
            permission_modes: &[],
            permission_default: None,
            seatbelted_permission: None,
            attachments: AttachmentSupport::None,
            effort: false,
            steer: false,
            models: ModelCatalog::None,
        },
        usage: UsageSurface {
            live: None,
            transcript: None,
            hosted: None,
        },
        history: &[],
    };

    struct Fixture {
        session: String,
        parent: Option<ParentEdge>,
        records: Vec<ArtifactRecord>,
        usage: Vec<ReportedTokens>,
        bytes: usize,
    }

    impl Fixture {
        fn from_scope(scope: &ContextScope) -> Self {
            Self {
                session: scope.session.clone(),
                parent: None,
                records: vec![
                    ArtifactRecord {
                        kind: ArtifactKind::User,
                        body: json!("Visible private-session /tmp/hidden\npassword=hidden-value"),
                    },
                    ArtifactRecord {
                        kind: ArtifactKind::Assistant,
                        body: json!(format!(
                            "Visible {}\napi_key=hidden-value",
                            "水\"\n".repeat(700)
                        )),
                    },
                    ArtifactRecord {
                        kind: ArtifactKind::ToolResult,
                        body: json!("Visible last"),
                    },
                ],
                usage: vec![ReportedTokens {
                    input: Some(4),
                    output: Some(2),
                    ..ReportedTokens::default()
                }],
                bytes: 8192,
            }
        }
    }

    impl ArtifactOps for Fixture {
        fn card(&self) -> &AgentCard {
            &TEST_CARD
        }

        fn read(
            &self,
            session: &str,
            _source: ArtifactSource<'_>,
            _bounds: ReadBounds,
        ) -> Result<ArtifactPage, ArtifactError> {
            if session != self.session {
                return Err(ArtifactError::Identity);
            }
            Ok(ArtifactPage {
                session: self.session.clone(),
                parent: self.parent.clone(),
                records: self.records.clone(),
                usage: self.usage.clone(),
                bytes_read: self.bytes,
            })
        }
    }

    fn search_with(
        ops: &Fixture,
        scope: &ContextScope,
        bounds: ReadBounds,
        query: &SearchQuery,
    ) -> Result<SearchPage, ContextError> {
        let mut empty: &[u8] = &[];
        search(
            ops,
            scope,
            ArtifactSource::Transcript {
                reader: &mut empty,
                size: 0,
                relative: Path::new("synthetic.jsonl"),
            },
            bounds,
            query,
        )
    }

    fn slice_with(
        ops: &Fixture,
        scope: &ContextScope,
        bounds: ReadBounds,
        query: &SliceQuery,
    ) -> Result<SlicePage, ContextError> {
        let mut empty: &[u8] = &[];
        slice(
            ops,
            scope,
            ArtifactSource::Transcript {
                reader: &mut empty,
                size: 0,
                relative: Path::new("synthetic.jsonl"),
            },
            bounds,
            query,
        )
    }

    fn page_with(
        ops: &Fixture,
        scope: &ContextScope,
        bounds: ReadBounds,
    ) -> Result<ContextPage, ContextError> {
        let mut empty: &[u8] = &[];
        read_page(
            ops,
            scope,
            ArtifactSource::Transcript {
                reader: &mut empty,
                size: 0,
                relative: Path::new("synthetic.jsonl"),
            },
            bounds,
        )
    }

    #[test]
    fn read_page_scrubs_and_projects_only_visible_bodies() {
        let scope = ContextScope::new("private-session", "private-revision");
        let ops = Fixture::from_scope(&scope);
        let bounds = ReadBounds::default();
        let page = page_with(&ops, &scope, bounds).unwrap();
        assert_eq!(page.session, "private-session");
        assert_eq!(page.revision, "private-revision");
        assert_eq!(page.records.len(), 3);
        assert_eq!(page.records[0].kind, BodyKind::User);
        assert!(!page.records[0].text.contains("hidden-value"));
        assert!(!page.records[0].text.contains("/tmp/hidden"));
        assert!(!page.records[0].text.contains("private-session"));
        assert!(page.records[1].text.contains('水'));
        assert_eq!(page.records[2].text, "Visible last");
        assert_eq!(page.bytes_read, 8192);
        assert_eq!(
            reported_usage(&page.usage),
            Usage {
                input: Some(4),
                output: Some(2),
                ..Usage::default()
            }
        );

        // Tool call arguments are projected as text, never as raw native JSON
        // records, and stay bounded.
        let tool = Fixture {
            records: vec![ArtifactRecord {
                kind: ArtifactKind::ToolCall,
                body: json!({"name": "run_command", "arguments": {"cmd": "Visible"}}),
            }],
            ..Fixture::from_scope(&scope)
        };
        let page = page_with(&tool, &scope, bounds).unwrap();
        assert_eq!(page.records[0].kind, BodyKind::ToolCall);
        assert!(page.records[0].text.starts_with("run_command "));
        assert!(page.records[0].text.contains("Visible"));
    }

    #[test]
    fn search_scrubs_before_matching_and_binds_cursors_to_filter_scope_and_bounds() {
        let scope = ContextScope::new("private-session", "private-revision");
        let ops = Fixture::from_scope(&scope);
        let bounds = ReadBounds::default();
        for hidden in [
            "hidden-value",
            "private-session",
            "private-revision",
            "/tmp/hidden",
            "Visible private",
        ] {
            let mut query = SearchQuery::new(hidden);
            query.max_bytes = 1024;
            assert!(
                search_with(&ops, &scope, bounds, &query)
                    .unwrap()
                    .hits
                    .is_empty(),
                "{hidden}"
            );
        }
        let mut query = SearchQuery::new("Visible");
        query.max_bytes = 1024;
        query.limit = 1;
        let first = search_with(&ops, &scope, bounds, &query).unwrap();
        assert_eq!(first.hits.len(), 1);
        assert_eq!(first.hits[0].index, 0);
        assert_eq!(first.hits[0].kind, "user");
        assert!(!serde_json::to_string(&first).unwrap().contains("hidden"));
        assert!(serialized_len(&first).unwrap() <= 1024);
        assert!(first.truncated);
        let cursor = first.next_cursor.clone().expect("more hits remain");
        query.cursor = Some(cursor.clone());
        let second = search_with(&ops, &scope, bounds, &query).unwrap();
        assert_eq!(second.hits.len(), 1);
        assert_eq!(second.hits[0].index, 1);
        assert!(serialized_len(&second).unwrap() <= 1024);
        // Changing the filter, query, scope or bounds invalidates the cursor.
        query.cursor = Some(cursor.clone());
        query.text = "different".into();
        assert_eq!(
            search_with(&ops, &scope, bounds, &query).unwrap_err(),
            ContextError::StaleCursor
        );
        query.text = "Visible".into();
        query.kinds = [BodyKind::ToolCall].into_iter().collect();
        assert_eq!(
            search_with(&ops, &scope, bounds, &query).unwrap_err(),
            ContextError::StaleCursor
        );
        query.kinds = BodyKind::ALL.into_iter().collect();
        query.cursor = Some(cursor.clone());
        let other = ContextScope::new("other-session", "private-revision");
        assert_eq!(
            search_with(&ops, &other, bounds, &query).unwrap_err(),
            ContextError::StaleCursor
        );
        let changed = ContextScope::new("private-session", "changed-revision");
        assert_eq!(
            search_with(&ops, &changed, bounds, &query).unwrap_err(),
            ContextError::StaleCursor
        );
        query.cursor = Some(cursor);
        let mut narrow = bounds;
        narrow.max_records = 2;
        assert_eq!(
            search_with(&ops, &scope, narrow, &query).unwrap_err(),
            ContextError::StaleCursor
        );
        // Validation failures surface before touching the source.
        for bad in ["", " ", "a\0b"] {
            let query = SearchQuery::new(bad);
            assert_eq!(
                search_with(&ops, &scope, bounds, &query).unwrap_err(),
                ContextError::InvalidQuery
            );
        }
        let long = "x".repeat(MAX_QUERY_BYTES + 1);
        assert_eq!(
            search_with(&ops, &scope, bounds, &SearchQuery::new(long)).unwrap_err(),
            ContextError::InvalidQuery
        );
        let mut oversized = SearchQuery::new("Visible");
        oversized.max_bytes = MIN_PAGE_BYTES - 1;
        assert_eq!(
            search_with(&ops, &scope, bounds, &oversized).unwrap_err(),
            ContextError::InvalidQuery
        );
        let mut too_many = SearchQuery::new("Visible");
        too_many.limit = 0;
        assert_eq!(
            search_with(&ops, &scope, bounds, &too_many).unwrap_err(),
            ContextError::InvalidQuery
        );
        let mut empty_kinds = SearchQuery::new("Visible");
        empty_kinds.kinds.clear();
        assert_eq!(
            search_with(&ops, &scope, bounds, &empty_kinds).unwrap_err(),
            ContextError::InvalidQuery
        );
    }

    #[test]
    fn slice_preserves_indices_and_utf8_across_escaped_page_boundaries() {
        let scope = ContextScope::new("private-session", "private-revision");
        let ops = Fixture::from_scope(&scope);
        let bounds = ReadBounds::default();
        let mut query = SliceQuery::new();
        query.kinds = [BodyKind::Assistant, BodyKind::ToolResult]
            .into_iter()
            .collect();
        query.end_index = Some(2);
        query.max_bytes = 1024;
        let mut body = String::new();
        let mut cursors = BTreeSet::new();
        loop {
            let page = slice_with(&ops, &scope, bounds, &query).unwrap();
            assert!(serialized_len(&page).unwrap() <= 1024);
            assert_eq!(page.records.len(), 1);
            assert_eq!(page.records[0].index, 1);
            body.push_str(&page.records[0].text);
            let Some(next) = page.next_cursor.clone() else {
                break;
            };
            assert!(cursors.insert(next.clone()));
            query.end_index = None;
            query.cursor = Some(next);
        }
        assert!(cursors.len() > 1);
        let expected = scrub(
            ops.records[1].body.as_str().expect("synthetic text body"),
            &scope,
        );
        assert_eq!(body, expected);
        assert!(!body.contains("hidden-value"));
        assert!(body.contains('水'));
        // Kind filtering never renumbers records.
        let mut filtered = SliceQuery::new();
        filtered.kinds = [BodyKind::User, BodyKind::ToolResult].into_iter().collect();
        let page = slice_with(&ops, &scope, bounds, &filtered).unwrap();
        assert_eq!(
            page.records
                .iter()
                .map(|record| (record.index, record.kind))
                .collect::<Vec<_>>(),
            vec![(0, "user"), (2, "tool-result")]
        );
        // Cursor and explicit bounds are mutually exclusive.
        let mut both = SliceQuery::new();
        both.end_index = Some(3);
        both.cursor = Some("0.3.0.0.deadbeef".into());
        assert_eq!(
            slice_with(&ops, &scope, bounds, &both).unwrap_err(),
            ContextError::InvalidQuery
        );
        let mut inverted = SliceQuery::new();
        inverted.start_index = Some(3);
        inverted.end_index = Some(2);
        assert_eq!(
            slice_with(&ops, &scope, bounds, &inverted).unwrap_err(),
            ContextError::InvalidQuery
        );
        let mut too_wide = SliceQuery::new();
        too_wide.end_index = Some(MAX_SLICE_SPAN + 1);
        assert_eq!(
            slice_with(&ops, &scope, bounds, &too_wide).unwrap_err(),
            ContextError::InvalidQuery
        );
        let mut tampered = SliceQuery::new();
        tampered.cursor = Some("0.2.0.0.00000000000000000000000000000000".into());
        assert_eq!(
            slice_with(&ops, &scope, bounds, &tampered).unwrap_err(),
            ContextError::StaleCursor
        );
    }

    #[test]
    fn rejects_unbounded_snapshots_scope_mismatches_and_bad_bounds() {
        let scope = ContextScope::new("private-session", "private-revision");
        let ops = Fixture::from_scope(&scope);
        let bounds = ReadBounds::default();
        // A snapshot claiming more bytes than the budget fails closed.
        let bytes = Fixture {
            bytes: bounds.max_bytes + 1,
            ..Fixture::from_scope(&scope)
        };
        assert_eq!(
            page_with(&bytes, &scope, bounds).unwrap_err(),
            ContextError::Budget
        );
        // A snapshot with more records than the budget fails closed.
        let mut narrow = bounds;
        narrow.max_records = 1;
        assert_eq!(
            slice_with(&ops, &scope, narrow, &SliceQuery::new()).unwrap_err(),
            ContextError::Budget
        );
        // A projected row over the row budget fails closed.
        let mut row = bounds;
        row.max_row_bytes = 4;
        assert_eq!(
            slice_with(&ops, &scope, row, &SliceQuery::new()).unwrap_err(),
            ContextError::Budget
        );
        // A4AA identity refusal maps to scope denial.
        let other = ContextScope::new("other-session", "private-revision");
        assert_eq!(
            slice_with(&ops, &other, bounds, &SliceQuery::new()).unwrap_err(),
            ContextError::ScopeDenied
        );
        // Invalid bounds are rejected before a read.
        let mut zero = bounds;
        zero.max_bytes = 0;
        assert_eq!(
            slice_with(&ops, &scope, zero, &SliceQuery::new()).unwrap_err(),
            ContextError::Budget
        );
        let mut over = bounds;
        over.max_records = bounds.max_records + 1;
        assert_eq!(
            slice_with(&ops, &scope, over, &SliceQuery::new()).unwrap_err(),
            ContextError::Budget
        );
        let empty = ContextScope::new("", "revision");
        assert_eq!(
            slice_with(&ops, &empty, bounds, &SliceQuery::new()).unwrap_err(),
            ContextError::Unavailable
        );
    }

    fn lineage_root(session: &str, usage: ReportedTokens) -> LineageMember {
        LineageMember {
            page: ContextPage {
                session: session.to_owned(),
                revision: "rev".into(),
                parent: None,
                records: Vec::new(),
                usage: vec![usage],
                bytes_read: 0,
            },
            state: NodeState::Completed,
            coverage: NodeCoverage::Observed,
            accounting: Accounting::Unknown,
        }
    }

    fn lineage_child(
        session: &str,
        parent: &str,
        usage: ReportedTokens,
        accounting: Accounting,
    ) -> LineageMember {
        LineageMember {
            page: ContextPage {
                session: session.to_owned(),
                revision: "rev".into(),
                parent: Some(ParentEdge {
                    parent: parent.to_owned(),
                    evidence: EdgeEvidence::ThreadSpawn,
                }),
                records: Vec::new(),
                usage: vec![usage],
                bytes_read: 0,
            },
            state: NodeState::Running,
            coverage: NodeCoverage::Observed,
            accounting,
        }
    }

    fn usage(input: u64, cache_read: u64) -> ReportedTokens {
        ReportedTokens {
            input: Some(input),
            cache_read: Some(cache_read),
            ..ReportedTokens::default()
        }
    }

    #[test]
    fn tree_deduplicates_paginates_and_never_invents_usage_or_parent_edges() {
        let mut members = vec![lineage_root("private-root", usage(10, 3))];
        let child = lineage_child(
            "task-1",
            "private-root",
            usage(10, 3),
            Accounting::Additional,
        );
        members.extend([child.clone(), child]);
        for index in 2..40u64 {
            let parent = if index == 2 {
                "task-1".to_owned()
            } else {
                format!("task-{}", index - 1)
            };
            members.push(lineage_child(
                &format!("task-{index}"),
                &parent,
                usage(10, 3),
                Accounting::Included,
            ));
        }
        let page = tree(&members, None).unwrap();
        assert_eq!(
            page.rollup,
            Some(Usage {
                input: Some(20),
                cache_read: Some(6),
                ..Usage::default()
            })
        );
        assert_eq!(page.nodes.len(), TREE_PAGE_NODES);
        assert_eq!(page.coverage, "observed");
        assert!(!serde_json::to_string(&page).unwrap().contains("private-"));
        assert!(!serde_json::to_string(&page).unwrap().contains("task-"));
        let second = tree(&members, page.next_cursor.as_deref()).unwrap();
        assert_eq!(second.nodes.len(), 8);
        assert_eq!(
            second.nodes[0].parent_id,
            Some(page.nodes[TREE_PAGE_NODES - 1].id)
        );
        assert_eq!(page.nodes[0].parent_id, None);
        assert_eq!(page.nodes[0].label, "Session");
        assert_eq!(page.nodes[1].label, "Task");
        assert_eq!(page.nodes[1].parent_evidence, Some("thread-spawn"));
        assert_eq!(
            page.nodes[0].usage,
            Some(Usage {
                input: Some(10),
                cache_read: Some(3),
                ..Usage::default()
            })
        );
        assert_eq!(
            tree(&members, Some("forged")).unwrap_err(),
            ContextError::StaleCursor
        );
        // A changed revision invalidates the old continuation.
        let mut changed = members.clone();
        changed[1].page.revision = "rev-2".into();
        changed[2].page.revision = "rev-2".into();
        assert_eq!(
            tree(&changed, page.next_cursor.as_deref()).unwrap_err(),
            ContextError::StaleCursor
        );
        // Unknown overlap withholds the rollup and reports partial coverage.
        let mut overlap = members.clone();
        overlap[3].accounting = Accounting::Unknown;
        let partial = tree(&overlap, None).unwrap();
        assert!(partial.rollup.is_none());
        assert_eq!(partial.coverage, "partial");
        // A missing parent fails closed.
        let mut missing = members.clone();
        missing[3].page.parent = Some(ParentEdge {
            parent: "task-missing".into(),
            evidence: EdgeEvidence::ThreadSpawn,
        });
        assert_eq!(tree(&missing, None).unwrap_err(), ContextError::Unavailable);
        // A cycle fails closed: members[3] is task-2 and members[4] is task-3
        // (whose parent is task-2); pointing task-2 at task-3 closes the loop.
        let mut cycle = members.clone();
        cycle[3].page.parent = Some(ParentEdge {
            parent: "task-3".into(),
            evidence: EdgeEvidence::ThreadSpawn,
        });
        assert_eq!(tree(&cycle, None).unwrap_err(), ContextError::Unavailable);
        // A second root fails closed.
        let mut second_root = members.clone();
        second_root.push(lineage_root("other-root", usage(1, 0)));
        assert_eq!(
            tree(&second_root, None).unwrap_err(),
            ContextError::Unavailable
        );
        // Conflicting duplicate sessions fail closed.
        let mut conflicting = members.clone();
        conflicting[1].page.revision = "other-rev".into();
        assert_eq!(
            tree(&conflicting, None).unwrap_err(),
            ContextError::Unavailable
        );
    }

    #[test]
    fn tree_reports_partial_and_unsupported_coverage_without_inventing_totals() {
        let mut members = vec![lineage_root("private-root", usage(10, 3))];
        members[0].coverage = NodeCoverage::Unverified;
        let page = tree(&members, None).unwrap();
        assert_eq!(page.coverage, "partial");
        assert_eq!(page.nodes[0].coverage, "unverified");
        assert_eq!(
            page.rollup,
            Some(Usage {
                input: Some(10),
                cache_read: Some(3),
                ..Usage::default()
            })
        );
        members[0].coverage = NodeCoverage::Unsupported;
        let page = tree(&members, None).unwrap();
        assert_eq!(page.coverage, "unsupported");
        assert_eq!(page.nodes[0].coverage, "unsupported");
        assert_eq!(
            page.rollup,
            Some(Usage {
                input: Some(10),
                cache_read: Some(3),
                ..Usage::default()
            })
        );
        members[0].coverage = NodeCoverage::Observed;
        members[0].page.usage = vec![ReportedTokens {
            input: Some(4),
            output: Some(2),
            ..ReportedTokens::default()
        }];
        members.push(LineageMember {
            page: ContextPage {
                session: "task-1".into(),
                revision: "rev".into(),
                parent: Some(ParentEdge {
                    parent: "private-root".into(),
                    evidence: EdgeEvidence::SessionParent,
                }),
                records: Vec::new(),
                usage: vec![ReportedTokens {
                    input: Some(3),
                    ..ReportedTokens::default()
                }],
                bytes_read: 0,
            },
            state: NodeState::Running,
            coverage: NodeCoverage::Observed,
            accounting: Accounting::Additional,
        });
        let page = tree(&members, None).unwrap();
        assert_eq!(page.coverage, "observed");
        // Missing output on the child makes the summed output unknown; the
        // known input field still rolls up.
        assert_eq!(
            page.rollup,
            Some(Usage {
                input: Some(7),
                ..Usage::default()
            })
        );
        // Usage that overflows becomes unknown rather than saturating.
        members[0].page.usage = vec![ReportedTokens {
            input: Some(u64::MAX),
            ..ReportedTokens::default()
        }];
        members[1].page.usage = vec![ReportedTokens {
            input: Some(u64::MAX),
            ..ReportedTokens::default()
        }];
        let page = tree(&members, None).unwrap();
        assert!(page.rollup.is_none());
        // A child with no usage leaves known fields unknown, not zero.
        members[0].page.usage = vec![ReportedTokens {
            input: Some(5),
            ..ReportedTokens::default()
        }];
        members[1].page.usage = Vec::new();
        let page = tree(&members, None).unwrap();
        assert!(page.rollup.is_none());
    }

    #[test]
    fn tree_enforces_the_node_bound_before_materializing() {
        let mut members = vec![lineage_root("s0", usage(1, 0))];
        for index in 1..=MAX_LINEAGE_NODES {
            members.push(lineage_child(
                &format!("s{index}"),
                &format!("s{}", index - 1),
                usage(1, 0),
                Accounting::Included,
            ));
        }
        assert_eq!(tree(&members, None).unwrap_err(), ContextError::Budget);
        members.pop();
        let page = tree(&members, None).unwrap();
        assert_eq!(page.nodes.len(), TREE_PAGE_NODES);
        assert!(page.next_cursor.is_some());
        // Cursor offsets must land on a page boundary.
        let cursor = page.next_cursor.clone().unwrap();
        let (_, tag) = cursor.split_once('.').unwrap();
        assert_eq!(
            tree(&members, Some(format!("1.{tag}").as_str())).unwrap_err(),
            ContextError::StaleCursor
        );
    }

    #[test]
    fn byte_limits_hold_for_adversarial_escaped_text() {
        let scope = ContextScope::new("private-session", "private-revision");
        let ops = Fixture {
            records: vec![ArtifactRecord {
                kind: ArtifactKind::Assistant,
                body: json!("\u{1}\"\\".repeat(400)),
            }],
            ..Fixture::from_scope(&scope)
        };
        let bounds = ReadBounds::default();
        let mut query = SliceQuery::new();
        query.max_bytes = MIN_PAGE_BYTES;
        let page = slice_with(&ops, &scope, bounds, &query).unwrap();
        assert_eq!(page.records.len(), 1);
        assert!(serialized_len(&page).unwrap() <= MIN_PAGE_BYTES);
        assert!(page.next_cursor.is_some());
        let mut search_query = SearchQuery::new("\u{1}");
        search_query.max_bytes = MIN_PAGE_BYTES;
        let page = search_with(&ops, &scope, bounds, &search_query).unwrap();
        assert!(serialized_len(&page).unwrap() <= MIN_PAGE_BYTES);
        let mut bad = SliceQuery::new();
        bad.max_bytes = MAX_PAGE_BYTES + 1;
        assert_eq!(
            slice_with(&ops, &scope, bounds, &bad).unwrap_err(),
            ContextError::InvalidQuery
        );
    }
}
