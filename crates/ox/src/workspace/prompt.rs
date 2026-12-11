//! Skill discovery and system prompt assembly.

use std::collections::BTreeSet;
use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use ox_core::agent::SystemPromptRefresher;
use ox_core::memory::{MemoryConfig, MemoryStore};
use ox_core::prompt::{AGENTS_FILENAME, PromptSection, SystemPromptBuilder, load_instructions};
use ox_core::skills::SkillRegistry;
use ox_core::subagent::SubagentRoleRegistry;
use ox_core::trust::TrustDecision;
use ox_sys::xdg;

pub(super) struct SystemPromptInputs {
    pub(super) explicit_system: Option<String>,
    pub(super) workdir: PathBuf,
    pub(super) model: Option<String>,
    pub(super) memory_cfg: MemoryConfig,
    pub(super) skills: Arc<SkillRegistry>,
    pub(super) plugin_sections: Vec<PromptSection>,
    pub(super) prompt_dirs: Vec<PathBuf>,
    pub(super) instruction_files: Vec<PathBuf>,
    pub(super) trust: TrustDecision,
}

pub(crate) fn discover_skills(
    workdir: &Path,
    trust: TrustDecision,
    user_skills_dir: Option<&Path>,
    package_skill_dirs: &[PathBuf],
) -> Arc<SkillRegistry> {
    let roots = assemble_skill_roots(
        workdir,
        trust,
        SkillRegistry::default_roots(workdir),
        user_skills_dir,
        package_skill_dirs,
    );
    Arc::new(SkillRegistry::discover(&roots))
}

pub(crate) fn discover_subagent_roles(
    workdir: &Path,
    trust: TrustDecision,
    user_agents_dir: Option<&Path>,
    package_agent_dirs: &[PathBuf],
) -> Arc<SubagentRoleRegistry> {
    let xdg_config_home = std::env::var_os("XDG_CONFIG_HOME");
    let home = std::env::var_os("HOME");
    discover_subagent_roles_from_env(
        workdir,
        trust,
        user_agents_dir,
        package_agent_dirs,
        xdg_config_home.as_deref(),
        home.as_deref(),
    )
}

fn discover_subagent_roles_from_env(
    workdir: &Path,
    trust: TrustDecision,
    user_agents_dir: Option<&Path>,
    package_agent_dirs: &[PathBuf],
    xdg_config_home: Option<&OsStr>,
    home: Option<&OsStr>,
) -> Arc<SubagentRoleRegistry> {
    let mut roots = Vec::new();
    if trust == TrustDecision::Allowed {
        roots.push(workdir.join(".ox").join("agents"));
    }
    if let Some(dir) = user_agents_dir {
        let dir = dir.to_path_buf();
        if !roots.contains(&dir) {
            roots.push(dir);
        }
    }
    if let Some(config_dir) = xdg::config_home_from(xdg_config_home, home) {
        let xdg_agents = config_dir.join("ox").join("agents");
        if !roots.contains(&xdg_agents) {
            roots.push(xdg_agents);
        }
    }
    if let Some(home_config_dir) = xdg::config_home_from(None, home) {
        let fallback = home_config_dir.join("ox").join("agents");
        if !roots.contains(&fallback) {
            roots.push(fallback);
        }
    }
    for dir in package_agent_dirs.iter().rev() {
        if !roots.contains(dir) {
            roots.push(dir.clone());
        }
    }
    Arc::new(SubagentRoleRegistry::discover(&roots))
}

fn assemble_skill_roots(
    workdir: &Path,
    trust: TrustDecision,
    default_roots: Vec<PathBuf>,
    user_skills_dir: Option<&Path>,
    package_skill_dirs: &[PathBuf],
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
    roots
}

pub(super) fn build_system_prompt_and_refresher(
    inputs: SystemPromptInputs,
) -> (Option<String>, SystemPromptRefresher) {
    let system = build_system_prompt(&inputs);
    let refresher = Arc::new(move || build_system_prompt(&inputs));
    (system, refresher)
}

