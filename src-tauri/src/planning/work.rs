//! The tracker: every piece of work in one list, whether a meeting raised it
//! or someone typed it, with triage, history, labels, links and saved views.
//! Project screens read the same rows through `store`.

pub(crate) mod agents;
pub(crate) mod ask;
pub(crate) mod attachments;
pub(crate) mod batches;
pub(crate) mod bin;
pub(crate) mod blocks;
pub(crate) mod brief_export;
pub(crate) mod capture;
pub(crate) mod changes;
pub(crate) mod chat;
pub(crate) mod command;
pub(crate) mod comments;
pub(crate) mod cycles;
pub(crate) mod day_theme;
pub(crate) mod digest;
pub(crate) mod doc_proposals;
pub(crate) mod export;
pub(crate) mod favorites;
pub(crate) mod feed;
pub(crate) mod filter;
pub(crate) mod follow;
pub(crate) mod follows;
pub(crate) mod hygiene;
pub(crate) mod import;
pub(crate) mod inbox;
pub(crate) mod inbox_settings;
pub(crate) mod initiatives;
pub(crate) mod insights;
pub(crate) mod items;
pub(crate) mod live;
pub(crate) mod loops;
pub(crate) mod parse;
pub(crate) mod plans;
pub(crate) mod pr_review;
#[cfg(all(test, target_os = "macos", target_arch = "aarch64"))]
mod probe;
pub(crate) mod project_templates;
pub(crate) mod reactions;
pub(crate) mod reconcile;
pub(crate) mod recur;
pub(crate) mod routines;
pub(crate) mod sessions;
pub(crate) mod signals;
pub(crate) mod sort;
pub(crate) mod sync;
#[cfg(test)]
mod tests;
pub(crate) mod triage_auto;
pub(crate) mod triage_clean;
pub(crate) mod triage_hints;
pub mod types;
pub(crate) mod versions;
pub(crate) mod views;
pub(crate) mod watch;
pub(crate) mod words;

use self::follow::FollowUps;
use self::items::{Changed, NewItem};
use self::sync::{MeetingReader, People};
pub use self::types::WorkChanged;
use self::types::{
    WorkActivityKind, WorkActor, WorkAttachment, WorkAttachmentFile, WorkComment, WorkCommentPage,
    WorkCommentSubject, WorkCounts, WorkDay, WorkDirection, WorkDoer, WorkItem, WorkItemDetail,
    WorkItemInput, WorkItemRow, WorkLabel, WorkList, WorkOwner, WorkPatch, WorkPlace, WorkProgress,
    WorkProjectChoice, WorkQuery, WorkReactionSubject, WorkRelation, WorkRelationKind, WorkRepeat,
    WorkSource, WorkStatus, WorkTimeBlock, WorkView, WorkViewInput,
};
use super::catalog;
use super::sources;
use super::store::{self, Refusal};
use super::types::{Milestone, Project};
use super::PlanningDomain;
use crate::managers::history::HistoryManager;
use crate::meeting::loop_types::{MeetingLoopDirection, MeetingLoopId};
use crate::meeting::session::MeetingSessionManager;
use crate::meeting::store::{MeetingStore, StoreError};
use crate::meeting::types::MeetingSessionId;
use anyhow::Result as StorageResult;
use rusqlite::{Connection, TransactionBehavior};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tauri::{AppHandle, Manager, State};
use tauri_specta::Event;
pub(crate) use types::WorkDomain;

fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

/// What one change touched, stored with its response so a replay tells the
/// windows again.
#[derive(Default, Deserialize, Serialize)]
pub(super) struct Effects {
    pub(super) items: Vec<String>,
    pub(super) projects: Vec<String>,
    pub(super) loops: Vec<MeetingLoopId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) domains: Option<Vec<WorkDomain>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) planning: Option<Vec<PlanningDomain>>,
    /// Parents whose sub-task this change closed, for [`apply_parent_rules`].
    #[serde(skip)]
    pub(super) parents: Vec<String>,
    /// Tasks that just closed, for closing their sub-tasks.
    #[serde(skip)]
    pub(super) closed_parents: Vec<String>,
    /// Parents whose sub-task just moved to in progress, for starting parents.
    #[serde(skip)]
    pub(super) started_parents: Vec<String>,
}

impl Effects {
    fn only(domains: &[WorkDomain]) -> Self {
        Self {
            domains: Some(domains.to_vec()),
            ..Self::default()
        }
    }

    fn targets(&mut self, domains: &[WorkDomain]) {
        let existing = self.domains.get_or_insert_with(Vec::new);
        for &domain in domains {
            if !existing.contains(&domain) {
                existing.push(domain);
            }
        }
    }

    fn touch(&mut self, id: &str) {
        if !self.items.iter().any(|item| item == id) {
            self.items.push(id.to_owned());
        }
    }

    pub(super) fn item(&mut self, item: &WorkItem) {
        use WorkDomain::*;
        self.touch(&item.id);
        self.targets(&[Board, Counts, Inbox, Details]);
        if item.cycle.is_some() {
            self.targets(&[Cycles]);
        }
        if item.archived_at_ms.is_some() {
            self.targets(&[Archive]);
        }
        if let Some(project_id) = &item.project_id {
            if !self.projects.contains(project_id) {
                self.projects.push(project_id.clone());
            }
        }
    }

    pub(super) fn changed(&mut self, changed: &Changed) {
        self.item(&changed.before);
        self.item(&changed.after);
        for parent in [&changed.before.parent_id, &changed.after.parent_id]
            .into_iter()
            .flatten()
        {
            self.touch(parent);
        }
        if !changed.before.status.is_closed() && changed.after.status.is_closed() {
            if let Some(parent_id) = &changed.after.parent_id {
                self.parents.push(parent_id.clone());
            }
            self.closed_parents.push(changed.after.id.clone());
        }
        if changed.before.status != WorkStatus::InProgress
            && changed.after.status == WorkStatus::InProgress
        {
            if let Some(parent_id) = &changed.after.parent_id {
                self.started_parents.push(parent_id.clone());
            }
        }
    }
}

#[derive(Deserialize, Serialize)]
pub(super) struct Done<T> {
    pub(super) value: T,
    pub(super) effects: Effects,
}

/// Who made a change, under which operation id, and when.
#[derive(Clone, Copy)]
pub(super) struct Change<'a> {
    pub(super) operation_id: &'a str,
    pub(super) actor: WorkActor,
    pub(super) at_ms: i64,
}

impl<'a> Change<'a> {
    pub(super) fn now(operation_id: &'a str, actor: WorkActor) -> Self {
        Self {
            operation_id,
            actor,
            at_ms: now_ms(),
        }
    }
}

fn tell(app: &AppHandle, effects: &Effects) {
    use PlanningDomain::*;
    let domains = effects.domains.as_deref().or_else(|| {
        if !effects.items.is_empty() {
            Some(
                &[
                    WorkDomain::Board,
                    WorkDomain::Counts,
                    WorkDomain::Inbox,
                    WorkDomain::Cycles,
                    WorkDomain::Archive,
                    WorkDomain::Details,
                    WorkDomain::Sessions,
                    WorkDomain::SessionDetails,
                ][..],
            )
        } else if effects.planning.is_some() || !effects.projects.is_empty() {
            Some(&[][..])
        } else {
            None
        }
    });
    emit_work_change(app, effects.items.clone(), domains);
    let planning = effects
        .planning
        .as_deref()
        .unwrap_or(if effects.items.is_empty() {
            &[
                Projects,
                Details,
                Updates,
                History,
                Calendar,
                WorkChoices,
                Inbox,
                Trashed,
                Initiatives,
                Dependencies,
                QuietReview,
            ]
        } else {
            &[Projects, Details, Calendar]
        });
    for project_id in &effects.projects {
        super::changed_in(app, project_id.clone(), planning);
    }
    if effects.projects.is_empty()
        && effects
            .planning
            .as_ref()
            .is_some_and(|domains| !domains.is_empty())
    {
        super::changed_in(app, String::new(), planning);
    }
}

/// Tells every window what a committed change touched: the tracker, the
/// project pages, and the meetings whose loops moved with it.
pub(super) async fn announce(app: &AppHandle, meetings: &MeetingSessionManager, effects: &Effects) {
    tell(app, effects);
    if !effects.loops.is_empty() {
        meetings.loops_moved(&effects.loops).await;
    }
}

/// Tells the tracker that project-page work changed these tasks.
pub(super) fn tasks_changed(app: &AppHandle, ids: Vec<String>) {
    use WorkDomain::*;
    emit_work_change(
        app,
        ids,
        Some(&[Board, Counts, Inbox, Cycles, Archive, Details]),
    );
}

fn emit_work_change(app: &AppHandle, ids: Vec<String>, domains: Option<&[WorkDomain]>) {
    let event = WorkChanged {
        ids,
        domains: domains.map(<[_]>::to_vec),
    };
    if event.emit(app).is_err() {
        log::warn!("Work change event could not be delivered");
    }
}

/// Runs `work` inside the meeting database's transaction when the
/// conversations open, so a refusal or failure on either side leaves both as
/// they were, and with no meeting database when they cannot: then only the
/// tracker side changes, and [`catch_up`] moves the commitments once they
/// open. The history side commits first; a crash between the two commits is
/// put right by the same catch-up.
pub(crate) async fn with_meetings<T: Send>(
    history: &HistoryManager,
    meetings: &MeetingSessionManager,
    work: impl FnOnce(&mut Connection, Option<&Connection>) -> StorageResult<T> + Send,
) -> Result<T, String> {
    let store = meetings.store().await.ok();
    in_meeting_snapshot(history, store.as_deref(), work)
}

fn in_meeting_snapshot<T>(
    history: &HistoryManager,
    store: Option<&MeetingStore>,
    work: impl FnOnce(&mut Connection, Option<&Connection>) -> StorageResult<T>,
) -> Result<T, String> {
    let Some(store) = store else {
        return super::history(history, |conn| work(conn, None));
    };
    let mut failed = None;
    let result = store.with_planning_snapshot(|meeting_conn| {
        history
            .with_connection(|conn| work(conn, Some(meeting_conn)))
            .map_err(|error| {
                failed = Some(error);
                StoreError::Unavailable
            })
    });
    result.map_err(|_| {
        failed.take().map_or_else(
            || "Conversations could not be read.".to_string(),
            super::failure,
        )
    })
}

fn read_work_snapshot<T>(
    history: &HistoryManager,
    store: Option<&MeetingStore>,
    read: impl FnOnce(&Connection, Option<&Connection>) -> StorageResult<T>,
) -> Result<T, String> {
    let Some(store) = store else {
        return super::history(history, |conn| {
            let snapshot = conn.transaction()?;
            read(&snapshot, None)
        });
    };
    let mut failed = None;
    let result = store.with_planning_read_snapshot(|meetings, fence| {
        history
            .with_connection(|conn| {
                let snapshot = fence.pin_history(conn)?;
                // Keep history's existing serialization: its plaintext file
                // may be replaced on unlock. A simultaneous two-store write
                // can still wait for history while holding the meeting writer.
                read(&snapshot, Some(meetings))
            })
            .map_err(|error| {
                failed = Some(error);
                StoreError::Unavailable
            })
    });
    result.map_err(|_| {
        failed.map_or_else(
            || "Conversations could not be read.".to_string(),
            super::failure,
        )
    })
}

pub(crate) async fn with_read_meetings<T: Send>(
    history: &HistoryManager,
    meetings: &MeetingSessionManager,
    read: impl FnOnce(&Connection, Option<&Connection>) -> StorageResult<T> + Send,
) -> Result<T, String> {
    let store = meetings.store().await.ok();
    read_work_snapshot(history, store.as_deref(), read)
}

async fn read_work<T: Send + 'static>(
    history: Arc<HistoryManager>,
    meetings: &MeetingSessionManager,
    read: impl FnOnce(&Connection, Option<&Connection>) -> StorageResult<T> + Send + 'static,
) -> Result<T, String> {
    let store = meetings.store().await.ok();
    tauri::async_runtime::spawn_blocking(move || {
        read_work_snapshot(&history, store.as_deref(), read)
    })
    .await
    .map_err(|error| super::failure(error.into()))?
}

/// [`with_meetings`] for work that cannot be done without them.
pub(super) async fn with_both<T: Send>(
    history: &HistoryManager,
    meetings: &MeetingSessionManager,
    work: impl FnOnce(&mut Connection, &Connection) -> StorageResult<T> + Send,
) -> Result<T, String> {
    with_meetings(history, meetings, |history, meetings| {
        work(history, meetings.ok_or(super::ConversationsClosed)?)
    })
    .await
}

/// [`with_both`] for callers already holding the meeting store, with the
/// history side in one transaction of its own.
fn in_both<T>(
    store: &MeetingStore,
    history: &HistoryManager,
    work: impl FnOnce(&Connection, &Connection) -> StorageResult<T>,
) -> StorageResult<T> {
    let mut failed = None;
    let result = store.with_planning_snapshot(|meeting_conn| {
        history
            .with_connection(|conn| {
                let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
                let value = work(&tx, meeting_conn)?;
                tx.commit()?;
                Ok(value)
            })
            .map_err(|error| {
                failed = Some(error);
                StoreError::Unavailable
            })
    });
    result.map_err(|error| {
        failed
            .take()
            .unwrap_or_else(|| anyhow::anyhow!("conversations could not be read: {error:?}"))
    })
}

#[derive(Clone, Copy, Debug, Default)]
pub(super) struct ParentRules {
    pub(super) close_parents: bool,
    pub(super) close_subtasks: bool,
    pub(super) start_parent: bool,
}

impl ParentRules {
    fn from_settings(settings: &crate::settings::AppSettings) -> Self {
        Self {
            close_parents: settings.work_close_parents,
            close_subtasks: settings.work_close_subtasks,
            start_parent: settings.work_start_parent,
        }
    }

    fn any(self) -> bool {
        self.close_parents || self.close_subtasks || self.start_parent
    }
}

