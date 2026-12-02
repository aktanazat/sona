//! Tracker items in the history database: tasks read as work items, changes
//! written with their history, and the labels, relations, saved views and
//! day plans beside them. Nothing here reads the meeting database; callers
//! check people against it before a change arrives.

use super::super::store::{self, Refusal};
use super::parse;
use super::types::{
    WorkActivity, WorkActivityKind, WorkActor, WorkCounts, WorkDay, WorkDirection, WorkDue,
    WorkItem, WorkItemRef, WorkLabel, WorkOwner, WorkPatch, WorkPlace, WorkProgress, WorkRelation,
    WorkRelationKind, WorkStatus, WorkView, WorkViewInput,
};
use anyhow::Result;
use chrono::{Datelike, Days, Local, NaiveDate, TimeZone};
use rusqlite::{params, Connection, OptionalExtension, Row};
use std::collections::{HashMap, HashSet};
use uuid::Uuid;

const ITEM_COLUMNS: &str = "t.id, t.number, t.title, t.details, t.status, t.priority, t.project_id,
    t.milestone_id, t.owner_person_id, t.owner_is_self, t.due_at_ms, t.source_loop_id,
    t.duplicate_of, t.snoozed_until_ms, t.archived_at_ms, t.status_changed_at_ms,
    t.created_at_ms, t.updated_at_ms, t.revision, t.sort_order,
    (SELECT group_concat(label_id) FROM planning_task_labels WHERE task_id = t.id), t.cycle,
    t.parent_id, t.estimate, t.completed_at_ms, t.for_person_id";

/// The largest estimate, the top of Linear's extended exponential scale.
pub(crate) const MAX_ESTIMATE: u8 = 64;

fn read_item(row: &Row<'_>) -> rusqlite::Result<WorkItem> {
    let owner_person_id: Option<String> = row.get(8)?;
    let owner_is_self: bool = row.get(9)?;
    let mut label_ids = row
        .get::<_, Option<String>>(20)?
        .map(|ids| ids.split(',').map(str::to_owned).collect::<Vec<_>>())
        .unwrap_or_default();
    label_ids.sort();
    Ok(WorkItem {
        id: row.get(0)?,
        number: row.get(1)?,
        title: row.get(2)?,
        details: row.get(3)?,
        status: row.get(4)?,
        priority: row.get(5)?,
        project_id: row.get(6)?,
        milestone_id: row.get(7)?,
        direction: owner_direction(owner_is_self, owner_person_id.is_some()),
        owner_person_id,
        owner_is_self,
        due_at_ms: row.get(10)?,
        label_ids,
        source_loop_id: row.get(11)?,
        duplicate_of_id: row.get(12)?,
        snoozed_until_ms: row.get(13)?,
        archived_at_ms: row.get(14)?,
        status_changed_at_ms: row.get(15)?,
        created_at_ms: row.get(16)?,
        updated_at_ms: row.get(17)?,
        revision: row.get(18)?,
        sort_order: row.get(19)?,
        cycle: row.get(21)?,
        parent_id: row.get(22)?,
        estimate: row.get(23)?,
        completed_at_ms: row.get(24)?,
        for_person_id: row.get(25)?,
    })
}

pub(crate) fn item(conn: &Connection, id: &str) -> Result<WorkItem> {
    conn.query_row(
        &format!("SELECT {ITEM_COLUMNS} FROM planning_tasks t WHERE t.id = ?1"),
        [id],
        read_item,
    )
    .optional()?
    .ok_or_else(|| Refusal::NotFound.into())
}

/// How often the item comes back, as it was said, when it was.
pub(crate) fn recurrence(conn: &Connection, id: &str) -> Result<Option<String>> {
    Ok(conn.query_row(
        "SELECT recurrence FROM planning_tasks WHERE id = ?1",
        [id],
        |row| row.get(0),
    )?)
}

/// How often each repeating item comes back, by id.
pub(crate) fn repeats(conn: &Connection) -> Result<HashMap<String, String>> {
    let mut statement =
        conn.prepare("SELECT id, recurrence FROM planning_tasks WHERE recurrence IS NOT NULL")?;
    let rows = statement.query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

/// `words` as the one repeat they say, in the parser's words: "Every
/// Monday" is kept as "every monday". Anything else is refused.
fn every(words: &str, now_ms: i64) -> Result<String> {
    Local
        .timestamp_millis_opt(now_ms)
        .single()
        .and_then(|now| parse::repeat(words, &now))
        .map(|(every, _)| every)
        .ok_or_else(|| Refusal::Invalid.into())
}

/// A repeat a patch changes, from what it was to what it becomes, in the
/// parser's words.
pub(crate) struct RepeatChange {
    pub from: Option<String>,
    pub to: Option<String>,
}

/// The repeat `patch` gives the item, when that differs from the one it
/// has.
pub(crate) fn repeat_change(
    conn: &Connection,
    id: &str,
    patch: &WorkPatch,
    now_ms: i64,
) -> Result<Option<RepeatChange>> {
    let Some(words) = &patch.recurrence else {
        return Ok(None);
    };
    let to = words
        .as_deref()
        .map(|words| every(words, now_ms))
        .transpose()?;
    let from = recurrence(conn, id)?;
    Ok((from != to).then_some(RepeatChange { from, to }))
}

/// Every item, oldest first, with archived ones only when asked.
pub(crate) fn items(conn: &Connection, include_archived: bool) -> Result<Vec<WorkItem>> {
    let mut statement = conn.prepare(&format!(
        "SELECT {ITEM_COLUMNS} FROM planning_tasks t
         WHERE (?1 OR t.archived_at_ms IS NULL) AND t.trashed_at_ms IS NULL
         ORDER BY t.number"
    ))?;
    let rows = statement.query_map([include_archived], read_item)?;
    Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
}

/// Predicates known before the description and labels are read. All values
/// are bound; SQL fragments come only from the supported fields below.
pub(super) struct Candidates {
    sql: String,
    values: Vec<rusqlite::types::Value>,
}

impl Candidates {
    fn new(include_archived: bool) -> Self {
        let mut sql =
            format!("SELECT {ITEM_COLUMNS} FROM planning_tasks t WHERE t.trashed_at_ms IS NULL");
        if !include_archived {
            sql.push_str(" AND t.archived_at_ms IS NULL");
        }
        Self {
            sql,
            values: Vec::new(),
        }
    }

    fn condition(&mut self, predicate: &str) {
        self.sql.push_str(" AND ");
        self.sql.push_str(predicate);
    }

    fn bound(&mut self, predicate: &str, value: impl Into<rusqlite::types::Value>) {
        self.condition(predicate);
        self.values.push(value.into());
    }

    pub(super) fn for_query(
        query: &super::WorkQuery,
        owners: Option<&HashSet<&str>>,
        raised: Option<&HashSet<String>>,
        cycle: Option<super::cycles::CycleWant>,
        now: i64,
    ) -> Result<Self> {
        let mut read = Self::new(query.include_archived);
        if let Some(projects) = &query.project_ids {
            let predicate = if projects.iter().any(|id| id == "none") {
                "(t.project_id IN (SELECT value FROM json_each(?)) OR t.project_id IS NULL)"
            } else {
                "t.project_id IN (SELECT value FROM json_each(?))"
            };
            read.bound(predicate, serde_json::to_string(projects)?);
        }
        if let Some(owners) = owners {
            read.bound(
                "t.owner_person_id IN (SELECT value FROM json_each(?))",
                serde_json::to_string(owners)?,
            );
        }
        if let Some(ids) = raised {
            read.bound(
                "t.id IN (SELECT value FROM json_each(?))",
                serde_json::to_string(ids)?,
            );
        }
        if let Some(statuses) = &query.statuses {
            read.bound(
                "t.status IN (SELECT value FROM json_each(?))",
                serde_json::to_string(statuses)?,
            );
        }
        if let Some(direction) = query.direction {
            read.condition(match direction {
                WorkDirection::Mine => "t.owner_is_self",
                WorkDirection::WaitingOn => "NOT t.owner_is_self AND t.owner_person_id IS NOT NULL",
                WorkDirection::Unattributed => "NOT t.owner_is_self AND t.owner_person_id IS NULL",
            });
        }
        if let Some(labels) = &query.label_ids {
            read.bound(
                "EXISTS (SELECT 1 FROM planning_task_labels l WHERE l.task_id = t.id
                AND l.label_id IN (SELECT value FROM json_each(?)))",
                serde_json::to_string(labels)?,
            );
        }
        if let Some(priorities) = &query.priorities {
            read.bound(
                "t.priority IN (SELECT value FROM json_each(?))",
                serde_json::to_string(priorities)?,
            );
        }
        if let Some(before) = query.due_before_ms {
            read.bound("t.due_at_ms < ?", before);
        }
        if let Some(cycle) = cycle {
            match cycle {
                super::cycles::CycleWant::In(number) => read.bound("t.cycle = ?", number),
                super::cycles::CycleWant::NoCycle => read.condition("t.cycle IS NULL"),
                super::cycles::CycleWant::Nothing => read.condition("FALSE"),
            }
        }
        if !query.include_snoozed {
            read.awake(now);
        }
        Ok(read)
    }

    pub(super) fn for_person(people: &HashSet<&str>, now: i64) -> Result<Self> {
        let mut read = Self::new(false);
        read.bound(
            "(t.owner_person_id IN (SELECT value FROM json_each(?1)) OR
            t.for_person_id IN (SELECT value FROM json_each(?1)))",
            serde_json::to_string(people)?,
        );
        read.awake(now);
        Ok(read)
    }

    fn awake(&mut self, now: i64) {
        self.bound(
            "(t.snoozed_until_ms IS NULL OR t.snoozed_until_ms <= ?)",
            now,
        );
    }

    pub(super) fn read(
        mut self,
        conn: &Connection,
        after: Option<i64>,
        limit: Option<i64>,
    ) -> Result<Vec<WorkItem>> {
        if let Some(after) = after {
            self.bound("t.number > ?", after);
        }
        self.sql.push_str(" ORDER BY t.number");
        if let Some(limit) = limit {
            self.sql.push_str(" LIMIT ?");
            self.values.push(limit.into());
        }
        let mut statement = conn.prepare_cached(&self.sql)?;
        let rows = statement.query_map(rusqlite::params_from_iter(&self.values), read_item)?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }
}

