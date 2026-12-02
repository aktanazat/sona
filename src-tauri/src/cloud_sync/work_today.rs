//! The work the paired phone shows: one snapshot of what needs the user
//! today, and the decisions the phone sends back.
//!
//! The snapshot is one object per Mac, written again whenever what it says
//! changes. A decision is one object the phone writes; this Mac applies it
//! once, as the user, and names it in the next snapshot's `handled` list so
//! the phone learns how it went. Tasks drawn from a meeting kept on this Mac,
//! and notices about a personal document, never leave it.

use super::{
    agent_asks::download_empty_object,
    memory_index::phone_sync_directory,
    open_object_revision_payload,
    revision_upload::{self, StagedRevision, UploadRefused},
    sha256_base64url, utc_now_ms, write_staged_file, CloudAccess, CloudRuntimeError,
    CloudSyncRuntime, ObjectPayloadManifest, ObjectRevisionCryptoContext, ObjectRevisionEnvelope,
    MAX_PLAINTEXT_CHUNK_BYTES,
};
use crate::managers::history::HistoryManager;
use crate::planning::work::inbox::{
    self, rows::InboxRow, InboxFilter, Mark, NotificationKind, Shown,
};
use crate::planning::work::types::{WorkActor, WorkDirection, WorkItem, WorkStatus};
use crate::planning::work::{digest, items, sessions, PhoneDecision};
use crate::query::KeptLocal;
use anyhow::Result;
use rusqlite::Connection;
use serde::{Deserialize, Serialize};
use std::{
    collections::{HashMap, HashSet},
    fs, io,
    os::unix::fs::PermissionsExt,
    path::Path,
    sync::{atomic::Ordering, Arc},
};
use tauri::{AppHandle, Manager};
use uuid::Uuid;
use zeroize::Zeroizing;

const SOURCE_FORMAT: &str = "sona-work-today-v1";
pub(super) const ACTION_SOURCE_FORMAT: &str = "sona-work-action-v1";
const CACHE_FILE: &str = "work-today.json";
const HANDLED_FILE: &str = "work-actions.json";
const MAX_ROWS: usize = 50;
const MAX_TEXT_BYTES: usize = 8 * 1024;
const MAX_NOTICE_IDS: usize = 200;
/// Names the planner operation a phone's decision is applied as, so the same
/// decision pulled twice changes nothing the second time.
const ACTION_NAMESPACE: Uuid = Uuid::from_u128(0x3c5e_91d2_7a40_4f6b_8e13_d27a_64b9_0c55);

#[derive(Serialize)]
struct WorkToday<'a> {
    format_version: u32,
    kind: &'static str,
    source_device_id: &'a str,
    produced_at_utc_ms: i64,
    #[serde(flatten)]
    rows: TodayRows,
    handled: Vec<Handled>,
}

/// What the phone lists, newest or most urgent first, at most `MAX_ROWS` each.
#[derive(Debug, Default, PartialEq, Serialize)]
pub(super) struct TodayRows {
    /// My open work due today or before.
    due: Vec<TodayTask>,
    triage: Vec<TodayTask>,
    /// Unread inbox rows other than agents' questions.
    inbox: Vec<TodayNotice>,
    /// Agents waiting on an answer in a session on a task.
    questions: Vec<TodayQuestion>,
}

#[derive(Debug, PartialEq, Serialize)]
struct TodayTask {
    id: String,
    number: i64,
    title: String,
    due_at_ms: Option<i64>,
    project: Option<String>,
    revision: i64,
}

#[derive(Debug, PartialEq, Serialize)]
struct TodayNotice {
    id: String,
    notice_ids: Vec<String>,
    task_id: Option<String>,
    task_number: Option<i64>,
    title: String,
    line: String,
    needs_you: bool,
    at_ms: i64,
}

#[derive(Debug, PartialEq, Serialize)]
struct TodayQuestion {
    session_id: String,
    task_id: String,
    task_number: i64,
    task_title: String,
    agent: String,
    question: String,
    options: Vec<TodayOption>,
    asked_at_ms: i64,
}