/// Runs a tracker change through [`with_meetings`], then tells every window.
async fn run_with_meetings<T: Send>(
    app: &AppHandle,
    work: impl FnOnce(&mut Connection, Option<&Connection>) -> StorageResult<Done<T>> + Send,
) -> Result<T, String> {
    let history = app.state::<Arc<HistoryManager>>();
    let meetings = app.state::<Arc<MeetingSessionManager>>();
    let rules = ParentRules::from_settings(&crate::settings::get_settings(app));
    let done = with_meetings(&history, &meetings, |conn, meeting_conn| {
        let mut done = work(conn, meeting_conn)?;
        if rules.any() {
            apply_parent_rules(conn, meeting_conn, rules, &mut done.effects)?;
        }
        Ok(done)
    })
    .await?;
    announce(app, &meetings, &done.effects).await;
    Ok(done.value)
}

/// Runs a change that touches only the tracker, then tells every window.
fn run_history<T>(
    app: &AppHandle,
    work: impl FnOnce(&mut Connection) -> StorageResult<Done<T>>,
) -> Result<T, String> {
    let rules = ParentRules::from_settings(&crate::settings::get_settings(app));
    let done = super::history(&app.state::<Arc<HistoryManager>>(), |conn| {
        let mut done = work(conn)?;
        if rules.any() {
            apply_parent_rules(conn, None, rules, &mut done.effects)?;
        }
        Ok(done)
    })?;
    tell(app, &done.effects);
    Ok(done.value)
}

/// Runs enabled parent/sub-task automations for Sona in one transaction.
fn apply_parent_rules(
    history: &mut Connection,
    meetings: Option<&Connection>,
    rules: ParentRules,
    effects: &mut Effects,
) -> StorageResult<()> {
    let pending = (rules.close_parents && !effects.parents.is_empty())
        || (rules.close_subtasks && !effects.closed_parents.is_empty())
        || (rules.start_parent && !effects.started_parents.is_empty());
    if !pending {
        return Ok(());
    }
    let tx = history.transaction_with_behavior(TransactionBehavior::Immediate)?;
    apply_parent_rules_in(&tx, meetings, rules, effects)?;
    tx.commit()?;
    Ok(())
}

/// [`apply_parent_rules`] inside the caller's transaction.
fn apply_parent_rules_in(
    history: &Connection,
    meetings: Option<&Connection>,
    rules: ParentRules,
    effects: &mut Effects,
) -> StorageResult<()> {
    let change = Change::now("", WorkActor::Sona);
    let done_patch = WorkPatch {
        status: Some(WorkStatus::Done),
        ..WorkPatch::default()
    };
    let canceled_patch = WorkPatch {
        status: Some(WorkStatus::Canceled),
        ..WorkPatch::default()
    };
    let started_patch = WorkPatch {
        status: Some(WorkStatus::InProgress),
        ..WorkPatch::default()
    };
    let mut cascade_of: HashMap<String, (String, String)> = HashMap::new();
    loop {
        let mut progressed = false;
        if rules.close_parents {
            while let Some(parent_id) = effects.parents.pop() {
                progressed = true;
                if items::sub_tasks_finished(history, &parent_id)? {
                    edit(history, meetings, change, &parent_id, &done_patch, effects)?;
                }
            }
        }
        if rules.close_subtasks {
            while let Some(parent_id) = effects.closed_parents.pop() {
                progressed = true;
                let children = items::open_sub_tasks(history, &parent_id)?;
                if children.is_empty() {
                    continue;
                }
                let (batch, top) = cascade_of.get(&parent_id).cloned().unwrap_or_else(|| {
                    (
                        format!("subtasks:{parent_id}:{}", change.at_ms),
                        parent_id.clone(),
                    )
                });
                let before = batches::last_change(history)?;
                for (child_id, status) in children {
                    edit(
                        history,
                        meetings,
                        change,
                        &child_id,
                        &canceled_patch,
                        effects,
                    )?;
                    inbox::withdraw_sona_notices(history, &child_id, change.at_ms)?;
                    batches::record(
                        history,
                        &batch,
                        batches::MoveKind::ClosedSubtask,
                        &child_id,
                        Some(status),
                        change.at_ms,
                    )?;
                    cascade_of.insert(child_id, (batch.clone(), top.clone()));
                }
                batches::quiet_since(history, before)?;
                batches::post(history, Some(&top), &batch, change.at_ms)?;
            }
        }
        if rules.start_parent {
            while let Some(parent_id) = effects.started_parents.pop() {
                progressed = true;
                if items::parent_can_start(history, &parent_id)? {
                    let before = batches::last_change(history)?;
                    edit(
                        history,
                        meetings,
                        change,
                        &parent_id,
                        &started_patch,
                        effects,
                    )?;
                    batches::quiet_since(history, before)?;
                }
            }
        }
        if !progressed {
            break;
        }
    }
    Ok(())
}

/// What a loop's tracker items moving changed, with parent/sub-task rules
/// applied when enabled.
fn followed_effects(
    history: &Connection,
    meetings: &Connection,
    followed: sync::Followed,
    rules: ParentRules,
) -> StorageResult<Effects> {
    let mut effects = Effects {
        loops: followed.loops,
        ..Effects::default()
    };
    for changed in &followed.changed {
        effects.changed(changed);
    }
    if rules.any() {
        apply_parent_rules_in(history, Some(meetings), rules, &mut effects)?;
    }
    Ok(effects)
}

/// What `sona --loop-resolve` and a meeting page's resolve do to the
/// tracker: moves the item behind the loop, then applies parent rules.
fn follow_loop_with(
    history: &Connection,
    meetings: &Connection,
    loop_id: &MeetingLoopId,
    rules: ParentRules,
    now_ms: i64,
) -> StorageResult<Effects> {
    let followed = sync::follow_loop_in(history, meetings, loop_id, now_ms)?;
    followed_effects(history, meetings, followed, rules)
}

/// Brings a just-processed meeting's open commitments into triage.
pub(crate) fn take_in(app: Option<&AppHandle>, store: &MeetingStore, session_id: MeetingSessionId) {
    let Some(app) = app else { return };
    let Some(history) = app.try_state::<Arc<HistoryManager>>() else {
        return;
    };
    let user_name = store.user_name();
    let sona = crate::settings::get_settings(app).work_sona_changes;
    let now = now_ms();
    let taken = in_both(store, &history, |history, meetings| {
        let taken =
            sync::take_in_meeting(history, meetings, session_id, user_name.as_deref(), now)?;
        agents::fill_taken(history, meetings, user_name.as_deref(), taken, sona, now)
    });
    match taken {
        Ok(taken) if !taken.is_empty() => {
            let mut effects = Effects::default();
            for item in &taken {
                effects.item(item);
            }
            tell(app, &effects);
        }
        Ok(_) => {}
        Err(error) => log::warn!("Meeting commitments could not reach triage: {error:#}"),
    }
    let kept_here =
        crate::query::KeptLocal::read(store).map_or(true, |kept| kept.hides(session_id));
    if !kept_here {
        if let Err(error) = history.with_connection(|conn| {
            changes::meeting_taken_in(conn, &session_id.uuid().to_string(), now)
        }) {
            log::warn!("A meeting's change could not be recorded: {error:#}");
        }
    }
    loops::meeting_ended(app, &history, store, session_id);
    triage_clean::clean_meeting_async(app, session_id);
}

/// The meetings filed to a project this one is filed to, on the project or
/// on one of its tasks or milestones. None without the tracker.
pub(crate) fn meetings_sharing_a_project(
    app: Option<&AppHandle>,
    session_id: MeetingSessionId,
) -> Vec<MeetingSessionId> {
    let Some(history) = app.and_then(|app| app.try_state::<Arc<HistoryManager>>()) else {
        return Vec::new();
    };
    let meeting_id = session_id.uuid().to_string();
    match history.with_connection(|conn| sharing_a_project(conn, &meeting_id)) {
        Ok(ids) => ids
            .iter()
            .filter_map(|id| uuid::Uuid::parse_str(id).ok())
            .map(MeetingSessionId::from_uuid)
            .collect(),
        Err(error) => {
            log::warn!("The meetings sharing a project could not be read: {error:#}");
            Vec::new()
        }
    }
}

fn sharing_a_project(conn: &Connection, meeting_id: &str) -> StorageResult<Vec<String>> {
    let mut statement = conn.prepare_cached(
        "WITH filed AS MATERIALIZED (
            SELECT l.source_id AS meeting_id,
                   CASE l.target_kind
                       WHEN 'project' THEN l.target_id
                       WHEN 'task' THEN (SELECT project_id FROM planning_tasks WHERE id = l.target_id)
                       WHEN 'milestone' THEN
                           (SELECT project_id FROM planning_milestones WHERE id = l.target_id)
                   END AS project_id
              FROM planning_evidence_links l
             WHERE l.source_kind = 'meeting')
         SELECT DISTINCT other.meeting_id
           FROM filed mine JOIN filed other ON other.project_id = mine.project_id
          WHERE mine.meeting_id = ?1 AND other.meeting_id != ?1",
    )?;
    let ids = statement
        .query_map([meeting_id], |row| row.get(0))?
        .collect::<rusqlite::Result<Vec<String>>>()?;
    Ok(ids)
}

/// Brings the inbox's notice that a meeting's notes changed `changed`
/// decisions earlier meetings made up to date; none takes it back.
pub(crate) fn decisions_changed(
    app: Option<&AppHandle>,
    store: &MeetingStore,
    session_id: MeetingSessionId,
    changed: usize,
) {
    let Some(app) = app else { return };
    let Some(history) = app.try_state::<Arc<HistoryManager>>() else {
        return;
    };
    let title = match changed {
        0 => String::new(),
        _ => match store.session_snapshot(session_id) {
            Ok(snapshot) => snapshot.title,
            Err(error) => {
                log::warn!("A meeting with changed decisions could not be read: {error:?}");
                return;
            }
        },
    };
    let meeting_id = session_id.uuid().to_string();
    match history.with_connection(|conn| {
        inbox::decisions_changed(conn, &meeting_id, &title, changed, now_ms())
    }) {
        Ok(()) => tell(app, &Effects::only(&[WorkDomain::Inbox])),
        Err(error) => log::warn!("A meeting's changed decisions missed the inbox: {error:#}"),
    }
}

/// Moves the tracker after a loop moved in its meeting, and returns the
/// other loops that moved with it. The meeting's own change already stands,
/// so a failure here is logged and left to the next start's reconcile.
pub(crate) fn follow_loop(
    app: &AppHandle,
    store: &MeetingStore,
    loop_id: &MeetingLoopId,
) -> Vec<MeetingLoopId> {
    let Some(history) = app.try_state::<Arc<HistoryManager>>() else {
        return Vec::new();
    };
    let rules = ParentRules::from_settings(&crate::settings::get_settings(app));
    let now = now_ms();
    match in_both(store, &history, |history, meetings| {
        follow_loop_with(history, meetings, loop_id, rules, now)
    }) {
        Ok(effects) => {
            if !effects.items.is_empty() {
                tell(app, &effects);
            }
            effects.loops
        }
        Err(error) => {
            log::warn!("The tracker could not follow a meeting loop: {error:#}");
            Vec::new()
        }
    }
}

/// Catches the tracker up with the last month of meetings and puts items
/// and their commitments back in step, moves made while the conversations
/// were closed included, then tells every window, which reads the meetings
/// again. The meeting store starts it once per launch, as it opens: at
/// launch, or when the conversations unlock later.
pub(crate) fn catch_up(app: AppHandle, store: Arc<MeetingStore>) {
    tauri::async_runtime::spawn(async move {
        let Some(history) = app.try_state::<Arc<HistoryManager>>() else {
            log::warn!("Tracker catch-up skipped: history is not ready");
            return;
        };
        let user_name = store.user_name();
        let settings = crate::settings::get_settings(&app);
        let sona = settings.work_sona_changes;
        let rules = ParentRules::from_settings(&settings);
        let now = now_ms();
        let sessions = match in_both(&store, &history, |_, meetings| {
            sync::meetings_since(meetings, now - sync::BACKFILL_MS)
        }) {
            Ok(sessions) => sessions,
            Err(error) => {
                log::warn!("Tracker catch-up could not list meetings: {error:#}");
                return;
            }
        };
        let mut effects = Effects::default();
        for session_id in sessions {
            let taken = in_both(&store, &history, |history, meetings| {
                let taken = sync::take_in_meeting(
                    history,
                    meetings,
                    session_id,
                    user_name.as_deref(),
                    now,
                )?;
                agents::fill_taken(history, meetings, user_name.as_deref(), taken, sona, now)
            });
            match taken {
                Ok(taken) => taken.iter().for_each(|item| effects.item(item)),
                Err(error) => log::warn!("Tracker catch-up skipped a meeting: {error:#}"),
            }
        }
        match in_both(&store, &history, |history, meetings| {
            hygiene::fold_repeats(history, meetings, user_name.as_deref(), now)
        }) {
            Ok(folded) => folded.iter().for_each(|item| effects.item(item)),
            Err(error) => log::warn!("Tracker repeats could not be folded: {error:#}"),
        }
        match in_both(&store, &history, |history, meetings| {
            let followed = sync::reconcile(history, meetings, now)?;
            followed_effects(history, meetings, followed, rules)
        }) {
            Ok(followed) => {
                effects.items.extend(followed.items);
                effects.projects.extend(followed.projects);
                effects.loops = followed.loops;
            }
            Err(error) => {
                log::warn!("Tracker items could not be matched to their loops: {error:#}");
            }
        }
        match app.try_state::<Arc<MeetingSessionManager>>() {
            Some(meetings) => announce(&app, &meetings, &effects).await,
            None => tell(&app, &effects),
        }
    });
}

fn project_choices(history: &Connection) -> StorageResult<Vec<WorkProjectChoice>> {
    let mut labels: HashMap<String, Vec<String>> = HashMap::new();
    let mut pairs = history
        .prepare("SELECT project_id, label_id FROM planning_project_labels ORDER BY label_id")?;
    let read = |row: &rusqlite::Row<'_>| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?));
    for pair in pairs.query_map([], read)? {
        let (project, label) = pair?;
        labels.entry(project).or_default().push(label);
    }
    let mut statement = history.prepare(
        "SELECT id, title, status FROM planning_projects
         ORDER BY status = 'completed', lower(title), id",
    )?;
    let rows = statement.query_map([], |row| {
        let id: String = row.get(0)?;
        Ok(WorkProjectChoice {
            label_ids: labels.remove(&id).unwrap_or_default(),
            id,
            title: row.get(1)?,
            status: row.get(2)?,
        })
    })?;
    Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
}