/// The item that tracks a meeting commitment, archived or not.
pub(crate) fn by_source_loop(conn: &Connection, loop_id: &str) -> Result<Option<WorkItem>> {
    Ok(conn
        .query_row(
            &format!("SELECT {ITEM_COLUMNS} FROM planning_tasks t WHERE t.source_loop_id = ?1"),
            [loop_id],
            read_item,
        )
        .optional()?)
}

/// The item and every item marked a duplicate of it.
pub(crate) fn family(conn: &Connection, root_id: &str) -> Result<Vec<WorkItem>> {
    let mut statement = conn.prepare(&format!(
        "SELECT {ITEM_COLUMNS} FROM planning_tasks t
         WHERE t.id = ?1 OR t.duplicate_of = ?1
         ORDER BY t.id != ?1, t.number"
    ))?;
    let rows = statement.query_map([root_id], read_item)?;
    Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
}

/// The task `parent_id` names, once it is sure `id` would not end up under
/// itself: no task above the parent is `id`.
fn existing_parent(conn: &Connection, id: &str, parent_id: &str) -> Result<String> {
    let parent_id = item(conn, &store::uuid(parent_id)?)?.id;
    let looped: bool = conn.query_row(
        "WITH RECURSIVE above(id, depth) AS (
             SELECT ?2, 0
             UNION
             SELECT t.parent_id, above.depth + 1 FROM planning_tasks t
             JOIN above ON t.id = above.id
             WHERE t.parent_id IS NOT NULL AND above.depth < 10000
         )
         SELECT EXISTS(SELECT 1 FROM above WHERE id = ?1)",
        params![id, parent_id],
        |row| row.get(0),
    )?;
    if looped {
        return Err(Refusal::ParentLoop.into());
    }
    Ok(parent_id)
}

/// Another task as a detail page names it.
pub(crate) fn item_ref(conn: &Connection, id: &str) -> Result<WorkItemRef> {
    let item = item(conn, id)?;
    Ok(WorkItemRef {
        id: item.id,
        number: item.number,
        title: item.title,
        status: item.status,
    })
}

/// A task's sub-tasks, archived ones left out, in number order.
pub(crate) fn sub_tasks(conn: &Connection, parent_id: &str) -> Result<Vec<WorkItem>> {
    let mut statement = conn.prepare(&format!(
        "SELECT {ITEM_COLUMNS} FROM planning_tasks t
         WHERE t.parent_id = ?1 AND t.archived_at_ms IS NULL ORDER BY t.number"
    ))?;
    let rows = statement.query_map([parent_id], read_item)?;
    Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
}

/// Each parent's sub-tasks done out of all of them, by the parent's id.
/// Archived, canceled and duplicate sub-tasks count for neither.
pub(super) fn sub_task_progress(
    conn: &Connection,
    keys: &super::RowKeys,
) -> Result<HashMap<String, WorkProgress>> {
    let mut statement = keys.prepare(
        conn,
        "SELECT parent_id, sum(status = 'done'), count(*) FROM planning_tasks
         WHERE parent_id IS NOT NULL AND archived_at_ms IS NULL
           AND status NOT IN ('canceled', 'duplicate') /*scope*/
         GROUP BY parent_id",
        "AND parent_id IN (SELECT value FROM json_each(?1))",
    )?;
    let rows = statement.query_map(keys.params(), |row| {
        Ok((
            row.get(0)?,
            WorkProgress {
                done: row.get(1)?,
                total: row.get(2)?,
            },
        ))
    })?;
    Ok(rows.collect::<rusqlite::Result<HashMap<_, _>>>()?)
}

/// Whether `parent_id` is still open while its progress reads complete:
/// every live sub-task closed and at least one of them done.
pub(crate) fn sub_tasks_finished(conn: &Connection, parent_id: &str) -> Result<bool> {
    let finished = conn
        .query_row(
            "SELECT EXISTS (SELECT 1 FROM planning_tasks s
                    WHERE s.parent_id = p.id AND s.archived_at_ms IS NULL AND s.status = 'done')
                AND NOT EXISTS (SELECT 1 FROM planning_tasks s
                    WHERE s.parent_id = p.id AND s.archived_at_ms IS NULL
                      AND s.status NOT IN ('done', 'canceled', 'duplicate'))
             FROM planning_tasks p
             WHERE p.id = ?1 AND p.archived_at_ms IS NULL
               AND p.status NOT IN ('done', 'canceled', 'duplicate')",
            [parent_id],
            |row| row.get(0),
        )
        .optional()?;
    Ok(finished.unwrap_or(false))
}

/// Live sub-tasks under `parent_id` that were accepted and are still open,
/// with their status, for closing them when their parent closes.
pub(crate) fn open_sub_tasks(
    conn: &Connection,
    parent_id: &str,
) -> Result<Vec<(String, WorkStatus)>> {
    let mut statement = conn.prepare_cached(
        "SELECT id, status FROM planning_tasks
         WHERE parent_id = ?1 AND archived_at_ms IS NULL AND trashed_at_ms IS NULL
           AND status IN ('backlog', 'not_started', 'in_progress')
         ORDER BY number",
    )?;
    let ids = statement
        .query_map([parent_id], |row| Ok((row.get(0)?, row.get(1)?)))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(ids)
}

/// Whether `parent_id` is live and waiting to start (backlog or todo).
pub(crate) fn parent_can_start(conn: &Connection, parent_id: &str) -> Result<bool> {
    let waiting = conn
        .query_row(
            "SELECT status IN ('backlog', 'not_started')
             FROM planning_tasks
             WHERE id = ?1 AND archived_at_ms IS NULL",
            [parent_id],
            |row| row.get(0),
        )
        .optional()?;
    Ok(waiting.unwrap_or(false))
}

/// The owner a new sub-task takes when none is given: the user when the
/// parent is theirs, else the one owner every sub-task already shares, else
/// nobody.
pub(crate) fn inherited_owner(conn: &Connection, parent: &WorkItem) -> Result<WorkOwner> {
    if parent.owner_is_self {
        return Ok(WorkOwner::Myself);
    }
    let siblings = sub_tasks(conn, &parent.id)?;
    let Some(first) = siblings.first().map(WorkItem::owner) else {
        return Ok(WorkOwner::Nobody);
    };
    Ok(if siblings.iter().all(|sibling| sibling.owner() == first) {
        first
    } else {
        WorkOwner::Nobody
    })
}

fn clean_title(value: &str) -> Result<&str> {
    let value = value.trim();
    if value.is_empty() {
        return Err(Refusal::Invalid.into());
    }
    Ok(value)
}

fn clean_details(value: Option<&str>) -> Option<String> {
    value
        .map(str::trim)
        .filter(|details| !details.is_empty())
        .map(str::to_owned)
}

fn owner_columns(owner: &WorkOwner) -> (bool, Option<&str>) {
    match owner {
        WorkOwner::Myself => (true, None),
        WorkOwner::Person { person_id } => (false, Some(person_id)),
        WorkOwner::Nobody => (false, None),
    }
}

fn existing_milestone(conn: &Connection, id: &str, project_id: Option<&str>) -> Result<String> {
    let id = store::uuid(id)?;
    if Some(store::milestone(conn, &id)?.project_id.as_str()) != project_id {
        return Err(Refusal::InvalidMembership.into());
    }
    Ok(id)
}

fn existing_labels(conn: &Connection, ids: &[String], kept: &[String]) -> Result<Vec<String>> {
    let labels = ids
        .iter()
        .map(|id| store::uuid(id))
        .collect::<Result<Vec<_>>>()?;
    let mut statement =
        conn.prepare_cached("SELECT EXISTS(SELECT 1 FROM planning_labels WHERE id = ?1)")?;
    for id in &labels {
        if !statement.query_row([id], |row| row.get::<_, bool>(0))? {
            return Err(Refusal::NotFound.into());
        }
    }
    let mut labels = one_per_group(conn, &labels, kept)?;
    labels.sort();
    labels.dedup();
    Ok(labels)
}

pub(crate) fn one_per_group(
    conn: &Connection,
    ids: &[String],
    kept: &[String],
) -> Result<Vec<String>> {
    let mut group_of =
        conn.prepare_cached("SELECT group_name, group_multi FROM planning_labels WHERE id = ?1")?;
    let mut groups = Vec::with_capacity(ids.len());
    for id in ids {
        let group: Option<String> = group_of
            .query_row([id], |row| {
                let name: Option<String> = row.get(0)?;
                let multi: bool = row.get(1)?;
                Ok(if multi { None } else { name })
            })
            .optional()?
            .flatten();
        groups.push((id, group));
    }
    Ok(keep_one_per_group(ids, kept, |id| {
        groups
            .iter()
            .find(|(other, _)| *other == id)
            .and_then(|(_, group)| group.clone())
    }))
}

pub(crate) fn keep_one_per_group(
    ids: &[String],
    kept: &[String],
    group_of: impl Fn(&str) -> Option<String>,
) -> Vec<String> {
    let ordered = ids
        .iter()
        .filter(|id| kept.contains(id))
        .chain(ids.iter().filter(|id| !kept.contains(id)));
    let mut chosen: Vec<(Option<String>, &String)> = Vec::with_capacity(ids.len());
    for id in ordered {
        let group = group_of(id);
        if group.is_some() {
            chosen.retain(|(other, _)| *other != group);
        }
        chosen.push((group, id));
    }
    ids.iter()
        .filter(|id| chosen.iter().any(|(_, chosen)| chosen == id))
        .cloned()
        .collect()
}