#[derive(Debug, PartialEq, Serialize)]
struct TodayOption {
    label: String,
    value: String,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
struct Handled {
    action_id: String,
    outcome: Outcome,
    at_utc_ms: i64,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
enum Outcome {
    Applied,
    /// The Mac would not do it: the task changed there, is gone, or the
    /// decision is one this Mac does not know.
    Refused,
}

/// The rows, leaving out what may not leave this Mac. `kept` is `None` when
/// the meetings cannot be read, and then every task drawn from one stays.
pub(super) fn today_rows(
    conn: &Connection,
    kept: Option<&KeptLocal>,
    now_ms: i64,
) -> Result<TodayRows> {
    let hidden = digest::hidden(conn, kept)?;
    let (_, tomorrow_ms) = items::today_bounds(now_ms)?;
    let all = items::items(conn, false)?;
    let tasks: HashMap<&str, &WorkItem> = all.iter().map(|item| (item.id.as_str(), item)).collect();
    let projects: HashMap<String, String> = conn
        .prepare("SELECT id, title FROM planning_projects")?
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
        .collect::<rusqlite::Result<_>>()?;
    let shown = |item: &&WorkItem| !hidden.contains(&item.id) && !items::snoozed(item, now_ms);
    let task = |item: &WorkItem| TodayTask {
        id: item.id.clone(),
        number: item.number,
        title: item.title.clone(),
        due_at_ms: item.due_at_ms,
        project: item
            .project_id
            .as_ref()
            .and_then(|id| projects.get(id))
            .cloned(),
        revision: item.revision,
    };
    let mut due: Vec<&WorkItem> = all
        .iter()
        .filter(shown)
        .filter(|item| {
            item.direction == WorkDirection::Mine
                && item.status.is_open()
                && item.due_at_ms.is_some_and(|due| due < tomorrow_ms)
        })
        .collect();
    due.sort_by_key(|item| (item.due_at_ms, item.number));
    let mut triage: Vec<&WorkItem> = all
        .iter()
        .filter(shown)
        .filter(|item| item.status == WorkStatus::Triage)
        .collect();
    triage.sort_by_key(|item| (std::cmp::Reverse(item.created_at_ms), item.number));

    let rows = inbox::rows_of(
        conn,
        Shown {
            unread_only: true,
            ..Shown::default()
        },
        &InboxFilter::default(),
        now_ms,
    )?;
    let about_note = |row: &InboxRow| {
        row.lead
            .subject
            .as_ref()
            .filter(|subject| subject.kind == inbox::SubjectKind::Note)
            .map(|subject| subject.id.clone())
    };
    // The notes table lives beside the planner's: a planner-only database
    // has no notices about notes, so it is read only when one is listed.
    let personal = if rows.iter().any(|row| about_note(row).is_some()) {
        crate::scratchpad::personal::personal_ids(conn)?
    } else {
        HashSet::new()
    };
    let inbox = rows
        .into_iter()
        .filter(|row| {
            row.lead.kind != NotificationKind::Question
                && !row
                    .item_id
                    .iter()
                    .chain(&row.item_ids)
                    .any(|id| hidden.contains(id))
                && !about_note(row).is_some_and(|id| personal.contains(&id))
                && !row.lead.subject.as_ref().is_some_and(|subject| {
                    subject.kind == inbox::SubjectKind::Meeting
                        && kept.is_none_or(|kept| kept.hides_meeting(&subject.id))
                })
        })
        .take(MAX_ROWS)
        .map(|row| notice(row, &tasks))
        .collect();

    let questions = sessions::sessions(conn, None, true, now_ms)?
        .into_iter()
        .filter(|session| !session.watched && !hidden.contains(&session.item_id))
        .filter_map(|session| {
            let asked = session.question?;
            let task = tasks.get(session.item_id.as_str())?;
            Some(TodayQuestion {
                session_id: session.id,
                task_id: task.id.clone(),
                task_number: task.number,
                task_title: task.title.clone(),
                agent: session.agent,
                question: asked.body.unwrap_or_default(),
                options: asked
                    .options
                    .into_iter()
                    .map(|option| TodayOption {
                        label: option.label,
                        value: option.value,
                    })
                    .collect(),
                asked_at_ms: asked.at_ms,
            })
        })
        .take(MAX_ROWS)
        .collect();

    Ok(TodayRows {
        due: due.into_iter().take(MAX_ROWS).map(task).collect(),
        triage: triage.into_iter().take(MAX_ROWS).map(task).collect(),
        inbox,
        questions,
    })
}

fn notice(row: InboxRow, tasks: &HashMap<&str, &WorkItem>) -> TodayNotice {
    let task = row.item_id.as_deref().and_then(|id| tasks.get(id));
    let lead = &row.lead;
    let title = match (task, &lead.subject, &lead.automation) {
        (Some(task), _, _) => task.title.clone(),
        (None, Some(subject), _) => subject.name.clone().unwrap_or_else(|| "Deleted".to_owned()),
        (None, None, Some(automation)) => automation.name.clone(),
        (None, None, None) if lead.digest.is_some() => "Weekly project digest".to_owned(),
        (None, None, None) if lead.kind == NotificationKind::Housekeeping => {
            "Housekeeping".to_owned()
        }
        (None, None, None) => "A task deleted for good".to_owned(),
    };
    let line = if row.summary.is_empty() {
        notice_line(lead)
    } else {
        format!("{}: {}", who(lead), row.summary)
    };
    TodayNotice {
        id: row.id,
        notice_ids: row.notice_ids,
        task_id: task.map(|task| task.id.clone()),
        task_number: task.map(|task| task.number),
        title,
        line,
        needs_you: row.needs.is_some(),
        at_ms: row.created_at_ms,
    }
}

/// Who did it, as the Mac's inbox says it.
fn who(notice: &inbox::Notification) -> String {
    match notice.kind {
        NotificationKind::Reminder
        | NotificationKind::Due
        | NotificationKind::Digest
        | NotificationKind::Housekeeping => "Sona".to_owned(),
        NotificationKind::Automation => match (&notice.item_id, &notice.automation) {
            (Some(_), Some(automation)) => format!("Automation “{}”", automation.name),
            _ => "Automation".to_owned(),
        },
        NotificationKind::Decision => {
            match notice
                .subject
                .as_ref()
                .and_then(|subject| subject.name.as_ref())
            {
                Some(title) => format!("“{title}”"),
                None => "A meeting".to_owned(),
            }
        }
        _ => match notice.agent.as_deref().filter(|agent| !agent.is_empty()) {
            Some(agent) => agent.to_owned(),
            None if notice.actor == WorkActor::Sona => "Sona".to_owned(),
            None => "An agent".to_owned(),
        },
    }
}

/// One notice as the Mac's inbox row reads it: who, what, and the start of
/// the comment it is about.
fn notice_line(notice: &inbox::Notification) -> String {
    let to = notice.to.as_deref();
    let what = match notice.kind {
        NotificationKind::Status => to.and_then(status_label).map_or_else(
            || "changed its status".to_owned(),
            |label| format!("moved it to {label}"),
        ),
        NotificationKind::Comment => "commented".to_owned(),
        NotificationKind::Mention => "mentioned you".to_owned(),
        NotificationKind::Assigned => "assigned it to you".to_owned(),
        NotificationKind::Changed => changed(notice.field.as_deref(), to).to_owned(),
        NotificationKind::Reminder if notice.field.as_deref() == Some("update") => {
            "reminds you an update is due".to_owned()
        }
        NotificationKind::Reminder => "reminds you".to_owned(),
        NotificationKind::Due => "says it's due today".to_owned(),
        NotificationKind::Digest => "sent the weekly project digest".to_owned(),
        NotificationKind::Question => format!("asks: {}", to.unwrap_or_default()),
        NotificationKind::Project => match notice.field.as_deref() {
            Some("update") => "posted an update".to_owned(),
            Some("status") => "changed its status".to_owned(),
            _ => "changed it".to_owned(),
        },
        NotificationKind::View => match notice.field.as_deref() {
            Some("added") => "brought it into a followed view".to_owned(),
            Some("done") => "finished it in a followed view".to_owned(),
            Some("canceled") => "canceled it in a followed view".to_owned(),
            _ => "changed it in a followed view".to_owned(),
        },
        NotificationKind::Note => "edited it".to_owned(),
        NotificationKind::Housekeeping => to.unwrap_or("ran housekeeping").to_owned(),
        NotificationKind::Automation if to == Some("done") => "finished".to_owned(),
        NotificationKind::Automation => {
            let failed = if notice.earlier.is_empty() {
                "failed".to_owned()
            } else {
                format!("failed {} times", notice.earlier.len() + 1)
            };
            match notice
                .automation
                .as_ref()
                .and_then(|automation| automation.error.as_deref())
            {
                Some(error) => format!("{failed}: {error}"),
                None => failed,
            }
        }
        // The blocker's title is not sent: the blocker may be drawn from a
        // meeting kept on this Mac, and the notice keeps only its title.
        NotificationKind::Unblocked if to == Some("canceled") => {
            "canceled a task that blocked it".to_owned()
        }
        NotificationKind::Unblocked => "finished a task that blocked it".to_owned(),
        NotificationKind::Decision => inbox::changed_decisions(to),
    };
    let line = format!("{} {what}", who(notice));
    match &notice.excerpt {
        Some(excerpt) => format!("{line}: “{excerpt}”"),
        None => line,
    }
}

fn status_label(status: &str) -> Option<&'static str> {
    Some(match status {
        "triage" => "Triage",
        "backlog" => "Backlog",
        "not_started" => "Todo",
        "in_progress" => "In progress",
        "done" => "Done",
        "canceled" => "Canceled",
        "duplicate" => "Duplicate",
        _ => return None,
    })
}

fn changed(field: Option<&str>, to: Option<&str>) -> &'static str {
    match field {
        Some("priority") => "changed the priority",
        Some("owner") => "reassigned it",
        Some("due") if to.is_none() => "cleared the due date",
        Some("due") => "changed the due date",
        Some("project") => "moved it to another project",
        Some("title") => "renamed it",
        Some("details") => "edited the description",
        Some("labels") => "changed the labels",
        Some("archived") => "archived it",
        Some("restored") => "restored it",
        Some("snoozed") => "snoozed it",
        Some("relation" | "block") => "changed its links",
        Some("recurrence") => "changed how it repeats",
        Some("parent") => "changed its parent",
        Some("attachment") => "changed its attachments",
        Some("reminder") if to.is_none() => "cleared the reminder",
        Some("reminder") => "set a reminder",
        _ => "changed it",
    }
}

