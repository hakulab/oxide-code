# Skills

`ox-core` discovers `SKILL.md` skill files from ordered search roots and exposes them to the model through progressive disclosure: a compact system-prompt index plus the on-demand `load_skill` tool.

## Search Roots

`SkillRegistry::default_roots` scans directories in precedence order, so project-local skills override global skills on name collision:

1. `<cwd>/.agents/skills`
2. `<cwd>/.ox/skills`
3. `$XDG_CONFIG_HOME/ox/skills`
4. `~/.config/ox/skills`

`SkillRegistry::discover_with_defaults` appends any caller-supplied extra roots after the default roots. Missing roots, unreadable directories, and malformed `SKILL.md` files are skipped without aborting discovery.

## Skill File Format

Each skill lives in `<root>/<dir>/SKILL.md` and begins with a `---` YAML frontmatter block defining `name` and `description`:

```markdown
---
name: rust-review
description: Check Rust changes for idioms, error handling, and test coverage.
---

# Rust Review

Run `cargo clippy --all-targets -- -D warnings` before approving changes.
```

| Field         | Required | Notes                                                    |
| ------------- | -------- | -------------------------------------------------------- |
| `name`        | Yes      | Unique skill identifier (single-line, quoted / unquoted) |
| `description` | Yes      | Short summary rendered in the system prompt index        |

Unknown frontmatter keys and `#` comment lines are ignored.

## Progressive Disclosure

- **Prompt index**: `SkillRegistry::prompt_index` returns `None` when no skills are registered, or a deterministic `- <name>: <description>` list for system prompt injection without embedding full skill bodies.
- **On-demand loading**: `LoadSkillTool` implements `Tool` under the name `load_skill` with schema `{ "name": string }`. Calling it reads the matching `SKILL.md` file from disk, strips its frontmatter, and returns the Markdown body. Unknown skill names return a tool error.