fn write_labels(conn: &Connection, task_id: &str, label_ids: &[String]) -> Result<()> {
    conn.execute(
        "DELETE FROM planning_task_labels
         WHERE task_id = ?1 AND label_id NOT IN (SELECT value FROM json_each(?2))",
        rusqlite::params![task_id, serde_json::to_string(label_ids)?],
    )?;
    let mut scoped = conn.prepare_cached(
        "SELECT EXISTS(SELECT 1 FROM planning_labels WHERE id = ?1 AND scope = 'projects')",
    )?;
    for label_id in label_ids {
        if scoped.query_row([label_id], |row| row.get::<_, bool>(0))? {
            return Err(Refusal::LabelScope.into());
        }
    }
    let mut statement = conn.prepare_cached(
        "INSERT OR IGNORE INTO planning_task_labels (task_id, label_id) VALUES (?1, ?2)",
    )?;
    for label_id in label_ids {
        statement.execute([task_id, label_id])?;
    }
    Ok(())
}

pub(crate) fn record(
    conn: &Connection,
    task_id: &str,
    now_ms: i64,
    actor: WorkActor,
    kind: WorkActivityKind,
    from: Option<&str>,
    to: Option<&str>,
) -> Result<String> {
    record_end(conn, task_id, now_ms, actor, kind, (from, to), None)
}

/// Records one end of a link. `mirror_of` is the entry already written for
/// its other end: the link is history on both tasks and one piece of news.
fn record_end(
    conn: &Connection,
    task_id: &str,
    now_ms: i64,
    actor: WorkActor,
    kind: WorkActivityKind,
    (from, to): (Option<&str>, Option<&str>),
    mirror_of: Option<&str>,
) -> Result<String> {
    let id = Uuid::new_v4().to_string();
    conn.execute(
        "INSERT INTO planning_task_activity (id, task_id, at_ms, actor, kind, from_value, to_value)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
        params![id, task_id, now_ms, actor.as_str(), kind.as_str(), from, to],
    )?;
    super::inbox::on_activity(
        conn,
        &super::inbox::Entry {
            task_id,
            activity_id: &id,
            actor,
            kind,
            from,
            to,
            mirror_of,
        },
        now_ms,
    )?;
    Ok(id)
}

/// A new item before it has an id or a number. The owner's person, when
/// there is one, was already checked against the meeting database.
pub(crate) struct NewItem<'a> {
    pub title: &'a str,
    pub details: Option<&'a str>,
    pub status: WorkStatus,
    pub priority: u8,
    pub project_id: Option<&'a str>,
    pub milestone_id: Option<&'a str>,
    pub owner: &'a WorkOwner,
    pub due_at_ms: Option<i64>,
    pub label_ids: &'a [String],
    pub source_loop_id: Option<&'a str>,
    pub recurrence: Option<&'a str>,
}

pub(crate) fn insert(
    conn: &Connection,
    new: &NewItem<'_>,
    actor: WorkActor,
    now_ms: i64,
) -> Result<WorkItem> {
    if new.status == WorkStatus::Duplicate || new.priority > 4 {
        return Err(Refusal::Invalid.into());
    }
    let project_id = new
        .project_id
        .map(|id| super::views::existing_project(conn, id))
        .transpose()?;
    let milestone_id = new
        .milestone_id
        .map(|id| existing_milestone(conn, id, project_id.as_deref()))
        .transpose()?;
    let label_ids = existing_labels(conn, new.label_ids, &[])?;
    let title = clean_title(new.title)?;
    let recurrence = new
        .recurrence
        .map(|words| every(words, now_ms))
        .transpose()?;
    let number: i64 = conn.query_row(
        "UPDATE planning_work_counter SET next_number = next_number + 1 WHERE id = 1
         RETURNING next_number - 1",
        [],
        |row| row.get(0),
    )?;
    let (owner_is_self, owner_person_id) = owner_columns(new.owner);
    let id = Uuid::new_v4().to_string();
    let cycle = super::cycles::fitting(conn, new.status, new.due_at_ms, now_ms)?;
    conn.execute(
        "INSERT INTO planning_tasks (id, number, project_id, milestone_id, title, details,
            due_at_ms, owner_person_id, owner_is_self, status, priority, source_loop_id,
            status_changed_at_ms, sort_order, revision, created_at_ms, updated_at_ms, recurrence,
            cycle, completed_at_ms)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?13, 1, ?13, ?13, ?14, ?15,
            CASE WHEN ?10 = 'done' THEN ?13 END)",
        params![
            id,
            number,
            project_id,
            milestone_id,
            title,
            clean_details(new.details),
            new.due_at_ms,
            owner_person_id,
            owner_is_self,
            new.status.as_str(),
            new.priority,
            new.source_loop_id,
            now_ms,
            recurrence,
            cycle
        ],
    )?;
    write_labels(conn, &id, &label_ids)?;
    record(
        conn,
        &id,
        now_ms,
        actor,
        WorkActivityKind::Created,
        None,
        Some(new.status.as_str()),
    )?;
    if let Some(cycle) = cycle {
        record(
            conn,
            &id,
            now_ms,
            actor,
            WorkActivityKind::Cycle,
            None,
            Some(&cycle.to_string()),
        )?;
    }
    relate_mentions(conn, &id, None, new.details, actor, now_ms)?;
    item(conn, &id)
}

/// Copies a task beside it, under the same parent, with its fields and its
/// evidence, so a copy of a task drawn from a meeting is hidden wherever
/// that meeting is; with `with_subtasks` its sub-tasks come too, each under
/// its parent's copy, leaving out those in `hidden` and theirs. The copy of
/// a duplicate starts not started, and a cycle that has ended stays
/// behind. Returns the copy first, then its sub-tasks' copies.
pub(crate) fn copy(
    conn: &Connection,
    id: &str,
    with_subtasks: bool,
    hidden: &HashSet<String>,
    actor: WorkActor,
    now_ms: i64,
) -> Result<Vec<WorkItem>> {
    let original = item(conn, &store::uuid(id)?)?;
    let mut copies = Vec::new();
    copy_under(
        conn,
        &original,
        original.parent_id.as_deref(),
        with_subtasks.then_some(hidden),
        actor,
        now_ms,
        &mut copies,
    )?;
    Ok(copies)
}

fn copy_under(
    conn: &Connection,
    original: &WorkItem,
    parent_id: Option<&str>,
    subtasks_but: Option<&HashSet<String>>,
    actor: WorkActor,
    now_ms: i64,
    copies: &mut Vec<WorkItem>,
) -> Result<()> {
    let recurrence = recurrence(conn, &original.id)?;
    let status = match original.status {
        WorkStatus::Duplicate => WorkStatus::NotStarted,
        status => status,
    };
    let made = insert(
        conn,
        &NewItem {
            title: &original.title,
            details: original.details.as_deref(),
            status,
            priority: original.priority,
            project_id: original.project_id.as_deref(),
            milestone_id: original.milestone_id.as_deref(),
            owner: &original.owner(),
            due_at_ms: original.due_at_ms,
            label_ids: &original.label_ids,
            source_loop_id: None,
            recurrence: recurrence.as_deref(),
        },
        actor,
        now_ms,
    )?;
    copy_evidence(conn, original, &made.id, now_ms)?;
    let cycle = match original.cycle {
        Some(number)
            if made.cycle != Some(number) && super::cycles::is_open(conn, number, now_ms)? =>
        {
            Some(Some(number))
        }
        _ => None,
    };
    let copied = apply(
        conn,
        &made.id,
        &WorkPatch {
            parent_id: parent_id.map(|parent_id| Some(parent_id.to_owned())),
            cycle,
            estimate: original.estimate.map(Some),
            for_person_id: original.for_person_id.clone().map(Some),
            ..WorkPatch::default()
        },
        WorkActivityKind::Status,
        actor,
        now_ms,
    )?
    .after;
    let parent_of_subtasks = copied.id.clone();
    copies.push(copied);
    if let Some(hidden) = subtasks_but {
        for sub_task in sub_tasks(conn, &original.id)? {
            if hidden.contains(&sub_task.id) {
                continue;
            }
            copy_under(
                conn,
                &sub_task,
                Some(&parent_of_subtasks),
                Some(hidden),
                actor,
                now_ms,
                copies,
            )?;
        }
    }
    Ok(())
}

/// Gives a copy the original's evidence links, and its meeting commitment
/// as a loop link: only one task tracks a commitment, but every copy draws
/// on it.
fn copy_evidence(conn: &Connection, original: &WorkItem, copy_id: &str, now_ms: i64) -> Result<()> {
    let mut statement = conn.prepare(
        "SELECT source_kind, source_id, at_ms, meeting_note_id, end_ms, caption
         FROM planning_evidence_links WHERE target_kind = 'task' AND target_id = ?1",
    )?;
    let links = statement
        .query_map([&original.id], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, Option<i64>>(2)?,
                row.get::<_, Option<String>>(3)?,
                row.get::<_, Option<i64>>(4)?,
                row.get::<_, Option<String>>(5)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let commitment = original
        .source_loop_id
        .clone()
        .map(|loop_id| ("loop".to_owned(), loop_id, None, None, None, None));
    for (kind, source_id, at_ms, note_id, end_ms, caption) in links.into_iter().chain(commitment) {
        conn.execute(
            "INSERT OR IGNORE INTO planning_evidence_links (id, target_kind, target_id,
                source_kind, source_id, at_ms, revision, created_at_ms, meeting_note_id, end_ms,
                caption)
             VALUES (?1, 'task', ?2, ?3, ?4, ?5, 1, ?6, ?7, ?8, ?9)",
            params![
                Uuid::new_v4().to_string(),
                copy_id,
                kind,
                source_id,
                at_ms,
                now_ms,
                note_id,
                end_ms,
                caption
            ],
        )?;
    }
    Ok(())
}

