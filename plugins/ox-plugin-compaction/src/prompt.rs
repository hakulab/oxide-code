//! Compaction prompt resolution and `{{var}}` template rendering.

use std::path::Path;

use indoc::{formatdoc, indoc};
use ox_jsonrpc::RpcError;

const COMPACTION_SECTIONS: &str = indoc! {"
    ## Goal

    What the user is trying to accomplish.

    ## Progress

    Completed work, key decisions, and verified facts.

    ## Remaining

    Open tasks, blockers, and next steps.

    ## Constraints

    Explicit user requirements, conventions, or pitfalls to preserve."
};

const COMPACTION_FORMAT_RULE: &str = "Output only the Markdown sections above without wrapping them in <compaction-summary>, <modified-files>, <read-files>, <active-skills>, or <subagent-outputs> XML tags.";

pub(crate) fn resolve_compaction_prompt(
    cwd: Option<&Path>,
    trusted: bool,
    model: Option<&str>,
    prompt_file: Option<&Path>,
    prompt_override: Option<&str>,
    prompt_append: Option<&str>,
    is_incremental: bool,
) -> Result<String, RpcError> {
    let default_prompt = default_compaction_prompt(is_incremental);
    let cwd_str = cwd.map(|path| path.to_string_lossy());
    let mut vars = vec![("default", default_prompt.as_str())];
    if let Some(cwd_str) = cwd_str.as_deref() {
        vars.push(("cwd", cwd_str));
    }
    if let Some(model) = model {
        vars.push(("model", model));
    }

    let base = resolve_base_prompt(
        cwd,
        trusted,
        prompt_file,
        prompt_override,
        &default_prompt,
        &vars,
    )?;

    if let Some(append) = prompt_append.map(str::trim).filter(|s| !s.is_empty()) {
        let rendered = render_template(append, &vars);
        let base_trimmed = base.trim_end();
        return Ok(format!("{base_trimmed}\n\n{rendered}"));
    }

    Ok(base)
}

fn default_compaction_prompt(is_incremental: bool) -> String {
    if is_incremental {
        formatdoc! {"
            You are updating an existing compaction summary with newly completed conversation turns. Merge the previous summary and the new turns into a single up-to-date structured handoff with these sections:

            {COMPACTION_SECTIONS}

            Drop obsolete details, preserve exact file paths, symbol names, commands, and error messages, and omit raw tool output dumps. {COMPACTION_FORMAT_RULE}
        "
        }
    } else {
        formatdoc! {"
            You are compacting an ongoing coding agent conversation so work can continue without losing critical state. Summarize the conversation into a concise, structured handoff with these sections:

            {COMPACTION_SECTIONS}

            Preserve exact file paths, symbol names, commands, and error messages. Omit raw tool output dumps and redundant chatter. {COMPACTION_FORMAT_RULE}
        "
        }
    }
}

fn resolve_base_prompt(
    cwd: Option<&Path>,
    trusted: bool,
    prompt_file: Option<&Path>,
    prompt_override: Option<&str>,
    default_prompt: &str,
    vars: &[(&str, &str)],
) -> Result<String, RpcError> {
    if trusted && let Some(cwd) = cwd {
        let project_prompt = cwd.join(".ox/prompts/compact.md");
        if project_prompt.is_file()
            && let Some(template) = read_prompt_file(&project_prompt)?
        {
            return Ok(render_template(&template, vars));
        }
    }

    if let Some(prompt_file) = prompt_file {
        let resolved = cwd.map_or_else(|| prompt_file.to_path_buf(), |dir| dir.join(prompt_file));
        if let Some(template) = read_prompt_file(&resolved)? {
            return Ok(render_template(&template, vars));
        }
    }

    if let Some(prompt) = prompt_override.filter(|s| !s.trim().is_empty()) {
        return Ok(render_template(prompt, vars));
    }

    Ok(default_prompt.to_owned())
}

fn read_prompt_file(path: &Path) -> Result<Option<String>, RpcError> {
    let template = std::fs::read_to_string(path).map_err(|err| {
        let display = path.display();
        RpcError::internal_error(format!(
            "failed to read compaction prompt file {display}: {err}"
        ))
    })?;
    Ok((!template.trim().is_empty()).then_some(template))
}