#[derive(Default)]
struct RowKeys(Option<String>);

impl RowKeys {
    fn selected<'a>(keys: impl Iterator<Item = &'a str>) -> StorageResult<Self> {
        let keys: HashSet<_> = keys.collect();
        Ok(Self(Some(serde_json::to_string(&keys)?)))
    }

    fn prepare<'a>(
        &self,
        conn: &'a Connection,
        sql: &str,
        scope: &str,
    ) -> rusqlite::Result<rusqlite::CachedStatement<'a>> {
        if self.0.is_some() {
            conn.prepare_cached(&sql.replace("/*scope*/", scope))
        } else {
            conn.prepare_cached(sql)
        }
    }

    fn params(&self) -> impl rusqlite::Params + '_ {
        rusqlite::params_from_iter(self.0.iter())
    }
}

/// What a row shows beside its item, read once per request.
struct RowContext<'a> {
    people: &'a People,
    project_titles: HashMap<String, String>,
    blockers: HashMap<String, u32>,
    raised: HashMap<String, u32>,
    sources: HashMap<String, WorkSource>,
    follow_ups: FollowUps,
    doers: HashMap<String, WorkDoer>,
    heard: HashMap<String, live::Heard>,
    risks: std::collections::BTreeSet<String>,
    blocks: HashMap<String, WorkTimeBlock>,
    repeats: HashMap<String, WorkRepeat>,
    progress: HashMap<String, WorkProgress>,
    attachments: HashMap<String, u32>,
}

impl<'a> RowContext<'a> {
    fn read(
        history: &Connection,
        meetings: Option<&Connection>,
        people: &'a People,
        projects: Option<&[WorkProjectChoice]>,
        scope: Option<&[WorkItem]>,
        now: i64,
    ) -> StorageResult<Self> {
        let (keys, roots) = match scope {
            Some(items) => (
                RowKeys::selected(items.iter().map(|item| item.id.as_str()))?,
                RowKeys::selected(
                    items
                        .iter()
                        .map(|item| item.duplicate_of_id.as_deref().unwrap_or(&item.id)),
                )?,
            ),
            None => (RowKeys::default(), RowKeys::default()),
        };
        let project_titles = if let Some(projects) = projects {
            projects
                .iter()
                .map(|project| (project.id.clone(), project.title.clone()))
                .collect()
        } else {
            let scope = scope
                .map(|items| {
                    RowKeys::selected(items.iter().filter_map(|item| item.project_id.as_deref()))
                })
                .transpose()?
                .unwrap_or_default();
            let mut titles = scope.prepare(
                history,
                "SELECT id, title FROM planning_projects WHERE TRUE /*scope*/",
                "AND id IN (SELECT value FROM json_each(?1))",
            )?;
            let pairs = titles.query_map(scope.params(), |row| Ok((row.get(0)?, row.get(1)?)))?;
            pairs.collect::<rusqlite::Result<_>>()?
        };
        Ok(Self {
            people,
            project_titles,
            blockers: items::open_blockers(history, &keys)?,
            raised: items::meetings_raised(history, &roots)?,
            sources: follow::item_sources(history, &keys)?,
            follow_ups: FollowUps::read(history, &keys)?,
            doers: agents::doers(history, &keys)?,
            heard: live::heard(history, meetings, &keys)?,
            risks: blocks::risks(history, &keys)?,
            blocks: blocks::booked(history, &keys)?,
            repeats: recur::repeats(history, now, &keys)?,
            progress: items::sub_task_progress(history, &keys)?,
            attachments: attachments::counts(history, &keys)?,
        })
    }

    fn row(&self, reader: &mut MeetingReader<'_>, item: WorkItem) -> StorageResult<WorkItemRow> {
        let source_loop_id = item.source_loop_id.clone();
        let mut row = WorkItemRow {
            project_title: item
                .project_id
                .as_ref()
                .and_then(|id| self.project_titles.get(id))
                .cloned(),
            owner_name: item
                .owner_person_id
                .as_deref()
                .and_then(|id| self.people.name(id))
                .map(str::to_owned),
            doer: self.doers.get(&item.id).cloned(),
            source_meeting_id: None,
            source_meeting_title: None,
            source_quote: None,
            source_speaker: None,
            source_direction: None,
            source_owner_name: None,
            source_firmness: None,
            source_at_ms: None,
            blocked_by_open_count: self.blockers.get(&item.id).copied().unwrap_or(0),
            raised_in: self
                .raised
                .get(item.duplicate_of_id.as_ref().unwrap_or(&item.id))
                .copied()
                .unwrap_or(0),
            source: self
                .sources
                .get(&item.id)
                .copied()
                .unwrap_or(WorkSource::Person),
            follow_up_at_ms: self.follow_ups.at(&item)?,
            at_risk: self.risks.contains(&item.id),
            time_block: self.blocks.get(&item.id).copied(),
            repeat: self.repeats.get(&item.id).cloned(),
            sub_tasks: self.progress.get(&item.id).copied(),
            attachment_count: self.attachments.get(&item.id).copied().unwrap_or(0),
            item,
        };
        if let Some(source) = match &source_loop_id {
            Some(loop_id) => reader.source(loop_id)?,
            None => None,
        } {
            row.source_meeting_id = Some(source.meeting.session_id.uuid().to_string());
            row.source_meeting_title = Some(source.meeting.title.clone());
            row.source_direction = Some(work_direction_for(source.row.direction));
            row.source_owner_name = source
                .row
                .owner_display_name
                .clone()
                .or_else(|| source.row.owner_text.clone())
                .and_then(meaningful_source_owner);
            row.source_firmness = source.row.firmness.map(|f| f.wire().to_owned());
            if source.retained {
                row.source_quote.clone_from(&source.row.quote);
                row.source_speaker.clone_from(&source.row.speaker);
                row.source_at_ms = i64::try_from(source.row.at_ms).ok();
            }
        } else if let Some(heard) = self.heard.get(&row.item.id) {
            row.source_meeting_id = Some(heard.meeting_id.clone());
            row.source_meeting_title.clone_from(&heard.meeting_title);
            row.source_quote.clone_from(&heard.quote);
            row.source_at_ms = heard.at_ms;
        }
        Ok(row)
    }
}

const fn work_direction_for(direction: MeetingLoopDirection) -> WorkDirection {
    match direction {
        MeetingLoopDirection::Mine => WorkDirection::Mine,
        MeetingLoopDirection::WaitingOn => WorkDirection::WaitingOn,
        MeetingLoopDirection::Unattributed => WorkDirection::Unattributed,
    }
}

/// Drops generic placeholder labels (`Speaker 5`, `Unknown speaker`, `I`) so
/// the triage UI only shows a real person or role name.
pub(crate) fn meaningful_source_owner(name: String) -> Option<String> {
    let trimmed = name.trim();
    if trimmed.is_empty() {
        return None;
    }
    let lower = trimmed.to_ascii_lowercase();
    if matches!(
        lower.as_str(),
        "i" | "me" | "myself" | "you" | "unknown" | "unknown speaker" | "local speaker" | "someone"
    ) {
        return None;
    }
    if lower
        .strip_prefix("speaker ")
        .or_else(|| lower.strip_prefix("person "))
        .is_some_and(|rest| !rest.is_empty() && rest.chars().all(|ch| ch.is_ascii_digit()))
    {
        return None;
    }
    Some(trimmed.to_owned())
}

/// The items a meeting raised or is cited by.
fn from_meeting(history: &Connection, meeting_id: &str) -> StorageResult<HashSet<String>> {
    let meeting_id = store::uuid(meeting_id)?;
    let mut statement = history.prepare(
        "SELECT id FROM planning_tasks WHERE source_loop_id LIKE ?1 || ':%'
         UNION
         SELECT target_id FROM planning_evidence_links
         WHERE target_kind = 'task' AND ((source_kind = 'meeting' AND source_id = ?1)
            OR (source_kind = 'loop' AND source_id LIKE ?1 || ':%'))",
    )?;
    let ids = statement.query_map([meeting_id], |row| row.get(0))?;
    Ok(ids.collect::<rusqlite::Result<_>>()?)
}

fn found(item: &WorkItem, search: &str, said: Option<&Vec<String>>) -> bool {
    let number = search.strip_prefix('#').unwrap_or(search);
    number
        .parse::<i64>()
        .is_ok_and(|number| number == item.number)
        || item.title.to_lowercase().contains(search)
        || item
            .details
            .as_deref()
            .is_some_and(|details| details.to_lowercase().contains(search))
        || said.is_some_and(|said| said.iter().any(|body| body.to_lowercase().contains(search)))
}

/// Whether a search word names this task by number: `S-12`, `#12` or `12`.
fn names_number(token: &str, number: i64) -> bool {
    token
        .strip_prefix("s-")
        .or_else(|| token.strip_prefix('#'))
        .unwrap_or(token)
        .parse::<i64>()
        .is_ok_and(|named| named == number)
}

pub(crate) struct TaskSearchHit {
    pub id: String,
    pub number: i64,
    pub title: String,
    pub snippet: String,
    pub updated_at_ms: i64,
}

/// The tasks not archived or deleted whose number, title, details or
/// comments hold every one of `tokens` (lowercase words), each with the
/// text that held the most of them, the title only when nothing else did.
pub(crate) fn search(
    conn: &Connection,
    tokens: &[String],
    hidden: &HashSet<String>,
) -> StorageResult<Vec<TaskSearchHit>> {
    if tokens.is_empty() {
        return Ok(Vec::new());
    }
    let mut tasks = conn.prepare(
        "SELECT id, number, title, details, updated_at_ms FROM planning_tasks
         WHERE archived_at_ms IS NULL AND trashed_at_ms IS NULL ORDER BY number",
    )?;
    let mut comments = conn.prepare(
        "SELECT t.number, c.body FROM planning_tasks t JOIN planning_task_comments c ON c.task_id = t.id
         WHERE t.archived_at_ms IS NULL AND t.trashed_at_ms IS NULL AND c.deleted_at_ms IS NULL
         ORDER BY t.number, c.created_at_ms, c.id"
    )?;
    let mut tasks = tasks.query([])?;
    let mut comments = comments.query([])?;
    let mut next_comment = comments.next()?;
    let mut found = Vec::new();
    let mut matched = vec![false; tokens.len()];
    while let Some(task) = tasks.next()? {
        let id = task.get_ref(0)?.as_str()?;
        let number = task.get(1)?;
        let visible = !hidden.contains(id);
        let title = task.get_ref(2)?.as_str()?;
        for (matched, token) in matched.iter_mut().zip(tokens) {
            *matched = names_number(token, number);
        }
        let mut best: Option<(usize, String)> = None;
        let mut consider = |text: &str| {
            let folded = text.to_lowercase();
            let mut score = 0;
            for (token, matched) in tokens.iter().zip(&mut matched) {
                if folded.contains(token) {
                    *matched = true;
                    score += 1;
                }
            }
            if best.as_ref().is_none_or(|(previous, _)| score > *previous) {
                best = Some((score, text.to_owned()));
            }
        };
        if visible {
            if let Some(details) = task.get_ref(3)?.as_str_or_null()? {
                consider(details);
            }
        }
        while let Some(comment) = next_comment {
            if comment.get::<_, i64>(0)? != number {
                break;
            }
            if visible {
                consider(comment.get_ref(1)?.as_str()?);
            }
            next_comment = comments.next()?;
        }
        if !visible {
            continue;
        }
        consider(title);
        if matched.iter().all(|value| *value) {
            if let Some((_, snippet)) = best {
                found.push(TaskSearchHit {
                    id: id.to_owned(),
                    number,
                    title: title.to_owned(),
                    updated_at_ms: task.get(4)?,
                    snippet,
                });
            }
        }
    }
    Ok(found)
}

/// The tasks, by id, whose own commitment or evidence names a source
/// `hides` holds back, whatever the task's row shows of it.
pub(crate) fn drawing_on(
    conn: &Connection,
    hides: impl Fn(super::EvidenceSourceKind, &str) -> bool,
) -> StorageResult<HashSet<String>> {
    let mut statement = conn.prepare(
        "SELECT id, 'loop', source_loop_id FROM planning_tasks WHERE source_loop_id IS NOT NULL
         UNION ALL
         SELECT target_id, source_kind, source_id FROM planning_evidence_links
         WHERE target_kind = 'task' AND source_kind IN ('meeting', 'loop')",
    )?;
    let mut rows = statement.query([])?;
    let mut hidden = HashSet::new();
    while let Some(row) = rows.next()? {
        let source_id: String = row.get(2)?;
        if hides(row.get(1)?, &source_id) {
            hidden.insert(row.get(0)?);
        }
    }
    Ok(hidden)
}

fn list(
    history: &Connection,
    meetings: Option<&Connection>,
    user_name: Option<&str>,
    query: &WorkQuery,
    now_ms: i64,
) -> StorageResult<WorkList> {
    list_resolving(history, meetings, user_name, now_ms, true, |_, _, _| {
        Ok(std::borrow::Cow::Borrowed(query))
    })
}

