//! End-to-end CLI coverage over a synthetic home directory: search,
//! export, transform, import, edit, snapshot. All fixture content is
//! invented — no real conversation data.

use std::path::{Path, PathBuf};
use std::process::Command;

fn acop(home: &Path, args: &[&str]) -> (bool, String, String) {
    run(
        isolated(home, Command::new(env!("CARGO_BIN_EXE_acop"))),
        args,
    )
}

fn isolated(home: &Path, mut cmd: Command) -> Command {
    cmd.env("HOME", home)
        .env("USERPROFILE", home)
        .env("APPDATA", home.join("AppData/Roaming"))
        .env("LOCALAPPDATA", home.join("AppData/Local"))
        .env("XDG_CONFIG_HOME", home.join(".config"))
        .env("XDG_DATA_HOME", home.join(".local/share"))
        // Host exports relocate agent stores; a test home must stay
        // self-contained or a scan escapes into the developer's data.
        .env_remove("DSH_HOME")
        .env_remove("CODEX_HOME")
        .env_remove("CLAUDE_CONFIG_DIR")
        .env_remove("COPILOT_HOME")
        .env_remove("KIMI_CODE_HOME")
        .env_remove("PI_CODING_AGENT_DIR")
        .env_remove("PI_CODING_AGENT_SESSION_DIR");
    cmd
}

