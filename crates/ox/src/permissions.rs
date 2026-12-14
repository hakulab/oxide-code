//! Handlers for the `ox permissions` CLI subcommand.

use std::io::Write;
use std::path::PathBuf;

use anyhow::{Context as _, Result};
use ox_core::permissions::{AllowlistFilter, PermissionScope};
use ox_core::state::StateStore;
use serde_json::json;

/// Opens the SQLite state store at `override_path` or the default XDG state location.
pub(crate) fn open_state_store(override_path: Option<PathBuf>) -> Result<StateStore> {
    if let Some(path) = override_path {
        StateStore::open(&path)
            .with_context(|| format!("failed to open state database {}", path.display()))
    } else {
        StateStore::open_default().context("failed to open default state database")
    }
}

/// Lists persisted tool permission allowlist entries matching `filter`.
pub(crate) fn run_permissions_list(
    store: &StateStore,
    filter: &AllowlistFilter,
    json_output: bool,
    mut stdout: impl Write,
) -> Result<()> {
    let entries = store
        .list_permission_allowlist(filter)
        .context("failed to list permission allowlist entries")?;

    if json_output {
        let payload: Vec<_> = entries
            .iter()
            .map(|entry| {
                json!({
                    "id": entry.id,
                    "scope_type": entry.scope.scope_type(),
                    "scope_key": entry.scope.scope_key(),
                    "tool_name": entry.tool_name,
                    "arg_pattern": entry.arg_pattern,
                    "created_at": entry.created_at,
                })
            })
            .collect();
        let json = serde_json::to_string_pretty(&payload)?;
        writeln!(stdout, "{json}")?;
        return Ok(());
    }

    if entries.is_empty() {
        writeln!(stdout, "No permission allowlist rules found.")?;
        return Ok(());
    }

    for entry in entries {
        let scope_label = match &entry.scope {
            PermissionScope::Session(id) => format!("session:{id}"),
            PermissionScope::Project(path) => format!("project:{}", path.display()),
        };
        let pattern = if entry.arg_pattern.is_empty() {
            "*"
        } else {
            entry.arg_pattern.as_str()
        };
        writeln!(
            stdout,
            "{}\t{scope_label}\t{}\t{pattern}",
            entry.id, entry.tool_name
        )?;
    }
    Ok(())
}

/// Clears persisted tool permission allowlist entries matching `filter`.
pub(crate) fn run_permissions_clear(
    store: &StateStore,
    filter: &AllowlistFilter,
    mut stdout: impl Write,
) -> Result<()> {
    let cleared = store
        .clear_permission_allowlist(filter)
        .context("failed to clear permission allowlist entries")?;
    writeln!(stdout, "Cleared {cleared} permission allowlist rule(s).")?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use insta::assert_snapshot;
    use ox_core::permissions::{AllowlistFilter, PermissionScope};
    use ox_core::state::StateStore;
    use serde_json::Value;

    use super::{run_permissions_clear, run_permissions_list};

    #[test]
    fn permissions_list_and_clear_format_filter_and_json_output() {
        let store = StateStore::open_in_memory().expect("open in-memory state store");

        let mut empty_out = Vec::new();
        run_permissions_list(&store, &AllowlistFilter::all(), false, &mut empty_out)
            .expect("list empty allowlist");
        assert_eq!(
            String::from_utf8(empty_out).expect("utf8"),
            "No permission allowlist rules found.\n"
        );

        let session_scope = PermissionScope::Session("session-1".into());
        let project_scope = PermissionScope::Project(PathBuf::from("/work/app"));
        store
            .add_permission_allowlist(&session_scope, "bash", r#"{"command":"cargo test"}"#)
            .expect("seed session rule");
        store
            .add_permission_allowlist(&project_scope, "read", "")
            .expect("seed project wildcard rule");

        let mut table_out = Vec::new();
        run_permissions_list(&store, &AllowlistFilter::all(), false, &mut table_out)
            .expect("list allowlist table");
        assert_snapshot!(String::from_utf8(table_out).expect("utf8"));

        let mut json_out = Vec::new();
        run_permissions_list(
            &store,
            &AllowlistFilter::all().with_tool_name("bash"),
            true,
            &mut json_out,
        )
        .expect("list allowlist json");
        let parsed: Vec<Value> = serde_json::from_slice(&json_out).expect("parse json output");
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0]["scope_type"], "session");
        assert_eq!(parsed[0]["scope_key"], "session-1");
        assert_eq!(parsed[0]["tool_name"], "bash");
        assert_eq!(parsed[0]["arg_pattern"], r#"{"command":"cargo test"}"#);

        let mut clear_session_out = Vec::new();
        run_permissions_clear(
            &store,
            &AllowlistFilter::all().with_scope(session_scope),
            &mut clear_session_out,
        )
        .expect("clear session scope");
        assert_eq!(
            String::from_utf8(clear_session_out).expect("utf8"),
            "Cleared 1 permission allowlist rule(s).\n"
        );

        let remaining = store
            .list_permission_allowlist(&AllowlistFilter::all())
            .expect("list remaining");
        assert_eq!(remaining.len(), 1);
        assert_eq!(remaining[0].tool_name, "read");

        let mut clear_all_out = Vec::new();
        run_permissions_clear(&store, &AllowlistFilter::all(), &mut clear_all_out)
            .expect("clear all rules");
        assert_eq!(
            String::from_utf8(clear_all_out).expect("utf8"),
            "Cleared 1 permission allowlist rule(s).\n"
        );
    }
}
