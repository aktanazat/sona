-- These generations, not the projected values, live on disk. A reader sees
-- each generation in the same WAL snapshot as the rows it describes.
CREATE TABLE meeting_trend_generations (
    -- Undo can restore the same session ID. Never reuse its cache key.
    incarnation INTEGER PRIMARY KEY AUTOINCREMENT,
    session_id TEXT NOT NULL UNIQUE REFERENCES meeting_sessions(id) ON DELETE CASCADE,
    audio INTEGER NOT NULL DEFAULT 0,
    segments INTEGER NOT NULL DEFAULT 0,
    actions INTEGER NOT NULL DEFAULT 0
);
INSERT INTO meeting_trend_generations (session_id) SELECT id FROM meeting_sessions;
CREATE INDEX meeting_sessions_current_transcript_idx ON meeting_sessions(current_transcript_revision_id)
    WHERE current_transcript_revision_id IS NOT NULL;

CREATE TRIGGER meeting_trend_session_insert AFTER INSERT ON meeting_sessions BEGIN
    INSERT INTO meeting_trend_generations (session_id) VALUES (NEW.id);
END;
CREATE TRIGGER meeting_trend_session_update
AFTER UPDATE OF current_transcript_revision_id, revision ON meeting_sessions
WHEN OLD.current_transcript_revision_id IS NOT NEW.current_transcript_revision_id
  OR OLD.revision IS NOT NEW.revision
BEGIN
    UPDATE meeting_trend_generations
    SET segments = segments + (OLD.current_transcript_revision_id IS NOT NEW.current_transcript_revision_id),
        actions = actions + 1
    WHERE session_id = NEW.id;
END;

CREATE TRIGGER meeting_trend_record_insert AFTER INSERT ON meeting_track_records
WHEN NEW.start_offset_ns IS NOT NULL AND NEW.duration_ns > 0
BEGIN
    UPDATE meeting_trend_generations SET audio = audio + 1
    WHERE session_id = (SELECT session_id FROM meeting_source_tracks WHERE track_id = NEW.track_id);
END;
CREATE TRIGGER meeting_trend_record_delete AFTER DELETE ON meeting_track_records
WHEN OLD.start_offset_ns IS NOT NULL AND OLD.duration_ns > 0
BEGIN
    UPDATE meeting_trend_generations SET audio = audio + 1
    WHERE session_id = (SELECT session_id FROM meeting_source_tracks WHERE track_id = OLD.track_id);
END;
CREATE TRIGGER meeting_trend_record_update
AFTER UPDATE OF track_id, start_offset_ns, duration_ns ON meeting_track_records
WHEN OLD.track_id IS NOT NEW.track_id OR OLD.start_offset_ns IS NOT NEW.start_offset_ns
  OR OLD.duration_ns IS NOT NEW.duration_ns
BEGIN
    UPDATE meeting_trend_generations SET audio = audio + 1
    WHERE session_id IN (SELECT session_id FROM meeting_source_tracks WHERE track_id IN (OLD.track_id, NEW.track_id));
END;
-- Cascaded record deletes can no longer look up the deleted track's owner.
CREATE TRIGGER meeting_trend_track_delete AFTER DELETE ON meeting_source_tracks BEGIN
    UPDATE meeting_trend_generations SET audio = audio + 1 WHERE session_id = OLD.session_id;
END;
CREATE TRIGGER meeting_trend_track_move AFTER UPDATE OF session_id ON meeting_source_tracks
WHEN OLD.session_id IS NOT NEW.session_id
BEGIN
    UPDATE meeting_trend_generations SET audio = audio + 1 WHERE session_id IN (OLD.session_id, NEW.session_id);
END;

CREATE TRIGGER meeting_trend_segment_insert AFTER INSERT ON meeting_transcript_segments BEGIN
    UPDATE meeting_trend_generations SET segments = segments + 1
    WHERE session_id IN (SELECT id FROM meeting_sessions WHERE current_transcript_revision_id = NEW.transcript_revision_id);
END;
CREATE TRIGGER meeting_trend_segment_delete AFTER DELETE ON meeting_transcript_segments BEGIN
    UPDATE meeting_trend_generations SET segments = segments + 1
    WHERE session_id IN (SELECT id FROM meeting_sessions WHERE current_transcript_revision_id = OLD.transcript_revision_id);
END;
CREATE TRIGGER meeting_trend_edit_insert AFTER INSERT ON meeting_segment_edits BEGIN
    UPDATE meeting_trend_generations SET segments = segments + 1
    WHERE session_id IN (SELECT s.id FROM meeting_sessions s JOIN meeting_transcript_segments t
        ON s.current_transcript_revision_id = t.transcript_revision_id WHERE t.segment_id = NEW.segment_id);
END;
CREATE TRIGGER meeting_trend_edit_delete AFTER DELETE ON meeting_segment_edits BEGIN
    UPDATE meeting_trend_generations SET segments = segments + 1
    WHERE session_id IN (SELECT s.id FROM meeting_sessions s JOIN meeting_transcript_segments t
        ON s.current_transcript_revision_id = t.transcript_revision_id WHERE t.segment_id = OLD.segment_id);
END;
CREATE TRIGGER meeting_trend_edit_update AFTER UPDATE OF segment_id, edit_sequence, removed ON meeting_segment_edits BEGIN
    UPDATE meeting_trend_generations SET segments = segments + 1
    WHERE session_id IN (SELECT s.id FROM meeting_sessions s JOIN meeting_transcript_segments t
        ON s.current_transcript_revision_id = t.transcript_revision_id WHERE t.segment_id IN (OLD.segment_id, NEW.segment_id));
END;

CREATE TRIGGER meeting_trend_artifact_insert AFTER INSERT ON meeting_artifact_revisions BEGIN
    UPDATE meeting_trend_generations SET actions = actions + 1 WHERE session_id = NEW.session_id;
END;
CREATE TRIGGER meeting_trend_artifact_delete AFTER DELETE ON meeting_artifact_revisions BEGIN
    UPDATE meeting_trend_generations SET actions = actions + 1 WHERE session_id = OLD.session_id;
END;
CREATE TRIGGER meeting_trend_artifact_update
AFTER UPDATE OF session_id, transcript_revision_id, input_revision, state, content_json ON meeting_artifact_revisions BEGIN
    UPDATE meeting_trend_generations SET actions = actions + 1 WHERE session_id IN (OLD.session_id, NEW.session_id);
END;