fn run(mut cmd: Command, args: &[&str]) -> (bool, String, String) {
    let out = cmd.args(args).output().expect("acop runs");
    (
        out.status.success(),
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

#[test]
fn synthetic_home_excludes_host_pi_from_list_and_snapshot() {
    let home = tempfile::tempdir().unwrap();
    let host = tempfile::tempdir().unwrap();
    for (agent, id) in [
        (host.path().to_owned(), "host-sentinel"),
        (home.path().join(".pi/agent"), "local-session"),
    ] {
        let dir = agent.join("sessions");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join(format!("{id}.jsonl")),
            serde_json::json!({"type":"session","id":id,"cwd":"/synthetic"}).to_string(),
        )
        .unwrap();
    }
    let invoke = |args: &[&str]| {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_acop"));
        cmd.env("PI_CODING_AGENT_DIR", host.path());
        let (ok, out, err) = run(isolated(home.path(), cmd), args);
        assert!(ok, "{err}");
        out
    };
    let out = invoke(&["list", "--all", "--json"]);
    assert!(
        out.contains("local-session") && !out.contains("host-sentinel"),
        "{out}"
    );
    invoke(&["snapshot", "create", "--all"]);
    let snapshots = acop::snapshot::list(home.path()).unwrap();
    assert_eq!(snapshots.len(), 1);
    let entries = &snapshots[0].entries;
    assert_eq!(entries.len(), 1);
    assert!(entries[0].source.starts_with(home.path()));
    assert!(entries[0].source.ends_with("local-session.jsonl"));
}

#[test]
fn relocated_accounts_scan_archive_and_import_without_touching_defaults() {
    let default = tempfile::tempdir().unwrap();
    let selected = tempfile::tempdir().unwrap();
    let original = seed_codex(default.path());
    let active = seed_codex(selected.path());
    let claude = default.path().join(".claude/projects/demo");
    std::fs::create_dir_all(&claude).unwrap();
    std::fs::write(claude.join("other.jsonl"), "{}").unwrap();
    let invoke = |args: &[&str]| {
        let mut cmd = isolated(default.path(), Command::new(env!("CARGO_BIN_EXE_acop")));
        cmd.env("CODEX_HOME", selected.path().join(".codex"))
            .env("CLAUDE_CONFIG_DIR", selected.path().join(".claude"));
        let (ok, out, err) = run(cmd, args);
        assert!(ok, "{err}");
        out
    };
    let exported = selected.path().join("export.json");
    let file = exported.to_str().unwrap();
    invoke(&[
        "export",
        "--agent",
        "codex",
        "--session",
        "abcdefab",
        "-o",
        file,
    ]);
    invoke(&["archive", "--agent", "codex", "--session", "abcdefab"]);
    let archived = selected
        .path()
        .join(".codex/archived_sessions")
        .join(active.file_name().unwrap());
    assert!(archived.exists() && !active.exists() && original.exists());
    for agent in ["claude", "codex"] {
        invoke(&["import", "--agent", agent, "--file", file]);
    }
    let listing = invoke(&["list", "--agent", "codex,claude", "--json"]);
    let rows: Vec<serde_json::Value> = serde_json::from_str(&listing).unwrap();
    assert_eq!(rows.len(), 3, "{listing}");
    assert!(rows
        .iter()
        .all(|row| Path::new(row["path"].as_str().unwrap()).starts_with(selected.path())));
    assert!(listing.contains("abcdefab") && !listing.contains("other.jsonl"));
    assert!(selected.path().join(".claude/projects/-tmp-demo").exists());
    assert!(!default.path().join(".claude/projects/-tmp-demo").exists());
    assert_eq!(
        acop::store::collect_files(&default.path().join(".codex")).unwrap(),
        [original]
    );
}

/// One synthetic codex rollout under the store layout.
fn seed_codex(home: &Path) -> PathBuf {
    let dir = home.join(".codex/sessions/2026/01/01");
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("rollout-2026-01-01T00-00-00-abcdefab-1234-5678-9abc-def012345678.jsonl");
    let lines = [
        serde_json::json!({"timestamp":"2026-01-01T00:00:00Z","type":"session_meta","payload":{"id":"abcdefab-1234-5678-9abc-def012345678","timestamp":"2026-01-01T00:00:00Z","cwd":"/tmp/demo","originator":"test"}}),
        serde_json::json!({"timestamp":"2026-01-01T00:00:01Z","type":"response_item","payload":{"type":"message","id":"m1","role":"user","content":[{"type":"input_text","text":"please summarize the release notes"}]}}),
        serde_json::json!({"timestamp":"2026-01-01T00:00:02Z","type":"response_item","payload":{"type":"reasoning","id":"r1","summary":[{"type":"summary_text","text":"user wants a summary"}],"encrypted_content":"enc"}}),
        serde_json::json!({"timestamp":"2026-01-01T00:00:03Z","type":"response_item","payload":{"type":"message","id":"m2","role":"assistant","content":[{"type":"output_text","text":"release notes summary here"}]}}),
    ];
    std::fs::write(
        &path,
        lines
            .iter()
            .map(serde_json::Value::to_string)
            .collect::<Vec<_>>()
            .join("\n")
            + "\n",
    )
    .unwrap();
    path
}

#[test]
fn discovers_searches_and_exports_devin_and_factory_sessions() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path();
    let dir = home.join(".local/share/devin/cli");
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("sessions.db");
    rusqlite::Connection::open(&path).unwrap().execute_batch(r#"
        CREATE TABLE sessions(id TEXT PRIMARY KEY,working_directory,model,created_at,last_activity_at,title,main_chain_id,hidden);
        CREATE INDEX idx_sessions_activity ON sessions(last_activity_at DESC);
        CREATE TABLE message_nodes(session_id,node_id,parent_node_id,chat_message,created_at);
        CREATE INDEX idx_message_nodes_session ON message_nodes(session_id,node_id);
        INSERT INTO sessions VALUES ('db-session','/synthetic/test','invented',100,101,'DB title',5,0),
            ('hidden-session',NULL,NULL,NULL,NULL,NULL,NULL,1);
        INSERT INTO message_nodes VALUES ('db-session',5,NULL,'{"role":"user","content":"sample keyword"}',100);
    "#).unwrap();
    let dir = home.join(".factory/sessions/-synthetic-test");
    std::fs::create_dir_all(&dir).unwrap();
    let transcript = dir.join("different-stem.jsonl");
    std::fs::write(&transcript,concat!(
        r#"{"type":"session_start","id":"file-session","title":"File title","cwd":"/synthetic/test"}"#,"\n",
        r#"{"type":"message","message":{"role":"user","content":"sample keyword"}}"#,"\n",
        r#"{"type":"message","message":{"role":"user","content":"invisible keyword","visibility":"hidden"}}"#,"\n",
    )).unwrap();
    let (ok, out, err) = acop(home, &["list", "--agent", "devin,factory", "--json"]);
    assert!(ok, "{err}");
    let rows: serde_json::Value = serde_json::from_str(&out).unwrap();
    assert_eq!(rows.as_array().unwrap().len(), 2);
    assert!(rows
        .as_array()
        .unwrap()
        .iter()
        .all(|s| s["decode_error"].is_null()));
    let (ok, out, err) = acop(
        home,
        &["search", "keyword", "--agent", "devin,factory", "--json"],
    );
    assert!(ok, "{err}");
    let report: serde_json::Value = serde_json::from_str(&out).unwrap();
    let hits = report["hits"].as_array().unwrap();
    assert_eq!(hits.len(), 2);
    assert!(!out.contains("invisible"));
    for (agent, id, title) in [
        ("devin", "db-session", "DB title"),
        ("factory", "file-session", "File title"),
    ] {
        assert!(hits
            .iter()
            .any(|h| h["session_id"] == id && h["agent"] == agent));
        let (ok, out, err) = acop(home, &["export", "--agent", agent, "--session", id]);
        assert!(ok, "{err}");
        let doc: serde_json::Value = serde_json::from_str(&out).unwrap();
        assert_eq!(doc["agent"], agent);
        assert_eq!(doc["session_id"], id);
        assert_eq!(doc["title"], title);
    }
    let (ok, _, err) = acop(
        home,
        &[
            "edit",
            "--agent",
            "devin",
            "--session",
            "db-session",
            "--redact",
            "kind:user",
        ],
    );
    assert!(!ok && err.contains("not line-addressed"), "{err}");
    let saved: String = rusqlite::Connection::open(&path)
        .unwrap()
        .query_row("SELECT chat_message FROM message_nodes", [], |r| r.get(0))
        .unwrap();
    assert!(saved.contains("sample keyword"));
    let (ok, _, err) = acop(
        home,
        &[
            "edit",
            "--agent",
            "factory",
            "--session",
            "file-session",
            "--redact",
            "kind:user",
        ],
    );
    assert!(ok, "{err}");
    let saved = std::fs::read_to_string(transcript).unwrap();
    assert!(
        saved.contains("<redacted>")
            && saved.contains("invisible keyword")
            && !saved.contains("sample keyword")
    );
}

#[test]
fn factory_import_and_credential_scrub_preserve_unselected_text() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path();
    let token = format!("ghp_{}", "A7".repeat(18));
    let input = home.join("source.json");
    let doc = serde_json::json!({"format":"acop-conversation/1","session_id":"old","title":"Sample import","cwd":"/synthetic/project",
        "records":[{"ordinal":0,"body":{"kind":"assistant","text":format!("before {token} after")}}]});
    std::fs::write(&input, doc.to_string()).unwrap();
    let (ok, _, err) = acop(
        home,
        &[
            "import",
            "--agent",
            "factory",
            "--file",
            input.to_str().unwrap(),
        ],
    );
    assert!(ok, "{err}");
    let path = std::fs::read_dir(home.join(".factory/sessions/-synthetic-project"))
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    let id = path.file_stem().unwrap().to_str().unwrap();
    assert_ne!(id, "old");
    let (ok, _, err) = acop(
        home,
        &[
            "edit",
            "--agent",
            "factory",
            "--session",
            id,
            "--scrub",
            "kind:assistant",
        ],
    );
    assert!(ok, "{err}");
    let saved = std::fs::read_to_string(path).unwrap();
    assert!(!saved.contains(&token));
    assert!(saved.contains("before <redacted> after"));
    assert!(saved.contains("Sample import"));
}