pub(crate) fn list_resolving<'q>(
    history: &Connection,
    meetings: Option<&Connection>,
    user_name: Option<&str>,
    now_ms: i64,
    include_advice: bool,
    resolve: impl FnOnce(
        &[WorkProjectChoice],
        &[types::WorkPersonChoice],
        &[WorkLabel],
    ) -> StorageResult<std::borrow::Cow<'q, WorkQuery>>,
) -> StorageResult<WorkList> {
    let projects = project_choices(history)?;
    let people = meetings.map(People::read).transpose()?.unwrap_or_default();
    let labels = items::labels(history)?;
    let resolved = resolve(&projects, &people.choices, &labels)?;
    let query = resolved.as_ref();
    let raised = query
        .source_meeting_id
        .as_deref()
        .map(|id| from_meeting(history, id))
        .transpose()?;
    let search = query
        .search
        .as_deref()
        .map(str::trim)
        .filter(|search| !search.is_empty())
        .map(str::to_lowercase);
    let said = if search.is_some() {
        comments::bodies(history)?
    } else {
        HashMap::new()
    };
    let owners = query
        .owner_person_ids
        .as_deref()
        .map(|ids| people.with_merged(ids));
    let due = query
        .due
        .as_deref()
        .map(|due| items::due_spans(due, now_ms))
        .transpose()?;
    let cycle = query
        .cycle
        .map(|cycle| cycles::want(history, cycle, now_ms))
        .transpose()?;
    let filters = filter::ready(
        history,
        &query.filters,
        |id| {
            people
                .with_merged(&[id.to_owned()])
                .into_iter()
                .map(str::to_owned)
                .collect()
        },
        now_ms,
    )?;
    let candidates =
        items::Candidates::for_query(query, owners.as_ref(), raised.as_ref(), cycle, now_ms)?
            .read(history, None, None)?;
    let scoped = query.project_ids.is_some()
        || owners.is_some()
        || raised.is_some()
        || query.statuses.is_some()
        || query.direction.is_some()
        || query.label_ids.is_some()
        || query.priorities.is_some()
        || query.due_before_ms.is_some()
        || cycle.is_some()
        || due.is_some()
        || search.is_some();
    let candidates: Vec<_> = candidates
        .into_iter()
        .filter(|item| {
            due.as_ref()
                .is_none_or(|spans| spans.iter().any(|span| span.holds(item)))
        })
        .filter(|item| {
            search
                .as_deref()
                .is_none_or(|search| found(item, search, said.get(&item.id)))
        })
        .collect();
    let context = RowContext::read(
        history,
        meetings,
        &people,
        Some(&projects),
        scoped.then_some(candidates.as_slice()),
        now_ms,
    )?;
    let mut reader = MeetingReader::for_projection(meetings, user_name);
    let mut rows = Vec::new();
    let mut suggestions = BTreeMap::new();
    let open = include_advice
        .then(|| sync::OpenTitles::for_candidates(history, &candidates))
        .transpose()?;
    for item in candidates {
        if !filters.is_empty()
            && !filter::holds(
                &filters,
                &item,
                context.doers.get(&item.id).map(|doer| doer.agent.as_str()),
                context
                    .repeats
                    .get(&item.id)
                    .map(|repeat| repeat.every.as_str()),
            )
        {
            continue;
        }
        if let Some(open) = &open {
            let suggested = sync::suggestions(history, &mut reader, open, &item)?;
            if !suggested.is_empty() {
                suggestions.insert(item.id.clone(), suggested);
            }
        }
        rows.push(context.row(&mut reader, item)?);
    }
    let (proposals, auto_applied, document_proposals) = if include_advice {
        let listed: HashSet<&str> = rows.iter().map(|row| row.item.id.as_str()).collect();
        let mut proposals = agents::open_proposals(history)?;
        proposals.retain(|id, _| listed.contains(id.as_str()));
        let mut applied = triage_auto::applied(history)?;
        applied.retain(|id, _| listed.contains(id.as_str()));
        (proposals, applied, doc_proposals::open(history)?)
    } else {
        Default::default()
    };
    Ok(WorkList {
        items: rows,
        labels,
        projects,
        people: people.choices,
        suggestions,
        proposals,
        conversations_available: meetings.is_some(),
        cycles: if query.include_cycles == Some(false) {
            Vec::new()
        } else {
            cycles::all(history, now_ms)?
        },
        document_proposals,
        auto_applied,
    })
}

#[derive(Serialize)]
pub(crate) struct PersonRow {
    owned: bool,
    owed: bool,
    item: WorkItemRow,
}

fn person_rows(
    history: &Connection,
    meetings: Option<&Connection>,
    user_name: Option<&str>,
    person_id: &str,
    at: i64,
) -> StorageResult<Vec<PersonRow>> {
    // Keep every page in the same cut: these rows are grouped and counted
    // together, even if a second process changes task membership mid-read.
    const PAGE_SIZE: u16 = 128;
    let people = meetings.map(People::read).transpose()?.unwrap_or_default();
    let ids = [store::uuid(person_id)?];
    let aliases = people.with_merged(&ids);
    let mut items = Vec::new();
    let mut after = None;
    loop {
        let mut page = items::Candidates::for_person(&aliases, at)?.read(
            history,
            after,
            Some(i64::from(PAGE_SIZE)),
        )?;
        let more = page.len() == usize::from(PAGE_SIZE);
        after = page.last().map(|item| item.number);
        items.append(&mut page);
        if !more {
            break;
        }
    }
    if items.is_empty() {
        return Ok(Vec::new());
    }
    let context = RowContext::read(history, meetings, &people, None, Some(&items), at)?;
    let mut reader = MeetingReader::for_projection(meetings, user_name);
    items
        .into_iter()
        .map(|item| {
            Ok(PersonRow {
                owned: item
                    .owner_person_id
                    .as_deref()
                    .is_some_and(|id| aliases.contains(id)),
                owed: item
                    .for_person_id
                    .as_deref()
                    .is_some_and(|id| aliases.contains(id)),
                item: context.row(&mut reader, item)?,
            })
        })
        .collect()
}

pub(crate) async fn work_person_rows(
    history: State<'_, Arc<HistoryManager>>,
    meetings: State<'_, Arc<MeetingSessionManager>>,
    person_id: String,
) -> Result<Vec<PersonRow>, String> {
    let user_name = meetings.user_name();
    let now = now_ms();
    read_work(
        Arc::clone(history.inner()),
        &meetings,
        move |history, meetings| {
            person_rows(history, meetings, user_name.as_deref(), &person_id, now)
        },
    )
    .await
}

fn detail(
    history: &Connection,
    meetings: Option<&Connection>,
    user_name: Option<&str>,
    attachment_root: &Path,
    id: &str,
) -> StorageResult<WorkItemDetail> {
    let id = store::uuid(id)?;
    let item = items::item(history, &id)?;
    let scope = std::slice::from_ref(&item);
    let people = meetings.map(People::read).transpose()?.unwrap_or_default();
    let context = RowContext::read(history, meetings, &people, None, Some(scope), now_ms())?;
    let mut reader = MeetingReader::for_projection(meetings, user_name);
    let open = sync::OpenTitles::for_candidates(history, scope)?;
    let suggestions = sync::suggestions(history, &mut reader, &open, &item)?;
    let mut evidence = store::task_evidence(history, &id)?;
    for link in &mut evidence {
        match meetings {
            Some(meetings) => sources::resolve_link(history, meetings, link)?,
            None if !sources::in_conversations(link.source_kind) => {
                sources::resolve_local(history, link)?;
            }
            None => {}
        }
    }
    Ok(WorkItemDetail {
        parent: item
            .parent_id
            .as_deref()
            .map(|parent_id| items::item_ref(history, parent_id))
            .transpose()?,
        sub_tasks: items::sub_tasks(history, &id)?,
        comments: comments::all(history, WorkCommentSubject::Task, &id)?,
        attachments: attachments::list(history, attachment_root, &id)?,
        reactions: reactions::of(history, WorkReactionSubject::Task, &id)?,
        item: context.row(&mut reader, item)?,
        recurrence: items::recurrence(history, &id)?,
        evidence,
        relations: items::relations(history, &id)?,
        activity: items::activity(history, &id)?,
        suggestions,
        conversations_available: meetings.is_some(),
        proposals: agents::item_proposals(history, &id)?,
        sort: sort::verdict_of(history, &id)?,
    })
}

/// The ids a change names, each once, in the order given.
fn unique(ids: &[String]) -> StorageResult<Vec<String>> {
    let mut seen = Vec::with_capacity(ids.len());
    for id in ids {
        let id = store::uuid(id)?;
        if !seen.contains(&id) {
            seen.push(id);
        }
    }
    Ok(seen)
}

/// The owner a change names, a person checked against the conversations,
/// which must be open to name one.
fn checked_owner(meetings: Option<&Connection>, owner: &WorkOwner) -> StorageResult<WorkOwner> {
    match owner {
        WorkOwner::Person { person_id } => {
            let meetings = meetings.ok_or(super::ConversationsClosed)?;
            Ok(WorkOwner::Person {
                person_id: sources::require_person(meetings, &store::uuid(person_id)?)?,
            })
        }
        WorkOwner::Myself | WorkOwner::Nobody => Ok(owner.clone()),
    }
}

/// Applies one edit to one item, then moves the commitments its family
/// tracks to match, or leaves them to [`catch_up`] while the conversations
/// are closed.
fn edit(
    history: &Connection,
    meetings: Option<&Connection>,
    change: Change<'_>,
    id: &str,
    patch: &WorkPatch,
    effects: &mut Effects,
) -> StorageResult<WorkItem> {
    let patch = WorkPatch {
        owner: patch
            .owner
            .as_ref()
            .map(|owner| checked_owner(meetings, owner))
            .transpose()?,
        for_person_id: match &patch.for_person_id {
            Some(Some(person_id)) => {
                let meetings = meetings.ok_or(super::ConversationsClosed)?;
                Some(Some(sources::require_person(
                    meetings,
                    &store::uuid(person_id)?,
                )?))
            }
            cleared_or_kept => cleared_or_kept.clone(),
        },
        ..patch.clone()
    };
    let changed = items::apply(
        history,
        id,
        &patch,
        WorkActivityKind::Status,
        change.actor,
        change.at_ms,
    )?;
    effects.changed(&changed);
    if changed.after.status.is_closed() {
        if let Some(next) = recur::next_of(history, id)? {
            effects.item(&items::item(history, &next)?);
        }
    }
    if changed.before.status != changed.after.status {
        effects.loops.extend(sync::settle(
            history,
            meetings,
            id,
            change.actor,
            change.at_ms,
        )?);
    }
    Ok(changed.after)
}

#[tauri::command]
#[specta::specta]
pub async fn work_guidance(
    history_state: State<'_, Arc<HistoryManager>>,
) -> Result<agents::WorkGuidance, String> {
    super::history(&history_state, |conn| agents::guidance(conn))
}

#[tauri::command]
#[specta::specta]
pub async fn work_guidance_save(
    app: AppHandle,
    operation_id: String,
    text: String,
) -> Result<agents::WorkGuidance, String> {
    agents::guidance_save_as(&app, &operation_id, &text, "me")
}

#[tauri::command]
#[specta::specta]
pub async fn work_list(
    history_state: State<'_, Arc<HistoryManager>>,
    meetings: State<'_, Arc<MeetingSessionManager>>,
    query: WorkQuery,
) -> Result<WorkList, String> {
    let user_name = meetings.user_name();
    let now = now_ms();
    read_work(
        Arc::clone(history_state.inner()),
        &meetings,
        move |history, meeting_conn| list(history, meeting_conn, user_name.as_deref(), &query, now),
    )
    .await
}

#[tauri::command]
#[specta::specta]
pub async fn work_item(
    app: AppHandle,
    history_state: State<'_, Arc<HistoryManager>>,
    meetings: State<'_, Arc<MeetingSessionManager>>,
    id: String,
) -> Result<WorkItemDetail, String> {
    let root = attachment_root(&app)?;
    let user_name = meetings.user_name();
    read_work(
        Arc::clone(history_state.inner()),
        &meetings,
        move |history, meeting_conn| {
            detail(history, meeting_conn, user_name.as_deref(), &root, &id)
        },
    )
    .await
}

/// Puts `input` in as a new item, its owner checked first.
fn insert_input(
    history: &Connection,
    meetings: Option<&Connection>,
    change: Change<'_>,
    input: &WorkItemInput,
) -> StorageResult<WorkItem> {
    let owner = checked_owner(meetings, input.owner.as_ref().unwrap_or(&WorkOwner::Nobody))?;
    items::insert(
        history,
        &NewItem {
            title: &input.title,
            details: input.details.as_deref(),
            status: input.status.unwrap_or(WorkStatus::NotStarted),
            priority: input.priority.unwrap_or(0),
            project_id: input.project_id.as_deref(),
            milestone_id: input.milestone_id.as_deref(),
            owner: &owner,
            due_at_ms: input.due_at_ms,
            label_ids: input.label_ids.as_deref().unwrap_or_default(),
            source_loop_id: None,
            recurrence: input.recurrence.as_deref(),
        },
        change.actor,
        change.at_ms,
    )
}

fn create(
    history: &mut Connection,
    meetings: Option<&Connection>,
    change: Change<'_>,
    input: &WorkItemInput,
) -> StorageResult<Done<WorkItem>> {
    store::mutate(
        history,
        change.operation_id,
        "work_create",
        input,
        change.at_ms,
        |tx| {
            let item = insert_input(tx, meetings, change, input)?;
            let mut effects = Effects::default();
            effects.item(&item);
            Ok(Done {
                value: item,
                effects,
            })
        },
    )
}

/// [`work_create`] made by `actor`. Only an item given a person as its
/// owner needs the conversations, where people live.
pub(crate) async fn create_as(
    app: &AppHandle,
    actor: WorkActor,
    operation_id: &str,
    input: &WorkItemInput,
) -> Result<WorkItem, String> {
    let change = Change::now(operation_id, actor);
    if matches!(input.owner, Some(WorkOwner::Person { .. })) {
        run_with_meetings(app, |history, meetings| {
            create(history, meetings, change, input)
        })
        .await
    } else {
        run_history(app, |history| create(history, None, change, input))
    }
}

#[tauri::command]
#[specta::specta]
pub async fn work_create(
    app: AppHandle,
    operation_id: String,
    input: WorkItemInput,
) -> Result<WorkItem, String> {
    create_as(&app, WorkActor::Me, &operation_id, &input).await
}

