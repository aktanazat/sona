pub(crate) mod analysis_export;
mod app_imports;
#[cfg(test)]
mod artifact_trace_tests;
mod audio_retention;
pub(crate) mod automations;
#[cfg(test)]
mod automations_run_tests;
#[cfg(test)]
mod automations_tests;
mod call_speakers;
mod connections;
pub(crate) use connections::{NotesSendClaim, NotesSendRead};
mod context;
mod context_suggestions;
#[cfg(test)]
mod context_suggestions_tests;
#[cfg(test)]
mod conversation_bookmark_tests;
mod conversation_review;
mod custom_templates;
#[cfg(test)]
mod custom_templates_tests;
pub(crate) mod digest;
pub(crate) mod documents;
#[cfg(test)]
mod documents_tests;
pub(crate) mod evening;
#[cfg(test)]
mod evening_tests;
#[cfg(test)]
mod external_tests;
mod fence;
mod first_met;
#[cfg(test)]
mod first_met_tests;
mod folders;
#[cfg(test)]
mod folders_tests;
mod follow_up;
mod heard_plans;
#[cfg(test)]
mod heard_plans_tests;
pub(crate) mod learning;
#[cfg(test)]
mod learning_tests;
mod live_changes;
mod live_docs;
mod live_rooms;
pub(crate) use live_rooms::LiveRoom;
pub(crate) mod loops;
#[cfg(test)]
pub(crate) mod loops_tests;
pub(crate) mod meeting_maybe;
#[cfg(test)]
mod meeting_maybe_tests;
pub(crate) mod memory_index;
mod note_edits;
pub(crate) mod note_evidence;
#[cfg(test)]
mod note_evidence_tests;
mod open_windows;
#[cfg(test)]
mod open_windows_tests;
mod people;
pub(crate) use people::{validated_png, PersonProfileEdit};
mod prep;
pub(crate) mod privacy_inventory;
pub(crate) mod processing_speed;
pub(crate) mod prompts;
pub(crate) mod query_plane;
pub(crate) mod recall;
mod reel;
#[cfg(test)]
mod reel_tests;
#[cfg(test)]
mod remote_intelligence_tests;
mod said;
pub(crate) use said::{SaidWords, Within};
#[cfg(test)]
pub(crate) mod schema_tests;
mod search_projection;
use search_projection::rebuild_search_documents_in;
pub(crate) mod series;
#[cfg(test)]
mod series_tests;
mod snapshot_texts;
mod snapshots;
mod title;
#[cfg(test)]
mod title_tests;
pub(crate) mod today;
pub(crate) mod transcript_corrections;
mod transcript_retention;
pub(crate) mod voice_identity;
#[cfg(test)]
mod voice_identity_tests;
/// The encrypted-store fixture, and the one place a test builds one. Reachable
/// from the whole crate rather than just this module because the query plane
/// spans this store and dictation history and so lives outside `meeting/`
/// (see `MeetingSessionManager::store`), and a second fixture that opened its
/// own database would be a second answer to what a fresh corpus looks like.
#[cfg(test)]
pub(crate) mod workflow_core_tests;
#[cfg(test)]
mod workflow_receipt_tests;
mod workflows;
mod wrap;
#[cfg(test)]
mod wrap_tests;

use super::analytics::{
    AnalyticsSegment, MeetingActionItemState, MeetingAnalytics, MeetingNotesTemplate,
    MeetingUserNotes,
};
use super::capture::packet_start_offset_ns;
use super::cloud_bundle;
use super::conversation_review::ConversationBookmarkKind;
use super::ledger::{
    fold, rename_receipt_speakers, LedgerOutcomeCounts, LedgerThreadState, MeetingLedger,
    SpokenLine,
};
use super::template_types::{NotesTemplate, NotesTemplateChoice};
use super::types::*;
use super::words::{commits, normalized_words, says_words};
use crate::analytics::{local_days_start_utc_ms, DashboardTrendRequest, LocalCalendarRange};
use crate::managers::history::assert_history_free;
use crate::secrets::MeetingStorageKey;
use aes_gcm::aead::{Aead, KeyInit, Payload};
use aes_gcm::{Aes256Gcm, Nonce};
use chrono::{DateTime, Local};
use flate2::read::DeflateDecoder;
use flate2::write::DeflateEncoder;
use flate2::Compression;
use hkdf::Hkdf;
use rusqlite::{
    params, params_from_iter, Connection, OptionalExtension, Transaction, TransactionBehavior,
};
use rusqlite_migration::{Migrations, M};
use serde::{de::DeserializeOwned, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use uuid::Uuid;
use zeroize::Zeroizing;

pub const STORE_SCHEMA_VERSION: u32 = 2;
const RECORD_FORMAT_VERSION: u8 = 1;
const RECORD_FORMAT_VERSION_I16_DEFLATE: u8 = 2;
const RECORD_FORMAT_VERSION_ADPCM_DEFLATE: u8 = 3;
const COMPACT_TARGET_SAMPLE_RATE_HZ: u32 = 16_000;
const COMPACT_RECORD_TARGET_NS: u64 = 1_000_000_000;
const COMPACT_RECORD_MAX_FRAMES: u32 = 96_000;
const VACUUM_FREELIST_THRESHOLD_BYTES: u64 = 4 * 1024 * 1024;
const RECORD_MAGIC: [u8; 4] = *b"SMR1";
const RECORD_HEADER_BYTES: usize = 92;
const INDEX_PLAINTEXT_BYTES: usize = 48;
const INDEX_RECORD_BYTES: usize = 76;
const MISSING_OFFSET: u64 = u64::MAX;
// Bound metadata held while the visitor does I/O or transcription work.
const DURABLE_DESCRIPTOR_PAGE_SIZE: usize = 128;

/// How soon after a gap ends another of its kind must start to read as the
/// same loss. A lane coming out of a stall refuses and takes packets in turn
/// for a moment; a stall minutes later is a different place to look.
const GAP_CONTINUATION_NS: i64 = 1_000_000_000;

/// How long a deleted meeting stays undoable.
///
/// Thirty days, the horizon every desktop trash uses: long enough that "I
/// deleted the wrong meeting" is recoverable after a holiday, short enough that
/// deleting still means something. It is a constant rather than a setting
/// because a bin whose depth is configurable is a second retention policy to
/// explain.
const TRASH_RETENTION_MS: i64 = 30 * 24 * 60 * 60 * 1_000;

/// When a trashed meeting's undo runs out. One a retention setting removed
/// has no deadline: it stays until someone restores or deletes it.
fn trash_expires_at(cause_json: &str, deleted_at_utc_ms: i64) -> Result<Option<i64>, StoreError> {
    let by_retention = decode_json::<DeletionCause>(cause_json)? == DeletionCause::Retention;
    Ok((!by_retention).then_some(deleted_at_utc_ms.saturating_add(TRASH_RETENTION_MS)))
}

/// The three workflow tables, rebuilt around a widened allowed-value list.
///
/// SQLite cannot alter a `CHECK` constraint, and `workflow_runs` carries
/// foreign keys into both of the other two tables, so widening either
/// `workflow_settings.workflow_id` or `workflow_events.kind` means rebuilding
/// all three. Only the lists differ between migrations that do it, which is why
/// they are the only parameters: the column sets, the index definitions, the
/// rename order that lets `ALTER TABLE ... RENAME` rewrite the foreign keys,
/// the `INSERT ... SELECT` copies and the child-first drop order live here once
/// instead of once per migration.
///
/// The shadow tables are named the same way every time. A migration creates
/// them and drops them again before it returns, so no two rebuilds ever hold
/// the names at once.
///
/// The index definitions here are the live ones, not the ones that were live
/// when the first rebuild ran. `workflow_runs_once_idx` narrowed to `status =
/// 'ok'` in a later migration, and a rebuild that re-emitted the old predicate
/// would silently widen it back — so a migration that changes an index changes
/// it here as well. Earlier rebuilds now create the narrow index and the
/// narrowing migration recreates the same one, which leaves both a fresh
/// database and an upgraded one in the same state.
macro_rules! rebuilt_workflow_tables {
    (
        workflow_ids: $workflow_ids:literal,
        seeded: $seeded:literal,
        event_kinds: $event_kinds:literal $(,)?
    ) => {
        concat!(
            "
        DROP INDEX workflow_runs_once_idx;
        DROP INDEX workflow_runs_list_idx;
        DROP INDEX IF EXISTS workflow_runs_latest_idx;
        ALTER TABLE workflow_runs RENAME TO workflow_runs_rebuilding;
        ALTER TABLE workflow_events RENAME TO workflow_events_rebuilding;
        ALTER TABLE workflow_settings RENAME TO workflow_settings_rebuilding;

        CREATE TABLE workflow_settings (
            workflow_id TEXT PRIMARY KEY NOT NULL CHECK (workflow_id IN (",
            $workflow_ids,
            ")),
            enabled INTEGER NOT NULL CHECK (enabled IN (0, 1))
        );
        INSERT INTO workflow_settings(workflow_id, enabled)
        SELECT workflow_id, enabled FROM workflow_settings_rebuilding;
        INSERT INTO workflow_settings(workflow_id, enabled) VALUES ",
            $seeded,
            ";

        CREATE TABLE workflow_events (
            id TEXT PRIMARY KEY NOT NULL,
            kind TEXT NOT NULL CHECK (kind IN (",
            $event_kinds,
            ")),
            payload_json TEXT NOT NULL,
            occurred_at_utc_ms INTEGER NOT NULL,
            source TEXT NOT NULL,
            dedupe_key TEXT NOT NULL UNIQUE
        );
        INSERT INTO workflow_events
        SELECT * FROM workflow_events_rebuilding;

        CREATE TABLE workflow_runs (
            id TEXT PRIMARY KEY NOT NULL,
            workflow_id TEXT NOT NULL REFERENCES workflow_settings(workflow_id),
            event_id TEXT NOT NULL REFERENCES workflow_events(id) ON DELETE CASCADE,
            status TEXT NOT NULL CHECK (status IN ('ok', 'failed', 'skipped')),
            started_at_utc_ms INTEGER NOT NULL,
            finished_at_utc_ms INTEGER NOT NULL,
            outcome_summary TEXT NOT NULL,
            error TEXT
        );
        INSERT INTO workflow_runs
        SELECT * FROM workflow_runs_rebuilding;
        CREATE UNIQUE INDEX workflow_runs_once_idx
            ON workflow_runs(workflow_id, event_id)
            WHERE status = 'ok';
        CREATE INDEX workflow_runs_list_idx
            ON workflow_runs(started_at_utc_ms DESC, id DESC);
        CREATE INDEX workflow_runs_latest_idx
            ON workflow_runs(workflow_id, started_at_utc_ms DESC, id DESC);

        DROP TABLE workflow_runs_rebuilding;
        DROP TABLE workflow_events_rebuilding;
        DROP TABLE workflow_settings_rebuilding;
        "
        )
    };
}

static MIGRATIONS: &[M] = &[
    M::up(
        "
        CREATE TABLE meeting_sessions (
            id TEXT PRIMARY KEY NOT NULL,
            phase TEXT NOT NULL CHECK (phase IN (
                'preflight', 'starting', 'capturing_recording', 'capturing_pausing',
                'capturing_paused', 'capturing_resuming', 'stopping', 'processing',
                'review_ready', 'recovery_required', 'deleting'
            )),
            revision INTEGER NOT NULL CHECK (revision >= 0),
            title TEXT NOT NULL,
            origin_kind TEXT NOT NULL,
            preflight_json TEXT NOT NULL,
            created_at_utc_ms INTEGER NOT NULL,
            started_at_utc_ms INTEGER,
            ended_at_utc_ms INTEGER,
            recovered_at_utc_ms INTEGER,
            successful_plan_id TEXT,
            processing_status TEXT NOT NULL,
            retention_policy_json TEXT NOT NULL,
            delete_after_utc_ms INTEGER,
            current_transcript_revision_id TEXT
        );
        CREATE TABLE meeting_session_events (
            session_id TEXT NOT NULL REFERENCES meeting_sessions(id) ON DELETE CASCADE,
            sequence INTEGER NOT NULL,
            prior_phase TEXT,
            next_phase TEXT NOT NULL,
            event_kind TEXT NOT NULL,
            observed_at_utc_ms INTEGER NOT NULL,
            session_offset_ns INTEGER,
            details_json TEXT NOT NULL,
            PRIMARY KEY (session_id, sequence)
        );
        CREATE TABLE meeting_run_plans (
            plan_id TEXT PRIMARY KEY NOT NULL,
            session_id TEXT NOT NULL REFERENCES meeting_sessions(id) ON DELETE CASCADE,
            attempt_number INTEGER NOT NULL CHECK (attempt_number > 0),
            schema_version INTEGER NOT NULL,
            consent_id TEXT NOT NULL,
            canonical_plan_json TEXT NOT NULL,
            created_at_utc_ms INTEGER NOT NULL,
            UNIQUE (session_id, attempt_number)
        );
        CREATE TRIGGER meeting_run_plans_immutable
        BEFORE UPDATE ON meeting_run_plans
        BEGIN SELECT RAISE(ABORT, 'meeting run plans are immutable'); END;
        CREATE TABLE meeting_consents (
            consent_id TEXT PRIMARY KEY NOT NULL,
            session_id TEXT NOT NULL REFERENCES meeting_sessions(id) ON DELETE CASCADE,
            attempt_number INTEGER NOT NULL CHECK (attempt_number > 0),
            preflight_revision INTEGER NOT NULL,
            policy_version INTEGER NOT NULL,
            acknowledgement_json TEXT NOT NULL,
            acknowledged_at_utc_ms INTEGER NOT NULL,
            UNIQUE (session_id, attempt_number)
        );
        CREATE TRIGGER meeting_consents_immutable
        BEFORE UPDATE ON meeting_consents
        BEGIN SELECT RAISE(ABORT, 'meeting consents are immutable'); END;
        CREATE TABLE meeting_capture_windows (
            session_id TEXT NOT NULL REFERENCES meeting_sessions(id) ON DELETE CASCADE,
            sequence INTEGER NOT NULL,
            start_offset_ns INTEGER NOT NULL CHECK (start_offset_ns >= 0),
            end_offset_ns INTEGER,
            close_reason TEXT,
            PRIMARY KEY (session_id, sequence)
        );
        CREATE TABLE meeting_source_tracks (
            track_id TEXT PRIMARY KEY NOT NULL,
            session_id TEXT NOT NULL REFERENCES meeting_sessions(id) ON DELETE CASCADE,
            plan_id TEXT NOT NULL REFERENCES meeting_run_plans(plan_id) ON DELETE CASCADE,
            source_kind TEXT NOT NULL CHECK (source_kind IN ('microphone', 'system_audio')),
            required INTEGER NOT NULL,
            requested INTEGER NOT NULL,
            descriptor_json TEXT NOT NULL,
            timestamp_bridge_json TEXT NOT NULL,
            format_json TEXT,
            first_offset_ns INTEGER,
            last_offset_ns INTEGER,
            health TEXT NOT NULL,
            UNIQUE (session_id, source_kind)
        );
        CREATE TABLE meeting_source_clock_epochs (
            track_id TEXT NOT NULL REFERENCES meeting_source_tracks(track_id) ON DELETE CASCADE,
            source_epoch INTEGER NOT NULL,
            format_epoch INTEGER NOT NULL,
            bridge_json TEXT NOT NULL,
            observed_host_monotonic_ns INTEGER NOT NULL,
            PRIMARY KEY (track_id, source_epoch, format_epoch)
        );
        CREATE TABLE meeting_track_records (
            track_id TEXT NOT NULL REFERENCES meeting_source_tracks(track_id) ON DELETE CASCADE,
            source_sequence INTEGER NOT NULL,
            source_epoch INTEGER NOT NULL,
            start_offset_ns INTEGER,
            duration_ns INTEGER NOT NULL CHECK (duration_ns >= 0),
            frame_count INTEGER NOT NULL CHECK (frame_count >= 0),
            record_offset_bytes INTEGER NOT NULL CHECK (record_offset_bytes >= 0),
            record_bytes INTEGER NOT NULL CHECK (record_bytes > 0),
            durable_at_utc_ms INTEGER NOT NULL,
            PRIMARY KEY (track_id, source_sequence)
        );
        CREATE TABLE meeting_track_checkpoints (
            track_id TEXT PRIMARY KEY NOT NULL REFERENCES meeting_source_tracks(track_id) ON DELETE CASCADE,
            next_sequence INTEGER NOT NULL,
            durable_offset_ns INTEGER,
            durable_bytes INTEGER NOT NULL,
            updated_at_utc_ms INTEGER NOT NULL
        );
        CREATE TABLE meeting_source_gaps (
            gap_id INTEGER PRIMARY KEY AUTOINCREMENT,
            track_id TEXT NOT NULL REFERENCES meeting_source_tracks(track_id) ON DELETE CASCADE,
            source_epoch INTEGER NOT NULL,
            start_offset_ns INTEGER,
            end_offset_ns INTEGER,
            reason TEXT NOT NULL,
            dropped_frames INTEGER,
            observed_at_utc_ms INTEGER NOT NULL,
            details_json TEXT NOT NULL
        );
        CREATE TABLE meeting_operation_receipts (
            operation_id TEXT PRIMARY KEY NOT NULL,
            session_id TEXT,
            receipt_json TEXT NOT NULL,
            created_at_utc_ms INTEGER NOT NULL
        );
        CREATE TABLE meeting_retention_policy (
            singleton INTEGER PRIMARY KEY CHECK (singleton = 1),
            policy_json TEXT NOT NULL,
            revision INTEGER NOT NULL
        );
        INSERT INTO meeting_retention_policy(singleton, policy_json, revision)
        VALUES (1, '{\"kind\":\"delete_after_days\",\"days\":30}', 0);
        CREATE TABLE meeting_deletion_jobs (
            job_id TEXT PRIMARY KEY NOT NULL,
            session_id TEXT NOT NULL,
            cause TEXT NOT NULL,
            live_relative_path TEXT NOT NULL,
            trash_relative_path TEXT NOT NULL,
            state TEXT NOT NULL,
            created_at_utc_ms INTEGER NOT NULL,
            updated_at_utc_ms INTEGER NOT NULL
        );
        CREATE TABLE meeting_deletion_receipts (
            job_id TEXT PRIMARY KEY NOT NULL,
            cause TEXT NOT NULL,
            completed_at_utc_ms INTEGER NOT NULL
        );
        CREATE INDEX meeting_sessions_created_idx ON meeting_sessions(created_at_utc_ms DESC);
        CREATE INDEX meeting_session_events_session_idx ON meeting_session_events(session_id, sequence);
        CREATE INDEX meeting_tracks_session_idx ON meeting_source_tracks(session_id, source_kind);
        CREATE INDEX meeting_records_track_idx ON meeting_track_records(track_id, source_sequence);
        CREATE INDEX meeting_gaps_track_idx ON meeting_source_gaps(track_id, gap_id);
        CREATE INDEX meeting_deletion_jobs_state_idx ON meeting_deletion_jobs(state);
        ",
    ),
    M::up(
        "
        CREATE TABLE meeting_speakers (
            speaker_id TEXT PRIMARY KEY NOT NULL,
            session_id TEXT NOT NULL REFERENCES meeting_sessions(id) ON DELETE CASCADE,
            source_kind TEXT NOT NULL,
            display_name TEXT NOT NULL,
            revision INTEGER NOT NULL,
            merged_into_speaker_id TEXT
        );
        CREATE TABLE meeting_transcript_revisions (
            transcript_revision_id TEXT PRIMARY KEY NOT NULL,
            session_id TEXT NOT NULL REFERENCES meeting_sessions(id) ON DELETE CASCADE,
            engine_id TEXT NOT NULL,
            model_version TEXT,
            destination_json TEXT NOT NULL,
            source_set_json TEXT NOT NULL,
            language TEXT NOT NULL,
            state TEXT NOT NULL,
            created_at_utc_ms INTEGER NOT NULL,
            completed_at_utc_ms INTEGER,
            error_code TEXT
        );
        CREATE TABLE meeting_transcript_segments (
            segment_id TEXT PRIMARY KEY NOT NULL,
            transcript_revision_id TEXT NOT NULL REFERENCES meeting_transcript_revisions(transcript_revision_id) ON DELETE CASCADE,
            track_id TEXT NOT NULL REFERENCES meeting_source_tracks(track_id) ON DELETE CASCADE,
            ordinal INTEGER NOT NULL,
            start_offset_ns INTEGER NOT NULL,
            end_offset_ns INTEGER NOT NULL,
            speaker_id TEXT NOT NULL REFERENCES meeting_speakers(speaker_id) ON DELETE RESTRICT,
            base_text TEXT NOT NULL,
            confidence_milli INTEGER,
            UNIQUE (transcript_revision_id, ordinal)
        );
        CREATE TRIGGER meeting_transcript_segments_immutable
        BEFORE UPDATE ON meeting_transcript_segments
        BEGIN SELECT RAISE(ABORT, 'meeting transcript segments are immutable'); END;
        CREATE TABLE meeting_segment_edits (
            segment_id TEXT NOT NULL REFERENCES meeting_transcript_segments(segment_id) ON DELETE CASCADE,
            edit_sequence INTEGER NOT NULL,
            replacement_text TEXT NOT NULL,
            removed INTEGER NOT NULL,
            operator_at_utc_ms INTEGER NOT NULL,
            PRIMARY KEY (segment_id, edit_sequence)
        );
        CREATE TABLE meeting_notes (
            note_id TEXT PRIMARY KEY NOT NULL,
            session_id TEXT NOT NULL REFERENCES meeting_sessions(id) ON DELETE CASCADE,
            start_offset_ns INTEGER,
            end_offset_ns INTEGER,
            body TEXT NOT NULL,
            note_revision INTEGER NOT NULL,
            created_at_utc_ms INTEGER NOT NULL,
            updated_at_utc_ms INTEGER NOT NULL
        );
        CREATE TABLE meeting_artifacts (
            artifact_id TEXT PRIMARY KEY NOT NULL,
            session_id TEXT NOT NULL REFERENCES meeting_sessions(id) ON DELETE CASCADE,
            kind TEXT NOT NULL,
            transcript_revision_id TEXT,
            input_revision INTEGER NOT NULL,
            state TEXT NOT NULL,
            created_at_utc_ms INTEGER NOT NULL
        );
        CREATE TABLE meeting_search_documents (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            session_id TEXT NOT NULL REFERENCES meeting_sessions(id) ON DELETE CASCADE,
            entity_kind TEXT NOT NULL,
            entity_id TEXT NOT NULL,
            content TEXT NOT NULL,
            UNIQUE (session_id, entity_kind, entity_id)
        );
        CREATE VIRTUAL TABLE meeting_search_fts USING fts5(
            content,
            content='meeting_search_documents',
            content_rowid='id'
        );
        CREATE TRIGGER meeting_search_documents_insert AFTER INSERT ON meeting_search_documents BEGIN
            INSERT INTO meeting_search_fts(rowid, content) VALUES (new.id, new.content);
        END;
        CREATE TRIGGER meeting_search_documents_delete AFTER DELETE ON meeting_search_documents BEGIN
            INSERT INTO meeting_search_fts(meeting_search_fts, rowid, content)
            VALUES ('delete', old.id, old.content);
        END;
        CREATE TRIGGER meeting_search_documents_update AFTER UPDATE OF content ON meeting_search_documents BEGIN
            INSERT INTO meeting_search_fts(meeting_search_fts, rowid, content)
            VALUES ('delete', old.id, old.content);
            INSERT INTO meeting_search_fts(rowid, content) VALUES (new.id, new.content);
        END;
        CREATE TABLE meeting_questions (
            question_id TEXT PRIMARY KEY NOT NULL,
            session_id TEXT NOT NULL REFERENCES meeting_sessions(id) ON DELETE CASCADE,
            question_text TEXT NOT NULL,
            answer_state TEXT NOT NULL,
            answer_text TEXT,
            revision INTEGER NOT NULL,
            created_at_utc_ms INTEGER NOT NULL
        );
        CREATE TABLE meeting_question_citations (
            question_id TEXT NOT NULL REFERENCES meeting_questions(question_id) ON DELETE CASCADE,
            ordinal INTEGER NOT NULL,
            citation_json TEXT NOT NULL,
            PRIMARY KEY (question_id, ordinal)
        );
        CREATE TABLE meeting_remote_jobs (
            job_id TEXT PRIMARY KEY NOT NULL,
            session_id TEXT,
            destination_id TEXT NOT NULL,
            non_secret_reference TEXT,
            state TEXT NOT NULL,
            cancellation_requested INTEGER NOT NULL,
            created_at_utc_ms INTEGER NOT NULL,
            updated_at_utc_ms INTEGER NOT NULL
        );
        CREATE TABLE meeting_export_receipts (
            export_receipt_id TEXT PRIMARY KEY NOT NULL,
            session_id TEXT NOT NULL REFERENCES meeting_sessions(id) ON DELETE CASCADE,
            format TEXT NOT NULL,
            snapshot_revision INTEGER NOT NULL,
            capture_completeness TEXT NOT NULL,
            transcript_revision_id TEXT,
            created_at_utc_ms INTEGER NOT NULL
        );
        CREATE INDEX meeting_segments_revision_idx ON meeting_transcript_segments(transcript_revision_id, ordinal);
        CREATE INDEX meeting_notes_session_idx ON meeting_notes(session_id, updated_at_utc_ms);
        CREATE INDEX meeting_questions_session_idx ON meeting_questions(session_id, created_at_utc_ms);
        ",
    ),
    M::up(
        "
        ALTER TABLE meeting_sessions ADD COLUMN current_diarization_generation_id TEXT;
        ALTER TABLE meeting_sessions ADD COLUMN diarization_status TEXT NOT NULL DEFAULT 'not_requested';
        ALTER TABLE meeting_sessions ADD COLUMN diarization_model_id TEXT;
        ALTER TABLE meeting_sessions ADD COLUMN diarization_model_version TEXT;
        ALTER TABLE meeting_questions ADD COLUMN scope_json TEXT NOT NULL DEFAULT '{\"kind\":\"this_meeting\"}';
        ALTER TABLE meeting_questions ADD COLUMN input_revision INTEGER NOT NULL DEFAULT 0;
        CREATE TABLE meeting_artifact_revisions (
            artifact_id TEXT PRIMARY KEY NOT NULL,
            session_id TEXT NOT NULL REFERENCES meeting_sessions(id) ON DELETE CASCADE,
            transcript_revision_id TEXT NOT NULL REFERENCES meeting_transcript_revisions(transcript_revision_id) ON DELETE CASCADE,
            input_revision INTEGER NOT NULL,
            template_id TEXT NOT NULL,
            template_version INTEGER NOT NULL,
            generation_key TEXT NOT NULL,
            state TEXT NOT NULL,
            content_json TEXT,
            generated_at_utc_ms INTEGER NOT NULL,
            UNIQUE (session_id, generation_key)
        );
        CREATE TABLE meeting_diarization_generations (
            generation_id TEXT PRIMARY KEY NOT NULL,
            session_id TEXT NOT NULL REFERENCES meeting_sessions(id) ON DELETE CASCADE,
            transcript_revision_id TEXT NOT NULL REFERENCES meeting_transcript_revisions(transcript_revision_id) ON DELETE CASCADE,
            input_revision INTEGER NOT NULL,
            model_id TEXT NOT NULL,
            model_version TEXT NOT NULL,
            state TEXT NOT NULL,
            created_at_utc_ms INTEGER NOT NULL,
            completed_at_utc_ms INTEGER
        );
        CREATE TABLE meeting_diarization_assignments (
            generation_id TEXT NOT NULL REFERENCES meeting_diarization_generations(generation_id) ON DELETE CASCADE,
            segment_id TEXT NOT NULL REFERENCES meeting_transcript_segments(segment_id) ON DELETE CASCADE,
            speaker_id TEXT NOT NULL REFERENCES meeting_speakers(speaker_id) ON DELETE RESTRICT,
            assignment_kind TEXT NOT NULL,
            PRIMARY KEY (generation_id, segment_id)
        );
        CREATE INDEX meeting_artifact_revisions_session_idx
            ON meeting_artifact_revisions(session_id, generated_at_utc_ms DESC);
        CREATE INDEX meeting_diarization_generations_session_idx
            ON meeting_diarization_generations(session_id, created_at_utc_ms DESC);
        CREATE INDEX meeting_diarization_assignments_segment_idx
            ON meeting_diarization_assignments(segment_id, generation_id);
        ",
    ),
    M::up(
        "
        CREATE TABLE meeting_cloud_state (
            singleton INTEGER PRIMARY KEY NOT NULL CHECK (singleton = 1),
            vault_id TEXT NOT NULL,
            device_id TEXT NOT NULL,
            endpoint TEXT NOT NULL,
            cursor TEXT,
            snapshot_high_water TEXT,
            clock_offset_ms INTEGER NOT NULL,
            paused INTEGER NOT NULL CHECK (paused IN (0, 1)),
            updated_at_utc_ms INTEGER NOT NULL
        );
        CREATE TABLE meeting_cloud_capabilities (
            endpoint TEXT PRIMARY KEY NOT NULL,
            capabilities_json TEXT NOT NULL,
            fetched_at_utc_ms INTEGER NOT NULL
        );
        CREATE TABLE meeting_cloud_heads (
            object_id TEXT PRIMARY KEY NOT NULL,
            source_session_id TEXT,
            remote_revision_id TEXT,
            tombstone INTEGER NOT NULL CHECK (tombstone IN (0, 1)),
            acknowledged_revision_id TEXT,
            change_sequence INTEGER NOT NULL CHECK (change_sequence >= 0),
            updated_at_utc_ms INTEGER NOT NULL
        );
        CREATE TABLE meeting_cloud_outbox (
            outbox_id TEXT PRIMARY KEY NOT NULL,
            kind TEXT NOT NULL CHECK (kind IN ('object', 'tombstone', 'share')),
            object_id TEXT NOT NULL,
            source_session_id TEXT,
            source_revision INTEGER,
            base_remote_revision_id TEXT,
            share_content_kind TEXT CHECK (share_content_kind IN ('capability_bundle', 'browser_markdown')),
            remote_revision_id TEXT,
            upload_id TEXT,
            idempotency_key TEXT NOT NULL UNIQUE,
            state TEXT NOT NULL CHECK (state IN ('pending', 'claimed', 'completed', 'cancelled', 'terminal')),
            attempt_count INTEGER NOT NULL CHECK (attempt_count >= 0),
            next_attempt_utc_ms INTEGER NOT NULL,
            terminal_error TEXT,
            payload_relative_dir TEXT NOT NULL CHECK (payload_relative_dir GLOB '.cloud-outbox/*'),
            claim_token TEXT,
            claimed_at_utc_ms INTEGER,
            created_at_utc_ms INTEGER NOT NULL,
            updated_at_utc_ms INTEGER NOT NULL,
            CHECK ((kind = 'share' AND share_content_kind IS NOT NULL)
                OR (kind != 'share' AND share_content_kind IS NULL))
        );
        CREATE TABLE meeting_cloud_outbox_chunks (
            outbox_id TEXT NOT NULL REFERENCES meeting_cloud_outbox(outbox_id) ON DELETE CASCADE,
            chunk_index INTEGER NOT NULL CHECK (chunk_index >= 0),
            size_bytes INTEGER NOT NULL CHECK (size_bytes >= 0),
            sha256 TEXT NOT NULL,
            accepted INTEGER NOT NULL CHECK (accepted IN (0, 1)),
            accepted_at_utc_ms INTEGER,
            PRIMARY KEY (outbox_id, chunk_index)
        );
        CREATE TABLE meeting_cloud_conflicts (
            object_id TEXT PRIMARY KEY NOT NULL,
            source_session_id TEXT,
            source_revision INTEGER,
            remote_revision_id TEXT NOT NULL,
            remote_sequence INTEGER NOT NULL CHECK (remote_sequence >= 0),
            remote_bundle_relative_path TEXT NOT NULL CHECK (remote_bundle_relative_path GLOB '.cloud-conflicts/*'),
            detected_at_utc_ms INTEGER NOT NULL
        );
        CREATE TABLE meeting_cloud_shares (
            share_id TEXT PRIMARY KEY NOT NULL,
            object_id TEXT NOT NULL,
            source_session_id TEXT,
            expires_at_utc_ms INTEGER NOT NULL,
            state TEXT NOT NULL CHECK (state IN ('pending', 'active', 'revoked', 'failed')),
            content_kind TEXT NOT NULL CHECK (content_kind IN ('capability_bundle', 'browser_markdown')),
            encrypted_link_material TEXT NOT NULL,
            outbox_id TEXT,
            revoked_at_utc_ms INTEGER,
            created_at_utc_ms INTEGER NOT NULL,
            updated_at_utc_ms INTEGER NOT NULL
        );
        CREATE INDEX meeting_cloud_heads_session_idx
            ON meeting_cloud_heads(source_session_id, updated_at_utc_ms DESC);
        CREATE INDEX meeting_cloud_outbox_due_idx
            ON meeting_cloud_outbox(state, next_attempt_utc_ms, created_at_utc_ms);
        CREATE INDEX meeting_cloud_outbox_session_idx
            ON meeting_cloud_outbox(source_session_id, state, created_at_utc_ms);
        CREATE INDEX meeting_cloud_conflicts_session_idx
            ON meeting_cloud_conflicts(source_session_id, detected_at_utc_ms DESC);
        CREATE INDEX meeting_cloud_shares_session_idx
            ON meeting_cloud_shares(source_session_id, state, expires_at_utc_ms);
        CREATE TRIGGER meeting_cloud_outbox_intent_immutable
        BEFORE UPDATE ON meeting_cloud_outbox
        WHEN NEW.kind IS NOT OLD.kind
          OR NEW.object_id IS NOT OLD.object_id
          OR NEW.source_session_id IS NOT OLD.source_session_id
          OR NEW.source_revision IS NOT OLD.source_revision
          OR NEW.base_remote_revision_id IS NOT OLD.base_remote_revision_id
          OR NEW.idempotency_key IS NOT OLD.idempotency_key
          OR NEW.payload_relative_dir IS NOT OLD.payload_relative_dir
          OR NEW.created_at_utc_ms IS NOT OLD.created_at_utc_ms
        BEGIN SELECT RAISE(ABORT, 'meeting cloud outbox intent is immutable'); END;
        CREATE TRIGGER meeting_cloud_outbox_chunks_mutable_only_before_claim
        BEFORE INSERT ON meeting_cloud_outbox_chunks
        WHEN (SELECT state FROM meeting_cloud_outbox WHERE outbox_id = NEW.outbox_id) != 'pending'
        BEGIN SELECT RAISE(ABORT, 'meeting cloud chunks must be staged before claim'); END;
        CREATE TRIGGER meeting_cloud_outbox_chunk_metadata_immutable
        BEFORE UPDATE ON meeting_cloud_outbox_chunks
        WHEN NEW.outbox_id IS NOT OLD.outbox_id
          OR NEW.chunk_index IS NOT OLD.chunk_index
          OR NEW.size_bytes IS NOT OLD.size_bytes
          OR NEW.sha256 IS NOT OLD.sha256
        BEGIN SELECT RAISE(ABORT, 'meeting cloud chunk metadata is immutable'); END;
        CREATE TRIGGER meeting_cloud_outbox_chunk_acceptance_monotonic
        BEFORE UPDATE OF accepted ON meeting_cloud_outbox_chunks
        WHEN OLD.accepted = 1 AND NEW.accepted != 1
        BEGIN SELECT RAISE(ABORT, 'meeting cloud chunk acceptance is monotonic'); END;
        ",
    ),
    M::up(
        "
        CREATE TABLE meeting_user_notes (
            session_id TEXT PRIMARY KEY NOT NULL REFERENCES meeting_sessions(id) ON DELETE CASCADE,
            body TEXT NOT NULL,
            template_id TEXT NOT NULL,
            note_revision INTEGER NOT NULL CHECK (note_revision >= 0),
            updated_at_utc_ms INTEGER NOT NULL
        );
        CREATE TABLE meeting_action_item_states (
            artifact_id TEXT NOT NULL REFERENCES meeting_artifact_revisions(artifact_id) ON DELETE CASCADE,
            action_index INTEGER NOT NULL CHECK (action_index >= 0),
            session_id TEXT NOT NULL REFERENCES meeting_sessions(id) ON DELETE CASCADE,
            done INTEGER NOT NULL CHECK (done IN (0, 1)),
            updated_at_utc_ms INTEGER NOT NULL,
            PRIMARY KEY (artifact_id, action_index)
        );
        CREATE TABLE meeting_conversation_metrics (
            session_id TEXT PRIMARY KEY NOT NULL REFERENCES meeting_sessions(id) ON DELETE CASCADE,
            input_revision INTEGER NOT NULL,
            metrics_json TEXT NOT NULL,
            computed_at_utc_ms INTEGER NOT NULL
        );
        CREATE INDEX meeting_action_item_states_session_idx
            ON meeting_action_item_states(session_id, artifact_id, action_index);
        ",
    ),
    M::up(
        "
        CREATE TABLE people_state (
            singleton INTEGER PRIMARY KEY NOT NULL CHECK (singleton = 1),
            revision INTEGER NOT NULL CHECK (revision >= 0)
        );
        INSERT INTO people_state(singleton, revision) VALUES (1, 0);
        CREATE TABLE persons (
            id TEXT PRIMARY KEY NOT NULL,
            display_name TEXT NOT NULL CHECK (length(trim(display_name)) > 0),
            aliases_json TEXT NOT NULL,
            calendar_emails_json TEXT NOT NULL,
            created_at_utc_ms INTEGER NOT NULL,
            updated_at_utc_ms INTEGER NOT NULL
        );
        CREATE TABLE meeting_person_links (
            meeting_id TEXT NOT NULL REFERENCES meeting_sessions(id) ON DELETE CASCADE,
            person_id TEXT NOT NULL REFERENCES persons(id) ON DELETE CASCADE,
            source TEXT NOT NULL CHECK (source IN ('calendar', 'speaker', 'title', 'manual')),
            confidence TEXT NOT NULL CHECK (confidence IN ('confirmed', 'suggested')),
            created_at_utc_ms INTEGER NOT NULL,
            PRIMARY KEY (meeting_id, person_id)
        );
        CREATE INDEX meeting_person_links_person_idx
            ON meeting_person_links(person_id, confidence, created_at_utc_ms DESC);

        CREATE TABLE document_state (
            singleton INTEGER PRIMARY KEY NOT NULL CHECK (singleton = 1),
            revision INTEGER NOT NULL CHECK (revision >= 0)
        );
        INSERT INTO document_state(singleton, revision) VALUES (1, 0);
        CREATE TABLE documents (
            id TEXT PRIMARY KEY NOT NULL,
            title TEXT NOT NULL CHECK (length(trim(title)) > 0),
            source_name TEXT NOT NULL CHECK (length(trim(source_name)) > 0),
            media_type TEXT NOT NULL CHECK (media_type IN ('text/plain', 'text/markdown')),
            content TEXT NOT NULL,
            created_at_utc_ms INTEGER NOT NULL,
            updated_at_utc_ms INTEGER NOT NULL
        );
        CREATE TABLE document_person_links (
            document_id TEXT NOT NULL REFERENCES documents(id) ON DELETE CASCADE,
            person_id TEXT NOT NULL REFERENCES persons(id) ON DELETE CASCADE,
            created_at_utc_ms INTEGER NOT NULL,
            PRIMARY KEY (document_id, person_id)
        );
        CREATE INDEX document_person_links_person_idx
            ON document_person_links(person_id, created_at_utc_ms DESC);

        CREATE TABLE workflow_state (
            singleton INTEGER PRIMARY KEY NOT NULL CHECK (singleton = 1),
            revision INTEGER NOT NULL CHECK (revision >= 0)
        );
        INSERT INTO workflow_state(singleton, revision) VALUES (1, 0);
        CREATE TABLE workflow_settings (
            workflow_id TEXT PRIMARY KEY NOT NULL CHECK (workflow_id IN (
                'person_linking', 'pre_meeting_briefing', 'continuity',
                'vocabulary_mining', 'document_linking'
            )),
            enabled INTEGER NOT NULL CHECK (enabled IN (0, 1))
        );
        INSERT INTO workflow_settings(workflow_id, enabled) VALUES
            ('person_linking', 1),
            ('pre_meeting_briefing', 1),
            ('continuity', 1),
            ('vocabulary_mining', 1),
            ('document_linking', 1);
        CREATE TABLE workflow_events (
            id TEXT PRIMARY KEY NOT NULL,
            kind TEXT NOT NULL CHECK (kind IN (
                'meeting_finalized', 'meeting_started', 'speaker_renamed',
                'audio_imported', 'doc_ingested', 'calendar_meeting_detected',
                'agent_hook_event'
            )),
            payload_json TEXT NOT NULL,
            occurred_at_utc_ms INTEGER NOT NULL,
            source TEXT NOT NULL,
            dedupe_key TEXT NOT NULL UNIQUE
        );
        CREATE TABLE workflow_runs (
            id TEXT PRIMARY KEY NOT NULL,
            workflow_id TEXT NOT NULL REFERENCES workflow_settings(workflow_id),
            event_id TEXT NOT NULL REFERENCES workflow_events(id) ON DELETE CASCADE,
            status TEXT NOT NULL CHECK (status IN ('ok', 'failed', 'skipped')),
            started_at_utc_ms INTEGER NOT NULL,
            finished_at_utc_ms INTEGER NOT NULL,
            outcome_summary TEXT NOT NULL,
            error TEXT
        );
        CREATE UNIQUE INDEX workflow_runs_once_idx
            ON workflow_runs(workflow_id, event_id)
            WHERE status IN ('ok', 'failed');
        CREATE INDEX workflow_runs_list_idx
            ON workflow_runs(started_at_utc_ms DESC, id DESC);
        CREATE TABLE meeting_calendar_facts (
            session_id TEXT PRIMARY KEY NOT NULL
                REFERENCES meeting_sessions(id) ON DELETE CASCADE,
            event_key TEXT NOT NULL,
            event_json TEXT NOT NULL
        );
        ",
    ),
    M::up(
        "
        ALTER TABLE workflow_state
            ADD COLUMN run_revision INTEGER NOT NULL DEFAULT 0
            CHECK (run_revision >= 0);
        CREATE TABLE document_ingest_operations (
            operation_id TEXT PRIMARY KEY NOT NULL,
            result_json TEXT NOT NULL,
            created_at_utc_ms INTEGER NOT NULL
        );
        ",
    ),
    M::up(concat!(
        "
        CREATE TABLE meeting_series_consents (
            series_key TEXT PRIMARY KEY NOT NULL,
            policy_version INTEGER NOT NULL,
            granted_at_utc_ms INTEGER NOT NULL,
            acknowledged_sources_json TEXT NOT NULL,
            revoked_at_utc_ms INTEGER
        );
        CREATE TABLE meeting_consent_panel_state (
            singleton INTEGER PRIMARY KEY NOT NULL CHECK (singleton = 1),
            first_prompt_shown_at_utc_ms INTEGER
        );
        INSERT INTO meeting_consent_panel_state(singleton, first_prompt_shown_at_utc_ms)
        VALUES (1, NULL);
        ",
        rebuilt_workflow_tables!(
            workflow_ids: "
                'person_linking', 'pre_meeting_briefing', 'continuity',
                'vocabulary_mining', 'document_linking', 'meeting_activity'
            ",
            seeded: "('meeting_activity', 1)",
            event_kinds: "
                'meeting_finalized', 'meeting_started', 'speaker_renamed',
                'audio_imported', 'doc_ingested', 'calendar_meeting_detected',
                'agent_hook_event', 'meeting_prompt_recorded',
                'meeting_prompt_ignored', 'meeting_auto_record_started',
                'meeting_auto_record_stopped'
            ",
        ),
    )),
    // The six local learning loops. Two allowed-value lists have to widen —
    // `workflow_settings.workflow_id` and `workflow_events.kind` — so the three
    // workflow tables go through the shared rebuild.
    M::up(concat!(
        "
        ALTER TABLE workflow_state
            ADD COLUMN learning_revision INTEGER NOT NULL DEFAULT 0
            CHECK (learning_revision >= 0);
        ",
        rebuilt_workflow_tables!(
            workflow_ids: "
                'person_linking', 'pre_meeting_briefing', 'continuity',
                'vocabulary_mining', 'document_linking', 'meeting_activity',
                'spoken_punctuation', 'correction_learning', 'mode_habits',
                'capture_advisor', 'series_priming'
            ",
            seeded: "
                ('spoken_punctuation', 1),
                ('correction_learning', 1),
                ('mode_habits', 1),
                ('capture_advisor', 1),
                ('series_priming', 1)
            ",
            event_kinds: "
                'meeting_finalized', 'meeting_started', 'speaker_renamed',
                'audio_imported', 'doc_ingested', 'calendar_meeting_detected',
                'agent_hook_event', 'meeting_prompt_recorded',
                'meeting_prompt_ignored', 'meeting_auto_record_started',
                'meeting_auto_record_stopped', 'dictation_corpus_swept',
                'dictation_correction_recorded'
            ",
        ),
        "

        CREATE TABLE learning_decisions (
            loop_kind TEXT NOT NULL CHECK (loop_kind IN (
                'spoken_punctuation', 'vocabulary_term', 'vocabulary_correction',
                'mode_habit', 'capture_advice'
            )),
            candidate_key TEXT NOT NULL,
            status TEXT NOT NULL CHECK (status IN ('accepted', 'dismissed')),
            display_text TEXT NOT NULL,
            decided_at_utc_ms INTEGER NOT NULL,
            PRIMARY KEY (loop_kind, candidate_key)
        );
        CREATE TABLE learning_suggestions (
            loop_kind TEXT NOT NULL CHECK (loop_kind IN (
                'spoken_punctuation', 'vocabulary_correction', 'mode_habit',
                'capture_advice'
            )),
            candidate_key TEXT NOT NULL,
            suggestion_json TEXT NOT NULL,
            evidence_json TEXT NOT NULL,
            generated_at_utc_ms INTEGER NOT NULL,
            PRIMARY KEY (loop_kind, candidate_key)
        );
        CREATE INDEX learning_suggestions_recent_idx
            ON learning_suggestions(generated_at_utc_ms DESC, loop_kind, candidate_key);
        CREATE TABLE learning_cursors (
            loop_kind TEXT PRIMARY KEY NOT NULL CHECK (loop_kind IN (
                'spoken_punctuation', 'mode_habit', 'capture_advice'
            )),
            last_run_receipt_id INTEGER NOT NULL CHECK (last_run_receipt_id >= 0)
        );
        INSERT INTO learning_cursors(loop_kind, last_run_receipt_id) VALUES
            ('spoken_punctuation', 0),
            ('mode_habit', 0),
            ('capture_advice', 0);
        -- The one evidence ledger every loop counts into.
        --
        -- A loop reads a bounded slice of the corpus per run, so no single pass
        -- can see enough to clear an evidence floor; the floors are read from
        -- here instead. `occurrences` is the count a floor tests and
        -- `sample_size` is the count it is a fraction of, which is 0 for the
        -- loops that have no ratio. Rows are bucketed by local day because
        -- three times today is not the same evidence as three days running,
        -- and the day is also what bounds this table's growth.
        CREATE TABLE learning_observations (
            loop_kind TEXT NOT NULL CHECK (loop_kind IN (
                'spoken_punctuation', 'vocabulary_term', 'vocabulary_correction',
                'mode_habit', 'capture_advice'
            )),
            candidate_key TEXT NOT NULL,
            local_day TEXT NOT NULL,
            occurrences INTEGER NOT NULL CHECK (occurrences >= 0),
            sample_size INTEGER NOT NULL CHECK (sample_size >= 0),
            display_text TEXT NOT NULL,
            example_context TEXT,
            PRIMARY KEY (loop_kind, candidate_key, local_day)
        );
        CREATE INDEX learning_observations_day_idx
            ON learning_observations(local_day);
        -- What number loop 6 last told the user about a subject, and which
        -- generation of that advice it was.
        --
        -- Dismissal memory is absolute: a dismissed candidate never comes back.
        -- Advice that must reappear when a statistic moves materially therefore
        -- has to become a *different* candidate, and the generation counted here
        -- is what makes it one. It advances only on a material move, so a
        -- statistic drifting across a threshold cannot flip a candidate back and
        -- forth.
        CREATE TABLE learning_advice_baselines (
            subject_key TEXT PRIMARY KEY NOT NULL,
            stat_permille INTEGER NOT NULL CHECK (stat_permille >= 0),
            generation INTEGER NOT NULL CHECK (generation >= 0),
            advised_at_utc_ms INTEGER NOT NULL
        );
        CREATE TABLE meeting_series_priming (
            session_id TEXT PRIMARY KEY NOT NULL
                REFERENCES meeting_sessions(id) ON DELETE CASCADE,
            series_key TEXT NOT NULL,
            blob_json TEXT NOT NULL,
            assembled_at_utc_ms INTEGER NOT NULL
        );
        ",
    )),
    // Verbatim evidence dies with the meeting it came from.
    //
    // `learning_observations.example_context` holds up to 120 characters of the
    // user's own text, and for the correction loop that text is a slice of a
    // meeting transcript edit. Without this column the excerpt outlived the
    // meeting by up to `OBSERVATION_RETENTION_DAYS`, and its second copy in
    // `learning_suggestions.evidence_json` outlived it too. `NULL` is the
    // dictation-sourced case, whose lifetime is the retention horizon rather
    // than a session's.
    //
    // The index exists for the cascade: SQLite scans the child column on every
    // parent delete, and meeting deletion is not a rare path.
    //
    // The trigger is the second copy's owner. A pending suggestion carries the
    // excerpts its card renders inside `evidence_json`, so losing the ledger
    // rows is not enough on its own — and putting the rule here rather than in
    // one Rust delete path is what makes it hold for both ways rows leave the
    // ledger, the cascade above and the retention horizon, without a caller
    // having to remember either.
    M::up(
        "
        ALTER TABLE learning_observations
            ADD COLUMN source_session_id TEXT
            REFERENCES meeting_sessions(id) ON DELETE CASCADE;
        CREATE INDEX learning_observations_session_idx
            ON learning_observations(source_session_id);
        CREATE TRIGGER learning_suggestions_need_evidence
        AFTER DELETE ON learning_observations
        BEGIN
            DELETE FROM learning_suggestions
             WHERE loop_kind = OLD.loop_kind
               AND candidate_key = OLD.candidate_key
               AND NOT EXISTS (
                    SELECT 1 FROM learning_observations
                     WHERE loop_kind = OLD.loop_kind
                       AND candidate_key = OLD.candidate_key
               );
        END;
        ",
    ),
    // A failed run is no longer the last word for every event kind, so the
    // once-only index narrows to the invariant that is actually absolute: a
    // workflow succeeds at most once per event. See
    // `WorkflowEventKind::retries_after_failure`.
    M::up(
        "
        DROP INDEX workflow_runs_once_idx;
        CREATE UNIQUE INDEX workflow_runs_once_idx
            ON workflow_runs(workflow_id, event_id)
            WHERE status = 'ok';
        ",
    ),
    // Loops that close. A ledger row's words live in the artifact revision
    // that produced them and are re-read on every regeneration, so what a
    // person did about a row cannot live there. This table holds only the
    // departures from open: no row means open, unassigned, never carried, and
    // that is why nothing has to be backfilled for meetings recorded before
    // it existed. `revision` is the per-row fence, and revision 0 is the
    // absent row, so a first write and a later one are fenced the same way.
    //
    // `carried_into_loop_id` is deliberately not a foreign key. It holds a
    // derived loop id, and the successor it names is by definition the loop
    // nobody has touched yet — open, so no row of its own. A self-reference
    // here would make the only write that sets the column impossible.
    M::up(
        "
        CREATE TABLE meeting_loop_states (
            loop_id TEXT PRIMARY KEY NOT NULL,
            session_id TEXT NOT NULL REFERENCES meeting_sessions(id) ON DELETE CASCADE,
            kind TEXT NOT NULL CHECK (kind IN ('loop', 'commitment')),
            status TEXT NOT NULL CHECK (status IN ('open', 'done', 'dropped', 'carried')),
            owner_person_id TEXT REFERENCES persons(id) ON DELETE SET NULL,
            resolved_at_utc_ms INTEGER,
            resolving_operation_id TEXT,
            carried_into_loop_id TEXT,
            revision INTEGER NOT NULL CHECK (revision > 0),
            updated_at_utc_ms INTEGER NOT NULL
        );
        CREATE INDEX meeting_loop_states_session_idx
            ON meeting_loop_states(session_id, kind);
        CREATE INDEX meeting_loop_states_carry_idx
            ON meeting_loop_states(carried_into_loop_id);
        CREATE INDEX meeting_loop_states_owner_idx
            ON meeting_loop_states(owner_person_id);
        ",
    ),
    // D21 series templates and D20's evening digest.
    //
    // A series preference is keyed on the same `series_key` standing consent
    // and loop 4's priming already use — EventKit's calendar-item identifier —
    // so a recurring meeting's choice is remembered by the thing that makes it
    // recurring, and a meeting with no calendar event simply has no row.
    // `revision` is global rather than per row because the surfaces that write
    // it read the whole preference at once; the counter is what fences two
    // windows writing the same series.
    //
    // The digest needs its own workflow id and its own event kind, and both
    // allowed-value lists are `CHECK` constraints, so the three workflow
    // tables go through the shared rebuild. `daily_digest` is seeded enabled:
    // its real switch is `meeting_digest_enabled` in app settings, and the
    // scheduler is what reads it.
    M::up(concat!(
        "
        CREATE TABLE meeting_series_state (
            singleton INTEGER PRIMARY KEY NOT NULL CHECK (singleton = 1),
            revision INTEGER NOT NULL CHECK (revision >= 0)
        );
        INSERT INTO meeting_series_state(singleton, revision) VALUES (1, 0);
        CREATE TABLE meeting_series_preferences (
            series_key TEXT PRIMARY KEY NOT NULL CHECK (length(trim(series_key)) > 0),
            template_id TEXT NOT NULL CHECK (length(trim(template_id)) > 0),
            updated_at_utc_ms INTEGER NOT NULL
        );
        ",
        rebuilt_workflow_tables!(
            workflow_ids: "
                'person_linking', 'pre_meeting_briefing', 'continuity',
                'vocabulary_mining', 'document_linking', 'meeting_activity',
                'spoken_punctuation', 'correction_learning', 'mode_habits',
                'capture_advisor', 'series_priming', 'daily_digest'
            ",
            seeded: "('daily_digest', 1)",
            event_kinds: "
                'meeting_finalized', 'meeting_started', 'speaker_renamed',
                'audio_imported', 'doc_ingested', 'calendar_meeting_detected',
                'agent_hook_event', 'meeting_prompt_recorded',
                'meeting_prompt_ignored', 'meeting_auto_record_started',
                'meeting_auto_record_stopped', 'dictation_corpus_swept',
                'dictation_correction_recorded', 'daily_digest_due'
            ",
        ),
    )),
    // The semantic half of the query plane. Both tables are a cache of vectors
    // derived from this session's own artifact and transcript: dropping them
    // costs one re-index and loses nothing, which is why they carry no
    // revision, no receipt, and no consent of their own. They live here rather
    // than beside the dictation index because a meeting's words are encrypted
    // in this database and are deleted with it — a copy in another file would
    // outlive the retention sweep that is supposed to reach it.
    M::up(
        "
        CREATE TABLE meeting_semantic_chunks (
            chunk_id INTEGER PRIMARY KEY AUTOINCREMENT,
            session_id TEXT NOT NULL REFERENCES meeting_sessions(id) ON DELETE CASCADE,
            text TEXT NOT NULL,
            embedding BLOB NOT NULL,
            model_revision TEXT NOT NULL
        );
        CREATE INDEX meeting_semantic_chunks_session
            ON meeting_semantic_chunks(session_id);
        CREATE TABLE meeting_semantic_index_state (
            session_id TEXT PRIMARY KEY NOT NULL
                REFERENCES meeting_sessions(id) ON DELETE CASCADE,
            indexed_key TEXT NOT NULL,
            model_revision TEXT NOT NULL,
            indexed_at_utc_ms INTEGER NOT NULL
        );
        ",
    ),
    // D28. A series preference is no longer only a template, so `template_id`
    // stops being mandatory: a series that has been taken out of the evening
    // digest but never chose a template is a legitimate row, and before this it
    // was unrepresentable. SQLite cannot relax a NOT NULL in place, so the
    // table is rebuilt — which is also the cheapest moment to add the column.
    //
    // Every existing row is digest-included, because every existing row was
    // written before the choice existed and inclusion is what the digest did.
    M::up(
        "
        CREATE TABLE meeting_series_preferences_rebuilt (
            series_key TEXT PRIMARY KEY NOT NULL CHECK (length(trim(series_key)) > 0),
            template_id TEXT CHECK (template_id IS NULL OR length(trim(template_id)) > 0),
            digest_included INTEGER NOT NULL DEFAULT 1 CHECK (digest_included IN (0, 1)),
            updated_at_utc_ms INTEGER NOT NULL
        );
        INSERT INTO meeting_series_preferences_rebuilt (
            series_key, template_id, digest_included, updated_at_utc_ms
        )
        SELECT series_key, template_id, 1, updated_at_utc_ms
          FROM meeting_series_preferences;
        DROP TABLE meeting_series_preferences;
        ALTER TABLE meeting_series_preferences_rebuilt
            RENAME TO meeting_series_preferences;
        ",
    ),
    // D22 local automations: what a series does after a meeting, and what
    // happened when it did.
    //
    // `meeting_series_automations` is one row per series per kind, holding the
    // switch and its target together. That pairing is the point: "webhook
    // enabled" with no URL is unrunnable, so the two are written under one
    // receipt and no reader can ever see half a decision. There is no row for a
    // kind nobody has touched, which is why nothing is backfilled — absent means
    // off, everywhere.
    //
    // `meeting_automation_runs` is the run log, and its primary key is the
    // once-per-artifact-revision gate: an attempt inserts before it touches
    // anything outside this process, so a second attempt for the same notes is
    // refused by SQLite rather than by timing. Nothing retries, so `started`
    // with no finish is a real terminal state — the app was quit or crashed mid
    // attempt — and it is left visible instead of swept.
    //
    // `series_key` here is not a foreign key. There is no series table: the key
    // is EventKit's calendar-item identifier, the same string standing consent
    // and D21's preference use, and a series is only ever known through the
    // meetings that carry it.
    M::up(
        "
        CREATE TABLE meeting_automation_state (
            singleton INTEGER PRIMARY KEY NOT NULL CHECK (singleton = 1),
            revision INTEGER NOT NULL CHECK (revision >= 0)
        );
        INSERT INTO meeting_automation_state(singleton, revision) VALUES (1, 0);
        CREATE TABLE meeting_series_automations (
            series_key TEXT NOT NULL CHECK (length(trim(series_key)) > 0),
            kind TEXT NOT NULL CHECK (kind IN ('reminders', 'shortcut', 'webhook')),
            enabled INTEGER NOT NULL CHECK (enabled IN (0, 1)),
            target TEXT,
            updated_at_utc_ms INTEGER NOT NULL,
            PRIMARY KEY (series_key, kind)
        );
        CREATE TABLE meeting_automation_runs (
            artifact_id TEXT NOT NULL,
            kind TEXT NOT NULL CHECK (kind IN ('reminders', 'shortcut', 'webhook')),
            session_id TEXT NOT NULL REFERENCES meeting_sessions(id) ON DELETE CASCADE,
            series_key TEXT NOT NULL,
            state TEXT NOT NULL CHECK (state IN ('started', 'committed', 'failed')),
            failure TEXT,
            detail TEXT,
            effects INTEGER NOT NULL CHECK (effects >= 0),
            started_at_utc_ms INTEGER NOT NULL,
            finished_at_utc_ms INTEGER,
            PRIMARY KEY (artifact_id, kind)
        );
        CREATE INDEX meeting_automation_runs_session_idx
            ON meeting_automation_runs(session_id, started_at_utc_ms DESC);
        ",
    ),
    // D14. Which series keep their text on this Mac while meeting intelligence
    // is routed to the operator's own server.
    //
    // A column beside the template and the digest flag rather than a table of
    // its own: it is one boolean per series, written by the same fenced,
    // receipted path as the other two, and a second per-series table would be
    // a second place to look for what one series has decided.
    //
    // Default 0 means "follow the global setting", so nothing is backfilled and
    // a series that has never been considered behaves exactly as the switch
    // says. The exclusion is the only thing worth storing.
    M::up(
        "
        ALTER TABLE meeting_series_preferences
            ADD COLUMN remote_intelligence_opt_out INTEGER NOT NULL DEFAULT 0
            CHECK (remote_intelligence_opt_out IN (0, 1));
        ",
    ),
    // Organization is a disposable projection of calendar facts, recomputed by
    // the person-linking workflow rather than edited as a second identity.
    M::up(
        "
        ALTER TABLE persons ADD COLUMN organization TEXT;
        ",
    ),
    // PREP and WRAP are meeting-activity receipts. Their event kinds widen the
    // workflow event constraint; no new configurable workflow is introduced.
    M::up(rebuilt_workflow_tables!(
        workflow_ids: "
            'person_linking', 'pre_meeting_briefing', 'continuity',
            'vocabulary_mining', 'document_linking', 'meeting_activity',
            'spoken_punctuation', 'correction_learning', 'mode_habits',
            'capture_advisor', 'series_priming', 'daily_digest'
        ",
        seeded: "('daily_digest', 1) ON CONFLICT(workflow_id) DO NOTHING",
        event_kinds: "
            'meeting_finalized', 'meeting_started', 'speaker_renamed',
            'audio_imported', 'doc_ingested', 'calendar_meeting_detected',
            'agent_hook_event', 'meeting_prompt_recorded',
            'meeting_prompt_ignored', 'meeting_auto_record_started',
            'meeting_auto_record_stopped', 'dictation_corpus_swept',
            'dictation_correction_recorded', 'daily_digest_due',
            'meeting_prep_presented', 'meeting_prep_record_armed',
            'meeting_prep_brief_opened', 'meeting_prep_dismissed',
            'meeting_wrap_presented', 'meeting_wrap_notes_opened',
            'meeting_wrap_follow_up_copied', 'meeting_wrap_done'
        ",
    )),
    // A deleted meeting's thirty-day undo bin, and the disclosure a recording
    // was asked to post about itself.
    //
    // The deletion receipt already says a meeting was deleted and when. What it
    // could not say is where the audio went and what would have to be put back,
    // so a restorable deletion adds exactly that: the trashed directory's
    // relative path, and the meeting's own cloud bundle — the portable,
    // non-audio snapshot the sync path already builds — as the thing a restore
    // imports. The bundle is captured on the job when the deletion is reserved,
    // because that is the last moment the meeting is still in a phase the bundle
    // accepts, and moves to the receipt when the rows go. All three are NULL for
    // a deletion this build cannot restore: the ones an earlier build reserved,
    // and the ones whose bundle could not be built.
    //
    // The bundle lives in this database rather than beside the audio because
    // this database is the encrypted one. A meeting's transcript must not be
    // readable on disk for thirty days as the price of an undo button.
    //
    // `announce_in_chat` is the series decision behind the consent panel's
    // announce checkbox, and `disclosure_json` is what one session's disclosure
    // did — asked for, and then delivery's own receipt for the attempt. Both
    // default to absent, which is what every meeting recorded before this build
    // was: nothing was announced.
    M::up(
        "
        ALTER TABLE meeting_deletion_receipts ADD COLUMN trash_relative_path TEXT;
        ALTER TABLE meeting_deletion_receipts ADD COLUMN restore_bundle_json TEXT;
        ALTER TABLE meeting_deletion_jobs ADD COLUMN restore_bundle_json TEXT;
        ALTER TABLE meeting_series_preferences
            ADD COLUMN announce_in_chat INTEGER NOT NULL DEFAULT 0
            CHECK (announce_in_chat IN (0, 1));
        ALTER TABLE meeting_sessions ADD COLUMN disclosure_json TEXT;
        ",
    ),
    // The relationship paragraph a person's page reads under their name.
    //
    // Three columns beside `organization` rather than a table of its own: it is
    // one paragraph per person, written by the same artifact pass that recomputes
    // the organization, and it is as disposable as that projection — regenerating
    // it is one model call away, so nothing here is backfilled and a person
    // Sona has never processed a meeting for simply has none.
    //
    // `summary_generated_at_utc_ms` and `summary_model_id` travel with the text
    // because a paragraph whose engine is not named cannot be read honestly: the
    // same three sentences mean something different written on this Mac and
    // written on the operator's own server.
    M::up(
        "
        ALTER TABLE persons ADD COLUMN summary TEXT;
        ALTER TABLE persons ADD COLUMN summary_generated_at_utc_ms INTEGER;
        ALTER TABLE persons ADD COLUMN summary_model_id TEXT;
        ",
    ),
    // Saved prompts: a question the operator wrote once, and every answer it
    // has produced.
    //
    // `saved_prompts` is a preference table like the series ones — fenced on
    // one shared revision, written under an `OperationReceipt`. The three rows
    // seeded here are ordinary rows with fixed ids, editable and deletable:
    // there is no built-in prompt whose behaviour a reader cannot inspect, and
    // the ids are fixed only so a re-run of this migration cannot double them.
    //
    // `saved_prompt_runs` is the run log, and it *is* the receipt for one
    // generation rather than a copy of one — the same rule
    // `meeting_automation_runs` follows. Two deletions reach it. Deleting the
    // prompt takes its answers with it, because an answer is derived from the
    // prompt and an orphan run has no name to show and no way to be re-run.
    // Deleting the meeting a run was anchored to takes it as well, which is
    // what `anchor_session_id` is for: a run quotes words that live in this
    // database and must not outlive the retention sweep that reaches them.
    // A person or series run is anchored to the newest meeting behind that
    // noun, so it is cut on the conservative side of the same rule.
    M::up(
        "
        CREATE TABLE saved_prompt_state (
            singleton INTEGER PRIMARY KEY NOT NULL CHECK (singleton = 1),
            revision INTEGER NOT NULL CHECK (revision >= 0)
        );
        INSERT INTO saved_prompt_state(singleton, revision) VALUES (1, 0);
        CREATE TABLE saved_prompts (
            prompt_id TEXT PRIMARY KEY NOT NULL,
            name TEXT NOT NULL CHECK (length(trim(name)) > 0),
            body TEXT NOT NULL CHECK (length(trim(body)) > 0),
            output_kind TEXT NOT NULL CHECK (output_kind IN ('text', 'schema')),
            json_schema TEXT,
            target TEXT NOT NULL CHECK (target IN ('meeting', 'person', 'series')),
            created_at_utc_ms INTEGER NOT NULL,
            updated_at_utc_ms INTEGER NOT NULL,
            CHECK ((output_kind = 'schema') = (json_schema IS NOT NULL))
        );
        INSERT INTO saved_prompts (
            prompt_id, name, body, output_kind, json_schema, target,
            created_at_utc_ms, updated_at_utc_ms
        )
        SELECT prompt_id, name, body, 'text', NULL, 'meeting', seeded, seeded
          FROM (SELECT CAST(strftime('%s', 'now') AS INTEGER) * 1000 AS seeded)
          JOIN (
            SELECT '5a7ed01d-0000-4000-8000-000000000001' AS prompt_id,
                   'Decisions with owners' AS name,
                   'List the decisions this meeting reached. Name who owns each one, and quote the words it was decided in. If nothing was decided, say so.' AS body
            UNION ALL SELECT '5a7ed01d-0000-4000-8000-000000000002',
                   'Risks and open questions',
                   'List the risks this meeting raised and the questions it left open. One sentence each. Leave out anything that was settled.'
            UNION ALL SELECT '5a7ed01d-0000-4000-8000-000000000003',
                   'Customer asks',
                   'List what the customer asked for, in their own words where you can. Mark anything that was already promised to them.'
          );
        CREATE TABLE saved_prompt_runs (
            run_id TEXT PRIMARY KEY NOT NULL,
            prompt_id TEXT NOT NULL REFERENCES saved_prompts(prompt_id) ON DELETE CASCADE,
            target_kind TEXT NOT NULL CHECK (target_kind IN ('meeting', 'person', 'series')),
            target_id TEXT NOT NULL,
            anchor_session_id TEXT NOT NULL REFERENCES meeting_sessions(id) ON DELETE CASCADE,
            artifact_id TEXT,
            model_id TEXT NOT NULL,
            model_version TEXT NOT NULL,
            produced_at_utc_ms INTEGER NOT NULL,
            result_kind TEXT NOT NULL CHECK (result_kind IN ('text', 'json', 'failed')),
            result TEXT NOT NULL
        );
        CREATE INDEX saved_prompt_runs_target_idx
            ON saved_prompt_runs(target_kind, target_id, produced_at_utc_ms DESC);
        CREATE INDEX saved_prompt_runs_session_idx
            ON saved_prompt_runs(anchor_session_id);
        ",
    ),
    // D22 gains a fourth kind. SQLite cannot alter a `CHECK`, so both tables
    // that name the kinds are rebuilt; only the allowed-value list changes.
    // Nothing is backfilled — absent still means off, everywhere.
    M::up(
        "
        CREATE TABLE meeting_series_automations_rebuilt (
            series_key TEXT NOT NULL CHECK (length(trim(series_key)) > 0),
            kind TEXT NOT NULL CHECK (kind IN ('reminders', 'shortcut', 'webhook', 'run_prompt')),
            enabled INTEGER NOT NULL CHECK (enabled IN (0, 1)),
            target TEXT,
            updated_at_utc_ms INTEGER NOT NULL,
            PRIMARY KEY (series_key, kind)
        );
        INSERT INTO meeting_series_automations_rebuilt
        SELECT * FROM meeting_series_automations;
        DROP TABLE meeting_series_automations;
        ALTER TABLE meeting_series_automations_rebuilt
            RENAME TO meeting_series_automations;

        DROP INDEX meeting_automation_runs_session_idx;
        CREATE TABLE meeting_automation_runs_rebuilt (
            artifact_id TEXT NOT NULL,
            kind TEXT NOT NULL CHECK (kind IN ('reminders', 'shortcut', 'webhook', 'run_prompt')),
            session_id TEXT NOT NULL REFERENCES meeting_sessions(id) ON DELETE CASCADE,
            series_key TEXT NOT NULL,
            state TEXT NOT NULL CHECK (state IN ('started', 'committed', 'failed')),
            failure TEXT,
            detail TEXT,
            effects INTEGER NOT NULL CHECK (effects >= 0),
            started_at_utc_ms INTEGER NOT NULL,
            finished_at_utc_ms INTEGER,
            PRIMARY KEY (artifact_id, kind)
        );
        INSERT INTO meeting_automation_runs_rebuilt
        SELECT * FROM meeting_automation_runs;
        DROP TABLE meeting_automation_runs;
        ALTER TABLE meeting_automation_runs_rebuilt
            RENAME TO meeting_automation_runs;
        CREATE INDEX meeting_automation_runs_session_idx
            ON meeting_automation_runs(session_id, started_at_utc_ms DESC);
        ",
    ),
    // Voice identity is local evidence inside the existing SQLCipher corpus. It
    // deliberately has no cloud-facing projection or export path.
    // The model-key columns hold revisioned tags the embedding module owns, so
    // SQL only requires their presence. Rust compares the whole key before a
    // profile is written or matched, and every centroid is rebuilt through
    // `SpeakerEmbedding`, which is what actually enforces L2 normalization.
    M::up(
        "
        CREATE TABLE voice_profiles (
            person_id TEXT PRIMARY KEY NOT NULL REFERENCES persons(id) ON DELETE RESTRICT,
            model_id TEXT NOT NULL CHECK (length(trim(model_id)) > 0),
            model_revision TEXT NOT NULL CHECK (length(trim(model_revision)) > 0),
            model_sha256 TEXT NOT NULL CHECK (length(model_sha256) = 64),
            embedding_dimensions INTEGER NOT NULL CHECK (embedding_dimensions = 256),
            sample_rate_hz INTEGER NOT NULL CHECK (sample_rate_hz = 16000),
            feature_bins INTEGER NOT NULL CHECK (feature_bins = 80),
            feature_pipeline_revision TEXT NOT NULL CHECK (length(trim(feature_pipeline_revision)) > 0),
            normalization TEXT NOT NULL CHECK (length(trim(normalization)) > 0),
            centroid BLOB NOT NULL CHECK (length(centroid) = 1024),
            sample_count INTEGER NOT NULL CHECK (sample_count > 0),
            profile_revision INTEGER NOT NULL CHECK (profile_revision > 0),
            consent_version INTEGER NOT NULL CHECK (consent_version > 0),
            created_at_utc_ms INTEGER NOT NULL,
            updated_at_utc_ms INTEGER NOT NULL
        );
        CREATE TABLE voice_profile_samples (
            person_id TEXT NOT NULL REFERENCES voice_profiles(person_id) ON DELETE CASCADE,
            source_session_id TEXT NOT NULL REFERENCES meeting_sessions(id) ON DELETE RESTRICT,
            source_generation_id TEXT NOT NULL REFERENCES meeting_diarization_generations(generation_id) ON DELETE RESTRICT,
            source_speaker_id TEXT NOT NULL REFERENCES meeting_speakers(speaker_id) ON DELETE RESTRICT,
            source_track_id TEXT NOT NULL REFERENCES meeting_source_tracks(track_id) ON DELETE RESTRICT,
            start_offset_ns INTEGER NOT NULL CHECK (start_offset_ns >= 0),
            end_offset_ns INTEGER NOT NULL CHECK (end_offset_ns > start_offset_ns),
            embedding BLOB NOT NULL CHECK (length(embedding) = 1024),
            created_at_utc_ms INTEGER NOT NULL,
            PRIMARY KEY (person_id, source_generation_id, source_speaker_id)
        );
        CREATE TABLE voice_speaker_matches (
            speaker_id TEXT PRIMARY KEY NOT NULL REFERENCES meeting_speakers(speaker_id) ON DELETE CASCADE,
            session_id TEXT NOT NULL REFERENCES meeting_sessions(id) ON DELETE CASCADE,
            person_id TEXT NOT NULL REFERENCES persons(id) ON DELETE RESTRICT,
            profile_revision INTEGER NOT NULL CHECK (profile_revision > 0),
            speaker_revision INTEGER NOT NULL CHECK (speaker_revision >= 0),
            matched_at_utc_ms INTEGER NOT NULL
        );
        CREATE TABLE meeting_diarization_evidence_spans (
            generation_id TEXT NOT NULL REFERENCES meeting_diarization_generations(generation_id) ON DELETE CASCADE,
            speaker_id TEXT NOT NULL REFERENCES meeting_speakers(speaker_id) ON DELETE CASCADE,
            track_id TEXT NOT NULL REFERENCES meeting_source_tracks(track_id) ON DELETE CASCADE,
            start_offset_ns INTEGER NOT NULL CHECK (start_offset_ns >= 0),
            end_offset_ns INTEGER NOT NULL CHECK (end_offset_ns > start_offset_ns),
            evidence_kind TEXT NOT NULL CHECK (evidence_kind IN ('sortformer_exclusive', 'wespeaker_unambiguous_window')),
            PRIMARY KEY (generation_id, speaker_id, start_offset_ns, end_offset_ns)
        );
        CREATE INDEX voice_profile_samples_session_idx
            ON voice_profile_samples(source_session_id, person_id);
        CREATE INDEX voice_profile_samples_speaker_idx
            ON voice_profile_samples(source_speaker_id, person_id);
        CREATE INDEX voice_speaker_matches_person_idx
            ON voice_speaker_matches(person_id);
        CREATE INDEX meeting_diarization_evidence_spans_generation_idx
            ON meeting_diarization_evidence_spans(generation_id, speaker_id);
        CREATE TRIGGER voice_profile_samples_source_session
        BEFORE INSERT ON voice_profile_samples
        WHEN NEW.source_session_id != (SELECT session_id FROM meeting_diarization_generations WHERE generation_id = NEW.source_generation_id)
          OR NEW.source_session_id != (SELECT session_id FROM meeting_speakers WHERE speaker_id = NEW.source_speaker_id)
          OR NEW.source_session_id != (SELECT session_id FROM meeting_source_tracks WHERE track_id = NEW.source_track_id)
        BEGIN SELECT RAISE(ABORT, 'voice profile source session mismatch'); END;
        ",
    ),
    // Manual voice decisions are separate from automatic profile overlays. The
    // immutable operation key keeps an idempotent response available after a
    // later correction replaces the current decision for the same speaker.
    M::up(
        "
        CREATE TABLE meeting_voice_speaker_resolutions (
            operation_id TEXT PRIMARY KEY NOT NULL,
            speaker_id TEXT NOT NULL REFERENCES meeting_speakers(speaker_id) ON DELETE CASCADE,
            resolution_kind TEXT NOT NULL CHECK (resolution_kind IN ('identified', 'unknown')),
            resolved_person_id TEXT,
            is_current INTEGER NOT NULL CHECK (is_current IN (0, 1)),
            CHECK (
                (resolution_kind = 'identified' AND resolved_person_id IS NOT NULL)
                OR (resolution_kind = 'unknown' AND resolved_person_id IS NULL)
            )
        );
        CREATE UNIQUE INDEX meeting_voice_speaker_resolutions_current_speaker_idx
            ON meeting_voice_speaker_resolutions(speaker_id)
            WHERE is_current = 1;
        ",
    ),
    // A diarized source can train exactly one person. The store also checks
    // this before inserting so callers receive Conflict rather than SQLite's
    // generic constraint error.
    M::up(
        "
        CREATE INDEX voice_profile_samples_enrollment_evidence_idx
            ON voice_profile_samples(source_generation_id, source_speaker_id);
        CREATE TRIGGER voice_profile_samples_unique_enrollment_evidence
        BEFORE INSERT ON voice_profile_samples
        WHEN EXISTS (
            SELECT 1 FROM voice_profile_samples
             WHERE source_generation_id = NEW.source_generation_id
               AND source_speaker_id = NEW.source_speaker_id
        )
        BEGIN SELECT RAISE(ABORT, 'voice profile enrollment evidence already claimed'); END;
        ",
    ),
    M::up(
        "CREATE TABLE meeting_briefs (
            event_key TEXT PRIMARY KEY NOT NULL,
            input_key TEXT NOT NULL,
            generated_at_utc_ms INTEGER NOT NULL,
            expires_at_utc_ms INTEGER NOT NULL,
            brief_json TEXT NOT NULL
        );",
    ),
    M::up(include_str!("../integrations/schema.sql")),
    M::up(include_str!("store/transcript_retention.sql")),
    M::up(include_str!("store/folders.sql")),
    M::up(include_str!("store/snapshots.sql")),
    M::up(include_str!("store/custom_templates.sql")),
    M::up(include_str!("store/call_speakers.sql")),
    M::up(include_str!("store/import_recording_end.sql")),
    M::up(include_str!("store/context.sql")),
    M::up(include_str!("store/transcript_corrections.sql")),
    M::up(include_str!("store/people/avatars.sql")),
    M::up(include_str!("store/transcript_correction_dependencies.sql")),
    M::up(include_str!("store/transcript_correction_person_merge.sql")),
    M::up(include_str!("store/search_projection.sql")),
    M::up(include_str!("store/note_evidence.sql")),
    M::up(include_str!("store/people/portrait_sources.sql")),
    M::up(include_str!("store/transcript_correction_context.sql")),
    M::up(include_str!("store/conversation_review.sql")),
    M::up(include_str!("store/people/merge_redirects.sql")),
    M::up(include_str!("store/people/contact_cards.sql")),
    M::up(include_str!("store/speaker_voiceprints.sql")),
    M::up(include_str!("store/conversation_bookmark_kinds.sql")),
    M::up(include_str!("store/processing_speed.sql")),
    M::up(include_str!("store/transcript_relisten.sql")),
    M::up(include_str!("store/audio_retention.sql")),
    M::up(include_str!("store/calendar_found_under_way.sql")),
    M::up(include_str!("store/user_voiceprint.sql")),
    M::up(include_str!("store/evening.sql")),
    M::up(include_str!("store/heard_plans.sql")),
    M::up(include_str!("store/filing_context.sql")),
    M::up(include_str!("store/first_met.sql")),
    M::up(include_str!("store/meeting_maybe.sql")),
    M::up(include_str!("store/meeting_documents.sql")),
    M::up(include_str!("store/open_windows.sql")),
    M::up(include_str!("store/snapshot_texts.sql")),
    M::up(
        "CREATE TABLE meeting_voice_names (
            speaker_id TEXT PRIMARY KEY NOT NULL REFERENCES meeting_speakers(speaker_id) ON DELETE CASCADE,
            session_id TEXT NOT NULL REFERENCES meeting_sessions(id) ON DELETE CASCADE,
            person_id TEXT REFERENCES persons(id) ON DELETE SET NULL,
            original_display_name TEXT NOT NULL,
            resolution_kind TEXT NOT NULL CHECK (resolution_kind IN ('named_by_voice', 'voice_match')),
            speaker_revision INTEGER NOT NULL CHECK (speaker_revision >= 0),
            is_current INTEGER NOT NULL CHECK (is_current IN (0, 1)),
            blocked INTEGER NOT NULL CHECK (blocked IN (0, 1))
        );
        DROP VIEW transcript_correction_dependent_sessions;
        CREATE VIEW transcript_correction_dependent_sessions AS
        SELECT DISTINCT session.id AS session_id,
               COALESCE(resolution.resolved_person_id, named.person_id, matched.person_id) AS person_id
        FROM meeting_sessions session
        JOIN meeting_speakers speaker ON speaker.session_id = session.id
        LEFT JOIN meeting_voice_speaker_resolutions resolution
          ON resolution.speaker_id = speaker.speaker_id AND resolution.is_current = 1
        LEFT JOIN meeting_voice_names named
          ON named.speaker_id = speaker.speaker_id AND named.is_current = 1
          AND named.speaker_revision = speaker.revision AND named.resolution_kind = 'named_by_voice'
        LEFT JOIN voice_speaker_matches matched ON matched.speaker_id = speaker.speaker_id
        WHERE session.phase != 'deleting' AND session.current_transcript_revision_id IS NOT NULL;",
    ),
    M::up(include_str!("store/people/profiles.sql")),
    M::up(include_str!("store/live_docs.sql")),
    M::up(include_str!("store/live_changes.sql")),
    M::up(include_str!("store/live_rooms.sql")),
    M::up(include_str!("store/app_imports.sql")),
    // A saved prompt marked as a skill is one Talk to Sona and automations may
    // call by its name.
    M::up(
        "ALTER TABLE saved_prompts ADD COLUMN skill INTEGER NOT NULL DEFAULT 0 CHECK (skill IN (0, 1));",
    ),
    M::up(include_str!("store/person_link_transcript.sql")),
    // Saving a person under new names re-reads recent meetings for them. Its
    // event kind widens the workflow event constraint; no workflow is added.
    M::up(rebuilt_workflow_tables!(
        workflow_ids: "
            'person_linking', 'pre_meeting_briefing', 'continuity',
            'vocabulary_mining', 'document_linking', 'meeting_activity',
            'spoken_punctuation', 'correction_learning', 'mode_habits',
            'capture_advisor', 'series_priming', 'daily_digest'
        ",
        seeded: "('person_linking', 1) ON CONFLICT(workflow_id) DO NOTHING",
        event_kinds: "
            'meeting_finalized', 'meeting_started', 'speaker_renamed',
            'audio_imported', 'doc_ingested', 'calendar_meeting_detected',
            'agent_hook_event', 'meeting_prompt_recorded',
            'meeting_prompt_ignored', 'meeting_auto_record_started',
            'meeting_auto_record_stopped', 'dictation_corpus_swept',
            'dictation_correction_recorded', 'daily_digest_due',
            'meeting_prep_presented', 'meeting_prep_record_armed',
            'meeting_prep_brief_opened', 'meeting_prep_dismissed',
            'meeting_wrap_presented', 'meeting_wrap_notes_opened',
            'meeting_wrap_follow_up_copied', 'meeting_wrap_done',
            'person_saved'
        ",
    )),
    // Which decisions in a notes revision change one an earlier meeting made:
    // only where the earlier decision sits, never its words, so they stay
    // out of everything that carries the newer meeting's notes.
    M::up(
        "CREATE TABLE meeting_decision_drift (
            artifact_id TEXT NOT NULL
                REFERENCES meeting_artifact_revisions(artifact_id) ON DELETE CASCADE,
            decision INTEGER NOT NULL CHECK (decision >= 0),
            earlier_session_id TEXT NOT NULL,
            earlier_artifact_id TEXT NOT NULL,
            earlier_decision INTEGER NOT NULL CHECK (earlier_decision >= 0),
            PRIMARY KEY (artifact_id, decision)
        );",
    ),
    // SQLite enforces a foreign key by searching the child table for each
    // parent row deleted; without an index on the child column, deleting one
    // meeting reads every speaker and transcript segment of every meeting.
    M::up(
        "CREATE INDEX meeting_speakers_session_idx ON meeting_speakers(session_id);
        CREATE INDEX meeting_transcript_revisions_session_idx
            ON meeting_transcript_revisions(session_id);
        CREATE INDEX meeting_transcript_segments_speaker_idx
            ON meeting_transcript_segments(speaker_id);
        CREATE INDEX meeting_transcript_segments_track_idx
            ON meeting_transcript_segments(track_id);
        DROP INDEX meeting_segments_revision_idx;
        CREATE INDEX meeting_source_tracks_plan_idx ON meeting_source_tracks(plan_id);
        CREATE INDEX meeting_artifacts_session_idx ON meeting_artifacts(session_id);
        CREATE INDEX meeting_artifact_revisions_transcript_idx
            ON meeting_artifact_revisions(transcript_revision_id);
        CREATE INDEX meeting_export_receipts_session_idx ON meeting_export_receipts(session_id);
        CREATE INDEX meeting_diarization_generations_transcript_idx
            ON meeting_diarization_generations(transcript_revision_id);
        CREATE INDEX meeting_diarization_assignments_speaker_idx
            ON meeting_diarization_assignments(speaker_id);
        CREATE INDEX meeting_diarization_evidence_spans_track_idx
            ON meeting_diarization_evidence_spans(track_id);
        CREATE INDEX meeting_diarization_evidence_spans_speaker_idx
            ON meeting_diarization_evidence_spans(speaker_id);
        CREATE INDEX meeting_call_name_runs_plan_idx ON meeting_call_name_runs(plan_id);
        CREATE INDEX meeting_call_name_suggestions_generation_idx
            ON meeting_call_name_suggestions(generation_id);
        CREATE INDEX meeting_call_name_suggestions_speaker_idx
            ON meeting_call_name_suggestions(speaker_id);
        CREATE INDEX voice_speaker_matches_session_idx ON voice_speaker_matches(session_id);
        CREATE INDEX voice_profile_samples_track_idx ON voice_profile_samples(source_track_id);
        CREATE INDEX meeting_voice_names_session_idx ON meeting_voice_names(session_id);
        CREATE INDEX meeting_voice_names_person_idx ON meeting_voice_names(person_id);
        CREATE INDEX transcript_relisten_decisions_edit_idx
            ON transcript_relisten_decisions(segment_id, edit_sequence);
        CREATE INDEX IF NOT EXISTS workflow_runs_latest_idx
            ON workflow_runs(workflow_id, started_at_utc_ms DESC, id DESC);",
    ),
    // Deleting a saved prompt checks its run log, which grows with every run.
    M::up("CREATE INDEX saved_prompt_runs_prompt_idx ON saved_prompt_runs(prompt_id);"),
    M::up(include_str!("store/trend_metrics.sql")),
    M::up(
        "CREATE INDEX meeting_records_track_start_idx ON meeting_track_records(track_id, start_offset_ns)
            WHERE start_offset_ns IS NOT NULL;
         CREATE INDEX meeting_records_track_duration_idx ON meeting_track_records(track_id, duration_ns DESC)
            WHERE start_offset_ns IS NOT NULL;",
    ),
    M::up(include_str!("store/phone_snapshot_revisions.sql")),
    M::up(
        "CREATE TABLE meeting_trend_cache (
            session_id TEXT PRIMARY KEY NOT NULL REFERENCES meeting_sessions(id) ON DELETE CASCADE,
            audio_gen INTEGER NOT NULL,
            audio_ns INTEGER NOT NULL,
            segments_gen INTEGER NOT NULL,
            segments_count INTEGER NOT NULL,
            actions_gen INTEGER NOT NULL,
            actions_count INTEGER NOT NULL
        );",
    ),
    M::up("ALTER TABLE meeting_snapshot_texts ADD COLUMN source_url TEXT;"),
];
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum StoreError {
    Unavailable,
    StorageUnavailable,
    EncryptionUnavailable,
    Corrupt,
    NotFound,
    TranscriptDeleted,
    Conflict,
    Invalid,
    ConsentStale,
    ExplicitConsentRequired,
    StaleRevision,
    PersonNotFound,
    SpeakerNotFound,
    LocalEvidenceUnavailable,
    LocalModelUnavailable,
    InsufficientEnrollmentEvidence,
    ProfileModelIncompatible,
    ProfileMergeResolutionRequired,
    TranscriptCorrectionConflict,
    VoiceInvariant,
    Io,
}

/// The single durable Cloudflare vault cursor and clock state.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct CloudState {
    pub vault_id: String,
    pub device_id: String,
    pub endpoint: String,
    pub cursor: Option<String>,
    pub snapshot_high_water: Option<String>,
    pub clock_offset_ms: i64,
    pub paused: bool,
}

/// A read-only phone view has its own head; it must never replace the uploaded audio.
pub(crate) fn cloud_phone_notes_object_id(session_id: MeetingSessionId) -> String {
    format!("phone-notes-{}", session_id.uuid())
}

/// Endpoint-scoped worker capability metadata that must never be reused across endpoints.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct CloudCapabilitiesCache {
    pub endpoint: String,
    pub capabilities_json: String,
    pub fetched_at_utc_ms: i64,
}

/// The immutable kind of durable cloud work represented by an outbox row.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum CloudOutboxKind {
    Object,
    Tombstone,
    Share,
}

/// The exclusive ownership state of a durable outbox row.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum CloudOutboxState {
    Pending,
    Claimed,
    Completed,
    Cancelled,
    Terminal,
}

/// Immutable input used to allocate one uniquely staged cloud outbox row.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct CloudOutboxInput {
    pub kind: CloudOutboxKind,
    pub object_id: String,
    pub source_session_id: Option<MeetingSessionId>,
    pub source_revision: Option<u64>,
    pub base_remote_revision_id: Option<String>,
    pub share_content_kind: Option<CloudShareContentKind>,
    pub remote_revision_id: Option<String>,
    pub idempotency_key: String,
    pub next_attempt_utc_ms: i64,
}

/// One durable cloud work item whose intent columns never change after enqueue.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct CloudOutboxRecord {
    pub outbox_id: String,
    pub kind: CloudOutboxKind,
    pub object_id: String,
    pub source_session_id: Option<MeetingSessionId>,
    pub source_revision: Option<u64>,
    pub base_remote_revision_id: Option<String>,
    pub share_content_kind: Option<CloudShareContentKind>,
    pub remote_revision_id: Option<String>,
    pub upload_id: Option<String>,
    pub idempotency_key: String,
    pub state: CloudOutboxState,
    pub attempt_count: u32,
    pub next_attempt_utc_ms: i64,
    pub terminal_error: Option<String>,
    pub payload_relative_dir: String,
    pub claim_token: Option<String>,
}

/// Mutable completion data written only by the current outbox claimant.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct CloudOutboxUpdate {
    pub state: CloudOutboxState,
    pub remote_revision_id: Option<String>,
    pub upload_id: Option<String>,
    pub terminal_error: Option<String>,
}

/// Immutable chunk metadata with monotonic acceptance acknowledgement.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct CloudOutboxChunk {
    pub chunk_index: u32,
    pub size_bytes: u64,
    pub sha256: String,
    pub accepted: bool,
}

/// The last known remote head for one object, independent of local session deletion.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct CloudHead {
    pub object_id: String,
    pub source_session_id: Option<MeetingSessionId>,
    pub remote_revision_id: Option<String>,
    pub tombstone: bool,
    pub acknowledged_revision_id: Option<String>,
    pub change_sequence: u64,
}

/// A locally cached remote bundle that blocks automatic conflict resolution.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct CloudConflict {
    pub object_id: String,
    pub source_session_id: Option<MeetingSessionId>,
    pub source_revision: Option<u64>,
    pub remote_revision_id: String,
    pub remote_sequence: u64,
    pub remote_bundle_relative_path: String,
}

/// The lifecycle state of opaque share-root material retained only in SQLCipher.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum CloudShareState {
    Pending,
    Active,
    Revoked,
    Failed,
}

/// The distinct portable share content contract, never inferred from an outbox payload.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum CloudShareContentKind {
    CapabilityBundle,
    BrowserMarkdown,
}

/// Input for a share whose secret link material must never leave encrypted local storage.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct CloudShareInput {
    pub share_id: String,
    pub object_id: String,
    pub source_session_id: Option<MeetingSessionId>,
    pub expires_at_utc_ms: i64,
    pub content_kind: CloudShareContentKind,
    pub encrypted_link_material: String,
    pub outbox_id: Option<String>,
}

/// Durable share state and opaque encrypted link material with no derived URL.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct CloudShareRecord {
    pub share_id: String,
    pub object_id: String,
    pub source_session_id: Option<MeetingSessionId>,
    pub expires_at_utc_ms: i64,
    pub state: CloudShareState,
    pub content_kind: CloudShareContentKind,
    pub encrypted_link_material: String,
    pub outbox_id: Option<String>,
    pub revoked_at_utc_ms: Option<i64>,
}

/// Mutable share lifecycle fields that do not expose the secret link material.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct CloudShareUpdate {
    pub expires_at_utc_ms: i64,
    pub state: CloudShareState,
    pub outbox_id: Option<String>,
    pub revoked_at_utc_ms: Option<i64>,
}

/// Aggregate local work counts used to render cloud status without inspecting payloads.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) struct CloudStatusCounts {
    pub queued_outbox: u32,
    pub claimed_outbox: u32,
    pub pending_tombstones: u32,
    pub conflicts: u32,
    pub active_shares: u32,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct DueRetentionSession {
    pub session_id: MeetingSessionId,
    pub revision: u64,
}

/// One meeting a previous launch left mid-flight, with the phase it was in
/// when that launch ended. The prior phase is the only discriminator left
/// between a meeting whose audio was still being written and one that had
/// already been stopped, and it decides what recovery may attempt on its own.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct RecoveredMeeting {
    pub session_id: MeetingSessionId,
    pub prior_phase: MeetingPhase,
}

/// What one startup reconciliation changed.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct InterruptedRecovery {
    /// Meetings moved out of a live phase by this pass.
    pub recovered: Vec<RecoveredMeeting>,
    /// Meetings already parked in recovery whose stale processing status this
    /// pass resolved. Their phase, revision, and history are untouched.
    pub status_resolved: Vec<MeetingSessionId>,
    /// Start gates a previous launch left open, deleted by this pass. Nothing
    /// was ever recorded against them.
    pub discarded: Vec<MeetingSessionId>,
    /// Imports a previous launch left at their start gate partway through
    /// reading the file, deleted by this pass. The file is still where it
    /// was, so importing it again brings in the whole meeting, and a phone
    /// that never heard the import land sends it again.
    pub abandoned_imports: Vec<MeetingSessionId>,
    /// Meetings a previous launch left in `processing` with their notes
    /// already written for their current transcript, moved on to review by
    /// this pass: the run had finished everything but that move.
    pub finished: Vec<MeetingSessionId>,
}

/// One recorded rewrite of a meeting's notes.
#[derive(Clone, Debug)]
pub(crate) struct ArtifactRegeneration {
    pub receipt: OperationReceipt,
    /// The rewrite gave the meeting its first notes: no earlier revision of
    /// them has content. False for a replayed or refused press.
    pub first_notes: bool,
}
#[derive(Clone, Copy)]
pub(crate) struct StoreMutation {
    pub operation_id: MeetingOperationId,
    /// Who asked for this. Almost always a person at this keyboard, and the
    /// receipt said exactly that unconditionally until `sona --loop-resolve`
    /// gave an outside program a way in.
    pub actor: OperationActor,
    pub requested_at_utc_ms: i64,
    pub session_id: MeetingSessionId,
    pub expected_revision: u64,
    pub command: MeetingCommandKind,
}

pub(crate) struct StoreTransition<'a> {
    pub operation_id: Option<MeetingOperationId>,
    pub actor: OperationActor,
    pub command: MeetingCommandKind,
    pub requested_at_utc_ms: i64,
    pub session_id: MeetingSessionId,
    pub expected_revision: u64,
    pub allowed_from: &'a [MeetingPhase],
    pub next_phase: MeetingPhase,
    pub event_kind: &'a str,
    pub reason_codes: Vec<MeetingReasonCode>,
}

pub(crate) struct TrackCreation<'a> {
    pub session_id: MeetingSessionId,
    pub plan_id: MeetingPlanId,
    pub source_kind: SourceKind,
    pub required: bool,
    pub requested: bool,
    pub descriptor_json: &'a str,
    pub report: SourceStartReport,
}

pub(crate) struct SegmentEdit {
    pub mutation: StoreMutation,
    pub segment_id: TranscriptSegmentId,
    pub replacement_text: String,
    pub removed: bool,
}

pub(crate) struct SpeakerRename<'a> {
    pub operation_id: MeetingOperationId,
    pub requested_at_utc_ms: i64,
    pub session_id: MeetingSessionId,
    pub expected_revision: u64,
    pub speaker_id: SpeakerId,
    pub display_name: String,
    /// The user's name from About me. A speaker given it is the user, who is
    /// never a person.
    pub user_name: Option<&'a str>,
}

pub(crate) struct DurableTrackRecord {
    pub track_id: SourceTrackId,
    pub sequence: u64,
    pub source_epoch: SourceEpoch,
    pub start_offset_ns: u64,
    pub duration_ns: u64,
    pub format: AudioFormat,
    pub samples: Vec<f32>,
}

pub(crate) struct TranscriptRevisionInput<'a> {
    pub session_id: MeetingSessionId,
    pub engine_id: &'a str,
    pub model_version: Option<&'a str>,
    pub destination: &'a ProcessingDestination,
    pub source_set: &'a [SourceKind],
    pub language: &'a str,
}

pub(crate) struct TranscriptSegmentInput {
    pub track_id: SourceTrackId,
    pub source_kind: SourceKind,
    pub start_offset_ns: u64,
    pub end_offset_ns: u64,
    pub text: String,
    pub confidence_milli: Option<u16>,
    /// A name supplied by the imported transcript or explicitly confirmed for
    /// this speaker. `None` leaves identity unresolved until diarization or
    /// manual confirmation supplies more evidence.
    pub speaker: Option<String>,
}

pub(crate) struct DiarizationAssignmentInput {
    pub segment_id: TranscriptSegmentId,
    pub speaker_id: SpeakerId,
    pub assignment: SpeakerAssignmentKind,
}

pub(crate) struct ArtifactRevisionInput<'a> {
    pub session_id: MeetingSessionId,
    pub transcript_revision_id: TranscriptRevisionId,
    pub input_revision: u64,
    pub template_id: &'a str,
    pub template_version: u32,
    pub generation_key: &'a str,
    pub state: MeetingArtifactState,
    pub content: Option<&'a GeneratedMeetingArtifacts>,
    pub generated_at_utc_ms: i64,
}

#[derive(Clone, Debug)]
pub(crate) struct MeetingEvidence {
    pub citation: MeetingCitation,
    pub text: String,
}

#[derive(Clone, Debug)]
pub(crate) struct ArtifactEvidence {
    pub transcript: Vec<MeetingEvidence>,
    pub manual_notes: Vec<MeetingEvidence>,
    /// The rough notes the user typed for this meeting. They steer the shape
    /// of the generated notes; they are never citable evidence.
    pub user_notes: String,
    /// The moments the user marked while recording, in meeting order.
    pub marks: Vec<NotesMark>,
    pub template: NotesTemplate,
}

/// A moment the user marked while recording, with the words they gave it, if
/// any.
#[derive(Clone, Debug, Serialize)]
pub(crate) struct NotesMark {
    pub kind: NotesMarkKind,
    pub at_offset_ns: u64,
    pub label: Option<String>,
}

/// The part of the notes a marked moment belongs in.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum NotesMarkKind {
    Decision,
    ActionItem,
    Question,
    KeyPoint,
}

impl From<rusqlite::Error> for StoreError {
    fn from(_: rusqlite::Error) -> Self {
        Self::Unavailable
    }
}

impl From<std::io::Error> for StoreError {
    fn from(_: std::io::Error) -> Self {
        Self::Io
    }
}

#[derive(Clone, Copy, Default)]
struct MeetingTrendValues {
    meetings: u64,
    verified_captured_duration_ns: u64,
    transcript_segments: u64,
    generated_action_items: u64,
}

impl MeetingTrendValues {
    fn add(&mut self, other: Self) -> Result<(), StoreError> {
        self.meetings = self
            .meetings
            .checked_add(other.meetings)
            .ok_or(StoreError::Corrupt)?;
        self.verified_captured_duration_ns = self
            .verified_captured_duration_ns
            .checked_add(other.verified_captured_duration_ns)
            .ok_or(StoreError::Corrupt)?;
        self.transcript_segments = self
            .transcript_segments
            .checked_add(other.transcript_segments)
            .ok_or(StoreError::Corrupt)?;
        self.generated_action_items = self
            .generated_action_items
            .checked_add(other.generated_action_items)
            .ok_or(StoreError::Corrupt)?;
        Ok(())
    }

    fn totals(self) -> MeetingTrendTotals {
        MeetingTrendTotals {
            meetings: self.meetings,
            verified_captured_duration_ms: self.verified_captured_duration_ns / 1_000_000,
            transcript_segments: self.transcript_segments,
            generated_action_items: self.generated_action_items,
        }
    }
}

#[derive(Default)]
struct SessionTrendMetrics {
    audio: CachedTrendMetric,
    segments: CachedTrendMetric,
    actions: CachedTrendMetric,
    visited: bool,
}

#[derive(Default)]
struct CachedTrendMetric(Option<(i64, u64)>);

impl CachedTrendMetric {
    fn at(
        &mut self,
        generation: i64,
        calculate: impl FnOnce() -> Result<u64, StoreError>,
    ) -> Result<u64, StoreError> {
        if let Some((cached_generation, value)) = self.0 {
            if cached_generation == generation {
                return Ok(value);
            }
        }
        let value = calculate()?;
        self.0 = Some((generation, value));
        Ok(value)
    }
}

fn verified_captured_duration_ns(
    connection: &Connection,
    session_id: &str,
) -> Result<u64, StoreError> {
    let mut statement = connection.prepare_cached(
        "SELECT records.start_offset_ns, records.start_offset_ns + records.duration_ns
         FROM meeting_source_tracks AS tracks
         JOIN meeting_track_records AS records ON records.track_id = tracks.track_id
         WHERE tracks.session_id = ?1 AND records.start_offset_ns IS NOT NULL
           AND records.duration_ns > 0
         ORDER BY records.start_offset_ns",
    )?;
    let mut intervals = statement.query([session_id])?;
    let mut total = 0_u64;
    let mut merged: Option<(i64, i64)> = None;
    while let Some(row) = intervals.next()? {
        let start = row.get(0)?;
        let end = row.get(1)?;
        if let Some((merged_start, merged_end)) = &mut merged {
            if start <= *merged_end {
                *merged_end = (*merged_end).max(end);
                continue;
            }
            total = total
                .checked_add(merged_end.abs_diff(*merged_start))
                .ok_or(StoreError::Corrupt)?;
        }
        merged = Some((start, end));
    }
    if let Some((start, end)) = merged {
        total = total
            .checked_add(end.abs_diff(start))
            .ok_or(StoreError::Corrupt)?;
    }
    Ok(total)
}

/// How a meeting came to carry its calendar event.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum CalendarEventSource {
    /// The start named it, or detection raised the meeting for it.
    Chosen,
    /// Found under way when a recording was started by hand. Nobody chose
    /// it, so automatic sends and series automations leave it out.
    FoundUnderWay,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct StandingSeriesConsent {
    pub series_key: String,
    pub policy_version: u32,
    pub granted_at_utc_ms: i64,
    pub acknowledged_sources: Vec<SourceKind>,
}

/// Grants, or re-grants, the standing consent for one series.
///
/// Connection-scoped rather than a method so a caller that is already inside a
/// transaction — the series-preferences setter, which has to write its receipt
/// and this row together or neither — reaches the same statement the consent
/// panel does. A grant with no acknowledged source is rejected: permission to
/// record "something" is not permission.
pub(super) fn grant_series_consent_in(
    connection: &Connection,
    series_key: &str,
    policy_version: u32,
    acknowledged_sources: &[SourceKind],
    granted_at_utc_ms: i64,
) -> Result<StandingSeriesConsent, StoreError> {
    let series_key = series_key.trim();
    if series_key.is_empty() || acknowledged_sources.is_empty() {
        return Err(StoreError::Invalid);
    }
    let acknowledged_sources_json = encode_json(&acknowledged_sources)?;
    connection.execute(
        "INSERT INTO meeting_series_consents (
            series_key, policy_version, granted_at_utc_ms,
            acknowledged_sources_json, revoked_at_utc_ms
         ) VALUES (?1, ?2, ?3, ?4, NULL)
         ON CONFLICT(series_key) DO UPDATE SET
            policy_version = excluded.policy_version,
            granted_at_utc_ms = excluded.granted_at_utc_ms,
            acknowledged_sources_json = excluded.acknowledged_sources_json,
            revoked_at_utc_ms = NULL",
        params![
            series_key,
            i64::from(policy_version),
            granted_at_utc_ms,
            acknowledged_sources_json
        ],
    )?;
    Ok(StandingSeriesConsent {
        series_key: series_key.to_string(),
        policy_version,
        granted_at_utc_ms,
        acknowledged_sources: acknowledged_sources.to_vec(),
    })
}

pub(super) fn live_series_consent_in(
    connection: &Connection,
    series_key: &str,
) -> Result<Option<StandingSeriesConsent>, StoreError> {
    let row = connection
        .query_row(
            "SELECT policy_version, granted_at_utc_ms, acknowledged_sources_json
               FROM meeting_series_consents
              WHERE series_key = ?1 AND revoked_at_utc_ms IS NULL",
            [series_key],
            |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, i64>(1)?,
                    row.get::<_, String>(2)?,
                ))
            },
        )
        .optional()?;
    row.map(|(policy_version, granted_at_utc_ms, sources)| {
        Ok(StandingSeriesConsent {
            series_key: series_key.to_string(),
            policy_version: u32::try_from(policy_version).map_err(|_| StoreError::Corrupt)?,
            granted_at_utc_ms,
            acknowledged_sources: decode_json(&sources)?,
        })
    })
    .transpose()
}

pub(super) fn revoke_series_consent_in(
    connection: &Connection,
    series_key: &str,
    revoked_at_utc_ms: i64,
) -> Result<bool, StoreError> {
    Ok(connection.execute(
        "UPDATE meeting_series_consents
            SET revoked_at_utc_ms = ?2
          WHERE series_key = ?1 AND revoked_at_utc_ms IS NULL",
        params![series_key, revoked_at_utc_ms],
    )? != 0)
}

/// An update that matched no row either found the cloud state already as
/// asked or found none at all; only the second is an error.
fn cloud_state_written(connection: &Connection, changed: usize) -> Result<(), StoreError> {
    if changed == 1
        || connection
            .query_row(
                "SELECT 1 FROM meeting_cloud_state WHERE singleton = 1",
                [],
                |_| Ok(()),
            )
            .optional()?
            .is_some()
    {
        Ok(())
    } else {
        Err(StoreError::NotFound)
    }
}

pub struct MeetingStore {
    root: PathBuf,
    database_path: PathBuf,
    connection: Mutex<Connection>,
    /// The reads that scan every meeting run here, beside the writer, so a
    /// long one never holds up a track worker's commit on `connection`.
    reader: Mutex<Connection>,
    trend_metrics: Mutex<HashMap<i64, SessionTrendMetrics>>,
    // A destructive write revokes any unread descriptors from a page already
    // outside the DB guard. Publication and page reads share `connection`.
    audio_read_epoch: AtomicU64,
    moment_previews: Mutex<HashMap<Uuid, crate::shared_pages::MomentPreviewFiles>>,
    master_key: Arc<MeetingStorageKey>,
    /// Told of every source-health verdict once it is on disk. The verdicts
    /// are written from the track workers, which have no way to reach the
    /// shell; the session manager installs this so they do not need one.
    health_listener: OnceLock<Box<dyn Fn(HealthChange) + Send + Sync>>,
    /// Reads the user's name from About me. Settings own the name and the
    /// store keeps no copy, so a rename counts from the next read. The
    /// session manager installs this; a store nobody told knows no name.
    user_name_source: OnceLock<Box<dyn Fn() -> Option<String> + Send + Sync>>,
}

/// The SQLite writer reservation that excludes a second process's planning
/// commit while a reader pins snapshots of meetings and history.
pub(crate) struct PlanningReadFence<'a>(MutexGuard<'a, Connection>);

impl<'a> PlanningReadFence<'a> {
    fn acquire(connection: MutexGuard<'a, Connection>) -> Result<Self, StoreError> {
        connection.execute_batch("BEGIN IMMEDIATE")?;
        Ok(Self(connection))
    }

    pub(crate) fn pin_history(self, conn: &mut Connection) -> rusqlite::Result<Transaction<'_>> {
        let snapshot = pin_planning_read(conn)?;
        self.0.execute_batch("ROLLBACK")?;
        Ok(snapshot)
    }
}

impl Drop for PlanningReadFence<'_> {
    fn drop(&mut self) {
        if !self.0.is_autocommit() {
            let _ = self.0.execute_batch("ROLLBACK");
        }
    }
}

fn pin_planning_read(conn: &mut Connection) -> rusqlite::Result<Transaction<'_>> {
    let snapshot = conn.transaction()?;
    // BEGIN DEFERRED alone does not establish a read version.
    snapshot.query_row(
        "SELECT EXISTS(SELECT 1 FROM main.sqlite_schema)",
        [],
        |_| Ok(()),
    )?;
    Ok(snapshot)
}

#[derive(Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct LocalMeetingRestoreV2 {
    format_version: u8,
    meeting: cloud_bundle::CloudMeetingBundleV1,
    bookmarks: Vec<super::conversation_review::ConversationBookmark>,
    /// Kept beside the bundle rather than in it: no cloud copy holds audio,
    /// so only this Mac's undo needs to know it was deleted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    audio_purged_at_utc_ms: Option<i64>,
    /// The calendar event the meeting was filed under, so a restore keeps it
    /// and a meeting kept on this Mac stays kept while it is in the trash.
    /// Written even when there is none: an absent field marks a bundle from
    /// before the trash kept it.
    #[serde(default)]
    calendar_event: Option<TrashedCalendarEvent>,
}

#[derive(Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct TrashedCalendarEvent {
    event_key: String,
    event: serde_json::Value,
    found_under_way: bool,
}

fn trashed_calendar_event_in(
    connection: &Connection,
    session_id: MeetingSessionId,
) -> Result<Option<TrashedCalendarEvent>, StoreError> {
    connection
        .query_row(
            "SELECT event_key, event_json, found_under_way FROM meeting_calendar_facts
              WHERE session_id = ?1",
            params![id(session_id)],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, bool>(2)?,
                ))
            },
        )
        .optional()?
        .map(|(event_key, event_json, found_under_way)| {
            Ok(TrashedCalendarEvent {
                event_key,
                event: decode_json(&event_json)?,
                found_under_way,
            })
        })
        .transpose()
}

#[derive(serde::Deserialize)]
#[serde(untagged)]
enum LocalMeetingRestore {
    V2(LocalMeetingRestoreV2),
    Legacy(cloud_bundle::CloudMeetingBundleV1),
}

impl MeetingStore {
    pub(crate) fn open(
        root: PathBuf,
        master_key: MeetingStorageKey,
    ) -> Result<Arc<Self>, StoreError> {
        ensure_private_directory(&root)?;
        let database_path = root.join("meeting-store.db");
        let mut connection = open_encrypted_connection(&database_path, &master_key)?;
        let migrations = Migrations::new(MIGRATIONS.to_vec());
        #[cfg(debug_assertions)]
        migrations.validate().map_err(|_| StoreError::Corrupt)?;
        migrations
            .to_latest(&mut connection)
            .map_err(|_| StoreError::Unavailable)?;
        configure_connection(&connection)?;
        let reader = open_encrypted_connection(&database_path, &master_key)?;
        reader.execute_batch("PRAGMA query_only = ON;")?;
        set_private_file_permissions(&database_path)?;
        Ok(Arc::new(Self {
            root,
            database_path,
            connection: Mutex::new(connection),
            reader: Mutex::new(reader),
            trend_metrics: Mutex::default(),
            audio_read_epoch: AtomicU64::default(),
            moment_previews: Mutex::default(),
            master_key: Arc::new(master_key),
            health_listener: OnceLock::new(),
            user_name_source: OnceLock::new(),
        }))
    }

    /// Install the one listener for source-health changes. Installed once, by
    /// the owner that can reach the shell; a second call is ignored.
    pub(crate) fn watch_health(&self, listener: impl Fn(HealthChange) + Send + Sync + 'static) {
        let _ = self.health_listener.set(Box::new(listener));
    }

    /// Install the one reader of the user's About-me name. Installed once, by
    /// the owner that can reach settings; a second call is ignored.
    pub(crate) fn set_user_name_source(
        &self,
        source: impl Fn() -> Option<String> + Send + Sync + 'static,
    ) {
        let _ = self.user_name_source.set(Box::new(source));
    }

    /// The user's About-me name as settings hold it now. Read it before
    /// taking the connection, so the settings read never runs under the
    /// store's lock.
    pub(crate) fn user_name(&self) -> Option<String> {
        self.user_name_source.get().and_then(|source| source())
    }

    fn publish_health_change(&self, change: Option<HealthChange>) {
        if let (Some(change), Some(listener)) = (change, self.health_listener.get()) {
            listener(change);
        }
    }

    pub(crate) fn grant_series_consent(
        &self,
        series_key: &str,
        policy_version: u32,
        acknowledged_sources: &[SourceKind],
        granted_at_utc_ms: i64,
    ) -> Result<StandingSeriesConsent, StoreError> {
        let connection = self.connection()?;
        grant_series_consent_in(
            &connection,
            series_key,
            policy_version,
            acknowledged_sources,
            granted_at_utc_ms,
        )
    }

    pub(crate) fn live_series_consent(
        &self,
        series_key: &str,
    ) -> Result<Option<StandingSeriesConsent>, StoreError> {
        let connection = self.connection()?;
        live_series_consent_in(&connection, series_key)
    }

    pub(crate) fn revoke_series_consent(
        &self,
        series_key: &str,
        revoked_at_utc_ms: i64,
    ) -> Result<bool, StoreError> {
        let connection = self.connection()?;
        revoke_series_consent_in(&connection, series_key, revoked_at_utc_ms)
    }

    pub(crate) fn consent_panel_introduction_needed(&self) -> Result<bool, StoreError> {
        let connection = self.connection()?;
        connection
            .query_row(
                "SELECT first_prompt_shown_at_utc_ms IS NULL
                   FROM meeting_consent_panel_state WHERE singleton = 1",
                [],
                |row| row.get(0),
            )
            .map_err(Into::into)
    }

    pub(crate) fn mark_consent_panel_introduction_shown(
        &self,
        shown_at_utc_ms: i64,
    ) -> Result<(), StoreError> {
        let connection = self.connection()?;
        connection.execute(
            "UPDATE meeting_consent_panel_state
                SET first_prompt_shown_at_utc_ms = COALESCE(first_prompt_shown_at_utc_ms, ?1)
              WHERE singleton = 1",
            [shown_at_utc_ms],
        )?;
        Ok(())
    }

    pub(crate) fn latest_consent_for_session(
        &self,
        session_id: MeetingSessionId,
    ) -> Result<Option<MeetingConsent>, StoreError> {
        let connection = self.connection()?;
        let acknowledgement: Option<String> = connection
            .query_row(
                "SELECT acknowledgement_json FROM meeting_consents
                  WHERE session_id = ?1
                  ORDER BY attempt_number DESC LIMIT 1",
                [id(session_id)],
                |row| row.get(0),
            )
            .optional()?;
        acknowledgement.map(|json| decode_json(&json)).transpose()
    }

    pub(crate) fn cloud_state(&self) -> Result<Option<CloudState>, StoreError> {
        let connection = self.connection()?;
        connection
            .query_row(
                "SELECT vault_id, device_id, endpoint, cursor, snapshot_high_water,
                        clock_offset_ms, paused
                 FROM meeting_cloud_state WHERE singleton = 1",
                [],
                |row| {
                    Ok(CloudState {
                        vault_id: row.get(0)?,
                        device_id: row.get(1)?,
                        endpoint: row.get(2)?,
                        cursor: row.get(3)?,
                        snapshot_high_water: row.get(4)?,
                        clock_offset_ms: row.get(5)?,
                        paused: row.get::<_, i64>(6)? != 0,
                    })
                },
            )
            .optional()
            .map_err(Into::into)
    }

    pub(crate) fn upsert_cloud_state(&self, state: &CloudState) -> Result<(), StoreError> {
        validate_cloud_state(state)?;
        let connection = self.connection()?;
        connection.execute(
            "INSERT INTO meeting_cloud_state (
                singleton, vault_id, device_id, endpoint, cursor, snapshot_high_water,
                clock_offset_ms, paused, updated_at_utc_ms
             ) VALUES (1, ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
             ON CONFLICT(singleton) DO UPDATE SET
                vault_id = excluded.vault_id,
                device_id = excluded.device_id,
                endpoint = excluded.endpoint,
                cursor = excluded.cursor,
                snapshot_high_water = excluded.snapshot_high_water,
                clock_offset_ms = excluded.clock_offset_ms,
                paused = excluded.paused,
                updated_at_utc_ms = excluded.updated_at_utc_ms",
            params![
                state.vault_id,
                state.device_id,
                state.endpoint,
                state.cursor,
                state.snapshot_high_water,
                state.clock_offset_ms,
                bool_to_i64(state.paused),
                utc_now_ms(),
            ],
        )?;
        Ok(())
    }

    /// Writes nothing when the row already holds both values: a quiet pull
    /// hands back the cursor it was given.
    pub(crate) fn update_cloud_cursor(
        &self,
        cursor: Option<String>,
        snapshot_high_water: Option<String>,
    ) -> Result<(), StoreError> {
        validate_optional_cloud_text(&cursor)?;
        validate_optional_cloud_text(&snapshot_high_water)?;
        let connection = self.connection()?;
        let changed = connection.execute(
            "UPDATE meeting_cloud_state
             SET cursor = ?1, snapshot_high_water = ?2, updated_at_utc_ms = ?3
             WHERE singleton = 1
               AND (cursor IS NOT ?1 OR snapshot_high_water IS NOT ?2)",
            params![cursor, snapshot_high_water, utc_now_ms()],
        )?;
        cloud_state_written(&connection, changed)
    }

    /// Writes nothing while the kept offset is within `tolerance_ms` of this
    /// one.
    pub(crate) fn set_cloud_clock_offset(
        &self,
        clock_offset_ms: i64,
        tolerance_ms: i64,
    ) -> Result<(), StoreError> {
        let connection = self.connection()?;
        let changed = connection.execute(
            "UPDATE meeting_cloud_state
             SET clock_offset_ms = ?1, updated_at_utc_ms = ?2
             WHERE singleton = 1 AND abs(clock_offset_ms - ?1) > ?3",
            params![clock_offset_ms, utc_now_ms(), tolerance_ms],
        )?;
        cloud_state_written(&connection, changed)
    }

    pub(crate) fn set_cloud_paused(&self, paused: bool) -> Result<(), StoreError> {
        let connection = self.connection()?;
        let changed = connection.execute(
            "UPDATE meeting_cloud_state
             SET paused = ?1, updated_at_utc_ms = ?2 WHERE singleton = 1",
            params![bool_to_i64(paused), utc_now_ms()],
        )?;
        if changed != 1 {
            return Err(StoreError::NotFound);
        }
        Ok(())
    }

    pub(crate) fn cloud_capabilities(
        &self,
        endpoint: &str,
    ) -> Result<Option<CloudCapabilitiesCache>, StoreError> {
        validate_cloud_text(endpoint)?;
        let connection = self.connection()?;
        connection
            .query_row(
                "SELECT endpoint, capabilities_json, fetched_at_utc_ms
                 FROM meeting_cloud_capabilities WHERE endpoint = ?1",
                params![endpoint],
                |row| {
                    Ok(CloudCapabilitiesCache {
                        endpoint: row.get(0)?,
                        capabilities_json: row.get(1)?,
                        fetched_at_utc_ms: row.get(2)?,
                    })
                },
            )
            .optional()
            .map_err(Into::into)
    }

    pub(crate) fn upsert_cloud_capabilities(
        &self,
        cache: &CloudCapabilitiesCache,
    ) -> Result<(), StoreError> {
        validate_cloud_text(&cache.endpoint)?;
        validate_cloud_text(&cache.capabilities_json)?;
        serde_json::from_str::<serde_json::Value>(&cache.capabilities_json)
            .map_err(|_| StoreError::Invalid)?;
        let connection = self.connection()?;
        connection.execute(
            "INSERT INTO meeting_cloud_capabilities (endpoint, capabilities_json, fetched_at_utc_ms)
             VALUES (?1, ?2, ?3)
             ON CONFLICT(endpoint) DO UPDATE SET
                capabilities_json = excluded.capabilities_json,
                fetched_at_utc_ms = excluded.fetched_at_utc_ms",
            params![cache.endpoint, cache.capabilities_json, cache.fetched_at_utc_ms],
        )?;
        Ok(())
    }

    pub(crate) fn cloud_head(&self, object_id: &str) -> Result<Option<CloudHead>, StoreError> {
        validate_cloud_identifier(object_id)?;
        let connection = self.connection()?;
        cloud_head_in(&connection, object_id)
    }

    pub(crate) fn unimported_cloud_heads(&self) -> Result<Vec<CloudHead>, StoreError> {
        let connection = self.connection()?;
        let mut statement = connection.prepare(
            "SELECT object_id, source_session_id, remote_revision_id, tombstone,
                    acknowledged_revision_id, change_sequence
             FROM meeting_cloud_heads
             WHERE source_session_id IS NULL AND tombstone = 0
               AND remote_revision_id IS NOT NULL
               AND acknowledged_revision_id = remote_revision_id
             ORDER BY change_sequence, object_id",
        )?;
        let heads = statement
            .query_map([], cloud_head_from_row)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(heads)
    }
    pub(crate) fn cloud_head_for_session(
        &self,
        session_id: MeetingSessionId,
    ) -> Result<Option<CloudHead>, StoreError> {
        let connection = self.connection()?;
        connection
            .query_row(
                "SELECT object_id, source_session_id, remote_revision_id, tombstone,
                        acknowledged_revision_id, change_sequence
                 FROM meeting_cloud_heads
                 WHERE source_session_id = ?1 AND object_id != ?2
                 ORDER BY updated_at_utc_ms DESC, object_id DESC LIMIT 1",
                params![id(session_id), cloud_phone_notes_object_id(session_id)],
                cloud_head_from_row,
            )
            .optional()
            .map_err(Into::into)
    }

    pub(crate) fn upsert_cloud_head(&self, head: &CloudHead) -> Result<(), StoreError> {
        validate_cloud_head(head)?;
        let mut connection = self.connection()?;
        let transaction = connection.transaction()?;
        let changed = transaction.execute(
            "INSERT INTO meeting_cloud_heads (
                object_id, source_session_id, remote_revision_id, tombstone,
                acknowledged_revision_id, change_sequence, updated_at_utc_ms
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
             ON CONFLICT(object_id) DO UPDATE SET
                source_session_id = excluded.source_session_id,
                remote_revision_id = excluded.remote_revision_id,
                tombstone = excluded.tombstone,
                acknowledged_revision_id = excluded.acknowledged_revision_id,
                change_sequence = excluded.change_sequence,
                updated_at_utc_ms = excluded.updated_at_utc_ms
             WHERE excluded.change_sequence >= meeting_cloud_heads.change_sequence",
            params![
                head.object_id,
                head.source_session_id.map(id),
                head.remote_revision_id,
                bool_to_i64(head.tombstone),
                head.acknowledged_revision_id,
                to_i64(head.change_sequence)?,
                utc_now_ms(),
            ],
        )?;
        if changed == 0 {
            transaction.commit()?;
            return Err(StoreError::Conflict);
        }
        transaction.commit()?;
        Ok(())
    }

    pub(crate) fn enqueue_cloud_outbox(
        &self,
        input: CloudOutboxInput,
    ) -> Result<CloudOutboxRecord, StoreError> {
        validate_cloud_outbox_input(&input)?;
        {
            let connection = self.connection()?;
            if let Some(existing) =
                cloud_outbox_by_idempotency_in(&connection, &input.idempotency_key)?
            {
                return Ok(existing);
            }
        }
        let outbox_id = Uuid::new_v4().to_string();
        let payload_relative_dir = cloud_outbox_relative_dir(&outbox_id);
        let payload_directory =
            validated_cloud_outbox_dir(&self.root, &outbox_id, &payload_relative_dir)?;
        ensure_private_directory(&payload_directory)?;
        let now = utc_now_ms();
        let mut connection = self.connection()?;
        let transaction = connection.transaction()?;
        validate_cloud_outbox_source(&transaction, &input)?;
        transaction.execute(
            "INSERT INTO meeting_cloud_outbox (
                outbox_id, kind, object_id, source_session_id, source_revision,
                base_remote_revision_id, share_content_kind, remote_revision_id, upload_id,
                idempotency_key, state, attempt_count, next_attempt_utc_ms, terminal_error,
                payload_relative_dir, claim_token, claimed_at_utc_ms, created_at_utc_ms,
                updated_at_utc_ms
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, NULL, ?9, 'pending', 0, ?10,
                       NULL, ?11, NULL, NULL, ?12, ?12)",
            params![
                outbox_id,
                cloud_outbox_kind_to_db(input.kind),
                input.object_id,
                input.source_session_id.map(id),
                input.source_revision.map(to_i64).transpose()?,
                input.base_remote_revision_id,
                input.share_content_kind.map(cloud_share_content_kind_to_db),
                input.remote_revision_id,
                input.idempotency_key,
                input.next_attempt_utc_ms,
                payload_relative_dir,
                now,
            ],
        )?;
        transaction.commit()?;
        cloud_outbox_in(&connection, &outbox_id)?.ok_or(StoreError::Corrupt)
    }

    pub(crate) fn cloud_outbox(
        &self,
        outbox_id: &str,
    ) -> Result<Option<CloudOutboxRecord>, StoreError> {
        validate_cloud_local_id(outbox_id)?;
        let connection = self.connection()?;
        cloud_outbox_in(&connection, outbox_id)
    }
    pub(crate) fn cloud_outboxes_for_session(
        &self,
        session_id: MeetingSessionId,
    ) -> Result<Vec<CloudOutboxRecord>, StoreError> {
        let connection = self.connection()?;
        let mut statement = connection.prepare(
            "SELECT outbox_id, kind, object_id, source_session_id, source_revision,
                    base_remote_revision_id, share_content_kind, remote_revision_id, upload_id,
                    idempotency_key, state, attempt_count, next_attempt_utc_ms, terminal_error,
                    payload_relative_dir, claim_token
             FROM meeting_cloud_outbox
             WHERE source_session_id = ?1
             ORDER BY created_at_utc_ms, outbox_id",
        )?;
        let rows = statement.query_map(params![id(session_id)], cloud_outbox_from_row)?;
        rows.collect::<Result<Vec<_>, _>>().map_err(Into::into)
    }

    pub(crate) fn cloud_latest_terminal_error(&self) -> Result<Option<String>, StoreError> {
        let connection = self.connection()?;
        connection
            .query_row(
                "SELECT terminal_error FROM meeting_cloud_outbox
                 WHERE state = 'terminal'
                 ORDER BY updated_at_utc_ms DESC, outbox_id DESC LIMIT 1",
                [],
                |row| row.get(0),
            )
            .optional()
            .map_err(Into::into)
    }
    pub(crate) fn cloud_outbox_chunks(
        &self,
        outbox_id: &str,
    ) -> Result<Vec<CloudOutboxChunk>, StoreError> {
        validate_cloud_local_id(outbox_id)?;
        let connection = self.connection()?;
        let mut statement = connection.prepare(
            "SELECT chunk_index, size_bytes, sha256, accepted
             FROM meeting_cloud_outbox_chunks
             WHERE outbox_id = ?1 ORDER BY chunk_index",
        )?;
        let rows = statement.query_map(params![outbox_id], |row| {
            Ok(CloudOutboxChunk {
                chunk_index: u32::try_from(row.get::<_, i64>(0)?)
                    .map_err(|_| to_sql_error(StoreError::Corrupt))?,
                size_bytes: from_i64(row.get(1)?).map_err(to_sql_error)?,
                sha256: row.get(2)?,
                accepted: row.get::<_, i64>(3)? != 0,
            })
        })?;
        rows.collect::<Result<Vec<_>, _>>().map_err(Into::into)
    }

    pub(crate) fn due_cloud_outbox(
        &self,
        now_utc_ms: i64,
        limit: usize,
    ) -> Result<Vec<CloudOutboxRecord>, StoreError> {
        let limit = i64::try_from(limit.clamp(1, 100)).map_err(|_| StoreError::Invalid)?;
        let connection = self.connection()?;
        let mut statement = connection.prepare(
            "SELECT outbox_id, kind, object_id, source_session_id, source_revision,
                    base_remote_revision_id, share_content_kind, remote_revision_id, upload_id,
                    idempotency_key, state, attempt_count, next_attempt_utc_ms, terminal_error,
                    payload_relative_dir, claim_token
             FROM meeting_cloud_outbox
             WHERE state = 'pending' AND next_attempt_utc_ms <= ?1
             ORDER BY next_attempt_utc_ms, created_at_utc_ms, outbox_id LIMIT ?2",
        )?;
        let rows = statement.query_map(params![now_utc_ms, limit], cloud_outbox_from_row)?;
        rows.collect::<Result<Vec<_>, _>>().map_err(Into::into)
    }

    pub(crate) fn claim_cloud_outbox(
        &self,
        outbox_id: &str,
        claim_token: &str,
        now_utc_ms: i64,
    ) -> Result<Option<CloudOutboxRecord>, StoreError> {
        validate_cloud_local_id(outbox_id)?;
        validate_cloud_text(claim_token)?;
        let mut connection = self.connection()?;
        let transaction = connection.transaction()?;
        let existing = cloud_outbox_in(&transaction, outbox_id)?;
        let Some(existing) = existing else {
            transaction.commit()?;
            return Ok(None);
        };
        if existing.state == CloudOutboxState::Claimed
            && existing.claim_token.as_deref() == Some(claim_token)
        {
            transaction.commit()?;
            return Ok(Some(existing));
        }
        let changed = transaction.execute(
            "UPDATE meeting_cloud_outbox
             SET state = 'claimed', claim_token = ?1, claimed_at_utc_ms = ?2,
                 updated_at_utc_ms = ?2
             WHERE outbox_id = ?3 AND state = 'pending' AND next_attempt_utc_ms <= ?2",
            params![claim_token, now_utc_ms, outbox_id],
        )?;
        if changed != 1 {
            transaction.commit()?;
            return Ok(None);
        }
        let claimed = cloud_outbox_in(&transaction, outbox_id)?.ok_or(StoreError::Corrupt)?;
        transaction.commit()?;
        Ok(Some(claimed))
    }
    pub(crate) fn recover_claimed_cloud_outbox(
        &self,
        now_utc_ms: i64,
    ) -> Result<usize, StoreError> {
        let connection = self.connection()?;
        let changed = connection.execute(
            "UPDATE meeting_cloud_outbox
             SET state = 'pending', claim_token = NULL, claimed_at_utc_ms = NULL,
                 next_attempt_utc_ms = MIN(next_attempt_utc_ms, ?1), updated_at_utc_ms = ?1
             WHERE state = 'claimed'",
            params![now_utc_ms],
        )?;
        Ok(changed)
    }

    pub(crate) fn release_cloud_outbox_claim(
        &self,
        outbox_id: &str,
        claim_token: &str,
        next_attempt_utc_ms: i64,
    ) -> Result<CloudOutboxRecord, StoreError> {
        validate_cloud_local_id(outbox_id)?;
        validate_cloud_text(claim_token)?;
        let connection = self.connection()?;
        let changed = connection.execute(
            "UPDATE meeting_cloud_outbox
             SET state = 'pending', claim_token = NULL, claimed_at_utc_ms = NULL,
                 next_attempt_utc_ms = ?1, updated_at_utc_ms = ?2
             WHERE outbox_id = ?3 AND state = 'claimed' AND claim_token = ?4",
            params![next_attempt_utc_ms, utc_now_ms(), outbox_id, claim_token],
        )?;
        if changed != 1 {
            return Err(StoreError::Conflict);
        }
        cloud_outbox_in(&connection, outbox_id)?.ok_or(StoreError::Corrupt)
    }

    pub(crate) fn update_cloud_outbox(
        &self,
        outbox_id: &str,
        claim_token: &str,
        update: CloudOutboxUpdate,
    ) -> Result<CloudOutboxRecord, StoreError> {
        validate_cloud_local_id(outbox_id)?;
        validate_cloud_text(claim_token)?;
        validate_cloud_outbox_update(&update)?;
        let connection = self.connection()?;
        let changed = connection.execute(
            "UPDATE meeting_cloud_outbox
             SET state = ?1, remote_revision_id = ?2, upload_id = ?3, terminal_error = ?4,
                 claim_token = NULL, claimed_at_utc_ms = NULL, updated_at_utc_ms = ?5
             WHERE outbox_id = ?6 AND state = 'claimed' AND claim_token = ?7",
            params![
                cloud_outbox_state_to_db(update.state),
                update.remote_revision_id,
                update.upload_id,
                update.terminal_error,
                utc_now_ms(),
                outbox_id,
                claim_token,
            ],
        )?;
        if changed != 1 {
            return Err(StoreError::Conflict);
        }
        cloud_outbox_in(&connection, outbox_id)?.ok_or(StoreError::Corrupt)
    }

    pub(crate) fn set_cloud_outbox_upload_id(
        &self,
        outbox_id: &str,
        claim_token: &str,
        upload_id: String,
    ) -> Result<CloudOutboxRecord, StoreError> {
        validate_cloud_local_id(outbox_id)?;
        validate_cloud_text(claim_token)?;
        validate_cloud_identifier(&upload_id)?;
        let connection = self.connection()?;
        let changed = connection.execute(
            "UPDATE meeting_cloud_outbox
             SET upload_id = ?1, updated_at_utc_ms = ?2
             WHERE outbox_id = ?3 AND state = 'claimed' AND claim_token = ?4
               AND (upload_id IS NULL OR upload_id = ?1)",
            params![upload_id, utc_now_ms(), outbox_id, claim_token],
        )?;
        if changed != 1 {
            return Err(StoreError::Conflict);
        }
        cloud_outbox_in(&connection, outbox_id)?.ok_or(StoreError::Corrupt)
    }

    pub(crate) fn retry_cloud_outbox(
        &self,
        outbox_id: &str,
        claim_token: &str,
        failure: &str,
        next_attempt_utc_ms: i64,
    ) -> Result<CloudOutboxRecord, StoreError> {
        validate_cloud_local_id(outbox_id)?;
        validate_cloud_text(claim_token)?;
        validate_cloud_text(failure)?;
        let connection = self.connection()?;
        let changed = connection.execute(
            "UPDATE meeting_cloud_outbox
             SET state = 'pending', attempt_count = attempt_count + 1,
                 next_attempt_utc_ms = ?1, terminal_error = NULL, claim_token = NULL,
                 claimed_at_utc_ms = NULL, updated_at_utc_ms = ?2
             WHERE outbox_id = ?3 AND state = 'claimed' AND claim_token = ?4",
            params![next_attempt_utc_ms, utc_now_ms(), outbox_id, claim_token],
        )?;
        if changed != 1 {
            return Err(StoreError::Conflict);
        }
        cloud_outbox_in(&connection, outbox_id)?.ok_or(StoreError::Corrupt)
    }
    pub(crate) fn retry_terminal_cloud_outbox(
        &self,
        outbox_id: &str,
        next_attempt_utc_ms: i64,
    ) -> Result<CloudOutboxRecord, StoreError> {
        validate_cloud_local_id(outbox_id)?;
        let connection = self.connection()?;
        let changed = connection.execute(
            "UPDATE meeting_cloud_outbox
             SET state = 'pending', attempt_count = attempt_count + 1,
                 next_attempt_utc_ms = ?1, terminal_error = NULL,
                 claim_token = NULL, claimed_at_utc_ms = NULL, updated_at_utc_ms = ?2
             WHERE outbox_id = ?3 AND state = 'terminal'",
            params![next_attempt_utc_ms, utc_now_ms(), outbox_id],
        )?;
        if changed != 1 {
            return Err(StoreError::Conflict);
        }
        cloud_outbox_in(&connection, outbox_id)?.ok_or(StoreError::Corrupt)
    }

    pub(crate) fn cancel_cloud_outbox(&self, outbox_id: &str) -> Result<(), StoreError> {
        validate_cloud_local_id(outbox_id)?;
        let connection = self.connection()?;
        let changed = connection.execute(
            "UPDATE meeting_cloud_outbox
             SET state = 'cancelled', claim_token = NULL, claimed_at_utc_ms = NULL,
                 updated_at_utc_ms = ?1
             WHERE outbox_id = ?2 AND state IN ('pending', 'claimed')",
            params![utc_now_ms(), outbox_id],
        )?;
        if changed != 1 {
            return Err(StoreError::Conflict);
        }
        Ok(())
    }

    pub(crate) fn cloud_outbox_payload_directory(
        &self,
        outbox_id: &str,
    ) -> Result<PathBuf, StoreError> {
        let record = self.cloud_outbox(outbox_id)?.ok_or(StoreError::NotFound)?;
        if record.state == CloudOutboxState::Cancelled {
            return Err(StoreError::Conflict);
        }
        validated_cloud_outbox_dir(&self.root, outbox_id, &record.payload_relative_dir)
    }

    /// Keep the store locked from the cancellation check through payload writes
    /// and chunk insertion. Retention either removes this writer's files or
    /// cancels its intent before the writer can create any.
    pub(crate) fn stage_cloud_outbox_chunks<E: From<StoreError>>(
        &self,
        outbox_id: &str,
        write_payload: impl FnOnce(&Path) -> Result<Vec<CloudOutboxChunk>, E>,
    ) -> Result<(), E> {
        validate_cloud_local_id(outbox_id)?;
        let mut connection = self.connection()?;
        let record = cloud_outbox_in(&connection, outbox_id)?.ok_or(StoreError::NotFound)?;
        if record.state != CloudOutboxState::Pending {
            return Err(StoreError::Conflict.into());
        }
        let path = validated_cloud_outbox_dir(&self.root, outbox_id, &record.payload_relative_dir)?;
        ensure_private_directory(&path)?;
        let chunks = write_payload(&path)?;
        validate_cloud_chunks(&chunks)?;
        let transaction = connection.transaction().map_err(StoreError::from)?;
        for chunk in &chunks {
            transaction
                .execute(
                    "INSERT INTO meeting_cloud_outbox_chunks (
                    outbox_id, chunk_index, size_bytes, sha256, accepted, accepted_at_utc_ms
                 ) VALUES (?1, ?2, ?3, ?4, 0, NULL)",
                    params![
                        outbox_id,
                        i64::from(chunk.chunk_index),
                        to_i64(chunk.size_bytes)?,
                        chunk.sha256,
                    ],
                )
                .map_err(StoreError::from)?;
        }
        transaction.commit().map_err(StoreError::from)?;
        Ok(())
    }

    pub(crate) fn missing_cloud_outbox_chunks(
        &self,
        outbox_id: &str,
    ) -> Result<Vec<CloudOutboxChunk>, StoreError> {
        validate_cloud_local_id(outbox_id)?;
        let connection = self.connection()?;
        let mut statement = connection.prepare(
            "SELECT chunk_index, size_bytes, sha256, accepted
             FROM meeting_cloud_outbox_chunks
             WHERE outbox_id = ?1 AND accepted = 0 ORDER BY chunk_index",
        )?;
        let rows = statement.query_map(params![outbox_id], |row| {
            Ok(CloudOutboxChunk {
                chunk_index: u32::try_from(row.get::<_, i64>(0)?)
                    .map_err(|_| to_sql_error(StoreError::Corrupt))?,
                size_bytes: from_i64(row.get(1)?).map_err(to_sql_error)?,
                sha256: row.get(2)?,
                accepted: row.get::<_, i64>(3)? != 0,
            })
        })?;
        rows.collect::<Result<Vec<_>, _>>().map_err(Into::into)
    }

    pub(crate) fn mark_cloud_outbox_chunk_accepted(
        &self,
        outbox_id: &str,
        chunk_index: u32,
        claim_token: &str,
        accepted_at_utc_ms: i64,
    ) -> Result<(), StoreError> {
        validate_cloud_local_id(outbox_id)?;
        validate_cloud_text(claim_token)?;
        let connection = self.connection()?;
        let changed = connection.execute(
            "UPDATE meeting_cloud_outbox_chunks
             SET accepted = 1, accepted_at_utc_ms = ?1
             WHERE outbox_id = ?2 AND chunk_index = ?3
               AND EXISTS (
                    SELECT 1 FROM meeting_cloud_outbox
                    WHERE outbox_id = ?2 AND state = 'claimed' AND claim_token = ?4
               )",
            params![
                accepted_at_utc_ms,
                outbox_id,
                i64::from(chunk_index),
                claim_token
            ],
        )?;
        if changed == 1 {
            return Ok(());
        }
        let accepted: Option<i64> = connection
            .query_row(
                "SELECT accepted FROM meeting_cloud_outbox_chunks
                 WHERE outbox_id = ?1 AND chunk_index = ?2",
                params![outbox_id, i64::from(chunk_index)],
                |row| row.get(0),
            )
            .optional()?;
        match accepted {
            Some(1) => Ok(()),
            Some(_) => Err(StoreError::Conflict),
            None => Err(StoreError::NotFound),
        }
    }

    pub(crate) fn enqueue_cloud_tombstone_for_session(
        &self,
        session_id: MeetingSessionId,
        revision: u64,
        idempotency_key: String,
        next_attempt_utc_ms: i64,
    ) -> Result<Option<CloudOutboxRecord>, StoreError> {
        let connection = self.connection()?;
        let mut statement = connection.prepare(
            "SELECT object_id, source_session_id, remote_revision_id, tombstone,
                    acknowledged_revision_id, change_sequence
             FROM meeting_cloud_heads
             WHERE source_session_id = ?1 AND tombstone = 0
             ORDER BY object_id",
        )?;
        let heads = statement
            .query_map(params![id(session_id)], cloud_head_from_row)?
            .collect::<Result<Vec<_>, _>>()?;
        drop(statement);
        drop(connection);
        let mut first = None;
        for head in heads {
            let key = format!("{idempotency_key}:{}", head.object_id);
            let record = self.enqueue_cloud_outbox(CloudOutboxInput {
                kind: CloudOutboxKind::Tombstone,
                object_id: head.object_id,
                source_session_id: Some(session_id),
                source_revision: Some(revision),
                base_remote_revision_id: head.remote_revision_id,
                share_content_kind: None,
                remote_revision_id: Some(Uuid::new_v4().simple().to_string()),
                idempotency_key: key,
                next_attempt_utc_ms,
            })?;
            first.get_or_insert(record);
        }
        Ok(first)
    }

    pub(crate) fn cloud_conflict(
        &self,
        object_id: &str,
    ) -> Result<Option<CloudConflict>, StoreError> {
        validate_cloud_identifier(object_id)?;
        let connection = self.connection()?;
        cloud_conflict_in(&connection, object_id)
    }

    pub(crate) fn cache_cloud_conflict(
        &self,
        conflict: &CloudConflict,
        bundle: &cloud_bundle::CloudMeetingBundleV1,
        write_bundle: impl FnOnce(&Path, &[u8]) -> Result<(), StoreError>,
    ) -> Result<(), StoreError> {
        validate_cloud_conflict(conflict)?;
        let bytes = bundle.to_json_bytes()?;
        let bundle_path = validated_cloud_conflict_bundle_path(
            &self.root,
            &conflict.remote_bundle_relative_path,
        )?;
        let connection = self.connection()?;
        if let Some(session_id) = conflict.source_session_id {
            if session_row(&connection, session_id)?
                .transcript_purged_at_utc_ms
                .is_some()
                && !bundle.transcript_segments.is_empty()
            {
                return Err(StoreError::TranscriptDeleted);
            }
        }
        let parent = bundle_path.parent().ok_or(StoreError::Invalid)?;
        ensure_private_directory(parent)?;
        write_bundle(&bundle_path, &bytes)?;
        connection.execute(
            "INSERT INTO meeting_cloud_conflicts (
                object_id, source_session_id, source_revision, remote_revision_id,
                remote_sequence, remote_bundle_relative_path, detected_at_utc_ms
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
             ON CONFLICT(object_id) DO UPDATE SET
                source_session_id = excluded.source_session_id,
                source_revision = excluded.source_revision,
                remote_revision_id = excluded.remote_revision_id,
                remote_sequence = excluded.remote_sequence,
                remote_bundle_relative_path = excluded.remote_bundle_relative_path,
                detected_at_utc_ms = excluded.detected_at_utc_ms",
            params![
                conflict.object_id,
                conflict.source_session_id.map(id),
                conflict.source_revision.map(to_i64).transpose()?,
                conflict.remote_revision_id,
                to_i64(conflict.remote_sequence)?,
                conflict.remote_bundle_relative_path,
                utc_now_ms(),
            ],
        )?;
        Ok(())
    }

    pub(crate) fn cloud_conflict_bundle_path(
        &self,
        object_id: &str,
    ) -> Result<PathBuf, StoreError> {
        let conflict = self
            .cloud_conflict(object_id)?
            .ok_or(StoreError::NotFound)?;
        let path = validated_cloud_conflict_bundle_path(
            &self.root,
            &conflict.remote_bundle_relative_path,
        )?;
        if !path.is_file() {
            return Err(StoreError::NotFound);
        }
        Ok(path)
    }

    /// Where a pulled device recording is decrypted before the importer decodes
    /// it. The bytes are plaintext audio, so they stage inside the store's own
    /// private root rather than a shared temporary directory; the caller owns
    /// the file and removes it.
    pub(crate) fn cloud_recording_staging_path(
        &self,
        object_id: &str,
    ) -> Result<PathBuf, StoreError> {
        validate_cloud_identifier(object_id)?;
        self.require_retained_cloud_recording(object_id)?;
        let path = validated_relative(&self.root, &format!(".cloud-inbox/{object_id}.wav"))?;
        let parent = path.parent().ok_or(StoreError::Invalid)?;
        ensure_private_directory(parent)?;
        Ok(path)
    }

    pub(crate) fn resolve_cloud_conflict_keep_local(
        &self,
        object_id: &str,
        idempotency_key: String,
        next_attempt_utc_ms: i64,
    ) -> Result<CloudOutboxRecord, StoreError> {
        validate_cloud_identifier(object_id)?;
        let conflict = self
            .cloud_conflict(object_id)?
            .ok_or(StoreError::NotFound)?;
        let session_id = conflict.source_session_id.ok_or(StoreError::Conflict)?;
        let session = self.session_snapshot(session_id)?;
        if !matches!(
            session.phase,
            MeetingPhase::ReviewReady | MeetingPhase::RecoveryRequired
        ) {
            return Err(StoreError::Conflict);
        }
        let outbox = self.enqueue_cloud_outbox(CloudOutboxInput {
            kind: CloudOutboxKind::Object,
            object_id: conflict.object_id.clone(),
            source_session_id: Some(session_id),
            source_revision: Some(session.revision),
            base_remote_revision_id: Some(conflict.remote_revision_id.clone()),
            share_content_kind: None,
            remote_revision_id: Some(Uuid::new_v4().simple().to_string()),
            idempotency_key,
            next_attempt_utc_ms,
        })?;
        let connection = self.connection()?;
        connection.execute(
            "DELETE FROM meeting_cloud_conflicts
             WHERE object_id = ?1 AND remote_revision_id = ?2",
            params![conflict.object_id, conflict.remote_revision_id],
        )?;
        Ok(outbox)
    }

    pub(crate) fn resolve_cloud_conflict_use_remote(
        &self,
        object_id: &str,
        installed_session_id: MeetingSessionId,
    ) -> Result<CloudHead, StoreError> {
        validate_cloud_identifier(object_id)?;
        let mut connection = self.connection()?;
        let transaction = connection.transaction()?;
        let conflict = cloud_conflict_in(&transaction, object_id)?.ok_or(StoreError::NotFound)?;
        let session = session_row(&transaction, installed_session_id)?;
        if !matches!(
            session.phase,
            MeetingPhase::ReviewReady | MeetingPhase::RecoveryRequired
        ) {
            return Err(StoreError::Conflict);
        }
        let head = CloudHead {
            object_id: conflict.object_id.clone(),
            source_session_id: Some(installed_session_id),
            remote_revision_id: Some(conflict.remote_revision_id.clone()),
            tombstone: false,
            acknowledged_revision_id: Some(conflict.remote_revision_id.clone()),
            change_sequence: conflict.remote_sequence,
        };
        upsert_cloud_head_in(&transaction, &head)?;
        let changed = transaction.execute(
            "DELETE FROM meeting_cloud_conflicts
             WHERE object_id = ?1 AND remote_revision_id = ?2",
            params![conflict.object_id, conflict.remote_revision_id],
        )?;
        if changed != 1 {
            return Err(StoreError::Conflict);
        }
        transaction.commit()?;
        Ok(head)
    }

    pub(crate) fn create_cloud_share(
        &self,
        input: CloudShareInput,
    ) -> Result<CloudShareRecord, StoreError> {
        validate_cloud_share_input(&input)?;
        let mut connection = self.connection()?;
        let transaction = connection.transaction()?;
        validate_cloud_share_source(&transaction, &input)?;
        let now = utc_now_ms();
        transaction.execute(
            "INSERT INTO meeting_cloud_shares (
                share_id, object_id, source_session_id, expires_at_utc_ms, state, content_kind,
                encrypted_link_material, outbox_id, revoked_at_utc_ms, created_at_utc_ms,
                updated_at_utc_ms
             ) VALUES (?1, ?2, ?3, ?4, 'pending', ?5, ?6, ?7, NULL, ?8, ?8)",
            params![
                input.share_id,
                input.object_id,
                input.source_session_id.map(id),
                input.expires_at_utc_ms,
                cloud_share_content_kind_to_db(input.content_kind),
                input.encrypted_link_material,
                input.outbox_id,
                now,
            ],
        )?;
        transaction.commit()?;
        cloud_share_in(&connection, &input.share_id)?.ok_or(StoreError::Corrupt)
    }

    pub(crate) fn cloud_share(
        &self,
        share_id: &str,
    ) -> Result<Option<CloudShareRecord>, StoreError> {
        validate_cloud_identifier(share_id)?;
        let connection = self.connection()?;
        cloud_share_in(&connection, share_id)
    }
    pub(crate) fn cloud_share_for_outbox(
        &self,
        outbox_id: &str,
    ) -> Result<Option<CloudShareRecord>, StoreError> {
        validate_cloud_local_id(outbox_id)?;
        let connection = self.connection()?;
        connection
            .query_row(
                "SELECT share_id, object_id, source_session_id, expires_at_utc_ms, state,
                        content_kind, encrypted_link_material, outbox_id, revoked_at_utc_ms
                 FROM meeting_cloud_shares WHERE outbox_id = ?1",
                params![outbox_id],
                cloud_share_from_row,
            )
            .optional()
            .map_err(Into::into)
    }

    /// Every share of one meeting, newest first, in whatever state it is in.
    /// A revoked share is listed too: the reader who revoked it wants to see
    /// that it went, and the panel needs it until the server says so.
    pub(crate) fn cloud_shares_for_session(
        &self,
        session_id: MeetingSessionId,
    ) -> Result<Vec<CloudShareRecord>, StoreError> {
        let connection = self.connection()?;
        let mut statement = connection.prepare(
            "SELECT share_id, object_id, source_session_id, expires_at_utc_ms, state,
                    content_kind, encrypted_link_material, outbox_id, revoked_at_utc_ms
             FROM meeting_cloud_shares
             WHERE source_session_id = ?1
             ORDER BY created_at_utc_ms DESC, share_id",
        )?;
        let rows = statement.query_map(params![id(session_id)], cloud_share_from_row)?;
        rows.collect::<Result<Vec<_>, _>>().map_err(Into::into)
    }

    /// Scratch-note shares remain manageable after the original note is deleted.
    pub(crate) fn cloud_note_shares(
        &self,
        object_id: Option<&str>,
    ) -> Result<Vec<CloudShareRecord>, StoreError> {
        if let Some(object_id) = object_id {
            validate_cloud_identifier(object_id)?;
        }
        let connection = self.connection()?;
        let mut statement = connection.prepare(
            "SELECT share_id, object_id, source_session_id, expires_at_utc_ms, state,
                    content_kind, encrypted_link_material, outbox_id, revoked_at_utc_ms
             FROM meeting_cloud_shares
             WHERE source_session_id IS NULL AND object_id GLOB 'note_*'
               AND (?1 IS NULL OR object_id = ?1)
             ORDER BY created_at_utc_ms DESC, share_id",
        )?;
        let rows = statement.query_map(params![object_id], cloud_share_from_row)?;
        rows.collect::<Result<Vec<_>, _>>().map_err(Into::into)
    }

    pub(crate) fn cloud_share_count_for_session(
        &self,
        session_id: MeetingSessionId,
    ) -> Result<u32, StoreError> {
        let connection = self.connection()?;
        let count: i64 = connection.query_row(
            "SELECT COUNT(*) FROM meeting_cloud_shares
             WHERE source_session_id = ?1 AND state IN ('pending', 'active')",
            params![id(session_id)],
            |row| row.get(0),
        )?;
        u32::try_from(count).map_err(|_| StoreError::Corrupt)
    }

    pub(crate) fn update_cloud_share(
        &self,
        share_id: &str,
        update: CloudShareUpdate,
    ) -> Result<CloudShareRecord, StoreError> {
        validate_cloud_identifier(share_id)?;
        validate_cloud_share_update(&update)?;
        let connection = self.connection()?;
        let changed = connection.execute(
            "UPDATE meeting_cloud_shares
             SET expires_at_utc_ms = ?1, state = ?2, outbox_id = ?3, revoked_at_utc_ms = ?4,
                 updated_at_utc_ms = ?5
             WHERE share_id = ?6",
            params![
                update.expires_at_utc_ms,
                cloud_share_state_to_db(update.state),
                update.outbox_id,
                update.revoked_at_utc_ms,
                utc_now_ms(),
                share_id,
            ],
        )?;
        if changed != 1 {
            return Err(StoreError::NotFound);
        }
        cloud_share_in(&connection, share_id)?.ok_or(StoreError::Corrupt)
    }

    pub(crate) fn revoke_cloud_share(
        &self,
        share_id: &str,
        revoked_at_utc_ms: i64,
    ) -> Result<CloudShareRecord, StoreError> {
        let current = self.cloud_share(share_id)?.ok_or(StoreError::NotFound)?;
        self.update_cloud_share(
            share_id,
            CloudShareUpdate {
                expires_at_utc_ms: current.expires_at_utc_ms,
                state: CloudShareState::Revoked,
                outbox_id: current.outbox_id,
                revoked_at_utc_ms: Some(revoked_at_utc_ms),
            },
        )
    }

    pub(crate) fn cloud_status_counts(&self) -> Result<CloudStatusCounts, StoreError> {
        let connection = self.connection()?;
        let (queued_outbox, claimed_outbox, pending_tombstones, conflicts, active_shares): (
            i64,
            i64,
            i64,
            i64,
            i64,
        ) = connection.query_row(
            "SELECT
                (SELECT COUNT(*) FROM meeting_cloud_outbox WHERE state = 'pending'),
                (SELECT COUNT(*) FROM meeting_cloud_outbox WHERE state = 'claimed'),
                (SELECT COUNT(*) FROM meeting_cloud_outbox
                    WHERE kind = 'tombstone' AND state IN ('pending', 'claimed')),
                (SELECT COUNT(*) FROM meeting_cloud_conflicts),
                (SELECT COUNT(*) FROM meeting_cloud_shares WHERE state = 'active')",
            [],
            |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                ))
            },
        )?;
        Ok(CloudStatusCounts {
            queued_outbox: u32::try_from(queued_outbox).map_err(|_| StoreError::Corrupt)?,
            claimed_outbox: u32::try_from(claimed_outbox).map_err(|_| StoreError::Corrupt)?,
            pending_tombstones: u32::try_from(pending_tombstones)
                .map_err(|_| StoreError::Corrupt)?,
            conflicts: u32::try_from(conflicts).map_err(|_| StoreError::Corrupt)?,
            active_shares: u32::try_from(active_shares).map_err(|_| StoreError::Corrupt)?,
        })
    }

    pub(crate) fn export_cloud_meeting_bundle(
        &self,
        session_id: MeetingSessionId,
    ) -> Result<cloud_bundle::CloudMeetingBundleV1, StoreError> {
        let connection = self.connection()?;
        let bundle = export_cloud_meeting_bundle_in(&connection, session_id)?;
        bundle.validate()?;
        Ok(bundle)
    }

    pub(crate) fn import_cloud_meeting_bundle(
        &self,
        bundle: &cloud_bundle::CloudMeetingBundleV1,
    ) -> Result<MeetingSessionId, StoreError> {
        bundle.validate()?;
        let mut connection = self.connection()?;
        let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        import_cloud_meeting_bundle_in(&transaction, bundle)?;
        rebuild_search_documents_in(&transaction, bundle.session.session_id)?;
        transaction.commit()?;
        Ok(bundle.session.session_id)
    }

    pub fn next_plan_attempt(&self, session_id: MeetingSessionId) -> Result<u32, StoreError> {
        let connection = self.connection()?;
        let attempt: i64 = connection.query_row(
            "SELECT COALESCE(MAX(attempt_number), 0) + 1 FROM meeting_run_plans WHERE session_id = ?1",
            params![id(session_id)],
            |row| row.get(0),
        )?;
        u32::try_from(attempt).map_err(|_| StoreError::Corrupt)
    }

    pub(crate) fn processing_plan(
        &self,
        session_id: MeetingSessionId,
    ) -> Result<MeetingRunPlan, StoreError> {
        let connection = self.connection()?;
        let plan: String = connection
            .query_row(
                "SELECT p.canonical_plan_json
                 FROM meeting_sessions s
                 JOIN meeting_run_plans p ON p.plan_id = s.successful_plan_id
                 WHERE s.id = ?1",
                params![id(session_id)],
                |row| row.get(0),
            )
            .optional()?
            .ok_or(StoreError::NotFound)?;
        decode_json(&plan)
    }

    pub fn set_processing_status(
        &self,
        session_id: MeetingSessionId,
        status: ProcessingStatus,
    ) -> Result<(), StoreError> {
        let connection = self.connection()?;
        connection.execute(
            "UPDATE meeting_sessions SET processing_status = ?1 WHERE id = ?2",
            params![encode_json(&status)?, id(session_id)],
        )?;
        Ok(())
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Serializes publication with disclosure-changing writes across GUI and CLI
    /// processes without taking the SQLite writer away from track workers.
    pub(crate) fn share_privacy_fence(&self) -> Result<File, StoreError> {
        let path = self.root.join(".share-privacy.lock");
        let file = OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(&path)?;
        set_private_file_permissions(&path)?;
        file.lock()?;
        Ok(file)
    }

    pub(crate) fn moment_preview_parent(&self, session_id: MeetingSessionId) -> PathBuf {
        self.root.join(id(session_id)).join(".moment-previews")
    }

    pub(crate) fn own_moment_preview(
        &self,
        owner: Uuid,
        files: crate::shared_pages::MomentPreviewFiles,
    ) -> Result<(), StoreError> {
        self.moment_previews
            .lock()
            .map_err(|_| StoreError::Unavailable)?
            .insert(owner, files);
        Ok(())
    }

    pub(crate) fn release_moment_preview(&self, owner: Uuid) -> Result<(), StoreError> {
        let files = self
            .moment_previews
            .lock()
            .map_err(|_| StoreError::Unavailable)?
            .remove(&owner);
        drop(files);
        Ok(())
    }

    fn clear_moment_previews(&self, session_id: MeetingSessionId) -> Result<(), StoreError> {
        match fs::remove_dir_all(self.moment_preview_parent(session_id)) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(error.into()),
        }
    }

    pub fn diarization_model_directory(&self) -> PathBuf {
        self.root.join("models")
    }

    pub fn set_diarization_status(
        &self,
        session_id: MeetingSessionId,
        status: DiarizationStatus,
        model_id: &str,
        model_version: &str,
    ) -> Result<(), StoreError> {
        let connection = self.connection()?;
        connection.execute(
            "UPDATE meeting_sessions
             SET diarization_status = ?1, diarization_model_id = ?2, diarization_model_version = ?3
             WHERE id = ?4",
            params![
                diarization_status_to_db(status),
                model_id,
                model_version,
                id(session_id)
            ],
        )?;
        Ok(())
    }

    pub fn database_path(&self) -> &Path {
        &self.database_path
    }

    pub fn default_retention_policy(&self) -> Result<(MeetingRetentionPolicy, u64), StoreError> {
        let connection = self.connection()?;
        default_retention_policy_in(&connection)
    }
    pub fn session_retention_policy(
        &self,
        session_id: MeetingSessionId,
    ) -> Result<MeetingRetentionPolicy, StoreError> {
        let connection = self.connection()?;
        let policy: String = connection
            .query_row(
                "SELECT retention_policy_json FROM meeting_sessions WHERE id = ?1",
                params![id(session_id)],
                |row| row.get(0),
            )
            .optional()?
            .ok_or(StoreError::NotFound)?;
        decode_json(&policy)
    }
    pub(crate) fn due_retention_sessions(
        &self,
        now_utc_ms: i64,
    ) -> Result<Vec<DueRetentionSession>, StoreError> {
        let connection = self.connection()?;
        let mut statement = connection.prepare(
            "SELECT id, revision FROM meeting_sessions
             WHERE phase = 'review_ready'
               AND delete_after_utc_ms IS NOT NULL
               AND delete_after_utc_ms <= ?1
             ORDER BY delete_after_utc_ms, id",
        )?;
        let rows = statement
            .query_map(params![now_utc_ms], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
            })?
            .collect::<Result<Vec<_>, _>>()?;
        rows.into_iter()
            .map(|(session_id, revision)| {
                Ok(DueRetentionSession {
                    session_id: MeetingSessionId::from_uuid(parse_uuid(&session_id)?),
                    revision: u64::try_from(revision).map_err(|_| StoreError::Corrupt)?,
                })
            })
            .collect()
    }

    pub fn set_default_retention_policy(
        &self,
        operation_id: MeetingOperationId,
        requested_at_utc_ms: i64,
        expected_revision: u64,
        policy: &MeetingRetentionPolicy,
    ) -> Result<(OperationReceipt, u64), StoreError> {
        if let Some(receipt) = self.operation_receipt(operation_id)? {
            let revision = receipt.new_revision.ok_or(StoreError::Corrupt)?;
            return Ok((receipt, revision));
        }
        let mut connection = self.connection()?;
        let transaction = connection.transaction()?;
        if let Some(receipt) = operation_receipt_in(&transaction, operation_id)? {
            let revision = receipt.new_revision.ok_or(StoreError::Corrupt)?;
            transaction.commit()?;
            return Ok((receipt, revision));
        }
        let revision: i64 = transaction.query_row(
            "SELECT revision FROM meeting_retention_policy WHERE singleton = 1",
            [],
            |row| row.get(0),
        )?;
        let revision = u64::try_from(revision).map_err(|_| StoreError::Corrupt)?;
        if revision != expected_revision {
            let receipt = rejected_global_receipt(
                operation_id,
                MeetingCommandKind::RetentionSet,
                expected_revision,
                revision,
                requested_at_utc_ms,
                MeetingReasonCode::StaleRevision,
            );
            insert_operation_receipt(&transaction, &receipt, utc_now_ms())?;
            transaction.commit()?;
            return Ok((receipt, revision));
        }
        let next = revision.checked_add(1).ok_or(StoreError::Corrupt)?;
        transaction.execute(
            "UPDATE meeting_retention_policy SET policy_json = ?1, revision = ?2 WHERE singleton = 1",
            params![encode_json(policy)?, to_i64(next)?],
        )?;
        let now = utc_now_ms();
        let receipt = committed_global_receipt(
            operation_id,
            MeetingCommandKind::RetentionSet,
            expected_revision,
            requested_at_utc_ms,
            now,
            next,
        );
        insert_operation_receipt(&transaction, &receipt, now)?;
        transaction.commit()?;
        Ok((receipt, next))
    }

    pub fn operation_receipt(
        &self,
        operation_id: MeetingOperationId,
    ) -> Result<Option<OperationReceipt>, StoreError> {
        let connection = self.connection()?;
        let receipt = connection
            .query_row(
                "SELECT receipt_json FROM meeting_operation_receipts WHERE operation_id = ?1",
                params![id(operation_id)],
                |row| row.get::<_, String>(0),
            )
            .optional()?;
        receipt.map(|value| decode_json(&value)).transpose()
    }
    pub fn export_result_for_operation(
        &self,
        operation_id: MeetingOperationId,
    ) -> Result<Option<MeetingExportResult>, StoreError> {
        let connection = self.connection()?;
        let receipt = connection
            .query_row(
                "SELECT receipt_json FROM meeting_operation_receipts WHERE operation_id = ?1",
                params![id(operation_id)],
                |row| row.get::<_, String>(0),
            )
            .optional()?;
        let receipt: Option<OperationReceipt> =
            receipt.map(|value| decode_json(&value)).transpose()?;
        let Some(receipt) = receipt else {
            return Ok(None);
        };
        if receipt.command != MeetingCommandKind::Export {
            return Err(StoreError::Invalid);
        }
        if receipt.result != OperationResult::Committed {
            return Ok(None);
        }
        Ok(Some(export_result_for_receipt(&connection, receipt)?))
    }

    pub fn record_export(
        &self,
        operation_id: MeetingOperationId,
        requested_at_utc_ms: i64,
        session_id: MeetingSessionId,
        expected_revision: u64,
        format: MeetingExportFormat,
    ) -> Result<MeetingExportResult, StoreError> {
        if let Some(result) = self.export_result_for_operation(operation_id)? {
            return Ok(result);
        }
        if self.operation_receipt(operation_id)?.is_some() {
            return Err(StoreError::Invalid);
        }

        let mutation = StoreMutation {
            operation_id,
            actor: OperationActor::User,
            requested_at_utc_ms,
            session_id,
            expected_revision,
            command: MeetingCommandKind::Export,
        };
        let mut connection = self.connection()?;
        let transaction = connection.transaction()?;
        if let Some(receipt) = operation_receipt_in(&transaction, operation_id)? {
            let result = export_result_for_receipt(&transaction, receipt)?;
            transaction.commit()?;
            return Ok(result);
        }
        let current = session_row(&transaction, session_id)?;
        if validate_mutation(
            &transaction,
            mutation,
            &current,
            &[MeetingPhase::ReviewReady, MeetingPhase::RecoveryRequired],
        )?
        .is_some()
        {
            transaction.commit()?;
            return Err(StoreError::Conflict);
        }

        let transcript_revision_id = transaction
            .query_row(
                "SELECT current_transcript_revision_id FROM meeting_sessions WHERE id = ?1",
                params![id(session_id)],
                |row| row.get::<_, Option<String>>(0),
            )?
            .map(|value| parse_uuid(&value).map(TranscriptRevisionId::from_uuid))
            .transpose()?;
        let sources = source_snapshots(&transaction, session_id)?;
        let capture_completeness = derive_completeness(&transaction, session_id, &sources)?;
        let now = utc_now_ms();
        let export_receipt = MeetingExportReceipt {
            export_receipt_id: MeetingExportReceiptId::new(),
            session_id,
            format,
            snapshot_revision: current.revision,
            capture_completeness,
            transcript_revision_id,
            created_at_utc_ms: now,
        };
        transaction.execute(
            "INSERT INTO meeting_export_receipts (
                export_receipt_id, session_id, format, snapshot_revision, capture_completeness,
                transcript_revision_id, created_at_utc_ms
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![
                id(export_receipt.export_receipt_id),
                id(session_id),
                encode_json(&export_receipt.format)?,
                to_i64(export_receipt.snapshot_revision)?,
                encode_json(&export_receipt.capture_completeness)?,
                export_receipt.transcript_revision_id.map(id),
                export_receipt.created_at_utc_ms,
            ],
        )?;
        let receipt = committed_receipt(
            mutation,
            current.phase,
            current.phase,
            now,
            current.revision,
            vec![id(export_receipt.export_receipt_id)],
        );
        insert_operation_receipt(&transaction, &receipt, now)?;
        transaction.commit()?;
        Ok(MeetingExportResult {
            receipt,
            export_receipt,
        })
    }

    pub(crate) fn create_preflight(
        &self,
        mutation: StoreMutation,
        title: String,
        origin: MeetingOrigin,
        preflight: MeetingPreflightSnapshot,
        retention_policy: MeetingRetentionPolicy,
    ) -> Result<OperationReceipt, StoreError> {
        if let Some(receipt) = self.operation_receipt(mutation.operation_id)? {
            return Ok(receipt);
        }
        let mut connection = self.connection()?;
        let transaction = connection.transaction()?;
        if let Some(receipt) = operation_receipt_in(&transaction, mutation.operation_id)? {
            return Ok(receipt);
        }
        let now = utc_now_ms();
        transaction.execute(
            "INSERT INTO meeting_sessions (
                id, phase, revision, title, origin_kind, preflight_json, created_at_utc_ms,
                processing_status, retention_policy_json
             ) VALUES (?1, 'preflight', 0, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![
                id(mutation.session_id),
                title,
                encode_json(&origin)?,
                encode_json(&preflight)?,
                now,
                encode_json(&ProcessingStatus::Pending)?,
                encode_json(&retention_policy)?,
            ],
        )?;
        transaction.execute(
            "INSERT INTO meeting_session_events (
                session_id, sequence, prior_phase, next_phase, event_kind, observed_at_utc_ms,
                session_offset_ns, details_json
            ) VALUES (?1, 0, NULL, 'preflight', 'preflight_created', ?2, NULL, '{}')",
            params![id(mutation.session_id), now],
        )?;
        let receipt = OperationReceipt {
            schema_version: STORE_SCHEMA_VERSION,
            operation_id: mutation.operation_id,
            session_id: Some(mutation.session_id),
            actor: OperationActor::User,
            command: mutation.command,
            expected_revision: mutation.expected_revision,
            from_phase: None,
            to_phase: Some(MeetingPhase::Preflight),
            requested_at_utc_ms: mutation.requested_at_utc_ms,
            committed_at_utc_ms: Some(now),
            result: OperationResult::Committed,
            reason_codes: Vec::new(),
            new_revision: Some(0),
            effect_ids: vec![id(mutation.session_id)],
        };
        insert_operation_receipt(&transaction, &receipt, now)?;
        transaction.commit()?;
        Ok(receipt)
    }

    pub fn refresh_preflight(
        &self,
        operation_id: MeetingOperationId,
        requested_at_utc_ms: i64,
        session_id: MeetingSessionId,
        expected_revision: u64,
        preflight: MeetingPreflightSnapshot,
    ) -> Result<OperationReceipt, StoreError> {
        self.update_preflight(
            operation_id,
            requested_at_utc_ms,
            session_id,
            expected_revision,
            preflight,
            MeetingCommandKind::PreflightRefresh,
        )
    }

    fn update_preflight(
        &self,
        operation_id: MeetingOperationId,
        requested_at_utc_ms: i64,
        session_id: MeetingSessionId,
        expected_revision: u64,
        preflight: MeetingPreflightSnapshot,
        command: MeetingCommandKind,
    ) -> Result<OperationReceipt, StoreError> {
        if let Some(receipt) = self.operation_receipt(operation_id)? {
            return Ok(receipt);
        }
        let mutation = StoreMutation {
            operation_id,
            actor: OperationActor::User,
            requested_at_utc_ms,
            session_id,
            expected_revision,
            command,
        };
        let mut connection = self.connection()?;
        let transaction = connection.transaction()?;
        let current = session_row(&transaction, session_id)?;
        let receipt =
            validate_mutation(&transaction, mutation, &current, &[MeetingPhase::Preflight])?;
        if let Some(receipt) = receipt {
            transaction.commit()?;
            return Ok(receipt);
        }
        let next_revision = current.revision.checked_add(1).ok_or(StoreError::Corrupt)?;
        let now = utc_now_ms();
        transaction.execute(
            "UPDATE meeting_sessions SET preflight_json = ?1, revision = ?2 WHERE id = ?3",
            params![
                encode_json(&preflight)?,
                to_i64(next_revision)?,
                id(session_id)
            ],
        )?;
        append_event(
            &transaction,
            session_id,
            next_revision,
            current.phase,
            current.phase,
            "preflight_refreshed",
            None,
        )?;
        let receipt = committed_receipt(
            mutation,
            current.phase,
            current.phase,
            now,
            next_revision,
            Vec::new(),
        );
        insert_operation_receipt(&transaction, &receipt, now)?;
        transaction.commit()?;
        Ok(receipt)
    }

    pub fn cancel_preflight(
        &self,
        operation_id: MeetingOperationId,
        requested_at_utc_ms: i64,
        session_id: MeetingSessionId,
        expected_revision: u64,
    ) -> Result<OperationReceipt, StoreError> {
        if let Some(receipt) = self.operation_receipt(operation_id)? {
            return Ok(receipt);
        }
        let mutation = StoreMutation {
            operation_id,
            actor: OperationActor::User,
            requested_at_utc_ms,
            session_id,
            expected_revision,
            command: MeetingCommandKind::PreflightCancel,
        };
        let mut connection = self.connection()?;
        let transaction = connection.transaction()?;
        let current = session_row(&transaction, session_id)?;
        let validation =
            validate_mutation(&transaction, mutation, &current, &[MeetingPhase::Preflight])?;
        if let Some(receipt) = validation {
            transaction.commit()?;
            return Ok(receipt);
        }
        let now = utc_now_ms();
        let receipt = OperationReceipt {
            schema_version: STORE_SCHEMA_VERSION,
            operation_id: mutation.operation_id,
            session_id: Some(mutation.session_id),
            actor: OperationActor::User,
            command: mutation.command,
            expected_revision: mutation.expected_revision,
            from_phase: Some(MeetingPhase::Preflight),
            to_phase: None,
            requested_at_utc_ms: mutation.requested_at_utc_ms,
            committed_at_utc_ms: Some(now),
            result: OperationResult::Committed,
            reason_codes: Vec::new(),
            new_revision: None,
            effect_ids: Vec::new(),
        };
        transaction.execute(
            "DELETE FROM meeting_sessions WHERE id = ?1",
            params![id(session_id)],
        )?;
        insert_operation_receipt(&transaction, &receipt, now)?;
        transaction.commit()?;
        Ok(receipt)
    }

    pub fn start_with_plan_and_consent(
        &self,
        operation_id: MeetingOperationId,
        requested_at_utc_ms: i64,
        plan: &MeetingRunPlan,
        consent: &MeetingConsent,
        expected_revision: u64,
    ) -> Result<OperationReceipt, StoreError> {
        if let Some(receipt) = self.operation_receipt(operation_id)? {
            return Ok(receipt);
        }
        let mutation = StoreMutation {
            operation_id,
            actor: OperationActor::User,
            requested_at_utc_ms,
            session_id: plan.session_id,
            expected_revision,
            command: MeetingCommandKind::Start,
        };
        let mut connection = self.connection()?;
        let transaction = connection.transaction()?;
        let current = session_row(&transaction, plan.session_id)?;
        let validation =
            validate_mutation(&transaction, mutation, &current, &[MeetingPhase::Preflight])?;
        if let Some(receipt) = validation {
            transaction.commit()?;
            return Ok(receipt);
        }
        if let MeetingConsentProvenance::StandingSeries {
            series_key,
            granted_at_utc_ms,
        } = &consent.provenance
        {
            let standing = transaction
                .query_row(
                    "SELECT policy_version, granted_at_utc_ms, acknowledged_sources_json
                       FROM meeting_series_consents
                      WHERE series_key = ?1 AND revoked_at_utc_ms IS NULL",
                    [series_key],
                    |row| {
                        Ok((
                            row.get::<_, i64>(0)?,
                            row.get::<_, i64>(1)?,
                            row.get::<_, String>(2)?,
                        ))
                    },
                )
                .optional()?;
            let Some((policy_version, stored_granted_at, sources_json)) = standing else {
                return Err(StoreError::ConsentStale);
            };
            let sources: Vec<SourceKind> = decode_json(&sources_json)?;
            let source_acknowledgements_match = sources.contains(&SourceKind::Microphone)
                == consent.microphone_acknowledged
                && sources.contains(&SourceKind::SystemAudio) == consent.system_audio_acknowledged;
            if policy_version != i64::from(consent.policy_version)
                || stored_granted_at != *granted_at_utc_ms
                || !source_acknowledgements_match
            {
                return Err(StoreError::ConsentStale);
            }
        }
        let next_revision = current.revision.checked_add(1).ok_or(StoreError::Corrupt)?;
        let now = utc_now_ms();
        transaction.execute(
            "INSERT INTO meeting_consents (
                consent_id, session_id, attempt_number, preflight_revision, policy_version,
                acknowledgement_json, acknowledged_at_utc_ms
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![
                id(consent.consent_id),
                id(consent.session_id),
                i64::from(consent.attempt_number),
                to_i64(consent.preflight_revision)?,
                i64::from(consent.policy_version),
                encode_json(consent)?,
                consent.acknowledged_at_utc_ms,
            ],
        )?;
        transaction.execute(
            "INSERT INTO meeting_run_plans (
                plan_id, session_id, attempt_number, schema_version, consent_id,
                canonical_plan_json, created_at_utc_ms
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![
                id(plan.plan_id),
                id(plan.session_id),
                i64::from(plan.attempt_number),
                i64::from(plan.schema_version),
                id(plan.consent_id),
                encode_json(plan)?,
                now,
            ],
        )?;
        transaction.execute(
            "UPDATE meeting_sessions
             SET phase = 'starting', revision = ?1, successful_plan_id = ?2, started_at_utc_ms = ?3
             WHERE id = ?4",
            params![
                to_i64(next_revision)?,
                id(plan.plan_id),
                now,
                id(plan.session_id)
            ],
        )?;
        append_event(
            &transaction,
            plan.session_id,
            next_revision,
            MeetingPhase::Preflight,
            MeetingPhase::Starting,
            "start_authorized",
            None,
        )?;
        let receipt = committed_receipt(
            mutation,
            MeetingPhase::Preflight,
            MeetingPhase::Starting,
            now,
            next_revision,
            vec![id(plan.plan_id), id(consent.consent_id)],
        );
        insert_operation_receipt(&transaction, &receipt, now)?;
        transaction.commit()?;
        Ok(receipt)
    }

    pub(crate) fn transition(
        &self,
        transition: StoreTransition<'_>,
    ) -> Result<Option<OperationReceipt>, StoreError> {
        let StoreTransition {
            operation_id,
            actor,
            command,
            requested_at_utc_ms,
            session_id,
            expected_revision,
            allowed_from,
            next_phase,
            event_kind,
            reason_codes,
        } = transition;
        if let Some(operation_id) = operation_id {
            if let Some(receipt) = self.operation_receipt(operation_id)? {
                return Ok(Some(receipt));
            }
        }
        let mut connection = self.connection()?;
        let transaction = connection.transaction()?;
        let current = session_row(&transaction, session_id)?;
        if let Some(operation_id) = operation_id {
            let mutation = StoreMutation {
                operation_id,
                actor: OperationActor::User,
                requested_at_utc_ms,
                session_id,
                expected_revision,
                command,
            };
            if let Some(receipt) =
                validate_mutation(&transaction, mutation, &current, allowed_from)?
            {
                transaction.commit()?;
                return Ok(Some(receipt));
            }
        } else if !allowed_from.contains(&current.phase) {
            return Err(StoreError::Conflict);
        }
        let next_revision = current.revision.checked_add(1).ok_or(StoreError::Corrupt)?;
        let now = utc_now_ms();
        let started_at_utc_ms = (current.started_at_utc_ms.is_none()
            && next_phase == MeetingPhase::Starting)
            .then_some(now);
        let completed = next_phase == MeetingPhase::ReviewReady;
        let ended_at_utc_ms = matches!(
            next_phase,
            MeetingPhase::Stopping | MeetingPhase::ReviewReady
        )
        .then_some(now);
        let delete_after_utc_ms = if completed {
            let policy: MeetingRetentionPolicy = decode_json(&current.retention_policy_json)?;
            policy.delete_after_utc_ms(now)
        } else {
            None
        };
        transaction.execute(
            "UPDATE meeting_sessions
             SET phase = ?1, revision = ?2,
                 started_at_utc_ms = COALESCE(started_at_utc_ms, ?3),
                 ended_at_utc_ms = COALESCE(ended_at_utc_ms, ?5),
                 delete_after_utc_ms = CASE WHEN ?4 = 1 THEN ?6 ELSE delete_after_utc_ms END
             WHERE id = ?7",
            params![
                phase_db(next_phase),
                to_i64(next_revision)?,
                started_at_utc_ms,
                bool_to_i64(completed),
                ended_at_utc_ms,
                delete_after_utc_ms,
                id(session_id),
            ],
        )?;
        append_event(
            &transaction,
            session_id,
            next_revision,
            current.phase,
            next_phase,
            event_kind,
            None,
        )?;
        let receipt = operation_id.map(|operation_id| {
            let mut receipt = committed_receipt(
                StoreMutation {
                    operation_id,
                    actor: OperationActor::User,
                    requested_at_utc_ms,
                    session_id,
                    expected_revision,
                    command,
                },
                current.phase,
                next_phase,
                now,
                next_revision,
                Vec::new(),
            );
            receipt.actor = actor;
            receipt.reason_codes = reason_codes;
            receipt
        });
        if let Some(receipt) = &receipt {
            insert_operation_receipt(&transaction, receipt, now)?;
        }
        transaction.commit()?;
        Ok(receipt)
    }

    pub(crate) fn create_track(&self, creation: TrackCreation<'_>) -> Result<(), StoreError> {
        let TrackCreation {
            session_id,
            plan_id,
            source_kind,
            required,
            requested,
            descriptor_json,
            report,
        } = creation;
        if source_kind != report.source_kind {
            return Err(StoreError::Invalid);
        }
        let mut connection = self.connection()?;
        let transaction = connection.transaction()?;
        transaction.execute(
            "INSERT INTO meeting_source_tracks (
                track_id, session_id, plan_id, source_kind, required, requested, descriptor_json,
                timestamp_bridge_json, format_json, health
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
            params![
                id(report.track_id),
                id(session_id),
                id(plan_id),
                report.source_kind.as_str(),
                bool_to_i64(required),
                bool_to_i64(requested),
                descriptor_json,
                encode_json(&report.timestamp_bridge)?,
                encode_json(&report.format)?,
                encode_json(&SourceHealth::Starting)?,
            ],
        )?;
        transaction.execute(
            "INSERT INTO meeting_track_checkpoints (
                track_id, next_sequence, durable_offset_ns, durable_bytes, updated_at_utc_ms
             ) VALUES (?1, 0, NULL, 0, ?2)",
            params![id(report.track_id), utc_now_ms()],
        )?;
        transaction.execute(
            "INSERT INTO meeting_source_clock_epochs (
                track_id, source_epoch, format_epoch, bridge_json, observed_host_monotonic_ns
             ) VALUES (?1, ?2, ?3, ?4, ?5)",
            params![
                id(report.track_id),
                to_i64(report.epoch.get())?,
                to_i64(report.format_epoch)?,
                encode_json(&report.timestamp_bridge)?,
                to_i64(report.timestamp_bridge.host_monotonic_anchor_ns)?,
            ],
        )?;
        transaction.commit()?;
        self.ensure_session_directory(session_id)?;
        Ok(())
    }

    pub fn update_track_health(
        &self,
        session_id: MeetingSessionId,
        track_id: SourceTrackId,
        health: SourceHealth,
    ) -> Result<(), StoreError> {
        let mut connection = self.connection()?;
        let transaction = connection.transaction()?;
        transaction.execute(
            "UPDATE meeting_source_tracks SET health = ?1 WHERE track_id = ?2 AND session_id = ?3",
            params![encode_json(&health)?, id(track_id), id(session_id)],
        )?;
        note_health_change(&transaction, session_id, health)?;
        transaction.commit()?;
        Ok(())
    }

    pub fn open_capture_window(
        &self,
        session_id: MeetingSessionId,
        start_offset_ns: u64,
    ) -> Result<(), StoreError> {
        let connection = self.connection()?;
        let sequence: i64 = connection.query_row(
            "SELECT COALESCE(MAX(sequence), -1) + 1 FROM meeting_capture_windows WHERE session_id = ?1",
            params![id(session_id)],
            |row| row.get(0),
        )?;
        connection.execute(
            "INSERT INTO meeting_capture_windows (session_id, sequence, start_offset_ns, end_offset_ns, close_reason)
             VALUES (?1, ?2, ?3, NULL, NULL)",
            params![id(session_id), sequence, to_i64(start_offset_ns)?],
        )?;
        Ok(())
    }

    pub fn close_open_capture_window(
        &self,
        session_id: MeetingSessionId,
        end_offset_ns: u64,
        close_reason: &str,
    ) -> Result<(), StoreError> {
        let connection = self.connection()?;
        connection.execute(
            "UPDATE meeting_capture_windows
             SET end_offset_ns = ?1, close_reason = ?2
             WHERE session_id = ?3 AND end_offset_ns IS NULL",
            params![to_i64(end_offset_ns)?, close_reason, id(session_id)],
        )?;
        Ok(())
    }

    /// A gap is an interval, not an event. A condition that persists reports
    /// itself once per buffer - a format the bridge cannot read, a lane the
    /// writer could not drain - and one autocommit insert per report is an
    /// fsync per report on the connection both lanes share, which is what
    /// starved the microphone writer. Extending the run's open row keeps the
    /// interval and the frame total while holding the write rate at one row
    /// per condition per epoch. A report that starts more than
    /// `GAP_CONTINUATION_NS` after the open row ends is another loss and
    /// opens its own row, so each one keeps a time someone can find.
    pub fn record_gap(&self, gap: &SourceGap) -> Result<(), StoreError> {
        let mut connection = self.connection()?;
        let transaction = connection.transaction()?;
        let extended = transaction.execute(
            "UPDATE meeting_source_gaps SET
                end_offset_ns = COALESCE(?1, ?2, end_offset_ns),
                dropped_frames = CASE
                    WHEN ?3 IS NULL THEN dropped_frames
                    ELSE COALESCE(dropped_frames, 0) + ?3
                END,
                observed_at_utc_ms = ?4
             WHERE gap_id = (
                    SELECT gap_id FROM meeting_source_gaps
                     WHERE track_id = ?5 ORDER BY gap_id DESC LIMIT 1
                 )
               AND source_epoch = ?6
               AND reason = ?7
               AND (?2 IS NULL
                    OR COALESCE(end_offset_ns, start_offset_ns) IS NULL
                    OR ?2 <= COALESCE(end_offset_ns, start_offset_ns) + ?8)",
            params![
                optional_i64(gap.end_offset_ns)?,
                optional_i64(gap.start_offset_ns)?,
                optional_i64(gap.dropped_frames)?,
                utc_now_ms(),
                id(gap.track_id),
                to_i64(gap.epoch.get())?,
                encode_json(&gap.reason)?,
                GAP_CONTINUATION_NS,
            ],
        )?;
        if extended == 0 {
            transaction.execute(
                "INSERT INTO meeting_source_gaps (
                    track_id, source_epoch, start_offset_ns, end_offset_ns, reason, dropped_frames,
                    observed_at_utc_ms, details_json
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, '{}')",
                params![
                    id(gap.track_id),
                    to_i64(gap.epoch.get())?,
                    optional_i64(gap.start_offset_ns)?,
                    optional_i64(gap.end_offset_ns)?,
                    encode_json(&gap.reason)?,
                    optional_i64(gap.dropped_frames)?,
                    utc_now_ms(),
                ],
            )?;
        }
        // A lane that lost audio is not healthy, and the health column is its
        // own memo: the predicate matches only the first loss per track, so a
        // condition that reports itself once per buffer still writes one
        // verdict and one revision. A pause is the one gap nobody lost: the
        // operator asked for that silence, so it stays on the ledger and
        // leaves the verdict alone. The startup interval never comes through
        // here - `commit_durable_records` writes it directly.
        let degraded = if gap.reason == SourceGapReason::Paused {
            0
        } else {
            transaction.execute(
                "UPDATE meeting_source_tracks SET health = ?1
                 WHERE track_id = ?2 AND health IN (?3, ?4)",
                params![
                    encode_json(&SourceHealth::Degraded)?,
                    id(gap.track_id),
                    encode_json(&SourceHealth::Starting)?,
                    encode_json(&SourceHealth::Healthy)?,
                ],
            )?
        };
        let change = if degraded > 0 {
            let session_id = track_session(&transaction, gap.track_id)?;
            Some(note_health_change(
                &transaction,
                session_id,
                SourceHealth::Degraded,
            )?)
        } else {
            None
        };
        transaction.commit()?;
        self.publish_health_change(change);
        Ok(())
    }

    /// The seal is where a lane's health stops being provisional. A track still
    /// `starting` never committed a packet - `commit_durable_records` is the
    /// only writer that grants `healthy` - so its audio does not exist, which
    /// is a failure however cleanly its source shut down.
    pub fn seal_source_health(&self, session_id: MeetingSessionId) -> Result<(), StoreError> {
        let mut connection = self.connection()?;
        let transaction = connection.transaction()?;
        let failed = transaction.execute(
            "UPDATE meeting_source_tracks SET health = ?1
             WHERE session_id = ?2 AND health = ?3",
            params![
                encode_json(&SourceHealth::Failed)?,
                id(session_id),
                encode_json(&SourceHealth::Starting)?,
            ],
        )?;
        let change = if failed > 0 {
            Some(note_health_change(
                &transaction,
                session_id,
                SourceHealth::Failed,
            )?)
        } else {
            None
        };
        transaction.commit()?;
        self.publish_health_change(change);
        Ok(())
    }

    pub fn record_clock_epoch(&self, epoch: SourceClockEpoch) -> Result<(), StoreError> {
        let connection = self.connection()?;
        connection.execute(
            "INSERT OR REPLACE INTO meeting_source_clock_epochs (
                track_id, source_epoch, format_epoch, bridge_json, observed_host_monotonic_ns
             ) VALUES (?1, ?2, ?3, ?4, ?5)",
            params![
                id(epoch.track_id),
                to_i64(epoch.epoch.get())?,
                to_i64(epoch.format_epoch)?,
                encode_json(&epoch.bridge)?,
                to_i64(epoch.bridge.host_monotonic_anchor_ns)?,
            ],
        )?;
        Ok(())
    }

    pub fn open_track_writer(
        self: &Arc<Self>,
        session_id: MeetingSessionId,
        track_id: SourceTrackId,
        plan: MeetingStoragePlan,
    ) -> Result<MeetingTrackWriter, StoreError> {
        self.require_retained_transcript(session_id)?;
        let track = self.track_row(track_id)?;
        if track.session_id != session_id {
            return Err(StoreError::NotFound);
        }
        let files = self.track_files(session_id, track_id);
        let key = self.track_key(session_id, track_id)?;
        MeetingTrackWriter::open(Arc::clone(self), track_id, files, key, plan)
    }

    pub fn session_snapshot(
        &self,
        session_id: MeetingSessionId,
    ) -> Result<MeetingSessionSnapshot, StoreError> {
        let connection = self.connection()?;
        let row = session_row(&connection, session_id)?;
        let preflight = if row.phase == MeetingPhase::Preflight {
            Some(decode_json::<MeetingPreflightSnapshot>(
                &row.preflight_json,
            )?)
        } else {
            None
        };
        let sources = match preflight.as_ref() {
            Some(snapshot) => snapshot.sources.clone(),
            None => source_snapshots(&connection, session_id)?,
        };
        let completeness = derive_completeness(&connection, session_id, &sources)?;
        let open_capture_window_started_at_ns = connection
            .query_row(
                "SELECT start_offset_ns FROM meeting_capture_windows
                 WHERE session_id = ?1 AND end_offset_ns IS NULL ORDER BY sequence DESC LIMIT 1",
                params![id(session_id)],
                |row| row.get::<_, i64>(0),
            )
            .optional()?
            .map(from_i64)
            .transpose()?;
        let mut allowed_actions = allowed_actions(row.phase);
        if row.transcript_purged_at_utc_ms.is_some() {
            allowed_actions.retain(|action| {
                !matches!(
                    action,
                    AllowedMeetingAction::Regenerate
                        | AllowedMeetingAction::FinalizePartial
                        | AllowedMeetingAction::Resume
                )
            });
        }
        // A failed lane's device is gone for good, and a fresh one would
        // restart the packet sequence its writer has already passed.
        if row.phase == MeetingPhase::CapturingPaused
            && sources
                .iter()
                .all(|source| source.health == SourceHealth::Failed)
        {
            allowed_actions.retain(|action| *action != AllowedMeetingAction::Resume);
        }
        let elapsed_offset_ns = sources
            .iter()
            .filter_map(|source| source.last_durable_offset_ns)
            .max();
        let preflight_local_processing =
            preflight.as_ref().map(|snapshot| snapshot.local_processing);
        let storage = preflight
            .as_ref()
            .map(|snapshot| snapshot.storage)
            .unwrap_or(StorageAvailability::Available);
        Ok(MeetingSessionSnapshot {
            session_id,
            phase: row.phase,
            revision: row.revision,
            title: row.title,
            started_at_utc_ms: row.started_at_utc_ms,
            elapsed_offset_ns,
            sources,
            open_capture_window_started_at_ns,
            capture_completeness: completeness,
            storage,
            processing_status: decode_json(&row.processing_status_json)?,
            preflight_local_processing,
            retention_deadline_utc_ms: row.delete_after_utc_ms,
            transcript_purged_at_utc_ms: row.transcript_purged_at_utc_ms,
            audio_purged_at_utc_ms: row.audio_purged_at_utc_ms,
            allowed_actions,
        })
    }

    /// The immutable origin selected when this session was created.
    pub(crate) fn meeting_origin(
        &self,
        session_id: MeetingSessionId,
    ) -> Result<MeetingOrigin, StoreError> {
        let connection = self.connection()?;
        let origin_json = connection
            .query_row(
                "SELECT origin_kind FROM meeting_sessions WHERE id = ?1",
                params![id(session_id)],
                |row| row.get::<_, String>(0),
            )
            .optional()?
            .ok_or(StoreError::NotFound)?;
        decode_json(&origin_json)
    }

    /// What one session's recording disclosure is doing.
    ///
    /// An absent value is [`MeetingSessionDisclosure::NotAsked`], for older
    /// recordings or one whose recording-start decision has not been saved.
    /// New per-meeting opt-outs are stored explicitly as `Disabled`.
    pub(crate) fn session_disclosure(
        &self,
        session_id: MeetingSessionId,
    ) -> Result<MeetingSessionDisclosure, StoreError> {
        let connection = self.connection()?;
        session_disclosure_in(&connection, session_id)
    }

    /// Freeze this meeting's notice and decision. Neither a duplicate start
    /// nor a settings change can replace a decision already made.
    pub(crate) fn request_session_disclosure(
        &self,
        session_id: MeetingSessionId,
        line: &str,
        composer_app: Option<&str>,
        enabled: bool,
    ) -> Result<(), StoreError> {
        let mut connection = self.connection()?;
        let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        if session_disclosure_in(&transaction, session_id)? != MeetingSessionDisclosure::NotAsked {
            return Ok(());
        }
        let disclosure = if enabled {
            MeetingSessionDisclosure::Pending {
                line: line.to_string(),
                composer_app: composer_app.map(str::to_string),
            }
        } else {
            MeetingSessionDisclosure::Disabled
        };
        write_session_disclosure_in(&transaction, session_id, &disclosure)?;
        transaction.commit()?;
        Ok(())
    }

    /// Commit the claim before dispatch, without holding SQLite across an OS
    /// request. Concurrent callers and reconnects read the claim, never send.
    pub(crate) fn attempt_session_disclosure(
        &self,
        session_id: MeetingSessionId,
        send: impl FnOnce(&str, Option<&str>) -> crate::delivery::CallChatResult,
    ) -> Result<MeetingSessionDisclosure, StoreError> {
        let (line, composer_app) = {
            let mut connection = self.connection()?;
            let transaction =
                connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let held = session_disclosure_in(&transaction, session_id)?;
            let MeetingSessionDisclosure::Pending { line, composer_app } = held else {
                return Ok(held);
            };
            write_session_disclosure_in(
                &transaction,
                session_id,
                &MeetingSessionDisclosure::Posting { line: line.clone() },
            )?;
            transaction.commit()?;
            (line, composer_app)
        };
        let result = send(&line, composer_app.as_deref());
        let attempted = MeetingSessionDisclosure::Attempted {
            receipt: result.receipt,
            line,
            reason: Some(result.reason),
        };
        let connection = self.connection()?;
        write_session_disclosure_in(&connection, session_id, &attempted)?;
        Ok(attempted)
    }

    pub fn preflight_snapshot(
        &self,
        session_id: MeetingSessionId,
    ) -> Result<MeetingPreflightSnapshot, StoreError> {
        let connection = self.connection()?;
        let row = session_row(&connection, session_id)?;
        if row.phase != MeetingPhase::Preflight {
            return Err(StoreError::Conflict);
        }
        decode_json(&row.preflight_json)
    }

    /// One page of retained meetings, newest first, narrowed by `filter`.
    ///
    /// Every row carries what the list actually renders — the recorded
    /// duration, the sources that opened, the diarized speaker labels, and the
    /// one line a reader gets before opening the meeting — so the page is one
    /// read rather than a request per row from the webview.
    pub fn list_sessions(
        &self,
        cursor_utc_ms: Option<i64>,
        limit: usize,
        filter: &MeetingListFilter,
    ) -> Result<PaginatedMeetings, StoreError> {
        let page_size = limit.clamp(1, 100);
        let connection = self.reader()?;
        let window_start_utc_ms = match filter.window.days() {
            None => None,
            Some(days) => {
                Some(local_days_start_utc_ms(Local::now(), days).map_err(|_| StoreError::Invalid)?)
            }
        };
        let title_pattern = match filter.title_query.trim() {
            "" => None,
            needle => Some(like_contains(needle)),
        };
        let mut statement = connection.prepare(&format!(
            "WITH page AS MATERIALIZED (
                SELECT m.id, m.title, m.phase, m.created_at_utc_ms, m.processing_status,
                       (SELECT SUM(w.end_offset_ns - w.start_offset_ns)
                          FROM meeting_capture_windows w
                         WHERE w.session_id = m.id AND w.end_offset_ns IS NOT NULL)
                           AS recorded_duration_ns,
                       ({READABLE_ARTIFACT_CONTENT}) AS readable,
                       m.current_transcript_revision_id IS NOT NULL AS has_transcript,
                       m.preflight_json
                FROM meeting_sessions m
                WHERE m.phase != 'deleting'
                  AND (?1 IS NULL OR m.created_at_utc_ms < ?1)
                  AND (?3 IS NULL OR m.created_at_utc_ms >= ?3)
                  AND (?4 IS NULL OR m.title LIKE ?4 ESCAPE '\\')
                  AND (?5 IS NULL OR EXISTS (
                       SELECT 1 FROM meeting_folder_members f
                        WHERE f.session_id = m.id AND f.folder_id = ?5))
                  AND ({status})
                ORDER BY m.created_at_utc_ms DESC LIMIT ?2
             )
             SELECT id, title, phase, created_at_utc_ms, processing_status,
                    recorded_duration_ns,
                    json_extract(readable, '$.ledger.headline'),
                    json_extract(readable, '$.summary.text'),
                    has_transcript,
                    json_extract(readable, '$.ledger.threads'),
                    preflight_json
             FROM page ORDER BY created_at_utc_ms DESC",
            status = status_predicate(filter.status),
        ))?;
        let rows = statement.query_map(
            params![
                cursor_utc_ms,
                i64::try_from(page_size + 1).map_err(|_| StoreError::Invalid)?,
                window_start_utc_ms,
                title_pattern,
                filter.folder_id.map(id),
            ],
            |row| {
                Ok(ListedSessionRow {
                    session: row.get::<_, String>(0)?,
                    title: row.get::<_, String>(1)?,
                    phase: row.get::<_, String>(2)?,
                    created_at_utc_ms: row.get::<_, i64>(3)?,
                    processing_status: row.get::<_, String>(4)?,
                    recorded_duration_ns: row.get::<_, Option<i64>>(5)?,
                    ledger_headline: row.get::<_, Option<String>>(6)?,
                    summary_text: row.get::<_, Option<String>>(7)?,
                    has_transcript: row.get::<_, i64>(8)? != 0,
                    ledger_threads: row.get::<_, Option<String>>(9)?,
                    preflight_json: row.get::<_, String>(10)?,
                })
            },
        )?;
        let mut entries = Vec::new();
        for row in rows {
            let row = row?;
            let session_id = MeetingSessionId::from_uuid(parse_uuid(&row.session)?);
            let sources = source_snapshots(&connection, session_id)?;
            entries.push(MeetingHistorySummary {
                kind: HistoryItemKind::Meeting,
                session_id,
                title: row.title,
                phase: phase_from_db(&row.phase)?,
                created_at_utc_ms: row.created_at_utc_ms,
                capture_completeness: derive_completeness(&connection, session_id, &sources)?,
                processing_status: decode_json(&row.processing_status)?,
                recorded_duration_ms: row
                    .recorded_duration_ns
                    .map(|duration| duration / 1_000_000),
                /* `meeting_source_tracks` is UNIQUE per (session, source_kind)
                 * and read back ORDER BY source_kind, so the track list is
                 * already the deduplicated microphone-then-system-audio run. */
                sources: sources.iter().map(|source| source.source_kind).collect(),
                speaker_labels: speaker_labels_for_session(&connection, session_id)?,
                application_bundle_ids: context::application_bundle_ids(&row.preflight_json)?,
                headline: row_headline(
                    &connection,
                    session_id,
                    row.ledger_headline.as_deref(),
                    row.summary_text.as_deref(),
                    row.has_transcript,
                )?,
                ledger_outcomes: listed_outcomes(row.ledger_threads.as_deref()),
            });
        }
        let has_more = entries.len() > page_size;
        entries.truncate(page_size);
        Ok(PaginatedMeetings { entries, has_more })
    }

    /// Enumerate every retained meeting once, without the list's page cap or
    /// timestamp-only cursor (which would omit ties at a page boundary).
    pub(crate) fn csv_meetings(&self) -> Result<Vec<super::export::CsvMeeting>, StoreError> {
        let connection = self.connection()?;
        let mut statement = connection.prepare(
            "SELECT m.id, m.created_at_utc_ms,
                    (SELECT SUM(w.end_offset_ns - w.start_offset_ns)
                       FROM meeting_capture_windows w
                      WHERE w.session_id = m.id AND w.end_offset_ns IS NOT NULL)
               FROM meeting_sessions m
              WHERE m.phase != 'deleting'
              ORDER BY m.created_at_utc_ms DESC, m.id DESC",
        )?;
        let rows = statement.query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, i64>(1)?,
                row.get::<_, Option<i64>>(2)?,
            ))
        })?;
        rows.map(|row| {
            let (session, created_at_utc_ms, recorded_duration_ns) = row?;
            Ok(super::export::CsvMeeting {
                session_id: MeetingSessionId::from_uuid(parse_uuid(&session)?),
                created_at_utc_ms,
                recorded_duration_ns,
            })
        })
        .collect()
    }

    /// Return the dense meeting trend from one read-only projection. All
    /// counters are derived from retained rows; the captured duration unions
    /// durable audio intervals so simultaneous sources are never double-counted.
    pub(crate) fn trend_projection(
        &self,
        request: DashboardTrendRequest,
    ) -> Result<MeetingTrendProjection, StoreError> {
        self.trend_projection_at(request, Local::now())
    }

    /// The same projection against a caller's clock, so a surface that prints
    /// the moment it read the corpus at reads it at that moment.
    pub(crate) fn trend_projection_at(
        &self,
        request: DashboardTrendRequest,
        now: DateTime<Local>,
    ) -> Result<MeetingTrendProjection, StoreError> {
        let calendar =
            LocalCalendarRange::at(now, request.range).map_err(|_| StoreError::Invalid)?;
        let mut metrics = self
            .trend_metrics
            .lock()
            .map_err(|_| StoreError::Unavailable)?;
        let mut daily_values = HashMap::<_, MeetingTrendValues>::new();
        let mut all_time_values = MeetingTrendValues::default();
        let mut cache_updates: Vec<(String, i64, i64, i64, i64, i64, i64)> = Vec::new();
        {
            let mut connection = self.reader()?;
            let transaction =
                connection.transaction_with_behavior(TransactionBehavior::Deferred)?;
            let mut sessions = transaction.prepare_cached(
                "SELECT g.incarnation, s.id, s.revision, s.current_transcript_revision_id,
                        s.created_at_utc_ms, g.audio, g.segments, g.actions,
                        c.audio_gen, c.audio_ns, c.segments_gen, c.segments_count,
                        c.actions_gen, c.actions_count
                 FROM meeting_sessions s
                 JOIN meeting_trend_generations g ON g.session_id = s.id
                 LEFT JOIN meeting_trend_cache c ON c.session_id = s.id
                 WHERE s.phase != 'deleting'",
            )?;
            let mut sessions = sessions.query([])?;
            while let Some(row) = sessions.next()? {
                let cached = metrics.entry(row.get(0)?).or_default();
                cached.visited = true;
                let session_id = || row.get_ref(1)?.as_str().map_err(|_| StoreError::Corrupt);
                let transcript_id = || {
                    row.get_ref(3)?
                        .as_str_or_null()
                        .map_err(|_| StoreError::Corrupt)
                };
                let audio_gen: i64 = row.get(5)?;
                let segments_gen: i64 = row.get(6)?;
                let actions_gen: i64 = row.get(7)?;
                let persisted_audio_gen: Option<i64> = row.get(8)?;
                let persisted_audio_ns: Option<i64> = row.get(9)?;
                let persisted_segments_gen: Option<i64> = row.get(10)?;
                let persisted_segments_count: Option<i64> = row.get(11)?;
                let persisted_actions_gen: Option<i64> = row.get(12)?;
                let persisted_actions_count: Option<i64> = row.get(13)?;

                let mut dirty_cache = persisted_audio_gen != Some(audio_gen)
                    || persisted_segments_gen != Some(segments_gen)
                    || persisted_actions_gen != Some(actions_gen);

                let verified_captured_duration_ns = cached.audio.at(audio_gen, || {
                    if persisted_audio_gen == Some(audio_gen) {
                        if let Some(ns) = persisted_audio_ns {
                            return from_i64(ns);
                        }
                    }
                    dirty_cache = true;
                    verified_captured_duration_ns(&transaction, session_id()?)
                })?;
                let transcript_segments = cached.segments.at(segments_gen, || {
                    if persisted_segments_gen == Some(segments_gen) {
                        if let Some(count) = persisted_segments_count {
                            return from_i64(count);
                        }
                    }
                    dirty_cache = true;
                    let mut statement = transaction.prepare_cached(
                        "SELECT COUNT(*) FROM meeting_transcript_segments s
                         WHERE s.transcript_revision_id = ?1
                           AND COALESCE((SELECT e.removed FROM meeting_segment_edits e
                               WHERE e.segment_id = s.segment_id
                               ORDER BY e.edit_sequence DESC LIMIT 1), 0) = 0",
                    )?;
                    let count = statement.query_row([transcript_id()?], |row| row.get(0))?;
                    from_i64(count)
                })?;
                let generated_action_items = cached.actions.at(actions_gen, || {
                    if persisted_actions_gen == Some(actions_gen) {
                        if let Some(count) = persisted_actions_count {
                            return from_i64(count);
                        }
                    }
                    dirty_cache = true;
                    let mut statement = transaction.prepare_cached(
                        "SELECT COALESCE(SUM(json_array_length(content_json, '$.action_items')), 0)
                         FROM meeting_artifact_revisions
                         WHERE session_id = ?1 AND transcript_revision_id = ?2
                           AND input_revision = ?3 AND state = 'current'",
                    )?;
                    let count = statement.query_row(
                        params![session_id()?, transcript_id()?, row.get::<_, i64>(2)?],
                        |row| row.get(0),
                    )?;
                    from_i64(count)
                })?;
                if dirty_cache {
                    if let (Ok(sid), Ok(a), Ok(s), Ok(ac)) = (
                        session_id(),
                        to_i64(verified_captured_duration_ns),
                        to_i64(transcript_segments),
                        to_i64(generated_action_items),
                    ) {
                        cache_updates.push((
                            sid.to_owned(),
                            audio_gen,
                            a,
                            segments_gen,
                            s,
                            actions_gen,
                            ac,
                        ));
                    }
                }
                let values = MeetingTrendValues {
                    meetings: 1,
                    verified_captured_duration_ns,
                    transcript_segments,
                    generated_action_items,
                };
                all_time_values.add(values)?;
                let created_at_utc_ms = row.get(4)?;
                if (calendar.start_utc_ms()..calendar.end_exclusive_utc_ms())
                    .contains(&created_at_utc_ms)
                {
                    let date = DateTime::from_timestamp_millis(created_at_utc_ms)
                        .ok_or(StoreError::Corrupt)?
                        .with_timezone(&Local)
                        .date_naive();
                    daily_values.entry(date).or_default().add(values)?;
                }
            }
        }
        metrics.retain(|_, cached| std::mem::take(&mut cached.visited));
        drop(metrics);
        if !cache_updates.is_empty() {
            if let Ok(mut conn) = self.connection() {
                if let Ok(tx) = conn.transaction_with_behavior(TransactionBehavior::Immediate) {
                    if let Ok(mut stmt) = tx.prepare_cached(
                        "INSERT INTO meeting_trend_cache
                             (session_id, audio_gen, audio_ns, segments_gen, segments_count, actions_gen, actions_count)
                         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
                         ON CONFLICT(session_id) DO UPDATE SET
                             audio_gen = excluded.audio_gen,
                             audio_ns = excluded.audio_ns,
                             segments_gen = excluded.segments_gen,
                             segments_count = excluded.segments_count,
                             actions_gen = excluded.actions_gen,
                             actions_count = excluded.actions_count",
                    ) {
                        for (sid, ag, ans, sg, sc, acg, acc) in &cache_updates {
                            let _ = stmt.execute(params![sid, ag, ans, sg, sc, acg, acc]);
                        }
                    }
                    let _ = tx.commit();
                }
            }
        }

        let mut range_values = MeetingTrendValues::default();
        let mut points = Vec::with_capacity(request.range.days());
        for date in calendar.local_dates().map_err(|_| StoreError::Invalid)? {
            let values = daily_values.remove(&date).unwrap_or_default();
            range_values.add(values)?;
            let totals = values.totals();
            points.push(MeetingTrendPoint {
                local_date: date.format("%F").to_string(),
                meetings: totals.meetings,
                verified_captured_duration_ms: totals.verified_captured_duration_ms,
                transcript_segments: totals.transcript_segments,
                generated_action_items: totals.generated_action_items,
            });
        }
        if !daily_values.is_empty() {
            return Err(StoreError::Corrupt);
        }

        Ok(MeetingTrendProjection::Available {
            range: request.range,
            range_start_local_date: calendar.start_local_date(),
            range_end_local_date: calendar.end_local_date(),
            all_time: all_time_values.totals(),
            range_total: range_values.totals(),
            points,
        })
    }

    pub fn set_title(
        &self,
        operation_id: MeetingOperationId,
        requested_at_utc_ms: i64,
        session_id: MeetingSessionId,
        expected_revision: u64,
        title: String,
    ) -> Result<OperationReceipt, StoreError> {
        self.edit_session(
            StoreMutation {
                operation_id,
                actor: OperationActor::User,
                requested_at_utc_ms,
                session_id,
                expected_revision,
                command: MeetingCommandKind::TitleSet,
            },
            "title_set",
            |transaction| {
                transaction.execute(
                    "UPDATE meeting_sessions SET title = ?1 WHERE id = ?2",
                    params![title, id(session_id)],
                )?;
                mark_artifacts_out_of_date(transaction, session_id)?;
                rebuild_search_documents_in(transaction, session_id)
            },
        )
    }

    /// Title a meeting from what was said in it, once its notes exist.
    ///
    /// Only a title Sona wrote itself is replaced: the manual default, a
    /// holder title such as "Slack meeting" or "Call in Safari"
    /// (`title::is_placeholder`), or the title this pass derived earlier. A
    /// title a person typed and a title a calendar event supplied are both
    /// somebody's answer to this question already, and overwriting either
    /// would be the app arguing with its user.
    ///
    /// Deliberately not an `edit_session`: this runs immediately after an
    /// artifact revision lands, and `edit_session` marks artifacts out of date.
    /// A title read *from* the current artifact must not invalidate it —
    /// that is a meeting whose every generation retires itself.
    ///
    /// Returns `None` when there was nothing to do, which is the ordinary
    /// case: a titled meeting, or a headline no title could be read from.
    pub(crate) fn derive_title_from_headline(
        &self,
        session_id: MeetingSessionId,
        headline: &str,
    ) -> Result<Option<OperationReceipt>, StoreError> {
        let mut connection = self.connection()?;
        let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let receipt = derive_title_in(&transaction, session_id, headline)?;
        transaction.commit()?;
        Ok(receipt)
    }

    pub fn create_note(
        &self,
        operation_id: MeetingOperationId,
        requested_at_utc_ms: i64,
        note: &ManualNote,
        expected_revision: u64,
    ) -> Result<OperationReceipt, StoreError> {
        self.edit_session(
            StoreMutation {
                operation_id,
                actor: OperationActor::User,
                requested_at_utc_ms,
                session_id: note.session_id,
                expected_revision,
                command: MeetingCommandKind::NoteCreate,
            },
            "note_created",
            |transaction| {
                transaction.execute(
                    "INSERT INTO meeting_notes (
                        note_id, session_id, start_offset_ns, end_offset_ns, body, note_revision,
                        created_at_utc_ms, updated_at_utc_ms
                     ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
                    params![
                        id(note.note_id),
                        id(note.session_id),
                        optional_i64(note.start_offset_ns)?,
                        optional_i64(note.end_offset_ns)?,
                        note.body,
                        to_i64(note.revision)?,
                        note.created_at_utc_ms,
                        note.updated_at_utc_ms,
                    ],
                )?;
                mark_artifacts_out_of_date(transaction, note.session_id)?;
                rebuild_search_documents_in(transaction, note.session_id)
            },
        )
    }

    pub fn update_note(
        &self,
        operation_id: MeetingOperationId,
        requested_at_utc_ms: i64,
        note: &ManualNote,
        expected_session_revision: u64,
        expected_note_revision: u64,
    ) -> Result<OperationReceipt, StoreError> {
        self.edit_session(
            StoreMutation {
                operation_id,
                actor: OperationActor::User,
                requested_at_utc_ms,
                session_id: note.session_id,
                expected_revision: expected_session_revision,
                command: MeetingCommandKind::NoteUpdate,
            },
            "note_updated",
            |transaction| {
                let changed = transaction.execute(
                    "UPDATE meeting_notes
                     SET start_offset_ns = ?1, end_offset_ns = ?2, body = ?3,
                         note_revision = ?4, updated_at_utc_ms = ?5
                     WHERE note_id = ?6 AND session_id = ?7 AND note_revision = ?8",
                    params![
                        optional_i64(note.start_offset_ns)?,
                        optional_i64(note.end_offset_ns)?,
                        note.body,
                        to_i64(note.revision)?,
                        note.updated_at_utc_ms,
                        id(note.note_id),
                        id(note.session_id),
                        to_i64(expected_note_revision)?,
                    ],
                )?;
                if changed != 1 {
                    return Err(StoreError::Conflict);
                }
                mark_artifacts_out_of_date(transaction, note.session_id)?;
                rebuild_search_documents_in(transaction, note.session_id)
            },
        )
    }

    pub fn delete_note(
        &self,
        operation_id: MeetingOperationId,
        requested_at_utc_ms: i64,
        session_id: MeetingSessionId,
        expected_session_revision: u64,
        note_id: ManualNoteId,
        expected_note_revision: u64,
    ) -> Result<OperationReceipt, StoreError> {
        self.edit_session(
            StoreMutation {
                operation_id,
                actor: OperationActor::User,
                requested_at_utc_ms,
                session_id,
                expected_revision: expected_session_revision,
                command: MeetingCommandKind::NoteDelete,
            },
            "note_deleted",
            |transaction| {
                let changed = transaction.execute(
                    "DELETE FROM meeting_notes WHERE note_id = ?1 AND session_id = ?2 AND note_revision = ?3",
                    params![id(note_id), id(session_id), to_i64(expected_note_revision)?],
                )?;
                if changed != 1 {
                    return Err(StoreError::Conflict);
                }
                mark_artifacts_out_of_date(transaction, session_id)?;
                rebuild_search_documents_in(transaction, session_id)
            },
        )
    }

    pub(crate) fn rename_speaker(
        &self,
        rename: SpeakerRename<'_>,
    ) -> Result<OperationReceipt, StoreError> {
        let SpeakerRename {
            operation_id,
            requested_at_utc_ms,
            session_id,
            expected_revision,
            speaker_id,
            display_name,
            user_name,
        } = rename;
        self.edit_session(
            StoreMutation {
                operation_id,
                actor: OperationActor::User,
                requested_at_utc_ms,
                session_id,
                expected_revision,
                command: MeetingCommandKind::SpeakerRename,
            },
            "speaker_renamed",
            |transaction| {
                let changed = transaction.execute(
                    "UPDATE meeting_speakers SET display_name = ?1, revision = revision + 1
                     WHERE speaker_id = ?2 AND session_id = ?3",
                    params![display_name, id(speaker_id), id(session_id)],
                )?;
                if changed != 1 {
                    return Err(StoreError::NotFound);
                }
                voice_identity::clear_automatic_match_for_speaker_in(transaction, speaker_id)?;
                if voice_identity::resolve_renamed_speaker_in(
                    transaction,
                    operation_id,
                    session_id,
                    speaker_id,
                    &display_name,
                    user_name,
                    requested_at_utc_ms,
                )? {
                    people::bump_people_revision_in(transaction)?;
                }
                mark_artifacts_out_of_date(transaction, session_id)
            },
        )
    }

    pub fn merge_speaker(
        &self,
        operation_id: MeetingOperationId,
        requested_at_utc_ms: i64,
        session_id: MeetingSessionId,
        expected_revision: u64,
        source_speaker_id: SpeakerId,
        target_speaker_id: SpeakerId,
    ) -> Result<OperationReceipt, StoreError> {
        if source_speaker_id == target_speaker_id {
            return Err(StoreError::Invalid);
        }
        self.edit_session(
            StoreMutation {
                operation_id,
                actor: OperationActor::User,
                requested_at_utc_ms,
                session_id,
                expected_revision,
                command: MeetingCommandKind::SpeakerMerge,
            },
            "speaker_merged",
            |transaction| {
                let changed = transaction.execute(
                    "UPDATE meeting_speakers SET merged_into_speaker_id = ?1, revision = revision + 1
                     WHERE speaker_id = ?2 AND session_id = ?3",
                    params![id(target_speaker_id), id(source_speaker_id), id(session_id)],
                )?;
                if changed != 1 {
                    return Err(StoreError::NotFound);
                }
                voice_identity::clear_automatic_matches_for_speakers_in(
                    transaction,
                    source_speaker_id,
                    target_speaker_id,
                )?;
                voice_identity::merge_speaker_voiceprint_in(
                    transaction,
                    source_speaker_id,
                    target_speaker_id,
                )?;
                if voice_identity::remove_profile_samples_for_speaker_in(
                    transaction,
                    source_speaker_id,
                )? {
                    people::bump_people_revision_in(transaction)?;
                }
                mark_artifacts_out_of_date(transaction, session_id)
            },
        )
    }

    pub(crate) fn edit_segment(&self, edit: SegmentEdit) -> Result<OperationReceipt, StoreError> {
        let SegmentEdit {
            mutation,
            segment_id,
            replacement_text,
            removed,
        } = edit;
        let session_id = mutation.session_id;
        self.edit_session(mutation, "segment_edited", |transaction| {
            insert_segment_edit_in(
                transaction,
                session_id,
                segment_id,
                &replacement_text,
                removed,
            )?;
            mark_artifacts_out_of_date(transaction, session_id)?;
            rebuild_search_documents_in(transaction, session_id)
        })
    }

    /// Takes several lines out of the transcript, or puts them back, as one
    /// edit. Each line keeps the words it reads now.
    pub(crate) fn set_segments_removed(
        &self,
        mutation: StoreMutation,
        segment_ids: &[TranscriptSegmentId],
        removed: bool,
    ) -> Result<OperationReceipt, StoreError> {
        if segment_ids.is_empty() {
            return Err(StoreError::Invalid);
        }
        let session_id = mutation.session_id;
        self.edit_session(mutation, "segment_edited", |transaction| {
            for &segment_id in segment_ids {
                let text: String = transaction
                    .query_row(
                        "SELECT COALESCE((SELECT e.replacement_text FROM meeting_segment_edits e
                                           WHERE e.segment_id = s.segment_id
                                           ORDER BY e.edit_sequence DESC LIMIT 1), s.base_text)
                         FROM meeting_transcript_segments s WHERE s.segment_id = ?1",
                        params![id(segment_id)],
                        |row| row.get(0),
                    )
                    .optional()?
                    .ok_or(StoreError::NotFound)?;
                insert_segment_edit_in(transaction, session_id, segment_id, &text, removed)?;
            }
            mark_artifacts_out_of_date(transaction, session_id)?;
            rebuild_search_documents_in(transaction, session_id)
        })
    }

    pub fn forget_question(
        &self,
        operation_id: MeetingOperationId,
        requested_at_utc_ms: i64,
        session_id: MeetingSessionId,
        expected_revision: u64,
        question_id: MeetingQuestionId,
    ) -> Result<OperationReceipt, StoreError> {
        self.edit_session(
            StoreMutation {
                operation_id,
                actor: OperationActor::User,
                requested_at_utc_ms,
                session_id,
                expected_revision,
                command: MeetingCommandKind::QuestionForget,
            },
            "question_forgotten",
            |transaction| {
                let changed = transaction.execute(
                    "DELETE FROM meeting_questions WHERE question_id = ?1 AND session_id = ?2",
                    params![id(question_id), id(session_id)],
                )?;
                if changed != 1 {
                    return Err(StoreError::NotFound);
                }
                Ok(())
            },
        )
    }

    /// The session's source tracks: the one part of
    /// [`Self::review_snapshot`] processing reads, without the transcript,
    /// notes and artifacts it would also load.
    pub(crate) fn source_tracks(
        &self,
        session_id: MeetingSessionId,
    ) -> Result<Vec<MeetingTrackSnapshot>, StoreError> {
        let connection = self.reader()?;
        track_snapshots(&connection, session_id)
    }

    pub fn review_snapshot(
        &self,
        session_id: MeetingSessionId,
    ) -> Result<MeetingReviewSnapshot, StoreError> {
        let session = self.session_snapshot(session_id)?;
        let user_name = self.user_name();
        let connection = self.connection()?;
        let tracks = track_snapshots(&connection, session_id)?;
        let gaps = gaps_for_session(&connection, session_id)?;
        let canonical_ids = canonical_speaker_ids(&connection, session_id)?;
        let speakers = speakers_for_session(&connection, session_id)?
            .into_iter()
            .filter(|speaker| {
                canonical_ids
                    .get(&speaker.speaker_id)
                    .is_none_or(|canonical| *canonical == speaker.speaker_id)
            })
            .collect();
        let mut transcript = effective_segments_for_session(&connection, session_id)?;
        for segment in &mut transcript {
            if let Some(canonical) = canonical_ids.get(&segment.assigned_speaker_id) {
                segment.assigned_speaker_id = *canonical;
            }
        }
        let notes = notes_for_session(&connection, session_id)?;
        let mut artifacts = artifact_revisions_for_session(&connection, session_id)?;
        let speakers_now =
            ReceiptSpeakers::over(&connection, session_id, &transcript, &canonical_ids)?;
        let my_labels =
            loops::user_speaker_labels_in(&connection, session_id, user_name.as_deref())?;
        let me = user_name.as_deref().unwrap_or("Me");
        for content in artifacts
            .iter_mut()
            .filter_map(|artifact| artifact.content.as_mut())
        {
            if let Some(ledger) = content.ledger.as_mut() {
                speakers_now.name(ledger);
            }
            speakers_now.name_owners(&mut content.action_items, &my_labels, me);
        }
        let questions = question_history_for_session(&connection, session_id)?;
        let diarization = diarization_snapshot_for_session(&connection, session_id)?;
        let remote_cancellation_pending: bool = connection.query_row(
            "SELECT EXISTS(SELECT 1 FROM meeting_remote_jobs WHERE session_id = ?1 AND cancellation_requested = 1)",
            params![id(session_id)],
            |row| row.get(0),
        )?;
        Ok(MeetingReviewSnapshot {
            can_export: matches!(
                session.phase,
                MeetingPhase::ReviewReady | MeetingPhase::RecoveryRequired
            ),
            session,
            tracks,
            gaps,
            speakers,
            transcript,
            notes,
            artifacts,
            questions,
            diarization,
            remote_cancellation_pending,
            snapshots: snapshots::snapshots_for_session(&connection, session_id)?,
        })
    }

    pub(crate) fn begin_transcript_revision(
        &self,
        input: TranscriptRevisionInput<'_>,
    ) -> Result<TranscriptRevisionId, StoreError> {
        let revision_id = TranscriptRevisionId::new();
        let mut connection = self.connection()?;
        let transaction = connection.transaction()?;
        session_row(&transaction, input.session_id)?;
        transaction.execute(
            "INSERT INTO meeting_transcript_revisions (
                transcript_revision_id, session_id, engine_id, model_version, destination_json,
                source_set_json, language, state, created_at_utc_ms
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, 'running', ?8)",
            params![
                id(revision_id),
                id(input.session_id),
                input.engine_id,
                input.model_version,
                encode_json(input.destination)?,
                encode_json(input.source_set)?,
                input.language,
                utc_now_ms(),
            ],
        )?;
        transaction.commit()?;
        Ok(revision_id)
    }

    pub(crate) fn append_transcript_segments(
        &self,
        session_id: MeetingSessionId,
        transcript_revision_id: TranscriptRevisionId,
        segments: &[TranscriptSegmentInput],
    ) -> Result<(), StoreError> {
        if segments.is_empty() {
            return Ok(());
        }
        let mut connection = self.connection()?;
        let transaction = connection.transaction()?;
        let owner: String = transaction.query_row(
            "SELECT session_id FROM meeting_transcript_revisions WHERE transcript_revision_id = ?1 AND state = 'running'",
            params![id(transcript_revision_id)],
            |row| row.get(0),
        )?;
        if parse_uuid(&owner)? != session_id.uuid() {
            return Err(StoreError::Invalid);
        }
        let next_ordinal: i64 = transaction.query_row(
            "SELECT COALESCE(MAX(ordinal), -1) + 1
             FROM meeting_transcript_segments WHERE transcript_revision_id = ?1",
            params![id(transcript_revision_id)],
            |row| row.get(0),
        )?;
        for (index, segment) in segments.iter().enumerate() {
            if segment.start_offset_ns >= segment.end_offset_ns || segment.text.trim().is_empty() {
                return Err(StoreError::Invalid);
            }
            let source_kind = source_kind_from_db(&transaction.query_row(
                "SELECT source_kind FROM meeting_source_tracks WHERE track_id = ?1 AND session_id = ?2",
                params![id(segment.track_id), id(session_id)],
                |row| row.get::<_, String>(0),
            )?)
            .map_err(|_| StoreError::Corrupt)?;
            if source_kind != segment.source_kind {
                return Err(StoreError::Invalid);
            }
            let speaker_id = match segment.speaker.as_deref().map(str::trim) {
                Some(display_name) if !display_name.is_empty() => {
                    named_speaker_for(&transaction, session_id, source_kind, display_name)?
                }
                _ => source_speaker_for(&transaction, session_id, source_kind)?,
            };
            let ordinal = next_ordinal
                .checked_add(i64::try_from(index).map_err(|_| StoreError::Corrupt)?)
                .ok_or(StoreError::Corrupt)?;
            transaction.execute(
                "INSERT INTO meeting_transcript_segments (
                    segment_id, transcript_revision_id, track_id, ordinal, start_offset_ns,
                    end_offset_ns, speaker_id, base_text, confidence_milli
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
                params![
                    id(TranscriptSegmentId::new()),
                    id(transcript_revision_id),
                    id(segment.track_id),
                    ordinal,
                    to_i64(segment.start_offset_ns)?,
                    to_i64(segment.end_offset_ns)?,
                    id(speaker_id),
                    segment.text,
                    segment.confidence_milli.map(i64::from),
                ],
            )?;
        }
        transaction.commit()?;
        Ok(())
    }

    pub(crate) fn complete_transcript_revision(
        &self,
        session_id: MeetingSessionId,
        transcript_revision_id: TranscriptRevisionId,
    ) -> Result<(), StoreError> {
        let mut connection = self.connection()?;
        let transaction = connection.transaction()?;
        let owner: String = transaction.query_row(
            "SELECT session_id FROM meeting_transcript_revisions WHERE transcript_revision_id = ?1 AND state = 'running'",
            params![id(transcript_revision_id)],
            |row| row.get(0),
        )?;
        if parse_uuid(&owner)? != session_id.uuid() {
            return Err(StoreError::Invalid);
        }
        transaction.execute(
            "UPDATE meeting_transcript_revisions
             SET state = 'completed', completed_at_utc_ms = ?1
             WHERE transcript_revision_id = ?2",
            params![utc_now_ms(), id(transcript_revision_id)],
        )?;
        transaction.execute(
            "UPDATE meeting_sessions SET current_transcript_revision_id = ?1 WHERE id = ?2",
            params![id(transcript_revision_id), id(session_id)],
        )?;
        mark_artifacts_out_of_date(&transaction, session_id)?;
        rebuild_search_documents_in(&transaction, session_id)?;
        transaction.commit()?;
        Ok(())
    }

    /// File the session under the moment its audio was recorded rather than the
    /// moment it was imported.
    ///
    /// Every surface that dates a meeting reads `started_at_utc_ms`, so an
    /// imported recording of last Tuesday's call has to carry last Tuesday.
    /// The measured capture window supplies the recording's end when it seals.
    /// Whole-meeting retention still starts when processing reaches review.
    pub(crate) fn set_imported_start(
        &self,
        session_id: MeetingSessionId,
        started_at_utc_ms: i64,
    ) -> Result<(), StoreError> {
        let connection = self.connection()?;
        let changed = connection.execute(
            "UPDATE meeting_sessions SET started_at_utc_ms = ?1 WHERE id = ?2",
            params![started_at_utc_ms, id(session_id)],
        )?;
        if changed == 0 {
            return Err(StoreError::NotFound);
        }
        Ok(())
    }

    pub(crate) fn seal_imported_capture_window(
        &self,
        session_id: MeetingSessionId,
        end_offset_ns: u64,
    ) -> Result<(), StoreError> {
        let mut connection = self.connection()?;
        let transaction = connection.transaction()?;
        let current = session_row(&transaction, session_id)?;
        if current.phase != MeetingPhase::Stopping {
            return Err(StoreError::Conflict);
        }
        let duration_ms = to_i64(end_offset_ns / 1_000_000)?;
        let ended_at_utc_ms = current
            .started_at_utc_ms
            .ok_or(StoreError::Corrupt)?
            .checked_add(duration_ms)
            .ok_or(StoreError::Invalid)?;
        let changed = transaction.execute(
            "UPDATE meeting_capture_windows
             SET end_offset_ns = ?1, close_reason = 'stopped'
             WHERE session_id = ?2 AND end_offset_ns IS NULL",
            params![to_i64(end_offset_ns)?, id(session_id)],
        )?;
        if changed != 1 {
            return Err(StoreError::Conflict);
        }
        transaction.execute(
            "UPDATE meeting_sessions SET ended_at_utc_ms = ?1 WHERE id = ?2",
            params![ended_at_utc_ms, id(session_id)],
        )?;
        transaction.commit()?;
        Ok(())
    }

    pub(crate) fn current_transcript_revision_id(
        &self,
        session_id: MeetingSessionId,
    ) -> Result<TranscriptRevisionId, StoreError> {
        let connection = self.connection()?;
        let value = connection
            .query_row(
                "SELECT current_transcript_revision_id FROM meeting_sessions WHERE id = ?1",
                params![id(session_id)],
                |row| row.get::<_, Option<String>>(0),
            )
            .optional()?
            .flatten()
            .ok_or(StoreError::NotFound)?;
        Ok(TranscriptRevisionId::from_uuid(parse_uuid(&value)?))
    }

    pub(crate) fn transcript_segments_overlapping(
        &self,
        transcript_revision_id: TranscriptRevisionId,
        track_id: SourceTrackId,
        start_offset_ns: u64,
        end_offset_ns: u64,
    ) -> Result<Vec<TranscriptSegmentId>, StoreError> {
        let connection = self.connection()?;
        let mut statement = connection.prepare(
            "SELECT segment_id FROM meeting_transcript_segments
             WHERE transcript_revision_id = ?1 AND track_id = ?2
               AND start_offset_ns < ?3 AND end_offset_ns > ?4
             ORDER BY start_offset_ns, ordinal",
        )?;
        let rows = statement.query_map(
            params![
                id(transcript_revision_id),
                id(track_id),
                to_i64(end_offset_ns)?,
                to_i64(start_offset_ns)?,
            ],
            |row| row.get::<_, String>(0),
        )?;
        rows.map(|row| {
            row.map_err(Into::into)
                .and_then(|value| Ok(TranscriptSegmentId::from_uuid(parse_uuid(&value)?)))
        })
        .collect()
    }

    pub(crate) fn remove_diarization_echoes(
        &self,
        session_id: MeetingSessionId,
        transcript_revision_id: TranscriptRevisionId,
        segment_ids: &[TranscriptSegmentId],
    ) -> Result<(), StoreError> {
        if segment_ids.is_empty() {
            return Ok(());
        }
        let mut connection = self.connection()?;
        let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let mut removed = 0;
        for segment_id in segment_ids {
            removed += transaction.execute(
                "DELETE FROM meeting_transcript_segments
                  WHERE segment_id = ?1 AND transcript_revision_id = ?2
                    AND EXISTS (
                        SELECT 1 FROM meeting_transcript_revisions revision
                         WHERE revision.transcript_revision_id = ?2 AND revision.session_id = ?3
                    )
                    AND NOT EXISTS (
                        SELECT 1 FROM meeting_segment_edits edit
                         WHERE edit.segment_id = meeting_transcript_segments.segment_id
                    )",
                params![id(*segment_id), id(transcript_revision_id), id(session_id)],
            )?;
        }
        if removed != 0 {
            mark_artifacts_out_of_date(&transaction, session_id)?;
            rebuild_search_documents_in(&transaction, session_id)?;
        }
        transaction.commit()?;
        Ok(())
    }

    pub(crate) fn begin_diarization_generation(
        &self,
        session_id: MeetingSessionId,
        transcript_revision_id: TranscriptRevisionId,
        input_revision: u64,
        model_id: &str,
        model_version: &str,
    ) -> Result<MeetingDiarizationGenerationId, StoreError> {
        let generation_id = MeetingDiarizationGenerationId::new();
        let connection = self.connection()?;
        connection.execute(
            "INSERT INTO meeting_diarization_generations (
                generation_id, session_id, transcript_revision_id, input_revision, model_id,
                model_version, state, created_at_utc_ms
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, 'running', ?7)",
            params![
                id(generation_id),
                id(session_id),
                id(transcript_revision_id),
                to_i64(input_revision)?,
                model_id,
                model_version,
                utc_now_ms(),
            ],
        )?;
        Ok(generation_id)
    }

    pub(crate) fn diarization_speaker(
        &self,
        session_id: MeetingSessionId,
        source_kind: SourceKind,
        cluster: u32,
    ) -> Result<SpeakerId, StoreError> {
        let mut connection = self.connection()?;
        let transaction = connection.transaction()?;
        let speaker_id = named_speaker_for(
            &transaction,
            session_id,
            source_kind,
            &format!("Speaker {}", cluster.saturating_add(1)),
        )?;
        transaction.commit()?;
        Ok(speaker_id)
    }

    #[cfg(test)]
    pub(crate) fn local_diarization_speaker(
        &self,
        session_id: MeetingSessionId,
        user_name: Option<&str>,
    ) -> Result<SpeakerId, StoreError> {
        let mut connection = self.connection()?;
        let transaction = connection.transaction()?;
        let display_name = user_name
            .map(str::trim)
            .filter(|name| !name.is_empty())
            .unwrap_or(LOCAL_SPEAKER_LABEL);
        let speaker_id = named_speaker_for(
            &transaction,
            session_id,
            SourceKind::Microphone,
            display_name,
        )?;
        transaction.commit()?;
        Ok(speaker_id)
    }

    pub(crate) fn write_diarization_assignments(
        &self,
        generation_id: MeetingDiarizationGenerationId,
        assignments: &[DiarizationAssignmentInput],
    ) -> Result<(), StoreError> {
        if assignments.is_empty() {
            return Ok(());
        }
        let mut connection = self.connection()?;
        let transaction = connection.transaction()?;
        let state: String = transaction.query_row(
            "SELECT state FROM meeting_diarization_generations WHERE generation_id = ?1",
            params![id(generation_id)],
            |row| row.get(0),
        )?;
        if state != "running" {
            return Err(StoreError::Conflict);
        }
        for assignment in assignments {
            transaction.execute(
                "INSERT INTO meeting_diarization_assignments (
                    generation_id, segment_id, speaker_id, assignment_kind
                 ) VALUES (?1, ?2, ?3, ?4)
                 ON CONFLICT(generation_id, segment_id) DO UPDATE SET
                    speaker_id = excluded.speaker_id,
                    assignment_kind = excluded.assignment_kind",
                params![
                    id(generation_id),
                    id(assignment.segment_id),
                    id(assignment.speaker_id),
                    speaker_assignment_to_db(assignment.assignment),
                ],
            )?;
        }
        transaction.commit()?;
        Ok(())
    }

    pub(crate) fn publish_diarization_generation(
        &self,
        session_id: MeetingSessionId,
        generation_id: MeetingDiarizationGenerationId,
    ) -> Result<u64, StoreError> {
        let mut connection = self.connection()?;
        let transaction = connection.transaction()?;
        let (owner, transcript_revision, model_id, model_version): (
            String,
            String,
            String,
            String,
        ) = transaction.query_row(
            "SELECT session_id, transcript_revision_id, model_id, model_version
                 FROM meeting_diarization_generations
                 WHERE generation_id = ?1 AND state = 'running'",
            params![id(generation_id)],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )?;
        if parse_uuid(&owner)? != session_id.uuid() {
            return Err(StoreError::Invalid);
        }
        let current: String = transaction.query_row(
            "SELECT current_transcript_revision_id FROM meeting_sessions WHERE id = ?1",
            params![id(session_id)],
            |row| row.get(0),
        )?;
        if current != transcript_revision {
            return Err(StoreError::Conflict);
        }
        // A generation that assigned nobody, over a transcript that has
        // segments, is not a diarization result: it is the absence of one, and
        // publishing it makes every segment speakerless. Both counts are taken
        // in the publishing transaction, so neither can race an assignment
        // write. The generation is left `failed` for the caller to report.
        let assigned: i64 = transaction.query_row(
            "SELECT COUNT(*) FROM meeting_diarization_assignments WHERE generation_id = ?1",
            params![id(generation_id)],
            |row| row.get(0),
        )?;
        let segments: i64 = transaction.query_row(
            "SELECT COUNT(*) FROM meeting_transcript_segments WHERE transcript_revision_id = ?1",
            params![&transcript_revision],
            |row| row.get(0),
        )?;
        if assigned == 0 && segments > 0 {
            transaction.execute(
                "UPDATE meeting_diarization_generations
                 SET state = 'failed', completed_at_utc_ms = ?1
                 WHERE generation_id = ?2",
                params![utc_now_ms(), id(generation_id)],
            )?;
            transaction.commit()?;
            return Err(StoreError::Invalid);
        }
        let session = session_row(&transaction, session_id)?;
        let next_revision = session.revision.checked_add(1).ok_or(StoreError::Corrupt)?;
        transaction.execute(
            "UPDATE meeting_diarization_generations
             SET state = 'completed', completed_at_utc_ms = ?1
             WHERE generation_id = ?2",
            params![utc_now_ms(), id(generation_id)],
        )?;
        transaction.execute(
            "UPDATE meeting_sessions
             SET current_diarization_generation_id = ?1, diarization_status = 'succeeded',
                 diarization_model_id = ?2, diarization_model_version = ?3, revision = ?4
             WHERE id = ?5",
            params![
                id(generation_id),
                model_id,
                model_version,
                to_i64(next_revision)?,
                id(session_id),
            ],
        )?;
        mark_artifacts_out_of_date(&transaction, session_id)?;
        append_event(
            &transaction,
            session_id,
            next_revision,
            session.phase,
            session.phase,
            "diarization_published",
            None,
        )?;
        transaction.commit()?;
        Ok(next_revision)
    }

    pub(crate) fn artifact_by_generation_key(
        &self,
        session_id: MeetingSessionId,
        generation_key: &str,
    ) -> Result<Option<MeetingArtifactRevision>, StoreError> {
        let connection = self.connection()?;
        artifact_revision_for_key(&connection, session_id, generation_key)
    }

    pub(crate) fn store_artifact_revision(
        &self,
        input: ArtifactRevisionInput<'_>,
    ) -> Result<MeetingArtifactRevision, StoreError> {
        if matches!(input.state, MeetingArtifactState::Current) && input.content.is_none() {
            return Err(StoreError::Invalid);
        }
        let existing = self.artifact_by_generation_key(input.session_id, input.generation_key)?;
        if existing
            .as_ref()
            .is_some_and(|artifact| artifact.state != MeetingArtifactState::Failed)
        {
            return existing.ok_or(StoreError::Corrupt);
        }
        let artifact_id = existing
            .as_ref()
            .map(|artifact| artifact.artifact_id)
            .unwrap_or_else(MeetingArtifactId::new);
        let mut connection = self.connection()?;
        let transaction = connection.transaction()?;
        let session = session_row(&transaction, input.session_id)?;
        let state = if input.state == MeetingArtifactState::Current
            && session.revision != input.input_revision
        {
            MeetingArtifactState::OutOfDate
        } else {
            input.state
        };
        let content = input.content.map(encode_json).transpose()?;
        transaction.execute(
            "INSERT INTO meeting_artifact_revisions (
                artifact_id, session_id, transcript_revision_id, input_revision, template_id,
                template_version, generation_key, state, content_json, generated_at_utc_ms
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)
             ON CONFLICT(session_id, generation_key) DO UPDATE SET
                transcript_revision_id = excluded.transcript_revision_id,
                input_revision = excluded.input_revision,
                template_id = excluded.template_id,
                template_version = excluded.template_version,
                state = excluded.state,
                content_json = excluded.content_json,
                generated_at_utc_ms = excluded.generated_at_utc_ms",
            params![
                id(artifact_id),
                id(input.session_id),
                id(input.transcript_revision_id),
                to_i64(input.input_revision)?,
                input.template_id,
                i64::from(input.template_version),
                input.generation_key,
                artifact_state_to_db(state),
                content,
                input.generated_at_utc_ms,
            ],
        )?;
        transaction.commit()?;
        /* The read below takes this same lock, and a `MutexGuard` lives to the
         * end of its scope rather than to its last use, so the write has to
         * hand the connection back before the row it just wrote can be read. */
        drop(connection);
        self.artifact_by_generation_key(input.session_id, input.generation_key)?
            .ok_or(StoreError::Corrupt)
    }

    pub(crate) fn search_evidence(
        &self,
        session_ids: &[MeetingSessionId],
        query: &str,
        limit: usize,
    ) -> Result<Vec<MeetingEvidence>, StoreError> {
        let Some(match_query) = meeting_fts_match_query(query) else {
            return Ok(Vec::new());
        };
        if session_ids.is_empty() {
            return Err(StoreError::Invalid);
        }
        let mut placeholders = String::new();
        for index in 0..session_ids.len() {
            if index > 0 {
                placeholders.push_str(", ");
            }
            placeholders.push('?');
            placeholders.push_str(&(index + 2).to_string());
        }
        let limit = limit.clamp(1, 50);
        let limit_parameter = session_ids.len() + 2;
        let sql = format!(
            "SELECT d.session_id, d.entity_kind, d.entity_id, d.content,
                    s.start_offset_ns, s.end_offset_ns, n.start_offset_ns, n.end_offset_ns
             FROM meeting_search_fts
             JOIN meeting_search_documents d ON d.id = meeting_search_fts.rowid
             LEFT JOIN meeting_sessions m ON m.id = d.session_id
             LEFT JOIN meeting_transcript_segments s
               ON d.entity_kind = 'segment' AND s.segment_id = d.entity_id
              AND s.transcript_revision_id = m.current_transcript_revision_id
             LEFT JOIN meeting_notes n
               ON d.entity_kind = 'note' AND n.note_id = d.entity_id
             WHERE meeting_search_fts MATCH ?1 AND d.session_id IN ({placeholders})
             ORDER BY bm25(meeting_search_fts)
             LIMIT ?{limit_parameter}"
        );
        let mut values = Vec::with_capacity(session_ids.len() + 2);
        values.push(rusqlite::types::Value::Text(match_query));
        values.extend(
            session_ids
                .iter()
                .map(|session_id| rusqlite::types::Value::Text(id(*session_id))),
        );
        values.push(rusqlite::types::Value::Integer(
            i64::try_from(limit).map_err(|_| StoreError::Invalid)?,
        ));
        let mut connection = self.connection()?;
        search_projection::refresh_in(&mut connection)?;
        let mut statement = connection.prepare(&sql)?;
        let rows = statement.query_map(params_from_iter(values.iter()), |row| {
            let session_id = MeetingSessionId::from_uuid(
                parse_uuid(&row.get::<_, String>(0)?).map_err(to_sql_error)?,
            );
            let entity_kind: String = row.get(1)?;
            let (kind, start, end) = match entity_kind.as_str() {
                "segment" => (
                    CitationKind::Transcript,
                    row.get::<_, Option<i64>>(4)?,
                    row.get::<_, Option<i64>>(5)?,
                ),
                "note" => (
                    CitationKind::ManualNote,
                    row.get::<_, Option<i64>>(6)?,
                    row.get::<_, Option<i64>>(7)?,
                ),
                "title" => (CitationKind::Title, None, None),
                _ => return Err(to_sql_error(StoreError::Corrupt)),
            };
            let citation = MeetingCitation {
                kind,
                session_id,
                entity_id: row.get(2)?,
                start_offset_ns: start.map(from_i64).transpose().map_err(to_sql_error)?,
                end_offset_ns: end.map(from_i64).transpose().map_err(to_sql_error)?,
            };
            Ok(MeetingEvidence {
                citation,
                text: bounded_text(&row.get::<_, String>(3)?, 4_096),
            })
        })?;
        rows.collect::<Result<Vec<_>, _>>().map_err(Into::into)
    }

    pub(crate) fn set_person_summary_for_meeting(
        &self,
        session_id: MeetingSessionId,
        person_id: super::people_types::PersonId,
        summary: super::people_types::PersonSummary,
        cancelled: &std::sync::atomic::AtomicBool,
    ) -> Result<(), StoreError> {
        let connection = self.connection()?;
        transcript_retention::require_retained_transcript_in(&connection, session_id)?;
        if cancelled.load(std::sync::atomic::Ordering::Acquire) {
            return Err(StoreError::Conflict);
        }
        let written = connection.execute(
            "UPDATE persons
                SET summary = ?1, summary_generated_at_utc_ms = ?2, summary_model_id = ?3
              WHERE id = ?4 AND EXISTS (
                SELECT 1 FROM meeting_person_links
                 WHERE meeting_id = ?5 AND person_id = ?4 AND confidence = 'confirmed'
              )",
            params![
                summary.text,
                summary.generated_at_utc_ms,
                summary.model_id,
                person_id.uuid().to_string(),
                id(session_id)
            ],
        )?;
        if written == 0 {
            return Err(StoreError::Conflict);
        }
        Ok(())
    }

    pub(crate) fn artifact_evidence(
        &self,
        session_id: MeetingSessionId,
        max_bytes: usize,
        default_template: NotesTemplateChoice,
    ) -> Result<ArtifactEvidence, StoreError> {
        if max_bytes == 0 {
            return Err(StoreError::Invalid);
        }
        let connection = self.connection()?;
        // The user's own notes are read first and capped well below the total
        // budget, so a long note can never displace the transcript it steers.
        let notes = user_notes_row(&connection, session_id, default_template)?;
        let mut template = match notes.custom_template_id {
            Some(template_id) => NotesTemplate::Custom(
                custom_templates::custom_template_in(&connection, template_id)?
                    .ok_or(StoreError::Corrupt)?,
            ),
            None => NotesTemplate::BuiltIn(notes.template),
        };
        let raw_notes = bounded_str(&notes.body, max_bytes / 8);
        let raw_notes = if raw_notes.len() < notes.body.len() {
            raw_notes.rsplit_once('\n').map_or("", |(lines, _)| lines)
        } else {
            raw_notes
        };
        template.use_handwritten_outline(raw_notes);
        let user_notes = bounded_text(notes.body.trim(), max_bytes / 8);
        let mut used = user_notes.len();
        let mut transcript = Vec::new();
        for segment in effective_segments_for_session(&connection, session_id)? {
            if segment.removed {
                continue;
            }
            let text = segment.replacement_text.unwrap_or(segment.base.text);
            if text.trim().is_empty() || used >= max_bytes {
                if used >= max_bytes {
                    break;
                }
                continue;
            }
            let remaining = max_bytes.saturating_sub(used);
            let text = bounded_text(&text, remaining);
            used = used.saturating_add(text.len());
            transcript.push(MeetingEvidence {
                citation: MeetingCitation {
                    kind: CitationKind::Transcript,
                    session_id,
                    entity_id: id(segment.base.segment_id),
                    start_offset_ns: Some(segment.base.start_offset_ns),
                    end_offset_ns: Some(segment.base.end_offset_ns),
                },
                text,
            });
        }
        let mut manual_notes = Vec::new();
        if used < max_bytes {
            let mut notes = connection.prepare(
                "SELECT note_id, start_offset_ns, end_offset_ns, body
                 FROM meeting_notes WHERE session_id = ?1 ORDER BY updated_at_utc_ms",
            )?;
            let mut rows = notes.query(params![id(session_id)])?;
            while let Some(row) = rows.next()? {
                if used >= max_bytes {
                    break;
                }
                let body: String = row.get(3)?;
                if body.trim().is_empty() {
                    continue;
                }
                let text = bounded_text(&body, max_bytes.saturating_sub(used));
                used = used.saturating_add(text.len());
                let start: Option<i64> = row.get(1)?;
                let end: Option<i64> = row.get(2)?;
                manual_notes.push(MeetingEvidence {
                    citation: MeetingCitation {
                        kind: CitationKind::ManualNote,
                        session_id,
                        entity_id: row.get(0)?,
                        start_offset_ns: start.map(from_i64).transpose()?,
                        end_offset_ns: end.map(from_i64).transpose()?,
                    },
                    text,
                });
            }
        }
        let marks = conversation_review::export_bookmarks_in(&connection, session_id)?
            .into_iter()
            .map(|bookmark| NotesMark {
                kind: match bookmark.kind {
                    ConversationBookmarkKind::Decision => NotesMarkKind::Decision,
                    ConversationBookmarkKind::Todo => NotesMarkKind::ActionItem,
                    ConversationBookmarkKind::Question => NotesMarkKind::Question,
                    ConversationBookmarkKind::Mark => NotesMarkKind::KeyPoint,
                },
                at_offset_ns: bookmark.start_offset_ns,
                label: bookmark.label,
            })
            .collect();
        Ok(ArtifactEvidence {
            transcript,
            manual_notes,
            user_notes,
            marks,
            template,
        })
    }

    /// Every canonical speaker's display name for one meeting.
    ///
    /// The ledger pass needs the name twice: once in the pack, so the model
    /// can attribute a receipt to the person who said it, and once on the
    /// page its checks are run against, which otherwise labels everyone
    /// `Speaker 1a2b3c4d`. `review_snapshot` carries the same names and a
    /// whole meeting's transcript, notes and artifacts with them.
    pub(crate) fn speaker_display_names(
        &self,
        session_id: MeetingSessionId,
    ) -> Result<HashMap<SpeakerId, String>, StoreError> {
        let connection = self.connection()?;
        let canonical_ids = canonical_speaker_ids(&connection, session_id)?;
        speaker_display_names_in(&connection, session_id, &canonical_ids)
    }

    /// The diarized transcript reduced to what conversation metrics and
    /// trackers need. Removed segments are excluded because they are not part
    /// of the meeting any more.
    pub(crate) fn analytics_segments(
        &self,
        session_id: MeetingSessionId,
    ) -> Result<Vec<AnalyticsSegment>, StoreError> {
        let connection = self.connection()?;
        analytics_segments_in(&connection, session_id)
    }

    /// The transcript captured so far, from the newest revision whether or not
    /// it has finished. Transcription runs after capture stops and appends
    /// segments as it goes, so this is the rolling buffer a catch-up reads.
    pub(crate) fn pending_transcript_evidence(
        &self,
        session_id: MeetingSessionId,
        max_bytes: usize,
    ) -> Result<Vec<MeetingEvidence>, StoreError> {
        if max_bytes == 0 {
            return Err(StoreError::Invalid);
        }
        let connection = self.connection()?;
        let mut statement = connection.prepare(
            "SELECT s.segment_id, s.start_offset_ns, s.end_offset_ns,
                    COALESCE((SELECT e.replacement_text FROM meeting_segment_edits e
                              WHERE e.segment_id = s.segment_id
                              ORDER BY e.edit_sequence DESC LIMIT 1), s.base_text)
             FROM meeting_transcript_segments s
             WHERE s.transcript_revision_id = (
                     SELECT r.transcript_revision_id FROM meeting_transcript_revisions r
                     WHERE r.session_id = ?1 ORDER BY r.created_at_utc_ms DESC LIMIT 1)
               AND COALESCE((SELECT e.removed FROM meeting_segment_edits e
                             WHERE e.segment_id = s.segment_id
                             ORDER BY e.edit_sequence DESC LIMIT 1), 0) = 0
             ORDER BY s.start_offset_ns, s.ordinal",
        )?;
        let mut rows = statement.query(params![id(session_id)])?;
        let mut evidence = Vec::new();
        let mut used = 0_usize;
        while let Some(row) = rows.next()? {
            if used >= max_bytes {
                break;
            }
            let text: String = row.get(3)?;
            if text.trim().is_empty() {
                continue;
            }
            let text = bounded_text(&text, max_bytes - used);
            used = used.saturating_add(text.len());
            evidence.push(MeetingEvidence {
                citation: MeetingCitation {
                    kind: CitationKind::Transcript,
                    session_id,
                    entity_id: row.get(0)?,
                    start_offset_ns: Some(from_i64(row.get(1)?)?),
                    end_offset_ns: Some(from_i64(row.get(2)?)?),
                },
                text,
            });
        }
        Ok(evidence)
    }

    /// Replace the derived metrics for a meeting. This is a disposable cache
    /// over the transcript, so an overwrite never needs an operation receipt.
    pub(crate) fn store_conversation_metrics(
        &self,
        session_id: MeetingSessionId,
        input_revision: u64,
        metrics: &MeetingAnalytics,
    ) -> Result<(), StoreError> {
        let connection = self.connection()?;
        connection.execute(
            "INSERT INTO meeting_conversation_metrics (
                session_id, input_revision, metrics_json, computed_at_utc_ms
             ) SELECT ?1, ?2, ?3, ?4 FROM meeting_sessions
               WHERE id = ?1 AND transcript_purged_at_utc_ms IS NULL
             ON CONFLICT(session_id) DO UPDATE SET
                input_revision = excluded.input_revision,
                metrics_json = excluded.metrics_json,
                computed_at_utc_ms = excluded.computed_at_utc_ms",
            params![
                id(session_id),
                to_i64(input_revision)?,
                encode_json(metrics)?,
                utc_now_ms(),
            ],
        )?;
        Ok(())
    }

    /// When the metrics were last derived, so a caller can tell a cached read
    /// from a fresh one.
    pub(crate) fn conversation_metrics_computed_at(
        &self,
        session_id: MeetingSessionId,
    ) -> Result<Option<i64>, StoreError> {
        let connection = self.connection()?;
        connection
            .query_row(
                "SELECT computed_at_utc_ms FROM meeting_conversation_metrics WHERE session_id = ?1",
                params![id(session_id)],
                |row| row.get(0),
            )
            .optional()
            .map_err(Into::into)
    }

    pub(crate) fn user_notes(
        &self,
        session_id: MeetingSessionId,
        default_template: NotesTemplateChoice,
    ) -> Result<MeetingUserNotes, StoreError> {
        let connection = self.connection()?;
        user_notes_row(&connection, session_id, default_template)
    }

    /// Save the user's own notes layer. This deliberately bypasses the audited
    /// session-mutation path: notes autosave while a person types, and bumping
    /// the session revision on every keystroke burst would invalidate every
    /// other in-flight edit. Concurrency is guarded by the note revision alone.
    pub(crate) fn save_user_notes(
        &self,
        session_id: MeetingSessionId,
        body: &str,
        template: MeetingNotesTemplate,
        custom_template_id: Option<MeetingTemplateId>,
        expected_revision: u64,
    ) -> Result<MeetingUserNotes, StoreError> {
        let mut connection = self.connection()?;
        let transaction = connection.transaction()?;
        session_row(&transaction, session_id)?;
        if let Some(template_id) = custom_template_id {
            if !custom_templates::custom_template_exists_in(&transaction, template_id)? {
                return Err(StoreError::NotFound);
            }
        }
        let current: Option<i64> = transaction
            .query_row(
                "SELECT note_revision FROM meeting_user_notes WHERE session_id = ?1",
                params![id(session_id)],
                |row| row.get(0),
            )
            .optional()?;
        let current_revision = current.map(from_i64).transpose()?.unwrap_or(0);
        if current_revision != expected_revision {
            return Err(StoreError::Conflict);
        }
        let next_revision = current_revision.checked_add(1).ok_or(StoreError::Corrupt)?;
        let updated_at_utc_ms = utc_now_ms();
        transaction.execute(
            "INSERT INTO meeting_user_notes (
                session_id, body, template_id, note_revision, updated_at_utc_ms, custom_template_id
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6)
             ON CONFLICT(session_id) DO UPDATE SET
                body = excluded.body,
                template_id = excluded.template_id,
                custom_template_id = excluded.custom_template_id,
                note_revision = excluded.note_revision,
                updated_at_utc_ms = excluded.updated_at_utc_ms",
            params![
                id(session_id),
                body,
                template.artifact_template_id(),
                to_i64(next_revision)?,
                updated_at_utc_ms,
                custom_template_id.map(id),
            ],
        )?;
        transaction.commit()?;
        Ok(MeetingUserNotes {
            session_id,
            body: body.to_string(),
            template,
            custom_template_id,
            revision: next_revision,
            updated_at_utc_ms,
        })
    }

    pub(crate) fn action_item_states(
        &self,
        session_id: MeetingSessionId,
    ) -> Result<Vec<MeetingActionItemState>, StoreError> {
        let connection = self.connection()?;
        let mut statement = connection.prepare(
            "SELECT artifact_id, action_index, done FROM meeting_action_item_states
             WHERE session_id = ?1 ORDER BY artifact_id, action_index",
        )?;
        let rows = statement.query_map(params![id(session_id)], |row| {
            let action_index: i64 = row.get(1)?;
            Ok(MeetingActionItemState {
                artifact_id: MeetingArtifactId::from_uuid(
                    parse_uuid(&row.get::<_, String>(0)?).map_err(to_sql_error)?,
                ),
                action_index: u32::try_from(action_index)
                    .map_err(|_| to_sql_error(StoreError::Corrupt))?,
                done: row.get::<_, i64>(2)? != 0,
            })
        })?;
        rows.collect::<Result<Vec<_>, _>>().map_err(Into::into)
    }

    /// Tick or untick one extracted action item. The state belongs to the
    /// generated revision that produced the item, which is why the artifact id
    /// is part of the key: regenerated notes start from an unticked list.
    pub(crate) fn set_action_item_done(
        &self,
        session_id: MeetingSessionId,
        artifact_id: MeetingArtifactId,
        action_index: u32,
        done: bool,
    ) -> Result<(), StoreError> {
        let mut connection = self.connection()?;
        let transaction =
            connection.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let action_count: Option<i64> = transaction
            .query_row(
                "SELECT COALESCE(json_array_length(content_json, '$.action_items'), 0), artifact_id
                   FROM meeting_artifact_revisions
                  WHERE session_id = ?1 AND state IN ('current', 'out_of_date')
                    AND content_json IS NOT NULL
                  ORDER BY state = 'current' DESC, generated_at_utc_ms DESC, rowid DESC LIMIT 1",
                params![id(session_id)],
                |row| Ok((row.get::<_, String>(1)?, row.get::<_, i64>(0)?)),
            )
            .optional()?
            .filter(|(current, _)| *current == id(artifact_id))
            .map(|(_, count)| count);
        let action_count = action_count.ok_or(StoreError::StaleRevision)?;
        if i64::from(action_index) >= action_count {
            return Err(StoreError::Invalid);
        }
        transaction.execute(
            "INSERT INTO meeting_action_item_states (
                artifact_id, action_index, session_id, done, updated_at_utc_ms
             ) VALUES (?1, ?2, ?3, ?4, ?5)
             ON CONFLICT(artifact_id, action_index) DO UPDATE SET
                done = excluded.done,
                updated_at_utc_ms = excluded.updated_at_utc_ms",
            params![
                id(artifact_id),
                i64::from(action_index),
                id(session_id),
                i64::from(done),
                utc_now_ms(),
            ],
        )?;
        transaction.commit()?;
        Ok(())
    }

    pub(crate) fn unresolved_diarization_speaker(
        &self,
        session_id: MeetingSessionId,
        source_kind: SourceKind,
    ) -> Result<SpeakerId, StoreError> {
        let mut connection = self.connection()?;
        let transaction = connection.transaction()?;
        let speaker_id = source_speaker_for(&transaction, session_id, source_kind)?;
        transaction.commit()?;
        Ok(speaker_id)
    }

    /// The receipt for one rewrite of a meeting's notes.
    ///
    /// `engine` is the id of the generator that actually wrote the revision —
    /// `apple-intelligence` or `sona-relay` — and it is recorded here, beside
    /// the artifact it produced, because D14 makes that a question with two
    /// answers. A reader auditing what left their machine needs the engine
    /// named by the operation that ran, not inferred afterwards from a setting
    /// that may have changed since.
    ///
    /// A committed rewrite also closes the processing row as `Succeeded`, in
    /// the same transaction: the header used to keep describing whichever run
    /// came first, so a meeting whose notes had just been written still read
    /// "notes failed" from the pipeline's earlier shortfall.
    ///
    /// A title still at the manual default is read off the new notes in the
    /// same transaction, after the revision check: derived any earlier, its
    /// revision bump made the press that wrote the notes stale.
    pub(crate) fn record_artifact_regeneration(
        &self,
        operation_id: MeetingOperationId,
        requested_at_utc_ms: i64,
        expected_revision: u64,
        artifact: &MeetingArtifactRevision,
        engine: &str,
    ) -> Result<ArtifactRegeneration, StoreError> {
        if let Some(receipt) = self.operation_receipt(operation_id)? {
            return Ok(ArtifactRegeneration {
                receipt,
                first_notes: false,
            });
        }
        let session_id = artifact.session_id;
        let mutation = StoreMutation {
            operation_id,
            actor: OperationActor::User,
            requested_at_utc_ms,
            session_id,
            expected_revision,
            command: MeetingCommandKind::ArtifactsRegenerate,
        };
        let mut connection = self.connection()?;
        let transaction = connection.transaction()?;
        let current = session_row(&transaction, session_id)?;
        if current.revision != expected_revision {
            let receipt = rejected_receipt(
                mutation,
                current.phase,
                current.revision,
                MeetingReasonCode::StaleRevision,
            );
            insert_operation_receipt(&transaction, &receipt, requested_at_utc_ms)?;
            transaction.commit()?;
            return Ok(ArtifactRegeneration {
                receipt,
                first_notes: false,
            });
        }
        if !matches!(
            current.phase,
            MeetingPhase::ReviewReady | MeetingPhase::RecoveryRequired
        ) {
            return Err(StoreError::Conflict);
        }
        let first_notes: bool = transaction.query_row(
            "SELECT NOT EXISTS(
                 SELECT 1 FROM meeting_artifact_revisions
                  WHERE session_id = ?1 AND artifact_id != ?2 AND content_json IS NOT NULL)",
            params![id(session_id), id(artifact.artifact_id)],
            |row| row.get(0),
        )?;
        let receipt = committed_receipt(
            mutation,
            current.phase,
            current.phase,
            requested_at_utc_ms,
            current.revision,
            vec![id(artifact.artifact_id), engine.to_string()],
        );
        insert_operation_receipt(&transaction, &receipt, requested_at_utc_ms)?;
        transaction.execute(
            "UPDATE meeting_sessions SET processing_status = ?1 WHERE id = ?2",
            params![encode_json(&ProcessingStatus::Succeeded)?, id(session_id)],
        )?;
        if let Some(headline) = artifact
            .content
            .as_ref()
            .and_then(GeneratedMeetingArtifacts::headline)
        {
            derive_title_in(&transaction, session_id, headline)?;
        }
        transaction.commit()?;
        Ok(ArtifactRegeneration {
            receipt,
            first_notes,
        })
    }

    pub fn reserve_deletion(
        &self,
        operation_id: MeetingOperationId,
        requested_at_utc_ms: i64,
        session_id: MeetingSessionId,
        expected_revision: u64,
        cause: DeletionCause,
    ) -> Result<(OperationReceipt, MeetingDeletionJobId), StoreError> {
        let _privacy = self.share_privacy_fence()?;
        if let Some(receipt) = self.operation_receipt(operation_id)? {
            let job_id = receipt
                .effect_ids
                .first()
                .and_then(|value| parse_uuid(value).ok())
                .map(MeetingDeletionJobId::from_uuid)
                .ok_or(StoreError::Corrupt)?;
            if let Some(session) = receipt.session_id {
                self.clear_moment_previews(session)?;
            }
            return Ok((receipt, job_id));
        }
        let mutation = StoreMutation {
            operation_id,
            actor: OperationActor::User,
            requested_at_utc_ms,
            session_id,
            expected_revision,
            command: MeetingCommandKind::Delete,
        };
        let mut connection = self.connection()?;
        let transaction = connection.transaction()?;
        let current = session_row(&transaction, session_id)?;
        if current.phase == MeetingPhase::Deleting {
            return Err(StoreError::Conflict);
        }
        if expected_revision != current.revision {
            let receipt = rejected_receipt(
                mutation,
                current.phase,
                current.revision,
                MeetingReasonCode::StaleRevision,
            );
            insert_operation_receipt(&transaction, &receipt, utc_now_ms())?;
            transaction.commit()?;
            return Ok((receipt, MeetingDeletionJobId::new()));
        }
        let next_revision = current.revision.checked_add(1).ok_or(StoreError::Corrupt)?;
        let job_id = MeetingDeletionJobId::new();
        let now = utc_now_ms();
        let live_relative_path = session_id.uuid().to_string();
        let trash_relative_path = format!(".trash/{}", job_id.uuid());
        // What an undo would have to put back, captured here rather than in
        // `finish_deletion`: the phase this row is about to leave is one the
        // bundle accepts, and `deleting` is not. A meeting whose bundle cannot be
        // built is deleted the way this app always deleted — rows, then
        // directory, then a receipt with nothing to restore from — because
        // deleting must not fail over an undo that could not be prepared.
        //
        // A discard is the one deletion that is final on purpose: "Stop and
        // discard" throws a recording away, and a trash entry would keep a copy
        // of what the person asked to be rid of.
        let restore_bundle_json = if cause == DeletionCause::Discard {
            None
        } else {
            match export_cloud_meeting_bundle_in(&transaction, session_id).and_then(|bundle| {
                bundle.validate()?;
                let bookmarks = conversation_review::export_bookmarks_in(&transaction, session_id)?;
                let calendar_event = trashed_calendar_event_in(&transaction, session_id)?;
                encode_json(&LocalMeetingRestoreV2 {
                    format_version: 2,
                    meeting: bundle,
                    bookmarks,
                    audio_purged_at_utc_ms: current.audio_purged_at_utc_ms,
                    calendar_event,
                })
            }) {
                Ok(bundle_json) => Some(bundle_json),
                Err(error) => {
                    log::info!(
                        "Meeting {session_id:?} is being deleted without an undo: no restorable bundle ({error:?})"
                    );
                    None
                }
            }
        };
        // Where it is filed goes with it into the trash, so a restore files it
        // again. Read now: deleting the row takes the memberships with it.
        if restore_bundle_json.is_some() {
            folders::remember_trashed_memberships_in(&transaction, &id(job_id), &id(session_id))?;
        }
        transaction.execute(
            "UPDATE meeting_sessions SET phase = 'deleting', revision = ?1 WHERE id = ?2",
            params![to_i64(next_revision)?, id(session_id)],
        )?;
        transaction.execute(
            "INSERT INTO meeting_deletion_jobs (
                job_id, session_id, cause, live_relative_path, trash_relative_path, state,
                created_at_utc_ms, updated_at_utc_ms, restore_bundle_json
             ) VALUES (?1, ?2, ?3, ?4, ?5, 'reserved', ?6, ?6, ?7)",
            params![
                id(job_id),
                id(session_id),
                encode_json(&cause)?,
                live_relative_path,
                trash_relative_path,
                now,
                restore_bundle_json,
            ],
        )?;
        append_event(
            &transaction,
            session_id,
            next_revision,
            current.phase,
            MeetingPhase::Deleting,
            "deletion_reserved",
            None,
        )?;
        let receipt = committed_receipt(
            mutation,
            current.phase,
            MeetingPhase::Deleting,
            now,
            next_revision,
            vec![id(job_id)],
        );
        insert_operation_receipt(&transaction, &receipt, now)?;
        self.revoke_audio_read_pages();
        transaction.commit()?;
        drop(connection);
        self.clear_moment_previews(session_id)?;
        Ok((receipt, job_id))
    }

    /// Finish one reserved deletion: the rows go, the audio moves to `.trash/`,
    /// and the receipt records what it would take to put both back.
    ///
    /// The directory is deliberately *not* removed here any more. A deletion is
    /// undoable for thirty days, so the job stops at the trash and
    /// [`MeetingStore::purge_expired_trash`] is what finally removes it.
    /// The bundle an undo needs was captured when the deletion was reserved; it
    /// moves to the receipt in the same transaction that deletes the rows, so a
    /// launch that dies between them cannot leave a trashed directory nothing
    /// can restore.
    ///
    /// A deletion with no bundle behind it — a meeting in a phase the bundle
    /// refuses, or a job reserved by an older build — is completed the way this
    /// app always completed one: rows, then directory, then a receipt with
    /// nothing to restore from.
    pub fn finish_deletion(&self, job_id: MeetingDeletionJobId) -> Result<Option<u64>, StoreError> {
        let job = match self.deletion_job(job_id) {
            Ok(job) => job,
            Err(StoreError::NotFound) => {
                if self.deletion_receipt_exists(job_id)? {
                    return Ok(None);
                }
                return Err(StoreError::NotFound);
            }
            Err(error) => return Err(error),
        };
        // The rows and the receipt commit together, so a job row that outlived
        // its own receipt is a launch that died in between: the deletion is
        // already done and only the job row is left to clear.
        if self.deletion_receipt_exists(job_id)? {
            self.delete_deletion_job(job_id)?;
            return Ok(None);
        }
        let live = validated_relative(&self.root, &job.live_relative_path)?;
        let trash = validated_relative(&self.root, &job.trash_relative_path)?;
        if live.exists() {
            self.clear_moment_previews(MeetingSessionId::from_uuid(parse_uuid(&job.session_id)?))?;
            if let Some(parent) = trash.parent() {
                ensure_private_directory(parent)?;
            }
            fs::rename(&live, &trash)?;
            self.update_deletion_job_state(job_id, "trashed")?;
        }
        let restorable = job.restore_bundle_json;
        let people_revision = {
            let mut connection = self.connection()?;
            let transaction =
                connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let affected_people: bool = transaction.query_row(
                "SELECT EXISTS(
                    SELECT 1 FROM meeting_person_links WHERE meeting_id = ?1
                 )",
                [&job.session_id],
                |row| row.get(0),
            )?;
            let session_id = MeetingSessionId::from_uuid(parse_uuid(&job.session_id)?);
            let voice_change =
                voice_identity::purge_session_voice_evidence_in(&transaction, session_id)?;
            transaction.execute(
                "DELETE FROM meeting_sessions WHERE id = ?1",
                params![job.session_id],
            )?;
            let people_revision = if affected_people || voice_change.people_changed() {
                Some(people::bump_people_revision_in(&transaction)?)
            } else {
                None
            };
            transaction.execute(
                "INSERT OR REPLACE INTO meeting_deletion_receipts (
                    job_id, cause, completed_at_utc_ms, trash_relative_path, restore_bundle_json
                 ) VALUES (?1, ?2, ?3, ?4, ?5)",
                params![
                    id(job_id),
                    job.cause_json,
                    utc_now_ms(),
                    restorable
                        .is_some()
                        .then_some(job.trash_relative_path.as_str()),
                    restorable.as_deref(),
                ],
            )?;
            if restorable.is_none() {
                folders::forget_trashed_memberships_in(&transaction, &id(job_id))?;
            }
            transaction.commit()?;
            people_revision
        };
        if restorable.is_none() && trash.exists() {
            fs::remove_dir_all(&trash)?;
        }
        self.delete_deletion_job(job_id)?;
        Ok(people_revision)
    }

    fn deletion_receipt_exists(&self, job_id: MeetingDeletionJobId) -> Result<bool, StoreError> {
        let connection = self.connection()?;
        Ok(connection
            .query_row(
                "SELECT 1 FROM meeting_deletion_receipts WHERE job_id = ?1",
                params![id(job_id)],
                |row| row.get::<_, i64>(0),
            )
            .optional()?
            .is_some())
    }

    fn delete_deletion_job(&self, job_id: MeetingDeletionJobId) -> Result<(), StoreError> {
        let connection = self.connection()?;
        connection.execute(
            "DELETE FROM meeting_deletion_jobs WHERE job_id = ?1",
            params![id(job_id)],
        )?;
        Ok(())
    }

    /// The meetings a person could still get back, newest deletion first.
    ///
    /// Only receipts that carry both halves of an undo are listed. A receipt
    /// from a build before the bin existed, one whose bundle could not be built,
    /// and one the sweep has already purged all say the same thing here: that
    /// deletion is final, so it is not offered.
    pub fn meeting_trash(&self, now_utc_ms: i64) -> Result<Vec<MeetingTrashEntry>, StoreError> {
        let connection = self.connection()?;
        let mut statement = connection.prepare(
            "SELECT job_id, completed_at_utc_ms,
                    COALESCE(json_extract(restore_bundle_json, '$.meeting.session.title'),
                             json_extract(restore_bundle_json, '$.session.title')) AS title,
                    cause
               FROM meeting_deletion_receipts
              WHERE restore_bundle_json IS NOT NULL AND trash_relative_path IS NOT NULL
              ORDER BY completed_at_utc_ms DESC, job_id DESC",
        )?;
        let entries = statement
            .query_map([], |row| {
                let job_id: String = row.get(0)?;
                let deleted_at_utc_ms: i64 = row.get(1)?;
                let cause: String = row.get(3)?;
                Ok(MeetingTrashEntry {
                    job_id: MeetingDeletionJobId::from_uuid(
                        parse_uuid(&job_id).map_err(to_sql_error)?,
                    ),
                    title: row.get::<_, Option<String>>(2)?.unwrap_or_default(),
                    deleted_at_utc_ms,
                    expires_at_utc_ms: trash_expires_at(&cause, deleted_at_utc_ms)
                        .map_err(to_sql_error)?,
                })
            })?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(entries
            .into_iter()
            .filter(|entry| {
                entry
                    .expires_at_utc_ms
                    .is_none_or(|expires| expires > now_utc_ms)
            })
            .collect())
    }

    /// Put one trashed meeting back: its audio directory, then its rows.
    ///
    /// The bundle is imported through the same path a meeting arriving from
    /// another Mac takes, which restores everything the database knew except the
    /// durable record index — the per-record offsets into the audio files, which
    /// the bundle deliberately does not carry. [`Self::repair_session_tracks`]
    /// rebuilds exactly that by reading the files back, which is the same work
    /// startup does for a meeting a crash left mid-capture.
    ///
    /// Refuses with `NotFound` once the sweep has purged the entry: after that
    /// there is nothing on disk to move back, and a row restored without its
    /// audio would be a meeting that cannot be played or reprocessed.
    pub fn restore_trashed_meeting(
        &self,
        job_id: MeetingDeletionJobId,
        now_utc_ms: i64,
    ) -> Result<MeetingSessionId, StoreError> {
        let _privacy = self.share_privacy_fence()?;
        let (trash_relative_path, bundle_json, deleted_at_utc_ms, cause) = self
            .connection()?
            .query_row(
                "SELECT trash_relative_path, restore_bundle_json, completed_at_utc_ms, cause
                   FROM meeting_deletion_receipts WHERE job_id = ?1",
                params![id(job_id)],
                |row| {
                    Ok((
                        row.get::<_, Option<String>>(0)?,
                        row.get::<_, Option<String>>(1)?,
                        row.get::<_, i64>(2)?,
                        row.get::<_, String>(3)?,
                    ))
                },
            )
            .optional()?
            .ok_or(StoreError::NotFound)?;
        let (Some(trash_relative_path), Some(bundle_json)) = (trash_relative_path, bundle_json)
        else {
            return Err(StoreError::NotFound);
        };
        if trash_expires_at(&cause, deleted_at_utc_ms)?.is_some_and(|expires| expires <= now_utc_ms)
        {
            return Err(StoreError::NotFound);
        }
        let (bundle, bookmarks, audio_purged_at_utc_ms, calendar_event) =
            match decode_json::<LocalMeetingRestore>(&bundle_json)? {
                LocalMeetingRestore::V2(restore) if restore.format_version == 2 => (
                    restore.meeting,
                    restore.bookmarks,
                    restore.audio_purged_at_utc_ms,
                    restore.calendar_event,
                ),
                LocalMeetingRestore::V2(_) => return Err(StoreError::Invalid),
                LocalMeetingRestore::Legacy(bundle) => (bundle, Vec::new(), None, None),
            };
        let session_id = bundle.session.session_id;
        {
            // Freeze deletion before moving files. A request already on the wire must
            // finish first so its acknowledged remote revision remains our upload base.
            let mut connection = self.connection()?;
            let transaction = connection.transaction()?;
            let claimed: bool = transaction.query_row(
                "SELECT EXISTS(SELECT 1 FROM meeting_cloud_outbox
                 WHERE source_session_id = ?1 AND kind IN ('object', 'tombstone') AND state = 'claimed')",
                params![id(session_id)], |row| row.get(0),
            )?;
            if claimed {
                return Err(StoreError::Conflict);
            }
            transaction.execute(
                "UPDATE meeting_cloud_outbox SET state = 'cancelled', claim_token = NULL,
                    claimed_at_utc_ms = NULL, updated_at_utc_ms = ?2
                 WHERE source_session_id = ?1 AND kind IN ('object', 'tombstone')
                    AND state IN ('pending', 'terminal')",
                params![id(session_id), now_utc_ms],
            )?;
            transaction.commit()?;
        }
        let trash = validated_relative(&self.root, &trash_relative_path)?;
        let live = validated_relative(&self.root, &session_id.uuid().to_string())?;
        if trash.exists() && !live.exists() {
            fs::rename(&trash, &live)?;
        }
        self.import_cloud_meeting_bundle(&bundle)?;
        if let Some(event) = &calendar_event {
            self.connection()?.execute(
                "INSERT INTO meeting_calendar_facts(session_id, event_key, event_json, found_under_way)
                 VALUES (?1, ?2, ?3, ?4)
                 ON CONFLICT(session_id) DO NOTHING",
                params![
                    id(session_id),
                    event.event_key,
                    event.event.to_string(),
                    event.found_under_way
                ],
            )?;
        }
        if let Some(purged_at) = audio_purged_at_utc_ms {
            let connection = self.connection()?;
            self.revoke_audio_read_pages();
            connection.execute(
                "UPDATE meeting_sessions SET audio_purged_at_utc_ms = ?2, audio_purge_pending = 1
                 WHERE id = ?1",
                params![id(session_id), purged_at],
            )?;
        }
        // The audio index is the one thing the bundle does not carry.
        self.repair_session_tracks(session_id)?;
        self.repair_session_snapshots(session_id)?;
        let mut connection = self.connection()?;
        let transaction = connection.transaction()?;
        transaction.execute(
            "DELETE FROM meeting_cloud_outbox WHERE source_session_id = ?1
             AND kind = 'tombstone' AND state = 'cancelled'",
            params![id(session_id)],
        )?;
        // The worker accepts a new revision whose base is the tombstone revision.
        // Keep that base, but clear the local deletion and acknowledgement so sync
        // republishes the restored content under the same object identifiers.
        transaction.execute(
            "UPDATE meeting_cloud_heads SET tombstone = 0, acknowledged_revision_id = NULL,
                updated_at_utc_ms = ?2 WHERE source_session_id = ?1",
            params![id(session_id), now_utc_ms],
        )?;
        let current = session_row(&transaction, session_id)?;
        let revision = current.revision.checked_add(1).ok_or(StoreError::Corrupt)?;
        transaction.execute(
            "UPDATE meeting_sessions SET revision = ?2 WHERE id = ?1",
            params![id(session_id), to_i64(revision)?],
        )?;
        append_event(
            &transaction,
            session_id,
            revision,
            current.phase,
            current.phase,
            "restored",
            None,
        )?;
        conversation_review::import_bookmarks_in(&transaction, session_id, &bookmarks)?;
        folders::restore_trashed_memberships_in(&transaction, &id(job_id), &id(session_id))?;
        transaction.execute(
            "UPDATE meeting_deletion_receipts
                SET trash_relative_path = NULL, restore_bundle_json = NULL
              WHERE job_id = ?1",
            params![id(job_id)],
        )?;
        transaction.commit()?;
        Ok(session_id)
    }

    /// Drop every trashed meeting past its thirty days, and forget what it
    /// would have taken to restore it. One a retention setting removed is
    /// passed over: it stays until someone restores or deletes it.
    ///
    /// The receipt row itself stays: it is the record that this meeting was
    /// deleted and when, and that record has no expiry. What expires is the
    /// undo — the directory on disk and the bundle beside it.
    ///
    /// Returns how many entries it purged, so the sweep that calls it can say so
    /// in one line.
    pub fn purge_expired_trash(&self, now_utc_ms: i64) -> Result<usize, StoreError> {
        let connection = self.connection()?;
        let mut statement = connection.prepare(
            "SELECT job_id, trash_relative_path FROM meeting_deletion_receipts
              WHERE trash_relative_path IS NOT NULL AND completed_at_utc_ms <= ?1
                AND cause != ?2",
        )?;
        let expired = statement
            .query_map(
                params![
                    now_utc_ms.saturating_sub(TRASH_RETENTION_MS),
                    encode_json(&DeletionCause::Retention)?
                ],
                |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
            )?
            .collect::<Result<Vec<_>, _>>()?;
        drop(statement);
        for (job_id, trash_relative_path) in &expired {
            let trash = validated_relative(&self.root, trash_relative_path)?;
            if trash.exists() {
                fs::remove_dir_all(&trash)?;
            }
            connection.execute(
                "UPDATE meeting_deletion_receipts
                    SET trash_relative_path = NULL, restore_bundle_json = NULL
                  WHERE job_id = ?1",
                params![job_id],
            )?;
            folders::forget_trashed_memberships_in(&connection, job_id)?;
        }
        Ok(expired.len())
    }

    /// Delete one trashed meeting for good, before its thirty days are up.
    ///
    /// What the sweep does to an expired entry, for one entry now: the
    /// directory goes, the undo is forgotten, and the receipt stays as the
    /// record that the meeting was deleted and when. `NotFound` when there is
    /// nothing left to delete — already restored, purged, or never undoable.
    pub fn delete_trashed_meeting(&self, job_id: MeetingDeletionJobId) -> Result<(), StoreError> {
        let connection = self.connection()?;
        let trash_relative_path: Option<String> = connection
            .query_row(
                "SELECT trash_relative_path FROM meeting_deletion_receipts WHERE job_id = ?1",
                params![id(job_id)],
                |row| row.get(0),
            )
            .optional()?
            .flatten();
        let Some(trash_relative_path) = trash_relative_path else {
            return Err(StoreError::NotFound);
        };
        let trash = validated_relative(&self.root, &trash_relative_path)?;
        if trash.exists() {
            fs::remove_dir_all(&trash)?;
        }
        connection.execute(
            "UPDATE meeting_deletion_receipts
                SET trash_relative_path = NULL, restore_bundle_json = NULL
              WHERE job_id = ?1",
            params![id(job_id)],
        )?;
        folders::forget_trashed_memberships_in(&connection, &id(job_id))?;
        Ok(())
    }

    pub fn resume_deletions(&self) -> Result<(), StoreError> {
        let connection = self.connection()?;
        let mut statement = connection
            .prepare("SELECT job_id FROM meeting_deletion_jobs ORDER BY created_at_utc_ms")?;
        let job_ids = statement
            .query_map([], |row| row.get::<_, String>(0))?
            .collect::<Result<Vec<_>, _>>()?;
        drop(statement);
        drop(connection);
        for job_id in job_ids {
            self.finish_deletion(MeetingDeletionJobId::from_uuid(parse_uuid(&job_id)?))?;
        }
        Ok(())
    }

    /// Reconcile every meeting a previous launch left mid-flight, so that no
    /// row can advertise processing that no job is doing.
    ///
    /// Four shapes need it. A live phase means the launch ended mid-capture
    /// or mid-processing: the phase moves to `recovery_required` and the
    /// processing status becomes terminal in the same transaction, because a
    /// phase that parks the meeting for a human while the status still reads
    /// `pending` is the state that showed "Processing" forever. The one
    /// exception is a meeting left in `processing` whose notes were already
    /// written for its current transcript: its run had finished everything
    /// but the move to review, so this pass finishes that move instead of
    /// asking for a recovery that would write the notes again. A row already
    /// parked in `recovery_required` with a non-terminal status is the same
    /// state left by launches that flipped the phase alone; it is healed
    /// without touching the phase, the revision, or the event log, since
    /// nothing about the meeting changed — only what was always true about it
    /// is now written down. A row still sitting at its start gate is the
    /// third, and it is discarded outright, and so is the fourth: an import
    /// still at `starting`, which the launch cut off partway through its file.
    /// Terminal statuses are fixpoints, and a discarded row is gone, so a
    /// second pass in the same launch changes nothing.
    pub fn recover_interrupted(&self) -> Result<InterruptedRecovery, StoreError> {
        self.resume_deletions()?;
        let discarded = self.discard_abandoned_preflights()?;
        let abandoned_imports = self.discard_unfinished_imports()?;
        let status_resolved = self.resolve_abandoned_recovery_status()?;
        let connection = self.connection()?;
        let mut statement = connection.prepare(
            "SELECT id FROM meeting_sessions WHERE phase IN (
                'starting', 'capturing_recording', 'capturing_pausing', 'capturing_paused',
                'capturing_resuming', 'stopping', 'processing'
             )",
        )?;
        let ids = statement
            .query_map([], |row| row.get::<_, String>(0))?
            .collect::<Result<Vec<_>, _>>()?;
        drop(statement);
        drop(connection);
        let interrupted = encode_json(&ProcessingStatus::Failed {
            reason: ProcessingFailure::Interrupted,
            cause: None,
        })?;
        let mut recovered = Vec::new();
        let mut finished = Vec::new();
        for value in ids {
            let session_id = MeetingSessionId::from_uuid(parse_uuid(&value)?);
            self.repair_session_tracks(session_id)?;
            if self.finish_saved_run(session_id)? {
                finished.push(session_id);
                continue;
            }
            let mut connection = self.connection()?;
            let transaction = connection.transaction()?;
            let current = session_row(&transaction, session_id)?;
            let next_revision = current.revision.checked_add(1).ok_or(StoreError::Corrupt)?;
            transaction.execute(
                "UPDATE meeting_sessions
                 SET phase = 'recovery_required', revision = ?1, recovered_at_utc_ms = ?2,
                     processing_status = ?3
                 WHERE id = ?4",
                params![
                    to_i64(next_revision)?,
                    utc_now_ms(),
                    interrupted,
                    id(session_id)
                ],
            )?;
            // The phase the launch died in is the only surviving discriminator
            // between a meeting whose audio was still being written and one
            // that was already past the stop, and it is gone the moment this
            // transaction commits. The event ledger is where it keeps.
            append_event_with_details(
                &transaction,
                session_id,
                next_revision,
                current.phase,
                MeetingPhase::RecoveryRequired,
                "recovery_required",
                None,
                &recovery_details(current.phase),
            )?;
            transaction.commit()?;
            recovered.push(RecoveredMeeting {
                session_id,
                prior_phase: current.phase,
            });
        }
        Ok(InterruptedRecovery {
            recovered,
            status_resolved,
            discarded,
            abandoned_imports,
            finished,
        })
    }

    /// Move a meeting the last launch left in `processing` on to review when
    /// its notes for its current transcript are already written, and say
    /// whether it did. The status is written before the phase, so a launch
    /// that ends between the two leaves a row the next pass finishes the
    /// same way.
    fn finish_saved_run(&self, session_id: MeetingSessionId) -> Result<bool, StoreError> {
        let revision = {
            let connection = self.connection()?;
            let current = session_row(&connection, session_id)?;
            if current.phase != MeetingPhase::Processing
                || !has_notes_for_current_transcript(&connection, session_id)?
            {
                return Ok(false);
            }
            current.revision
        };
        self.set_processing_status(session_id, ProcessingStatus::Succeeded)?;
        self.transition(StoreTransition {
            operation_id: None,
            actor: OperationActor::System,
            command: MeetingCommandKind::Stop,
            requested_at_utc_ms: utc_now_ms(),
            session_id,
            expected_revision: revision,
            allowed_from: &[MeetingPhase::Processing],
            next_phase: MeetingPhase::ReviewReady,
            event_kind: "processing_finished",
            reason_codes: Vec::new(),
        })?;
        Ok(true)
    }

    /// Meetings still parked at their start gate, deleted outright. Returned
    /// so the caller can tell the windows those rows are gone.
    ///
    /// A preflight row is the draft the gate writes before anyone consents to
    /// recording: no consent, no run plan, no track, no audio, and a title
    /// nobody typed. Leaving the gate deletes it, which is why it is the one
    /// phase with a cancel and no stop. It outlives its gate only when the
    /// launch ends while the gate is still open, and then it is a row in the
    /// history of meetings that never happened — born `pending`, so both the
    /// Processing filter and the row chip read it as work in flight, forever.
    /// This is the cancel the closing window never sent, so it deletes the
    /// row the same way [`Self::cancel_preflight`] does. Nothing is lost that
    /// pressing Start does not rebuild, and a row the person can still return
    /// to is one whose gate is open in this launch, which no startup pass can
    /// be looking at.
    fn discard_abandoned_preflights(&self) -> Result<Vec<MeetingSessionId>, StoreError> {
        let connection = self.connection()?;
        let mut statement =
            connection.prepare("SELECT id FROM meeting_sessions WHERE phase = 'preflight'")?;
        let ids = statement
            .query_map([], |row| row.get::<_, String>(0))?
            .collect::<Result<Vec<_>, _>>()?
            .into_iter()
            .map(|value| parse_uuid(&value).map(MeetingSessionId::from_uuid))
            .collect::<Result<Vec<_>, _>>()?;
        drop(statement);
        if ids.is_empty() {
            return Ok(ids);
        }
        connection.execute("DELETE FROM meeting_sessions WHERE phase = 'preflight'", [])?;
        Ok(ids)
    }

    /// Imports a previous launch left at `starting`, deleted with their files
    /// the way a failed import deletes itself. An import holds `starting`
    /// only while it reads its file, so one still there was cut off partway:
    /// recovering it would offer a meeting missing its end, and a phone
    /// recording would come back twice once the phone, which never heard this
    /// one land, sends it again.
    fn discard_unfinished_imports(&self) -> Result<Vec<MeetingSessionId>, StoreError> {
        let connection = self.connection()?;
        let mut statement = connection.prepare(
            "SELECT id, revision FROM meeting_sessions WHERE phase = 'starting' AND origin_kind = ?1",
        )?;
        let rows = statement
            .query_map(params![encode_json(&MeetingOrigin::Import)?], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
            })?
            .collect::<Result<Vec<_>, _>>()?;
        drop(statement);
        drop(connection);
        let mut discarded = Vec::with_capacity(rows.len());
        for (value, revision) in rows {
            let session_id = MeetingSessionId::from_uuid(parse_uuid(&value)?);
            let (_, job_id) = self.reserve_deletion(
                MeetingOperationId::new(),
                utc_now_ms(),
                session_id,
                from_i64(revision)?,
                DeletionCause::Discard,
            )?;
            self.finish_deletion(job_id)?;
            discarded.push(session_id);
        }
        Ok(discarded)
    }

    /// Meetings parked in `recovery_required` whose processing status never
    /// reached a terminal value, healed in one statement. Returned so the
    /// caller can tell the windows their rows changed.
    fn resolve_abandoned_recovery_status(&self) -> Result<Vec<MeetingSessionId>, StoreError> {
        const ABANDONED: &str = "phase = 'recovery_required'
             AND json_extract(processing_status, '$.kind') IN ('pending', 'running')";
        let connection = self.connection()?;
        let mut statement = connection.prepare(&format!(
            "SELECT id FROM meeting_sessions WHERE {ABANDONED}"
        ))?;
        let ids = statement
            .query_map([], |row| row.get::<_, String>(0))?
            .collect::<Result<Vec<_>, _>>()?
            .into_iter()
            .map(|value| parse_uuid(&value).map(MeetingSessionId::from_uuid))
            .collect::<Result<Vec<_>, _>>()?;
        drop(statement);
        if ids.is_empty() {
            return Ok(ids);
        }
        connection.execute(
            &format!("UPDATE meeting_sessions SET processing_status = ?1 WHERE {ABANDONED}"),
            params![encode_json(&ProcessingStatus::Failed {
                reason: ProcessingFailure::Interrupted,
                cause: None,
            })?],
        )?;
        Ok(ids)
    }

    /// True when a track of this meeting has lost its records on disk. The
    /// repair pass writes a `MissingRecord` gap for exactly that, and it is
    /// the one shape automatic reprocessing must leave alone: a transcript
    /// rebuilt from the tracks that survived would quietly replace the
    /// meeting with a fraction of itself, which is a decision for the person
    /// who was in the room.
    pub fn has_missing_record_gap(&self, session_id: MeetingSessionId) -> Result<bool, StoreError> {
        let connection = self.connection()?;
        let count: i64 = connection.query_row(
            "SELECT COUNT(*)
               FROM meeting_source_gaps g
               JOIN meeting_source_tracks t ON t.track_id = g.track_id
              WHERE t.session_id = ?1 AND g.reason = ?2",
            params![
                id(session_id),
                encode_json(&SourceGapReason::MissingRecord)?
            ],
            |row| row.get(0),
        )?;
        Ok(count > 0)
    }

    fn edit_session<F>(
        &self,
        mutation: StoreMutation,
        event_kind: &str,
        edit: F,
    ) -> Result<OperationReceipt, StoreError>
    where
        F: FnOnce(&Transaction<'_>) -> Result<(), StoreError>,
    {
        if let Some(receipt) = self.operation_receipt(mutation.operation_id)? {
            return Ok(receipt);
        }
        let mut connection = self.connection()?;
        let transaction = connection.transaction()?;
        let current = session_row(&transaction, mutation.session_id)?;
        if let Some(receipt) = validate_mutation(
            &transaction,
            mutation,
            &current,
            &[
                MeetingPhase::CapturingRecording,
                MeetingPhase::CapturingPaused,
                MeetingPhase::Processing,
                MeetingPhase::ReviewReady,
                MeetingPhase::RecoveryRequired,
            ],
        )? {
            transaction.commit()?;
            return Ok(receipt);
        }
        edit(&transaction)?;
        let next_revision = current.revision.checked_add(1).ok_or(StoreError::Corrupt)?;
        let now = utc_now_ms();
        transaction.execute(
            "UPDATE meeting_sessions SET revision = ?1 WHERE id = ?2",
            params![to_i64(next_revision)?, id(mutation.session_id)],
        )?;
        append_event(
            &transaction,
            mutation.session_id,
            next_revision,
            current.phase,
            current.phase,
            event_kind,
            None,
        )?;
        let receipt = committed_receipt(
            mutation,
            current.phase,
            current.phase,
            now,
            next_revision,
            Vec::new(),
        );
        insert_operation_receipt(&transaction, &receipt, now)?;
        transaction.commit()?;
        Ok(receipt)
    }

    #[track_caller]
    pub(crate) fn connection(&self) -> Result<MutexGuard<'_, Connection>, StoreError> {
        assert_history_free();
        self.connection.lock().map_err(|_| StoreError::Unavailable)
    }

    #[track_caller]
    fn reader(&self) -> Result<MutexGuard<'_, Connection>, StoreError> {
        assert_history_free();
        self.reader.lock().map_err(|_| StoreError::Unavailable)
    }

    pub(crate) fn with_planning_snapshot<T>(
        &self,
        read: impl FnOnce(&Connection) -> Result<T, StoreError>,
    ) -> Result<T, StoreError> {
        let mut connection = self.connection()?;
        let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let result = read(&transaction)?;
        transaction.commit()?;
        Ok(result)
    }

    /// Pins the meeting read before history, in writer lock order. The
    /// caller pins history and releases the fence before doing projection
    /// work; the WAL read remains pinned after the writer is released.
    pub(crate) fn with_planning_read_snapshot<T>(
        &self,
        read: impl FnOnce(&Connection, PlanningReadFence<'_>) -> Result<T, StoreError>,
    ) -> Result<T, StoreError> {
        let mut reader = self.reader()?;
        let fence = PlanningReadFence::acquire(self.connection()?)?;
        let snapshot = pin_planning_read(&mut reader)?;
        let value = read(&snapshot, fence)?;
        snapshot.commit()?;
        Ok(value)
    }

    fn ensure_session_directory(
        &self,
        session_id: MeetingSessionId,
    ) -> Result<PathBuf, StoreError> {
        let path = validated_relative(&self.root, &session_id.uuid().to_string())?;
        ensure_private_directory(&path)?;
        Ok(path)
    }

    /// Streams independently authenticated durable records in sequence order,
    /// starting after `after_sequence` — `None` for the whole track.
    /// The metadata lookup releases the database mutex before decryption and
    /// callback work, so callers can checkpoint transcript batches without
    /// retaining a meeting-sized PCM buffer.
    ///
    /// A mark is what lets the provisional pass over a running capture read
    /// only the records that arrived since its last one. Records are committed
    /// after their bytes are synced, so a committed record is always readable
    /// here even while the writer is still appending to the same file.
    pub(crate) fn visit_durable_track_records<F>(
        &self,
        session_id: MeetingSessionId,
        track_id: SourceTrackId,
        after_sequence: Option<u64>,
        mut visitor: F,
    ) -> Result<(), StoreError>
    where
        F: FnMut(DurableTrackRecord) -> Result<(), StoreError>,
    {
        {
            let connection = self.connection()?;
            audio_retention::require_retained_audio_in(&connection, session_id)?;
            let owner: String = connection.query_row(
                "SELECT session_id FROM meeting_source_tracks WHERE track_id = ?1",
                params![id(track_id)],
                |row| row.get(0),
            )?;
            if parse_uuid(&owner)? != session_id.uuid() {
                return Err(StoreError::Invalid);
            }
        }
        let files = self.track_files(session_id, track_id);
        let key = self.track_key(session_id, track_id)?;
        let mut file = File::open(&files.records)?;
        let mut after_sequence = after_sequence.map(to_i64).transpose()?.unwrap_or(-1);
        let track_id_text = id(track_id);
        let mut page = Vec::new();
        'pages: loop {
            let epoch = {
                let connection = self.connection()?;
                audio_retention::require_retained_audio_in(&connection, session_id)?;
                let mut statement = connection.prepare_cached(
                    "SELECT source_sequence, source_epoch, start_offset_ns, duration_ns,
                            frame_count, record_offset_bytes, record_bytes
                     FROM meeting_track_records
                     WHERE track_id = ?1 AND source_sequence > ?2
                     ORDER BY source_sequence LIMIT ?3",
                )?;
                page.extend(statement.query_map(
                    params![track_id_text, after_sequence, DURABLE_DESCRIPTOR_PAGE_SIZE],
                    DurableRecordDescriptor::from_row,
                )?);
                self.audio_read_epoch.load(Ordering::Acquire)
            };
            if page.is_empty() {
                break;
            }
            for descriptor in page.drain(..) {
                if self.audio_read_epoch.load(Ordering::Acquire) != epoch {
                    continue 'pages;
                }
                let record = decrypt_durable_record(&mut file, &key, track_id, descriptor?)?;
                if self.audio_read_epoch.load(Ordering::Acquire) != epoch {
                    continue 'pages;
                }
                after_sequence = to_i64(record.sequence)?;
                visitor(record)?;
            }
        }
        Ok(())
    }

    fn revoke_audio_read_pages(&self) {
        self.audio_read_epoch.fetch_add(1, Ordering::Release);
    }

    /// Compacts finished (`review_ready`) audio tracks that are still stored as
    /// raw v1 `f32` PCM or v2 `i16` into ~1-second 16 kHz mono IMA-ADPCM+deflate
    /// (v3) chunks, shrinking disk usage by ~40x–80x vs raw PCM and
    /// `meeting_track_records` rows by ~50x, then optimizes, vacuums freed
    /// SQLite pages, and releases temporary allocator/SQLite memory back to macOS.
    pub(crate) fn maintain_storage(&self) -> Result<usize, StoreError> {
        let compacted = self.compact_sealed_tracks()?;
        {
            let connection = self.connection()?;
            let _ = connection.execute_batch("PRAGMA optimize; PRAGMA wal_checkpoint(TRUNCATE);");
            let page_size: i64 = connection
                .pragma_query_value(None, "page_size", |row| row.get(0))
                .unwrap_or(4096);
            let freelist: i64 = connection
                .pragma_query_value(None, "freelist_count", |row| row.get(0))
                .unwrap_or(0);
            let free_bytes = u64::try_from(freelist.max(0))
                .unwrap_or(0)
                .saturating_mul(u64::try_from(page_size.max(0)).unwrap_or(4096));
            if compacted > 0 || free_bytes >= VACUUM_FREELIST_THRESHOLD_BYTES {
                if let Err(error) =
                    connection.execute_batch("VACUUM; PRAGMA wal_checkpoint(TRUNCATE);")
                {
                    log::debug!("Meeting store VACUUM skipped while busy: {error}");
                }
            }
            let _ = connection.execute_batch("PRAGMA shrink_memory;");
        }
        if let Ok(reader) = self.reader() {
            let _ = reader.execute_batch("PRAGMA shrink_memory;");
        }
        release_allocator_memory();
        Ok(compacted)
    }

    /// Rewrites uncompacted sealed tracks of `review_ready` meetings into v3
    /// 16 kHz mono IMA-ADPCM+deflate chunks atomically. Returns the number of
    /// tracks compacted.
    pub(crate) fn compact_sealed_tracks(&self) -> Result<usize, StoreError> {
        let candidates: Vec<(MeetingSessionId, SourceTrackId, i64, i64)> = {
            let connection = self.connection()?;
            let mut stmt = connection.prepare(
                "SELECT s.id, t.track_id, COUNT(r.source_sequence), COALESCE(MAX(r.source_sequence), -1)
                 FROM meeting_sessions s
                 JOIN meeting_source_tracks t ON t.session_id = s.id
                 JOIN meeting_track_records r ON r.track_id = t.track_id
                 WHERE s.phase = 'review_ready'
                   AND s.audio_purged_at_utc_ms IS NULL
                   AND s.audio_purge_pending = 0
                 GROUP BY s.id, t.track_id
                 HAVING COUNT(r.source_sequence) > 0",
            )?;
            let collected: Vec<_> = stmt
                .query_map([], |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, i64>(2)?,
                        row.get::<_, i64>(3)?,
                    ))
                })?
                .filter_map(|row| row.ok())
                .filter_map(|(sid, tid, count, max_seq)| {
                    let s = MeetingSessionId::from_uuid(parse_uuid(&sid).ok()?);
                    let t = SourceTrackId::from_uuid(parse_uuid(&tid).ok()?);
                    Some((s, t, count, max_seq))
                })
                .collect();
            collected
        };

        let mut compacted_count = 0_usize;
        for (session_id, track_id, expected_count, expected_max_seq) in candidates {
            let files = self.track_files(session_id, track_id);
            let Ok(mut probe) = File::open(&files.records) else {
                continue;
            };
            let mut magic = [0_u8; 5];
            if probe.read_exact(&mut magic).is_err() {
                continue;
            }
            drop(probe);
            // Already compacted v3 track — skip in O(1).
            if magic[..4] == RECORD_MAGIC && magic[4] == RECORD_FORMAT_VERSION_ADPCM_DEFLATE {
                continue;
            }
            if magic[..4] != RECORD_MAGIC
                || (magic[4] != RECORD_FORMAT_VERSION
                    && magic[4] != RECORD_FORMAT_VERSION_I16_DEFLATE)
            {
                continue;
            }

            let before_bytes = fs::metadata(&files.records).map(|m| m.len()).unwrap_or(0);
            match self.compact_one_track(session_id, track_id, expected_count, expected_max_seq) {
                Ok(Some((old_rows, new_rows, after_bytes))) => {
                    compacted_count += 1;
                    log::info!(
                        "Compacted meeting track {:?} to v3 16kHz ADPCM: {} -> {} records, {:.1} MB -> {:.1} MB",
                        track_id,
                        old_rows,
                        new_rows,
                        before_bytes as f64 / (1024.0 * 1024.0),
                        after_bytes as f64 / (1024.0 * 1024.0),
                    );
                }
                Ok(None) => {}
                Err(error) => {
                    log::warn!("Skipping compaction for track {:?}: {:?}", track_id, error);
                }
            }
        }
        Ok(compacted_count)
    }

    fn compact_one_track(
        &self,
        session_id: MeetingSessionId,
        track_id: SourceTrackId,
        expected_count: i64,
        expected_max_seq: i64,
    ) -> Result<Option<(i64, usize, u64)>, StoreError> {
        let files = self.track_files(session_id, track_id);
        let key = self.track_key(session_id, track_id)?;
        let tmp_records = files.records.with_extension("records.compact");
        let tmp_index = files.index.with_extension("index.compact");
        let _ = fs::remove_file(&tmp_records);
        let _ = fs::remove_file(&tmp_index);

        let cleanup = || {
            let _ = fs::remove_file(&tmp_records);
            let _ = fs::remove_file(&tmp_index);
        };

        let mut out_records = open_private_append_file(&tmp_records)?;
        let mut out_index = open_private_append_file(&tmp_index)?;
        let mut pending: Vec<PendingRecord> = Vec::new();
        let mut next_seq: u64 = 0;
        let mut last_output_format: Option<AudioFormat> = None;

        struct Chunk {
            epoch: SourceEpoch,
            format: AudioFormat,
            start_offset_ns: u64,
            end_offset_ns: u64,
            frame_count: u32,
            samples: Vec<f32>,
        }
        let mut current: Option<Chunk> = None;

        let flush_chunk = |chunk: Chunk,
                           out_records: &mut File,
                           out_index: &mut File,
                           pending: &mut Vec<PendingRecord>,
                           next_seq: &mut u64,
                           last_output_format: &mut Option<AudioFormat>|
         -> Result<(), StoreError> {
            let (mono_samples, out_format) =
                downsample_to_16k_mono(&chunk.samples, chunk.format)?;
            let out_frame_count =
                u32::try_from(mono_samples.len()).map_err(|_| StoreError::Corrupt)?;
            if out_frame_count == 0 {
                return Ok(());
            }
            let duration_ns = u64::from(out_frame_count)
                .checked_mul(1_000_000_000)
                .and_then(|frames| frames.checked_div(u64::from(out_format.sample_rate_hz)))
                .ok_or(StoreError::Corrupt)?;
            let payload = encode_adpcm_deflate_payload(&mono_samples)?;
            let record_offset = out_records.seek(SeekFrom::End(0))?;
            let rec = write_encrypted_record_with_version(
                out_records,
                out_index,
                &key,
                track_id,
                RECORD_FORMAT_VERSION_ADPCM_DEFLATE,
                *next_seq,
                chunk.epoch,
                chunk.start_offset_ns,
                duration_ns,
                out_frame_count,
                out_format,
                PacketDiscontinuityFlags::default(),
                &payload,
                record_offset,
            )?;
            *next_seq += 1;
            *last_output_format = Some(out_format);
            pending.push(rec);
            Ok(())
        };

        let stream_res = self.visit_durable_track_records(session_id, track_id, None, |record| {
            let rec_frames = u32::try_from(
                record
                    .samples
                    .len()
                    .checked_div(usize::from(record.format.channels.max(1)))
                    .ok_or(StoreError::Corrupt)?,
            )
            .map_err(|_| StoreError::Corrupt)?;
            let rec_end = record.start_offset_ns.saturating_add(record.duration_ns);
            let can_merge = current.as_ref().is_some_and(|c| {
                let merged_frames = c.frame_count.saturating_add(rec_frames);
                let merged_duration = rec_end.saturating_sub(c.start_offset_ns);
                c.epoch == record.source_epoch
                    && c.format == record.format
                    && record.start_offset_ns >= c.end_offset_ns.saturating_sub(2_000_000)
                    && record.start_offset_ns <= c.end_offset_ns.saturating_add(2_000_000)
                    && merged_frames <= COMPACT_RECORD_MAX_FRAMES
                    && merged_duration <= COMPACT_RECORD_TARGET_NS
            });
            if can_merge {
                if let Some(c) = current.as_mut() {
                    c.frame_count = c.frame_count.saturating_add(rec_frames);
                    c.end_offset_ns = rec_end;
                    c.samples.extend_from_slice(&record.samples);
                }
            } else {
                if let Some(prev) = current.take() {
                    flush_chunk(
                        prev,
                        &mut out_records,
                        &mut out_index,
                        &mut pending,
                        &mut next_seq,
                        &mut last_output_format,
                    )?;
                }
                current = Some(Chunk {
                    epoch: record.source_epoch,
                    format: record.format,
                    start_offset_ns: record.start_offset_ns,
                    end_offset_ns: rec_end,
                    frame_count: rec_frames,
                    samples: record.samples,
                });
            }
            Ok(())
        });

        if let Err(err) = stream_res {
            cleanup();
            return Err(err);
        }
        if let Some(last) = current.take() {
            if let Err(err) = flush_chunk(
                last,
                &mut out_records,
                &mut out_index,
                &mut pending,
                &mut next_seq,
                &mut last_output_format,
            ) {
                cleanup();
                return Err(err);
            }
        }
        if pending.is_empty() {
            cleanup();
            return Ok(None);
        }
        if let Err(err) = out_records.sync_all().and_then(|()| out_index.sync_all()) {
            cleanup();
            return Err(err.into());
        }
        let new_file_bytes = out_records.metadata()?.len();
        drop(out_records);
        drop(out_index);

        let mut connection = self.connection()?;
        let tx = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let still_eligible: bool = tx
            .query_row(
                "SELECT EXISTS(
                    SELECT 1 FROM meeting_sessions
                    WHERE id = ?1 AND phase = 'review_ready'
                      AND audio_purged_at_utc_ms IS NULL AND audio_purge_pending = 0
                 )",
                [id(session_id)],
                |row| row.get(0),
            )
            .unwrap_or(false);
        let (live_count, live_max): (i64, i64) = tx
            .query_row(
                "SELECT COUNT(*), COALESCE(MAX(source_sequence), -1)
                 FROM meeting_track_records WHERE track_id = ?1",
                [id(track_id)],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap_or((0, -1));
        if !still_eligible || live_count != expected_count || live_max != expected_max_seq {
            drop(tx);
            cleanup();
            return Ok(None);
        }

        self.revoke_audio_read_pages();
        let track_id_text = id(track_id);
        tx.execute(
            "DELETE FROM meeting_track_records WHERE track_id = ?1",
            [&track_id_text],
        )?;
        let now = utc_now_ms();
        {
            let mut insert = tx.prepare(
                "INSERT INTO meeting_track_records (
                    track_id, source_sequence, source_epoch, start_offset_ns,
                    duration_ns, frame_count, record_offset_bytes, record_bytes,
                    durable_at_utc_ms
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
            )?;
            for rec in &pending {
                insert.execute(params![
                    &track_id_text,
                    to_i64(rec.sequence)?,
                    to_i64(rec.epoch)?,
                    rec.start_offset_ns.map(to_i64).transpose()?,
                    to_i64(rec.duration_ns)?,
                    i64::from(rec.frame_count),
                    to_i64(rec.record_offset)?,
                    to_i64(rec.record_bytes)?,
                    now,
                ])?;
            }
        }
        if let Some(out_fmt) = last_output_format {
            let fmt_json = encode_json(&out_fmt)?;
            tx.execute(
                "UPDATE meeting_source_tracks SET format_json = ?1 WHERE track_id = ?2",
                params![fmt_json, &track_id_text],
            )?;
        }
        let last_end_ns = pending
            .last()
            .and_then(|r| r.end_offset_ns)
            .map(to_i64)
            .transpose()?;
        tx.execute(
            "INSERT INTO meeting_track_checkpoints (
                track_id, next_sequence, durable_offset_ns, durable_bytes, updated_at_utc_ms
             ) VALUES (?1, ?2, ?3, ?4, ?5)
             ON CONFLICT(track_id) DO UPDATE SET
                next_sequence = excluded.next_sequence,
                durable_offset_ns = excluded.durable_offset_ns,
                durable_bytes = excluded.durable_bytes,
                updated_at_utc_ms = excluded.updated_at_utc_ms",
            params![
                &track_id_text,
                to_i64(next_seq)?,
                last_end_ns,
                to_i64(new_file_bytes)?,
                now,
            ],
        )?;

        if let Err(err) = fs::rename(&tmp_records, &files.records)
            .and_then(|()| fs::rename(&tmp_index, &files.index))
        {
            drop(tx);
            cleanup();
            return Err(err.into());
        }
        let _ = sync_parent_directory(&files.records);
        self.revoke_audio_read_pages();
        tx.commit()?;
        Ok(Some((expected_count, pending.len(), new_file_bytes)))
    }

    fn track_files(&self, session_id: MeetingSessionId, track_id: SourceTrackId) -> TrackFiles {
        let session = self.root.join(session_id.uuid().to_string());
        let tracks = session.join("tracks");
        let stem = track_id.uuid().to_string();
        TrackFiles {
            records: tracks.join(format!("{stem}.records")),
            index: tracks.join(format!("{stem}.index")),
        }
    }

    fn track_key(
        &self,
        session_id: MeetingSessionId,
        track_id: SourceTrackId,
    ) -> Result<Zeroizing<[u8; 32]>, StoreError> {
        let hkdf = Hkdf::<Sha256>::new(Some(b"sona-meeting-track-v1"), self.master_key.as_bytes());
        let mut info = [0_u8; 32];
        info[..16].copy_from_slice(session_id.uuid().as_bytes());
        info[16..].copy_from_slice(track_id.uuid().as_bytes());
        let mut key = Zeroizing::new([0_u8; 32]);
        hkdf.expand(&info, &mut *key)
            .map_err(|_| StoreError::Corrupt)?;
        Ok(key)
    }

    fn track_row(&self, track_id: SourceTrackId) -> Result<TrackRow, StoreError> {
        let connection = self.connection()?;
        connection
            .query_row(
                "SELECT session_id, timestamp_bridge_json
                 FROM meeting_source_tracks WHERE track_id = ?1",
                params![id(track_id)],
                |row| {
                    Ok(TrackRow {
                        session_id: MeetingSessionId::from_uuid(
                            parse_uuid(&row.get::<_, String>(0)?).map_err(to_sql_error)?,
                        ),
                        bridge: decode_json(&row.get::<_, String>(1)?).map_err(to_sql_error)?,
                    })
                },
            )
            .map_err(Into::into)
    }

    fn deletion_job(&self, job_id: MeetingDeletionJobId) -> Result<DeletionJobRow, StoreError> {
        let connection = self.connection()?;
        connection
            .query_row(
                "SELECT session_id, cause, live_relative_path, trash_relative_path,
                        restore_bundle_json
                 FROM meeting_deletion_jobs WHERE job_id = ?1",
                params![id(job_id)],
                |row| {
                    Ok(DeletionJobRow {
                        session_id: row.get(0)?,
                        cause_json: row.get(1)?,
                        live_relative_path: row.get(2)?,
                        trash_relative_path: row.get(3)?,
                        restore_bundle_json: row.get(4)?,
                    })
                },
            )
            .optional()?
            .ok_or(StoreError::NotFound)
    }

    fn update_deletion_job_state(
        &self,
        job_id: MeetingDeletionJobId,
        state: &str,
    ) -> Result<(), StoreError> {
        let connection = self.connection()?;
        connection.execute(
            "UPDATE meeting_deletion_jobs SET state = ?1, updated_at_utc_ms = ?2 WHERE job_id = ?3",
            params![state, utc_now_ms(), id(job_id)],
        )?;
        Ok(())
    }

    fn repair_session_tracks(&self, session_id: MeetingSessionId) -> Result<(), StoreError> {
        let connection = self.connection()?;
        let session = session_row(&connection, session_id)?;
        if session.transcript_purged_at_utc_ms.is_some() || session.audio_purged_at_utc_ms.is_some()
        {
            return Ok(());
        }
        let mut statement = connection.prepare(
            "SELECT track_id FROM meeting_source_tracks WHERE session_id = ?1 ORDER BY track_id",
        )?;
        let tracks = statement
            .query_map(params![id(session_id)], |row| row.get::<_, String>(0))?
            .collect::<Result<Vec<_>, _>>()?;
        drop(statement);
        drop(connection);
        for track in tracks {
            let track_id = SourceTrackId::from_uuid(parse_uuid(&track)?);
            let files = self.track_files(session_id, track_id);
            if !files.records.exists() || !files.index.exists() {
                self.record_gap(&SourceGap {
                    track_id,
                    epoch: SourceEpoch::new(0),
                    start_offset_ns: None,
                    end_offset_ns: None,
                    reason: SourceGapReason::MissingRecord,
                    dropped_frames: None,
                })?;
                continue;
            }
            let key = self.track_key(session_id, track_id)?;
            let repaired = repair_track_files(&files, &key, track_id)?;
            self.reconcile_repaired_records(track_id, &repaired)?;
            if repaired.truncated {
                self.record_gap(&SourceGap {
                    track_id,
                    epoch: SourceEpoch::new(repaired.last_epoch.unwrap_or(0)),
                    start_offset_ns: repaired.last_end_offset_ns,
                    end_offset_ns: None,
                    reason: SourceGapReason::RecoveryTail,
                    dropped_frames: None,
                })?;
            }
        }
        Ok(())
    }

    fn reconcile_repaired_records(
        &self,
        track_id: SourceTrackId,
        repaired: &RepairResult,
    ) -> Result<(), StoreError> {
        let mut connection = self.connection()?;
        let transaction = connection.transaction()?;
        let mut statement = transaction
            .prepare("SELECT source_sequence FROM meeting_track_records WHERE track_id = ?1")?;
        let existing = statement
            .query_map(params![id(track_id)], |row| row.get::<_, i64>(0))?
            .collect::<Result<Vec<_>, _>>()?;
        drop(statement);
        for record in &repaired.records {
            if !existing.contains(&to_i64(record.sequence)?) {
                insert_durable_record(&transaction, track_id, record)?;
            }
        }
        let last_sequence = repaired
            .records
            .last()
            .map(|record| to_i64(record.sequence))
            .transpose()?
            .unwrap_or(-1);
        let deleted = transaction.execute(
            "DELETE FROM meeting_track_records WHERE track_id = ?1 AND source_sequence > ?2",
            params![id(track_id), last_sequence],
        )?;
        if deleted > 0 {
            self.revoke_audio_read_pages();
        }
        transaction.commit()?;
        Ok(())
    }
}

/// How far a record's host-clock start may sit from the previous record's
/// computed end and still continue it: half the record, never under one
/// sample. Starts are host ticks against a truncated duration, so every
/// record lands a few ticks either side. Past this bound the writer logs a
/// gap, and a reader restarts its audio at the same place.
pub(crate) fn timestamp_drift_tolerance_ns(duration_ns: u64, sample_rate_hz: u32) -> u64 {
    let sample_ns = 1_000_000_000_u64
        .checked_div(u64::from(sample_rate_hz))
        .unwrap_or(0);
    (duration_ns / 2).max(sample_ns)
}

pub struct MeetingTrackWriter {
    store: Arc<MeetingStore>,
    track_id: SourceTrackId,
    files: TrackFiles,
    records: File,
    index: File,
    key: Zeroizing<[u8; 32]>,
    pending: Vec<PendingRecord>,
    next_sequence: u64,
    durable_end_offset_ns: Option<u64>,
    checkpoint_interval_ns: u64,
}

impl MeetingTrackWriter {
    fn open(
        store: Arc<MeetingStore>,
        track_id: SourceTrackId,
        files: TrackFiles,
        key: Zeroizing<[u8; 32]>,
        plan: MeetingStoragePlan,
    ) -> Result<Self, StoreError> {
        let tracks_directory = files.records.parent().ok_or(StoreError::Invalid)?;
        ensure_private_directory(tracks_directory)?;
        let records = open_private_append_file(&files.records)?;
        let index = open_private_append_file(&files.index)?;
        let next_sequence = store.next_track_sequence(track_id)?;
        Ok(Self {
            store,
            track_id,
            files,
            records,
            index,
            key,
            pending: Vec::new(),
            next_sequence,
            durable_end_offset_ns: None,
            checkpoint_interval_ns: u64::from(plan.checkpoint_interval_ms)
                .saturating_mul(1_000_000),
        })
    }

    fn latest_end_offset_ns(&self) -> Option<u64> {
        self.pending
            .last()
            .and_then(|record| record.end_offset_ns)
            .or(self.durable_end_offset_ns)
    }

    pub fn accept(
        &mut self,
        packet: CapturedPacket,
        samples: &[f32],
    ) -> Result<PacketPushResult, StoreError> {
        let bridge = self.store.track_row(self.track_id)?.bridge;
        self.accept_with_bridge(packet, samples, bridge)
    }

    pub fn accept_with_bridge(
        &mut self,
        packet: CapturedPacket,
        samples: &[f32],
        bridge: TimestampBridge,
    ) -> Result<PacketPushResult, StoreError> {
        let next_packet_sequence = packet.sequence.checked_add(1).ok_or(StoreError::Corrupt)?;
        if packet.track_id != self.track_id
            || packet.sample_rate_hz == 0
            || packet.channels == 0
            || packet.format().checked_frame_samples(packet.frame_count) != Some(samples.len())
        {
            self.store.record_gap(&SourceGap {
                track_id: self.track_id,
                epoch: packet.source_epoch,
                start_offset_ns: self.latest_end_offset_ns(),
                end_offset_ns: None,
                reason: SourceGapReason::InvalidFormat,
                dropped_frames: Some(u64::from(packet.frame_count)),
            })?;
            if packet.track_id == self.track_id {
                self.next_sequence = self.next_sequence.max(next_packet_sequence);
            }
            return Ok(PacketPushResult::Dropped {
                frames: packet.frame_count,
            });
        }
        if packet.sequence < self.next_sequence {
            return Ok(PacketPushResult::Dropped {
                frames: packet.frame_count,
            });
        }

        let skipped_source_packet = packet.sequence > self.next_sequence;
        let duration_ns = packet.duration_ns().ok_or(StoreError::Invalid)?;
        let previous_end_offset_ns = self.latest_end_offset_ns();
        let start_offset_ns = packet_start_offset_ns(bridge, packet)
            .unwrap_or_else(|| previous_end_offset_ns.unwrap_or(bridge.session_offset_ns));

        let has_source_boundary = packet.discontinuity_flags.timestamp_reset
            || packet.discontinuity_flags.source_restarted
            || packet.discontinuity_flags.route_changed;
        if !skipped_source_packet && !has_source_boundary {
            if let Some(previous_end_offset_ns) = previous_end_offset_ns {
                let tolerance_ns = timestamp_drift_tolerance_ns(duration_ns, packet.sample_rate_hz);
                let drift_ns = start_offset_ns.abs_diff(previous_end_offset_ns);
                if drift_ns > tolerance_ns {
                    let dropped_frames = (start_offset_ns > previous_end_offset_ns).then(|| {
                        drift_ns.saturating_mul(u64::from(packet.sample_rate_hz)) / 1_000_000_000
                    });
                    self.store.record_gap(&SourceGap {
                        track_id: self.track_id,
                        epoch: packet.source_epoch,
                        start_offset_ns: Some(previous_end_offset_ns.min(start_offset_ns)),
                        end_offset_ns: Some(previous_end_offset_ns.max(start_offset_ns)),
                        reason: SourceGapReason::TimestampDiscontinuity,
                        dropped_frames,
                    })?;
                }
            }
        }

        let payload = f32_payload(samples);
        let record_offset = self.records.seek(SeekFrom::End(0))?;
        let pending = write_encrypted_record(
            &mut self.records,
            &mut self.index,
            &self.key,
            self.track_id,
            packet.sequence,
            packet.source_epoch,
            start_offset_ns,
            duration_ns,
            packet.frame_count,
            packet.format(),
            packet.discontinuity_flags,
            &payload,
            record_offset,
        )?;
        self.next_sequence = next_packet_sequence;
        self.pending.push(pending);
        // The interval is measured from the last durable end, and from the
        // first pending record when nothing is durable yet. Without that
        // second case the comparison has no left-hand side on a fresh track,
        // so the first checkpoint never arrives and the whole meeting is held
        // in memory until the seal — which is also what left an interrupted
        // capture with no committed records to recover from, and a running
        // capture with nothing on disk for a mid-meeting reader.
        let measured_from_ns = self.durable_end_offset_ns.or_else(|| {
            self.pending
                .first()
                .and_then(|record| record.start_offset_ns)
        });
        let should_checkpoint = self
            .pending
            .last()
            .and_then(|record| record.end_offset_ns)
            .zip(measured_from_ns)
            .is_some_and(|(end, from)| end.saturating_sub(from) >= self.checkpoint_interval_ns);
        if should_checkpoint {
            self.checkpoint()?;
        }
        Ok(PacketPushResult::Accepted)
    }

    pub fn checkpoint(&mut self) -> Result<(), StoreError> {
        if self.pending.is_empty() {
            return Ok(());
        }
        self.records.sync_data()?;
        self.index.sync_data()?;
        self.store
            .commit_durable_records(self.track_id, &self.pending)?;
        self.durable_end_offset_ns = self.pending.last().and_then(|record| record.end_offset_ns);
        self.pending.clear();
        Ok(())
    }

    pub fn seal(mut self) -> Result<(), StoreError> {
        self.checkpoint()?;
        self.records.sync_all()?;
        self.index.sync_all()?;
        sync_parent_directory(&self.files.records)?;
        Ok(())
    }

    pub fn abandon(mut self, reason: SourceGapReason) -> Result<(), StoreError> {
        self.checkpoint()?;
        self.store.record_gap(&SourceGap {
            track_id: self.track_id,
            epoch: SourceEpoch::new(0),
            start_offset_ns: self.durable_end_offset_ns,
            end_offset_ns: None,
            reason,
            dropped_frames: None,
        })
    }
}

impl MeetingStore {
    fn next_track_sequence(&self, track_id: SourceTrackId) -> Result<u64, StoreError> {
        let connection = self.connection()?;
        let sequence: i64 = connection.query_row(
            "SELECT COALESCE(MAX(source_sequence), -1) + 1 FROM meeting_track_records WHERE track_id = ?1",
            params![id(track_id)],
            |row| row.get(0),
        )?;
        u64::try_from(sequence).map_err(|_| StoreError::Corrupt)
    }

    fn commit_durable_records(
        &self,
        track_id: SourceTrackId,
        pending: &[PendingRecord],
    ) -> Result<(), StoreError> {
        let mut connection = self.connection()?;
        let transaction = connection.transaction()?;
        for record in pending {
            insert_durable_record(&transaction, track_id, record)?;
        }
        let first = pending.first().ok_or(StoreError::Invalid)?;
        let last = pending.last().ok_or(StoreError::Invalid)?;
        transaction.execute(
            "INSERT INTO meeting_track_checkpoints (
                track_id, next_sequence, durable_offset_ns, durable_bytes, updated_at_utc_ms
             ) VALUES (?1, ?2, ?3, ?4, ?5)
             ON CONFLICT(track_id) DO UPDATE SET
                next_sequence = excluded.next_sequence,
                durable_offset_ns = excluded.durable_offset_ns,
                durable_bytes = excluded.durable_bytes,
                updated_at_utc_ms = excluded.updated_at_utc_ms",
            params![
                id(track_id),
                to_i64(last.sequence.checked_add(1).ok_or(StoreError::Corrupt)?)?,
                optional_i64(last.end_offset_ns)?,
                to_i64(
                    last.record_offset
                        .checked_add(last.record_bytes)
                        .ok_or(StoreError::Corrupt)?
                )?,
                utc_now_ms(),
            ],
        )?;
        transaction.execute(
            "UPDATE meeting_source_tracks
             SET first_offset_ns = COALESCE(first_offset_ns, ?1), last_offset_ns = ?2
             WHERE track_id = ?3",
            params![
                optional_i64(first.start_offset_ns)?,
                optional_i64(last.end_offset_ns)?,
                id(track_id),
            ],
        )?;
        // A track earns `Healthy` when its audio reaches the disk, and nothing
        // else in this file can grant it: `create_track` writes `starting` and
        // the only other writer records a failure. The promotion rides the same
        // transaction as the records that earn it, so health can never disagree
        // with the durable checkpoint, and the `starting` predicate makes it
        // fire once per track without overwriting a recorded failure.
        let promoted = transaction.execute(
            "UPDATE meeting_source_tracks SET health = ?1
             WHERE track_id = ?2 AND health = ?3",
            params![
                encode_json(&SourceHealth::Healthy)?,
                id(track_id),
                encode_json(&SourceHealth::Starting)?,
            ],
        )?;
        let change = if promoted > 0 {
            // The session clock starts before any device does. This lane's
            // audio begins at its first record, so the interval before it is
            // missing from the meeting and the ledger should say so once, here,
            // where that offset is first known. It is written directly rather
            // than through `record_gap`: this row must not coalesce with a
            // later loss, and startup latency is not a failing lane.
            if let Some(start_offset_ns) = first.start_offset_ns.filter(|offset| *offset > 0) {
                transaction.execute(
                    "INSERT INTO meeting_source_gaps (
                        track_id, source_epoch, start_offset_ns, end_offset_ns, reason,
                        dropped_frames, observed_at_utc_ms, details_json
                     ) VALUES (?1, ?2, 0, ?3, ?4, NULL, ?5, '{}')",
                    params![
                        id(track_id),
                        to_i64(first.epoch)?,
                        to_i64(start_offset_ns)?,
                        encode_json(&SourceGapReason::SourceUnavailable)?,
                        utc_now_ms(),
                    ],
                )?;
            }
            let session_id = track_session(&transaction, track_id)?;
            Some(note_health_change(
                &transaction,
                session_id,
                SourceHealth::Healthy,
            )?)
        } else {
            None
        };
        transaction.commit()?;
        self.publish_health_change(change);
        Ok(())
    }
}

struct SessionRow {
    phase: MeetingPhase,
    revision: u64,
    title: String,
    preflight_json: String,
    processing_status_json: String,
    retention_policy_json: String,
    started_at_utc_ms: Option<i64>,
    delete_after_utc_ms: Option<i64>,
    transcript_purged_at_utc_ms: Option<i64>,
    audio_purged_at_utc_ms: Option<i64>,
}

struct TrackRow {
    session_id: MeetingSessionId,
    bridge: TimestampBridge,
}

struct DeletionJobRow {
    session_id: String,
    cause_json: String,
    live_relative_path: String,
    trash_relative_path: String,
    /// The portable meeting snapshot an undo would import, captured when the
    /// deletion was reserved. `None` for a meeting in a phase the bundle refuses
    /// and for jobs reserved by a build before the undo bin existed.
    restore_bundle_json: Option<String>,
}

#[derive(Clone)]
struct TrackFiles {
    records: PathBuf,
    index: PathBuf,
}

#[derive(Clone)]
struct PendingRecord {
    sequence: u64,
    epoch: u64,
    start_offset_ns: Option<u64>,
    end_offset_ns: Option<u64>,
    duration_ns: u64,
    frame_count: u32,
    record_offset: u64,
    record_bytes: u64,
}

#[derive(Clone, Copy)]
struct DurableRecordDescriptor {
    sequence: u64,
    epoch: u64,
    start_offset_ns: u64,
    duration_ns: u64,
    frame_count: u32,
    record_offset: u64,
    record_bytes: u64,
}

impl DurableRecordDescriptor {
    fn from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<Self> {
        let nonnegative = |i| from_i64(row.get(i)?).map_err(to_sql_error);
        Ok(Self {
            sequence: nonnegative(0)?,
            epoch: nonnegative(1)?,
            start_offset_ns: nonnegative(2)?,
            duration_ns: nonnegative(3)?,
            frame_count: u32::try_from(row.get::<_, i64>(4)?)
                .map_err(|_| to_sql_error(StoreError::Corrupt))?,
            record_offset: nonnegative(5)?,
            record_bytes: nonnegative(6)?,
        })
    }
}

struct RepairResult {
    records: Vec<PendingRecord>,
    truncated: bool,
    last_epoch: Option<u64>,
    last_end_offset_ns: Option<u64>,
}

fn open_encrypted_connection(
    path: &Path,
    key: &MeetingStorageKey,
) -> Result<Connection, StoreError> {
    let connection = Connection::open(path)?;
    let key_hex = Zeroizing::new(hex::encode(key.as_bytes()));
    let pragma = Zeroizing::new(format!("PRAGMA key = \"x'{}'\";", key_hex.as_str()));
    connection.execute_batch(pragma.as_str())?;
    let cipher_version: String =
        connection.query_row("PRAGMA cipher_version", [], |row| row.get(0))?;
    if cipher_version.trim().is_empty() {
        return Err(StoreError::EncryptionUnavailable);
    }
    configure_connection(&connection)?;
    Ok(connection)
}

fn configure_connection(connection: &Connection) -> Result<(), StoreError> {
    connection.execute_batch(
        "
        PRAGMA foreign_keys = ON;
        PRAGMA busy_timeout = 5000;
        PRAGMA journal_mode = WAL;
        PRAGMA synchronous = NORMAL;
        PRAGMA cache_size = -32768;
        PRAGMA temp_store = MEMORY;
        PRAGMA secure_delete = ON;
        PRAGMA cipher_memory_security = ON;
        ",
    )?;
    Ok(())
}

fn session_row(
    connection: &Connection,
    session_id: MeetingSessionId,
) -> Result<SessionRow, StoreError> {
    connection
        .query_row(
            "SELECT phase, revision, title, preflight_json, processing_status,
                    retention_policy_json, started_at_utc_ms, delete_after_utc_ms,
                    transcript_purged_at_utc_ms, audio_purged_at_utc_ms
             FROM meeting_sessions WHERE id = ?1",
            params![id(session_id)],
            |row| {
                let revision: i64 = row.get(1)?;
                Ok(SessionRow {
                    phase: phase_from_db(&row.get::<_, String>(0)?).map_err(to_sql_error)?,
                    revision: u64::try_from(revision)
                        .map_err(|_| to_sql_error(StoreError::Corrupt))?,
                    title: row.get(2)?,
                    preflight_json: row.get(3)?,
                    processing_status_json: row.get(4)?,
                    retention_policy_json: row.get(5)?,
                    started_at_utc_ms: row.get(6)?,
                    delete_after_utc_ms: row.get(7)?,
                    transcript_purged_at_utc_ms: row.get(8)?,
                    audio_purged_at_utc_ms: row.get(9)?,
                })
            },
        )
        .optional()?
        .ok_or(StoreError::NotFound)
}

fn session_disclosure_in(
    connection: &Connection,
    session_id: MeetingSessionId,
) -> Result<MeetingSessionDisclosure, StoreError> {
    let stored: Option<String> = connection
        .query_row(
            "SELECT disclosure_json FROM meeting_sessions WHERE id = ?1",
            params![id(session_id)],
            |row| row.get(0),
        )
        .optional()?
        .ok_or(StoreError::NotFound)?;
    match stored {
        Some(json) => decode_json(&json),
        None => Ok(MeetingSessionDisclosure::NotAsked),
    }
}

fn write_session_disclosure_in(
    connection: &Connection,
    session_id: MeetingSessionId,
    disclosure: &MeetingSessionDisclosure,
) -> Result<(), StoreError> {
    let changed = connection.execute(
        "UPDATE meeting_sessions SET disclosure_json = ?1 WHERE id = ?2",
        params![encode_json(disclosure)?, id(session_id)],
    )?;
    if changed == 0 {
        return Err(StoreError::NotFound);
    }
    Ok(())
}

fn operation_receipt_in(
    transaction: &Transaction<'_>,
    operation_id: MeetingOperationId,
) -> Result<Option<OperationReceipt>, StoreError> {
    let json = transaction
        .query_row(
            "SELECT receipt_json FROM meeting_operation_receipts WHERE operation_id = ?1",
            params![id(operation_id)],
            |row| row.get::<_, String>(0),
        )
        .optional()?;
    json.map(|value| decode_json(&value)).transpose()
}

fn validate_mutation(
    transaction: &Transaction<'_>,
    mutation: StoreMutation,
    current: &SessionRow,
    allowed_from: &[MeetingPhase],
) -> Result<Option<OperationReceipt>, StoreError> {
    if let Some(receipt) = operation_receipt_in(transaction, mutation.operation_id)? {
        return Ok(Some(receipt));
    }
    let reason = if mutation.expected_revision != current.revision {
        Some(MeetingReasonCode::StaleRevision)
    } else if !allowed_from.contains(&current.phase) {
        Some(MeetingReasonCode::InvalidTransition)
    } else {
        None
    };
    let Some(reason) = reason else {
        return Ok(None);
    };
    let receipt = rejected_receipt(mutation, current.phase, current.revision, reason);
    insert_operation_receipt(transaction, &receipt, utc_now_ms())?;
    Ok(Some(receipt))
}

fn committed_receipt(
    mutation: StoreMutation,
    from_phase: MeetingPhase,
    to_phase: MeetingPhase,
    committed_at_utc_ms: i64,
    new_revision: u64,
    effect_ids: Vec<String>,
) -> OperationReceipt {
    OperationReceipt {
        schema_version: STORE_SCHEMA_VERSION,
        operation_id: mutation.operation_id,
        session_id: Some(mutation.session_id),
        actor: mutation.actor,
        command: mutation.command,
        expected_revision: mutation.expected_revision,
        from_phase: Some(from_phase),
        to_phase: Some(to_phase),
        requested_at_utc_ms: mutation.requested_at_utc_ms,
        committed_at_utc_ms: Some(committed_at_utc_ms),
        result: OperationResult::Committed,
        reason_codes: Vec::new(),
        new_revision: Some(new_revision),
        effect_ids,
    }
}
fn committed_global_receipt(
    operation_id: MeetingOperationId,
    command: MeetingCommandKind,
    expected_revision: u64,
    requested_at_utc_ms: i64,
    committed_at_utc_ms: i64,
    new_revision: u64,
) -> OperationReceipt {
    OperationReceipt {
        schema_version: STORE_SCHEMA_VERSION,
        operation_id,
        session_id: None,
        actor: OperationActor::User,
        command,
        expected_revision,
        from_phase: None,
        to_phase: None,
        requested_at_utc_ms,
        committed_at_utc_ms: Some(committed_at_utc_ms),
        result: OperationResult::Committed,
        reason_codes: Vec::new(),
        new_revision: Some(new_revision),
        effect_ids: Vec::new(),
    }
}

fn rejected_global_receipt(
    operation_id: MeetingOperationId,
    command: MeetingCommandKind,
    expected_revision: u64,
    current_revision: u64,
    requested_at_utc_ms: i64,
    reason: MeetingReasonCode,
) -> OperationReceipt {
    OperationReceipt {
        schema_version: STORE_SCHEMA_VERSION,
        operation_id,
        session_id: None,
        actor: OperationActor::User,
        command,
        expected_revision,
        from_phase: None,
        to_phase: None,
        requested_at_utc_ms,
        committed_at_utc_ms: Some(utc_now_ms()),
        result: OperationResult::Rejected,
        reason_codes: vec![reason],
        new_revision: Some(current_revision),
        effect_ids: Vec::new(),
    }
}
fn export_result_for_receipt(
    connection: &Connection,
    receipt: OperationReceipt,
) -> Result<MeetingExportResult, StoreError> {
    if receipt.command != MeetingCommandKind::Export || receipt.result != OperationResult::Committed
    {
        return Err(StoreError::Invalid);
    }
    let [effect_id] = receipt.effect_ids.as_slice() else {
        return Err(StoreError::Corrupt);
    };
    let export_receipt_id = MeetingExportReceiptId::from_uuid(parse_uuid(effect_id)?);
    let (
        session_id,
        format,
        snapshot_revision,
        capture_completeness,
        transcript_revision_id,
        created_at_utc_ms,
    ): (String, String, i64, String, Option<String>, i64) = connection
        .query_row(
            "SELECT session_id, format, snapshot_revision, capture_completeness,
                    transcript_revision_id, created_at_utc_ms
             FROM meeting_export_receipts WHERE export_receipt_id = ?1",
            params![id(export_receipt_id)],
            |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                    row.get(5)?,
                ))
            },
        )
        .optional()?
        .ok_or(StoreError::Corrupt)?;
    Ok(MeetingExportResult {
        receipt,
        export_receipt: MeetingExportReceipt {
            export_receipt_id,
            session_id: MeetingSessionId::from_uuid(parse_uuid(&session_id)?),
            format: decode_json(&format)?,
            snapshot_revision: from_i64(snapshot_revision)?,
            capture_completeness: decode_json(&capture_completeness)?,
            transcript_revision_id: transcript_revision_id
                .map(|value| parse_uuid(&value).map(TranscriptRevisionId::from_uuid))
                .transpose()?,
            created_at_utc_ms,
        },
    })
}

fn rejected_receipt(
    mutation: StoreMutation,
    phase: MeetingPhase,
    current_revision: u64,
    reason: MeetingReasonCode,
) -> OperationReceipt {
    OperationReceipt {
        schema_version: STORE_SCHEMA_VERSION,
        operation_id: mutation.operation_id,
        session_id: Some(mutation.session_id),
        actor: mutation.actor,
        command: mutation.command,
        expected_revision: mutation.expected_revision,
        from_phase: Some(phase),
        to_phase: Some(phase),
        requested_at_utc_ms: mutation.requested_at_utc_ms,
        committed_at_utc_ms: Some(utc_now_ms()),
        result: OperationResult::Rejected,
        reason_codes: vec![reason],
        new_revision: Some(current_revision),
        effect_ids: Vec::new(),
    }
}

fn insert_operation_receipt(
    connection: &Connection,
    receipt: &OperationReceipt,
    created_at_utc_ms: i64,
) -> Result<(), StoreError> {
    connection.execute(
        "INSERT INTO meeting_operation_receipts (operation_id, session_id, receipt_json, created_at_utc_ms)
         VALUES (?1, ?2, ?3, ?4)",
        params![
            id(receipt.operation_id),
            receipt.session_id.map(id),
            encode_json(receipt)?,
            created_at_utc_ms,
        ],
    )?;
    Ok(())
}

/// A source-health verdict once it is on disk: the session it moved and the
/// revision it moved to, which is what a reader needs to know its copy is
/// stale.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct HealthChange {
    pub session_id: MeetingSessionId,
    pub revision: u64,
}

/// One place that turns a health verdict into something a reader can see: the
/// snapshot revision moves, so a poll notices, and the event log keeps the
/// value. Three callers change health - the first committed packet, the first
/// lost audio, and the seal - and each owes the session this note, and owes
/// the listener the returned change once the transaction has committed.
fn note_health_change(
    transaction: &Transaction<'_>,
    session_id: MeetingSessionId,
    health: SourceHealth,
) -> Result<HealthChange, StoreError> {
    let current = session_row(transaction, session_id)?;
    let next_revision = current.revision.checked_add(1).ok_or(StoreError::Corrupt)?;
    transaction.execute(
        "UPDATE meeting_sessions SET revision = ?1 WHERE id = ?2",
        params![to_i64(next_revision)?, id(session_id)],
    )?;
    append_event_with_details(
        transaction,
        session_id,
        next_revision,
        current.phase,
        current.phase,
        "source_health_changed",
        None,
        &format!("{{\"health\":{}}}", encode_json(&health)?),
    )?;
    Ok(HealthChange {
        session_id,
        revision: next_revision,
    })
}

fn track_session(
    transaction: &Transaction<'_>,
    track_id: SourceTrackId,
) -> Result<MeetingSessionId, StoreError> {
    let owner: String = transaction.query_row(
        "SELECT session_id FROM meeting_source_tracks WHERE track_id = ?1",
        params![id(track_id)],
        |row| row.get(0),
    )?;
    Ok(MeetingSessionId::from_uuid(parse_uuid(&owner)?))
}

fn append_event(
    transaction: &Transaction<'_>,
    session_id: MeetingSessionId,
    sequence: u64,
    prior_phase: MeetingPhase,
    next_phase: MeetingPhase,
    event_kind: &str,
    session_offset_ns: Option<u64>,
) -> Result<(), StoreError> {
    append_event_with_details(
        transaction,
        session_id,
        sequence,
        prior_phase,
        next_phase,
        event_kind,
        session_offset_ns,
        "{}",
    )
}

/// The event log, with room for what the phase pair alone cannot say. Every
/// transition writes through here; `details_json` is an object because the
/// column has always held one.
#[allow(clippy::too_many_arguments)]
fn append_event_with_details(
    transaction: &Transaction<'_>,
    session_id: MeetingSessionId,
    sequence: u64,
    prior_phase: MeetingPhase,
    next_phase: MeetingPhase,
    event_kind: &str,
    session_offset_ns: Option<u64>,
    details_json: &str,
) -> Result<(), StoreError> {
    transaction.execute(
        "INSERT INTO meeting_session_events (
            session_id, sequence, prior_phase, next_phase, event_kind, observed_at_utc_ms,
            session_offset_ns, details_json
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
        params![
            id(session_id),
            to_i64(sequence)?,
            phase_db(prior_phase),
            phase_db(next_phase),
            event_kind,
            utc_now_ms(),
            optional_i64(session_offset_ns)?,
            details_json,
        ],
    )?;
    Ok(())
}

/// Why a meeting entered recovery, as the event ledger keeps it. `prior_phase`
/// is the phase the interrupted launch died in, written in the same spelling
/// the phase column uses.
fn recovery_details(prior_phase: MeetingPhase) -> String {
    format!(r#"{{"prior_phase":"{}"}}"#, phase_db(prior_phase))
}

/// Whether the meeting's notes are written for the transcript it has now: a
/// current revision with content, read from its current transcript.
fn has_notes_for_current_transcript(
    connection: &Connection,
    session_id: MeetingSessionId,
) -> Result<bool, StoreError> {
    Ok(connection.query_row(
        "SELECT EXISTS(
             SELECT 1 FROM meeting_artifact_revisions a
               JOIN meeting_sessions s ON s.id = a.session_id
              WHERE a.session_id = ?1 AND a.state = 'current'
                AND a.content_json IS NOT NULL
                AND a.transcript_revision_id = s.current_transcript_revision_id)",
        params![id(session_id)],
        |row| row.get(0),
    )?)
}

/* --------------------------------------------------- meetings-list helpers */

/// The one artifact revision every reader of a meeting's ledger or notes
/// quotes, for the session under join alias `m`: the newest revision that
/// carries a ledger, a current one before one written against an earlier
/// transcript; with no ledger in any of them, the newest notes, current first.
/// The Mac's `readableLedger` picks the same ledger. An edit marks every
/// revision out of date without unwriting it, so the reading, and the loop
/// states keyed by ids derived from its words, stay until a rewrite lands.
/// Interpolated at every JSON path, so the headline, summary and threads one
/// row shows never come from two revisions.
macro_rules! readable_artifact {
    ($column:literal) => {
        concat!(
            "SELECT a.",
            $column,
            " FROM meeting_artifact_revisions a
              WHERE a.session_id = m.id
                AND a.state IN ('current', 'out_of_date')
                AND a.content_json IS NOT NULL
              ORDER BY json_type(a.content_json, '$.ledger') IS 'object' DESC,
                       a.state = 'current' DESC,
                       a.generated_at_utc_ms DESC, a.rowid DESC
              LIMIT 1"
        )
    };
}

const READABLE_ARTIFACT_CONTENT: &str = readable_artifact!("content_json");
const READABLE_ARTIFACT_ID: &str = readable_artifact!("artifact_id");

/// What one page row reads back before the per-session facts are attached.
struct ListedSessionRow {
    session: String,
    title: String,
    phase: String,
    created_at_utc_ms: i64,
    processing_status: String,
    recorded_duration_ns: Option<i64>,
    ledger_headline: Option<String>,
    summary_text: Option<String>,
    has_transcript: bool,
    ledger_threads: Option<String>,
    preflight_json: String,
}

/// The two fields of a stored ledger thread the outcome bar counts.
#[derive(serde::Deserialize)]
struct ListedLedgerThread {
    state: LedgerThreadState,
    substantive: bool,
}

/// The outcome bar of one stored ledger, read from its `$.ledger.threads`.
/// Nil when there is no ledger or it no longer reads as threads.
fn listed_outcomes(threads: Option<&str>) -> Option<LedgerOutcomeCounts> {
    threads
        .and_then(|threads| decode_json::<Vec<ListedLedgerThread>>(threads).ok())
        .map(|threads| {
            LedgerOutcomeCounts::tally(
                threads
                    .into_iter()
                    .map(|thread| (thread.state, thread.substantive)),
            )
        })
}

/// The stored state each list filter selects. `processing_status` holds the
/// serde JSON of `ProcessingStatus`, so its tag is read with `json_extract`
/// rather than matched as a bare string. Interpolated inside parentheses by the
/// caller, which is what keeps the `OR` arms from swallowing the cursor bound.
const fn status_predicate(filter: MeetingStatusFilter) -> &'static str {
    match filter {
        MeetingStatusFilter::Any => "1",
        MeetingStatusFilter::Ready => {
            "m.phase = 'review_ready'
                 AND json_extract(m.processing_status, '$.kind') = 'succeeded'"
        }
        MeetingStatusFilter::Processing => {
            "m.phase IN ('processing', 'stopping')
                 OR json_extract(m.processing_status, '$.kind') IN ('pending', 'running')"
        }
        MeetingStatusFilter::Failed => {
            "m.phase = 'recovery_required'
                 OR json_extract(m.processing_status, '$.kind') IN ('failed', 'cancelled')"
        }
    }
}

/// `needle` as a LIKE substring pattern, with the wildcards a title may
/// legitimately contain escaped so a typed `%` matches a literal `%`.
/// SQLite's LIKE folds case for ASCII only; a non-ASCII title matches on the
/// characters as typed.
fn like_contains(needle: &str) -> String {
    let mut pattern = String::with_capacity(needle.len() + 2);
    pattern.push('%');
    for character in needle.chars() {
        if matches!(character, '\\' | '%' | '_') {
            pattern.push('\\');
        }
        pattern.push(character);
    }
    pattern.push('%');
    pattern
}

/// Diarized speaker labels for one meeting, merged-away speakers excluded
/// because a merged speaker is no longer a person in the room.
fn speaker_labels_for_session(
    connection: &Connection,
    session_id: MeetingSessionId,
) -> Result<Vec<String>, StoreError> {
    let mut statement = connection.prepare(
        "SELECT display_name FROM meeting_speakers
         WHERE session_id = ?1 AND merged_into_speaker_id IS NULL
         ORDER BY display_name",
    )?;
    let rows = statement.query_map(params![id(session_id)], |row| row.get::<_, String>(0))?;
    rows.collect::<Result<Vec<_>, _>>().map_err(Into::into)
}

/// The one line a list row shows under the title, and which of the three real
/// sources it came from. The ledger headline is the news of the meeting, so it
/// wins; the notes summary's first sentence is the next best; a transcript with
/// no prose yet reports its own size rather than nothing.
fn row_headline(
    connection: &Connection,
    session_id: MeetingSessionId,
    ledger_headline: Option<&str>,
    summary_text: Option<&str>,
    has_transcript: bool,
) -> Result<MeetingHistoryHeadline, StoreError> {
    if let Some(text) = ledger_headline
        .map(str::trim)
        .filter(|text| !text.is_empty())
    {
        return Ok(MeetingHistoryHeadline::Ledger {
            text: text.to_string(),
        });
    }
    if let Some(text) = summary_text
        .map(first_sentence)
        .filter(|text| !text.is_empty())
    {
        return Ok(MeetingHistoryHeadline::Summary { text });
    }
    if !has_transcript {
        return Ok(MeetingHistoryHeadline::None);
    }
    let words = transcript_word_count(connection, session_id)?;
    Ok(if words == 0 {
        MeetingHistoryHeadline::None
    } else {
        MeetingHistoryHeadline::Words { words }
    })
}

/// The summary's first sentence, which is all of it a one-line row can carry.
/// Cuts after the first `.`, `!` or `?` that whitespace follows, keeping the
/// terminator; a summary written as one unpunctuated line comes back whole.
/// Slicing on those ASCII bytes is always a char boundary.
fn first_sentence(text: &str) -> String {
    let trimmed = text.trim();
    let bytes = trimmed.as_bytes();
    for (index, byte) in bytes.iter().enumerate() {
        if !matches!(byte, b'.' | b'!' | b'?') {
            continue;
        }
        match bytes.get(index + 1) {
            None => break,
            Some(next) if next.is_ascii_whitespace() => return trimmed[..=index].to_string(),
            Some(_) => {}
        }
    }
    trimmed.to_string()
}

/// How long a derived title is allowed to be. A title is read at a glance in a
/// list row, so it stops being one somewhere around here.
const MAX_DERIVED_TITLE_CHARS: usize = 64;

/// A title read out of a meeting's own headline: its first sentence, in
/// sentence case, without the full stop, cut at a word boundary if the
/// sentence runs long.
///
/// `None` when the headline yields nothing a person would recognise as a
/// title — which is how a meeting with no speech in it keeps the name it was
/// born with rather than being given an empty one.
fn derived_title(headline: &str) -> Option<String> {
    let sentence = first_sentence(headline);
    let trimmed = sentence.trim_end_matches(['.', '!', '?', ' ']).trim();
    if trimmed.is_empty() {
        return None;
    }
    // "The meeting addressed X" is a summary line; X is the title.
    let trimmed = title::topic(trimmed);
    let cut = shortened_to_words(trimmed, MAX_DERIVED_TITLE_CHARS);
    let mut characters = cut.chars();
    let first = characters.next()?;
    // Sentence case: the first letter is the app's, the rest is the meeting's.
    // Upper-casing one character can widen it, so the capacity is a hint.
    let mut title = String::with_capacity(cut.len() + 3);
    title.extend(first.to_uppercase());
    title.push_str(characters.as_str());
    Some(title)
}

/// Give a meeting still under the manual default the title its `headline`
/// reads as, inside the caller's transaction. See
/// [`MeetingStore::derive_title_from_headline`].
fn derive_title_in(
    transaction: &Transaction<'_>,
    session_id: MeetingSessionId,
    headline: &str,
) -> Result<Option<OperationReceipt>, StoreError> {
    let Some(title) = derived_title(headline) else {
        return Ok(None);
    };
    let current = session_row(transaction, session_id)?;
    if title == current.title {
        return Ok(None);
    }
    // Replaceable: a name Sona made up at the start, or the title this same
    // pass wrote from an earlier revision of the notes. Anything else is a
    // person's or a calendar's answer.
    let sona_wrote_it = (title::is_placeholder(&current.title)
        && calendar_title(transaction, session_id)?.as_deref() != Some(current.title.trim()))
        || last_derived_title(transaction, session_id)?.as_deref() == Some(&current.title);
    if !sona_wrote_it {
        return Ok(None);
    }
    let next_revision = current.revision.checked_add(1).ok_or(StoreError::Corrupt)?;
    let now = utc_now_ms();
    transaction.execute(
        "UPDATE meeting_sessions SET title = ?1, revision = ?2 WHERE id = ?3",
        params![title, to_i64(next_revision)?, id(session_id)],
    )?;
    rebuild_search_documents_in(transaction, session_id)?;
    // The event log is where a receipt's details live in this store, and
    // the receipt's `new_revision` is the sequence that reads them back.
    append_event_with_details(
        transaction,
        session_id,
        next_revision,
        current.phase,
        current.phase,
        "title_derived",
        None,
        &encode_json(&serde_json::json!({
            "source": "summary_headline",
            "headline": headline.trim(),
            "from": current.title,
            "to": title,
        }))?,
    )?;
    let receipt = OperationReceipt {
        schema_version: STORE_SCHEMA_VERSION,
        operation_id: MeetingOperationId::new(),
        session_id: Some(session_id),
        // Nobody asked for this one: the notes it was read off did.
        actor: OperationActor::System,
        command: MeetingCommandKind::TitleSet,
        expected_revision: current.revision,
        from_phase: Some(current.phase),
        to_phase: Some(current.phase),
        requested_at_utc_ms: now,
        committed_at_utc_ms: Some(now),
        result: OperationResult::Committed,
        reason_codes: Vec::new(),
        new_revision: Some(next_revision),
        effect_ids: vec![title],
    };
    insert_operation_receipt(transaction, &receipt, now)?;
    Ok(Some(receipt))
}

/// The title of the calendar event this meeting was recorded for, if any. An
/// event that is itself called "Zoom meeting" is the calendar's answer, not a
/// placeholder.
fn calendar_title(
    connection: &Connection,
    session_id: MeetingSessionId,
) -> Result<Option<String>, StoreError> {
    let event_json: Option<String> = connection
        .query_row(
            "SELECT event_json FROM meeting_calendar_facts WHERE session_id = ?1",
            params![id(session_id)],
            |row| row.get(0),
        )
        .optional()?;
    Ok(event_json
        .and_then(|json| serde_json::from_str::<serde_json::Value>(&json).ok())
        .and_then(|event| Some(event.get("title")?.as_str()?.trim().to_string())))
}

/// The title this meeting last got from its notes, unless somebody has set
/// one since: a `title_set` after the last `title_derived` ends the claim,
/// even when it types the same words back.
fn last_derived_title(
    connection: &Connection,
    session_id: MeetingSessionId,
) -> Result<Option<String>, StoreError> {
    let latest: Option<(String, String)> = connection
        .query_row(
            "SELECT event_kind, details_json FROM meeting_session_events
             WHERE session_id = ?1 AND event_kind IN ('title_derived', 'title_set')
             ORDER BY sequence DESC LIMIT 1",
            params![id(session_id)],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;
    Ok(latest
        .filter(|(kind, _)| kind == "title_derived")
        .and_then(|(_, details)| serde_json::from_str::<serde_json::Value>(&details).ok())
        .and_then(|details| details.get("to")?.as_str().map(str::to_string)))
}

/// `text` cut to at most `limit` characters, on a word boundary when there is
/// one to cut on. No ellipsis: a shortened title is still a title, not a
/// truncated sentence.
const DANGLING_TITLE_ENDINGS: &[&str] = &[
    "the", "a", "an", "for", "to", "of", "with", "and", "or", "but", "in", "on", "at", "by",
    "from", "as", "into", "over", "about", "that", "which", "who", "says", "said", "is", "are",
    "was", "were", "will", "be", "their", "his", "her", "its", "our", "your", "this", "these",
];

fn shortened_to_words(text: &str, limit: usize) -> &str {
    let Some((end, _)) = text.char_indices().nth(limit) else {
        return text;
    };
    let head = &text[..end];
    // Prefer a natural clause boundary inside the budget before cutting mid-clause.
    let min_clause_bytes = 20;
    let clause_cut = [
        ", and ", ", with ", ", while ", ", but ", "; ", ": ", " — ", " – ",
    ]
    .iter()
    .filter_map(|mark| head.rfind(mark))
    .filter(|&index| index >= min_clause_bytes)
    .max();
    let mut cut = match clause_cut {
        Some(index) => head[..index]
            .trim_end_matches([',', ';', ':', '-', '—', '–'])
            .trim(),
        None => match head.rfind(char::is_whitespace) {
            Some(space) => head[..space]
                .trim_end_matches([',', ';', ':', '-', '—', '–'])
                .trim(),
            None => head,
        },
    };
    // Never end a truncated title on a dangling article/preposition/conjunction.
    while let Some(space) = cut.rfind(char::is_whitespace) {
        let last = cut[space + 1..]
            .trim_matches(|ch: char| !ch.is_alphanumeric())
            .to_ascii_lowercase();
        if !DANGLING_TITLE_ENDINGS.contains(&last.as_str()) {
            break;
        }
        let shorter = cut[..space]
            .trim_end_matches([',', ';', ':', '-', '—', '–'])
            .trim();
        if shorter.is_empty() {
            break;
        }
        cut = shorter;
    }
    cut
}

/// Words in the current transcript, whitespace-delimited, with editor
/// replacements applied and removed segments dropped. Runs only for a row whose
/// line two has no generated prose to show, so a page of finished meetings
/// never reads a transcript at all.
fn transcript_word_count(
    connection: &Connection,
    session_id: MeetingSessionId,
) -> Result<u32, StoreError> {
    let mut statement = connection.prepare(
        "SELECT COALESCE((SELECT e.replacement_text FROM meeting_segment_edits e
                           WHERE e.segment_id = s.segment_id
                           ORDER BY e.edit_sequence DESC LIMIT 1), s.base_text)
         FROM meeting_sessions m
         JOIN meeting_transcript_segments s
           ON s.transcript_revision_id = m.current_transcript_revision_id
         WHERE m.id = ?1
           AND COALESCE((SELECT e.removed FROM meeting_segment_edits e
                          WHERE e.segment_id = s.segment_id
                          ORDER BY e.edit_sequence DESC LIMIT 1), 0) = 0",
    )?;
    let mut rows = statement.query(params![id(session_id)])?;
    let mut words: u32 = 0;
    while let Some(row) = rows.next()? {
        let text: String = row.get(0)?;
        words = words
            .saturating_add(u32::try_from(text.split_whitespace().count()).unwrap_or(u32::MAX));
    }
    Ok(words)
}

fn source_snapshots(
    connection: &Connection,
    session_id: MeetingSessionId,
) -> Result<Vec<MeetingSourceSnapshot>, StoreError> {
    let mut statement = connection.prepare(
        "SELECT track_id, source_kind, required, format_json, health, last_offset_ns,
                (SELECT COUNT(*) FROM meeting_source_gaps g WHERE g.track_id = t.track_id)
         FROM meeting_source_tracks t WHERE session_id = ?1 ORDER BY source_kind",
    )?;
    let rows = statement.query_map(params![id(session_id)], |row| {
        let required: i64 = row.get(2)?;
        let format: Option<String> = row.get(3)?;
        let last_offset: Option<i64> = row.get(5)?;
        let gap_count: i64 = row.get(6)?;
        Ok(MeetingSourceSnapshot {
            track_id: Some(SourceTrackId::from_uuid(
                parse_uuid(&row.get::<_, String>(0)?).map_err(to_sql_error)?,
            )),
            source_kind: source_kind_from_db(&row.get::<_, String>(1)?).map_err(to_sql_error)?,
            required: required != 0,
            availability: SourceAvailability::Available,
            health: decode_json(&row.get::<_, String>(4)?).map_err(to_sql_error)?,
            format: format
                .map(|value| decode_json(&value))
                .transpose()
                .map_err(to_sql_error)?,
            last_durable_offset_ns: last_offset
                .map(from_i64)
                .transpose()
                .map_err(to_sql_error)?,
            gap_count: u64::try_from(gap_count).map_err(|_| to_sql_error(StoreError::Corrupt))?,
        })
    })?;
    rows.collect::<Result<Vec<_>, _>>().map_err(Into::into)
}

fn derive_completeness(
    connection: &Connection,
    session_id: MeetingSessionId,
    sources: &[MeetingSourceSnapshot],
) -> Result<CaptureCompleteness, StoreError> {
    let window_count: i64 = connection.query_row(
        "SELECT COUNT(*) FROM meeting_capture_windows WHERE session_id = ?1",
        params![id(session_id)],
        |row| row.get(0),
    )?;
    if window_count == 0 {
        return Ok(CaptureCompleteness::NotStarted);
    }
    // `Healthy` is granted by the packet that reached the disk and taken away
    // by the first loss; nothing at the seal changes it, so a sealed meeting
    // is as complete as it was live. `Degraded` and `Failed` are not, and
    // neither is `Starting`, which means no audio ever landed.
    if sources.iter().any(|source| {
        source.health != SourceHealth::Healthy || source.last_durable_offset_ns.is_none()
    }) {
        return Ok(CaptureCompleteness::Partial);
    }
    // A lane the plan asked for that never opened is audio the meeting set
    // out to record and does not have. A lane it never asked for is not
    // missing: an import and a microphone-only recording have one lane.
    let unopened_lanes: i64 = connection.query_row(
        "SELECT COUNT(*)
           FROM meeting_sessions s
           JOIN meeting_run_plans p ON p.plan_id = s.successful_plan_id,
                json_each(p.canonical_plan_json, '$.requested_sources') requested
          WHERE s.id = ?1
            AND NOT EXISTS (
                SELECT 1 FROM meeting_source_tracks t
                 WHERE t.session_id = s.id AND t.source_kind = requested.value
            )",
        params![id(session_id)],
        |row| row.get(0),
    )?;
    if unopened_lanes > 0 {
        return Ok(CaptureCompleteness::Partial);
    }
    // `gap_count` counts every interval a lane reported, including the one
    // between the session's start and that lane's first buffer: two devices
    // cannot be handed the same instant, so counting startup latency as lost
    // audio would make `Complete` unreachable for every multi-source meeting
    // and teach a reader to ignore the word. A gap that closes at or before a
    // lane's first delivered audio is that latency and is already visible as a
    // gap, and a pause is silence the operator asked for; anything else is
    // audio the meeting was recording and lost.
    let lost_gaps: i64 = connection.query_row(
        "SELECT COUNT(*) FROM meeting_source_gaps g
           JOIN meeting_source_tracks t ON t.track_id = g.track_id
          WHERE t.session_id = ?1
            AND g.reason <> ?2
            AND NOT (
                 g.end_offset_ns IS NOT NULL
                 AND t.first_offset_ns IS NOT NULL
                 AND g.end_offset_ns <= t.first_offset_ns
            )",
        params![id(session_id), encode_json(&SourceGapReason::Paused)?],
        |row| row.get(0),
    )?;
    if lost_gaps > 0 {
        return Ok(CaptureCompleteness::Partial);
    }
    let open_windows: i64 = connection.query_row(
        "SELECT COUNT(*) FROM meeting_capture_windows WHERE session_id = ?1 AND end_offset_ns IS NULL",
        params![id(session_id)],
        |row| row.get(0),
    )?;
    if open_windows > 0 {
        return Ok(CaptureCompleteness::Partial);
    }
    Ok(CaptureCompleteness::Complete)
}

fn allowed_actions(phase: MeetingPhase) -> Vec<AllowedMeetingAction> {
    match phase {
        MeetingPhase::Preflight => vec![
            AllowedMeetingAction::RefreshPreflight,
            AllowedMeetingAction::CancelPreflight,
            AllowedMeetingAction::Start,
        ],
        MeetingPhase::Starting
        | MeetingPhase::CapturingRecording
        | MeetingPhase::CapturingPausing
        | MeetingPhase::CapturingResuming => vec![
            AllowedMeetingAction::Pause,
            AllowedMeetingAction::Stop,
            AllowedMeetingAction::Discard,
        ],
        MeetingPhase::CapturingPaused => vec![
            AllowedMeetingAction::Resume,
            AllowedMeetingAction::Stop,
            AllowedMeetingAction::Discard,
            AllowedMeetingAction::Edit,
        ],
        MeetingPhase::Stopping | MeetingPhase::Processing => vec![AllowedMeetingAction::Discard],
        MeetingPhase::ReviewReady => vec![
            AllowedMeetingAction::Edit,
            AllowedMeetingAction::Regenerate,
            AllowedMeetingAction::Export,
            AllowedMeetingAction::Delete,
        ],
        MeetingPhase::RecoveryRequired => vec![
            AllowedMeetingAction::FinalizePartial,
            AllowedMeetingAction::Discard,
            AllowedMeetingAction::Delete,
        ],
        MeetingPhase::Deleting => Vec::new(),
    }
}

fn track_snapshots(
    connection: &Connection,
    session_id: MeetingSessionId,
) -> Result<Vec<MeetingTrackSnapshot>, StoreError> {
    let mut statement = connection.prepare(
        "SELECT t.track_id, t.source_kind, t.format_json, t.first_offset_ns, t.last_offset_ns,
                (SELECT COUNT(*) FROM meeting_track_records r WHERE r.track_id = t.track_id)
         FROM meeting_source_tracks t WHERE t.session_id = ?1 ORDER BY t.source_kind",
    )?;
    let rows = statement.query_map(params![id(session_id)], |row| {
        let format: Option<String> = row.get(2)?;
        let first: Option<i64> = row.get(3)?;
        let last: Option<i64> = row.get(4)?;
        let count: i64 = row.get(5)?;
        Ok(MeetingTrackSnapshot {
            track_id: SourceTrackId::from_uuid(
                parse_uuid(&row.get::<_, String>(0)?).map_err(to_sql_error)?,
            ),
            source_kind: source_kind_from_db(&row.get::<_, String>(1)?).map_err(to_sql_error)?,
            format: format
                .map(|value| decode_json(&value))
                .transpose()
                .map_err(to_sql_error)?,
            first_offset_ns: first.map(from_i64).transpose().map_err(to_sql_error)?,
            last_offset_ns: last.map(from_i64).transpose().map_err(to_sql_error)?,
            durable_record_count: u64::try_from(count)
                .map_err(|_| to_sql_error(StoreError::Corrupt))?,
        })
    })?;
    rows.collect::<Result<Vec<_>, _>>().map_err(Into::into)
}

fn gaps_for_session(
    connection: &Connection,
    session_id: MeetingSessionId,
) -> Result<Vec<SourceGap>, StoreError> {
    let mut statement = connection.prepare(
        "SELECT g.track_id, g.source_epoch, g.start_offset_ns, g.end_offset_ns, g.reason, g.dropped_frames
         FROM meeting_source_gaps g JOIN meeting_source_tracks t ON t.track_id = g.track_id
         WHERE t.session_id = ?1 ORDER BY g.gap_id",
    )?;
    let rows = statement.query_map(params![id(session_id)], |row| {
        let epoch: i64 = row.get(1)?;
        let start: Option<i64> = row.get(2)?;
        let end: Option<i64> = row.get(3)?;
        let dropped: Option<i64> = row.get(5)?;
        Ok(SourceGap {
            track_id: SourceTrackId::from_uuid(
                parse_uuid(&row.get::<_, String>(0)?).map_err(to_sql_error)?,
            ),
            epoch: SourceEpoch::new(
                u64::try_from(epoch).map_err(|_| to_sql_error(StoreError::Corrupt))?,
            ),
            start_offset_ns: start.map(from_i64).transpose().map_err(to_sql_error)?,
            end_offset_ns: end.map(from_i64).transpose().map_err(to_sql_error)?,
            reason: decode_json(&row.get::<_, String>(4)?).map_err(to_sql_error)?,
            dropped_frames: dropped.map(from_i64).transpose().map_err(to_sql_error)?,
        })
    })?;
    rows.collect::<Result<Vec<_>, _>>().map_err(Into::into)
}

fn speakers_for_session(
    connection: &Connection,
    session_id: MeetingSessionId,
) -> Result<Vec<MeetingSpeaker>, StoreError> {
    let mut statement = connection.prepare(
        "SELECT speaker_id, source_kind, display_name, revision FROM meeting_speakers WHERE session_id = ?1 ORDER BY display_name",
    )?;
    let rows = statement.query_map(params![id(session_id)], |row| {
        let revision: i64 = row.get(3)?;
        Ok(MeetingSpeaker {
            speaker_id: SpeakerId::from_uuid(
                parse_uuid(&row.get::<_, String>(0)?).map_err(to_sql_error)?,
            ),
            session_id,
            source_kind: source_kind_from_db(&row.get::<_, String>(1)?).map_err(to_sql_error)?,
            display_name: row.get(2)?,
            revision: u64::try_from(revision).map_err(|_| to_sql_error(StoreError::Corrupt))?,
        })
    })?;
    rows.collect::<Result<Vec<_>, _>>().map_err(Into::into)
}

pub(crate) fn effective_segments_for_session(
    connection: &Connection,
    session_id: MeetingSessionId,
) -> Result<Vec<EffectiveTranscriptSegment>, StoreError> {
    let mut statement = connection.prepare(
        "SELECT s.segment_id, s.transcript_revision_id, s.track_id, s.ordinal, s.start_offset_ns,
                s.end_offset_ns, s.speaker_id, s.base_text, s.confidence_milli,
                e.replacement_text, e.removed, e.edit_sequence,
                COALESCE(a.speaker_id, s.speaker_id),
                COALESCE(a.assignment_kind,
                    CASE t.source_kind WHEN 'microphone' THEN 'local_speaker' ELSE 'unknown' END)
         FROM meeting_sessions m
         JOIN meeting_transcript_segments s
           ON s.transcript_revision_id = m.current_transcript_revision_id
         JOIN meeting_source_tracks t ON t.track_id = s.track_id
         LEFT JOIN meeting_diarization_assignments a
           ON a.generation_id = m.current_diarization_generation_id AND a.segment_id = s.segment_id
         LEFT JOIN meeting_segment_edits e ON e.segment_id = s.segment_id
             AND e.edit_sequence = (SELECT MAX(edit_sequence) FROM meeting_segment_edits WHERE segment_id = s.segment_id)
         WHERE m.id = ?1 ORDER BY s.start_offset_ns, s.ordinal",
    )?;
    let rows = statement.query_map(params![id(session_id)], |row| {
        let ordinal: i64 = row.get(3)?;
        let start: i64 = row.get(4)?;
        let end: i64 = row.get(5)?;
        let confidence: Option<i64> = row.get(8)?;
        let edit_sequence: Option<i64> = row.get(11)?;
        Ok(EffectiveTranscriptSegment {
            base: TranscriptSegment {
                segment_id: TranscriptSegmentId::from_uuid(
                    parse_uuid(&row.get::<_, String>(0)?).map_err(to_sql_error)?,
                ),
                transcript_revision_id: TranscriptRevisionId::from_uuid(
                    parse_uuid(&row.get::<_, String>(1)?).map_err(to_sql_error)?,
                ),
                track_id: SourceTrackId::from_uuid(
                    parse_uuid(&row.get::<_, String>(2)?).map_err(to_sql_error)?,
                ),
                ordinal: u64::try_from(ordinal).map_err(|_| to_sql_error(StoreError::Corrupt))?,
                start_offset_ns: from_i64(start).map_err(to_sql_error)?,
                end_offset_ns: from_i64(end).map_err(to_sql_error)?,
                speaker_id: SpeakerId::from_uuid(
                    parse_uuid(&row.get::<_, String>(6)?).map_err(to_sql_error)?,
                ),
                text: row.get(7)?,
                confidence_milli: confidence
                    .map(|value| {
                        u16::try_from(value).map_err(|_| to_sql_error(StoreError::Corrupt))
                    })
                    .transpose()?,
            },
            replacement_text: row.get(9)?,
            removed: row.get::<_, Option<i64>>(10)?.unwrap_or(0) != 0,
            edit_revision: edit_sequence
                .map(|value| u64::try_from(value).map_err(|_| to_sql_error(StoreError::Corrupt)))
                .transpose()?,
            assigned_speaker_id: SpeakerId::from_uuid(
                parse_uuid(&row.get::<_, String>(12)?).map_err(to_sql_error)?,
            ),
            speaker_assignment: speaker_assignment_from_db(&row.get::<_, String>(13)?)
                .map_err(to_sql_error)?,
        })
    })?;
    let mut segments = rows.collect::<Result<Vec<_>, _>>()?;
    transcript_corrections::apply_learned_corrections_in(connection, session_id, &mut segments)?;
    Ok(segments)
}

/// Resolve merged speaker ids once at the store boundary. Analytics and every
/// prompt built from it therefore share the same canonical identity.
fn canonical_speaker_ids(
    connection: &Connection,
    session_id: MeetingSessionId,
) -> Result<HashMap<SpeakerId, SpeakerId>, StoreError> {
    let mut statement = connection.prepare(
        "SELECT speaker_id, merged_into_speaker_id FROM meeting_speakers
         WHERE session_id = ?1",
    )?;
    let rows = statement.query_map(params![id(session_id)], |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, Option<String>>(1)?))
    })?;
    let mut parent_by_speaker = HashMap::new();
    for row in rows {
        let (speaker_id, merged_into) = row?;
        let speaker_id = SpeakerId::from_uuid(parse_uuid(&speaker_id)?);
        let merged_into = merged_into
            .map(|raw| parse_uuid(&raw).map(SpeakerId::from_uuid))
            .transpose()?;
        parent_by_speaker.insert(speaker_id, merged_into);
    }

    let mut canonical_ids = HashMap::new();
    for source in parent_by_speaker.keys().copied().collect::<Vec<_>>() {
        let mut path = Vec::new();
        let mut current = source;
        while let Some(Some(parent)) = parent_by_speaker.get(&current) {
            if path.contains(&current) {
                return Err(StoreError::Corrupt);
            }
            path.push(current);
            current = *parent;
        }
        for speaker_id in path {
            canonical_ids.insert(speaker_id, current);
        }
        canonical_ids.insert(source, current);
    }
    Ok(canonical_ids)
}

/// The canonical transcript as speaker-attributed utterances. Speaker identity
/// follows the current diarization assignment, and edited text replaces the
/// recognizer's, so metrics describe the transcript a person actually reads.
fn analytics_segments_in(
    connection: &Connection,
    session_id: MeetingSessionId,
) -> Result<Vec<AnalyticsSegment>, StoreError> {
    let mut segments: Vec<AnalyticsSegment> =
        effective_segments_for_session(connection, session_id)?
            .into_iter()
            .filter(|segment| !segment.removed)
            .map(|segment| AnalyticsSegment {
                segment_id: segment.base.segment_id,
                speaker_id: segment.assigned_speaker_id,
                start_offset_ns: segment.base.start_offset_ns,
                end_offset_ns: segment.base.end_offset_ns,
                text: segment.replacement_text.unwrap_or(segment.base.text),
            })
            .collect();
    let canonical_ids = canonical_speaker_ids(connection, session_id)?;
    for segment in &mut segments {
        if let Some(canonical_id) = canonical_ids.get(&segment.speaker_id) {
            segment.speaker_id = *canonical_id;
        }
    }
    Ok(segments)
}

fn speaker_display_names_in(
    connection: &Connection,
    session_id: MeetingSessionId,
    canonical_ids: &HashMap<SpeakerId, SpeakerId>,
) -> Result<HashMap<SpeakerId, String>, StoreError> {
    let mut statement = connection.prepare(
        "SELECT speaker_id, display_name FROM meeting_speakers
         WHERE session_id = ?1",
    )?;
    let rows = statement.query_map(params![id(session_id)], |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
    })?;
    let mut display_names = HashMap::new();
    for row in rows {
        let (speaker_id, display_name) = row?;
        display_names.insert(SpeakerId::from_uuid(parse_uuid(&speaker_id)?), display_name);
    }
    let mut names = HashMap::new();
    for (&speaker_id, display_name) in &display_names {
        let canonical_id = canonical_ids
            .get(&speaker_id)
            .copied()
            .unwrap_or(speaker_id);
        let canonical_name = display_names
            .get(&canonical_id)
            .cloned()
            .unwrap_or_else(|| display_name.clone());
        names.insert(canonical_id, canonical_name);
    }
    Ok(names)
}

/// Who says each line of a meeting's transcript now, by the name that voice
/// has now, and what the line says: what a stored ledger's receipts are
/// named from as it is read, so a speaker renamed or merged after the ledger
/// was written reads on every row the ledger feeds the way it reads in the
/// transcript.
struct ReceiptSpeakers {
    lines: HashMap<TranscriptSegmentId, SpokenLine>,
    speaker_names: HashMap<SpeakerId, String>,
}

impl ReceiptSpeakers {
    /// Removed lines stay in: a line removed after the ledger was written
    /// was still said by the voice it is assigned to. A line reads the way
    /// the notes read it, with its edit and learned corrections.
    fn read(connection: &Connection, session_id: MeetingSessionId) -> Result<Self, StoreError> {
        let canonical_ids = canonical_speaker_ids(connection, session_id)?;
        let transcript = effective_segments_for_session(connection, session_id)?;
        Self::over(connection, session_id, &transcript, &canonical_ids)
    }

    fn over(
        connection: &Connection,
        session_id: MeetingSessionId,
        transcript: &[EffectiveTranscriptSegment],
        canonical_ids: &HashMap<SpeakerId, SpeakerId>,
    ) -> Result<Self, StoreError> {
        let lines = transcript
            .iter()
            .map(|segment| {
                let speaker = canonical_ids
                    .get(&segment.assigned_speaker_id)
                    .copied()
                    .unwrap_or(segment.assigned_speaker_id);
                let text = segment
                    .replacement_text
                    .as_deref()
                    .unwrap_or(&segment.base.text);
                let line = SpokenLine {
                    speaker,
                    folded: fold(text),
                };
                (segment.base.segment_id, line)
            })
            .collect();
        Ok(Self {
            lines,
            speaker_names: speaker_display_names_in(connection, session_id, canonical_ids)?,
        })
    }

    fn name(&self, ledger: &mut MeetingLedger) {
        rename_receipt_speakers(ledger, &self.lines, &self.speaker_names);
    }

    /// Names each action item's owner by the voice that took it on, as that
    /// voice is named now. An owner the cited words say is the meeting's own
    /// word and stays. One they do not say was read off the voice committing
    /// in them, "I'll send it", so it reads by that voice's name now: the one
    /// voice committing there, or of several the one whose name is the owner.
    /// A voice in `my_labels` is the user's and reads as `me`.
    fn name_owners(&self, items: &mut [MeetingActionItem], my_labels: &[String], me: &str) {
        for item in items {
            if item.owner_edited {
                continue;
            }
            let Some(owner) = item.owner_text.as_deref() else {
                continue;
            };
            let Some(lines) = item
                .text
                .citations
                .iter()
                .map(|citation| self.lines.get(&citation.segment_id))
                .collect::<Option<Vec<_>>>()
            else {
                continue;
            };
            let owner_words = normalized_words(owner);
            let say_owner = |text: &str| says_words(&normalized_words(text), &owner_words);
            if lines.iter().any(|line| say_owner(&line.folded)) {
                continue;
            }
            let mut voices = Vec::new();
            for line in lines {
                if commits(&normalized_words(&line.folded)) && !voices.contains(&line.speaker) {
                    voices.push(line.speaker);
                }
            }
            let name_of = |voice: &SpeakerId| self.speaker_names.get(voice);
            let voice = match voices.as_slice() {
                [voice] => Some(voice),
                _ => voices
                    .iter()
                    .find(|&voice| name_of(voice).is_some_and(|name| say_owner(name))),
            };
            let Some(name) = voice.and_then(name_of) else {
                continue;
            };
            item.owner_text = Some(if my_labels.contains(name) {
                me.to_owned()
            } else {
                name.clone()
            });
        }
    }
}

/// A deleted custom choice skips this meeting's rung without changing its body.
fn user_notes_row(
    connection: &Connection,
    session_id: MeetingSessionId,
    default_template: NotesTemplateChoice,
) -> Result<MeetingUserNotes, StoreError> {
    let fallback = custom_templates::existing_choice_in(connection, default_template)?;
    let row: Option<(String, String, i64, i64, Option<String>)> = connection
        .query_row(
            "SELECT body, template_id, note_revision, updated_at_utc_ms, custom_template_id
             FROM meeting_user_notes WHERE session_id = ?1",
            params![id(session_id)],
            |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                ))
            },
        )
        .optional()?;
    let Some((body, template_id, note_revision, updated_at_utc_ms, custom_id)) = row else {
        let mut notes = MeetingUserNotes::empty(session_id, fallback.template);
        notes.custom_template_id = fallback.custom_template_id;
        return Ok(notes);
    };
    let choice = if let Some(custom_id) = custom_id {
        let custom_id = MeetingTemplateId::from_uuid(parse_uuid(&custom_id)?);
        if custom_templates::custom_template_exists_in(connection, custom_id)? {
            NotesTemplateChoice {
                template: MeetingNotesTemplate::from_artifact_template_id(&template_id)
                    .unwrap_or(fallback.template),
                custom_template_id: Some(custom_id),
            }
        } else {
            fallback
        }
    } else {
        MeetingNotesTemplate::from_artifact_template_id(&template_id)
            .map(NotesTemplateChoice::from)
            .unwrap_or(fallback)
    };
    Ok(MeetingUserNotes {
        session_id,
        body,
        template: choice.template,
        custom_template_id: choice.custom_template_id,
        revision: from_i64(note_revision)?,
        updated_at_utc_ms,
    })
}

fn notes_for_session(
    connection: &Connection,
    session_id: MeetingSessionId,
) -> Result<Vec<ManualNote>, StoreError> {
    let mut statement = connection.prepare(
        "SELECT note_id, start_offset_ns, end_offset_ns, body, note_revision, created_at_utc_ms, updated_at_utc_ms
         FROM meeting_notes WHERE session_id = ?1 ORDER BY created_at_utc_ms",
    )?;
    let rows = statement.query_map(params![id(session_id)], |row| {
        let start: Option<i64> = row.get(1)?;
        let end: Option<i64> = row.get(2)?;
        let revision: i64 = row.get(4)?;
        Ok(ManualNote {
            note_id: ManualNoteId::from_uuid(
                parse_uuid(&row.get::<_, String>(0)?).map_err(to_sql_error)?,
            ),
            session_id,
            start_offset_ns: start.map(from_i64).transpose().map_err(to_sql_error)?,
            end_offset_ns: end.map(from_i64).transpose().map_err(to_sql_error)?,
            body: row.get(3)?,
            revision: u64::try_from(revision).map_err(|_| to_sql_error(StoreError::Corrupt))?,
            created_at_utc_ms: row.get(5)?,
            updated_at_utc_ms: row.get(6)?,
        })
    })?;
    rows.collect::<Result<Vec<_>, _>>().map_err(Into::into)
}

pub(in crate::meeting::store) const LOCAL_SPEAKER_LABEL: &str = "Local speaker";

fn source_speaker_for(
    transaction: &Transaction<'_>,
    session_id: MeetingSessionId,
    source_kind: SourceKind,
) -> Result<SpeakerId, StoreError> {
    let display_name = "Unknown speaker";
    named_speaker_for(transaction, session_id, source_kind, display_name)
}

fn named_speaker_for(
    transaction: &Transaction<'_>,
    session_id: MeetingSessionId,
    source_kind: SourceKind,
    display_name: &str,
) -> Result<SpeakerId, StoreError> {
    let existing: Option<String> = transaction
        .query_row(
            "SELECT speaker_id FROM meeting_speakers
             WHERE session_id = ?1 AND source_kind = ?2 AND display_name = ?3
               AND merged_into_speaker_id IS NULL
             ORDER BY speaker_id LIMIT 1",
            params![id(session_id), source_kind.as_str(), display_name],
            |row| row.get(0),
        )
        .optional()?;
    if let Some(existing) = existing {
        return Ok(SpeakerId::from_uuid(parse_uuid(&existing)?));
    }
    let speaker_id = SpeakerId::new();
    transaction.execute(
        "INSERT INTO meeting_speakers (
            speaker_id, session_id, source_kind, display_name, revision, merged_into_speaker_id
         ) VALUES (?1, ?2, ?3, ?4, 0, NULL)",
        params![
            id(speaker_id),
            id(session_id),
            source_kind.as_str(),
            display_name,
        ],
    )?;
    Ok(speaker_id)
}

fn artifact_revision_for_key(
    connection: &Connection,
    session_id: MeetingSessionId,
    generation_key: &str,
) -> Result<Option<MeetingArtifactRevision>, StoreError> {
    connection
        .query_row(
            "SELECT a.artifact_id, a.transcript_revision_id, a.input_revision, a.template_id,
                    a.template_version, a.generation_key, a.state, a.content_json,
                    a.generated_at_utc_ms, r.wall_ms, r.audio_ns, r.route
             FROM meeting_artifact_revisions a
             LEFT JOIN meeting_processing_receipts r ON r.artifact_id = a.artifact_id
             WHERE a.session_id = ?1 AND a.generation_key = ?2",
            params![id(session_id), generation_key],
            |row| artifact_revision_from_row(row, session_id),
        )
        .optional()
        .map_err(Into::into)
}

fn artifact_revisions_for_session(
    connection: &Connection,
    session_id: MeetingSessionId,
) -> Result<Vec<MeetingArtifactRevision>, StoreError> {
    let mut statement = connection.prepare(
        "SELECT a.artifact_id, a.transcript_revision_id, a.input_revision, a.template_id,
                a.template_version, a.generation_key, a.state, a.content_json,
                a.generated_at_utc_ms, r.wall_ms, r.audio_ns, r.route
         FROM meeting_artifact_revisions a
         LEFT JOIN meeting_processing_receipts r ON r.artifact_id = a.artifact_id
         WHERE a.session_id = ?1 ORDER BY a.generated_at_utc_ms DESC, a.rowid DESC",
    )?;
    let rows = statement.query_map(params![id(session_id)], |row| {
        artifact_revision_from_row(row, session_id)
    })?;
    rows.collect::<Result<Vec<_>, _>>().map_err(Into::into)
}

fn artifact_revision_from_row(
    row: &rusqlite::Row<'_>,
    session_id: MeetingSessionId,
) -> rusqlite::Result<MeetingArtifactRevision> {
    let input_revision: i64 = row.get(2)?;
    let template_version: i64 = row.get(4)?;
    let content_json: Option<String> = row.get(7)?;
    Ok(MeetingArtifactRevision {
        artifact_id: MeetingArtifactId::from_uuid(
            parse_uuid(&row.get::<_, String>(0)?).map_err(to_sql_error)?,
        ),
        session_id,
        transcript_revision_id: TranscriptRevisionId::from_uuid(
            parse_uuid(&row.get::<_, String>(1)?).map_err(to_sql_error)?,
        ),
        input_revision: from_i64(input_revision).map_err(to_sql_error)?,
        template_id: row.get(3)?,
        template_version: u32::try_from(template_version)
            .map_err(|_| to_sql_error(StoreError::Corrupt))?,
        generation_key: row.get(5)?,
        state: artifact_state_from_db(&row.get::<_, String>(6)?).map_err(to_sql_error)?,
        generated_at_utc_ms: row.get(8)?,
        content: content_json
            .as_deref()
            .map(decode_json)
            .transpose()
            .map_err(to_sql_error)?,
        receipt: processing_speed::receipt_from_columns(row.get(9)?, row.get(10)?, row.get(11)?)
            .map_err(to_sql_error)?,
    })
}

fn question_history_for_session(
    connection: &Connection,
    session_id: MeetingSessionId,
) -> Result<Vec<MeetingAnswer>, StoreError> {
    let mut statement = connection.prepare(
        "SELECT question_id, question_text, scope_json, answer_state, answer_text,
                input_revision, revision, created_at_utc_ms
         FROM meeting_questions WHERE session_id = ?1 ORDER BY created_at_utc_ms",
    )?;
    let rows = statement
        .query_map(params![id(session_id)], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, Option<String>>(4)?,
                row.get::<_, i64>(5)?,
                row.get::<_, i64>(6)?,
                row.get::<_, i64>(7)?,
            ))
        })?
        .collect::<Result<Vec<_>, _>>()?;
    drop(statement);
    rows.into_iter()
        .map(
            |(
                question_id,
                question,
                scope,
                state,
                answer,
                input_revision,
                revision,
                created_at,
            )| {
                let question_id = MeetingQuestionId::from_uuid(parse_uuid(&question_id)?);
                Ok(MeetingAnswer {
                    question_id,
                    session_id,
                    scope: decode_json(&scope)?,
                    question: Some(question),
                    state: meeting_answer_state_from_db(&state)?,
                    answer,
                    citations: question_citations(connection, question_id)?,
                    input_revision: from_i64(input_revision)?,
                    revision: from_i64(revision)?,
                    created_at_utc_ms: created_at,
                    /* A saved answer was read from a landed transcript: that
                     * is the only kind history holds. */
                    through_offset_ns: None,
                    provisional: false,
                })
            },
        )
        .collect()
}

fn question_citations(
    connection: &Connection,
    question_id: MeetingQuestionId,
) -> Result<Vec<MeetingCitation>, StoreError> {
    let mut statement = connection.prepare(
        "SELECT citation_json FROM meeting_question_citations
         WHERE question_id = ?1 ORDER BY ordinal",
    )?;
    let rows = statement.query_map(params![id(question_id)], |row| row.get::<_, String>(0))?;
    rows.map(|row| {
        row.map_err(Into::into)
            .and_then(|citation| decode_json(&citation))
    })
    .collect()
}

fn diarization_snapshot_for_session(
    connection: &Connection,
    session_id: MeetingSessionId,
) -> Result<MeetingDiarizationSnapshot, StoreError> {
    let (status, model_id, model_version, generation_id): (
        String,
        Option<String>,
        Option<String>,
        Option<String>,
    ) = connection.query_row(
        "SELECT diarization_status, diarization_model_id, diarization_model_version,
                current_diarization_generation_id
         FROM meeting_sessions WHERE id = ?1",
        params![id(session_id)],
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
    )?;
    let generation_id = generation_id
        .as_deref()
        .map(parse_uuid)
        .transpose()?
        .map(MeetingDiarizationGenerationId::from_uuid);
    let assigned_segment_count = match generation_id {
        Some(generation_id) => connection.query_row(
            "SELECT COUNT(*) FROM meeting_diarization_assignments WHERE generation_id = ?1",
            params![id(generation_id)],
            |row| row.get::<_, i64>(0),
        )?,
        None => 0,
    };
    Ok(MeetingDiarizationSnapshot {
        status: diarization_status_from_db(&status)?,
        model_id: model_id
            .unwrap_or_else(|| crate::meeting::diarization::model_manifest().id.clone()),
        model_version: model_version.unwrap_or_else(|| {
            crate::meeting::diarization::model_manifest()
                .revision
                .clone()
        }),
        generation_id,
        assigned_segment_count: from_i64(assigned_segment_count)?,
    })
}

/// Adds the next edit of one line of `session_id`, and returns its place in
/// that line's sequence.
fn insert_segment_edit_in(
    transaction: &Transaction<'_>,
    session_id: MeetingSessionId,
    segment_id: TranscriptSegmentId,
    replacement_text: &str,
    removed: bool,
) -> Result<i64, StoreError> {
    let segment_exists: Option<i64> = transaction
        .query_row(
            "SELECT 1 FROM meeting_transcript_segments s
             JOIN meeting_transcript_revisions r ON r.transcript_revision_id = s.transcript_revision_id
             WHERE s.segment_id = ?1 AND r.session_id = ?2",
            params![id(segment_id), id(session_id)],
            |row| row.get(0),
        )
        .optional()?;
    if segment_exists.is_none() {
        return Err(StoreError::NotFound);
    }
    let sequence: i64 = transaction.query_row(
        "SELECT COALESCE(MAX(edit_sequence), -1) + 1 FROM meeting_segment_edits WHERE segment_id = ?1",
        params![id(segment_id)],
        |row| row.get(0),
    )?;
    transaction.execute(
        "INSERT INTO meeting_segment_edits (
            segment_id, edit_sequence, replacement_text, removed, operator_at_utc_ms
         ) VALUES (?1, ?2, ?3, ?4, ?5)",
        params![
            id(segment_id),
            sequence,
            replacement_text,
            bool_to_i64(removed),
            utc_now_ms()
        ],
    )?;
    Ok(sequence)
}

fn mark_artifacts_out_of_date(
    transaction: &Transaction<'_>,
    session_id: MeetingSessionId,
) -> Result<(), StoreError> {
    transaction.execute(
        "UPDATE meeting_artifacts SET state = 'out_of_date' WHERE session_id = ?1 AND state = 'current'",
        params![id(session_id)],
    )?;
    transaction.execute(
        "UPDATE meeting_artifact_revisions
         SET state = 'out_of_date' WHERE session_id = ?1 AND state = 'current'",
        params![id(session_id)],
    )?;
    transaction.execute(
        "UPDATE meeting_questions
         SET answer_state = 'out_of_date'
         WHERE session_id = ?1 AND answer_state != 'forgotten'",
        params![id(session_id)],
    )?;
    Ok(())
}

fn insert_durable_record(
    transaction: &Transaction<'_>,
    track_id: SourceTrackId,
    record: &PendingRecord,
) -> Result<(), StoreError> {
    transaction.execute(
        "INSERT OR IGNORE INTO meeting_track_records (
            track_id, source_sequence, source_epoch, start_offset_ns, duration_ns, frame_count,
            record_offset_bytes, record_bytes, durable_at_utc_ms
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
        params![
            id(track_id),
            to_i64(record.sequence)?,
            to_i64(record.epoch)?,
            optional_i64(record.start_offset_ns)?,
            to_i64(record.duration_ns)?,
            i64::from(record.frame_count),
            to_i64(record.record_offset)?,
            to_i64(record.record_bytes)?,
            utc_now_ms(),
        ],
    )?;
    Ok(())
}

fn f32_payload(samples: &[f32]) -> Vec<u8> {
    let mut payload = Vec::with_capacity(samples.len().saturating_mul(std::mem::size_of::<f32>()));
    for sample in samples {
        payload.extend_from_slice(&sample.to_le_bytes());
    }
    payload
}

fn decode_i16_deflate_payload(
    payload: &[u8],
    expected_samples: usize,
    channels: u16,
) -> Result<Vec<f32>, StoreError> {
    let ch = usize::from(channels.max(1));
    if expected_samples % ch != 0 {
        return Err(StoreError::Corrupt);
    }
    let expected_bytes = expected_samples
        .checked_mul(std::mem::size_of::<i16>())
        .ok_or(StoreError::Corrupt)?;
    let limit = u64::try_from(expected_bytes)
        .ok()
        .and_then(|n| n.checked_add(1))
        .ok_or(StoreError::Corrupt)?;
    let mut raw = Vec::with_capacity(expected_bytes);
    DeflateDecoder::new(payload)
        .take(limit)
        .read_to_end(&mut raw)
        .map_err(|_| StoreError::Corrupt)?;
    if raw.len() != expected_bytes {
        return Err(StoreError::Corrupt);
    }
    let mut samples = Vec::with_capacity(expected_samples);
    let mut prev = vec![0_i16; ch];
    let mut channel_index = 0_usize;
    for chunk in raw.chunks_exact(2) {
        let delta = i16::from_le_bytes([chunk[0], chunk[1]]);
        let quantized = prev[channel_index].wrapping_add(delta);
        prev[channel_index] = quantized;
        channel_index += 1;
        if channel_index == ch {
            channel_index = 0;
        }
        samples.push(f32::from(quantized) / 32_767.0);
    }
    Ok(samples)
}

fn max_v2_payload_bytes(expected_samples: usize) -> Option<usize> {
    // Uncompressed deflate stored blocks add at most 5 bytes per 65535 bytes + 64 slack.
    expected_samples
        .checked_mul(std::mem::size_of::<i16>())?
        .checked_add(expected_samples / 1024 + 128)
}

fn max_v3_payload_bytes(expected_samples: usize) -> Option<usize> {
    let raw = if expected_samples == 0 {
        0
    } else {
        3 + (expected_samples - 1).div_ceil(2)
    };
    raw.checked_add(raw / 1024 + 128)
}

fn release_allocator_memory() {
    #[cfg(target_os = "macos")]
    {
        extern "C" {
            fn malloc_zone_pressure_relief(zone: *mut std::ffi::c_void, goal: usize) -> usize;
        }
        // SAFETY: Passing NULL requests pressure relief across all system malloc zones.
        unsafe {
            let _ = malloc_zone_pressure_relief(std::ptr::null_mut(), 0);
        }
    }
}

/// Downmixes multi-channel audio to mono and downsamples above 16 kHz to 16 kHz
/// using anti-aliased windowed averaging so sealed voice tracks match Sona's
/// native 16 kHz mono transcription & playback format.
fn downsample_to_16k_mono(
    samples: &[f32],
    format: AudioFormat,
) -> Result<(Vec<f32>, AudioFormat), StoreError> {
    let ch = usize::from(format.channels.max(1));
    if format.sample_rate_hz == 0 || samples.len() % ch != 0 {
        return Err(StoreError::Invalid);
    }
    let in_frames = samples.len() / ch;
    let mono: Vec<f32> = if ch == 1 {
        samples.to_vec()
    } else {
        let inv = 1.0_f32 / (ch as f32);
        samples
            .chunks_exact(ch)
            .map(|frame| frame.iter().copied().sum::<f32>() * inv)
            .collect()
    };
    if format.sample_rate_hz <= COMPACT_TARGET_SAMPLE_RATE_HZ || in_frames == 0 {
        return Ok((
            mono,
            AudioFormat {
                sample_rate_hz: format.sample_rate_hz,
                channels: 1,
            },
        ));
    }
    let target_rate = COMPACT_TARGET_SAMPLE_RATE_HZ;
    let out_frames = usize::try_from(
        (u64::try_from(in_frames).map_err(|_| StoreError::Corrupt)?)
            .saturating_mul(u64::from(target_rate))
            / u64::from(format.sample_rate_hz),
    )
    .map_err(|_| StoreError::Corrupt)?
    .max(1);
    let step = f64::from(format.sample_rate_hz) / f64::from(target_rate);
    let mut out = Vec::with_capacity(out_frames);
    for idx in 0..out_frames {
        let start = ((idx as f64) * step).floor() as usize;
        let end = ((((idx + 1) as f64) * step).ceil() as usize).min(in_frames);
        if start >= end {
            out.push(mono[start.min(in_frames - 1)]);
        } else {
            let sum: f32 = mono[start..end].iter().copied().sum();
            out.push(sum / ((end - start) as f32));
        }
    }
    Ok((
        out,
        AudioFormat {
            sample_rate_hz: target_rate,
            channels: 1,
        },
    ))
}

const IMA_INDEX_TABLE: [i8; 16] = [-1, -1, -1, -1, 2, 4, 6, 8, -1, -1, -1, -1, 2, 4, 6, 8];
const IMA_STEP_TABLE: [i16; 89] = [
    7, 8, 9, 10, 11, 12, 13, 14, 16, 17, 19, 21, 23, 25, 28, 31, 34, 37, 41, 45, 50, 55, 60, 66,
    73, 80, 88, 97, 107, 118, 130, 143, 157, 173, 190, 209, 230, 253, 279, 307, 337, 371, 408, 449,
    494, 544, 598, 658, 724, 796, 876, 963, 1060, 1166, 1282, 1411, 1552, 1707, 1878, 2066, 2272,
    2499, 2749, 3024, 3327, 3660, 4026, 4428, 4871, 5358, 5894, 6484, 7132, 7845, 8630, 9493,
    10442, 11487, 12635, 13899, 15289, 16818, 18500, 20350, 22385, 24623, 27086, 29794, 32767,
];

/// Encodes mono `f32` samples as 4-bit IMA-ADPCM compressed with deflate.
/// Achieves ~15–30 kbps on speech (40x–80x smaller than raw 48 kHz f32 PCM)
/// with zero external codecs and microsecond per-second random-access decode.
fn encode_adpcm_deflate_payload(samples: &[f32]) -> Result<Vec<u8>, StoreError> {
    if samples.is_empty() {
        return Err(StoreError::Invalid);
    }
    let quantize = |s: f32| -> i32 {
        let clamped = if s.is_finite() {
            s.clamp(-1.0, 1.0)
        } else {
            0.0
        };
        (clamped * 32_767.0).round() as i32
    };
    let mut predictor = quantize(samples[0]).clamp(-32_768, 32_767);
    let mut step_index: i32 = 0;
    let raw_len = 3 + (samples.len() - 1).div_ceil(2);
    let mut raw = Vec::with_capacity(raw_len);
    raw.extend_from_slice(&(predictor as i16).to_le_bytes());
    raw.push(step_index as u8);

    let mut pending_nibble: Option<u8> = None;
    for &sample in &samples[1..] {
        let target = quantize(sample);
        let step = i32::from(IMA_STEP_TABLE[step_index as usize]);
        let mut diff = target - predictor;
        let mut nibble: u8 = 0;
        if diff < 0 {
            nibble = 8;
            diff = -diff;
        }
        let mut delta = step >> 3;
        if diff >= step {
            nibble |= 4;
            diff -= step;
            delta += step;
        }
        if diff >= (step >> 1) {
            nibble |= 2;
            diff -= step >> 1;
            delta += step >> 1;
        }
        if diff >= (step >> 2) {
            nibble |= 1;
            delta += step >> 2;
        }
        if (nibble & 8) != 0 {
            predictor -= delta;
        } else {
            predictor += delta;
        }
        predictor = predictor.clamp(-32_768, 32_767);
        step_index = (step_index + i32::from(IMA_INDEX_TABLE[nibble as usize])).clamp(0, 88);

        if let Some(low) = pending_nibble.take() {
            raw.push(low | (nibble << 4));
        } else {
            pending_nibble = Some(nibble);
        }
    }
    if let Some(low) = pending_nibble {
        raw.push(low);
    }

    let mut encoder = DeflateEncoder::new(Vec::new(), Compression::default());
    encoder.write_all(&raw).map_err(|_| StoreError::Io)?;
    encoder.finish().map_err(|_| StoreError::Io)
}

fn decode_adpcm_deflate_payload(
    payload: &[u8],
    expected_samples: usize,
    channels: u16,
) -> Result<Vec<f32>, StoreError> {
    if channels != 1 || expected_samples == 0 {
        return Err(StoreError::Corrupt);
    }
    let expected_bytes = 3 + (expected_samples - 1).div_ceil(2);
    let limit = u64::try_from(expected_bytes)
        .ok()
        .and_then(|n| n.checked_add(1))
        .ok_or(StoreError::Corrupt)?;
    let mut raw = Vec::with_capacity(expected_bytes);
    DeflateDecoder::new(payload)
        .take(limit)
        .read_to_end(&mut raw)
        .map_err(|_| StoreError::Corrupt)?;
    if raw.len() != expected_bytes {
        return Err(StoreError::Corrupt);
    }
    let mut predictor = i32::from(i16::from_le_bytes([raw[0], raw[1]]));
    let mut step_index = i32::from(raw[2]);
    if !(0..=88).contains(&step_index) {
        return Err(StoreError::Corrupt);
    }
    let mut samples = Vec::with_capacity(expected_samples);
    samples.push((predictor as f32) / 32_767.0);

    let mut byte_idx = 3_usize;
    let mut high = false;
    for _ in 1..expected_samples {
        let byte = *raw.get(byte_idx).ok_or(StoreError::Corrupt)?;
        let nibble = if high {
            byte_idx += 1;
            high = false;
            (byte >> 4) & 0x0f
        } else {
            high = true;
            byte & 0x0f
        };
        let step = i32::from(IMA_STEP_TABLE[step_index as usize]);
        let mut delta = step >> 3;
        if (nibble & 4) != 0 {
            delta += step;
        }
        if (nibble & 2) != 0 {
            delta += step >> 1;
        }
        if (nibble & 1) != 0 {
            delta += step >> 2;
        }
        if (nibble & 8) != 0 {
            predictor -= delta;
        } else {
            predictor += delta;
        }
        predictor = predictor.clamp(-32_768, 32_767);
        step_index = (step_index + i32::from(IMA_INDEX_TABLE[nibble as usize])).clamp(0, 88);
        samples.push((predictor as f32) / 32_767.0);
    }
    Ok(samples)
}

#[allow(clippy::too_many_arguments)]
fn write_encrypted_record(
    records: &mut File,
    index: &mut File,
    key: &[u8; 32],
    track_id: SourceTrackId,
    sequence: u64,
    epoch: SourceEpoch,
    start_offset_ns: u64,
    duration_ns: u64,
    frame_count: u32,
    format: AudioFormat,
    flags: PacketDiscontinuityFlags,
    payload: &[u8],
    record_offset: u64,
) -> Result<PendingRecord, StoreError> {
    write_encrypted_record_with_version(
        records,
        index,
        key,
        track_id,
        RECORD_FORMAT_VERSION,
        sequence,
        epoch,
        start_offset_ns,
        duration_ns,
        frame_count,
        format,
        flags,
        payload,
        record_offset,
    )
}

#[allow(clippy::too_many_arguments)]
fn write_encrypted_record_with_version(
    records: &mut File,
    index: &mut File,
    key: &[u8; 32],
    track_id: SourceTrackId,
    version: u8,
    sequence: u64,
    epoch: SourceEpoch,
    start_offset_ns: u64,
    duration_ns: u64,
    frame_count: u32,
    format: AudioFormat,
    flags: PacketDiscontinuityFlags,
    payload: &[u8],
    record_offset: u64,
) -> Result<PendingRecord, StoreError> {
    let payload_len = u32::try_from(payload.len()).map_err(|_| StoreError::Invalid)?;
    let mut nonce_bytes = [0_u8; 12];
    getrandom::fill(&mut nonce_bytes).map_err(|_| StoreError::Unavailable)?;
    let checksum = Sha256::digest(payload);
    let mut header = [0_u8; RECORD_HEADER_BYTES];
    header[..4].copy_from_slice(&RECORD_MAGIC);
    header[4] = version;
    header[5] = (u8::from(flags.timestamp_reset))
        | (u8::from(flags.route_changed) << 1)
        | (u8::from(flags.source_restarted) << 2);
    header[8..16].copy_from_slice(&sequence.to_le_bytes());
    header[16..24].copy_from_slice(&epoch.get().to_le_bytes());
    header[24..32].copy_from_slice(&start_offset_ns.to_le_bytes());
    header[32..36].copy_from_slice(&frame_count.to_le_bytes());
    header[36..40].copy_from_slice(&format.sample_rate_hz.to_le_bytes());
    header[40..42].copy_from_slice(&format.channels.to_le_bytes());
    header[44..48].copy_from_slice(&payload_len.to_le_bytes());
    header[48..80].copy_from_slice(&checksum);
    header[80..92].copy_from_slice(&nonce_bytes);
    let cipher = Aes256Gcm::new_from_slice(key).map_err(|_| StoreError::Corrupt)?;
    let aad = audio_aad(track_id, &header);
    let ciphertext = cipher
        .encrypt(
            Nonce::from_slice(&nonce_bytes),
            Payload {
                msg: payload,
                aad: &aad,
            },
        )
        .map_err(|_| StoreError::Corrupt)?;
    records.write_all(&header)?;
    records.write_all(&ciphertext)?;
    let record_bytes = u64::try_from(RECORD_HEADER_BYTES)
        .ok()
        .and_then(|header_bytes| header_bytes.checked_add(u64::try_from(ciphertext.len()).ok()?))
        .ok_or(StoreError::Corrupt)?;
    let end_offset_ns = start_offset_ns.checked_add(duration_ns);

    let mut index_plaintext = [0_u8; INDEX_PLAINTEXT_BYTES];
    index_plaintext[..8].copy_from_slice(&sequence.to_le_bytes());
    index_plaintext[8..16].copy_from_slice(&record_offset.to_le_bytes());
    index_plaintext[16..24].copy_from_slice(&start_offset_ns.to_le_bytes());
    index_plaintext[24..32].copy_from_slice(&duration_ns.to_le_bytes());
    index_plaintext[32..36].copy_from_slice(&frame_count.to_le_bytes());
    index_plaintext[36..40].copy_from_slice(
        &u32::try_from(record_bytes)
            .map_err(|_| StoreError::Corrupt)?
            .to_le_bytes(),
    );
    index_plaintext[40..48].copy_from_slice(&epoch.get().to_le_bytes());
    let mut index_nonce = [0_u8; 12];
    getrandom::fill(&mut index_nonce).map_err(|_| StoreError::Unavailable)?;
    let index_aad = index_aad(track_id);
    let encrypted_index = cipher
        .encrypt(
            Nonce::from_slice(&index_nonce),
            Payload {
                msg: &index_plaintext,
                aad: &index_aad,
            },
        )
        .map_err(|_| StoreError::Corrupt)?;
    if encrypted_index.len() != INDEX_RECORD_BYTES - index_nonce.len() {
        return Err(StoreError::Corrupt);
    }
    index.write_all(&index_nonce)?;
    index.write_all(&encrypted_index)?;
    Ok(PendingRecord {
        sequence,
        epoch: epoch.get(),
        start_offset_ns: Some(start_offset_ns),
        end_offset_ns,
        duration_ns,
        frame_count,
        record_offset,
        record_bytes,
    })
}

fn decrypt_durable_record(
    file: &mut File,
    key: &[u8; 32],
    track_id: SourceTrackId,
    descriptor: DurableRecordDescriptor,
) -> Result<DurableTrackRecord, StoreError> {
    let mut header = [0_u8; RECORD_HEADER_BYTES];
    if !read_exact_at(file, descriptor.record_offset, &mut header)? {
        return Err(StoreError::Corrupt);
    }
    if header[..4] != RECORD_MAGIC {
        return Err(StoreError::Corrupt);
    }
    let version = header[4];
    if version != RECORD_FORMAT_VERSION
        && version != RECORD_FORMAT_VERSION_I16_DEFLATE
        && version != RECORD_FORMAT_VERSION_ADPCM_DEFLATE
    {
        return Err(StoreError::Corrupt);
    }
    let sequence = read_u64(&header[8..16]);
    let epoch = read_u64(&header[16..24]);
    let start_offset_ns = read_u64(&header[24..32]);
    let frame_count = read_u32(&header[32..36]);
    let format = AudioFormat {
        sample_rate_hz: read_u32(&header[36..40]),
        channels: read_u16(&header[40..42]),
    };
    let payload_len =
        usize::try_from(read_u32(&header[44..48])).map_err(|_| StoreError::Corrupt)?;
    let expected_samples = format
        .checked_frame_samples(frame_count)
        .ok_or(StoreError::Corrupt)?;
    match version {
        RECORD_FORMAT_VERSION => {
            if payload_len
                != expected_samples
                    .checked_mul(std::mem::size_of::<f32>())
                    .ok_or(StoreError::Corrupt)?
            {
                return Err(StoreError::Corrupt);
            }
        }
        RECORD_FORMAT_VERSION_I16_DEFLATE => {
            let max_len = max_v2_payload_bytes(expected_samples).ok_or(StoreError::Corrupt)?;
            if payload_len == 0 || payload_len > max_len {
                return Err(StoreError::Corrupt);
            }
        }
        RECORD_FORMAT_VERSION_ADPCM_DEFLATE => {
            let max_len = max_v3_payload_bytes(expected_samples).ok_or(StoreError::Corrupt)?;
            if payload_len == 0 || payload_len > max_len {
                return Err(StoreError::Corrupt);
            }
        }
        _ => return Err(StoreError::Corrupt),
    }
    let duration_ns = u64::from(frame_count)
        .checked_mul(1_000_000_000)
        .and_then(|frames| frames.checked_div(u64::from(format.sample_rate_hz)))
        .ok_or(StoreError::Corrupt)?;
    let ciphertext_len = payload_len.checked_add(16).ok_or(StoreError::Corrupt)?;
    let record_bytes = u64::try_from(RECORD_HEADER_BYTES)
        .ok()
        .and_then(|header_bytes| header_bytes.checked_add(u64::try_from(ciphertext_len).ok()?))
        .ok_or(StoreError::Corrupt)?;
    if sequence != descriptor.sequence
        || epoch != descriptor.epoch
        || start_offset_ns != descriptor.start_offset_ns
        || duration_ns != descriptor.duration_ns
        || frame_count != descriptor.frame_count
        || record_bytes != descriptor.record_bytes
    {
        return Err(StoreError::Corrupt);
    }
    let cipher_offset = descriptor
        .record_offset
        .checked_add(u64::try_from(RECORD_HEADER_BYTES).map_err(|_| StoreError::Corrupt)?)
        .ok_or(StoreError::Corrupt)?;
    let mut ciphertext = vec![0_u8; ciphertext_len];
    if !read_exact_at(file, cipher_offset, &mut ciphertext)? {
        return Err(StoreError::Corrupt);
    }
    let cipher = Aes256Gcm::new_from_slice(key).map_err(|_| StoreError::Corrupt)?;
    let plaintext = cipher
        .decrypt(
            Nonce::from_slice(&header[80..92]),
            Payload {
                msg: &ciphertext,
                aad: &audio_aad(track_id, &header),
            },
        )
        .map_err(|_| StoreError::Corrupt)?;
    if Sha256::digest(&plaintext).as_slice() != &header[48..80] {
        return Err(StoreError::Corrupt);
    }
    let samples = match version {
        RECORD_FORMAT_VERSION => parse_f32_payload(&plaintext, expected_samples)?,
        RECORD_FORMAT_VERSION_I16_DEFLATE => {
            decode_i16_deflate_payload(&plaintext, expected_samples, format.channels)?
        }
        RECORD_FORMAT_VERSION_ADPCM_DEFLATE => {
            decode_adpcm_deflate_payload(&plaintext, expected_samples, format.channels)?
        }
        _ => return Err(StoreError::Corrupt),
    };
    Ok(DurableTrackRecord {
        track_id,
        sequence,
        source_epoch: SourceEpoch::new(epoch),
        start_offset_ns,
        duration_ns,
        format,
        samples,
    })
}

fn parse_f32_payload(payload: &[u8], expected_samples: usize) -> Result<Vec<f32>, StoreError> {
    if payload.len()
        != expected_samples
            .checked_mul(std::mem::size_of::<f32>())
            .ok_or(StoreError::Corrupt)?
    {
        return Err(StoreError::Corrupt);
    }
    let (chunks, remainder) = payload.as_chunks::<4>();
    if !remainder.is_empty() || chunks.len() != expected_samples {
        return Err(StoreError::Corrupt);
    }
    let mut samples = Vec::with_capacity(expected_samples);
    for bytes in chunks {
        let sample = f32::from_le_bytes(*bytes);
        if !sample.is_finite() {
            return Err(StoreError::Corrupt);
        }
        samples.push(sample);
    }
    Ok(samples)
}

fn repair_track_files(
    files: &TrackFiles,
    key: &[u8; 32],
    track_id: SourceTrackId,
) -> Result<RepairResult, StoreError> {
    let mut records_file = OpenOptions::new()
        .read(true)
        .write(true)
        .open(&files.records)?;
    let mut index_file = OpenOptions::new()
        .read(true)
        .write(true)
        .open(&files.index)?;
    let record_len = records_file.metadata()?.len();
    let mut records = Vec::new();
    let mut offset = 0_u64;
    let mut truncated = false;
    let mut last_epoch = None;
    let mut last_end_offset_ns = None;
    while offset < record_len {
        let mut header = [0_u8; RECORD_HEADER_BYTES];
        if !read_exact_at(&mut records_file, offset, &mut header)? {
            truncated = true;
            break;
        }
        let version = header[4];
        if header[..4] != RECORD_MAGIC
            || (version != RECORD_FORMAT_VERSION
                && version != RECORD_FORMAT_VERSION_I16_DEFLATE
                && version != RECORD_FORMAT_VERSION_ADPCM_DEFLATE)
        {
            truncated = true;
            break;
        }
        let sequence = read_u64(&header[8..16]);
        let epoch = read_u64(&header[16..24]);
        let start = read_u64(&header[24..32]);
        let frame_count = read_u32(&header[32..36]);
        let sample_rate_hz = read_u32(&header[36..40]);
        let channels = read_u16(&header[40..42]);
        let payload_len =
            usize::try_from(read_u32(&header[44..48])).map_err(|_| StoreError::Corrupt)?;
        let Some(expected_samples) = AudioFormat {
            sample_rate_hz,
            channels,
        }
        .checked_frame_samples(frame_count) else {
            truncated = true;
            break;
        };
        let valid_len = match version {
            RECORD_FORMAT_VERSION => {
                payload_len
                    == expected_samples
                        .checked_mul(std::mem::size_of::<f32>())
                        .ok_or(StoreError::Corrupt)?
            }
            RECORD_FORMAT_VERSION_I16_DEFLATE => max_v2_payload_bytes(expected_samples)
                .is_some_and(|max_len| payload_len > 0 && payload_len <= max_len),
            RECORD_FORMAT_VERSION_ADPCM_DEFLATE => max_v3_payload_bytes(expected_samples)
                .is_some_and(|max_len| payload_len > 0 && payload_len <= max_len),
            _ => false,
        };
        if !valid_len {
            truncated = true;
            break;
        }
        let cipher_len = payload_len.checked_add(16).ok_or(StoreError::Corrupt)?;
        let mut ciphertext = vec![0_u8; cipher_len];
        let cipher_offset = offset
            .checked_add(u64::try_from(RECORD_HEADER_BYTES).map_err(|_| StoreError::Corrupt)?)
            .ok_or(StoreError::Corrupt)?;
        if !read_exact_at(&mut records_file, cipher_offset, &mut ciphertext)? {
            truncated = true;
            break;
        }
        let cipher = Aes256Gcm::new_from_slice(key).map_err(|_| StoreError::Corrupt)?;
        let aad = audio_aad(track_id, &header);
        let plaintext = match cipher.decrypt(
            Nonce::from_slice(&header[80..92]),
            Payload {
                msg: &ciphertext,
                aad: &aad,
            },
        ) {
            Ok(plaintext) => plaintext,
            Err(_) => {
                truncated = true;
                break;
            }
        };
        if Sha256::digest(&plaintext).as_slice() != &header[48..80] {
            truncated = true;
            break;
        }
        let duration_ns = u64::from(frame_count)
            .checked_mul(1_000_000_000)
            .and_then(|frames| frames.checked_div(u64::from(sample_rate_hz)))
            .ok_or(StoreError::Corrupt)?;
        let record_bytes = u64::try_from(RECORD_HEADER_BYTES)
            .ok()
            .and_then(|header_bytes| header_bytes.checked_add(u64::try_from(cipher_len).ok()?))
            .ok_or(StoreError::Corrupt)?;
        let end_offset_ns = start.checked_add(duration_ns);
        records.push(PendingRecord {
            sequence,
            epoch,
            start_offset_ns: Some(start),
            end_offset_ns,
            duration_ns,
            frame_count,
            record_offset: offset,
            record_bytes,
        });
        offset = offset
            .checked_add(record_bytes)
            .ok_or(StoreError::Corrupt)?;
        last_epoch = Some(epoch);
        last_end_offset_ns = end_offset_ns;
    }
    if offset != record_len {
        records_file.set_len(offset)?;
        records_file.sync_all()?;
    }
    let valid_index_bytes = rebuild_and_validate_index(&mut index_file, key, track_id, &records)?;
    if index_file.metadata()?.len() != valid_index_bytes {
        index_file.set_len(valid_index_bytes)?;
        index_file.sync_all()?;
        truncated = true;
    }
    Ok(RepairResult {
        records,
        truncated,
        last_epoch,
        last_end_offset_ns,
    })
}

fn rebuild_and_validate_index(
    file: &mut File,
    key: &[u8; 32],
    track_id: SourceTrackId,
    records: &[PendingRecord],
) -> Result<u64, StoreError> {
    let expected_len = u64::try_from(records.len())
        .ok()
        .and_then(|count| count.checked_mul(u64::try_from(INDEX_RECORD_BYTES).ok()?))
        .ok_or(StoreError::Corrupt)?;
    let current_len = file.metadata()?.len();
    let cipher = Aes256Gcm::new_from_slice(key).map_err(|_| StoreError::Corrupt)?;
    let aad = index_aad(track_id);
    let mut valid_records = 0_u64;
    while valid_records < u64::try_from(records.len()).map_err(|_| StoreError::Corrupt)? {
        let offset = valid_records
            .checked_mul(u64::try_from(INDEX_RECORD_BYTES).map_err(|_| StoreError::Corrupt)?)
            .ok_or(StoreError::Corrupt)?;
        if offset
            .checked_add(u64::try_from(INDEX_RECORD_BYTES).map_err(|_| StoreError::Corrupt)?)
            .ok_or(StoreError::Corrupt)?
            > current_len
        {
            break;
        }
        let mut bytes = [0_u8; INDEX_RECORD_BYTES];
        if !read_exact_at(file, offset, &mut bytes)? {
            break;
        }
        let plaintext = match cipher.decrypt(
            Nonce::from_slice(&bytes[..12]),
            Payload {
                msg: &bytes[12..],
                aad: &aad,
            },
        ) {
            Ok(value) => value,
            Err(_) => break,
        };
        let record = records
            .get(usize::try_from(valid_records).map_err(|_| StoreError::Corrupt)?)
            .ok_or(StoreError::Corrupt)?;
        if plaintext.len() != INDEX_PLAINTEXT_BYTES
            || read_u64(&plaintext[..8]) != record.sequence
            || read_u64(&plaintext[8..16]) != record.record_offset
            || read_u64(&plaintext[16..24]) != record.start_offset_ns.unwrap_or(MISSING_OFFSET)
            || read_u64(&plaintext[24..32]) != record.duration_ns
            || read_u32(&plaintext[32..36]) != record.frame_count
            || u64::from(read_u32(&plaintext[36..40])) != record.record_bytes
            || read_u64(&plaintext[40..48]) != record.epoch
        {
            break;
        }
        valid_records = valid_records.checked_add(1).ok_or(StoreError::Corrupt)?;
    }
    if valid_records == u64::try_from(records.len()).map_err(|_| StoreError::Corrupt)? {
        Ok(expected_len)
    } else {
        Ok(valid_records
            .checked_mul(u64::try_from(INDEX_RECORD_BYTES).map_err(|_| StoreError::Corrupt)?)
            .ok_or(StoreError::Corrupt)?)
    }
}

fn audio_aad(track_id: SourceTrackId, header: &[u8; RECORD_HEADER_BYTES]) -> Vec<u8> {
    let mut aad = Vec::with_capacity(16 + header.len());
    aad.extend_from_slice(track_id.uuid().as_bytes());
    aad.extend_from_slice(header);
    aad
}

fn index_aad(track_id: SourceTrackId) -> [u8; 21] {
    let mut aad = [0_u8; 21];
    aad[..16].copy_from_slice(track_id.uuid().as_bytes());
    aad[16..].copy_from_slice(b"index");
    aad
}

fn read_exact_at(file: &mut File, offset: u64, buffer: &mut [u8]) -> Result<bool, StoreError> {
    file.seek(SeekFrom::Start(offset))?;
    let mut read = 0_usize;
    while read < buffer.len() {
        let count = file.read(&mut buffer[read..])?;
        if count == 0 {
            return Ok(false);
        }
        read = read.checked_add(count).ok_or(StoreError::Corrupt)?;
    }
    Ok(true)
}

fn open_private_append_file(path: &Path) -> Result<File, StoreError> {
    if let Ok(metadata) = fs::symlink_metadata(path) {
        if metadata.file_type().is_symlink() || !metadata.file_type().is_file() {
            return Err(StoreError::Invalid);
        }
    }
    let file = OpenOptions::new()
        .create(true)
        .append(true)
        .read(true)
        .open(path)?;
    set_private_file_permissions(path)?;
    Ok(file)
}

fn ensure_private_directory(path: &Path) -> Result<(), StoreError> {
    fs::create_dir_all(path)?;
    let metadata = fs::symlink_metadata(path)?;
    if metadata.file_type().is_symlink() || !metadata.is_dir() {
        return Err(StoreError::Invalid);
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

fn set_private_file_permissions(path: &Path) -> Result<(), StoreError> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o600))?;
    }
    Ok(())
}

fn sync_parent_directory(path: &Path) -> Result<(), StoreError> {
    #[cfg(unix)]
    {
        let parent = path.parent().ok_or(StoreError::Invalid)?;
        File::open(parent)?.sync_all()?;
    }
    Ok(())
}

fn validated_relative(root: &Path, relative: &str) -> Result<PathBuf, StoreError> {
    let candidate = Path::new(relative);
    if candidate.is_absolute()
        || candidate
            .components()
            .any(|component| !matches!(component, std::path::Component::Normal(_)))
    {
        return Err(StoreError::Invalid);
    }
    Ok(root.join(candidate))
}

fn phase_db(phase: MeetingPhase) -> &'static str {
    match phase {
        MeetingPhase::Preflight => "preflight",
        MeetingPhase::Starting => "starting",
        MeetingPhase::CapturingRecording => "capturing_recording",
        MeetingPhase::CapturingPausing => "capturing_pausing",
        MeetingPhase::CapturingPaused => "capturing_paused",
        MeetingPhase::CapturingResuming => "capturing_resuming",
        MeetingPhase::Stopping => "stopping",
        MeetingPhase::Processing => "processing",
        MeetingPhase::ReviewReady => "review_ready",
        MeetingPhase::RecoveryRequired => "recovery_required",
        MeetingPhase::Deleting => "deleting",
    }
}

fn cloud_outbox_kind_to_db(kind: CloudOutboxKind) -> &'static str {
    match kind {
        CloudOutboxKind::Object => "object",
        CloudOutboxKind::Tombstone => "tombstone",
        CloudOutboxKind::Share => "share",
    }
}

fn cloud_outbox_kind_from_db(value: &str) -> Result<CloudOutboxKind, StoreError> {
    match value {
        "object" => Ok(CloudOutboxKind::Object),
        "tombstone" => Ok(CloudOutboxKind::Tombstone),
        "share" => Ok(CloudOutboxKind::Share),
        _ => Err(StoreError::Corrupt),
    }
}

fn cloud_outbox_state_to_db(state: CloudOutboxState) -> &'static str {
    match state {
        CloudOutboxState::Pending => "pending",
        CloudOutboxState::Claimed => "claimed",
        CloudOutboxState::Completed => "completed",
        CloudOutboxState::Cancelled => "cancelled",
        CloudOutboxState::Terminal => "terminal",
    }
}

fn cloud_outbox_state_from_db(value: &str) -> Result<CloudOutboxState, StoreError> {
    match value {
        "pending" => Ok(CloudOutboxState::Pending),
        "claimed" => Ok(CloudOutboxState::Claimed),
        "completed" => Ok(CloudOutboxState::Completed),
        "cancelled" => Ok(CloudOutboxState::Cancelled),
        "terminal" => Ok(CloudOutboxState::Terminal),
        _ => Err(StoreError::Corrupt),
    }
}

fn cloud_share_state_to_db(state: CloudShareState) -> &'static str {
    match state {
        CloudShareState::Pending => "pending",
        CloudShareState::Active => "active",
        CloudShareState::Revoked => "revoked",
        CloudShareState::Failed => "failed",
    }
}

fn cloud_share_state_from_db(value: &str) -> Result<CloudShareState, StoreError> {
    match value {
        "pending" => Ok(CloudShareState::Pending),
        "active" => Ok(CloudShareState::Active),
        "revoked" => Ok(CloudShareState::Revoked),
        "failed" => Ok(CloudShareState::Failed),
        _ => Err(StoreError::Corrupt),
    }
}

fn cloud_share_content_kind_to_db(kind: CloudShareContentKind) -> &'static str {
    match kind {
        CloudShareContentKind::CapabilityBundle => "capability_bundle",
        CloudShareContentKind::BrowserMarkdown => "browser_markdown",
    }
}

fn cloud_share_content_kind_from_db(value: &str) -> Result<CloudShareContentKind, StoreError> {
    match value {
        "capability_bundle" => Ok(CloudShareContentKind::CapabilityBundle),
        "browser_markdown" => Ok(CloudShareContentKind::BrowserMarkdown),
        _ => Err(StoreError::Corrupt),
    }
}

fn cloud_head_from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<CloudHead> {
    let source_session_id: Option<String> = row.get(1)?;
    let sequence: i64 = row.get(5)?;
    Ok(CloudHead {
        object_id: row.get(0)?,
        source_session_id: source_session_id
            .as_deref()
            .map(parse_uuid)
            .transpose()
            .map_err(to_sql_error)?
            .map(MeetingSessionId::from_uuid),
        remote_revision_id: row.get(2)?,
        tombstone: row.get::<_, i64>(3)? != 0,
        acknowledged_revision_id: row.get(4)?,
        change_sequence: from_i64(sequence).map_err(to_sql_error)?,
    })
}

fn cloud_head_in(
    connection: &Connection,
    object_id: &str,
) -> Result<Option<CloudHead>, StoreError> {
    connection
        .query_row(
            "SELECT object_id, source_session_id, remote_revision_id, tombstone,
                    acknowledged_revision_id, change_sequence
             FROM meeting_cloud_heads WHERE object_id = ?1",
            params![object_id],
            cloud_head_from_row,
        )
        .optional()
        .map_err(Into::into)
}

fn upsert_cloud_head_in(transaction: &Transaction<'_>, head: &CloudHead) -> Result<(), StoreError> {
    validate_cloud_head(head)?;
    let changed = transaction.execute(
        "INSERT INTO meeting_cloud_heads (
            object_id, source_session_id, remote_revision_id, tombstone,
            acknowledged_revision_id, change_sequence, updated_at_utc_ms
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
         ON CONFLICT(object_id) DO UPDATE SET
            source_session_id = excluded.source_session_id,
            remote_revision_id = excluded.remote_revision_id,
            tombstone = excluded.tombstone,
            acknowledged_revision_id = excluded.acknowledged_revision_id,
            change_sequence = excluded.change_sequence,
            updated_at_utc_ms = excluded.updated_at_utc_ms
         WHERE excluded.change_sequence >= meeting_cloud_heads.change_sequence",
        params![
            head.object_id,
            head.source_session_id.map(id),
            head.remote_revision_id,
            bool_to_i64(head.tombstone),
            head.acknowledged_revision_id,
            to_i64(head.change_sequence)?,
            utc_now_ms(),
        ],
    )?;
    if changed != 1 {
        return Err(StoreError::Conflict);
    }
    Ok(())
}

fn cloud_outbox_from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<CloudOutboxRecord> {
    let source_session_id: Option<String> = row.get(3)?;
    let source_revision: Option<i64> = row.get(4)?;
    let share_content_kind: Option<String> = row.get(6)?;
    let attempt_count: i64 = row.get(11)?;
    Ok(CloudOutboxRecord {
        outbox_id: row.get(0)?,
        kind: cloud_outbox_kind_from_db(&row.get::<_, String>(1)?).map_err(to_sql_error)?,
        object_id: row.get(2)?,
        source_session_id: source_session_id
            .as_deref()
            .map(parse_uuid)
            .transpose()
            .map_err(to_sql_error)?
            .map(MeetingSessionId::from_uuid),
        source_revision: source_revision
            .map(from_i64)
            .transpose()
            .map_err(to_sql_error)?,
        base_remote_revision_id: row.get(5)?,
        share_content_kind: share_content_kind
            .as_deref()
            .map(cloud_share_content_kind_from_db)
            .transpose()
            .map_err(to_sql_error)?,
        remote_revision_id: row.get(7)?,
        upload_id: row.get(8)?,
        idempotency_key: row.get(9)?,
        state: cloud_outbox_state_from_db(&row.get::<_, String>(10)?).map_err(to_sql_error)?,
        attempt_count: u32::try_from(attempt_count)
            .map_err(|_| to_sql_error(StoreError::Corrupt))?,
        next_attempt_utc_ms: row.get(12)?,
        terminal_error: row.get(13)?,
        payload_relative_dir: row.get(14)?,
        claim_token: row.get(15)?,
    })
}

fn cloud_outbox_in(
    connection: &Connection,
    outbox_id: &str,
) -> Result<Option<CloudOutboxRecord>, StoreError> {
    connection
        .query_row(
            "SELECT outbox_id, kind, object_id, source_session_id, source_revision,
                    base_remote_revision_id, share_content_kind, remote_revision_id, upload_id,
                    idempotency_key, state, attempt_count, next_attempt_utc_ms, terminal_error,
                    payload_relative_dir, claim_token
             FROM meeting_cloud_outbox WHERE outbox_id = ?1",
            params![outbox_id],
            cloud_outbox_from_row,
        )
        .optional()
        .map_err(Into::into)
}

fn cloud_outbox_by_idempotency_in(
    connection: &Connection,
    idempotency_key: &str,
) -> Result<Option<CloudOutboxRecord>, StoreError> {
    connection
        .query_row(
            "SELECT outbox_id, kind, object_id, source_session_id, source_revision,
                    base_remote_revision_id, share_content_kind, remote_revision_id, upload_id,
                    idempotency_key, state, attempt_count, next_attempt_utc_ms, terminal_error,
                    payload_relative_dir, claim_token
             FROM meeting_cloud_outbox WHERE idempotency_key = ?1",
            params![idempotency_key],
            cloud_outbox_from_row,
        )
        .optional()
        .map_err(Into::into)
}

fn cloud_conflict_from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<CloudConflict> {
    let source_session_id: Option<String> = row.get(1)?;
    let source_revision: Option<i64> = row.get(2)?;
    Ok(CloudConflict {
        object_id: row.get(0)?,
        source_session_id: source_session_id
            .as_deref()
            .map(parse_uuid)
            .transpose()
            .map_err(to_sql_error)?
            .map(MeetingSessionId::from_uuid),
        source_revision: source_revision
            .map(from_i64)
            .transpose()
            .map_err(to_sql_error)?,
        remote_revision_id: row.get(3)?,
        remote_sequence: from_i64(row.get(4)?).map_err(to_sql_error)?,
        remote_bundle_relative_path: row.get(5)?,
    })
}

fn cloud_conflict_in(
    connection: &Connection,
    object_id: &str,
) -> Result<Option<CloudConflict>, StoreError> {
    connection
        .query_row(
            "SELECT object_id, source_session_id, source_revision, remote_revision_id,
                    remote_sequence, remote_bundle_relative_path
             FROM meeting_cloud_conflicts WHERE object_id = ?1",
            params![object_id],
            cloud_conflict_from_row,
        )
        .optional()
        .map_err(Into::into)
}

fn cloud_share_from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<CloudShareRecord> {
    let source_session_id: Option<String> = row.get(2)?;
    Ok(CloudShareRecord {
        share_id: row.get(0)?,
        object_id: row.get(1)?,
        source_session_id: source_session_id
            .as_deref()
            .map(parse_uuid)
            .transpose()
            .map_err(to_sql_error)?
            .map(MeetingSessionId::from_uuid),
        expires_at_utc_ms: row.get(3)?,
        state: cloud_share_state_from_db(&row.get::<_, String>(4)?).map_err(to_sql_error)?,
        content_kind: cloud_share_content_kind_from_db(&row.get::<_, String>(5)?)
            .map_err(to_sql_error)?,
        encrypted_link_material: row.get(6)?,
        outbox_id: row.get(7)?,
        revoked_at_utc_ms: row.get(8)?,
    })
}

fn cloud_share_in(
    connection: &Connection,
    share_id: &str,
) -> Result<Option<CloudShareRecord>, StoreError> {
    connection
        .query_row(
            "SELECT share_id, object_id, source_session_id, expires_at_utc_ms, state,
                    content_kind, encrypted_link_material, outbox_id, revoked_at_utc_ms
             FROM meeting_cloud_shares WHERE share_id = ?1",
            params![share_id],
            cloud_share_from_row,
        )
        .optional()
        .map_err(Into::into)
}

fn validate_cloud_text(value: &str) -> Result<(), StoreError> {
    if value.is_empty() || value.len() > 4_096 || value.contains(char::from(0)) {
        return Err(StoreError::Invalid);
    }
    Ok(())
}

fn validate_optional_cloud_text(value: &Option<String>) -> Result<(), StoreError> {
    value.as_deref().map(validate_cloud_text).transpose()?;
    Ok(())
}

fn validate_cloud_identifier(value: &str) -> Result<(), StoreError> {
    validate_cloud_text(value)?;
    if value.len() > 128
        || !value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
    {
        return Err(StoreError::Invalid);
    }
    Ok(())
}

fn validate_optional_cloud_identifier(value: &Option<String>) -> Result<(), StoreError> {
    value
        .as_deref()
        .map(validate_cloud_identifier)
        .transpose()?;
    Ok(())
}

fn validate_cloud_local_id(value: &str) -> Result<(), StoreError> {
    Uuid::parse_str(value).map_err(|_| StoreError::Invalid)?;
    Ok(())
}

fn validate_cloud_state(state: &CloudState) -> Result<(), StoreError> {
    validate_cloud_identifier(&state.vault_id)?;
    validate_cloud_identifier(&state.device_id)?;
    validate_cloud_text(&state.endpoint)?;
    validate_optional_cloud_text(&state.cursor)?;
    validate_optional_cloud_text(&state.snapshot_high_water)
}

fn validate_cloud_head(head: &CloudHead) -> Result<(), StoreError> {
    validate_cloud_identifier(&head.object_id)?;
    validate_optional_cloud_identifier(&head.remote_revision_id)?;
    validate_optional_cloud_identifier(&head.acknowledged_revision_id)?;
    if head.tombstone && head.remote_revision_id.is_none() {
        return Err(StoreError::Invalid);
    }
    Ok(())
}

fn validate_cloud_outbox_input(input: &CloudOutboxInput) -> Result<(), StoreError> {
    validate_cloud_identifier(&input.object_id)?;
    validate_optional_cloud_identifier(&input.base_remote_revision_id)?;
    validate_optional_cloud_identifier(&input.remote_revision_id)?;
    validate_cloud_text(&input.idempotency_key)?;
    match input.kind {
        CloudOutboxKind::Object => {
            if input.source_session_id.is_none()
                || input.source_revision.is_none()
                || input.share_content_kind.is_some()
            {
                return Err(StoreError::Invalid);
            }
        }
        CloudOutboxKind::Tombstone => {
            if input.share_content_kind.is_some() {
                return Err(StoreError::Invalid);
            }
        }
        CloudOutboxKind::Share => {
            if input.share_content_kind.is_none() {
                return Err(StoreError::Invalid);
            }
        }
    }
    Ok(())
}

fn validate_cloud_outbox_source(
    transaction: &Transaction<'_>,
    input: &CloudOutboxInput,
) -> Result<(), StoreError> {
    let Some(session_id) = input.source_session_id else {
        return Ok(());
    };
    let session = session_row(transaction, session_id)?;
    match input.kind {
        CloudOutboxKind::Object | CloudOutboxKind::Share => {
            if !matches!(
                session.phase,
                MeetingPhase::ReviewReady | MeetingPhase::RecoveryRequired
            ) || input
                .source_revision
                .is_some_and(|revision| revision != session.revision)
            {
                return Err(StoreError::Conflict);
            }
        }
        CloudOutboxKind::Tombstone => {
            if session.phase != MeetingPhase::Deleting
                || input
                    .source_revision
                    .is_some_and(|revision| revision != session.revision)
            {
                return Err(StoreError::Conflict);
            }
        }
    }
    Ok(())
}

fn validate_cloud_outbox_update(update: &CloudOutboxUpdate) -> Result<(), StoreError> {
    validate_optional_cloud_identifier(&update.remote_revision_id)?;
    validate_optional_cloud_identifier(&update.upload_id)?;
    validate_optional_cloud_text(&update.terminal_error)?;
    match update.state {
        CloudOutboxState::Completed if update.terminal_error.is_none() => Ok(()),
        CloudOutboxState::Terminal if update.terminal_error.is_some() => Ok(()),
        _ => Err(StoreError::Invalid),
    }
}

fn validate_cloud_chunks(chunks: &[CloudOutboxChunk]) -> Result<(), StoreError> {
    let mut indices = HashSet::new();
    for chunk in chunks {
        if chunk.accepted || !indices.insert(chunk.chunk_index) {
            return Err(StoreError::Invalid);
        }
        validate_cloud_text(&chunk.sha256)?;
    }
    Ok(())
}

fn cloud_outbox_relative_dir(outbox_id: &str) -> String {
    format!(".cloud-outbox/{outbox_id}")
}

fn validated_cloud_outbox_dir(
    root: &Path,
    outbox_id: &str,
    relative: &str,
) -> Result<PathBuf, StoreError> {
    if relative != cloud_outbox_relative_dir(outbox_id) {
        return Err(StoreError::Invalid);
    }
    validated_relative(root, relative)
}

fn validated_cloud_conflict_bundle_path(
    root: &Path,
    relative: &str,
) -> Result<PathBuf, StoreError> {
    if !relative.starts_with(".cloud-conflicts/") || !relative.ends_with(".bundle") {
        return Err(StoreError::Invalid);
    }
    validated_relative(root, relative)
}

fn validate_cloud_conflict(conflict: &CloudConflict) -> Result<(), StoreError> {
    validate_cloud_identifier(&conflict.object_id)?;
    validate_cloud_identifier(&conflict.remote_revision_id)?;
    if conflict.remote_bundle_relative_path.len() > 256 {
        return Err(StoreError::Invalid);
    }
    Ok(())
}

fn validate_cloud_share_input(input: &CloudShareInput) -> Result<(), StoreError> {
    validate_cloud_identifier(&input.share_id)?;
    validate_cloud_identifier(&input.object_id)?;
    validate_cloud_text(&input.encrypted_link_material)?;
    if let Some(outbox_id) = &input.outbox_id {
        validate_cloud_local_id(outbox_id)?;
    }
    Ok(())
}

fn validate_cloud_share_source(
    transaction: &Transaction<'_>,
    input: &CloudShareInput,
) -> Result<(), StoreError> {
    let Some(session_id) = input.source_session_id else {
        let note_id = input
            .object_id
            .strip_prefix("note_")
            .ok_or(StoreError::Invalid)?;
        Uuid::parse_str(note_id).map_err(|_| StoreError::Invalid)?;
        return if input.content_kind == CloudShareContentKind::BrowserMarkdown {
            Ok(())
        } else {
            Err(StoreError::Invalid)
        };
    };
    let session = session_row(transaction, session_id)?;
    if !matches!(
        session.phase,
        MeetingPhase::ReviewReady | MeetingPhase::RecoveryRequired
    ) {
        return Err(StoreError::Conflict);
    }
    Ok(())
}

fn validate_cloud_share_update(update: &CloudShareUpdate) -> Result<(), StoreError> {
    if let Some(outbox_id) = &update.outbox_id {
        validate_cloud_local_id(outbox_id)?;
    }
    match update.state {
        CloudShareState::Revoked if update.revoked_at_utc_ms.is_some() => Ok(()),
        CloudShareState::Revoked => Err(StoreError::Invalid),
        _ if update.revoked_at_utc_ms.is_none() => Ok(()),
        _ => Err(StoreError::Invalid),
    }
}

fn cloud_bundle_task_state_from_db(
    value: &str,
) -> Result<cloud_bundle::CloudBundleTaskState, StoreError> {
    match value {
        "running" => Ok(cloud_bundle::CloudBundleTaskState::Running),
        "completed" => Ok(cloud_bundle::CloudBundleTaskState::Completed),
        "failed" => Ok(cloud_bundle::CloudBundleTaskState::Failed),
        _ => Err(StoreError::Corrupt),
    }
}

fn cloud_bundle_task_state_to_db(state: cloud_bundle::CloudBundleTaskState) -> &'static str {
    match state {
        cloud_bundle::CloudBundleTaskState::Running => "running",
        cloud_bundle::CloudBundleTaskState::Completed => "completed",
        cloud_bundle::CloudBundleTaskState::Failed => "failed",
    }
}

fn export_cloud_meeting_bundle_in(
    connection: &Connection,
    session_id: MeetingSessionId,
) -> Result<cloud_bundle::CloudMeetingBundleV1, StoreError> {
    let session = connection
        .query_row(
            "SELECT phase, revision, title, origin_kind, preflight_json, created_at_utc_ms,
                started_at_utc_ms, ended_at_utc_ms, recovered_at_utc_ms, successful_plan_id,
                processing_status, retention_policy_json, delete_after_utc_ms,
                current_transcript_revision_id, current_diarization_generation_id,
                diarization_status, diarization_model_id, diarization_model_version,
                transcript_purged_at_utc_ms
         FROM meeting_sessions WHERE id = ?1",
            params![id(session_id)],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, i64>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, String>(3)?,
                    row.get::<_, String>(4)?,
                    row.get::<_, i64>(5)?,
                    row.get::<_, Option<i64>>(6)?,
                    row.get::<_, Option<i64>>(7)?,
                    row.get::<_, Option<i64>>(8)?,
                    row.get::<_, Option<String>>(9)?,
                    row.get::<_, String>(10)?,
                    row.get::<_, String>(11)?,
                    row.get::<_, Option<i64>>(12)?,
                    row.get::<_, Option<String>>(13)?,
                    row.get::<_, Option<String>>(14)?,
                    row.get::<_, String>(15)?,
                    row.get::<_, Option<String>>(16)?,
                    row.get::<_, Option<String>>(17)?,
                    row.get::<_, Option<i64>>(18)?,
                ))
            },
        )
        .optional()?
        .ok_or(StoreError::NotFound)?;
    let phase = phase_from_db(&session.0)?;
    if !matches!(
        phase,
        MeetingPhase::ReviewReady | MeetingPhase::RecoveryRequired
    ) {
        return Err(StoreError::Conflict);
    }
    let bundle_session = cloud_bundle::CloudBundleSession {
        session_id,
        phase,
        revision: from_i64(session.1)?,
        title: session.2,
        origin: decode_json(&session.3)?,
        preflight: decode_json(&session.4)?,
        created_at_utc_ms: session.5,
        started_at_utc_ms: session.6,
        ended_at_utc_ms: session.7,
        recovered_at_utc_ms: session.8,
        successful_plan_id: session
            .9
            .as_deref()
            .map(parse_uuid)
            .transpose()?
            .map(MeetingPlanId::from_uuid),
        processing_status: decode_json(&session.10)?,
        retention_policy: decode_json(&session.11)?,
        delete_after_utc_ms: session.12,
        current_transcript_revision_id: session
            .13
            .as_deref()
            .map(parse_uuid)
            .transpose()?
            .map(TranscriptRevisionId::from_uuid),
        current_diarization_generation_id: session
            .14
            .as_deref()
            .map(parse_uuid)
            .transpose()?
            .map(MeetingDiarizationGenerationId::from_uuid),
        diarization_status: diarization_status_from_db(&session.15)?,
        diarization_model_id: session.16,
        diarization_model_version: session.17,
    };

    let mut statement = connection.prepare(
        "SELECT plan_id, consent_id, attempt_number, schema_version, canonical_plan_json, created_at_utc_ms
         FROM meeting_run_plans WHERE session_id = ?1 ORDER BY attempt_number",
    )?;
    let run_plans = statement
        .query_map(params![id(session_id)], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, i64>(2)?,
                row.get::<_, i64>(3)?,
                row.get::<_, String>(4)?,
                row.get::<_, i64>(5)?,
            ))
        })?
        .collect::<Result<Vec<_>, _>>()?
        .into_iter()
        .map(|row| {
            Ok(cloud_bundle::CloudBundleRunPlan {
                plan_id: MeetingPlanId::from_uuid(parse_uuid(&row.0)?),
                consent_id: ConsentId::from_uuid(parse_uuid(&row.1)?),
                attempt_number: u32::try_from(row.2).map_err(|_| StoreError::Corrupt)?,
                schema_version: u32::try_from(row.3).map_err(|_| StoreError::Corrupt)?,
                canonical_plan: decode_json(&row.4)?,
                created_at_utc_ms: row.5,
            })
        })
        .collect::<Result<Vec<_>, StoreError>>()?;

    let mut statement = connection.prepare(
        "SELECT consent_id, attempt_number, preflight_revision, policy_version, acknowledgement_json,
                acknowledged_at_utc_ms FROM meeting_consents WHERE session_id = ?1 ORDER BY attempt_number",
    )?;
    let consents = statement
        .query_map(params![id(session_id)], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, i64>(1)?,
                row.get::<_, i64>(2)?,
                row.get::<_, i64>(3)?,
                row.get::<_, String>(4)?,
                row.get::<_, i64>(5)?,
            ))
        })?
        .collect::<Result<Vec<_>, _>>()?
        .into_iter()
        .map(|row| {
            Ok(cloud_bundle::CloudBundleConsent {
                consent_id: ConsentId::from_uuid(parse_uuid(&row.0)?),
                attempt_number: u32::try_from(row.1).map_err(|_| StoreError::Corrupt)?,
                preflight_revision: from_i64(row.2)?,
                policy_version: u32::try_from(row.3).map_err(|_| StoreError::Corrupt)?,
                acknowledgement: decode_json(&row.4)?,
                acknowledged_at_utc_ms: row.5,
            })
        })
        .collect::<Result<Vec<_>, StoreError>>()?;

    let mut statement = connection.prepare(
        "SELECT track_id, plan_id, source_kind, required, requested, descriptor_json,
                timestamp_bridge_json, format_json, first_offset_ns, last_offset_ns, health
         FROM meeting_source_tracks WHERE session_id = ?1 ORDER BY source_kind",
    )?;
    let source_tracks = statement
        .query_map(params![id(session_id)], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, i64>(3)?,
                row.get::<_, i64>(4)?,
                row.get::<_, String>(5)?,
                row.get::<_, String>(6)?,
                row.get::<_, Option<String>>(7)?,
                row.get::<_, Option<i64>>(8)?,
                row.get::<_, Option<i64>>(9)?,
                row.get::<_, String>(10)?,
            ))
        })?
        .collect::<Result<Vec<_>, _>>()?
        .into_iter()
        .map(|row| {
            Ok(cloud_bundle::CloudBundleSourceTrack {
                track_id: SourceTrackId::from_uuid(parse_uuid(&row.0)?),
                plan_id: MeetingPlanId::from_uuid(parse_uuid(&row.1)?),
                source_kind: source_kind_from_db(&row.2)?,
                required: row.3 != 0,
                requested: row.4 != 0,
                descriptor_json: row.5,
                timestamp_bridge: decode_json(&row.6)?,
                format: row.7.as_deref().map(decode_json).transpose()?,
                first_offset_ns: row.8.map(from_i64).transpose()?,
                last_offset_ns: row.9.map(from_i64).transpose()?,
                health: decode_json(&row.10)?,
            })
        })
        .collect::<Result<Vec<_>, StoreError>>()?;

    let mut statement = connection.prepare(
        "SELECT e.track_id, e.source_epoch, e.format_epoch, e.bridge_json,
                e.observed_host_monotonic_ns
         FROM meeting_source_clock_epochs e
         JOIN meeting_source_tracks t ON t.track_id = e.track_id
         WHERE t.session_id = ?1 ORDER BY e.track_id, e.source_epoch, e.format_epoch",
    )?;
    let source_clock_epochs = statement
        .query_map(params![id(session_id)], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, i64>(1)?,
                row.get::<_, i64>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, i64>(4)?,
            ))
        })?
        .collect::<Result<Vec<_>, _>>()?
        .into_iter()
        .map(|row| {
            Ok(cloud_bundle::CloudBundleSourceClockEpoch {
                track_id: SourceTrackId::from_uuid(parse_uuid(&row.0)?),
                source_epoch: SourceEpoch::new(from_i64(row.1)?),
                format_epoch: from_i64(row.2)?,
                bridge: decode_json(&row.3)?,
                observed_host_monotonic_ns: from_i64(row.4)?,
            })
        })
        .collect::<Result<Vec<_>, StoreError>>()?;

    let mut statement = connection.prepare(
        "SELECT sequence, start_offset_ns, end_offset_ns, close_reason
         FROM meeting_capture_windows WHERE session_id = ?1 ORDER BY sequence",
    )?;
    let capture_windows = statement
        .query_map(params![id(session_id)], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, i64>(1)?,
                row.get::<_, Option<i64>>(2)?,
                row.get::<_, Option<String>>(3)?,
            ))
        })?
        .collect::<Result<Vec<_>, _>>()?
        .into_iter()
        .map(|row| {
            Ok(cloud_bundle::CloudBundleCaptureWindow {
                sequence: from_i64(row.0)?,
                start_offset_ns: from_i64(row.1)?,
                end_offset_ns: row.2.map(from_i64).transpose()?,
                close_reason: row.3,
            })
        })
        .collect::<Result<Vec<_>, StoreError>>()?;

    let mut statement = connection.prepare(
        "SELECT g.track_id, g.source_epoch, g.start_offset_ns, g.end_offset_ns, g.reason,
                g.dropped_frames, g.observed_at_utc_ms
         FROM meeting_source_gaps g JOIN meeting_source_tracks t ON t.track_id = g.track_id
         WHERE t.session_id = ?1 ORDER BY g.gap_id",
    )?;
    let source_gaps = statement
        .query_map(params![id(session_id)], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, i64>(1)?,
                row.get::<_, Option<i64>>(2)?,
                row.get::<_, Option<i64>>(3)?,
                row.get::<_, String>(4)?,
                row.get::<_, Option<i64>>(5)?,
                row.get::<_, i64>(6)?,
            ))
        })?
        .collect::<Result<Vec<_>, _>>()?
        .into_iter()
        .map(|row| {
            Ok(cloud_bundle::CloudBundleSourceGap {
                track_id: SourceTrackId::from_uuid(parse_uuid(&row.0)?),
                source_epoch: SourceEpoch::new(from_i64(row.1)?),
                start_offset_ns: row.2.map(from_i64).transpose()?,
                end_offset_ns: row.3.map(from_i64).transpose()?,
                reason: decode_json(&row.4)?,
                dropped_frames: row.5.map(from_i64).transpose()?,
                observed_at_utc_ms: row.6,
            })
        })
        .collect::<Result<Vec<_>, StoreError>>()?;

    let mut statement = connection.prepare(
        "SELECT speaker_id, source_kind, display_name, revision, merged_into_speaker_id
         FROM meeting_speakers WHERE session_id = ?1 ORDER BY speaker_id",
    )?;
    let speakers = statement
        .query_map(params![id(session_id)], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, i64>(3)?,
                row.get::<_, Option<String>>(4)?,
            ))
        })?
        .collect::<Result<Vec<_>, _>>()?
        .into_iter()
        .map(|row| {
            Ok(cloud_bundle::CloudBundleSpeaker {
                speaker_id: SpeakerId::from_uuid(parse_uuid(&row.0)?),
                source_kind: source_kind_from_db(&row.1)?,
                display_name: row.2,
                revision: from_i64(row.3)?,
                merged_into_speaker_id: row
                    .4
                    .as_deref()
                    .map(parse_uuid)
                    .transpose()?
                    .map(SpeakerId::from_uuid),
            })
        })
        .collect::<Result<Vec<_>, StoreError>>()?;

    let mut statement = connection.prepare(
        "SELECT transcript_revision_id, engine_id, model_version, destination_json, source_set_json,
                language, state, created_at_utc_ms, completed_at_utc_ms, error_code
         FROM meeting_transcript_revisions WHERE session_id = ?1 ORDER BY created_at_utc_ms, transcript_revision_id",
    )?;
    let transcript_revisions = statement
        .query_map(params![id(session_id)], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, Option<String>>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, String>(4)?,
                row.get::<_, String>(5)?,
                row.get::<_, String>(6)?,
                row.get::<_, i64>(7)?,
                row.get::<_, Option<i64>>(8)?,
                row.get::<_, Option<String>>(9)?,
            ))
        })?
        .collect::<Result<Vec<_>, _>>()?
        .into_iter()
        .map(|row| {
            Ok(cloud_bundle::CloudBundleTranscriptRevision {
                transcript_revision_id: TranscriptRevisionId::from_uuid(parse_uuid(&row.0)?),
                engine_id: row.1,
                model_version: row.2,
                destination: decode_json(&row.3)?,
                source_set: decode_json(&row.4)?,
                language: row.5,
                state: cloud_bundle_task_state_from_db(&row.6)?,
                created_at_utc_ms: row.7,
                completed_at_utc_ms: row.8,
                error_code: row.9,
            })
        })
        .collect::<Result<Vec<_>, StoreError>>()?;

    let mut learned_text_by_segment =
        transcript_corrections::learned_projection_in(connection, session_id)?;
    let mut statement = connection.prepare(
        "SELECT s.segment_id, s.transcript_revision_id, s.track_id, s.ordinal, s.start_offset_ns,
                s.end_offset_ns, s.speaker_id, s.base_text, s.confidence_milli
         FROM meeting_transcript_segments s
         JOIN meeting_transcript_revisions r ON r.transcript_revision_id = s.transcript_revision_id
         WHERE r.session_id = ?1 ORDER BY s.transcript_revision_id, s.ordinal",
    )?;
    let transcript_segments = statement
        .query_map(params![id(session_id)], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, i64>(3)?,
                row.get::<_, i64>(4)?,
                row.get::<_, i64>(5)?,
                row.get::<_, String>(6)?,
                row.get::<_, String>(7)?,
                row.get::<_, Option<i64>>(8)?,
            ))
        })?
        .collect::<Result<Vec<_>, _>>()?
        .into_iter()
        .map(|row| {
            let segment_id = TranscriptSegmentId::from_uuid(parse_uuid(&row.0)?);
            Ok(cloud_bundle::CloudBundleTranscriptSegment {
                segment_id,
                transcript_revision_id: TranscriptRevisionId::from_uuid(parse_uuid(&row.1)?),
                track_id: SourceTrackId::from_uuid(parse_uuid(&row.2)?),
                ordinal: from_i64(row.3)?,
                start_offset_ns: from_i64(row.4)?,
                end_offset_ns: from_i64(row.5)?,
                speaker_id: SpeakerId::from_uuid(parse_uuid(&row.6)?),
                base_text: row.7,
                learned_text: learned_text_by_segment.remove(&segment_id),
                confidence_milli: row
                    .8
                    .map(|value| u16::try_from(value).map_err(|_| StoreError::Corrupt))
                    .transpose()?,
            })
        })
        .collect::<Result<Vec<_>, StoreError>>()?;

    let mut statement = connection.prepare(
        "SELECT e.segment_id, e.edit_sequence, e.replacement_text, e.removed, e.operator_at_utc_ms
         FROM meeting_segment_edits e
         JOIN meeting_transcript_segments s ON s.segment_id = e.segment_id
         JOIN meeting_transcript_revisions r ON r.transcript_revision_id = s.transcript_revision_id
         WHERE r.session_id = ?1 ORDER BY e.segment_id, e.edit_sequence",
    )?;
    let segment_edits = statement
        .query_map(params![id(session_id)], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, i64>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, i64>(3)?,
                row.get::<_, i64>(4)?,
            ))
        })?
        .collect::<Result<Vec<_>, _>>()?
        .into_iter()
        .map(|row| {
            Ok(cloud_bundle::CloudBundleSegmentEdit {
                segment_id: TranscriptSegmentId::from_uuid(parse_uuid(&row.0)?),
                edit_sequence: from_i64(row.1)?,
                replacement_text: row.2,
                removed: row.3 != 0,
                operator_at_utc_ms: row.4,
            })
        })
        .collect::<Result<Vec<_>, StoreError>>()?;

    let notes = notes_for_session(connection, session_id)?;
    let mut statement = connection.prepare(
        "SELECT artifact_id, kind, transcript_revision_id, input_revision, state, created_at_utc_ms
         FROM meeting_artifacts WHERE session_id = ?1 ORDER BY created_at_utc_ms, artifact_id",
    )?;
    let artifacts = statement
        .query_map(params![id(session_id)], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, Option<String>>(2)?,
                row.get::<_, i64>(3)?,
                row.get::<_, String>(4)?,
                row.get::<_, i64>(5)?,
            ))
        })?
        .collect::<Result<Vec<_>, _>>()?
        .into_iter()
        .map(|row| {
            Ok(cloud_bundle::CloudBundleArtifact {
                artifact_id: MeetingArtifactId::from_uuid(parse_uuid(&row.0)?),
                kind: artifact_kind_from_db(&row.1)?,
                transcript_revision_id: row
                    .2
                    .as_deref()
                    .map(parse_uuid)
                    .transpose()?
                    .map(TranscriptRevisionId::from_uuid),
                input_revision: from_i64(row.3)?,
                state: artifact_state_from_db(&row.4)?,
                created_at_utc_ms: row.5,
            })
        })
        .collect::<Result<Vec<_>, StoreError>>()?;

    // A receipt describes this Mac's run ("on this Mac"), which is false on
    // whatever Mac or recipient reads the bundle.
    let artifact_revisions = artifact_revisions_for_session(connection, session_id)?
        .into_iter()
        .map(|revision| MeetingArtifactRevision {
            receipt: None,
            ..revision
        })
        .collect::<Vec<_>>();
    let questions = question_history_for_session(connection, session_id)?;
    let mut statement = connection.prepare(
        "SELECT generation_id, transcript_revision_id, input_revision, model_id, model_version,
                state, created_at_utc_ms, completed_at_utc_ms
         FROM meeting_diarization_generations WHERE session_id = ?1 ORDER BY created_at_utc_ms, generation_id",
    )?;
    let diarization_generations = statement
        .query_map(params![id(session_id)], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, i64>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, String>(4)?,
                row.get::<_, String>(5)?,
                row.get::<_, i64>(6)?,
                row.get::<_, Option<i64>>(7)?,
            ))
        })?
        .collect::<Result<Vec<_>, _>>()?
        .into_iter()
        .map(|row| {
            Ok(cloud_bundle::CloudBundleDiarizationGeneration {
                generation_id: MeetingDiarizationGenerationId::from_uuid(parse_uuid(&row.0)?),
                transcript_revision_id: TranscriptRevisionId::from_uuid(parse_uuid(&row.1)?),
                input_revision: from_i64(row.2)?,
                model_id: row.3,
                model_version: row.4,
                state: cloud_bundle_task_state_from_db(&row.5)?,
                created_at_utc_ms: row.6,
                completed_at_utc_ms: row.7,
            })
        })
        .collect::<Result<Vec<_>, StoreError>>()?;

    let mut statement = connection.prepare(
        "SELECT a.generation_id, a.segment_id, a.speaker_id, a.assignment_kind
         FROM meeting_diarization_assignments a
         JOIN meeting_diarization_generations g ON g.generation_id = a.generation_id
         WHERE g.session_id = ?1 ORDER BY a.generation_id, a.segment_id",
    )?;
    let diarization_assignments = statement
        .query_map(params![id(session_id)], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
            ))
        })?
        .collect::<Result<Vec<_>, _>>()?
        .into_iter()
        .map(|row| {
            Ok(cloud_bundle::CloudBundleDiarizationAssignment {
                generation_id: MeetingDiarizationGenerationId::from_uuid(parse_uuid(&row.0)?),
                segment_id: TranscriptSegmentId::from_uuid(parse_uuid(&row.1)?),
                speaker_id: SpeakerId::from_uuid(parse_uuid(&row.2)?),
                assignment_kind: speaker_assignment_from_db(&row.3)?,
            })
        })
        .collect::<Result<Vec<_>, StoreError>>()?;

    Ok(cloud_bundle::CloudMeetingBundleV1 {
        format_version: cloud_bundle::CLOUD_MEETING_BUNDLE_VERSION,
        audio_included: false,
        conversation_context: Some(context::context_in(connection, session_id)?),
        transcript_purged_at_utc_ms: session.18,
        retained_analytics: if session.18.is_some() {
            connection
                .query_row(
                    "SELECT metrics_json FROM meeting_conversation_metrics WHERE session_id = ?1",
                    params![id(session_id)],
                    |row| row.get::<_, String>(0),
                )
                .optional()?
                .map(|json| decode_json(&json))
                .transpose()?
        } else {
            None
        },
        session: bundle_session,
        run_plans,
        consents,
        source_tracks,
        source_clock_epochs,
        capture_windows,
        source_gaps,
        speakers,
        transcript_revisions,
        transcript_segments,
        segment_edits,
        notes,
        user_notes: Some(user_notes_row(
            connection,
            session_id,
            MeetingNotesTemplate::General.into(),
        )?),
        artifacts,
        artifact_revisions,
        questions,
        diarization_generations,
        diarization_assignments,
    })
}

fn default_retention_policy_in(
    connection: &Connection,
) -> Result<(MeetingRetentionPolicy, u64), StoreError> {
    let (policy, revision): (String, i64) = connection.query_row(
        "SELECT policy_json, revision FROM meeting_retention_policy WHERE singleton = 1",
        [],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    Ok((
        decode_json(&policy)?,
        u64::try_from(revision).map_err(|_| StoreError::Corrupt)?,
    ))
}

/// A meeting from another Mac or back from the trash follows this Mac's
/// whole-meeting setting, counted from its end, not the deadline it carries.
fn import_cloud_meeting_bundle_in(
    transaction: &Transaction<'_>,
    bundle: &cloud_bundle::CloudMeetingBundleV1,
) -> Result<(), StoreError> {
    let session_id = bundle.session.session_id;
    let exists: bool = transaction.query_row(
        "SELECT EXISTS(SELECT 1 FROM meeting_sessions WHERE id = ?1)",
        params![id(session_id)],
        |row| row.get(0),
    )?;
    if exists {
        return Err(StoreError::Conflict);
    }
    let (retention_policy, _) = default_retention_policy_in(transaction)?;
    let delete_after_utc_ms = match (bundle.session.phase, bundle.session.ended_at_utc_ms) {
        (MeetingPhase::ReviewReady, Some(ended_at)) => {
            retention_policy.delete_after_utc_ms(ended_at)
        }
        _ => None,
    };
    transaction.execute(
        "INSERT INTO meeting_sessions (
            id, phase, revision, title, origin_kind, preflight_json, created_at_utc_ms,
            started_at_utc_ms, ended_at_utc_ms, recovered_at_utc_ms, successful_plan_id,
            processing_status, retention_policy_json, delete_after_utc_ms,
            current_transcript_revision_id, current_diarization_generation_id,
            diarization_status, diarization_model_id, diarization_model_version,
            transcript_purged_at_utc_ms
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, NULL, ?11, ?12, ?13,
                   NULL, NULL, ?14, ?15, ?16, ?17)",
        params![
            id(session_id),
            phase_db(bundle.session.phase),
            to_i64(bundle.session.revision)?,
            bundle.session.title,
            encode_json(&bundle.session.origin)?,
            encode_json(&bundle.session.preflight)?,
            bundle.session.created_at_utc_ms,
            bundle.session.started_at_utc_ms,
            bundle.session.ended_at_utc_ms,
            bundle.session.recovered_at_utc_ms,
            encode_json(&bundle.session.processing_status)?,
            encode_json(&retention_policy)?,
            delete_after_utc_ms,
            diarization_status_to_db(bundle.session.diarization_status),
            bundle.session.diarization_model_id,
            bundle.session.diarization_model_version,
            bundle.transcript_purged_at_utc_ms,
        ],
    )?;
    if let Some(context) = &bundle.conversation_context {
        context::import_in(transaction, context)?;
    }

    for consent in &bundle.consents {
        transaction.execute(
            "INSERT INTO meeting_consents (
                consent_id, session_id, attempt_number, preflight_revision, policy_version,
                acknowledgement_json, acknowledged_at_utc_ms
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![
                id(consent.consent_id),
                id(session_id),
                i64::from(consent.attempt_number),
                to_i64(consent.preflight_revision)?,
                i64::from(consent.policy_version),
                encode_json(&consent.acknowledgement)?,
                consent.acknowledged_at_utc_ms,
            ],
        )?;
    }
    for plan in &bundle.run_plans {
        transaction.execute(
            "INSERT INTO meeting_run_plans (
                plan_id, session_id, attempt_number, schema_version, consent_id,
                canonical_plan_json, created_at_utc_ms
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![
                id(plan.plan_id),
                id(session_id),
                i64::from(plan.attempt_number),
                i64::from(plan.schema_version),
                id(plan.consent_id),
                encode_json(&plan.canonical_plan)?,
                plan.created_at_utc_ms,
            ],
        )?;
    }
    for window in &bundle.capture_windows {
        transaction.execute(
            "INSERT INTO meeting_capture_windows (
                session_id, sequence, start_offset_ns, end_offset_ns, close_reason
             ) VALUES (?1, ?2, ?3, ?4, ?5)",
            params![
                id(session_id),
                to_i64(window.sequence)?,
                to_i64(window.start_offset_ns)?,
                window.end_offset_ns.map(to_i64).transpose()?,
                window.close_reason,
            ],
        )?;
    }
    for track in &bundle.source_tracks {
        transaction.execute(
            "INSERT INTO meeting_source_tracks (
                track_id, session_id, plan_id, source_kind, required, requested, descriptor_json,
                timestamp_bridge_json, format_json, first_offset_ns, last_offset_ns, health
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)",
            params![
                id(track.track_id),
                id(session_id),
                id(track.plan_id),
                track.source_kind.as_str(),
                bool_to_i64(track.required),
                bool_to_i64(track.requested),
                track.descriptor_json,
                encode_json(&track.timestamp_bridge)?,
                track.format.as_ref().map(encode_json).transpose()?,
                track.first_offset_ns.map(to_i64).transpose()?,
                track.last_offset_ns.map(to_i64).transpose()?,
                encode_json(&track.health)?,
            ],
        )?;
    }
    for epoch in &bundle.source_clock_epochs {
        transaction.execute(
            "INSERT INTO meeting_source_clock_epochs (
                track_id, source_epoch, format_epoch, bridge_json, observed_host_monotonic_ns
             ) VALUES (?1, ?2, ?3, ?4, ?5)",
            params![
                id(epoch.track_id),
                to_i64(epoch.source_epoch.get())?,
                to_i64(epoch.format_epoch)?,
                encode_json(&epoch.bridge)?,
                to_i64(epoch.observed_host_monotonic_ns)?,
            ],
        )?;
    }
    for gap in &bundle.source_gaps {
        transaction.execute(
            "INSERT INTO meeting_source_gaps (
                track_id, source_epoch, start_offset_ns, end_offset_ns, reason, dropped_frames,
                observed_at_utc_ms, details_json
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, '{}')",
            params![
                id(gap.track_id),
                to_i64(gap.source_epoch.get())?,
                gap.start_offset_ns.map(to_i64).transpose()?,
                gap.end_offset_ns.map(to_i64).transpose()?,
                encode_json(&gap.reason)?,
                gap.dropped_frames.map(to_i64).transpose()?,
                gap.observed_at_utc_ms,
            ],
        )?;
    }
    for speaker in &bundle.speakers {
        transaction.execute(
            "INSERT INTO meeting_speakers (
                speaker_id, session_id, source_kind, display_name, revision, merged_into_speaker_id
             ) VALUES (?1, ?2, ?3, ?4, ?5, NULL)",
            params![
                id(speaker.speaker_id),
                id(session_id),
                speaker.source_kind.as_str(),
                speaker.display_name,
                to_i64(speaker.revision)?,
            ],
        )?;
    }
    for speaker in &bundle.speakers {
        if let Some(merged_into_speaker_id) = speaker.merged_into_speaker_id {
            transaction.execute(
                "UPDATE meeting_speakers SET merged_into_speaker_id = ?1 WHERE speaker_id = ?2",
                params![id(merged_into_speaker_id), id(speaker.speaker_id)],
            )?;
        }
    }
    for revision in &bundle.transcript_revisions {
        transaction.execute(
            "INSERT INTO meeting_transcript_revisions (
                transcript_revision_id, session_id, engine_id, model_version, destination_json,
                source_set_json, language, state, created_at_utc_ms, completed_at_utc_ms, error_code
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
            params![
                id(revision.transcript_revision_id),
                id(session_id),
                revision.engine_id,
                revision.model_version,
                encode_json(&revision.destination)?,
                encode_json(&revision.source_set)?,
                revision.language,
                cloud_bundle_task_state_to_db(revision.state),
                revision.created_at_utc_ms,
                revision.completed_at_utc_ms,
                revision.error_code,
            ],
        )?;
    }
    for segment in &bundle.transcript_segments {
        transaction.execute(
            "INSERT INTO meeting_transcript_segments (
                segment_id, transcript_revision_id, track_id, ordinal, start_offset_ns,
                end_offset_ns, speaker_id, base_text, confidence_milli
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
            params![
                id(segment.segment_id),
                id(segment.transcript_revision_id),
                id(segment.track_id),
                to_i64(segment.ordinal)?,
                to_i64(segment.start_offset_ns)?,
                to_i64(segment.end_offset_ns)?,
                id(segment.speaker_id),
                segment.base_text,
                segment.confidence_milli.map(i64::from),
            ],
        )?;
    }
    for edit in &bundle.segment_edits {
        transaction.execute(
            "INSERT INTO meeting_segment_edits (
                segment_id, edit_sequence, replacement_text, removed, operator_at_utc_ms
             ) VALUES (?1, ?2, ?3, ?4, ?5)",
            params![
                id(edit.segment_id),
                to_i64(edit.edit_sequence)?,
                edit.replacement_text,
                bool_to_i64(edit.removed),
                edit.operator_at_utc_ms,
            ],
        )?;
    }
    for note in &bundle.notes {
        transaction.execute(
            "INSERT INTO meeting_notes (
                note_id, session_id, start_offset_ns, end_offset_ns, body, note_revision,
                created_at_utc_ms, updated_at_utc_ms
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            params![
                id(note.note_id),
                id(session_id),
                note.start_offset_ns.map(to_i64).transpose()?,
                note.end_offset_ns.map(to_i64).transpose()?,
                note.body,
                to_i64(note.revision)?,
                note.created_at_utc_ms,
                note.updated_at_utc_ms,
            ],
        )?;
    }
    if let Some(notes) = &bundle.user_notes {
        transaction.execute(
            "INSERT INTO meeting_user_notes (session_id, body, template_id, note_revision, updated_at_utc_ms, custom_template_id)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![id(session_id), notes.body, notes.template.artifact_template_id(),
                to_i64(notes.revision)?, notes.updated_at_utc_ms, notes.custom_template_id.map(id)],
        )?;
    }
    if let Some(metrics) = &bundle.retained_analytics {
        transaction.execute(
            "INSERT INTO meeting_conversation_metrics (session_id, input_revision, metrics_json, computed_at_utc_ms)
             VALUES (?1, ?2, ?3, ?4)",
            params![id(session_id), to_i64(bundle.session.revision)?, encode_json(metrics)?,
                bundle.transcript_purged_at_utc_ms.unwrap_or(bundle.session.created_at_utc_ms)],
        )?;
    }
    for artifact in &bundle.artifacts {
        transaction.execute(
            "INSERT INTO meeting_artifacts (
                artifact_id, session_id, kind, transcript_revision_id, input_revision, state,
                created_at_utc_ms
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![
                id(artifact.artifact_id),
                id(session_id),
                cloud_artifact_kind_to_db(artifact.kind),
                artifact.transcript_revision_id.map(id),
                to_i64(artifact.input_revision)?,
                artifact_state_to_db(artifact.state),
                artifact.created_at_utc_ms,
            ],
        )?;
    }
    for artifact in &bundle.artifact_revisions {
        transaction.execute(
            "INSERT INTO meeting_artifact_revisions (
                artifact_id, session_id, transcript_revision_id, input_revision, template_id,
                template_version, generation_key, state, content_json, generated_at_utc_ms
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
            params![
                id(artifact.artifact_id),
                id(session_id),
                id(artifact.transcript_revision_id),
                to_i64(artifact.input_revision)?,
                artifact.template_id,
                i64::from(artifact.template_version),
                artifact.generation_key,
                artifact_state_to_db(artifact.state),
                artifact.content.as_ref().map(encode_json).transpose()?,
                artifact.generated_at_utc_ms,
            ],
        )?;
    }
    for question in &bundle.questions {
        let question_text = question.question.as_deref().ok_or(StoreError::Invalid)?;
        transaction.execute(
            "INSERT INTO meeting_questions (
                question_id, session_id, question_text, answer_state, answer_text, revision,
                created_at_utc_ms, scope_json, input_revision
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
            params![
                id(question.question_id),
                id(session_id),
                question_text,
                meeting_answer_state_to_db(question.state),
                question.answer,
                to_i64(question.revision)?,
                question.created_at_utc_ms,
                encode_json(&question.scope)?,
                to_i64(question.input_revision)?,
            ],
        )?;
        for (ordinal, citation) in question.citations.iter().enumerate() {
            transaction.execute(
                "INSERT INTO meeting_question_citations (question_id, ordinal, citation_json)
                 VALUES (?1, ?2, ?3)",
                params![
                    id(question.question_id),
                    i64::try_from(ordinal).map_err(|_| StoreError::Invalid)?,
                    encode_json(citation)?,
                ],
            )?;
        }
    }
    for generation in &bundle.diarization_generations {
        transaction.execute(
            "INSERT INTO meeting_diarization_generations (
                generation_id, session_id, transcript_revision_id, input_revision, model_id,
                model_version, state, created_at_utc_ms, completed_at_utc_ms
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
            params![
                id(generation.generation_id),
                id(session_id),
                id(generation.transcript_revision_id),
                to_i64(generation.input_revision)?,
                generation.model_id,
                generation.model_version,
                cloud_bundle_task_state_to_db(generation.state),
                generation.created_at_utc_ms,
                generation.completed_at_utc_ms,
            ],
        )?;
    }
    for assignment in &bundle.diarization_assignments {
        transaction.execute(
            "INSERT INTO meeting_diarization_assignments (
                generation_id, segment_id, speaker_id, assignment_kind
             ) VALUES (?1, ?2, ?3, ?4)",
            params![
                id(assignment.generation_id),
                id(assignment.segment_id),
                id(assignment.speaker_id),
                speaker_assignment_to_db(assignment.assignment_kind),
            ],
        )?;
    }
    let changed = transaction.execute(
        "UPDATE meeting_sessions SET successful_plan_id = ?1,
                current_transcript_revision_id = ?2, current_diarization_generation_id = ?3,
                diarization_status = ?4, diarization_model_id = ?5, diarization_model_version = ?6
         WHERE id = ?7",
        params![
            bundle.session.successful_plan_id.map(id),
            bundle.session.current_transcript_revision_id.map(id),
            bundle.session.current_diarization_generation_id.map(id),
            diarization_status_to_db(bundle.session.diarization_status),
            bundle.session.diarization_model_id,
            bundle.session.diarization_model_version,
            id(session_id),
        ],
    )?;
    if changed != 1 {
        return Err(StoreError::Corrupt);
    }
    Ok(())
}

fn cloud_artifact_kind_to_db(kind: MeetingArtifactKind) -> &'static str {
    match kind {
        MeetingArtifactKind::Notes => "notes",
        MeetingArtifactKind::Actions => "actions",
        MeetingArtifactKind::Decisions => "decisions",
        MeetingArtifactKind::Topics => "topics",
    }
}

fn artifact_kind_from_db(value: &str) -> Result<MeetingArtifactKind, StoreError> {
    match value {
        "notes" => Ok(MeetingArtifactKind::Notes),
        "actions" => Ok(MeetingArtifactKind::Actions),
        "decisions" => Ok(MeetingArtifactKind::Decisions),
        "topics" => Ok(MeetingArtifactKind::Topics),
        _ => Err(StoreError::Corrupt),
    }
}

fn phase_from_db(value: &str) -> Result<MeetingPhase, StoreError> {
    match value {
        "preflight" => Ok(MeetingPhase::Preflight),
        "starting" => Ok(MeetingPhase::Starting),
        "capturing_recording" => Ok(MeetingPhase::CapturingRecording),
        "capturing_pausing" => Ok(MeetingPhase::CapturingPausing),
        "capturing_paused" => Ok(MeetingPhase::CapturingPaused),
        "capturing_resuming" => Ok(MeetingPhase::CapturingResuming),
        "stopping" => Ok(MeetingPhase::Stopping),
        "processing" => Ok(MeetingPhase::Processing),
        "review_ready" => Ok(MeetingPhase::ReviewReady),
        "recovery_required" => Ok(MeetingPhase::RecoveryRequired),
        "deleting" => Ok(MeetingPhase::Deleting),
        _ => Err(StoreError::Corrupt),
    }
}

fn source_kind_from_db(value: &str) -> Result<SourceKind, StoreError> {
    match value {
        "microphone" => Ok(SourceKind::Microphone),
        "system_audio" => Ok(SourceKind::SystemAudio),
        _ => Err(StoreError::Corrupt),
    }
}

fn diarization_status_to_db(status: DiarizationStatus) -> &'static str {
    match status {
        DiarizationStatus::NotRequested => "not_requested",
        DiarizationStatus::ModelUnavailable => "model_unavailable",
        DiarizationStatus::Downloading => "downloading",
        DiarizationStatus::Running => "running",
        DiarizationStatus::Succeeded => "succeeded",
        DiarizationStatus::Failed => "failed",
    }
}

fn diarization_status_from_db(value: &str) -> Result<DiarizationStatus, StoreError> {
    match value {
        "not_requested" => Ok(DiarizationStatus::NotRequested),
        "model_unavailable" => Ok(DiarizationStatus::ModelUnavailable),
        "downloading" => Ok(DiarizationStatus::Downloading),
        "running" => Ok(DiarizationStatus::Running),
        "succeeded" => Ok(DiarizationStatus::Succeeded),
        "failed" => Ok(DiarizationStatus::Failed),
        _ => Err(StoreError::Corrupt),
    }
}

fn speaker_assignment_to_db(assignment: SpeakerAssignmentKind) -> &'static str {
    match assignment {
        SpeakerAssignmentKind::LocalSpeaker => "local_speaker",
        SpeakerAssignmentKind::SystemSpeaker => "system_speaker",
        SpeakerAssignmentKind::Unknown => "unknown",
        SpeakerAssignmentKind::Overlap => "overlap",
    }
}

fn speaker_assignment_from_db(value: &str) -> Result<SpeakerAssignmentKind, StoreError> {
    match value {
        "local_speaker" => Ok(SpeakerAssignmentKind::LocalSpeaker),
        "system_speaker" => Ok(SpeakerAssignmentKind::SystemSpeaker),
        "unknown" => Ok(SpeakerAssignmentKind::Unknown),
        "overlap" => Ok(SpeakerAssignmentKind::Overlap),
        _ => Err(StoreError::Corrupt),
    }
}

fn artifact_state_to_db(state: MeetingArtifactState) -> &'static str {
    match state {
        MeetingArtifactState::Current => "current",
        MeetingArtifactState::OutOfDate => "out_of_date",
        MeetingArtifactState::Failed => "failed",
    }
}

fn artifact_state_from_db(value: &str) -> Result<MeetingArtifactState, StoreError> {
    match value {
        "current" => Ok(MeetingArtifactState::Current),
        "out_of_date" => Ok(MeetingArtifactState::OutOfDate),
        "failed" => Ok(MeetingArtifactState::Failed),
        _ => Err(StoreError::Corrupt),
    }
}

fn meeting_answer_state_to_db(state: MeetingAnswerState) -> &'static str {
    match state {
        MeetingAnswerState::Supported => "supported",
        MeetingAnswerState::InsufficientEvidence => "insufficient_evidence",
        MeetingAnswerState::Unavailable => "unavailable",
        MeetingAnswerState::OutOfDate => "out_of_date",
        MeetingAnswerState::Forgotten => "forgotten",
    }
}

fn meeting_answer_state_from_db(value: &str) -> Result<MeetingAnswerState, StoreError> {
    match value {
        "supported" => Ok(MeetingAnswerState::Supported),
        "insufficient_evidence" => Ok(MeetingAnswerState::InsufficientEvidence),
        "unavailable" => Ok(MeetingAnswerState::Unavailable),
        "out_of_date" => Ok(MeetingAnswerState::OutOfDate),
        "forgotten" => Ok(MeetingAnswerState::Forgotten),
        _ => Err(StoreError::Corrupt),
    }
}

fn meeting_fts_match_query(user_text: &str) -> Option<String> {
    let mut expression = String::new();
    for token in user_text
        .split_whitespace()
        .filter(|token| token.chars().any(char::is_alphanumeric))
    {
        if !expression.is_empty() {
            expression.push(' ');
        }
        expression.push('"');
        for character in token.chars() {
            if character == '"' {
                expression.push('"');
            }
            expression.push(character);
        }
        expression.push_str("\"*");
    }
    (!expression.is_empty()).then_some(expression)
}

fn bounded_text(value: &str, limit: usize) -> String {
    bounded_str(value, limit).to_string()
}

fn bounded_str(value: &str, limit: usize) -> &str {
    if value.len() <= limit {
        return value;
    }
    let mut end = limit;
    while !value.is_char_boundary(end) {
        end -= 1;
    }
    &value[..end]
}

fn id<T: Into<Uuid>>(value: T) -> String {
    value.into().to_string()
}

macro_rules! id_into_uuid {
    ($($type:ty),+ $(,)?) => {
        $(
            impl From<$type> for Uuid {
                fn from(value: $type) -> Self {
                    value.uuid()
                }
            }
        )+
    };
}

id_into_uuid!(
    MeetingSessionId,
    MeetingPlanId,
    ConsentId,
    SourceTrackId,
    TranscriptRevisionId,
    TranscriptSegmentId,
    SpeakerId,
    ManualNoteId,
    MeetingSuggestionId,
    MeetingOperationId,
    MeetingDeletionJobId,
    MeetingExportReceiptId,
    MeetingQuestionId,
    MeetingArtifactId,
    MeetingDiarizationGenerationId,
    SavedPromptId,
    PromptRunId,
    MeetingFolderId,
    MeetingTemplateId,
);

fn encode_json<T: Serialize + ?Sized>(value: &T) -> Result<String, StoreError> {
    serde_json::to_string(value).map_err(|_| StoreError::Corrupt)
}

fn decode_json<T: DeserializeOwned>(value: &str) -> Result<T, StoreError> {
    serde_json::from_str(value).map_err(|_| StoreError::Corrupt)
}

fn parse_uuid(value: &str) -> Result<Uuid, StoreError> {
    Uuid::parse_str(value).map_err(|_| StoreError::Corrupt)
}

fn to_i64(value: u64) -> Result<i64, StoreError> {
    i64::try_from(value).map_err(|_| StoreError::Invalid)
}

fn from_i64(value: i64) -> Result<u64, StoreError> {
    u64::try_from(value).map_err(|_| StoreError::Corrupt)
}

fn optional_i64(value: Option<u64>) -> Result<Option<i64>, StoreError> {
    value.map(to_i64).transpose()
}

fn bool_to_i64(value: bool) -> i64 {
    i64::from(value)
}

fn utc_now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

fn read_u64(bytes: &[u8]) -> u64 {
    let mut array = [0_u8; 8];
    array.copy_from_slice(bytes);
    u64::from_le_bytes(array)
}

fn read_u32(bytes: &[u8]) -> u32 {
    let mut array = [0_u8; 4];
    array.copy_from_slice(bytes);
    u32::from_le_bytes(array)
}

fn read_u16(bytes: &[u8]) -> u16 {
    let mut array = [0_u8; 2];
    array.copy_from_slice(bytes);
    u16::from_le_bytes(array)
}

fn to_sql_error(_: StoreError) -> rusqlite::Error {
    rusqlite::Error::InvalidQuery
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::analytics::DashboardTrendRange;
    use crate::meeting::processing::{
        MeetingTextGenerationError, MeetingTextGenerator, ReplyShape,
    };
    use crate::secrets::SecretManager;
    use std::borrow::Cow;
    use std::sync::{mpsc, Barrier};
    use std::thread;
    use std::time::Duration;
    use tempfile::TempDir;

    struct CapturingLedgerGenerator {
        citation: String,
        evidence: Arc<Mutex<Option<String>>>,
    }

    impl MeetingTextGenerator for CapturingLedgerGenerator {
        fn is_available(&self) -> bool {
            true
        }

        fn model_id(&self) -> &'static str {
            "test-ledger"
        }

        fn model_version(&self) -> Cow<'static, str> {
            Cow::Borrowed("test-ledger-v1")
        }

        fn max_input_bytes(&self) -> usize {
            usize::MAX
        }

        fn generate(
            &self,
            _system_prompt: &str,
            evidence: &str,
            _max_tokens: i32,
            _shape: ReplyShape,
        ) -> Result<String, MeetingTextGenerationError> {
            *self
                .evidence
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(evidence.to_string());
            Ok(serde_json::json!({
                "headline": "The speakers were merged.",
                "threads": [{
                    "topic": "Transcript",
                    "state": "closed",
                    "substantive": false,
                    "receipt": {
                        "quote": "one",
                        "speaker": "Canonical speaker",
                        "citations": [self.citation],
                    },
                    "owner": null,
                }],
                "open_loops": [],
                "commitments": [],
                "stances": [],
                "caveats": [],
            })
            .to_string())
        }
    }

    #[test]
    fn note_share_is_listable_and_revocable_without_a_meeting() {
        let (_directory, store) = store();
        let object_id = format!("note_{}", Uuid::new_v4());
        let input = CloudShareInput {
            share_id: "notesShareRegression123".to_owned(),
            object_id: object_id.clone(),
            source_session_id: None,
            expires_at_utc_ms: utc_now_ms() + 60_000,
            content_kind: CloudShareContentKind::BrowserMarkdown,
            encrypted_link_material: "test-local-link-material".to_owned(),
            outbox_id: None,
        };
        store.create_cloud_share(input.clone()).unwrap();
        let shares = store.cloud_note_shares(Some(&object_id)).unwrap();
        assert_eq!(shares[0].share_id, input.share_id);
        assert_eq!(shares[0].state, CloudShareState::Pending);
        assert!(store
            .cloud_note_shares(Some(&format!("note_{}", Uuid::new_v4())))
            .unwrap()
            .is_empty());
        store
            .revoke_cloud_share(&input.share_id, utc_now_ms())
            .unwrap();
        assert_eq!(
            store.cloud_note_shares(None).unwrap()[0].state,
            CloudShareState::Revoked
        );

        let mut invalid = input;
        invalid.share_id = "invalidCapabilityShare".to_owned();
        invalid.content_kind = CloudShareContentKind::CapabilityBundle;
        assert!(matches!(
            store.create_cloud_share(invalid),
            Err(StoreError::Invalid)
        ));
    }

    fn store() -> (TempDir, Arc<MeetingStore>) {
        let directory = TempDir::new().unwrap();
        let manager =
            SecretManager::with_backend(Arc::new(crate::secrets::MemorySecretBackend::new()));
        let key = tauri::async_runtime::block_on(manager.meeting_storage_key()).unwrap();
        let store = MeetingStore::open(directory.path().join("meetings"), key).unwrap();
        (directory, store)
    }

    fn preflight(session_id: MeetingSessionId) -> MeetingPreflightSnapshot {
        MeetingPreflightSnapshot {
            session_id,
            revision: 0,
            proposed_title: "Design sync".to_string(),
            origin: MeetingOrigin::Manual,
            sources: SourceKind::ALL
                .into_iter()
                .map(|source_kind| MeetingSourceSnapshot {
                    track_id: None,
                    source_kind,
                    required: true,
                    availability: SourceAvailability::Available,
                    health: SourceHealth::NotStarted,
                    format: None,
                    last_durable_offset_ns: None,
                    gap_count: 0,
                })
                .collect(),
            storage: StorageAvailability::Available,
            local_processing: SourceAvailability::Available,
            destination: ProcessingDestination::Local,
            microphone_device_uid: None,
            frozen_system_audio_application_bundle_ids: Vec::new(),
            accepted_known_missing_sources: Vec::new(),
            degraded_start_policy: DegradedStartPolicy::AbortIfRequiredSourceFails,
            required_acknowledgements: SourceKind::ALL.to_vec(),
            allowed_actions: vec![AllowedMeetingAction::Start],
        }
    }

    fn microphone_track(
        store: &Arc<MeetingStore>,
        timestamp_bridge: TimestampBridge,
    ) -> (MeetingSessionId, SourceTrackId, MeetingStoragePlan) {
        microphone_track_requesting(store, timestamp_bridge, &[SourceKind::Microphone])
    }

    /// The microphone lane of a meeting whose plan asked for `requested`.
    fn microphone_track_requesting(
        store: &Arc<MeetingStore>,
        timestamp_bridge: TimestampBridge,
        requested: &[SourceKind],
    ) -> (MeetingSessionId, SourceTrackId, MeetingStoragePlan) {
        let session_id = MeetingSessionId::new();
        store
            .create_preflight(
                StoreMutation {
                    operation_id: MeetingOperationId::new(),
                    actor: OperationActor::User,
                    requested_at_utc_ms: 1,
                    session_id,
                    expected_revision: 0,
                    command: MeetingCommandKind::PreflightCreate,
                },
                "Design sync".to_string(),
                MeetingOrigin::Manual,
                preflight(session_id),
                MeetingRetentionPolicy::Forever,
            )
            .unwrap();
        let storage = MeetingStoragePlan {
            format_version: 1,
            record_max_payload_bytes: 4_096,
            checkpoint_interval_ms: 1,
            source_lane_sample_capacity: 1_024,
            source_lane_descriptor_capacity: 4,
        };
        let plan = MeetingRunPlan {
            plan_id: MeetingPlanId::new(),
            session_id,
            consent_id: ConsentId::new(),
            attempt_number: 1,
            schema_version: 1,
            app_build: "test".to_string(),
            preflight_revision: 0,
            requested_sources: requested.to_vec(),
            required_sources: requested.to_vec(),
            accepted_known_missing_sources: Vec::new(),
            degraded_start_policy: DegradedStartPolicy::AbortIfRequiredSourceFails,
            microphone_device_uid: None,
            frozen_system_audio_application_bundle_ids: Vec::new(),
            session_clock_anchor: SessionClockAnchor {
                host_monotonic_anchor_ns: 0,
                wall_start_utc_ms: 0,
                clock_policy_version: 1,
            },
            storage: storage.clone(),
            language: "en".to_string(),
            asr_model_id: None,
            asr_model_version: None,
            diarization_model_id: None,
            diarization_model_version: None,
            destination: ProcessingDestination::Local,
            remote_acknowledgement: None,
            retention_policy: MeetingRetentionPolicy::Forever,
        };
        let consent = MeetingConsent {
            consent_id: plan.consent_id,
            session_id,
            attempt_number: 1,
            preflight_revision: 0,
            policy_version: 1,
            acknowledged_at_utc_ms: 0,
            provenance: MeetingConsentProvenance::Direct,
            microphone_acknowledged: true,
            system_audio_acknowledged: false,
            known_missing_sources_acknowledged: Vec::new(),
            degraded_start_policy: DegradedStartPolicy::AbortIfRequiredSourceFails,
            destination: ProcessingDestination::Local,
            remote_acknowledgement: None,
        };
        store
            .start_with_plan_and_consent(MeetingOperationId::new(), 1, &plan, &consent, 0)
            .unwrap();
        let track_id = SourceTrackId::new();
        store
            .create_track(TrackCreation {
                session_id,
                plan_id: plan.plan_id,
                source_kind: SourceKind::Microphone,
                required: true,
                requested: true,
                descriptor_json: "{}",
                report: SourceStartReport {
                    track_id,
                    source_kind: SourceKind::Microphone,
                    format: AudioFormat {
                        sample_rate_hz: 48_000,
                        channels: 1,
                    },
                    epoch: SourceEpoch::new(0),
                    format_epoch: 1,
                    timestamp_bridge,
                },
            })
            .unwrap();
        (session_id, track_id, storage)
    }

    const TEST_PACKET_FRAMES: u32 = 512;
    const TEST_PACKET_RATE: u32 = 48_000;

    fn test_packet_duration_ns() -> i64 {
        i64::from(TEST_PACKET_FRAMES) * 1_000_000_000 / i64::from(TEST_PACKET_RATE)
    }

    fn captured_packet(
        track_id: SourceTrackId,
        sequence: u64,
        native_timestamp_value: Option<i64>,
    ) -> CapturedPacket {
        CapturedPacket {
            track_id,
            source_epoch: SourceEpoch::new(0),
            format_epoch: 1,
            sequence,
            native_timestamp_value,
            native_timestamp_timescale: native_timestamp_value.map(|_| 1_000_000_000),
            host_monotonic_anchor_ns: native_timestamp_value
                .and_then(|value| value.try_into().ok()),
            sample_rate_hz: TEST_PACKET_RATE,
            channels: 1,
            frame_count: TEST_PACKET_FRAMES,
            discontinuity_flags: PacketDiscontinuityFlags::default(),
        }
    }

    fn review_ready_session(store: &MeetingStore, session_id: MeetingSessionId) -> u64 {
        store
            .create_preflight(
                StoreMutation {
                    operation_id: MeetingOperationId::new(),
                    actor: OperationActor::User,
                    requested_at_utc_ms: 1,
                    session_id,
                    expected_revision: 0,
                    command: MeetingCommandKind::PreflightCreate,
                },
                "Design sync".to_string(),
                MeetingOrigin::Manual,
                preflight(session_id),
                MeetingRetentionPolicy::Forever,
            )
            .expect("preflight");
        let preflight = store
            .session_snapshot(session_id)
            .expect("preflight snapshot");
        store
            .transition(StoreTransition {
                operation_id: None,
                actor: OperationActor::System,
                command: MeetingCommandKind::RecoveryFinalize,
                requested_at_utc_ms: 2,
                session_id,
                expected_revision: preflight.revision,
                allowed_from: &[MeetingPhase::Preflight],
                next_phase: MeetingPhase::ReviewReady,
                event_kind: "test_review_ready",
                reason_codes: Vec::new(),
            })
            .expect("review transition");
        store
            .session_snapshot(session_id)
            .expect("review snapshot")
            .revision
    }

    fn local_noon_ms(date: chrono::NaiveDate) -> i64 {
        date.and_hms_opt(12, 0, 0)
            .expect("local noon")
            .and_local_timezone(Local)
            .earliest()
            .expect("representable local noon")
            .timestamp_millis()
    }

    fn trend_session(store: &MeetingStore, created_at_utc_ms: i64) -> MeetingSessionId {
        let session_id = MeetingSessionId::new();
        review_ready_session(store, session_id);
        store
            .connection()
            .expect("store connection")
            .execute(
                "UPDATE meeting_sessions SET created_at_utc_ms = ?1 WHERE id = ?2",
                params![created_at_utc_ms, id(session_id)],
            )
            .expect("set trend session date");
        session_id
    }

    fn trend_artifacts(action_count: usize) -> GeneratedMeetingArtifacts {
        let text = CitedArtifactText {
            text: "generated".to_string(),
            citations: Vec::new(),
        };
        GeneratedMeetingArtifacts {
            summary: text.clone(),
            summary_trace: Vec::new(),
            outline: Vec::new(),
            decisions: Vec::new(),
            action_items: (0..action_count)
                .map(|_| MeetingActionItem {
                    text: text.clone(),
                    owner_text: None,
                    owner_edited: false,
                    due_text: None,
                })
                .collect(),
            key_questions: Vec::new(),
            risks: Vec::new(),
            follow_up_draft: text,
            ledger: None,
            ledger_failure: None,
            plain_because: None,
            plain: false,
            left_out: Vec::new(),
        }
    }

    fn seed_trend_metrics(store: &MeetingStore, session_id: MeetingSessionId) {
        let plan_id = MeetingPlanId::new();
        let microphone_track_id = SourceTrackId::new();
        let system_track_id = SourceTrackId::new();
        let current_transcript_revision_id = TranscriptRevisionId::new();
        let prior_transcript_revision_id = TranscriptRevisionId::new();
        let speaker_id = SpeakerId::new();
        let connection = store.connection().expect("store connection");
        let revision: i64 = connection
            .query_row(
                "SELECT revision FROM meeting_sessions WHERE id = ?1",
                params![id(session_id)],
                |row| row.get(0),
            )
            .expect("session revision");

        connection
            .execute(
                "INSERT INTO meeting_run_plans (
                    plan_id, session_id, attempt_number, schema_version, consent_id,
                    canonical_plan_json, created_at_utc_ms
                 ) VALUES (?1, ?2, 1, 1, ?3, '{}', 1)",
                params![id(plan_id), id(session_id), id(ConsentId::new())],
            )
            .expect("insert trend plan");
        for (track_id, source_kind) in [
            (microphone_track_id, "microphone"),
            (system_track_id, "system_audio"),
        ] {
            connection
                .execute(
                    "INSERT INTO meeting_source_tracks (
                        track_id, session_id, plan_id, source_kind, required, requested,
                        descriptor_json, timestamp_bridge_json, health
                     ) VALUES (?1, ?2, ?3, ?4, 1, 1, '{}', '{}', '\"healthy\"')",
                    params![id(track_id), id(session_id), id(plan_id), source_kind],
                )
                .expect("insert trend track");
        }
        for (track_id, start_offset_ns) in [
            (microphone_track_id, 0_i64),
            (system_track_id, 1_000_000_000_i64),
        ] {
            connection
                .execute(
                    "INSERT INTO meeting_track_records (
                        track_id, source_sequence, source_epoch, start_offset_ns, duration_ns,
                        frame_count, record_offset_bytes, record_bytes, durable_at_utc_ms
                     ) VALUES (?1, 0, 0, ?2, 2000000000, 1, 0, 1, 1)",
                    params![id(track_id), start_offset_ns],
                )
                .expect("insert durable trend record");
        }
        for transcript_revision_id in [prior_transcript_revision_id, current_transcript_revision_id]
        {
            connection
                .execute(
                    "INSERT INTO meeting_transcript_revisions (
                        transcript_revision_id, session_id, engine_id, destination_json,
                        source_set_json, language, state, created_at_utc_ms, completed_at_utc_ms
                     ) VALUES (?1, ?2, 'test', '{}', '[]', 'en', 'completed', 1, 1)",
                    params![id(transcript_revision_id), id(session_id)],
                )
                .expect("insert transcript revision");
        }
        connection
            .execute(
                "UPDATE meeting_sessions
                 SET current_transcript_revision_id = ?1
                 WHERE id = ?2",
                params![id(current_transcript_revision_id), id(session_id)],
            )
            .expect("set current transcript revision");
        connection
            .execute(
                "INSERT INTO meeting_speakers (
                    speaker_id, session_id, source_kind, display_name, revision
                 ) VALUES (?1, ?2, 'microphone', 'Speaker', 0)",
                params![id(speaker_id), id(session_id)],
            )
            .expect("insert trend speaker");
        for (transcript_revision_id, ordinal) in [
            (prior_transcript_revision_id, 0_i64),
            (current_transcript_revision_id, 0_i64),
            (current_transcript_revision_id, 1_i64),
        ] {
            connection
                .execute(
                    "INSERT INTO meeting_transcript_segments (
                        segment_id, transcript_revision_id, track_id, ordinal, start_offset_ns,
                        end_offset_ns, speaker_id, base_text, confidence_milli
                     ) VALUES (?1, ?2, ?3, ?4, 0, 1000000000, ?5, 'segment', NULL)",
                    params![
                        id(TranscriptSegmentId::new()),
                        id(transcript_revision_id),
                        id(microphone_track_id),
                        ordinal,
                        id(speaker_id)
                    ],
                )
                .expect("insert transcript segment");
        }
        let removed_current_segment_id = TranscriptSegmentId::new();
        connection
            .execute(
                "INSERT INTO meeting_transcript_segments (
                    segment_id, transcript_revision_id, track_id, ordinal, start_offset_ns,
                    end_offset_ns, speaker_id, base_text, confidence_milli
                 ) VALUES (?1, ?2, ?3, 2, 0, 1000000000, ?4, 'removed segment', NULL)",
                params![
                    id(removed_current_segment_id),
                    id(current_transcript_revision_id),
                    id(microphone_track_id),
                    id(speaker_id)
                ],
            )
            .expect("insert removed current transcript segment");
        connection
            .execute(
                "INSERT INTO meeting_segment_edits (
                    segment_id, edit_sequence, replacement_text, removed, operator_at_utc_ms
                 ) VALUES (?1, 0, '', 1, 1)",
                params![id(removed_current_segment_id)],
            )
            .expect("remove current transcript segment");
        for (artifact_id, transcript_revision_id, input_revision, state, content) in [
            (
                MeetingArtifactId::new(),
                prior_transcript_revision_id,
                revision,
                "current",
                trend_artifacts(5),
            ),
            (
                MeetingArtifactId::new(),
                current_transcript_revision_id,
                revision,
                "out_of_date",
                trend_artifacts(7),
            ),
            (
                MeetingArtifactId::new(),
                current_transcript_revision_id,
                revision
                    .checked_add(1)
                    .expect("test revision can be incremented"),
                "current",
                trend_artifacts(11),
            ),
            (
                MeetingArtifactId::new(),
                current_transcript_revision_id,
                revision,
                "current",
                trend_artifacts(2),
            ),
        ] {
            connection
                .execute(
                    "INSERT INTO meeting_artifact_revisions (
                        artifact_id, session_id, transcript_revision_id, input_revision,
                        template_id, template_version, generation_key, state, content_json,
                        generated_at_utc_ms
                     ) VALUES (?1, ?2, ?3, ?4, 'test', 1, ?5, ?6, ?7, 1)",
                    params![
                        id(artifact_id),
                        id(session_id),
                        id(transcript_revision_id),
                        input_revision,
                        id(artifact_id),
                        state,
                        encode_json(&content).expect("encode trend artifact")
                    ],
                )
                .expect("insert trend artifact");
        }
    }

    #[test]
    fn preflight_readiness_is_projected_and_refreshed() {
        let (_directory, store) = store();
        let session_id = MeetingSessionId::new();
        let mut initial = preflight(session_id);
        initial.local_processing = SourceAvailability::DeviceUnavailable;
        initial.sources[1].availability = SourceAvailability::DeviceUnavailable;
        store
            .create_preflight(
                StoreMutation {
                    operation_id: MeetingOperationId::new(),
                    actor: OperationActor::User,
                    requested_at_utc_ms: 1,
                    session_id,
                    expected_revision: 0,
                    command: MeetingCommandKind::PreflightCreate,
                },
                initial.proposed_title.clone(),
                initial.origin,
                initial,
                MeetingRetentionPolicy::Forever,
            )
            .expect("create preflight");

        let initial_snapshot = store
            .session_snapshot(session_id)
            .expect("initial session snapshot");
        assert_eq!(
            initial_snapshot.preflight_local_processing,
            Some(SourceAvailability::DeviceUnavailable)
        );
        assert_eq!(initial_snapshot.sources.len(), SourceKind::ALL.len());
        assert_eq!(
            initial_snapshot.sources[1].availability,
            SourceAvailability::DeviceUnavailable
        );

        let mut refreshed = preflight(session_id);
        refreshed.revision = 1;
        store
            .refresh_preflight(MeetingOperationId::new(), 2, session_id, 0, refreshed)
            .expect("refresh preflight");

        let refreshed_snapshot = store
            .session_snapshot(session_id)
            .expect("refreshed session snapshot");
        assert_eq!(
            refreshed_snapshot.preflight_local_processing,
            Some(SourceAvailability::Available)
        );
        assert!(refreshed_snapshot
            .sources
            .iter()
            .all(|source| source.availability == SourceAvailability::Available));
    }

    #[test]
    fn meeting_trend_zero_fills_an_empty_requested_range() {
        let (_directory, store) = store();
        let now = Local::now();
        for range in [
            DashboardTrendRange::Days7,
            DashboardTrendRange::Days30,
            DashboardTrendRange::Days180,
        ] {
            let request = DashboardTrendRequest { range };
            let trend = store
                .trend_projection_at(request, now.clone())
                .expect("empty meeting trend");

            let MeetingTrendProjection::Available {
                range: returned_range,
                range_total,
                all_time,
                points,
                ..
            } = trend
            else {
                panic!("opened store must have an available trend projection");
            };
            assert_eq!(returned_range, range);
            assert_eq!(points.len(), range.days());
            assert!(points.iter().all(|point| {
                point.meetings == 0
                    && point.verified_captured_duration_ms == 0
                    && point.transcript_segments == 0
                    && point.generated_action_items == 0
            }));
            assert_eq!(range_total.meetings, 0);
            assert_eq!(all_time.meetings, 0);
        }
    }

    #[test]
    fn meeting_trend_uses_retained_sessions_current_segments_artifacts_and_unfiltered_data() {
        let (_directory, store) = store();
        let request = DashboardTrendRequest {
            range: DashboardTrendRange::Days7,
        };
        let now = Local::now();
        let calendar =
            LocalCalendarRange::at(now.clone(), request.range).expect("local calendar range");
        let dates = calendar.local_dates().expect("requested local dates");

        let captured = trend_session(&store, local_noon_ms(dates[0]));
        seed_trend_metrics(&store, captured);
        trend_session(&store, local_noon_ms(dates[2]));
        let deleting = trend_session(&store, local_noon_ms(dates[1]));
        let deleted = trend_session(&store, local_noon_ms(dates[3]));
        trend_session(&store, calendar.end_exclusive_utc_ms());

        {
            let connection = store.connection().expect("store connection");
            connection
                .execute(
                    "UPDATE meeting_sessions SET phase = 'deleting' WHERE id = ?1",
                    params![id(deleting)],
                )
                .expect("tombstone meeting");
            connection
                .execute(
                    "DELETE FROM meeting_sessions WHERE id = ?1",
                    params![id(deleted)],
                )
                .expect("delete meeting");
            connection
                .execute(
                    "UPDATE meeting_sessions SET title = 'captured only' WHERE id = ?1",
                    params![id(captured)],
                )
                .expect("set the title searched before the trend");
        }

        let filtered = store
            .search_evidence(&[captured], "captured", 10)
            .expect("narrowed meeting search");
        assert_eq!(filtered.len(), 1);
        assert_eq!(filtered[0].citation.session_id, captured);

        let trend = store
            .trend_projection_at(request, now)
            .expect("meeting trend");

        let MeetingTrendProjection::Available {
            range,
            range_total,
            all_time,
            points,
            ..
        } = trend
        else {
            panic!("opened store must have an available trend projection");
        };
        assert_eq!(range, DashboardTrendRange::Days7);
        assert_eq!(points.len(), 7);
        assert_eq!(points[0].meetings, 1);
        assert_eq!(points[0].verified_captured_duration_ms, 3_000);
        assert_eq!(points[0].transcript_segments, 2);
        assert_eq!(points[0].generated_action_items, 2);
        assert_eq!(points[1].meetings, 0);
        assert_eq!(points[2].meetings, 1);
        assert_eq!(points[2].verified_captured_duration_ms, 0);
        assert_eq!(points[2].transcript_segments, 0);
        assert_eq!(points[2].generated_action_items, 0);
        assert_eq!(range_total.meetings, 2);
        assert_eq!(range_total.verified_captured_duration_ms, 3_000);
        assert_eq!(range_total.transcript_segments, 2);
        assert_eq!(range_total.generated_action_items, 2);
        assert_eq!(all_time.meetings, 3);
        assert_eq!(all_time.verified_captured_duration_ms, 3_000);
        assert_eq!(all_time.transcript_segments, 2);
        assert_eq!(all_time.generated_action_items, 2);
    }

    #[test]
    fn meeting_trend_uses_local_calendar_boundaries() {
        let (_directory, store) = store();
        let request = DashboardTrendRequest {
            range: DashboardTrendRange::Days7,
        };
        let now = DateTime::parse_from_rfc3339("2025-03-11T12:00:00Z")
            .unwrap()
            .with_timezone(&Local);
        let calendar =
            LocalCalendarRange::at(now.clone(), request.range).expect("local calendar range");

        let _before_range = trend_session(
            &store,
            calendar
                .start_utc_ms()
                .checked_sub(1)
                .expect("current range has a preceding millisecond"),
        );
        let _first_in_range = trend_session(&store, calendar.start_utc_ms());
        let _last_in_range = trend_session(
            &store,
            calendar
                .end_exclusive_utc_ms()
                .checked_sub(1)
                .expect("range has a final millisecond"),
        );
        let _after_range = trend_session(&store, calendar.end_exclusive_utc_ms());

        let trend = store
            .trend_projection_at(request, now)
            .expect("meeting trend");

        let MeetingTrendProjection::Available {
            range_total,
            all_time,
            points,
            ..
        } = trend
        else {
            panic!("opened store must have an available trend projection");
        };
        assert_eq!(range_total.meetings, 2);
        assert_eq!(all_time.meetings, 4);
        assert_eq!(points.first().map(|point| point.meetings), Some(1));
        assert_eq!(points.last().map(|point| point.meetings), Some(1));
        assert_eq!(
            points.first().map(|point| point.local_date.clone()),
            Some(calendar.start_local_date())
        );
        assert_eq!(
            points.last().map(|point| point.local_date.clone()),
            Some(calendar.end_local_date())
        );
    }

    #[test]
    fn meeting_trend_refreshes_warm_turns_and_actions_without_rescanning_audio() {
        use std::sync::atomic::AtomicUsize;

        let (_directory, store) = store();
        let now = DateTime::parse_from_rfc3339("2025-03-11T12:00:00Z")
            .unwrap()
            .with_timezone(&Local);
        let captured = trend_session(&store, now.timestamp_millis());
        seed_trend_metrics(&store, captured);
        store
            .connection()
            .unwrap()
            .execute(
                "INSERT INTO meeting_track_records
             SELECT track_id, n, 0, n * 1000000, 1000000, 1, 0, 1, 1
             FROM meeting_source_tracks,
                  (WITH RECURSIVE numbers(n) AS (
                       VALUES (1) UNION ALL SELECT n + 1 FROM numbers WHERE n < 1200
                   ) SELECT n FROM numbers)
             WHERE session_id = ?1 AND source_kind = 'microphone'",
                [id(captured)],
            )
            .unwrap();
        let count = Arc::new(AtomicUsize::new(0));
        let ticks = Arc::clone(&count);
        store.reader().unwrap().progress_handler(
            1,
            Some(move || {
                ticks.fetch_add(1, Ordering::Relaxed);
                false
            }),
        );
        let sample = || {
            count.store(0, Ordering::Relaxed);
            let result = store
                .trend_projection_at(
                    DashboardTrendRequest {
                        range: DashboardTrendRange::Days7,
                    },
                    now,
                )
                .unwrap();
            (result, count.load(Ordering::Relaxed))
        };
        let (cold, cold_steps) = sample();
        let (warm, warm_steps) = sample();
        assert_eq!(warm, cold);
        {
            let connection = store.connection().unwrap();
            connection.execute(
                "INSERT INTO meeting_segment_edits
                 SELECT e.segment_id, 1, 'restored words', 0, 2
                 FROM meeting_segment_edits e JOIN meeting_transcript_segments t
                   ON t.segment_id = e.segment_id
                 JOIN meeting_sessions s ON s.current_transcript_revision_id = t.transcript_revision_id
                 WHERE s.id = ?1 AND e.removed = 1",
                [id(captured)],
            ).unwrap();
            connection.execute(
                "UPDATE meeting_artifact_revisions SET content_json = ?1
                 WHERE session_id = ?2 AND state = 'current'
                   AND (transcript_revision_id, input_revision) = (
                       SELECT current_transcript_revision_id, revision FROM meeting_sessions WHERE id = ?2
                   )",
                params![encode_json(&trend_artifacts(4)).unwrap(), id(captured)],
            ).unwrap();
        }
        let (edited, edited_steps) = sample();
        let MeetingTrendProjection::Available {
            points,
            all_time,
            range_total,
            ..
        } = edited
        else {
            panic!("expected the edited projection");
        };
        assert_eq!(
            all_time,
            MeetingTrendTotals {
                meetings: 1,
                verified_captured_duration_ms: 3000,
                transcript_segments: 3,
                generated_action_items: 4,
            }
        );
        assert_eq!(range_total, all_time);
        assert_eq!(points.last().unwrap().transcript_segments, 3);
        println!("meeting trend SQLite VM steps: cold={cold_steps}, warm={warm_steps}, edited={edited_steps}");
        assert!(warm_steps * 10 < cold_steps && edited_steps * 10 < cold_steps);
    }

    #[test]
    fn meeting_trend_updates_warm_duration_on_checkpoint_and_recovery_tail_removal() {
        let (_directory, store) = store();
        let (session_id, track_id, mut storage) = microphone_track(
            &store,
            TimestampBridge {
                native_anchor_value: 0,
                native_timescale: 1_000_000_000,
                host_monotonic_anchor_ns: 0,
                session_offset_ns: 0,
            },
        );
        storage.checkpoint_interval_ms = 1000;
        let duration_ms = || {
            let MeetingTrendProjection::Available { all_time, .. } = store
                .trend_projection(DashboardTrendRequest {
                    range: DashboardTrendRange::Days7,
                })
                .unwrap()
            else {
                panic!("expected all-time capture duration");
            };
            all_time.verified_captured_duration_ms
        };
        assert_eq!(duration_ms(), 0);
        let mut writer = store
            .open_track_writer(session_id, track_id, storage)
            .unwrap();
        let samples = vec![0.25; TEST_PACKET_FRAMES as usize];
        for sequence in 0..3 {
            writer
                .accept(captured_packet(track_id, sequence, None), &samples)
                .unwrap();
        }
        assert_eq!(duration_ms(), 0, "uncommitted records are not verified");
        writer.seal().unwrap();
        assert_eq!(duration_ms(), 31, "sum nanoseconds before rounding");
        let records = OpenOptions::new()
            .write(true)
            .open(store.track_files(session_id, track_id).records)
            .unwrap();
        records.set_len(0).unwrap();
        drop(records);
        store.recover_interrupted().unwrap();
        assert_eq!(duration_ms(), 0);
    }

    #[test]
    fn meeting_trend_drops_tombstones_and_rebuilds_a_reused_session_id() {
        let (_directory, store) = store();
        let session_id = trend_session(&store, 1);
        seed_trend_metrics(&store, session_id);
        let totals = || {
            let MeetingTrendProjection::Available { all_time, .. } = store
                .trend_projection(DashboardTrendRequest {
                    range: DashboardTrendRange::Days7,
                })
                .unwrap()
            else {
                panic!("expected all-time totals");
            };
            all_time
        };
        assert_eq!(totals().transcript_segments, 2);
        let revision = store.session_snapshot(session_id).unwrap().revision;
        let (_, job_id) = store
            .reserve_deletion(
                MeetingOperationId::new(),
                3,
                session_id,
                revision,
                DeletionCause::Discard,
            )
            .unwrap();
        assert_eq!(totals().meetings, 0);
        store.finish_deletion(job_id).unwrap();
        review_ready_session(&store, session_id);
        assert_eq!(
            totals(),
            MeetingTrendTotals {
                meetings: 1,
                verified_captured_duration_ms: 0,
                transcript_segments: 0,
                generated_action_items: 0,
            }
        );
    }

    #[test]
    fn migrations_create_encrypted_store_and_idempotent_preflight_receipt() {
        let (_directory, store) = store();
        let session_id = MeetingSessionId::new();
        let operation_id = MeetingOperationId::new();
        let receipt = store
            .create_preflight(
                StoreMutation {
                    operation_id,
                    actor: OperationActor::User,
                    requested_at_utc_ms: 1,
                    session_id,
                    expected_revision: 0,
                    command: MeetingCommandKind::PreflightCreate,
                },
                "Design sync".to_string(),
                MeetingOrigin::Manual,
                preflight(session_id),
                MeetingRetentionPolicy::Forever,
            )
            .unwrap();
        let duplicate_session_id = MeetingSessionId::new();
        let duplicate = store
            .create_preflight(
                StoreMutation {
                    operation_id,
                    actor: OperationActor::User,
                    requested_at_utc_ms: 2,
                    session_id: duplicate_session_id,
                    expected_revision: 0,
                    command: MeetingCommandKind::PreflightCreate,
                },
                "Other".to_string(),
                MeetingOrigin::Manual,
                preflight(session_id),
                MeetingRetentionPolicy::Forever,
            )
            .unwrap();
        assert_eq!(receipt, duplicate);
        assert_eq!(
            store
                .list_sessions(None, 10, &MeetingListFilter::default())
                .unwrap()
                .entries
                .len(),
            1
        );
    }

    #[test]
    fn contiguous_untimestamped_prefix_is_durable_without_false_gaps() {
        let (_directory, store) = store();
        let bridge = TimestampBridge {
            native_anchor_value: 0,
            native_timescale: 1_000_000_000,
            host_monotonic_anchor_ns: 0,
            session_offset_ns: 0,
        };
        let (session_id, track_id, storage) = microphone_track(&store, bridge);
        let mut writer = store
            .open_track_writer(session_id, track_id, storage)
            .unwrap();
        let packet_duration_ns = test_packet_duration_ns();
        let samples = vec![0.25; usize::try_from(TEST_PACKET_FRAMES).unwrap()];

        assert_eq!(
            writer
                .accept(captured_packet(track_id, 1, Some(-1)), &samples)
                .unwrap(),
            PacketPushResult::Accepted
        );
        assert_eq!(
            writer
                .accept(captured_packet(track_id, 3, None), &samples)
                .unwrap(),
            PacketPushResult::Accepted
        );
        writer.seal().unwrap();

        let snapshot = store.review_snapshot(session_id).unwrap();
        assert!(snapshot.gaps.is_empty());
        assert_eq!(snapshot.tracks[0].durable_record_count, 2);
        assert_eq!(snapshot.tracks[0].first_offset_ns, Some(0));
        assert_eq!(
            snapshot.tracks[0].last_offset_ns,
            u64::try_from(packet_duration_ns * 2).ok()
        );
    }

    /// Audio a running capture has produced reaches the record index before
    /// anything seals the track, and a reader can ask for only what arrived
    /// after the last one it read.
    ///
    /// Both halves are what a mid-meeting reading of a live capture rests on,
    /// and the first is also what a launch that ends without a stop has to
    /// recover from.
    #[test]
    fn a_writer_commits_records_before_the_track_is_sealed() {
        let (_directory, store) = store();
        let bridge = TimestampBridge {
            native_anchor_value: 0,
            native_timescale: 1_000_000_000,
            host_monotonic_anchor_ns: 0,
            session_offset_ns: 0,
        };
        let (session_id, track_id, storage) = microphone_track(&store, bridge);
        let mut writer = store
            .open_track_writer(session_id, track_id, storage)
            .unwrap();
        let samples = vec![0.25; usize::try_from(TEST_PACKET_FRAMES).unwrap()];

        assert_eq!(
            writer
                .accept(captured_packet(track_id, 0, Some(0)), &samples)
                .unwrap(),
            PacketPushResult::Accepted
        );

        let mut committed = Vec::new();
        store
            .visit_durable_track_records(session_id, track_id, None, |record| {
                committed.push(record.sequence);
                Ok(())
            })
            .unwrap();
        assert_eq!(
            committed,
            vec![0],
            "a packet past the checkpoint interval is committed, not held until the seal"
        );

        assert_eq!(
            writer
                .accept(
                    captured_packet(track_id, 1, Some(test_packet_duration_ns())),
                    &samples
                )
                .unwrap(),
            PacketPushResult::Accepted
        );
        let mut since = Vec::new();
        store
            .visit_durable_track_records(session_id, track_id, Some(0), |record| {
                since.push(record.sequence);
                Ok(())
            })
            .unwrap();
        assert_eq!(
            since,
            vec![1],
            "a mark reads what arrived after it and pays for nothing before it"
        );
    }

    #[test]
    fn durable_descriptor_pages_visit_sparse_sequences_committed_during_the_visit() {
        let (_directory, store) = store();
        let (session_id, track_id, mut storage) = microphone_track(
            &store,
            TimestampBridge {
                native_anchor_value: 0,
                native_timescale: 1_000_000_000,
                host_monotonic_anchor_ns: 0,
                session_offset_ns: 0,
            },
        );
        storage.checkpoint_interval_ms = 60_000;
        let mut writer = store
            .open_track_writer(session_id, track_id, storage)
            .unwrap();
        let samples = vec![0.25; TEST_PACKET_FRAMES as usize];
        let end = u64::try_from(DURABLE_DESCRIPTOR_PAGE_SIZE * 2 + 7).unwrap() * 2;
        for sequence in (0..end).step_by(2) {
            writer
                .accept(captured_packet(track_id, sequence, None), &samples)
                .unwrap();
        }
        writer.checkpoint().unwrap();

        let mut visited = Vec::new();
        store
            .visit_durable_track_records(session_id, track_id, Some(9), |record| {
                assert_eq!(record.samples, samples);
                if visited.is_empty() {
                    writer.accept(captured_packet(track_id, end, None), &samples)?;
                    writer.checkpoint()?;
                }
                visited.push(record.sequence);
                Ok(())
            })
            .unwrap();
        assert_eq!(visited, (10..=end).step_by(2).collect::<Vec<_>>());
    }

    #[test]
    fn durable_record_visit_does_not_deliver_prefetched_audio_after_discard() {
        let (_directory, store) = store();
        let (session_id, track_id, storage) = microphone_track(
            &store,
            TimestampBridge {
                native_anchor_value: 0,
                native_timescale: 1_000_000_000,
                host_monotonic_anchor_ns: 0,
                session_offset_ns: 0,
            },
        );
        let mut writer = store
            .open_track_writer(session_id, track_id, storage)
            .unwrap();
        let samples = vec![0.25; TEST_PACKET_FRAMES as usize];
        for sequence in 0..3 {
            writer
                .accept(captured_packet(track_id, sequence, None), &samples)
                .unwrap();
        }
        writer.seal().unwrap();
        let revision = store.session_snapshot(session_id).unwrap().revision;
        let mut seen = Vec::new();
        let result = store.visit_durable_track_records(session_id, track_id, None, |record| {
            seen.push(record.sequence);
            if record.sequence == 0 {
                store.reserve_deletion(
                    MeetingOperationId::new(),
                    3,
                    session_id,
                    revision,
                    DeletionCause::Discard,
                )?;
            }
            Ok(())
        });
        assert_eq!(result, Err(StoreError::NotFound));
        assert_eq!(seen, [0]);
    }

    #[test]
    fn conversation_audio_seek_mixes_old_long_packets_and_out_of_order_overlaps() {
        use base64::Engine;

        let (_directory, store) = store();
        let (session_id, track_id, mut storage) = microphone_track(
            &store,
            TimestampBridge {
                native_anchor_value: 0,
                native_timescale: 1_000_000_000,
                host_monotonic_anchor_ns: 0,
                session_offset_ns: 0,
            },
        );
        storage.record_max_payload_bytes = 16_384;
        let mut writer = store
            .open_track_writer(session_id, track_id, storage)
            .unwrap();
        for (sequence, (start_ms, duration_ms, value)) in (0_u64..).zip([
            (100, 20, 0.75),
            (190, 5, 0.75),
            (80, 80, 0.25),
            (150, 20, 0.5),
            (190, 20, 0.5),
        ]) {
            let mut packet = captured_packet(track_id, sequence, Some(start_ms * 1_000_000));
            packet.frame_count = duration_ms * 48;
            let samples = vec![value; packet.frame_count as usize];
            writer.accept(packet, &samples).unwrap();
        }
        writer.seal().unwrap();

        let clip = store
            .conversation_audio_clip(session_id, None, Some(120_000_000), Some(190_000_000))
            .unwrap();
        let wav = base64::engine::general_purpose::STANDARD
            .decode(clip.wav_base64)
            .unwrap();
        assert_eq!(
            (clip.start_offset_ns, clip.end_offset_ns),
            (120_000_000, 190_000_000)
        );
        let pcm: Vec<_> = wav[44..]
            .chunks_exact(2)
            .map(|bytes| i16::from_le_bytes(bytes.try_into().unwrap()))
            .collect();
        let expected: Vec<_> = [(480, 8191), (160, 12287), (160, 16383), (320, 0)]
            .into_iter()
            .flat_map(|(length, value)| std::iter::repeat_n(value, length))
            .collect();
        assert_eq!(pcm, expected);
    }

    const CORPUS_READ: &str = "corpus read";

    fn hold_the_next_corpus_read(store: &MeetingStore) -> (mpsc::Receiver<()>, Arc<Barrier>) {
        let (reading, started) = mpsc::channel();
        let release = Arc::new(Barrier::new(2));
        // One hold for both: trends reads on one and saves its counts on the other.
        let held = Arc::new(std::sync::atomic::AtomicBool::new(false));
        for connection in [&store.connection, &store.reader] {
            let reading = reading.clone();
            let release = Arc::clone(&release);
            let held = Arc::clone(&held);
            connection.lock().unwrap().progress_handler(
                1,
                Some(move || {
                    if thread::current().name() == Some(CORPUS_READ)
                        && !held.swap(true, Ordering::Relaxed)
                    {
                        let _ = reading.send(());
                        release.wait();
                    }
                    false
                }),
            );
        }
        (started, release)
    }

    /// A track's audio reaches the disk while a read across every meeting is
    /// part-way through. The app asks for these the moment a recording
    /// starts or resumes; while they held the writer's connection, the
    /// track's commit waited, its lane filled and the first seconds of the
    /// meeting were dropped.
    #[test]
    fn a_track_commits_while_a_read_across_every_meeting_runs() {
        let (_directory, store) = store();
        let bridge = TimestampBridge {
            native_anchor_value: 0,
            native_timescale: 1_000_000_000,
            host_monotonic_anchor_ns: 0,
            session_offset_ns: 0,
        };
        let (session_id, track_id, storage) = microphone_track(&store, bridge);
        let mut writer = store
            .open_track_writer(session_id, track_id, storage)
            .unwrap();
        let reads: [(&str, fn(&MeetingStore) -> bool); 5] = [
            ("trends", |store| {
                store
                    .trend_projection(DashboardTrendRequest {
                        range: DashboardTrendRange::Days180,
                    })
                    .is_ok()
            }),
            ("meeting list", |store| {
                store
                    .list_sessions(None, 100, &MeetingListFilter::default())
                    .is_ok()
            }),
            ("evening", |store| {
                store.evening_meetings(0, i64::MAX).is_ok()
            }),
            ("open loops", |store| store.open_loops_inbox(100).is_ok()),
            ("calendar people", |store| {
                store
                    .person_ids_for_calendar_emails(&["ada@example.com".to_string()])
                    .is_ok()
            }),
        ];

        for (sequence, (name, read)) in (0..).zip(reads) {
            let (started, release) = hold_the_next_corpus_read(&store);
            let reading = {
                let store = Arc::clone(&store);
                thread::Builder::new()
                    .name(CORPUS_READ.to_string())
                    .spawn(move || read(&store))
                    .unwrap()
            };
            started
                .recv_timeout(Duration::from_secs(10))
                .unwrap_or_else(|_| panic!("the {name} read ran no query"));
            let (committed, commit) = mpsc::channel();
            let writing = thread::spawn(move || {
                let samples = vec![0.25; usize::try_from(TEST_PACKET_FRAMES).unwrap()];
                let pushed = writer
                    .accept(captured_packet(track_id, sequence, None), &samples)
                    .unwrap();
                let _ = committed.send(pushed);
                writer
            });
            let in_time = commit.recv_timeout(Duration::from_secs(10));
            release.wait();
            writer = writing.join().unwrap();
            assert!(reading.join().unwrap(), "the {name} read failed");
            assert_eq!(
                in_time,
                Ok(PacketPushResult::Accepted),
                "the track's commit waited behind the {name} read"
            );
        }

        let snapshot = store.review_snapshot(session_id).unwrap();
        assert!(snapshot.gaps.is_empty());
        assert_eq!(snapshot.tracks[0].durable_record_count, 5);
    }

    #[test]
    fn work_read_waits_for_both_commits_then_keeps_its_cut_during_a_track_checkpoint() {
        let (directory, store) = store();
        let mut other_meetings =
            open_encrypted_connection(&store.database_path, &store.master_key).unwrap();
        let history_path = directory.path().join("work-test.db");
        let history_writer = Connection::open(&history_path).unwrap();
        history_writer
            .execute_batch(
                "PRAGMA journal_mode = WAL; CREATE TABLE work(title TEXT);
                            INSERT INTO work VALUES ('old');",
            )
            .unwrap();
        let mut history_reader = Connection::open(&history_path).unwrap();
        let (session_id, track_id, mut storage) = microphone_track(
            &store,
            TimestampBridge {
                native_anchor_value: 0,
                native_timescale: 1_000_000_000,
                host_monotonic_anchor_ns: 0,
                session_offset_ns: 0,
            },
        );
        storage.checkpoint_interval_ms = 60_000;
        let mut writer = store
            .open_track_writer(session_id, track_id, storage)
            .unwrap();
        let set_title = |conn: &Connection, title: &str| {
            conn.execute(
                "UPDATE meeting_sessions SET title = ?1 WHERE id = ?2",
                params![title, id(session_id)],
            )
            .unwrap();
        };

        // Another process commits history before releasing its meeting writer.
        let write = other_meetings
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .unwrap();
        history_writer
            .execute("UPDATE work SET title = 'ready'", [])
            .unwrap();
        set_title(&write, "ready");
        store
            .connection()
            .unwrap()
            .busy_timeout(Duration::ZERO)
            .unwrap();
        let during_commit: Result<(), StoreError> = store.with_planning_read_snapshot(|_, _| {
            panic!("Work exposed history's new title before the meeting committed");
        });
        assert!(matches!(during_commit, Err(StoreError::Unavailable)));
        write.commit().unwrap();

        let (committed, checkpoint) = mpsc::channel();
        let mut writing = None;
        let seen = store.with_planning_read_snapshot(|meetings, fence| {
            let history = fence.pin_history(&mut history_reader)?;
            writing = Some(thread::spawn(move || {
                let samples = vec![0.25; TEST_PACKET_FRAMES as usize];
                writer
                    .accept(captured_packet(track_id, 0, None), &samples)
                    .unwrap();
                let _ = committed.send(writer.checkpoint());
            }));
            if !matches!(checkpoint.recv_timeout(Duration::from_secs(10)), Ok(Ok(()))) {
                return Ok(None);
            }

            // An independent writer changes both stores, including history's
            // schema, before the projection issues its first data query.
            let write = other_meetings.transaction_with_behavior(TransactionBehavior::Immediate)?;
            history_writer.execute_batch(
                "BEGIN; ALTER TABLE work ADD COLUMN later TEXT;
                                          UPDATE work SET title = 'new'; COMMIT;",
            )?;
            set_title(&write, "new");
            write.commit()?;
            let history_title =
                history.query_row("SELECT title FROM work", [], |row| row.get::<_, String>(0))?;
            Ok(Some((
                history_title,
                session_row(meetings, session_id)?.title,
            )))
        });
        if let Some(writing) = writing {
            writing.join().unwrap();
        }
        assert_eq!(seen.unwrap(), Some(("ready".into(), "ready".into())));
        let snapshot = store.review_snapshot(session_id).unwrap();
        assert_eq!(snapshot.session.title, "new");
        assert_eq!(snapshot.tracks[0].durable_record_count, 1);
    }

    #[test]
    fn capture_clock_stall_records_one_timed_gap_and_keeps_later_audio() {
        let (_directory, store) = store();
        let bridge = TimestampBridge {
            native_anchor_value: 0,
            native_timescale: 1_000_000_000,
            host_monotonic_anchor_ns: 0,
            session_offset_ns: 0,
        };
        let (session_id, track_id, storage) = microphone_track(&store, bridge);
        let mut writer = store
            .open_track_writer(session_id, track_id, storage)
            .unwrap();
        let packet_duration_ns = test_packet_duration_ns();
        let samples = vec![0.25; usize::try_from(TEST_PACKET_FRAMES).unwrap()];

        assert_eq!(
            writer
                .accept(captured_packet(track_id, 0, Some(0)), &samples)
                .unwrap(),
            PacketPushResult::Accepted
        );
        assert_eq!(
            writer
                .accept(
                    captured_packet(track_id, 1, Some(packet_duration_ns * 3)),
                    &samples,
                )
                .unwrap(),
            PacketPushResult::Accepted
        );
        writer.seal().unwrap();

        let snapshot = store.review_snapshot(session_id).unwrap();
        assert_eq!(snapshot.tracks[0].durable_record_count, 2);
        assert_eq!(snapshot.gaps.len(), 1);
        let gap = &snapshot.gaps[0];
        assert_eq!(gap.reason, SourceGapReason::TimestampDiscontinuity);
        assert_eq!(gap.start_offset_ns, u64::try_from(packet_duration_ns).ok());
        assert_eq!(
            gap.end_offset_ns,
            u64::try_from(packet_duration_ns * 3).ok()
        );
        assert_eq!(
            gap.dropped_frames,
            u64::try_from(packet_duration_ns * 2)
                .ok()
                .map(|duration_ns| { duration_ns * u64::from(TEST_PACKET_RATE) / 1_000_000_000 })
        );
    }

    #[test]
    fn analysis_export_lays_lane_audio_on_the_meeting_clock() {
        let (directory, store) = store();
        let bridge = TimestampBridge {
            native_anchor_value: 0,
            native_timescale: 1_000_000_000,
            host_monotonic_anchor_ns: 0,
            session_offset_ns: 0,
        };
        let (session_id, track_id, storage) = microphone_track(&store, bridge);
        let mut writer = store
            .open_track_writer(session_id, track_id, storage)
            .unwrap();
        let samples = vec![0.25; usize::try_from(TEST_PACKET_FRAMES).unwrap()];
        for (sequence, timestamp_ns) in [
            (0, 0),
            (1, test_packet_duration_ns()),
            (2, test_packet_duration_ns() * 2),
            (3, 1_000_000_000),
        ] {
            assert_eq!(
                writer
                    .accept(
                        captured_packet(track_id, sequence, Some(timestamp_ns)),
                        &samples
                    )
                    .unwrap(),
                PacketPushResult::Accepted
            );
        }
        assert_eq!(store.capturing_session().unwrap(), Some(session_id));
        writer.seal().unwrap();

        let exported = crate::meeting::analysis_export::export_meeting(
            &store,
            session_id,
            &directory.path().join("export"),
            NotesTemplateChoice::default(),
        )
        .unwrap();

        let lane = &exported.lanes[0];
        assert_eq!(lane.file, "microphone.wav");
        assert_eq!(lane.records, 4);
        let pcm: Vec<i16> = hound::WavReader::open(exported.directory.join(&lane.file))
            .unwrap()
            .into_samples()
            .collect::<Result<_, _>>()
            .unwrap();
        let first_burst_samples = 3 * 512 * 16_000 / 48_000;
        let last_burst_samples = (512_usize * 16_000).div_ceil(48_000);
        assert_eq!(pcm.len(), 16_000 + last_burst_samples);
        assert!(pcm[..first_burst_samples]
            .iter()
            .all(|sample| *sample == 8_191));
        assert!(pcm[first_burst_samples..16_000]
            .iter()
            .all(|sample| *sample == 0));
        assert!(pcm[16_000..].iter().all(|sample| *sample == 8_191));

        let raw_file = lane.raw_file.as_deref().unwrap();
        let raw: Vec<f32> = hound::WavReader::open(exported.directory.join(raw_file))
            .unwrap()
            .into_samples()
            .collect::<Result<_, _>>()
            .unwrap();
        assert_eq!(raw.len(), 48_000 + 512);
        assert!(raw[..512 * 3].iter().all(|sample| *sample == 0.25));
        assert!(raw[512 * 3..48_000].iter().all(|sample| *sample == 0.0));
        assert!(raw[48_000..].iter().all(|sample| *sample == 0.25));

        for file in ["meeting.json", "speakers.json"] {
            let json: serde_json::Value =
                serde_json::from_slice(&std::fs::read(exported.directory.join(file)).unwrap())
                    .unwrap();
            assert!(json.is_object(), "{file}");
        }
    }

    #[test]
    fn encrypted_track_repair_truncates_only_unauthenticated_tail() {
        let (_directory, store) = store();
        let session_id = MeetingSessionId::new();
        let operation_id = MeetingOperationId::new();
        store
            .create_preflight(
                StoreMutation {
                    operation_id,
                    actor: OperationActor::User,
                    requested_at_utc_ms: 1,
                    session_id,
                    expected_revision: 0,
                    command: MeetingCommandKind::PreflightCreate,
                },
                "Design sync".to_string(),
                MeetingOrigin::Manual,
                preflight(session_id),
                MeetingRetentionPolicy::Forever,
            )
            .unwrap();
        let plan = MeetingRunPlan {
            plan_id: MeetingPlanId::new(),
            session_id,
            consent_id: ConsentId::new(),
            attempt_number: 1,
            schema_version: 1,
            app_build: "test".to_string(),
            preflight_revision: 0,
            requested_sources: vec![SourceKind::Microphone],
            required_sources: vec![SourceKind::Microphone],
            accepted_known_missing_sources: Vec::new(),
            degraded_start_policy: DegradedStartPolicy::AbortIfRequiredSourceFails,
            microphone_device_uid: None,
            frozen_system_audio_application_bundle_ids: Vec::new(),
            session_clock_anchor: SessionClockAnchor {
                host_monotonic_anchor_ns: 0,
                wall_start_utc_ms: 0,
                clock_policy_version: 1,
            },
            storage: MeetingStoragePlan {
                format_version: 1,
                record_max_payload_bytes: 1024,
                checkpoint_interval_ms: 1,
                source_lane_sample_capacity: 4,
                source_lane_descriptor_capacity: 2,
            },
            language: "en".to_string(),
            asr_model_id: None,
            asr_model_version: None,
            diarization_model_id: None,
            diarization_model_version: None,
            destination: ProcessingDestination::Local,
            remote_acknowledgement: None,
            retention_policy: MeetingRetentionPolicy::Forever,
        };
        let consent = MeetingConsent {
            consent_id: plan.consent_id,
            session_id,
            attempt_number: 1,
            preflight_revision: 0,
            policy_version: 1,
            acknowledged_at_utc_ms: 0,
            provenance: MeetingConsentProvenance::Direct,
            microphone_acknowledged: true,
            system_audio_acknowledged: false,
            known_missing_sources_acknowledged: Vec::new(),
            degraded_start_policy: DegradedStartPolicy::AbortIfRequiredSourceFails,
            destination: ProcessingDestination::Local,
            remote_acknowledgement: None,
        };
        store
            .start_with_plan_and_consent(MeetingOperationId::new(), 1, &plan, &consent, 0)
            .unwrap();
        let track_id = SourceTrackId::new();
        store
            .create_track(TrackCreation {
                session_id,
                plan_id: plan.plan_id,
                source_kind: SourceKind::Microphone,
                required: true,
                requested: true,
                descriptor_json: "{}",
                report: SourceStartReport {
                    track_id,
                    source_kind: SourceKind::Microphone,
                    format: AudioFormat {
                        sample_rate_hz: 48_000,
                        channels: 1,
                    },
                    epoch: SourceEpoch::new(1),
                    format_epoch: 1,
                    timestamp_bridge: TimestampBridge {
                        native_anchor_value: 0,
                        native_timescale: 1_000_000_000,
                        host_monotonic_anchor_ns: 0,
                        session_offset_ns: 0,
                    },
                },
            })
            .unwrap();
        let mut writer = store
            .open_track_writer(session_id, track_id, plan.storage.clone())
            .unwrap();
        writer
            .accept(
                CapturedPacket {
                    track_id,
                    source_epoch: SourceEpoch::new(1),
                    format_epoch: 1,
                    sequence: 0,
                    native_timestamp_value: Some(0),
                    native_timestamp_timescale: Some(1_000_000_000),
                    host_monotonic_anchor_ns: Some(0),
                    sample_rate_hz: 48_000,
                    channels: 1,
                    frame_count: 2,
                    discontinuity_flags: PacketDiscontinuityFlags::default(),
                },
                &[0.1, -0.1],
            )
            .unwrap();
        writer.seal().unwrap();
        let files = store.track_files(session_id, track_id);
        let before = fs::metadata(&files.records).unwrap().len();
        OpenOptions::new()
            .append(true)
            .open(&files.records)
            .unwrap()
            .write_all(&[1, 2, 3])
            .unwrap();
        store.repair_session_tracks(session_id).unwrap();
        assert_eq!(fs::metadata(&files.records).unwrap().len(), before);
    }
    #[test]
    fn retention_policy_receipts_are_idempotent_and_reject_stale_writes() {
        let (_directory, store) = store();
        let operation_id = MeetingOperationId::new();
        let policy = MeetingRetentionPolicy::DeleteAfterDays { days: 14 };
        let (receipt, revision) = store
            .set_default_retention_policy(operation_id, 1, 0, &policy)
            .unwrap();
        assert_eq!(receipt.result, OperationResult::Committed);
        assert_eq!(revision, 1);

        let (duplicate, duplicate_revision) = store
            .set_default_retention_policy(operation_id, 2, 99, &MeetingRetentionPolicy::Forever)
            .unwrap();
        assert_eq!(duplicate, receipt);
        assert_eq!(duplicate_revision, revision);

        let stale_operation = MeetingOperationId::new();
        let (stale, actual_revision) = store
            .set_default_retention_policy(stale_operation, 3, 0, &MeetingRetentionPolicy::Forever)
            .unwrap();
        assert_eq!(stale.result, OperationResult::Rejected);
        assert_eq!(stale.reason_codes, vec![MeetingReasonCode::StaleRevision]);
        assert_eq!(actual_revision, revision);
        assert_eq!(
            store.default_retention_policy().unwrap(),
            (policy, revision)
        );
    }
    #[test]
    fn export_receipt_is_idempotent_for_an_immutable_review_revision() {
        let (_directory, store) = store();
        let session_id = MeetingSessionId::new();
        store
            .create_preflight(
                StoreMutation {
                    operation_id: MeetingOperationId::new(),
                    actor: OperationActor::User,
                    requested_at_utc_ms: 1,
                    session_id,
                    expected_revision: 0,
                    command: MeetingCommandKind::PreflightCreate,
                },
                "Design sync".to_string(),
                MeetingOrigin::Manual,
                preflight(session_id),
                MeetingRetentionPolicy::Forever,
            )
            .unwrap();
        store
            .transition(StoreTransition {
                operation_id: None,
                actor: OperationActor::System,
                command: MeetingCommandKind::Start,
                requested_at_utc_ms: 2,
                session_id,
                expected_revision: 0,
                allowed_from: &[MeetingPhase::Preflight],
                next_phase: MeetingPhase::Starting,
                event_kind: "test_start",
                reason_codes: Vec::new(),
            })
            .unwrap();
        store
            .transition(StoreTransition {
                operation_id: None,
                actor: OperationActor::System,
                command: MeetingCommandKind::Stop,
                requested_at_utc_ms: 3,
                session_id,
                expected_revision: 1,
                allowed_from: &[MeetingPhase::Starting],
                next_phase: MeetingPhase::ReviewReady,
                event_kind: "test_review_ready",
                reason_codes: Vec::new(),
            })
            .unwrap();

        let operation_id = MeetingOperationId::new();
        let result = store
            .record_export(operation_id, 4, session_id, 2, MeetingExportFormat::Json)
            .unwrap();
        assert_eq!(result.receipt.result, OperationResult::Committed);
        assert_eq!(result.export_receipt.snapshot_revision, 2);
        assert_eq!(
            result.export_receipt.capture_completeness,
            CaptureCompleteness::NotStarted
        );
        assert_eq!(
            store
                .record_export(
                    operation_id,
                    5,
                    session_id,
                    99,
                    MeetingExportFormat::Markdown
                )
                .unwrap(),
            result
        );
    }
    #[test]
    fn cloud_migration_creates_non_cascading_durable_tables() {
        let (_directory, store) = store();
        let connection = store.connection().expect("store connection");
        let count: i64 = connection
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name IN (
                    'meeting_cloud_state', 'meeting_cloud_capabilities', 'meeting_cloud_heads',
                    'meeting_cloud_outbox', 'meeting_cloud_outbox_chunks',
                    'meeting_cloud_conflicts', 'meeting_cloud_shares'
                 )",
                [],
                |row| row.get(0),
            )
            .expect("cloud migration tables");
        assert_eq!(count, 7);
        for table in [
            "meeting_cloud_heads",
            "meeting_cloud_outbox",
            "meeting_cloud_conflicts",
            "meeting_cloud_shares",
        ] {
            let mut statement = connection
                .prepare(&format!("PRAGMA foreign_key_list({table})"))
                .expect("foreign key query");
            let targets = statement
                .query_map([], |row| row.get::<_, String>(2))
                .expect("foreign key rows")
                .collect::<Result<Vec<_>, _>>()
                .expect("foreign key targets");
            assert!(!targets.iter().any(|target| target == "meeting_sessions"));
        }
    }

    #[test]
    fn a_quiet_cloud_pull_writes_no_rows() {
        let (_directory, store) = store();
        assert!(matches!(
            store.update_cloud_cursor(Some("cursor-1".to_owned()), None),
            Err(StoreError::NotFound)
        ));
        assert!(matches!(
            store.set_cloud_clock_offset(1_000, 2_000),
            Err(StoreError::NotFound)
        ));
        store
            .upsert_cloud_state(&CloudState {
                vault_id: "vault-1".to_owned(),
                device_id: "device-1".to_owned(),
                endpoint: "https://sync.example.test/v1".to_owned(),
                cursor: Some("cursor-1".to_owned()),
                snapshot_high_water: None,
                clock_offset_ms: 400,
                paused: false,
            })
            .unwrap();
        let rows_written = || store.connection().unwrap().total_changes();
        let before = rows_written();

        store
            .update_cloud_cursor(Some("cursor-1".to_owned()), None)
            .unwrap();
        store.set_cloud_clock_offset(-500, 2_000).unwrap();
        assert_eq!(rows_written(), before);
        assert_eq!(store.cloud_state().unwrap().unwrap().clock_offset_ms, 400);

        store
            .update_cloud_cursor(Some("cursor-2".to_owned()), None)
            .unwrap();
        store.set_cloud_clock_offset(3_000, 2_000).unwrap();
        assert_eq!(rows_written(), before + 2);
        let state = store.cloud_state().unwrap().unwrap();
        assert_eq!(state.cursor.as_deref(), Some("cursor-2"));
        assert_eq!(state.clock_offset_ms, 3_000);
    }

    #[test]
    fn cloud_tombstone_outbox_survives_finished_local_deletion() {
        let (_directory, store) = store();
        let session_id = MeetingSessionId::new();
        let revision = review_ready_session(&store, session_id);
        let (receipt, job_id) = store
            .reserve_deletion(
                MeetingOperationId::new(),
                10,
                session_id,
                revision,
                DeletionCause::User,
            )
            .expect("reserve deletion");
        let outbox = store
            .enqueue_cloud_outbox(CloudOutboxInput {
                kind: CloudOutboxKind::Tombstone,
                object_id: "object_123456789".to_string(),
                source_session_id: Some(session_id),
                source_revision: receipt.new_revision,
                base_remote_revision_id: Some("revision_1234567".to_string()),
                share_content_kind: None,
                remote_revision_id: None,
                idempotency_key: "delete-intent".to_string(),
                next_attempt_utc_ms: 10,
            })
            .expect("queue tombstone");
        store.finish_deletion(job_id).expect("finish deletion");
        assert!(store.session_snapshot(session_id).is_err());
        assert_eq!(
            store
                .cloud_outbox(&outbox.outbox_id)
                .expect("outbox lookup"),
            Some(outbox)
        );
    }

    #[test]
    fn cloud_claimed_outbox_preserves_immutable_intent() {
        let (_directory, store) = store();
        let session_id = MeetingSessionId::new();
        let revision = review_ready_session(&store, session_id);
        let outbox = store
            .enqueue_cloud_outbox(CloudOutboxInput {
                kind: CloudOutboxKind::Object,
                object_id: "object_123456789".to_string(),
                source_session_id: Some(session_id),
                source_revision: Some(revision),
                base_remote_revision_id: None,
                share_content_kind: None,
                remote_revision_id: None,
                idempotency_key: "object-intent".to_string(),
                next_attempt_utc_ms: 1,
            })
            .expect("queue object");
        let claimed = store
            .claim_cloud_outbox(&outbox.outbox_id, "claim-token", 1)
            .expect("claim outbox")
            .expect("claimed outbox");
        let connection = store.connection().expect("store connection");
        assert!(connection
            .execute(
                "UPDATE meeting_cloud_outbox SET object_id = 'other_1234567890' WHERE outbox_id = ?1",
                params![claimed.outbox_id],
            )
            .is_err());
        drop(connection);
        let with_upload = store
            .set_cloud_outbox_upload_id(
                &claimed.outbox_id,
                "claim-token",
                "upload_123456789".to_string(),
            )
            .expect("persist upload id");
        assert_eq!(with_upload.object_id, outbox.object_id);
        assert_eq!(with_upload.upload_id.as_deref(), Some("upload_123456789"));
    }

    #[test]
    fn cloud_restart_requeues_claimed_intent_without_mutating_it() {
        let (_directory, store) = store();
        let session_id = MeetingSessionId::new();
        let revision = review_ready_session(&store, session_id);
        let outbox = store
            .enqueue_cloud_outbox(CloudOutboxInput {
                kind: CloudOutboxKind::Object,
                object_id: "object_123456789".to_string(),
                source_session_id: Some(session_id),
                source_revision: Some(revision),
                base_remote_revision_id: None,
                share_content_kind: None,
                remote_revision_id: Some("revision_1234567".to_string()),
                idempotency_key: "restart-intent".to_string(),
                next_attempt_utc_ms: 50,
            })
            .expect("queue object");
        let claimed = store
            .claim_cloud_outbox(&outbox.outbox_id, "restart-claim", 50)
            .expect("claim object")
            .expect("claimed object");

        assert_eq!(
            store
                .recover_claimed_cloud_outbox(75)
                .expect("recover claims"),
            1
        );
        let recovered = store
            .cloud_outbox(&claimed.outbox_id)
            .expect("recovered outbox")
            .expect("outbox exists");
        assert_eq!(recovered.state, CloudOutboxState::Pending);
        assert_eq!(recovered.claim_token, None);
        assert_eq!(recovered.object_id, claimed.object_id);
        assert_eq!(recovered.remote_revision_id, claimed.remote_revision_id);
        assert_eq!(recovered.next_attempt_utc_ms, 50);
        assert_eq!(
            store
                .cloud_outboxes_for_session(session_id)
                .expect("session outboxes"),
            vec![recovered]
        );
    }
    #[test]
    fn cloud_bundle_imports_valid_review_data_and_rejects_invalid_data() {
        let (_directory, source) = store();
        let session_id = MeetingSessionId::new();
        review_ready_session(&source, session_id);
        let bundle = cloud_bundle::CloudMeetingBundleV1::export_from_store(&source, session_id)
            .expect("export bundle");
        assert!(!bundle.audio_included);
        let (_destination_directory, destination) = store();
        let imported = bundle
            .clone()
            .import_into_store(&destination)
            .expect("import bundle");
        assert_eq!(imported, session_id);
        assert_eq!(
            destination
                .session_snapshot(imported)
                .expect("imported review")
                .phase,
            MeetingPhase::ReviewReady
        );
        let mut invalid = bundle;
        invalid.audio_included = true;
        assert_eq!(
            invalid.import_into_store(&destination),
            Err(StoreError::Invalid)
        );
    }

    #[test]
    fn cloud_conflict_choice_keeps_local_or_acknowledges_installed_remote() {
        let (_directory, store) = store();
        let session_id = MeetingSessionId::new();
        let revision = review_ready_session(&store, session_id);
        let object_id = "object_123456789";
        let remote_revision_id = "revision_1234567";
        let bundle = store
            .export_cloud_meeting_bundle(session_id)
            .expect("remote bundle");
        let conflict = CloudConflict {
            object_id: object_id.to_string(),
            source_session_id: Some(session_id),
            source_revision: Some(revision),
            remote_revision_id: remote_revision_id.to_string(),
            remote_sequence: 7,
            remote_bundle_relative_path: format!(".cloud-conflicts/{object_id}.bundle"),
        };
        store
            .cache_cloud_conflict(&conflict, &bundle, |path, bytes| {
                Ok(fs::write(path, bytes)?)
            })
            .expect("cache conflict");
        let local = store
            .resolve_cloud_conflict_keep_local(object_id, "keep-local".to_string(), 2)
            .expect("keep local");
        assert_eq!(
            local.base_remote_revision_id.as_deref(),
            Some(remote_revision_id)
        );
        assert!(store
            .cloud_conflict(object_id)
            .expect("conflict lookup")
            .is_none());
        store
            .cache_cloud_conflict(&conflict, &bundle, |path, bytes| {
                Ok(fs::write(path, bytes)?)
            })
            .expect("recache conflict");
        let head = store
            .resolve_cloud_conflict_use_remote(object_id, session_id)
            .expect("use remote");
        assert_eq!(
            head.acknowledged_revision_id.as_deref(),
            Some(remote_revision_id)
        );
        assert!(store
            .cloud_conflict(object_id)
            .expect("conflict lookup")
            .is_none());
    }

    /// Seed one listable session: created at `created_at_utc_ms`, in `phase`,
    /// with `processing_status` as the stored JSON tag, one closed capture
    /// window of `capture_ms`, both source tracks, and the named speakers.
    fn list_session(
        store: &MeetingStore,
        created_at_utc_ms: i64,
        phase: MeetingPhase,
        processing_status: &str,
        capture_ms: i64,
        speakers: &[&str],
    ) -> MeetingSessionId {
        let session_id = MeetingSessionId::new();
        review_ready_session(store, session_id);
        let plan_id = MeetingPlanId::new();
        let connection = store.connection().expect("store connection");
        connection
            .execute(
                "UPDATE meeting_sessions
                 SET created_at_utc_ms = ?1, phase = ?2, processing_status = ?3
                 WHERE id = ?4",
                params![
                    created_at_utc_ms,
                    phase_db(phase),
                    processing_status,
                    id(session_id)
                ],
            )
            .expect("set listed session state");
        connection
            .execute(
                "INSERT INTO meeting_run_plans (
                    plan_id, session_id, attempt_number, schema_version, consent_id,
                    canonical_plan_json, created_at_utc_ms
                 ) VALUES (?1, ?2, 1, 1, ?3, '{}', 1)",
                params![id(plan_id), id(session_id), id(ConsentId::new())],
            )
            .expect("insert listed plan");
        for source_kind in ["microphone", "system_audio"] {
            connection
                .execute(
                    "INSERT INTO meeting_source_tracks (
                        track_id, session_id, plan_id, source_kind, required, requested,
                        descriptor_json, timestamp_bridge_json, health
                     ) VALUES (?1, ?2, ?3, ?4, 1, 1, '{}', '{}', '\"healthy\"')",
                    params![
                        id(SourceTrackId::new()),
                        id(session_id),
                        id(plan_id),
                        source_kind
                    ],
                )
                .expect("insert listed track");
        }
        // Two windows, one still open: only the closed one is recorded time,
        // which is what a paused-then-abandoned session really has.
        connection
            .execute(
                "INSERT INTO meeting_capture_windows (
                    session_id, sequence, start_offset_ns, end_offset_ns, close_reason
                 ) VALUES (?1, 0, 0, ?2, 'paused'), (?1, 1, ?2, NULL, NULL)",
                params![id(session_id), capture_ms * 1_000_000],
            )
            .expect("insert listed capture windows");
        for name in speakers {
            connection
                .execute(
                    "INSERT INTO meeting_speakers (
                        speaker_id, session_id, source_kind, display_name, revision
                     ) VALUES (?1, ?2, 'microphone', ?3, 0)",
                    params![id(SpeakerId::new()), id(session_id), name],
                )
                .expect("insert listed speaker");
        }
        session_id
    }

    /// Attach one current artifact revision carrying `summary` and `ledger`.
    fn list_artifact(
        store: &MeetingStore,
        session_id: MeetingSessionId,
        summary: &str,
        ledger_headline: Option<&str>,
    ) {
        let mut artifacts = trend_artifacts(0);
        artifacts.summary = CitedArtifactText {
            text: summary.to_string(),
            citations: Vec::new(),
        };
        artifacts.ledger = ledger_headline.map(|headline| crate::meeting::ledger::MeetingLedger {
            headline: headline.to_string(),
            threads: Vec::new(),
            open_loops: Vec::new(),
            commitments: Vec::new(),
            stances: Vec::new(),
            caveats: Vec::new(),
            receipts: crate::meeting::ledger::LedgerReceiptState::Verified,
        });
        /* A meeting with generated prose always has a transcript behind it, so
         * the fixture builds one and makes it current. That also proves the
         * artifact path short-circuits before the word count. */
        let transcript_revision_id = TranscriptRevisionId::new();
        let connection = store.connection().expect("store connection");
        connection
            .execute(
                "INSERT INTO meeting_transcript_revisions (
                    transcript_revision_id, session_id, engine_id, destination_json,
                    source_set_json, language, state, created_at_utc_ms, completed_at_utc_ms
                 ) VALUES (?1, ?2, 'test', '{}', '[]', 'en', 'completed', 1, 1)",
                params![id(transcript_revision_id), id(session_id)],
            )
            .expect("insert artifact transcript revision");
        connection
            .execute(
                "UPDATE meeting_sessions SET current_transcript_revision_id = ?1 WHERE id = ?2",
                params![id(transcript_revision_id), id(session_id)],
            )
            .expect("set artifact current transcript");
        connection
            .execute(
                "INSERT INTO meeting_artifact_revisions (
                    artifact_id, session_id, transcript_revision_id, input_revision, template_id,
                    template_version, generation_key, state, content_json, generated_at_utc_ms
                 ) VALUES (?1, ?2, ?3, 0, 'test', 1, ?4, 'current', ?5, 1)",
                params![
                    id(MeetingArtifactId::new()),
                    id(session_id),
                    id(transcript_revision_id),
                    format!("key-{}", id(session_id)),
                    serde_json::to_string(&artifacts).expect("encode listed artifacts"),
                ],
            )
            .expect("insert listed artifact");
    }

    #[test]
    fn finished_note_apply_rejects_a_second_preview_and_keeps_the_original() {
        use crate::meeting::note_edits::{NoteEditApply, NoteEditSource, NoteTextEdit};

        let (_directory, store) = store();
        let session_id = MeetingSessionId::new();
        let revision = review_ready_session(&store, session_id);
        list_artifact(&store, session_id, "Ask Niall about the launch.", None);
        let original = store.current_artifact_id(session_id).unwrap().unwrap();
        let source = NoteEditSource {
            session_id,
            artifact_id: original,
            expected_revision: revision,
        };
        assert_eq!(
            store.finished_note_for_edit(source).unwrap().summary.text,
            "Ask Niall about the launch."
        );
        let approval = |replacement: &str| NoteEditApply {
            source,
            changes: vec![NoteTextEdit {
                slot: 0,
                text: replacement.into(),
            }],
        };
        store
            .save_finished_note_edit(approval("Ask Nyal about the launch."))
            .unwrap();
        assert_eq!(
            store.save_finished_note_edit(approval("Ask Lila about the launch.")),
            Err(StoreError::StaleRevision)
        );
        let snapshot = store.review_snapshot(session_id).unwrap();
        let current = crate::meeting::review_text::readable_artifact(&snapshot.artifacts).unwrap();
        assert_eq!(
            current.content.as_ref().unwrap().summary.text,
            "Ask Nyal about the launch."
        );
        let older = snapshot
            .artifacts
            .iter()
            .find(|artifact| artifact.artifact_id == original)
            .unwrap();
        assert_eq!(
            older.content.as_ref().unwrap().summary.text,
            "Ask Niall about the launch."
        );
    }

    #[test]
    fn finished_note_apply_rejects_a_regeneration_even_when_the_session_revision_is_unchanged() {
        use crate::meeting::note_edits::{NoteEditApply, NoteEditSource, NoteTextEdit};

        let (_directory, store) = store();
        let session_id = MeetingSessionId::new();
        let revision = review_ready_session(&store, session_id);
        list_artifact(&store, session_id, "Old notes.", None);
        let original = store
            .review_snapshot(session_id)
            .unwrap()
            .artifacts
            .remove(0);
        let mut fresh = trend_artifacts(0);
        fresh.summary.text = "New generation.".into();
        let new = store
            .store_artifact_revision(ArtifactRevisionInput {
                session_id,
                transcript_revision_id: original.transcript_revision_id,
                input_revision: revision,
                template_id: &original.template_id,
                template_version: original.template_version,
                generation_key: "concurrent-generation",
                state: MeetingArtifactState::Current,
                content: Some(&fresh),
                generated_at_utc_ms: original.generated_at_utc_ms,
            })
            .unwrap();
        assert_eq!(
            store.session_snapshot(session_id).unwrap().revision,
            revision
        );
        assert_eq!(
            store.save_finished_note_edit(NoteEditApply {
                source: NoteEditSource {
                    session_id,
                    artifact_id: original.artifact_id,
                    expected_revision: revision
                },
                changes: vec![NoteTextEdit {
                    slot: 0,
                    text: "Stale change.".into()
                }],
            }),
            Err(StoreError::StaleRevision)
        );
        let snapshot = store.review_snapshot(session_id).unwrap();
        assert_eq!(snapshot.artifacts.len(), 2);
        let concurrent =
            crate::meeting::review_text::readable_artifact(&snapshot.artifacts).unwrap();
        assert_eq!(snapshot.artifacts[0].artifact_id, new.artifact_id);
        assert_eq!(concurrent.artifact_id, new.artifact_id);
        assert_eq!(
            store.current_artifact_id(session_id).unwrap(),
            Some(new.artifact_id)
        );
        assert_eq!(
            concurrent.content.as_ref().unwrap().summary.text,
            "New generation."
        );
    }

    #[test]
    fn finished_note_apply_preserves_done_items_notes_and_supporting_evidence() {
        use crate::meeting::note_edits::{NoteEditApply, NoteEditSource, NoteTextEdit};

        let (_directory, store) = store();
        let session_id = MeetingSessionId::new();
        let revision = review_ready_session(&store, session_id);
        list_artifact(&store, session_id, "Seed notes.", None);
        let seed = store
            .review_snapshot(session_id)
            .unwrap()
            .artifacts
            .remove(0);
        let mut note = trend_artifacts(1);
        note.summary.text = "Keep this.\nFix Niall.".into();
        let citation = |offset| ArtifactCitation {
            segment_id: TranscriptSegmentId::new(),
            start_offset_ns: offset,
            end_offset_ns: offset + 1,
        };
        let first = citation(0);
        let second = citation(1);
        let changed = citation(2);
        note.summary.citations = vec![first.clone(), second.clone(), changed.clone()];
        note.summary_trace = vec![
            SummaryLineTrace {
                line: 0,
                anchor: first,
            },
            SummaryLineTrace {
                line: 1,
                anchor: changed,
            },
        ];
        let old = store
            .store_artifact_revision(ArtifactRevisionInput {
                session_id,
                transcript_revision_id: seed.transcript_revision_id,
                input_revision: revision,
                template_id: &seed.template_id,
                template_version: seed.template_version,
                generation_key: "with-actions",
                state: MeetingArtifactState::Current,
                content: Some(&note),
                generated_at_utc_ms: seed.generated_at_utc_ms + 1,
            })
            .unwrap();
        let personal = store
            .save_user_notes(
                session_id,
                "My own notes.",
                MeetingNotesTemplate::General,
                None,
                0,
            )
            .unwrap();
        store
            .set_action_item_done(session_id, old.artifact_id, 0, true)
            .unwrap();
        store
            .save_finished_note_edit(NoteEditApply {
                source: NoteEditSource {
                    session_id,
                    artifact_id: old.artifact_id,
                    expected_revision: revision,
                },
                changes: vec![NoteTextEdit {
                    slot: 0,
                    text: "Keep this.\nFix Nyal.".into(),
                }],
            })
            .unwrap();
        assert_eq!(
            store.set_action_item_done(session_id, old.artifact_id, 0, false),
            Err(StoreError::StaleRevision)
        );
        let snapshot = store.review_snapshot(session_id).unwrap();
        let edited = &snapshot.artifacts[0];
        let result = edited.content.as_ref().unwrap();
        assert_eq!(result.summary.text, "Keep this.\nFix Nyal.");
        assert_eq!(result.summary_trace, note.summary_trace[..1]);
        assert!(result.summary.citations.contains(&second));
        assert!(store
            .action_item_states(session_id)
            .unwrap()
            .iter()
            .any(|state| state.artifact_id == edited.artifact_id
                && state.action_index == 0
                && state.done));
        assert_eq!(
            store
                .user_notes(session_id, MeetingNotesTemplate::General.into())
                .unwrap(),
            personal
        );
    }

    #[test]
    fn finished_note_preview_identifies_the_action_an_owner_change_applies_to() {
        use crate::meeting::note_edits::{propose, NoteEditApply, NoteEditSource};
        struct AssignBudget;

        impl MeetingTextGenerator for AssignBudget {
            fn is_available(&self) -> bool {
                true
            }
            fn model_id(&self) -> &'static str {
                "test-note-edit"
            }
            fn model_version(&self) -> Cow<'static, str> {
                Cow::Borrowed("1")
            }
            fn max_input_bytes(&self) -> usize {
                usize::MAX
            }

            fn generate(
                &self,
                _: &str,
                evidence: &str,
                _: i32,
                _: ReplyShape,
            ) -> Result<String, MeetingTextGenerationError> {
                let evidence: serde_json::Value = serde_json::from_str(evidence).unwrap();
                let owner = evidence["fields"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .find(|field| {
                        field["label"] == "Action owner" && field["context"] == "Send the budget"
                    })
                    .unwrap();
                Ok(
                    serde_json::json!({"changes": [{"slot": owner["slot"], "text": "Kim"}]})
                        .to_string(),
                )
            }
        }

        let (_directory, store) = store();
        let session_id = MeetingSessionId::new();
        let revision = review_ready_session(&store, session_id);
        list_artifact(&store, session_id, "Seed notes.", None);
        let seed = store
            .review_snapshot(session_id)
            .unwrap()
            .artifacts
            .remove(0);
        let mut note = trend_artifacts(2);
        for (item, text) in note
            .action_items
            .iter_mut()
            .zip(["Send the report", "Send the budget"])
        {
            item.text.text = text.into();
            item.owner_text = Some("Angela".into());
        }
        let artifact = store
            .store_artifact_revision(ArtifactRevisionInput {
                session_id,
                transcript_revision_id: seed.transcript_revision_id,
                input_revision: revision,
                template_id: &seed.template_id,
                template_version: seed.template_version,
                generation_key: "two-owners",
                state: MeetingArtifactState::Current,
                content: Some(&note),
                generated_at_utc_ms: seed.generated_at_utc_ms + 1,
            })
            .unwrap();
        let source = NoteEditSource {
            session_id,
            artifact_id: artifact.artifact_id,
            expected_revision: revision,
        };
        let current = store.finished_note_for_edit(source).unwrap();
        let preview = propose(source, current, "Assign the budget to Kim", &AssignBudget).unwrap();
        assert_eq!(preview.changes.len(), 1);
        let change = &preview.changes[0];
        assert_eq!(change.context.as_deref(), Some("Send the budget"));
        assert_eq!(change.before, "Angela");
        assert_eq!(
            store.finished_note_for_edit(source).unwrap().action_items,
            note.action_items
        );
        store
            .save_finished_note_edit(NoteEditApply {
                source: preview.source,
                changes: preview
                    .changes
                    .into_iter()
                    .map(|change| change.change)
                    .collect(),
            })
            .unwrap();
        let snapshot = store.review_snapshot(session_id).unwrap();
        let actions = &snapshot.artifacts[0].content.as_ref().unwrap().action_items;
        assert_eq!(actions[0].owner_text.as_deref(), Some("Angela"));
        assert_eq!(actions[1].owner_text.as_deref(), Some("Kim"));
    }

    /// Give `session_id` a current transcript of `texts` and no artifacts, so
    /// its row has to fall back to counting words.
    fn list_transcript(store: &MeetingStore, session_id: MeetingSessionId, texts: &[&str]) {
        let transcript_revision_id = TranscriptRevisionId::new();
        let speaker_id = SpeakerId::new();
        let connection = store.connection().expect("store connection");
        let track_id: String = connection
            .query_row(
                "SELECT track_id FROM meeting_source_tracks WHERE session_id = ?1 LIMIT 1",
                params![id(session_id)],
                |row| row.get(0),
            )
            .expect("listed track");
        connection
            .execute(
                "INSERT INTO meeting_transcript_revisions (
                    transcript_revision_id, session_id, engine_id, destination_json,
                    source_set_json, language, state, created_at_utc_ms, completed_at_utc_ms
                 ) VALUES (?1, ?2, 'test', '{}', '[]', 'en', 'completed', 1, 1)",
                params![id(transcript_revision_id), id(session_id)],
            )
            .expect("insert listed transcript revision");
        connection
            .execute(
                "UPDATE meeting_sessions SET current_transcript_revision_id = ?1 WHERE id = ?2",
                params![id(transcript_revision_id), id(session_id)],
            )
            .expect("set listed current transcript");
        connection
            .execute(
                "INSERT INTO meeting_speakers (
                    speaker_id, session_id, source_kind, display_name, revision
                 ) VALUES (?1, ?2, 'microphone', 'Transcript speaker', 0)",
                params![id(speaker_id), id(session_id)],
            )
            .expect("insert listed transcript speaker");
        for (ordinal, text) in texts.iter().enumerate() {
            connection
                .execute(
                    "INSERT INTO meeting_transcript_segments (
                        segment_id, transcript_revision_id, track_id, ordinal, start_offset_ns,
                        end_offset_ns, speaker_id, base_text, confidence_milli
                     ) VALUES (?1, ?2, ?3, ?4, 0, 1000000000, ?5, ?6, NULL)",
                    params![
                        id(TranscriptSegmentId::new()),
                        id(transcript_revision_id),
                        track_id,
                        i64::try_from(ordinal).expect("segment ordinal"),
                        id(speaker_id),
                        text
                    ],
                )
                .expect("insert listed transcript segment");
        }
    }

    fn listed(store: &MeetingStore, filter: &MeetingListFilter) -> Vec<MeetingHistorySummary> {
        store
            .list_sessions(None, 50, filter)
            .expect("meeting list page")
            .entries
    }

    #[test]
    fn listed_rows_carry_recorded_capture_sources_and_speaker_labels() {
        let (_directory, store) = store();
        let session_id = list_session(
            &store,
            local_noon_ms(Local::now().date_naive()),
            MeetingPhase::ReviewReady,
            r#"{"kind":"succeeded"}"#,
            192_000,
            &["Ada", "Grace"],
        );
        list_artifact(&store, session_id, "Shipped the parser.", None);

        let entries = listed(&store, &MeetingListFilter::default());
        assert_eq!(entries.len(), 1);
        let row = &entries[0];
        // The open second window contributes nothing: only closed capture is
        // time this meeting can prove it recorded.
        assert_eq!(row.recorded_duration_ms, Some(192_000));
        assert_eq!(
            row.sources,
            vec![SourceKind::Microphone, SourceKind::SystemAudio]
        );
        assert_eq!(row.speaker_labels, vec!["Ada", "Grace"]);
    }

    #[test]
    fn listed_headline_prefers_the_ledger_then_one_summary_sentence_then_words() {
        let (_directory, store) = store();
        let today = local_noon_ms(Local::now().date_naive());
        let ledger = list_session(
            &store,
            today,
            MeetingPhase::ReviewReady,
            r#"{"kind":"succeeded"}"#,
            1_000,
            &[],
        );
        list_artifact(
            &store,
            ledger,
            "Summary that must lose to the ledger.",
            Some("Pricing came back at the end and is open again."),
        );
        let summary = list_session(
            &store,
            today - 1,
            MeetingPhase::ReviewReady,
            r#"{"kind":"succeeded"}"#,
            1_000,
            &[],
        );
        list_artifact(
            &store,
            summary,
            "First sentence stands alone. Second sentence must not reach the row.",
            None,
        );
        let words = list_session(
            &store,
            today - 2,
            MeetingPhase::ReviewReady,
            r#"{"kind":"succeeded"}"#,
            1_000,
            &[],
        );
        list_transcript(&store, words, &["one two three", "four five"]);
        let silent = list_session(
            &store,
            today - 3,
            MeetingPhase::Processing,
            r#"{"kind":"running"}"#,
            1_000,
            &[],
        );

        let entries = listed(&store, &MeetingListFilter::default());
        let headline = |session_id: MeetingSessionId| {
            entries
                .iter()
                .find(|row| row.session_id == session_id)
                .map(|row| row.headline.clone())
                .expect("listed session")
        };
        assert_eq!(
            headline(ledger),
            MeetingHistoryHeadline::Ledger {
                text: "Pricing came back at the end and is open again.".to_string()
            }
        );
        assert_eq!(
            headline(summary),
            MeetingHistoryHeadline::Summary {
                text: "First sentence stands alone.".to_string()
            }
        );
        assert_eq!(headline(words), MeetingHistoryHeadline::Words { words: 5 });
        // Nothing generated and nothing transcribed is not a zero word count.
        assert_eq!(headline(silent), MeetingHistoryHeadline::None);
    }

    #[test]
    fn listed_outcomes_count_the_current_ledgers_substantive_threads() {
        let (_directory, store) = store();
        let today = local_noon_ms(Local::now().date_naive());
        let counted = list_session(
            &store,
            today,
            MeetingPhase::ReviewReady,
            r#"{"kind":"succeeded"}"#,
            1_000,
            &[],
        );
        list_artifact(&store, counted, "Summary.", Some("Pricing is open again."));
        let thread = |state: &str, substantive: bool| {
            serde_json::json!({
                "topic": state, "state": state, "substantive": substantive, "owner": null,
                "receipt": {"quote": "Quote.", "speaker": null, "t_ms": 0, "citations": []},
            })
        };
        let threads = serde_json::json!([
            thread("decided", true),
            thread("agreed", true),
            thread("action", true),
            thread("closed", false),
            thread("partial", true),
            thread("unanswered", true),
        ]);
        store
            .connection()
            .expect("store connection")
            .execute(
                "UPDATE meeting_artifact_revisions
                    SET content_json = json_set(content_json, '$.ledger.threads', json(?1))
                  WHERE session_id = ?2",
                params![threads.to_string(), id(counted)],
            )
            .expect("set ledger threads");
        let unledgered = list_session(
            &store,
            today - 1,
            MeetingPhase::ReviewReady,
            r#"{"kind":"succeeded"}"#,
            1_000,
            &[],
        );
        list_artifact(&store, unledgered, "Summary without a ledger.", None);

        let entries = listed(&store, &MeetingListFilter::default());
        let outcomes = |session_id: MeetingSessionId| {
            entries
                .iter()
                .find(|row| row.session_id == session_id)
                .map(|row| row.ledger_outcomes)
                .expect("listed session")
        };
        assert_eq!(
            outcomes(counted),
            Some(LedgerOutcomeCounts {
                landed: 3,
                open: 1,
                dropped: 1,
                decided: 2,
                actions: 1,
            })
        );
        // No ledger is no counts, not zero of each.
        assert_eq!(outcomes(unledgered), None);
    }

    #[test]
    fn person_totals_count_confirmed_meetings_only() {
        use super::workflow_core_tests::{link, person};
        let (_directory, store) = store();
        let today = local_noon_ms(Local::now().date_naive());
        let noah = person(&store, "Noah", &[], &[]);
        let with_ledger = |at: i64, capture_ms: i64, states: &[&str]| {
            let session_id = list_session(
                &store,
                at,
                MeetingPhase::ReviewReady,
                r#"{"kind":"succeeded"}"#,
                capture_ms,
                &[],
            );
            list_artifact(&store, session_id, "Summary.", Some("Headline."));
            let threads = states
                .iter()
                .map(|state| {
                    serde_json::json!({
                        "topic": state, "state": state, "substantive": true, "owner": null,
                        "receipt": {"quote": "Quote.", "speaker": null, "t_ms": 0, "citations": []},
                    })
                })
                .collect::<Vec<_>>();
            store
                .connection()
                .expect("store connection")
                .execute(
                    "UPDATE meeting_artifact_revisions
                        SET content_json = json_set(content_json, '$.ledger.threads', json(?1))
                      WHERE session_id = ?2",
                    params![
                        serde_json::Value::Array(threads).to_string(),
                        id(session_id)
                    ],
                )
                .expect("set ledger threads");
            session_id
        };
        for (back, capture_ms, states) in [
            (1, 60_000, &["decided", "partial"][..]),
            (2, 120_000, &["action"][..]),
            (3, 180_000, &["unanswered"][..]),
        ] {
            link(
                &store,
                with_ledger(today - back, capture_ms, states),
                noah,
                "manual",
                "confirmed",
            );
        }
        let suggested = with_ledger(today - 4, 600_000, &["decided", "decided"]);
        link(&store, suggested, noah, "title", "suggested");

        let detail = store.person_detail(noah).expect("person detail").detail;
        assert_eq!(detail.recorded_ms, Some(360_000));
        assert_eq!(
            detail.ledger_outcomes,
            Some(LedgerOutcomeCounts {
                landed: 2,
                open: 1,
                dropped: 1,
                decided: 1,
                actions: 1,
            })
        );
    }

    #[test]
    fn listed_status_filter_reads_stored_phase_and_processing_status() {
        let (_directory, store) = store();
        let today = local_noon_ms(Local::now().date_naive());
        let ready = list_session(
            &store,
            today,
            MeetingPhase::ReviewReady,
            r#"{"kind":"succeeded"}"#,
            1_000,
            &[],
        );
        let processing = list_session(
            &store,
            today - 1,
            MeetingPhase::Processing,
            r#"{"kind":"running"}"#,
            1_000,
            &[],
        );
        let failed = list_session(
            &store,
            today - 2,
            MeetingPhase::ReviewReady,
            r#"{"kind":"failed","reason":"engine_failure"}"#,
            1_000,
            &[],
        );
        let recovery = list_session(
            &store,
            today - 3,
            MeetingPhase::RecoveryRequired,
            r#"{"kind":"pending"}"#,
            1_000,
            &[],
        );

        let ids = |status| {
            listed(
                &store,
                &MeetingListFilter {
                    status,
                    ..MeetingListFilter::default()
                },
            )
            .into_iter()
            .map(|row| row.session_id)
            .collect::<Vec<_>>()
        };
        assert_eq!(ids(MeetingStatusFilter::Any).len(), 4);
        assert_eq!(ids(MeetingStatusFilter::Ready), vec![ready]);
        // Recovery is pending processing, so it answers both questions a
        // person can ask about it: it is not finished, and it needs a hand.
        assert_eq!(
            ids(MeetingStatusFilter::Processing),
            vec![processing, recovery]
        );
        assert_eq!(ids(MeetingStatusFilter::Failed), vec![failed, recovery]);
    }

    #[test]
    fn listed_time_window_counts_local_calendar_days_including_today() {
        let (_directory, store) = store();
        let today = Local::now().date_naive();
        let day = |back: u64| {
            local_noon_ms(
                today
                    .checked_sub_days(chrono::Days::new(back))
                    .expect("representable past day"),
            )
        };
        for back in [0_u64, 3, 12, 40] {
            list_session(
                &store,
                day(back),
                MeetingPhase::ReviewReady,
                r#"{"kind":"succeeded"}"#,
                1_000,
                &[],
            );
        }

        let count = |window| {
            listed(
                &store,
                &MeetingListFilter {
                    window,
                    ..MeetingListFilter::default()
                },
            )
            .len()
        };
        assert_eq!(count(MeetingTimeWindow::Any), 4);
        assert_eq!(count(MeetingTimeWindow::Today), 1);
        assert_eq!(count(MeetingTimeWindow::Last7Days), 2);
        assert_eq!(count(MeetingTimeWindow::Last30Days), 3);
    }

    #[test]
    fn listed_title_query_matches_a_substring_and_treats_wildcards_literally() {
        let (_directory, store) = store();
        let today = local_noon_ms(Local::now().date_naive());
        let plain = list_session(
            &store,
            today,
            MeetingPhase::ReviewReady,
            r#"{"kind":"succeeded"}"#,
            1_000,
            &[],
        );
        let percent = list_session(
            &store,
            today - 1,
            MeetingPhase::ReviewReady,
            r#"{"kind":"succeeded"}"#,
            1_000,
            &[],
        );
        let connection = store.connection().expect("store connection");
        connection
            .execute(
                "UPDATE meeting_sessions SET title = 'Pricing review' WHERE id = ?1",
                params![id(plain)],
            )
            .expect("set plain title");
        connection
            .execute(
                "UPDATE meeting_sessions SET title = '100% done' WHERE id = ?1",
                params![id(percent)],
            )
            .expect("set wildcard title");
        drop(connection);

        let ids = |query: &str| {
            listed(
                &store,
                &MeetingListFilter {
                    title_query: query.to_string(),
                    ..MeetingListFilter::default()
                },
            )
            .into_iter()
            .map(|row| row.session_id)
            .collect::<Vec<_>>()
        };
        // A substring, case-folded, and blank means no constraint.
        assert_eq!(ids("ricing"), vec![plain]);
        assert_eq!(ids("PRICING"), vec![plain]);
        assert_eq!(ids("   ").len(), 2);
        // A typed `%` is a per-cent sign, not "match anything".
        assert_eq!(ids("100%"), vec![percent]);
        assert!(ids("%done%").is_empty());
    }

    #[test]
    fn listed_pages_apply_the_filter_to_every_page_and_report_more() {
        let (_directory, store) = store();
        let today = local_noon_ms(Local::now().date_naive());
        for offset in 0..3_i64 {
            list_session(
                &store,
                today - offset,
                MeetingPhase::ReviewReady,
                r#"{"kind":"succeeded"}"#,
                1_000,
                &[],
            );
            list_session(
                &store,
                today - offset,
                MeetingPhase::Processing,
                r#"{"kind":"running"}"#,
                1_000,
                &[],
            );
        }
        let filter = MeetingListFilter {
            status: MeetingStatusFilter::Ready,
            ..MeetingListFilter::default()
        };

        let first = store
            .list_sessions(None, 2, &filter)
            .expect("first filtered page");
        assert_eq!(first.entries.len(), 2);
        assert!(first.has_more);
        let cursor = first
            .entries
            .last()
            .expect("first page has a last row")
            .created_at_utc_ms;
        let second = store
            .list_sessions(Some(cursor), 2, &filter)
            .expect("second filtered page");
        assert_eq!(second.entries.len(), 1);
        assert!(!second.has_more);
        // Page two obeys the same filter, so a Processing row can never appear
        // in a Ready list just because the cursor moved.
        assert!(second
            .entries
            .iter()
            .all(|row| row.phase == MeetingPhase::ReviewReady));
    }

    /* ------------------------------------------- startup recovery invariant */

    /// A meeting the way an unannounced end of a launch leaves it: a phase
    /// nothing is working on any more and whatever status was last written.
    fn stranded_session(
        store: &Arc<MeetingStore>,
        phase: &str,
        status: ProcessingStatus,
    ) -> MeetingSessionId {
        let session_id = MeetingSessionId::new();
        store
            .create_preflight(
                StoreMutation {
                    operation_id: MeetingOperationId::new(),
                    actor: OperationActor::User,
                    requested_at_utc_ms: 1,
                    session_id,
                    expected_revision: 0,
                    command: MeetingCommandKind::PreflightCreate,
                },
                "Design sync".to_string(),
                MeetingOrigin::Manual,
                preflight(session_id),
                MeetingRetentionPolicy::Forever,
            )
            .unwrap();
        let connection = store.connection().unwrap();
        connection
            .execute(
                "UPDATE meeting_sessions SET phase = ?1, processing_status = ?2 WHERE id = ?3",
                params![phase, encode_json(&status).unwrap(), id(session_id)],
            )
            .unwrap();
        session_id
    }

    fn latest_event(store: &Arc<MeetingStore>, session_id: MeetingSessionId) -> (String, String) {
        let connection = store.connection().unwrap();
        connection
            .query_row(
                "SELECT event_kind, details_json FROM meeting_session_events
                  WHERE session_id = ?1 ORDER BY sequence DESC LIMIT 1",
                params![id(session_id)],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap()
    }

    fn event_count(store: &Arc<MeetingStore>, session_id: MeetingSessionId) -> i64 {
        let connection = store.connection().unwrap();
        connection
            .query_row(
                "SELECT COUNT(*) FROM meeting_session_events WHERE session_id = ?1",
                params![id(session_id)],
                |row| row.get(0),
            )
            .unwrap()
    }

    fn listed_ids(store: &Arc<MeetingStore>, status: MeetingStatusFilter) -> Vec<MeetingSessionId> {
        store
            .list_sessions(
                None,
                100,
                &MeetingListFilter {
                    status,
                    ..MeetingListFilter::default()
                },
            )
            .expect("list sessions")
            .entries
            .into_iter()
            .map(|entry| entry.session_id)
            .collect()
    }

    /// A start gate the way the app writes it, and the way seven of them were
    /// found sitting in a real store: `create_preflight` and nothing after it.
    /// No consent, no run plan, no track, no capture window, no duration, and
    /// the `pending` status every meeting is born with.
    fn open_start_gate(store: &Arc<MeetingStore>) -> MeetingSessionId {
        let session_id = MeetingSessionId::new();
        store
            .create_preflight(
                StoreMutation {
                    operation_id: MeetingOperationId::new(),
                    actor: OperationActor::User,
                    requested_at_utc_ms: 1,
                    session_id,
                    expected_revision: 0,
                    command: MeetingCommandKind::PreflightCreate,
                },
                "Local notes".to_string(),
                MeetingOrigin::Manual,
                preflight(session_id),
                MeetingRetentionPolicy::Forever,
            )
            .expect("open the start gate");
        session_id
    }

    /// A meeting that made it all the way through, which is what shares the
    /// list with the abandoned gates and what a sweep that deletes rows has to
    /// leave standing.
    fn finished_session(store: &Arc<MeetingStore>) -> MeetingSessionId {
        let session_id = MeetingSessionId::new();
        review_ready_session(store, session_id);
        store
            .connection()
            .unwrap()
            .execute(
                "UPDATE meeting_sessions SET processing_status = ?1 WHERE id = ?2",
                params![
                    encode_json(&ProcessingStatus::Succeeded).unwrap(),
                    id(session_id)
                ],
            )
            .unwrap();
        session_id
    }

    /// Matrix 1: the shape that showed "Processing" for days. Recovery has to
    /// leave a terminal status behind, or the row keeps advertising work that
    /// no job is doing.
    #[test]
    fn recovery_gives_an_interrupted_meeting_a_terminal_status() {
        let (_directory, store) = store();
        let session_id = stranded_session(&store, "processing", ProcessingStatus::Pending);
        let before = store.session_snapshot(session_id).unwrap().revision;

        let recovery = store.recover_interrupted().expect("recovery sweep");

        let snapshot = store.session_snapshot(session_id).unwrap();
        assert_eq!(snapshot.phase, MeetingPhase::RecoveryRequired);
        assert_eq!(
            snapshot.processing_status,
            ProcessingStatus::Failed {
                reason: ProcessingFailure::Interrupted,
                cause: None
            }
        );
        assert_eq!(snapshot.revision, before + 1);
        assert_eq!(
            recovery.recovered,
            vec![RecoveredMeeting {
                session_id,
                prior_phase: MeetingPhase::Processing,
            }],
            "the phase the launch died in is the only eligibility discriminator"
        );
        let (event_kind, details) = latest_event(&store, session_id);
        assert_eq!(event_kind, "recovery_required");
        assert_eq!(details, r#"{"prior_phase":"processing"}"#);
        assert_eq!(
            listed_ids(&store, MeetingStatusFilter::Failed),
            vec![session_id]
        );
        assert!(
            listed_ids(&store, MeetingStatusFilter::Processing).is_empty(),
            "an abandoned meeting must leave the Processing filter"
        );
    }

    /// A launch that ended after its run had written the notes and before
    /// the move to review: the notes are kept and the meeting goes on to
    /// review, instead of asking for a recovery that writes them again.
    #[test]
    fn recovery_finishes_a_run_that_had_already_written_its_notes() {
        let (_directory, store) = store();
        let session_id = stranded_session(&store, "processing", ProcessingStatus::Running);
        list_artifact(
            &store,
            session_id,
            "The launch ended after the notes.",
            None,
        );

        let recovery = store.recover_interrupted().expect("recovery sweep");

        let snapshot = store.session_snapshot(session_id).unwrap();
        assert_eq!(snapshot.phase, MeetingPhase::ReviewReady);
        assert_eq!(snapshot.processing_status, ProcessingStatus::Succeeded);
        assert!(recovery.recovered.is_empty());
        assert_eq!(recovery.finished, vec![session_id]);
        assert_eq!(latest_event(&store, session_id).0, "processing_finished");
    }

    /// Matrix 2: a launch that died mid-recording ends in the same terminal
    /// shape, and says so — the prior phase is what later refuses to reprocess
    /// it unasked.
    #[test]
    fn recovery_records_the_capture_phase_it_interrupted() {
        let (_directory, store) = store();
        let session_id = stranded_session(&store, "capturing_recording", ProcessingStatus::Pending);

        let recovery = store.recover_interrupted().expect("recovery sweep");

        let snapshot = store.session_snapshot(session_id).unwrap();
        assert_eq!(snapshot.phase, MeetingPhase::RecoveryRequired);
        assert_eq!(
            snapshot.processing_status,
            ProcessingStatus::Failed {
                reason: ProcessingFailure::Interrupted,
                cause: None
            }
        );
        assert_eq!(
            recovery
                .recovered
                .first()
                .map(|meeting| meeting.prior_phase),
            Some(MeetingPhase::CapturingRecording)
        );
        assert_eq!(
            latest_event(&store, session_id).1,
            r#"{"prior_phase":"capturing_recording"}"#
        );
    }

    /// An import sits at its start gate while its file is decoded onto the
    /// track, so one a launch left there holds part of a file that is still
    /// on disk. Finishing it would file that part as the meeting, so the
    /// sweep discards it the way a failed import is discarded. A recording
    /// interrupted at the same gate is still parked for the person.
    #[test]
    fn recovery_discards_an_import_interrupted_while_its_file_was_read() {
        let (_directory, store) = store();
        let import = stranded_session(&store, "starting", ProcessingStatus::Pending);
        store
            .connection()
            .unwrap()
            .execute(
                "UPDATE meeting_sessions SET origin_kind = ?1 WHERE id = ?2",
                params![encode_json(&MeetingOrigin::Import).unwrap(), id(import)],
            )
            .unwrap();
        let recording = stranded_session(&store, "starting", ProcessingStatus::Pending);

        let recovery = store.recover_interrupted().expect("recovery sweep");

        assert!(
            matches!(store.session_snapshot(import), Err(StoreError::NotFound)),
            "a half-read import was kept as an interrupted meeting"
        );
        assert_eq!(
            recovery.recovered,
            vec![RecoveredMeeting {
                session_id: recording,
                prior_phase: MeetingPhase::Starting,
            }]
        );
        assert_eq!(recovery.abandoned_imports, vec![import]);
    }

    /// Matrix 3: the rows already on disk from launches that flipped the phase
    /// alone. They heal without a new revision or a new event, because nothing
    /// about the meeting changed — only what was always true is written down.
    #[test]
    fn recovery_heals_a_meeting_already_parked_with_an_unfinished_status() {
        let (_directory, store) = store();
        let session_id = stranded_session(&store, "recovery_required", ProcessingStatus::Pending);
        let before = store.session_snapshot(session_id).unwrap();
        let events = event_count(&store, session_id);

        let recovery = store.recover_interrupted().expect("recovery sweep");

        let after = store.session_snapshot(session_id).unwrap();
        assert_eq!(
            after.processing_status,
            ProcessingStatus::Failed {
                reason: ProcessingFailure::Interrupted,
                cause: None
            }
        );
        assert_eq!(after.phase, MeetingPhase::RecoveryRequired);
        assert_eq!(after.revision, before.revision);
        assert_eq!(event_count(&store, session_id), events);
        assert!(recovery.recovered.is_empty());
        assert_eq!(recovery.status_resolved, vec![session_id]);
        assert!(
            listed_ids(&store, MeetingStatusFilter::Processing).is_empty(),
            "the row the person saw as Processing must stop matching that filter"
        );
        assert_eq!(
            listed_ids(&store, MeetingStatusFilter::Failed),
            vec![session_id]
        );
    }

    /// Matrix 4: a meeting whose failure is already recorded keeps the reason
    /// it has. A terminal status is a fixpoint, not something to overwrite.
    #[test]
    fn recovery_leaves_a_recorded_failure_reason_alone() {
        let (_directory, store) = store();
        let session_id = stranded_session(
            &store,
            "recovery_required",
            ProcessingStatus::Failed {
                reason: ProcessingFailure::EngineFailure,
                cause: Some(EngineFailureCause::ModelRefused),
            },
        );
        let before = store.session_snapshot(session_id).unwrap();

        let recovery = store.recover_interrupted().expect("recovery sweep");

        assert_eq!(store.session_snapshot(session_id).unwrap(), before);
        assert!(recovery.recovered.is_empty());
        assert!(recovery.status_resolved.is_empty());
    }

    /// Matrix 5: the sweep is a fixpoint as a whole, so running it twice in one
    /// launch cannot walk a meeting further away from where it belongs.
    #[test]
    fn recovery_run_twice_changes_nothing_the_second_time() {
        let (_directory, store) = store();
        let interrupted = stranded_session(&store, "stopping", ProcessingStatus::Pending);
        let parked = stranded_session(&store, "recovery_required", ProcessingStatus::Pending);

        store.recover_interrupted().expect("first sweep");
        let after_first = (
            store.session_snapshot(interrupted).unwrap(),
            store.session_snapshot(parked).unwrap(),
            event_count(&store, interrupted),
        );

        let second = store.recover_interrupted().expect("second sweep");

        assert!(second.recovered.is_empty());
        assert!(second.status_resolved.is_empty());
        assert!(second.discarded.is_empty());
        assert_eq!(
            (
                store.session_snapshot(interrupted).unwrap(),
                store.session_snapshot(parked).unwrap(),
                event_count(&store, interrupted),
            ),
            after_first
        );
    }

    /// Matrix 6: the shape that walked past every row above and was found in a
    /// real store seven times over. A start gate is born `pending`, and both
    /// the Processing filter and the row chip read `pending` as work in
    /// flight, so a launch that ended with the gate open left a meeting that
    /// never happened advertising a job that never existed. There is nothing
    /// to park for review — no consent, no plan, no audio — so the sweep sends
    /// the cancel the closing window never sent.
    #[test]
    fn recovery_discards_a_start_gate_an_earlier_launch_left_open() {
        let (_directory, store) = store();
        let finished = finished_session(&store);
        let gate = open_start_gate(&store);
        assert_eq!(
            listed_ids(&store, MeetingStatusFilter::Processing),
            vec![gate],
            "an open gate is exactly what the person was shown as Processing"
        );

        let recovery = store.recover_interrupted().expect("recovery sweep");

        assert_eq!(recovery.discarded, vec![gate]);
        assert!(recovery.recovered.is_empty());
        assert!(recovery.status_resolved.is_empty());
        assert!(matches!(
            store.session_snapshot(gate),
            Err(StoreError::NotFound)
        ));
        assert_eq!(
            event_count(&store, gate),
            0,
            "the gate's own history goes with it"
        );
        assert!(listed_ids(&store, MeetingStatusFilter::Processing).is_empty());
        assert_eq!(
            listed_ids(&store, MeetingStatusFilter::Any),
            vec![finished],
            "the meetings that did happen are not what this deletes"
        );
    }

    /// Matrix 7: pressing Refresh before walking away bumps the revision and
    /// writes a second event, which is the one live gate that was not still at
    /// revision zero. It is the same draft, so it goes the same way, and the
    /// deletion leaves the second sweep of the launch nothing to find.
    #[test]
    fn recovery_discards_a_refreshed_start_gate_and_stays_a_fixpoint() {
        let (_directory, store) = store();
        let finished = finished_session(&store);
        let gate = open_start_gate(&store);
        store
            .refresh_preflight(MeetingOperationId::new(), 2, gate, 0, preflight(gate))
            .expect("refresh the gate");
        assert_eq!(store.session_snapshot(gate).unwrap().revision, 1);

        let first = store.recover_interrupted().expect("first sweep");
        let second = store.recover_interrupted().expect("second sweep");

        assert_eq!(first.discarded, vec![gate]);
        assert!(second.discarded.is_empty());
        assert_eq!(listed_ids(&store, MeetingStatusFilter::Any), vec![finished]);
    }

    /// A meeting that lost its records on disk is exactly what the repair pass
    /// writes a `MissingRecord` gap for, and reading that back is how automatic
    /// reprocessing knows to keep its hands off.
    #[test]
    fn missing_records_are_readable_as_a_gap_after_recovery() {
        let (_directory, store) = store();
        let (session_id, _track_id, _storage) = microphone_track(
            &store,
            TimestampBridge {
                native_anchor_value: 0,
                native_timescale: 1_000_000_000,
                host_monotonic_anchor_ns: 0,
                session_offset_ns: 0,
            },
        );
        assert!(!store.has_missing_record_gap(session_id).unwrap());

        store.recover_interrupted().expect("recovery sweep");

        assert!(
            store.has_missing_record_gap(session_id).unwrap(),
            "a track whose record file was never written reads as missing audio"
        );
    }

    /// The undo bin, end to end: a deletion leaves the audio in `.trash/` and a
    /// receipt that can put the meeting back, a restore does put it back, and the
    /// sweep is the only thing that makes a deletion final.
    #[test]
    fn a_deleted_meeting_stays_restorable_for_its_thirty_days() {
        let (_directory, store) = store();
        let session_id = MeetingSessionId::new();
        let revision = review_ready_session(&store, session_id);
        let live = store.root.join(session_id.uuid().to_string());
        fs::create_dir_all(live.join("tracks")).expect("session directory");
        fs::write(live.join("tracks").join("audio"), b"records").expect("session audio");

        let (_receipt, job_id) = store
            .reserve_deletion(
                MeetingOperationId::new(),
                10,
                session_id,
                revision,
                DeletionCause::User,
            )
            .expect("reserve deletion");
        store.finish_deletion(job_id).expect("finish deletion");

        assert!(
            store.session_snapshot(session_id).is_err(),
            "a deleted meeting is gone from every surface that reads rows"
        );
        assert!(!live.exists(), "the audio moved out of the live directory");
        let trashed = store.meeting_trash(20).expect("trash list");
        assert_eq!(trashed.len(), 1);
        assert_eq!(trashed[0].job_id, job_id);
        assert_eq!(trashed[0].title, "Design sync");
        assert_eq!(
            trashed[0].expires_at_utc_ms,
            Some(trashed[0].deleted_at_utc_ms + TRASH_RETENTION_MS)
        );

        let restored = store
            .restore_trashed_meeting(job_id, 20)
            .expect("restore the deletion");

        assert_eq!(restored, session_id);
        assert_eq!(
            store
                .session_snapshot(session_id)
                .expect("restored snapshot")
                .title,
            "Design sync"
        );
        assert!(
            live.join("tracks").join("audio").exists(),
            "the audio came back with the rows"
        );
        assert!(
            store.meeting_trash(20).expect("trash list").is_empty(),
            "a restored meeting is no longer in the bin"
        );
        assert_eq!(
            store.restore_trashed_meeting(job_id, 20),
            Err(StoreError::NotFound),
            "the undo is spent once it has been used"
        );
    }

    /// A trashed meeting comes back filed where it was, with the time it was
    /// first filed; delete forever spends the undo; a discard never had one.
    #[test]
    fn trash_keeps_folders_for_a_restore_and_a_discard_is_final() {
        use crate::meeting::folder_types::{
            MeetingFolderCreateRequest, MeetingFolderMembershipRequest,
        };
        let (_directory, store) = store();
        let session_id = MeetingSessionId::new();
        review_ready_session(&store, session_id);
        let live = store.root.join(session_id.uuid().to_string());
        fs::create_dir_all(live.join("tracks")).expect("session directory");
        fs::write(live.join("tracks").join("audio"), b"records").expect("session audio");
        let created = store
            .create_meeting_folder(
                &MeetingFolderCreateRequest {
                    operation_id: MeetingOperationId::new(),
                    name: "Clients".to_string(),
                    expected_revision: 0,
                },
                1,
            )
            .expect("create a folder");
        let folder_id = created.folders.folders[0].folder_id;
        store
            .add_meeting_to_folder(
                &MeetingFolderMembershipRequest {
                    operation_id: MeetingOperationId::new(),
                    folder_id,
                    session_id,
                    expected_revision: created.folders.revision,
                },
                2,
            )
            .expect("file the meeting");
        let filed_at = store
            .meeting_folder_added_at(session_id, folder_id)
            .expect("read the membership");
        assert!(filed_at.is_some());

        let trash = |cause| {
            let revision = store
                .session_snapshot(session_id)
                .expect("snapshot")
                .revision;
            let (_receipt, job_id) = store
                .reserve_deletion(MeetingOperationId::new(), 10, session_id, revision, cause)
                .expect("reserve deletion");
            store.finish_deletion(job_id).expect("finish deletion");
            job_id
        };
        let job_id = trash(DeletionCause::User);
        assert!(store
            .meeting_folder_ids(session_id)
            .expect("folders")
            .is_empty());
        store
            .restore_trashed_meeting(job_id, 20)
            .expect("restore the deletion");
        assert_eq!(
            store.meeting_folder_ids(session_id).expect("folders"),
            vec![folder_id]
        );
        assert_eq!(
            store
                .meeting_folder_added_at(session_id, folder_id)
                .expect("read the membership"),
            filed_at,
            "a restore keeps the time the meeting was first filed"
        );

        let job_id = trash(DeletionCause::User);
        store
            .delete_trashed_meeting(job_id)
            .expect("delete forever");
        assert!(!store
            .root
            .join(".trash")
            .join(job_id.uuid().to_string())
            .exists());
        assert!(store.meeting_trash(20).expect("trash list").is_empty());
        assert_eq!(
            store.restore_trashed_meeting(job_id, 20),
            Err(StoreError::NotFound)
        );
        assert_eq!(
            store.delete_trashed_meeting(job_id),
            Err(StoreError::NotFound),
            "there is nothing left to delete"
        );

        let discarded = MeetingSessionId::new();
        let revision = review_ready_session(&store, discarded);
        let (_receipt, job_id) = store
            .reserve_deletion(
                MeetingOperationId::new(),
                10,
                discarded,
                revision,
                DeletionCause::Discard,
            )
            .expect("reserve the discard");
        store.finish_deletion(job_id).expect("finish the discard");
        assert!(store.meeting_trash(20).expect("trash list").is_empty());
        assert_eq!(
            store.restore_trashed_meeting(job_id, 20),
            Err(StoreError::NotFound),
            "a discard is final"
        );
    }

    const DAY_MS: i64 = 86_400_000;

    /// A meeting's whole-meeting setting, and how long after its end it goes.
    fn whole_meeting_retention(
        store: &MeetingStore,
        session_id: MeetingSessionId,
    ) -> (MeetingRetentionPolicy, Option<i64>) {
        let (policy, after_end): (String, Option<i64>) = store
            .connection()
            .expect("store connection")
            .query_row(
                "SELECT retention_policy_json, delete_after_utc_ms - ended_at_utc_ms
                 FROM meeting_sessions WHERE id = ?1",
                params![id(session_id)],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .expect("meeting retention");
        (decode_json(&policy).expect("retention policy"), after_end)
    }

    /// A finished meeting stamped the way the old 30-day default stamped it.
    fn old_thirty_day_meeting(store: &MeetingStore) -> (MeetingSessionId, u64) {
        let session_id = MeetingSessionId::new();
        let revision = review_ready_session(store, session_id);
        store
            .connection()
            .expect("store connection")
            .execute(
                "UPDATE meeting_sessions
                    SET retention_policy_json = '{\"kind\":\"delete_after_days\",\"days\":30}',
                        delete_after_utc_ms = ended_at_utc_ms + ?2
                  WHERE id = ?1",
                params![id(session_id), 30 * DAY_MS],
            )
            .expect("old default stamp");
        (session_id, revision)
    }

    fn keep_meetings_thirty_days(store: &MeetingStore) {
        let (_policy, revision) = store.default_retention_policy().expect("current setting");
        store
            .set_default_retention_policy(
                MeetingOperationId::new(),
                1,
                revision,
                &MeetingRetentionPolicy::DeleteAfterDays { days: 30 },
            )
            .expect("thirty-day setting");
    }

    fn trash(
        store: &MeetingStore,
        session_id: MeetingSessionId,
        revision: u64,
        cause: DeletionCause,
    ) -> MeetingDeletionJobId {
        let (_receipt, job_id) = store
            .reserve_deletion(MeetingOperationId::new(), 10, session_id, revision, cause)
            .expect("reserve deletion");
        store.finish_deletion(job_id).expect("finish deletion");
        job_id
    }

    #[test]
    fn a_meeting_from_another_mac_follows_this_macs_whole_meeting_setting() {
        let (_other_directory, other_mac) = store();
        let (_directory, this_mac) = store();
        let (stamped, _) = old_thirty_day_meeting(&other_mac);
        let unstamped = MeetingSessionId::new();
        review_ready_session(&other_mac, unstamped);
        let arrive = |session_id| {
            cloud_bundle::CloudMeetingBundleV1::export_from_store(&other_mac, session_id)
                .expect("export bundle")
                .import_into_store(&this_mac)
                .expect("import bundle")
        };

        arrive(stamped);
        assert_eq!(
            whole_meeting_retention(&this_mac, stamped),
            (MeetingRetentionPolicy::Forever, None),
            "a Mac that keeps meetings drops the date one arrives with"
        );

        keep_meetings_thirty_days(&this_mac);
        arrive(unstamped);
        assert_eq!(
            whole_meeting_retention(&this_mac, unstamped),
            (
                MeetingRetentionPolicy::DeleteAfterDays { days: 30 },
                Some(30 * DAY_MS)
            ),
            "a Mac that deletes after 30 days counts them from the meeting's end"
        );
    }

    #[test]
    fn a_restored_meeting_follows_this_macs_whole_meeting_setting() {
        let (_directory, this_mac) = store();
        let (stamped, revision) = old_thirty_day_meeting(&this_mac);
        let stamped_job = trash(&this_mac, stamped, revision, DeletionCause::User);
        let unstamped = MeetingSessionId::new();
        let revision = review_ready_session(&this_mac, unstamped);
        let unstamped_job = trash(&this_mac, unstamped, revision, DeletionCause::User);

        this_mac
            .restore_trashed_meeting(stamped_job, 20)
            .expect("restore");
        assert_eq!(
            whole_meeting_retention(&this_mac, stamped),
            (MeetingRetentionPolicy::Forever, None),
            "the date it was deleted with does not come back"
        );

        keep_meetings_thirty_days(&this_mac);
        this_mac
            .restore_trashed_meeting(unstamped_job, 20)
            .expect("restore");
        assert_eq!(
            whole_meeting_retention(&this_mac, unstamped),
            (
                MeetingRetentionPolicy::DeleteAfterDays { days: 30 },
                Some(30 * DAY_MS)
            ),
            "a Mac that deletes after 30 days counts them from the meeting's end"
        );
    }

    /// A meeting a retention setting removed stays in the trash past the thirty
    /// days a deleted meeting gets, until someone restores or deletes it.
    #[test]
    fn a_meeting_a_retention_setting_removed_stays_in_the_trash() {
        let (_directory, store) = store();
        let session_id = MeetingSessionId::new();
        let revision = review_ready_session(&store, session_id);
        let job_id = trash(&store, session_id, revision, DeletionCause::Retention);
        let deleted_at = store.meeting_trash(20).expect("trash list")[0].deleted_at_utc_ms;
        let a_year_later = deleted_at + 365 * DAY_MS;

        assert_eq!(store.purge_expired_trash(a_year_later), Ok(0));
        let listed = store.meeting_trash(a_year_later).expect("trash list");
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].expires_at_utc_ms, None);
        assert_eq!(
            store.restore_trashed_meeting(job_id, a_year_later),
            Ok(session_id)
        );
    }

    /// After thirty days the sweep purges the bin: the directory goes, the undo
    /// goes, and the receipt that records the deletion stays.
    #[test]
    fn the_sweep_makes_a_deletion_final_after_its_thirty_days() {
        let (_directory, store) = store();
        let session_id = MeetingSessionId::new();
        let revision = review_ready_session(&store, session_id);
        let live = store.root.join(session_id.uuid().to_string());
        fs::create_dir_all(&live).expect("session directory");
        let (_receipt, job_id) = store
            .reserve_deletion(
                MeetingOperationId::new(),
                10,
                session_id,
                revision,
                DeletionCause::User,
            )
            .expect("reserve deletion");
        store.finish_deletion(job_id).expect("finish deletion");
        let deleted_at = store.meeting_trash(20).expect("trash list")[0].deleted_at_utc_ms;

        assert_eq!(
            store
                .purge_expired_trash(deleted_at + TRASH_RETENTION_MS - 1)
                .expect("sweep inside the horizon"),
            0,
            "an instant short of the horizon is still inside it"
        );
        assert_eq!(
            store
                .purge_expired_trash(deleted_at + TRASH_RETENTION_MS)
                .expect("sweep at the horizon"),
            1,
            "the expiry instant is the moment the undo runs out, and the list, \
             the restore and the sweep all read it that way"
        );

        assert!(store
            .meeting_trash(deleted_at)
            .expect("trash list")
            .is_empty());
        assert_eq!(
            store.restore_trashed_meeting(job_id, deleted_at),
            Err(StoreError::NotFound)
        );
        let connection = store.connection().expect("store connection");
        let receipts: i64 = connection
            .query_row(
                "SELECT COUNT(*) FROM meeting_deletion_receipts WHERE job_id = ?1",
                params![id(job_id)],
                |row| row.get(0),
            )
            .expect("deletion receipt");
        assert_eq!(
            receipts, 1,
            "the record that this meeting was deleted has no expiry"
        );
    }

    /// An expired entry never appears in the bin even before the sweep reaches
    /// it: the list and the sweep read one horizon, so a stale window cannot
    /// offer an undo the restore would refuse.
    #[test]
    fn an_expired_entry_is_not_offered_before_the_sweep_runs() {
        let (_directory, store) = store();
        let session_id = MeetingSessionId::new();
        let revision = review_ready_session(&store, session_id);
        fs::create_dir_all(store.root.join(session_id.uuid().to_string()))
            .expect("session directory");
        let (_receipt, job_id) = store
            .reserve_deletion(
                MeetingOperationId::new(),
                10,
                session_id,
                revision,
                DeletionCause::User,
            )
            .expect("reserve deletion");
        store.finish_deletion(job_id).expect("finish deletion");
        let deleted_at = store.meeting_trash(20).expect("trash list")[0].deleted_at_utc_ms;
        assert!(store
            .meeting_trash(deleted_at + TRASH_RETENTION_MS)
            .expect("trash list")
            .is_empty());
    }

    #[test]
    fn disclosure_duplicate_start_and_reentrant_delivery_send_once() {
        let (_directory, store) = store();
        let session_id = MeetingSessionId::new();
        review_ready_session(&store, session_id);
        store
            .request_session_disclosure(
                session_id,
                "Recording with consent.",
                Some("us.zoom.xos"),
                true,
            )
            .expect("arm disclosure");
        let sent = std::cell::RefCell::new(Vec::new());
        let result = store
            .attempt_session_disclosure(session_id, |line, _| {
                store
                    .request_session_disclosure(session_id, "A duplicate.", None, true)
                    .expect("duplicate start");
                let concurrent = store
                    .attempt_session_disclosure(session_id, |text, _| {
                        sent.borrow_mut().push(text.to_string());
                        crate::delivery::CallChatResult::not_posted("unexpected second send")
                    })
                    .expect("concurrent request");
                assert_eq!(
                    concurrent,
                    MeetingSessionDisclosure::Posting {
                        line: line.to_string()
                    }
                );
                sent.borrow_mut().push(line.to_string());
                crate::delivery::CallChatResult::not_posted("chat is unavailable")
            })
            .expect("attempt");
        let replay = store
            .attempt_session_disclosure(session_id, |text, _| {
                sent.borrow_mut().push(text.to_string());
                crate::delivery::CallChatResult::not_posted("unexpected replay")
            })
            .expect("reconnect");
        assert_eq!(*sent.borrow(), vec!["Recording with consent."]);
        assert_eq!(replay, result);
        assert_eq!(
            store
                .session_disclosure(session_id)
                .expect("durable result"),
            result
        );
    }

    #[test]
    fn disclosure_refused_composer_is_not_retried() {
        let (_directory, store) = store();
        let session_id = MeetingSessionId::new();
        review_ready_session(&store, session_id);
        store
            .request_session_disclosure(session_id, "Recording notice.", Some("us.zoom.xos"), true)
            .expect("arm disclosure");
        let result = store
            .attempt_session_disclosure(session_id, |_, _| {
                crate::delivery::CallChatResult::not_posted(
                    "More than one chat composer is visible.",
                )
            })
            .expect("refusal");
        let sent = std::cell::Cell::new(false);
        store
            .request_session_disclosure(session_id, "Another notice.", None, true)
            .expect("duplicate start");
        let replay = store
            .attempt_session_disclosure(session_id, |_, _| {
                sent.set(true);
                crate::delivery::CallChatResult::not_posted("unexpected retry")
            })
            .expect("reconnect");
        assert!(
            !sent.get(),
            "an ambiguous composer must not become a later send"
        );
        assert_eq!(replay, result);
        let MeetingSessionDisclosure::Attempted {
            receipt,
            line,
            reason,
        } = replay
        else {
            panic!("the refusal must be visible");
        };
        assert_eq!(
            receipt.outcome,
            crate::delivery::DeliveryOutcome::DefinitelyNotDispatched
        );
        assert_eq!(line, "Recording notice.");
        assert_eq!(
            reason.as_deref(),
            Some("More than one chat composer is visible.")
        );
    }

    #[test]
    fn disclosure_per_meeting_opt_out_survives_changed_default() {
        let (_directory, store) = store();
        let session_id = MeetingSessionId::new();
        review_ready_session(&store, session_id);
        store
            .request_session_disclosure(session_id, "Recording notice.", None, false)
            .expect("opt out");
        store
            .request_session_disclosure(session_id, "Recording notice.", Some("us.zoom.xos"), true)
            .expect("changed default");
        let sent = std::cell::Cell::new(false);
        let result = store
            .attempt_session_disclosure(session_id, |_, _| {
                sent.set(true);
                crate::delivery::CallChatResult::not_posted("unexpected send")
            })
            .expect("attempt");
        assert_eq!(result, MeetingSessionDisclosure::Disabled);
        assert!(!sent.get());
    }

    /// A second lane on the session `microphone_track` opened, so a test can
    /// ask what a whole meeting looks like rather than what one track does.
    fn system_audio_track(
        store: &Arc<MeetingStore>,
        session_id: MeetingSessionId,
        timestamp_bridge: TimestampBridge,
    ) -> SourceTrackId {
        let plan_id: String = store
            .connection()
            .expect("store connection")
            .query_row(
                "SELECT plan_id FROM meeting_source_tracks WHERE session_id = ?1 LIMIT 1",
                params![id(session_id)],
                |row| row.get(0),
            )
            .expect("existing lane plan");
        let track_id = SourceTrackId::new();
        store
            .create_track(TrackCreation {
                session_id,
                plan_id: MeetingPlanId::from_uuid(parse_uuid(&plan_id).expect("plan uuid")),
                source_kind: SourceKind::SystemAudio,
                required: true,
                requested: true,
                descriptor_json: "{}",
                report: SourceStartReport {
                    track_id,
                    source_kind: SourceKind::SystemAudio,
                    format: AudioFormat {
                        sample_rate_hz: 48_000,
                        channels: 1,
                    },
                    epoch: SourceEpoch::new(0),
                    format_epoch: 1,
                    timestamp_bridge,
                },
            })
            .expect("system audio lane");
        track_id
    }

    fn test_bridge() -> TimestampBridge {
        TimestampBridge {
            native_anchor_value: 0,
            native_timescale: 1_000_000_000,
            host_monotonic_anchor_ns: 0,
            session_offset_ns: 0,
        }
    }

    fn lane(
        store: &MeetingStore,
        session_id: MeetingSessionId,
        source_kind: SourceKind,
    ) -> MeetingSourceSnapshot {
        store
            .session_snapshot(session_id)
            .expect("session snapshot")
            .sources
            .into_iter()
            .find(|source| source.source_kind == source_kind)
            .expect("lane snapshot")
    }

    /// Commits one packet starting at `start_offset_ns` down the writer path a
    /// live capture uses, which is the only way a lane earns its health.
    fn deliver_audio(
        store: &Arc<MeetingStore>,
        session_id: MeetingSessionId,
        track_id: SourceTrackId,
        storage: MeetingStoragePlan,
        start_offset_ns: i64,
    ) {
        let mut writer = store
            .open_track_writer(session_id, track_id, storage)
            .expect("track writer");
        let samples = vec![0.25; usize::try_from(TEST_PACKET_FRAMES).unwrap()];
        assert_eq!(
            writer
                .accept(
                    captured_packet(track_id, 0, Some(start_offset_ns)),
                    &samples
                )
                .expect("accept packet"),
            PacketPushResult::Accepted
        );
        writer.seal().expect("seal track");
    }

    fn captured_meeting(store: &Arc<MeetingStore>, microphone_start_ns: i64) -> MeetingSessionId {
        let (session_id, microphone_id, storage) = microphone_track(store, test_bridge());
        let system_audio_id = system_audio_track(store, session_id, test_bridge());
        store
            .open_capture_window(session_id, 0)
            .expect("open capture window");
        deliver_audio(
            store,
            session_id,
            microphone_id,
            storage.clone(),
            microphone_start_ns,
        );
        deliver_audio(store, session_id, system_audio_id, storage, 0);
        store
            .close_open_capture_window(session_id, 1_000_000_000, "stopped")
            .expect("close capture window");
        session_id
    }

    /// A reel plays each moment from just before its line to just after it.
    /// A clip asked to end there stops there; one asked for no end runs on
    /// past the line.
    #[test]
    fn a_clip_with_an_end_plays_exactly_that_window() {
        use base64::Engine as _;

        let (_directory, store) = store();
        let (session_id, track_id, storage) = microphone_track(&store, test_bridge());
        let mut writer = store
            .open_track_writer(session_id, track_id, storage)
            .expect("track writer");
        let samples = vec![0.25; usize::try_from(TEST_PACKET_FRAMES).unwrap()];
        for sequence in 0..282 {
            let offset_ns = i64::try_from(sequence).unwrap() * test_packet_duration_ns();
            writer
                .accept(
                    captured_packet(track_id, sequence, Some(offset_ns)),
                    &samples,
                )
                .expect("accept packet");
        }
        writer.seal().expect("seal track");
        let revision_id = TranscriptRevisionId::new();
        let speaker_id = SpeakerId::new();
        let segment_id = TranscriptSegmentId::new();
        let connection = store.connection().expect("store connection");
        connection
            .execute(
                "INSERT INTO meeting_transcript_revisions (
                    transcript_revision_id, session_id, engine_id, destination_json,
                    source_set_json, language, state, created_at_utc_ms, completed_at_utc_ms
                 ) VALUES (?1, ?2, 'test', '{}', '[]', 'en', 'completed', 1, 1)",
                params![id(revision_id), id(session_id)],
            )
            .expect("insert transcript revision");
        connection
            .execute(
                "INSERT INTO meeting_speakers (
                    speaker_id, session_id, source_kind, display_name, revision
                 ) VALUES (?1, ?2, 'microphone', 'Speaker 1', 0)",
                params![id(speaker_id), id(session_id)],
            )
            .expect("insert speaker");
        connection
            .execute(
                "INSERT INTO meeting_transcript_segments (
                    segment_id, transcript_revision_id, track_id, ordinal, start_offset_ns,
                    end_offset_ns, speaker_id, base_text
                 ) VALUES (?1, ?2, ?3, 0, 1000000000, 2000000000, ?4, 'I will send it Friday.')",
                params![
                    id(segment_id),
                    id(revision_id),
                    id(track_id),
                    id(speaker_id)
                ],
            )
            .expect("insert segment");
        connection
            .execute(
                "UPDATE meeting_sessions SET current_transcript_revision_id = ?1 WHERE id = ?2",
                params![id(revision_id), id(session_id)],
            )
            .expect("set current transcript");
        drop(connection);

        let window = store
            .conversation_audio_clip(
                session_id,
                Some(segment_id),
                Some(400_000_000),
                Some(2_400_000_000),
            )
            .expect("clip with an end");
        let around = store
            .conversation_audio_clip(session_id, Some(segment_id), None, None)
            .expect("clip around the line");

        assert_eq!(
            (
                window.start_offset_ns,
                window.end_offset_ns,
                window.next_offset_ns
            ),
            (400_000_000, 2_400_000_000, None)
        );
        let wav = base64::engine::general_purpose::STANDARD
            .decode(&window.wav_base64)
            .expect("clip audio");
        assert_eq!(
            wav.len(),
            44 + 2 * 32_000,
            "two seconds of 16-bit mono at 16 kHz"
        );
        assert!(
            around.end_offset_ns > 2_400_000_000,
            "without an end the clip runs on past the line"
        );
    }

    /// Every system-audio track in the owner's store held `starting` forever,
    /// because `create_track` wrote it and only a failure ever overwrote it.
    /// The packet that reaches the disk is what makes a lane healthy, and it is
    /// the same transaction, so the column cannot disagree with the records.
    #[test]
    fn a_committed_packet_promotes_its_lane_to_healthy() {
        let (_directory, store) = store();
        let (session_id, track_id, storage) = microphone_track(&store, test_bridge());

        assert_eq!(
            lane(&store, session_id, SourceKind::Microphone).health,
            SourceHealth::Starting,
            "a lane that has not written a record yet is still provisional"
        );

        deliver_audio(&store, session_id, track_id, storage, 0);

        assert_eq!(
            lane(&store, session_id, SourceKind::Microphone).health,
            SourceHealth::Healthy
        );
    }

    /// `starting` at the seal is not a lane that is still coming up: it is a
    /// lane whose audio never existed, however cleanly its source shut down.
    #[test]
    fn the_seal_fails_only_the_lane_that_never_delivered_audio() {
        let (_directory, store) = store();
        let (session_id, microphone_id, storage) = microphone_track(&store, test_bridge());
        system_audio_track(&store, session_id, test_bridge());
        deliver_audio(&store, session_id, microphone_id, storage, 0);

        store
            .seal_source_health(session_id)
            .expect("seal source health");

        assert_eq!(
            lane(&store, session_id, SourceKind::Microphone).health,
            SourceHealth::Healthy,
            "the seal must not overwrite a lane that earned its health"
        );
        assert_eq!(
            lane(&store, session_id, SourceKind::SystemAudio).health,
            SourceHealth::Failed
        );
    }

    /// No meeting in the owner's store had ever been `Complete`: the predicate
    /// demanded `Healthy`, which nothing granted, and zero gaps, which the
    /// unavoidable startup interval denies.
    #[test]
    fn a_meeting_whose_lanes_both_delivered_audio_is_complete() {
        let (_directory, store) = store();
        let session_id = captured_meeting(&store, 0);

        assert_eq!(
            store
                .session_snapshot(session_id)
                .expect("session snapshot")
                .capture_completeness,
            CaptureCompleteness::Complete
        );
    }

    /// A pause is the one gap nobody lost: the operator asked for that
    /// silence. It stays on the ledger for the timeline, and the lane that
    /// honoured it is as healthy as it was, so the meeting is still complete.
    #[test]
    fn a_pause_is_a_gap_that_lost_nothing() {
        let (_directory, store) = store();
        let session_id = captured_meeting(&store, 0);
        let track_id = lane(&store, session_id, SourceKind::Microphone)
            .track_id
            .expect("microphone lane");

        store
            .record_gap(&SourceGap {
                track_id,
                epoch: SourceEpoch::new(0),
                start_offset_ns: Some(5_000_000_000),
                end_offset_ns: Some(9_000_000_000),
                reason: SourceGapReason::Paused,
                dropped_frames: None,
            })
            .expect("record pause");

        let microphone = lane(&store, session_id, SourceKind::Microphone);
        assert_eq!(microphone.gap_count, 1, "the pause is still on the ledger");
        assert_eq!(microphone.health, SourceHealth::Healthy);
        assert_eq!(
            store
                .session_snapshot(session_id)
                .expect("session snapshot")
                .capture_completeness,
            CaptureCompleteness::Complete
        );
    }

    /// Two devices cannot be handed the same instant. The interval between the
    /// session clock and a lane's first buffer is audio the meeting does not
    /// have, so the ledger says so once, where that offset is first known - and
    /// it is startup latency, not a lane losing audio it was recording.
    #[test]
    fn the_first_committed_record_records_the_interval_before_it() {
        let (_directory, store) = store();
        let (session_id, track_id, storage) = microphone_track(&store, test_bridge());

        deliver_audio(&store, session_id, track_id, storage, 300_000_000);

        let gaps = store
            .review_snapshot(session_id)
            .expect("review snapshot")
            .gaps;
        assert_eq!(gaps.len(), 1, "one startup interval, not one per record");
        assert_eq!(gaps[0].start_offset_ns, Some(0));
        assert_eq!(gaps[0].end_offset_ns, Some(300_000_000));
        assert_eq!(gaps[0].reason, SourceGapReason::SourceUnavailable);
        assert_eq!(
            lane(&store, session_id, SourceKind::Microphone).health,
            SourceHealth::Healthy,
            "starting late is not a lane in trouble"
        );
    }

    /// If startup latency counted as lost audio, `Complete` would be
    /// unreachable for every meeting with two sources, and a reader would learn
    /// to ignore the word.
    #[test]
    fn startup_latency_leaves_the_meeting_complete() {
        let (_directory, store) = store();
        let session_id = captured_meeting(&store, 300_000_000);

        let snapshot = store
            .session_snapshot(session_id)
            .expect("session snapshot");
        assert_eq!(
            lane(&store, session_id, SourceKind::Microphone).gap_count,
            1,
            "the startup interval is still on the ledger"
        );
        assert_eq!(snapshot.capture_completeness, CaptureCompleteness::Complete);
    }

    /// Audio lost after a lane was running is the case the word `Partial` is
    /// for, and the lane that lost it is no longer healthy.
    #[test]
    fn audio_lost_mid_meeting_makes_the_meeting_partial() {
        let (_directory, store) = store();
        let session_id = captured_meeting(&store, 0);
        let track_id = lane(&store, session_id, SourceKind::Microphone)
            .track_id
            .expect("microphone lane");

        store
            .record_gap(&SourceGap {
                track_id,
                epoch: SourceEpoch::new(0),
                start_offset_ns: Some(500_000_000),
                end_offset_ns: Some(600_000_000),
                reason: SourceGapReason::PacketDropped,
                dropped_frames: Some(512),
            })
            .expect("record gap");

        assert_eq!(
            lane(&store, session_id, SourceKind::Microphone).health,
            SourceHealth::Degraded
        );
        assert_eq!(
            store
                .session_snapshot(session_id)
                .expect("session snapshot")
                .capture_completeness,
            CaptureCompleteness::Partial
        );
    }

    /// A meeting whose plan asked for `requested` and whose microphone alone
    /// recorded, from `start_ns` on.
    fn microphone_recording(
        store: &Arc<MeetingStore>,
        requested: &[SourceKind],
        start_ns: i64,
    ) -> MeetingSessionId {
        let (session_id, track_id, storage) =
            microphone_track_requesting(store, test_bridge(), requested);
        store
            .open_capture_window(session_id, 0)
            .expect("open capture window");
        deliver_audio(store, session_id, track_id, storage, start_ns);
        store
            .close_open_capture_window(session_id, 1_000_000_000, "stopped")
            .expect("close capture window");
        session_id
    }

    /// A call recorded with the microphone alone read `Partial` with nothing
    /// lost: the count was of every kind of lane, not of the lanes its plan
    /// asked for. An import has the same single lane.
    #[test]
    fn a_recording_that_asked_only_for_the_microphone_is_complete() {
        let (_directory, store) = store();
        let session_id = microphone_recording(&store, &[SourceKind::Microphone], 163_000_000);

        assert_eq!(
            store
                .session_snapshot(session_id)
                .expect("session snapshot")
                .capture_completeness,
            CaptureCompleteness::Complete
        );
    }

    /// Call audio the plan asked for that never started is half of what the
    /// meeting set out to record.
    #[test]
    fn a_requested_lane_that_never_opened_makes_the_meeting_partial() {
        let (_directory, store) = store();
        let session_id = microphone_recording(&store, &SourceKind::ALL, 0);

        assert_eq!(
            store
                .session_snapshot(session_id)
                .expect("session snapshot")
                .capture_completeness,
            CaptureCompleteness::Partial
        );
    }

    /// A condition that persists reports itself once per buffer: 568,941 rows
    /// for one unreadable format, two fsync'd autocommits each, on the
    /// connection both lanes share. The interval and the frame total are worth
    /// keeping; one row per buffer is not.
    #[test]
    fn consecutive_identical_gaps_extend_one_interval() {
        let (_directory, store) = store();
        let (session_id, track_id, _storage) = microphone_track(&store, test_bridge());

        for step in 0..3 {
            store
                .record_gap(&SourceGap {
                    track_id,
                    epoch: SourceEpoch::new(0),
                    start_offset_ns: Some(step * 20_000_000),
                    end_offset_ns: Some((step + 1) * 20_000_000),
                    reason: SourceGapReason::InvalidFormat,
                    dropped_frames: Some(960),
                })
                .expect("record gap");
        }

        let gaps = store
            .review_snapshot(session_id)
            .expect("review snapshot")
            .gaps;
        assert_eq!(gaps.len(), 1, "one condition, one interval");
        assert_eq!(gaps[0].start_offset_ns, Some(0));
        assert_eq!(gaps[0].end_offset_ns, Some(60_000_000));
        assert_eq!(gaps[0].dropped_frames, Some(2_880));
    }

    /// Coalescing is for a run of one condition. A different reason is a
    /// different fault and owns its own interval, including when the first one
    /// comes back.
    #[test]
    fn a_gap_with_another_reason_opens_its_own_interval() {
        let (_directory, store) = store();
        let (session_id, track_id, _storage) = microphone_track(&store, test_bridge());
        let reasons = [
            SourceGapReason::InvalidFormat,
            SourceGapReason::PacketDropped,
            SourceGapReason::InvalidFormat,
        ];

        for (step, reason) in reasons.into_iter().enumerate() {
            let step = u64::try_from(step).expect("step offset");
            store
                .record_gap(&SourceGap {
                    track_id,
                    epoch: SourceEpoch::new(0),
                    start_offset_ns: Some(step * 20_000_000),
                    end_offset_ns: Some((step + 1) * 20_000_000),
                    reason,
                    dropped_frames: None,
                })
                .expect("record gap");
        }

        assert_eq!(
            store
                .review_snapshot(session_id)
                .expect("review snapshot")
                .gaps
                .len(),
            3
        );
    }

    /// Two stalls minutes apart are two places to look. Folded into one row
    /// they read as a single loss from the first one's start to the last one's
    /// end, a stretch that was mostly heard.
    #[test]
    fn a_gap_long_after_the_last_opens_its_own_interval() {
        let (_directory, store) = store();
        let (session_id, track_id, _storage) = microphone_track(&store, test_bridge());

        for (start_ms, end_ms) in [(70_000, 80_000), (300_000, 305_000), (305_400, 306_000)] {
            store
                .record_gap(&SourceGap {
                    track_id,
                    epoch: SourceEpoch::new(0),
                    start_offset_ns: Some(start_ms * 1_000_000),
                    end_offset_ns: Some(end_ms * 1_000_000),
                    reason: SourceGapReason::PacketDropped,
                    dropped_frames: Some((end_ms - start_ms) * 48),
                })
                .expect("record gap");
        }

        let intervals = store
            .review_snapshot(session_id)
            .expect("review snapshot")
            .gaps
            .iter()
            .map(|gap| (gap.start_offset_ns, gap.end_offset_ns, gap.dropped_frames))
            .collect::<Vec<_>>();
        assert_eq!(
            intervals,
            [
                (Some(70_000_000_000), Some(80_000_000_000), Some(480_000)),
                (Some(300_000_000_000), Some(306_000_000_000), Some(268_800)),
            ]
        );
    }

    fn current_transcript(
        store: &MeetingStore,
        session_id: MeetingSessionId,
    ) -> TranscriptRevisionId {
        let raw: String = store
            .connection()
            .expect("store connection")
            .query_row(
                "SELECT current_transcript_revision_id FROM meeting_sessions WHERE id = ?1",
                params![id(session_id)],
                |row| row.get(0),
            )
            .expect("current transcript revision");
        TranscriptRevisionId::from_uuid(parse_uuid(&raw).expect("transcript revision uuid"))
    }

    fn transcript_segments(
        store: &MeetingStore,
        revision: TranscriptRevisionId,
    ) -> Vec<TranscriptSegmentId> {
        let connection = store.connection().expect("store connection");
        let mut statement = connection
            .prepare(
                "SELECT segment_id FROM meeting_transcript_segments
                  WHERE transcript_revision_id = ?1 ORDER BY ordinal",
            )
            .expect("segment query");
        let ids = statement
            .query_map(params![id(revision)], |row| row.get::<_, String>(0))
            .expect("segment rows")
            .map(|raw| {
                TranscriptSegmentId::from_uuid(
                    parse_uuid(&raw.expect("segment id")).expect("segment uuid"),
                )
            })
            .collect();
        ids
    }

    fn generation_state(
        store: &MeetingStore,
        generation_id: MeetingDiarizationGenerationId,
    ) -> String {
        store
            .connection()
            .expect("store connection")
            .query_row(
                "SELECT state FROM meeting_diarization_generations WHERE generation_id = ?1",
                params![id(generation_id)],
                |row| row.get(0),
            )
            .expect("generation state")
    }

    /// All four diarization generations in the owner's store completed having
    /// assigned nobody, because they walked a system-audio track that held no
    /// records. Publishing that is what took the speaker off every segment: it
    /// is the absence of a result, not a result.
    #[test]
    fn a_generation_that_assigned_nobody_is_refused() {
        let (_directory, store) = store();
        let (session_id, _track_id, _storage) = microphone_track(&store, test_bridge());
        list_transcript(&store, session_id, &["one", "two"]);
        let transcript_revision_id = current_transcript(&store, session_id);
        let generation_id = store
            .begin_diarization_generation(session_id, transcript_revision_id, 0, "test", "1")
            .expect("begin generation");

        assert!(matches!(
            store.publish_diarization_generation(session_id, generation_id),
            Err(StoreError::Invalid)
        ));
        assert_eq!(
            generation_state(&store, generation_id),
            "failed",
            "the refusal is on the record for the caller to report"
        );
    }

    #[test]
    fn a_generation_that_assigned_a_speaker_publishes() {
        let (_directory, store) = store();
        let (session_id, _track_id, _storage) = microphone_track(&store, test_bridge());
        list_transcript(&store, session_id, &["one", "two"]);
        let transcript_revision_id = current_transcript(&store, session_id);
        let generation_id = store
            .begin_diarization_generation(session_id, transcript_revision_id, 0, "test", "1")
            .expect("begin generation");
        let speaker_id = store
            .diarization_speaker(session_id, SourceKind::SystemAudio, 0)
            .expect("diarized speaker");
        let assignments = transcript_segments(&store, transcript_revision_id)
            .into_iter()
            .map(|segment_id| DiarizationAssignmentInput {
                segment_id,
                speaker_id,
                assignment: SpeakerAssignmentKind::SystemSpeaker,
            })
            .collect::<Vec<_>>();
        store
            .write_diarization_assignments(generation_id, &assignments)
            .expect("write assignments");

        store
            .publish_diarization_generation(session_id, generation_id)
            .expect("publish generation");

        assert_eq!(generation_state(&store, generation_id), "completed");
    }

    #[test]
    fn merged_speakers_are_canonical_in_stored_transcript_and_names() {
        let (_directory, store) = store();
        let session_id = MeetingSessionId::new();
        let revision = review_ready_session(&store, session_id);
        let plan_id = MeetingPlanId::new();
        let track_id = SourceTrackId::new();
        {
            let connection = store.connection().expect("store connection");
            connection
                .execute(
                    "INSERT INTO meeting_run_plans (
                        plan_id, session_id, attempt_number, schema_version, consent_id,
                        canonical_plan_json, created_at_utc_ms
                     ) VALUES (?1, ?2, 1, 1, ?3, '{}', 1)",
                    params![id(plan_id), id(session_id), id(ConsentId::new())],
                )
                .expect("insert transcript plan");
            connection
                .execute(
                    r#"INSERT INTO meeting_source_tracks (
                        track_id, session_id, plan_id, source_kind, required, requested,
                        descriptor_json, timestamp_bridge_json, health
                     ) VALUES (?1, ?2, ?3, 'microphone', 1, 1, '{}', '{}', '"healthy"')"#,
                    params![id(track_id), id(session_id), id(plan_id)],
                )
                .expect("insert transcript track");
        }
        list_transcript(&store, session_id, &["one", "two"]);
        let source = store
            .analytics_segments(session_id)
            .expect("stored transcript")
            .first()
            .expect("transcript segment")
            .speaker_id;
        let target = SpeakerId::new();
        {
            let connection = store.connection().expect("store connection");
            connection
                .execute(
                    "INSERT INTO meeting_speakers (
                        speaker_id, session_id, source_kind, display_name, revision
                     ) VALUES (?1, ?2, 'microphone', 'Canonical speaker', 0)",
                    params![id(target), id(session_id)],
                )
                .expect("insert canonical speaker");
        }
        store
            .merge_speaker(
                MeetingOperationId::new(),
                3,
                session_id,
                revision,
                source,
                target,
            )
            .expect("merge transcript speaker");

        let segments = store
            .analytics_segments(session_id)
            .expect("canonical transcript");
        assert!(!segments.is_empty());
        assert!(segments.iter().all(|segment| segment.speaker_id == target));
        let names = store
            .speaker_display_names(session_id)
            .expect("canonical speaker names");
        assert_eq!(
            names.get(&target).map(String::as_str),
            Some("Canonical speaker")
        );
        assert!(!names.contains_key(&source));
        let snapshot = store.review_snapshot(session_id).expect("review snapshot");
        assert!(!snapshot.transcript.is_empty());
        assert!(snapshot
            .transcript
            .iter()
            .all(|segment| segment.assigned_speaker_id == target));
        assert!(snapshot
            .speakers
            .iter()
            .all(|speaker| speaker.speaker_id != source));
        assert!(snapshot
            .speakers
            .iter()
            .any(|speaker| speaker.speaker_id == target));

        let transcript = segments
            .iter()
            .map(|segment| MeetingEvidence {
                citation: MeetingCitation {
                    kind: CitationKind::Transcript,
                    session_id,
                    entity_id: segment.segment_id.uuid().to_string(),
                    start_offset_ns: Some(segment.start_offset_ns),
                    end_offset_ns: Some(segment.end_offset_ns),
                },
                text: segment.text.clone(),
            })
            .collect();
        let evidence = ArtifactEvidence {
            transcript,
            manual_notes: Vec::new(),
            user_notes: String::new(),
            marks: Vec::new(),
            template: MeetingNotesTemplate::General.into(),
        };
        let captured = Arc::new(Mutex::new(None));
        let generator = CapturingLedgerGenerator {
            citation: segments[0].segment_id.uuid().to_string(),
            evidence: Arc::clone(&captured),
        };
        crate::meeting::processing::generate_ledger(
            &generator,
            &evidence,
            &segments,
            &names,
            session_id,
            || Ok(()),
        )
        .expect("regenerated ledger");
        let prompt = captured
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
            .expect("captured ledger prompt");
        assert!(prompt.contains("Canonical speaker"));
        assert!(prompt.contains(segments[0].segment_id.uuid().to_string().as_str()));
    }

    #[test]
    fn sealed_track_compaction_shrinks_storage_and_persists_trend_cache() {
        let (_directory, store) = store();
        let (session_id, track_id, mut storage) = microphone_track(
            &store,
            TimestampBridge {
                native_anchor_value: 0,
                native_timescale: 1_000_000_000,
                host_monotonic_anchor_ns: 0,
                session_offset_ns: 0,
            },
        );
        storage.checkpoint_interval_ms = 500;
        let mut writer = store
            .open_track_writer(session_id, track_id, storage)
            .expect("writer");
        // Write 10 contiguous 20ms-ish packets of smooth speech-like waveform.
        let packet_samples: Vec<f32> = (0..TEST_PACKET_FRAMES as usize)
            .map(|i| ((i as f32) * 0.05).sin() * 0.4)
            .collect();
        for seq in 0..10 {
            writer
                .accept(captured_packet(track_id, seq, None), &packet_samples)
                .expect("accept");
        }
        writer.seal().expect("seal");

        // Mark session review_ready so it qualifies for sealed-track compaction.
        store
            .connection()
            .unwrap()
            .execute(
                "UPDATE meeting_sessions SET phase = 'review_ready' WHERE id = ?1",
                [id(session_id)],
            )
            .expect("review_ready");

        let before_files = store.track_files(session_id, track_id);
        let before_bytes = fs::metadata(&before_files.records).unwrap().len();
        let before_duration =
            verified_captured_duration_ns(&store.connection().unwrap(), &id(session_id))
                .expect("before duration");

        let compacted = store.compact_sealed_tracks().expect("compact");
        assert_eq!(compacted, 1);
        // Second call is an O(1) no-op because the track is already v2.
        assert_eq!(store.compact_sealed_tracks().expect("second compact"), 0);

        let after_bytes = fs::metadata(&before_files.records).unwrap().len();
        assert!(
            after_bytes * 8 < before_bytes,
            "expected compacted v3 16kHz ADPCM track ({after_bytes} B) to be >8x smaller than raw v1 ({before_bytes} B)"
        );

        let after_duration =
            verified_captured_duration_ns(&store.connection().unwrap(), &id(session_id))
                .expect("after duration");
        assert!(
            after_duration.abs_diff(before_duration) <= 100_000,
            "duration drifted by more than 100us: after={after_duration} before={before_duration}"
        );

        // Verify compacted records decrypt cleanly as 16 kHz mono and preserve signal energy.
        let mut decoded_samples = Vec::new();
        store
            .visit_durable_track_records(session_id, track_id, None, |rec| {
                assert_eq!(rec.format.sample_rate_hz, COMPACT_TARGET_SAMPLE_RATE_HZ);
                assert_eq!(rec.format.channels, 1);
                decoded_samples.extend_from_slice(&rec.samples);
                Ok(())
            })
            .expect("read compacted");
        let expected_16k = (packet_samples.len() * 10) / 3;
        assert!(decoded_samples.len().abs_diff(expected_16k) <= 4);
        assert!(decoded_samples
            .iter()
            .all(|s| s.is_finite() && s.abs() <= 1.0));
        let rms: f32 = (decoded_samples.iter().map(|s| s * s).sum::<f32>()
            / (decoded_samples.len() as f32))
            .sqrt();
        assert!(rms > 0.15 && rms < 0.45, "unexpected ADPCM RMS {rms}");

        // Verify repair_track_files accepts compacted v3 tracks cleanly.
        let key = store.track_key(session_id, track_id).expect("key");
        let repaired = repair_track_files(&before_files, &key, track_id).expect("repair v3");
        assert!(!repaired.truncated);
        assert!(!repaired.records.is_empty());

        // Verify trend_projection populates persistent meeting_trend_cache and
        // serves cold-memory reads directly from SQLite cache.
        let first = store
            .trend_projection(DashboardTrendRequest {
                range: DashboardTrendRange::Days7,
            })
            .expect("first trend");
        store.trend_metrics.lock().unwrap().clear();
        let cached_rows: i64 = store
            .connection()
            .unwrap()
            .query_row("SELECT COUNT(*) FROM meeting_trend_cache", [], |r| r.get(0))
            .expect("cache rows");
        assert_eq!(cached_rows, 1);
        let second = store
            .trend_projection(DashboardTrendRequest {
                range: DashboardTrendRange::Days7,
            })
            .expect("cached trend");
        assert_eq!(first, second);
    }
}
