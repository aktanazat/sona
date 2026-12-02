//! Project updates, the full project form, and milestone order, as the app
//! and the command line change them.

use super::super::catalog::{self, LinkEdit, ProjectEdit};
use super::super::types::{
    DateResolution, Milestone, Project, ProjectActivity, ProjectHealth, ProjectStatus,
    ProjectStatusAppearanceEdit, ProjectStatusName, ProjectSummary, ProjectUpdate,
    ProjectUpdatePage, TaskStatus,
};
use super::super::updates;
use super::comments::Author;
use super::types::{nullable, WorkActor, WorkOwner};
use super::{now_ms, run_history, store, Done, Effects};
use crate::planning::PlanningDomain;
use crate::managers::history::HistoryManager;
use crate::meeting::session::MeetingSessionManager;
use crate::query::KeptLocal;
use anyhow::Result;
use rusqlite::Connection;
use serde::{Deserialize, Serialize};
use specta::Type;
use std::sync::Arc;
use tauri::{AppHandle, State};

/// A project's history reads this many changes unless asked for fewer.
const HISTORY_PAGE: usize = 50;
const HISTORY_MAX: usize = 200;

const ME: Author<'static> = Author {
    actor: WorkActor::Me,
    agent: None,
};

fn project_change<T: serde::de::DeserializeOwned + Serialize>(
    app: &AppHandle,
    operation_id: &str,
    command: &str,
    request: &impl Serialize,
    domains: &[PlanningDomain],
    change: impl FnOnce(&Connection, i64) -> Result<(String, T)>,
) -> Result<T, String> {
    let now = now_ms();
    run_history(app, |conn| {
        store::mutate(conn, operation_id, command, request, now, |tx| {
            let (project_id, value) = change(tx, now)?;
            Ok(Done {
                value,
                effects: Effects {
                    projects: vec![project_id],
                    planning: Some(domains.to_vec()),
                    ..Effects::default()
                },
            })
        })
    })
}

/// Posts an update; without `body`, its text is drafted from what moved
/// since the last one, so a replayed operation keeps the first draft.
pub(crate) fn update_add_as(
    app: &AppHandle,
    author: Author<'_>,
    operation_id: &str,
    project_id: &str,
    health: ProjectHealth,
    body: Option<&str>,
    discussed: &[updates::Discussed],
) -> Result<ProjectUpdate, String> {
    project_change(
        app,
        operation_id,
        "planning_project_update_add",
        &(project_id, health, body, author.actor, author.agent),
        &[PlanningDomain::Projects, PlanningDomain::Details, PlanningDomain::Updates, PlanningDomain::Inbox],
        |tx, now| {
            let drafted;
            let (body, quoted) = match body {
                Some(body) => (body, None),
                None => {
                    drafted = updates::draft(tx, project_id, discussed)?;
                    (drafted.as_str(), Some(discussed))
                }
            };
            let update = updates::add(tx, author, project_id, health, body, quoted, now)?;
            Ok((update.project_id.clone(), update))
        },
    )
}

pub(crate) fn update_edit_as(
    app: &AppHandle,
    author: Author<'_>,
    operation_id: &str,
    id: &str,
    health: Option<ProjectHealth>,
    body: Option<&str>,
) -> Result<ProjectUpdate, String> {
    project_change(
        app,
        operation_id,
        "planning_project_update_edit",
        &(id, health, body, author.actor, author.agent),
        &[PlanningDomain::Projects, PlanningDomain::Details, PlanningDomain::Updates, PlanningDomain::Inbox],
        |tx, now| {
            let update = updates::edit(tx, author, id, health, body, now)?;
            Ok((update.project_id.clone(), update))
        },
    )
}

pub(crate) fn update_delete_as(
    app: &AppHandle,
    author: Author<'_>,
    operation_id: &str,
    id: &str,
) -> Result<ProjectUpdate, String> {
    project_change(
        app,
        operation_id,
        "planning_project_update_delete",
        &(id, author.actor, author.agent),
        &[PlanningDomain::Projects, PlanningDomain::Details, PlanningDomain::Updates, PlanningDomain::Comments, PlanningDomain::Inbox],
        |tx, now| {
            let update = updates::delete(tx, author, id, now)?;
            Ok((update.project_id.clone(), update))
        },
    )
}

