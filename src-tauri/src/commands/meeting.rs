use crate::analytics::DashboardTrendRequest;
use crate::managers::history::HistoryManager;
use crate::meeting::analytics::{
    KeywordTracker, MeetingActionItemState, MeetingAnalyticsSnapshot, MeetingCatchUp,
    MeetingLiveHelp, MeetingLiveHelpKind, MeetingProvisionalCursor, MeetingProvisionalTranscript,
    MeetingUserNotes,
};
use crate::meeting::call_silence::MeetingCallSilence;
use crate::meeting::clock::host_monotonic_now_ns;
use crate::meeting::detection::calendar::CalendarAccess;
use crate::meeting::detection::DetectionRuntime;
use crate::meeting::local_generator::{MeetingLocalEngineStatus, MeetingTextEngineChoice};
use crate::meeting::lone_tail::{self, MeetingRecordingTail};
use crate::meeting::note_edits::{NoteEditApply, NoteEditPreview, NoteEditRequest};
use crate::meeting::series_types::{
    MeetingSeriesAlwaysRecordSetRequest, MeetingSeriesDigestSetRequest,
    MeetingSeriesMutationResult, MeetingSeriesPreferences, MeetingSeriesRemoteOptOutSetRequest,
    MeetingSeriesRemoteRoster, MeetingSeriesTemplateSetRequest,
};
use crate::meeting::session::{
    map_store_error, ImportRecordingRequest, MeetingActionItemDoneRequest,
    MeetingConsentPanelSessionState, MeetingConsentPanelStartRequest, MeetingMutationRequest,
    MeetingMutationResult, MeetingNoteCreateRequest, MeetingNoteDeleteRequest,
    MeetingNoteUpdateRequest, MeetingPreflightCreateRequest, MeetingPreflightRefreshRequest,
    MeetingRemovalResult, MeetingSegmentEditRequest, MeetingSegmentsRemovedRequest,
    MeetingSessionManager, MeetingSpeakerMergeRequest, MeetingSpeakerRenameRequest,
    MeetingStartRequest, MeetingStopCause, MeetingStopSurface, MeetingTitleSetRequest,
    MeetingUserNotesSaveRequest,
};
use crate::meeting::store::today::{
    HomeToday, TodayCount, TodayMeetings, TodayPerson, TodayStoreCounts,
};
use crate::meeting::suggestions::MeetingSuggestion;
use crate::meeting::types::*;
use crate::meeting::upcoming_types::MeetingUpcomingRow;
use std::path::PathBuf;
use std::sync::Arc;
use tauri::State;

#[tauri::command]
#[specta::specta]
pub fn meeting_suggestions_list(
    manager: State<'_, Arc<MeetingSessionManager>>,
) -> Vec<MeetingSuggestion> {
    manager.suggestions_list(host_monotonic_now_ns())
}

/// Home's Today strip in one round trip: today's meetings, what is still
/// processing, speakers nobody named, promises no project holds, and what the
/// user owes. Each count answers on its own, and one whose source cannot be
/// read says so rather than reading as zero. Today's meetings are absent
/// when no calendar is connected, since there is nothing to count them from.
#[tauri::command]
#[specta::specta]
pub async fn home_today(
    manager: State<'_, Arc<MeetingSessionManager>>,
    detection: State<'_, Arc<DetectionRuntime>>,
    history: State<'_, Arc<HistoryManager>>,
) -> Result<HomeToday, MeetingCommandError> {
    let meetings =
        match crate::commands::upcoming::meeting_upcoming_events(manager.clone(), detection, 0)
            .await
        {
            Ok(events) if events.access == CalendarAccess::Authorized => {
                Some(TodayCount::Available {
                    value: today_meetings(&events.rows),
                })
            }
            Ok(events) => {
                log::info!("home_today: calendar access is {:?}", events.access);
                None
            }
            Err(error) => Some(TodayCount::read("meetings", Err(error))),
        };
    let untracked = TodayCount::read(
        "untracked",
        crate::planning::untracked::tally(&history, &manager, &|_| false).await,
    );
    let counts = match manager.store().await {
        Ok(store) => store.today_counts(
            chrono::Local::now().date_naive(),
            manager.user_name().as_deref(),
            &|_| false,
        ),
        Err(error) => {
            log::warn!("home_today: meeting store unavailable: {error:?}");
            TodayStoreCounts::UNAVAILABLE
        }
    };
    Ok(HomeToday {
        meetings,
        processing: counts.processing,
        unknown_speakers: counts.unknown_speakers,
        untracked,
        owed: counts.owed,
    })
}

/// How many events today holds, and the first four distinct confirmed people
/// in them other than the user.
pub(crate) fn today_meetings(rows: &[MeetingUpcomingRow]) -> TodayMeetings {
    let mut people: Vec<TodayPerson> = Vec::new();
    for attendee in rows.iter().flat_map(|row| &row.attendees) {
        let Some(person_id) = attendee.person_id.filter(|_| !attendee.is_self) else {
            continue;
        };
        if people.len() < 4 && people.iter().all(|person| person.person_id != person_id) {
            people.push(TodayPerson {
                person_id,
                name: attendee.name.clone(),
            });
        }
    }
    TodayMeetings {
        count: u32::try_from(rows.len()).unwrap_or(u32::MAX),
        people,
    }
}