fn render_template(template: &str, vars: &[(&str, &str)]) -> String {
    let mut out = String::with_capacity(template.len());
    let mut i = 0;

    while i < template.len() {
        let rest = &template[i..];

        if let Some(after_escape) = rest.strip_prefix(r"\{{")
            && let Some((_, consumed)) = parse_placeholder(after_escape)
        {
            out.push_str(&rest[1..3 + consumed]);
            i += 3 + consumed;
            continue;
        }

        if let Some(after_open) = rest.strip_prefix("{{")
            && let Some((name, consumed)) = parse_placeholder(after_open)
        {
            if let Some((_, value)) = vars.iter().find(|(key, _)| *key == name) {
                out.push_str(value);
            } else {
                out.push_str(&rest[..2 + consumed]);
            }
            i += 2 + consumed;
            continue;
        }

        let ch = rest
            .chars()
            .next()
            .expect("i is strictly less than template.len()");
        out.push(ch);
        i += ch.len_utf8();
    }

    out
}

fn parse_placeholder(rest: &str) -> Option<(&str, usize)> {
    let close = rest.find("}}")?;
    let inner = &rest[..close];
    let name = inner.trim_matches(' ');
    if name.is_empty()
        || !name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
    {
        return None;
    }
    Some((name, close + 2))
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use indoc::{formatdoc, indoc};
    use tempfile::tempdir;

    use super::{render_template, resolve_compaction_prompt};

    #[test]
    fn resolve_compaction_prompt_follows_precedence_and_workspace_trust() {
        let dir = tempdir().expect("create tempdir");
        let custom_file = dir.path().join("custom.md");
        std::fs::write(&custom_file, "from prompt_file").expect("write custom prompt file");

        let initial_default =
            resolve_compaction_prompt(Some(dir.path()), true, None, None, None, None, false)
                .expect("default initial prompt");

        assert!(initial_default.contains("compacting an ongoing coding agent conversation"));
        assert!(initial_default.contains("## Goal"));
        assert!(initial_default.contains("## Constraints"));
        assert!(initial_default.contains("<compaction-summary>"));

        let incremental_default =
            resolve_compaction_prompt(Some(dir.path()), true, None, None, None, None, true)
                .expect("default incremental prompt");

        assert!(incremental_default.contains("updating an existing compaction summary"));
        assert!(incremental_default.contains("## Goal"));
        assert!(incremental_default.contains("<compaction-summary>"));

        let inline = resolve_compaction_prompt(
            Some(dir.path()),
            true,
            None,
            None,
            Some("inline prompt"),
            None,
            false,
        )
        .expect("inline prompt override");

        assert_eq!(inline, "inline prompt");

        let blank_override = resolve_compaction_prompt(
            Some(dir.path()),
            true,
            None,
            None,
            Some("   \n\t "),
            None,
            false,
        )
        .expect("blank override falls back to default");

        assert_eq!(blank_override, initial_default);

        let from_file = resolve_compaction_prompt(
            Some(dir.path()),
            true,
            None,
            Some(&custom_file),
            Some("inline prompt"),
            None,
            false,
        )
        .expect("prompt_file takes precedence over inline override");

        assert_eq!(from_file, "from prompt_file");

        let project_prompt = dir.path().join(".ox/prompts/compact.md");
        std::fs::create_dir_all(project_prompt.parent().expect("project prompt parent"))
            .expect("create .ox/prompts");
        std::fs::write(&project_prompt, "from project").expect("write project prompt");

        let untrusted_result = resolve_compaction_prompt(
            Some(dir.path()),
            false,
            None,
            Some(&custom_file),
            Some("inline prompt"),
            None,
            false,
        )
        .expect("untrusted workspace must ignore .ox/prompts/compact.md");

        assert_eq!(untrusted_result, "from prompt_file");

        let trusted_result = resolve_compaction_prompt(
            Some(dir.path()),
            true,
            None,
            Some(&custom_file),
            Some("inline prompt"),
            None,
            false,
        )
        .expect("trusted project prompt takes highest precedence");

        assert_eq!(trusted_result, "from project");
    }

    #[test]
    fn resolve_compaction_prompt_falls_through_on_blank_prompt_files() {
        let dir = tempdir().expect("create tempdir");
        let project_prompt = dir.path().join(".ox/prompts/compact.md");
        std::fs::create_dir_all(project_prompt.parent().expect("project prompt parent"))
            .expect("create .ox/prompts");
        std::fs::write(&project_prompt, "  \n\t ").expect("write blank project prompt");
        let custom_file = dir.path().join("custom.md");
        std::fs::write(&custom_file, "from prompt_file").expect("write custom prompt file");

        let from_file = resolve_compaction_prompt(
            Some(dir.path()),
            true,
            None,
            Some(&custom_file),
            Some("inline prompt"),
            None,
            false,
        )
        .expect("blank project prompt falls through to prompt_file");

        assert_eq!(from_file, "from prompt_file");

        std::fs::write(&custom_file, "   \n  ").expect("overwrite custom prompt with whitespace");

        let from_inline = resolve_compaction_prompt(
            Some(dir.path()),
            true,
            None,
            Some(&custom_file),
            Some("inline prompt"),
            None,
            false,
        )
        .expect("blank prompt_file falls through to inline override");

        assert_eq!(from_inline, "inline prompt");
    }

    #[test]
    fn resolve_compaction_prompt_resolves_relative_prompt_file_and_omitted_context() {
        let dir = tempdir().expect("create tempdir");
        let nested = dir.path().join("prompts/custom.md");
        std::fs::create_dir_all(nested.parent().expect("prompts dir")).expect("create prompts dir");
        std::fs::write(&nested, "Relative for {{model}} in {{cwd}}.")
            .expect("write relative prompt");

        let relative = resolve_compaction_prompt(
            Some(dir.path()),
            false,
            Some("test-model"),
            Some(Path::new("prompts/custom.md")),
            None,
            None,
            false,
        )
        .expect("relative prompt_file resolves against cwd");
        let cwd = dir.path().display();

        assert_eq!(relative, format!("Relative for test-model in {cwd}."));

        let without_context = resolve_compaction_prompt(
            None,
            false,
            None,
            None,
            Some("CWD={{cwd}} MODEL={{model}}"),
            None,
            false,
        )
        .expect("omitted cwd and model leave placeholders literal");

        assert_eq!(without_context, "CWD={{cwd}} MODEL={{model}}");
    }

    #[test]
    fn resolve_compaction_prompt_appends_rendered_prompt_append() {
        let dir = tempdir().expect("create tempdir");
        let cwd = dir.path().display();

        let appended = resolve_compaction_prompt(
            Some(dir.path()),
            false,
            Some("test-model"),
            None,
            Some("base prompt"),
            Some("  Keep notes for {{model}} in {{cwd}}.  "),
            false,
        )
        .expect("append prompt");

        assert_eq!(
            appended,
            formatdoc! {"
                base prompt

                Keep notes for test-model in {cwd}."
            }
        );

        let blank_append = resolve_compaction_prompt(
            Some(dir.path()),
            false,
            None,
            None,
            Some("base prompt"),
            Some("   \n\t "),
            false,
        )
        .expect("blank append ignored");

        assert_eq!(blank_append, "base prompt");
    }

    #[test]
    fn resolve_compaction_prompt_errors_on_missing_file() {
        let missing_dir = tempdir().expect("create tempdir for missing file");

        let err = resolve_compaction_prompt(
            Some(missing_dir.path()),
            false,
            None,
            Some(Path::new("missing.md")),
            None,
            None,
            false,
        )
        .expect_err("missing prompt_file should return RPC internal error");

        assert_eq!(err.code, ox_jsonrpc::INTERNAL_ERROR);
        assert!(err.message.contains("missing.md"));
    }

    #[test]
    fn resolve_compaction_prompt_renders_placeholders_and_escapes() {
        let dir = tempdir().expect("create tempdir");
        let cwd = dir.path().display();
        let template = indoc! {r"
            {{default}}

            CWD={{cwd}} MODEL={{model}} ESC=\{{cwd}} UNKNOWN={{unknown}}"
        };

        let rendered = resolve_compaction_prompt(
            Some(dir.path()),
            false,
            Some("test-model"),
            None,
            Some(template),
            None,
            false,
        )
        .expect("render template");

        assert!(rendered.contains("compacting an ongoing coding agent conversation"));
        assert!(rendered.contains(&format!("CWD={cwd}")));
        assert!(rendered.contains("MODEL=test-model"));
        assert!(rendered.contains("ESC={{cwd}}"));
        assert!(rendered.contains("UNKNOWN={{unknown}}"));

        let nonrec = render_template(
            "{{default}}",
            &[("default", "keep {{cwd}} literal"), ("cwd", "/repo")],
        );

        assert_eq!(nonrec, "keep {{cwd}} literal");
    }
}
