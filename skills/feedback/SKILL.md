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

1. **Classify and clarify the request.**

   - Determine whether the user is filing a bug report (`bug`) or a feature request (`enhancement`).
   - For a bug report, clarify the actual behavior, expected behavior, and minimal reproduction steps.
   - For a feature request, clarify the problem or use case, proposed behavior, alternatives considered, and any additional context.

2. **Collect safe diagnostics for bug reports.**

   Skip this step for feature requests unless environment details are directly relevant. Run only read-only commands:

   - Version: `ox --version`.
   - OS and architecture: `uname -srm`, plus `sw_vers -productVersion` on macOS or `PRETTY_NAME` from `/etc/os-release` on Linux. Note the install method (Nix, Homebrew, release tarball, or source build) if known.
   - Terminal and multiplexer: read `$TERM_PROGRAM`, `$TERM_PROGRAM_VERSION`, and `$TERM`, plus boolean presence of `$TMUX` or `$ZELLIJ`. Never include raw `$TMUX` socket paths.
   - Log tail: inspect the last 40 to 60 relevant `WARN` or `ERROR` lines from `${XDG_STATE_HOME:-$HOME/.local/state}/ox/logs/ox.log` when the file exists.

3. **Redact secrets before drafting.**

   - Never read or include `config.toml`, `api_key_file`, `auth_command` outputs, `env` or `printenv` dumps, or `sessions.db`.
   - Replace `$HOME` prefixes with `~` across all diagnostic output and log lines.
   - Scrub any remaining API keys, bearer tokens, GitHub or Slack tokens (`ghp_`, `github_pat_`, `xox*`), and private hostnames or internal URLs.

4. **Check for duplicate open issues.**

   When `gh` is available and authenticated, search open issues with keywords from the report:

   ```bash
   gh issue list \
     --repo hakulab/oxide-code \
     --state open \
     --search "<keywords>" \
     --limit 5 \
     --json number,title,url
   ```

   If a matching issue already exists, show its number, title, and URL, and offer to add a comment to it.

5. **Draft the issue using the repository templates.**

   Use a concise, scoped title without a `[Bug]` or `[Feature]` prefix, and match the exact section headings from `.github/ISSUE_TEMPLATE/`:

   - **Bug report** (`bug` label, matching `bug_report.yml` field IDs `version`, `environment`, `summary`, `steps`, `logs`):

     - `### ox version`
     - `### OS and terminal`
     - `### What happened?`
     - `### Reproduction steps`
     - `### Redacted log excerpt`

   - **Feature request** (`enhancement` label, matching `feature_request.yml` field IDs `problem`, `proposal`, `alternatives`, `context`):

     - `### Problem or use case`
     - `### Proposed behavior`
     - `### Alternatives considered`
     - `### Additional context`

6. **Confirm before submitting.**

   Display the exact proposed title, label (`bug` or `enhancement`), and full Markdown body (including the redacted log excerpt) to the user. Never create an issue or post a comment without explicit approval.

7. **Submit with a clean fallback.**

   - When `gh` is available and authenticated, submit via standard input:

     ```bash
     gh issue create \
       --repo hakulab/oxide-code \
       --title "<title>" \
       --label "<label>" \
       --body-file -
     ```

   - When `gh` is unavailable or unauthenticated, print the copy-pasteable Markdown body and a prefilled GitHub new-issue URL targeting `template=bug_report.yml` or `template=feature_request.yml` with URL-encoded field IDs (`title`, `version`, `environment`, `summary`, `steps` for bugs, or `title`, `problem`, `proposal`, `alternatives`, `context` for feature requests). Omit `logs` from the URL when including it would exceed safe URL length (~4000 characters), and tell the user to paste the redacted log excerpt from the printed Markdown body.
