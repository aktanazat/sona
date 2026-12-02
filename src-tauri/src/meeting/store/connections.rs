use super::{id, loops, series, session_row, workflows, MeetingStore, ReceiptSpeakers, StoreError};
use crate::integrations::types::{AutoSendRule, Connection, ConnectionPreferences, SendReceipt};
use crate::meeting::{
    detection::machine::CalendarEventSummary,
    types::{GeneratedMeetingArtifacts, MeetingFolderId, MeetingPhase, MeetingSessionId},
};
use rusqlite::{params, OptionalExtension, TransactionBehavior};

pub(crate) enum NotesSendClaim<T> {
    Ready(T),
    Existing(SendReceipt),
    Rejected(String),
}

pub(crate) struct NotesSendRead<'a> {
    db: &'a rusqlite::Connection,
    store: &'a MeetingStore,
}

impl NotesSendRead<'_> {
    pub(crate) fn meeting(
        &self,
        session_id: MeetingSessionId,
    ) -> Result<(MeetingPhase, Option<i64>, String), StoreError> {
        let row = session_row(self.db, session_id)?;
        Ok((row.phase, row.started_at_utc_ms, row.title))
    }

    pub(crate) fn has_current_notes(
        &self,
        session_id: MeetingSessionId,
    ) -> Result<bool, StoreError> {
        Ok(self.db.query_row(
            "SELECT EXISTS (
                SELECT 1 FROM meeting_artifact_revisions
                WHERE session_id = ?1 AND state = 'current' AND content_json IS NOT NULL
            )",
            [id(session_id)],
            |row| row.get(0),
        )?)
    }

    pub(crate) fn current_notes(
        &self,
        session_id: MeetingSessionId,
    ) -> Result<Option<GeneratedMeetingArtifacts>, StoreError> {
        let json: Option<String> = self
            .db
            .query_row(
                "SELECT content_json FROM meeting_artifact_revisions
                  WHERE session_id = ?1 AND state = 'current'
                  ORDER BY generated_at_utc_ms DESC, rowid ASC LIMIT 1",
                [id(session_id)],
                |row| row.get(0),
            )
            .optional()?
            .flatten();
        let Some(mut notes) = json
            .as_deref()
            .map(super::decode_json::<GeneratedMeetingArtifacts>)
            .transpose()?
        else {
            return Ok(None);
        };
        if notes
            .action_items
            .iter()
            .any(|item| !item.owner_edited && item.owner_text.is_some())
        {
            let name = self.store.user_name();
            let my_labels = loops::user_speaker_labels_in(self.db, session_id, name.as_deref())?;
            ReceiptSpeakers::read(self.db, session_id)?.name_owners(
                &mut notes.action_items,
                &my_labels,
                name.as_deref().unwrap_or("Me"),
            );
        }
        Ok(Some(notes))
    }

    pub(crate) fn calendar(
        &self,
        session_id: MeetingSessionId,
    ) -> Result<Option<CalendarEventSummary>, StoreError> {
        workflows::calendar_facts_in(self.db, session_id)
    }

    pub(crate) fn found_under_way(&self, session_id: MeetingSessionId) -> Result<bool, StoreError> {
        workflows::calendar_event_found_under_way_in(self.db, session_id)
    }

    pub(crate) fn series_key(
        &self,
        session_id: MeetingSessionId,
    ) -> Result<Option<String>, StoreError> {
        series::session_series_key_in(self.db, session_id)
    }

    pub(crate) fn folder_added_at(
        &self,
        session_id: MeetingSessionId,
        folder_id: MeetingFolderId,
    ) -> Result<Option<i64>, StoreError> {
        super::folders::meeting_folder_added_at_in(self.db, session_id, folder_id)
    }

    pub(crate) fn rules(&self, destination: Option<&str>) -> Result<Vec<AutoSendRule>, StoreError> {
        connection_rules_in(self.db, destination)
    }
}

impl MeetingStore {
    pub(crate) fn connection_record(&self, id: &str) -> Result<Option<Connection>, StoreError> {
        let json: Option<String> = self
            .connection()?
            .query_row(
                "SELECT record_json FROM integration_connections WHERE id = ?1",
                [id],
                |row| row.get(0),
            )
            .optional()?;
        json.as_deref().map(super::decode_json).transpose()
    }

