---
title: Sessions and Rewind
description: SQLite conversation persistence, schema migrations, and rewind primitives.
sidebar:
  order: 5
---

`ox` persists conversations in a local SQLite database and supports consistent [`/rewind`][Commands], `/fork`, and [`ox sessions`][cli-sessions] operations across the CLI, interactive TUI, [Daemon], and [ACP]. For mid-stream steering persistence, see [Mid-Stream Steering].

## SQLite Schema

When opening the session database, `ox` enables `PRAGMA journal_mode = WAL`, `PRAGMA foreign_keys = ON`, and a 5-second busy timeout, then applies idempotent migrations tracked by `PRAGMA user_version` (currently `2`).

### `sessions`

| Column              | Type      | Description                                                                                                                                        |
| ------------------- | --------- | -------------------------------------------------------------------------------------------------------------------------------------------------- |
| `id`                | `TEXT PK` | Unique session identifier                                                                                                                          |
| `title`             | `TEXT`    | Human-readable session title                                                                                                                       |
| `model`             | `TEXT`    | Model alias or identifier                                                                                                                          |
| `working_dir`       | `TEXT`    | Working directory where the session was opened                                                                                                     |
| `parent_session_id` | `TEXT`    | Parent session identifier when forked (`ON DELETE SET NULL`)                                                                                       |
| `forked_from_seq`   | `INTEGER` | Inclusive sequence number in the parent session at the fork point                                                                                  |
| `created_at`        | `INTEGER` | Creation timestamp in Unix epoch milliseconds                                                                                                      |
| `updated_at`        | `INTEGER` | Last modification timestamp in milliseconds                                                                                                        |
| `archived_at`       | `INTEGER` | Archival timestamp in Unix epoch milliseconds (`NULL` unless directly archived, and descendants inherit archived state from any archived ancestor) |
| `cost_micros`       | `INTEGER` | Cumulative estimated session cost in microdollars (`NULL` when unset)                                                                              |

Indexes on `sessions` back recency-ordered session listing, active / archived filtering, and child-session lookups:

- **Deferred row insertion**: New interactive sessions opened at startup, via `/clear`, or via `/archive` defer inserting a `sessions` row until the first turn is submitted, leaving no empty session row when exiting or switching via `/resume`.
- **Automatic titles**: On the first submitted text prompt, `ox` derives a whitespace-collapsed single-line title of up to 60 characters across interactive, `ox run`, and `ox acp` sessions.
- **Placeholder replacement**: In interactive sessions, follow-up text prompts replace blank, `"Untitled"`, or `"Interactive session"` placeholders while preserving custom titles and manual `/resume` renames.

### `messages`

| Column          | Type         | Description                                                                          |
| --------------- | ------------ | ------------------------------------------------------------------------------------ |
| `id`            | `INTEGER PK` | Auto-incrementing row identifier                                                     |
| `session_id`    | `TEXT`       | Owning session (`REFERENCES sessions(id) ON DELETE CASCADE`)                         |
| `seq`           | `INTEGER`    | Zero-based sequence number within the session                                        |
| `role`          | `TEXT`       | `"user"` or `"assistant"`                                                            |
| `content`       | `TEXT`       | JSON-encoded array of message content blocks                                         |
| `loaded_skills` | `TEXT`       | JSON-encoded array of host-tracked loaded [skill][Skills] names (defaults to `'[]'`) |
| `display`       | `TEXT`       | Optional JSON metadata for original prompts and background notifications             |
| `created_at`    | `INTEGER`    | Insertion timestamp in Unix epoch milliseconds                                       |

`UNIQUE (session_id, seq)` enforces a single ordered message per sequence slot within each session.

### `blobs`

| Column       | Type      | Description                                        |
| ------------ | --------- | -------------------------------------------------- |
| `sha256`     | `TEXT PK` | Lowercase hex SHA-256 digest of raw blob bytes     |
| `media_type` | `TEXT`    | MIME media type of the stored attachment or binary |
| `size_bytes` | `INTEGER` | Raw byte length of the stored blob                 |
| `data`       | `BLOB`    | Raw attachment or pre-edit file snapshot bytes     |
| `created_at` | `INTEGER` | Insertion timestamp in Unix epoch milliseconds     |

### `compactions`

