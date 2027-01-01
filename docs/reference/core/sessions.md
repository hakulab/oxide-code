---
title: Sessions and Rewind
description: SQLite conversation persistence, forking, rewind, and retention management.
sidebar:
  order: 5
---

`ox` persists conversations in a local SQLite database at `$XDG_DATA_HOME/ox/sessions.db` (overridable via `--session-db <path>`, see [CLI][cli-session-db]) and supports consistent [`/rewind`][Commands], `/fork`, and [`ox sessions`][cli-sessions] operations across the CLI, interactive TUI, [Daemon], and [ACP]. For mid-stream steering persistence, see [Mid-Stream Steering].

## Storage and Session Lifecycle

- **Deferred session creation**: New interactive sessions opened at startup, via `/clear`, or via `/archive` defer persistence until the first turn is submitted, leaving no empty session when exiting or switching via `/resume`.
- **Automatic titles**: On the first submitted text prompt, `ox` derives a whitespace-collapsed single-line title of up to 60 characters across interactive, `ox run`, and `ox acp` sessions.
- **Placeholder replacement**: In interactive sessions, follow-up text prompts replace blank, `"Untitled"`, or `"Interactive session"` placeholders while preserving custom titles and manual `/resume` renames.
- **Concurrency and ordering**: Each turn appends atomically in message sequence order, returning a conflict error if another process concurrently modifies the same session. Appending to a directly archived session (with no archived ancestor) automatically unarchives it.
- **Pre-edit file snapshots**: Mutating `edit` and `write` calls capture pre-edit file contents up to 10 MiB (deduplicated by content hash) so `/rewind` can restore modified files.

## Rewind Semantics

A message counts as a user turn only when it is a user message containing at least one non-tool-result block. In the TUI, `/rewind` and `/fork <turn>` use 1-based turn numbers starting from the first user turn after the latest compaction boundary, while underlying rewind and fork operations address turns with zero-based turn indices. The compaction summary itself has no turn number.

- **Atomic rewind**: Rewinding runs in a single atomic transaction that deletes later messages, superseded compaction records, and superseded file snapshots. Rewind targets can keep a specific message, keep through a user turn, or rewind before a user turn, and subsequent messages continue sequentially from the rewind point.

- **Storage-first rewind**: `ox` updates the SQLite database before reloading active conversation history, so a storage error leaves in-memory history unchanged.

- **File restoration**: When restoring files during `/rewind`:

  - `ox` coalesces multiple edits per path, using the earliest pre-edit snapshot as the restore target and the latest recorded post-edit digest to detect external drift.
  - Atomic restores and deletions run before the database rewind.
  - Any `bash` commands in the rewound range are surfaced as not undone automatically.

- **Ephemeral sessions**: When no session database is attached, user-turn rewinds truncate in-memory history directly.

## Resuming and Continuing Sessions

- Pass `-c` or `--continue` to `ox`, `ox chat`, or `ox run` to resume the most recently updated active session.
- Pass `-r <id>`, `--resume <id>`, or `--session <id>` to resume a specific persisted session by identifier.
- Pass `-r` or `--resume` without an identifier to `ox` or `ox chat` to open the interactive `/resume` picker at startup without creating a new session. On `ox run`, `-r` / `--resume <id>` requires a session identifier.
- To inspect live sessions hosted by `ox daemon` and find a `<session-id>` for re-attachment, run [`ox daemon status`][cli-daemon] and attach with [`ox attach <session-id>`][cli-attach] or TUI `/resume` (see [Daemon]).

## Forking Sessions

Forking creates a new independent session from an existing parent session without modifying the parent or duplicating content-addressed blobs.

- Forking runs atomically, copying the parent's title, model, working directory, messages, and file snapshots up to the selected fork point:

  - **Session head**: Copies all messages in the parent session.
  - **Sequence number**: Copies messages through an inclusive message sequence position.
  - **Before compaction**: Copies messages through the target position and only compaction records strictly earlier than that boundary, leaving the forked session active at that epoch.
  - **User turn**: Resolves a zero-based user turn index and copies messages through that turn.

