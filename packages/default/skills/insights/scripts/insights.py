#!/usr/bin/env python3
"""Deterministic local session analysis and report renderer for the /insights skill."""

from __future__ import annotations

import argparse
from collections import Counter
from datetime import datetime, timezone
import html
import json
import math
import os
from pathlib import Path
import re
import sqlite3
import sys
import tempfile
from typing import Any, TypeVar
from urllib.parse import quote

SCHEMA_VERSION = 1
MS_PER_DAY = 86_400_000
MIN_USER_TURNS = 2
SQLITE_IN_CHUNK_SIZE = 500

MAX_USER_TEXT_CHARS = 1200
MAX_ASSISTANT_TEXT_CHARS = 800
MAX_TOOL_ARGS_CHARS = 240
MAX_TOOL_RESULT_CHARS = 300
MAX_TOOL_ERROR_CHARS = 500
MAX_TRANSCRIPT_CHARS = 12_000

REPORT_CSS_PATH = Path(__file__).with_name("report.css")

NARRATIVE_SECTIONS: tuple[tuple[str, str], ...] = (
    ("project_areas_and_outcomes", "Project Areas & Outcomes"),
    ("interaction_style", "Interaction Style & Collaboration Patterns"),
    ("what_works_well", "What Works Well"),
    ("friction_analysis", "Friction Analysis"),
    ("suggested_additions", "Suggested AGENTS.md / Memory Additions"),
    ("underused_features", "Underused ox Features"),
)

# Secret redaction patterns ordered from most specific to generic key-value pairs.
_SECRET_PATTERNS: tuple[tuple[re.Pattern[str], str], ...] = (
    # HTTP Authorization bearer or basic credentials.
    (
        re.compile(r"(?i)\b(Bearer|Basic)\s+[A-Za-z0-9._\-+/=]{8,}"),
        r"\1 [REDACTED]",
    ),
    # OpenAI and Anthropic style secret keys.
    (
        re.compile(r"\bsk-(?:ant-|proj-)?[A-Za-z0-9_-]{16,}\b"),
        "[REDACTED]",
    ),
    # GitHub personal access tokens and fine-grained PATs.
    (
        # cspell:disable-next-line
        re.compile(r"\b(?:gh[pousr]_[A-Za-z0-9]{20,}|github_pat_[A-Za-z0-9_]{20,})\b"),
        "[REDACTED]",
    ),
    # Slack API tokens.
    (
        # cspell:disable-next-line
        re.compile(r"\bxox[baprs]-[A-Za-z0-9-]{10,}\b"),
        "[REDACTED]",
    ),
    # Google API keys and AWS access key IDs.
    (
        # cspell:disable-next-line
        re.compile(r"\b(?:AIza[0-9A-Za-z_-]{20,}|AKIA[0-9A-Z]{16})\b"),
        "[REDACTED]",
    ),
    # Generic secret assignments, env vars (OPENAI_API_KEY=...), and JSON fields.
    (
        re.compile(
            r"(?i)(['\"]?)(?<![A-Za-z0-9_-])([A-Za-z0-9_-]*(?:api[_-]?key|(?:access|auth|api|refresh|session)"
            r"[_-]?token|secret[_-]?key|client[_-]?secret|password))\1\s*([:=])\s*"
            r"(['\"]?)([A-Za-z0-9._\-+/=]{12,})\4"
        ),
        r"\1\2\1\3\4[REDACTED]\4",
    ),
)

T = TypeVar("T")


def main(argv: list[str] | None = None) -> int:
    parser = build_parser()
    args = parser.parse_args(argv)

    if args.command in ("preflight", "aggregate"):
        handler = run_preflight if args.command == "preflight" else run_aggregate
        payload = handler(
            sessions_db=resolve_sessions_db(args.sessions_db),
            stats_db=resolve_stats_db(args.stats_db),
            cache_dir=resolve_cache_dir(args.cache_dir),
            days=args.days,
            project=args.project,
        )
        emit_json(payload, args.output)
        return 0

    if args.command == "render":
        aggregate = load_json_file(Path(args.aggregate))
        narrative = load_narrative_json(args.narrative)
        result = run_render(
            aggregate=aggregate,
            narrative=narrative,
            cache_dir=resolve_cache_dir(args.cache_dir),
        )
        emit_json(result, None)
        return 0

    parser.error(f"unknown command: {args.command}")
    return 2


def build_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(
        prog="insights.py",
        description="Deterministic local session analysis helper for the /insights skill.",
    )
    subparsers = parser.add_subparsers(dest="command", required=True)

    for name, help_text in (
        ("preflight", "Scan sessions.db and emit metrics plus uncached transcripts."),
        ("aggregate", "Merge deterministic metrics and valid cached facets."),
    ):
        sub = subparsers.add_parser(name, help=help_text)
        sub.add_argument(
            "--days",
            type=int,
            default=None,
            help="Limit analysis to sessions updated within the last N days.",
        )
        sub.add_argument(
            "--project",
            type=str,
            default=None,
            help="Filter sessions to this project directory or its subdirectories.",
        )
        sub.add_argument(
            "--cache-dir",
            type=str,
            default=None,
            help="Override cache directory (default: $XDG_CACHE_HOME/ox/insights).",
        )
        sub.add_argument(
            "--sessions-db",
            type=str,
            default=None,
            help="Override sessions.db path (default: $OX_SESSION_DB or XDG data path).",
        )
        sub.add_argument(
            "--stats-db",
            type=str,
            default=None,
            help="Override stats.db path (default: $OX_STATS_DB or XDG state path).",
        )
        sub.add_argument(
            "--output",
            type=str,
            default=None,
            help="Write JSON output to this file instead of stdout.",
        )

    render_parser = subparsers.add_parser(
        "render",
        help="Render self-contained HTML and Markdown reports from aggregate and narrative JSON.",
    )
    render_parser.add_argument(
        "--aggregate",
        type=str,
        required=True,
        help="Path to the JSON output produced by the aggregate subcommand.",
    )
    render_parser.add_argument(
        "--narrative",
        type=str,
        default="-",
        help="Path to synthesized narrative JSON, or '-' to read from stdin.",
    )
    render_parser.add_argument(
        "--cache-dir",
        type=str,
        default=None,
        help="Output directory for report.html and report.md.",
    )
    return parser