/// A decision the phone sealed into the vault. Fields are in key order, so
/// it serializes with sorted keys as the phone writes it.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct WorkAction {
    acted_at_utc_ms: i64,
    /// `done`, `accept`, `decline`, `read`, `archive` or `answer`; any other
    /// is refused, so a newer phone learns this Mac cannot do it.
    action: String,
    /// For an answer, when the question it answers was asked, so it never
    /// lands on a later question in the same session.
    asked_at_ms: Option<i64>,
    body: Option<String>,
    device_id: String,
    expected_revision: Option<i64>,
    format_version: u32,
    kind: String,
    notice_ids: Vec<String>,
    session_id: Option<String>,
    target_device_id: String,
    task_id: Option<String>,
    value: Option<String>,
}

impl WorkAction {
    fn validate(
        &self,
        envelope: &ObjectRevisionEnvelope,
        this_device_id: &str,
    ) -> Result<(), CloudRuntimeError> {
        let short = |text: &Option<String>| {
            text.as_ref()
                .is_none_or(|text| text.len() <= MAX_TEXT_BYTES)
        };
        if self.format_version != 1
            || self.kind != "work_action"
            || self.device_id != envelope.writer_device_id
            || envelope.writer_device_id == this_device_id
            || envelope.chunk_count != 1
            || self.acted_at_utc_ms < 0
            || self.notice_ids.len() > MAX_NOTICE_IDS
            || !short(&self.body)
            || !short(&self.value)
        {
            return Err(CloudRuntimeError::IntegrityFailure);
        }
        Ok(())
    }
}

pub(super) fn open_action(
    vault_root: &[u8],
    context: &ObjectRevisionCryptoContext<'_>,
    ciphertext: &[u8],
) -> Result<Option<WorkAction>, CloudRuntimeError> {
    let context = ObjectRevisionCryptoContext {
        source_format: ACTION_SOURCE_FORMAT,
        ..*context
    };
    let Ok(bytes) = open_object_revision_payload(vault_root, &context, ciphertext) else {
        return Ok(None);
    };
    serde_json::from_slice(&Zeroizing::new(bytes))
        .map(Some)
        .map_err(|_| CloudRuntimeError::IntegrityFailure)
}

/// Whether a revision is a snapshot some Mac wrote. Nothing here reads one.
pub(super) fn is_snapshot(
    vault_root: &[u8],
    context: &ObjectRevisionCryptoContext<'_>,
    ciphertext: &[u8],
) -> bool {
    let context = ObjectRevisionCryptoContext {
        source_format: SOURCE_FORMAT,
        ..*context
    };
    open_object_revision_payload(vault_root, &context, ciphertext).is_ok()
}

/// The decisions this Mac applied, in the order it applied them. Each stays
/// until the phone deletes the decision, so a phone away for days still
/// learns how each one went.
#[derive(Default, Serialize, Deserialize)]
struct HandledState {
    vault_id: String,
    device_id: String,
    handled: Vec<Handled>,
}

