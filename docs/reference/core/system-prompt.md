---
title: System Prompt Sections
description: Ordered named prompt sections, AGENTS.md layering, and Markdown prompt overrides.
sidebar:
  order: 4
---

`ox` assembles system prompts from an ordered list of named sections. You can customize individual sections through `AGENTS.md` layering, plugin prompt sections, or Markdown override files under `.ox/prompts/` without replacing the entire prompt.

## Named Sections

`ox` registers built-in sections in this order, followed by any sections supplied by active plugins:

| Section         | Purpose                                                              |
| --------------- | -------------------------------------------------------------------- |
| `instructions`  | Layered `AGENTS.md` files and explicit CLI `--system` text           |
| `skills`        | Always-active skill bodies and on-demand skill index                 |
| Plugin sections | Static `prompt_sections` from a plugin manifest or `prompt/sections` |

Updating a section by name replaces it in place while preserving section order, and new section names append at the end. When rendering the final system prompt, `ox` trims outer whitespace from each section, skips blank sections, and joins the rest with a blank line (`\n\n`).

## `AGENTS.md` Instruction Loading

The `instructions` section is assembled before directory overrides run by concatenating `AGENTS.md` files from lowest to highest precedence, followed by `--system` when provided, joined with `\n\n`:

1. `<package_root>/AGENTS.md` for each configured package root in list order (see [Package Roots]).
2. `<config_root>/AGENTS.md` in the user configuration directory.
3. `<workdir>/AGENTS.md` in the active workspace (requires workspace trust, see [Project Trust]).
4. Explicit `--system` text passed on the CLI.

Missing and whitespace-only files are skipped. Files resolving to the same canonical path are included once (first-seen wins), and unreadable or non-UTF-8 files log a warning without blocking sibling files.

## Programmatic Overrides

Each registered section supports four override operations:

| Operation | Effect                                                          |
| --------- | --------------------------------------------------------------- |
| Replace   | Replaces the section body with new content                      |
| Append    | Appends content after the existing body (separated by `\n\n`)   |
| Prepend   | Prepends content before the existing body (separated by `\n\n`) |
| Remove    | Removes the section from the rendered prompt                    |

## Declarative Directory Overrides

Place `<section-name>.md` files in a `prompts/` directory to replace, add, or remove individual sections:

```text
.ox/prompts/
├── instructions.md  # replaces the `instructions` section
└── skills.md        # empty file removes the `skills` section
```

Prompt override directories apply from lowest to highest precedence, deduplicated by canonical path so no directory is applied twice:

1. `<package_root>/prompts/` for each configured package root in list order (see [Package Roots]).
2. `<config_root>/prompts/` in the user configuration directory.
3. `<workdir>/.ox/prompts/` in the active workspace (requires workspace trust, see [Project Trust]).

Directory loading follows these rules:

- Missing directories are ignored without error.
- Only regular `.md` files in the directory are read, sorted by file name.
- An empty or whitespace-only `.md` file removes the matching registered section, and a non-empty file replaces it.
- Non-empty files whose stem does not match a registered section register a new section in file-name order with `{{default}}` bound to `""`, while empty or whitespace-only unknown files are skipped.
- Unreadable directories or non-UTF-8 override files log a warning and continue to sibling directories.

## Template Placeholders

Declarative prompt overrides and custom compaction prompts expand `{{...}}` placeholders before replacing a section or system prompt.

- **Syntax**: Placeholders use `{{name}}` with lowercase ASCII letters, digits, or underscores (`[a-z0-9_]+`) and optional ASCII spaces inside the braces.
- **Escaping**: Prefix a valid placeholder with a backslash (`\{{name}}`) to emit literal `{{name}}` without the backslash.
- **Single-pass rendering**: Substituted values are emitted directly without re-scanning, so placeholder syntax inside a variable value stays literal.
- **Unknown or invalid placeholders**: Unrecognized names and non-matching syntax are preserved verbatim.

| Placeholder   | Description                                                                  |
| ------------- | ---------------------------------------------------------------------------- |
| `{{default}}` | Existing section content (or the built-in compaction prompt) before override |
| `{{cwd}}`     | Active workspace directory path                                              |
| `{{model}}`   | Active model identifier when available                                       |

[Package Roots]: configuration.md#package-roots
[Project Trust]: trust.md