/// Puts `inputs` in under `parent_id`. What an input leaves unset comes
/// from the parent as Linear does it: the project and milestone, the
/// priority, and an owner by [`items::inherited_owner`].
fn create_under(
    history: &mut Connection,
    meetings: Option<&Connection>,
    change: Change<'_>,
    parent_id: &str,
    inputs: &[WorkItemInput],
) -> StorageResult<Done<Vec<WorkItem>>> {
    store::mutate(
        history,
        change.operation_id,
        "work_subtask_create",
        &(parent_id, inputs),
        change.at_ms,
        |tx| {
            if inputs.is_empty() {
                return Err(Refusal::Invalid.into());
            }
            let parent = items::item(tx, &store::uuid(parent_id)?)?;
            let mut effects = Effects::default();
            effects.item(&parent);
            let mut value = Vec::with_capacity(inputs.len());
            for input in inputs {
                let owner = match &input.owner {
                    Some(owner) => checked_owner(meetings, owner)?,
                    None => items::inherited_owner(tx, &parent)?,
                };
                let (project_id, milestone_id) = match &input.project_id {
                    Some(project_id) => (Some(project_id.as_str()), input.milestone_id.as_deref()),
                    None => (
                        parent.project_id.as_deref(),
                        input
                            .milestone_id
                            .as_deref()
                            .or(parent.milestone_id.as_deref()),
                    ),
                };
                let item = items::insert(
                    tx,
                    &NewItem {
                        title: &input.title,
                        details: input.details.as_deref(),
                        status: input.status.unwrap_or(WorkStatus::NotStarted),
                        priority: input.priority.unwrap_or(parent.priority),
                        project_id,
                        milestone_id,
                        owner: &owner,
                        due_at_ms: input.due_at_ms,
                        label_ids: input.label_ids.as_deref().unwrap_or_default(),
                        source_loop_id: None,
                        recurrence: input.recurrence.as_deref(),
                    },
                    change.actor,
                    change.at_ms,
                )?;
                let changed = items::apply(
                    tx,
                    &item.id,
                    &WorkPatch {
                        parent_id: Some(Some(parent.id.clone())),
                        ..WorkPatch::default()
                    },
                    WorkActivityKind::Status,
                    change.actor,
                    change.at_ms,
                )?;
                effects.item(&changed.after);
                value.push(changed.after);
            }
            Ok(Done { value, effects })
        },
    )
}

/// [`work_subtask_create`] made by `actor`.
pub(crate) async fn subtask_create_as(
    app: &AppHandle,
    actor: WorkActor,
    operation_id: &str,
    parent_id: &str,
    inputs: &[WorkItemInput],
) -> Result<Vec<WorkItem>, String> {
    let change = Change::now(operation_id, actor);
    if inputs
        .iter()
        .any(|input| matches!(input.owner, Some(WorkOwner::Person { .. })))
    {
        run_with_meetings(app, |history, meetings| {
            create_under(history, meetings, change, parent_id, inputs)
        })
        .await
    } else {
        run_history(app, |history| {
            create_under(history, None, change, parent_id, inputs)
        })
    }
}

#[tauri::command]
#[specta::specta]
pub async fn work_subtask_create(
    app: AppHandle,
    operation_id: String,
    parent_id: String,
    inputs: Vec<WorkItemInput>,
) -> Result<Vec<WorkItem>, String> {
    subtask_create_as(&app, WorkActor::Me, &operation_id, &parent_id, &inputs).await
}

/// [`work_copy`] made by `actor`, leaving out the sub-tasks in `hidden`.
pub(crate) fn copy_as(
    app: &AppHandle,
    actor: WorkActor,
    operation_id: &str,
    id: &str,
    with_subtasks: bool,
    hidden: &HashSet<String>,
) -> Result<Vec<WorkItem>, String> {
    let change = Change::now(operation_id, actor);
    run_history(app, |history| {
        store::mutate(
            history,
            change.operation_id,
            "work_copy",
            &(id, with_subtasks),
            change.at_ms,
            |tx| {
                let value = items::copy(tx, id, with_subtasks, hidden, change.actor, change.at_ms)?;
                let mut effects = Effects::default();
                for copy in &value {
                    effects.item(copy);
                }
                Ok(Done { value, effects })
            },
        )
    })
}

/// Copies a task beside it with its fields; `with_subtasks` brings its
/// sub-tasks too. The copy comes first in the answer.
#[tauri::command(async)]
#[specta::specta]
pub fn work_copy(
    app: AppHandle,
    operation_id: String,
    id: String,
    with_subtasks: bool,
) -> Result<Vec<WorkItem>, String> {
    copy_as(
        &app,
        WorkActor::Me,
        &operation_id,
        &id,
        with_subtasks,
        &HashSet::new(),
    )
}

/// Puts a task under another, or with `None` makes it a task of its own,
/// whatever revision it is at.
#[tauri::command(async)]
#[specta::specta]
pub fn work_set_parent(
    app: AppHandle,
    operation_id: String,
    id: String,
    parent_id: Option<String>,
) -> Result<WorkItem, String> {
    let change = Change::now(&operation_id, WorkActor::Me);
    run_history(&app, |history| {
        store::mutate(
            history,
            change.operation_id,
            "work_set_parent",
            &(&id, &parent_id),
            change.at_ms,
            |tx| {
                let changed = items::apply(
                    tx,
                    &store::uuid(&id)?,
                    &WorkPatch {
                        parent_id: Some(parent_id.clone()),
                        ..WorkPatch::default()
                    },
                    WorkActivityKind::Status,
                    change.actor,
                    change.at_ms,
                )?;
                let mut effects = Effects::default();
                effects.changed(&changed);
                Ok(Done {
                    value: changed.after,
                    effects,
                })
            },
        )
    })
}

/// One comment change made by `author`, telling the windows that show what
/// it is on.
fn comment_change(
    app: &AppHandle,
    operation_id: &str,
    command: &str,
    request: &impl Serialize,
    write: impl FnOnce(&Connection, i64) -> StorageResult<WorkComment>,
) -> Result<WorkComment, String> {
    let at_ms = now_ms();
    run_history(app, |history| {
        store::mutate(history, operation_id, command, request, at_ms, |tx| {
            let value = write(tx, at_ms)?;
            use WorkDomain::*;
            let mut effects = Effects::only(&[Inbox]);
            match value.subject {
                WorkCommentSubject::Task => {
                    effects.items.push(value.item_id.clone());
                    effects.targets(&[Details]);
                }
                WorkCommentSubject::Project => effects.projects.push(value.item_id.clone()),
                WorkCommentSubject::Milestone => effects
                    .projects
                    .push(store::milestone(tx, &value.item_id)?.project_id),
                WorkCommentSubject::Update => {
                    if let Ok(update) = super::updates::update(tx, &value.item_id) {
                        effects.projects.push(update.project_id);
                    }
                }
                WorkCommentSubject::Meeting | WorkCommentSubject::Note => {}
                WorkCommentSubject::Initiative => effects.targets(&[Comments]),
            }
            if !effects.projects.is_empty() {
                effects.planning = Some(vec![PlanningDomain::Comments]);
            }
            Ok(Done { effects, value })
        })
    })
}

/// [`work_comment_add`] written by `author` on `subject`'s `subject_id`.
pub(crate) fn comment_add_as(
    app: &AppHandle,
    author: comments::Author<'_>,
    operation_id: &str,
    subject: WorkCommentSubject,
    subject_id: &str,
    body: &str,
    reply_to: Option<&str>,
) -> Result<WorkComment, String> {
    let user_name = app
        .try_state::<Arc<MeetingSessionManager>>()
        .and_then(|meetings| meetings.user_name());
    let actor = author.actor;
    let written = comment_change(
        app,
        operation_id,
        "work_comment_add",
        &(
            subject_id,
            body,
            reply_to,
            author.actor,
            author.agent,
            subject,
        ),
        |tx, at_ms| {
            let comment = comments::add(tx, subject, subject_id, reply_to, author, body, at_ms)?;
            if subject == WorkCommentSubject::Task
                && inbox::mentions_user(body, user_name.as_deref())
            {
                inbox::mentioned(tx, &comment.item_id, &comment.id, actor, at_ms)?;
            }
            Ok(comment)
        },
    );
    if let Ok(comment) = &written {
        if matches!(actor, WorkActor::Me) && inbox::mentions_sona(body) {
            answer_mention(app.clone(), comment.clone(), body.to_owned());
        }
    }
    written
}

/// Sona answers a comment from the user that mentions `@Sona`, as a reply
/// in its thread. The turn gets no tools, so it answers in words only; a
/// task's title and details go with the comment. When no answer comes, the
/// reply says so instead of leaving the mention unanswered.
fn answer_mention(app: AppHandle, mention: WorkComment, body: String) {
    tauri::async_runtime::spawn(async move {
        let task = (mention.subject == WorkCommentSubject::Task)
            .then(|| {
                super::history(&app.state::<Arc<HistoryManager>>(), |conn| {
                    items::item(conn, &mention.item_id)
                })
                .ok()
            })
            .flatten();
        let about = match &task {
            Some(task) => format!(
                "the task S-{} \"{}\"{}",
                task.number,
                task.title,
                task.details
                    .as_deref()
                    .map(|details| format!(", whose details are:\n{details}\n"))
                    .unwrap_or_default()
            ),
            None => format!("a {}", mention.subject.as_str()),
        };
        let message = format!(
            "The user wrote this comment on {about}:\n\n{body}\n\nAnswer it briefly, as Sona."
        );
        let turn = crate::agent_panel::run_loop_turn(
            &app,
            &message,
            &[],
            None,
            std::time::Duration::from_secs(300),
        )
        .await;
        let reply = turn
            .answer
            .inspect_err(|error| log::warn!("Sona could not answer a comment mention: {error:?}"))
            .ok()
            .filter(|reply| !reply.trim().is_empty())
            .unwrap_or_else(|| {
                "I couldn't answer this just now. Talk to Sona needs to be set up and reachable."
                    .to_owned()
            });
        let author = comments::Author {
            actor: WorkActor::Sona,
            agent: None,
        };
        let operation_id = uuid::Uuid::new_v4().to_string();
        if let Err(error) = comment_add_as(
            &app,
            author,
            &operation_id,
            mention.subject,
            &mention.item_id,
            &reply,
            Some(mention.id.as_str()),
        ) {
            log::warn!("Sona's comment reply could not be saved: {error}");
        }
    });
}

/// [`work_comment_edit`] made by `author`.
pub(crate) fn comment_edit_as(
    app: &AppHandle,
    author: comments::Author<'_>,
    operation_id: &str,
    id: &str,
    body: &str,
) -> Result<WorkComment, String> {
    comment_change(
        app,
        operation_id,
        "work_comment_edit",
        &(id, body, author.actor, author.agent),
        |tx, at_ms| comments::edit(tx, id, author, body, at_ms),
    )
}

/// [`work_comment_delete`] made by `author`.
pub(crate) fn comment_delete_as(
    app: &AppHandle,
    author: comments::Author<'_>,
    operation_id: &str,
    id: &str,
) -> Result<WorkComment, String> {
    comment_change(
        app,
        operation_id,
        "work_comment_delete",
        &(id, author.actor, author.agent),
        |tx, at_ms| comments::delete(tx, id, author, at_ms),
    )
}

/// [`work_comment_resolve`] made by `actor`.
pub(crate) fn comment_resolve_as(
    app: &AppHandle,
    actor: WorkActor,
    operation_id: &str,
    id: &str,
    resolved: bool,
) -> Result<WorkComment, String> {
    comment_change(
        app,
        operation_id,
        "work_comment_resolve",
        &(id, resolved, actor),
        |tx, at_ms| comments::resolve(tx, id, resolved, at_ms),
    )
}

const ME: comments::Author<'static> = comments::Author {
    actor: WorkActor::Me,
    agent: None,
};

/// The threads on a task, or with `subject` on a project, a milestone, a
/// meeting or a note.
#[tauri::command]
#[specta::specta]
pub async fn work_comments(
    history_state: State<'_, Arc<HistoryManager>>,
    meetings: State<'_, Arc<MeetingSessionManager>>,
    item_id: String,
    subject: Option<WorkCommentSubject>,
    limit: Option<u32>,
    cursor: Option<String>,
) -> Result<WorkCommentPage, String> {
    let subject = subject.unwrap_or(WorkCommentSubject::Task);
    let limit = limit.map_or(comments::PAGE, |limit| {
        usize::try_from(limit).map_or(comments::MAX_PAGE, |limit| {
            limit.clamp(1, comments::MAX_PAGE)
        })
    });
    let kept_local =
        subject == WorkCommentSubject::Meeting && meeting_kept_here(&meetings, &item_id).await;
    let page = super::history(&history_state, |history| {
        comments::page(history, subject, &item_id, limit, cursor.as_deref())
    })?;
    Ok(if kept_local {
        comments::kept_local(page)
    } else {
        page
    })
}

/// Whether the meeting `meeting_id` is kept on this Mac. A store that
/// cannot say counts as kept; an id that names no meeting does not.
async fn meeting_kept_here(meetings: &MeetingSessionManager, meeting_id: &str) -> bool {
    let Ok(uuid) = uuid::Uuid::parse_str(meeting_id) else {
        return false;
    };
    let Ok(store) = meetings.store().await else {
        return true;
    };
    crate::query::KeptLocal::read(&store)
        .map_or(true, |kept| kept.hides(MeetingSessionId::from_uuid(uuid)))
}

/// A comment on a task, or with `subject` on a project, a milestone, a
/// meeting or a note.
#[tauri::command(async)]
#[specta::specta]
pub fn work_comment_add(
    app: AppHandle,
    operation_id: String,
    item_id: String,
    subject: Option<WorkCommentSubject>,
    body: String,
    reply_to: Option<String>,
) -> Result<WorkComment, String> {
    comment_add_as(
        &app,
        ME,
        &operation_id,
        subject.unwrap_or(WorkCommentSubject::Task),
        &item_id,
        &body,
        reply_to.as_deref(),
    )
}

#[tauri::command(async)]
#[specta::specta]
pub fn work_comment_edit(
    app: AppHandle,
    operation_id: String,
    id: String,
    body: String,
) -> Result<WorkComment, String> {
    comment_edit_as(&app, ME, &operation_id, &id, &body)
}

#[tauri::command(async)]
#[specta::specta]
pub fn work_comment_delete(
    app: AppHandle,
    operation_id: String,
    id: String,
) -> Result<WorkComment, String> {
    comment_delete_as(&app, ME, &operation_id, &id)
}