/// One item before and after a change; equal when the change asked for
/// nothing new.
pub(crate) struct Changed {
    pub before: WorkItem,
    pub after: WorkItem,
}

fn joined(ids: &[String]) -> String {
    ids.join(",")
}

fn ms(value: Option<i64>) -> Option<String> {
    value.map(|value| value.to_string())
}

/// Applies `patch` to one item and writes a history entry per field it
/// changed. A status change is filed under `status_kind`, so accepting and
/// declining read as themselves. Marking a duplicate has its own path,
/// because it needs the item it duplicates.
pub(crate) fn apply(
    conn: &Connection,
    id: &str,
    patch: &WorkPatch,
    status_kind: WorkActivityKind,
    actor: WorkActor,
    now_ms: i64,
) -> Result<Changed> {
    let before = item(conn, id)?;
    let mut next = before.clone();
    if let Some(title) = &patch.title {
        clean_title(title)?.clone_into(&mut next.title);
    }
    if let Some(details) = &patch.details {
        next.details = clean_details(details.as_deref());
    }
    if let Some(status) = patch.status {
        if status == WorkStatus::Duplicate && before.status != WorkStatus::Duplicate {
            return Err(Refusal::Invalid.into());
        }
        if status != WorkStatus::Duplicate {
            next.duplicate_of_id = None;
        }
        next.status = status;
    }
    if let Some(priority) = patch.priority {
        if priority > 4 {
            return Err(Refusal::Invalid.into());
        }
        next.priority = priority;
    }
    if let Some(project_id) = &patch.project_id {
        next.project_id = project_id
            .as_deref()
            .map(|id| super::views::existing_project(conn, id))
            .transpose()?;
        if next.project_id != before.project_id {
            next.milestone_id = None;
        }
    }
    if let Some(milestone_id) = &patch.milestone_id {
        next.milestone_id = milestone_id
            .as_deref()
            .map(|id| existing_milestone(conn, id, next.project_id.as_deref()))
            .transpose()?;
    }
    if let Some(owner) = &patch.owner {
        let (owner_is_self, owner_person_id) = owner_columns(owner);
        next.owner_is_self = owner_is_self;
        next.owner_person_id = owner_person_id.map(str::to_owned);
        next.direction = owner.direction();
    }
    if let Some(due_at_ms) = patch.due_at_ms {
        next.due_at_ms = due_at_ms;
    }
    if let Some(label_ids) = &patch.label_ids {
        next.label_ids = existing_labels(conn, label_ids, &before.label_ids)?;
    }
    if let Some(snoozed_until_ms) = patch.snoozed_until_ms {
        next.snoozed_until_ms = snoozed_until_ms;
    }
    let repeats = repeat_change(conn, id, patch, now_ms)?;
    match patch.cycle {
        Some(Some(cycle)) => next.cycle = Some(super::cycles::open(conn, cycle, now_ms)?),
        Some(None) => next.cycle = None,
        None if before.cycle.is_none() => {
            let moved_on = next.status != before.status
                && matches!(next.status, WorkStatus::InProgress | WorkStatus::Done);
            if moved_on {
                next.cycle = super::cycles::fitting(conn, next.status, next.due_at_ms, now_ms)?;
            } else if next.status.is_open() && next.due_at_ms != before.due_at_ms {
                next.cycle =
                    super::cycles::fitting(conn, WorkStatus::NotStarted, next.due_at_ms, now_ms)?;
            }
        }
        None => {}
    }
    if let Some(parent_id) = &patch.parent_id {
        next.parent_id = parent_id
            .as_deref()
            .map(|parent_id| existing_parent(conn, id, parent_id))
            .transpose()?;
    }
    if let Some(estimate) = patch.estimate {
        if estimate.is_some_and(|points| points > MAX_ESTIMATE) {
            return Err(Refusal::Invalid.into());
        }
        next.estimate = estimate;
    }
    if let Some(for_person_id) = &patch.for_person_id {
        next.for_person_id.clone_from(for_person_id);
    }
    next.completed_at_ms = match (before.status, next.status) {
        (WorkStatus::Done, WorkStatus::Done) => before.completed_at_ms,
        (_, WorkStatus::Done) => Some(now_ms),
        _ => None,
    };
    if next == before && repeats.is_none() {
        return Ok(Changed {
            after: before.clone(),
            before,
        });
    }
    let status_changed_at_ms = if next.status == before.status {
        before.status_changed_at_ms
    } else {
        now_ms
    };
    conn.execute(
        "UPDATE planning_tasks SET title = ?2, details = ?3, status = ?4, priority = ?5,
            project_id = ?6, milestone_id = ?7, owner_person_id = ?8, owner_is_self = ?9,
            due_at_ms = ?10, duplicate_of = ?11, snoozed_until_ms = ?12,
            status_changed_at_ms = ?13, revision = revision + 1, updated_at_ms = ?14, cycle = ?15,
            parent_id = ?16, estimate = ?17, completed_at_ms = ?18, for_person_id = ?19
         WHERE id = ?1",
        params![
            id,
            next.title,
            next.details,
            next.status.as_str(),
            next.priority,
            next.project_id,
            next.milestone_id,
            next.owner_person_id,
            next.owner_is_self,
            next.due_at_ms,
            next.duplicate_of_id,
            next.snoozed_until_ms,
            status_changed_at_ms,
            now_ms,
            next.cycle,
            next.parent_id,
            next.estimate,
            next.completed_at_ms,
            next.for_person_id
        ],
    )?;
    if next.label_ids != before.label_ids {
        write_labels(conn, id, &next.label_ids)?;
    }
    if let Some(repeat) = &repeats {
        conn.execute(
            "UPDATE planning_tasks SET recurrence = ?2 WHERE id = ?1",
            params![id, repeat.to],
        )?;
    }
    let note = |kind: WorkActivityKind, from: Option<String>, to: Option<String>| {
        record(
            conn,
            id,
            now_ms,
            actor,
            kind,
            from.as_deref(),
            to.as_deref(),
        )
    };
    if next.status != before.status {
        note(
            status_kind,
            Some(before.status.as_str().to_owned()),
            Some(next.status.as_str().to_owned()),
        )?;
    }
    if next.priority != before.priority {
        note(
            WorkActivityKind::Priority,
            Some(before.priority.to_string()),
            Some(next.priority.to_string()),
        )?;
    }
    if next.owner() != before.owner() {
        note(
            WorkActivityKind::Owner,
            Some(before.owner().history_value()),
            Some(next.owner().history_value()),
        )?;
    }
    if next.due_at_ms != before.due_at_ms {
        note(
            WorkActivityKind::Due,
            ms(before.due_at_ms),
            ms(next.due_at_ms),
        )?;
    }
    if next.project_id != before.project_id {
        note(
            WorkActivityKind::Project,
            before.project_id.clone(),
            next.project_id.clone(),
        )?;
    }
    if next.title != before.title {
        note(
            WorkActivityKind::Title,
            Some(before.title.clone()),
            Some(next.title.clone()),
        )?;
    }
    if next.details != before.details {
        let activity = note(WorkActivityKind::Details, None, None)?;
        super::versions::saved(
            conn,
            &before,
            next.details.as_deref(),
            &activity,
            actor,
            now_ms,
        )?;
        relate_mentions(
            conn,
            id,
            before.details.as_deref(),
            next.details.as_deref(),
            actor,
            now_ms,
        )?;
    }
    if next.label_ids != before.label_ids {
        note(
            WorkActivityKind::Labels,
            Some(joined(&before.label_ids)),
            Some(joined(&next.label_ids)),
        )?;
    }
    if next.snoozed_until_ms != before.snoozed_until_ms {
        note(
            WorkActivityKind::Snoozed,
            ms(before.snoozed_until_ms),
            ms(next.snoozed_until_ms),
        )?;
    }
    if let Some(repeat) = repeats {
        note(WorkActivityKind::Recurrence, repeat.from, repeat.to)?;
    }
    if next.cycle != before.cycle {
        note(
            WorkActivityKind::Cycle,
            before.cycle.map(|cycle| cycle.to_string()),
            next.cycle.map(|cycle| cycle.to_string()),
        )?;
    }
    if next.parent_id != before.parent_id {
        note(
            WorkActivityKind::Parent,
            before.parent_id.clone(),
            next.parent_id.clone(),
        )?;
    }
    if next.estimate != before.estimate {
        note(
            WorkActivityKind::Estimate,
            before.estimate.map(|points| points.to_string()),
            next.estimate.map(|points| points.to_string()),
        )?;
    }
    if next.for_person_id != before.for_person_id {
        note(
            WorkActivityKind::ForPerson,
            before.for_person_id.clone(),
            next.for_person_id.clone(),
        )?;
    }
    if !before.status.is_closed() && matches!(next.status, WorkStatus::Done | WorkStatus::Canceled)
    {
        super::recur::follow(conn, id, actor, now_ms)?;
    }
    Ok(Changed {
        before,
        after: item(conn, id)?,
    })
}

/// Moves an item between cycles with the history entry the cycle's chart
/// reads.
pub(crate) fn place_in_cycle(
    conn: &Connection,
    id: &str,
    from: Option<i64>,
    to: Option<i64>,
    actor: WorkActor,
    now_ms: i64,
) -> Result<()> {
    conn.execute(
        "UPDATE planning_tasks SET cycle = ?2, revision = revision + 1, updated_at_ms = ?3
         WHERE id = ?1",
        params![id, to, now_ms],
    )?;
    record(
        conn,
        id,
        now_ms,
        actor,
        WorkActivityKind::Cycle,
        from.map(|cycle| cycle.to_string()).as_deref(),
        to.map(|cycle| cycle.to_string()).as_deref(),
    )?;
    Ok(())
}