#[test]
fn end_to_end() {
    let home = tempfile::tempdir().unwrap();
    let rollout = seed_codex(home.path());

    // list discovers the seeded session.
    let (ok, out, _) = acop(home.path(), &["list", "--json"]);
    assert!(ok);
    assert!(
        out.contains("abcdefab-1234-5678-9abc-def012345678"),
        "{out}"
    );

    // search hits with context.
    let (ok, out, _) = acop(
        home.path(),
        &["search", "release notes", "--agent", "codex"],
    );
    assert!(ok, "{out}");
    assert!(out.contains("2 hits"), "{out}");
    assert!(out.contains("release notes summary"), "{out}");

    // export produces the canonical document.
    let exported = home.path().join("conv.json");
    let (ok, _, err) = acop(
        home.path(),
        &[
            "export",
            "--agent",
            "codex",
            "--session",
            "abcdefab-1234-5678-9abc-def012345678",
            "-o",
            exported.to_str().unwrap(),
        ],
    );
    assert!(ok, "{err}");
    let doc = std::fs::read_to_string(&exported).unwrap();
    assert!(doc.contains("acop-conversation/1"), "{doc}");

    // transform codex → claude writes native claude lines.
    let transformed = home.path().join("claude.jsonl");
    let (ok, _, err) = acop(
        home.path(),
        &[
            "transform",
            "--from",
            "codex",
            "--to",
            "claude",
            "--session",
            "abcdefab-1234-5678-9abc-def012345678",
            "-o",
            transformed.to_str().unwrap(),
        ],
    );
    assert!(ok, "{err}");
    let t = std::fs::read_to_string(&transformed).unwrap();
    assert!(t.contains("\"type\":\"user\""), "{t}");
    assert!(t.contains("\"type\":\"thinking\""), "{t}");

    // import lands it in the claude store under a fresh id.
    let (ok, out, err) = acop(
        home.path(),
        &[
            "import",
            "--agent",
            "claude",
            "--file",
            exported.to_str().unwrap(),
        ],
    );
    assert!(ok, "{err}");
    assert!(out.contains("imported as session"), "{out}");
    let imported_dir = home.path().join(".claude/projects/-tmp-demo");
    assert!(imported_dir.is_dir(), "{out}");
    let imported: Vec<_> = std::fs::read_dir(&imported_dir).unwrap().collect();
    assert_eq!(imported.len(), 1);

    // edit --redact scrubs the reasoning record in the codex file.
    let (ok, out, err) = acop(
        home.path(),
        &[
            "edit",
            "--agent",
            "codex",
            "--session",
            "abcdefab",
            "--redact",
            "kind:reasoning",
        ],
    );
    assert!(ok, "{err}");
    assert!(out.contains("backup:"), "{out}");
    let edited = std::fs::read_to_string(&rollout).unwrap();
    assert!(!edited.contains("user wants a summary"), "{edited}");
    assert!(edited.contains("<redacted>"), "{edited}");
    assert!(edited.contains("\"encrypted_content\":null"), "{edited}");

    // snapshot create + list.
    let (ok, out, _) = acop(home.path(), &["snapshot", "create", "--all"]);
    assert!(ok, "{out}");
    let (ok, out, _) = acop(home.path(), &["snapshot", "list"]);
    assert!(ok, "{out}");
    assert!(out.contains("file"), "{out}");

    // dry-run edit leaves the file untouched.
    let before = std::fs::read_to_string(&rollout).unwrap();
    let (ok, _, _) = acop(
        home.path(),
        &[
            "edit",
            "--agent",
            "codex",
            "--session",
            "abcdefab",
            "--delete",
            "kind:assistant",
            "--dry-run",
        ],
    );
    assert!(ok);
    assert_eq!(before, std::fs::read_to_string(&rollout).unwrap());

    // delete for real removes the assistant line.
    let (ok, out, err) = acop(
        home.path(),
        &[
            "edit",
            "--agent",
            "codex",
            "--session",
            "abcdefab",
            "--delete",
            "kind:assistant",
        ],
    );
    assert!(ok, "{err}");
    assert!(out.contains("removed line"), "{out}");
    let after = std::fs::read_to_string(&rollout).unwrap();
    assert!(!after.contains("release notes summary"), "{after}");
}

