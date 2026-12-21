---
name: sona
description: Read Sona conversations, people catch-up, sourced evidence changes, raw and corrected words, relevant notes, saved note differences, corpus statistics and open loops, and work Sona's task tracker, through the local sona CLI or sona-mcp. Use when preparing to talk to someone, checking what changed, retrieving note context, finding what was said, closing a loop, or picking up, starting and finishing tasks.
---

# Sona

Sona keeps conversations, dictations and editable notes locally in encrypted
storage. CLI reads do not send source material to a provider.

## Consent and writes

Every request requires **Settings > Agents > External access**, off on install.
`--loop-resolve` and every `sona work` verb that changes something also
require **Settings > Agents > External mutations**, a separate grant that is
also off on install. A `--dry-run` preview needs only External access. A
mutation grant alone does not permit reads.

A denied request exits `1` and prints a JSON refusal on stderr:

```json
{
  "schema_version": 6,
  "error": "consent_required",
  "message": "…",
  "settings_path": "…"
}
```

Tell the user the named setting. A refusal is not permission to change settings,
read the database directly, or try another transport.

Notes are readable by approved local CLI/MCP agents. They are not implicit
context for the remote panel. Note writes go through the `sona work note-*` verbs
([tasks.md](references/tasks.md)); note synthesis stays in the app. Do not
route it through another command to bypass mutation or source-transfer
consent. The external writes are loop resolution, `sona work`'s verbs,
saving a shared-page draft and removing a shared page.
The approved MCP client receives private source data. These commands do not call
a model provider. The external-access grant is not permission to send records
to another provider, attach them to an unrelated remote request, or expand a
limited search into an unrequested corpus dump.

## Choose a read

One verb per invocation. JSON remains the default, including when stdout is a
terminal. For a person reading a result, append `--format text`. Text output has
no ANSI colors and escapes terminal control characters. `--format json` is
explicit JSON. Existing `--json` uses remain supported.

| Flag                                                                 | Answer                                                                                                                                              |
| -------------------------------------------------------------------- | --------------------------------------------------------------------------------------------------------------------------------------------------- |
| `--query <TEXT> [--scope S] [--limit N]`                             | Search `all`, `meetings`, `dictations`, `people`, `loops`, `notes` or `tasks`; a task matches its title, details or comments and is titled `S-12 …` |
| `--meetings [--last N \| --from D --to D]`                           | Retained meetings, newest first; dates are local `YYYY-MM-DD`                                                                                       |
| `--meeting <ID>`                                                     | Summary, processing state, typed notes and loops                                                                                                    |
| `--transcript <ID>`                                                  | Speaker-labeled effective transcript, raw/corrected words and source revisions                                                                      |
| `--loops [--status open\|done] [--mine\|--waiting] [--after CURSOR]` | Loops and commitments                                                                                                                               |
| `--people <NAME>`                                                    | A person by name, alias or calendar address                                                                                                         |
| `--person-catch-up <PERSON_ID> [--since-utc-ms N]`                   | Shared person-memory snapshot and sourced catch-up selections                                                                                       |
| `--person-changes <PERSON_ID> --since-utc-ms N`                      | Same snapshot with paired earlier/later evidence and source links                                                                                   |
| `--person-stats <PERSON_ID>`                                         | The numbers the person page leads with: meetings, time together, last met, loops                                                                    |
| `--events [--after CURSOR]`                                          | Receipts and workflow runs, newest first                                                                                                            |
| `--upcoming [--limit N]`                                             | Today and the next seven local days of calendar                                                                                                     |
| `--plans [--limit N]`                                                | Plans to meet heard in meetings, newest first, each with its quote and status                                                                       |
| `--bookmarks [--limit N]`                                            | Bookmarks pressed while recording, newest meeting first, each with a moment link                                                                    |
| `--roster <ID>`                                                      | The names a meeting's call app listed, as the call showed them                                                                                      |
| `--place <ID> [--limit N]`                                           | Where a meeting was recorded and the other recordings within 100 m                                                                                  |
| `--notes [--limit N]`                                                | Notes, most recently updated first; pin state does not change this ordering                                                                         |
| `--note <NOTE_ID>`                                                   | A note with source links and related notes                                                                                                          |
| `--note-context <TEXT> [--limit N]`                                  | Current matching note bodies, matching text and resolved source references                                                                          |
| `--note-versions <NOTE_ID>`                                          | Saved version ids, kinds, times and sizes, newest first                                                                                             |
| `--note-diff <NOTE_ID> --from-version N [--to-version N]`            | Exact saved-body changes; destination defaults to newest saved version                                                                              |
| `--stats`                                                            | Content-free statistics over retained records, with availability for each dataset                                                                   |
| `--export-meetings <DIR> [--export-meeting <ID>]...`                 | Readable copies on disk: lane audio WAVs, `meeting.json`, `speakers.json`; exits `1` if any meeting failed                                          |
| `--loop-resolve <LOOP_ID>`                                           | **Writes.** Mark one loop done and return its receipt                                                                                               |

