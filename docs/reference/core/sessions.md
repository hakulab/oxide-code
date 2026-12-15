---
title: Sessions and Rewind
description: SQLite conversation persistence, schema migrations, and rewind primitives.
sidebar:
  order: 5
---

`ox-core` persists conversations in a SQLite database managed by `SessionStore` and exposes frontend-agnostic rewind primitives on `Agent`. For mid-stream steering persistence, see [Mid-Stream Steering].

## SQLite Schema

`SessionStore::open` enables `PRAGMA journal_mode = WAL`, `PRAGMA foreign_keys = ON`, and a 5-second busy timeout, then applies idempotent migrations tracked by `PRAGMA user_version` (currently `1`).

### `sessions`

| Column              | Type      | Description                                                       |
| ------------------- | --------- | ----------------------------------------------------------------- |
| `id`                | `TEXT PK` | Unique session identifier                                         |
| `title`             | `TEXT`    | Human-readable session title                                      |
| `model`             | `TEXT`    | Model alias or identifier                                         |
| `working_dir`       | `TEXT`    | Working directory where the session was opened                    |
| `parent_session_id` | `TEXT`    | Parent session identifier when forked (`ON DELETE SET NULL`)      |
| `forked_from_seq`   | `INTEGER` | Inclusive sequence number in the parent session at the fork point |
| `created_at`        | `INTEGER` | Creation timestamp in Unix epoch milliseconds                     |
| `updated_at`        | `INTEGER` | Last modification timestamp in milliseconds                       |

Indexes `idx_sessions_updated_at ON sessions (updated_at DESC, id ASC)` and `idx_sessions_parent_id ON sessions (parent_session_id, updated_at DESC, id ASC)` back `SessionStore::list_sessions` and child-session lookups.

### `messages`

| Column       | Type         | Description                                                  |
| ------------ | ------------ | ------------------------------------------------------------ |
| `id`         | `INTEGER PK` | Auto-incrementing row identifier                             |
| `session_id` | `TEXT`       | Owning session (`REFERENCES sessions(id) ON DELETE CASCADE`) |
| `seq`        | `INTEGER`    | Zero-based sequence number within the session                |
| `role`       | `TEXT`       | `"user"` or `"assistant"`                                    |
| `content`    | `TEXT`       | JSON-encoded `Vec<ContentBlock>`                             |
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

An index `idx_compactions_session_seq ON compactions (session_id, up_to_seq DESC, id DESC)` backs loading the latest compaction record and listing session epochs.

## Sequence Ordering Invariants

- Every `append_message` call runs in a single `TransactionBehavior::Immediate` transaction that updates `sessions.updated_at`, computes `COALESCE(MAX(seq), -1) + 1`, and inserts the row.
- `load_messages` returns rows ordered by `seq ASC`.
- After a rewind deletes rows with `seq > target_seq`, the next `append_message` assigns `target_seq + 1`, keeping `seq` contiguous from `0` for the surviving branch.

## Rewind Semantics

`is_user_turn(&Message)` returns `true` only when `role == Role::User` and `content` contains at least one non-`ContentBlock::ToolResult` block. Tool-result feedback messages are therefore excluded when indexing user turns.

- `SessionStore::rewind` runs in a single `TransactionBehavior::Immediate` transaction: it bumps `sessions.updated_at`, verifies the session (`SessionError::NotFound`), resolves `RewindTarget`, deletes subsequent rows (and the target row for `BeforeUserTurn`), prunes superseded compactions, and returns the deleted row count:

  - `Message(id)`: Resolves by message row ID (`SessionError::MessageNotFound` if missing).
  - `AfterUserTurn(idx)`: Keeps the indexed user turn and deletes later rows (`SessionError::InvalidRewindTarget` if out of range).
  - `BeforeUserTurn(idx)`: Deletes the indexed user turn and all later rows (`SessionError::InvalidRewindTarget` if out of range).

- `Agent::rewind` rewinds the attached `SessionStore` before reloading `Agent::history`, providing strong exception safety so a storage error leaves in-memory history unchanged. When no `SessionStore` is attached, it truncates `Agent::history` directly for user-turn targets.

## Forking Sessions

Forking creates a new independent session from an existing parent session without modifying the parent or duplicating content-addressed blobs.

- `SessionStore::fork_session` runs in a single `TransactionBehavior::Immediate` transaction, copies the parent's `title`, `model`, and `working_dir`, records `parent_session_id` and `forked_from_seq`, copies messages through `ForkPoint`, and returns the newly created `SessionRecord`:

  - `Head`: Copies all messages in the parent session.
  - `Seq(up_to_seq)`: Copies messages through the inclusive sequence number `up_to_seq`.
  - `BeforeCompaction(up_to_seq)`: Copies messages through `up_to_seq` and only compactions strictly earlier than `up_to_seq`, leaving the forked session active at that epoch.
  - `UserTurn(user_turn_index)`: Resolves the zero-based user turn via `is_user_turn` and copies messages through that turn.

- `Agent::fork_session` forks the attached session and switches the active session identifier to the new fork, returning `Ok(None)` when no `SessionStore` is attached.

- From the CLI, pass `--fork` (optionally with `--session <id>`) to `ox` or `ox run` to fork before starting the turn. In the interactive TUI, run `/fork` or `/fork <turn>` to fork the active session in place.

## Compaction Epochs

Compaction records in the `compactions` table partition a session's messages into chronological epochs without deleting earlier messages.

```mermaid
flowchart TD
  subgraph E1["Epoch 1"]
    direction LR
    M0["seq 0..=2"]
  end
  subgraph E2["Epoch 2"]
    direction LR
    C1["Compaction 1"] --> M3["seq 3..=4"]
  end
  subgraph Cur["Current"]
    direction LR
    C2["Compaction 2"] --> M5["seq 5..=6"]
  end
  subgraph Fork["Forked Session (forked_from_seq 4)"]
    direction LR
    F0["Copied seq 0..=4"] --> F5["seq 5.."]
  end
  E1 --> E2
  E2 --> Cur
  E2 -. "/fork" .-> Fork
```

- `SessionStore::list_session_epochs` derives 1-based `SessionEpoch` entries from `compactions` and `messages`, returning a single current epoch when no compaction records exist or `[Epoch 1, ..., Epoch k, Current]` when compaction boundaries exist.

- `SessionStore::load_epoch_messages` loads raw messages in the inclusive sequence range `start_seq..=end_seq` ordered by `seq ASC`.

- `SessionSummary::compaction_count` reports the number of persisted compaction records for each session in `SessionStore::list_session_summaries`.

- `build_session_tree` arranges flat `SessionSummary` slices into a pre-order parent-child forest (`SessionTreeNode`) sorted by subtree recency (`subtree_updated_at DESC, id ASC`), promoting orphans and guarding against cycles for both TUI `/resume` and CLI `ox sessions list`.

- When compaction persists a summary for a session, `ox-core` appends an `<archived-transcript>` pointer inside `<compaction-summary>`, which `parse_compaction_summary` extracts into a `CompactionSummaryView`:

  ```xml
  <archived-transcript session="<id>" seq="<start>..=<end>" command="ox sessions show <id> --full" />
  ```

[Mid-Stream Steering]: steering.md