/// A start that names a calendar occurrence carries the occurrence in. The
/// event detection is looking at answers first; any other row of the week
/// ahead is read back from the calendar, which blocks like every EventKit
/// read and so runs off the async workers. A start made by hand that names
/// none carries the calendar around it: the one meeting under way, or the
/// events near enough to offer as maybes.
#[tauri::command]
#[specta::specta]
pub async fn meeting_preflight_create(
    manager: State<'_, Arc<MeetingSessionManager>>,
    detection: State<'_, Arc<DetectionRuntime>>,
    request: MeetingPreflightCreateRequest,
) -> Result<MeetingMutationResult, MeetingCommandError> {
    if request.origin == MeetingOrigin::Manual && request.calendar_event_key.is_none() {
        let detection = Arc::clone(&detection);
        let calendar = tauri::async_runtime::spawn_blocking(move || detection.calendar_at_start())
            .await
            .unwrap_or_default();
        return manager.create_manual_preflight(request, calendar).await;
    }
    let calendar_event = match request.calendar_event_key.as_deref() {
        None => None,
        Some(event_key) => {
            let event = match detection.calendar_event_for_start(event_key) {
                Some(event) => Some(event),
                None => {
                    let detection = Arc::clone(&detection);
                    let event_key = event_key.to_string();
                    tauri::async_runtime::spawn_blocking(move || {
                        detection.calendar_event_by_key(&event_key)
                    })
                    .await
                    .unwrap_or_default()
                }
            };
            Some(event.ok_or(MeetingCommandError::InvalidRequest)?)
        }
    };
    manager
        .create_preflight_with_calendar(request, calendar_event)
        .await
}

#[tauri::command]
#[specta::specta]
pub async fn meeting_preflight_refresh(
    manager: State<'_, Arc<MeetingSessionManager>>,
    request: MeetingPreflightRefreshRequest,
) -> Result<MeetingMutationResult, MeetingCommandError> {
    manager.refresh_preflight(request).await
}

#[tauri::command]
#[specta::specta]
pub async fn meeting_preflight_cancel(
    manager: State<'_, Arc<MeetingSessionManager>>,
    request: MeetingMutationRequest,
) -> Result<OperationReceipt, MeetingCommandError> {
    manager.cancel_preflight(request).await
}

#[tauri::command]
#[specta::specta]
pub async fn meeting_start(
    manager: State<'_, Arc<MeetingSessionManager>>,
    detection: State<'_, Arc<DetectionRuntime>>,
    request: MeetingStartRequest,
) -> Result<MeetingMutationResult, MeetingCommandError> {
    let composer_app = detection
        .gate_app(request.session_id)
        .unwrap_or_else(crate::meeting::session::frontmost_composer_app);
    let result = manager.start(request, composer_app).await;
    if let Ok(started) = &result {
        if started.snapshot.phase == MeetingPhase::CapturingRecording {
            // The active capture already suppresses new detection offers. A
            // hand-started capture owns no detection panel or ritual to retract.
            detection.track_started_by_operator(&started.snapshot);
        }
    }
    result
}

#[tauri::command]
#[specta::specta]
pub async fn meeting_consent_panel_start(
    manager: State<'_, Arc<MeetingSessionManager>>,
    detection: State<'_, Arc<DetectionRuntime>>,
    request: MeetingConsentPanelStartRequest,
) -> Result<MeetingMutationResult, MeetingCommandError> {
    let context = detection
        .take_for_panel_start(&request.prompt_id)
        .ok_or(MeetingCommandError::ConsentStale)?;
    let series_consent = request
        .always_record_series
        .then(|| request.consent.clone());
    let preflight = manager
        .create_consent_panel_preflight(&context, &request)
        .await?;
    let result = manager
        .start_from_consent_panel(&context, &preflight, request)
        .await;
    match &result {
        Ok(started) if started.snapshot.phase == MeetingPhase::CapturingRecording => {
            if let Some(consent) = series_consent {
                if let Err(error) = manager.grant_panel_series_consent(&context, &consent).await {
                    log::warn!(
                        "Meeting started, but standing-series consent was not saved: {error:?}"
                    );
                }
            }
            detection.track_started(&context, &started.snapshot);
            manager
                .record_prompt_recorded(context.prompt_id, started.snapshot.session_id)
                .await;
        }
        _ => {
            detection
                .track_gate_if_shown(
                    preflight.session_id,
                    context.trigger.clone(),
                    context.event_end_utc_ms,
                )
                .await;
        }
    }
    result
}

#[tauri::command]
#[specta::specta]
pub async fn meeting_consent_panel_active_state(
    manager: State<'_, Arc<MeetingSessionManager>>,
) -> Result<Option<MeetingConsentPanelSessionState>, MeetingCommandError> {
    manager.consent_panel_active_state().await
}

#[tauri::command]
#[specta::specta]
pub async fn meeting_consent_panel_forget_series(
    manager: State<'_, Arc<MeetingSessionManager>>,
    session_id: MeetingSessionId,
) -> Result<bool, MeetingCommandError> {
    manager.forget_active_series(session_id).await
}

/// Re-sizes the recording window for the disclosure note the card is about to
/// draw, or drops it again.
///
/// The panel's window is sized before the webview paints, and a refused
/// disclosure arrives after the capture started: the announcement is attempted
/// from the panel itself. So the card, which is the only place that knows the
/// row is on screen, asks for the height it needs.
#[tauri::command]
#[specta::specta]
pub fn meeting_consent_panel_fit_disclosure(app: tauri::AppHandle, note: bool) {
    crate::meeting::consent_panel::show(
        &app,
        crate::meeting::consent_panel::ConsentPanelLayout::Recording {
            disclosure_note: note,
        },
    );
}