/// Gives a task made from another tracker the day it was made there and,
/// when it is done, the moment it was finished there.
pub(crate) fn backdate(
    conn: &Connection,
    id: &str,
    created_at_ms: Option<i64>,
    completed_at_ms: Option<i64>,
) -> Result<()> {
    conn.execute(
        "UPDATE planning_tasks
            SET created_at_ms = coalesce(?2, created_at_ms),
                completed_at_ms = CASE WHEN status = 'done' THEN coalesce(?3, completed_at_ms) END
          WHERE id = ?1",
        params![id, created_at_ms, completed_at_ms],
    )?;
    Ok(())
}

/// Hides an item from every list, or brings it back. Its status, and the
/// loop it tracks, stay as they were.
pub(crate) fn set_archived(
    conn: &Connection,
    id: &str,
    archived: bool,
    actor: WorkActor,
    now_ms: i64,
) -> Result<Changed> {
    let before = item(conn, id)?;
    if before.archived_at_ms.is_some() == archived {
        return Ok(Changed {
            after: before.clone(),
            before,
        });
    }
    conn.execute(
        "UPDATE planning_tasks SET archived_at_ms = ?2, revision = revision + 1, updated_at_ms = ?3
         WHERE id = ?1",
        params![id, archived.then_some(now_ms), now_ms],
    )?;
    let kind = if archived {
        WorkActivityKind::Archived
    } else {
        WorkActivityKind::Restored
    };
    record(conn, id, now_ms, actor, kind, None, None)?;
    Ok(Changed {
        before,
        after: item(conn, id)?,
    })
}

/// Says an item still stands without changing it: it counts as touched
/// now, so the morning's question about month-old work leaves it alone.
pub(crate) fn keep(conn: &Connection, id: &str, actor: WorkActor, now_ms: i64) -> Result<Changed> {
    let before = item(conn, id)?;
    conn.execute(
        "UPDATE planning_tasks SET revision = revision + 1, updated_at_ms = ?2 WHERE id = ?1",
        params![before.id, now_ms],
    )?;
    record(
        conn,
        &before.id,
        now_ms,
        actor,
        WorkActivityKind::Kept,
        None,
        None,
    )?;
    Ok(Changed {
        after: item(conn, &before.id)?,
        before,
    })
}

/// Moves tasks in the manual order every list shares, keeping their order
/// among themselves. Only the order changes: a move is no edit, so the
/// tasks keep their last-updated time and get no history entry. When no
/// gap is left between the neighbors, every task is spaced out again.
/// Returns each task whose place changed.
pub(crate) fn place_manually(
    conn: &Connection,
    ids: &[String],
    place: &WorkPlace,
) -> Result<Vec<Changed>> {
    let order = conn
        .prepare("SELECT id, sort_order FROM planning_tasks ORDER BY sort_order, number")?
        .query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, f64>(1)?))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let (moving, mut rest): (Vec<_>, Vec<_>) =
        order.iter().cloned().partition(|(id, _)| ids.contains(id));
    if moving.is_empty() || ids.iter().any(|id| !moving.iter().any(|(at, _)| at == id)) {
        return Err(Refusal::NotFound.into());
    }
    let at = match place {
        WorkPlace::Top => 0,
        WorkPlace::Bottom => rest.len(),
        WorkPlace::Before(anchor) | WorkPlace::After(anchor) => {
            let index = rest
                .iter()
                .position(|(id, _)| id == anchor)
                .ok_or(Refusal::Invalid)?;
            index + usize::from(matches!(place, WorkPlace::After(_)))
        }
    };
    let count = u32::try_from(moving.len()).map_err(|_| Refusal::Invalid)?;
    let below = at.checked_sub(1).map(|index| rest[index].1);
    let above = rest.get(at).map(|(_, sort)| *sort);
    let (low, step) = match (below, above) {
        (Some(low), Some(high)) => (low, (high - low) / (f64::from(count) + 1.0)),
        (Some(low), None) => (low, 1.0),
        (None, Some(high)) => (high - f64::from(count) - 1.0, 1.0),
        (None, None) => (0.0, 1.0),
    };
    let fitted: Vec<f64> = (1..=count).map(|n| low + step * f64::from(n)).collect();
    let fits = fitted.first().is_some_and(|first| *first > low)
        && fitted.windows(2).all(|pair| pair[0] < pair[1])
        && above.is_none_or(|high| fitted.last().is_some_and(|last| *last < high));
    let moved: Vec<(String, f64)> = moving
        .into_iter()
        .zip(fitted)
        .map(|((id, _), sort)| (id, sort))
        .collect();
    rest.splice(at..at, moved.iter().cloned());
    let placed = if fits {
        moved
    } else {
        (0_u32..)
            .zip(&rest)
            .map(|(index, (id, _))| (id.clone(), f64::from(index) * 1024.0))
            .collect()
    };
    let was: HashMap<&str, f64> = order
        .iter()
        .map(|(id, sort)| (id.as_str(), *sort))
        .collect();
    let mut changed = Vec::new();
    for (id, sort) in placed {
        if was.get(id.as_str()) == Some(&sort) {
            continue;
        }
        let before = item(conn, &id)?;
        conn.execute(
            "UPDATE planning_tasks SET sort_order = ?2, revision = revision + 1 WHERE id = ?1",
            params![id, sort],
        )?;
        changed.push(Changed {
            after: item(conn, &id)?,
            before,
        });
    }
    Ok(changed)
}

/// Marks `id` a duplicate of `of_id`'s original and hands its evidence and
/// its own duplicates to that original, so every duplicate points at one
/// item that is not one. Returns the original's id and every item changed.
pub(crate) fn mark_duplicate(
    conn: &Connection,
    id: &str,
    of_id: &str,
    actor: WorkActor,
    now_ms: i64,
) -> Result<(String, Vec<Changed>)> {
    let before = item(conn, id)?;
    let target = item(conn, of_id)?;
    let root = target.duplicate_of_id.clone().unwrap_or(target.id);
    if root == before.id {
        return Err(Refusal::Invalid.into());
    }
    let mut changed = Vec::new();
    if before.duplicate_of_id.as_deref() != Some(root.as_str()) {
        let status_changed_at_ms = if before.status == WorkStatus::Duplicate {
            before.status_changed_at_ms
        } else {
            now_ms
        };
        conn.execute(
            "UPDATE planning_tasks SET status = 'duplicate', duplicate_of = ?2,
                status_changed_at_ms = ?3, completed_at_ms = NULL, revision = revision + 1,
                updated_at_ms = ?4
             WHERE id = ?1",
            params![before.id, root, status_changed_at_ms, now_ms],
        )?;
        record(
            conn,
            &before.id,
            now_ms,
            actor,
            WorkActivityKind::Duplicate,
            Some(before.status.as_str()),
            Some(&root),
        )?;
        changed.push(Changed {
            after: item(conn, &before.id)?,
            before,
        });
    }
    let mut statement = conn.prepare(&format!(
        "SELECT {ITEM_COLUMNS} FROM planning_tasks t WHERE t.duplicate_of = ?1 ORDER BY t.number"
    ))?;
    let followers = statement
        .query_map([id], read_item)?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    for follower in followers {
        conn.execute(
            "UPDATE planning_tasks SET duplicate_of = ?2, revision = revision + 1, updated_at_ms = ?3
             WHERE id = ?1",
            params![follower.id, root, now_ms],
        )?;
        changed.push(Changed {
            after: item(conn, &follower.id)?,
            before: follower,
        });
    }
    conn.execute(
        "UPDATE OR IGNORE planning_evidence_links SET target_id = ?2
         WHERE target_kind = 'task' AND target_id = ?1",
        params![id, root],
    )?;
    Ok((root, changed))
}

/// Moves an item's status for a loop that moved in a meeting, filed as
/// Sona's doing.
pub(crate) fn follow(
    conn: &Connection,
    id: &str,
    status: WorkStatus,
    now_ms: i64,
) -> Result<Changed> {
    apply(
        conn,
        id,
        &WorkPatch {
            status: Some(status),
            ..WorkPatch::default()
        },
        WorkActivityKind::Status,
        WorkActor::Sona,
        now_ms,
    )
}

/// The open status an item held before it was last closed, for a reopen
/// that should put it back where it was.
pub(crate) fn status_before_close(conn: &Connection, id: &str) -> Result<WorkStatus> {
    let from: Option<String> = conn
        .query_row(
            "SELECT from_value FROM planning_task_activity
             WHERE task_id = ?1 AND (kind = 'duplicate' OR (kind IN ('status', 'accepted', 'declined')
               AND to_value IN ('done', 'canceled')))
             ORDER BY at_ms DESC, rowid DESC LIMIT 1",
            [id],
            |row| row.get(0),
        )
        .optional()?
        .flatten();
    Ok(match from.as_deref() {
        Some("triage") => WorkStatus::Triage,
        Some("backlog") => WorkStatus::Backlog,
        Some("in_progress") => WorkStatus::InProgress,
        _ => WorkStatus::NotStarted,
    })
}