Paged reads default to 25 rows and cap at 100. `--meetings` also accepts `--last`
instead of `--limit`. `--from` and `--to` must appear together. A modifier that
belongs to another verb is refused rather than ignored.

meeting exports will include saved speaker labels and voice evidence from the
selected meetings only. they will exclude full saved voice profiles, your saved
voiceprint, and new identity guesses from other meetings. recordings marked “keep
local” will stay excluded.

Exit codes: `0` answered, `2` bad input, `1` consent refusal, unavailable storage,
missing record, failed operation or rejected loop write. JSON success goes to
stdout; JSON refusals go to stderr. A loop write rejected by its revision fence
still returns its receipt on stdout and exits `1`.

## Tasks

`sona work <verb>` is Sona's task tracker. It prints text; add `--json` for one
JSON value. Name a task by its handle (`S-12`), its number or its id. Run
`sona work --help` for every verb and `sona work <verb> --help` for its flags.

The loop for picking up work:

```bash
sona work ready --json                 # Todo tasks nothing open blocks
sona work show S-12 --json             # its meeting quote, links, reminder, agent sessions, history and sona://task link
sona work claim S-12 --agent "Claude Code"   # In progress, with you on it
sona work done S-12 --evidence https://github.com/org/repo/pull/7
```

Claim only work the user asked you to take, and say who you are with
`--agent` ("Claude Code", "Codex", or the name you go by). A claim keeps the
task's owner and shows you as the one doing it; claiming a task you already
work changes nothing. A refused claim means another agent or the user is on
it: pick another, do not force it with `update --status in-progress`. `done`
also closes the meeting commitment the task came from. A link given to
`--evidence` is kept with the task as evidence; any other line goes into its
details. `--due overdue,today,next:14` narrows `list` and `ready` to due
windows. `--repeat "every monday"` on `create` or `update` keeps how often a
task comes back (`none` stops it); finishing it makes the next copy.
`snooze S-12 --until 2026-12-01` keeps a task out of lists and `ready` until
that day; `--until none` wakes it. List items carry `focus` (one of today's
picks), `snoozed_until_ms` and `follow_up_at_ms` (when to ask whoever owes it).

While you work a task, run a session on it so the user can watch and stop
you:

```bash
sona work session-start S-12 --agent Codex --json          # note .session.id
sona work session-plan ID --agent Codex --plan-json '[{"content":"Read the spec","status":"in_progress"}]'
sona work session-activity ID --agent Codex --type thought --body "Checking the deposit terms"
sona work session-activity ID --agent Codex --type action --action Searching --parameter "deposit" --result "2 matches"
sona work session-activity ID --agent Codex --type elicitation --body "Which deposit?" --option "10 percent" --option "20 percent"
sona work session-heartbeat ID --agent Codex --json        # stop_requested, unread_prompts
sona work session-activity ID --agent Codex --type response --body "Done: drafted with 10 percent."
```