/// The meetings a person deleted and can still get back, newest first.
#[tauri::command]
#[specta::specta]
pub async fn meeting_trash_list(
    manager: State<'_, Arc<MeetingSessionManager>>,
) -> Result<Vec<MeetingTrashEntry>, MeetingCommandError> {
    manager.trash_list().await
}

/// Undo one deletion, by the deletion's own job id.
#[tauri::command]
#[specta::specta]
pub async fn meeting_trash_restore(
    manager: State<'_, Arc<MeetingSessionManager>>,
    job_id: MeetingDeletionJobId,
) -> Result<MeetingSessionSnapshot, MeetingCommandError> {
    manager.trash_restore(job_id).await
}

/// Delete one trashed meeting for good, before its thirty days are up.
#[tauri::command]
#[specta::specta]
pub async fn meeting_trash_delete_forever(
    manager: State<'_, Arc<MeetingSessionManager>>,
    job_id: MeetingDeletionJobId,
) -> Result<(), MeetingCommandError> {
    manager.trash_delete_forever(job_id).await
}

/// Every folder, by name, with the fence its changes carry.
#[tauri::command]
#[specta::specta]
pub async fn meeting_folder_list(
    manager: State<'_, Arc<MeetingSessionManager>>,
) -> Result<crate::meeting::folder_types::MeetingFolderList, MeetingCommandError> {
    manager.folder_list().await
}

#[tauri::command]
#[specta::specta]
pub async fn meeting_folder_create(
    manager: State<'_, Arc<MeetingSessionManager>>,
    request: crate::meeting::folder_types::MeetingFolderCreateRequest,
) -> Result<crate::meeting::folder_types::MeetingFolderMutationResult, MeetingCommandError> {
    manager.folder_create(request).await
}

#[tauri::command]
#[specta::specta]
pub async fn meeting_folder_rename(
    manager: State<'_, Arc<MeetingSessionManager>>,
    request: crate::meeting::folder_types::MeetingFolderRenameRequest,
) -> Result<crate::meeting::folder_types::MeetingFolderMutationResult, MeetingCommandError> {
    manager.folder_rename(request).await
}

/// Delete one folder. The meetings in it stay.
#[tauri::command]
#[specta::specta]
pub async fn meeting_folder_delete(
    manager: State<'_, Arc<MeetingSessionManager>>,
    request: crate::meeting::folder_types::MeetingFolderDeleteRequest,
) -> Result<crate::meeting::folder_types::MeetingFolderMutationResult, MeetingCommandError> {
    manager.folder_delete(request).await
}

#[tauri::command]
#[specta::specta]
pub async fn meeting_folder_add_meeting(
    manager: State<'_, Arc<MeetingSessionManager>>,
    request: crate::meeting::folder_types::MeetingFolderMembershipRequest,
) -> Result<crate::meeting::folder_types::MeetingFolderMutationResult, MeetingCommandError> {
    manager.folder_add_meeting(request).await
}

#[tauri::command]
#[specta::specta]
pub async fn meeting_folder_remove_meeting(
    manager: State<'_, Arc<MeetingSessionManager>>,
    request: crate::meeting::folder_types::MeetingFolderMembershipRequest,
) -> Result<crate::meeting::folder_types::MeetingFolderMutationResult, MeetingCommandError> {
    manager.folder_remove_meeting(request).await
}

#[tauri::command]
#[specta::specta]
pub async fn meeting_folder_set_defaults(
    manager: State<'_, Arc<MeetingSessionManager>>,
    request: crate::meeting::folder_types::MeetingFolderDefaultsSetRequest,
) -> Result<crate::meeting::folder_types::MeetingFolderMutationResult, MeetingCommandError> {
    manager.folder_set_defaults(request).await
}

/// The folders one meeting is filed in, in folder-name order.
#[tauri::command]
#[specta::specta]
pub async fn meeting_folders_for_session(
    manager: State<'_, Arc<MeetingSessionManager>>,
    session_id: MeetingSessionId,
) -> Result<Vec<MeetingFolderId>, MeetingCommandError> {
    manager.folders_for_session(session_id).await
}

/// A possible filing destination, without changing any folder.
#[tauri::command]
#[specta::specta]
pub async fn meeting_folder_suggestion(
    manager: State<'_, Arc<MeetingSessionManager>>,
    session_id: MeetingSessionId,
) -> Result<Option<crate::meeting::folder_types::MeetingFolderSuggestion>, MeetingCommandError> {
    manager.folder_suggestion(session_id).await
}

#[tauri::command]
#[specta::specta]
pub async fn meeting_pause(
    manager: State<'_, Arc<MeetingSessionManager>>,
    request: MeetingMutationRequest,
) -> Result<MeetingMutationResult, MeetingCommandError> {
    manager.pause(request).await
}

#[tauri::command]
#[specta::specta]
pub async fn meeting_resume(
    manager: State<'_, Arc<MeetingSessionManager>>,
    request: MeetingMutationRequest,
) -> Result<MeetingMutationResult, MeetingCommandError> {
    manager.resume(request).await
}

/// Stop a capture from one of the app's own windows.
///
/// The surface is the caller's to name because a stop is the one command two
/// unrelated windows issue, and a receipt that says only "an operator press"
/// cannot tell them apart afterwards.
#[tauri::command]
#[specta::specta]
pub async fn meeting_stop(
    manager: State<'_, Arc<MeetingSessionManager>>,
    detection: State<'_, Arc<DetectionRuntime>>,
    request: MeetingMutationRequest,
    surface: MeetingStopSurface,
) -> Result<MeetingMutationResult, MeetingCommandError> {
    let session_id = request.session_id;
    let result = manager
        .stop(request, MeetingStopCause::Operator(surface))
        .await;
    // An `Ok` carries a receipt, and a rejected receipt is a stop that did
    // not happen: a stale revision, a duplicate. Detection keeps tracking
    // the session until the stop is the one that committed.
    if result
        .as_ref()
        .is_ok_and(|result| result.receipt.result == OperationResult::Committed)
    {
        detection.track_ended(session_id);
    }
    result
}