#[tauri::command(async)]
#[specta::specta]
pub fn work_comment_resolve(
    app: AppHandle,
    operation_id: String,
    id: String,
    resolved: bool,
) -> Result<WorkComment, String> {
    comment_resolve_as(&app, WorkActor::Me, &operation_id, &id, resolved)
}

/// Where attached files are kept: `<root>/<task id>/<id>-<name>`.
pub(crate) fn attachment_root(app: &AppHandle) -> Result<PathBuf, String> {
    crate::portable::app_data_dir(app)
        .map(|dir| dir.join("task-attachments"))
        .map_err(|_| "Sona's data folder could not be found.".to_owned())
}

/// What a file attachment comes from: a file on disk, or pasted bytes and
/// the name they came with.
pub(crate) enum AttachSource<'a> {
    Path(&'a Path),
    Bytes { data: &'a [u8], name: &'a str },
}

/// One attachment change made by `author`, telling the task's windows.
fn attachment_change(
    app: &AppHandle,
    root: &Path,
    operation_id: &str,
    command: &str,
    request: &impl Serialize,
    write: impl FnOnce(&Connection, &Path, i64) -> StorageResult<WorkAttachment>,
) -> Result<WorkAttachment, String> {
    let at_ms = now_ms();
    run_history(app, |history| {
        store::mutate(history, operation_id, command, request, at_ms, |tx| {
            let value = write(tx, root, at_ms)?;
            Ok(Done {
                effects: Effects {
                    items: vec![value.item_id.clone()],
                    ..Effects::only(&[WorkDomain::Board, WorkDomain::Details])
                },
                value,
            })
        })
    })
}

/// [`work_attachment_attach_file`] made by `author`. The same bytes on the
/// same task answer the attachment already there; the file moves in once
/// the attachment is saved.
pub(crate) fn attach_file_as(
    app: &AppHandle,
    author: comments::Author<'_>,
    operation_id: &str,
    item_id: &str,
    source: AttachSource<'_>,
    naming: attachments::Naming<'_>,
) -> Result<WorkAttachment, String> {
    let root = attachment_root(app)?;
    let staged = match source {
        AttachSource::Path(path) => attachments::stage_file(&root, path),
        AttachSource::Bytes { data, name } => attachments::stage_bytes(&root, data, name),
    }
    .map_err(super::failure)?;
    let attached = attachment_change(
        app,
        &root,
        operation_id,
        "work_attachment_attach_file",
        &(
            item_id,
            staged.sha256(),
            staged.name(),
            naming,
            author.actor,
            author.agent,
        ),
        |tx, root, at_ms| {
            attachments::attach_file(tx, root, item_id, &staged, naming, author, at_ms)
        },
    )?;
    super::history(&app.state::<Arc<HistoryManager>>(), |history| {
        attachments::place(history, &staged, &attached)
    })?;
    Ok(attached)
}

/// [`work_attachment_attach_link`] made by `author`.
pub(crate) fn attach_link_as(
    app: &AppHandle,
    author: comments::Author<'_>,
    operation_id: &str,
    item_id: &str,
    url: &str,
    naming: attachments::Naming<'_>,
) -> Result<WorkAttachment, String> {
    let root = attachment_root(app)?;
    attachment_change(
        app,
        &root,
        operation_id,
        "work_attachment_attach_link",
        &(item_id, url, naming, author.actor, author.agent),
        |tx, root, at_ms| attachments::attach_link(tx, root, item_id, url, naming, author, at_ms),
    )
}

/// [`work_attachment_detach`] made by `author`, refused as not found when
/// the attachment is on another task than `on_task`; the file goes once the
/// row is gone.
pub(crate) fn detach_as(
    app: &AppHandle,
    author: comments::Author<'_>,
    operation_id: &str,
    id: &str,
    on_task: Option<&str>,
) -> Result<WorkAttachment, String> {
    let root = attachment_root(app)?;
    let removed = attachment_change(
        app,
        &root,
        operation_id,
        "work_attachment_detach",
        &(id, on_task, author.actor, author.agent),
        |tx, root, at_ms| attachments::detach(tx, root, id, on_task, author, at_ms),
    )?;
    attachments::remove_file(&removed);
    Ok(removed)
}

/// [`work_attachment_rename`] made by `author`.
pub(crate) fn rename_attachment_as(
    app: &AppHandle,
    author: comments::Author<'_>,
    operation_id: &str,
    id: &str,
    title: &str,
) -> Result<WorkAttachment, String> {
    let root = attachment_root(app)?;
    attachment_change(
        app,
        &root,
        operation_id,
        "work_attachment_rename",
        &(id, title, author.actor, author.agent),
        |tx, root, _| attachments::rename(tx, root, id, title, author),
    )
}

/// A task's attachments, oldest first.
pub(crate) fn attachments_of(
    app: &AppHandle,
    item_id: &str,
) -> Result<Vec<WorkAttachment>, String> {
    let root = attachment_root(app)?;
    super::history(&app.state::<Arc<HistoryManager>>(), |history| {
        attachments::list(history, &root, item_id)
    })
}

/// Attaches the file at `file.path`, or pasted `file.data` (base64) named
/// `file.file_name`; with `comment_id`, to that comment on the task.
#[tauri::command(async)]
#[specta::specta]
pub fn work_attachment_attach_file(
    app: AppHandle,
    operation_id: String,
    item_id: String,
    file: WorkAttachmentFile,
    title: Option<String>,
    subtitle: Option<String>,
    comment_id: Option<String>,
) -> Result<WorkAttachment, String> {
    use base64::Engine as _;
    let bytes;
    let source = match (&file.path, &file.data, &file.file_name) {
        (Some(path), None, _) => AttachSource::Path(Path::new(path)),
        (None, Some(data), Some(name)) => {
            bytes = base64::engine::general_purpose::STANDARD
                .decode(data)
                .map_err(|_| "The pasted file could not be read.".to_owned())?;
            AttachSource::Bytes { data: &bytes, name }
        }
        _ => return Err("Attach a file by its path, or pasted data with its name.".to_owned()),
    };
    attach_file_as(
        &app,
        ME,
        &operation_id,
        &item_id,
        source,
        attachments::Naming {
            title: title.as_deref(),
            subtitle: subtitle.as_deref(),
            metadata: None,
            comment_id: comment_id.as_deref(),
        },
    )
}

#[tauri::command(async)]
#[specta::specta]
pub fn work_attachment_attach_link(
    app: AppHandle,
    operation_id: String,
    item_id: String,
    url: String,
    title: Option<String>,
    subtitle: Option<String>,
) -> Result<WorkAttachment, String> {
    attach_link_as(
        &app,
        ME,
        &operation_id,
        &item_id,
        &url,
        attachments::Naming {
            title: title.as_deref(),
            subtitle: subtitle.as_deref(),
            metadata: None,
            comment_id: None,
        },
    )
}

#[tauri::command(async)]
#[specta::specta]
pub fn work_attachment_detach(
    app: AppHandle,
    operation_id: String,
    id: String,
) -> Result<WorkAttachment, String> {
    detach_as(&app, ME, &operation_id, &id, None)
}

#[tauri::command(async)]
#[specta::specta]
pub fn work_attachment_rename(
    app: AppHandle,
    operation_id: String,
    id: String,
    title: String,
) -> Result<WorkAttachment, String> {
    rename_attachment_as(&app, ME, &operation_id, &id, &title)
}

/// Puts `metadata` in place of the attachment's key-value facts; none
/// clears them.
#[tauri::command(async)]
#[specta::specta]
pub fn work_attachment_metadata_set(
    app: AppHandle,
    operation_id: String,
    id: String,
    metadata: BTreeMap<String, String>,
) -> Result<WorkAttachment, String> {
    let root = attachment_root(&app)?;
    attachment_change(
        &app,
        &root,
        &operation_id,
        "work_attachment_metadata_set",
        &(&id, &metadata),
        |tx, root, _| attachments::set_metadata(tx, root, &id, &metadata, ME),
    )
}

fn update(
    history: &mut Connection,
    meetings: Option<&Connection>,
    change: Change<'_>,
    id: &str,
    expected_revision: i64,
    patch: &WorkPatch,
) -> StorageResult<Done<WorkItem>> {
    store::mutate(
        history,
        change.operation_id,
        "work_update",
        &(id, expected_revision, patch),
        change.at_ms,
        |tx| {
            let id = store::uuid(id)?;
            if items::item(tx, &id)?.revision != expected_revision {
                return Err(Refusal::StaleRevision.into());
            }
            let mut effects = Effects::default();
            let value = edit(tx, meetings, change, &id, patch, &mut effects)?;
            Ok(Done { value, effects })
        },
    )
}

/// [`work_update`] made by `actor`.
pub(crate) async fn update_as(
    app: &AppHandle,
    actor: WorkActor,
    operation_id: &str,
    id: &str,
    expected_revision: i64,
    patch: &WorkPatch,
) -> Result<WorkItem, String> {
    let change = Change::now(operation_id, actor);
    run_with_meetings(app, |history, meetings| {
        update(history, meetings, change, id, expected_revision, patch)
    })
    .await
}

#[tauri::command]
#[specta::specta]
pub async fn work_update(
    app: AppHandle,
    operation_id: String,
    id: String,
    expected_revision: i64,
    patch: WorkPatch,
) -> Result<WorkItem, String> {
    update_as(
        &app,
        WorkActor::Me,
        &operation_id,
        &id,
        expected_revision,
        &patch,
    )
    .await
}

/// One patch to many items: every item takes it, or none does.
fn bulk_update(
    history: &mut Connection,
    meetings: Option<&Connection>,
    change: Change<'_>,
    ids: &[String],
    patch: &WorkPatch,
) -> StorageResult<Done<Vec<WorkItem>>> {
    store::mutate(
        history,
        change.operation_id,
        "work_bulk_update",
        &(ids, patch),
        change.at_ms,
        |tx| {
            let mut effects = Effects::default();
            let mut value = Vec::new();
            for id in unique(ids)? {
                value.push(edit(tx, meetings, change, &id, patch, &mut effects)?);
            }
            Ok(Done { value, effects })
        },
    )
}

/// [`work_bulk_update`] made by `actor`.
pub(crate) async fn bulk_update_as(
    app: &AppHandle,
    actor: WorkActor,
    operation_id: &str,
    ids: &[String],
    patch: &WorkPatch,
) -> Result<Vec<WorkItem>, String> {
    let change = Change::now(operation_id, actor);
    run_with_meetings(app, |history, meetings| {
        bulk_update(history, meetings, change, ids, patch)
    })
    .await
}

#[tauri::command]
#[specta::specta]
pub async fn work_bulk_update(
    app: AppHandle,
    operation_id: String,
    ids: Vec<String>,
    patch: WorkPatch,
) -> Result<Vec<WorkItem>, String> {
    bulk_update_as(&app, WorkActor::Me, &operation_id, &ids, &patch).await
}

fn set_archived(
    history: &mut Connection,
    change: Change<'_>,
    ids: &[String],
    archived: bool,
) -> StorageResult<Done<Vec<WorkItem>>> {
    let command = if archived {
        "work_archive"
    } else {
        "work_restore"
    };
    store::mutate(
        history,
        change.operation_id,
        command,
        &ids,
        change.at_ms,
        |tx| {
            let mut effects = Effects::default();
            let mut value = Vec::new();
            for id in unique(ids)? {
                let changed = items::set_archived(tx, &id, archived, change.actor, change.at_ms)?;
                effects.changed(&changed);
                value.push(changed.after);
            }
            Ok(Done { value, effects })
        },
    )
}

/// [`work_archive`], or [`work_restore`] when `archived` is false, made by
/// `actor`.
pub(crate) fn set_archived_as(
    app: &AppHandle,
    actor: WorkActor,
    operation_id: &str,
    ids: &[String],
    archived: bool,
) -> Result<Vec<WorkItem>, String> {
    let change = Change::now(operation_id, actor);
    run_history(app, |history| set_archived(history, change, ids, archived))
}

#[tauri::command(async)]
#[specta::specta]
pub fn work_archive(
    app: AppHandle,
    operation_id: String,
    ids: Vec<String>,
) -> Result<Vec<WorkItem>, String> {
    set_archived_as(&app, WorkActor::Me, &operation_id, &ids, true)
}

#[tauri::command(async)]
#[specta::specta]
pub fn work_restore(
    app: AppHandle,
    operation_id: String,
    ids: Vec<String>,
) -> Result<Vec<WorkItem>, String> {
    set_archived_as(&app, WorkActor::Me, &operation_id, &ids, false)
}

/// Moves tasks in the manual order: to the top, to the bottom, or beside
/// another task. Returns every task whose place changed.
#[tauri::command(async)]
#[specta::specta]
pub fn work_move(
    app: AppHandle,
    operation_id: String,
    ids: Vec<String>,
    place: WorkPlace,
) -> Result<Vec<WorkItem>, String> {
    move_tasks(&app, &operation_id, &ids, &place)
}

pub(crate) fn move_tasks(
    app: &AppHandle,
    operation_id: &str,
    ids: &[String],
    place: &WorkPlace,
) -> Result<Vec<WorkItem>, String> {
    let now = now_ms();
    run_history(app, |history| {
        store::mutate(
            history,
            operation_id,
            "work_move",
            &(ids, place),
            now,
            |tx| {
                let mut effects = Effects::default();
                let mut value = Vec::new();
                for changed in items::place_manually(tx, &unique(ids)?, place)? {
                    effects.changed(&changed);
                    value.push(changed.after);
                }
                Ok(Done { value, effects })
            },
        )
    })
}

fn accept(
    history: &mut Connection,
    meetings: Option<&Connection>,
    user_name: Option<&str>,
    change: Change<'_>,
    ids: &[String],
    apply_suggestions: bool,
) -> StorageResult<Done<Vec<WorkItem>>> {
    store::mutate(
        history,
        change.operation_id,
        "work_triage_accept",
        &(ids, apply_suggestions),
        change.at_ms,
        |tx| {
            let mut reader = MeetingReader::new(meetings, user_name);
            let mut effects = Effects::default();
            let mut value = Vec::new();
            for id in unique(ids)? {
                let item = items::item(tx, &id)?;
                let patch = sync::acceptance(tx, &mut reader, &item, apply_suggestions, None)?;
                let (after, moved) =
                    sync::accept(tx, meetings, &item, &patch, change.actor, change.at_ms)?;
                effects.item(&item);
                effects.item(&after);
                effects.loops.extend(moved);
                value.push(after);
            }
            Ok(Done { value, effects })
        },
    )
}

