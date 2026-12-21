# MCP server

`tools/sona-mcp` is a stateless stdio server over the same CLI flags. It runs no
separate query or mutation logic. Register it with:

```bash
claude mcp add sona -- bun /absolute/path/to/sona/tools/sona-mcp/src/index.ts
```

| Tool                              | Arguments                                                    |
| --------------------------------- | ------------------------------------------------------------ |
| `sona_search`                     | `query`, `scope?`, `limit?`                                  |
| `sona_meetings`                   | `last?` or `from` + `to`                                     |
| `sona_meeting`, `sona_transcript` | `meeting_id`                                                 |
| `sona_action_items`               | `status?`, `side?` (`mine` or `waiting`), `after?`, `limit?` |
| `sona_people`                     | `name`, `limit?`                                             |
| `sona_person_catch_up`            | `person_id`, `since_utc_ms?`                                 |
| `sona_person_changes`             | `person_id`, `since_utc_ms`                                  |
| `sona_upcoming`, `sona_plans`, `sona_bookmarks`, `sona_notes` | `limit?`                               |
| `sona_roster`                     | `meeting_id`                                                 |
| `sona_place`                      | `meeting_id`, `limit?`                                       |
| `sona_note`, `sona_note_versions` | `note_id`                                                    |
| `sona_note_context`               | `query`, `limit?`                                            |
| `sona_note_diff`                  | `note_id`, `from_version`, `to_version?`                     |
| `sona_ask_pack`                   | `question`, `folder?`                                        |
| `sona_documents`                  | `person?` or `meeting_id?`                                   |
| `sona_planning_link_source`       | `target`, `kind` (meeting, note, loop), `source_id`, `at_seconds?`, `dry_run?` — writes |
| `sona_document_add`               | `path`, `meeting_id?`, `dry_run?` — writes                   |
| `sona_meeting_import` *(opt-in)*  | `path`, `dry_run?` — writes                                  |
| `sona_document_delete`            | `document_id`, `dry_run?` — writes, cannot be undone         |
| `sona_stats`                      | none                                                         |
| `sona_events`                     | `after?`, `limit?`                                           |
| `sona_loop_resolve`               | `loop_id` — writes                                           |
| `sona_work_list`                  | filters, `filter?` (`{field, op, values}` conditions), `ready?`, `limit?` |
| `sona_work_get`                   | `task`                                                       |
| `sona_work_counts`                | `limit?`                                                     |
| `sona_work_export` (opt-in)       | `directory`, list filters — writes `S-12.md` files           |
| `sona_work_create`                | `title`, fields — writes                                     |
| `sona_work_update`                | `tasks`, fields, `parent?` (`null` clears), `dry_run?` — writes |
| `sona_work_claim`                 | `task`, `dry_run?` — writes                                  |
| `sona_task_save`                  | `task?` (left out: makes a task), `patch` (`{field, op?, value?, anchor?}` steps), `expected_revision?`, `dry_run?` — writes |
| `sona_session_start`              | `task` — writes                                              |
| `sona_session_activity`           | `session`, `type`, `body?`, `action?`, `parameter?`, `result?`, `options?`, `ephemeral?`, `plan?` — writes |
| `sona_session_plan`               | `session`, `plan` (`{content, status}` steps) — writes       |
| `sona_session_heartbeat`          | `session` — writes                                           |
| `sona_session_get`                | `session`                                                    |
| `sona_session_list`               | `task?`, `open?`, `agent?`                                   |
| `sona_session_stop` *(opt-in)*    | `session` — writes                                           |
| `sona_work_changes`               | `since?`, `limit?`                                           |
| `sona_settings`                   | none                                                         |
| `sona_setting`                    | `key`, `value`, `provider?`, `dry_run?` — writes             |
| `sona_setting_reset` *(opt-in)*   | `target` (`shortcut` or `replacements`), `id?`, `dry_run?` — writes, takes away |
| `sona_mode_save`, `sona_mode_reorder` | `mode` (JSON) or `modes`, `dry_run?` — writes            |
| `sona_mode_delete`, `sona_prompt_delete` *(opt-in)* | `mode` or `id`, `dry_run?` — writes, takes away |
| `sona_mode_rule_remove` *(opt-in)* | `mode`, `app` or `website`, `match?`, `dry_run?` — writes, takes away |
| `sona_prompt_save`                | `name`, `prompt`, `id?`, `dry_run?` — writes                 |
| `sona_vocabulary`                 | `mode?`                                                      |
| `sona_vocabulary_add`             | `spoken`, `written`, `mode?`, `dry_run?` — writes            |
| `sona_vocabulary_remove` *(opt-in)* | `spoken`, `mode?`, `dry_run?` — writes, takes away         |
| `sona_vocabulary_csv`             | `file`, `mode?`, `dry_run?` — writes                         |
| `sona_heard_words`                | none                                                         |
| `sona_meeting_words`              | none                                                         |
| `sona_snippet_save`, `sona_snippet_enable` | `trigger`, `text`, `id?`, `off?` or `id`, `off?`; `dry_run?` — writes |
| `sona_rewrite_save`, `sona_rewrite_enable` | `spoken`, `written`, `off?` or `spoken`, `off?`; `dry_run?` — writes |
| `sona_emoji_save`                 | `spoken`, `emoji`, `dry_run?` — writes                       |
| `sona_persona_sample_save`        | `text`, `id?`, `dry_run?` — writes                           |
| `sona_snippet_delete`, `sona_rewrite_delete`, `sona_emoji_delete`, `sona_persona_sample_delete` *(opt-in)* | `id` or `spoken`, `dry_run?` — writes, takes away |
| `sona_workflows`                  | `runs?`, `workflow?`, `limit?`, `trend?`                     |
| `sona_workflow_enable`            | `workflow`, `off?`, `dry_run?` — writes                      |
| `sona_saved_prompts`, `sona_evening`, `sona_connections` | none                              |
| `sona_saved_prompt_runs`          | `meeting_id`, `person` or `series_meeting_id`                |
| `sona_sync`                       | `meeting_id?`                                                |
| `sona_saved_prompt_save`          | `name`, `body`, `about`, `schema?`, `id?`, `dry_run?` — writes |
| `sona_saved_prompt_delete` *(opt-in)* | `id`, `dry_run?` — writes, takes away                    |
| `sona_series`                     | `meeting_id`                                                 |
| `sona_series_template`            | `meeting_id`, `template?` or `custom?`, `dry_run?` — writes  |
| `sona_series_digest`              | `meeting_id`, `off?`, `dry_run?` — writes                    |
| `sona_filing`                     | `suggestion`, `decline?` or `title?`, `people?` or `no_people?`, `no_place?`; `dry_run?` — writes |
| `sona_automation_list`            | none — automations, not meeting commitments                  |
| `sona_automation_show`            | `automation`                                                 |
| `sona_automation_save`            | `name`, `automation?`, `prompt?`, `schedule?` + `first_run?`, `timezone?`, `days?` or `on?`, `to?`, `label?`; `if_label?`, `if_project?`, `if_status?`, `tools?` (lists, `[]` clears), `dry_run?` — writes |
| `sona_automation_run` *(opt-in)*  | `automation`, `dry_run?` — writes                            |
| `sona_automation_enable`, `sona_automation_disable` | `automation`, `dry_run?` — writes          |
| `sona_automation_restore_version` | `automation`, `version`, `dry_run?` — writes                 |
| `sona_automation_delete` *(opt-in)* | `automation`, `dry_run?` — deletes                         |
| `sona_work_done`                  | `tasks`, `evidence?`, `dry_run?` — writes                    |
| `sona_work_triage`                | `tasks`, `decision`, `of?`, `reason?` (decline), `dry_run?` — writes |
| `sona_work_triage_suggestions`    | `task?` — each suggestion's id, value and reason              |
| `sona_work_suggestion_accept`, `sona_work_suggestion_dismiss` | `id`, `dry_run?` — writes        |
| `sona_work_templates`             | none                                                         |
| `sona_work_template_save`         | `name`, `template?`, fields, `due_in_days?`, `subtasks?`, `dry_run?` — writes |
| `sona_work_template_use`          | `template`, `title?`, `due?`, `dry_run?` — writes            |
| `sona_work_template_delete`       | `template`, `dry_run?` — deletes                             |
| `sona_work_remind`                | `task`, `when` (`none` clears), `dry_run?` — writes          |
| `sona_work_reminders`             | `due?`                                                       |
| `sona_work_label_group`, `sona_work_label_retire` (opt-in) | `label`, `group` or `restore?`, `dry_run?` — writes |
| `sona_work_label_scope` (opt-in)  | `label`, `scope` (all, tasks, projects), `dry_run?` — writes |
| `sona_subtask_create`             | `parent`, `titles` (a list), `owner?`, `priority?`, `dry_run?` — writes |
| `sona_comment_list`               | one of `task`, `project` (+ `milestone?`), `meeting`, `note`; `limit?`, `cursor?` |
| `sona_comment_save`               | `body`; `id`, or one of `task`, `project` (+ `milestone?`), `meeting`, `note`; `reply_to?`, `dry_run?` — writes |
| `sona_comment_resolve`            | `id`, `reopen?`, `dry_run?` — writes                         |
| `sona_comment_delete`             | `id`, `dry_run?` — writes                                    |
| `sona_task_attachments`           | `task`                                                       |
| `sona_task_attach`                | `task`, `path` or `url`, `title?`, `subtitle?`, `metadata?`, `comment?`, `dry_run?` — writes |
| `sona_task_detach`                | `task`, `id`, `dry_run?` — writes                            |
| `sona_work_ask`                   | `question`                                                   |
| `sona_work_take`                  | `question`, `lines`, `dry_run?` — writes                     |
| `sona_work_say`                   | `words`, `dry_run?` — writes                                 |
| `sona_project_list`               | `all?`, `trashed?`, `update_before?`                         |
| `sona_project_get`                | `project_id`                                                 |
| `sona_project_detail`             | `project`                                                    |
| `sona_project_history`            | `project`, `limit?`                                          |
| `sona_project_save`               | `name`, `project?`, `details?`, `summary?`, `status?`, `status_name?`, `priority?`, `lead?`, `members?`, `start?`, `start_resolution?`, `target?`, `target_resolution?`, `hue?`, `icon?`, `labels?`, `links?`, `patch?`, `dry_run?` — writes |
| `sona_project_status_list`        | —                                                            |
| `sona_project_status_save`        | `name`, `category?` (required for new statuses), `status?`, `description?`, `hue?`, `dry_run?` — writes |
| `sona_project_status_delete`      | `name`, `dry_run?` — writes                                  |
| `sona_project_delete`             | `project`, `restore?`, `dry_run?` — writes                   |
| `sona_project_archive`            | `project`, `restore?` — writes                               |
| `sona_project_update_list`        | `project`, `limit?`, `cursor?`                               |
| `sona_project_update_save`        | `project` + `health` + (`body` or `draft:true`), or `id` + `health?` + `body?`; `dry_run?` — writes |
| `sona_project_update_delete`      | `id`, `dry_run?` — writes                                    |
| `sona_milestone_list`             | `project`                                                    |
| `sona_milestone_get`              | `project`, `milestone`                                       |
| `sona_milestone_save`             | `project`, `name`, `milestone?`, `target?`, `details?`, `status?` — writes |
| `sona_milestone_reorder`          | `project`, `milestones` (every one, in order), `dry_run?` — writes |
| `sona_milestone_delete`           | `project`, `milestone` — writes                              |
| `sona_milestone_to_project`       | `project`, `milestone`, `dry_run?` — writes                  |
| `sona_cycle_list`                 | `cycle?` (adds `target` per day), or `ics?` (calendar text); answers carry `capacity` and auto-add settings |
| `sona_cycle_save`                 | settings (`weeks?`, `start_weekday?`, `cooldown_weeks?`, `upcoming?`, `auto_add_started?`, `auto_add_completed?`), or `cycle` + `name?`/`start?`/`end?`, or `start_today` + `cycle?`, or `cycle` + `rollover`; `dry_run?` — writes |
| `sona_person_list`                | `query?`                                                     |
| `sona_person_save`                | `name`, `person?`, `aliases?`, `role?`, `org?`, `email?`, `notes?` — writes |
| `sona_person_merge`               | `person`, `into` — writes                                    |
| `sona_meeting_list`               | `since?`, `limit?`, `title?`, `status?` (ready, processing, failed), `folder?` |
| `sona_meeting_get`                | `meeting_id`, `transcript?`                                  |
| `sona_meeting_folders`            | none                                                         |
| `sona_meeting_folder_defaults` *(opt-in)* | `folder`, `template?`, `prompts?` or `no_prompts?`, `dry_run?` — writes |
| `sona_meeting_templates`          | none                                                         |
| `sona_meeting_template_save` *(opt-in)* | `name`, `sections`, `purpose?`, `template?`, `dry_run?` — writes |
| `sona_meeting_template_delete` *(opt-in)* | `template`, `dry_run?` — writes, takes away          |
| `sona_series_automations`         | none — meeting series, not automations                       |
| `sona_series_automation_runs`     | `meeting_id`                                                 |
| `sona_meeting_analytics`, `sona_meeting_people`, `sona_meeting_questions`, `sona_meeting_links`, `sona_context_suggestions` | `meeting_id` |
| `sona_meeting_question_forget` *(opt-in)* | `meeting_id`, `question_id`, `dry_run?` — writes, takes away |
| `sona_meeting_link_remove` *(opt-in)* | `meeting_id`, `link_id`, `dry_run?` — writes, takes away   |
| `sona_meeting_context` *(opt-in)* | `meeting_id`, `kind?`, `place?` + `lat?` + `lon?` or `no_place?`, `dry_run?` — writes |
| `sona_untracked_actions`          | `meeting_id?`                                                |
| `sona_call_name_dismiss` *(opt-in)* | `meeting_id`, `speaker`, `dry_run?` — writes               |
| `sona_document_marked_copy` *(opt-in)* | `document_id`, `meeting_id`, `out`, `dry_run?` — writes |
| `sona_dictation_receipts`         | `dictation_id`                                               |
| `sona_scratchpad_passage` *(opt-in)* | `meeting_id`, `line_id`, `excerpt`, `person?`, `body?`, `dry_run?` — writes |
| `sona_scratchpad_subject` *(opt-in)* | `subject_id`                                              |
| `sona_scratchpad_subject_delete` *(opt-in)* | `subject_id`, `dry_run?` — writes, takes away      |
| `sona_meeting_trash`              | none                                                         |
| `sona_meeting_notes`              | `meeting_id`                                                 |
| `sona_meeting_snapshots`          | `meeting_id`                                                 |
| `sona_meeting_heard_plans`        | `meeting_id`                                                 |
| `sona_meeting_search`             | `meeting_id`, `query`, `limit?`                              |
| `sona_said_search`                | `query`, `limit?`                                            |
| `sona_screen_text_search`         | `query`, `limit?`                                            |
| `sona_meeting_ledger`             | `meeting_id`, `out?`                                         |
| `sona_meetings_csv`               | `out?`                                                       |
| `sona_work_delegate`              | `task`, `to` (an agent, or `none`), `dry_run?` — writes      |
| `sona_work_day`                   | `day?`                                                       |
| `sona_work_day_plan`              | `tasks` (up to three, or `none`), `day?`, `dry_run?` — writes |
| `sona_work_keep`                  | `tasks`, `dry_run?` — writes                                 |
| `sona_work_brief`                 | `person`                                                     |
| `sona_work_talking_point_add`     | `person`, `text`, `dry_run?` — writes                        |
| `sona_work_talking_point_done`    | `id`, `undo?`, `dry_run?` — writes                           |
| `sona_meeting_loop_reopen`        | `loop_id`, `dry_run?` — writes                               |
| `sona_meeting_loop_assign`        | `loop_id`, `owner`, `dry_run?` — writes                      |
| `sona_planning_track_action`      | `loop_id`, `project`, `dry_run?` — writes                    |
| `sona_planning_dismiss_action`    | `loop_id`, `dry_run?` — writes                               |
| `sona_planning_restore_action`    | `loop_id`, `dry_run?` — writes                               |
| `sona_scratchpad_create`          | `body`, `dry_run?` — writes                                  |
| `sona_scratchpad_update_body`     | `note_id`, `body`, `dry_run?` — writes                       |
| `sona_scratchpad_set_pinned`      | `note_id`, `pinned`, `dry_run?` — writes                     |
| `sona_scratchpad_link`            | `note_id`, `kind` (meeting, person, note), `source_id`, `dry_run?` — writes |
| `sona_work_attachment_rename`     | `task`, `id`, `title`, `dry_run?` — writes                   |
| `sona_work_capture`               | `title`, `url`, `url_title?`, task fields, `dry_run?` — writes |

