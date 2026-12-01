//! What Sona closes, archives or sorts on its own, in batches:
//! housekeeping's daily run, the sorter's runs and the sub-tasks closed with
//! their parent. Each batch is one inbox notice keyed by the batch, whose
//! summary counts every move still standing, and which the user can undo as
//! a whole. The tracker changes a batch writes are marked quiet, so
//! automations do not run on them.

use super::inbox;
use super::items;
use super::loops::LoopRefusal;
use super::types::{WorkActor, WorkOwner, WorkPatch, WorkStatus};
use super::{agents, edit, run_with_meetings, Change, Done, Effects};
use crate::planning::store;
use anyhow::Result;
use rusqlite::types::{FromSql, FromSqlError, FromSqlResult, ValueRef};
use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};

pub(crate) const BATCHES_MIGRATION: &str = "CREATE TABLE planning_sona_moves (
    batch_key TEXT NOT NULL,
    kind TEXT NOT NULL CHECK(kind IN ('closed_stale', 'closed_subtask', 'archived_task',
        'archived_project', 'archived_cycle')),
    target_id TEXT NOT NULL,
    from_status TEXT,
    at_ms INTEGER NOT NULL,
    undone_at_ms INTEGER,
    CHECK((kind IN ('closed_stale', 'closed_subtask')) = (from_status IS NOT NULL))
);
CREATE INDEX planning_sona_moves_batch ON planning_sona_moves(batch_key);
CREATE INDEX planning_sona_moves_target ON planning_sona_moves(target_id, kind);
CREATE TABLE planning_quiet_changes (
    first_seq INTEGER NOT NULL,
    last_seq INTEGER NOT NULL,
    CHECK(first_seq <= last_seq)
);";

/// Lets a move keep the value it replaced and the value it set, for the
/// sorter's owner, priority, status and agent moves. The table is rebuilt to
/// widen its checks, every row and rowid kept.
pub(crate) const SORT_MOVES_MIGRATION: &str = "CREATE TABLE planning_sona_moves_next (
    batch_key TEXT NOT NULL,
    kind TEXT NOT NULL CHECK(kind IN ('closed_stale', 'closed_subtask', 'archived_task',
        'archived_project', 'archived_cycle', 'sorted_status', 'sorted_owner',
        'sorted_priority', 'sorted_handed')),
    target_id TEXT NOT NULL,
    from_status TEXT,
    at_ms INTEGER NOT NULL,
    undone_at_ms INTEGER,
    from_value TEXT,
    to_value TEXT,
    CHECK((kind IN ('closed_stale', 'closed_subtask', 'sorted_status'))
        = (from_status IS NOT NULL)),
    CHECK((kind LIKE 'sorted_%') = (to_value IS NOT NULL))
);
INSERT INTO planning_sona_moves_next (rowid, batch_key, kind, target_id, from_status, at_ms,
        undone_at_ms)
    SELECT rowid, batch_key, kind, target_id, from_status, at_ms, undone_at_ms
    FROM planning_sona_moves;
DROP TABLE planning_sona_moves;
ALTER TABLE planning_sona_moves_next RENAME TO planning_sona_moves;
CREATE INDEX planning_sona_moves_batch ON planning_sona_moves(batch_key);
CREATE INDEX planning_sona_moves_target ON planning_sona_moves(target_id, kind);";

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum MoveKind {
    ClosedStale,
    ClosedSubtask,
    ArchivedTask,
    ArchivedProject,
    ArchivedCycle,
    /// The sorter closed a task: done, canceled or a duplicate.
    SortedStatus,
    SortedOwner,
    SortedPriority,
    /// The sorter handed a task to an agent.
    SortedHanded,
}

crate::planning::types::sql_enum!(MoveKind {
    ClosedStale => "closed_stale",
    ClosedSubtask => "closed_subtask",
    ArchivedTask => "archived_task",
    ArchivedProject => "archived_project",
    ArchivedCycle => "archived_cycle",
    SortedStatus => "sorted_status",
    SortedOwner => "sorted_owner",
    SortedPriority => "sorted_priority",
    SortedHanded => "sorted_handed",
});

/// An owner as a sorted move keeps it: `self`, `nobody` or `person:<id>`.
pub(crate) fn owner_text(owner: &WorkOwner) -> String {
    match owner {
        WorkOwner::Myself => "self".to_owned(),
        WorkOwner::Nobody => "nobody".to_owned(),
        WorkOwner::Person { person_id } => format!("person:{person_id}"),
    }
}

fn owner_from_text(text: &str) -> Option<WorkOwner> {
    match text {
        "self" => Some(WorkOwner::Myself),
        "nobody" => Some(WorkOwner::Nobody),
        other => other
            .strip_prefix("person:")
            .map(|person_id| WorkOwner::Person {
                person_id: person_id.to_owned(),
            }),
    }
}