/// Seals the active live recording (handing it to post-meeting processing) and
/// immediately starts a fresh recording session with the same capture sources
/// and destination — ideal for back-to-back calls or staying in the same room.
#[tauri::command]
#[specta::specta]
pub async fn meeting_split_recording(
    manager: State<'_, Arc<MeetingSessionManager>>,
    detection: State<'_, Arc<DetectionRuntime>>,
    request: MeetingMutationRequest,
    new_title: Option<String>,
) -> Result<MeetingMutationResult, MeetingCommandError> {
    let old_session_id = request.session_id;
    let store = manager.store().await?;
    let prev = store
        .session_snapshot(old_session_id)
        .map_err(|_| MeetingCommandError::StorageUnavailable)?;

    let stopped = manager
        .stop(
            request,
            MeetingStopCause::Operator(MeetingStopSurface::MeetingLive),
        )
        .await?;
    if stopped.receipt.result != OperationResult::Committed {
        return Ok(stopped);
    }
    detection.track_ended(old_session_id);

    let has_sys = prev
        .sources
        .iter()
        .any(|s| s.source_kind == SourceKind::SystemAudio);
    let mut requested = vec![SourceKind::Microphone];
    if has_sys {
        requested.push(SourceKind::SystemAudio);
    }
    let next_title = new_title
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| {
            let base = prev.title.trim();
            if base.is_empty() {
                "Meeting (part 2)".to_string()
            } else {
                format!("{base} (cont.)")
            }
        });
    let preflight_req = MeetingPreflightCreateRequest {
        operation_id: MeetingOperationId::new(),
        expected_revision: 0,
        title: next_title,
        origin: MeetingOrigin::Manual,
        suggestion_id: None,
        calendar_event_key: None,
        requested_sources: requested,
        required_sources: vec![SourceKind::Microphone],
        accepted_known_missing_sources: Vec::new(),
        degraded_start_policy: DegradedStartPolicy::ContinueAndMarkPartial,
        destination: ProcessingDestination::Local,
        remote_acknowledgement: None,
        microphone_device_uid: None,
        frozen_system_audio_application_bundle_ids: Vec::new(),
    };
    let created = manager
        .create_manual_preflight(preflight_req, Default::default())
        .await?;
    let consent = crate::meeting::session::MeetingConsentInput {
        policy_version: 1,
        microphone_acknowledged: true,
        system_audio_acknowledged: has_sys,
        known_missing_sources_acknowledged: Vec::new(),
        degraded_start_policy: DegradedStartPolicy::ContinueAndMarkPartial,
        destination: ProcessingDestination::Local,
        remote_acknowledgement: None,
    };
    let start_req = MeetingStartRequest {
        operation_id: MeetingOperationId::new(),
        session_id: created.snapshot.session_id,
        expected_revision: created.snapshot.revision,
        consent,
    };
    let composer_app = crate::meeting::session::frontmost_composer_app();
    manager.start(start_req, composer_app).await
}

#[tauri::command]
#[specta::specta]
pub async fn meeting_discard(
    manager: State<'_, Arc<MeetingSessionManager>>,
    detection: State<'_, Arc<DetectionRuntime>>,
    request: MeetingMutationRequest,
) -> Result<MeetingRemovalResult, MeetingCommandError> {
    let session_id = request.session_id;
    let result = manager.discard(request).await;
    if result.as_ref().is_ok_and(|removed| removed.removed) {
        detection.track_ended(session_id);
    }
    result
}

/// Bring a recording in as a meeting. Returns the session, already in
/// `Processing`: the frontend shows it and watches `meeting:session-changed`,
/// exactly as it does after a stop.
#[tauri::command]
#[specta::specta]
pub async fn meeting_import_recording(
    manager: State<'_, Arc<MeetingSessionManager>>,
    request: ImportRecordingRequest,
) -> Result<MeetingSessionSnapshot, MeetingCommandError> {
    manager.import_recording(request).await
}

/// Bring another note-taker's transcript export in as a meeting.
#[tauri::command]
#[specta::specta]
pub async fn meeting_import_transcript(
    manager: State<'_, Arc<MeetingSessionManager>>,
    path: PathBuf,
) -> Result<MeetingSessionSnapshot, MeetingCommandError> {
    manager.import_transcript(path).await
}

/// Bring every meeting in another app's export in, skipping the ones an
/// earlier import of it already brought.
#[tauri::command]
#[specta::specta]
pub async fn meeting_import_from_app(
    manager: State<'_, Arc<MeetingSessionManager>>,
    source: crate::meeting::import_formats::MeetingApp,
    path: PathBuf,
) -> Result<crate::meeting::import_formats::MeetingAppImportResult, MeetingCommandError> {
    manager.import_from_app(source, path).await
}

#[tauri::command]
#[specta::specta]
pub async fn meeting_recovery_list(
    manager: State<'_, Arc<MeetingSessionManager>>,
) -> Result<Vec<MeetingHistorySummary>, MeetingCommandError> {
    manager.recovery_list().await
}

