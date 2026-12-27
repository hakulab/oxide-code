---
title: Skills
description: Skill discovery, progressive disclosure, and auto-loading via SKILL.md.
sidebar:
  order: 2
---

`ox` discovers `SKILL.md` skill files from ordered search roots and exposes them through progressive disclosure and deterministic auto-loading.

## Search Roots

`ox` discovers skills across ordered roots so project-local, user, and package skills override bundled defaults on name collision:

1. `<cwd>/.agents/skills` and `<cwd>/.ox/skills` (requires workspace trust, see [Project Trust])
2. `<config-root>/skills` when `--config` or `OX_CONFIG` selects a custom configuration root
3. `$XDG_CONFIG_HOME/ox/skills`
4. `~/.config/ox/skills` (fallback when `$XDG_CONFIG_HOME` differs from `~/.config`)
5. `~/.agents/skills`
6. `<package_root>/skills` from configured `package_roots` in reverse list order (see [Package Roots])
7. `<bundled_package>/skills` from auto-discovered bundled resource packages (see [Bundled Resource Packages])

Official bundled resources live in the `packages/default/` native resource package and ship with `ox` packages. The bundled `/feedback` skill files bug reports and feature requests, `/insights` analyzes local sessions incrementally to surface friction patterns and `AGENTS.md` suggestions, and the model-only `goal` skill guides `ox-plugin-goal` loops. Missing roots, unreadable directories, and malformed `SKILL.md` files are skipped without aborting discovery.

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
- **On-demand loading**: The built-in `load_skill` tool accepts `{ "name": string }` and reads the matching `SKILL.md` without its frontmatter. The agent wraps the Markdown body in a `<skill name="...">` block identifying the skill actually loaded, including when a hook redirects the call. Unknown skill names return a tool error.
- **Session-start injection**: `ox` renders `<skill name="...">...</skill>` blocks for `activation: always` skills in name order before the on-demand index in the `skills` [prompt section][System Prompt] (so `prompts/skills.md` overrides apply uniformly), and pre-marks them loaded so matchers do not re-inject them.
- **Matcher-driven injection**: After a tool call succeeds, `ox` evaluates `on-files` against the tool call's `path` / `file_path` argument when it points to a file, skipping directory paths, and evaluates `on-tools` against the tool name. When both `on-files` and `on-tools` are configured, `on-match` controls how they combine: `all` (the default) requires both to match, and `any` fires when either matches. When only one matcher is configured, `on-match` has no effect. Unloaded matching skills are appended to the tool result and deduplicated across active uncompacted history, while compacted-away skills re-fire after compaction (see [Compaction]).
- **User-invocable slash commands**: The interactive TUI registers each `user-invocable: true` skill as `/<name>` with its frontmatter description, skipping collisions with existing [commands][Commands] or aliases. Running `/<name> [args]` wraps the body in `<skill name="...">...</skill>` with any trailing arguments and submits it as a prompt.

[Bundled Resource Packages]: ../core/configuration.md#bundled-resource-packages
[Commands]: ../tui/commands.md
[Compaction]: ../core/compaction.md#deterministic-preservation
[Package Roots]: ../core/configuration.md#package-roots
[Project Trust]: ../core/trust.md
[System Prompt]: ../core/system-prompt.md
[YAML 1.2]: https://yaml.org/spec/1.2.2/