fn read_handled(
    directory: &Path,
    vault_id: &str,
    device_id: &str,
) -> Result<HandledState, CloudRuntimeError> {
    let state = match fs::read(directory.join(HANDLED_FILE)) {
        Ok(bytes) => serde_json::from_slice::<HandledState>(&bytes)
            .map_err(|_| CloudRuntimeError::IntegrityFailure)?,
        Err(error) if error.kind() == io::ErrorKind::NotFound => HandledState::default(),
        Err(_) => return Err(CloudRuntimeError::File),
    };
    Ok(
        if state.vault_id == vault_id && state.device_id == device_id {
            state
        } else {
            HandledState {
                vault_id: vault_id.to_owned(),
                device_id: device_id.to_owned(),
                handled: Vec::new(),
            }
        },
    )
}

fn write_handled(directory: &Path, state: &HandledState) -> Result<(), CloudRuntimeError> {
    write_staged_file(
        directory,
        HANDLED_FILE,
        &serde_json::to_vec(state).map_err(|_| CloudRuntimeError::File)?,
    )
}

fn ensure_directory(directory: &Path) -> Result<(), CloudRuntimeError> {
    fs::create_dir_all(directory).map_err(|_| CloudRuntimeError::File)?;
    fs::set_permissions(directory, fs::Permissions::from_mode(0o700))
        .map_err(|_| CloudRuntimeError::File)
}

/// What the phone asked for, or `None` for a decision this Mac does not
/// know or one missing what it needs.
fn decision(action: &WorkAction) -> Option<PhoneDecision<'_>> {
    let task = action.task_id.as_deref();
    Some(match (action.action.as_str(), task) {
        ("done", Some(task)) => PhoneDecision::Done {
            task,
            revision: action.expected_revision?,
        },
        ("accept", Some(task)) => PhoneDecision::Accept { task },
        ("decline", Some(task)) => PhoneDecision::Decline { task },
        ("read" | "archive", _) if !action.notice_ids.is_empty() => PhoneDecision::Mark {
            notices: &action.notice_ids,
            how: if action.action == "read" {
                Mark::Read
            } else {
                Mark::Archive
            },
        },
        ("answer", _) => PhoneDecision::Answer {
            session: action.session_id.as_deref()?,
            asked_at_ms: action.asked_at_ms?,
            body: action.body.as_deref(),
            value: action.value.as_deref(),
        },
        _ => return None,
    })
}

/// How a decision ended, or `None` when it could not be made for now (the
/// database was busy or unreadable) and the revision is to be read again.
fn settle(
    made: Option<Result<Result<(), crate::planning::store::Refusal>, String>>,
) -> Option<Outcome> {
    match made {
        Some(Ok(Ok(()))) => Some(Outcome::Applied),
        None | Some(Ok(Err(_))) => Some(Outcome::Refused),
        Some(Err(_)) => None,
    }
}

async fn apply(app: &AppHandle, object_id: &str, action: &WorkAction) -> Option<Outcome> {
    let operation_id = Uuid::new_v5(&ACTION_NAMESPACE, object_id.as_bytes()).to_string();
    let made = match decision(action) {
        Some(decision) => {
            Some(crate::planning::work::decide_as_me(app, &operation_id, &decision).await)
        }
        None => None,
    };
    settle(made)
}

impl CloudSyncRuntime {
    pub(super) async fn download_work_action(
        &self,
        access: &CloudAccess,
        object_id: &str,
        revision_id: &str,
        envelope: &ObjectRevisionEnvelope,
        action: WorkAction,
    ) -> Result<WorkAction, CloudRuntimeError> {
        action.validate(envelope, &access.state.device_id)?;
        download_empty_object(
            self,
            access,
            object_id,
            revision_id,
            envelope,
            ACTION_SOURCE_FORMAT,
        )
        .await?;
        Ok(action)
    }

    /// Apply a decision meant for this Mac, note how it went, and mark the
    /// revision seen. One meant for another Mac is only marked seen.
    pub(super) async fn apply_work_action(
        &self,
        access: &CloudAccess,
        object_id: &str,
        revision_id: &str,
        sequence: u64,
        action: WorkAction,
    ) -> Result<(), CloudRuntimeError> {
        if action.target_device_id == access.state.device_id {
            let directory = phone_sync_directory(&self.app).map_err(|_| CloudRuntimeError::File)?;
            ensure_directory(&directory)?;
            let mut state =
                read_handled(&directory, &access.state.vault_id, &access.state.device_id)?;
            if !state
                .handled
                .iter()
                .any(|entry| entry.action_id == object_id)
            {
                let outcome = apply(&self.app, object_id, &action)
                    .await
                    .ok_or(CloudRuntimeError::Storage)?;
                state.handled.push(Handled {
                    action_id: object_id.to_owned(),
                    outcome,
                    at_utc_ms: utc_now_ms(),
                });
                write_handled(&directory, &state)?;
                self.work_action_revision.fetch_add(1, Ordering::Relaxed);
            }
        }
        super::acknowledge_remote_revision(&access.store, object_id, revision_id, sequence)
    }

