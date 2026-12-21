# Statistics and reading results

## Statistics

`--stats` returns `measured_at_utc_ms`, `population:"retained_records"`,
`complete`, and three datasets: `meetings`, `dictations`, `notes`.

Each dataset is either `{"status":"available","totals":{…}}` or
`{"status":"unavailable","error":{…}}`. An unavailable dataset has no totals.
A partial report is a successful read with `complete:false`; it is not evidence
of an empty corpus. Zero is meaningful only inside available totals.

- Meetings: `meetings`, `verified_captured_duration_ms`, `transcript_segments`,
  `generated_action_items`. Verified audio merges overlapping capture sources.
- Dictations: `entries`, `total_duration_ms`, `total_words`, `by_source` with
  the same totals and a nullable `source_kind`. Null means provenance was not
  recorded; do not label old records microphone captures.
- Notes: `notes`, `pinned`, `saved_versions`, `characters`. Character counts
  cover current bodies; versions are counted separately.

These are separate reads, not a single cross-database transaction. They describe
records retained now, not all conversations ever captured. The report does not
read the calendar or estimate missing recordings.
`sources` contains a separate availability result for each dataset. An available
source result has `method`, `sample_links` and `has_more`. At most 25 links are
returned per dataset. They sample newest meetings, newest dictation ids, or most
recently updated notes; they are not every record used to compute totals.
Counts and samples are separate reads, so do not claim a shared transaction.
`complete:false` also covers an unavailable source sample. A missing sample
does not turn otherwise available totals into zero.

## Reading other results

Every current payload carries `schema_version:6`. Existing verb fields remain
available. Search rows contain `kind`, `id`, `title`, `snippet`, `when_utc_ms` and
`link`; `kind` can now be `note` as well as `meeting`, `dictation`, `person` or
`loop`. Dictation ids are digit strings, not meeting uuids.

`--project` carries `pulse`, the numbers the project page leads with: `done`,
`open`, `overdue`, a nullable `next_due_at_ms` (today or later only),
`meetings_last_7_days`, `owners` (`person_id`, `open_tasks`, most first) and
per-milestone `meetings` with `last_meeting_at_ms`. Canceled tasks count
nowhere. Work due today is open, not overdue, until its local day ends. Owners
are person ids only; read the person to learn a name.

`--person-stats` carries the numbers the person page leads with. `meetings` has
`confirmed` and `suggested`; a suggested link counts nowhere else.
`recorded_ms`, `last_met_utc_ms`, `talk_share_avg_permille` (their average
share of the talking), `ledger_outcomes` (`landed`, `open`, `dropped`) and
`usual_gap_days` are null when the corpus cannot supply them, never zero.
`open_loops` counts open and carried loops as `i_owe` and `owed_to_me`.
`weekly_counts` has 52 confirmed-meeting counts, oldest first, by local week
starting Monday; the last is the week holding `read_at_utc_ms`. A week
before the corpus's first meeting is null, since Sona was not recording then.
`usual_gap_days` is the median gap between distinct meeting days and needs at
least four. No transcript text, titles or names; read the person for those.

- Meetings, people, upcoming events and notes return `has_more`. Narrow a
  request or raise its limit when there are more rows.
- Loops return `next_cursor` plus `has_more`. Resume with `--after` and the
  same status and side filters. Events also resume using their `next_cursor`.
- Search's cursor is informational; the CLI has no search-cursor input. Narrow
  the words or raise the limit instead.
- `reason:null` means no source limitation was reported. `no_rows` means no
  records matched. `semantic_unavailable` means only literal matches ran.
  `no_searchable_tokens` means the query held no words to search.
- Loops may say `awaiting_continuity`: some rows are withheld until meetings
  have been connected. `filtered_out` means filters excluded all available
  loops. People may say `people_index_empty`; no named person is indexed yet.

An empty meeting summary is not an empty capture. Read `processing_status`:
`pending`, `running`, `succeeded`, `cancelled`, or `failed` with a reason and
possibly a cause. The meeting's `phase` tracks its review lifecycle instead.
Read `--transcript` for captured words when generated output is absent.

`--upcoming` names `calendar_access_subject:"responsible_process"`. On macOS
this is often the terminal, not the installed app. An empty list under access
other than `authorized` means this caller could not read the calendar, not that
the user has a free week. Calendar rows use `event_key` and have no `link`.

Loop resolution reads the current revision before writing. A replay can return
the existing receipt without another revision. After a reopen, a later resolve
can commit again. A rejected receipt means re-read the loop before deciding
again. External receipts record `actor:"external"`; do not describe them as the
user's own click.
