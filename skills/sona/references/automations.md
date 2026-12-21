# Automations

An automation is a saved agent workflow, not a meeting commitment loop (those
are `--loops` and `--loop-resolve`). When its trigger fires, the running app has
its in-app agent carry out the automation's prompt, using only the tools on the
automation's list. The in-app agent never changes tasks itself: with
`sona_work_create` on the list it may propose new tasks, and with
`sona_work_update` changes to existing ones. Both wait in Triage for the user
to accept or decline, whatever Settings > Agents lets agents apply; a task from
a `meeting-ended` run keeps the meeting as its evidence. The run's output lists
what it proposed. With `sona_scratchpad_update_body`, `sona_project_save` or
`sona_project_update_save` on the list it may propose an addition to a note, a
project description or a project update; `sona work doc-proposals` lists them,
and only the user accepts or declines them, in Triage.

```bash
sona work automation-list
sona work automation-show "Weekly digest"           # the automation, its versions and its runs
sona work automation-save "Weekly digest" --prompt "Sum up what moved this week." \
  --schedule weekly --first-run "2026-11-16 09:00" --days mon --tools sona_search,sona_meeting
sona work automation-save "Bug watch" --prompt "Say who should look at it." \
  --on status-changed --to in_progress --if-label bug
sona work automation-run "Weekly digest"            # queues a run for the running app
sona work automation-enable "Weekly digest"
sona work automation-disable "Weekly digest"
sona work automation-restore-version "Weekly digest" 3
sona work automation-delete "Weekly digest"         # permanent, with its versions and runs
sona work automation-copy "Weekly digest" --name "Monthly digest"   # the copy starts turned off
sona work doc-proposals                             # note, description and update proposals waiting; reads only
```

A schedule is `hourly`, `daily`, `weekly` or `monthly`; the first run sets the
time of day and must not be in the past, and `--timezone` defaults to this
Mac's. An event is `task-created`, `status-changed`, `label-added`, `assigned`,
`comment-added`, `project-status-changed`, `meeting-ended`, `initiative-status`
(with `--to planned|active|completed`), `cycle-started`, `cycle-ended`,
`milestone-done` or `project-update`; a cycle event runs once per cycle.
`--reasoning low|medium|high` sets how hard the agent thinks on a run
(`default` leaves it to the model). `--if-label`, `--if-project`,
`--if-status` and `--tools` take comma lists, and `""` clears
one. A new automation needs `--prompt` and a trigger; changing one keeps what
is not given. Every save is kept as a version, and restoring one saves a new
version. Writes need External mutations like every other `work` write and take
`--dry-run`, `--agent` and `--operation-id`. Runs are skipped, with the reason
on the run, while External access or External mutations is off, and a
`meeting-ended` run is skipped for a meeting whose series is kept on this Mac.