pub(crate) fn milestone_reorder(
    app: &AppHandle,
    operation_id: &str,
    project_id: &str,
    order: &[String],
) -> Result<Vec<Milestone>, String> {
    project_change(
        app,
        operation_id,
        "planning_milestone_reorder",
        &(project_id, order),
        &[PlanningDomain::Projects, PlanningDomain::Details],
        |tx, now| {
            let milestones = catalog::reorder_milestones(tx, project_id, order, now)?;
            Ok((store::uuid(project_id)?, milestones))
        },
    )
}

pub(crate) fn project_move(
    app: &AppHandle,
    operation_id: &str,
    project_id: &str,
    before: Option<&str>,
) -> Result<Vec<ProjectSummary>, String> {
    project_change(
        app,
        operation_id,
        "planning_project_move",
        &(project_id, before),
        &[PlanningDomain::Projects],
        |tx, _now| {
            catalog::move_project(tx, project_id, before)?;
            Ok((store::uuid(project_id)?, store::projects(tx, false)?))
        },
    )
}

fn page_size(limit: Option<u32>) -> usize {
    limit.map_or(updates::PAGE, |limit| {
        usize::try_from(limit).map_or(updates::MAX_PAGE, |limit| limit.clamp(1, updates::MAX_PAGE))
    })
}

/// A project's updates, newest first.
#[tauri::command(async)]
#[specta::specta]
pub fn planning_project_updates(
    history_state: State<'_, Arc<HistoryManager>>,
    project_id: String,
    limit: Option<u32>,
    cursor: Option<String>,
) -> Result<ProjectUpdatePage, String> {
    super::super::history(&history_state, |conn| {
        updates::page(conn, &project_id, page_size(limit), cursor.as_deref())
    })
}

#[tauri::command(async)]
#[specta::specta]
pub fn planning_project_update_add(
    app: AppHandle,
    operation_id: String,
    project_id: String,
    health: ProjectHealth,
    body: String,
) -> Result<ProjectUpdate, String> {
    update_add_as(
        &app,
        ME,
        &operation_id,
        &project_id,
        health,
        Some(&body),
        &[],
    )
}

#[tauri::command(async)]
#[specta::specta]
pub fn planning_project_update_edit(
    app: AppHandle,
    operation_id: String,
    id: String,
    health: Option<ProjectHealth>,
    body: Option<String>,
) -> Result<ProjectUpdate, String> {
    update_edit_as(&app, ME, &operation_id, &id, health, body.as_deref())
}

/// The draft lines for meetings linked to a project, read before the draft
/// from the conversations. Meetings kept on this Mac are left out, and so is
/// every meeting while the conversations cannot be read.
pub(crate) async fn discussed_lines(
    history: &HistoryManager,
    meetings: &MeetingSessionManager,
    project_id: &str,
) -> Result<Vec<updates::Discussed>, String> {
    let (since_ms, mentions) =
        super::super::history(history, |conn| updates::meeting_mentions(conn, project_id))?;
    if mentions.is_empty() {
        return Ok(Vec::new());
    }
    let Ok(store) = meetings.store().await else {
        return Ok(Vec::new());
    };
    let Ok(kept) = KeptLocal::read(&store) else {
        return Ok(Vec::new());
    };
    store
        .with_planning_snapshot(|conn| Ok(updates::discussed(conn, &kept, since_ms, &mentions)))
        .map_err(|_| "Conversations could not be read.".to_string())?
        .map_err(crate::planning::failure)
}

/// The custom status names projects may take, by category.
#[tauri::command(async)]
#[specta::specta]
pub fn planning_project_status_names(
    history_state: State<'_, Arc<HistoryManager>>,
) -> Result<Vec<ProjectStatusName>, String> {
    super::super::history(&history_state, |conn| catalog::status_names(conn))
}

/// Makes a custom status name in a category, or with `id` renames one or
/// moves it, and the projects under it, to another category.
#[tauri::command(async)]
#[specta::specta]
pub fn planning_project_status_name_save(
    app: AppHandle,
    operation_id: String,
    id: Option<String>,
    category: ProjectStatus,
    name: String,
    appearance: Option<ProjectStatusAppearanceEdit>,
) -> Result<ProjectStatusName, String> {
    super::catalog_status_name_save(
        &app,
        &operation_id,
        id,
        category,
        &name,
        &appearance.unwrap_or_default(),
    )
}