def run_preflight(
    *,
    sessions_db: Path,
    stats_db: Path,
    cache_dir: Path,
    days: int | None = None,
    project: str | None = None,
    now_ms: int | None = None,
) -> dict[str, Any]:
    """Scan local databases, compute deterministic metrics, and emit uncached transcripts."""
    corpus = _prepare_corpus(
        sessions_db=sessions_db,
        stats_db=stats_db,
        cache_dir=cache_dir,
        days=days,
        project=project,
        now_ms=now_ms,
        include_transcripts=True,
    )
    home_prefixes = corpus["home_prefixes"]
    valid_facets_by_id = corpus["valid_by_id"]

    uncached_sessions: list[dict[str, Any]] = []
    for session in corpus["scan"]["sessions"]:
        if session["session_id"] in valid_facets_by_id:
            continue
        uncached_sessions.append(
            {
                "session_id": session["session_id"],
                "session_updated_at": session["updated_at"],
                "title": session["title"],
                "model": session["model"],
                "working_dir": session["working_dir"],
                "created_at": session["created_at"],
                "duration_ms": session["duration_ms"],
                "user_turns": session["user_turns"],
                "assistant_turns": session["assistant_turns"],
                "tool_calls": session["tool_calls"],
                "tool_errors": session["tool_errors"],
                "compactions": session["compactions"],
                "skills_loaded": session["skills_loaded"],
                "transcript": session["transcript"],
            }
        )

    return {
        **corpus["base_payload"],
        "cache_dir": redact_text(str(cache_dir), home_prefixes),
        "facets_dir": redact_text(str(corpus["facets_dir"]), home_prefixes),
        "uncached_sessions": uncached_sessions,
    }


def run_aggregate(
    *,
    sessions_db: Path,
    stats_db: Path,
    cache_dir: Path,
    days: int | None = None,
    project: str | None = None,
    now_ms: int | None = None,
) -> dict[str, Any]:
    """Merge deterministic metrics with all valid cached facet JSON files."""
    corpus = _prepare_corpus(
        sessions_db=sessions_db,
        stats_db=stats_db,
        cache_dir=cache_dir,
        days=days,
        project=project,
        now_ms=now_ms,
        include_transcripts=False,
    )
    valid_by_id = corpus["valid_by_id"]
    sessions_by_id = corpus["sessions_by_id"]
    valid_facets = [
        valid_by_id[s["session_id"]]
        for s in corpus["scan"]["sessions"]
        if s["session_id"] in valid_by_id
    ]
    missing_facets = len(sessions_by_id) - len(valid_by_id)
    facets_summary = summarize_facets(valid_facets, sessions_by_id, corpus["home_prefixes"])

    return {
        **corpus["base_payload"],
        "facet_coverage": {
            "valid_facets": len(valid_facets),
            "missing_facets": missing_facets,
            "stale_facets": corpus["stale_facets"],
            "malformed_facets": corpus["malformed_facets"],
        },
        "facets": facets_summary,
    }


def _prepare_corpus(
    *,
    sessions_db: Path,
    stats_db: Path,
    cache_dir: Path,
    days: int | None,
    project: str | None,
    now_ms: int | None,
    include_transcripts: bool,
) -> dict[str, Any]:
    now = now_ms if now_ms is not None else current_time_ms()
    home_prefixes = collect_home_prefixes()
    facets_dir = cache_dir / "facets"

    scan = scan_sessions(
        sessions_db=sessions_db,
        stats_db=stats_db,
        days=days,
        project=project,
        now_ms=now,
        home_prefixes=home_prefixes,
        include_transcripts=include_transcripts,
    )

    sessions_by_id = {s["session_id"]: s for s in scan["sessions"]}
    valid_by_id, stale_facets, malformed_facets = load_session_facets(facets_dir, sessions_by_id)
    cached_sessions = len(valid_by_id)
    uncached_sessions = len(sessions_by_id) - cached_sessions
    metrics = build_corpus_metrics(
        scan=scan,
        cached_sessions=cached_sessions,
        uncached_sessions=uncached_sessions,
    )
    return {
        "home_prefixes": home_prefixes,
        "facets_dir": facets_dir,
        "scan": scan,
        "sessions_by_id": sessions_by_id,
        "valid_by_id": valid_by_id,
        "stale_facets": stale_facets,
        "malformed_facets": malformed_facets,
        "base_payload": {
            "schema_version": SCHEMA_VERSION,
            "generated_at_ms": now,
            "filters": {
                "days": days,
                "project": redact_text(project, home_prefixes) if project else None,
            },
            "stats_available": scan["stats_available"],
            "metrics": metrics,
        },
    }


def run_render(
    *,
    aggregate: dict[str, Any],
    narrative: dict[str, Any],
    cache_dir: Path,
) -> dict[str, str]:
    """Render self-contained report.html and report.md into cache_dir with private modes."""
    ensure_private_dir(cache_dir)
    html_text = render_html_report(aggregate, narrative)
    md_text = render_markdown_report(aggregate, narrative)

    html_path = cache_dir / "report.html"
    md_path = cache_dir / "report.md"
    write_private_file(html_path, html_text)
    write_private_file(md_path, md_text)

    return {
        "html_path": str(html_path),
        "md_path": str(md_path),
    }


# ------------------------------------------------------------------------------
# Session Scanning
# ------------------------------------------------------------------------------