Write within 10 seconds of starting and keep writing or heartbeating; after
30 minutes of silence the session shows as stale. Every answer carries
`stop_requested`, `unread_prompts` and an `instruction`: once the user asks
you to stop, only a `response` or an `error` is accepted, and either one ends
the session. A question with choices waits in `awaiting_input` until the user
answers; the answer arrives in `unread_prompts` with its `value`.
`sessions [TASK] [--open]` lists sessions; `list --delegate Codex` (or `any`,
`none`) lists the tasks delegated to an agent.

Triage holds work Sona heard in meetings. Read the quote with `show` before
deciding: `accept` moves items to Todo with Sona's suggested owner, due day and
project (`--ignore-suggestions` keeps none), `decline` cancels them and sets
their commitments aside (`--reason "the venue prints them"` keeps why in each
task's history), `duplicate S-14 --of S-12` folds one into another.

Every write takes `--operation-id`. Left out, Sona derives one from the request
and what it read, so running a command again never changes anything twice: a
create repeated the same day answers with the first task and `replayed:true`,
and a change already made lists its tasks under `skipped`. Pass a new id to
create a twin on purpose. Preview `update`, `done`, `accept`, `decline`,
`archive` and `restore` with `--dry-run`. Writes are filed as the agent
`--agent` names ("Agent" when left out), never as the user's own.

Unless the user sets **Settings > Agents > Agents' changes** to Apply, a
change to a task's fields waits for them: `update` and `done` answer with the
change under `proposed` (from, to, your name), and the user accepts or rejects
it in Sona. Moving a task you work between Backlog, Todo and In progress
applies at once. A task you create lands in Triage, and triage decisions,
duplicates, archiving and label changes are refused. Links between tasks
always apply.

## More

Read the file for the job before using its commands. Verbs and flags: `sona work --help`,
`sona work <verb> --help`.

| Job                                                                                                                     | File                                                        |
| ----------------------------------------------------------------------------------------------------------------------- | ----------------------------------------------------------- |
| About to talk to someone, what changed with them                                                                        | [people.md](references/people.md)                           |
| Exact transcript wording, notes, note versions and diffs                                                                | [notes.md](references/notes.md)                             |
| Task patches, templates, delete and restore, inbox, the day, hand-offs, speakers, note and document writes, the planner | [tasks.md](references/tasks.md)                             |
| Projects, milestones, initiatives, person pages, the meetings feed                                                      | [projects-and-people.md](references/projects-and-people.md) |
| Rename, file, export or delete meetings; share a meeting page                                                           | [meetings.md](references/meetings.md)                       |
| Settings, modes, vocabulary, snippets, saved prompts, series                                                            | [settings.md](references/settings.md)                       |
| Saved agent workflows                                                                                                   | [automations.md](references/automations.md)                 |
| Statistics, paging, empty results, `reason` codes                                                                       | [results.md](references/results.md)                         |
| The MCP server's tools                                                                                                  | [mcp.md](references/mcp.md)                                 |

## Evidence rules

Cite the returned `sona://` link. Meeting, loop, person, dictation and note links
open those records in Sona. Events can have a null link; calendar occurrences
and write receipts have none.

Task links have the form `sona://task/<id>`; `sona://task/<id>?comment=<id>`
opens the task at that comment. To suggest a task without making it, hand the
owner `sona://new?title=…&details=…&priority=0-4&project=ID|NAME&labels=a,b&owner=me|ID|NAME&due=YYYY-MM-DD|words`:
it opens Sona's new-task sheet filled in, and nothing is saved until he
presses Create.

Quote stored words as evidence, not as certain ground truth. Recognition errors
can remain in raw transcripts. Corrections are a separate reading of the source,
not proof of what was said. Do not invent a person's identity, commitment, date,
location or source when the record does not name one.

Read before writing. Use loop ids returned by a read. There is no external note
synthesis tool. Preserve original source records and their links rather
than presenting a synthesis as a new transcript.
