---
title: Sessions and Rewind
description: SQLite conversation persistence, schema migrations, and rewind primitives.
---

`ox-core` persists conversations in a SQLite database managed by `SessionStore` and exposes frontend-agnostic rewind primitives on `Agent`. For mid-stream steering persistence, see [Mid-Stream Steering](steering.md).

## SQLite Schema

`SessionStore::open` enables `PRAGMA journal_mode = WAL`, `PRAGMA foreign_keys = ON`, and a 5-second busy timeout, then applies idempotent migrations tracked by `PRAGMA user_version` (currently `1`).

```mermaid
erDiagram
  sessions ||--o{ messages : "contains (CASCADE)"
  sessions ||--o{ compactions : "epochs (CASCADE)"
  sessions |o--o{ sessions : "forks (SET NULL)"

  sessions {
    TEXT id PK "Unique session ID"
    TEXT title "Human-readable title"
    TEXT model "Model alias or ID"
    TEXT working_dir "Opening working directory"
    TEXT parent_session_id FK "Parent session when forked"
    INTEGER forked_from_seq "Inclusive parent seq at fork"
    INTEGER created_at "Unix epoch ms"
    INTEGER updated_at "Unix epoch ms"
  }

  messages {
    INTEGER id PK "Auto-increment row ID"
    TEXT session_id FK "Owning session"
    INTEGER seq UK "Zero-based per-session seq"
    TEXT role "user or assistant"
    TEXT content "JSON ContentBlock array"
    INTEGER created_at "Unix epoch ms"
  }

  compactions {
    INTEGER id PK "Auto-increment row ID"
    TEXT session_id FK "Owning session"
    INTEGER up_to_seq "Inclusive last compacted seq"
    TEXT summary "Persisted compaction summary"
    TEXT trigger "auto or manual"
    INTEGER created_at "Unix epoch ms"
  }

  blobs {
    TEXT sha256 PK "Lowercase hex SHA-256 digest"
    TEXT media_type "MIME media type"
    INTEGER size_bytes "Raw byte length"
    BLOB data "Raw attachment bytes"
    INTEGER created_at "Unix epoch ms"
  }
```

Key constraints and indexes:

- `messages` enforces `UNIQUE (session_id, seq)` for one ordered message per sequence slot.
- `idx_sessions_updated_at` indexes `sessions (updated_at DESC, id ASC)` for `SessionStore::list_sessions`.
- `idx_compactions_session_seq` indexes `compactions (session_id, up_to_seq DESC, id DESC)` for loading the latest compaction record and listing session epochs.
- `blobs` stores content-addressed attachment payloads referenced by SHA-256 digest across sessions and forks without duplication.

## Sequence Ordering Invariants

- Every `append_message` call runs in a single `TransactionBehavior::Immediate` transaction that updates `sessions.updated_at`, computes `COALESCE(MAX(seq), -1) + 1`, and inserts the row.
- `load_messages` returns rows ordered by `seq ASC`.
- After a rewind deletes rows with `seq > target_seq`, the next `append_message` assigns `target_seq + 1`, keeping `seq` contiguous from `0` for the surviving branch.

## Rewind Semantics

`is_user_turn(&Message)` returns `true` only when `role == Role::User` and `content` contains at least one non-`ContentBlock::ToolResult` block. Tool-result feedback messages are therefore excluded when indexing user turns.

- `SessionStore::rewind` runs in a single `TransactionBehavior::Immediate` transaction: it bumps `sessions.updated_at`, verifies the session (`SessionError::NotFound`), resolves `RewindTarget` (`Message(id)` with `SessionError::MessageNotFound`, or `AfterUserTurn(idx)` / `BeforeUserTurn(idx)` with `SessionError::InvalidRewindTarget`), deletes subsequent rows (and the target row for `BeforeUserTurn`), prunes superseded compactions, and returns the deleted row count.
- `Agent::rewind` rewinds the attached `SessionStore` before reloading `Agent::history`, providing strong exception safety so a storage error leaves in-memory history unchanged. When no `SessionStore` is attached, it truncates `Agent::history` directly for user-turn targets.

## Forking Sessions

Forking creates a new independent session from an existing parent session without modifying the parent or duplicating content-addressed blobs.

- `SessionStore::fork_session` runs in a single `TransactionBehavior::Immediate` transaction, copies the parent's `title`, `model`, and `working_dir`, records `parent_session_id` and `forked_from_seq`, copies messages through `ForkPoint` (`Head`, `Seq(up_to_seq)`, or `UserTurn(user_turn_index)` resolved via `is_user_turn`), and returns the newly created `SessionRecord`.
- `Agent::fork_session` forks the attached session and switches the active session identifier to the new fork, returning `Ok(None)` when no `SessionStore` is attached.
- From the CLI, pass `--fork` (optionally with `--session <id>`) to `ox` or `ox run` to fork before starting the turn. In the interactive TUI, run `/fork` or `/fork <turn>` to fork the active session in place.

## Compaction Epochs

Compaction records in the `compactions` table partition a session's messages into chronological epochs without deleting earlier messages.

- `SessionStore::list_session_epochs` derives 1-based `SessionEpoch` entries from `compactions` and `messages`, returning a single current epoch when no compaction records exist or `[Epoch 1, ..., Epoch k, Current]` when compaction boundaries exist.

- `SessionStore::load_epoch_messages` loads raw messages in the inclusive sequence range `start_seq..=end_seq` ordered by `seq ASC`.

- `SessionSummary::compaction_count` reports the number of persisted compaction records for each session in `SessionStore::list_session_summaries`.

- When compaction persists a summary for a session, `ox-core` appends an `<archived-transcript>` pointer inside `<compaction-summary>`, which `parse_compaction_summary` extracts into a `CompactionSummaryView`:

  ```xml
  <archived-transcript session="<id>" seq="<start>..=<end>" command="ox sessions show <id> --full" />
  ```