| Column                | Type         | Description                                                                               |
| --------------------- | ------------ | ----------------------------------------------------------------------------------------- |
| `id`                  | `INTEGER PK` | Auto-incrementing row identifier                                                          |
| `session_id`          | `TEXT`       | Owning session (`REFERENCES sessions(id) ON DELETE CASCADE`)                              |
| `up_to_seq`           | `INTEGER`    | Inclusive sequence number of the last compacted message                                   |
| `summary`             | `TEXT`       | Plain Markdown compaction summary body                                                    |
| `trigger`             | `TEXT`       | Compaction trigger (`"auto"` or `"manual"`)                                               |
| `active_skills`       | `TEXT`       | JSON-encoded array of preserved on-demand skill names (defaults to `'[]'`)                |
| `archived_start_seq`  | `INTEGER`    | First inclusive sequence number covered by the archived transcript (`NULL` unset)         |
| `archived_end_seq`    | `INTEGER`    | Last inclusive sequence number covered by the archived transcript (`NULL` unset)          |
| `active_skills_block` | `TEXT`       | Pre-formatted `<active-skills>` XML block carried across compaction (`NULL` unset)        |
| `subagent_outputs`    | `TEXT`       | JSON-encoded array of preserved [subagent][Subagents] output objects (defaults to `'[]'`) |
| `modified_files`      | `TEXT`       | JSON-encoded array of modified file paths (defaults to `'[]'`)                            |
| `read_files`          | `TEXT`       | JSON-encoded array of read-only file paths (defaults to `'[]'`)                           |
| `created_at`          | `INTEGER`    | Insertion timestamp in Unix epoch milliseconds                                            |

An index on `compactions` backs loading the latest compaction record and listing session epochs in sequence order.

### `file_snapshots`

| Column            | Type         | Description                                                                   |
| ----------------- | ------------ | ----------------------------------------------------------------------------- |
| `id`              | `INTEGER PK` | Auto-incrementing row identifier                                              |
| `session_id`      | `TEXT`       | Owning session (`REFERENCES sessions(id) ON DELETE CASCADE`)                  |
| `turn_seq`        | `INTEGER`    | Assistant message sequence number containing `tool_call_id` (`NULL` unlinked) |
| `tool_call_id`    | `TEXT`       | Tool call identifier that produced the mutation                               |
| `path`            | `TEXT`       | Canonical path of the modified file on disk                                   |
| `existed`         | `INTEGER`    | `1` when the file existed before the edit, `0` when newly created             |
| `pre_blob_sha256` | `TEXT`       | SHA-256 digest of pre-edit bytes in `blobs` (`NULL` for new or oversized)     |
| `pre_size_bytes`  | `INTEGER`    | Pre-edit file size in bytes when the file existed                             |
| `pre_mode`        | `INTEGER`    | Pre-edit permission mode bits when the file existed                           |
| `oversized`       | `INTEGER`    | `1` when the pre-edit file exceeded the 10 MiB snapshot cap                   |
| `post_sha256`     | `TEXT`       | Lowercase hex SHA-256 digest of the committed post-edit file bytes            |
| `created_at`      | `INTEGER`    | Insertion timestamp in Unix epoch milliseconds                                |

Mutating `edit` and `write` calls record pre-edit bytes (up to 10 MiB) into `blobs` deduplicated by SHA-256 and link each `file_snapshots` row to its assistant message `turn_seq` when the turn is persisted. Indexes on `file_snapshots` back rewind planning, turn linkage, and orphan blob garbage collection.

## Sequence Ordering Invariants

- Every appended message runs in a single atomic SQLite transaction that updates `sessions.updated_at`, clears `sessions.archived_at` when the session was directly archived with no archived ancestor, assigns the next sequential `seq` starting from `0`, and inserts the row.
- Appending a turn's messages verifies the expected active prefix inside an immediate SQLite transaction and returns a conflict error if another process concurrently modified the session.
- Loading messages returns rows ordered by `seq ASC`.
- After a rewind deletes rows with `seq > target_seq`, the next appended message receives `target_seq + 1`, keeping `seq` contiguous from `0` for the surviving branch.

## Rewind Semantics

A message counts as a user turn only when its `role` is `"user"` and its `content` contains at least one non-tool-result block. In the TUI, `/rewind` and `/fork <turn>` use 1-based turn numbers starting from the first user turn after the latest compaction boundary, while `ox-core`'s `RewindTarget` and `ForkPoint` use zero-based turn indices. The summary itself has no turn number.

- **Atomic SQLite transaction**: Rewinding runs in a single atomic SQLite transaction that bumps `sessions.updated_at`, validates the session and target, deletes later message rows, prunes any superseded compaction records, and deletes superseded `file_snapshots` rows. Rewind targets can address:

  - **A message row ID**: Keeps the specified message and deletes later rows.
  - **After a zero-based user turn**: Keeps the indexed user turn and deletes later rows.
  - **Before a zero-based user turn**: Deletes the indexed user turn and all later rows.

- **Storage-first rewind**: `ox` rewinds the SQLite database before reloading active conversation history, so a storage error leaves in-memory history unchanged.

- **File restoration**: When restoring files during `/rewind`:

  - `ox` coalesces multiple edits per path, using the earliest snapshot as the restore target and the latest `post_sha256` for external drift detection.
  - Atomic restores and deletions run before the SQLite rewind.
  - Any `bash` commands in the rewound range are surfaced as not undone automatically.

- **Ephemeral sessions**: When no session database is attached, user-turn rewinds truncate in-memory history directly.

