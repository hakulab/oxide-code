---
name: insights
description: >-
  Analyze local ox sessions incrementally to surface friction patterns,
  working habits, and concrete AGENTS.md or memory suggestions.
activation: on-demand
user-invocable: true
---

# Insights

Analyze local `ox` sessions to surface recurring friction patterns, working habits, underused features, and concrete `AGENTS.md` or memory additions.

## Data Sources

Always open local SQLite databases in read-only mode (`?mode=ro`) and never mutate them. Check table and column presence with `sqlite_master` and `PRAGMA table_info` before querying optional columns so older schemas degrade cleanly.

### Default Paths

| Source        | Default Path                                      | Notes                                  |
| ------------- | ------------------------------------------------- | -------------------------------------- |
| `sessions.db` | `${XDG_DATA_HOME:-~/.local/share}/ox/sessions.db` | Read-only (`?mode=ro`)                 |
| `stats.db`    | `${XDG_STATE_HOME:-~/.local/state}/ox/stats.db`   | Optional, overridden by `$OX_STATS_DB` |
| Cache dir     | `${XDG_CACHE_HOME:-~/.cache}/ox/insights/`        | Optional (`0700` dir, `0600` files)    |

### Schema Overview

| Database      | Table          | Key Columns                                                                                                               |
| ------------- | -------------- | ------------------------------------------------------------------------------------------------------------------------- |
| `sessions.db` | `sessions`     | `id`, `title`, `model`, `working_dir`, `parent_session_id`, `created_at`, `updated_at` (epoch ms), optional `cost_micros` |
| `sessions.db` | `messages`     | `session_id`, `seq`, `role`, `content`, optional `loaded_skills`, optional `display`                                      |
| `sessions.db` | `compactions`  | `session_id` (optional table)                                                                                             |
| `stats.db`    | `usage_events` | `session_id`, `cost_micros`, `duration_ms`, `ttft_ms` (optional table)                                                    |

## Workflow

### 1. Inspect Eligible Sessions

Run a short ad-hoc `sqlite3` or `python3` read-only query to gather session metadata, summary counts (turns, tool calls and errors, compactions, loaded skills, models, projects, cost, and latency), and compact transcripts.

Apply these filtering and extraction rules:

- Exclude child and subagent sessions where `parent_session_id IS NOT NULL`.
- Exclude trivial sessions with fewer than 2 user prompt turns, ignoring tool-result messages and background or subagent notifications.
- Respect any date-range filter (via `updated_at`) or project-directory filter (`working_dir` equal to or under the target path) requested by the user.
- Prefer `display.content` over raw `messages.content` whenever `display.kind` is `"user_prompt"` and `display.content` is non-empty, so skill-expanded boilerplate does not hide the user's actual request.

If no eligible sessions match, inform the user and stop.

### 2. Analyze Incrementally

Optionally cache per-session summaries under the cache directory (`0700` directory, `0600` files) keyed by `session_id` and `updated_at` so repeated runs skip unchanged sessions. When `invoke_subagent` is available, delegate small batches of uncached sessions to a fast profile to keep main-context usage low.

For each session, record:

- Goal categories and completion outcome.
- Recurring tool errors, workflow friction, and concrete session examples.
- Repeated user instructions or preferences.
- Effective collaboration habits.

### 3. Report and Apply

Present a concise, structured Markdown report directly in the conversation covering:

- **Project Areas & Outcomes**: active repositories, models, session volume, and completion outcomes.
- **Interaction Patterns**: turn cadence, delegation habits, and practices that work well.
- **Friction Points**: recurring tool errors, repeated instructions, and bottlenecks backed by concrete session examples.
- **Underused `ox` Features**: built-in capabilities (skills, subagents, compaction, hooks, or plugins) that address observed friction.
- **Suggested `AGENTS.md` / Memory Additions**: concrete, copy-ready rules or memory entries tied to observed patterns.

Offer to apply approved `AGENTS.md` or memory edits directly, and optionally write `report.md` (`0600`) under the cache directory if the user wants a copy on disk.