def scan_sessions(
    *,
    sessions_db: Path,
    stats_db: Path,
    days: int | None,
    project: str | None,
    now_ms: int,
    home_prefixes: list[str],
    include_transcripts: bool,
) -> dict[str, Any]:
    if not sessions_db.is_file():
        raise FileNotFoundError(f"sessions database not found: {sessions_db}")

    cutoff_ms = now_ms - days * MS_PER_DAY if days is not None else None
    project_filter = Path(project).expanduser().resolve() if project else None

    conn = connect_readonly(sessions_db)
    try:
        session_cols = table_columns(conn, "sessions")
        message_cols = table_columns(conn, "messages")
        has_compactions = has_table(conn, "compactions")

        cost_expr = "cost_micros" if "cost_micros" in session_cols else "NULL AS cost_micros"
        loaded_skills_expr = (
            "loaded_skills" if "loaded_skills" in message_cols else "'[]' AS loaded_skills"
        )
        display_expr = "display" if "display" in message_cols else "NULL AS display"

        rows = conn.execute(
            f"""
            SELECT id, title, model, working_dir, parent_session_id,
                   created_at, updated_at, {cost_expr}
            FROM sessions
            ORDER BY updated_at DESC, id ASC
            """
        ).fetchall()

        compaction_counts: Counter[str] = Counter()
        if has_compactions:
            for sid, cnt in conn.execute(
                "SELECT session_id, COUNT(*) FROM compactions GROUP BY session_id"
            ):
                compaction_counts[sid] = int(cnt)

        total_scanned = 0
        excluded_subagents = 0
        excluded_trivial = 0
        eligible: list[dict[str, Any]] = []

        for row in rows:
            sid = row["id"]
            updated_at = int(row["updated_at"])
            created_at = int(row["created_at"])

            if cutoff_ms is not None and updated_at < cutoff_ms:
                continue

            if project_filter is not None and not matches_project(
                row["working_dir"], project_filter
            ):
                continue

            total_scanned += 1
            if row["parent_session_id"] is not None:
                excluded_subagents += 1
                continue

            msg_rows = conn.execute(
                f"""
                SELECT role, content, {loaded_skills_expr}, {display_expr}
                FROM messages
                WHERE session_id = ?
                ORDER BY seq ASC
                """,
                (sid,),
            ).fetchall()

            parsed = analyze_messages(
                msg_rows,
                home_prefixes=home_prefixes,
                include_transcript=include_transcripts,
            )

            if parsed["user_turns"] < MIN_USER_TURNS:
                excluded_trivial += 1
                continue

            duration_ms = max(0, updated_at - created_at)
            cost_micros = int(row["cost_micros"]) if row["cost_micros"] is not None else None
            eligible.append(
                {
                    "session_id": sid,
                    "title": redact_text(str(row["title"]), home_prefixes),
                    "model": str(row["model"]),
                    "working_dir": redact_text(str(row["working_dir"]), home_prefixes),
                    "created_at": created_at,
                    "updated_at": updated_at,
                    "duration_ms": duration_ms,
                    "cost_micros": cost_micros,
                    "user_turns": parsed["user_turns"],
                    "assistant_turns": parsed["assistant_turns"],
                    "tool_calls": parsed["tool_calls"],
                    "tool_errors": parsed["tool_errors"],
                    "tools_used": parsed["tools_used"],
                    "tool_errors_by_name": parsed["tool_errors_by_name"],
                    "compactions": compaction_counts.get(sid, 0),
                    "skills_loaded": sorted(parsed["skills_loaded"]),
                    "transcript": parsed["transcript"] if include_transcripts else None,
                }
            )
    finally:
        conn.close()

    stats_data = load_stats_for_sessions(stats_db, {s["session_id"] for s in eligible})
    for session in eligible:
        sid = session["session_id"]
        stats_cost = stats_data["cost_by_session"].get(sid)
        if session["cost_micros"] is None and stats_cost is not None:
            session["cost_micros"] = stats_cost

    return {
        "total_scanned": total_scanned,
        "excluded_subagents": excluded_subagents,
        "excluded_trivial": excluded_trivial,
        "sessions": eligible,
        "stats_available": stats_data["available"],
        "turn_durations_ms": stats_data["turn_durations_ms"],
        "turn_ttft_ms": stats_data["turn_ttft_ms"],
    }


def analyze_messages(
    rows: list[sqlite3.Row],
    *,
    home_prefixes: list[str],
    include_transcript: bool,
) -> dict[str, Any]:
    user_turns = 0
    assistant_turns = 0
    tool_calls = 0
    tool_errors = 0
    tools_used: Counter[str] = Counter()
    tool_errors_by_name: Counter[str] = Counter()
    skills_loaded: set[str] = set()
    call_id_to_tool: dict[str, str] = {}
    transcript_entries: list[str] = []

    for row in rows:
        role = str(row["role"])
        blocks = parse_json(row["content"], list, [])
        loaded = parse_json(row["loaded_skills"], list, [])
        for skill in loaded:
            if isinstance(skill, str) and skill:
                skills_loaded.add(skill)

        display = parse_json(row["display"], dict, {})
        display_kind = display.get("kind")

        if role == "user":
            if is_user_prompt_turn(blocks, display_kind):
                user_turns += 1
        elif role == "assistant":
            assistant_turns += 1

        entry_parts: list[str] = []
        for block in blocks:
            if not isinstance(block, dict):
                continue
            btype = block.get("type")

            if btype == "text":
                text = str(block.get("text", "")).strip()
                if text and include_transcript:
                    limit = MAX_USER_TEXT_CHARS if role == "user" else MAX_ASSISTANT_TEXT_CHARS
                    entry_parts.append(truncate(redact_text(text, home_prefixes), limit))

            elif btype == "attachment":
                if include_transcript:
                    media = block.get("media_type", "attachment")
                    fname = block.get("filename")
                    label = f"[attachment: {media}" + (f", {fname}]" if fname else "]")
                    entry_parts.append(redact_text(label, home_prefixes))

            elif btype == "tool_call":
                tool_calls += 1
                tool_name = str(block.get("name", "unknown"))
                call_id = str(block.get("id", ""))
                tools_used[tool_name] += 1
                if call_id:
                    call_id_to_tool[call_id] = tool_name
                if include_transcript:
                    args_str = compact_json(block.get("arguments"))
                    args_clean = truncate(
                        redact_text(args_str, home_prefixes), MAX_TOOL_ARGS_CHARS
                    )
                    entry_parts.append(f"[tool_call {tool_name}({args_clean})]")

            elif btype == "tool_result":
                is_error = bool(block.get("is_error", False))
                call_id = str(block.get("call_id", ""))
                tool_name = call_id_to_tool.get(call_id, "tool")
                if is_error:
                    tool_errors += 1
                    tool_errors_by_name[tool_name] += 1
                if include_transcript:
                    raw_out = str(block.get("content", "")).strip()
                    limit = MAX_TOOL_ERROR_CHARS if is_error else MAX_TOOL_RESULT_CHARS
                    clean_out = truncate(redact_text(raw_out, home_prefixes), limit)
                    tag = "tool_error" if is_error else "tool_result"
                    entry_parts.append(f"[{tag} {tool_name}: {clean_out}]")

        if include_transcript and entry_parts:
            prefix = "USER" if role == "user" else "ASSISTANT"
            transcript_entries.append(f"{prefix}: " + "\n".join(entry_parts))

    transcript = format_compact_transcript(transcript_entries) if include_transcript else None
    return {
        "user_turns": user_turns,
        "assistant_turns": assistant_turns,
        "tool_calls": tool_calls,
        "tool_errors": tool_errors,
        "tools_used": dict(tools_used),
        "tool_errors_by_name": dict(tool_errors_by_name),
        "skills_loaded": skills_loaded,
        "transcript": transcript,
    }


