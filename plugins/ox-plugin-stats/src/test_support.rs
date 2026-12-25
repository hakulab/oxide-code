use std::path::Path;

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct AttributionRow {
    pub(crate) session_id: Option<String>,
    pub(crate) project_root: Option<String>,
    pub(crate) is_subagent: i64,
    pub(crate) agent_profile: Option<String>,
}

pub(crate) fn read_attribution_rows(db_path: &Path) -> Vec<AttributionRow> {
    let conn = rusqlite::Connection::open(db_path).expect("open sqlite for attribution rows");
    conn.prepare(
        "SELECT session_id, project_root, is_subagent, agent_profile FROM usage_events ORDER BY id ASC",
    )
    .expect("prepare select")
    .query_map([], |row| {
        Ok(AttributionRow {
            session_id: row.get(0)?,
            project_root: row.get(1)?,
            is_subagent: row.get(2)?,
            agent_profile: row.get(3)?,
        })
    })
    .expect("query rows")
    .collect::<Result<_, _>>()
    .expect("collect rows")
}
