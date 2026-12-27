---
name: goal
description: >-
  Coordinate multi-round autonomous goal loops using the deferred goal_status,
  goal_update, and goal_report tools alongside the user /goal command.
activation: on-demand
user-invocable: false
---

# Goal Loops

Use the `ox-plugin-goal` tools to keep long-running autonomous goal loops grounded and easy for the `Stop` verifier to evaluate across rounds.

## Human Control (`/goal`)

Users manage a per-session goal loop with `/goal`:

- `/goal <objective> [--max-rounds N] [--max-hours H] [--max-cost USD]` starts a new active goal and kicks off the first round.
- `/goal status` (or bare `/goal`) displays the current objective, status, round count, elapsed duration, cumulative cost, and progress notes.
- `/goal pause` suspends `Stop` verification until resumed.
- `/goal resume` reactivates a paused goal.
- `/goal clear` removes the session goal state.

## Deferred Model Tools

Load these schemas with `load_tool_schemas` when working inside an active goal loop:

- `goal_status`: Inspect the current objective, remaining round / duration / cost budgets, and prior progress notes.
- `goal_update`: Append a concise factual progress note after completing a milestone or verification check so later rounds and the verifier have durable context.
- `goal_report`: Record a terminal outcome (`completed`, `blocked`, or `impossible`) with a factual summary when you have verified completion or hit an unresolvable blocker.

## Working Guidelines

1. Check `goal_status` if you resume a session or need to confirm remaining budget and recorded notes.
2. Record concrete milestones (such as passing test suites or resolved sub-tasks) with `goal_update` as you go.
3. Call `goal_report` with `status: "blocked"` or `status: "impossible"` immediately if missing credentials, external approvals, or contradictory requirements prevent autonomous progress.