    /// The phone deleted a decision: it has read the result, so the next
    /// snapshot stops reporting it.
    pub(super) fn forget_work_action(
        &self,
        access: &CloudAccess,
        object_id: &str,
    ) -> Result<(), CloudRuntimeError> {
        let directory = phone_sync_directory(&self.app).map_err(|_| CloudRuntimeError::File)?;
        let mut state = read_handled(&directory, &access.state.vault_id, &access.state.device_id)?;
        let before = state.handled.len();
        state.handled.retain(|entry| entry.action_id != object_id);
        if state.handled.len() == before {
            return Ok(());
        }
        write_handled(&directory, &state)?;
        self.work_action_revision.fetch_add(1, Ordering::Relaxed);
        Ok(())
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct Inputs {
    history: i64,
    kept_local: Option<i64>,
    actions: u64,
}

pub(super) struct Checkpoint {
    inputs: Inputs,
    checked_at_ms: i64,
    tomorrow_ms: i64,
    next_snooze_ms: Option<i64>,
}

impl Checkpoint {
    fn covers(&self, inputs: Inputs, now_ms: i64, tomorrow_ms: i64) -> bool {
        self.inputs == inputs
            && inputs.kept_local.is_some()
            && now_ms >= self.checked_at_ms
            && tomorrow_ms == self.tomorrow_ms
            && self.next_snooze_ms.is_none_or(|until| now_ms < until)
    }
}

fn next_snooze(conn: &Connection, now_ms: i64) -> rusqlite::Result<Option<i64>> {
    // Read notices can still affect grouping, and an unshown task can enter
    // the first page once it wakes. Neither deadline requires hydrating rows.
    conn.query_row(
        "SELECT min(until) FROM (
            SELECT min(snoozed_until_ms) AS until FROM planning_tasks
              WHERE archived_at_ms IS NULL AND trashed_at_ms IS NULL AND snoozed_until_ms > ?1
            UNION ALL
            SELECT min(snoozed_until_ms) FROM planning_notifications
              WHERE archived_at_ms IS NULL AND snoozed_until_ms > ?1
        )",
        [now_ms],
        |row| row.get(0),
    )
}

struct DraftRows {
    rows: TodayRows,
    observed: Option<Checkpoint>,
}

fn rows_if_needed(
    settled: Option<&Checkpoint>,
    inputs: Inputs,
    now: i64,
    privacy: impl FnOnce() -> Option<KeptLocal>,
    hydrate: impl FnOnce(Option<&KeptLocal>) -> Result<(TodayRows, Option<i64>), CloudRuntimeError>,
) -> Result<Option<DraftRows>, CloudRuntimeError> {
    let (_, tomorrow_ms) = items::today_bounds(now).map_err(|_| CloudRuntimeError::Storage)?;
    if settled.is_some_and(|prior| prior.covers(inputs, now, tomorrow_ms)) {
        return Ok(None);
    }
    let kept = privacy();
    let (rows, next_snooze_ms) = hydrate(kept.as_ref())?;
    // A failed privacy read still hides meeting-sourced work. Do not settle
    // that fallback: retry the fence even if its revision is stable.
    let observed = kept.as_ref().and(inputs.kept_local).map(|_| Checkpoint {
        inputs,
        checked_at_ms: now,
        tomorrow_ms,
        next_snooze_ms,
    });
    Ok(Some(DraftRows { rows, observed }))
}

#[derive(Default, Serialize, Deserialize)]
struct TodayState {
    vault_id: String,
    device_id: String,
    completed_digest: Option<String>,
    completed_produced_at_utc_ms: Option<i64>,
    pending: Option<PendingToday>,
}

#[derive(Serialize, Deserialize)]
struct PendingToday {
    digest: String,
    produced_at_utc_ms: i64,
    #[serde(flatten)]
    revision: StagedRevision,
}

fn stage(
    access: &CloudAccess,
    plaintext: &[u8],
    digest: String,
    produced_at_utc_ms: i64,
) -> Result<PendingToday, CloudRuntimeError> {
    let object_id =
        sha256_base64url(format!("{SOURCE_FORMAT}:{}", access.state.device_id).as_bytes());
    let plaintext_chunks: Vec<&[u8]> = plaintext.chunks(MAX_PLAINTEXT_CHUNK_BYTES).collect();
    let manifest_plaintext = serde_json::to_vec(&ObjectPayloadManifest {
        version: 1,
        kind: "work_today".to_owned(),
        source_format: SOURCE_FORMAT.to_owned(),
        chunk_count: u32::try_from(plaintext_chunks.len())
            .map_err(|_| CloudRuntimeError::IntegrityFailure)?,
        plaintext_bytes: u64::try_from(plaintext.len())
            .map_err(|_| CloudRuntimeError::IntegrityFailure)?,
        plaintext_sha256: digest.clone(),
    })
    .map_err(|_| CloudRuntimeError::IntegrityFailure)?;
    Ok(PendingToday {
        digest,
        produced_at_utc_ms,
        revision: revision_upload::stage(
            access,
            SOURCE_FORMAT,
            object_id,
            &manifest_plaintext,
            &plaintext_chunks,
        )?,
    })
}

fn persist(directory: &Path, state: &TodayState) -> Result<(), CloudRuntimeError> {
    write_staged_file(
        directory,
        CACHE_FILE,
        &serde_json::to_vec(state).map_err(|_| CloudRuntimeError::File)?,
    )
}

/// Publish the snapshot when what it says changed since the last one.
pub(super) async fn sync(
    runtime: &CloudSyncRuntime,
    access: &CloudAccess,
    checkpoint: &mut Option<Checkpoint>,
) -> Result<(), CloudRuntimeError> {
    let directory = phone_sync_directory(&runtime.app).map_err(|_| CloudRuntimeError::File)?;
    ensure_directory(&directory)?;
    let mut state = match fs::read(directory.join(CACHE_FILE)) {
        Ok(bytes) => serde_json::from_slice::<TodayState>(&bytes)
            .map_err(|_| CloudRuntimeError::IntegrityFailure)?,
        Err(error) if error.kind() == io::ErrorKind::NotFound => TodayState::default(),
        Err(_) => return Err(CloudRuntimeError::File),
    };
    if state.vault_id != access.state.vault_id || state.device_id != access.state.device_id {
        state = TodayState {
            vault_id: access.state.vault_id.clone(),
            device_id: access.state.device_id.clone(),
            ..TodayState::default()
        };
    }
    let settled = checkpoint.take();
    let observed = if state.pending.is_none() {
        let history = runtime
            .app
            .try_state::<Arc<HistoryManager>>()
            .ok_or(CloudRuntimeError::SetupRequired)?;
        let now = utc_now_ms();
        let prior = settled
            .as_ref()
            .filter(|_| state.completed_digest.is_some());
        let inputs = Inputs {
            kept_local: access.store.phone_kept_local_revision().ok(),
            history: history
                .with_connection(|conn| Ok(HistoryManager::phone_work_today_revision_in(conn)?))
                .map_err(|_| CloudRuntimeError::Storage)?,
            actions: runtime.work_action_revision.load(Ordering::Relaxed),
        };
        let Some(DraftRows { rows, observed }) = rows_if_needed(
            prior,
            inputs,
            now,
            || KeptLocal::read(&access.store).ok(),
            |kept| {
                crate::planning::history(&history, |conn| {
                    Ok((today_rows(conn, kept, now)?, next_snooze(conn, now)?))
                })
                .map_err(|_| CloudRuntimeError::Storage)
            },
        )?
        else {
            *checkpoint = settled;
            return Ok(());
        };
        let handled =
            read_handled(&directory, &access.state.vault_id, &access.state.device_id)?.handled;
        let mut today = WorkToday {
            format_version: 1,
            kind: "work_today",
            source_device_id: &access.state.device_id,
            produced_at_utc_ms: state.completed_produced_at_utc_ms.unwrap_or(0),
            rows,
            handled,
        };
        let plaintext = Zeroizing::new(
            serde_json::to_vec(&today).map_err(|_| CloudRuntimeError::IntegrityFailure)?,
        );
        if state.completed_digest.as_deref() == Some(&sha256_base64url(&plaintext)) {
            *checkpoint = observed;
            return Ok(());
        }
        // Compared at the previous timestamp, so an unchanged day is not a new revision.
        today.produced_at_utc_ms = now;
        let plaintext = Zeroizing::new(
            serde_json::to_vec(&today).map_err(|_| CloudRuntimeError::IntegrityFailure)?,
        );
        let digest = sha256_base64url(&plaintext);
        state.pending = Some(stage(access, &plaintext, digest, now)?);
        persist(&directory, &state)?;
        observed
    } else {
        None
    };
    let pending = state
        .pending
        .as_mut()
        .ok_or(CloudRuntimeError::IntegrityFailure)?;
    match revision_upload::upload(runtime, access, SOURCE_FORMAT, &mut pending.revision).await {
        Ok(()) => {}
        Err(UploadRefused::Restage(error)) => {
            state.pending = None;
            persist(&directory, &state)?;
            return Err(error);
        }
        Err(UploadRefused::Retry(error)) => return Err(error),
    }
    state.completed_digest = Some(pending.digest.clone());
    state.completed_produced_at_utc_ms = Some(pending.produced_at_utc_ms);
    state.pending = None;
    persist(&directory, &state)?;
    *checkpoint = observed;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::planning::schema;
    use crate::planning::work::items::{insert, NewItem};
    use crate::planning::work::sessions::{
        ActivityInput, WorkSelectOption, WorkSessionActivityKind,
    };
    use crate::planning::work::types::WorkOwner;

    const AT: i64 = 1_800_000_000_000;
    const DAY: i64 = 24 * 60 * 60 * 1000;

    fn task(
        conn: &Connection,
        title: &str,
        status: WorkStatus,
        owner: &WorkOwner,
        due_at_ms: Option<i64>,
        loop_id: Option<&str>,
    ) -> String {
        insert(
            conn,
            &NewItem {
                title,
                details: None,
                status,
                priority: 0,
                project_id: None,
                milestone_id: None,
                owner,
                due_at_ms,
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

    fn ask(conn: &Connection, task_id: &str, question: &str) {
        let session =
            sessions::start(conn, task_id, "Claude Code", false, None, AT).expect("a session");
        sessions::emit(
            conn,
            &session,
            "Claude Code",
            WorkSessionActivityKind::Elicitation,
            &ActivityInput {
                body: Some(question.to_owned()),
                options: vec![WorkSelectOption {
                    label: "Acme".to_owned(),
                    value: "acme".to_owned(),
                }],
                ..ActivityInput::default()
            },
            None,
            AT,
        )
        .expect("a question");
    }

    fn titles(tasks: &[TodayTask]) -> Vec<&str> {
        tasks.iter().map(|task| task.title.as_str()).collect()
    }

    fn history_fixture() -> Connection {
        let mut conn = Connection::open_in_memory().expect("a scratch history database");
        rusqlite_migration::Migrations::new(crate::managers::history::MIGRATIONS.to_vec())
            .to_latest(&mut conn)
            .expect("the history schema");
        conn
    }

    fn fixture_rows(
        conn: &Connection,
        meetings: &super::super::MeetingStore,
        settled: Option<&Checkpoint>,
        now: i64,
    ) -> Option<DraftRows> {
        rows_if_needed(
            settled,
            Inputs {
                history: HistoryManager::phone_work_today_revision_in(conn).expect("work source"),
                kept_local: Some(
                    meetings
                        .phone_kept_local_revision()
                        .expect("privacy source"),
                ),
                actions: 0,
            },
            now,
            || KeptLocal::read(meetings).ok(),
            |kept| {
                Ok((
                    today_rows(conn, kept, now).unwrap(),
                    next_snooze(conn, now).unwrap(),
                ))
            },
        )
        .expect("the background rows")
    }

    #[test]
    fn the_paired_work_scan_leaves_idle_rows_unread_until_local_midnight() {
        let conn = history_fixture();
        let (_directory, meetings) = crate::meeting::store::workflow_core_tests::store();
        let (_, midnight) = items::today_bounds(AT).unwrap();
        task(
            &conn,
            "Send tomorrow",
            WorkStatus::NotStarted,
            &WorkOwner::Myself,
            Some(midnight),
            None,
        );
        let initial = fixture_rows(&conn, &meetings, None, midnight - 2).unwrap();
        assert!(initial.rows.due.is_empty());
        conn.execute(
            "INSERT INTO transcription_history (file_name, timestamp, title, transcription_text)
             VALUES ('scratch.wav', 0, 'Synthetic', 'not a planner edit')",
            [],
        )
        .unwrap();

        // Refuse task hydration during the idle scan. The actual metadata lookup
        // is still allowed and a regression re-entering the projection fails here.
        use rusqlite::hooks::{AuthAction, AuthContext, Authorization};
        conn.authorizer(Some(|context: AuthContext<'_>| match context.action {
            AuthAction::Read {
                table_name: "planning_tasks",
                ..
            } => Authorization::Deny,
            _ => Authorization::Allow,
        }));
        assert!(fixture_rows(&conn, &meetings, initial.observed.as_ref(), midnight - 1).is_none());
        conn.authorizer(None::<fn(AuthContext<'_>) -> Authorization>);

        let next = fixture_rows(&conn, &meetings, initial.observed.as_ref(), midnight).unwrap();
        assert_eq!(titles(&next.rows.due), ["Send tomorrow"]);
    }

    #[test]
    fn the_paired_work_scan_wakes_a_task_and_a_notice_at_their_own_snoozes() {
        let conn = history_fixture();
        let (_directory, meetings) = crate::meeting::store::workflow_core_tests::store();
        let (midnight, _) = items::today_bounds(AT).unwrap();
        let now = midnight + 1_000;
        let id = task(
            &conn,
            "Collect receipts",
            WorkStatus::Triage,
            &WorkOwner::Myself,
            None,
            None,
        );
        conn.execute(
            "UPDATE planning_tasks SET snoozed_until_ms = ?1 WHERE id = ?2",
            rusqlite::params![now + 1, id],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO planning_notifications (id, task_id, kind, actor, from_value, to_value,
                created_at_ms, snoozed_until_ms)
             VALUES ('unblocked', ?1, 'unblocked', 'sona', 'Review itinerary', 'done', ?2, ?3)",
            rusqlite::params![id, now, now + 2],
        )
        .unwrap();

        let snoozed = fixture_rows(&conn, &meetings, None, now).unwrap();
        assert!(snoozed.rows.triage.is_empty());
        assert!(snoozed.rows.inbox.is_empty());
        let task_awake =
            fixture_rows(&conn, &meetings, snoozed.observed.as_ref(), now + 1).unwrap();
        assert_eq!(titles(&task_awake.rows.triage), ["Collect receipts"]);
        assert!(task_awake.rows.inbox.is_empty());
        let both_awake =
            fixture_rows(&conn, &meetings, task_awake.observed.as_ref(), now + 2).unwrap();
        assert_eq!(both_awake.rows.inbox[0].title, "Collect receipts");
        let corrected_clock =
            fixture_rows(&conn, &meetings, both_awake.observed.as_ref(), now).unwrap();
        assert!(corrected_clock.rows.triage.is_empty());
        assert!(corrected_clock.rows.inbox.is_empty());
    }

    #[test]
    fn the_phone_gets_my_work_due_by_today_and_triage() {
        let conn = Connection::open_in_memory().expect("an in-memory history database");
        schema::apply_all(&conn).expect("the planner schema");
        let other = WorkOwner::Person {
            person_id: "dana".to_owned(),
        };
        task(
            &conn,
            "Send the deck",
            WorkStatus::NotStarted,
            &WorkOwner::Myself,
            Some(AT - DAY),
            None,
        );
        task(
            &conn,
            "Book the room",
            WorkStatus::InProgress,
            &WorkOwner::Myself,
            Some(AT),
            None,
        );
        task(
            &conn,
            "Plan the offsite",
            WorkStatus::NotStarted,
            &WorkOwner::Myself,
            Some(AT + 2 * DAY),
            None,
        );
        task(
            &conn,
            "Dana's pricing",
            WorkStatus::NotStarted,
            &other,
            Some(AT),
            None,
        );
        task(
            &conn,
            "Already sent",
            WorkStatus::Done,
            &WorkOwner::Myself,
            Some(AT),
            None,
        );
        task(
            &conn,
            "Call the venue",
            WorkStatus::Triage,
            &WorkOwner::Myself,
            None,
            None,
        );

        let rows = today_rows(&conn, None, AT).expect("the rows");

        assert_eq!(titles(&rows.due), ["Send the deck", "Book the room"]);
        assert_eq!(titles(&rows.triage), ["Call the venue"]);
    }

    #[test]
    fn work_drawn_from_a_meeting_kept_on_the_mac_never_reaches_the_phone() {
        let conn = Connection::open_in_memory().expect("an in-memory history database");
        schema::apply_all(&conn).expect("the planner schema");
        let me = WorkOwner::Myself;
        let open = task(
            &conn,
            "Book the room",
            WorkStatus::NotStarted,
            &me,
            Some(AT),
            None,
        );
        let kept = task(
            &conn,
            "Draft the layoffs memo",
            WorkStatus::NotStarted,
            &me,
            Some(AT),
            Some("memo-loop"),
        );
        task(
            &conn,
            "Tell the team",
            WorkStatus::Triage,
            &me,
            None,
            Some("team-loop"),
        );
        ask(&conn, &open, "Which vendor?");
        ask(&conn, &kept, "Who is on the list?");
        conn.execute(
            "INSERT INTO planning_notifications (id, task_id, kind, actor, from_value, to_value,
                created_at_ms)
             VALUES ('unblocked', ?1, 'unblocked', 'sona', 'Draft the layoffs memo', 'done', ?2)",
            rusqlite::params![open, AT],
        )
        .expect("a task the kept one blocked is unblocked");

        let rows = today_rows(&conn, None, AT).expect("the rows");

        assert_eq!(rows.inbox.len(), 1);
        assert!(
            !rows.inbox[0].line.contains("layoffs"),
            "{}",
            rows.inbox[0].line
        );

        assert_eq!(titles(&rows.due), ["Book the room"]);
        assert!(rows.triage.is_empty());
        assert_eq!(
            rows.questions
                .iter()
                .map(|question| question.question.as_str())
                .collect::<Vec<_>>(),
            ["Which vendor?"]
        );
        assert_eq!(rows.questions[0].options[0].value, "acme");
    }

    #[test]
    fn a_changed_decision_reaches_the_phone_only_from_a_meeting_that_may_leave() {
        use crate::meeting::store::workflow_core_tests::{meeting, store};
        let conn = history_fixture();
        let (_directory, meetings) = store();
        let launch = meeting(&meetings, "Launch sync", AT);
        inbox::decisions_changed(&conn, &launch.uuid().to_string(), "Launch sync", 1, AT)
            .expect("the notice");

        let shown = |kept: Option<&KeptLocal>| today_rows(&conn, kept, AT).expect("the rows").inbox;
        let kept = || KeptLocal::read(&meetings).expect("the kept meetings");
        assert!(shown(None).is_empty(), "unreadable: kept here");
        let open = shown(Some(&kept()));
        assert_eq!(open.len(), 1);
        assert_eq!(open[0].title, "Launch sync");
        let line = "“Launch sync” changed an earlier decision";
        assert_eq!(open[0].line, line);

        meetings
            .remember_calendar_facts(
                launch,
                &crate::meeting::detection::machine::CalendarEventSummary {
                    event_key: "launch#1".to_owned(),
                    series_key: "launch".to_owned(),
                    title: "Launch sync".to_owned(),
                    attendee_count: 2,
                    start_utc_ms: AT,
                    end_utc_ms: AT + 1_000,
                    attendees: Vec::new(),
                    notes: None,
                    calendar_name: None,
                    location: None,
                    url: None,
                    place: None,
                },
            )
            .expect("the calendar facts");
        let published = fixture_rows(&conn, &meetings, None, AT).unwrap();
        assert_eq!(published.rows.inbox.len(), 1);
        meetings
            .set_series_remote_opt_out(
                &crate::meeting::series_types::MeetingSeriesRemoteOptOutSetRequest {
                    operation_id: crate::meeting::types::MeetingOperationId::new(),
                    series_key: "launch".to_owned(),
                    remote_intelligence_opt_out: true,
                    expected_revision: 0,
                },
                AT,
            )
            .expect("keep the series here");
        let revoked = fixture_rows(&conn, &meetings, published.observed.as_ref(), AT).unwrap();
        assert!(revoked.rows.inbox.is_empty());
    }

    #[test]
    fn a_result_stays_until_the_phone_deletes_its_decision() {
        let directory = tempfile::tempdir().expect("a scratch directory");
        let mut state = read_handled(directory.path(), "vault", "mac").expect("no results yet");
        state.handled.push(Handled {
            action_id: "decision".to_owned(),
            outcome: Outcome::Applied,
            at_utc_ms: 0,
        });
        write_handled(directory.path(), &state).expect("kept");

        let later = read_handled(directory.path(), "vault", "mac").expect("read days later");

        assert_eq!(later.handled, state.handled);
    }

    #[test]
    fn only_the_planner_refusing_a_decision_counts_as_refused() {
        use crate::planning::store::Refusal;
        assert_eq!(settle(Some(Ok(Ok(())))), Some(Outcome::Applied));
        assert_eq!(
            settle(Some(Ok(Err(Refusal::StaleRevision)))),
            Some(Outcome::Refused)
        );
        assert_eq!(settle(None), Some(Outcome::Refused));
        assert_eq!(settle(Some(Err("database is locked".to_owned()))), None);
    }

    const ACTION_FIXTURE: &str =
        include_str!("../../../mobile/SonaTests/Fixtures/work-action-v1.json");
    const TODAY_FIXTURE: &str =
        include_str!("../../../mobile/SonaTests/Fixtures/work-today-v1.json");

    #[test]
    fn the_phone_and_the_mac_read_each_others_bytes() {
        let action: WorkAction = serde_json::from_str(ACTION_FIXTURE).expect("action fixture");
        assert_eq!(action.action, "answer");
        assert_eq!(action.value.as_deref(), Some("acme"));
        assert_eq!(
            serde_json::to_string(&action).expect("action"),
            ACTION_FIXTURE
        );

        let today = WorkToday {
            format_version: 1,
            kind: "work_today",
            source_device_id: "dev_mac_fixture",
            produced_at_utc_ms: 1_763_600_000_000,
            rows: TodayRows {
                due: vec![TodayTask {
                    id: "t1".to_owned(),
                    number: 12,
                    title: "Send the deck".to_owned(),
                    due_at_ms: Some(1_763_550_000_000),
                    project: Some("Launch".to_owned()),
                    revision: 3,
                }],
                triage: vec![TodayTask {
                    id: "t2".to_owned(),
                    number: 14,
                    title: "Call the venue".to_owned(),
                    due_at_ms: None,
                    project: None,
                    revision: 1,
                }],
                inbox: vec![TodayNotice {
                    id: "n1".to_owned(),
                    notice_ids: vec!["n1".to_owned(), "n0".to_owned()],
                    task_id: Some("t1".to_owned()),
                    task_number: Some(12),
                    title: "Send the deck".to_owned(),
                    line: "Claude Code commented: “Draft is in the folder.”".to_owned(),
                    needs_you: false,
                    at_ms: 1_763_590_000_000,
                }],
                questions: vec![TodayQuestion {
                    session_id: "s1".to_owned(),
                    task_id: "t3".to_owned(),
                    task_number: 15,
                    task_title: "Pick a vendor".to_owned(),
                    agent: "Claude Code".to_owned(),
                    question: "Which vendor?".to_owned(),
                    options: vec![TodayOption {
                        label: "Acme".to_owned(),
                        value: "acme".to_owned(),
                    }],
                    asked_at_ms: 1_763_580_000_000,
                }],
            },
            handled: vec![Handled {
                action_id: "a1".to_owned(),
                outcome: Outcome::Applied,
                at_utc_ms: 1_763_595_000_000,
            }],
        };
        assert_eq!(
            serde_json::to_string(&today).expect("snapshot"),
            TODAY_FIXTURE
        );
    }
}