def is_user_prompt_turn(blocks: list[Any], display_kind: Any) -> bool:
    if display_kind in ("background_notifications", "subagent_notifications"):
        return False
    if display_kind == "user_prompt":
        return True
    for block in blocks:
        if not isinstance(block, dict):
            continue
        btype = block.get("type")
        if btype == "text" and str(block.get("text", "")).strip():
            return True
        if btype == "attachment":
            return True
    return False


def format_compact_transcript(entries: list[str]) -> str:
    joined = "\n\n".join(entries)
    if len(joined) <= MAX_TRANSCRIPT_CHARS:
        return joined

    # Keep the opening and closing turns so goals and final outcomes remain visible.
    head_budget = MAX_TRANSCRIPT_CHARS // 2
    tail_budget = MAX_TRANSCRIPT_CHARS - head_budget - 64

    head_parts: list[str] = []
    head_len = 0
    head_idx = 0
    while head_idx < len(entries):
        item = entries[head_idx]
        if head_len + len(item) + 2 > head_budget and head_parts:
            break
        head_parts.append(item)
        head_len += len(item) + 2
        head_idx += 1

    tail_parts: list[str] = []
    tail_len = 0
    tail_idx = len(entries) - 1
    while tail_idx >= head_idx:
        item = entries[tail_idx]
        if tail_len + len(item) + 2 > tail_budget and tail_parts:
            break
        tail_parts.append(item)
        tail_len += len(item) + 2
        tail_idx -= 1
    tail_parts.reverse()

    omitted = max(0, tail_idx - head_idx + 1)
    marker = f"[... {omitted} intermediate messages omitted ...]"
    return "\n\n".join(head_parts + [marker] + tail_parts)


def load_stats_for_sessions(stats_db: Path, session_ids: set[str]) -> dict[str, Any]:
    empty: dict[str, Any] = {
        "available": False,
        "cost_by_session": {},
        "turn_durations_ms": [],
        "turn_ttft_ms": [],
    }
    if not stats_db.is_file() or not session_ids:
        return empty

    try:
        conn = connect_readonly(stats_db)
    except sqlite3.Error:
        return empty

    try:
        if not has_table(conn, "usage_events"):
            return empty

        ordered_ids = sorted(session_ids)
        cost_by_session: dict[str, int] = {}
        turn_durations: list[int] = []
        turn_ttft: list[int] = []

        for offset in range(0, len(ordered_ids), SQLITE_IN_CHUNK_SIZE):
            chunk = ordered_ids[offset : offset + SQLITE_IN_CHUNK_SIZE]
            placeholders = ",".join("?" for _ in chunk)
            rows = conn.execute(
                f"""
                SELECT session_id, cost_micros, duration_ms, ttft_ms
                FROM usage_events
                WHERE session_id IN ({placeholders})
                """,
                chunk,
            ).fetchall()

            for row in rows:
                sid = str(row["session_id"])
                if row["cost_micros"] is not None:
                    cost_by_session[sid] = cost_by_session.get(sid, 0) + int(row["cost_micros"])
                if row["duration_ms"] is not None:
                    turn_durations.append(int(row["duration_ms"]))
                if row["ttft_ms"] is not None:
                    turn_ttft.append(int(row["ttft_ms"]))

        return {
            "available": True,
            "cost_by_session": cost_by_session,
            "turn_durations_ms": turn_durations,
            "turn_ttft_ms": turn_ttft,
        }
    except sqlite3.Error:
        return empty
    finally:
        conn.close()


def build_corpus_metrics(
    *,
    scan: dict[str, Any],
    cached_sessions: int,
    uncached_sessions: int,
) -> dict[str, Any]:
    sessions: list[dict[str, Any]] = scan["sessions"]
    total_user_turns = sum(s["user_turns"] for s in sessions)
    total_assistant_turns = sum(s["assistant_turns"] for s in sessions)
    total_tool_calls = sum(s["tool_calls"] for s in sessions)
    total_tool_errors = sum(s["tool_errors"] for s in sessions)
    total_compactions = sum(s["compactions"] for s in sessions)
    durations = sorted(s["duration_ms"] for s in sessions)

    models: Counter[str] = Counter()
    projects: Counter[str] = Counter()
    tools_total: Counter[str] = Counter()
    tools_errors: Counter[str] = Counter()
    skills_used: Counter[str] = Counter()

    for s in sessions:
        models[s["model"]] += 1
        projects[s["working_dir"]] += 1
        for tool_name, count in s["tools_used"].items():
            tools_total[tool_name] += count
        for tool_name, count in s["tool_errors_by_name"].items():
            tools_errors[tool_name] += count
        for skill in s["skills_loaded"]:
            skills_used[skill] += 1

    overlap_pairs, max_concurrent = compute_session_overlap(sessions)
    costs_usd = sorted(
        s["cost_micros"] / 1_000_000.0 for s in sessions if s["cost_micros"] is not None
    )
    turn_durations = sorted(scan["turn_durations_ms"])
    turn_ttft = sorted(scan["turn_ttft_ms"])

    top_tools = [
        {
            "tool_name": name,
            "calls": calls,
            "errors": tools_errors.get(name, 0),
            "error_rate_pct": round_pct(tools_errors.get(name, 0), calls),
        }
        for name, calls in tools_total.most_common(12)
    ]

    return {
        "total_sessions_scanned": scan["total_scanned"],
        "excluded_subagent_sessions": scan["excluded_subagents"],
        "excluded_trivial_sessions": scan["excluded_trivial"],
        "eligible_sessions": len(sessions),
        "cached_sessions": cached_sessions,
        "uncached_sessions": uncached_sessions,
        "total_user_turns": total_user_turns,
        "total_assistant_turns": total_assistant_turns,
        "total_tool_calls": total_tool_calls,
        "total_tool_errors": total_tool_errors,
        "tool_error_rate_pct": round_pct(total_tool_errors, total_tool_calls),
        "total_compactions": total_compactions,
        "total_duration_ms": sum(durations),
        "median_duration_ms": int(percentile(durations, 50)) if durations else 0,
        "multi_session_overlap": {
            "overlapping_pairs": overlap_pairs,
            "max_concurrent_sessions": max_concurrent,
        },
        "cost_distribution": {
            "priced_sessions": len(costs_usd),
            "total_cost_usd": round(sum(costs_usd), 4) if costs_usd else 0.0,
            "median_session_cost_usd": round(percentile(costs_usd, 50), 4) if costs_usd else None,
            "p90_session_cost_usd": round(percentile(costs_usd, 90), 4) if costs_usd else None,
            "max_session_cost_usd": round(costs_usd[-1], 4) if costs_usd else None,
        },
        "latency_distribution": {
            "duration_samples": len(turn_durations),
            "p50_duration_ms": round(percentile(turn_durations, 50), 1)
            if turn_durations
            else None,
            "p90_duration_ms": round(percentile(turn_durations, 90), 1)
            if turn_durations
            else None,
            "ttft_samples": len(turn_ttft),
            "p50_ttft_ms": round(percentile(turn_ttft, 50), 1) if turn_ttft else None,
            "p90_ttft_ms": round(percentile(turn_ttft, 90), 1) if turn_ttft else None,
        },
        "models": dict(models.most_common()),
        "projects": dict(projects.most_common(12)),
        "top_tools": top_tools,
        "skills_used": dict(skills_used.most_common()),
    }


