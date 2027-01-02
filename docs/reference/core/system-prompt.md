---
title: System Prompt Sections
description: Ordered named prompt sections, AGENTS.md layering, and Markdown prompt overrides.
sidebar:
  order: 4
---

In agent sessions, `ox` assembles the system prompt from ordered sections. You can customize individual sections with `AGENTS.md` files, plugin contributions, or Markdown overrides under `.ox/prompts/`.

[`ox complete`][CLI] skips these layers and sends only `--system` or, if omitted, the active [profile]'s `system_prompt`.

## Named Sections

`ox` registers built-in sections in this order, followed by any sections supplied by active plugins:

| Section         | Purpose                                                                                |
| --------------- | -------------------------------------------------------------------------------------- |
| `instructions`  | Layered `AGENTS.md` files and CLI `--system` instructions                              |
| `profile`       | Active [profile]'s `system_prompt` rendered with `{{cwd}}` and `{{model}}`             |
| `skills`        | Always-active [skill][Skills] bodies and on-demand skill index                         |
| Plugin sections | Static `prompt_sections` from a plugin manifest or [`prompt/sections`][Plugin Methods] |

Updating a section by name replaces it in place while preserving section order, and new section names append at the end. When an active [profile] declares `sections` (allowlist) or `exclude_sections` (denylist), `ox` filters inherited sections while keeping the profile's own `system_prompt` unless CLI `--system` overrides it. When rendering the final system prompt, `ox` trims outer whitespace from each section, skips blank sections, and joins the rest with a blank line (`\n\n`).

## `AGENTS.md` Instruction Loading

Before applying directory overrides, `ox` builds the `instructions` section by joining these sources with a blank line (`\n\n`), from lowest to highest precedence:

1. `AGENTS.md` in bundled packages not listed in [`package_roots`][Package Roots]
2. `<package_root>/AGENTS.md` for each explicit root in list order
3. `<config_root>/AGENTS.md` in the user configuration directory
4. `<workdir>/AGENTS.md` in the active workspace (requires workspace trust, see [Project Trust])
5. CLI `--system` text

`ox` skips missing and whitespace-only files and includes each canonical path only once, at its first occurrence in this order. It warns about unreadable or non-UTF-8 files and continues loading the rest.

## Declarative Directory Overrides

Place `<section-name>.md` files in a `prompts/` directory to replace, extend, add, or remove individual sections. Include `{{default}}` in a file to prepend or append around the built-in section text:

```text
.ox/prompts/
├── instructions.md  # replaces the `instructions` section
└── skills.md        # empty file removes the `skills` section
```

Prompt override directories apply from lowest to highest precedence, deduplicated by canonical path so no directory is applied twice:

1. `prompts/` in bundled packages not listed in [`package_roots`][Package Roots]
2. `<package_root>/prompts/` for each explicit root in list order
3. `<config_root>/prompts/` in the user configuration directory
4. `<workdir>/.ox/prompts/` in the active workspace (requires workspace trust, see [Project Trust])

Directory loading follows these rules:

- Missing directories are ignored without error.
- Only regular `.md` files in the directory are read, sorted by file name.
- An empty or whitespace-only `.md` file removes the matching registered section, and a non-empty file replaces it.
- Non-empty files whose stem does not match a registered section register a new section in file-name order with `{{default}}` bound to `""`, while empty or whitespace-only unknown files are skipped.
- Unreadable directories or non-UTF-8 override files log a warning and continue to sibling directories.

## Template Placeholders

Declarative prompt overrides, profile `system_prompt` bodies, and custom [compaction][Compaction] prompts expand `{{...}}` placeholders before replacing a section or system prompt.

- **Syntax**: Placeholders use `{{name}}` with lowercase ASCII letters, digits, or underscores (`[a-z0-9_]+`) and optional ASCII spaces inside the braces.
- **Escaping**: Prefix a valid placeholder with a backslash (`\{{name}}`) to emit literal `{{name}}` without the backslash.
- **Single-pass rendering**: Substituted values are emitted directly without re-scanning, so placeholder syntax inside a variable value stays literal.
- **Unknown or invalid placeholders**: Unrecognized names and non-matching syntax are preserved verbatim.

| Placeholder   | Description                                                                  |
| ------------- | ---------------------------------------------------------------------------- |
| `{{default}}` | Existing section content (or the built-in compaction prompt) before override |
| `{{cwd}}`     | Active workspace directory path                                              |
| `{{model}}`   | Active model identifier when available                                       |

[CLI]: cli.md#ox-complete
[Compaction]: compaction.md
[Package Roots]: ../extensions/packages.md#package-roots
[Plugin Methods]: ../plugins/methods.md#promptsections
[profile]: configuration.md#profiles
[Project Trust]: trust.md
[Skills]: ../extensions/skills.md