/// Deletes a custom status name; its projects keep their status.
#[tauri::command(async)]
#[specta::specta]
pub fn planning_project_status_name_delete(
    app: AppHandle,
    operation_id: String,
    id: String,
) -> Result<(), String> {
    super::catalog_status_name_delete(&app, &operation_id, &id)
}

/// What changed on a project, newest first.
#[tauri::command(async)]
#[specta::specta]
pub fn planning_project_history(
    history_state: State<'_, Arc<HistoryManager>>,
    project_id: String,
    limit: Option<u32>,
) -> Result<Vec<ProjectActivity>, String> {
    let limit = limit.map_or(HISTORY_PAGE, |limit| {
        usize::try_from(limit).map_or(HISTORY_MAX, |limit| limit.clamp(1, HISTORY_MAX))
    });
    super::super::history(&history_state, |conn| {
        catalog::history(conn, &project_id, limit)
    })
}

/// Makes a project of a milestone and moves its tasks there.
#[tauri::command(async)]
#[specta::specta]
pub fn planning_milestone_to_project(
    app: AppHandle,
    operation_id: String,
    id: String,
) -> Result<Project, String> {
    super::catalog_milestone_to_project(&app, &operation_id, &id)
}

#[tauri::command(async)]
#[specta::specta]
pub fn planning_project_update_delete(
    app: AppHandle,
    operation_id: String,
    id: String,
) -> Result<ProjectUpdate, String> {
    update_delete_as(&app, ME, &operation_id, &id)
}

/// A plain draft of what moved since the project's last update, with the
/// meetings it was discussed in.
#[tauri::command]
#[specta::specta]
pub async fn planning_project_update_draft(
    history_state: State<'_, Arc<HistoryManager>>,
    meetings: State<'_, Arc<MeetingSessionManager>>,
    project_id: String,
) -> Result<String, String> {
    let discussed = discussed_lines(&history_state, &meetings, &project_id).await?;
    super::super::history(&history_state, |conn| {
        updates::draft(conn, &project_id, &discussed)
    })
}

#[derive(Clone, Debug, Deserialize, Serialize, Type)]
#[serde(rename_all = "camelCase")]
pub struct ProjectLinkInput {
    pub title: Option<String>,
    pub url: String,
}

/// A project's fields to set. A key left out keeps its value; `null`
/// clears a lead, description, icon, date or resolution. Lists replace the
/// whole list. `leadIsSelf: true` makes the user the lead in place of a
/// person; `membersIncludeSelf` sets whether the user is a member.
#[derive(Clone, Debug, Default, Deserialize, Serialize, Type)]
#[serde(default, rename_all = "camelCase")]
pub struct ProjectSaveInput {
    pub title: Option<String>,
    #[serde(deserialize_with = "nullable")]
    pub description: Option<Option<String>>,
    pub status: Option<ProjectStatus>,
    pub priority: Option<u8>,
    #[serde(deserialize_with = "nullable")]
    pub lead_person_id: Option<Option<String>>,
    pub lead_is_self: Option<bool>,
    pub member_person_ids: Option<Vec<String>>,
    pub members_include_self: Option<bool>,
    #[serde(deserialize_with = "nullable")]
    pub start_at_ms: Option<Option<i64>>,
    #[serde(deserialize_with = "nullable")]
    pub start_resolution: Option<Option<DateResolution>>,
    #[serde(deserialize_with = "nullable")]
    pub target_at_ms: Option<Option<i64>>,
    #[serde(deserialize_with = "nullable")]
    pub target_resolution: Option<Option<DateResolution>>,
    pub hue: Option<u16>,
    #[serde(deserialize_with = "nullable")]
    pub icon: Option<Option<String>>,
    pub label_ids: Option<Vec<String>>,
    pub links: Option<Vec<ProjectLinkInput>>,
    pub archived: Option<bool>,
    pub trashed: Option<bool>,
    #[serde(deserialize_with = "nullable")]
    pub summary: Option<Option<String>>,
    #[serde(deserialize_with = "nullable")]
    pub status_name_id: Option<Option<String>>,
    #[serde(deserialize_with = "nullable")]
    pub update_every_weeks: Option<Option<u8>>,
    pub update_hour: Option<u8>,
}