def compute_session_overlap(sessions: list[dict[str, Any]]) -> tuple[int, int]:
    events: list[tuple[int, int]] = []
    for s in sessions:
        start = int(s["created_at"])
        end = max(start, int(s["updated_at"]))
        if end > start:
            events.append((start, 1))
            events.append((end, -1))

    if not events:
        return (0, 1 if sessions else 0)

    # Process session ends (-1) before starts (+1) at identical timestamps.
    events.sort(key=lambda item: (item[0], item[1]))

    active = 0
    max_concurrent = 0
    overlapping_pairs = 0
    for _, delta in events:
        if delta == 1:
            overlapping_pairs += active
        active += delta
        if active > max_concurrent:
            max_concurrent = active

    return (overlapping_pairs, max(max_concurrent, 1))


# ------------------------------------------------------------------------------
# Facet Aggregation
# ------------------------------------------------------------------------------


def load_session_facets(
    facets_dir: Path,
    sessions_by_id: dict[str, dict[str, Any]],
) -> tuple[dict[str, dict[str, Any]], int, int]:
    """Load and deduplicate valid cached facets for eligible sessions."""
    valid_by_id: dict[str, dict[str, Any]] = {}
    stale_facets = 0
    malformed_facets = 0

    if not facets_dir.is_dir():
        return (valid_by_id, stale_facets, malformed_facets)

    for path in sorted(facets_dir.glob("*.json")):
        facet = try_read_json(path)
        if not isinstance(facet, dict):
            malformed_facets += 1
            continue

        if facet.get("schema_version") != SCHEMA_VERSION:
            stale_facets += 1
            continue

        sid = facet.get("session_id")
        updated_at = facet.get("session_updated_at")
        if (
            not isinstance(sid, str)
            or not sid
            or not isinstance(updated_at, int)
            or isinstance(updated_at, bool)
        ):
            malformed_facets += 1
            continue

        session = sessions_by_id.get(sid)
        if session is None:
            continue
        if updated_at != session["updated_at"]:
            stale_facets += 1
            continue

        if sid not in valid_by_id or path.name == f"{sid}.json":
            valid_by_id[sid] = facet

    return (valid_by_id, stale_facets, malformed_facets)


def summarize_facets(
    facets: list[dict[str, Any]],
    sessions_by_id: dict[str, dict[str, Any]],
    home_prefixes: list[str],
) -> dict[str, Any]:
    goal_categories: Counter[str] = Counter()
    outcomes: Counter[str] = Counter()
    friction_counts: Counter[str] = Counter()
    user_satisfaction: Counter[str] = Counter()
    models_used: Counter[str] = Counter()
    friction_examples: list[dict[str, str]] = []
    repeated_instructions: list[dict[str, str]] = []

    for facet in facets:
        sid = str(facet["session_id"])
        session = sessions_by_id.get(sid, {})
        title = str(session.get("title", ""))

        model = facet.get("model_used")
        if isinstance(model, str) and model:
            models_used[model] += 1

        outcome = facet.get("outcome")
        if isinstance(outcome, str) and outcome:
            outcomes[outcome] += 1

        satisfaction = facet.get("user_satisfaction")
        if isinstance(satisfaction, str) and satisfaction:
            user_satisfaction[satisfaction] += 1

        goals = facet.get("goal_categories")
        if isinstance(goals, list):
            for goal in goals:
                if isinstance(goal, str) and goal:
                    goal_categories[goal] += 1

        f_counts = facet.get("friction_counts")
        if isinstance(f_counts, dict):
            for category, count in f_counts.items():
                if (
                    isinstance(category, str)
                    and isinstance(count, int)
                    and not isinstance(count, bool)
                    and count > 0
                ):
                    friction_counts[category] += count

        examples = facet.get("friction_examples")
        if isinstance(examples, list):
            for example in examples:
                if isinstance(example, str) and example.strip():
                    friction_examples.append(
                        {
                            "session_id": sid,
                            "title": title,
                            "example": redact_text(example.strip(), home_prefixes),
                        }
                    )

        repeated = facet.get("repeated_user_instructions")
        if isinstance(repeated, list):
            for instruction in repeated:
                if isinstance(instruction, str) and instruction.strip():
                    repeated_instructions.append(
                        {
                            "session_id": sid,
                            "instruction": redact_text(instruction.strip(), home_prefixes),
                        }
                    )

    return {
        "goal_categories": dict(goal_categories.most_common()),
        "outcomes": dict(outcomes.most_common()),
        "friction_counts": dict(friction_counts.most_common()),
        "user_satisfaction": dict(user_satisfaction.most_common()),
        "models_used": dict(models_used.most_common()),
        "friction_examples": friction_examples,
        "repeated_user_instructions": repeated_instructions,
    }


