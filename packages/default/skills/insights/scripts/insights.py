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
import statistics
import sys
import tempfile
from typing import Any
from urllib.parse import quote

SCHEMA_VERSION = 1
MS_PER_DAY = 86_400_000
MIN_USER_TURNS = 2

MAX_USER_TEXT_CHARS = 1200
MAX_ASSISTANT_TEXT_CHARS = 800
MAX_TOOL_ARGS_CHARS = 240
MAX_TOOL_RESULT_CHARS = 300
MAX_TOOL_ERROR_CHARS = 500
MAX_TRANSCRIPT_CHARS = 12_000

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
    # Generic secret assignments such as api_key=... or token: "...".
    (
        re.compile(
            r"(?i)\b(api[_-]?key|access[_-]?token|auth[_-]?token|"
            r"secret[_-]?key|client[_-]?secret|password)\s*([:=])\s*"
            r"(['\"]?)([A-Za-z0-9._\-+/]{12,})\3"
        ),
        r"\1\2\3[REDACTED]\3",
    ),
)


def main(argv: list[str] | None = None) -> int:
    parser = build_parser()
    args = parser.parse_args(argv)

    if args.command == "preflight":
        payload = run_preflight(
            sessions_db=resolve_sessions_db(args.sessions_db),
            stats_db=resolve_stats_db(args.stats_db),
            cache_dir=resolve_cache_dir(args.cache_dir),
            days=args.days,
            project=args.project,
        )
        emit_json(payload, args.output)
        return 0

    if args.command == "aggregate":
        payload = run_aggregate(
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
            help="Override sessions.db path (default: $OX_SESSION_DB or XDG state path).",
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
        include_transcripts=True,
    )

    cached_count = 0
    uncached_sessions: list[dict[str, Any]] = []
    for session in scan["sessions"]:
        facet_path = safe_facet_path(facets_dir, session["session_id"])
        cached = load_valid_facet(facet_path, session["session_id"], session["updated_at"])
        if cached is not None:
            cached_count += 1
        else:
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

    metrics = build_corpus_metrics(
        scan=scan,
        cached_sessions=cached_count,
        uncached_sessions=len(uncached_sessions),
    )
    return {
        "schema_version": SCHEMA_VERSION,
        "generated_at_ms": now,
        "cache_dir": redact_text(str(cache_dir), home_prefixes),
        "facets_dir": redact_text(str(facets_dir), home_prefixes),
        "filters": {
            "days": days,
            "project": redact_text(project, home_prefixes) if project else None,
        },
        "stats_available": scan["stats_available"],
        "metrics": metrics,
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
        include_transcripts=False,
    )

    sessions_by_id = {s["session_id"]: s for s in scan["sessions"]}
    valid_facets: list[dict[str, Any]] = []
    stale_facets = 0
    malformed_facets = 0
    seen_facet_ids: set[str] = set()

    if facets_dir.is_dir():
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
            if not isinstance(sid, str) or not isinstance(updated_at, int):
                malformed_facets += 1
                continue

            session = sessions_by_id.get(sid)
            if session is None:
                continue
            if updated_at != session["updated_at"]:
                stale_facets += 1
                continue

            seen_facet_ids.add(sid)
            valid_facets.append(facet)

    missing_facets = len(sessions_by_id) - len(seen_facet_ids)
    metrics = build_corpus_metrics(
        scan=scan,
        cached_sessions=len(valid_facets),
        uncached_sessions=missing_facets,
    )
    facets_summary = summarize_facets(valid_facets, sessions_by_id, home_prefixes)

    return {
        "schema_version": SCHEMA_VERSION,
        "generated_at_ms": now,
        "filters": {
            "days": days,
            "project": redact_text(project, home_prefixes) if project else None,
        },
        "stats_available": scan["stats_available"],
        "metrics": metrics,
        "facet_coverage": {
            "valid_facets": len(valid_facets),
            "missing_facets": missing_facets,
            "stale_facets": stale_facets,
            "malformed_facets": malformed_facets,
        },
        "facets": facets_summary,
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
# Database Scanning & Deterministic Metrics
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
                   created_at, updated_at, archived_at, {cost_expr}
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
                SELECT seq, role, content, {loaded_skills_expr}, {display_expr}, created_at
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
        usage = stats_data["usage_by_session"].get(sid)
        if usage is not None:
            if session["cost_micros"] is None and usage["cost_micros"] is not None:
                session["cost_micros"] = usage["cost_micros"]
            session["stats_usage"] = usage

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
        blocks = parse_json_list(row["content"])
        loaded = parse_json_list(row["loaded_skills"])
        for skill in loaded:
            if isinstance(skill, str) and skill:
                skills_loaded.add(skill)

        display = parse_json_dict(row["display"])
        display_kind = display.get("kind") if display else None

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
    if display_kind == "background_notifications":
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
        "usage_by_session": {},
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

        usage_cols = table_columns(conn, "usage_events")
        subagent_expr = "is_subagent" if "is_subagent" in usage_cols else "0 AS is_subagent"
        placeholders = ",".join("?" for _ in session_ids)
        params = tuple(sorted(session_ids))

        usage_by_session: dict[str, dict[str, Any]] = {}
        turn_durations: list[int] = []
        turn_ttft: list[int] = []

        rows = conn.execute(
            f"""
            SELECT session_id, input_tokens, output_tokens, cache_read_tokens,
                   cache_write_tokens, cost_micros, duration_ms, ttft_ms,
                   is_error, {subagent_expr}
            FROM usage_events
            WHERE session_id IN ({placeholders})
            """,
            params,
        ).fetchall()

        for row in rows:
            sid = str(row["session_id"])
            acc = usage_by_session.setdefault(
                sid,
                {
                    "input_tokens": 0,
                    "output_tokens": 0,
                    "cache_read_tokens": 0,
                    "cache_write_tokens": 0,
                    "cost_micros": None,
                    "usage_errors": 0,
                    "subagent_turns": 0,
                },
            )
            acc["input_tokens"] += int(row["input_tokens"] or 0)
            acc["output_tokens"] += int(row["output_tokens"] or 0)
            acc["cache_read_tokens"] += int(row["cache_read_tokens"] or 0)
            acc["cache_write_tokens"] += int(row["cache_write_tokens"] or 0)
            if row["cost_micros"] is not None:
                acc["cost_micros"] = (acc["cost_micros"] or 0) + int(row["cost_micros"])
            if row["is_error"]:
                acc["usage_errors"] += 1
            if row["is_subagent"]:
                acc["subagent_turns"] += 1
            if row["duration_ms"] is not None:
                turn_durations.append(int(row["duration_ms"]))
            if row["ttft_ms"] is not None:
                turn_ttft.append(int(row["ttft_ms"]))

        return {
            "available": True,
            "usage_by_session": usage_by_session,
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
    durations = [s["duration_ms"] for s in sessions]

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
        "median_duration_ms": int(statistics.median(durations)) if durations else 0,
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
    intervals: list[tuple[int, int]] = []
    for s in sessions:
        start = int(s["created_at"])
        end = max(start, int(s["updated_at"]))
        if end > start:
            intervals.append((start, end))

    if not intervals:
        return (0, 1 if sessions else 0)

    intervals.sort()
    overlapping_pairs = 0
    for i, (_, end_i) in enumerate(intervals):
        for j in range(i + 1, len(intervals)):
            start_j, _ = intervals[j]
            if start_j < end_i:
                overlapping_pairs += 1
            else:
                break

    events: list[tuple[int, int]] = []
    for start, end in intervals:
        events.append((start, 1))
        events.append((end, -1))
    # Process session ends (-1) before starts (+1) at identical timestamps.
    events.sort(key=lambda item: (item[0], item[1]))

    active = 0
    max_concurrent = 0
    for _, delta in events:
        active += delta
        if active > max_concurrent:
            max_concurrent = active

    return (overlapping_pairs, max(max_concurrent, 1))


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
                if isinstance(category, str) and isinstance(count, int) and count > 0:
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
# Report Rendering (Self-Contained HTML & Markdown)
# ------------------------------------------------------------------------------


def render_html_report(aggregate: dict[str, Any], narrative: dict[str, Any]) -> str:
    metrics = aggregate.get("metrics", {})
    facets = aggregate.get("facets", {})
    coverage = aggregate.get("facet_coverage", {})
    generated = format_timestamp_utc(aggregate.get("generated_at_ms"))
    filters = aggregate.get("filters", {})

    filter_badges: list[str] = []
    if filters.get("days") is not None:
        filter_badges.append(f"Last {filters['days']} days")
    else:
        filter_badges.append("All time")
    if filters.get("project"):
        filter_badges.append(f"Project: {filters['project']}")

    badges_html = "".join(f'<span class="badge">{esc(b)}</span>' for b in filter_badges)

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
          <div class="kpi-label">{esc(label)}</div>
          <div class="kpi-value">{esc(value)}</div>
          <div class="kpi-sub">{esc(sub)}</div>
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

    tools_table = render_tools_table(metrics.get("top_tools", []))
    models_table = render_kv_table("Models", "Model", "Sessions", metrics.get("models", {}))
    projects_table = render_kv_table("Projects", "Working Dir", "Sessions", metrics.get("projects", {}))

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
  <style>{REPORT_CSS}</style>
</head>
<body>
  <main class="container">
    <header class="header">
      <div>
        <h1>oxide-code session insights</h1>
        <p class="meta">Generated {esc(generated)}</p>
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
                  <div class="bar-label">{esc(label)}</div>
                  <div class="bar-track"><div class="bar-fill" style="width: {pct:.1f}%"></div></div>
                  <div class="bar-count">{value}</div>
                </div>
                """
            )
        body = "".join(rows)
    return f'<div class="panel"><h2>{esc(title)}</h2>{body}</div>'


def render_kv_table(title: str, key_label: str, val_label: str, mapping: dict[str, int]) -> str:
    if not mapping:
        body = '<p class="empty">No data recorded.</p>'
    else:
        rows = "".join(
            f"<tr><td><code>{esc(k)}</code></td><td class=\"num\">{v}</td></tr>"
            for k, v in mapping.items()
        )
        body = (
            f"<table><thead><tr><th>{esc(key_label)}</th>"
            f'<th class="num">{esc(val_label)}</th></tr></thead>'
            f"<tbody>{rows}</tbody></table>"
        )
    return f'<div class="panel"><h2>{esc(title)}</h2>{body}</div>'


def render_tools_table(tools: list[dict[str, Any]]) -> str:
    if not tools:
        return '<p class="empty">No tool calls recorded.</p>'
    rows = "".join(
        f"""
        <tr>
          <td><code>{esc(str(t['tool_name']))}</code></td>
          <td class="num">{t['calls']}</td>
          <td class="num">{t['errors']}</td>
          <td class="num">{t['error_rate_pct']:.1f}%</td>
        </tr>
        """
        for t in tools
    )
    return (
        "<table><thead><tr><th>Tool</th><th class=\"num\">Calls</th>"
        '<th class="num">Errors</th><th class="num">Error Rate</th></tr></thead>'
        f"<tbody>{rows}</tbody></table>"
    )


def render_narrative_section_html(title: str, section: Any) -> str:
    summary, items = normalize_narrative_section(section)
    parts = [f"<h2>{esc(title)}</h2>"]
    if summary:
        parts.append(f"<p>{esc(summary)}</p>")
    if items:
        list_items = []
        for item in items:
            if item["title"]:
                list_items.append(
                    f"<li><strong>{esc(item['title'])}</strong>: {esc(item['detail'])}</li>"
                )
            else:
                list_items.append(f"<li>{esc(item['detail'])}</li>")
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
    items = [normalize_item(item) for item in raw_items if item] if isinstance(raw_items, list) else []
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
    return xdg_state_home() / "ox" / "sessions.db"


def resolve_stats_db(override: str | None) -> Path:
    if override:
        return Path(override).expanduser()
    env_path = os.environ.get("OX_STATS_DB")
    if env_path:
        return Path(env_path).expanduser()
    return xdg_state_home() / "ox" / "stats.db"


def resolve_cache_dir(override: str | None) -> Path:
    if override:
        return Path(override).expanduser()
    xdg_cache = os.environ.get("XDG_CACHE_HOME")
    base = Path(xdg_cache).expanduser() if xdg_cache else Path.home() / ".cache"
    return base / "ox" / "insights"


def xdg_state_home() -> Path:
    xdg_state = os.environ.get("XDG_STATE_HOME")
    if xdg_state:
        return Path(xdg_state).expanduser()
    return Path.home() / ".local" / "state"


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


def safe_facet_path(facets_dir: Path, session_id: str) -> Path | None:
    if not session_id or "/" in session_id or "\\" in session_id or ".." in session_id:
        return None
    return facets_dir / f"{session_id}.json"


def load_valid_facet(
    path: Path | None,
    session_id: str,
    session_updated_at: int,
) -> dict[str, Any] | None:
    if path is None or not path.is_file():
        return None
    facet = try_read_json(path)
    if not isinstance(facet, dict):
        return None
    if facet.get("schema_version") != SCHEMA_VERSION:
        return None
    if facet.get("session_id") != session_id:
        return None
    if facet.get("session_updated_at") != session_updated_at:
        return None
    return facet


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


def parse_json_list(raw: Any) -> list[Any]:
    if not isinstance(raw, str) or not raw:
        return []
    try:
        parsed = json.loads(raw)
    except json.JSONDecodeError:
        return []
    return parsed if isinstance(parsed, list) else []


def parse_json_dict(raw: Any) -> dict[str, Any] | None:
    if not isinstance(raw, str) or not raw:
        return None
    try:
        parsed = json.loads(raw)
    except json.JSONDecodeError:
        return None
    return parsed if isinstance(parsed, dict) else None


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


def esc(value: str) -> str:
    return html.escape(value, quote=True)


def ensure_private_dir(path: Path) -> None:
    path.mkdir(parents=True, exist_ok=True)
    os.chmod(path, 0o700)


def write_private_file(path: Path, content: str) -> None:
    ensure_private_dir(path.parent)
    fd, tmp_name = tempfile.mkstemp(prefix=".insights-", dir=path.parent)
    try:
        os.chmod(tmp_name, 0o600)
        with os.fdopen(fd, "w", encoding="utf-8") as handle:
            handle.write(content)
        os.replace(tmp_name, path)
        os.chmod(path, 0o600)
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


REPORT_CSS = """
:root {
  --bg: #f8f9fb;
  --surface: #ffffff;
  --border: #e2e8f0;
  --text: #0f172a;
  --muted: #475569;
  --accent: #2563eb;
  --accent-soft: #dbeafe;
  --font-sans: 'Sarasa Gothic SC', 'Sarasa UI SC', 'Sarasa Gothic', ui-sans-serif, system-ui,
    -apple-system, BlinkMacSystemFont, 'Segoe UI', sans-serif;
  --font-mono: 'Maple Mono NF CN', 'Maple Mono NF', 'Maple Mono', 'Sarasa Mono SC', ui-monospace,
    'SFMono-Regular', Menlo, Consolas, monospace;
}

@media (prefers-color-scheme: dark) {
  :root {
    --bg: #0b1120;
    --surface: #111827;
    --border: #1f2937;
    --text: #f1f5f9;
    --muted: #94a3b8;
    --accent: #60a5fa;
    --accent-soft: #1e3a8a;
  }
}

* { box-sizing: border-box; }

body {
  margin: 0;
  background: var(--bg);
  color: var(--text);
  font-family: var(--font-sans);
  line-height: 1.55;
}

code {
  font-family: var(--font-mono);
  font-size: 0.9em;
}

.container {
  max-width: 1080px;
  margin: 0 auto;
  padding: 2rem 1.25rem 3rem;
}

.header {
  display: flex;
  flex-wrap: wrap;
  justify-content: space-between;
  align-items: flex-end;
  gap: 1rem;
  margin-bottom: 1.5rem;
  padding-bottom: 1rem;
  border-bottom: 1px solid var(--border);
}

.header h1 {
  margin: 0;
  font-size: 1.6rem;
  letter-spacing: -0.02em;
}

.meta {
  margin: 0.25rem 0 0;
  color: var(--muted);
  font-size: 0.9rem;
}

.badges {
  display: flex;
  flex-wrap: wrap;
  gap: 0.5rem;
}

.badge {
  display: inline-block;
  padding: 0.2rem 0.65rem;
  border-radius: 999px;
  background: var(--accent-soft);
  color: var(--text);
  font-size: 0.8rem;
  font-weight: 600;
}

.kpi-grid {
  display: grid;
  grid-template-columns: repeat(auto-fit, minmax(220px, 1fr));
  gap: 0.9rem;
  margin-bottom: 1.5rem;
}

.kpi-card, .panel {
  background: var(--surface);
  border: 1px solid var(--border);
  border-radius: 0.6rem;
  padding: 1rem 1.15rem;
}

.kpi-label {
  color: var(--muted);
  font-size: 0.8rem;
  text-transform: uppercase;
  letter-spacing: 0.04em;
}

.kpi-value {
  font-size: 1.35rem;
  font-weight: 700;
  margin-top: 0.25rem;
  font-family: var(--font-mono);
}

.kpi-sub {
  color: var(--muted);
  font-size: 0.82rem;
  margin-top: 0.25rem;
}

.panel-grid {
  display: grid;
  grid-template-columns: repeat(auto-fit, minmax(300px, 1fr));
  gap: 1rem;
  margin-bottom: 1.25rem;
}

.panel h2 {
  margin: 0 0 0.75rem;
  font-size: 1.05rem;
}

.bar-row {
  display: grid;
  grid-template-columns: minmax(110px, 1fr) 2fr auto;
  align-items: center;
  gap: 0.6rem;
  margin-bottom: 0.45rem;
  font-size: 0.88rem;
}

.bar-label {
  overflow: hidden;
  text-overflow: ellipsis;
  white-space: nowrap;
}

.bar-track {
  height: 0.55rem;
  border-radius: 999px;
  background: var(--border);
  overflow: hidden;
}

.bar-fill {
  height: 100%;
  border-radius: 999px;
  background: var(--accent);
}

.bar-count {
  font-family: var(--font-mono);
  color: var(--muted);
  min-width: 2rem;
  text-align: right;
}

table {
  width: 100%;
  border-collapse: collapse;
  font-size: 0.9rem;
}

th, td {
  padding: 0.45rem 0.5rem;
  border-bottom: 1px solid var(--border);
  text-align: left;
}

th {
  color: var(--muted);
  font-weight: 600;
  font-size: 0.8rem;
  text-transform: uppercase;
  letter-spacing: 0.03em;
}

.num {
  text-align: right;
  font-family: var(--font-mono);
}

.narrative {
  display: grid;
  gap: 1rem;
  margin-top: 1.25rem;
}

.narrative-card p {
  margin: 0 0 0.6rem;
}

.narrative-card ul {
  margin: 0;
  padding-left: 1.25rem;
}

.narrative-card li {
  margin-bottom: 0.35rem;
}

.empty {
  color: var(--muted);
  font-size: 0.9rem;
  margin: 0;
}

.footer {
  margin-top: 2rem;
  text-align: center;
  color: var(--muted);
  font-size: 0.82rem;
}
"""

if __name__ == "__main__":
    raise SystemExit(main())