pub(crate) fn activity(conn: &Connection, task_id: &str) -> Result<Vec<WorkActivity>> {
    let mut statement = conn.prepare(
        "SELECT a.id, a.task_id, a.at_ms, a.actor, a.kind, a.from_value, a.to_value, n.agent,
                r.reason, n.via
         FROM planning_task_activity a
         LEFT JOIN planning_activity_agents n ON n.activity_id = a.id
         LEFT JOIN planning_activity_reasons r ON r.activity_id = a.id
         WHERE a.task_id = ?1 ORDER BY a.at_ms, a.rowid",
    )?;
    let rows = statement.query_map([task_id], |row| {
        Ok(WorkActivity {
            id: row.get(0)?,
            item_id: row.get(1)?,
            at_ms: row.get(2)?,
            actor: row.get(3)?,
            kind: row.get(4)?,
            from: row.get(5)?,
            to: row.get(6)?,
            agent: row.get(7)?,
            via: row.get(9)?,
            reason: row.get(8)?,
        })
    })?;
    Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
}

fn read_relation(row: &Row<'_>) -> rusqlite::Result<WorkRelation> {
    Ok(WorkRelation {
        id: row.get(0)?,
        from_id: row.get(1)?,
        to_id: row.get(2)?,
        kind: row.get(3)?,
    })
}

pub(crate) fn relations(conn: &Connection, task_id: &str) -> Result<Vec<WorkRelation>> {
    let mut statement = conn.prepare(
        "SELECT id, from_id, to_id, kind FROM planning_task_relations
         WHERE from_id = ?1 OR to_id = ?1 ORDER BY created_at_ms, id",
    )?;
    let rows = statement.query_map([task_id], read_relation)?;
    Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
}

/// How many unfinished items block each item, by the blocked item's id.
pub(super) fn open_blockers(
    conn: &Connection,
    keys: &super::RowKeys,
) -> Result<HashMap<String, u32>> {
    let mut statement = keys.prepare(
        conn,
        "SELECT r.to_id, count(*) FROM planning_task_relations r
         JOIN planning_tasks b ON b.id = r.from_id
         WHERE r.kind = 'blocks' AND b.status NOT IN ('done', 'canceled', 'duplicate')
           AND b.archived_at_ms IS NULL /*scope*/
         GROUP BY r.to_id",
        "AND r.to_id IN (SELECT value FROM json_each(?1))",
    )?;
    let rows = statement.query_map(keys.params(), |row| Ok((row.get(0)?, row.get(1)?)))?;
    Ok(rows.collect::<rusqlite::Result<HashMap<_, _>>>()?)
}

/// How many meetings raised each item, by the id of the item its family
/// follows: the meetings its commitments were said in and the meetings
/// cited as its evidence, each counted once.
pub(super) fn meetings_raised(
    conn: &Connection,
    roots: &super::RowKeys,
) -> Result<HashMap<String, u32>> {
    let mut statement = roots.prepare(
        conn,
        "WITH family AS NOT MATERIALIZED (
            SELECT t.id, t.source_loop_id, COALESCE(t.duplicate_of, t.id) AS root
            FROM planning_tasks t WHERE TRUE /*scope*/
         )
         SELECT root, count(DISTINCT meeting) FROM (
             SELECT root, substr(source_loop_id, 1, 36) AS meeting
             FROM family WHERE instr(source_loop_id, ':') = 37
             UNION ALL
             SELECT t.root, CASE e.source_kind
                 WHEN 'meeting' THEN e.source_id ELSE substr(e.source_id, 1, 36) END
             FROM family t JOIN planning_evidence_links e ON e.target_id = t.id
             WHERE e.target_kind = 'task' AND (e.source_kind = 'meeting'
                 OR (e.source_kind = 'loop' AND instr(e.source_id, ':') = 37))
         ) GROUP BY root",
        "AND (t.duplicate_of IN (SELECT value FROM json_each(?1)) OR
              (t.duplicate_of IS NULL AND t.id IN (SELECT value FROM json_each(?1))))",
    )?;
    let rows = statement.query_map(roots.params(), |row| Ok((row.get(0)?, row.get(1)?)))?;
    Ok(rows.collect::<rusqlite::Result<HashMap<_, _>>>()?)
}

fn relation_mark(kind: WorkRelationKind, outgoing: bool, other: &str) -> String {
    let verb = match (kind, outgoing) {
        (WorkRelationKind::Blocks, true) => "blocks",
        (WorkRelationKind::Blocks, false) => "blocked_by",
        (WorkRelationKind::Related, _) => "related",
    };
    format!("{verb}:{other}")
}

/// Links two items, or hands back the link already there: "related" reads
/// the same both ways, so its reverse counts as the same link.
pub(crate) fn add_relation(
    conn: &Connection,
    from_id: &str,
    to_id: &str,
    kind: WorkRelationKind,
    actor: WorkActor,
    now_ms: i64,
) -> Result<WorkRelation> {
    let from_id = item(conn, &store::uuid(from_id)?)?.id;
    let to_id = item(conn, &store::uuid(to_id)?)?.id;
    if from_id == to_id {
        return Err(Refusal::Invalid.into());
    }
    let existing = conn
        .query_row(
            "SELECT id, from_id, to_id, kind FROM planning_task_relations
             WHERE kind = ?3 AND ((from_id = ?1 AND to_id = ?2)
                OR (kind = 'related' AND from_id = ?2 AND to_id = ?1))",
            params![from_id, to_id, kind.as_str()],
            read_relation,
        )
        .optional()?;
    if let Some(relation) = existing {
        return Ok(relation);
    }
    let id = Uuid::new_v4().to_string();
    conn.execute(
        "INSERT INTO planning_task_relations (id, from_id, to_id, kind, created_at_ms)
         VALUES (?1, ?2, ?3, ?4, ?5)",
        params![id, from_id, to_id, kind.as_str(), now_ms],
    )?;
    let outgoing = relation_mark(kind, true, &to_id);
    let incoming = relation_mark(kind, false, &from_id);
    let made = record(
        conn,
        &from_id,
        now_ms,
        actor,
        WorkActivityKind::Relation,
        None,
        Some(&outgoing),
    )?;
    record_end(
        conn,
        &to_id,
        now_ms,
        actor,
        WorkActivityKind::Relation,
        (None, Some(&incoming)),
        Some(&made),
    )?;
    Ok(WorkRelation {
        id,
        from_id,
        to_id,
        kind,
    })
}

/// The task numbers `text` names as `S-12` or `@S-12`, as task pages link
/// them, each once.
fn mentioned(text: &str) -> Vec<i64> {
    let bytes = text.as_bytes();
    let word = |byte: u8| byte.is_ascii_alphanumeric() || byte == b'_';
    let mut numbers = Vec::new();
    let mut at = 0;
    while let Some(found) = text[at..].find("S-") {
        let start = at + found;
        let digits = start + 2;
        let end = bytes[digits..]
            .iter()
            .position(|byte| !byte.is_ascii_digit())
            .map_or(bytes.len(), |length| digits + length);
        at = digits;
        let bounded =
            (start == 0 || !word(bytes[start - 1])) && (end == bytes.len() || !word(bytes[end]));
        if end == digits || !bounded {
            continue;
        }
        if let Ok(number) = text[digits..end].parse::<i64>() {
            if !numbers.contains(&number) {
                numbers.push(number);
            }
        }
    }
    numbers
}

/// Links `task_id` as related to each task `text` mentions that `before`
/// did not, skipping itself, unknown or deleted numbers, and tasks already
/// linked to it either way.
pub(crate) fn relate_mentions(
    conn: &Connection,
    task_id: &str,
    before: Option<&str>,
    text: Option<&str>,
    actor: WorkActor,
    now_ms: i64,
) -> Result<()> {
    let Some(text) = text else {
        return Ok(());
    };
    let known = before.map(mentioned).unwrap_or_default();
    for number in mentioned(text) {
        if known.contains(&number) {
            continue;
        }
        let other: Option<String> = conn
            .query_row(
                "SELECT id FROM planning_tasks
                 WHERE number = ?1 AND id != ?2 AND trashed_at_ms IS NULL",
                params![number, task_id],
                |row| row.get(0),
            )
            .optional()?;
        let Some(other) = other else {
            continue;
        };
        let linked: bool = conn.query_row(
            "SELECT EXISTS (SELECT 1 FROM planning_task_relations
                 WHERE (from_id = ?1 AND to_id = ?2) OR (from_id = ?2 AND to_id = ?1))",
            params![task_id, other],
            |row| row.get(0),
        )?;
        if !linked {
            add_relation(
                conn,
                task_id,
                &other,
                WorkRelationKind::Related,
                actor,
                now_ms,
            )?;
        }
    }
    Ok(())
}

pub(crate) fn remove_relation(
    conn: &Connection,
    id: &str,
    actor: WorkActor,
    now_ms: i64,
) -> Result<WorkRelation> {
    let relation = conn
        .query_row(
            "SELECT id, from_id, to_id, kind FROM planning_task_relations WHERE id = ?1",
            [store::uuid(id)?],
            read_relation,
        )
        .optional()?
        .ok_or(Refusal::NotFound)?;
    conn.execute(
        "DELETE FROM planning_task_relations WHERE id = ?1",
        [&relation.id],
    )?;
    let outgoing = relation_mark(relation.kind, true, &relation.to_id);
    let incoming = relation_mark(relation.kind, false, &relation.from_id);
    let removed = record(
        conn,
        &relation.from_id,
        now_ms,
        actor,
        WorkActivityKind::Relation,
        Some(&outgoing),
        None,
    )?;
    record_end(
        conn,
        &relation.to_id,
        now_ms,
        actor,
        WorkActivityKind::Relation,
        (Some(&incoming), None),
        Some(&removed),
    )?;
    Ok(relation)
}

pub(crate) const LABEL_COLUMNS: &str =
    "id, name, hue, revision, group_name, retired_at_ms, scope, description, group_multi";

pub(crate) fn read_label(row: &Row<'_>) -> rusqlite::Result<WorkLabel> {
    Ok(WorkLabel {
        id: row.get(0)?,
        name: row.get(1)?,
        hue: row.get(2)?,
        revision: row.get(3)?,
        group: row.get(4)?,
        retired_at_ms: row.get(5)?,
        scope: row.get(6)?,
        description: row.get(7)?,
        group_multi: row.get(8)?,
    })
}

