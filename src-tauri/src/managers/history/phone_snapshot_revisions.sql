-- Notes own the history side of Memory; planner rows and note privacy own Work Today.
-- Advance in the source transaction, including changes from other connections.
CREATE TABLE history_phone_snapshot_revisions (
    singleton INTEGER PRIMARY KEY CHECK (singleton = 1),
    memory INTEGER NOT NULL DEFAULT 0,
    work_today INTEGER NOT NULL DEFAULT 0
);
INSERT INTO history_phone_snapshot_revisions (singleton) VALUES (1);

CREATE TRIGGER phone_note_insert AFTER INSERT ON scratch_notes BEGIN
    UPDATE history_phone_snapshot_revisions SET memory = memory + 1, work_today = work_today + 1;
END;
CREATE TRIGGER phone_note_memory_update AFTER UPDATE OF id, title, body, updated_at_ms ON scratch_notes BEGIN
    UPDATE history_phone_snapshot_revisions SET memory = memory + 1;
END;
CREATE TRIGGER phone_note_work_update AFTER UPDATE OF id, title, personal ON scratch_notes
WHEN old.id IS NOT new.id OR old.title IS NOT new.title OR old.personal IS NOT new.personal BEGIN
    UPDATE history_phone_snapshot_revisions SET work_today = work_today + 1;
END;
CREATE TRIGGER phone_note_delete AFTER DELETE ON scratch_notes BEGIN
    UPDATE history_phone_snapshot_revisions SET memory = memory + 1, work_today = work_today + 1;
END;
CREATE TRIGGER phone_note_source_insert AFTER INSERT ON scratch_note_sources BEGIN
    UPDATE history_phone_snapshot_revisions SET memory = memory + 1;
END;
CREATE TRIGGER phone_note_source_update AFTER UPDATE ON scratch_note_sources BEGIN
    UPDATE history_phone_snapshot_revisions SET memory = memory + 1;
END;
CREATE TRIGGER phone_note_source_delete AFTER DELETE ON scratch_note_sources BEGIN
    UPDATE history_phone_snapshot_revisions SET memory = memory + 1;
END;

CREATE TRIGGER phone_task_insert AFTER INSERT ON planning_tasks BEGIN
    UPDATE history_phone_snapshot_revisions SET work_today = work_today + 1;
END;
CREATE TRIGGER phone_task_update AFTER UPDATE OF id, number, title, status, project_id,
    owner_is_self, owner_person_id, due_at_ms, source_loop_id, snoozed_until_ms, archived_at_ms,
    trashed_at_ms, created_at_ms, revision ON planning_tasks BEGIN
    UPDATE history_phone_snapshot_revisions SET work_today = work_today + 1;
END;
CREATE TRIGGER phone_task_delete AFTER DELETE ON planning_tasks BEGIN
    UPDATE history_phone_snapshot_revisions SET work_today = work_today + 1;
END;
CREATE TRIGGER phone_project_insert AFTER INSERT ON planning_projects BEGIN
    UPDATE history_phone_snapshot_revisions SET work_today = work_today + 1;
END;
CREATE TRIGGER phone_project_update AFTER UPDATE OF id, title ON planning_projects
WHEN old.id IS NOT new.id OR old.title IS NOT new.title BEGIN
    UPDATE history_phone_snapshot_revisions SET work_today = work_today + 1;
END;
CREATE TRIGGER phone_project_delete AFTER DELETE ON planning_projects BEGIN
    UPDATE history_phone_snapshot_revisions SET work_today = work_today + 1;
END;
CREATE TRIGGER phone_evidence_insert AFTER INSERT ON planning_evidence_links
WHEN new.target_kind = 'task' AND new.source_kind IN ('meeting', 'loop') BEGIN
    UPDATE history_phone_snapshot_revisions SET work_today = work_today + 1;
END;
CREATE TRIGGER phone_evidence_update AFTER UPDATE ON planning_evidence_links
WHEN (old.target_kind = 'task' AND old.source_kind IN ('meeting', 'loop'))
  OR (new.target_kind = 'task' AND new.source_kind IN ('meeting', 'loop')) BEGIN
    UPDATE history_phone_snapshot_revisions SET work_today = work_today + 1;
END;
CREATE TRIGGER phone_evidence_delete AFTER DELETE ON planning_evidence_links
WHEN old.target_kind = 'task' AND old.source_kind IN ('meeting', 'loop') BEGIN
    UPDATE history_phone_snapshot_revisions SET work_today = work_today + 1;
END;
CREATE TRIGGER phone_notice_insert AFTER INSERT ON planning_notifications BEGIN
    UPDATE history_phone_snapshot_revisions SET work_today = work_today + 1;
END;
CREATE TRIGGER phone_notice_update AFTER UPDATE ON planning_notifications BEGIN
    UPDATE history_phone_snapshot_revisions SET work_today = work_today + 1;
END;
CREATE TRIGGER phone_notice_delete AFTER DELETE ON planning_notifications BEGIN
    UPDATE history_phone_snapshot_revisions SET work_today = work_today + 1;
END;
CREATE TRIGGER phone_activity_insert AFTER INSERT ON planning_task_activity
WHEN new.kind = 'relation' BEGIN
    UPDATE history_phone_snapshot_revisions SET work_today = work_today + 1;
END;
CREATE TRIGGER phone_activity_update AFTER UPDATE ON planning_task_activity
WHEN old.kind = 'relation' OR new.kind = 'relation' BEGIN
    UPDATE history_phone_snapshot_revisions SET work_today = work_today + 1;
END;
CREATE TRIGGER phone_activity_delete AFTER DELETE ON planning_task_activity
WHEN old.kind = 'relation' BEGIN
    UPDATE history_phone_snapshot_revisions SET work_today = work_today + 1;
