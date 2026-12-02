-- Source versions for the paired memory index and the Work Today privacy fence.
-- Advance in the source transaction, including changes from other connections.
CREATE TABLE meeting_phone_snapshot_revisions (
    singleton INTEGER PRIMARY KEY CHECK (singleton = 1),
    memory INTEGER NOT NULL DEFAULT 0,
    kept_local INTEGER NOT NULL DEFAULT 0
);
INSERT INTO meeting_phone_snapshot_revisions (singleton) VALUES (1);

CREATE TRIGGER phone_person_insert AFTER INSERT ON persons BEGIN
    UPDATE meeting_phone_snapshot_revisions SET memory = memory + 1;
END;
CREATE TRIGGER phone_person_update AFTER UPDATE OF id, display_name ON persons BEGIN
    UPDATE meeting_phone_snapshot_revisions SET memory = memory + 1;
END;
CREATE TRIGGER phone_person_delete AFTER DELETE ON persons BEGIN
    UPDATE meeting_phone_snapshot_revisions SET memory = memory + 1;
END;
CREATE TRIGGER phone_avatar_insert AFTER INSERT ON person_avatars BEGIN
    UPDATE meeting_phone_snapshot_revisions SET memory = memory + 1;
END;
CREATE TRIGGER phone_avatar_update AFTER UPDATE OF person_id, png, provenance_json ON person_avatars BEGIN
    UPDATE meeting_phone_snapshot_revisions SET memory = memory + 1;
END;
CREATE TRIGGER phone_avatar_delete AFTER DELETE ON person_avatars BEGIN
    UPDATE meeting_phone_snapshot_revisions SET memory = memory + 1;
END;
CREATE TRIGGER phone_speaker_insert AFTER INSERT ON meeting_speakers BEGIN
    UPDATE meeting_phone_snapshot_revisions SET memory = memory + 1;
END;
CREATE TRIGGER phone_speaker_update AFTER UPDATE OF speaker_id, session_id, merged_into_speaker_id ON meeting_speakers BEGIN
    UPDATE meeting_phone_snapshot_revisions SET memory = memory + 1;
END;
CREATE TRIGGER phone_speaker_delete AFTER DELETE ON meeting_speakers BEGIN
    UPDATE meeting_phone_snapshot_revisions SET memory = memory + 1;
END;
CREATE TRIGGER phone_resolution_insert AFTER INSERT ON meeting_voice_speaker_resolutions BEGIN
    UPDATE meeting_phone_snapshot_revisions SET memory = memory + 1;
END;
CREATE TRIGGER phone_resolution_update AFTER UPDATE OF speaker_id, resolved_person_id, is_current, resolution_kind ON meeting_voice_speaker_resolutions BEGIN
    UPDATE meeting_phone_snapshot_revisions SET memory = memory + 1;
END;
CREATE TRIGGER phone_resolution_delete AFTER DELETE ON meeting_voice_speaker_resolutions BEGIN
    UPDATE meeting_phone_snapshot_revisions SET memory = memory + 1;
END;
CREATE TRIGGER phone_person_link_insert AFTER INSERT ON meeting_person_links BEGIN
    UPDATE meeting_phone_snapshot_revisions SET memory = memory + 1;
END;
CREATE TRIGGER phone_person_link_update AFTER UPDATE OF meeting_id, person_id ON meeting_person_links BEGIN
    UPDATE meeting_phone_snapshot_revisions SET memory = memory + 1;
END;
CREATE TRIGGER phone_person_link_delete AFTER DELETE ON meeting_person_links BEGIN
    UPDATE meeting_phone_snapshot_revisions SET memory = memory + 1;
END;
CREATE TRIGGER phone_bookmark_insert AFTER INSERT ON conversation_bookmarks BEGIN
    UPDATE meeting_phone_snapshot_revisions SET memory = memory + 1;
END;
CREATE TRIGGER phone_bookmark_update AFTER UPDATE ON conversation_bookmarks BEGIN
    UPDATE meeting_phone_snapshot_revisions SET memory = memory + 1;