pub(crate) fn labels(conn: &Connection) -> Result<Vec<WorkLabel>> {
    let mut statement = conn.prepare(&format!(
        "SELECT {LABEL_COLUMNS} FROM planning_labels ORDER BY lower(name), id"
    ))?;
    let rows = statement.query_map([], read_label)?;
    Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
}

/// Creates a label, or renames and recolors one. Names are unique ignoring
/// case. A `description` of `None` keeps the one it has; a blank one
/// clears it.
pub(crate) fn save_label(
    conn: &Connection,
    id: Option<&str>,
    name: &str,
    hue: f64,
    description: Option<&str>,
    now_ms: i64,
) -> Result<WorkLabel> {
    let name = clean_title(name)?;
    if !(0.0..=360.0).contains(&hue) {
        return Err(Refusal::Invalid.into());
    }
    let id = match id {
        Some(id) => store::uuid(id)?,
        None => Uuid::new_v4().to_string(),
    };
    let taken: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM planning_labels WHERE lower(name) = lower(?1) AND id != ?2)",
        params![name, id],
        |row| row.get(0),
    )?;
    if taken {
        return Err(Refusal::Invalid.into());
    }
    let described = description.map(str::trim).filter(|d| !d.is_empty());
    conn.execute(
        "INSERT INTO planning_labels
            (id, name, hue, description, revision, created_at_ms, updated_at_ms)
         VALUES (?1, ?2, ?3, ?4, 1, ?6, ?6)
         ON CONFLICT(id) DO UPDATE SET name = excluded.name, hue = excluded.hue,
            description = CASE WHEN ?5 THEN excluded.description ELSE description END,
            revision = revision + 1, updated_at_ms = excluded.updated_at_ms",
        params![id, name, hue, described, description.is_some(), now_ms],
    )?;
    Ok(conn.query_row(
        &format!("SELECT {LABEL_COLUMNS} FROM planning_labels WHERE id = ?1"),
        [&id],
        read_label,
    )?)
}

/// Deletes a label and takes it off every item; returns those items.
pub(crate) fn delete_label(conn: &Connection, id: &str) -> Result<Vec<String>> {
    let id = store::uuid(id)?;
    let mut statement = conn
        .prepare("SELECT task_id FROM planning_task_labels WHERE label_id = ?1 ORDER BY task_id")?;
    let tasks = statement
        .query_map([&id], |row| row.get(0))?
        .collect::<rusqlite::Result<Vec<String>>>()?;
    conn.execute(
        "DELETE FROM planning_task_labels WHERE label_id = ?1",
        [&id],
    )?;
    if conn.execute("DELETE FROM planning_labels WHERE id = ?1", [&id])? == 0 {
        return Err(Refusal::NotFound.into());
    }
    Ok(tasks)
}

const VIEW_COLUMNS: &str = "id, name, query_json, display_json, revision, icon, project_id";

type ViewRow = (
    String,
    String,
    String,
    String,
    i64,
    Option<String>,
    Option<String>,
);

fn read_view(row: &Row<'_>) -> rusqlite::Result<ViewRow> {
    Ok((
        row.get(0)?,
        row.get(1)?,
        row.get(2)?,
        row.get(3)?,
        row.get(4)?,
        row.get(5)?,
        row.get(6)?,
    ))
}

fn view_from((id, name, query, display, revision, icon, project_id): ViewRow) -> Result<WorkView> {
    Ok(WorkView {
        id,
        name,
        query: serde_json::from_str(&query)?,
        display: serde_json::from_str(&display)?,
        revision,
        icon,
        project_id,
    })
}

pub(crate) fn views(conn: &Connection) -> Result<Vec<WorkView>> {
    let mut statement = conn.prepare(&format!(
        "SELECT {VIEW_COLUMNS} FROM planning_views ORDER BY created_at_ms, id"
    ))?;
    let rows = statement
        .query_map([], read_view)?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    rows.into_iter().map(view_from).collect()
}

pub(crate) fn save_view(
    conn: &Connection,
    id: Option<&str>,
    view: &WorkViewInput,
    now_ms: i64,
) -> Result<WorkView> {
    if view
        .query
        .filters
        .iter()
        .any(|filter| filter.has_empty_group() || filter.has_invalid_repeat())
    {
        return Err(Refusal::Invalid.into());
    }
    let name = clean_title(&view.name)?;
    let icon = super::views::clean_icon(view.icon.as_deref())?;
    let project_id = view
        .project_id
        .as_deref()
        .map(|project| super::views::existing_project(conn, project))
        .transpose()?;
    let id = match id {
        Some(id) => store::uuid(id)?,
        None => Uuid::new_v4().to_string(),
    };
    conn.execute(
        "INSERT INTO planning_views (id, name, query_json, display_json, revision, created_at_ms,
            updated_at_ms, icon, project_id)
         VALUES (?1, ?2, ?3, ?4, 1, ?5, ?5, ?6, ?7)
         ON CONFLICT(id) DO UPDATE SET name = excluded.name, query_json = excluded.query_json,
            display_json = excluded.display_json, revision = revision + 1,
            updated_at_ms = excluded.updated_at_ms, icon = excluded.icon,
            project_id = excluded.project_id",
        params![
            id,
            name,
            serde_json::to_string(&view.query)?,
            serde_json::to_string(&view.display)?,
            now_ms,
            icon,
            project_id
        ],
    )?;
    view_from(conn.query_row(
        &format!("SELECT {VIEW_COLUMNS} FROM planning_views WHERE id = ?1"),
        [&id],
        read_view,
    )?)
}

pub(crate) fn delete_view(conn: &Connection, id: &str) -> Result<()> {
    if conn.execute(
        "DELETE FROM planning_views WHERE id = ?1",
        [store::uuid(id)?],
    )? == 0
    {
        return Err(Refusal::NotFound.into());
    }
    Ok(())
}

/// The most items one day's plan focuses on.
const FOCUS_LIMIT: usize = 3;

/// A local calendar day as `YYYY-MM-DD`.
fn clean_day(value: &str) -> Result<String> {
    NaiveDate::parse_from_str(value, "%Y-%m-%d")
        .map(|day| day.format("%Y-%m-%d").to_string())
        .map_err(|_| Refusal::Invalid.into())
}

