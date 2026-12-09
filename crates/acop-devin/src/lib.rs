//! Read-only access to Devin CLI's `cli/sessions.db`. A session is a row,
//! not the database file. Catalog reads never select message payloads.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::time::Duration;

use acop::codec::SessionRef;
use acop::{
    Body, CapabilityMatrix, Codec, Conversation, Decoded, Encoded, Error, HistoryRoot,
    LineAddressing, Record, Result, Skipped,
};
use rusqlite::{params, Connection, OpenFlags, OptionalExtension, Row};
use serde_json::{json, Value};

mod message;

pub struct DevinCodec;
pub const CODEC: DevinCodec = DevinCodec;
pub fn codec() -> &'static dyn Codec {
    &CODEC
}

/// Metadata from one visible `sessions` row. Times are the stored Unix
/// epochs (normally seconds; some producers use milliseconds).
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
pub struct DevinSessionSummary {
    pub id: String,
    pub working_directory: Option<String>,
    pub model: Option<String>,
    pub created_at: Option<i64>,
    pub last_activity_at: Option<i64>,
    pub title: Option<String>,
}

const LIST: &str = "SELECT id, working_directory, model, created_at, last_activity_at, title
    FROM sessions WHERE hidden = 0 ORDER BY last_activity_at DESC LIMIT ?1";
const EXACT: &str =
    "SELECT id, working_directory, model, created_at, last_activity_at, title, main_chain_id
    FROM sessions WHERE id = ?1 AND hidden = 0";

fn summary(row: &Row<'_>) -> rusqlite::Result<DevinSessionSummary> {
    let field = |i| -> rusqlite::Result<_> {
        Ok(row
            .get::<_, Option<String>>(i)?
            .filter(|s| !s.trim().is_empty()))
    };
    Ok(DevinSessionSummary {
        id: row.get(0)?,
        working_directory: field(1)?,
        model: field(2)?,
        created_at: row.get(3)?,
        last_activity_at: row.get(4)?,
        title: field(5)?,
    })
}

fn database<T>(path: &Path, f: impl FnOnce(&Connection) -> rusqlite::Result<T>) -> Result<T> {
    if path.file_name().is_none_or(|n| n != "sessions.db") {
        return Err(Error::Usage("expected Devin's sessions.db".into()));
    }
    let sql_err = |e: rusqlite::Error| Error::Decode {
        path: path.to_path_buf(),
        line: 0,
        message: e.to_string(),
    };
    let mut conn = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .map_err(sql_err)?;
    conn.busy_timeout(Duration::from_secs(1)).map_err(sql_err)?;
    // Hold one read snapshot across the session header and its parent chain.
    let tx = conn.transaction().map_err(sql_err)?;
    let tables: i32 = tx.query_row(
        "SELECT COUNT(*) FROM sqlite_schema WHERE type='table' AND name IN ('sessions','message_nodes')",
        [], |r| r.get(0),
    ).map_err(sql_err)?;
    if tables != 2 {
        return Err(Error::Decode {
            path: path.to_owned(),
            line: 0,
            message: "missing Devin store tables".into(),
        });
    }
    f(&tx).map_err(sql_err)
}

/// Newest visible sessions first, using the activity index. `None` requests
/// every summary, `Some(0)` none. No node counts or payloads are read.
pub fn list_session_summaries(
    path: &Path,
    limit: Option<usize>,
) -> Result<Vec<DevinSessionSummary>> {
    database(path, |db| {
        let mut query = db.prepare(LIST)?;
        let rows = query.query_map([sql_limit(limit)], summary)?;
        rows.collect()
    })
}

fn sql_limit(limit: Option<usize>) -> i64 {
    limit.map_or(-1, |n| i64::try_from(n).unwrap_or(i64::MAX))
}