END;
CREATE TRIGGER phone_activity_agent_insert AFTER INSERT ON planning_activity_agents BEGIN
    UPDATE history_phone_snapshot_revisions SET work_today = work_today + 1;
END;
CREATE TRIGGER phone_activity_agent_update AFTER UPDATE OF activity_id, agent ON planning_activity_agents BEGIN
    UPDATE history_phone_snapshot_revisions SET work_today = work_today + 1;
END;
CREATE TRIGGER phone_activity_agent_delete AFTER DELETE ON planning_activity_agents BEGIN
    UPDATE history_phone_snapshot_revisions SET work_today = work_today + 1;
END;
CREATE TRIGGER phone_comment_insert AFTER INSERT ON planning_task_comments BEGIN
    UPDATE history_phone_snapshot_revisions SET work_today = work_today + 1;
END;
CREATE TRIGGER phone_comment_update AFTER UPDATE OF id, body, edited_at_ms, created_at_ms, deleted_at_ms ON planning_task_comments BEGIN
    UPDATE history_phone_snapshot_revisions SET work_today = work_today + 1;
END;
CREATE TRIGGER phone_comment_delete AFTER DELETE ON planning_task_comments BEGIN
    UPDATE history_phone_snapshot_revisions SET work_today = work_today + 1;
END;
CREATE TRIGGER phone_comment_ask_insert AFTER INSERT ON planning_comment_asks BEGIN
    UPDATE history_phone_snapshot_revisions SET work_today = work_today + 1;
END;
CREATE TRIGGER phone_comment_ask_update AFTER UPDATE ON planning_comment_asks BEGIN
    UPDATE history_phone_snapshot_revisions SET work_today = work_today + 1;
END;
CREATE TRIGGER phone_comment_ask_delete AFTER DELETE ON planning_comment_asks BEGIN
    UPDATE history_phone_snapshot_revisions SET work_today = work_today + 1;
END;
CREATE TRIGGER phone_loop_insert AFTER INSERT ON planning_loops BEGIN
    UPDATE history_phone_snapshot_revisions SET work_today = work_today + 1;
END;
CREATE TRIGGER phone_loop_update AFTER UPDATE OF id, name ON planning_loops BEGIN
    UPDATE history_phone_snapshot_revisions SET work_today = work_today + 1;
END;
CREATE TRIGGER phone_loop_delete AFTER DELETE ON planning_loops BEGIN
    UPDATE history_phone_snapshot_revisions SET work_today = work_today + 1;
END;
CREATE TRIGGER phone_run_insert AFTER INSERT ON planning_loop_runs BEGIN
    UPDATE history_phone_snapshot_revisions SET work_today = work_today + 1;
END;
CREATE TRIGGER phone_run_update AFTER UPDATE OF id, loop_id, error ON planning_loop_runs
WHEN old.id IS NOT new.id OR old.loop_id IS NOT new.loop_id OR old.error IS NOT new.error BEGIN
    UPDATE history_phone_snapshot_revisions SET work_today = work_today + 1;
END;
CREATE TRIGGER phone_run_delete AFTER DELETE ON planning_loop_runs BEGIN
    UPDATE history_phone_snapshot_revisions SET work_today = work_today + 1;
END;
CREATE TRIGGER phone_initiative_insert AFTER INSERT ON planning_initiatives BEGIN
    UPDATE history_phone_snapshot_revisions SET work_today = work_today + 1;
END;
CREATE TRIGGER phone_initiative_update AFTER UPDATE OF id, name ON planning_initiatives BEGIN
    UPDATE history_phone_snapshot_revisions SET work_today = work_today + 1;
END;
CREATE TRIGGER phone_initiative_delete AFTER DELETE ON planning_initiatives BEGIN
    UPDATE history_phone_snapshot_revisions SET work_today = work_today + 1;
END;
CREATE TRIGGER phone_view_insert AFTER INSERT ON planning_views BEGIN
    UPDATE history_phone_snapshot_revisions SET work_today = work_today + 1;
END;
CREATE TRIGGER phone_view_update AFTER UPDATE OF id, name ON planning_views BEGIN
    UPDATE history_phone_snapshot_revisions SET work_today = work_today + 1;
END;
CREATE TRIGGER phone_view_delete AFTER DELETE ON planning_views BEGIN
    UPDATE history_phone_snapshot_revisions SET work_today = work_today + 1;
END;
CREATE TRIGGER phone_agent_session_insert AFTER INSERT ON planning_agent_sessions BEGIN
    UPDATE history_phone_snapshot_revisions SET work_today = work_today + 1;
END;
CREATE TRIGGER phone_agent_session_update AFTER UPDATE OF id, task_id, agent, created_at_ms, ended_at_ms, watched_session ON planning_agent_sessions BEGIN
    UPDATE history_phone_snapshot_revisions SET work_today = work_today + 1;
END;
CREATE TRIGGER phone_agent_session_delete AFTER DELETE ON planning_agent_sessions BEGIN
    UPDATE history_phone_snapshot_revisions SET work_today = work_today + 1;
END;
CREATE TRIGGER phone_agent_activity_insert AFTER INSERT ON planning_agent_activities BEGIN
    UPDATE history_phone_snapshot_revisions SET work_today = work_today + 1;
END;
CREATE TRIGGER phone_agent_activity_update AFTER UPDATE ON planning_agent_activities BEGIN
    UPDATE history_phone_snapshot_revisions SET work_today = work_today + 1;
END;
CREATE TRIGGER phone_agent_activity_delete AFTER DELETE ON planning_agent_activities BEGIN
    UPDATE history_phone_snapshot_revisions SET work_today = work_today + 1;
END;