#[test]
fn fork_paths() {
    let home = tempfile::tempdir().unwrap();
    seed_codex(home.path());

    // Same-agent fork of a file store → verbatim copy under a fresh id.
    let (ok, out, err) = acop(
        home.path(),
        &[
            "fork",
            "--agent",
            "codex",
            "--session",
            "abcdefab",
            "--json",
        ],
    );
    assert!(ok, "{err} {out}");
    let report: serde_json::Value = serde_json::from_str(&out).unwrap();
    assert_eq!(report["mode"], "verbatim");
    assert_eq!(report["records"], 4);
    let new_id = report["session_id"].as_str().unwrap();
    assert_ne!(new_id, "abcdefab-1234-5678-9abc-def012345678");
    let written = PathBuf::from(report["written"].as_str().unwrap());
    let text = std::fs::read_to_string(&written).unwrap();
    assert!(text.contains(new_id), "{text}");
    assert!(
        !text.contains("abcdefab-1234-5678-9abc-def012345678"),
        "{text}"
    );
    // The forked session is enumerable and decodable.
    let (ok, out, _) = acop(home.path(), &["list", "--json"]);
    assert!(ok);
    assert!(out.contains(new_id), "{out}");

    // --at truncates a verbatim fork to the leading lines.
    let (ok, out, err) = acop(
        home.path(),
        &[
            "fork",
            "--agent",
            "codex",
            "--session",
            "abcdefab",
            "--at",
            "1",
        ],
    );
    assert!(ok, "{err} {out}");
    assert!(out.contains("2 records"), "{out}");

    // Cross-agent fork → canonical projection into the claude store.
    let (ok, out, err) = acop(
        home.path(),
        &[
            "fork",
            "--agent",
            "codex",
            "--session",
            "abcdefab",
            "--to",
            "claude",
            "--json",
        ],
    );
    assert!(ok, "{err} {out}");
    let report: serde_json::Value = serde_json::from_str(&out).unwrap();
    assert_eq!(report["mode"], "canonical");
    let written = PathBuf::from(report["written"].as_str().unwrap());
    let text = std::fs::read_to_string(&written).unwrap();
    assert!(text.contains("\"type\":\"user\""), "{text}");

    // dry-run reports but writes nothing.
    let (ok, out, err) = acop(
        home.path(),
        &[
            "fork",
            "--agent",
            "codex",
            "--session",
            "abcdefab",
            "--dry-run",
            "--json",
        ],
    );
    assert!(ok, "{err}");
    let report: serde_json::Value = serde_json::from_str(&out).unwrap();
    assert_eq!(report["dry_run"], true);
    assert!(report["written"].is_null());
    assert!(!PathBuf::from(report["target"].as_str().unwrap()).exists());

    // Out-of-range fork point fails as a usage error.
    let (ok, _, err) = acop(
        home.path(),
        &[
            "fork",
            "--agent",
            "codex",
            "--session",
            "abcdefab",
            "--at",
            "99",
        ],
    );
    assert!(!ok);
    assert!(err.contains("out of range"), "{err}");
}