# ------------------------------------------------------------------------------
# Report Rendering
# ------------------------------------------------------------------------------


def render_html_report(aggregate: dict[str, Any], narrative: dict[str, Any]) -> str:
    metrics = aggregate.get("metrics", {})
    facets = aggregate.get("facets", {})
    coverage = aggregate.get("facet_coverage", {})
    generated = format_timestamp_utc(aggregate.get("generated_at_ms"))
    filters = aggregate.get("filters", {})
    report_css = REPORT_CSS_PATH.read_text(encoding="utf-8")

    filter_badges: list[str] = []
    if filters.get("days") is not None:
        filter_badges.append(f"Last {filters['days']} days")
    else:
        filter_badges.append("All time")
    if filters.get("project"):
        filter_badges.append(f"Project: {filters['project']}")

    badges_html = "".join(
        f'<span class="badge">{html.escape(b, quote=True)}</span>' for b in filter_badges
    )

    cost_dist = metrics.get("cost_distribution", {})
    latency_dist = metrics.get("latency_distribution", {})
    overlap = metrics.get("multi_session_overlap", {})

    kpis = [
        (
            "Eligible Sessions",
            str(metrics.get("eligible_sessions", 0)),
            f"{coverage.get('valid_facets', 0)} faceted, "
            f"{metrics.get('excluded_trivial_sessions', 0)} trivial excluded",
        ),
        (
            "User / Assistant Turns",
            f"{metrics.get('total_user_turns', 0)} / {metrics.get('total_assistant_turns', 0)}",
            f"Median duration {format_duration_ms(metrics.get('median_duration_ms', 0))}",
        ),
        (
            "Tool Calls & Errors",
            f"{metrics.get('total_tool_calls', 0)} ({metrics.get('tool_error_rate_pct', 0.0):.1f}% err)",
            f"{metrics.get('total_tool_errors', 0)} errors, "
            f"{metrics.get('total_compactions', 0)} compactions",
        ),
        (
            "Estimated Cost",
            format_usd(cost_dist.get("total_cost_usd")),
            f"p50 {format_usd(cost_dist.get('median_session_cost_usd'))} / "
            f"p90 {format_usd(cost_dist.get('p90_session_cost_usd'))}",
        ),
        (
            "Turn Latency",
            format_opt_ms(latency_dist.get("p50_duration_ms")),
            f"p90 {format_opt_ms(latency_dist.get('p90_duration_ms'))}, "
            f"TTFT p50 {format_opt_ms(latency_dist.get('p50_ttft_ms'))}",
        ),
        (
            "Session Overlap",
            f"{overlap.get('max_concurrent_sessions', 0)} max concurrent",
            f"{overlap.get('overlapping_pairs', 0)} overlapping session pairs",
        ),
    ]
    kpi_html = "".join(
        f"""
        <div class="kpi-card">
          <div class="kpi-label">{html.escape(label, quote=True)}</div>
          <div class="kpi-value">{html.escape(value, quote=True)}</div>
          <div class="kpi-sub">{html.escape(sub, quote=True)}</div>
        </div>
        """
        for label, value, sub in kpis
    )

    bars_html = "".join(
        [
            render_bar_panel("Outcomes", facets.get("outcomes", {})),
            render_bar_panel("Friction Categories", facets.get("friction_counts", {})),
            render_bar_panel("Goal Categories", facets.get("goal_categories", {})),
            render_bar_panel("User Satisfaction", facets.get("user_satisfaction", {})),
        ]
    )

    models_table = render_kv_table("Models", "Model", "Sessions", metrics.get("models", {}))
    projects_table = render_kv_table(
        "Projects", "Working Dir", "Sessions", metrics.get("projects", {})
    )
    tools_table = render_tools_table(metrics.get("top_tools", []))

    narrative_html = "".join(
        render_narrative_section_html(title, narrative.get(key))
        for key, title in NARRATIVE_SECTIONS
    )

    return f"""<!DOCTYPE html>
<html lang="en">
<head>
  <meta charset="utf-8">
  <meta name="viewport" content="width=device-width, initial-scale=1">
  <meta http-equiv="Content-Security-Policy" content="default-src 'none'; style-src 'unsafe-inline'; img-src data:;">
  <title>oxide-code Session Insights</title>
  <style>{report_css}</style>
</head>
<body>
  <main class="container">
    <header class="header">
      <div>
        <h1>oxide-code Session Insights</h1>
        <p class="meta">Generated {html.escape(generated, quote=True)}</p>
      </div>
      <div class="badges">{badges_html}</div>
    </header>

    <section class="kpi-grid" aria-label="Key metrics">
      {kpi_html}
    </section>

    <section class="panel-grid" aria-label="Facet distributions">
      {bars_html}
    </section>

    <section class="panel-grid" aria-label="Usage tables">
      {models_table}
      {projects_table}
    </section>

    <section class="panel" aria-label="Top tools">
      <h2>Top Tools</h2>
      {tools_table}
    </section>

    <section class="narrative" aria-label="Analysis">
      {narrative_html}
    </section>

    <footer class="footer">
      Generated locally by oxide-code /insights with zero external dependencies.
    </footer>
  </main>
</body>
</html>
"""


def render_bar_panel(title: str, counts: dict[str, int]) -> str:
    if not counts:
        body = '<p class="empty">No data recorded.</p>'
    else:
        max_val = max(counts.values()) or 1
        rows = []
        for label, value in counts.items():
            pct = max(2.0, (value / max_val) * 100.0)
            rows.append(
                f"""
                <div class="bar-row">
                  <div class="bar-label">{html.escape(label, quote=True)}</div>
                  <div class="bar-track"><div class="bar-fill" style="width: {pct:.1f}%"></div></div>
                  <div class="bar-count">{value}</div>
                </div>
                """
            )
        body = "".join(rows)
    return f'<div class="panel"><h2>{html.escape(title, quote=True)}</h2>{body}</div>'


def render_kv_table(title: str, key_label: str, val_label: str, mapping: dict[str, int]) -> str:
    if not mapping:
        body = '<p class="empty">No data recorded.</p>'
    else:
        rows = "".join(
            f'<tr><td><code>{html.escape(k, quote=True)}</code></td><td class="num">{v}</td></tr>'
            for k, v in mapping.items()
        )
        body = (
            f"<table><thead><tr><th>{html.escape(key_label, quote=True)}</th>"
            f'<th class="num">{html.escape(val_label, quote=True)}</th></tr></thead>'
            f"<tbody>{rows}</tbody></table>"
        )
    return f'<div class="panel"><h2>{html.escape(title, quote=True)}</h2>{body}</div>'


