use std::collections::HashSet;

use anyhow::{Result, ensure};
use serde::{Deserialize, Serialize};
use sqlez::remote_sql::{self, BrowserDraft, SqlBatchQuery, SqlCell, SqlParam};

// Insert parents before their dependent rows when restoring a fresh session.
const TABLES: &[&str] = &[
    "remote_connections",
    "workspaces",
    "recent_navigation_history",
    "pane_groups",
    "panes",
    "center_panes",
    "items",
    "editors",
    "editor_selections",
    "editor_folds",
    "file_folds",
    "scoped_kv_store",
];
const MAX_STATE_SIZE: usize = 1024 * 1024;

#[derive(Serialize, Deserialize)]
struct Table {
    name: String,
    columns: Vec<String>,
    rows: Vec<Vec<SqlParam>>,
}

pub async fn capture() -> Result<Option<String>> {
    let revision = remote_sql::write_revision();
    let tables = futures::future::try_join_all(TABLES.iter().map(|name| async move {
        let sql = match *name {
            "editors" => "SELECT item_id, workspace_id, path, buffer_path, scroll_top_row, \
                          scroll_horizontal_offset, scroll_vertical_offset, NULL AS contents, \
                          language, mtime_seconds, mtime_nanos FROM editors"
                .to_owned(),
            "pane_groups" => "SELECT * FROM pane_groups ORDER BY group_id".to_owned(),
            "scoped_kv_store" => "SELECT namespace, key, value FROM scoped_kv_store WHERE namespace = 'dock_panel_size'".to_owned(),
            name => format!("SELECT * FROM {name}"),
        };
        let table = remote_sql::prefetch_query_result(&sql, &[]).await?;
        Ok::<_, anyhow::Error>(Table {
            name: (*name).to_owned(),
            rows: table
                .rows
                .into_iter()
                .map(|row| row.into_iter().map(cell_to_param).collect())
                .collect(),
            columns: table.columns,
        })
    }))
    .await?;
    if remote_sql::write_revision() != revision
        || !tables
            .iter()
            .any(|table| table.name == "workspaces" && !table.rows.is_empty())
    {
        return Ok(None);
    }
    let state = serde_json::to_string(&tables)?;
    ensure!(
        state.len() <= MAX_STATE_SIZE,
        "Workspace state is too large to save"
    );
    Ok(Some(state))
}

pub async fn restore(state: &str, drafts: &[BrowserDraft]) -> Result<HashSet<usize>> {
    ensure!(
        state.len() <= MAX_STATE_SIZE,
        "Workspace state is too large to restore"
    );
    let tables = serde_json::from_str::<Vec<Table>>(state)?;
    let mut queries = Vec::new();
    let mut restored_drafts = HashSet::new();
    for name in TABLES {
        let Some(table) = tables.iter().find(|table| table.name == *name) else {
            continue;
        };
        if table.rows.is_empty() {
            continue;
        }
        ensure!(
            !table.columns.is_empty()
                && table.columns.iter().all(|column| !column.is_empty()
                    && column
                        .bytes()
                        .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')),
            "Invalid workspace state columns"
        );
        let columns = table.columns.join(", ");
        let parameters = vec!["?"; table.columns.len()].join(", ");
        let sql = if *name == "scoped_kv_store" {
            ensure!(
                table.columns == ["namespace", "key", "value"],
                "Invalid dock size columns"
            );
            "INSERT OR REPLACE INTO scoped_kv_store (namespace, key, value) VALUES (?, ?, ?)"
                .to_owned()
        } else {
            format!("INSERT INTO {name} ({columns}) VALUES ({parameters})")
        };
        for row in &table.rows {
            ensure!(
                row.len() == table.columns.len(),
                "Invalid workspace state row"
            );
            let mut row = row.clone();
            if *name == "scoped_kv_store" {
                ensure!(
                    matches!(row.first(), Some(SqlParam::Text(namespace)) if namespace == "dock_panel_size"),
                    "Invalid dock size namespace"
                );
            }
            if *name == "editors"
                && let Some(index) = apply_draft(&table.columns, &mut row, drafts)
            {
                restored_drafts.insert(index);
            }
            queries.push(SqlBatchQuery::new(sql.clone(), row));
        }
    }
    if !queries.is_empty() {
        ensure!(
            serde_json::to_vec(&queries)?.len() < (2 << 20) - 1024,
            "Workspace state is too large to restore"
        );
        remote_sql::execute_batch_async(queries).await?;
    }
    Ok(restored_drafts)
}

fn apply_draft(columns: &[String], row: &mut [SqlParam], drafts: &[BrowserDraft]) -> Option<usize> {
    let column = |name: &str| columns.iter().position(|column| column == name);
    let item = column("item_id")?;
    let workspace = column("workspace_id")?;
    let path = column("buffer_path")?;
    let (index, draft) =
        drafts
            .iter()
            .enumerate()
            .find(|(_, draft)| match (&draft.path, &row[path]) {
                (Some(path), SqlParam::Text(saved)) => path == saved,
                (None, SqlParam::Null) => {
                    matches!(row[item], SqlParam::Int(id) if id as u64 == draft.item_id)
                        && matches!(row[workspace], SqlParam::Int(id) if id == draft.workspace_id)
                }
                _ => false,
            })?;
    let (seconds, nanos) = draft
        .mtime
        .map(|(seconds, nanos)| (SqlParam::Int(seconds as i64), SqlParam::Int(nanos.into())))
        .unwrap_or((SqlParam::Null, SqlParam::Null));
    for (name, value) in [
        (
            "contents",
            draft
                .contents
                .clone()
                .map_or(SqlParam::Null, SqlParam::Text),
        ),
        (
            "language",
            draft
                .language
                .clone()
                .map_or(SqlParam::Null, SqlParam::Text),
        ),
        ("mtime_seconds", seconds),
        ("mtime_nanos", nanos),
    ] {
        if let Some(index) = column(name) {
            row[index] = value;
        }
    }
    Some(index)
}

fn cell_to_param(cell: SqlCell) -> SqlParam {
    match cell {
        SqlCell::Null => SqlParam::Null,
        SqlCell::Int(value) => SqlParam::Int(value),
        SqlCell::Float(value) => SqlParam::Float(value),
        SqlCell::Text(value) => SqlParam::Text(value),
        SqlCell::Blob(value) => SqlParam::blob(&value),
    }
}