#[test]
fn archive_retains_transcript_and_marks_store() {
    let home = tempfile::tempdir().unwrap();
    let rollout = seed_codex(home.path());
    let transcript = home.path().join("audit/conversations/sess.json");

    // No --agent: the bare id resolves across codec stores.
    let (ok, out, err) = acop(
        home.path(),
        &[
            "archive",
            "--session",
            "abcdefab",
            "-o",
            transcript.to_str().unwrap(),
            "--json",
        ],
    );
    assert!(ok, "{err} {out}");
    let report: serde_json::Value = serde_json::from_str(&out).unwrap();
    assert_eq!(report["agent"], "codex");
    assert_eq!(report["marked"], true, "codex archived_sessions applies");
    // Transcript landed as the canonical document.
    let doc = std::fs::read_to_string(&transcript).unwrap();
    assert!(doc.contains("acop-conversation/1"), "{doc}");
    // The store marker moved the rollout into archived_sessions — still
    // enumerable, gone from the live list dir.
    assert!(!rollout.exists());
    let archived = home
        .path()
        .join(".codex/archived_sessions")
        .join(rollout.file_name().unwrap());
    assert!(archived.exists(), "rollout relocated under archived root");
    let (ok, out, _) = acop(home.path(), &["list", "--json"]);
    assert!(ok);
    assert!(
        out.contains("abcdefab-1234-5678-9abc-def012345678"),
        "{out}"
    );

    // An id no store holds is a clean miss.
    let (ok, _, err) = acop(home.path(), &["archive", "--session", "no-such"]);
    assert!(!ok);
    assert!(err.contains("no-such"), "{err}");
}

