# Transcripts, notes and changes

## Captured and corrected words

`--transcript` keeps the existing line `text` as the effective reading. Each
retained line also contains `raw_text`, nullable `corrected_text`, `segment_id`,
`transcript_revision_id`, nullable `edit_revision`, and a source `link`.
`raw_text` is the stored recognition output, not verified speech. A correction
does not overwrite it and is not proof of what the audio said.

```bash
sona --transcript <meeting-uuid>
sona --transcript <meeting-uuid> --format text
```

Text output labels captured and corrected wording when a human replacement is
present. Removed lines stay excluded in both formats; raw access is not a route
around retention or removal. Offsets remain milliseconds from the recording.
Use the source link and listen when the wording matters.

## Notes and changes

Start with `--notes` or `--query <TEXT> --scope notes`, then read the note id.
A note result is:

```text
{
  "schema_version": 6,
  "memory": {
    "note": {"id": str, "title": str, "body": str, "pinned": bool,
             "created_at_ms": int, "updated_at_ms": int},
    "sources": [{"kind": "note"|"meeting"|"person", "id": str,
                 "title": str, "link": str, "revision": int|null,
                 "available": bool}],
    "related_notes": [note],
    "passages": [{"meeting_id": str, "segment_id": str,
                  "start_ms": int, "end_ms": int, "person_id": str|null,
                  "wording": "raw"|"corrected", "link": str}],
    "interpretation": bool,
    "connections": [{"note_id": str, "reasons": [str]}]
  },
  "link": "sona://note/<uuid>"
}
```

An unavailable or deleted source has `available:false`, a generic title and an
empty link. Its old snapshot is not exported. Do not infer its contents from a
remaining source id. A deleted note cannot be read or diffed; its saved versions
are removed with it. Related notes are existing notes, not generated assertions.

For a focused question, request relevant note context instead of dumping all
notes:

```bash
sona --note-context "release plan" --limit 3 --format text
```

The JSON has `query`, `entries`, `has_more` and `reason`. Each entry includes the
current `note`, `matched_text`, resolved `sources`, saved `passages`,
`interpretation`, explained `connections` and the note `link`. It uses
the same local note search and page size as `--query --scope notes`. It returns
no generated answer and does not include unrelated or related-note bodies
outside that result page. `has_more:true` means more matching notes exist.
Respect the user's scope before broadening a request.

Quote the note as a saved note, not as transcript evidence. Follow its available
source references for direct speech. Unavailable references cannot establish
what was said. Do not invent a relationship because two notes use similar words.

`interpretation:true` identifies AI interpretation; do not quote that note as
captured speech. Saved passages identify the selected raw or corrected wording,
person link when explicitly supplied and the recording moment. They contain
references, not another exported copy of source speech. Unavailable meeting
passage references are removed by the note owner. Connection reasons explain
actual links or shared source records; they do not establish a personal
relationship, agreement or promise.

`--note-versions` returns `note_id`, `link`, and `entries` containing `id`,
`kind` (`edit`, `restore` or `synthesis`), `saved_at_ms`, `words` and `bytes`.
These are saved states, not a keystroke audit: edits within ten minutes may merge
into the newest version, and only the newest 50 versions are retained. Read the
version list again if a version is no longer available.

```bash
sona --note-versions <note-uuid>
sona --note-diff <note-uuid> --from-version 12 --to-version 18 --format text
```

A JSON diff identifies both version ids and save times. `changed:false` means
identical bodies. Otherwise, `old_start`, `old_lines`, `new_start`, `new_lines`
and `lines` describe one exact replacement hunk with up to three shared context
lines on either side. Each line has `kind:context|remove|add` and `text`, which
preserves its original line ending. `removed_lines` and `added_lines` count the
replaced region, not a minimal edit distance. Separate changes can therefore
include unchanged lines between them. A final newline change is significant.
The text format uses ordinary unified-diff prefixes and marks missing final
newlines. Reading a diff never restores or writes a note.
`from_source` and `to_source` identify the two saved versions with `version_id`,
`saved_at_ms`, `kind` and a version-scoped note `link`. Cite both when discussing
the change. Version retention still applies when a link is opened later.
