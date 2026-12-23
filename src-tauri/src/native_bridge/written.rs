//! The shell's requests that `scripts/gen_native_dispatch.py` cannot write.
//!
//! Most have no Tauri command: they were added after the webview left, and
//! call the core directly. The rest have one whose signature or thread does
//! not suit the shell. The generator leaves out every name listed here, so
//! this file is the only place such a request is answered from; keep it out
//! of `dispatch.rs`, which is overwritten whole.

use serde_json::value::RawValue;
use tauri::{AppHandle, Manager};

use super::{off_main_thread, reply, Args, Fault};

pub(super) async fn call(
    app: &AppHandle,
    method: &str,
    params: Option<&RawValue>,
) -> Result<String, Fault> {
    match method {
        "person_emails_set" => {
            let mut args = Args::parse(params)?;
            let person_id = args.take("personId")?;
            let calendar_emails = args.take("calendarEmails")?;
            reply(
                crate::commands::people::person_emails_set(app.state(), person_id, calendar_emails)
                    .await,
            )
        }
        "person_create" => {
            let mut args = Args::parse(params)?;
            let display_name = args.take("displayName")?;
            reply(crate::commands::people::person_create(app.state(), display_name).await)
        }
        "person_profile_set" => {
            let mut args = Args::parse(params)?;
            let person_id = args.take("personId")?;
            let aliases = args.take("aliases")?;
            let role = args.take("role")?;
            let organization = args.take("organization")?;
            let notes = args.take("notes")?;
            reply(
                crate::commands::people::person_profile_set(
                    app.state(),
                    person_id,
                    aliases,
                    role,
                    organization,
                    notes,
                )
                .await,
            )
        }
        "meeting_live_card_edit" => {
            let mut args = Args::parse(params)?;
            let session_id = args.take("sessionId")?;
            let promise_id = args.take("promiseId")?;
            let what = args.take("what")?;
            let due_at_ms = args.take("dueAtMs")?;
            reply(crate::commands::live_card::meeting_live_card_edit(
                app.state(),
                session_id,
                promise_id,
                what,
                due_at_ms,
            ))
        }
        "profile_photo_get" => reply(
            crate::portable::app_data_dir(app)
                .map_err(|error| error.to_string())
                .and_then(|dir| crate::profile_photo::read(&dir)),
        ),
        "profile_photo_set" => {
            let mut args = Args::parse(params)?;
            let png: Option<String> = args.take("png")?;
            reply(
                crate::portable::app_data_dir(app)
                    .map_err(|error| error.to_string())
                    .and_then(|dir| crate::profile_photo::write(&dir, png.as_deref())),
            )
        }
        "planning_projects" => {
            reply(crate::planning::native_projects(app.state(), app.state()).await)
        }
        "work_person_rows" => {
            let mut args = Args::parse(params)?;
            let person_id = args.take("personId")?;
            reply(
                crate::planning::work::work_person_rows(app.state(), app.state(), person_id).await,
            )
        }
        "work_suggestion_accept" => {
            let mut args = Args::parse(params)?;
            let operation_id: String = args.take("operationId")?;
            let id: String = args.take("id")?;
            let suggestion_id: String = args.take("suggestionId")?;
            reply(
                crate::planning::work::triage_hints::accept(
                    app,
                    &operation_id,
                    &id,
                    &suggestion_id,
                )
                .await,
            )
        }
        "work_suggestion_dismiss" => {
            let mut args = Args::parse(params)?;
            let operation_id: String = args.take("operationId")?;
            let id: String = args.take("id")?;
            let suggestion_id: String = args.take("suggestionId")?;
            reply(
                crate::planning::work::triage_hints::dismiss(
                    app,
                    &operation_id,
                    &id,
                    &suggestion_id,
                )
                .await,
            )
        }
        "work_reactions" => {
            let mut args = Args::parse(params)?;
            let subject: crate::planning::work::types::WorkReactionSubject =
                args.take("subject")?;
            let id: String = args.take("id")?;
            let handle = app.clone();
            off_main_thread(move || {
                reply(crate::planning::work::reactions::listed(
                    &handle, subject, &id,
                ))
            })
            .await?
        }
        "work_react" => {
            let mut args = Args::parse(params)?;
            let operation_id: String = args.take("operationId")?;
            let subject: crate::planning::work::types::WorkReactionSubject =
                args.take("subject")?;
            let id: String = args.take("id")?;
            let emoji: String = args.take("emoji")?;
            let on: bool = args.take("on")?;
            let handle = app.clone();
            off_main_thread(move || {
                reply(crate::planning::work::reactions::react_as(
                    &handle,
                    crate::planning::work::comments::Author {
                        actor: crate::planning::work::types::WorkActor::Me,
                        agent: None,
                    },
                    &operation_id,
                    subject,
                    &id,
                    &emoji,
                    on,
                ))
            })
            .await?
        }
        "work_attachment_attach_file" => {
            let mut args = Args::parse(params)?;
            let operation_id = args.take("operationId")?;
            let item_id = args.take("itemId")?;
            let file = crate::planning::work::types::WorkAttachmentFile {
                path: args.take("path")?,
                data: args.take("data")?,
                file_name: args.take("fileName")?,
            };
            let title = args.take("title")?;
            let subtitle = args.take("subtitle")?;
            let comment_id = args.take("commentId")?;
            let handle = app.clone();
            off_main_thread(move || {
                reply(crate::planning::work::work_attachment_attach_file(
                    handle.clone(),
                    operation_id,
                    item_id,
                    file,
                    title,
                    subtitle,
                    comment_id,
                ))
            })
            .await?
        }
        "work_label_group" => {
            let mut args = Args::parse(params)?;
            let operation_id: String = args.take("operationId")?;
            let id: String = args.take("id")?;
            let group: Option<String> = args.take("group")?;
            let multi: Option<bool> = args.take("multi")?;
            let handle = app.clone();
            off_main_thread(move || {
                reply(
                    crate::planning::work::routines::label_group_as(
                        &handle,
                        &operation_id,
                        &id,
                        group.as_deref(),
                        multi,
                    )
                    .map(|(label, _)| label),
                )
            })
            .await?
        }
        "work_label_merge" => {
            let mut args = Args::parse(params)?;
            let operation_id: String = args.take("operationId")?;
            let from_id: String = args.take("fromId")?;
            let into_id: String = args.take("intoId")?;
            let handle = app.clone();
            off_main_thread(move || {
                reply(
                    crate::planning::work::routines::label_merge_as(
                        &handle,
                        &operation_id,
                        &from_id,
                        &into_id,
                    )
                    .map(|(label, _)| label),
                )
            })
            .await?
        }
        "work_label_retire" => {
            let mut args = Args::parse(params)?;
            let operation_id: String = args.take("operationId")?;
            let id: String = args.take("id")?;
            let retired: bool = args.take("retired")?;
            let handle = app.clone();
            off_main_thread(move || {
                reply(crate::planning::work::routines::label_retire_as(
                    &handle,
                    &operation_id,
                    &id,
                    retired,
                ))
            })
            .await?
        }
        "work_loops" => {
            let handle = app.clone();
            off_main_thread(move || reply(crate::planning::work::loops::loops_read(&handle)))
                .await?
        }
        "work_loop" => {
            let mut args = Args::parse(params)?;
            let id: String = args.take("loopId")?;
            let handle = app.clone();
            off_main_thread(move || reply(crate::planning::work::loops::loop_read(&handle, &id)))
                .await?
        }
        "work_loop_save" => {
            let mut args = Args::parse(params)?;
            let operation_id: String = args.take("operationId")?;
            let id: Option<String> = args.take("loopId")?;
            let input: crate::planning::work::loops::LoopInput = args.take("input")?;
            let handle = app.clone();
            off_main_thread(move || {
                reply(crate::planning::work::loops::save_as(
                    &handle,
                    &operation_id,
                    id.as_deref(),
                    &input,
                    "you",
                ))
            })
            .await?
        }
        "work_loop_run" => {
            let mut args = Args::parse(params)?;
            let operation_id: String = args.take("operationId")?;
            let id: String = args.take("loopId")?;
            let handle = app.clone();
            off_main_thread(move || {
                reply(crate::planning::work::loops::run_now_as(
                    &handle,
                    &operation_id,
                    &id,
                ))
            })
            .await?
        }
        "work_loop_enable" => {
            let mut args = Args::parse(params)?;
            let operation_id: String = args.take("operationId")?;
            let id: String = args.take("loopId")?;
            let enabled: bool = args.take("enabled")?;
            let handle = app.clone();
            off_main_thread(move || {
                reply(crate::planning::work::loops::enable_as(
                    &handle,
                    &operation_id,
                    &id,
                    enabled,
                ))
            })
            .await?
        }
        "work_loop_restore_version" => {
            let mut args = Args::parse(params)?;
            let operation_id: String = args.take("operationId")?;
            let id: String = args.take("loopId")?;
            let version: i64 = args.take("version")?;
            let handle = app.clone();
            off_main_thread(move || {
                reply(crate::planning::work::loops::restore_as(
                    &handle,
                    &operation_id,
                    &id,
                    version,
                    "you",
                ))
            })
            .await?
        }
        "work_loop_delete" => {
            let mut args = Args::parse(params)?;
            let operation_id: String = args.take("operationId")?;
            let id: String = args.take("loopId")?;
            let handle = app.clone();
            off_main_thread(move || {
                reply(crate::planning::work::loops::delete_as(
                    &handle,
                    &operation_id,
                    &id,
                ))
            })
            .await?
        }
        "work_loop_copy" => {
            let mut args = Args::parse(params)?;
            let operation_id: String = args.take("operationId")?;
            let id: String = args.take("loopId")?;
            let name: Option<String> = args.take("name")?;
            let handle = app.clone();
            off_main_thread(move || {
                reply(crate::planning::work::loops::copy_as(
                    &handle,
                    &operation_id,
                    &id,
                    name.as_deref(),
                    "you",
                ))
            })
            .await?
        }
        "work_doc_proposal_accept" | "work_doc_proposal_reject" => {
            let accepting = method == "work_doc_proposal_accept";
            let mut args = Args::parse(params)?;
            let operation_id: String = args.take("operationId")?;
            let id: String = args.take("id")?;
            let handle = app.clone();
            off_main_thread(move || {
                reply(if accepting {
                    crate::planning::work::doc_proposals::accept_as(&handle, &operation_id, &id)
                } else {
                    crate::planning::work::doc_proposals::reject_as(&handle, &operation_id, &id)
                })
            })
            .await?
        }
        "work_triage_rules" => {
            let handle = app.clone();
            off_main_thread(move || reply(crate::planning::work::triage_auto::rules_read(&handle)))
                .await?
        }
        "work_triage_rule_save" => {
            let mut args = Args::parse(params)?;
            let operation_id: String = args.take("operationId")?;
            let id: Option<String> = args.take("id")?;
            let input: crate::planning::work::triage_auto::TriageRuleInput = args.take("input")?;
            let handle = app.clone();
            off_main_thread(move || {
                reply(crate::planning::work::triage_auto::rule_save_as(
                    &handle,
                    &operation_id,
                    id.as_deref(),
                    &input,
                ))
            })
            .await?
        }
        "work_triage_rule_delete" => {
            let mut args = Args::parse(params)?;
            let operation_id: String = args.take("operationId")?;
            let id: String = args.take("id")?;
            let handle = app.clone();
            off_main_thread(move || {
                reply(crate::planning::work::triage_auto::rule_delete_as(
                    &handle,
                    &operation_id,
                    &id,
                ))
            })
            .await?
        }
        "work_triage_undo" => {
            let mut args = Args::parse(params)?;
            let operation_id: String = args.take("operationId")?;
            let id: String = args.take("id")?;
            reply(
                crate::planning::work::triage_auto::undo_as(
                    app,
                    crate::planning::work::types::WorkActor::Me,
                    &operation_id,
                    &id,
                )
                .await,
            )
        }
        "work_housekeeping_undo" => {
            let mut args = Args::parse(params)?;
            let operation_id: String = args.take("operationId")?;
            let id: String = args.take("id")?;
            reply(
                crate::planning::work::batches::undo_as(
                    app,
                    crate::planning::work::types::WorkActor::Me,
                    &operation_id,
                    &id,
                )
                .await,
            )
        }
        "work_templates" => {
            let handle = app.clone();
            off_main_thread(move || reply(crate::planning::work::routines::templates_read(&handle)))
                .await?
        }
        "work_template_save" => {
            let mut args = Args::parse(params)?;
            let operation_id: String = args.take("operationId")?;
            let id: Option<String> = args.take("id")?;
            let name: String = args.take("name")?;
            let fields: crate::planning::work::routines::WorkTemplateFields =
                args.take("fields")?;
            let handle = app.clone();
            off_main_thread(move || {
                reply(crate::planning::work::routines::template_save_as(
                    &handle,
                    &operation_id,
                    id.as_deref(),
                    &name,
                    &fields,
                ))
            })
            .await?
        }
        "work_template_delete" => {
            let mut args = Args::parse(params)?;
            let operation_id: String = args.take("operationId")?;
            let id: String = args.take("id")?;
            let handle = app.clone();
            off_main_thread(move || {
                reply(crate::planning::work::routines::template_delete_as(
                    &handle,
                    &operation_id,
                    &id,
                ))
            })
            .await?
        }
        "work_template_use" => {
            let mut args = Args::parse(params)?;
            let operation_id: String = args.take("operationId")?;
            let id: String = args.take("id")?;
            let using: Option<crate::planning::work::routines::WorkTemplateUse> =
                args.take("using")?;
            reply(
                crate::planning::work::routines::template_use_as(
                    app,
                    crate::planning::work::types::WorkActor::Me,
                    &operation_id,
                    &id,
                    &using.unwrap_or_default(),
                )
                .await,
            )
        }
        "work_reminders" => {
            let mut args = Args::parse(params)?;
            let due_only: Option<bool> = args.take("dueOnly")?;
            let handle = app.clone();
            off_main_thread(move || {
                reply(crate::planning::work::routines::reminders_read(
                    &handle,
                    due_only.unwrap_or(false),
                ))
            })
            .await?
        }
        "work_reminder_set" => {
            let mut args = Args::parse(params)?;
            let operation_id: String = args.take("operationId")?;
            let id: String = args.take("id")?;
            let at_ms: Option<i64> = args.take("atMs")?;
            let handle = app.clone();
            off_main_thread(move || {
                reply(crate::planning::work::routines::reminder_set_as(
                    &handle,
                    crate::planning::work::types::WorkActor::Me,
                    None,
                    &operation_id,
                    &id,
                    at_ms,
                ))
            })
            .await?
        }
        "work_reminders_notified" => {
            let mut args = Args::parse(params)?;
            let operation_id: String = args.take("operationId")?;
            let ids: Vec<String> = args.take("ids")?;
            let handle = app.clone();
            off_main_thread(move || {
                reply(crate::planning::work::routines::reminders_notified(
                    &handle,
                    &operation_id,
                    &ids,
                ))
            })
            .await?
        }
        "planning_project_dependencies" => {
            let handle = app.clone();
            off_main_thread(move || reply(crate::planning::dependencies::listed(&handle))).await?
        }
        "planning_project_dependency_add" => {
            let mut args = Args::parse(params)?;
            let operation_id: String = args.take("operationId")?;
            let blocker_id: String = args.take("blockerId")?;
            let blocked_id: String = args.take("blockedId")?;
            let handle = app.clone();
            off_main_thread(move || {
                reply(crate::planning::work::catalog_dependency_add(
                    &handle,
                    &operation_id,
                    &blocker_id,
                    &blocked_id,
                ))
            })
            .await?
        }
        "planning_project_dependency_remove" => {
            let mut args = Args::parse(params)?;
            let operation_id: String = args.take("operationId")?;
            let id: String = args.take("id")?;
            let handle = app.clone();
            off_main_thread(move || {
                reply(crate::planning::work::catalog_dependency_remove(
                    &handle,
                    &operation_id,
                    &id,
                ))
            })
            .await?
        }
        "planning_initiatives" => {
            let handle = app.clone();
            off_main_thread(move || reply(crate::planning::work::initiatives::listed(&handle)))
                .await?
        }
        "planning_initiative_save" => {
            let mut args = Args::parse(params)?;
            let operation_id: String = args.take("operationId")?;
            let id: Option<String> = args.take("id")?;
            let input: crate::planning::work::initiatives::InitiativeSaveInput =
                args.take("input")?;
            let handle = app.clone();
            off_main_thread(move || {
                reply(crate::planning::work::initiatives::save_written(
                    &handle,
                    &operation_id,
                    id.as_deref(),
                    &input,
                ))
            })
            .await?
        }
        "planning_initiative_delete" => {
            let mut args = Args::parse(params)?;
            let operation_id: String = args.take("operationId")?;
            let id: String = args.take("id")?;
            let handle = app.clone();
            off_main_thread(move || {
                reply(crate::planning::work::initiatives::delete_written(
                    &handle,
                    &operation_id,
                    &id,
                ))
            })
            .await?
        }
        "planning_initiative_add_project" => {
            let mut args = Args::parse(params)?;
            let operation_id: String = args.take("operationId")?;
            let initiative_id: String = args.take("initiativeId")?;
            let project_id: String = args.take("projectId")?;
            let handle = app.clone();
            off_main_thread(move || {
                reply(crate::planning::work::initiatives::add_project_written(
                    &handle,
                    &operation_id,
                    &initiative_id,
                    &project_id,
                ))
            })
            .await?
        }
        "planning_initiative_remove_project" => {
            let mut args = Args::parse(params)?;
            let operation_id: String = args.take("operationId")?;
            let project_id: String = args.take("projectId")?;
            let handle = app.clone();
            off_main_thread(move || {
                reply(crate::planning::work::initiatives::remove_project_written(
                    &handle,
                    &operation_id,
                    &project_id,
                ))
            })
            .await?
        }
        "planning_initiative_updates" => {
            let mut args = Args::parse(params)?;
            let initiative_id: String = args.take("initiativeId")?;
            let limit: Option<u32> = args.take("limit")?;
            let cursor: Option<String> = args.take("cursor")?;
            let handle = app.clone();
            off_main_thread(move || {
                reply(crate::planning::work::initiatives::updates_listed(
                    &handle,
                    &initiative_id,
                    limit,
                    cursor.as_deref(),
                ))
            })
            .await?
        }
        "planning_initiative_update_add" => {
            let mut args = Args::parse(params)?;
            let operation_id: String = args.take("operationId")?;
            let initiative_id: String = args.take("initiativeId")?;
            let health: crate::planning::ProjectHealth = args.take("health")?;
            let body: String = args.take("body")?;
            let handle = app.clone();
            off_main_thread(move || {
                reply(crate::planning::work::initiatives::update_add_written(
                    &handle,
                    crate::planning::work::comments::Author {
                        actor: crate::planning::work::types::WorkActor::Me,
                        agent: None,
                    },
                    &operation_id,
                    &initiative_id,
                    health,
                    &body,
                ))
            })
            .await?
        }
        "planning_initiative_update_edit" => {
            let mut args = Args::parse(params)?;
            let operation_id: String = args.take("operationId")?;
            let id: String = args.take("id")?;
            let health: Option<crate::planning::ProjectHealth> = args.take("health")?;
            let body: Option<String> = args.take("body")?;
            let handle = app.clone();
            off_main_thread(move || {
                reply(crate::planning::work::initiatives::update_edit_written(
                    &handle,
                    crate::planning::work::comments::Author {
                        actor: crate::planning::work::types::WorkActor::Me,
                        agent: None,
                    },
                    &operation_id,
                    &id,
                    health,
                    body.as_deref(),
                ))
            })
            .await?
        }
        "planning_initiative_update_delete" => {
            let mut args = Args::parse(params)?;
            let operation_id: String = args.take("operationId")?;
            let id: String = args.take("id")?;
            let handle = app.clone();
            off_main_thread(move || {
                reply(crate::planning::work::initiatives::update_delete_written(
                    &handle,
                    crate::planning::work::comments::Author {
                        actor: crate::planning::work::types::WorkActor::Me,
                        agent: None,
                    },
                    &operation_id,
                    &id,
                ))
            })
            .await?
        }
        "planning_project_templates" => {
            reply(crate::planning::work::project_templates::templates_read(app).await)
        }
        "planning_project_template_save" => {
            let mut args = Args::parse(params)?;
            let operation_id: String = args.take("operationId")?;
            let name: String = args.take("name")?;
            let project_id: String = args.take("projectId")?;
            reply(
                crate::planning::work::project_templates::template_save_as(
                    app,
                    &operation_id,
                    &name,
                    &project_id,
                )
                .await,
            )
        }
        "planning_project_template_delete" => {
            let mut args = Args::parse(params)?;
            let operation_id: String = args.take("operationId")?;
            let id: String = args.take("id")?;
            let handle = app.clone();
            off_main_thread(move || {
                reply(
                    crate::planning::work::project_templates::template_delete_as(
                        &handle,
                        &operation_id,
                        &id,
                    ),
                )
            })
            .await?
        }
        "planning_project_from_template" => {
            let mut args = Args::parse(params)?;
            let operation_id: String = args.take("operationId")?;
            let template_id: String = args.take("templateId")?;
            let title: String = args.take("title")?;
            let start_at_ms: i64 = args.take("startAtMs")?;
            reply(
                crate::planning::work::project_templates::project_from_template_as(
                    app,
                    crate::planning::work::types::WorkActor::Me,
                    &operation_id,
                    &template_id,
                    &title,
                    start_at_ms,
                )
                .await,
            )
        }
        "work_import_preview" | "work_import" => {
            use crate::planning::work::import;
            let mut args = Args::parse(params)?;
            let source = args.take("source")?;
            let paths: Vec<std::path::PathBuf> =
                args.take::<Option<_>>("paths")?.unwrap_or_default();
            let map: import::sheets::CsvMap = args.take::<Option<_>>("map")?.unwrap_or_default();
            let live: bool = args.take::<Option<_>>("live")?.unwrap_or(false);
            let options: import::ImportOptions = args.take("options")?;
            let origin = import::Origin::of(&paths, &map, live);
            let snapshot = args.take("snapshotId")?;
            if method == "work_import" {
                let operation_id: String = args.take("operationId")?;
                reply(
                    import::import_as(
                        app,
                        crate::planning::work::types::WorkActor::Me,
                        &operation_id,
                        source,
                        origin,
                        &options,
                        snapshot,
                        &args.take::<String>("planDigest")?,
                    )
                    .await,
                )
            } else {
                reply(import::preview(app, source, origin, &options, snapshot).await)
            }
        }
        "work_import_release" => {
            let mut args = Args::parse(params)?;
            crate::planning::work::import::forget_snapshot(args.take("snapshotId")?).await;
            reply(Ok::<_, String>(()))
        }
        "work_import_linear_key" => reply(Ok::<_, String>(
            crate::planning::work::import::linear_key_state(app).await,
        )),
        "work_import_linear_key_set" => {
            let mut args = Args::parse(params)?;
            let token: String = args.take("token")?;
            reply(crate::planning::work::import::linear_key_set(app, token).await)
        }
        "work_import_linear_key_remove" => {
            reply(crate::planning::work::import::linear_key_remove(app).await)
        }
        "work_imports" => {
            let handle = app.clone();
            off_main_thread(move || reply(crate::planning::work::import::imports_read(&handle)))
                .await?
        }
        "work_import_revert" => {
            let mut args = Args::parse(params)?;
            let operation_id: String = args.take("operationId")?;
            let id: String = args.take("id")?;
            let handle = app.clone();
            off_main_thread(move || {
                reply(crate::planning::work::import::revert_as(
                    &handle,
                    crate::planning::work::types::WorkActor::Me,
                    &operation_id,
                    &id,
                ))
            })
            .await?
        }
        "work_import_template" => reply(Ok::<_, String>(
            crate::planning::work::import::sheets::template(),
        )),
        "work_label_scope" => {
            let mut args = Args::parse(params)?;
            let operation_id: String = args.take("operationId")?;
            let id: String = args.take("id")?;
            let scope = args.take("scope")?;
            let handle = app.clone();
            off_main_thread(move || {
                reply(crate::planning::work::routines::label_scope_as(
                    &handle,
                    &operation_id,
                    &id,
                    scope,
                ))
            })
            .await?
        }
        "planning_milestone_delete" => {
            let mut args = Args::parse(params)?;
            let operation_id: String = args.take("operationId")?;
            let id: String = args.take("id")?;
            let handle = app.clone();
            off_main_thread(move || {
                reply(crate::planning::work::catalog_milestone_delete(
                    &handle,
                    &operation_id,
                    &id,
                ))
            })
            .await?
        }
        "work_triage_listen" => {
            let mut args = Args::parse(params)?;
            let listen = args.take("listen")?;
            reply(crate::planning::work::capture::work_triage_listen(
                app.clone(),
                listen,
            ))
        }
        "work_sessions" => {
            let mut args = Args::parse(params)?;
            let item_id = args.take("itemId")?;
            let open: Option<bool> = args.take("open")?;
            let handle = app.clone();
            off_main_thread(move || {
                reply(crate::planning::work::sessions::work_sessions(
                    handle.clone(),
                    item_id,
                    open.unwrap_or(false),
                ))
            })
            .await?
        }
        "work_session" => {
            let mut args = Args::parse(params)?;
            let id = args.take("id")?;
            let handle = app.clone();
            off_main_thread(move || {
                reply(crate::planning::work::sessions::work_session(
                    handle.clone(),
                    id,
                ))
            })
            .await?
        }
        "work_session_stop" => {
            let mut args = Args::parse(params)?;
            let operation_id = args.take("operationId")?;
            let id = args.take("id")?;
            let handle = app.clone();
            off_main_thread(move || {
                reply(crate::planning::work::sessions::work_session_stop(
                    handle.clone(),
                    operation_id,
                    id,
                ))
            })
            .await?
        }
        "work_session_reply" => {
            let mut args = Args::parse(params)?;
            let operation_id = args.take("operationId")?;
            let id = args.take("id")?;
            let body = args.take("body")?;
            let value = args.take("value")?;
            let handle = app.clone();
            off_main_thread(move || {
                reply(crate::planning::work::sessions::work_session_reply(
                    handle.clone(),
                    operation_id,
                    id,
                    body,
                    value,
                ))
            })
            .await?
        }
        "work_changes" => {
            let mut args = Args::parse(params)?;
            let since = args.take("since")?;
            let limit = args.take("limit")?;
            let latest = args.take::<Option<bool>>("latest")?.unwrap_or(false);
            let handle = app.clone();
            off_main_thread(move || {
                reply(crate::planning::work::changes::work_changes(
                    handle.clone(),
                    since,
                    limit,
                    latest,
                ))
            })
            .await?
        }
        "work_delete" | "work_undelete" => {
            let mut args = Args::parse(params)?;
            let operation_id = args.take("operationId")?;
            let ids = args.take("ids")?;
            let handle = app.clone();
            let delete = method == "work_delete";
            off_main_thread(move || {
                if delete {
                    reply(crate::planning::work::bin::work_delete(
                        handle.clone(),
                        operation_id,
                        ids,
                    ))
                } else {
                    reply(crate::planning::work::bin::work_undelete(
                        handle.clone(),
                        operation_id,
                        ids,
                    ))
                }
            })
            .await?
        }
        "work_bin" => {
            let handle = app.clone();
            off_main_thread(move || reply(crate::planning::work::bin::work_bin(handle.clone())))
                .await?
        }
        "work_archive_list" => {
            let handle = app.clone();
            off_main_thread(move || {
                reply(crate::planning::work::bin::work_archive_list(
                    handle.clone(),
                ))
            })
            .await?
        }
        "work_description_versions" => {
            let mut args = Args::parse(params)?;
            let id = args.take("id")?;
            let handle = app.clone();
            off_main_thread(move || {
                reply(crate::planning::work::versions::work_description_versions(
                    handle.clone(),
                    id,
                ))
            })
            .await?
        }
        "work_description_restore" => {
            let mut args = Args::parse(params)?;
            let operation_id = args.take("operationId")?;
            let id = args.take("id")?;
            let expected_revision = args.take("expectedRevision")?;
            let version_id = args.take("versionId")?;
            reply(
                crate::planning::work::versions::work_description_restore(
                    app.clone(),
                    operation_id,
                    id,
                    expected_revision,
                    version_id,
                )
                .await,
            )
        }
        "work_favorite_set" => {
            let mut args = Args::parse(params)?;
            let operation_id = args.take("operationId")?;
            let kind = args.take("kind")?;
            let id = args.take("id")?;
            let on = args.take("on")?;
            reply(
                crate::planning::work::favorites::work_favorite_set(
                    app.clone(),
                    operation_id,
                    kind,
                    id,
                    on,
                )
                .await,
            )
        }
        "work_favorite_folder_save" => {
            let mut args = Args::parse(params)?;
            let operation_id = args.take("operationId")?;
            let save = crate::planning::work::favorites::FolderSave {
                id: args.take("id")?,
                name: args.take("name")?,
                index: args.take("index")?,
            };
            let handle = app.clone();
            off_main_thread(move || {
                reply(crate::planning::work::favorites::work_favorite_folder_save(
                    handle.clone(),
                    operation_id,
                    save,
                ))
            })
            .await?
        }
        "work_favorite_folder_delete" => {
            let mut args = Args::parse(params)?;
            let operation_id = args.take("operationId")?;
            let id = args.take("id")?;
            let handle = app.clone();
            off_main_thread(move || {
                reply(
                    crate::planning::work::favorites::work_favorite_folder_delete(
                        handle.clone(),
                        operation_id,
                        id,
                    ),
                )
            })
            .await?
        }
        "work_favorite_move" => {
            let mut args = Args::parse(params)?;
            let operation_id = args.take("operationId")?;
            let moving = crate::planning::work::favorites::FavoriteMove {
                entry: args.take("entry")?,
                into: args.take("into")?,
                index: args.take("index")?,
            };
            let handle = app.clone();
            off_main_thread(move || {
                reply(crate::planning::work::favorites::work_favorite_move(
                    handle.clone(),
                    operation_id,
                    moving,
                ))
            })
            .await?
        }
        "work_favorites" => {
            let handle = app.clone();
            off_main_thread(move || {
                reply(crate::planning::work::favorites::work_favorites(
                    handle.clone(),
                ))
            })
            .await?
        }
        "work_subscribe" => {
            let mut args = Args::parse(params)?;
            let operation_id = args.take("operationId")?;
            let ids = args.take("ids")?;
            let on = args.take("on")?;
            let handle = app.clone();
            off_main_thread(move || {
                reply(crate::planning::work::inbox::work_subscribe(
                    handle.clone(),
                    operation_id,
                    ids,
                    on,
                ))
            })
            .await?
        }
        "work_subscriptions" => {
            let handle = app.clone();
            off_main_thread(move || {
                reply(crate::planning::work::inbox::work_subscriptions(
                    handle.clone(),
                ))
            })
            .await?
        }
        "work_inbox" => {
            let mut args = Args::parse(params)?;
            let unread_only: Option<bool> = args.take("unreadOnly")?;
            let snoozed: Option<bool> = args.take("snoozed")?;
            let archived: Option<bool> = args.take("archived")?;
            let priority_only: Option<bool> = args.take("priorityOnly")?;
            let filter: Option<crate::planning::work::inbox::InboxFilter> = args.take("filter")?;
            let shown = crate::planning::work::inbox::Shown {
                unread_only: unread_only.unwrap_or(false),
                snoozed: snoozed.unwrap_or(false),
                archived: archived.unwrap_or(false),
                priority_only: priority_only.unwrap_or(false),
                by_task: false,
            };
            let handle = app.clone();
            off_main_thread(move || {
                reply(crate::planning::work::inbox::work_inbox(
                    handle.clone(),
                    shown,
                    filter.unwrap_or_default(),
                ))
            })
            .await?
        }
        "work_inbox_settings" => {
            let handle = app.clone();
            off_main_thread(move || {
                reply(crate::planning::work::inbox_settings::work_inbox_settings(
                    handle.clone(),
                ))
            })
            .await?
        }
        "work_inbox_settings_save" => {
            let mut args = Args::parse(params)?;
            let operation_id: String = args.take("operationId")?;
            let change: crate::planning::work::inbox_settings::InboxSettingsChange =
                args.take("change")?;
            let handle = app.clone();
            off_main_thread(move || {
                reply(crate::planning::work::inbox_settings::save_as(
                    &handle,
                    &operation_id,
                    &change,
                ))
            })
            .await?
        }
        "work_follow" => {
            let mut args = Args::parse(params)?;
            let operation_id: String = args.take("operationId")?;
            let kind: crate::planning::work::inbox::SubjectKind = args.take("kind")?;
            let id: String = args.take("id")?;
            let on: bool = args.take("on")?;
            let handle = app.clone();
            off_main_thread(move || {
                reply(crate::planning::work::follows::follow_as(
                    &handle,
                    &operation_id,
                    kind,
                    &id,
                    on,
                ))
            })
            .await?
        }
        "work_follows" => {
            let handle = app.clone();
            off_main_thread(move || {
                reply(crate::planning::work::follows::work_follows(handle.clone()))
            })
            .await?
        }
        "work_subject_reminders" => {
            let handle = app.clone();
            off_main_thread(move || {
                reply(crate::planning::work::routines::subject_reminders_read(
                    &handle,
                ))
            })
            .await?
        }
        "work_subject_reminder_set" => {
            let mut args = Args::parse(params)?;
            let operation_id: String = args.take("operationId")?;
            let kind: crate::planning::work::inbox::SubjectKind = args.take("kind")?;
            let id: String = args.take("id")?;
            let at_ms: Option<i64> = args.take("atMs")?;
            let handle = app.clone();
            off_main_thread(move || {
                reply(crate::planning::work::routines::subject_reminder_set_as(
                    &handle,
                    crate::planning::work::types::WorkActor::Me,
                    None,
                    &operation_id,
                    kind,
                    &id,
                    at_ms,
                ))
            })
            .await?
        }
        "work_updates" => {
            let mut args = Args::parse(params)?;
            let filter: Option<crate::planning::work::feed::FeedFilter> = args.take("filter")?;
            let limit: Option<usize> = args.take("limit")?;
            let handle = app.clone();
            off_main_thread(move || {
                reply(crate::planning::work::feed::work_updates(
                    handle.clone(),
                    filter.unwrap_or_default(),
                    limit,
                ))
            })
            .await?
        }
        "work_feeds" => {
            let handle = app.clone();
            off_main_thread(move || reply(crate::planning::work::feed::work_feeds(handle.clone())))
                .await?
        }
        "work_feed_save" => {
            let mut args = Args::parse(params)?;
            let operation_id: String = args.take("operationId")?;
            let id: Option<String> = args.take("id")?;
            let name: String = args.take("name")?;
            let filter: crate::planning::work::feed::FeedFilter = args.take("filter")?;
            let handle = app.clone();
            off_main_thread(move || {
                reply(crate::planning::work::feed::feed_save_as(
                    &handle,
                    &operation_id,
                    id.as_deref(),
                    &name,
                    &filter,
                ))
            })
            .await?
        }
        "work_feed_delete" => {
            let mut args = Args::parse(params)?;
            let operation_id: String = args.take("operationId")?;
            let id: String = args.take("id")?;
            let handle = app.clone();
            off_main_thread(move || {
                reply(crate::planning::work::feed::feed_delete_as(
                    &handle,
                    &operation_id,
                    &id,
                ))
            })
            .await?
        }
        "work_inbox_mark" => {
            let mut args = Args::parse(params)?;
            let operation_id = args.take("operationId")?;
            let ids = args.take("ids")?;
            let mark: String = args.take("mark")?;
            let until_ms = args.take("untilMs")?;
            let handle = app.clone();
            off_main_thread(move || {
                reply(crate::planning::work::inbox::work_inbox_mark(
                    handle.clone(),
                    operation_id,
                    ids,
                    &mark,
                    until_ms,
                ))
            })
            .await?
        }
        "work_inbox_mark_task" => {
            let mut args = Args::parse(params)?;
            let operation_id: String = args.take("operationId")?;
            let task_id: String = args.take("taskId")?;
            let handle = app.clone();
            off_main_thread(move || {
                reply(crate::planning::work::inbox::mark_task_read(
                    &handle,
                    &operation_id,
                    &task_id,
                ))
            })
            .await?
        }
        other => Err(Fault::unknown_method(other)),
    }
}
