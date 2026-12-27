//! Guards verifying the bundled default package manifest and skills parse cleanly.

use std::fs;
use std::path::{Path, PathBuf};

use ox_core::config::{PACKAGE_MANIFEST_FILENAME, PackageManifest, VersionCompatibility};
use ox_core::skills::{SkillActivation, SkillRegistry};

#[test]
fn official_default_package_manifest_is_valid_and_compatible() {
    let manifest_path = workspace_root()
        .join("packages")
        .join("default")
        .join(PACKAGE_MANIFEST_FILENAME);
    let raw = fs::read_to_string(&manifest_path).unwrap_or_else(|err| {
        panic!("failed to read {}: {err}", manifest_path.display());
    });
    let manifest: PackageManifest = toml::from_str(&raw).expect("parse default package.toml");

    assert_eq!(manifest.name.as_deref(), Some("default"));
    assert_eq!(
        manifest.check_min_ox_version(env!("CARGO_PKG_VERSION")),
        VersionCompatibility::Compatible
    );
}

#[test]
fn official_default_package_skills_are_discovered() {
    let skills_root = workspace_root()
        .join("packages")
        .join("default")
        .join("skills");
    let discovery = SkillRegistry::discover_with_diagnostics(&[skills_root]);

    assert!(
        discovery.diagnostics.is_empty(),
        "unexpected skill discovery diagnostics: {:?}",
        discovery.diagnostics
    );

    let expected = [("feedback", true), ("goal", false)];
    assert_eq!(
        discovery.registry.len(),
        expected.len(),
        "unexpected bundled skill count in packages/default/skills"
    );

    for (name, expected_user_invocable) in expected {
        let skill = discovery
            .registry
            .get(name)
            .unwrap_or_else(|| panic!("expected bundled skill `{name}` to be discovered"));
        assert_eq!(skill.activation, SkillActivation::OnDemand);
        assert_eq!(
            skill.user_invocable, expected_user_invocable,
            "unexpected user_invocable value for bundled skill `{name}`"
        );
    }
}

fn workspace_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(Path::parent)
        .expect("crates/ox-core must live two levels below workspace root")
        .to_path_buf()
}
