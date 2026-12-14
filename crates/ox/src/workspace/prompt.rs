//! Skill discovery and system prompt assembly.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use ox_core::agent::SystemPromptRefresher;
use ox_core::prompt::{
    AGENTS_FILENAME, PromptSection, PromptTokenBreakdown, SystemPromptBuilder, load_instructions,
};
use ox_core::skills::SkillRegistry;
use ox_core::trust::TrustDecision;
use ox_sys::xdg;

pub(super) struct SystemPromptInputs {
    pub(super) workdir: PathBuf,
    pub(super) trust: TrustDecision,
    pub(super) model: Option<String>,
    pub(super) instruction_files: Vec<PathBuf>,
    pub(super) explicit_system: Option<String>,
    pub(super) skills: Arc<SkillRegistry>,
    pub(super) plugin_sections: Vec<PromptSection>,
    pub(super) prompt_dirs: Vec<PathBuf>,
}

pub(crate) fn collect_skill_roots(
    workdir: &Path,
    trust: TrustDecision,
    user_skills_dir: Option<&Path>,
    package_skill_dirs: &[PathBuf],
) -> Vec<PathBuf> {
    let exe_dir = std::env::current_exe()
        .ok()
        .and_then(|path| path.parent().map(Path::to_path_buf));
    let data_home = xdg::data_home();
    let data_dirs = xdg::data_dirs();
    let bundled_roots = bundled_skill_roots(data_home.as_deref(), &data_dirs, exe_dir.as_deref());
    assemble_skill_roots(
        workdir,
        trust,
        SkillRegistry::default_roots(workdir),
        user_skills_dir,
        package_skill_dirs,
        &bundled_roots,
    )
}

pub(crate) fn discover_skills(
    workdir: &Path,
    trust: TrustDecision,
    user_skills_dir: Option<&Path>,
    package_skill_dirs: &[PathBuf],
) -> Arc<SkillRegistry> {
    let roots = collect_skill_roots(workdir, trust, user_skills_dir, package_skill_dirs);
    Arc::new(SkillRegistry::discover(&roots))
}

fn bundled_skill_roots(
    data_home: Option<&Path>,
    data_dirs: &[PathBuf],
    exe_dir: Option<&Path>,
) -> Vec<PathBuf> {
    let mut roots = Vec::new();
    if let Some(dir) = data_home {
        roots.push(dir.join("ox").join("skills"));
    }
    for dir in data_dirs {
        roots.push(dir.join("ox").join("skills"));
    }
    if let Some(dir) = exe_dir {
        if let Some(prefix) = dir.parent() {
            roots.push(prefix.join("share").join("ox").join("skills"));
        }
        roots.push(dir.join("skills"));
    }
    roots
}

fn assemble_skill_roots(
    workdir: &Path,
    trust: TrustDecision,
    default_roots: Vec<PathBuf>,
    user_skills_dir: Option<&Path>,
    package_skill_dirs: &[PathBuf],
    bundled_roots: &[PathBuf],
) -> Vec<PathBuf> {
    let (project_roots, global_roots): (Vec<PathBuf>, Vec<PathBuf>) = default_roots
        .into_iter()
        .partition(|root| root.starts_with(workdir));

    let mut roots = Vec::new();
    if trust == TrustDecision::Allowed {
        roots.extend(project_roots);
    }
    if let Some(dir) = user_skills_dir {
        roots.push(dir.to_path_buf());
    }
    roots.extend(global_roots);
    roots.extend(package_skill_dirs.iter().rev().cloned());
    roots.extend(bundled_roots.iter().cloned());
    roots
}

pub(super) fn build_system_prompt_and_refresher(
    inputs: SystemPromptInputs,
) -> (
    Option<String>,
    Option<PromptTokenBreakdown>,
    SystemPromptRefresher,
) {
    let (system, breakdown) = build_system_prompt_with_breakdown(&inputs);
    let refresher = Arc::new(move || build_system_prompt(&inputs));
    (system, breakdown, refresher)
}

fn build_system_prompt(inputs: &SystemPromptInputs) -> Option<String> {
    build_system_prompt_with_breakdown(inputs).0
}

