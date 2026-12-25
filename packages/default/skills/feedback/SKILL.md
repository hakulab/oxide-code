---
name: feedback
description: >-
  Gather safe, redacted diagnostics and file a bug report or feature request on
  hakulab/oxide-code after confirming with the user.
activation: on-demand
user-invocable: true
---

# Feedback

File a bug report or feature request on `hakulab/oxide-code` with safe, redacted diagnostics and explicit user confirmation.

## Workflow

1. **Classify and clarify.**

   Determine whether this is a bug report (`bug`) or a feature request (`enhancement`). For bugs, clarify actual behavior, expected behavior, and minimal reproduction steps. For feature requests, clarify the problem, proposed behavior, and alternatives considered.

2. **Collect safe diagnostics for bug reports.**

   Skip this step for feature requests unless environment details are relevant. Run only read-only commands:

   - Version (uses `OX_VERSION` from the running `ox` binary when set, falling back to `ox --version` on `PATH`):

     ```bash
     if [ -n "${OX_VERSION:-}" ]; then
       printf 'ox %s\n' "$OX_VERSION"
     else
       ox --version 2>&1
     fi
     ```

   - OS and architecture: `uname -srm`, plus `sw_vers -productVersion` on macOS or `PRETTY_NAME` from `/etc/os-release` on Linux. Note the install method if known.

   - Terminal and multiplexer: `$TERM_PROGRAM`, `$TERM_PROGRAM_VERSION`, `$TERM`, and whether `$TMUX` or `$ZELLIJ` is set. Never include raw `$TMUX` socket paths.

   - Log tail: last 40 to 60 relevant `WARN` or `ERROR` lines from `${XDG_STATE_HOME:-$HOME/.local/state}/ox/logs/ox.log` if it exists.

3. **Redact secrets before drafting.**

   - Never read or include `config.toml`, `api_key_file`, `auth_command` outputs, `env` or `printenv` dumps, or `sessions.db`.
   - Replace `$HOME` prefixes with `~` in all diagnostic output and log lines.
   - Scrub API keys, bearer tokens, GitHub or Slack tokens, and private hostnames or internal URLs.

4. **Check for duplicate open issues.**

   - When `gh` is available and authenticated, search open issues with keywords from the report:

     ```bash
     gh issue list \
       --repo hakulab/oxide-code \
       --state open \
       --search "<keywords>" \
       --limit 5 \
       --json number,title,url
     ```

   - When `gh` is unavailable or unauthenticated, check for a configured GitHub MCP server with an issue search or listing tool (such as `search_issues` or `list_issues`), load its schema with `load_tool_schemas` if deferred, and search open issues on `hakulab/oxide-code`.

   - If neither is available, skip duplicate search and continue to step 5.

   If a matching issue exists, show its number, title, and URL, and offer to comment on it.

5. **Draft the issue.**

   Use a concise, scoped title without a `[Bug]` or `[Feature]` prefix, and use these exact headings and template field IDs:

   - **Bug report** (`bug` label, `bug_report.yml`):

     - `version`: `### ox version`
     - `environment`: `### OS and terminal`
     - `summary`: `### What happened?`
     - `steps`: `### Reproduction steps`
     - `logs`: `### Redacted log excerpt`

   - **Feature request** (`enhancement` label, `feature_request.yml`):

     - `problem`: `### Problem or use case`
     - `proposal`: `### Proposed behavior`
     - `alternatives`: `### Alternatives considered`
     - `context`: `### Additional context`

6. **Confirm before submitting.**

   Show the user the proposed title, label, and full Markdown body with the redacted log excerpt. Never create an issue or post a comment without explicit approval.

7. **Submit.**

   - When `gh` is available and authenticated, submit via standard input:

     ```bash
     gh issue create \
       --repo hakulab/oxide-code \
       --title "<title>" \
       --label "<label>" \
       --body-file -
     ```

   - When `gh` is unavailable or unauthenticated and a configured GitHub MCP server provides an issue-creation tool (such as `issue_write` or `create_issue`), load its schema with `load_tool_schemas` if deferred, and submit the approved title, label, and Markdown body to `hakulab/oxide-code`.

   - When neither `gh` nor a GitHub MCP issue-creation tool is available, print the Markdown body and a prefilled GitHub new-issue URL using the matching `template` and URL-encoded `title` and field IDs from step 5. Omit `logs` from the URL if it would exceed ~4000 characters, and ask the user to paste the redacted log excerpt from the printed body.
