use super::{effective_segments_for_session, id, parse_uuid, StoreError};
use crate::meeting::types::MeetingSessionId;
use rusqlite::{params, Connection, Transaction};
use std::collections::HashMap;

pub(super) fn refresh_in(connection: &mut Connection) -> Result<(), StoreError> {
    let sessions = {
        let mut statement = connection.prepare(
            "SELECT meeting.id FROM meeting_sessions meeting
             LEFT JOIN meeting_search_projection_state projection ON projection.session_id = meeting.id
             WHERE meeting.phase != 'deleting'
               AND meeting.current_transcript_revision_id IS NOT NULL
               AND (projection.session_id IS NULL OR projection.input_revision != meeting.revision)",
        )?;
        let rows = statement.query_map([], |row| row.get::<_, String>(0))?;
        rows.collect::<Result<Vec<_>, _>>()?
    };
    if sessions.is_empty() {
        return Ok(());
    }
    let transaction = connection.transaction()?;
    for session in sessions {
        rebuild_search_documents_in(
            &transaction,
            MeetingSessionId::from_uuid(parse_uuid(&session)?),
        )?;
    }
    transaction.commit()?;
    Ok(())
}

/// Reconcile the canonical text with the persisted FTS documents in the source
/// transaction. Only text changes fire the index's delete/insert triggers.
pub(super) fn rebuild_search_documents_in(
    transaction: &Transaction<'_>,
    session_id: MeetingSessionId,
) -> Result<(), StoreError> {
    let session = id(session_id);
    let mut indexed = {
        let mut statement = transaction.prepare_cached(
            "SELECT entity_kind, entity_id, id, content
               FROM meeting_search_documents WHERE session_id = ?1",
        )?;
        let mut rows = statement.query([&session])?;
        let mut indexed: HashMap<String, HashMap<String, (i64, String)>> = HashMap::new();
        while let Some(row) = rows.next()? {
            indexed
                .entry(row.get(0)?)
                .or_default()
                .insert(row.get(1)?, (row.get(2)?, row.get(3)?));
        }
        indexed
    };
    let mut insert = transaction.prepare_cached(
        "INSERT INTO meeting_search_documents (session_id, entity_kind, entity_id, content)
         VALUES (?1, ?2, ?3, ?4)",
    )?;
    let mut update = transaction.prepare_cached(
        "UPDATE meeting_search_documents SET content = ?2 WHERE id = ?1",
    )?;
    let mut reconcile = |kind: &str, entity_id: String, content: &str| {
        let previous = indexed.get_mut(kind).and_then(|rows| rows.remove(&entity_id));
        match previous {
            Some((row_id, previous)) if previous != content => {
                update.execute(params![row_id, content])?;
            }
            Some(_) => {}
            None => {
                insert.execute(params![session, kind, entity_id, content])?;
            }
        }
        Ok::<_, StoreError>(())
    };
    {
        let mut statement = transaction.prepare_cached(
            "SELECT 'title', id, title FROM meeting_sessions WHERE id = ?1
             UNION ALL
             SELECT 'note', note_id, body FROM meeting_notes WHERE session_id = ?1",
        )?;
        let mut rows = statement.query([&session])?;
        while let Some(row) = rows.next()? {
            reconcile(
                row.get_ref(0)?.as_str().map_err(|_| StoreError::Corrupt)?,
                row.get(1)?,
                row.get_ref(2)?.as_str().map_err(|_| StoreError::Corrupt)?,
            )?;
        }
    }
    for segment in effective_segments_for_session(transaction, session_id)? {
        if !segment.removed {
            reconcile(
                "segment",
                id(segment.base.segment_id),
                segment
                    .replacement_text
                    .as_deref()
                    .unwrap_or(&segment.base.text),
            )?;
        }
    }
    let mut remaining = indexed
        .into_values()
        .flat_map(HashMap::into_values)
        .peekable();
    if remaining.peek().is_some() {
        let mut delete =
            transaction.prepare_cached("DELETE FROM meeting_search_documents WHERE id = ?1")?;
        for (row_id, _) in remaining {
            delete.execute([row_id])?;
        }
    }
    transaction.execute(
        "INSERT INTO meeting_search_projection_state (session_id, input_revision)
         SELECT id, revision FROM meeting_sessions WHERE id = ?1
         ON CONFLICT(session_id) DO UPDATE SET input_revision = excluded.input_revision
         WHERE input_revision != excluded.input_revision",
        [&session],
    )?;
    Ok(())
}