#[test]
fn scrub_masks_credentials_without_blanking_conversation_text() {
    let home = tempfile::tempdir().unwrap();
    let rollout = seed_codex(home.path());

    // A synthetic credential shape built at runtime; keep the fixture from
    // reading like a real token in source.
    let token = format!(
        "ghp_{}",
        (0..36)
            .map(|index| if index % 2 == 0 { 'A' } else { '7' })
            .collect::<String>()
    );
    let line = serde_json::json!({
        "timestamp": "2026-01-01T00:00:04Z",
        "type": "response_item",
        "payload": {
            "type": "message",
            "id": "m4",
            "role": "user",
            "content": [{
                "type": "input_text",
                "text": format!("deploy with {token} then keep this audit note")
            }]
        }
    });
    let mut text = std::fs::read_to_string(&rollout).unwrap();
    text.push_str(&line.to_string());
    text.push('\n');
    std::fs::write(&rollout, text).unwrap();

    // Dry-run reports the rewrite but leaves the credential in place.
    let (ok, out, err) = acop(
        home.path(),
        &[
            "edit",
            "--agent",
            "codex",
            "--session",
            "abcdefab",
            "--scrub",
            "matching:deploy",
            "--dry-run",
        ],
    );
    assert!(ok, "{err} {out}");
    assert!(out.contains("would rewrote line"), "{out}");
    assert!(std::fs::read_to_string(&rollout).unwrap().contains(&token));

    // Real scrub masks only the credential span and preserves the rest.
    let (ok, out, err) = acop(
        home.path(),
        &[
            "edit",
            "--agent",
            "codex",
            "--session",
            "abcdefab",
            "--scrub",
            "matching:deploy",
        ],
    );
    assert!(ok, "{err} {out}");
    assert!(out.contains("rewrote line"), "{out}");
    assert!(out.contains("backup:"), "{out}");
    let edited = std::fs::read_to_string(&rollout).unwrap();
    assert!(!edited.contains(&token), "{edited}");
    assert!(
        edited.contains("deploy with <redacted> then keep this audit note"),
        "{edited}"
    );
    // Other records are untouched: scrub is span-level, not file-level.
    assert!(edited.contains("release notes summary here"), "{edited}");
}

#[test]
fn edit_refuses_non_line_addressed_documents() {
    let home = tempfile::tempdir().unwrap();
    // A minified document: two records, one physical line. `record_lines`
    // addresses array items here, so a line edit would rewrite the wrong
    // span — every operator refuses before touching the file.
    let document = home.path().join("minified.json");
    let synthetic = format!("sk-{}{}", "synthetic", "9x".repeat(10));
    let original = format!(
        r#"{{"messages":[{{"role":"user","content":"Bearer {synthetic}"}},{{"role":"assistant","content":"Bearer {synthetic}"}}]}}"#
    );
    std::fs::write(&document, &original).unwrap();

    let (ok, _, err) = acop(
        home.path(),
        &[
            "edit",
            "--agent",
            "codex",
            "--session",
            document.to_str().unwrap(),
            "--scrub",
            "kind:user",
        ],
    );
    assert!(!ok, "scrub must refuse an item-addressed document");
    assert!(err.contains("not line-addressed"), "{err}");
    assert_eq!(std::fs::read_to_string(&document).unwrap(), original);

    let (ok, _, err) = acop(
        home.path(),
        &[
            "edit",
            "--agent",
            "codex",
            "--session",
            document.to_str().unwrap(),
            "--delete",
            "kind:user",
        ],
    );
    assert!(!ok);
    assert!(err.contains("not line-addressed"), "{err}");
    assert_eq!(std::fs::read_to_string(&document).unwrap(), original);
}