END;
CREATE TRIGGER phone_bookmark_delete AFTER DELETE ON conversation_bookmarks BEGIN
    UPDATE meeting_phone_snapshot_revisions SET memory = memory + 1;
END;
CREATE TRIGGER phone_session_insert AFTER INSERT ON meeting_sessions BEGIN
    UPDATE meeting_phone_snapshot_revisions SET memory = memory + 1;
END;
CREATE TRIGGER phone_session_update AFTER UPDATE OF id, phase, title, transcript_purged_at_utc_ms ON meeting_sessions
WHEN old.id IS NOT new.id OR (old.phase = 'deleting') IS NOT (new.phase = 'deleting')
     OR old.title IS NOT new.title OR old.transcript_purged_at_utc_ms IS NOT new.transcript_purged_at_utc_ms BEGIN
    UPDATE meeting_phone_snapshot_revisions SET memory = memory + 1;
END;
CREATE TRIGGER phone_session_delete AFTER DELETE ON meeting_sessions BEGIN
    UPDATE meeting_phone_snapshot_revisions SET memory = memory + 1;
END;
CREATE TRIGGER phone_note_evidence_insert AFTER INSERT ON meeting_note_evidence BEGIN
    UPDATE meeting_phone_snapshot_revisions SET memory = memory + 1;
END;
CREATE TRIGGER phone_note_evidence_update AFTER UPDATE OF session_id, note_id, title ON meeting_note_evidence BEGIN
    UPDATE meeting_phone_snapshot_revisions SET memory = memory + 1;
END;
CREATE TRIGGER phone_note_evidence_delete AFTER DELETE ON meeting_note_evidence BEGIN
    UPDATE meeting_phone_snapshot_revisions SET memory = memory + 1;
END;
CREATE TRIGGER phone_person_redirect_insert AFTER INSERT ON person_merge_redirects BEGIN
    UPDATE meeting_phone_snapshot_revisions SET memory = memory + 1;
END;
CREATE TRIGGER phone_person_redirect_update AFTER UPDATE OF source_person_id, target_person_id ON person_merge_redirects BEGIN
    UPDATE meeting_phone_snapshot_revisions SET memory = memory + 1;
END;
CREATE TRIGGER phone_person_redirect_delete AFTER DELETE ON person_merge_redirects BEGIN
    UPDATE meeting_phone_snapshot_revisions SET memory = memory + 1;
END;

CREATE TRIGGER phone_calendar_insert AFTER INSERT ON meeting_calendar_facts BEGIN
    UPDATE meeting_phone_snapshot_revisions SET kept_local = kept_local + 1;
END;
CREATE TRIGGER phone_calendar_update AFTER UPDATE OF session_id, event_json ON meeting_calendar_facts
WHEN old.session_id IS NOT new.session_id OR old.event_json IS NOT new.event_json BEGIN
    UPDATE meeting_phone_snapshot_revisions SET kept_local = kept_local + 1;
END;
CREATE TRIGGER phone_calendar_delete AFTER DELETE ON meeting_calendar_facts BEGIN
    UPDATE meeting_phone_snapshot_revisions SET kept_local = kept_local + 1;
END;
CREATE TRIGGER phone_series_insert AFTER INSERT ON meeting_series_preferences
WHEN new.remote_intelligence_opt_out = 1 BEGIN
    UPDATE meeting_phone_snapshot_revisions SET kept_local = kept_local + 1;
END;
CREATE TRIGGER phone_series_update AFTER UPDATE OF series_key, remote_intelligence_opt_out ON meeting_series_preferences
WHEN old.remote_intelligence_opt_out IS NOT new.remote_intelligence_opt_out
     OR (new.remote_intelligence_opt_out = 1 AND old.series_key IS NOT new.series_key) BEGIN
    UPDATE meeting_phone_snapshot_revisions SET kept_local = kept_local + 1;
END;
CREATE TRIGGER phone_series_delete AFTER DELETE ON meeting_series_preferences
WHEN old.remote_intelligence_opt_out = 1 BEGIN
    UPDATE meeting_phone_snapshot_revisions SET kept_local = kept_local + 1;
END;
