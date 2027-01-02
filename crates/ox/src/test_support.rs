//! Shared test fixtures for `ox` unit tests.

use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::process::Command;

use indoc::indoc;

pub(crate) const DISABLE_OFFICIAL_PLUGINS_TOML: &str = indoc! {r#"
    [[plugins]]
    name = "catalog"
    enabled = false

    [[plugins]]
    name = "compaction"
    enabled = false

    [[plugins]]
    name = "memory"
    enabled = false

    [[plugins]]
    name = "schedule"
    enabled = false

    [[plugins]]
    name = "skills"
    enabled = false

    [[plugins]]
    name = "stats"
    enabled = false

    [[plugins]]
    name = "tools"
    enabled = false

    [[plugins]]
    name = "goal"
    enabled = false

    [[plugins]]
    name = "guard"
    enabled = false

    [[plugins]]
    name = "mcp"
    enabled = false
"#};

pub(crate) fn mock_plugin_script() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/mock_plugin.sh")
}

pub(crate) fn mock_plugin_command(mode: &str, args: &[&Path]) -> Vec<String> {
    let mut command = vec![
        "sh".to_owned(),
        mock_plugin_script().to_string_lossy().into_owned(),
        mode.to_owned(),
    ];
    command.extend(args.iter().map(|path| path.to_string_lossy().into_owned()));
    command
}

pub(crate) fn make_fifo(path: &Path) {
    let status = Command::new("mkfifo")
        .arg(path)
        .status()
        .expect("spawn mkfifo");
    assert!(status.success(), "mkfifo failed for {}", path.display());
}

const NOOP_EXECUTABLE: &str = "#!/bin/sh\n";

pub(crate) fn write_executable(dir: &Path, name: &str) -> PathBuf {
    let path = dir.join(name);
    std::fs::write(&path, NOOP_EXECUTABLE).expect("write executable");
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755))
        .expect("chmod executable");
    path
}
