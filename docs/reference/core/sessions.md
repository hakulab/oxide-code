---
title: Sessions and Rewind
description: SQLite conversation persistence, schema migrations, and rewind primitives.
sidebar:
  order: 5
---

`ox` persists conversations in a local SQLite database and supports consistent `/rewind`, `/fork`, and `ox sessions` operations across the CLI, interactive TUI, and ACP. For mid-stream steering persistence, see [Mid-Stream Steering].

## SQLite Schema

When opening the session database, `ox` enables `PRAGMA journal_mode = WAL`, `PRAGMA foreign_keys = ON`, and a 5-second busy timeout, then applies idempotent migrations tracked by `PRAGMA user_version` (currently `1`).

### `sessions`

| Column              | Type      | Description                                                        |
| ------------------- | --------- | ------------------------------------------------------------------ |
| `id`                | `TEXT PK` | Unique session identifier                                          |
| `title`             | `TEXT`    | Human-readable session title                                       |
| `model`             | `TEXT`    | Model alias or identifier                                          |
| `working_dir`       | `TEXT`    | Working directory where the session was opened                     |
| `parent_session_id` | `TEXT`    | Parent session identifier when forked (`ON DELETE SET NULL`)       |
| `forked_from_seq`   | `INTEGER` | Inclusive sequence number in the parent session at the fork point  |
| `created_at`        | `INTEGER` | Creation timestamp in Unix epoch milliseconds                      |
| `updated_at`        | `INTEGER` | Last modification timestamp in milliseconds                        |
| `archived_at`       | `INTEGER` | Archival timestamp in Unix epoch milliseconds (`NULL` when active) |

Indexes on `sessions` back recency-ordered session listing, active / archived filtering, and child-session lookups.

### `messages`

| Column       | Type         | Description                                                  |
| ------------ | ------------ | ------------------------------------------------------------ |
| `id`         | `INTEGER PK` | Auto-incrementing row identifier                             |
| `session_id` | `TEXT`       | Owning session (`REFERENCES sessions(id) ON DELETE CASCADE`) |
| `seq`        | `INTEGER`    | Zero-based sequence number within the session                |
| `role`       | `TEXT`       | `"user"` or `"assistant"`                                    |
| `content`    | `TEXT`       | JSON-encoded array of message content blocks                 |
| `created_at` | `INTEGER`    | Insertion timestamp in Unix epoch milliseconds               |

`UNIQUE (session_id, seq)` enforces a single ordered message per sequence slot within each session.

### `blobs`

| Column       | Type      | Description                                    |
| ------------ | --------- | ---------------------------------------------- |
| `sha256`     | `TEXT PK` | Lowercase hex SHA-256 digest of raw blob bytes |
| `media_type` | `TEXT`    | MIME media type of the stored attachment       |
| `size_bytes` | `INTEGER` | Raw byte length of the stored attachment       |
| `data`       | `BLOB`    | Raw attachment bytes                           |
| `created_at` | `INTEGER` | Insertion timestamp in Unix epoch milliseconds |

### `compactions`

| Column       | Type         | Description                                                  |
| ------------ | ------------ | ------------------------------------------------------------ |
| `id`         | `INTEGER PK` | Auto-incrementing row identifier                             |
| `session_id` | `TEXT`       | Owning session (`REFERENCES sessions(id) ON DELETE CASCADE`) |
| `up_to_seq`  | `INTEGER`    | Inclusive sequence number of the last compacted message      |
| `summary`    | `TEXT`       | Persisted `<compaction-summary>` payload                     |
| `trigger`    | `TEXT`       | Compaction trigger (`"auto"` or `"manual"`)                  |
| `created_at` | `INTEGER`    | Insertion timestamp in Unix epoch milliseconds               |

An index on `compactions` backs loading the latest compaction record and listing session epochs in sequence order.

## Sequence Ordering Invariants