/// Read one visible session. A cap is measured in native message nodes
/// (before content-block fan-out); zero returns just session metadata.
/// Missing or hidden sessions are `None`. File/schema errors are errors.
pub fn decode_session_bounded(
    path: &Path,
    session_id: &str,
    max_messages: Option<usize>,
) -> Result<Option<Decoded>> {
    database(path, |db| {
        let Some((s, head)) = db
            .query_row(EXACT, [session_id], |row| Ok((summary(row)?, row.get(6)?)))
            .optional()?
        else {
            return Ok(None);
        };
        let mut conv = Conversation::new(session_id);
        conv.agent = Some("devin".into());
        conv.cwd = s.working_directory;
        conv.title = s.title;
        conv.created_at = s.created_at.and_then(timestamp);
        conv.updated_at = s.last_activity_at.and_then(timestamp);
        let mut out = Decoded {
            conversation: conv,
            record_lines: vec![0],
            addressing: LineAddressing::Items,
            line_count: 1,
            skipped: Vec::new(),
        };
        out.conversation.records.push(Record {
            id: None,
            parent: None,
            ts: out.conversation.created_at.clone(),
            ordinal: 0,
            body: Body::Meta {
                subtype: "session-agent".into(),
                data: json!({
                    "model":s.model,"title":out.conversation.title,"cwd":out.conversation.cwd
                }),
            },
        });
        for node in tail(db, session_id, head, max_messages)? {
            let item = node.item;
            out.line_count += 1;
            let Ok(chat) = serde_json::from_str::<Value>(&node.message) else {
                out.skipped.push(Skipped {
                    line: item,
                    native_type: None,
                    reason: "corrupt".into(),
                });
                continue;
            };
            let bodies = message::bodies(&chat, s.model.as_deref());
            if bodies.is_empty() {
                out.skipped.push(Skipped {
                    line: item,
                    native_type: chat["role"].as_str().map(str::to_owned),
                    reason: "projection".into(),
                });
                continue;
            }
            let id = chat["message_id"]
                .as_str()
                .map(str::to_owned)
                .unwrap_or_else(|| format!("devin-node-{}", node.id));
            let ts = node.time.and_then(timestamp);
            for body in bodies {
                out.record_lines.push(item);
                out.conversation.records.push(Record {
                    id: Some(id.clone()),
                    parent: None,
                    ts: ts.clone(),
                    ordinal: out.conversation.records.len() as u64,
                    body,
                });
            }
        }
        Ok(Some(out))
    })
}

fn timestamp(epoch: i64) -> Option<String> {
    let epoch = u64::try_from(epoch).ok()?;
    let ms = if epoch > 10_000_000_000 {
        epoch
    } else {
        epoch * 1000
    };
    (ms <= 253_402_300_799_999).then(|| acop::util::epoch_ms_rfc3339(ms))
}

struct Node {
    // Stable container locator even when only a suffix is materialized.
    item: usize,
    id: i64,
    parent: Option<i64>,
    message: String,
    time: Option<i64>,
}

fn node(row: &Row<'_>) -> rusqlite::Result<Node> {
    let rowid: i64 = row.get(0)?;
    let item =
        usize::try_from(rowid).map_err(|_| rusqlite::Error::IntegralValueOutOfRange(0, rowid))?;
    Ok(Node {
        item,
        id: row.get(1)?,
        parent: row.get(2)?,
        message: row.get(3)?,
        time: row.get(4)?,
    })
}

const SEEK: &str = "SELECT rowid, node_id, parent_node_id, chat_message, created_at
    FROM message_nodes WHERE session_id = ?1 AND node_id = ?2 AND rowid <= ?3 ORDER BY rowid DESC LIMIT 1";
const TAIL: &str = "SELECT rowid, node_id, parent_node_id, chat_message, created_at
    FROM message_nodes WHERE session_id = ?1 ORDER BY node_id DESC LIMIT ?2";

fn tail(
    db: &Connection,
    session: &str,
    head: Option<i64>,
    cap: Option<usize>,
) -> rusqlite::Result<Vec<Node>> {
    let mut nodes = Vec::new();
    if cap == Some(0) {
        return Ok(nodes);
    }
    if let Some(mut id) = head {
        // Indexed point lookups stop at the page boundary, not at the root.
        let mut seek = db.prepare(SEEK)?;
        let mut seen = HashSet::new();
        let mut ceiling = i64::MAX;
        while seen.insert(id) {
            // On a session-only index SQLite can walk (session_id, rowid)
            // backwards from the child rather than restarting at the root.
            let mut found = seek
                .query_row(params![session, id, ceiling], node)
                .optional()?;
            if found.is_none() && ceiling != i64::MAX {
                // An out-of-order insertion can place a parent after its child.
                found = seek
                    .query_row(params![session, id, i64::MAX], node)
                    .optional()?;
            }
            let Some(n) = found else {
                break;
            };
            ceiling = n.item as i64;
            let parent = n.parent;
            nodes.push(n);
            if Some(nodes.len()) == cap {
                break;
            }
            let Some(next) = parent else {
                break;
            };
            id = next;
        }
    }
    if nodes.is_empty() {
        // No recorded head (or the head itself disappeared). A dangling
        // ancestor after a valid head instead leaves that branch intact.
        nodes = db
            .prepare(TAIL)?
            .query_map(params![session, sql_limit(cap)], node)?
            .collect::<rusqlite::Result<_>>()?;
    }
    nodes.reverse();
    Ok(nodes)
}