#[tauri::command]
#[specta::specta]
pub async fn meeting_recovery_finalize(
    manager: State<'_, Arc<MeetingSessionManager>>,
    request: MeetingMutationRequest,
) -> Result<MeetingMutationResult, MeetingCommandError> {
    manager.recovery_finalize(request).await
}

/// One page of retained meetings. `filter` is optional and every field inside
/// it defaults to "no constraint", so a caller that sends nothing still gets
/// the whole list newest-first.
#[tauri::command]
#[specta::specta]
pub async fn meeting_list(
    manager: State<'_, Arc<MeetingSessionManager>>,
    cursor_utc_ms: Option<i64>,
    limit: Option<usize>,
    filter: Option<MeetingListFilter>,
) -> Result<PaginatedMeetings, MeetingCommandError> {
    manager
        .list(
            cursor_utc_ms,
            limit.unwrap_or(50),
            filter.unwrap_or_default(),
        )
        .await
}

/// Return a tagged meeting trend. An unavailable result is a normal storage
/// state and must not be presented as a zero-valued range.
#[tauri::command]
#[specta::specta]
pub async fn meeting_trend(
    manager: State<'_, Arc<MeetingSessionManager>>,
    request: DashboardTrendRequest,
) -> Result<MeetingTrendProjection, ()> {
    Ok(manager.trend_projection(request).await)
}

#[tauri::command]
#[specta::specta]
pub async fn meeting_get(
    manager: State<'_, Arc<MeetingSessionManager>>,
    session_id: MeetingSessionId,
) -> Result<MeetingReviewSnapshot, MeetingCommandError> {
    manager.get(session_id).await
}

#[tauri::command]
#[specta::specta]
pub async fn meeting_search(
    manager: State<'_, Arc<MeetingSessionManager>>,
    request: MeetingSearchRequest,
) -> Result<MeetingSearchResult, MeetingCommandError> {
    manager.search(request).await
}

/// The spoken lines a palette query matches, for hearing them again. A query
/// under two letters matches nothing.
#[tauri::command]
#[specta::specta]
pub async fn meeting_said_search(
    manager: State<'_, Arc<MeetingSessionManager>>,
    query: String,
    limit: Option<usize>,
) -> Result<Vec<SaidMoment>, MeetingCommandError> {
    let store = manager.store().await?;
    let user_name = manager.user_name();
    tauri::async_runtime::spawn_blocking(move || {
        store.said_search(&query, limit.unwrap_or(4), user_name.as_deref())
    })
    .await
    .map_err(|_| MeetingCommandError::StorageUnavailable)?
    .map_err(map_store_error)
}

#[tauri::command]
#[specta::specta]
pub async fn meeting_title_set(
    manager: State<'_, Arc<MeetingSessionManager>>,
    request: MeetingTitleSetRequest,
) -> Result<MeetingMutationResult, MeetingCommandError> {
    manager.title_set(request).await
}

#[tauri::command]
#[specta::specta]
pub async fn meeting_speaker_rename(
    manager: State<'_, Arc<MeetingSessionManager>>,
    request: MeetingSpeakerRenameRequest,
) -> Result<MeetingMutationResult, MeetingCommandError> {
    manager.speaker_rename(request).await
}

#[tauri::command]
#[specta::specta]
pub async fn meeting_speaker_merge(
    manager: State<'_, Arc<MeetingSessionManager>>,
    request: MeetingSpeakerMergeRequest,
) -> Result<MeetingMutationResult, MeetingCommandError> {
    manager.speaker_merge(request).await
}

#[tauri::command]
#[specta::specta]
pub async fn meeting_segment_edit(
    manager: State<'_, Arc<MeetingSessionManager>>,
    request: MeetingSegmentEditRequest,
) -> Result<MeetingMutationResult, MeetingCommandError> {
    manager.segment_edit(request).await
}

#[tauri::command]
#[specta::specta]
pub async fn meeting_segments_set_removed(
    manager: State<'_, Arc<MeetingSessionManager>>,
    request: MeetingSegmentsRemovedRequest,
) -> Result<MeetingMutationResult, MeetingCommandError> {
    manager.segments_set_removed(request).await
}

#[tauri::command]
#[specta::specta]
pub async fn meeting_recording_tail(
    manager: State<'_, Arc<MeetingSessionManager>>,
    session_id: MeetingSessionId,
) -> Result<Option<MeetingRecordingTail>, MeetingCommandError> {
    let snapshot = manager
        .store()
        .await?
        .review_snapshot(session_id)
        .map_err(map_store_error)?;
    Ok(lone_tail::recording_tail(&snapshot))
}

#[tauri::command]
#[specta::specta]
pub async fn meeting_note_create(
    manager: State<'_, Arc<MeetingSessionManager>>,
    request: MeetingNoteCreateRequest,
) -> Result<MeetingMutationResult, MeetingCommandError> {
    manager.note_create(request).await
}

#[tauri::command]
#[specta::specta]
pub async fn meeting_note_update(
    manager: State<'_, Arc<MeetingSessionManager>>,
    request: MeetingNoteUpdateRequest,
) -> Result<MeetingMutationResult, MeetingCommandError> {
    manager.note_update(request).await
}

#[tauri::command]
#[specta::specta]
pub async fn meeting_note_delete(
    manager: State<'_, Arc<MeetingSessionManager>>,
    request: MeetingNoteDeleteRequest,
) -> Result<MeetingMutationResult, MeetingCommandError> {
    manager.note_delete(request).await
}

