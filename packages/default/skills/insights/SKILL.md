---
name: insights
description: >-
  Analyze local ox sessions incrementally to surface friction patterns,
  working habits, and concrete AGENTS.md or memory suggestions.
activation: on-demand
user-invocable: true
---

# Insights

Analyze local `ox` sessions incrementally using the bundled deterministic helper script and produce self-contained HTML and Markdown reports under `$XDG_CACHE_HOME/ox/insights/`.

Locate the bundled helper script at `$XDG_DATA_HOME/ox/packages/default/skills/insights/scripts/insights.py`, at `share/ox/packages/default/skills/insights/scripts/insights.py` beside the `ox` binary, or under the corresponding `scripts/insights.py` path when this skill is overridden in a user or project skill root. Refer to the insights skill directory (the parent of `scripts/`) as `<skill-dir>` below. Keep all generated artifacts private (`0700` directory, `0600` files) and never read or include `config.toml`, API keys, or raw secrets.

## Workflow

1. **Run deterministic preflight.**

   Run the helper script to inspect `sessions.db` (and `stats.db` when present) in read-only mode, filter out trivial sessions (`user_turns < 2`) and child or subagent sessions (`parent_session_id IS NOT NULL`), compute deterministic metrics, and emit compact redacted transcripts for uncached sessions only:

   ```bash
   python3 <skill-dir>/scripts/insights.py preflight
   ```

   Pass optional filters when requested by the user:

   - `--days <N>`: limit analysis to sessions updated in the last `N` days
   - `--project <path>`: limit analysis to sessions whose working directory matches `<path>` or a subdirectory of it
   - `--cache-dir <dir>`: override the default cache directory (`${XDG_CACHE_HOME:-~/.cache}/ox/insights`)

   If `metrics.eligible_sessions` is `0`, inform the user and stop. If `uncached_sessions` is empty, skip step 2 and proceed directly to step 3.

2. **Extract structured facets for uncached sessions.**

   For each session in `uncached_sessions`, analyze its redacted compact transcript and write a facet file to `<cache-dir>/facets/<session_id>.json` with `0600` permissions (ensuring `<cache-dir>/facets/` has `0700` permissions). When `invoke_subagent` is available, delegate small batches to the user's configured `mini` or fast profile to keep main-context usage low. Otherwise process the uncached sessions inline in small batches.

   Each facet JSON file must follow this schema:

   ```json
   {
     "schema_version": 1,
     "session_id": "<session_id>",
     "session_updated_at": 1700000000000,
     "model_used": "<primary model>",
     "goal_categories": ["bug_fix", "refactor"],
     "outcome": "achieved",
     "friction_counts": {
       "tool_error": 2,
       "wrong_approach": 1
     },
     "friction_examples": [
       "Short concrete description tied to this session"
     ],
     "repeated_user_instructions": [
       "Instruction or preference the user had to restate"
     ],
     "user_satisfaction": "satisfied"
   }
   ```

   Use these allowed values for enum fields:

   - `outcome`: `achieved`, `partially_achieved`, `abandoned`, or `unclear`
   - `user_satisfaction`: `satisfied`, `neutral`, `frustrated`, or `unclear`

   Preserve `session_id` and `session_updated_at` verbatim from `preflight` so subsequent runs hit the cache until a session changes.

3. **Aggregate, synthesize, and render the report.**

   Run `aggregate` with the same filter flags used in step 1 to merge deterministic metrics and all valid cached facet files into one compact JSON summary:

   ```bash
   python3 <skill-dir>/scripts/insights.py aggregate --output <cache-dir>/aggregate.json
   ```

   Read `<cache-dir>/aggregate.json` and synthesize a narrative JSON object covering these sections:

   - `project_areas_and_outcomes`: Project Areas & Outcomes
   - `interaction_style`: Interaction Style & Collaboration Patterns
   - `what_works_well`: What Works Well
   - `friction_analysis`: Friction Analysis with concrete session examples
   - `suggested_additions`: Suggested `AGENTS.md` / Memory Additions
   - `underused_features`: Underused `ox` Features

   Format the narrative JSON with a `summary` string and an `items` list of concise bullet strings (or `{ "title": "...", "detail": "..." }` objects) for each section:

   ```json
   {
     "project_areas_and_outcomes": {
       "summary": "...",
       "items": ["..."]
     },
     "interaction_style": {
       "summary": "...",
       "items": ["..."]
     },
     "what_works_well": {
       "summary": "...",
       "items": ["..."]
     },
     "friction_analysis": {
       "summary": "...",
       "items": ["..."]
     },
     "suggested_additions": {
       "summary": "...",
       "items": ["..."]
     },
     "underused_features": {
       "summary": "...",
       "items": ["..."]
     }
   }
   ```

   Write the narrative JSON to `<cache-dir>/narrative.json` (`0600`) and render both `report.html` and `report.md` (passing `--cache-dir <cache-dir>` when overridden in step 1):

   ```bash
   python3 <skill-dir>/scripts/insights.py render \
     --aggregate <cache-dir>/aggregate.json \
     --narrative <cache-dir>/narrative.json \
     --cache-dir <cache-dir>
   ```

   Finally, share a concise terminal summary of the top findings and print the output paths for `report.html` and `report.md`.