The tools in the last eighteen rows above are opt-in, and so are archiving,
links, cycles, labels, views, watches, comment deletes, attachment
removal, project archiving, the project bin, update deletes, milestone deletes,
project status name deletes, turning a milestone into a project
(`sona_project_status_delete`, `sona_milestone_to_project`)
and person merges, and the task bin, description history, favorites,
subscriptions and the inbox (`sona_work_delete`, `sona_work_bin`,
`sona_work_archive_list`, `sona_work_description_versions`,
`sona_work_description_version`, `sona_work_description_restore`,
`sona_work_favorite`/`unfavorite` with `kind` (task, project, view or
person) and `target`, `sona_work_favorites`,
`sona_work_favorite_folder_save`/`_folder_delete`, `sona_work_favorite_move`
with `into`, `top` or `position`, `sona_work_subscribe`/`unsubscribe`,
`sona_work_subscriptions`, `sona_work_inbox`, `sona_work_inbox_mark` with
`notifications` ids or `"all"`, `sona_work_digest` with `dry_run`): set `SONA_MCP_TOOLS=all`, or name the ones
to add, when registering the server. In project, milestone, person and cycle
saves a `null` field clears it. Project, update, milestone, cycle and person
writes are refused unless Agents' changes is on Apply; project saves, the bin,
updates, milestone order and cycle writes take `dry_run`, milestone and person
saves do not. Task export is CLI-only.
Source links and document adds and deletes (`sona_planning_link_source`,
`sona_document_add`, `sona_document_delete`) are opt-in too.
The meetings library writes are opt-in as well, each with `dry_run?`:
`sona_meeting_export` (`meeting_id`, `out`, `format?`), `sona_meeting_rename`,
`sona_meeting_delete`, `sona_meeting_restore`, `sona_meeting_delete_forever`,
`sona_meeting_folder_new`/`_rename`/`_delete`,
`sona_meeting_file`/`unfile`, `sona_meeting_note_add`/`_edit`/`_delete`,
`sona_meeting_my_notes`, `sona_meeting_action_done`,
`sona_meeting_snapshot_delete`, `sona_heard_plan_edit` and
`sona_heard_plan_not_now`. Deletes and `sona_meeting_my_notes` are marked
destructive.

