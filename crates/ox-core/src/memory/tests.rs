use indoc::indoc;
use tempfile::TempDir;

use super::*;

#[test]
fn project_key_is_deterministic_and_sanitized() {
    let cases = [
        (
            "sanitized slug",
            "/tmp/My Project! 2026",
            "my-project-2026-",
        ),
        ("root fallback slug", "/", "project-"),
    ];

    for (label, path, expected_prefix) in cases {
        let first = project_key(path);
        let second = project_key(path);
        assert_eq!(first, second, "case `{label}` must be deterministic");
        assert!(
            first.starts_with(expected_prefix),
            "case `{label}` expected prefix `{expected_prefix}`, got `{first}`"
        );
        assert!(
            first
                .chars()
                .all(|ch| ch.is_ascii_alphanumeric() || ch == '-' || ch == '_'),
            "case `{label}` produced non-ASCII-safe key `{first}`"
        );
    }

    assert_ne!(
        project_key("/tmp/My Project! 2026"),
        project_key("/tmp/other-project")
    );
}

#[test]
fn resolve_honors_explicit_dir_and_local_mode() {
    let project_root = Path::new("/workspace/app");

    let abs = MemoryStore::resolve(
        project_root,
        &MemoryConfig {
            mode: MemoryMode::Local,
            dir: Some(PathBuf::from("/custom/memory")),
        },
    )
    .unwrap();
    assert_eq!(abs.dir(), Path::new("/custom/memory"));

    let rel = MemoryStore::resolve(
        project_root,
        &MemoryConfig {
            mode: MemoryMode::Global,
            dir: Some(PathBuf::from(".agents/memory")),
        },
    )
    .unwrap();
    assert_eq!(rel.dir(), Path::new("/workspace/app/.agents/memory"));

    let local = MemoryStore::resolve(
        project_root,
        &MemoryConfig {
            mode: MemoryMode::Local,
            dir: None,
        },
    )
    .unwrap();
    assert_eq!(local.dir(), Path::new("/workspace/app/.ox/memory"));

    let global = MemoryStore::resolve(project_root, &MemoryConfig::default()).unwrap();
    assert!(global.dir().ends_with(project_key(project_root)));
}

#[test]
fn topic_path_validates_and_normalizes_names() {
    let store = MemoryStore::at_dir("/tmp/ox-memory-test");

    assert_eq!(
        store.topic_path("architecture").unwrap(),
        PathBuf::from("/tmp/ox-memory-test/architecture.md")
    );
    assert_eq!(
        store.topic_path("build_notes.md").unwrap(),
        PathBuf::from("/tmp/ox-memory-test/build_notes.md")
    );

    for invalid in ["", "   ", "MEMORY", "memory.md", "../escape", "a/b", "a b"] {
        assert!(
            matches!(
                store.topic_path(invalid),
                Err(MemoryError::InvalidTopicName { .. })
            ),
            "expected {invalid:?} to be rejected"
        );
    }
}

#[test]
fn read_and_write_index_and_topics() {
    let temp = TempDir::new().unwrap();
    let store = MemoryStore::for_project_in(temp.path(), "/workspace/app");

    assert_eq!(store.read_index().unwrap(), None);
    assert_eq!(store.read_topic("architecture").unwrap(), None);

    let index = indoc! {"
        # Memory Index

        - [Architecture](architecture.md)
    "};
    store.write_index(index).unwrap();
    assert_eq!(store.read_index().unwrap().as_deref(), Some(index));

    let topic = indoc! {"
        # Architecture

        Workspace crates stay small and decoupled.
    "};
    let written = store.write_topic("architecture", topic).unwrap();
    assert_eq!(written, store.dir().join("architecture.md"));
    assert_eq!(
        store.read_topic("architecture.md").unwrap().as_deref(),
        Some(topic)
    );

    assert!(store.delete_topic("architecture").unwrap());
    assert!(!store.delete_topic("architecture").unwrap());
    assert_eq!(store.read_topic("architecture").unwrap(), None);
}

#[test]
fn list_entries_returns_index_first_then_sorted_topics() {
    let temp = TempDir::new().unwrap();
    let store = MemoryStore::at_dir(temp.path().join("proj"));

    assert_eq!(store.list_entries().unwrap(), Vec::new());

    store.write_topic("zeta", "# Zeta\n").unwrap();
    store.write_topic("alpha", "# Alpha\n").unwrap();
    store.write_index("# Index\n").unwrap();
    fs::write(store.dir().join("notes.txt"), "ignored").unwrap();

    let entries = store.list_entries().unwrap();
    let names: Vec<&str> = entries.iter().map(|entry| entry.name.as_str()).collect();
    assert_eq!(names, vec!["MEMORY.md", "alpha.md", "zeta.md"]);
    assert!(entries[0].is_index);
    assert!(!entries[1].is_index);
    assert!(!entries[2].is_index);
}

#[test]
fn prompt_section_renders_index_and_bounds_lines_and_bytes() {
    let temp = TempDir::new().unwrap();
    let store = MemoryStore::at_dir(temp.path().join("proj"));
    let index = indoc! {"
        - line 1
        - line 2
        - line 3
    "};
    store.write_index(index).unwrap();

    let full = store.prompt_section().unwrap();
    assert!(full.contains("# Project Memory"));
    assert!(full.contains("- line 1\n- line 2\n- line 3"));
    assert!(!full.contains("[Truncated:"));

    let line_bounded = store.prompt_section_bounded(2, 1024).unwrap().unwrap();
    assert!(line_bounded.contains("- line 1\n- line 2"));
    assert!(!line_bounded.contains("- line 3"));
    assert!(line_bounded.contains("[Truncated:"));

    let byte_bounded = store.prompt_section_bounded(10, 12).unwrap().unwrap();
    assert!(byte_bounded.contains("- line 1\n- l"));
    assert!(byte_bounded.contains("[Truncated:"));
}

#[test]
fn prompt_section_returns_none_when_missing_or_blank() {
    let temp = TempDir::new().unwrap();
    let store = MemoryStore::at_dir(temp.path().join("empty"));

    assert_eq!(store.prompt_section(), None);

    store.write_index("   \n\t\n").unwrap();
    assert_eq!(store.prompt_section(), None);
}

#[test]
fn truncate_snippet_respects_utf8_boundaries() {
    let (snippet, truncated) = truncate_snippet("你好世界", 10, 5);
    assert!(truncated);
    assert_eq!(snippet, "你");

    let (no_dangling, no_dangling_truncated) = truncate_snippet("a\n你好", 10, 3);
    assert!(no_dangling_truncated);
    assert_eq!(no_dangling, "a");
}
