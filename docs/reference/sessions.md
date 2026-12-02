# Sessions, Rewind, and Mid-Stream Steering

`ox-core` persists conversations in a SQLite database managed by `SessionStore` and exposes frontend-agnostic rewind and mid-stream steering primitives on `Agent`.

## SQLite Schema

`SessionStore::open` enables `PRAGMA journal_mode = WAL`, `PRAGMA foreign_keys = ON`, and a 5-second busy timeout, then applies idempotent migrations tracked by `PRAGMA user_version` (currently `1`).

### `sessions`

| Column        | Type      | Description                                    |
| ------------- | --------- | ---------------------------------------------- |
| `id`          | `TEXT PK` | Unique session identifier                      |
| `title`       | `TEXT`    | Human-readable session title                   |
| `model`       | `TEXT`    | Model alias or identifier                      |
| `working_dir` | `TEXT`    | Working directory where the session was opened |
| `created_at`  | `INTEGER` | Creation timestamp in Unix epoch milliseconds  |
| `updated_at`  | `INTEGER` | Last modification timestamp in milliseconds    |

An index `idx_sessions_updated_at ON sessions (updated_at DESC, id ASC)` backs `SessionStore::list_sessions`.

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

## Sequence Ordering Invariants

- Every `append_message` call runs in a single `TransactionBehavior::Immediate` transaction that updates `sessions.updated_at`, computes `COALESCE(MAX(seq), -1) + 1`, and inserts the row.
- `load_messages` returns rows ordered by `seq ASC`.
- After a rewind deletes rows with `seq > target_seq`, the next `append_message` assigns `target_seq + 1`, keeping `seq` contiguous from `0` for the surviving branch.

## Rewind Semantics

`is_user_turn(&Message)` returns `true` only when `role == Role::User` and `content` contains at least one non-`ContentBlock::ToolResult` block. Tool-result feedback messages are therefore excluded when indexing user turns.

- `SessionStore::rewind_to_message(session_id, message_id)` runs in a single `TransactionBehavior::Immediate` transaction: it bumps `sessions.updated_at`, verifies the session (`SessionError::NotFound`) and target message (`SessionError::MessageNotFound`), deletes all rows with `seq > target_seq`, and returns the deleted row count.
- `SessionStore::rewind_to_user_turn(session_id, user_turn_index)` runs in a single `TransactionBehavior::Immediate` transaction: it bumps `sessions.updated_at`, verifies the session, resolves the zero-based human user turn (`SessionError::InvalidRewindTarget` when out of bounds), deletes all rows with `seq > target_seq`, and returns the deleted row count.
- `Agent::rewind_to_user_message(user_turn_index)` rewinds the attached `SessionStore` before truncating `Agent::history`, providing strong exception safety so a storage error leaves in-memory history unchanged. When no `SessionStore` is attached, it truncates `Agent::history` directly.

## Mid-Stream Steering Persistence

Frontends create a connected channel with `steering_channel() -> (SteeringSender, SteeringReceiver)` and pass the receiver to `Agent::run_with_steering`. Queued blank or whitespace-only strings are ignored.

`Agent` drains queued steering messages at two points in the loop:

1. **Tool-loop boundary**: immediately after appending tool results to the conversation.
2. **Pre-completion check**: when the model returns no tool calls and `turns < config.max_turns`, causing the loop to continue for another turn instead of finishing.

For each injected steering message, `Agent`:

1. Persists `Message::user(&content)` to the attached `SessionStore` (if configured via `Agent::with_session`) before emitting the event.
2. Appends the message to the active conversation history.
3. Emits `AgentEvent::SteeringInjected { content }`.