/// What undoing a batch did.
#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BatchUndo {
    /// Moves put back.
    pub restored: u32,
    /// Moves left alone because the user changed that work since.
    pub skipped: u32,
}

/// Records that Sona moved `target_id` as part of `batch_key`.
pub(crate) fn record(
    conn: &Connection,
    batch_key: &str,
    kind: MoveKind,
    target_id: &str,
    from_status: Option<WorkStatus>,
    at_ms: i64,
) -> Result<()> {
    conn.execute(
        "INSERT INTO planning_sona_moves (batch_key, kind, target_id, from_status, at_ms)
         VALUES (?1, ?2, ?3, ?4, ?5)",
        params![
            batch_key,
            kind.as_str(),
            target_id,
            from_status.map(|status| status.as_str()),
            at_ms
        ],
    )?;
    Ok(())
}

/// One move the sorter made on a task, with the value it replaced.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum Sorted {
    Status { from: WorkStatus, to: WorkStatus },
    Owner { from: WorkOwner, to: WorkOwner },
    Priority { from: u8, to: u8 },
    Handed { from: Option<String>, to: String },
}

/// Records that the sorter made `sorted` on `target_id` as part of
/// `batch_key`.
pub(crate) fn record_sorted(
    conn: &Connection,
    batch_key: &str,
    target_id: &str,
    sorted: &Sorted,
    at_ms: i64,
) -> Result<()> {
    let (kind, from_status, from_value, to_value) = match sorted {
        Sorted::Status { from, to } => (
            MoveKind::SortedStatus,
            Some(*from),
            None,
            to.as_str().to_owned(),
        ),
        Sorted::Owner { from, to } => (
            MoveKind::SortedOwner,
            None,
            Some(owner_text(from)),
            owner_text(to),
        ),
        Sorted::Priority { from, to } => (
            MoveKind::SortedPriority,
            None,
            Some(from.to_string()),
            to.to_string(),
        ),
        Sorted::Handed { from, to } => (MoveKind::SortedHanded, None, from.clone(), to.clone()),
    };
    conn.execute(
        "INSERT INTO planning_sona_moves (batch_key, kind, target_id, from_status, at_ms,
             from_value, to_value)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
        params![
            batch_key,
            kind.as_str(),
            target_id,
            from_status.map(|status| status.as_str()),
            at_ms,
            from_value,
            to_value
        ],
    )?;
    Ok(())
}

/// The newest tracker change, to mark what follows quiet with [`quiet_since`].
pub(crate) fn last_change(conn: &Connection) -> Result<i64> {
    Ok(conn.query_row(
        "SELECT COALESCE(MAX(seq), 0) FROM planning_changes",
        [],
        |row| row.get(0),
    )?)
}

/// Marks every tracker change after `seq` quiet: Sona's own batch wrote it,
/// so automations pass over it.
pub(crate) fn quiet_since(conn: &Connection, seq: i64) -> Result<()> {
    let last = last_change(conn)?;
    if last > seq {
        conn.execute(
            "DELETE FROM planning_quiet_changes
             WHERE last_seq < (SELECT COALESCE(MIN(seq), 0) FROM planning_changes)",
            [],
        )?;
        conn.execute(
            "INSERT INTO planning_quiet_changes (first_seq, last_seq) VALUES (?1, ?2)",
            params![seq + 1, last],
        )?;
    }
    Ok(())
}

fn plural(n: usize, one: &str, many: &str) -> String {
    if n == 1 {
        format!("1 {one}")
    } else {
        format!("{n} {many}")
    }
}