impl ProjectSaveInput {
    fn edit(self) -> Result<ProjectEdit, String> {
        let cleared = |value: Option<Option<String>>| value.map(Option::unwrap_or_default);
        let person = self
            .lead_person_id
            .map(|id| id.filter(|id| !id.trim().is_empty()));
        let lead = match (self.lead_is_self, person) {
            (Some(true), Some(Some(_))) => {
                return Err(crate::planning::failure(store::Refusal::Invalid.into()));
            }
            (Some(true), _) => Some(WorkOwner::Myself),
            (_, Some(Some(person_id))) => Some(WorkOwner::Person { person_id }),
            (_, Some(None)) => Some(WorkOwner::Nobody),
            (_, None) => None,
        };
        Ok(ProjectEdit {
            title: self.title,
            description: cleared(self.description),
            status: self.status,
            lead,
            member_person_ids: self.member_person_ids,
            members_include_self: self.members_include_self,
            target_at_ms: self.target_at_ms,
            hue: self.hue,
            archived: self.archived,
            priority: self.priority,
            start_at_ms: self.start_at_ms,
            start_resolution: self.start_resolution,
            target_resolution: self.target_resolution,
            icon: cleared(self.icon),
            label_ids: self.label_ids,
            links: self.links.map(|links| {
                links
                    .into_iter()
                    .map(|link| LinkEdit {
                        title: link.title,
                        url: link.url,
                    })
                    .collect()
            }),
            trashed: self.trashed,
            summary: cleared(self.summary),
            status_name_id: self
                .status_name_id
                .map(|id| id.filter(|id| !id.trim().is_empty())),
            update_every_weeks: self.update_every_weeks,
            update_hour: self.update_hour,
        })
    }
}

/// Makes a project, or with `id` changes one, with every field the
/// overview shows; `trashed: true` puts it in the bin and `false` restores it.
#[tauri::command(async)]
#[specta::specta]
pub fn planning_project_save(
    app: AppHandle,
    operation_id: String,
    id: Option<String>,
    input: ProjectSaveInput,
) -> Result<Project, String> {
    let author = super::comments::Author {
        actor: super::types::WorkActor::Me,
        agent: None,
    };
    super::catalog_project_save(&app, author, &operation_id, id, &input.edit()?)
}

/// A milestone's fields to set. A key left out keeps its value; `null`
/// clears the due date.
#[derive(Clone, Debug, Default, Deserialize, Serialize, Type)]
#[serde(default, rename_all = "camelCase")]
pub struct MilestoneSaveInput {
    pub title: Option<String>,
    pub description: Option<String>,
    #[serde(deserialize_with = "nullable")]
    pub due_at_ms: Option<Option<i64>>,
    pub status: Option<TaskStatus>,
}

/// Makes a milestone in a project, or with `id` changes one: the same save
/// `work milestone-save` makes.
#[tauri::command(async)]
#[specta::specta]
pub fn planning_milestone_save(
    app: AppHandle,
    operation_id: String,
    project_id: String,
    id: Option<String>,
    input: MilestoneSaveInput,
) -> Result<Milestone, String> {
    super::catalog_milestone_save(
        &app,
        &operation_id,
        &project_id,
        id,
        &catalog::MilestoneEdit {
            title: input.title,
            description: input.description,
            due_at_ms: input.due_at_ms,
            status: input.status,
        },
    )
}

#[tauri::command(async)]
#[specta::specta]
pub fn planning_milestone_reorder(
    app: AppHandle,
    operation_id: String,
    project_id: String,
    milestone_ids: Vec<String>,
) -> Result<Vec<Milestone>, String> {
    milestone_reorder(&app, &operation_id, &project_id, &milestone_ids)
}

#[tauri::command(async)]
#[specta::specta]
pub fn planning_project_move(
    app: AppHandle,
    operation_id: String,
    project_id: String,
    before: Option<String>,
) -> Result<Vec<ProjectSummary>, String> {
    project_move(&app, &operation_id, &project_id, before.as_deref())
}