    pub(crate) fn read_connection_notes<T>(
        &self,
        read: impl FnOnce(&NotesSendRead<'_>) -> T,
    ) -> Result<T, StoreError> {
        let mut db = self.reader()?;
        let transaction = db.transaction()?;
        Ok(read(&NotesSendRead {
            db: &transaction,
            store: self,
        }))
    }

    // The receipt commit is the dispatch decision. A folder change, trash
    // or artifact write can be before it or after it, never in its snapshot.
    pub(crate) fn claim_notes_send<T>(
        &self,
        receipt: &SendReceipt,
        dedup: Option<&str>,
        prepare: impl FnOnce(&NotesSendRead<'_>) -> Result<T, String>,
    ) -> Result<NotesSendClaim<T>, StoreError> {
        let mut db = self.connection()?;
        let transaction = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let prepared = if let Some(existing) = existing_receipt(&transaction, &receipt.id, dedup)? {
            NotesSendClaim::Existing(existing)
        } else {
            let prepared = match prepare(&NotesSendRead {
                db: &transaction,
                store: self,
            }) {
                Ok(prepared) => prepared,
                Err(detail) => return Ok(NotesSendClaim::Rejected(detail)),
            };
            insert_receipt(&transaction, receipt, dedup)?;
            NotesSendClaim::Ready(prepared)
        };
        transaction.commit()?;
        Ok(prepared)
    }

    pub(crate) fn connections(&self) -> Result<Vec<Connection>, StoreError> {
        let connection = self.connection()?;
        let mut statement =
            connection.prepare("SELECT record_json FROM integration_connections ORDER BY id")?;
        let records = statement.query_map([], |row| row.get::<_, String>(0))?;
        records
            .map(|row| serde_json::from_str(&row?).map_err(|_| StoreError::Corrupt))
            .collect()
    }

    pub(crate) fn save_connection(&self, record: &Connection) -> Result<(), StoreError> {
        self.connection()?.execute(
            "INSERT INTO integration_connections (id, record_json) VALUES (?1, ?2)
             ON CONFLICT(id) DO UPDATE SET record_json = excluded.record_json",
            params![
                record.id,
                serde_json::to_string(record).map_err(|_| StoreError::Invalid)?
            ],
        )?;
        Ok(())
    }

    pub(crate) fn disconnect_connection(&self, id: &str) -> Result<(), StoreError> {
        self.connection()?
            .execute("DELETE FROM integration_connections WHERE id = ?1", [id])?;
        Ok(())
    }

    pub(crate) fn connection_preferences(&self) -> Result<ConnectionPreferences, StoreError> {
        let json: Option<String> = self
            .connection()?
            .query_row(
                "SELECT record_json FROM integration_preferences WHERE singleton = 1",
                [],
                |row| row.get(0),
            )
            .optional()?;
        json.map(|json| serde_json::from_str(&json).map_err(|_| StoreError::Corrupt))
            .transpose()
            .map(Option::unwrap_or_default)
    }

    pub(crate) fn save_connection_preferences(
        &self,
        preferences: &ConnectionPreferences,
    ) -> Result<(), StoreError> {
        self.connection()?.execute(
            "INSERT INTO integration_preferences (singleton, record_json) VALUES (1, ?1)
             ON CONFLICT(singleton) DO UPDATE SET record_json = excluded.record_json",
            [serde_json::to_string(preferences).map_err(|_| StoreError::Invalid)?],
        )?;
        Ok(())
    }

    pub(crate) fn connection_rules(&self) -> Result<Vec<AutoSendRule>, StoreError> {
        connection_rules_in(&*self.connection()?, None)
    }

    /// Stamp new consent inside the write transaction, like folder membership commits.
    /// A caller-supplied timestamp must never authorize exporting earlier content.
    pub(crate) fn save_connection_rule(&self, rule: &mut AutoSendRule) -> Result<(), StoreError> {
        let mut connection = self.connection()?;
        let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let previous: Option<String> = transaction
            .query_row(
                "SELECT record_json FROM integration_rules WHERE id = ?1",
                [&rule.id],
                |row| row.get(0),
            )
            .optional()?;
        let previous: Option<AutoSendRule> = previous
            .map(|json| serde_json::from_str(&json).map_err(|_| StoreError::Corrupt))
            .transpose()?;
        // Changing a destination or scope is a new grant, never a backfill.
        rule.created_at_utc_ms = previous
            .filter(|old| {
                old.enabled
                    && rule.enabled
                    && old.connection_id == rule.connection_id
                    && old.scope == rule.scope
            })
            .map_or_else(super::utc_now_ms, |old| old.created_at_utc_ms);
        transaction.execute(
            "INSERT INTO integration_rules (id, connection_id, record_json) VALUES (?1, ?2, ?3)
             ON CONFLICT(id) DO UPDATE SET connection_id = excluded.connection_id, record_json = excluded.record_json",
            params![rule.id, rule.connection_id, serde_json::to_string(&*rule).map_err(|_| StoreError::Invalid)?],
        )?;
        transaction.commit()?;
        Ok(())
    }

    pub(crate) fn delete_connection_rule(&self, id: &str) -> Result<(), StoreError> {
        self.connection()?
            .execute("DELETE FROM integration_rules WHERE id = ?1", [id])?;
        Ok(())
    }

    /// Claim before egress. A duplicate request returns its original receipt even
    /// when the app exited during a send; an unknown outcome is never retried.
    pub(crate) fn claim_connection_send(
        &self,
        receipt: &SendReceipt,
        dedup: Option<&str>,
    ) -> Result<Option<SendReceipt>, StoreError> {
        let mut connection = self.connection()?;
        let transaction = connection.transaction()?;
        if let Some(existing) = existing_receipt(&transaction, &receipt.id, dedup)? {
            return Ok(Some(existing));
        }
        insert_receipt(&transaction, receipt, dedup)?;
        transaction.commit()?;
        Ok(None)
    }

    pub(crate) fn finish_connection_send(&self, receipt: &SendReceipt) -> Result<(), StoreError> {
        let count = self.connection()?.execute(
            "UPDATE integration_receipts SET record_json = ?1 WHERE id = ?2",
            params![
                serde_json::to_string(receipt).map_err(|_| StoreError::Invalid)?,
                receipt.id
            ],
        )?;
        if count == 1 {
            Ok(())
        } else {
            Err(StoreError::NotFound)
        }
    }

    pub(crate) fn connection_receipt(&self, id: &str) -> Result<SendReceipt, StoreError> {
        let json: String = self
            .connection()?
            .query_row(
                "SELECT record_json FROM integration_receipts WHERE id = ?1",
                [id],
                |row| row.get(0),
            )
            .optional()?
            .ok_or(StoreError::NotFound)?;
        serde_json::from_str(&json).map_err(|_| StoreError::Corrupt)
    }

    pub(crate) fn connection_receipts(&self) -> Result<Vec<SendReceipt>, StoreError> {
        let connection = self.connection()?;
        let mut statement = connection.prepare(
            "SELECT record_json FROM integration_receipts ORDER BY created_at_utc_ms DESC LIMIT 50",
        )?;
        let records = statement.query_map([], |row| row.get::<_, String>(0))?;
        records
            .map(|row| serde_json::from_str(&row?).map_err(|_| StoreError::Corrupt))
            .collect()
    }
}

fn connection_rules_in(
    db: &rusqlite::Connection,
    destination: Option<&str>,
) -> Result<Vec<AutoSendRule>, StoreError> {
    let mut statement = db.prepare(
        "SELECT record_json FROM integration_rules
          WHERE ?1 IS NULL OR connection_id = ?1 ORDER BY id",
    )?;
    let records = statement.query_map([destination], |row| row.get::<_, String>(0))?;
    records.map(|row| super::decode_json(&row?)).collect()
}

fn existing_receipt(
    db: &rusqlite::Connection,
    id: &str,
    dedup: Option<&str>,
) -> Result<Option<SendReceipt>, StoreError> {
    let existing: Option<String> = db
        .query_row(
            "SELECT record_json FROM integration_receipts WHERE id = ?1 OR dedup_key = ?2 LIMIT 1",
            params![id, dedup],
            |row| row.get(0),
        )
        .optional()?;
    existing.as_deref().map(super::decode_json).transpose()
}

fn insert_receipt(
    db: &rusqlite::Connection,
    receipt: &SendReceipt,
    dedup: Option<&str>,
) -> Result<(), StoreError> {
    db.execute(
        "INSERT INTO integration_receipts (id, connection_id, dedup_key, created_at_utc_ms, record_json)
         VALUES (?1, ?2, ?3, ?4, ?5)",
        params![receipt.id, receipt.connection_id, dedup, receipt.created_at_utc_ms,
            serde_json::to_string(receipt).map_err(|_| StoreError::Invalid)?],
    )?;
    Ok(())
}
