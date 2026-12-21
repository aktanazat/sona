# Tasks: patches, templates, inbox, planning, notes and documents

`save S-12 --patch-json '[{"field":"status","value":"in_progress"},{"field":"labels","op":"add","value":["bug"]},{"field":"description","op":"append","value":"Found it."}]' --expected-revision 7`
applies the steps in order, all or none: a bad step refuses the whole save
as `patch[n]`. Without a task, `save --patch-json '[{"field":"title","value":"Ship it"},…]'`
makes one. Steps `delegate`, `blocks`, `blocked_by`, `related` (op add or
remove), `duplicate_of`, `links` and `source` (a meeting id) are checked
first, then saved one by one after the fields; `--dry-run` shows them all.
`claim`, `duplicate`, `ask --take`, `watch` and `unwatch` take `--dry-run`
too. `changes --since CURSOR` follows every change to tasks, projects,
milestones, cycles, views, labels, project updates, notes, meetings Sona
took work from, comments and sessions in order, with `updated_from`,
`next_cursor` and `has_more`; a comment on a project, milestone, meeting or
note names it under `data.subject_kind` and `data.subject_id`, and a note's
text is not in the stream (read it with `note versions`). Anything tied to a
meeting kept on this Mac is left out. A cursor older than 30 days is refused
as expired, so read the tasks again and start from the newest.

Templates make the same task with its sub-tasks again: `template-save
"Weekly report" --title "Send the weekly report" --priority high --due-in 2
--repeat "every friday" --subtask "Gather the numbers" --subtask "Write it"`
saves one (saving a name that exists changes it; `--subtask ""` clears the
sub-tasks), `templates` lists them, `template-use "Weekly report" [--title]
[--due DAY]` makes the task and its sub-tasks, `template-delete` removes one.
`remind S-12 "tomorrow 9am"` sets when Sona reminds the user of a task (`none`
clears it); `reminders [--due]` lists them. `label-group bug Type` puts a
label in a group (`none` takes it out); `label-retire legacy` keeps it on its
tasks but out of pickers and new tags, `--restore` brings it back.
`label-scope bug tasks` keeps a label to tasks (`projects` to projects,
`all` both); narrowing one already on the other kind is refused.

`ask "what did Dana promise about pricing"` answers with the lines that say
it, numbered, from meetings, what they left open and dictations; `--take 1,3`
makes Triage tasks of those lines, each keeping its quote. `say` changes tasks
from plain words: `say "push everything not urgent to monday" --dry-run`
shows what would move, the same words without `--dry-run` move it. Without a
who it means the user's own open work. `watch pricing` tells the user when a
meeting or dictation says the word; `watches` lists them, `unwatch` stops one.

```bash
sona work delete S-4 [S-5…]          # to the bin; restore within 30 days, then gone
sona work restore S-4                # out of the bin as it was, or out of the archive
sona work bin                        # deleted tasks with days_left
sona work archive-list               # archived and deleted tasks
sona work description-versions S-4   # every description, newest first, current marked
sona work description-version <ID>
sona work description-restore <ID>  # proposed while changes wait for the user
sona work favorite S-4 | --project "Q1 launch" | --view "Open work" | --person Danny
sona work unfavorite …; sona work favorites   # sidebar order, folders with theirs
sona work favorite-folder-save --name Launch [--position 1]   # new folder
sona work favorite-folder-save --folder Launch --name Q1 | --position 2
sona work favorite-folder-delete Launch     # its favorites stay at the top
sona work favorite-move S-4 --into Launch | --top | --position 2
sona work subscribe S-4; sona work unsubscribe S-4; sona work subscriptions
sona work inbox [--unread] [--snoozed] [--archived]
sona work inbox-mark <ID…> --mark read|unread|archive|unarchive|snooze [--until tomorrow]
sona work inbox-mark --all --mark read      # every unread one
sona work inbox-mark --all --mark archive   # clears every read one
sona work digest [--dry-run]                # the weekly project digest over the last 7 days, posted to the inbox
sona work setting project-digest true|false; sona work setting project-digest-day monday
```

