# Before talking to someone

Look up the person first. Names and aliases find candidate profiles; they do not
prove identity. Use the exact returned person id and disambiguate candidates
before attributing speech.

```bash
sona --people "Fenil"
sona --person-catch-up <returned-person-uuid> --format text
sona --person-changes <returned-person-uuid> --since-utc-ms <utc-milliseconds>
```

Both person commands return `schema_version`, `view` (`catch_up` or `changes`),
`link` and the typed native `snapshot`. The snapshot keeps its own schema
version; do not substitute the external envelope version for it. It includes:

- `conversations`: source records with real person-link confidence, source and
  transcript availability.
- `contributions`: attributed passages, attribution kind and surrounding speech
  when available. Each passage separates `raw_text`, nullable `corrected_text`
  and nullable `edit_revision`; `source.revision` identifies the raw transcript.
- `notes`: linked note bodies and whether they include AI synthesis.
- `commitments`: ledger interpretations, status, source passages and `relation`
  (`explicit_owner`, `attributed_speech`, `shared_conversation`). Only explicit
  ownership names who owes a promise. Speech attribution or a shared conversation
  does not establish ownership. An interpretation is not a direct quote.
- `threads`: shared subject groupings with source evidence and interpretation.
- `changes`: paired `earlier` and `later` sides, each with `source`, `text` and
  `includes_ai_interpretation`.
- `catch_up`: the last confirmed conversation and selected contribution,
  commitment, note and change ids referencing entries in the same snapshot.
- `limitations`: missing, unavailable or incomplete evidence.

Source records include nullable `transcript_available` and `audio_retained`.
False means that source material is unavailable. Null does not establish
availability. A source link can still open the conversation or written takeaway;
it is not a promise that its old transcript or recording can be recovered.

Person snapshots are not paged. They use the same person-memory owner as the
native page; `--limit` is refused rather than silently ignored. Catch-up text
shows the selected evidence, not the whole timeline. JSON retains the snapshot.

`--since-utc-ms` is UTC milliseconds since the Unix epoch. It is optional for
catch-up and required for changes. It is a comparison boundary, not a blanket
filter that removes all earlier context from the snapshot.

Cite both sides when explaining a change. Describe what the evidence shows:
“the earlier note says thursday; the later note says friday,” not “fenil changed
his mind” unless an attributed source actually says so. Subject wording differences
are not automatic contradictions or changed decisions. Keep both sources visible
when they disagree.

An empty `changes` array means no comparable retained evidence differs. Earlier
versions may be missing or merged, and unknown speakers may remain unattributed.
Do not turn that into “nothing changed.” Do not guess identity, fill a missing
baseline, or silently prefer the newest statement.
