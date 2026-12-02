use super::{map_store_error, now_utc_ms};
use crate::meeting::people_types::{
    CompaniesListResult, MeetingPeopleContextResult, OpenLoopsInboxResult,
    OrganizationDetailResult, PeopleListResult, PeopleMutationResult, PersonContextResult,
    PersonDeleteRequest, PersonDetailResult, PersonId, PersonLinkRequest, PersonMergeRequest,
    PersonRenameRequest, PersonSplitRequest,
};
use crate::meeting::session::MeetingSessionManager;
use crate::meeting::store::PersonProfileEdit;
use crate::meeting::types::{MeetingCommandError, MeetingSessionId};
use crate::meeting::session::MEETING_EVENT_SCHEMA_VERSION;
use tauri::Emitter;

impl MeetingSessionManager {
    pub(in crate::meeting) fn emit_people_changed(
        &self,
        ids: &[PersonId],
        session_id: Option<MeetingSessionId>,
        revision: u64,
        work_choices_changed: bool,
    ) {
        if let Some(app) = self.app_handle() {
            let _ = app.emit(
                "meeting:artifact-changed",
                serde_json::json!({
                    "event_schema_version": MEETING_EVENT_SCHEMA_VERSION,
                    "session_id": session_id,
                    "revision": revision,
                    "person_ids": ids,
                    "work_choices_changed": work_choices_changed,
                }),
            );
        }
    }

    pub(crate) async fn person_profile_create(
        &self,
        display_name: String,
        edit: PersonProfileEdit,
    ) -> Result<PeopleMutationResult, MeetingCommandError> {
        let store = self.store().await?;
        let result = store
            .create_person_profile(display_name, edit, now_utc_ms())
            .map_err(map_store_error)?;
        if let Some(person) = &result.person {
            self.record_person_saved(store, None, person);
            self.emit_people_changed(&[person.id], None, result.revision, true);
        }
        Ok(result)
    }

    pub(crate) async fn person_profile_update(
        &self,
        person_id: PersonId,
        edit: PersonProfileEdit,
    ) -> Result<PeopleMutationResult, MeetingCommandError> {
        let store = self.store().await?;
        let before = Self::person_before(&store, person_id);
        let result = store
            .update_person_profile(person_id, edit, now_utc_ms())
            .map_err(map_store_error)?;
        if let Some(person) = &result.person {
            self.record_person_saved(store, before.as_ref(), person);
        }
        self.emit_people_changed(&[person_id], None, result.revision, true);
        Ok(result)
    }

    pub async fn people_list(&self) -> Result<PeopleListResult, MeetingCommandError> {
        self.store().await?.people_list().map_err(map_store_error)
    }

    pub async fn person_detail(
        &self,
        person_id: PersonId,
    ) -> Result<PersonDetailResult, MeetingCommandError> {
        self.store()
            .await?
            .person_detail(person_id)
            .map_err(map_store_error)
    }

    pub async fn organization_detail(
        &self,
        slug: String,
    ) -> Result<OrganizationDetailResult, MeetingCommandError> {
        self.store()
            .await?
            .organization_detail(&slug)
            .map_err(map_store_error)
    }

    pub async fn companies_list(&self) -> Result<CompaniesListResult, MeetingCommandError> {
        self.store()
            .await?
            .companies_list()
            .map_err(map_store_error)
    }

    pub async fn person_context(
        &self,
        person_ids: Vec<PersonId>,
    ) -> Result<PersonContextResult, MeetingCommandError> {
        self.store()
            .await?
            .person_context(&person_ids)
            .map_err(map_store_error)
    }
    pub async fn meeting_people_context(
        &self,
        session_id: MeetingSessionId,
    ) -> Result<MeetingPeopleContextResult, MeetingCommandError> {
        self.store()
            .await?
            .meeting_people_context(session_id)
            .map_err(map_store_error)
    }

    pub async fn person_rename(
        &self,
        request: PersonRenameRequest,
    ) -> Result<PeopleMutationResult, MeetingCommandError> {
        let store = self.store().await?;
        let was = Self::person_before(&store, request.person_id);
        let result = store
            .rename_person(
                request.person_id,
                request.display_name,
                request.expected_revision,
                now_utc_ms(),
            )
            .map_err(map_store_error)?;
        if let Some(person) = &result.person {
            self.record_person_saved(store, was.as_ref(), person);
        }
        self.emit_people_changed(&[request.person_id], None, result.revision, true);
        Ok(result)
    }