The inbox is the user's: status changes, comments, mentions (`@me` or their
name) and assignments that Sona or agents made on tasks they follow, any other
field an agent changed (`changed`, with `field`: due, priority, details,
owner, labels, reminder and so on), a reminder firing (`reminder`), open work
they owe coming due today (`due`), and an automation run that finished or
failed (`automation`, with its name and error; `task` is null when the run was
about no task), and the weekly project digest (`digest`, `task` null, with
`digest` holding each planned, active or paused project's status, latest
update, tasks done that week and risks; Sona posts it at 9 on the day
`project-digest-day` names, and `sona work digest` posts one now). Work from
meetings kept on this Mac stays out of it. Each of these posts once, however
often Sona restarts. The
list comes with an `unread` count. Creating a task, being made its owner or
being mentioned subscribes them. The user's own changes never notify. Each of
these writes takes `--dry-run`, `--operation-id` and `--agent` and, except the
description restore, refuses unless Agents' changes is on Apply.

Work raised in a meeting kept on this Mac never appears. While the
conversations can't be opened, every answer leaves out all work from meetings
and says `conversations_available:false`; choosing a person as owner then
refuses with `unavailable`.

Organizing the day, hand-offs and meetings:

```bash
sona work delegate S-12 --to "Codex"           # shows Codex on it; prints the prompt to paste
sona work delegate S-12 --take-back
sona work day                                  # today's focus, up to three
sona work focus S-12 S-7 S-3 [--day tomorrow]  # replaces the day's picks; --clear empties it
sona work list --stale                         # open work untouched for 30 days
sona work keep S-4                             # still stands: leaves the stale list
sona work list --status triage --source meeting,dictation
sona work list --search "deposit"             # title, details or comments; S-12 names one task
sona work list --where "high priority bugs due this week that are mine"   # words read as filters; prints what it could not read
sona work list --where "completed from Nov 2 to Nov 6 estimate 4 for Dana"  # done in that span, 4 points, work for Dana
sona work list --parent S-12                   # the sub-tasks of S-12; --parent none for top-level work
sona work subtask S-12 --from-checklist        # one sub-task per open "- [ ]" line of S-12's description, then strips them
sona work setting auto-close-parents true      # a task closes as done once its sub-tasks are done
sona work setting close-subtasks-with-parent true   # closing a task closes its open sub-tasks the same way
sona work setting start-parent-with-subtask true    # starting a sub-task starts its backlog or todo parent
sona work setting auto-close-stale-days 60          # or off: untouched open tasks close as canceled
sona work setting auto-archive-days 30              # or off: finished tasks, projects and ended cycles archive
sona work setting triage-auto-apply project,owner   # or off: Triage fills these when every similar task agrees
sona work list --cycle current --cycle-scope added   # work added after the cycle began; planned for the rest
sona work update S-12 --estimate 3 --for "Dana Reyes"   # points 0 to 64; the person owed it; none clears either
sona work list --for "Dana Reyes"            # work owed to Dana, whoever owns it
sona work list --completed last_week          # work marked done last week; also today, yesterday, this_week, this_month, YYYY-MM-DD
sona work cycles --ics > cycles.ics            # every cycle as all-day calendar events; `work cycles` also gives capacity
sona work cycle-settings --auto-add-completed true   # done work with no cycle joins one; --auto-add-started too
sona work list --order-by created --limit 20   # newest first; also priority (default), due, updated, manual
sona work list --limit 20 --cursor <NEXT_CURSOR>   # the next page; keep the same filters
sona work list --json --fields title,status,due_date   # id and handle always come
sona work snooze S-12 --until later-today      # the next hour three hours from now
sona work brief "Dana Reyes"                   # owed both ways, talking points, last time
sona work talking-point "Dana Reyes" "ask about the pricing page"
sona work talking-point-done <POINT_ID> [--undo]
sona work loop-reopen <LOOP_ID>                # a resolved or dropped meeting loop
sona work loop-owner <LOOP_ID> --owner Dana    # or --owner none
sona work speaker-assign <MEETING_ID> "Speaker 2" --person "Dana Reyes"
sona work speaker-assign <MEETING_ID> <SPEAKER_ID> --new "Lee Park"   # adds the person
sona work speaker-assign <MEETING_ID> "Dana Reyes" --undo            # marks the speaker unknown
sona work speaker-assign <MEETING_ID> "Speaker 2" --person "Dana Reyes" --same-voice   # names the voice in its other unnamed meetings too
sona work speaker-voices <MEETING_ID>          # voice suggestions, same-voice meetings, names voice matching gave
sona work speaker-confirm <MEETING_ID> "Speaker 2"     # takes voice matching's suggestion
sona work speaker-voice-undo <MEETING_ID> "Dana Reyes" # gives back the name voice matching replaced
sona work speaker-rename <MEETING_ID> "Speaker 2" "Dana"    # the name the transcript shows; voice samples stay
sona work speaker-merge <MEETING_ID> "Speaker 3" --into "Dana"   # moves the lines; deletes Speaker 3's voice samples
sona work line-edit <MEETING_ID> <SEGMENT_ID> "We ship on Monday."   # segment_id from sona --transcript ID --json
sona work corrections "Dana Reyes"            # how Sona fixes what it hears from Dana; reads only
sona work correction-add <MEETING_ID> <SEGMENT_ID> --heard "Sauna" --fix "Sona" [--kind name] [--context conversation | --around "the app"]
sona work correction-edit "Dana Reyes" <CORRECTION_ID> [--fix "…"] [--pause | --resume]
sona work correction-remove "Dana Reyes" <CORRECTION_ID>
sona work dictations [--search "pricing"] [--limit 20] [--before <ID>]   # dictation history, newest first
sona work dictation-save <ID> [--unsave]
sona work dictation-delete <ID>               # the entry and its recording; cannot be undone
sona work dictation-receipts <ID>             # each run it went through: mode, model, context, delivery; no words
sona work action-track <LOOP_ID> --project "Q1 launch"   # a meeting action with no task
sona work action-dismiss <LOOP_ID>             # not work; action-restore asks again
sona work attachment-rename S-12 <ATTACHMENT_ID> --title "Signed contract"
sona work attach S-12 https://ci.example/run/9 --meta status=green --meta run=9   # same link again replaces its metadata
sona work attach S-12 ~/Desktop/trace.png --comment <COMMENT_ID>   # the file goes on that comment of S-12
sona work create "Reply to Lee" --source-url https://mail.example/thread/9
sona work note-new "Pricing: keep the free tier"
sona work note-new "Launch notes" --task S-12     # or --project NAME, --cycle current|next|N: files it as a document of it
sona work note-link <NOTE_ID> --cycle current     # file an existing note under a cycle; note-unlink --cycle takes it off
sona work note-edit <NOTE_ID> --body "…"       # the old body stays as a version
sona work note-pin <NOTE_ID> [--unpin]
sona work note-link <NOTE_ID> --meeting <MEETING_ID>   # or --person ID, --note ID
sona work note-unlink <NOTE_ID> --meeting <MEETING_ID> # takes a source off the note
sona work note-delete <NOTE_ID>                # the note and its versions; cannot be undone
sona work note-restore <NOTE_ID> <VERSION_ID>  # versions: sona --note-versions <NOTE_ID>
sona work note-passage <MEETING_ID> <SEGMENT_ID> --excerpt "keep the free tier" [--person "Dana Reyes"] [--body "…"]   # the transcript's Save passage
sona work personal --agent "Codex"             # personal documents shared with you, with your role (view, comment, edit)
sona work personal-show <NOTE_ID> --agent "Codex"   # one of them: words, your role, who else it is shared with
sona work personal-new "Draft offer for Dana" --agent "Codex"   # private to the user; you get the edit role
sona work personal-share <NOTE_ID> --with "Claude Code" --role comment --agent "Codex"   # --role none takes them off; needs edit
sona work personal-move <NOTE_ID> --project "Hiring" --agent "Codex"   # or --task, --cycle: an ordinary note now; sharing ends
sona work personal-private <NOTE_ID> --agent "Codex"   # a filed note back to personal, shared with you at edit
sona work subjects                             # read-only
sona work subject-new "Pricing"
sona work subject-note <SUBJECT_ID> <NOTE_ID> [--current | --remove]
sona work subject <SUBJECT_ID>                 # its current note and every note under it
sona work subject-delete <SUBJECT_ID>          # the subject only; its notes stay
sona work source-link S-12 --meeting <MEETING_ID> [--at 95]   # or --note ID, --loop ID; a project by name
sona work ask-pack "what did Dana say about pricing" [--folder "Sales"]
sona work docs [--person "Dana Reyes" | --meeting <MEETING_ID>]
sona work doc-add ~/Downloads/contract.pdf [--meeting <MEETING_ID>]
sona work meeting-import ~/Downloads/standup.sona   # a meeting someone shared; --dry-run shows it first
sona work doc-delete <DOCUMENT_ID>
```

