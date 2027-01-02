---
title: Skills
description: Skill discovery, progressive disclosure, and auto-loading via SKILL.md.
sidebar:
  order: 2
---

`ox` discovers `SKILL.md` skill files through the official [`ox-plugin-skills`][Official Plugins] plugin from ordered search roots and exposes them through progressive disclosure, slash commands, inline triggers, and deterministic auto-loading.

## Search Roots

`ox` discovers skills across ordered roots so project-local, user, and package skills override bundled defaults on name collision:

1. `<cwd>/.agents/skills` and `<cwd>/.ox/skills` (requires workspace trust, see [Project Trust])
2. `<config-root>/skills` when `--config` or `OX_CONFIG` selects a custom configuration root
3. `$XDG_CONFIG_HOME/ox/skills`
4. `~/.config/ox/skills` (fallback when `$XDG_CONFIG_HOME` differs from `~/.config`)
5. `~/.agents/skills`
6. `<package_root>/skills` from configured `package_roots` in reverse list order (see [Package Roots])
7. `<bundled_package>/skills` from auto-discovered bundled resource packages (see [Bundled Resource Packages])

Bundled skills ship in auto-discovered resource packages (see [Bundled Resource Packages]). Missing roots, unreadable directories, and malformed `SKILL.md` files are skipped without aborting discovery.

## Skill File Format

Each skill lives in `<root>/<dir>/SKILL.md` and begins with a `---` [YAML 1.2] frontmatter block defining `name`, `description`, and optional activation and matcher fields:

```markdown
---
name: rust-review
description: Check Rust changes for idioms, errors, and test coverage.
activation: on-demand
on-files: ['*.rs', 'Cargo.toml']
on-tools: ['edit', 'write']
---

# Rust Review

Run `cargo clippy --all-targets -- -D warnings` before approving changes.
```

| Field            | Type              | Default                              | Description                                                                                      |
| ---------------- | ----------------- | ------------------------------------ | ------------------------------------------------------------------------------------------------ |
| `name`           | `string`          | Required                             | Unique skill identifier                                                                          |
| `description`    | `string`          | Required                             | Short summary rendered in the system prompt index                                                |
| `activation`     | `string`          | `on-demand`                          | `on-demand` or `always` (auto-injected into the system prompt at start)                          |
| `on-files`       | `list` / `string` | None                                 | File globs matched against non-directory `path` / `file_path` arguments on successful tool calls |
| `on-tools`       | `list` / `string` | None                                 | Tool name globs matched on successful tool calls                                                 |
| `on-match`       | `string`          | `all`                                | How `on-files` and `on-tools` combine when both are set: `all` (both) or `any` (either)          |
| `user-invocable` | `boolean`         | `true` for `on-demand`, else `false` | Whether the TUI exposes the skill as a `/<name>` slash command                                   |

List fields accept YAML sequences or comma-separated strings. Unknown frontmatter keys are ignored. Invalid `activation`, `on-match`, or `user-invocable` values fail parsing.

## Progressive Disclosure and Auto-Loading

- **Prompt index**: When on-demand skills are registered, `ox` injects a deterministic `- <name>: <description>` list into the system prompt (excluding `activation: always` skills), and omits the index when none exist.

- **On-demand loading**: `ox-plugin-skills` registers the `load_skill` tool, which accepts `{ "name": string }` and reads the matching `SKILL.md` without its frontmatter. The tool wraps the Markdown body in a `<skill name="...">` block and attaches a `skill:<name>` context tag so active history tracks loaded skills. Unknown skill names return a tool error.

- **Session-start injection**: `ox-plugin-skills` renders `<skill name="...">...</skill>` blocks for `activation: always` skills and any profile `pinned_context` skills in name order before the on-demand index in the `skills` [prompt section][System Prompt] (so `prompts/skills.md` overrides apply uniformly), and returns their `skill:<name>` context tags so matchers do not re-inject them.

- **Matcher-driven injection**: Evaluated through a `PostToolUse` hook after each successful tool call:

  - `on-files` matches against `path` / `file_path` arguments pointing to files (skipping directories), and `on-tools` matches against the tool name.
  - When both `on-files` and `on-tools` are set, `on-match` controls combination (`all` by default requires both, `any` fires on either). When only one matcher is set, `on-match` has no effect.
  - Unloaded matching skills append to the tool result with `context_tags` and deduplicate across active uncompacted history, while compacted-away skills re-fire after compaction unless preserved by `PreCompact` (see [Compaction]).

- **User-invocable slash commands and inline triggers**: `ox-plugin-skills` registers each `user-invocable: true` skill as a plugin command (`/skills:<name>` or unique bare `/<name>`) advertising `inline_trigger` (default `"$"`), plus a `/skills` listing command. Running `/<name> [args]` wraps the body in `<skill name="...">...</skill>` with any trailing arguments and submits it as a prompt with its `skill:<name>` context tag, and inline `$<name>` tokens expand in `UserPromptSubmit`.

[Bundled Resource Packages]: packages.md#bundled-resource-packages
[Compaction]: ../core/compaction.md#deterministic-preservation
[Official Plugins]: ../plugins/index.md
[Package Roots]: packages.md#package-roots
[Project Trust]: ../core/trust.md
[System Prompt]: ../core/system-prompt.md
[YAML 1.2]: https://yaml.org/spec/1.2.2/