impl Codec for DevinCodec {
    fn id(&self) -> &'static str {
        "devin"
    }
    fn history(&self) -> Vec<HistoryRoot> {
        a4aa_devin::card().history.to_vec()
    }
    fn transcript_usage(&self) -> Option<acop::TranscriptUsage> {
        a4aa_devin::card().usage.transcript
    }
    fn session_kinds(&self) -> &'static [&'static str] {
        &["devin-data-store"]
    }
    fn capabilities(&self) -> &'static CapabilityMatrix {
        &CapabilityMatrix::READ_ONLY
    }

    fn expand_root(&self, root: &HistoryRoot, home: &Path) -> PathBuf {
        for (prefix, var, default) in [
            ("{xdg_data}/", "XDG_DATA_HOME", ".local/share"),
            ("{appdata}/", "APPDATA", "AppData/Roaming"),
        ] {
            if let Some(suffix) = root.path.strip_prefix(prefix) {
                return std::env::var_os(var)
                    .filter(|v| !v.is_empty())
                    .map(PathBuf::from)
                    .unwrap_or_else(|| home.join(default))
                    .join(suffix);
            }
        }
        acop::util::expand_home(root.path, home)
    }
    fn select_session_files(&self, files: Vec<PathBuf>) -> Vec<PathBuf> {
        files
            .into_iter()
            .filter(|p| p.file_name().is_some_and(|n| n == "sessions.db"))
            .collect()
    }
    fn enumerate(&self, _: &HistoryRoot, path: &Path) -> Result<Vec<SessionRef>> {
        let db = if path.is_file() {
            path.to_owned()
        } else {
            path.join("cli/sessions.db")
        };
        if !db.try_exists().map_err(Error::io(&db))? {
            return Ok(vec![]);
        }
        self.sessions_in_file(&db)
    }
    fn sessions_in_file(&self, path: &Path) -> Result<Vec<SessionRef>> {
        database(path, |db| {
            let mut query = db.prepare(
                "SELECT id FROM sessions WHERE hidden = 0 ORDER BY last_activity_at DESC",
            )?;
            let rows = query.query_map([], |r| {
                let id: String = r.get(0)?;
                Ok(SessionRef {
                    key: Some(id.clone()),
                    id,
                    path: path.to_owned(),
                    parent: None,
                })
            })?;
            rows.collect()
        })
    }
    fn decode_session(&self, session: &SessionRef) -> Result<Decoded> {
        let Some(id) = &session.key else {
            return self.decode(&session.path);
        };
        decode_session_bounded(&session.path, id, None)?
            .ok_or_else(|| Error::SessionNotFound(id.clone(), "devin".into()))
    }
    fn decode(&self, path: &Path) -> Result<Decoded> {
        let sessions = list_session_summaries(path, Some(2))?;
        let [s] = sessions.as_slice() else {
            return Err(Error::Usage(
                "expected one visible Devin session; select a session by id".into(),
            ));
        };
        decode_session_bounded(path, &s.id, None)?
            .ok_or_else(|| Error::SessionNotFound(s.id.clone(), "devin".into()))
    }
    fn encode(&self, _: &Conversation) -> Result<Encoded> {
        Err(Error::Usage("Devin's SQLite store is read-only".into()))
    }
    fn store_path(&self, _: &Path, _: &Conversation) -> Result<PathBuf> {
        Err(Error::Usage("Devin's SQLite store is read-only".into()))
    }
    fn redact_line(&self, _: &Value, _: &str) -> Option<Value> {
        None
    }
    fn scrub_line(&self, _: &Value, _: &str) -> Option<Value> {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn native_indexes_serve_catalog_point_seek_and_ordered_tail() {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch("CREATE TABLE sessions(id TEXT PRIMARY KEY,working_directory,model,created_at,last_activity_at,title,hidden);
            CREATE INDEX idx_sessions_activity ON sessions(last_activity_at DESC);
            CREATE TABLE message_nodes(session_id,node_id,parent_node_id,chat_message,created_at);
            CREATE INDEX idx_message_nodes_session ON message_nodes(session_id,node_id);").unwrap();
        for (sql, index) in [
            (LIST, "idx_sessions_activity"),
            (SEEK, "idx_message_nodes_session"),
            (TAIL, "idx_message_nodes_session"),
        ] {
            let mut plan = db.prepare(&format!("EXPLAIN QUERY PLAN {sql}")).unwrap();
            let params = vec![1; plan.parameter_count()];
            let details = plan
                .query_map(rusqlite::params_from_iter(params), |r| {
                    r.get::<_, String>(3)
                })
                .unwrap()
                .collect::<rusqlite::Result<Vec<_>>>()
                .unwrap()
                .join("\n");
            assert!(details.contains(index), "{details}");
            assert!(!details.contains("TEMP B-TREE"), "{details}");
        }
    }
}