Each takes `--dry-run`, `--operation-id` and `--agent`, and each refuses
unless Agents' changes is on Apply: nothing here is proposed for later. A
change already made answers `replayed:true`. Loop changes and speaker names
are filed in the meeting's history as the user's. Note writes touch notes
only.

`speaker-assign` does what the transcript's speaker menu does. It never
remembers the voice: saving a voice profile stays a consent step the user
takes in the app. Changing who a named speaker is, and `--undo`, delete the
voice samples Sona kept from that speaker, as the app does; `--undo` leaves
the speaker reading Unknown, not their old "Speaker 2" label, and the person
keeps the meeting on their page. A meeting kept on this Mac answers
`not_found`.

`correction-add` teaches from a line whose speaker is already a confirmed
person; the correction is theirs and applies to their other lines. Corrections
taught in a meeting kept on this Mac stay out of `corrections`. `dictations`
needs only External access, the same grant as `--query --scope dictations`.
Transcribing or processing a dictation again stays in the app, which holds
the models.

The planner's buttons, from the terminal:

```bash
sona work parse "call Dana friday p1 #design" [--spoken] [--plain friday]   # reads only
sona work book S-12                            # next free working hour in the "Sona" calendar
sona work unbook S-12
sona work nudged S-12                          # asked the person today; back in a week
sona work watch-task pricing --line 2          # a Triage task from a heard line
sona work link-suggestions [--all]             # reads only
sona work link-accept <SUGGESTION_ID>          # or link-dismiss
sona work triage-suggestions [S-12]            # reads only: project, labels, owner, similar tasks, each with why
sona work triage-rules                         # routing rules and the fields Sona fills by itself; reads only
sona work triage-rule-save invoice --project Billing   # --match words|meeting|folder, --label, --owner, --rule ID
sona work triage-rule-delete <RULE_ID>
sona work triage-applied                       # fields Sona filled by itself in Triage; reads only
sona work triage-undo <CHANGE_ID>              # puts the field back and stops that suggestion
sona work housekeeping-undo <NOTICE_ID>        # puts back what one housekeeping or sub-task notice closed or archived
sona work suggestion-accept <SUGGESTION_ID>    # a field change waits for the user unless Agents' changes is on Apply
sona work suggestion-dismiss <SUGGESTION_ID>   # stays dismissed; refused unless Agents' changes is on Apply
sona work calendar [--from 2026-03-02] [--to 2026-03-08]   # reads only
sona work timeline [--from 2026-11-01] [--to 2027-01-31]   # projects start to target, with milestones and dependencies; reads only
sona work insights [--days 30] [--project Sona] [--label bug] [--owner me]   # lead time and triage time, median and p90; reads only
sona work trend [--range 7|30|180]             # dictation and meeting totals by day
sona work today                                # Home's Today strip; reads only
sona work plan-accept --draft-file plan.json   # or --draft-file - (stdin), or --draft '{…}'
sona work view-save "Mine" --show-empty-groups false --properties id,due,owner
sona work view-save "Board" --layout board --group-by label --sub-group-by priority --show-sub-tasks false --hidden-columns status:done,status:canceled   # group-by also cycle, milestone; order-by also status; --hidden-columns '' shows them all
sona work move S-12 S-14 --top                 # or --bottom, --before S-3, --after S-3: the manual order --order-by manual reads
```