    pub async fn person_merge(
        &self,
        request: PersonMergeRequest,
    ) -> Result<PeopleMutationResult, MeetingCommandError> {
        let store = self.store().await?;
        let was = Self::person_before(&store, request.target_person_id);
        let before = store
            .transcript_correction_people_snapshot(&[
                request.source_person_id,
                request.target_person_id,
            ])
            .map_err(map_store_error)?;
        let result = store
            .merge_persons_with_voice_resolution(
                request.source_person_id,
                request.target_person_id,
                request.expected_revision,
                request.voice_profile_resolution,
                now_utc_ms(),
            )
            .map_err(map_store_error)?;
        self.emit_transcript_correction_changes(
            store
                .transcript_correction_projection_changes(before)
                .map_err(map_store_error)?,
        );
        if let Some(person) = &result.person {
            self.record_person_saved(store, was.as_ref(), person);
        }
        self.emit_people_changed(&[request.source_person_id, request.target_person_id], None, result.revision, true);
        Ok(result)
    }
    pub async fn person_split(
        &self,
        request: PersonSplitRequest,
    ) -> Result<PeopleMutationResult, MeetingCommandError> {
        let store = self.store().await?;
        let before = store
            .transcript_correction_people_snapshot(&[request.source_person_id])
            .map_err(map_store_error)?;
        let source = request.source_person_id;
        let result = store
            .split_person(request, now_utc_ms())
            .map_err(map_store_error)?;
        self.emit_transcript_correction_changes(
            store
                .transcript_correction_projection_changes(before)
                .map_err(map_store_error)?,
        );
        let ids = result.person.as_ref().map_or_else(|| vec![source], |person| vec![source, person.id]);
        self.emit_people_changed(&ids, None, result.revision, true);
        Ok(result)
    }

    pub async fn person_delete(
        &self,
        request: PersonDeleteRequest,
    ) -> Result<PeopleMutationResult, MeetingCommandError> {
        let store = self.store().await?;
        let before = store
            .transcript_correction_people_snapshot(&[request.person_id])
            .map_err(map_store_error)?;
        let result = store
            .delete_person(request.person_id, request.expected_revision)
            .map_err(map_store_error)?;
        self.emit_transcript_correction_changes(
            store
                .transcript_correction_projection_changes(before)
                .map_err(map_store_error)?,
        );
        self.emit_people_changed(&[request.person_id], None, result.revision, true);
        Ok(result)
    }

    pub async fn link_confirm(
        &self,
        request: PersonLinkRequest,
    ) -> Result<PeopleMutationResult, MeetingCommandError> {
        self.mutate_link(request, LinkMutation::Confirm).await
    }

    pub async fn link_remove(
        &self,
        request: PersonLinkRequest,
    ) -> Result<PeopleMutationResult, MeetingCommandError> {
        self.mutate_link(request, LinkMutation::Remove).await
    }

    pub async fn link_add_manual(
        &self,
        request: PersonLinkRequest,
    ) -> Result<PeopleMutationResult, MeetingCommandError> {
        self.mutate_link(request, LinkMutation::AddManual).await
    }

    async fn mutate_link(
        &self,
        request: PersonLinkRequest,
        mutation: LinkMutation,
    ) -> Result<PeopleMutationResult, MeetingCommandError> {
        let store = self.store().await?;
        let result = match mutation {
            LinkMutation::Confirm => store.confirm_person_link(
                request.meeting_id,
                request.person_id,
                request.expected_revision,
            ),
            LinkMutation::Remove => store.remove_person_link(
                request.meeting_id,
                request.person_id,
                request.expected_revision,
            ),
            LinkMutation::AddManual => store.add_manual_person_link(
                request.meeting_id,
                request.person_id,
                request.expected_revision,
                now_utc_ms(),
            ),
        }
        .map_err(map_store_error)?;
        self.emit_people_changed(&[request.person_id], Some(request.meeting_id), result.revision, false);
        Ok(result)
    }

    pub async fn open_loops_inbox(
        &self,
        limit: Option<usize>,
    ) -> Result<OpenLoopsInboxResult, MeetingCommandError> {
        self.store()
            .await?
            .open_loops_inbox(limit.unwrap_or(5).min(100))
            .map_err(map_store_error)
    }
}

#[derive(Clone, Copy)]
enum LinkMutation {
    Confirm,
    Remove,
    AddManual,
}