fn build_system_prompt(inputs: &SystemPromptInputs) -> Option<String> {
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

    if let Ok(store) = MemoryStore::resolve(&inputs.workdir, &inputs.memory_cfg)
        && (inputs.trust == TrustDecision::Allowed || !store.dir().starts_with(&inputs.workdir))
        && let Some(memory) = store.prompt_section()
    {
        builder = builder.with_section("memory", memory);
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
            if let Err(err) = builder.apply_overrides_from_dir(&dir, &vars) {
                tracing::warn!(
                    path = %dir.display(),
                    error = %err,
                    "failed to apply prompt overrides from directory"
                );
            }
        }
    }

    let rendered = builder.render();
    if rendered.is_empty() {
        None
    } else {
        Some(rendered)
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use indoc::{formatdoc, indoc};
    use ox_core::memory::{MemoryConfig, MemoryMode};
    use ox_core::skills::SkillRegistry;
    use ox_core::test_support::TEST_MODEL;
    use ox_core::trust::TrustDecision;
    use tempfile::TempDir;

    use super::{
        SystemPromptInputs, assemble_skill_roots, build_system_prompt, discover_skills,
        discover_subagent_roles_from_env,
    };

    #[test]
    fn build_system_prompt_assembles_instructions_memory_skills_and_trust_gated_overrides() {
        let dir = TempDir::new().expect("create temp workspace");
        let memory_dir = dir.path().join(".ox").join("memory");
        std::fs::create_dir_all(&memory_dir).expect("create memory dir");
        std::fs::write(memory_dir.join("MEMORY.md"), "- Remember clippy rules\n")
            .expect("write MEMORY.md");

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

        let memory_cfg = MemoryConfig {
            mode: MemoryMode::Local,
            dir: None,
        };

        let trusted_skills = discover_skills(dir.path(), TrustDecision::Allowed, None, &[]);
        assert!(trusted_skills.get("demo").is_some());
        let trusted_prompt = build_system_prompt(&SystemPromptInputs {
            explicit_system: Some("Base instructions".to_owned()),
            workdir: dir.path().to_path_buf(),
            model: Some(TEST_MODEL.to_owned()),
            memory_cfg: memory_cfg.clone(),
            skills: trusted_skills,
            plugin_sections: Vec::new(),
            prompt_dirs: Vec::new(),
            instruction_files: Vec::new(),
            trust: TrustDecision::Allowed,
        })
        .expect("non-empty prompt");
        assert!(trusted_prompt.contains(&format!(
            "Overridden base for {TEST_MODEL} in {}",
            dir.path().display()
        )));
        assert!(!trusted_prompt.contains("Base instructions"));
        assert!(trusted_prompt.contains("Remember clippy rules"));
        assert!(trusted_prompt.contains("- demo: Demo skill"));

        let untrusted_skills = discover_skills(dir.path(), TrustDecision::Untrusted, None, &[]);
        assert!(untrusted_skills.get("demo").is_none());
        let untrusted_prompt = build_system_prompt(&SystemPromptInputs {
            explicit_system: Some("Base instructions".to_owned()),
            workdir: dir.path().to_path_buf(),
            model: Some(TEST_MODEL.to_owned()),
            memory_cfg,
            skills: untrusted_skills,
            plugin_sections: Vec::new(),
            prompt_dirs: Vec::new(),
            instruction_files: Vec::new(),
            trust: TrustDecision::Untrusted,
        })
        .expect("non-empty prompt");
        assert!(untrusted_prompt.contains("Base instructions"));
        assert!(!untrusted_prompt.contains("Overridden base"));
        assert!(!untrusted_prompt.contains("Remember clippy rules"));
    }

    #[test]
    fn build_system_prompt_returns_none_when_all_sections_are_empty() {
        let dir = TempDir::new().expect("create temp workspace");
        let empty = build_system_prompt(&SystemPromptInputs {
            explicit_system: Some("   \n\t ".to_owned()),
            workdir: dir.path().to_path_buf(),
            model: Some(TEST_MODEL.to_owned()),
            memory_cfg: MemoryConfig {
                mode: MemoryMode::Local,
                dir: None,
            },
            skills: Arc::new(SkillRegistry::new()),
            plugin_sections: Vec::new(),
            prompt_dirs: Vec::new(),
            instruction_files: Vec::new(),
            trust: TrustDecision::Allowed,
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
            explicit_system: None,
            workdir: dir.path().to_path_buf(),
            model: Some(TEST_MODEL.to_owned()),
            memory_cfg: MemoryConfig {
                mode: MemoryMode::Local,
                dir: None,
            },
            skills: Arc::clone(&skills),
            plugin_sections: Vec::new(),
            prompt_dirs: Vec::new(),
            instruction_files: Vec::new(),
            trust: TrustDecision::Allowed,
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
    fn discover_skills_respects_multi_root_precedence_and_trust_gating() {
        let dir = TempDir::new().expect("tempdir");
        let workdir = dir.path().join("repo");
        let pkg_a = dir.path().join("pkg-a-skills");
        let pkg_b = dir.path().join("pkg-b-skills");
        let user_skills = dir.path().join("user-skills");

        let write_skill = |root: &std::path::Path, name: &str, desc: &str| {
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
        };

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

        let write_skill = |root: &std::path::Path, name: &str, desc: &str| {
            let skill_dir = root.join(name);
            std::fs::create_dir_all(&skill_dir).expect("create skill dir");
            std::fs::write(
                skill_dir.join("SKILL.md"),
                formatdoc! {"
                    ---
                    name: {name}
                    description: {desc}
                    ---
                    Body.
                "},
            )
            .expect("write SKILL.md");
        };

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
            explicit_system: Some("CLI_SYSTEM".to_owned()),
            workdir: workdir.to_path_buf(),
            model: Some(TEST_MODEL.to_owned()),
            memory_cfg: MemoryConfig {
                mode: MemoryMode::Local,
                dir: None,
            },
            skills: Arc::new(SkillRegistry::new()),
            plugin_sections: Vec::new(),
            prompt_dirs,
            instruction_files,
            trust,
        }
    }

    #[test]
    fn discover_subagent_roles_respects_trust_and_precedence() {
        let dir = TempDir::new().expect("create temp dir");
        let workdir = dir.path().join("repo");
        let custom_config_agents = dir.path().join("custom-config").join("agents");
        let xdg_dir = dir.path().join("xdg");
        let home_dir = dir.path().join("home");
        let pkg_low = dir.path().join("pkg-low").join("agents");
        let pkg_high = dir.path().join("pkg-high").join("agents");

        for path in [
            workdir.join(".ox").join("agents"),
            custom_config_agents.clone(),
            xdg_dir.join("ox").join("agents"),
            home_dir.join(".config").join("ox").join("agents"),
            pkg_low.clone(),
            pkg_high.clone(),
        ] {
            std::fs::create_dir_all(&path).expect("create agents dir");
        }

        write_role(&workdir.join(".ox/agents"), "shared", "project");
        write_role(&custom_config_agents, "shared", "custom config");
        write_role(&custom_config_agents, "custom-only", "custom config only");
        write_role(&xdg_dir.join("ox/agents"), "shared", "xdg");
        write_role(&xdg_dir.join("ox/agents"), "user-only", "xdg user");
        write_role(
            &home_dir.join(".config/ox/agents"),
            "home-only",
            "home fallback",
        );
        write_role(&pkg_low, "pkg-role", "low pkg");
        write_role(&pkg_high, "pkg-role", "high pkg");

        let pkg_dirs = [pkg_low, pkg_high];
        let trusted = discover_subagent_roles_from_env(
            &workdir,
            TrustDecision::Allowed,
            Some(&custom_config_agents),
            &pkg_dirs,
            Some(xdg_dir.as_os_str()),
            Some(home_dir.as_os_str()),
        );
        assert_eq!(trusted.get("shared").unwrap().description, "project");
        assert_eq!(
            trusted.get("custom-only").unwrap().description,
            "custom config only"
        );
        assert_eq!(trusted.get("user-only").unwrap().description, "xdg user");
        assert_eq!(
            trusted.get("home-only").unwrap().description,
            "home fallback"
        );
        assert_eq!(trusted.get("pkg-role").unwrap().description, "high pkg");

        let untrusted = discover_subagent_roles_from_env(
            &workdir,
            TrustDecision::Untrusted,
            Some(&custom_config_agents),
            &pkg_dirs,
            Some(xdg_dir.as_os_str()),
            Some(home_dir.as_os_str()),
        );
        assert_eq!(
            untrusted.get("shared").unwrap().description,
            "custom config"
        );
        assert_eq!(untrusted.get("pkg-role").unwrap().description, "high pkg");

        let untrusted_no_custom = discover_subagent_roles_from_env(
            &workdir,
            TrustDecision::Untrusted,
            None,
            &pkg_dirs,
            Some(xdg_dir.as_os_str()),
            Some(home_dir.as_os_str()),
        );
        assert_eq!(
            untrusted_no_custom.get("shared").unwrap().description,
            "xdg"
        );
    }

    fn write_role(dir: &std::path::Path, name: &str, description: &str) {
        std::fs::write(
            dir.join(format!("{name}.md")),
            formatdoc! {"
                ---
                name: {name}
                description: {description}
                ---
            "},
        )
        .expect("write role file");
    }
}