def render_tools_table(tools: list[dict[str, Any]]) -> str:
    if not tools:
        return '<p class="empty">No tool calls recorded.</p>'
    rows = "".join(
        f"""
        <tr>
          <td><code>{html.escape(str(t['tool_name']), quote=True)}</code></td>
          <td class="num">{t['calls']}</td>
          <td class="num">{t['errors']}</td>
          <td class="num">{t['error_rate_pct']:.1f}%</td>
        </tr>
        """
        for t in tools
    )
    return (
        '<table><thead><tr><th>Tool</th><th class="num">Calls</th>'
        '<th class="num">Errors</th><th class="num">Error Rate</th></tr></thead>'
        f"<tbody>{rows}</tbody></table>"
    )


def render_narrative_section_html(title: str, section: Any) -> str:
    summary, items = normalize_narrative_section(section)
    parts = [f"<h2>{html.escape(title, quote=True)}</h2>"]
    if summary:
        parts.append(f"<p>{html.escape(summary, quote=True)}</p>")
    if items:
        list_items = []
        for item in items:
            if item["title"]:
                list_items.append(
                    f"<li><strong>{html.escape(item['title'], quote=True)}</strong>: "
                    f"{html.escape(item['detail'], quote=True)}</li>"
                )
            else:
                list_items.append(f"<li>{html.escape(item['detail'], quote=True)}</li>")
        parts.append("<ul>" + "".join(list_items) + "</ul>")
    if not summary and not items:
        parts.append('<p class="empty">No observations recorded.</p>')
    return f'<article class="panel narrative-card">{"".join(parts)}</article>'


def render_markdown_report(aggregate: dict[str, Any], narrative: dict[str, Any]) -> str:
    metrics = aggregate.get("metrics", {})
    facets = aggregate.get("facets", {})
    coverage = aggregate.get("facet_coverage", {})
    cost_dist = metrics.get("cost_distribution", {})
    latency_dist = metrics.get("latency_distribution", {})
    overlap = metrics.get("multi_session_overlap", {})

    lines: list[str] = [
        "# oxide-code Session Insights",
        "",
        f"Generated: {format_timestamp_utc(aggregate.get('generated_at_ms'))}",
        "",
        "## Summary Metrics",
        "",
        "| Metric | Value |",
        "| --- | --- |",
        f"| Eligible sessions | {metrics.get('eligible_sessions', 0)} (valid facets: {coverage.get('valid_facets', 0)}) |",
        f"| User / assistant turns | {metrics.get('total_user_turns', 0)} / {metrics.get('total_assistant_turns', 0)} |",
        f"| Tool calls / errors | {metrics.get('total_tool_calls', 0)} / {metrics.get('total_tool_errors', 0)} ({metrics.get('tool_error_rate_pct', 0.0):.1f}%) |",
        f"| Compactions | {metrics.get('total_compactions', 0)} |",
        f"| Median session duration | {format_duration_ms(metrics.get('median_duration_ms', 0))} |",
        f"| Session overlap | {overlap.get('max_concurrent_sessions', 0)} max concurrent ({overlap.get('overlapping_pairs', 0)} pairs) |",
        f"| Estimated cost | {format_usd(cost_dist.get('total_cost_usd'))} (p50 {format_usd(cost_dist.get('median_session_cost_usd'))}, p90 {format_usd(cost_dist.get('p90_session_cost_usd'))}) |",
        f"| Turn latency | p50 {format_opt_ms(latency_dist.get('p50_duration_ms'))}, p90 {format_opt_ms(latency_dist.get('p90_duration_ms'))} |",
        "",
    ]

    for heading, mapping in (
        ("Outcomes", facets.get("outcomes", {})),
        ("Friction Categories", facets.get("friction_counts", {})),
        ("Models", metrics.get("models", {})),
    ):
        if mapping:
            lines.append(f"## {heading}")
            lines.append("")
            for key, count in mapping.items():
                lines.append(f"- `{key}`: {count}")
            lines.append("")

    for key, title in NARRATIVE_SECTIONS:
        summary, items = normalize_narrative_section(narrative.get(key))
        lines.append(f"## {title}")
        lines.append("")
        if summary:
            lines.append(summary)
            lines.append("")
        if items:
            for item in items:
                if item["title"]:
                    lines.append(f"- **{item['title']}**: {item['detail']}")
                else:
                    lines.append(f"- {item['detail']}")
            lines.append("")
        if not summary and not items:
            lines.append("No observations recorded.")
            lines.append("")

    return "\n".join(lines).rstrip() + "\n"


def normalize_narrative_section(section: Any) -> tuple[str, list[dict[str, str]]]:
    if isinstance(section, str):
        return (section.strip(), [])
    if isinstance(section, list):
        return ("", [normalize_item(item) for item in section if item])
    if not isinstance(section, dict):
        return ("", [])

    summary = str(section.get("summary", "")).strip()
    raw_items = section.get("items", [])
    items = (
        [normalize_item(item) for item in raw_items if item] if isinstance(raw_items, list) else []
    )
    return (summary, items)


def normalize_item(item: Any) -> dict[str, str]:
    if isinstance(item, dict):
        title = str(item.get("title", "")).strip()
        detail = str(item.get("detail", item.get("text", ""))).strip()
        return {"title": title, "detail": detail}
    return {"title": "", "detail": str(item).strip()}


# ------------------------------------------------------------------------------
# Helpers
# ------------------------------------------------------------------------------


def resolve_sessions_db(override: str | None) -> Path:
    if override:
        return Path(override).expanduser()
    env_path = os.environ.get("OX_SESSION_DB")
    if env_path:
        return Path(env_path).expanduser()
    return xdg_dir("XDG_DATA_HOME", Path(".local") / "share") / "ox" / "sessions.db"


def resolve_stats_db(override: str | None) -> Path:
    if override:
        return Path(override).expanduser()
    env_path = os.environ.get("OX_STATS_DB")
    if env_path:
        return Path(env_path).expanduser()
    return xdg_dir("XDG_STATE_HOME", Path(".local") / "state") / "ox" / "stats.db"