/// The plan made for a local day, empty when none was.
pub(crate) fn day(conn: &Connection, day: &str) -> Result<WorkDay> {
    let day = clean_day(day)?;
    let saved: Option<(String, i64)> = conn
        .query_row(
            "SELECT focus_json, planned_at_ms FROM planning_days WHERE day = ?1",
            [&day],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;
    Ok(match saved {
        Some((focus, planned_at_ms)) => WorkDay {
            day,
            focus_ids: serde_json::from_str(&focus)?,
            planned_at_ms: Some(planned_at_ms),
        },
        None => WorkDay {
            day,
            focus_ids: Vec::new(),
            planned_at_ms: None,
        },
    })
}

/// Saves a day's plan over any earlier one. Each focus item exists, and
/// is named once.
pub(crate) fn plan_day(
    conn: &Connection,
    day: &str,
    focus_ids: &[String],
    now_ms: i64,
) -> Result<WorkDay> {
    if focus_ids.len() > FOCUS_LIMIT {
        return Err(Refusal::Invalid.into());
    }
    let mut focus = Vec::with_capacity(focus_ids.len());
    for id in focus_ids {
        let id = item(conn, &store::uuid(id)?)?.id;
        if focus.contains(&id) {
            return Err(Refusal::Invalid.into());
        }
        focus.push(id);
    }
    conn.execute(
        "INSERT INTO planning_days (day, focus_json, planned_at_ms) VALUES (?1, ?2, ?3)
         ON CONFLICT(day) DO UPDATE SET focus_json = excluded.focus_json,
             planned_at_ms = excluded.planned_at_ms",
        params![clean_day(day)?, serde_json::to_string(&focus)?, now_ms],
    )?;
    self::day(conn, day)
}

pub(crate) fn local_midnight_ms(day: NaiveDate) -> Result<i64> {
    let midnight = day
        .and_hms_opt(0, 0, 0)
        .ok_or_else(|| anyhow::anyhow!("midnight is outside the calendar"))?;
    Local
        .from_local_datetime(&midnight)
        .earliest()
        .map(|at| at.timestamp_millis())
        .ok_or_else(|| anyhow::anyhow!("local midnight does not exist"))
}

pub(crate) fn local_today(now_ms: i64) -> Result<NaiveDate> {
    Ok(Local
        .timestamp_millis_opt(now_ms)
        .single()
        .ok_or_else(|| anyhow::anyhow!("clock is outside the supported calendar"))?
        .date_naive())
}

/// Where the day `days` after `today` starts on this Mac's clock, in epoch ms.
pub(crate) fn day_start_ms(today: NaiveDate, days: u64) -> Result<i64> {
    let day = today
        .checked_add_days(Days::new(days))
        .ok_or_else(|| anyhow::anyhow!("that day is outside the calendar"))?;
    local_midnight_ms(day)
}

/// Where today starts and ends on this Mac's clock, in epoch ms.
pub(crate) fn today_bounds(now_ms: i64) -> Result<(i64, i64)> {
    let today = local_today(now_ms)?;
    Ok((day_start_ms(today, 0)?, day_start_ms(today, 1)?))
}

/// A [`WorkDue`] pinned to the day it was asked on.
#[derive(Clone, Copy)]
pub(crate) enum DueSpan {
    /// Accepted, unfinished work due before this time.
    Overdue(i64),
    /// Due at or after the first time and before the second.
    Between(i64, i64),
    NoDate,
}

impl DueSpan {
    pub(crate) fn holds(self, item: &WorkItem) -> bool {
        match (self, item.due_at_ms) {
            (Self::Overdue(before), Some(due)) => due < before && item.status.is_open(),
            (Self::Between(from, until), Some(due)) => (from..until).contains(&due),
            (Self::NoDate, None) => true,
            (Self::Overdue(_) | Self::Between(..), None) | (Self::NoDate, Some(_)) => false,
        }
    }
}

/// Pins each window to the day `now_ms` falls on.
pub(crate) fn due_spans(due: &[WorkDue], now_ms: i64) -> Result<Vec<DueSpan>> {
    let today = local_today(now_ms)?;
    let start = day_start_ms(today, 0)?;
    due.iter()
        .map(|due| {
            Ok(match *due {
                WorkDue::Overdue => DueSpan::Overdue(start),
                WorkDue::Today => DueSpan::Between(start, day_start_ms(today, 1)?),
                WorkDue::ThisWeek => {
                    let monday = 7 - u64::from(today.weekday().num_days_from_monday());
                    DueSpan::Between(start, day_start_ms(today, monday)?)
                }
                WorkDue::NextDays { days } => {
                    DueSpan::Between(start, day_start_ms(today, u64::from(days) + 1)?)
                }
                WorkDue::NoDate => DueSpan::NoDate,
            })
        })
        .collect()
}

/// Whether the item is out of sight until a later time.
pub(crate) fn snoozed(item: &WorkItem, now_ms: i64) -> bool {
    item.snoozed_until_ms.is_some_and(|until| until > now_ms)
}

/// Count the visible sidebar categories without reading task text or labels.
pub(super) fn sidebar_counts(conn: &Connection, now_ms: i64) -> Result<WorkCounts> {
    let mut tally = CountTally::new(now_ms)?;
    let mut stmt = conn.prepare_cached(
        "SELECT t.status, t.owner_is_self, t.owner_person_id IS NOT NULL,
                t.due_at_ms, t.status_changed_at_ms, n.nudged_at_ms,
                EXISTS (SELECT 1 FROM planning_task_doers d WHERE d.task_id = t.id)
         FROM planning_tasks t
         LEFT JOIN planning_nudges n ON n.task_id = t.id
         WHERE t.archived_at_ms IS NULL AND t.trashed_at_ms IS NULL
           AND (t.snoozed_until_ms IS NULL OR t.snoozed_until_ms <= ?1)",
    )?;
    let mut rows = stmt.query([now_ms])?;
    while let Some(row) = rows.next()? {
        let item = CountInput {
            status: row.get(0)?,
            direction: owner_direction(row.get(1)?, row.get(2)?),
            due_at_ms: row.get(3)?,
            held_by_agent: row.get(6)?,
        };
        tally.add(item, || {
            Ok(Some(super::follow::follow_up_moment(
                item.due_at_ms,
                row.get(5)?,
                row.get(4)?,
            )?))
        })?;
    }
    Ok(tally.value)
}

/// Count only the tasks the external reader has already authorized.
pub(crate) fn counts<'a>(
    items: impl IntoIterator<Item = (&'a WorkItem, Option<i64>, bool)>,
    now_ms: i64,
) -> Result<WorkCounts> {
    let mut tally = CountTally::new(now_ms)?;
    for (item, follow_up_at_ms, held_by_agent) in items {
        if item.archived_at_ms.is_some() || snoozed(item, now_ms) {
            continue;
        }
        tally.add(
            CountInput {
                status: item.status,
                direction: owner_direction(item.owner_is_self, item.owner_person_id.is_some()),
                due_at_ms: item.due_at_ms,
                held_by_agent,
            },
            || Ok(follow_up_at_ms),
        )?;
    }
    Ok(tally.value)
}

fn owner_direction(owner_is_self: bool, has_person: bool) -> WorkDirection {
    match (owner_is_self, has_person) {
        (true, _) => WorkDirection::Mine,
        (false, true) => WorkDirection::WaitingOn,
        (false, false) => WorkDirection::Unattributed,
    }
}

#[derive(Clone, Copy)]
struct CountInput {
    status: WorkStatus,
    direction: WorkDirection,
    due_at_ms: Option<i64>,
    held_by_agent: bool,
}

struct CountTally {
    now_ms: i64,
    today_ms: i64,
    tomorrow_ms: i64,
    value: WorkCounts,
}

impl CountTally {
    fn new(now_ms: i64) -> Result<Self> {
        let (today_ms, tomorrow_ms) = today_bounds(now_ms)?;
        Ok(Self { now_ms, today_ms, tomorrow_ms, value: WorkCounts::default() })
    }

    fn add(
        &mut self,
        item: CountInput,
        follow_up: impl FnOnce() -> Result<Option<i64>>,
    ) -> Result<()> {
        if item.status == WorkStatus::Triage {
            self.value.triage += 1;
            return Ok(());
        }
        if !item.status.is_open() {
            return Ok(());
        }
        if item.held_by_agent {
            self.value.agents_open += 1;
        }
        match item.direction {
            WorkDirection::Mine => {
                self.value.mine_open += 1;
                match item.due_at_ms {
                    Some(due) if due < self.today_ms => self.value.mine_overdue += 1,
                    Some(due) if due < self.tomorrow_ms => self.value.mine_due_today += 1,
                    _ => {}
                }
            }
            WorkDirection::WaitingOn => {
                self.value.waiting_on += 1;
                if follow_up()?.is_some_and(|at| at <= self.now_ms) {
                    self.value.waiting_on_stale += 1;
                }
            }
            WorkDirection::Unattributed => {}
        }
        Ok(())
    }
}

#[cfg(test)]
mod copy_tests {
    use super::super::super::schema;
    use super::super::types::{WorkActivityKind, WorkActor, WorkOwner, WorkPatch, WorkStatus};
    use super::{apply, copy, insert, item, NewItem};
    use rusqlite::Connection;
    use std::collections::HashSet;

    const AT: i64 = 1_700_000_000_000;

    fn task(conn: &Connection, title: &str, priority: u8) -> String {
        task_from(conn, title, priority, None)
    }

    fn task_from(conn: &Connection, title: &str, priority: u8, loop_id: Option<&str>) -> String {
        insert(
            conn,
            &NewItem {
                title,
                details: Some("Bring the deposit"),
                status: WorkStatus::InProgress,
                priority,
                project_id: None,
                milestone_id: None,
                owner: &WorkOwner::Myself,
                due_at_ms: None,
                label_ids: &[],
                source_loop_id: loop_id,
                recurrence: None,
            },
            WorkActor::Me,
            AT,
        )
        .expect("a task")
        .id
    }

    fn under(conn: &Connection, child: &str, parent: &str) {
        let patch = WorkPatch {
            parent_id: Some(Some(parent.to_owned())),
            ..WorkPatch::default()
        };
        apply(
            conn,
            child,
            &patch,
            WorkActivityKind::Status,
            WorkActor::Me,
            AT,
        )
        .expect("nested");
    }

    #[test]
    fn a_copy_of_a_task_from_a_kept_meeting_stays_hidden_and_leaves_hidden_sub_tasks() {
        let conn = Connection::open_in_memory().expect("an in-memory history database");
        schema::apply_all(&conn).expect("the planner schema");
        let parent = task_from(&conn, "Board prep", 2, Some("kept-loop"));
        let open = task(&conn, "Book the room", 1);
        let private = task(&conn, "Draft the layoffs memo", 1);
        under(&conn, &open, &parent);
        under(&conn, &private, &parent);
        conn.execute(
            "INSERT INTO planning_evidence_links (id, target_kind, target_id, source_kind,
                source_id, revision, created_at_ms)
             VALUES ('evidence', 'task', ?1, 'meeting', 'kept-meeting', 1, ?2)",
            rusqlite::params![private, AT],
        )
        .expect("evidence from the kept meeting");
        let kept = |_, id: &str| id == "kept-loop" || id == "kept-meeting";

        let copies = copy(
            &conn,
            &parent,
            true,
            &HashSet::from([private]),
            WorkActor::Agent,
            AT + 1,
        )
        .expect("copies");

        assert_eq!(
            copies
                .iter()
                .map(|copy| copy.title.as_str())
                .collect::<Vec<_>>(),
            ["Board prep", "Book the room"]
        );
        let hidden = super::super::drawing_on(&conn, kept).expect("the hidden tasks");
        assert!(hidden.contains(&copies[0].id));
    }

    #[test]
    fn a_copy_with_sub_tasks_puts_each_under_its_parents_copy() {
        let conn = Connection::open_in_memory().expect("an in-memory history database");
        schema::apply_all(&conn).expect("the planner schema");
        let parent = task(&conn, "Book the venue", 2);
        let child = task(&conn, "Pay the deposit", 1);
        under(&conn, &child, &parent);

        let alone = copy(
            &conn,
            &parent,
            false,
            &HashSet::new(),
            WorkActor::Me,
            AT + 1,
        )
        .expect("a copy");
        let copies =
            copy(&conn, &parent, true, &HashSet::new(), WorkActor::Me, AT + 2).expect("copies");

        assert_eq!(alone.len(), 1);
        assert_eq!(copies.len(), 2);
        assert_ne!(copies[0].id, parent);
        assert_eq!(copies[0].title, "Book the venue");
        assert_eq!(copies[0].priority, 2);
        assert_eq!(copies[0].status, WorkStatus::InProgress);
        assert_eq!(copies[0].details.as_deref(), Some("Bring the deposit"));
        assert_eq!(copies[0].parent_id, None);
        assert_eq!(copies[1].title, "Pay the deposit");
        assert_eq!(copies[1].parent_id.as_deref(), Some(copies[0].id.as_str()));
        assert_eq!(
            item(&conn, &child)
                .expect("the original")
                .parent_id
                .as_deref(),
            Some(parent.as_str())
        );
    }
}