fn build_system_prompt_with_breakdown(
    inputs: &SystemPromptInputs,
) -> (Option<String>, Option<PromptTokenBreakdown>) {
    let mut builder = SystemPromptBuilder::new();

    let mut instruction_paths = inputs.instruction_files.clone();
    if inputs.trust == TrustDecision::Allowed {
        instruction_paths.push(inputs.workdir.join(AGENTS_FILENAME));
    }
    let loaded_instructions = load_instructions(&instruction_paths);
    for err in &loaded_instructions.errors {
        tracing::warn!(error = %err, "failed to load instruction file");
    }

    let mut instruction_parts = Vec::new();
    if let Some(from_files) = loaded_instructions.content {
        instruction_parts.push(from_files);
    }
    if let Some(explicit) = inputs.explicit_system.as_deref() {
        let trimmed = explicit.trim();
        if !trimmed.is_empty() {
            instruction_parts.push(trimmed.to_owned());
        }
    }
    if !instruction_parts.is_empty() {
        builder = builder.with_section("instructions", instruction_parts.join("\n\n"));
    }

    let mut skill_parts = Vec::new();
    if let Some(always_skills) = inputs.skills.always_active_prompt() {
        skill_parts.push(always_skills);
    }
    if let Some(skill_index) = inputs.skills.prompt_index() {
        skill_parts.push(skill_index);
    }
    if !skill_parts.is_empty() {
        builder = builder.with_section("skills", skill_parts.join("\n\n"));
    }

    builder.extend_sections(inputs.plugin_sections.iter().cloned());

    let mut prompt_dirs = inputs.prompt_dirs.clone();
    if inputs.trust == TrustDecision::Allowed {
        prompt_dirs.push(inputs.workdir.join(".ox").join("prompts"));
    }
    if !prompt_dirs.is_empty() {
        let cwd = inputs.workdir.to_string_lossy();
        let mut vars = vec![("cwd", cwd.as_ref())];
        if let Some(model) = inputs.model.as_deref() {
            vars.push(("model", model));
        }

        let mut seen_prompt_dirs = BTreeSet::new();
        for dir in prompt_dirs {
            let canonical = match std::fs::canonicalize(&dir) {
                Ok(canonical) => canonical,
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => continue,
                Err(err) => {
                    tracing::warn!(
                        path = %dir.display(),
                        error = %err,
                        "failed to resolve prompt override directory"
                    );
                    continue;
                }
            };
            if !seen_prompt_dirs.insert(canonical) {
                continue;
            }
            let result = builder.apply_overrides_from_dir_fault_isolated(&dir, &vars);
            for err in result.errors {
                tracing::warn!(
                    path = %dir.display(),
                    error = %err,
                    "failed to apply prompt override from directory"
                );
            }
        }
    }

    let rendered = builder.render();
    if rendered.is_empty() {
        (None, None)
    } else {
        (Some(rendered), Some(builder.token_breakdown()))
    }
}

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};
    use std::sync::Arc;

    use indoc::{formatdoc, indoc};
    use ox_core::skills::SkillRegistry;
    use ox_core::test_support::TEST_MODEL;
    use ox_core::trust::TrustDecision;
    use tempfile::TempDir;

    use super::{
        SystemPromptInputs, assemble_skill_roots, build_system_prompt, bundled_skill_roots,
        discover_skills,
    };

    #[test]
    fn discover_skills_respects_multi_root_precedence_and_trust_gating() {
        let dir = TempDir::new().expect("tempdir");
        let workdir = dir.path().join("repo");
        let pkg_a = dir.path().join("pkg-a-skills");
        let pkg_b = dir.path().join("pkg-b-skills");
        let user_skills = dir.path().join("user-skills");

        write_skill(&pkg_a, "shared", "from pkg_a");
        write_skill(&pkg_a, "only-a", "only in pkg_a");
        write_skill(&pkg_b, "shared", "from pkg_b");
        write_skill(&pkg_b, "pkg-winner", "from pkg_b");
        write_skill(&user_skills, "shared", "from user");
        write_skill(&user_skills, "user-winner", "from user");
        write_skill(
            &workdir.join(".ox").join("skills"),
            "shared",
            "from project",
        );
        write_skill(
            &workdir.join(".ox").join("skills"),
            "project-only",
            "only in project",
        );

        let pkg_skill_dirs = vec![pkg_a, pkg_b];

        let trusted = discover_skills(
            &workdir,
            TrustDecision::Allowed,
            Some(&user_skills),
            &pkg_skill_dirs,
        );
        assert_eq!(
            trusted.get("shared").expect("shared").description,
            "from project"
        );
        assert_eq!(
            trusted.get("user-winner").expect("user-winner").description,
            "from user"
        );
        assert_eq!(
            trusted.get("pkg-winner").expect("pkg-winner").description,
            "from pkg_b"
        );
        assert_eq!(
            trusted.get("only-a").expect("only-a").description,
            "only in pkg_a"
        );
        assert!(trusted.get("project-only").is_some());

        let untrusted = discover_skills(
            &workdir,
            TrustDecision::Untrusted,
            Some(&user_skills),
            &pkg_skill_dirs,
        );
        assert_eq!(
            untrusted.get("shared").expect("shared").description,
            "from user"
        );
        assert_eq!(
            untrusted.get("pkg-winner").expect("pkg-winner").description,
            "from pkg_b"
        );
        assert_eq!(
            untrusted.get("only-a").expect("only-a").description,
            "only in pkg_a"
        );
        assert!(untrusted.get("project-only").is_none());
    }

    #[test]
    fn custom_config_skills_dir_beats_default_xdg_fallback() {
        let dir = TempDir::new().expect("tempdir");
        let workdir = dir.path().join("repo");
        let xdg_skills = dir.path().join("xdg-ox-skills");
        let custom_skills = dir.path().join("custom-config-skills");
        let pkg_skills = dir.path().join("pkg-skills");

        write_skill(&xdg_skills, "shared", "from default XDG");
        write_skill(&xdg_skills, "xdg-only", "from default XDG");
        write_skill(&custom_skills, "shared", "from --config root");
        write_skill(&pkg_skills, "shared", "from package");
        write_skill(&pkg_skills, "xdg-only", "from package");

        let default_roots = vec![workdir.join(".ox").join("skills"), xdg_skills];
        let roots = assemble_skill_roots(
            &workdir,
            TrustDecision::Untrusted,
            default_roots,
            Some(&custom_skills),
            &[pkg_skills],
            &[],
        );
        let registry = SkillRegistry::discover(&roots);

        assert_eq!(
            registry.get("shared").expect("shared").description,
            "from --config root"
        );
        assert_eq!(
            registry.get("xdg-only").expect("xdg-only").description,
            "from default XDG"
        );
    }

    #[test]
    fn bundled_skill_roots_orders_xdg_data_share_and_sibling_dirs() {
        let data_home = Path::new("/xdg/data");
        let data_dirs = vec![
            PathBuf::from("/nix/store/ox/share"),
            PathBuf::from("/usr/local/share"),
        ];
        let exe_dir = Path::new("/opt/ox/bin");

        assert_eq!(
            bundled_skill_roots(Some(data_home), &data_dirs, Some(exe_dir)),
            vec![
                PathBuf::from("/xdg/data/ox/skills"),
                PathBuf::from("/nix/store/ox/share/ox/skills"),
                PathBuf::from("/usr/local/share/ox/skills"),
                PathBuf::from("/opt/ox/share/ox/skills"),
                PathBuf::from("/opt/ox/bin/skills"),
            ]
        );

        assert_eq!(
            bundled_skill_roots(Some(data_home), &[], None),
            vec![PathBuf::from("/xdg/data/ox/skills")]
        );

        assert_eq!(
            bundled_skill_roots(None, &[], Some(Path::new("/"))),
            vec![PathBuf::from("/skills")]
        );

        assert_eq!(bundled_skill_roots(None, &[], None), Vec::<PathBuf>::new());
    }

    #[test]
    fn bundled_skill_roots_discover_and_yield_to_project_user_and_package_skills() {
        let dir = TempDir::new().expect("tempdir");
        let workdir = dir.path().join("repo");
        let xdg_config_skills = dir.path().join("xdg-config-skills");
        let pkg_skills = dir.path().join("pkg-skills");
        let xdg_data_home = dir.path().join("xdg-data");
        let xdg_data_dir = dir.path().join("xdg-data-dir");
        let prefix = dir.path().join("install");
        let exe_dir = prefix.join("bin");

        let data_skills = xdg_data_home.join("ox").join("skills");
        let data_dir_skills = xdg_data_dir.join("ox").join("skills");
        let share_skills = prefix.join("share").join("ox").join("skills");
        let sibling_skills = exe_dir.join("skills");

        for (root, name, desc) in [
            (&data_skills, "from-data", "from XDG data"),
            (&data_skills, "shared-bundled", "from XDG data"),
            (&data_skills, "overridden-by-pkg", "from XDG data"),
            (&data_skills, "overridden-by-user", "from XDG data"),
            (&data_skills, "overridden-by-project", "from XDG data"),
            (&data_dir_skills, "from-data-dir", "from XDG_DATA_DIRS"),
            (&data_dir_skills, "shared-bundled", "from XDG_DATA_DIRS"),
            (&data_dir_skills, "shared-data-dir", "from XDG_DATA_DIRS"),
            (&share_skills, "from-share", "from share"),
            (&share_skills, "shared-bundled", "from share"),
            (&share_skills, "shared-data-dir", "from share"),
            (&share_skills, "shared-exe", "from share"),
            (&sibling_skills, "from-sibling", "from sibling"),
            (&sibling_skills, "shared-bundled", "from sibling"),
            (&sibling_skills, "shared-exe", "from sibling"),
            (&pkg_skills, "overridden-by-pkg", "from package"),
            (&xdg_config_skills, "overridden-by-user", "from user"),
        ] {
            write_skill(root, name, desc);
        }
        write_skill(
            &workdir.join(".ox").join("skills"),
            "overridden-by-project",
            "from project",
        );

        let bundled = bundled_skill_roots(Some(&xdg_data_home), &[xdg_data_dir], Some(&exe_dir));
        let default_roots = vec![workdir.join(".ox").join("skills"), xdg_config_skills];

        let trusted_roots = assemble_skill_roots(
            &workdir,
            TrustDecision::Allowed,
            default_roots.clone(),
            None,
            std::slice::from_ref(&pkg_skills),
            &bundled,
        );
        let trusted = SkillRegistry::discover(&trusted_roots);

        for (name, expected) in [
            ("from-data", "from XDG data"),
            ("from-data-dir", "from XDG_DATA_DIRS"),
            ("from-share", "from share"),
            ("from-sibling", "from sibling"),
            ("shared-bundled", "from XDG data"),
            ("shared-data-dir", "from XDG_DATA_DIRS"),
            ("shared-exe", "from share"),
            ("overridden-by-pkg", "from package"),
            ("overridden-by-user", "from user"),
            ("overridden-by-project", "from project"),
        ] {
            assert_eq!(trusted.get(name).expect(name).description, expected);
        }

        let untrusted_roots = assemble_skill_roots(
            &workdir,
            TrustDecision::Untrusted,
            default_roots,
            None,
            &[pkg_skills],
            &bundled,
        );
        let untrusted = SkillRegistry::discover(&untrusted_roots);

        assert_eq!(
            untrusted
                .get("overridden-by-project")
                .expect("falls back to bundled when untrusted")
                .description,
            "from XDG data"
        );

        assert_eq!(
            untrusted.get("from-share").expect("from-share").description,
            "from share"
        );
    }

    #[test]
    fn build_system_prompt_assembles_instructions_skills_and_trust_gated_overrides() {
        let dir = TempDir::new().expect("create temp workspace");

        let skill_dir = dir.path().join(".ox").join("skills").join("demo");
        std::fs::create_dir_all(&skill_dir).expect("create skill dir");
        std::fs::write(
            skill_dir.join("SKILL.md"),
            indoc! {"
                ---
                name: demo
                description: Demo skill
                ---
                Use demo instructions.
            "},
        )
        .expect("write SKILL.md");

        let prompts_dir = dir.path().join(".ox").join("prompts");
        std::fs::create_dir_all(&prompts_dir).expect("create prompts dir");
        std::fs::write(
            prompts_dir.join("instructions.md"),
            "Overridden base for {{model}} in {{cwd}}",
        )
        .expect("write prompt override");

        let trusted_skills = discover_skills(dir.path(), TrustDecision::Allowed, None, &[]);
        assert!(trusted_skills.get("demo").is_some());
        let trusted_prompt = build_system_prompt(&SystemPromptInputs {
            workdir: dir.path().to_path_buf(),
            trust: TrustDecision::Allowed,
            model: Some(TEST_MODEL.to_owned()),
            instruction_files: Vec::new(),
            explicit_system: Some("Base instructions".to_owned()),
            skills: trusted_skills,
            plugin_sections: Vec::new(),
            prompt_dirs: Vec::new(),
        })
        .expect("non-empty prompt");
        assert!(trusted_prompt.contains(&format!(
            "Overridden base for {TEST_MODEL} in {}",
            dir.path().display()
        )));
        assert!(!trusted_prompt.contains("Base instructions"));
        assert!(trusted_prompt.contains("- demo: Demo skill"));

        let untrusted_skills = discover_skills(dir.path(), TrustDecision::Untrusted, None, &[]);
        assert!(untrusted_skills.get("demo").is_none());
        let untrusted_prompt = build_system_prompt(&SystemPromptInputs {
            workdir: dir.path().to_path_buf(),
            trust: TrustDecision::Untrusted,
            model: Some(TEST_MODEL.to_owned()),
            instruction_files: Vec::new(),
            explicit_system: Some("Base instructions".to_owned()),
            skills: untrusted_skills,
            plugin_sections: Vec::new(),
            prompt_dirs: Vec::new(),
        })
        .expect("non-empty prompt");
        assert!(untrusted_prompt.contains("Base instructions"));
        assert!(!untrusted_prompt.contains("Overridden base"));
    }

    #[test]
    fn build_system_prompt_returns_none_when_all_sections_are_empty() {
        let dir = TempDir::new().expect("create temp workspace");
        let empty = build_system_prompt(&SystemPromptInputs {
            workdir: dir.path().to_path_buf(),
            trust: TrustDecision::Allowed,
            model: Some(TEST_MODEL.to_owned()),
            instruction_files: Vec::new(),
            explicit_system: Some("   \n\t ".to_owned()),
            skills: Arc::new(SkillRegistry::new()),
            plugin_sections: Vec::new(),
            prompt_dirs: Vec::new(),
        });
        assert_eq!(empty, None);
    }

    #[test]
    fn build_system_prompt_routes_always_skills_through_skills_section_and_allows_overrides() {
        let dir = TempDir::new().expect("create temp workspace");
        let skills_root = dir.path().join(".ox").join("skills");

        let always_dir = skills_root.join("policy");
        std::fs::create_dir_all(&always_dir).expect("create always skill dir");
        std::fs::write(
            always_dir.join("SKILL.md"),
            indoc! {"
                ---
                name: policy
                description: Always-active policy
                activation: always
                ---

                Always verify outputs.
            "},
        )
        .expect("write always SKILL.md");

        let demand_dir = skills_root.join("review");
        std::fs::create_dir_all(&demand_dir).expect("create on-demand skill dir");
        std::fs::write(
            demand_dir.join("SKILL.md"),
            indoc! {"
                ---
                name: review
                description: Code review checklist
                ---

                Check edge cases.
            "},
        )
        .expect("write on-demand SKILL.md");

        let skills = discover_skills(dir.path(), TrustDecision::Allowed, None, &[]);
        let base_inputs = || SystemPromptInputs {
            workdir: dir.path().to_path_buf(),
            trust: TrustDecision::Allowed,
            model: Some(TEST_MODEL.to_owned()),
            instruction_files: Vec::new(),
            explicit_system: None,
            skills: Arc::clone(&skills),
            plugin_sections: Vec::new(),
            prompt_dirs: Vec::new(),
        };

        let prompt = build_system_prompt(&base_inputs()).expect("non-empty prompt");
        assert_eq!(
            prompt,
            indoc! {r#"
                <skill name="policy">
                Always verify outputs.
                </skill>

                Available skills (call `load_skill` with a skill name to read its full instructions):
                - review: Code review checklist"#
            }
        );

        let prompts_dir = dir.path().join(".ox").join("prompts");
        std::fs::create_dir_all(&prompts_dir).expect("create prompts dir");
        std::fs::write(prompts_dir.join("skills.md"), "   \n").expect("write empty skills.md");
        std::fs::write(
            prompts_dir.join("custom.md"),
            "Custom section for {{model}}.",
        )
        .expect("write custom.md");

        let overridden = build_system_prompt(&base_inputs()).expect("custom prompt");
        assert_eq!(overridden, format!("Custom section for {TEST_MODEL}."));
    }

    #[test]
    fn build_system_prompt_composes_agents_md_and_layered_prompt_overrides_with_fault_isolation() {
        let dir = TempDir::new().expect("tempdir");
        let workdir = dir.path().join("repo");
        let pkg_a = dir.path().join("pkg-a");
        let pkg_b = dir.path().join("pkg-b");
        let user_root = dir.path().join("user");
        let broken_prompts = dir.path().join("broken-prompts");

        write_instruction_layer(&pkg_a, "prompts", "PKG_A_AGENTS", "OVERRIDE_PKG_A");
        write_instruction_layer(&pkg_b, "prompts", "PKG_B_AGENTS", "OVERRIDE_PKG_B");
        write_instruction_layer(&user_root, "prompts", "USER_AGENTS", "OVERRIDE_USER");
        write_instruction_layer(
            &workdir,
            ".ox/prompts",
            "PROJECT_AGENTS",
            "OVERRIDE_PROJECT",
        );

        std::fs::create_dir_all(&broken_prompts).expect("broken prompts");
        std::fs::write(broken_prompts.join("instructions.md"), [0xff, 0xfe])
            .expect("broken override");

        let pkg_a_prompts_link = dir.path().join("pkg-a-prompts-link");
        std::os::unix::fs::symlink(pkg_a.join("prompts"), &pkg_a_prompts_link)
            .expect("symlink pkg_a prompts");

        let instruction_files = vec![
            pkg_a.join("AGENTS.md"),
            pkg_b.join("AGENTS.md"),
            user_root.join("AGENTS.md"),
        ];
        let prompt_dirs = vec![
            pkg_a.join("prompts"),
            pkg_a_prompts_link,
            broken_prompts,
            pkg_b.join("prompts"),
            user_root.join("prompts"),
        ];

        let trusted_inputs = test_prompt_inputs(
            &workdir,
            prompt_dirs.clone(),
            instruction_files.clone(),
            TrustDecision::Allowed,
        );
        let trusted = build_system_prompt(&trusted_inputs).expect("trusted prompt");
        assert_eq!(
            trusted,
            indoc! {"
                PKG_A_AGENTS

                PKG_B_AGENTS

                USER_AGENTS

                PROJECT_AGENTS

                CLI_SYSTEM

                OVERRIDE_PKG_A

                OVERRIDE_PKG_B

                OVERRIDE_USER

                OVERRIDE_PROJECT"
            }
        );
        assert_eq!(
            build_system_prompt(&trusted_inputs).as_deref(),
            Some(trusted.as_str()),
            "repeated calls must produce byte-identical output"
        );

        let untrusted = build_system_prompt(&test_prompt_inputs(
            &workdir,
            prompt_dirs,
            instruction_files,
            TrustDecision::Untrusted,
        ))
        .expect("untrusted prompt");
        assert_eq!(
            untrusted,
            indoc! {"
                PKG_A_AGENTS

                PKG_B_AGENTS

                USER_AGENTS

                CLI_SYSTEM

                OVERRIDE_PKG_A

                OVERRIDE_PKG_B

                OVERRIDE_USER"
            }
        );
    }

    fn write_skill(root: &Path, name: &str, desc: &str) {
        let skill_dir = root.join(name);
        std::fs::create_dir_all(&skill_dir).expect("create skill dir");
        std::fs::write(
            skill_dir.join("SKILL.md"),
            formatdoc! {"
                ---
                name: {name}
                description: {desc}
                ---
                Body for {desc}.
            "},
        )
        .expect("write SKILL.md");
    }

    fn write_instruction_layer(
        root: &std::path::Path,
        prompts_rel: &str,
        agents_body: &str,
        override_tag: &str,
    ) {
        let prompts_dir = root.join(prompts_rel);
        std::fs::create_dir_all(&prompts_dir).expect("create prompts dir");
        std::fs::write(root.join("AGENTS.md"), agents_body).expect("write AGENTS.md");
        std::fs::write(
            prompts_dir.join("instructions.md"),
            formatdoc! {"
                {{{{default}}}}

                {override_tag}"
            },
        )
        .expect("write instructions.md");
    }

    fn test_prompt_inputs(
        workdir: &std::path::Path,
        prompt_dirs: Vec<std::path::PathBuf>,
        instruction_files: Vec<std::path::PathBuf>,
        trust: TrustDecision,
    ) -> SystemPromptInputs {
        SystemPromptInputs {
            workdir: workdir.to_path_buf(),
            trust,
            model: Some(TEST_MODEL.to_owned()),
            instruction_files,
            explicit_system: Some("CLI_SYSTEM".to_owned()),
            skills: Arc::new(SkillRegistry::new()),
            plugin_sections: Vec::new(),
            prompt_dirs,
        }
    }
}
