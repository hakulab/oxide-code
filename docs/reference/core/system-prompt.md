---
title: System Prompt Sections
description: Ordered named prompt sections assembled via SystemPromptBuilder and Markdown overrides.
---

`ox-core` assembles system prompts from an ordered list of named sections (`PromptSection`) via `SystemPromptBuilder`. Callers can override individual sections programmatically or from a directory of Markdown files without replacing the entire prompt.

## Named Sections

Common section names follow a predictable order:

| Section        | Purpose                                               |
| -------------- | ----------------------------------------------------- |
| `identity`     | Agent role, persona, and core behavioral rules        |
| `tools`        | Tool usage guidance and environment constraints       |
| `skills`       | Always-active skill bodies and on-demand skill index  |
| `instructions` | Project-level instructions and repository conventions |
| `memory`       | Project memory index and recall guidance              |

`SystemPromptBuilder::with_section` appends a new section or replaces an existing section in place, preserving render order. `render()` trims outer whitespace from each section, skips blank sections, and joins the rest with a blank line (`\n\n`).

## `AGENTS.md` Instruction Loading

The `instructions` section is assembled before directory overrides run by concatenating `AGENTS.md` files from lowest to highest precedence, followed by `--system` when provided, joined with `\n\n`:

1. `<package_root>/AGENTS.md` for each configured package root in list order (see [Package Roots]).
2. `<config_root>/AGENTS.md` in the user configuration directory.
3. `<workdir>/AGENTS.md` in the active workspace (requires workspace trust, see [Project Trust]).
4. Explicit `--system` text passed on the CLI.

Missing and whitespace-only files are skipped. Files resolving to the same canonical path are included once (first-seen wins), and unreadable or non-UTF-8 files log a warning without blocking sibling files.

## Programmatic Overrides

Use `SystemPromptBuilder::apply_override(name, SectionOverride)` to modify a registered section:

| Variant           | Effect                                                          |
| ----------------- | --------------------------------------------------------------- |
| `Replace(String)` | Replaces the section body with new content                      |
| `Append(String)`  | Appends content after the existing body (separated by `\n\n`)   |
| `Prepend(String)` | Prepends content before the existing body (separated by `\n\n`) |
| `Remove`          | Removes the section from the rendered prompt                    |

`apply_override` returns `true` when a matching section exists and `false` otherwise.

## Declarative Directory Overrides

Use `SystemPromptBuilder::apply_overrides_from_dir(dir, vars)` to load `<section-name>.md` files from a directory:

```text
.ox/prompts/
├── identity.md      # replaces the `identity` section
└── tools.md         # empty file removes the `tools` section
```

Prompt override directories apply from lowest to highest precedence, deduplicated by canonical path so no directory is applied twice:

1. `<package_root>/prompts/` for each configured package root in list order (see [Package Roots]).
2. `<config_root>/prompts/` in the user configuration directory.
3. `<workdir>/.ox/prompts/` in the active workspace (requires workspace trust via `--trust` or `trusted.toml`, see [Project Trust]).

Directory loading follows these rules:

- Missing directories are ignored and return `Ok(0)`.
- Only regular `.md` files in `dir` are read, sorted by file name.
- An empty or whitespace-only `.md` file removes the matching registered section, and a non-empty file replaces it.
- Non-empty files whose stem does not match a registered section register a new section in file-name order with `{{default}}` bound to `""`, while empty or whitespace-only unknown files are skipped.
- Unreadable directories or non-UTF-8 override files log a warning and continue to sibling directories.

## Template Placeholders

Declarative prompt overrides and custom compaction prompts are rendered through `render_template` before replacing a section or system prompt.

- **Syntax**: Placeholders use `{{name}}` with lowercase ASCII letters, digits, or underscores (`[a-z0-9_]+`) and optional ASCII spaces inside the braces (such as `{{ default }}`).
- **Escaping**: Prefix a valid placeholder with a backslash (`\{{name}}`) to emit literal `{{name}}` without the backslash.
- **Single-pass rendering**: Substituted values are emitted directly without re-scanning, so placeholder syntax inside a variable value stays literal.
- **Unknown or invalid placeholders**: Unrecognized names and non-matching syntax (such as `{{ matrix.os }}`, `{{UPPER}}`, or unclosed `{{x`) are preserved verbatim.

| Placeholder   | Description                                                                  |
| ------------- | ---------------------------------------------------------------------------- |
| `{{default}}` | Existing section content (or the built-in compaction prompt) before override |
| `{{cwd}}`     | Active workspace directory path                                              |
| `{{model}}`   | Active model identifier when available                                       |

[Package Roots]: configuration.md#package-roots
[Project Trust]: trust.md