Writes take `--dry-run`, `--operation-id` and `--agent`. `book`, `unbook`,
`nudged` and the link decisions refuse unless Agents' changes is on Apply;
`watch-task` lands its task in Triage either way. `book` needs calendar
actions on in Settings > Connections and Calendar access for the process
running `sona`. Link suggestions drawn from a meeting kept on this Mac never
show, and `today` counts none of them. `plan-accept` takes the draft Plan
with Sona makes (goal, sources, project, milestones, tasks,
linkedCommitments, camelCase). An agent may write one itself with `sources`
and every `citations` list empty; only the app's planner can fill sources
in. A draft of another shape is refused with what is wrong. The app's own suggestion
run, Plan with Sona drafts and note synthesis run Sona's local model inside
the app, so they stay in the app.

`source-link` does what a task's or project's Sources section does; a source
already linked answers `replayed:true`, and the link names no author.
`ask-pack` returns the evidence the app's Ask hands its model: answer from it
and cite its links; Sona runs no model for it. `docs --meeting` adds, per
document, what was said in the meeting that differs from what it says.
`doc-add` reads .txt, .md, .markdown and .pdf files; `doc-delete` cannot be
undone. Documents added to a meeting kept on this Mac never appear, and that
meeting answers `not_found`. `ask-pack` and `docs` only read, and take no
write flags.