#[tauri::command]
#[specta::specta]
pub async fn meeting_artifacts_regenerate(
    manager: State<'_, Arc<MeetingSessionManager>>,
    request: MeetingMutationRequest,
) -> Result<MeetingMutationResult, MeetingCommandError> {
    manager.artifacts_regenerate(request).await
}

#[tauri::command]
#[specta::specta]
pub async fn meeting_note_edit_preview(
    manager: State<'_, Arc<MeetingSessionManager>>,
    request: NoteEditRequest,
) -> Result<NoteEditPreview, MeetingCommandError> {
    manager.preview_note_edit(request).await
}

#[tauri::command]
#[specta::specta]
pub async fn meeting_note_edit_apply(
    manager: State<'_, Arc<MeetingSessionManager>>,
    request: NoteEditApply,
) -> Result<(), MeetingCommandError> {
    manager.apply_note_edit(request).await
}

#[tauri::command]
#[specta::specta]
pub async fn meeting_question_forget(
    manager: State<'_, Arc<MeetingSessionManager>>,
    request: MeetingMutationRequest,
    question_id: MeetingQuestionId,
) -> Result<MeetingMutationResult, MeetingCommandError> {
    manager.question_forget(request, question_id).await
}

#[tauri::command]
#[specta::specta]
pub async fn meeting_export(
    manager: State<'_, Arc<MeetingSessionManager>>,
    request: MeetingExportRequest,
) -> Result<MeetingExportResult, MeetingCommandError> {
    manager.export(request).await
}

/// One spreadsheet containing every retained meeting, independent of the
/// window's filters. The native shell chooses the destination file.
#[tauri::command]
#[specta::specta]
pub async fn meeting_export_all_csv(
    manager: State<'_, Arc<MeetingSessionManager>>,
) -> Result<String, MeetingCommandError> {
    manager.export_all_csv().await
}

/// Write the meeting's where-did-we-land ledger to a single self-contained
/// HTML file and answer with the path it was written to.
#[tauri::command]
#[specta::specta]
pub async fn produce_ledger_html(
    manager: State<'_, Arc<MeetingSessionManager>>,
    session_id: MeetingSessionId,
) -> Result<String, MeetingCommandError> {
    manager.produce_ledger_html(session_id).await
}

#[tauri::command]
#[specta::specta]
pub async fn meeting_delete(
    manager: State<'_, Arc<MeetingSessionManager>>,
    request: MeetingMutationRequest,
) -> Result<MeetingRemovalResult, MeetingCommandError> {
    manager.delete(request).await
}

#[tauri::command]
#[specta::specta]
pub async fn meeting_retention_get(
    manager: State<'_, Arc<MeetingSessionManager>>,
) -> Result<MeetingRetentionSnapshot, MeetingCommandError> {
    manager.retention_get().await
}

#[tauri::command]
#[specta::specta]
pub async fn meeting_retention_set(
    manager: State<'_, Arc<MeetingSessionManager>>,
    request: MeetingRetentionSetRequest,
) -> Result<MeetingRetentionMutationResult, MeetingCommandError> {
    manager.retention_set(request).await
}

#[tauri::command]
#[specta::specta]
pub async fn meeting_transcript_retention_get(
    manager: State<'_, Arc<MeetingSessionManager>>,
) -> Result<MeetingPartRetentionSnapshot, MeetingCommandError> {
    manager.transcript_retention_get().await
}

#[tauri::command]
#[specta::specta]
pub async fn meeting_transcript_retention_set(
    manager: State<'_, Arc<MeetingSessionManager>>,
    request: MeetingRetentionSetRequest,
) -> Result<MeetingPartRetentionMutationResult, MeetingCommandError> {
    manager.transcript_retention_set(request).await
}

#[tauri::command]
#[specta::specta]
pub async fn meeting_audio_retention_get(
    manager: State<'_, Arc<MeetingSessionManager>>,
) -> Result<MeetingPartRetentionSnapshot, MeetingCommandError> {
    manager.audio_retention_get().await
}

#[tauri::command]
#[specta::specta]
pub async fn meeting_audio_retention_set(
    manager: State<'_, Arc<MeetingSessionManager>>,
    request: MeetingRetentionSetRequest,
) -> Result<MeetingPartRetentionMutationResult, MeetingCommandError> {
    manager.audio_retention_set(request).await
}

#[tauri::command]
#[specta::specta]
pub async fn meeting_remote_cancel(
    manager: State<'_, Arc<MeetingSessionManager>>,
    request: MeetingMutationRequest,
) -> Result<(), MeetingCommandError> {
    manager.remote_cancel(request).await
}

#[tauri::command(async)]
#[specta::specta]
pub fn meeting_local_engine_status(
    manager: State<'_, Arc<MeetingSessionManager>>,
) -> MeetingLocalEngineStatus {
    manager.meeting_local_engine_status()
}

/// Where the next meeting's notes would be written, and when nowhere, the
/// engine on this Mac and what keeps it from answering.
#[tauri::command(async)]
#[specta::specta]
pub fn meeting_text_engine_for_next_meeting(
    manager: State<'_, Arc<MeetingSessionManager>>,
) -> MeetingTextEngineChoice {
    manager.text_engine_for_next_meeting()
}

/// Conversation metrics, tracker hits, action-item ticks and the user's notes
/// for one meeting. Metrics are derived from the transcript on every call, so
/// the answer always matches the transcript the caller can see.
#[tauri::command]
#[specta::specta]
pub async fn get_meeting_analytics(
    manager: State<'_, Arc<MeetingSessionManager>>,
    session_id: MeetingSessionId,
) -> Result<MeetingAnalyticsSnapshot, MeetingCommandError> {
    manager.analytics_get(session_id).await
}

