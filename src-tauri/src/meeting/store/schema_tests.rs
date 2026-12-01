//! Whole-schema invariants of the meeting store's migrations. They live apart
//! from the feature tests because they judge every table at once.

use super::MIGRATIONS;
use rusqlite::Connection;
use rusqlite_migration::Migrations;

/// Every foreign key whose child columns do not lead an index (or the
/// table's primary key), as `table(columns) -> parent`. Deleting or
/// re-pointing a parent row makes SQLite look up its children by those
/// columns, so without an index each such write reads the whole child table.
pub(crate) fn unindexed_foreign_keys(conn: &Connection) -> Vec<String> {
    let mut tables = conn
        .prepare("SELECT name FROM sqlite_schema WHERE type = 'table' AND name NOT LIKE 'sqlite_%'")
        .expect("list tables");
    let tables: Vec<String> = tables
        .query_map([], |row| row.get(0))
        .expect("read tables")
        .map(|name| name.expect("table name"))
        .collect();
    let mut missing = Vec::new();
    for table in tables {
        let mut keys: Vec<(i64, String, String)> = conn
            .prepare(&format!("SELECT id, \"from\", \"table\" FROM pragma_foreign_key_list('{table}') ORDER BY id, seq"))
            .expect("foreign keys")
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
            .expect("read foreign keys")
            .map(|key| key.expect("foreign key"))
            .collect();
        keys.dedup_by(|next, first| {
            if next.0 == first.0 {
                first.1.push(',');
                first.1.push_str(&next.1);
                true
            } else {
                false
            }
        });
        let leading: Vec<Vec<String>> = index_column_lists(conn, &table);
        for (_, columns, parent) in keys {
            let wanted: Vec<&str> = columns.split(',').collect();
            let covered = leading.iter().any(|index| {
                index.len() >= wanted.len()
                    && index.iter().zip(&wanted).all(|(have, want)| have == want)
            });
            if !covered {
                missing.push(format!("{table}({columns}) -> {parent}"));
            }
        }
    }
    missing.sort();
    missing
}

/// The column lists that can serve a lookup on `table`: each index's columns
/// in order, plus an INTEGER PRIMARY KEY, which is the rowid.
fn index_column_lists(conn: &Connection, table: &str) -> Vec<Vec<String>> {
    let mut lists: Vec<Vec<String>> = conn
        .prepare(&format!("SELECT name FROM pragma_index_list('{table}')"))
        .expect("indexes")
        .query_map([], |row| row.get::<_, String>(0))
        .expect("read indexes")
        .map(|name| {
            let name = name.expect("index name");
            conn.prepare(&format!(
                "SELECT name FROM pragma_index_info('{name}') ORDER BY seqno"
            ))
            .expect("index columns")
            .query_map([], |row| row.get::<_, Option<String>>(0))
            .expect("read index columns")
            .map(|column| column.expect("index column").unwrap_or_default())
            .collect()
        })
        .collect();
    let rowid: Option<String> = conn
        .query_row(
            &format!(
                "SELECT name FROM pragma_table_info('{table}') WHERE pk = 1 AND upper(type) = 'INTEGER' \
                 AND (SELECT count(*) FROM pragma_table_info('{table}') WHERE pk > 0) = 1"
            ),
            [],
            |row| row.get(0),
        )
        .ok();
    lists.extend(rowid.map(|column| vec![column]));
    lists
}

/// Foreign keys left unindexed on purpose. The first three child tables hold
/// a handful of rows per parent (rules per connection, prompts and trash per
/// folder). `workflow_runs.event_id` points at `workflow_events`, which is
/// never deleted or re-keyed, so SQLite never looks its runs up by event.
const UNINDEXED_ON_PURPOSE: &[&str] = &[
    "integration_rules(connection_id) -> integration_connections",
    "meeting_folder_prompts(prompt_id) -> saved_prompts",
    "meeting_folder_trash(folder_id) -> meeting_folders",
    "workflow_runs(event_id) -> workflow_events",
];

#[test]
fn every_foreign_key_of_a_growing_table_leads_an_index() {
    let mut conn = Connection::open_in_memory().expect("open in-memory db");
    Migrations::new(MIGRATIONS.to_vec())
        .to_latest(&mut conn)
        .expect("apply meeting store migrations");
    let missing: Vec<String> = unindexed_foreign_keys(&conn)
        .into_iter()
        .filter(|key| !UNINDEXED_ON_PURPOSE.contains(&key.as_str()))
        .collect();
    assert!(missing.is_empty(), "{missing:#?}");
}

/// Indexes some migration created that are gone after the last one, in the
/// order they vanished. Rebuilding a table (create a copy, drop the old one,
/// rename) silently drops its indexes; a rebuild once dropped
/// `workflow_runs_latest_idx` this way, and only a review caught it.
pub(crate) fn indexes_lost_by_migrating(
    migrations: &[rusqlite_migration::M<'static>],
) -> Vec<String> {
    let all = Migrations::new(migrations.to_vec());
    let mut conn = Connection::open_in_memory().expect("open in-memory db");
    let mut ever = Vec::<String>::new();
    for version in 1..=migrations.len() {
        all.to_version(&mut conn, version)
            .expect("apply one migration");
        for name in index_names(&conn) {
            if !ever.contains(&name) {
                ever.push(name);
            }
        }
    }
    let last = index_names(&conn);
    ever.into_iter()
        .filter(|name| !last.contains(name))
        .collect()
}

fn index_names(conn: &Connection) -> Vec<String> {
    conn.prepare("SELECT name FROM sqlite_schema WHERE type = 'index' AND sql IS NOT NULL")
        .expect("list indexes")
        .query_map([], |row| row.get(0))
        .expect("read indexes")
        .map(|name| name.expect("index name"))
        .collect()
}

/// `meeting_segments_revision_idx` was dropped on purpose: it duplicated the
/// segment table's unique key on the same columns.
#[test]
fn no_meeting_store_migration_loses_an_index_by_accident() {
    assert_eq!(
        indexes_lost_by_migrating(MIGRATIONS),
        vec!["meeting_segments_revision_idx".to_string()]
    );
}