- Every appended message runs in a single atomic SQLite transaction that updates `sessions.updated_at`, clears `sessions.archived_at` if the session was archived, assigns the next sequential `seq` starting from `0`, and inserts the row.
- Appending a turn's messages verifies the expected active prefix inside an immediate SQLite transaction and returns a conflict error if another process concurrently modified the session.
- Loading messages returns rows ordered by `seq ASC`.
- After a rewind deletes rows with `seq > target_seq`, the next appended message receives `target_seq + 1`, keeping `seq` contiguous from `0` for the surviving branch.

## Rewind Semantics

A message counts as a user turn only when its `role` is `"user"` and its `content` contains at least one non-tool-result block. In the TUI, `/rewind` and `/fork <turn>` count from the first user turn after the latest compaction boundary. The summary itself has no turn number.

- Rewinding runs in a single atomic SQLite transaction that bumps `sessions.updated_at`, validates the session and target, deletes later message rows, and prunes any superseded compaction records. Rewind targets can address:

  - **A message row ID**: Keeps the specified message and deletes later rows.
  - **After a zero-based user turn**: Keeps the indexed user turn and deletes later rows.
  - **Before a zero-based user turn**: Deletes the indexed user turn and all later rows.

- `ox` rewinds the SQLite database before reloading active conversation history, so a storage error leaves in-memory history unchanged. In ephemeral sessions with no attached database, user-turn rewinds truncate in-memory history directly.

## Forking Sessions

Forking creates a new independent session from an existing parent session without modifying the parent or duplicating content-addressed attachment blobs.

- Forking runs in a single atomic SQLite transaction that copies the parent's `title`, `model`, and `working_dir`, records `parent_session_id` and `forked_from_seq`, and copies messages up to the selected fork point:

  - **Session head**: Copies all messages in the parent session.
  - **Sequence number**: Copies messages through an inclusive sequence number `up_to_seq`.
  - **Before compaction**: Copies messages through `up_to_seq` and only compaction records strictly earlier than `up_to_seq`, leaving the forked session active at that epoch.
  - **User turn**: Resolves a zero-based user turn and copies messages through that turn.

- From the CLI, pass `--fork` (optionally with `--session <id>`) to `ox` or `ox run` to fork before starting the turn. In the interactive TUI, run `/fork` or `/fork <turn>` to fork the active session in place and switch directly to the new fork. When no session database is attached, forking is unavailable.

## Compaction Epochs

Compaction records in the `compactions` table partition a session's messages into chronological epochs without deleting earlier messages.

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

- Session summaries track each session's persisted compaction count. Both TUI `/resume` and CLI `ox sessions list` arrange sessions into a pre-order parent-child forest sorted by subtree recency with ties broken by `id`, promoting orphans and guarding against cycles.

- When compaction persists a summary for a session, `ox` appends an `<archived-transcript>` pointer inside `<compaction-summary>`:

  ```xml
  <archived-transcript session="<id>" seq="<start>..=<end>" command="ox sessions show <id> --full" />
  ```

## Retention Pruning and Compaction

Session retention, orphan blob cleanup, and database compaction preserve referential integrity inside SQLite (see [`ox sessions`][cli-sessions] for CLI flags and live-session exclusion):

- **Transactional pruning**: Pruning evaluates filters inside a single SQLite transaction while holding exclusive lease coordination so live CLI, TUI, and ACP sessions are excluded and stale lock files from crashed processes are cleaned up. Deleting a pruned session cascades to its `messages` and `compactions` rows and sets `parent_session_id = NULL` on any surviving child forks. Dry runs open the database read-only and report zero matches when the database does not exist, without creating or modifying any files.
- **Orphan blob garbage collection**: In the same transaction, `ox` scans surviving `messages` for `blob_ref` attachments and deletes unreferenced rows from `blobs`.
- **SQLite compaction**: `ox sessions vacuum` runs `VACUUM` followed by `PRAGMA wal_checkpoint(TRUNCATE)` to reclaim freed pages and truncate the `-wal` sidecar. `ox doctor` reports database and WAL sizes and warns only when a `-wal` sidecar exceeds 64 MiB.

[cli-sessions]: cli.md#ox-sessions
[Mid-Stream Steering]: steering.md
