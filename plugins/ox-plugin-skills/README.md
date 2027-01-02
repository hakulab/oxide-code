# ox-plugin-skills

`ox-plugin-skills` is the official `SKILL.md` plugin for `oxide-code`. It discovers skills across project, user, global, and resource-package directories, exposes on-demand loading via `load_skill`, expands inline `$skill` triggers and `on-tools` / `on-files` matchers through lifecycle hooks, registers slash commands for `user-invocable` skills, and preserves active on-demand skills across conversation compaction. See [Skills] for `SKILL.md` frontmatter and activation semantics.

## Building

```bash
cargo build --release -p ox-plugin-skills
nix build '.#ox-plugin-skills'
```

## Configuration

`ox` auto-enables `ox-plugin-skills` under `name = "skills"` whenever the binary is installed, injecting workspace `cwd`, trust state, `user_skills_dir`, `package_skill_dirs`, and `inline_trigger` from `[tui.input.triggers].skill` into `initialize`.

To disable auto-enablement:

```toml title="config.toml"
[[plugins]]
name = "skills"
enabled = false
```

See [Official Plugins] for binary discovery and override rules.

## Protocol Behavior

- **`initialize`**: Accepts `cwd`, `trusted`, `user_skills_dir`, `package_skill_dirs`, `include_global_roots`, and `inline_trigger` in `config`. Trust gating fails closed unless `trusted == true`. Returns a manifest named `"skills"` with `dynamic_commands`, `dynamic_prompt_sections`, the `load_skill` tool, slash commands for the skills listing and every `user-invocable` skill (carrying `inline_trigger`), `UserPromptSubmit` and `PreCompact` hooks, a conditional `PostToolUse` hook when at least one skill declares `on-tools` or `on-files`, and a `"skills"` service status entry reporting discovered count and diagnostics.

- **`prompt/sections`**: Renders the `"skills"` system prompt section with `activation: always` skills, any requested `pinned_context` skills, and the on-demand skill index, returning `"skill:<name>"` in `context_tags` for every preloaded skill.

- **`tool/call`**: Handles `load_skill` (`name`), returning the `<skill name="...">` body, Markdown tool display metadata, and `context_tags: ["skill:<name>"]`.

- **`hook/invoke`**:

  - `UserPromptSubmit`: Scans the prompt for unique `user-invocable` `<inline_trigger><name>` tokens not already in `active_context_tags`, returning `<skill>` blocks and `"skill:<name>"` tags.
  - `PostToolUse`: Matches successful tool calls against `on-tools` and `on-files` globs, skipping skills already in `active_context_tags`, and returns `<skill>` blocks and `"skill:<name>"` tags.
  - `PreCompact`: Preserves active on-demand skills from `active_context_tags` (matching both `"skill:<name>"` and legacy bare `"<name>"` tags, excluding `always` and `pinned_context` skills) in a fair-budget `<active-skills>` block via `preservedContext` and `preservedContextTags`.

- **`command/list` and `command/invoke`**: Advertises `/skills` (or `/list` if a skill is named `skills`) for a Markdown skill inventory and `/<name>` (`Prompt` mode with `context_tags`) for every `user-invocable` skill.

- **`shutdown`**: Replies `{}` and exits cleanly.

[Official Plugins]: ../../docs/reference/plugins/index.md
[Skills]: ../../docs/reference/extensions/skills.md
