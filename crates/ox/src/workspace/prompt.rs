//! Skill discovery and system prompt assembly.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::Result;
use ox_core::agent::SystemPromptRefresher;
use ox_core::memory::{MemoryConfig, MemoryStore};
use ox_core::prompt::{PromptSection, SystemPromptBuilder};
use ox_core::skills::SkillRegistry;
use ox_core::trust::TrustDecision;

struct SystemPromptInputs {
    explicit_system: Option<String>,
    workdir: PathBuf,
    model: Option<String>,
    memory_cfg: MemoryConfig,
    skills: Arc<SkillRegistry>,
    plugin_sections: Vec<PromptSection>,
    trust: TrustDecision,
}

pub(crate) fn discover_skills(workdir: &Path, trust: TrustDecision) -> Arc<SkillRegistry> {
    let roots = match trust {
        TrustDecision::Allowed => SkillRegistry::default_roots(workdir),
        TrustDecision::Untrusted => SkillRegistry::default_roots(workdir)
            .into_iter()
            .filter(|root| !root.starts_with(workdir))
            .collect(),
    };
    Arc::new(SkillRegistry::discover(&roots))
}

pub(super) fn build_system_prompt_and_refresher(
    explicit_system: Option<String>,
    workdir: PathBuf,
    model: Option<String>,
    memory_cfg: MemoryConfig,
    skills: Arc<SkillRegistry>,
    plugin_sections: Vec<PromptSection>,
    trust: TrustDecision,
) -> Result<(Option<String>, SystemPromptRefresher)> {
    let inputs = SystemPromptInputs {
        explicit_system,
        workdir,
        model,
        memory_cfg,
        skills,
        plugin_sections,
        trust,
    };
    let system = build_system_prompt(&inputs)?;
    let refresher = Arc::new(move || build_system_prompt(&inputs).ok().flatten());
    Ok((system, refresher))
}

fn build_system_prompt(inputs: &SystemPromptInputs) -> Result<Option<String>> {
    let mut builder = SystemPromptBuilder::new();

    if let Some(instructions) = inputs.explicit_system.as_deref()
        && !instructions.trim().is_empty()
    {
        builder = builder.with_section("instructions", instructions);
    }

    if let Ok(store) = MemoryStore::resolve(&inputs.workdir, &inputs.memory_cfg)
        && (inputs.trust == TrustDecision::Allowed || !store.dir().starts_with(&inputs.workdir))
        && let Some(memory) = store.prompt_section()
    {
        builder = builder.with_section("memory", memory);
    }

    if let Some(skill_index) = inputs.skills.prompt_index() {
        builder = builder.with_section("skills", skill_index);
    }

    builder.extend_sections(inputs.plugin_sections.iter().cloned());

    if inputs.trust == TrustDecision::Allowed {
        let cwd = inputs.workdir.to_string_lossy();
        let mut vars = vec![("cwd", cwd.as_ref())];
        if let Some(model) = inputs.model.as_deref() {
            vars.push(("model", model));
        }
        builder.apply_overrides_from_dir(inputs.workdir.join(".ox").join("prompts"), &vars)?;
    }

    let rendered = builder.render();
    if rendered.is_empty() {
        Ok(None)
    } else {
        Ok(Some(rendered))
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use indoc::indoc;
    use ox_core::memory::{MemoryConfig, MemoryMode};
    use ox_core::skills::SkillRegistry;
    use ox_core::test_support::TEST_MODEL;
    use ox_core::trust::TrustDecision;
    use tempfile::TempDir;

    use super::{SystemPromptInputs, build_system_prompt, discover_skills};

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

        let trusted_skills = discover_skills(dir.path(), TrustDecision::Allowed);
        assert!(trusted_skills.get("demo").is_some());
        let trusted_prompt = build_system_prompt(&SystemPromptInputs {
            explicit_system: Some("Base instructions".to_owned()),
            workdir: dir.path().to_path_buf(),
            model: Some(TEST_MODEL.to_owned()),
            memory_cfg: memory_cfg.clone(),
            skills: trusted_skills,
            plugin_sections: Vec::new(),
            trust: TrustDecision::Allowed,
        })
        .expect("build trusted system prompt")
        .expect("non-empty prompt");
        assert!(trusted_prompt.contains(&format!(
            "Overridden base for {TEST_MODEL} in {}",
            dir.path().display()
        )));
        assert!(!trusted_prompt.contains("Base instructions"));
        assert!(trusted_prompt.contains("Remember clippy rules"));
        assert!(trusted_prompt.contains("- demo: Demo skill"));

        let untrusted_skills = discover_skills(dir.path(), TrustDecision::Untrusted);
        assert!(untrusted_skills.get("demo").is_none());
        let untrusted_prompt = build_system_prompt(&SystemPromptInputs {
            explicit_system: Some("Base instructions".to_owned()),
            workdir: dir.path().to_path_buf(),
            model: Some(TEST_MODEL.to_owned()),
            memory_cfg,
            skills: untrusted_skills,
            plugin_sections: Vec::new(),
            trust: TrustDecision::Untrusted,
        })
        .expect("build untrusted system prompt")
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
            trust: TrustDecision::Allowed,
        })
        .expect("build empty prompt");
        assert_eq!(empty, None);
    }
}