def resolve_cache_dir(override: str | None) -> Path:
    if override:
        return Path(override).expanduser()
    return xdg_dir("XDG_CACHE_HOME", Path(".cache")) / "ox" / "insights"


def xdg_dir(env_name: str, fallback_rel: Path) -> Path:
    raw = os.environ.get(env_name)
    if raw:
        candidate = Path(raw)
        if candidate.is_absolute():
            return candidate
    return Path.home() / fallback_rel


def connect_readonly(db_path: Path) -> sqlite3.Connection:
    uri = f"file:{quote(str(db_path.resolve()), safe='/:')}?mode=ro"
    conn = sqlite3.connect(uri, uri=True, timeout=5.0)
    conn.row_factory = sqlite3.Row
    return conn


def table_columns(conn: sqlite3.Connection, table: str) -> set[str]:
    rows = conn.execute(f"PRAGMA table_info({table})").fetchall()
    return {str(row[1]) for row in rows}


def has_table(conn: sqlite3.Connection, table: str) -> bool:
    row = conn.execute(
        "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = ?",
        (table,),
    ).fetchone()
    return bool(row and row[0] > 0)


def matches_project(working_dir: str, project_root: Path) -> bool:
    try:
        wd = Path(working_dir).expanduser().resolve()
    except OSError:
        return False
    return wd == project_root or project_root in wd.parents


def try_read_json(path: Path) -> Any:
    try:
        return json.loads(path.read_text(encoding="utf-8"))
    except (OSError, json.JSONDecodeError, UnicodeDecodeError):
        return None


def load_json_file(path: Path) -> dict[str, Any]:
    data = json.loads(path.read_text(encoding="utf-8"))
    if not isinstance(data, dict):
        raise ValueError(f"expected JSON object in {path}")
    return data


def load_narrative_json(narrative_arg: str) -> dict[str, Any]:
    if narrative_arg == "-":
        raw = sys.stdin.read()
        data = json.loads(raw) if raw.strip() else {}
    else:
        data = json.loads(Path(narrative_arg).read_text(encoding="utf-8"))
    if not isinstance(data, dict):
        raise ValueError("narrative payload must be a JSON object")
    return data


def collect_home_prefixes() -> list[str]:
    candidates: set[str] = set()
    raw_home = os.environ.get("HOME")
    if raw_home:
        candidates.add(raw_home.rstrip("/"))
    try:
        candidates.add(str(Path.home()).rstrip("/"))
        candidates.add(str(Path.home().resolve()).rstrip("/"))
    except RuntimeError:
        pass
    return sorted((c for c in candidates if c), key=len, reverse=True)


def redact_text(text: str, home_prefixes: list[str]) -> str:
    result = text
    for prefix in home_prefixes:
        result = result.replace(prefix, "~")
    for pattern, replacement in _SECRET_PATTERNS:
        result = pattern.sub(replacement, result)
    return result


def parse_json(raw: Any, expected_type: type[T], default: T) -> T:
    if not isinstance(raw, str) or not raw:
        return default
    try:
        parsed = json.loads(raw)
    except json.JSONDecodeError:
        return default
    return parsed if isinstance(parsed, expected_type) else default


def compact_json(value: Any) -> str:
    try:
        return json.dumps(value, separators=(",", ":"), ensure_ascii=False, sort_keys=True)
    except TypeError:
        return str(value)


def truncate(text: str, limit: int) -> str:
    if len(text) <= limit:
        return text
    return text[: max(0, limit - 3)] + "..."


def percentile(sorted_values: list[float] | list[int], pct: float) -> float:
    if not sorted_values:
        return 0.0
    if len(sorted_values) == 1:
        return float(sorted_values[0])
    rank = (pct / 100.0) * (len(sorted_values) - 1)
    low = math.floor(rank)
    high = math.ceil(rank)
    if low == high:
        return float(sorted_values[low])
    weight = rank - low
    return float(sorted_values[low]) * (1.0 - weight) + float(sorted_values[high]) * weight


def round_pct(numerator: int, denominator: int) -> float:
    if denominator <= 0:
        return 0.0
    return round((numerator / denominator) * 100.0, 2)


def current_time_ms() -> int:
    return int(datetime.now(tz=timezone.utc).timestamp() * 1000)


def format_timestamp_utc(ts_ms: Any) -> str:
    if not isinstance(ts_ms, (int, float)):
        return "unknown"
    dt = datetime.fromtimestamp(ts_ms / 1000.0, tz=timezone.utc)
    return dt.strftime("%Y-%m-%d %H:%M UTC")


def format_duration_ms(ms: Any) -> str:
    if not isinstance(ms, (int, float)) or ms <= 0:
        return "0s"
    seconds = int(ms // 1000)
    if seconds < 60:
        return f"{seconds}s"
    minutes, rem_s = divmod(seconds, 60)
    if minutes < 60:
        return f"{minutes}m {rem_s}s"
    hours, rem_m = divmod(minutes, 60)
    return f"{hours}h {rem_m}m"


def format_opt_ms(ms: Any) -> str:
    if not isinstance(ms, (int, float)):
        return "n/a"
    if ms < 1000:
        return f"{ms:.0f} ms"
    return f"{ms / 1000.0:.2f} s"


def format_usd(amount: Any) -> str:
    if not isinstance(amount, (int, float)):
        return "n/a"
    return f"${amount:.2f}"


def ensure_private_dir(path: Path) -> None:
    path.mkdir(parents=True, exist_ok=True)
    os.chmod(path, 0o700)


def write_private_file(path: Path, content: str) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    fd, tmp_name = tempfile.mkstemp(prefix=".insights-", dir=path.parent)
    try:
        with os.fdopen(fd, "w", encoding="utf-8") as handle:
            handle.write(content)
        os.replace(tmp_name, path)
    except Exception:
        try:
            os.unlink(tmp_name)
        except OSError:
            pass
        raise


def emit_json(payload: dict[str, Any], output_path: str | None) -> None:
    serialized = json.dumps(payload, indent=2, ensure_ascii=False) + "\n"
    if output_path:
        write_private_file(Path(output_path).expanduser(), serialized)
    else:
        sys.stdout.write(serialized)


if __name__ == "__main__":
    raise SystemExit(main())