#[tauri::command]
#[specta::specta]
pub fn list_keyword_trackers(app: tauri::AppHandle) -> Vec<KeywordTracker> {
    crate::settings::get_settings(&app).trackers_list
}

/// Replace the tracker list. Blank names and blank patterns are dropped here
/// rather than stored, so the scan never has to defend against them.
#[tauri::command]
#[specta::specta]
pub fn save_keyword_trackers(
    app: tauri::AppHandle,
    trackers: Vec<KeywordTracker>,
) -> Vec<KeywordTracker> {
    let cleaned: Vec<KeywordTracker> = trackers
        .into_iter()
        .filter_map(|tracker| {
            let name = tracker.name.trim().to_string();
            if name.is_empty() {
                return None;
            }
            let patterns: Vec<String> = tracker
                .patterns
                .into_iter()
                .map(|pattern| pattern.trim().to_string())
                .filter(|pattern| !pattern.is_empty())
                .collect();
            Some(KeywordTracker { name, patterns })
        })
        .collect();
    // Nothing in this command's shape can carry a store failure back to the
    // trackers screen. The list returned is what the running process reads,
    // which is true whether or not the disk took it.
    let _ = crate::settings::update_settings(&app, |settings| {
        settings.trackers_list = cleaned.clone();
    });
    cleaned
}

#[tauri::command]
#[specta::specta]
pub async fn set_action_item_done(
    manager: State<'_, Arc<MeetingSessionManager>>,
    request: MeetingActionItemDoneRequest,
) -> Result<Vec<MeetingActionItemState>, MeetingCommandError> {
    manager.action_item_done_set(request).await
}

#[tauri::command]
#[specta::specta]
pub async fn get_meeting_user_notes(
    manager: State<'_, Arc<MeetingSessionManager>>,
    session_id: MeetingSessionId,
) -> Result<MeetingUserNotes, MeetingCommandError> {
    manager.user_notes_get(session_id).await
}

#[tauri::command]
#[specta::specta]
pub async fn save_meeting_user_notes(
    manager: State<'_, Arc<MeetingSessionManager>>,
    request: MeetingUserNotesSaveRequest,
) -> Result<MeetingUserNotes, MeetingCommandError> {
    manager.user_notes_save(request).await
}

/// Recap the transcript captured so far in at most six bullets.
#[tauri::command]
#[specta::specta]
pub async fn meeting_catch_up(
    manager: State<'_, Arc<MeetingSessionManager>>,
    session_id: MeetingSessionId,
) -> Result<MeetingCatchUp, MeetingCommandError> {
    manager.catch_up(session_id).await
}

/// Help while a meeting records: what was said in the last few minutes,
/// questions to ask, something to say, or an answer to `question`, which goes
/// with `ask` and only with it. Provisional and never saved.
#[tauri::command]
#[specta::specta]
pub async fn meeting_live_help(
    manager: State<'_, Arc<MeetingSessionManager>>,
    session_id: MeetingSessionId,
    kind: MeetingLiveHelpKind,
    question: Option<String>,
) -> Result<MeetingLiveHelp, MeetingCommandError> {
    manager.live_help(session_id, kind, question).await
}

/// Replays new words from a running capture, or all words on first read or
/// resync. After capture the stored transcript remains the only reading.
#[tauri::command(async)]
#[specta::specta]
pub fn meeting_live_transcript(
    manager: State<'_, Arc<MeetingSessionManager>>,
    session_id: MeetingSessionId,
    after: Option<MeetingProvisionalCursor>,
) -> MeetingProvisionalTranscript {
    manager.provisional_transcript(session_id, after)
}

/// Past lines the running capture's last minute of words were already said
/// in, for the live screen's recall cards. `Unavailable` when the store could
/// not be read, never an empty list standing in for one.
#[tauri::command]
#[specta::specta]
pub async fn meeting_live_recall(
    manager: State<'_, Arc<MeetingSessionManager>>,
    session_id: MeetingSessionId,
) -> Result<MeetingLiveRecall, ()> {
    Ok(manager.live_recall(session_id).await)
}

/// Whether the running call's sound has gone while the person talks, for
/// the live screen and the recording strip. Never stops the recording.
#[tauri::command(async)]
#[specta::specta]
pub fn meeting_call_silence(
    manager: State<'_, Arc<MeetingSessionManager>>,
    session_id: MeetingSessionId,
) -> MeetingCallSilence {
    MeetingCallSilence {
        silent_ms: manager
            .call_silent_ns(session_id)
            .map(|silent| silent / 1_000_000),
    }
}

/// What one calendar series has decided — template, digest inclusion, and
/// whether it records itself — by key. The pre-meeting card and D28's Upcoming
/// rows read it this way, because a calendar event carries its series key and
/// no session exists yet.
#[tauri::command]
#[specta::specta]
pub async fn meeting_series_template_get(
    manager: State<'_, Arc<MeetingSessionManager>>,
    series_key: String,
) -> Result<MeetingSeriesPreferences, MeetingCommandError> {
    manager.series_preferences(series_key).await
}

/// The same record reached from a meeting. A `series_key` of `null` in the
/// answer means this meeting belongs to no series, which is what the review
/// screen needs in order to not offer the choice.
#[tauri::command]
#[specta::specta]
pub async fn meeting_series_template_for_session(
    manager: State<'_, Arc<MeetingSessionManager>>,
    session_id: MeetingSessionId,
) -> Result<MeetingSeriesPreferences, MeetingCommandError> {
    manager.series_preferences_for_session(session_id).await
}