/// [`work_triage_accept`] made by `actor`.
pub(crate) async fn triage_accept_as(
    app: &AppHandle,
    actor: WorkActor,
    operation_id: &str,
    ids: &[String],
    apply_suggestions: bool,
) -> Result<Vec<WorkItem>, String> {
    let change = Change::now(operation_id, actor);
    let user_name = app.state::<Arc<MeetingSessionManager>>().user_name();
    run_with_meetings(app, |history, meetings| {
        accept(
            history,
            meetings,
            user_name.as_deref(),
            change,
            ids,
            apply_suggestions,
        )
    })
    .await
}

#[tauri::command]
#[specta::specta]
pub async fn work_triage_accept(
    app: AppHandle,
    operation_id: String,
    ids: Vec<String>,
    apply_suggestions: bool,
) -> Result<Vec<WorkItem>, String> {
    triage_accept_as(&app, WorkActor::Me, &operation_id, &ids, apply_suggestions).await
}

fn decline(
    history: &mut Connection,
    meetings: Option<&Connection>,
    change: Change<'_>,
    ids: &[String],
    reason: Option<&str>,
) -> StorageResult<Done<Vec<WorkItem>>> {
    store::mutate(
        history,
        change.operation_id,
        "work_triage_decline",
        &(ids, reason),
        change.at_ms,
        |tx| {
            let mut effects = Effects::default();
            let mut value = Vec::new();
            for id in unique(ids)? {
                let item = items::item(tx, &id)?;
                let (after, moved) =
                    sync::decline(tx, meetings, &item, reason, change.actor, change.at_ms)?;
                effects.item(&after);
                effects.loops.extend(moved);
                value.push(after);
            }
            Ok(Done { value, effects })
        },
    )
}

/// [`work_triage_decline`] made by `actor`.
pub(crate) async fn triage_decline_as(
    app: &AppHandle,
    actor: WorkActor,
    operation_id: &str,
    ids: &[String],
    reason: Option<&str>,
) -> Result<Vec<WorkItem>, String> {
    let change = Change::now(operation_id, actor);
    run_with_meetings(app, |history, meetings| {
        decline(history, meetings, change, ids, reason)
    })
    .await
}

/// A decision the paired phone sent about this Mac's work.
pub(crate) enum PhoneDecision<'a> {
    /// Done, if the task is still at the revision the phone saw.
    Done {
        task: &'a str,
        revision: i64,
    },
    Accept {
        task: &'a str,
    },
    Decline {
        task: &'a str,
    },
    Mark {
        notices: &'a [String],
        how: inbox::Mark,
    },
    /// Only to the question asked at `asked_at_ms`, while it is still open.
    Answer {
        session: &'a str,
        asked_at_ms: i64,
        body: Option<&'a str>,
        value: Option<&'a str>,
    },
}

/// Makes one phone decision as the user would in the app, under the
/// change's operation id, so the same decision twice changes nothing. The
/// planner refusing it (the task moved on, the question was answered) is a
/// value; any other error is storage trouble, for the caller to retry.
fn decide(
    history: &mut Connection,
    meetings: Option<&Connection>,
    user_name: Option<&str>,
    change: Change<'_>,
    decision: &PhoneDecision<'_>,
) -> StorageResult<Done<Result<(), Refusal>>> {
    let made = match *decision {
        PhoneDecision::Done { task, revision } => {
            let patch = WorkPatch {
                status: Some(WorkStatus::Done),
                ..WorkPatch::default()
            };
            update(history, meetings, change, task, revision, &patch).map(|done| done.effects)
        }
        PhoneDecision::Accept { task } => accept(
            history,
            meetings,
            user_name,
            change,
            &[task.to_owned()],
            true,
        )
        .map(|done| done.effects),
        PhoneDecision::Decline { task } => {
            decline(history, meetings, change, &[task.to_owned()], None).map(|done| done.effects)
        }
        PhoneDecision::Mark { notices, how } => {
            inbox::marked(history, change, notices, how).map(|done| done.effects)
        }
        PhoneDecision::Answer {
            session,
            asked_at_ms,
            body,
            value,
        } => sessions::replied(history, change, session, asked_at_ms, body, value)
            .map(|done| done.effects),
    };
    match made {
        Ok(effects) => Ok(Done {
            value: Ok(()),
            effects,
        }),
        Err(error) => match error.downcast_ref::<Refusal>() {
            Some(&refusal) => Ok(Done {
                value: Err(refusal),
                effects: Effects::default(),
            }),
            None => Err(error),
        },
    }
}

/// `Err` when the decision could not be made for now (the database was busy
/// or unreadable); `Ok(Err(_))` when the planner refused it for good.
pub(crate) async fn decide_as_me(
    app: &AppHandle,
    operation_id: &str,
    decision: &PhoneDecision<'_>,
) -> Result<Result<(), Refusal>, String> {
    let change = Change::now(operation_id, WorkActor::Me);
    let user_name = app.state::<Arc<MeetingSessionManager>>().user_name();
    run_with_meetings(app, |history, meetings| {
        decide(history, meetings, user_name.as_deref(), change, decision)
    })
    .await
}

#[tauri::command]
#[specta::specta]
pub async fn work_triage_decline(
    app: AppHandle,
    operation_id: String,
    ids: Vec<String>,
    reason: Option<String>,
) -> Result<Vec<WorkItem>, String> {
    triage_decline_as(&app, WorkActor::Me, &operation_id, &ids, reason.as_deref()).await
}

/// Folds `id` into `of_id`: its sources move to the item it repeats.
fn mark_duplicate(
    history: &mut Connection,
    meetings: Option<&Connection>,
    change: Change<'_>,
    id: &str,
    of_id: &str,
) -> StorageResult<Done<WorkItem>> {
    store::mutate(
        history,
        change.operation_id,
        "work_mark_duplicate",
        &(id, of_id),
        change.at_ms,
        |tx| {
            let id = store::uuid(id)?;
            let (root, changed) =
                items::mark_duplicate(tx, &id, &store::uuid(of_id)?, change.actor, change.at_ms)?;
            let mut effects = Effects::default();
            for changed in &changed {
                effects.changed(changed);
            }
            effects.item(&items::item(tx, &root)?);
            effects.loops.extend(sync::settle(
                tx,
                meetings,
                &root,
                change.actor,
                change.at_ms,
            )?);
            Ok(Done {
                value: items::item(tx, &id)?,
                effects,
            })
        },
    )
}

/// [`work_mark_duplicate`] made by `actor`.
pub(crate) async fn mark_duplicate_as(
    app: &AppHandle,
    actor: WorkActor,
    operation_id: &str,
    id: &str,
    of_id: &str,
) -> Result<WorkItem, String> {
    let change = Change::now(operation_id, actor);
    run_with_meetings(app, |history, meetings| {
        mark_duplicate(history, meetings, change, id, of_id)
    })
    .await
}

#[tauri::command]
#[specta::specta]
pub async fn work_mark_duplicate(
    app: AppHandle,
    operation_id: String,
    id: String,
    of_id: String,
) -> Result<WorkItem, String> {
    mark_duplicate_as(&app, WorkActor::Me, &operation_id, &id, &of_id).await
}

/// [`work_relation_add`] made by `actor`.
pub(crate) fn relation_add_as(
    app: &AppHandle,
    actor: WorkActor,
    operation_id: &str,
    from_id: &str,
    to_id: &str,
    kind: WorkRelationKind,
) -> Result<WorkRelation, String> {
    let change = Change::now(operation_id, actor);
    run_history(app, |history| {
        store::mutate(
            history,
            change.operation_id,
            "work_relation_add",
            &(from_id, to_id, kind),
            change.at_ms,
            |tx| {
                let relation =
                    items::add_relation(tx, from_id, to_id, kind, change.actor, change.at_ms)?;
                Ok(Done {
                    effects: Effects {
                        items: vec![relation.from_id.clone(), relation.to_id.clone()],
                        ..Effects::only(&[WorkDomain::Board, WorkDomain::Details])
                    },
                    value: relation,
                })
            },
        )
    })
}

#[tauri::command(async)]
#[specta::specta]
pub fn work_relation_add(
    app: AppHandle,
    operation_id: String,
    from_id: String,
    to_id: String,
    kind: WorkRelationKind,
) -> Result<WorkRelation, String> {
    relation_add_as(&app, WorkActor::Me, &operation_id, &from_id, &to_id, kind)
}

/// [`work_relation_remove`] made by `actor`.
pub(crate) fn relation_remove_as(
    app: &AppHandle,
    actor: WorkActor,
    operation_id: &str,
    id: &str,
) -> Result<(), String> {
    let change = Change::now(operation_id, actor);
    run_history(app, |history| {
        store::mutate(
            history,
            change.operation_id,
            "work_relation_remove",
            &id,
            change.at_ms,
            |tx| {
                let relation = items::remove_relation(tx, id, change.actor, change.at_ms)?;
                Ok(Done {
                    value: (),
                    effects: Effects {
                        items: vec![relation.from_id, relation.to_id],
                        ..Effects::only(&[WorkDomain::Board, WorkDomain::Details])
                    },
                })
            },
        )
    })
}

#[tauri::command(async)]
#[specta::specta]
pub fn work_relation_remove(
    app: AppHandle,
    operation_id: String,
    id: String,
) -> Result<(), String> {
    relation_remove_as(&app, WorkActor::Me, &operation_id, &id)
}

#[tauri::command(async)]
#[specta::specta]
pub fn work_labels(
    history_state: State<'_, Arc<HistoryManager>>,
) -> Result<Vec<WorkLabel>, String> {
    super::history(&history_state, |history| items::labels(history))
}

#[tauri::command(async)]
#[specta::specta]
pub fn work_label_save(
    app: AppHandle,
    operation_id: String,
    id: Option<String>,
    name: String,
    hue: f64,
    description: Option<String>,
) -> Result<WorkLabel, String> {
    let now = now_ms();
    run_history(&app, |history| {
        store::mutate(
            history,
            &operation_id,
            "work_label_save",
            &(&id, &name, hue, &description),
            now,
            |tx| {
                Ok(Done {
                    value: items::save_label(
                        tx,
                        id.as_deref(),
                        &name,
                        hue,
                        description.as_deref(),
                        now,
                    )?,
                    effects: Effects::only(&[WorkDomain::Board]),
                })
            },
        )
    })
}

#[tauri::command(async)]
#[specta::specta]
pub fn work_label_delete(app: AppHandle, operation_id: String, id: String) -> Result<(), String> {
    let now = now_ms();
    run_history(&app, |history| {
        store::mutate(
            history,
            &operation_id,
            "work_label_delete",
            &id,
            now,
            |tx| {
                Ok(Done {
                    effects: Effects {
                        items: items::delete_label(tx, &id)?,
                        planning: Some(vec![
                            PlanningDomain::Projects,
                            PlanningDomain::Details,
                            PlanningDomain::Initiatives,
                        ]),
                        ..Effects::only(&[WorkDomain::Board, WorkDomain::Details])
                    },
                    value: (),
                })
            },
        )
    })
}

/// Makes or changes a project as `author`; a status another moved on a
/// project the user follows reaches the inbox.
pub(crate) fn catalog_project_save(
    app: &AppHandle,
    author: comments::Author<'_>,
    operation_id: &str,
    id: Option<String>,
    edit: &catalog::ProjectEdit,
) -> Result<Project, String> {
    let now = now_ms();
    let project = run_history(app, |history| {
        store::mutate(
            history,
            operation_id,
            "catalog_project_save",
            &(&id, edit),
            now,
            |tx| {
                let before = id
                    .as_deref()
                    .map(|id| store::project(tx, &store::uuid(id)?))
                    .transpose()?;
                let project = catalog::save_project(tx, id.as_deref(), edit, now)?;
                if let Some(before) = before {
                    follows::project_status_changed(
                        tx,
                        &project.id,
                        author,
                        before.status,
                        project.status,
                        now,
                    )?;
                }
                Ok(Done {
                    effects: Effects {
                        projects: vec![project.id.clone()],
                        planning: Some(vec![
                            PlanningDomain::Projects,
                            PlanningDomain::Details,
                            PlanningDomain::History,
                            PlanningDomain::Calendar,
                            PlanningDomain::WorkChoices,
                            PlanningDomain::Inbox,
                            PlanningDomain::Trashed,
                        ]),
                        ..Effects::default()
                    },
                    value: project,
                })
            },
        )
    })?;
    Ok(project)
}

pub(crate) fn catalog_milestone_save(
    app: &AppHandle,
    operation_id: &str,
    project_id: &str,
    id: Option<String>,
    edit: &catalog::MilestoneEdit,
) -> Result<Milestone, String> {
    let now = now_ms();
    run_history(app, |history| {
        store::mutate(
            history,
            operation_id,
            "catalog_milestone_save",
            &(project_id, &id, edit),
            now,
            |tx| {
                let milestone = catalog::save_milestone(tx, project_id, id.as_deref(), edit, now)?;
                Ok(Done {
                    effects: Effects {
                        projects: vec![milestone.project_id.clone()],
                        planning: Some(vec![
                            PlanningDomain::Projects,
                            PlanningDomain::Details,
                            PlanningDomain::History,
                            PlanningDomain::Calendar,
                        ]),
                        ..Effects::default()
                    },
                    value: milestone,
                })
            },
        )
    })
}