/// What the moves of `batch_key` still standing add up to, as what Sona
/// did: "closed 2 stale tasks; archived 1 project".
fn summary(conn: &Connection, batch_key: &str) -> Result<String> {
    let mut statement = conn.prepare(
        "SELECT m.kind, t.title, m.to_value FROM planning_sona_moves m
         LEFT JOIN planning_tasks t ON t.id = m.target_id
         WHERE m.batch_key = ?1 AND m.undone_at_ms IS NULL
         ORDER BY m.rowid",
    )?;
    let moves = statement
        .query_map([batch_key], |row| {
            Ok((
                row.get::<_, MoveKind>(0)?,
                row.get::<_, Option<String>>(1)?,
                row.get::<_, Option<String>>(2)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let count = |kind: MoveKind| moves.iter().filter(|(k, _, _)| *k == kind).count();
    let count_to = |kind: MoveKind, to: &dyn Fn(&str) -> bool| {
        moves
            .iter()
            .filter(|(k, _, value)| *k == kind && value.as_deref().is_some_and(to))
            .count()
    };
    let mut parts = Vec::new();
    let stale = count(MoveKind::ClosedStale);
    if stale > 0 {
        parts.push(format!("closed {}", plural(stale, "stale task", "stale tasks")));
    }
    let sub_tasks: Vec<&str> = moves
        .iter()
        .filter(|(kind, _, _)| *kind == MoveKind::ClosedSubtask)
        .map(|(_, title, _)| title.as_deref().unwrap_or("a deleted task"))
        .collect();
    if !sub_tasks.is_empty() {
        parts.push(format!(
            "canceled {}: {}",
            plural(sub_tasks.len(), "open sub-task", "open sub-tasks"),
            sub_tasks.join(", ")
        ));
    }
    let mut archived = Vec::new();
    for (kind, one, many) in [
        (MoveKind::ArchivedTask, "task", "tasks"),
        (MoveKind::ArchivedProject, "project", "projects"),
        (MoveKind::ArchivedCycle, "cycle", "cycles"),
    ] {
        let n = count(kind);
        if n > 0 {
            archived.push(plural(n, one, many));
        }
    }
    if !archived.is_empty() {
        parts.push(format!("archived {}", archived.join(", ")));
    }
    for (n, text) in [
        (
            count_to(MoveKind::SortedStatus, &|to| to == "done"),
            "closed {} as done",
        ),
        (
            count_to(MoveKind::SortedStatus, &|to| to == "canceled"),
            "canceled {} with nothing left to do",
        ),
        (
            count_to(MoveKind::SortedStatus, &|to| to == "duplicate"),
            "marked {} as duplicates",
        ),
        (count(MoveKind::SortedHanded), "handed {} to an agent"),
        (
            count_to(MoveKind::SortedOwner, &|to| to == "self"),
            "gave you {}",
        ),
        (
            count_to(MoveKind::SortedOwner, &|to| to.starts_with("person:")),
            "put {} on the person you wait on",
        ),
        (
            count_to(MoveKind::SortedPriority, &|to| to == "2"),
            "raised {} that hold something up this week",
        ),
        (
            count_to(MoveKind::SortedPriority, &|to| to == "4"),
            "lowered {}",
        ),
    ] {
        if n > 0 {
            parts.push(text.replace("{}", &plural(n, "task", "tasks")));
        }
    }
    Ok(parts.join("; "))
}

/// Posts the notice for `batch_key`, or brings the one already there up
/// to date and unread again, so a day's runs add up in one notice.
pub(crate) fn post(
    conn: &Connection,
    task_id: Option<&str>,
    batch_key: &str,
    now_ms: i64,
) -> Result<()> {
    let text = summary(conn, batch_key)?;
    inbox::batch_posted(conn, task_id, batch_key, &text, now_ms)
}

/// Puts back what the batch behind `notice_id` closed, archived or sorted,
/// where the work still stands as Sona left it, in the name of `change`'s
/// actor. The newest move goes back first, so a task sorted twice in one
/// batch ends where it started.
pub(super) fn undo(
    history: &Connection,
    meetings: Option<&Connection>,
    change: Change<'_>,
    notice_id: &str,
    effects: &mut Effects,
) -> Result<BatchUndo> {
    let Some(batch_key) = inbox::batch_key(history, notice_id)? else {
        return Err(LoopRefusal("This notice has nothing to undo.".to_owned()).into());
    };
    let mut statement = history.prepare(
        "SELECT rowid, kind, target_id, from_status, from_value, to_value FROM planning_sona_moves
         WHERE batch_key = ?1 AND undone_at_ms IS NULL ORDER BY rowid DESC",
    )?;
    let moves = statement
        .query_map([&batch_key], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, MoveKind>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, Option<WorkStatus>>(3)?,
                row.get::<_, Option<String>>(4)?,
                row.get::<_, Option<String>>(5)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    if moves.is_empty() {
        return Err(LoopRefusal("Everything here was already undone.".to_owned()).into());
    }
    let mut result = BatchUndo::default();
    for (rowid, kind, target_id, from_status, from_value, to_value) in moves {
        let restored = match (kind, from_status) {
            (
                MoveKind::SortedStatus
                | MoveKind::SortedOwner
                | MoveKind::SortedPriority
                | MoveKind::SortedHanded,
                _,
            ) => put_back_sorted(
                history,
                meetings,
                change,
                &target_id,
                kind,
                from_status,
                from_value.as_deref(),
                to_value.as_deref().unwrap_or_default(),
                effects,
            )?,
            (MoveKind::ClosedStale | MoveKind::ClosedSubtask, Some(from_status)) => {
                let canceled = task_holds(history, &target_id, "status = 'canceled'")?;
                if canceled {
                    let patch = WorkPatch {
                        status: Some(from_status),
                        ..WorkPatch::default()
                    };
                    edit(history, meetings, change, &target_id, &patch, effects)?;
                }
                canceled
            }
            (MoveKind::ArchivedTask, _) => {
                let archived = task_holds(history, &target_id, "archived_at_ms IS NOT NULL")?;
                if archived {
                    let changed = items::set_archived(
                        history,
                        &target_id,
                        false,
                        change.actor,
                        change.at_ms,
                    )?;
                    effects.changed(&changed);
                }
                archived
            }
            (MoveKind::ArchivedProject, _) => {
                let restored = history.execute(
                    "UPDATE planning_projects SET archived_at_ms = NULL, updated_at_ms = ?2
                     WHERE id = ?1 AND archived_at_ms IS NOT NULL",
                    params![target_id, change.at_ms],
                )? > 0;
                if restored && !effects.projects.contains(&target_id) {
                    effects.projects.push(target_id.clone());
                }
                restored
            }
            (MoveKind::ArchivedCycle, _) => {
                history.execute(
                    "UPDATE planning_cycles SET archived_at_ms = NULL
                     WHERE CAST(number AS TEXT) = ?1 AND archived_at_ms IS NOT NULL",
                    [&target_id],
                )? > 0
            }
            (MoveKind::ClosedStale | MoveKind::ClosedSubtask, None) => false,
        };
        if restored {
            result.restored += 1;
        } else {
            result.skipped += 1;
        }
        history.execute(
            "UPDATE planning_sona_moves SET undone_at_ms = ?2 WHERE rowid = ?1",
            params![rowid, change.at_ms],
        )?;
    }
    inbox::batch_handled(history, &batch_key, change.at_ms)?;
    Ok(result)
}

/// Puts back one sorted move on `target_id` when the task still holds the
/// value the sorter set; a task the user changed since is left alone.
#[allow(clippy::too_many_arguments)]
fn put_back_sorted(
    history: &Connection,
    meetings: Option<&Connection>,
    change: Change<'_>,
    target_id: &str,
    kind: MoveKind,
    from_status: Option<WorkStatus>,
    from_value: Option<&str>,
    to_value: &str,
    effects: &mut Effects,
) -> Result<bool> {
    if !task_holds(history, target_id, "1")? {
        return Ok(false);
    }
    let item = items::item(history, target_id)?;
    let patch = match kind {
        MoveKind::SortedStatus if item.status.as_str() == to_value => {
            from_status.map(|status| WorkPatch {
                status: Some(status),
                ..WorkPatch::default()
            })
        }
        MoveKind::SortedOwner if owner_text(&item.owner()) == to_value => {
            from_value.and_then(owner_from_text).map(|owner| WorkPatch {
                owner: Some(owner),
                ..WorkPatch::default()
            })
        }
        MoveKind::SortedPriority if item.priority.to_string() == to_value => from_value
            .and_then(|value| value.parse().ok())
            .map(|priority| WorkPatch {
                priority: Some(priority),
                ..WorkPatch::default()
            }),
        MoveKind::SortedHanded => {
            let held = agents::doer(history, target_id)?.map(|doer| doer.agent);
            if held.as_deref() != Some(to_value) {
                return Ok(false);
            }
            agents::set_doer(history, target_id, from_value, change.at_ms)?;
            effects.item(&item);
            return Ok(true);
        }
        _ => None,
    };
    let Some(patch) = patch else {
        return Ok(false);
    };
    edit(history, meetings, change, target_id, &patch, effects)?;
    Ok(true)
}

/// Whether the live task `id` meets `condition`, a test on its own columns.
fn task_holds(conn: &Connection, id: &str, condition: &str) -> Result<bool> {
    Ok(conn
        .query_row(
            &format!(
                "SELECT {condition} FROM planning_tasks WHERE id = ?1 AND trashed_at_ms IS NULL"
            ),
            [id],
            |row| row.get(0),
        )
        .optional()?
        .unwrap_or(false))
}

/// [`undo`] without the conversations, for a dry run the caller rolls back.
pub(crate) fn rehearse_undo(conn: &Connection, notice_id: &str, now_ms: i64) -> Result<BatchUndo> {
    let change = Change {
        operation_id: "",
        actor: WorkActor::Me,
        at_ms: now_ms,
    };
    undo(conn, None, change, notice_id, &mut Effects::default())
}

/// [`undo`] for the app, the command line and agents, in `actor`'s name.
pub(crate) async fn undo_as(
    app: &tauri::AppHandle,
    actor: WorkActor,
    operation_id: &str,
    notice_id: &str,
) -> Result<BatchUndo, String> {
    let change = Change::now(operation_id, actor);
    run_with_meetings(app, |history, meetings| {
        store::mutate(
            history,
            operation_id,
            "work_housekeeping_undo",
            &notice_id,
            change.at_ms,
            |tx| {
                let mut effects = Effects::default();
                let value = undo(tx, meetings, change, notice_id, &mut effects)?;
                Ok(Done { value, effects })
            },
        )
    })
    .await
}
