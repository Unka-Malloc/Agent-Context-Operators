# Boundary: Context Operators vs Hook Engine

Two different questions get asked about agent conversations, and they
belong to two different systems.

| Question | Owner |
| --- | --- |
| "While the agent is *running* — intercept a turn, inject a message, gate a tool call" | **Agent Hook Engine** (`ahe`) — lifecycle hooks over the live session |
| "About a conversation that *already exists* — search it, move it between agents, edit out process state, snapshot it" | **Agent Context Operators** (`acop`) — operators over produced artifacts |

ACOP reads and writes files inside declared session stores. It never
attaches to a running session, never evaluates hooks, and never injects
content a live agent will consume mid-turn. An `import` writes a *new*
session file into a store; whether and when an agent surfaces that
history to a future session is the agent's own behavior.

Conversely, AHE never rewrites history: its job ends where the artifact
begins. Editing a produced transcript and inserting into a running
conversation are different operations — the second is out of scope here.

## Aggregation

The capability direction is `Agents & Harnesses → A4AA → ACOP → hosts`.
A4AA owns the native artifact vocabulary — `a4aa::artifact` defines
`HistoryRoot`, `StoreKind`, `TranscriptUsage`, `UsageTemporality`,
`ReadBounds` and the bounded `ArtifactOps` operator — and each
`a4aa-<agent>` card remains the single data authority for where stores
live and where persisted token counters sit (`UsageSurface.transcript`).
`acop::store` re-exports those same types, so a card and a codec speak one
type language; an `acop-<agent>` codec projects the card's declaration
directly — the types *are* A4AA's, nothing is translated — and exposes the
usage spec through `Codec::transcript_usage()`. A4AA does not depend on
ACOP.

ACOP layers the domain operators on top: canonical model, codecs,
redaction, selectors, snapshot/edit and the bounded `acop::context`
operators (`read_page`, `search`, `slice`, `tree`) that read only through
a caller-authorized `a4aa::artifact::ArtifactOps` snapshot, scrub every
visible string before matching or pagination, enforce serialized JSON
byte caps, and compute coverage-aware lineage rollups from
`acop-usage-core`. One card, one data authority, two consumers: the
driver (a4aa) and the artifact operators (acop).