pub(crate) fn catalog_milestone_delete(
    app: &AppHandle,
    operation_id: &str,
    id: &str,
) -> Result<(), String> {
    let now = now_ms();
    run_history(app, |history| {
        store::mutate(
            history,
            operation_id,
            "catalog_milestone_delete",
            &id,
            now,
            |tx| {
                let milestone = store::milestone(tx, id)?;
                let items = catalog::delete_milestone(tx, id, now)?;
                Ok(Done {
                    effects: Effects {
                        items,
                        projects: vec![milestone.project_id],
                        planning: Some(vec![
                            PlanningDomain::Projects,
                            PlanningDomain::Details,
                            PlanningDomain::History,
                            PlanningDomain::Calendar,
                            PlanningDomain::Comments,
                        ]),
                        ..Effects::only(&[WorkDomain::Board, WorkDomain::Details])
                    },
                    value: (),
                })
            },
        )
    })
}

pub(crate) fn catalog_status_name_save(
    app: &AppHandle,
    operation_id: &str,
    id: Option<String>,
    category: crate::planning::types::ProjectStatus,
    name: &str,
    appearance: &super::types::ProjectStatusAppearanceEdit,
) -> Result<crate::planning::types::ProjectStatusName, String> {
    #[derive(Serialize)]
    #[serde(untagged)]
    enum Request<'a> {
        Original(&'a Option<String>, super::types::ProjectStatus, &'a str),
        WithAppearance(
            &'a Option<String>,
            super::types::ProjectStatus,
            &'a str,
            &'a super::types::ProjectStatusAppearanceEdit,
        ),
    }
    let request = if appearance.is_empty() {
        Request::Original(&id, category, name)
    } else {
        Request::WithAppearance(&id, category, name, appearance)
    };
    let now = now_ms();
    run_history(app, |history| {
        store::mutate(
            history,
            operation_id,
            "catalog_status_name_save",
            &request,
            now,
            |tx| {
                let (saved, projects) =
                    catalog::save_status_name(tx, id.as_deref(), category, name, appearance, now)?;
                Ok(Done {
                    effects: Effects {
                        projects,
                        planning: Some(vec![
                            PlanningDomain::StatusNames,
                            PlanningDomain::Projects,
                            PlanningDomain::Details,
                            PlanningDomain::History,
                            PlanningDomain::Calendar,
                            PlanningDomain::WorkChoices,
                        ]),
                        ..Effects::default()
                    },
                    value: saved,
                })
            },
        )
    })
}

const STATUS_APPEARANCE_CLI_SAVE: &str = "catalog_status_appearance_cli_save";

pub(crate) fn has_status_appearance_cli_receipt(
    history: &HistoryManager,
    operation_id: &str,
) -> Result<bool, String> {
    super::history(history, |conn| {
        Ok(conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM planning_operations WHERE operation_id = ?1 AND command = ?2)",
            [operation_id, STATUS_APPEARANCE_CLI_SAVE],
            |row| row.get(0),
        )?)
    })
}

/// A status saved with its colour or description from outside the app. `write` returns
/// what it saved and the projects whose status moved, and every window hears about them,
/// as a save in the app tells them.
pub(crate) fn catalog_status_appearance_cli_save<T: serde::de::DeserializeOwned + Serialize>(
    app: &AppHandle,
    operation_id: &str,
    request: &impl Serialize,
    write: impl FnOnce(&Connection, i64) -> StorageResult<(T, Vec<String>)>,
) -> StorageResult<T> {
    let now = now_ms();
    let (value, projects) = app.state::<Arc<HistoryManager>>().with_connection(|conn| {
        store::mutate(
            conn,
            operation_id,
            STATUS_APPEARANCE_CLI_SAVE,
            request,
            now,
            |tx| write(tx, now),
        )
    })?;
    tell(
        app,
        &Effects {
            projects,
            planning: Some(vec![
                PlanningDomain::StatusNames,
                PlanningDomain::Projects,
                PlanningDomain::Details,
                PlanningDomain::History,
                PlanningDomain::Calendar,
                PlanningDomain::WorkChoices,
            ]),
            ..Effects::default()
        },
    );
    Ok(value)
}

pub(crate) fn catalog_status_name_delete(
    app: &AppHandle,
    operation_id: &str,
    id: &str,
) -> Result<(), String> {
    let now = now_ms();
    run_history(app, |history| {
        store::mutate(
            history,
            operation_id,
            "catalog_status_name_delete",
            &id,
            now,
            |tx| {
                let projects = catalog::delete_status_name(tx, id, now)?;
                Ok(Done {
                    effects: Effects {
                        projects,
                        planning: Some(vec![
                            PlanningDomain::StatusNames,
                            PlanningDomain::Projects,
                            PlanningDomain::Details,
                            PlanningDomain::History,
                            PlanningDomain::Calendar,
                            PlanningDomain::WorkChoices,
                        ]),
                        ..Effects::default()
                    },
                    value: (),
                })
            },
        )
    })
}

pub(crate) fn catalog_milestone_to_project(
    app: &AppHandle,
    operation_id: &str,
    id: &str,
) -> Result<Project, String> {
    let now = now_ms();
    run_history(app, |history| {
        store::mutate(
            history,
            operation_id,
            "catalog_milestone_to_project",
            &id,
            now,
            |tx| {
                let parent = store::milestone(tx, &store::uuid(id)?)?.project_id;
                let (project, items) = catalog::milestone_to_project(tx, id, now)?;
                Ok(Done {
                    effects: Effects {
                        items,
                        projects: vec![parent, project.id.clone()],
                        planning: Some(vec![
                            PlanningDomain::Projects,
                            PlanningDomain::Details,
                            PlanningDomain::History,
                            PlanningDomain::Calendar,
                            PlanningDomain::WorkChoices,
                            PlanningDomain::Comments,
                        ]),
                        ..Effects::only(&[WorkDomain::Details])
                    },
                    value: project,
                })
            },
        )
    })
}

/// Makes `blocked_id` wait on `blocker_id`.
pub(crate) fn catalog_dependency_add(
    app: &AppHandle,
    operation_id: &str,
    blocker_id: &str,
    blocked_id: &str,
) -> Result<super::dependencies::ProjectDependency, String> {
    let now = now_ms();
    run_history(app, |history| {
        store::mutate(
            history,
            operation_id,
            "catalog_dependency_add",
            &(blocker_id, blocked_id),
            now,
            |tx| {
                let dependency = super::dependencies::add(tx, blocker_id, blocked_id, now)?;
                Ok(Done {
                    effects: Effects {
                        projects: vec![
                            dependency.blocker_id.clone(),
                            dependency.blocked_id.clone(),
                        ],
                        planning: Some(vec![PlanningDomain::Dependencies, PlanningDomain::History]),
                        ..Effects::default()
                    },
                    value: dependency,
                })
            },
        )
    })
}

pub(crate) fn catalog_dependency_remove(
    app: &AppHandle,
    operation_id: &str,
    id: &str,
) -> Result<super::dependencies::ProjectDependency, String> {
    let now = now_ms();
    run_history(app, |history| {
        store::mutate(
            history,
            operation_id,
            "catalog_dependency_remove",
            &id,
            now,
            |tx| {
                let dependency = super::dependencies::remove(tx, id)?;
                Ok(Done {
                    effects: Effects {
                        projects: vec![
                            dependency.blocker_id.clone(),
                            dependency.blocked_id.clone(),
                        ],
                        planning: Some(vec![PlanningDomain::Dependencies, PlanningDomain::History]),
                        ..Effects::default()
                    },
                    value: dependency,
                })
            },
        )
    })
}

pub(crate) fn catalog_person_repoint(
    app: &AppHandle,
    operation_id: &str,
    from: &str,
    to: &str,
) -> Result<(), String> {
    let now = now_ms();
    run_history(app, |history| {
        store::mutate(
            history,
            operation_id,
            "catalog_person_repoint",
            &(from, to),
            now,
            |tx| {
                let items = catalog::repoint_person(tx, from, to, now)?;
                Ok(Done {
                    effects: Effects {
                        items,
                        planning: Some(vec![
                            PlanningDomain::Projects,
                            PlanningDomain::Details,
                            PlanningDomain::Initiatives,
                            PlanningDomain::History,
                            PlanningDomain::Calendar,
                        ]),
                        ..Effects::only(&[WorkDomain::Board, WorkDomain::Details])
                    },
                    value: (),
                })
            },
        )
    })
}

#[tauri::command(async)]
#[specta::specta]
pub fn work_views(history_state: State<'_, Arc<HistoryManager>>) -> Result<Vec<WorkView>, String> {
    super::history(&history_state, |history| items::views(history))
}

#[tauri::command(async)]
#[specta::specta]
pub fn work_view_save(
    app: AppHandle,
    operation_id: String,
    id: Option<String>,
    view: WorkViewInput,
) -> Result<WorkView, String> {
    let now = now_ms();
    run_history(&app, |history| {
        store::mutate(
            history,
            &operation_id,
            "work_view_save",
            &(&id, &view),
            now,
            |tx| {
                Ok(Done {
                    value: items::save_view(tx, id.as_deref(), &view, now)?,
                    effects: Effects::only(&[WorkDomain::Views]),
                })
            },
        )
    })
}

#[tauri::command(async)]
#[specta::specta]
pub fn work_project_views(
    history_state: State<'_, Arc<HistoryManager>>,
) -> Result<Vec<views::ProjectView>, String> {
    super::history(&history_state, |history| views::project_views(history))
}

#[tauri::command(async)]
#[specta::specta]
pub fn work_project_view_save(
    app: AppHandle,
    operation_id: String,
    id: Option<String>,
    view: views::ProjectViewInput,
) -> Result<views::ProjectView, String> {
    let now = now_ms();
    run_history(&app, |history| {
        store::mutate(
            history,
            &operation_id,
            "work_project_view_save",
            &(&id, &view),
            now,
            |tx| {
                Ok(Done {
                    value: views::save_project_view(tx, id.as_deref(), &view, now)?,
                    effects: Effects::only(&[WorkDomain::ProjectViews]),
                })
            },
        )
    })
}

#[tauri::command(async)]
#[specta::specta]
pub fn work_project_view_delete(
    app: AppHandle,
    operation_id: String,
    id: String,
) -> Result<(), String> {
    let now = now_ms();
    run_history(&app, |history| {
        store::mutate(
            history,
            &operation_id,
            "work_project_view_delete",
            &id,
            now,
            |tx| {
                views::delete_project_view(tx, &id)?;
                Ok(Done {
                    value: (),
                    effects: Effects::only(&[WorkDomain::ProjectViews]),
                })
            },
        )
    })
}

/// The tasks named, in the order named, as a CSV file's text.
#[tauri::command]
#[specta::specta]
pub async fn work_csv(
    history_state: State<'_, Arc<HistoryManager>>,
    meetings: State<'_, Arc<MeetingSessionManager>>,
    ids: Vec<String>,
) -> Result<String, String> {
    let user_name = meetings.user_name();
    let now = now_ms();
    read_work(
        Arc::clone(history_state.inner()),
        &meetings,
        move |history, meeting_conn| {
            let query = WorkQuery {
                include_archived: true,
                include_snoozed: true,
                ..WorkQuery::default()
            };
            let listed = list(history, meeting_conn, user_name.as_deref(), &query, now)?;
            let mut by_id: HashMap<&str, &WorkItemRow> = listed
                .items
                .iter()
                .map(|row| (row.item.id.as_str(), row))
                .collect();
            let rows: Vec<WorkItemRow> = ids
                .iter()
                .filter_map(|id| by_id.remove(id.as_str()).cloned())
                .collect();
            Ok(export::csv(&rows, &listed.items, &listed.labels))
        },
    )
    .await
}

#[tauri::command(async)]
#[specta::specta]
pub fn work_view_delete(app: AppHandle, operation_id: String, id: String) -> Result<(), String> {
    let now = now_ms();
    run_history(&app, |history| {
        store::mutate(history, &operation_id, "work_view_delete", &id, now, |tx| {
            items::delete_view(tx, &id)?;
            Ok(Done {
                value: (),
                effects: Effects::only(&[
                    WorkDomain::Views,
                    WorkDomain::Favorites,
                    WorkDomain::Follows,
                    WorkDomain::Inbox,
                ]),
            })
        })
    })
}

#[tauri::command(async)]
#[specta::specta]
pub fn work_counts(history_state: State<'_, Arc<HistoryManager>>) -> Result<WorkCounts, String> {
    super::history(&history_state, |history| {
        items::sidebar_counts(history, now_ms())
    })
}

fn keep(
    history: &mut Connection,
    change: Change<'_>,
    ids: &[String],
) -> StorageResult<Done<Vec<WorkItem>>> {
    store::mutate(
        history,
        change.operation_id,
        "work_keep",
        &ids,
        change.at_ms,
        |tx| {
            let mut effects = Effects::default();
            let mut value = Vec::new();
            for id in unique(ids)? {
                let changed = items::keep(tx, &id, change.actor, change.at_ms)?;
                effects.changed(&changed);
                value.push(changed.after);
            }
            Ok(Done { value, effects })
        },
    )
}

/// [`work_keep`] made by `actor`.
pub(crate) fn keep_as(
    app: &AppHandle,
    actor: WorkActor,
    operation_id: &str,
    ids: &[String],
) -> Result<Vec<WorkItem>, String> {
    let change = Change::now(operation_id, actor);
    run_history(app, |history| keep(history, change, ids))
}

#[tauri::command(async)]
#[specta::specta]
pub fn work_keep(
    app: AppHandle,
    operation_id: String,
    ids: Vec<String>,
) -> Result<Vec<WorkItem>, String> {
    keep_as(&app, WorkActor::Me, &operation_id, &ids)
}

#[tauri::command(async)]
#[specta::specta]
pub fn work_day(
    history_state: State<'_, Arc<HistoryManager>>,
    day: String,
) -> Result<WorkDay, String> {
    super::history(&history_state, |history| items::day(history, &day))
}

#[tauri::command(async)]
#[specta::specta]
pub fn work_day_plan(
    history_state: State<'_, Arc<HistoryManager>>,
    operation_id: String,
    day: String,
    focus_ids: Vec<String>,
) -> Result<WorkDay, String> {
    let now = now_ms();
    super::history(&history_state, |history| {
        store::mutate(
            history,
            &operation_id,
            "work_day_plan",
            &(&day, &focus_ids),
            now,
            |tx| items::plan_day(tx, &day, &focus_ids, now),
        )
    })
}
