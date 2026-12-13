---
title: Skills
description: Skill discovery, progressive disclosure, and auto-loading via SKILL.md.
---

`ox-core` discovers `SKILL.md` skill files from ordered search roots and exposes them through progressive disclosure and deterministic auto-loading.

## Search Roots

`ox` discovers skills across ordered roots so project-local, user, and package skills override bundled defaults on name collision:

1. `<cwd>/.agents/skills` and `<cwd>/.ox/skills` (requires workspace trust, see [Project Trust])
2. `<config-root>/skills` when `-c` / `--config` or `OX_CONFIG` selects a custom configuration root
3. `$XDG_CONFIG_HOME/ox/skills`
4. `<package_root>/skills` from configured `package_roots` in reverse list order (see [Package Roots])
5. `$XDG_DATA_HOME/ox/skills` (bundled skills installed into the XDG data directory, such as via Home Manager)
6. `<dir>/ox/skills` for each entry in `$XDG_DATA_DIRS` (such as wrapped Nix packages)
7. `<exe-dir>/../share/ox/skills` (bundled skills from Homebrew or FHS installs)
8. `<exe-dir>/skills` (bundled skills alongside `ox` from extracted release tarballs)

Official bundled skills live under the top-level `skills/` directory (including `/feedback` for filing bug reports and feature requests) and ship with `ox` packages. Missing roots, unreadable directories, and malformed `SKILL.md` files are skipped without aborting discovery.

## Skill File Format

Each skill lives in `<root>/<dir>/SKILL.md` and begins with a `---` [YAML 1.2] frontmatter block defining `name`, `description`, and optional activation and matcher fields:

```markdown
---
name: rust-review
description: Check Rust changes for idioms, error handling, and test coverage.
activation: on-demand
on-files: ['*.rs', 'Cargo.toml']
on-tools: ['edit', 'write']
---

# Rust Review

Run `cargo clippy --all-targets -- -D warnings` before approving changes.
```

| Field            | Type              | Default                              | Description                                                             |
| ---------------- | ----------------- | ------------------------------------ | ----------------------------------------------------------------------- |
| `name`           | `string`          | Required                             | Unique skill identifier                                                 |
| `description`    | `string`          | Required                             | Short summary rendered in the system prompt index                       |
| `activation`     | `string`          | `on-demand`                          | `on-demand` or `always` (auto-injected into the system prompt at start) |
| `on-files`       | `list` / `string` | None                                 | File globs matched against `path` / `file_path` tool arguments          |
| `on-tools`       | `list` / `string` | None                                 | Tool name globs matched before tool execution                           |
| `user-invocable` | `boolean`         | `true` for `on-demand`, else `false` | Whether the TUI exposes the skill as a `/<name>` slash command          |

List fields accept YAML sequences or comma-separated strings. Unknown frontmatter keys are ignored. Invalid `activation` or `user-invocable` values fail parsing.

## Progressive Disclosure and Auto-Loading

- **Prompt index**: `SkillRegistry::prompt_index` returns `None` when no on-demand skills are registered, or a deterministic `- <name>: <description>` list of on-demand skills for system prompt injection (excluding `activation: always` skills).
- **On-demand loading**: `LoadSkillTool` implements `Tool` under the name `load_skill` with schema `{ "name": string }`. Calling it reads the matching `SKILL.md` file from disk, strips its frontmatter, and returns the Markdown body. Unknown skill names return a tool error.
- **Session-start injection**: `SkillRegistry::always_active_prompt` renders `<skill name="...">...</skill>` blocks for all `activation: always` skills in deterministic name order. `ox` places these blocks before the on-demand index inside the `skills` section of `SystemPromptBuilder` so `prompts/skills.md` overrides apply uniformly, and `Agent` pre-marks them as loaded so `on-files` and `on-tools` matchers do not re-inject them.
- **Matcher-driven injection**: Before each tool executes, `Agent` evaluates `on-files` against the tool call's `path` / `file_path` argument and `on-tools` against the tool name. Matching skills not yet loaded are injected into the tool context and marked loaded so each skill is injected at most once per session.
- **User-invocable slash commands**: Calling `CommandRegistry::register_skills` or `App::with_skills` in `ox-tui` registers every skill with `user-invocable: true` as `/<name>` with its frontmatter description, skipping names that collide with existing commands or aliases. Dispatching `/<name> [args]` loads the skill body, wraps it in `<skill name="...">...</skill>` with any trailing user arguments, and returns `CommandEffect::SubmitPrompt`.

[Package Roots]: ../core/configuration.md#package-roots
[Project Trust]: ../core/trust.md
[YAML 1.2]: https://yaml.org/spec/1.2.2/
