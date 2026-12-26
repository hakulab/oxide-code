#!/usr/bin/env python3
"""Unit tests for the bundled /insights deterministic helper script."""

from __future__ import annotations

import json
import os
from pathlib import Path
import sqlite3
import stat
import sys
import tempfile
import unittest

sys.path.insert(0, str(Path(__file__).resolve().parent))
import insights

SESSIONS_V2_DDL = """
CREATE TABLE sessions (
    id TEXT PRIMARY KEY,
    title TEXT NOT NULL,
    model TEXT NOT NULL,
    working_dir TEXT NOT NULL,
    parent_session_id TEXT REFERENCES sessions(id) ON DELETE SET NULL,
    forked_from_seq INTEGER,
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL,
    archived_at INTEGER,
    cost_micros INTEGER
);
CREATE TABLE messages (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    session_id TEXT NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
    seq INTEGER NOT NULL,
    role TEXT NOT NULL,
    content TEXT NOT NULL,
    loaded_skills TEXT NOT NULL DEFAULT '[]',
    display TEXT,
    created_at INTEGER NOT NULL,
    UNIQUE (session_id, seq)
);
CREATE TABLE compactions (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    session_id TEXT NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
    up_to_seq INTEGER NOT NULL,
    summary TEXT NOT NULL,
    trigger TEXT NOT NULL,
    active_skills TEXT NOT NULL DEFAULT '[]',
    archived_start_seq INTEGER,
    archived_end_seq INTEGER,
    active_skills_block TEXT,
    subagent_outputs TEXT NOT NULL DEFAULT '[]',
    modified_files TEXT NOT NULL DEFAULT '[]',
    read_files TEXT NOT NULL DEFAULT '[]',
    created_at INTEGER NOT NULL
);
PRAGMA user_version = 2;
"""

STATS_V2_DDL = """
CREATE TABLE usage_events (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    ts_ms INTEGER NOT NULL,
    session_id TEXT,
    provider TEXT NOT NULL,
    model TEXT NOT NULL,
    input_tokens INTEGER NOT NULL DEFAULT 0,
    output_tokens INTEGER NOT NULL DEFAULT 0,
    cache_read_tokens INTEGER NOT NULL DEFAULT 0,
    cache_write_tokens INTEGER NOT NULL DEFAULT 0,
    reasoning_tokens INTEGER NOT NULL DEFAULT 0,
    cost_micros INTEGER,
    duration_ms INTEGER,
    ttft_ms INTEGER,
    is_error INTEGER NOT NULL DEFAULT 0,
    project_root TEXT,
    is_subagent INTEGER NOT NULL DEFAULT 0,
    agent_profile TEXT
);
CREATE TABLE tool_events (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    ts_ms INTEGER NOT NULL,
    session_id TEXT,
    tool_name TEXT NOT NULL,
    is_error INTEGER NOT NULL DEFAULT 0,
    duration_ms INTEGER,
    output_bytes INTEGER
);
PRAGMA user_version = 2;
"""


def _text(value: str) -> str:
    return json.dumps([{"type": "text", "text": value}])


def _tool_call(call_id: str, name: str, arguments: dict[str, object]) -> str:
    return json.dumps([{"type": "tool_call", "id": call_id, "name": name, "arguments": arguments}])


def _tool_result(call_id: str, content: str, is_error: bool = False) -> str:
    return json.dumps(
        [{"type": "tool_result", "call_id": call_id, "content": content, "is_error": is_error}]
    )