- **CLI forking**: Pass `--fork` (optionally with `-c` / `--continue`, `--session <id>`, or `-r` / `--resume <id>`) to `ox` or `ox run` to fork before starting the turn.

- **TUI forking**: Run `/fork` or `/fork <turn>` (with a 1-based turn number) to fork the active session in place and switch directly to the new fork.

- **Ephemeral sessions**: Forking is unavailable when no session database is attached.

## Compaction Epochs

Compaction boundaries partition a session's messages into chronological epochs without deleting earlier messages (see [Compaction]).

```mermaid
---
config:
  flowchart:
    nodeSpacing: 18
    rankSpacing: 18
    padding: 6
    wrappingWidth: 200
---
flowchart TD
  subgraph E1["Epoch 1"]
    M0["seq 0..=2"]
  end
  subgraph E2["Epoch 2"]
    direction TB
    C1["Compaction 1"] --> M3["seq 3..=4"]
  end
  subgraph Cur["Current"]
    direction TB
    C2["Compaction 2"] --> M5["seq 5..=6"]
  end
  subgraph Fork["Forked (seq 4)"]
    direction TB
    F0["Copied seq 0..=4"] --> F5["seq 5.."]
  end
  E1 --> E2
  E2 --> Cur
  E2 -. "/fork" .-> Fork
```

- `ox` derives 1-based epochs from compaction boundaries, producing a single `Current` epoch when no compaction has occurred or `[Epoch 1, ..., Epoch k, Current]` when compaction boundaries exist.

- Inspecting an epoch loads its raw messages in chronological order, as used by `ox sessions show <id> --full` and `--epoch <n>`.

- **Session tree ordering and archival**:

  - TUI `/resume` and CLI `ox sessions list` arrange sessions into a pre-order parent-child forest sorted by subtree recency, annotating compaction counts, promoting orphans, and guarding against cycles.
  - Archived state propagates from any archived ancestor to all descendants across listings, paging, and `/resume`.
  - Unarchiving a descendant requires unarchiving its archived ancestor first.

- When compaction persists a summary for a session, `ox` appends an `<archived-transcript>` pointer inside `<compaction-summary>`:

  ```xml
  <archived-transcript session="<id>" seq="<start>..=<end>" command="ox sessions show <id> --full" />
  ```

## Retention Pruning and Compaction

Session retention, orphan blob cleanup, and database compaction keep `sessions.db` consistent and bounded (see [`ox sessions`][cli-sessions] for CLI flags and live-session exclusion):

- **Transactional pruning**: Pruning evaluates filters inside a single transaction while holding exclusive lease coordination:

  - Live CLI, TUI, and ACP sessions are excluded, and stale lock files from crashed processes are cleaned up.
  - With `--archived-only`, effectively archived sessions (directly archived or descended from an archived ancestor) are eligible.
  - Deleting a pruned session removes its messages, compaction records, and file snapshots while preserving any surviving child forks as top-level sessions.
  - Dry runs open existing databases read-only without modifying data and report zero matches without creating a missing database.

- **Orphan blob garbage collection**: In the same transaction, `ox` removes stored attachment and snapshot blobs no longer referenced by any surviving session.

- **Database compaction**: `ox sessions vacuum` compacts `sessions.db` to reclaim freed pages and truncate its write-ahead log (`-wal`). `ox doctor` reports database and WAL sizes and warns only when a `-wal` sidecar exceeds 64 MiB.

[ACP]: ../extensions/acp.md
[cli-attach]: cli.md#ox-attach
[cli-daemon]: cli.md#ox-daemon
[cli-session-db]: cli.md#session-database-path
[cli-sessions]: cli.md#ox-sessions
[Commands]: ../tui/commands.md
[Compaction]: compaction.md
[Daemon]: daemon.md
[Mid-Stream Steering]: steering.md