## Resuming and Continuing Sessions

- Pass `-c` or `--continue` to `ox`, `ox chat`, or `ox run` to resume the most recently updated active session.
- Pass `-r <id>`, `--resume <id>`, or `--session <id>` to resume a specific persisted session by identifier.
- Pass `-r` or `--resume` without an identifier to `ox` or `ox chat` to open the interactive `/resume` picker at startup without inserting a new `sessions` row. On `ox run`, `-r` / `--resume <id>` requires a session identifier.
- To inspect live sessions hosted by `ox daemon` and find a `<session-id>` for re-attachment, run [`ox daemon status`][cli-daemon] and attach with [`ox attach <session-id>`][cli-attach] or TUI `/resume` (see [Daemon]).

## Forking Sessions

Forking creates a new independent session from an existing parent session without modifying the parent or duplicating content-addressed blobs.

- Forking runs in a single atomic SQLite transaction that copies the parent's `title`, `model`, and `working_dir`, records `parent_session_id` and `forked_from_seq`, and copies messages and linked `file_snapshots` up to the selected fork point:

  - **Session head**: Copies all messages in the parent session.
  - **Sequence number**: Copies messages through an inclusive sequence number `up_to_seq`.
  - **Before compaction**: Copies messages through `up_to_seq` and only compaction records strictly earlier than `up_to_seq`, leaving the forked session active at that epoch.
  - **User turn**: Resolves a zero-based `ForkPoint` user turn index in `ox-core` and copies messages through that turn.

- **CLI forking**: Pass `--fork` (optionally with `-c` / `--continue`, `--session <id>`, or `-r` / `--resume <id>`) to `ox` or `ox run` to fork before starting the turn.

- **TUI forking**: Run `/fork` or `/fork <turn>` (with a 1-based turn number) to fork the active session in place and switch directly to the new fork.

- **Ephemeral sessions**: Forking is unavailable when no session database is attached.

## Compaction Epochs

Compaction records in the `compactions` table partition a session's messages into chronological epochs without deleting earlier messages (see [Compaction]).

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

- `ox` derives 1-based epochs from `compactions` and `messages`, producing a single `Current` epoch when no compaction records exist or `[Epoch 1, ..., Epoch k, Current]` when compaction boundaries exist.

- Inspecting an epoch loads raw messages in the inclusive sequence range `start_seq..=end_seq` ordered by `seq ASC`, as used by `ox sessions show <id> --full`.

- **Session tree ordering**: Session summaries track each session's persisted compaction count:

  - TUI `/resume` and CLI `ox sessions list` arrange sessions into a pre-order parent-child forest sorted by subtree recency (breaking ties by `id`), promoting orphans and guarding against cycles.
  - Archived state propagates from any archived ancestor to all descendants across listings, paging, and `/resume`.
  - Unarchiving a descendant requires unarchiving its archived ancestor first.

- When compaction persists a summary for a session, `ox` appends an `<archived-transcript>` pointer inside `<compaction-summary>`:

  ```xml
  <archived-transcript session="<id>" seq="<start>..=<end>" command="ox sessions show <id> --full" />
  ```

## Retention Pruning and Compaction

Session retention, orphan blob cleanup, and database compaction preserve referential integrity inside SQLite (see [`ox sessions`][cli-sessions] for CLI flags and live-session exclusion):

- **Transactional pruning**: Pruning evaluates filters inside a single SQLite transaction while holding exclusive lease coordination:

  - Live CLI, TUI, and ACP sessions are excluded, and stale lock files from crashed processes are cleaned up.
  - With `--archived-only`, effectively archived sessions (directly archived or descended from an archived ancestor) are eligible.
  - Deleting a pruned session cascades to its `messages`, `compactions`, and `file_snapshots` rows and sets `parent_session_id = NULL` on any surviving child forks.
  - Dry runs open existing databases read-only without modifying data and report zero matches without creating a missing database.

- **Orphan blob garbage collection**: In the same transaction, `ox` scans surviving `messages` for `blob_ref` attachments and surviving `file_snapshots` for `pre_blob_sha256` references, then deletes unreferenced rows from `blobs`.

- **SQLite compaction**: `ox sessions vacuum` runs `VACUUM` followed by `PRAGMA wal_checkpoint(TRUNCATE)` to reclaim freed pages and truncate the `-wal` sidecar. `ox doctor` reports database and WAL sizes and warns only when a `-wal` sidecar exceeds 64 MiB.

[ACP]: ../extensions/acp.md
[cli-attach]: cli.md#ox-attach
[cli-daemon]: cli.md#ox-daemon
[cli-sessions]: cli.md#ox-sessions
[Commands]: ../tui/commands.md
[Compaction]: compaction.md
[Daemon]: daemon.md
[Mid-Stream Steering]: steering.md
[Skills]: ../extensions/skills.md
[Subagents]: ../extensions/subagents.md
