//! Guard verifying that every repository skill under `.agents/skills/*/SKILL.md` parses cleanly.

use std::fs;
use std::path::{Path, PathBuf};

use ox_core::skills::{SKILL_FILENAME, SkillRegistry};

fn workspace_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(Path::parent)
        .expect("crates/ox-core must live two levels below workspace root")
        .to_path_buf()
}

#[test]
fn repo_skills_parse_cleanly() {
    let skills_root = workspace_root().join(".agents").join("skills");
    let mut skill_dir_names = Vec::new();

    for entry in fs::read_dir(&skills_root)
        .unwrap_or_else(|err| panic!("failed to read {}: {err}", skills_root.display()))
    {
        let dir = entry.expect("skill directory entry").path();
        if !dir.is_dir() || !dir.join(SKILL_FILENAME).is_file() {
            continue;
        }
        let dir_name = dir
            .file_name()
            .and_then(|name| name.to_str())
            .expect("UTF-8 skill directory name")
            .to_owned();
        skill_dir_names.push(dir_name);
    }

    skill_dir_names.sort();
    assert!(
        !skill_dir_names.is_empty(),
        "expected at least one skill under {}",
        skills_root.display()
    );

    let registry = SkillRegistry::discover(&[skills_root]);
    assert_eq!(
        registry.len(),
        skill_dir_names.len(),
        "every .agents/skills/*/SKILL.md must parse cleanly"
    );

    for dir_name in &skill_dir_names {
        let skill = registry.get(dir_name).unwrap_or_else(|| {
            panic!("skill `{dir_name}` failed to parse or mismatched its directory name")
        });
        assert!(
            !skill.description.trim().is_empty() && !skill.description.contains('\n'),
            "skill `{}` description must be a non-empty single line",
            skill.name
        );
    }
}