class InsightsHelperTest(unittest.TestCase):
    def setUp(self) -> None:
        self._tmp = tempfile.TemporaryDirectory()
        self.root = Path(self._tmp.name)
        self.sessions_db = self.root / "sessions.db"
        self.stats_db = self.root / "stats.db"
        self.cache_dir = self.root / "cache" / "insights"
        self.project_a = self.root / "repo-a"
        self.project_b = self.root / "repo-b"
        self.project_a.mkdir()
        self.project_b.mkdir()
        self.now_ms = 1_750_000_000_000
        self._seed_databases()

    def tearDown(self) -> None:
        self._tmp.cleanup()

    def _seed_databases(self) -> None:
        home_dir = str(Path.home())
        conn = sqlite3.connect(self.sessions_db)
        conn.executescript(SESSIONS_V2_DDL)

        # Eligible session s1 (overlaps with s2).
        s1_start = self.now_ms - 3_600_000
        s1_end = self.now_ms - 1_800_000
        conn.execute(
            """
            INSERT INTO sessions (id, title, model, working_dir, parent_session_id,
                                  created_at, updated_at, cost_micros)
            VALUES (?, ?, ?, ?, NULL, ?, ?, ?)
            """,
            (
                "s1",
                f"Fix auth in {home_dir}/work/app",
                "claude-sonnet",
                str(self.project_a),
                s1_start,
                s1_end,
                250_000,
            ),
        )
        conn.executemany(
            """
            INSERT INTO messages (session_id, seq, role, content, loaded_skills, display, created_at)
            VALUES (?, ?, ?, ?, ?, ?, ?)
            """,
            [
                (
                    "s1",
                    0,
                    "user",
                    _text(
                        f"Check {home_dir}/secret.txt with Authorization: Bearer supersecret123456 "
                        "and sk-ant-abcdefghijklmnop123456 and ghp_abcdefghijklmnopqrstuvwxyz1234 "
                        "and api_key=my_very_secret_key_999"
                    ),
                    '["rust"]',
                    None,
                    s1_start,
                ),
                (
                    "s1",
                    1,
                    "assistant",
                    _tool_call("c1", "bash", {"cmd": "cargo test"}),
                    "[]",
                    None,
                    s1_start + 5_000,
                ),
                (
                    "s1",
                    2,
                    "user",
                    _tool_result("c1", "E" * 1000, is_error=True),
                    "[]",
                    None,
                    s1_start + 10_000,
                ),
                (
                    "s1",
                    3,
                    "assistant",
                    _text("I found the failing assertion and patched it."),
                    "[]",
                    None,
                    s1_start + 20_000,
                ),
                (
                    "s1",
                    4,
                    "user",
                    _text("Run cargo clippy as well."),
                    "[]",
                    None,
                    s1_end - 10_000,
                ),
                (
                    "s1",
                    5,
                    "assistant",
                    _text("Clippy passed with zero warnings."),
                    "[]",
                    None,
                    s1_end,
                ),
            ],
        )
        conn.execute(
            """
            INSERT INTO compactions (session_id, up_to_seq, summary, trigger, created_at)
            VALUES ('s1', 3, 'Compacted early turns.', 'auto', ?)
            """,
            (s1_start + 30_000,),
        )

        # Eligible session s2 (overlaps with s1, different project, older than 10 days? No, recent).
        s2_start = self.now_ms - 2_700_000
        s2_end = self.now_ms - 900_000
        conn.execute(
            """
            INSERT INTO sessions (id, title, model, working_dir, parent_session_id,
                                  created_at, updated_at, cost_micros)
            VALUES ('s2', 'Refactor parser', 'gpt-5', ?, NULL, ?, ?, NULL)
            """,
            (str(self.project_b), s2_start, s2_end),
        )
        conn.executemany(
            """
            INSERT INTO messages (session_id, seq, role, content, loaded_skills, display, created_at)
            VALUES (?, ?, ?, ?, '[]', NULL, ?)
            """,
            [
                ("s2", 0, "user", _text("Refactor the parser module."), s2_start),
                ("s2", 1, "assistant", _text("Splitting into submodules."), s2_start + 5_000),
                ("s2", 2, "user", _text("Keep tests passing."), s2_end - 5_000),
                ("s2", 3, "assistant", _text("All tests pass."), s2_end),
            ],
        )

        # Trivial session s_trivial: 1 user prompt + 2 tool_result user carriers -> user_turns == 1.
        conn.execute(
            """
            INSERT INTO sessions (id, title, model, working_dir, parent_session_id,
                                  created_at, updated_at, cost_micros)
            VALUES ('s_trivial', 'Quick ping', 'claude-sonnet', ?, NULL, ?, ?, 1000)
            """,
            (str(self.project_a), self.now_ms - 500_000, self.now_ms - 400_000),
        )
        conn.executemany(
            """
            INSERT INTO messages (session_id, seq, role, content, loaded_skills, display, created_at)
            VALUES (?, ?, ?, ?, '[]', NULL, ?)
            """,
            [
                ("s_trivial", 0, "user", _text("Check status"), self.now_ms - 500_000),
                (
                    "s_trivial",
                    1,
                    "assistant",
                    _tool_call("c_t1", "bash", {"cmd": "git status"}),
                    self.now_ms - 490_000,
                ),
                (
                    "s_trivial",
                    2,
                    "user",
                    _tool_result("c_t1", "clean"),
                    self.now_ms - 480_000,
                ),
                (
                    "s_trivial",
                    3,
                    "assistant",
                    _text("Working tree is clean."),
                    self.now_ms - 400_000,
                ),
            ],
        )

        # Subagent/child session s_child: must be excluded even with >= 2 user turns.
        conn.execute(
            """
            INSERT INTO sessions (id, title, model, working_dir, parent_session_id,
                                  created_at, updated_at, cost_micros)
            VALUES ('s_child', 'Subagent worker', 'claude-haiku', ?, 's1', ?, ?, 5000)
            """,
            (str(self.project_a), s1_start + 1_000, s1_end - 1_000),
        )
        conn.executemany(
            """
            INSERT INTO messages (session_id, seq, role, content, loaded_skills, display, created_at)
            VALUES (?, ?, ?, ?, '[]', NULL, ?)
            """,
            [
                ("s_child", 0, "user", _text("Task 1"), s1_start + 1_000),
                ("s_child", 1, "user", _text("Task 2"), s1_start + 2_000),
            ],
        )

        # Old eligible session s_old (45 days ago) to test --days filtering.
        old_ts = self.now_ms - 45 * insights.MS_PER_DAY
        conn.execute(
            """
            INSERT INTO sessions (id, title, model, working_dir, parent_session_id,
                                  created_at, updated_at, cost_micros)
            VALUES ('s_old', 'Old work', 'claude-sonnet', ?, NULL, ?, ?, 100_000)
            """,
            (str(self.project_a), old_ts - 60_000, old_ts),
        )
        conn.executemany(
            """
            INSERT INTO messages (session_id, seq, role, content, loaded_skills, display, created_at)
            VALUES (?, ?, ?, ?, '[]', NULL, ?)
            """,
            [
                ("s_old", 0, "user", _text("First prompt"), old_ts - 60_000),
                ("s_old", 1, "user", _text("Second prompt"), old_ts),
            ],
        )
        conn.commit()
        conn.close()

        stats_conn = sqlite3.connect(self.stats_db)
        stats_conn.executescript(STATS_V2_DDL)
        stats_conn.executemany(
            """
            INSERT INTO usage_events (
                ts_ms, session_id, provider, model, input_tokens, output_tokens,
                cost_micros, duration_ms, ttft_ms, is_error
            )
            VALUES (?, ?, 'openai', ?, 1000, 300, ?, ?, ?, 0)
            """,
            [
                (s1_start + 1000, "s1", "claude-sonnet", 100_000, 1200, 300),
                (s2_start + 1000, "s2", "gpt-5", 150_000, 2400, 600),
                (s2_end - 1000, "s2", "gpt-5", 200_000, 3600, 900),
            ],
        )
        stats_conn.commit()
        stats_conn.close()

    def _write_facet(self, filename: str, payload: object) -> Path:
        facets_dir = self.cache_dir / "facets"
        facets_dir.mkdir(parents=True, exist_ok=True)
        target = facets_dir / filename
        if isinstance(payload, str):
            target.write_text(payload, encoding="utf-8")
        else:
            target.write_text(json.dumps(payload), encoding="utf-8")
        return target

    def test_preflight_filters_trivial_subagent_and_computes_metrics(self) -> None:
        result = insights.run_preflight(
            sessions_db=self.sessions_db,
            stats_db=self.stats_db,
            cache_dir=self.cache_dir,
            days=7,
            now_ms=self.now_ms,
        )

        metrics = result["metrics"]
        self.assertTrue(result["stats_available"])
        self.assertEqual(metrics["total_sessions_scanned"], 4)
        self.assertEqual(metrics["excluded_subagent_sessions"], 1)
        self.assertEqual(metrics["excluded_trivial_sessions"], 1)
        self.assertEqual(metrics["eligible_sessions"], 2)
        self.assertEqual(metrics["cached_sessions"], 0)
        self.assertEqual(metrics["uncached_sessions"], 2)
        self.assertEqual(metrics["total_user_turns"], 4)
        self.assertEqual(metrics["total_tool_calls"], 1)
        self.assertEqual(metrics["total_tool_errors"], 1)
        self.assertEqual(metrics["tool_error_rate_pct"], 100.0)
        self.assertEqual(metrics["total_compactions"], 1)
        self.assertEqual(metrics["multi_session_overlap"]["overlapping_pairs"], 1)
        self.assertEqual(metrics["multi_session_overlap"]["max_concurrent_sessions"], 2)
        # s1 has 250_000 from sessions.cost_micros; s2 inherits 350_000 from stats.db.
        self.assertAlmostEqual(metrics["cost_distribution"]["total_cost_usd"], 0.6, places=4)
        self.assertEqual(metrics["latency_distribution"]["duration_samples"], 3)
        self.assertEqual(metrics["latency_distribution"]["p50_duration_ms"], 2400.0)
        self.assertEqual(metrics["skills_used"], {"rust": 1})

        # Verify project filter isolates repo-a.
        proj_result = insights.run_preflight(
            sessions_db=self.sessions_db,
            stats_db=self.stats_db,
            cache_dir=self.cache_dir,
            days=7,
            project=str(self.project_a),
            now_ms=self.now_ms,
        )
        self.assertEqual(proj_result["metrics"]["eligible_sessions"], 1)
        self.assertEqual(proj_result["uncached_sessions"][0]["session_id"], "s1")

    def test_preflight_redacts_home_and_secrets_and_truncates_tool_output(self) -> None:
        result = insights.run_preflight(
            sessions_db=self.sessions_db,
            stats_db=self.stats_db,
            cache_dir=self.cache_dir,
            days=7,
            now_ms=self.now_ms,
        )
        s1 = next(s for s in result["uncached_sessions"] if s["session_id"] == "s1")
        home_dir = str(Path.home())

        self.assertNotIn(home_dir, s1["title"])
        self.assertIn("~/work/app", s1["title"])
        self.assertNotIn(home_dir, s1["transcript"])
        self.assertNotIn("supersecret123456", s1["transcript"])
        self.assertNotIn("sk-ant-abcdefghijklmnop123456", s1["transcript"])
        self.assertNotIn("ghp_abcdefghijklmnopqrstuvwxyz1234", s1["transcript"])
        self.assertNotIn("my_very_secret_key_999", s1["transcript"])
        self.assertIn("[REDACTED]", s1["transcript"])
        # Large tool error output (1000 chars) must be truncated.
        self.assertNotIn("E" * 600, s1["transcript"])
        self.assertIn("...", s1["transcript"])

    def test_cache_hit_and_invalidation_on_updated_at_bump(self) -> None:
        first = insights.run_preflight(
            sessions_db=self.sessions_db,
            stats_db=self.stats_db,
            cache_dir=self.cache_dir,
            days=7,
            now_ms=self.now_ms,
        )
        s1 = next(s for s in first["uncached_sessions"] if s["session_id"] == "s1")

        self._write_facet(
            "s1.json",
            {
                "schema_version": 1,
                "session_id": "s1",
                "session_updated_at": s1["session_updated_at"],
                "model_used": "claude-sonnet",
                "goal_categories": ["bug_fix"],
                "outcome": "achieved",
                "friction_counts": {"tool_error": 1},
                "friction_examples": ["cargo test failed before patch"],
                "repeated_user_instructions": ["Run clippy before finishing"],
                "user_satisfaction": "satisfied",
            },
        )

        # Second preflight hits cache for s1.
        second = insights.run_preflight(
            sessions_db=self.sessions_db,
            stats_db=self.stats_db,
            cache_dir=self.cache_dir,
            days=7,
            now_ms=self.now_ms,
        )
        self.assertEqual(second["metrics"]["cached_sessions"], 1)
        self.assertEqual([s["session_id"] for s in second["uncached_sessions"]], ["s2"])

        # Bump updated_at for s1 in sessions.db -> cache invalidates.
        conn = sqlite3.connect(self.sessions_db)
        conn.execute("UPDATE sessions SET updated_at = updated_at + 1000 WHERE id = 's1'")
        conn.commit()
        conn.close()

        third = insights.run_preflight(
            sessions_db=self.sessions_db,
            stats_db=self.stats_db,
            cache_dir=self.cache_dir,
            days=7,
            now_ms=self.now_ms,
        )
        self.assertEqual(third["metrics"]["cached_sessions"], 0)
        self.assertEqual(sorted(s["session_id"] for s in third["uncached_sessions"]), ["s1", "s2"])

    def test_aggregate_merges_facets_and_handles_stale_and_malformed_files(self) -> None:
        pre = insights.run_preflight(
            sessions_db=self.sessions_db,
            stats_db=self.stats_db,
            cache_dir=self.cache_dir,
            days=7,
            now_ms=self.now_ms,
        )
        by_id = {s["session_id"]: s for s in pre["uncached_sessions"]}

        self._write_facet(
            "s1.json",
            {
                "schema_version": 1,
                "session_id": "s1",
                "session_updated_at": by_id["s1"]["session_updated_at"],
                "model_used": "claude-sonnet",
                "goal_categories": ["bug_fix", "testing"],
                "outcome": "achieved",
                "friction_counts": {"tool_error": 2, "wrong_approach": 1},
                "friction_examples": ["Test runner failed twice"],
                "repeated_user_instructions": ["Always run clippy"],
                "user_satisfaction": "satisfied",
            },
        )
        # Stale facet for s2 (mismatched session_updated_at).
        self._write_facet(
            "s2.json",
            {
                "schema_version": 1,
                "session_id": "s2",
                "session_updated_at": by_id["s2"]["session_updated_at"] - 5000,
                "model_used": "gpt-5",
                "goal_categories": ["refactor"],
                "outcome": "achieved",
                "friction_counts": {},
                "friction_examples": [],
                "repeated_user_instructions": [],
                "user_satisfaction": "neutral",
            },
        )
        # Malformed JSON file.
        self._write_facet("broken.json", "{not valid json")

        agg = insights.run_aggregate(
            sessions_db=self.sessions_db,
            stats_db=self.stats_db,
            cache_dir=self.cache_dir,
            days=7,
            now_ms=self.now_ms,
        )
        self.assertEqual(agg["facet_coverage"]["valid_facets"], 1)
        self.assertEqual(agg["facet_coverage"]["missing_facets"], 1)
        self.assertEqual(agg["facet_coverage"]["stale_facets"], 1)
        self.assertEqual(agg["facet_coverage"]["malformed_facets"], 1)
        self.assertEqual(agg["facets"]["outcomes"], {"achieved": 1})
        self.assertEqual(agg["facets"]["friction_counts"], {"tool_error": 2, "wrong_approach": 1})
        self.assertEqual(agg["facets"]["goal_categories"], {"bug_fix": 1, "testing": 1})
        self.assertEqual(len(agg["facets"]["friction_examples"]), 1)
        self.assertEqual(len(agg["facets"]["repeated_user_instructions"]), 1)

    def test_render_writes_private_self_contained_html_and_markdown(self) -> None:
        agg = insights.run_aggregate(
            sessions_db=self.sessions_db,
            stats_db=self.stats_db,
            cache_dir=self.cache_dir,
            days=7,
            now_ms=self.now_ms,
        )
        narrative = {
            "project_areas_and_outcomes": {
                "summary": "Focused on auth fixes & parser refactors <verified>.",
                "items": [{"title": "repo-a", "detail": "Resolved auth regression."}],
            },
            "interaction_style": {"summary": "Short iterative turns.", "items": []},
            "what_works_well": {"summary": "Fast test feedback loops.", "items": []},
            "friction_analysis": {
                "summary": "Tool errors clustered around cargo test.",
                "items": ["s1: clippy requested manually"],
            },
            "suggested_additions": {
                "summary": "Add verification rules to AGENTS.md.",
                "items": ["Run cargo clippy before finishing."],
            },
            "underused_features": {
                "summary": "Subagents and skills were rarely used.",
                "items": ["Delegate multi-file scans to subagents."],
            },
        }

        rendered = insights.run_render(
            aggregate=agg,
            narrative=narrative,
            cache_dir=self.cache_dir,
        )
        html_path = Path(rendered["html_path"])
        md_path = Path(rendered["md_path"])

        self.assertTrue(html_path.is_file())
        self.assertTrue(md_path.is_file())
        self.assertEqual(stat.S_IMODE(os.stat(self.cache_dir).st_mode), 0o700)
        self.assertEqual(stat.S_IMODE(os.stat(html_path).st_mode), 0o600)
        self.assertEqual(stat.S_IMODE(os.stat(md_path).st_mode), 0o600)

        html_body = html_path.read_text(encoding="utf-8")
        md_body = md_path.read_text(encoding="utf-8")

        # Self-contained HTML must have zero external http/https resource links.
        self.assertNotIn("http://", html_body)
        self.assertNotIn("https://", html_body)
        self.assertIn("Sarasa Gothic", html_body)
        self.assertIn("Maple Mono", html_body)
        # Dynamic text must be HTML-escaped.
        self.assertIn("&lt;verified&gt;", html_body)
        self.assertIn("Suggested AGENTS.md / Memory Additions", html_body)
        self.assertIn("## Suggested AGENTS.md / Memory Additions", md_body)


if __name__ == "__main__":
    unittest.main()
