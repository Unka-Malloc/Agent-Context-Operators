//! Session-store discovery over `a4aa` `AgentCard::history`.
//!
//! Each codec names the `HistoryRoot::kind`s that hold sessions; every
//! other declared root is enumerated as `StoreFileKind::Other` so
//! operators can report coverage honestly instead of silently scoping to
//! whatever happens to be readable.

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use crate::{codec::Codec, Error, Result};

/// The artifact vocabulary is owned by A4AA's native operators; ACOP
/// re-exports the same types so cards and codecs speak one type language.
pub use a4aa::artifact::{HistoryRoot, StoreKind, TranscriptUsage, UsageTemporality};
pub use acop_usage_core::{QueryOutput, ReadPlan, ReadQuery, SchemaCapture, SqliteUsageSpec};
pub mod sqlite_usage;

/// One session the codec enumerated inside an agent's declared history
/// surface — a file for file stores, a `(file, row)` pair for container
/// stores.
#[derive(Clone, Debug)]
pub struct SessionEntry {
    pub session: crate::codec::SessionRef,
    /// The `HistoryRoot::kind` it was found under.
    pub kind: &'static str,
}

/// Everything discovery learned about one agent's store.
#[derive(Debug)]
pub struct StoreScan {
    /// Sessions under session-holding roots.
    pub sessions: Vec<SessionEntry>,
    /// `HistoryRoot::kind`s the codec could not enumerate (no files
    /// selected, container enumeration unsupported, …).
    pub unreadable_roots: Vec<&'static str>,
}

/// Enumerate a codec's sessions plus the roots it cannot read.
pub fn scan(codec: &dyn Codec, home: &Path) -> Result<StoreScan> {
    let mut scan = StoreScan {
        sessions: Vec::new(),
        unreadable_roots: Vec::new(),
    };
    // Cards may declare the same store twice under different templates
    // (`{home}/.local/share/opencode` and `{xdg_data}/opencode` resolve to
    // one directory when XDG_DATA_HOME is unset). Enumerating it twice
    // would report every session twice, so a resolved path is visited once.
    let mut seen_roots = HashSet::new();
    for root in codec.history() {
        if !codec.session_kinds().contains(&root.kind) {
            continue;
        }
        let path = codec.expand_root(&root, home);
        if !seen_roots.insert(path.clone()) {
            continue;
        }
        match codec.enumerate(&root, &path) {
            Ok(sessions) => {
                scan.sessions
                    .extend(sessions.into_iter().map(|session| SessionEntry {
                        session,
                        kind: root.kind,
                    }))
            }
            Err(_) => scan.unreadable_roots.push(root.kind),
        }
    }
    scan.sessions.sort_by(|a, b| {
        a.session
            .path
            .cmp(&b.session.path)
            .then(a.session.id.cmp(&b.session.id))
    });
    Ok(scan)
}

/// Recursive file walk shared by codecs' default enumeration.
pub fn collect_files(dir: &Path) -> Result<Vec<PathBuf>> {
    if !dir.is_dir() {
        return Ok(Vec::new());
    }
    let mut out = Vec::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        for entry in std::fs::read_dir(&d).map_err(Error::io(&d))? {
            let entry = entry.map_err(Error::io(&d))?;
            let p = entry.path();
            if p.is_dir() {
                stack.push(p);
            } else {
                out.push(p);
            }
        }
    }
    Ok(out)
}

/// Resolve a `--session` argument (a path or a store-relative id/stem
/// fragment) to one concrete session under the agent's store.
pub fn resolve_session(codec: &dyn Codec, home: &Path, session: &str) -> Result<SessionEntry> {
    let as_path = Path::new(session);
    if as_path.is_file() {
        return Ok(SessionEntry {
            session: crate::codec::SessionRef {
                id: codec.session_id(as_path),
                path: as_path.to_path_buf(),
                key: None,
                parent: None,
            },
            kind: "explicit-path",
        });
    }
    let scan = scan(codec, home)?;
    if scan.sessions.is_empty() {
        return Err(Error::NoSessionStore(
            codec.id().to_string(),
            scan.unreadable_roots.join(", "),
        ));
    }
    let stem_of = |e: &SessionEntry| {
        e.session
            .path
            .file_stem()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_default()
    };
    let exact: Vec<_> = scan
        .sessions
        .iter()
        .filter(|e| e.session.id == session || stem_of(e) == session)
        .collect();
    let matches = if exact.is_empty() {
        scan.sessions
            .iter()
            .filter(|e| e.session.id.contains(session) || stem_of(e).contains(session))
            .collect()
    } else {
        exact
    };
    match matches.len() {
        0 => Err(Error::SessionNotFound(
            session.to_string(),
            codec.id().to_string(),
        )),
        1 => Ok(matches[0].clone()),
        _ => Err(Error::AmbiguousSession(
            session.to_string(),
            codec.id().to_string(),
            matches
                .iter()
                .map(|e| e.session.id.clone())
                .collect::<Vec<_>>()
                .join(", "),
        )),
    }
}

/// The card used only for non-session store inventory (`acop stores`).
pub fn roots_of(codec: &dyn Codec) -> Vec<HistoryRoot> {
    codec.history()
}