#[tauri::command]
#[specta::specta]
pub async fn meeting_series_template_set(
    manager: State<'_, Arc<MeetingSessionManager>>,
    request: MeetingSeriesTemplateSetRequest,
) -> Result<MeetingSeriesMutationResult, MeetingCommandError> {
    manager.set_series_template(request).await
}

/// D28: keep this series in the evening digest, or take it out of it.
#[tauri::command]
#[specta::specta]
pub async fn meeting_series_digest_set(
    manager: State<'_, Arc<MeetingSessionManager>>,
    request: MeetingSeriesDigestSetRequest,
) -> Result<MeetingSeriesMutationResult, MeetingCommandError> {
    manager.set_series_digest(request).await
}

/// D28: grant or revoke the standing consent that lets this series record
/// itself.
///
/// The grant is written through the same rows the consent panel writes, so an
/// occurrence auto-started from it cites a grant the start transaction can
/// revalidate. `acknowledged_sources` is the operator's acknowledgement and the
/// grant is refused without one.
#[tauri::command]
#[specta::specta]
pub async fn meeting_series_always_record_set(
    manager: State<'_, Arc<MeetingSessionManager>>,
    request: MeetingSeriesAlwaysRecordSetRequest,
) -> Result<MeetingSeriesMutationResult, MeetingCommandError> {
    manager.set_series_always_record(request).await
}

/// D14: keep this series' text on this Mac, or hand it back to the global
/// meeting-intelligence setting.
///
/// Fenced on the same series revision the other two writes carry, so the three
/// controls a surface shows together cannot overwrite each other's decisions.
#[tauri::command]
#[specta::specta]
pub async fn meeting_series_remote_opt_out_set(
    manager: State<'_, Arc<MeetingSessionManager>>,
    request: MeetingSeriesRemoteOptOutSetRequest,
) -> Result<MeetingSeriesMutationResult, MeetingCommandError> {
    manager.set_series_remote_opt_out(request).await
}

/// D14: the series the meeting-intelligence section offers a per-series switch
/// for, newest first, with the fence those switches write with.
#[tauri::command]
#[specta::specta]
pub async fn meeting_series_remote_roster(
    manager: State<'_, Arc<MeetingSessionManager>>,
) -> Result<MeetingSeriesRemoteRoster, MeetingCommandError> {
    manager.series_remote_roster().await
}

#[cfg(test)]
mod local_status_tests {
    use super::*;
    use std::sync::{mpsc, Mutex};
    use std::time::Duration;

    struct DiscoveryLatch {
        entered: mpsc::Sender<()>,
        release: Mutex<mpsc::Receiver<()>>,
    }

    fn held_status(manager: State<'_, DiscoveryLatch>) -> MeetingLocalEngineStatus {
        manager.entered.send(()).expect("discovery entered");
        manager
            .release
            .lock()
            .expect("discovery latch")
            .recv()
            .expect("release discovery");
        MeetingLocalEngineStatus::LocalEndpoint {
            reachable: true,
            model_count: 1,
            error: None,
        }
    }

    #[test]
    fn local_status_dispatch_returns_while_discovery_is_pending() {
        let (entered, started) = mpsc::channel();
        let (release, resume) = mpsc::channel();
        let app = tauri::test::mock_builder()
            .manage(DiscoveryLatch {
                entered,
                release: Mutex::new(resume),
            })
            // Exercise the production command's generated wrapper with a held probe.
            .invoke_handler(|invoke| __cmd__meeting_local_engine_status!(held_status, invoke))
            .build(tauri::test::mock_context(tauri::test::noop_assets()))
            .expect("mock app");
        let webview = tauri::WebviewWindowBuilder::new(&app, "status", Default::default())
            .build()
            .expect("mock webview");
        let (returned, dispatch) = mpsc::channel();
        let (answered, response) = mpsc::channel();
        let invocation = std::thread::spawn(move || {
            webview.on_message(
                tauri::webview::InvokeRequest {
                    cmd: "meeting_local_engine_status".into(),
                    callback: tauri::ipc::CallbackFn(0),
                    error: tauri::ipc::CallbackFn(1),
                    url: if cfg!(any(windows, target_os = "android")) {
                        "http://tauri.localhost"
                    } else {
                        "tauri://localhost"
                    }
                    .parse()
                    .expect("mock origin"),
                    body: tauri::ipc::InvokeBody::default(),
                    headers: Default::default(),
                    invoke_key: tauri::test::INVOKE_KEY.to_string(),
                },
                Box::new(move |_, _, result, _, _| answered.send(result).expect("status response")),
            );
            returned.send(()).expect("dispatch returned");
        });
        started
            .recv_timeout(Duration::from_secs(5))
            .expect("discovery starts");
        let returned_before_release = dispatch.recv_timeout(Duration::from_secs(1));
        release.send(()).expect("release held discovery");
        let answer = response
            .recv_timeout(Duration::from_secs(5))
            .expect("status answer");
        invocation.join().expect("invocation thread");
        assert_eq!(
            returned_before_release,
            Ok(()),
            "status blocked command dispatch"
        );
        let tauri::ipc::InvokeResponse::Ok(body) = answer else {
            panic!("status command refused")
        };
        assert_eq!(
            body.deserialize::<serde_json::Value>()
                .expect("status JSON"),
            serde_json::json!({"kind":"local_endpoint","reachable":true,"model_count":1,"error":null})
        );
    }
}
