# Projects, people and the meetings feed

Projects and People pages. Keep the catalog the pages show from the terminal:

```bash
sona work projects [--all]                       # lead, status, target day, open and done counts
sona work project-save "Q1 launch" --lead me --members "me,Dana,Lee" --target 2026-03-31 --status active
sona work project-archive "Q1 launch" [--restore]
sona work milestones "Q1 launch"
sona work milestone-save "Q1 launch" "Beta" --target 2026-02-15
sona work milestone-delete "Q1 launch" "Beta"
sona work people [--query dana]                  # aliases, role, organization, open work
sona work person-save "Dana Reyes" --aliases "Dayna,Dana R" --role "Design lead" --org Acme
sona work person-merge Dayna --into "Dana Reyes" # tasks, quotes and speaker links move
sona work person-merge Dayna --into "Dana Reyes" --voice into   # both saved a voice: into, from or both
sona work person-merge Dayna --into "Dana Reyes" --dry-run      # the person as the merge would leave them
sona work person "Dana Reyes"                    # the whole page: summary, meetings, open items, projects led or joined, documents, contact, photo
sona work person-link "Dana Reyes" <MEETING_ID> [--confirm | --remove]
sona work person-split "Dana Reyes" --new "Dana Ortiz" --meetings <ID>,<ID> [--aliases A] [--emails E] [--documents ID]
sona work person-delete "Lee Park"               # with their links and saved voice; cannot be undone
sona work person-photo "Dana Reyes" --file ~/Pictures/dana.jpg   # or --remove
sona work person-contact-remove "Dana Reyes"
sona work first-met "Dana Reyes"                 # when, where, and who introduced you
sona work first-met-answer "Dana Reyes" yes      # or no
sona work companies
sona work company Acme                           # its people, meetings and open items
```

The people writes take `--dry-run`, `--operation-id` and `--agent`, and
need the Agents' changes setting on Apply. Meetings kept on this Mac stay
out of every answer: the person page drops them and its summary,
`person-link` and `person-split` answer `not_found` for them, and a person
in one is not deleted. `--voice into` keeps the voice of the person who
keeps everything, `from` keeps the folded person's, `both` combines them;
the first two delete one saved voice for good. Rewriting a person's summary
needs the app: the text engine runs there.

`project-save` and `person-save` make the thing when nothing goes by that
name and change it when something does; `--project` or `--person` with the
old name renames. `--aliases` replaces the whole list (a rename keeps the
old name as an alias). Every place that takes a person (`--owner`, `--lead`,
`--members`, triage suggestions, speaker names) matches the name or any
alias, so a misheard first name finds the right person. `--owner`, `--lead`
and `--members` also take `me` for the user and `nobody` for no one. These
writes need
both grants and the Agents' changes setting on Apply. A running Sona shows
them within a second or two.

```bash
sona work project-save "Q1 launch" --summary "Ship the beta to ten venues"   # none clears it
sona work project-statuses                       # status names inside the six categories
sona work project-status-save "In review" --category active --description "Waiting for review" --hue 210
sona work project-status-save "Approved" --status "In review"   # rename without changing appearance
sona work project-status-save "Approved" --description= --hue none   # clear both
sona work project-status-delete "In review"      # its projects keep the category
sona work project-save "Q1 launch" --status-name "In review"   # none clears the name
sona work project-save "Q1 launch" --patch-json '[{"field":"description","op":"insert_after","anchor":"## Scope","value":"Adds export."}]'
sona work projects --update-before 2026-11-01    # no update posted since that day
sona work project-history "Q1 launch" [--limit 50]   # title, status, lead, members, dates, milestones
sona work milestone "Q1 launch" "Beta"           # one milestone
sona work milestone-to-project "Q1 launch" "Beta" [--dry-run]   # its tasks move; the milestone goes
sona work project-relate "Beta launch" blocked-by "Venue pilot" [--dry-run]   # Beta waits for the pilot to end
sona work project-relate "Venue pilot" blocking "Beta launch"   # the same dependency, named from the other side
sona work project-unrelate "Beta launch" blocked-by "Venue pilot"
sona work project-dependencies ["Beta launch"]   # broken: the blocker ends after the blocked project starts
sona work projects --link broken                 # also blocked or blocking: projects on that side of a dependency
sona work project-template-save "Launch kit" --project "Q1 launch" [--dry-run]   # milestones kept as days after its start
sona work project-template-list   # a sub-task reads "under <task>"
sona work project-new "Q2 launch" --template "Launch kit" --start 2026-04-01 [--dry-run]   # milestones dated from the start
sona work project-template-delete "Launch kit"   # projects made from it stay
sona work initiative-new "Spring launch" --owner me --target 2027-03-31 [--dry-run]   # a goal above projects
sona work initiative-list                       # each with its projects and tasks done
sona work initiative-show "Spring launch"
sona work initiative-update "Spring launch" --status active [--name N] [--details T] [--owner PERSON] [--target none]
sona work initiative-add-project "Spring launch" "Q1 launch"   # a project sits in one initiative; this moves it
sona work initiative-remove-project "Spring launch" "Q1 launch"
sona work projects --initiative "Spring launch"   # only its projects; --initiative none for projects in none
sona work initiative-delete "Spring launch" [--dry-run]   # its projects stay, in no initiative
```

`project "Q1 launch"` lists `sources`, the notes, meetings and links linked
to the project. `--patch-json` edits `description` or `summary` with op
`replace`, `append`, `prepend`, `insert_before`, `insert_after` or
`replace_text`; the last three need `anchor` and refuse the save when it is
not there. `project-update-draft` and `project-update` without `--body` also
read the meetings linked to the project or its tasks since the last update,
never a meeting kept on this Mac.

The meetings feed is read-only: `sona work meetings --since 2026-11-01`
(a day or milliseconds) lists id, title, start, minutes, whether it was
processed, and who was in it; `sona work meeting <ID> [--transcript]` gives
the summary, commitments, each speaker with their id under
`meeting_speakers` (`needs_name:true` for the ones nobody has named), and the
transcript with speaker turns.
