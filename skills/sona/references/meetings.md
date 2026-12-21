# Meetings library and shared pages

## Meetings library

What the meetings list and an open meeting do, without the window:

```sh
sona work meetings --title pricing --status ready --folder "Q3"   # search box, status filter, folder chip
sona work meeting-rename <MEETING_ID> "Pricing sync"
sona work meeting-delete <MEETING_ID>                   # to the trash for 30 days; answers its trash_id
sona work meeting-trash                                 # what the app's Trash shows
sona work meeting-restore <TRASH_ID>                    # back where it was, filed again
sona work meeting-delete-forever <TRASH_ID>             # gone for good, audio too
sona work folders
sona work folder-new "Q3"
sona work folder-rename "Q3" "Q3 deals"
sona work folder-delete "Q3 deals"                    # meetings stay, the folder goes
sona work folder-add <MEETING_ID> --folder "Q3"        # folder-remove takes it out
sona work folder-defaults "Q3" --template one-on-one --prompt "Risks"   # --no-prompts or --template none clears; folders shows them
sona work meeting-notes <MEETING_ID>                    # notes, my notes, typed notes, numbered action items
sona work meeting-note-add <MEETING_ID> "Follow up on SSO" [--at 95]
sona work meeting-note-edit <MEETING_ID> <NOTE_ID> "Follow up on SSO by Friday"
sona work meeting-note-delete <MEETING_ID> <NOTE_ID>
sona work my-notes <MEETING_ID> "whole text"           # replaces the user's own notes
sona work action-done <MEETING_ID> 2 [--undo]
sona work snapshots <MEETING_ID>
sona work snapshot-delete <MEETING_ID> <SNAPSHOT_ID>
sona work heard-plans <MEETING_ID>
sona work heard-plan-edit <PLAN_ID> --start "2026-11-20 15:00" --people "Dana,Lee" --place ""
sona work heard-plan-not-now <PLAN_ID>
sona work said "pricing" [--limit 20]                  # what the user said, across meetings
sona work screen-text "invoice" [--limit 20]            # text read off the screen in meetings
sona work meeting-search <MEETING_ID> "renewal"
sona work meeting-export <MEETING_ID> --format json --out /abs/path/meeting.json
sona work meeting-ledger <MEETING_ID> [--out /abs/path/ledger.html]
sona work meetings-csv [--out /abs/path/meetings.csv]
sona work meeting-analytics <MEETING_ID>               # talk share, turns, longest monologue, tracker hits
sona work meeting-people <MEETING_ID>                  # what came before with each person in it
sona work meeting-questions <MEETING_ID>               # meeting-question-forget <MEETING_ID> <QUESTION_ID> forgets one
sona work meeting-links <MEETING_ID>                   # meeting-link-remove <MEETING_ID> <LINK_ID> removes one
sona work meeting-context <MEETING_ID> --kind in-person --place "Blue Bottle" --lat 37.78 --lon -122.41   # or --no-place
sona work context-suggestions <MEETING_ID>             # what the recording may be; filing decides one
sona work untracked [<MEETING_ID>]                     # commitments no task tracks; action-track takes the loop_id
sona work call-name-dismiss <MEETING_ID> "Speaker 2"   # turn down the name the call offered
sona work doc-marked-copy <DOCUMENT_ID> --meeting <MEETING_ID> --out /abs/path/marked.pdf
sona work meeting-templates                            # the user's notes templates; series-template --custom takes the ids
sona work meeting-template-save "Board prep" --section "Decisions: what was agreed" --section "Risks" [--purpose "…"] [--template <TEMPLATE_ID>]
sona work meeting-template-delete "Board prep"
sona work series-automations                           # what each series does once notes are ready; a webhook shows its host only
sona work series-automation-runs <MEETING_ID>
```

A folder is named by its name or its id from `folders`. Every change takes
`--dry-run`, `--operation-id` and `--agent`, needs the same settings as task
writes, and answers `replayed:true` when it repeats an operation or asks for
what is already so. A meeting kept on this Mac answers `not_found`, is left
out of `meetings-csv`, and stays out of `meeting-trash` while it is trashed.
`heard-plan-edit` refuses a plan already on
the calendar. `meeting-export` writes the pictures beside the file and needs the
write settings, as do `meeting-ledger` and `meetings-csv` with `--out`; without
it they only read. Repeating `meeting-template-delete` with its
`--operation-id` answers `replayed:true`; without one, it answers `not_found`
once the template is gone. `doc-marked-copy` marks each difference
`docs --meeting` lists that has a page, and writes the file again on every
call.
`context-suggestions` may work out new maybes first, as opening the
recording does. It and `evening` leave out maybes drawn on a meeting kept
on this Mac, and a place only such a meeting saved: `filing` then keeps
the recording without that place.

Not from the command line: writing the notes again, catch me up and rewriting
with my notes, and importing a recording, all run the notes model or
transcription inside the app. Share links need the app's sync. Posting a
follow-up or sending notes to a connection sends in the user's name, so only the
user does it. Turning a series automation on or off stays in the app too: it
asks for Reminders, runs a Shortcut or sends a webhook.

## Shared meeting pages

Sona can publish one meeting's notes as an encrypted page on the user's own
site. Publishing needs the user's click on Share in Sona, or `sona share
--confirm` run at a terminal where the user then types `share` and presses
Return. You cannot publish: `share` without `--confirm` refuses with
`confirmation_required`, `--confirm` from a process without a terminal
refuses with `confirmation_requires_terminal`, and any answer but `share`
refuses with `confirmation_required`. Meetings kept on this Mac are never
shared. Prepare the page instead and tell the user it is waiting in Sona.

```bash
sona share-preview <MEETING> --json                      # the exact page that would go out
sona share-preview <MEETING> --include title,summary,action_items \
  --speakers numbered --expires 7d --save --agent "Claude Code" --json
sona shares --json                                       # every link, its contents and state
sona unshare <SLUG_OR_URL> --dry-run --json              # which share would be removed
sona unshare <SLUG_OR_URL> --json                        # remove it from the site
```

Sections: `title`, `summary`, `action_items`, `decisions`, `notes`,
`transcript`, `audio`; the defaults leave out notes, transcript and audio.
`--speakers numbered` replaces speaker names with Speaker 1, Speaker 2 in the
transcript; names written inside the summary, notes or owners stay. `--save`
keeps the draft for the user, shown as prepared by your `--agent` name, and
needs External mutations, as does `unshare`. A preview without `--save`,
`shares` and `unshare --dry-run` need External access only. Share only what
the user asked to share, and never paste a share link anywhere they did not
ask for it: the link carries the page's key.