`sona_project_detail` returns the latest update, `update_missing`, progress
(done 100, started 25, over scope), weekly history, the predicted finish,
each milestone's progress and `sources`, the notes, meetings and links linked
to the project (`available:false` for one it cannot open).
`sona_project_update_save` posts an update with a `health` and a Markdown
`body`, or `draft:true` for the body Sona writes from what moved since the
last one and the meetings linked to the project or its tasks since then,
never a meeting kept on this Mac (with `dry_run:true` it only shows the
draft); with `id` it edits the agent's own update. `sona_project_save`
takes `summary`, `status_name` (one from `sona_project_status_list`) and
`patch`, edits to the description or summary at an anchor.
`sona_project_history` lists what changed on a project, newest first.
`sona_project_delete` bins a
project for 30 days, `restore:true` takes it back. `filter` on
`sona_work_list` and `sona_work_view_save` is a list of conditions that must
all hold, such as `{"field":"due","op":"before","values":["today"]}`.

`sona_comment_save` without `id` comments on a `task`, a `project` (with
`milestone`, one of its milestones), a `meeting` or a `note` (or replies in a
thread with `reply_to`); with `id` it edits a comment the agent wrote. A
meeting the user keeps on this Mac answers not_found, its comments included.
The CLI reads the same with `sona work comments --project P [--milestone M]`,
`--meeting ID` or `--note ID`, and writes with `sona work comment add`. An agent
working a task it claimed comments what it is doing, what it found and what
is left. `sona_work_get` returns the task's parent, sub-tasks with done/total,
comment threads and attachments. `sona_task_attach` copies in a file by
absolute path (at most 50 MB) or keeps an http, https, mailto or sona link;
agents attach the artifacts they produce, never secrets, keys, tokens or
credentials. `metadata` keeps string key-value facts on it (a run's status,
a build number); attaching the same file or link again replaces them, only
for whoever attached it. `comment` puts it on one of that task's comments.

The result is the CLI JSON in one text block. Refusal messages lead with Sona's
code, and `data.code` preserves it. Consent failures also carry
`data.settingsPath`. `consent_required` maps to MCP InvalidRequest;
`invalid_request` and `not_found` to InvalidParams; unavailable storage and
execution failures to InternalError.
Tools also declare `readOnlyHint:true`, except loop resolution and the task,
project, update, milestone, cycle and person writes declare `false`; label,
view, milestone, update and project status name deletes, the project bin,
turning a milestone into a project, comment deletes, attachment removal and
person merges also declare `destructiveHint:true`.
The hints describe behavior; the CLI consent gate still makes the permission
decision before any corpus read.
