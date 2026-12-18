# ACOP — Agent Context Operators

Operators over agent conversation artifacts: search, export, import,
transform, edit and snapshot, applied to the sessions agents have already
written to disk. ACOP never touches a running conversation — runtime hook
and injection concerns belong to the Agent Hook Engine.

The canonical conversation model is a superset of every agent's native
record vocabulary. Per-agent codecs (`crates/acop-<agent>`) project that
superset onto the records each native format can carry; what a format
cannot express is declared `unsupported` in the codec's capability matrix
and reported — never silently dropped. The matrix is the scoreboard for
how faithfully each agent's store can carry a conversation.

## Commands

```
acop search <pattern> [--agent codex,claude|--all] [-E] [-C n] [--since <date>] [--kind user|assistant|reasoning|tool-call|tool-result|system|meta] [--json]
acop list [--agent <name>|--all]
acop export --agent <name> --session <id|path> [-o <file>] [--format acop-json]
acop transform --from <name> --to <name> --session <id|path> [-o <file>]
acop import --agent <name> --file <path> [--from <name>] [--dry-run]
acop edit --agent <name> --session <id|path> --delete <sel> | --redact <sel> | --scrub <sel> [--marker <text>] [--dry-run]
acop snapshot create --agent <name>|--all | list | restore <name> [--dry-run]
```

Selectors (`<sel>`): `kind:<tag>`, `index:<a>-<b>`, `id:<record-id>`,
`matching:<regex>` — comma-combinable. Edit snapshots the affected file
before writing. `--redact` blanks a record's textual payload; `--scrub`
masks only credential-shaped spans (vendor API keys, Bearer/Basic tokens,
JWTs, PEM private keys and lease descriptors), so the transcript remains
auditable before offline archive or cross-environment migration.

A4AA owns the native artifact vocabulary (`a4aa::artifact`:
`HistoryRoot`, `StoreKind`, `TranscriptUsage`, `ArtifactOps`,
`ReadBounds`), and `acop::store` re-exports those same types; each
`acop-<agent>` codec draws store locations and transcript-usage specs
from the matching `a4aa-<agent>` card the runtime adapter uses — one
data authority, two consumers. ACOP also layers bounded context
operators over an already-authorized A4AA `ArtifactOps` snapshot
(`acop::context`: `read_page`, `search`, `slice`, `tree`): visible
bodies are scrubbed before matching or pagination, serialized JSON pages
stay within the requested byte cap, canonical record indices survive
kind filtering, and lineage rollups follow `acop-usage-core` coverage
(`Included` children are not double-counted, `Additional` children are
summed once, `Unknown` overlap withholds the total).

## Crate layout

- `crates/acop` — canonical model, store discovery over the codec's
  declared `HistoryRoot`s, the `Codec` trait and capability matrix,
  selectors, search/edit/snapshot engines, the `acop-conversation/1`
  document format, and the bounded `context` operators over an
  authorized `a4aa::artifact::ArtifactOps` snapshot.
- `crates/acop-usage-core` — pure schema planning and usage-record
  decoding for declared sqlite usage stores; `acop::store` re-exports
  its contract and executes its read plans read-only.
- `crates/acop-cli` — the `acop` binary and the codec registry.
- `crates/acop-<agent>` — one codec per agent (`acop-antigravity`,
  `acop-claude`, `acop-codex`, `acop-copilot`, `acop-cursor`,
  `acop-devin` (read-only SQLite), `acop-dsh`, `acop-factory` (JSONL),
  `acop-hermes`, `acop-kilo-code`, `acop-kimi-code`, `acop-openclaw`,
  `acop-opencode`, `acop-pi`); depends on `acop` and the matching
  `a4aa-<agent>` store descriptor only.

For a browse page, `acop_devin::list_session_summaries(path, Some(n))`
reads the newest visible session headers without loading message nodes.
`acop_devin::decode_session_bounded(path, id, Some(n))` reads a tail of
at most `n` native nodes before content-block projection. Factory's
`acop_factory::probe_session_header(path)` reads bounded windows at the
two ends of the JSONL file; facts outside those windows remain unknown.

## Install

```
cargo install --path crates/acop-cli
```

## Run and verify

```
scripts/verify.sh    # fmt + clippy + tests
```

## Documentation

Entry point: [docs/README.md](docs/README.md).
