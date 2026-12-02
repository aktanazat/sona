use super::*;
use crate::meeting::detection::machine::{
    CalendarAttendee, CalendarEventSummary, ParticipationStatus,
};
use crate::meeting::store::workflow_core_tests::{
    current_artifact, reviewable_meeting, seed_connection_grant_time, seed_folder_filing_time,
    store,
};
use crate::meeting::store::CalendarEventSource;
use futures_util::FutureExt;
use std::sync::atomic::{AtomicUsize, Ordering};

fn connection() -> Connection {
    Connection {
        id: uuid::Uuid::new_v4().to_string(),
        name: "Team notes".into(),
        kind: ConnectionKind::PublicWebhook,
        target: String::new(),
        enabled: true,
    }
}

fn eligible_destinations(
    store: &MeetingStore,
    session: MeetingSessionId,
    start: i64,
) -> Result<BTreeSet<String>, String> {
    store
        .read_connection_notes(|read| {
            automatic_destinations(
                read,
                session,
                start,
                !read.found_under_way(session).map_err(store_error)?,
                read.rules(None).map_err(store_error)?,
            )
        })
        .map_err(store_error)?
}

#[test]
fn overlapping_rules_and_repeated_requests_have_one_external_effect() {
    let (_directory, store) = store();
    let connection = connection();
    store.save_connection(&connection).unwrap();
    let calls = AtomicUsize::new(0);
    let operation = uuid::Uuid::new_v4().to_string();
    let first = tauri::async_runtime::block_on(deliver(
        &store,
        sending_receipt(&connection, Some("meeting".into()), &operation),
        Some("automatic:meeting:connection"),
        || async {
            calls.fetch_add(1, Ordering::SeqCst);
            Ok(None)
        },
    ))
    .unwrap();
    let second = tauri::async_runtime::block_on(deliver(
        &store,
        sending_receipt(&connection, Some("meeting".into()), &uuid::Uuid::new_v4().to_string()),
        Some("automatic:meeting:connection"),
        || async {
            calls.fetch_add(1, Ordering::SeqCst);
            Ok(None)
        },
    ))
    .unwrap();
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    assert_eq!(first, second);
    assert_eq!(
        store.connection_receipt(&operation).unwrap().state,
        SendState::Sent
    );
    assert_eq!(store.connection_receipts().unwrap(), vec![first]);
}

#[test]
fn a_failed_delivery_has_a_durable_readable_receipt_and_never_replays_silently() {
    let (_directory, store) = store();
    let connection = connection();
    store.save_connection(&connection).unwrap();
    let operation = uuid::Uuid::new_v4().to_string();
    let receipt = tauri::async_runtime::block_on(deliver(
        &store,
        sending_receipt(&connection, None, &operation),
        None,
        || async { Err("The destination did not confirm delivery.".into()) },
    ))
    .unwrap();
    assert_eq!(receipt.state, SendState::Failed);
    assert_eq!(
        store.connection_receipt(&operation).unwrap().detail,
        "The destination did not confirm delivery."
    );
    let replay = tauri::async_runtime::block_on(deliver(
        &store,
        sending_receipt(&connection, None, &operation),
        None,
        || async { panic!("a claimed request must not reach the destination twice") },
    ))
    .unwrap();
    assert_eq!(replay, receipt);
}

#[test]
fn automatic_sends_are_opt_in_future_only_and_disconnect_removes_the_grant() -> Result<(), String> {
    let (_directory, store) = store();
    let connection = connection();
    store.save_connection(&connection).unwrap();
    let session = reviewable_meeting(&store, "Planning", 100);
    let mut rule = AutoSendRule {
        id: uuid::Uuid::new_v4().to_string(),
        connection_id: connection.id.clone(),
        scope: SendScope::All,
        enabled: true,
        created_at_utc_ms: 0,
    };
    store.save_connection_rule(&mut rule).unwrap();
    let granted_at = rule.created_at_utc_ms;
    assert!(eligible_destinations(&store, session, 100)?.is_empty());
    assert!(eligible_destinations(&store, session, granted_at)?.is_empty());
    assert!(eligible_destinations(&store, session, granted_at + 1)?.contains(&connection.id));
    rule.enabled = false;
    store.save_connection_rule(&mut rule).unwrap();
    assert!(eligible_destinations(&store, session, granted_at + 1)?.is_empty());
    // Seed a historical disabled grant; re-enabling must not export its disabled period.
    seed_connection_grant_time(&store, &rule.id, 300).unwrap();
    rule.enabled = true;
    store.save_connection_rule(&mut rule).unwrap();
    assert!(eligible_destinations(&store, session, 400)?.is_empty());
    store.disconnect_connection(&connection.id).unwrap();
    assert_eq!(store.connection_rules().unwrap(), vec![]);
    Ok(())
}

#[test]
fn credentials_and_targets_fail_closed_before_a_send() {
    let mut connection = connection();
    let mut credential = Credential {
        token: "0123456789abcdef".into(),
        webhook_url: "https://hooks.zapier.com/hooks/catch/1/a/".into(),
    };
    assert!(validate(&connection, &credential).is_ok());
    credential.webhook_url = "http://127.0.0.1".into();
    assert!(validate(&connection, &credential).is_err());
    connection.kind = ConnectionKind::SlackBot;
    connection.target = "C123".into();
    credential.webhook_url.clear();
    assert!(validate(&connection, &credential).is_ok());
    connection.target = "C123&other=secret".into();
    assert!(validate(&connection, &credential).is_err());
    connection.kind = ConnectionKind::NotionDatabase;
    connection.target = "../../users".into();
    assert!(validate(&connection, &credential).is_err());
    assert!(!valid_email("a@example.com\r\nBcc:b@example.com"));
}

#[test]
fn folder_rules_send_old_notes_only_when_explicitly_filed_after_the_grant() -> Result<(), String> {
    use crate::meeting::folder_types::{
        MeetingFolderCreateRequest, MeetingFolderMembershipRequest,
    };
    use crate::meeting::types::MeetingOperationId;
    let (_directory, store) = store();
    let connection = connection();
    store.save_connection(&connection).unwrap();
    let old = reviewable_meeting(&store, "Already filed", 50);
    let newly_filed = reviewable_meeting(&store, "Older notes filed later", 60);
    let result = store
        .create_meeting_folder(
            &MeetingFolderCreateRequest {
                operation_id: MeetingOperationId::new(),
                name: "Team notes".into(),
                expected_revision: 0,
            },
            100,
        )
        .unwrap();
    let folder_id = result.folders.folders[0].folder_id;
    let first = store
        .add_meeting_to_folder(
            &MeetingFolderMembershipRequest {
                operation_id: MeetingOperationId::new(),
                folder_id,
                session_id: old,
                expected_revision: result.folders.revision,
            },
            150,
        )
        .unwrap();
    let mut rule = AutoSendRule {
        id: uuid::Uuid::new_v4().to_string(),
        connection_id: connection.id.clone(),
        scope: SendScope::Folder(folder_id.uuid().to_string()),
        enabled: true,
        created_at_utc_ms: 0,
    };
    store.save_connection_rule(&mut rule).unwrap();
    let second = store
        .add_meeting_to_folder(
            &MeetingFolderMembershipRequest {
                operation_id: MeetingOperationId::new(),
                folder_id,
                session_id: newly_filed,
                expected_revision: first.folders.revision,
            },
            250,
        )
        .unwrap();
    // Freeze committed times around the stored grant instead of waiting for the wall clock.
    seed_folder_filing_time(&store, folder_id, old, rule.created_at_utc_ms - 1).unwrap();
    seed_folder_filing_time(&store, folder_id, newly_filed, rule.created_at_utc_ms).unwrap();
    assert!(eligible_destinations(&store, old, 50)?.is_empty());
    assert!(eligible_destinations(&store, newly_filed, 60)?.is_empty());
    seed_folder_filing_time(&store, folder_id, newly_filed, rule.created_at_utc_ms + 1).unwrap();
    assert!(eligible_destinations(&store, newly_filed, 60)?.contains(&connection.id));
    store
        .add_meeting_to_folder(
            &MeetingFolderMembershipRequest {
                operation_id: MeetingOperationId::new(),
                folder_id,
                session_id: old,
                expected_revision: second.folders.revision,
            },
            300,
        )
        .unwrap();
    assert!(eligible_destinations(&store, old, 50)?.is_empty());
    Ok(())
}

/// Two meetings of one series: one whose start named the event, one that
/// found it under way when its recording was started by hand.
fn chosen_and_found(
    store: &MeetingStore,
) -> Result<(MeetingSessionId, MeetingSessionId), crate::meeting::store::StoreError> {
    let event = CalendarEventSummary {
        event_key: "series-roadmap#100".into(),
        series_key: "series-roadmap".into(),
        title: "Roadmap review".into(),
        attendee_count: 2,
        start_utc_ms: 100,
        end_utc_ms: 200,
        attendees: vec![CalendarAttendee {
            name: "Stephen Wolfram".into(),
            email: Some("stephen@example.com".into()),
            status: ParticipationStatus::Accepted,
            is_self: false,
        }],
        notes: None,
        calendar_name: None,
        location: None,
        url: None,
        place: None,
    };
    let chosen = reviewable_meeting(store, "Roadmap review", 100);
    let found = reviewable_meeting(store, "Roadmap review", 100);
    store.remember_calendar_facts(chosen, &event)?;
    store.remember_calendar_event(found, &event, CalendarEventSource::FoundUnderWay)?;
    Ok((chosen, found))
}

#[test]
fn a_series_rule_never_sends_a_meeting_whose_event_was_found_under_way() -> Result<(), String> {
    let (_directory, store) = store();
    let connection = connection();
    store.save_connection(&connection).unwrap();
    let (chosen, found) = chosen_and_found(&store).unwrap();
    let mut rule = AutoSendRule {
        id: uuid::Uuid::new_v4().to_string(),
        connection_id: connection.id.clone(),
        scope: SendScope::Series("series-roadmap".into()),
        enabled: true,
        created_at_utc_ms: 0,
    };
    store.save_connection_rule(&mut rule).unwrap();
    let started_after_the_grant = rule.created_at_utc_ms + 1;

    assert!(
        eligible_destinations(&store, chosen, started_after_the_grant)?.contains(&connection.id)
    );
    assert!(
        eligible_destinations(&store, found, started_after_the_grant)?.is_empty(),
        "nobody chose an event found under way, so its series rule sends nothing"
    );
    Ok(())
}

#[test]
fn an_automatic_send_matches_no_attendee_of_an_event_found_under_way() -> Result<(), String> {
    let (_directory, store) = store();
    let (chosen, found) = chosen_and_found(&store).map_err(store_error)?;
    let connection = connection();
    store.save_connection(&connection).map_err(store_error)?;
    grant_automatic(&store, &connection)?;
    for session_id in [chosen, found] {
        seed_notes(&store, session_id, "The roadmap is agreed.", 1);
    }

    assert_eq!(
        store.read_connection_notes(|read| notes(read, chosen, Some(&connection.id)))
            .map_err(store_error)??.attendee_emails,
        ["stephen@example.com"]
    );
    assert!(
        store.read_connection_notes(|read| notes(read, found, Some(&connection.id)))
            .map_err(store_error)??
            .attendee_emails
            .is_empty(),
        "an automatic send matches nobody from an event nobody chose"
    );
    assert_eq!(
        store.read_connection_notes(|read| notes(read, found, None))
            .map_err(store_error)??.attendee_emails,
        ["stephen@example.com"],
        "a send the person starts still reaches the attendees"
    );
    Ok(())
}

fn seed_notes(store: &MeetingStore, session_id: MeetingSessionId, text: &str, at: i64) {
    current_artifact(
        store,
        session_id,
        &serde_json::json!({
            "summary": {"text": text, "citations": []},
            "outline": [],
            "decisions": [],
            "action_items": [],
            "key_questions": [],
            "risks": [],
            "follow_up_draft": {"text": "", "citations": []}
        }),
        at,
    );
}

fn grant_automatic(store: &MeetingStore, connection: &Connection) -> Result<AutoSendRule, String> {
    let mut rule = AutoSendRule {
        id: uuid::Uuid::new_v4().to_string(),
        connection_id: connection.id.clone(),
        scope: SendScope::All,
        enabled: true,
        created_at_utc_ms: 0,
    };
    store.save_connection_rule(&mut rule).map_err(store_error)?;
    seed_connection_grant_time(store, &rule.id, 1).map_err(store_error)?;
    Ok(rule)
}

fn send_request(connection: &Connection, session_id: MeetingSessionId) -> SendNotesRequest {
    SendNotesRequest {
        connection_id: connection.id.clone(),
        session_id,
        operation_id: uuid::Uuid::new_v4().to_string(),
    }
}

fn fixture_credential() -> Credential {
    Credential {
        token: "test-only-not-a-credential".into(),
        webhook_url: "https://example.com/never-called".into(),
    }
}

#[test]
fn a_held_send_does_not_block_another_destination_but_serializes_its_own() -> Result<(), String> {
    let (_directory, store) = store();
    tauri::async_runtime::block_on(async {
        let gate = OperationGate::default();
        let (first, other) = (connection(), connection());
        for record in [&first, &other] {
            store.save_connection(record).map_err(store_error)?;
        }
        let session = reviewable_meeting(&store, "Synthetic notes", 100);
        seed_notes(&store, session, "Held meeting.", 1);
        let first_request = send_request(&first, session);
        let other_request = send_request(&other, session);
        let queued_request = send_request(&first, session);
        let (release, held) = tokio::sync::oneshot::channel();
        let mut first = std::pin::pin!(send_notes_via(
            &gate,
            &store,
            &first_request,
            None,
            async { Ok(fixture_credential()) },
            |_, _, _| async {
                held.await.map_err(|error| error.to_string())?;
                Ok(None)
            }
        ));
        assert!(first.as_mut().now_or_never().is_none());
        assert_eq!(
            store
                .connection_receipt(&first_request.operation_id)
                .map_err(store_error)?
                .state,
            SendState::Sending
        );

        let mut queued = std::pin::pin!(send_notes_via(
            &gate,
            &store,
            &queued_request,
            None,
            async { Ok(fixture_credential()) },
            |_, _, _| async { Ok(None) }
        ));
        assert!(queued.as_mut().now_or_never().is_none());
        assert!(matches!(
            store.connection_receipt(&queued_request.operation_id),
            Err(crate::meeting::store::StoreError::NotFound)
        ));

        let other = send_notes_via(
            &gate,
            &store,
            &other_request,
            None,
            async { Ok(fixture_credential()) },
            |_, _, _| async { Ok(None) },
        )
        .now_or_never()
        .ok_or("another destination must reach the effect while the first is held")??;
        assert_eq!(other.state, SendState::Sent);

        release
            .send(())
            .map_err(|()| "the held effect was dropped before release")?;
        assert_eq!(first.await?.state, SendState::Sent);
        assert_eq!(queued.await?.state, SendState::Sent);
        Ok(())
    })
}

#[test]
fn deleting_a_rule_fences_an_already_queued_automatic_send() -> Result<(), String> {
    let (_directory, store) = store();
    tauri::async_runtime::block_on(async {
        let gate = OperationGate::default();
        let connection = connection();
        store.save_connection(&connection).map_err(store_error)?;
        let rule = grant_automatic(&store, &connection)?;
        let session = reviewable_meeting(&store, "Synthetic notes", 100);
        seed_notes(&store, session, "Do not send after revocation.", 1);
        assert!(eligible_destinations(&store, session, 100)?.contains(&connection.id));

        let first_request = send_request(&connection, session);
        let queued_request = send_request(&connection, session);
        let (release, held) = tokio::sync::oneshot::channel();
        let mut first = std::pin::pin!(send_notes_via(
            &gate,
            &store,
            &first_request,
            None,
            async { Ok(fixture_credential()) },
            |_, _, _| async {
                held.await.map_err(|error| error.to_string())?;
                Ok(None)
            }
        ));
        assert!(first.as_mut().now_or_never().is_none());
        let mut queued = std::pin::pin!(send_notes_via(
            &gate,
            &store,
            &queued_request,
            Some("automatic:fixture"),
            async { Ok(fixture_credential()) },
            |_, _, _| async { panic!("revoked notes reached the destination") }
        ));
        assert!(queued.as_mut().now_or_never().is_none());
        let mut revoke = std::pin::pin!(delete_rule(&gate, &store, &rule.id));
        assert!(revoke.as_mut().now_or_never().is_none());

        release
            .send(())
            .map_err(|()| "the held effect was dropped before release")?;
        assert_eq!(first.await?.state, SendState::Sent);
        assert!(
            queued.as_mut().now_or_never().is_none(),
            "a waiting rule mutation must fence queued egress"
        );
        revoke.await?;
        assert_eq!(
            queued.await,
            Err("Automatic sending was stopped before this delivery began.".into())
        );
        assert_eq!(
            store
                .connection_receipt(&queued_request.operation_id)
                .map_err(store_error)?
                .state,
            SendState::Failed
        );
        Ok(())
    })
}

#[test]
fn a_send_reads_current_notes_after_waiting_for_its_credential() -> Result<(), String> {
    let (_directory, store) = store();
    tauri::async_runtime::block_on(async {
        let gate = OperationGate::default();
        let connection = connection();
        store.save_connection(&connection).map_err(store_error)?;
        let session = reviewable_meeting(&store, "Synthetic notes", 100);
        seed_notes(&store, session, "The old version.", 1);
        let request = send_request(&connection, session);
        let (released, held) = tokio::sync::oneshot::channel();
        let mut send = std::pin::pin!(send_notes_via(
            &gate,
            &store,
            &request,
            None,
            async {
                held.await.map_err(|error| error.to_string())?;
                Ok(fixture_credential())
            },
            |_, _, document| async move {
                assert_eq!(document.notes, "The new version.\n");
                Ok(None)
            }
        ));
        assert!(send.as_mut().now_or_never().is_none());
        seed_notes(&store, session, "The new version.", 2);
        released
            .send(())
            .map_err(|()| "the credential read was dropped before release")?;
        assert_eq!(send.await?.state, SendState::Sent);
        Ok(())
    })
}

#[test]
fn disconnect_fences_its_already_queued_send_without_blocking_another_destination(
) -> Result<(), String> {
    let (_directory, store) = store();
    tauri::async_runtime::block_on(async {
        let gate = OperationGate::default();
        let (destination, other) = (connection(), connection());
        for record in [&destination, &other] {
            store.save_connection(record).map_err(store_error)?;
        }
        let session = reviewable_meeting(&store, "Synthetic notes", 100);
        seed_notes(&store, session, "Held meeting.", 1);
        let first_request = send_request(&destination, session);
        let next_request = send_request(&destination, session);
        let other_request = send_request(&other, session);
        let (release, held) = tokio::sync::oneshot::channel();
        let mut first = std::pin::pin!(send_notes_via(
            &gate,
            &store,
            &first_request,
            None,
            async { Ok(fixture_credential()) },
            |_, _, _| async {
                held.await.map_err(|error| error.to_string())?;
                Ok(None)
            }
        ));
        assert!(first.as_mut().now_or_never().is_none());
        let mut next = std::pin::pin!(send_notes_via(
            &gate,
            &store,
            &next_request,
            None,
            async { Ok(fixture_credential()) },
            |_, _, _| async { panic!("disconnected notes reached the destination") }
        ));
        assert!(next.as_mut().now_or_never().is_none());
        let mut disconnect =
            std::pin::pin!(disconnect_via(&gate, &store, &destination.id, async {
                Ok(())
            }));
        assert!(disconnect.as_mut().now_or_never().is_none());

        let other = send_notes_via(
            &gate,
            &store,
            &other_request,
            None,
            async { Ok(fixture_credential()) },
            |_, _, _| async { Ok(None) },
        )
        .now_or_never()
        .ok_or("disconnecting one destination must not stall another")??;
        assert_eq!(other.state, SendState::Sent);
        release
            .send(())
            .map_err(|()| "the held effect was dropped before release")?;
        assert_eq!(first.await?.state, SendState::Sent);
        assert!(
            next.as_mut().now_or_never().is_none(),
            "disconnect must take access before queued egress"
        );
        disconnect.await?;
        assert_eq!(
            next.await,
            Err("This connection has been disconnected.".into())
        );
        Ok(())
    })
}

#[test]
fn an_unconfirmed_undo_never_reissues_the_provider_delete() -> Result<(), String> {
    let (_directory, store) = store();
    tauri::async_runtime::block_on(async {
        let gate = OperationGate::default();
        let destination = connection();
        store.save_connection(&destination).map_err(store_error)?;
        let operation_id = uuid::Uuid::new_v4().to_string();
        deliver(
            &store,
            sending_receipt(&destination, None, &operation_id),
            None,
            || async {
                Ok(Some(RemoteUndo::Notion {
                    page_id: "fixture-page".into(),
                }))
            },
        )
        .await?;
        let result = undo_via(
            &gate,
            &store,
            &operation_id,
            |_| async { Ok(fixture_credential()) },
            |_, undo| async {
                Err((
                    connectors::ProviderFailure::Unconfirmed(
                        "The service did not confirm the delete.".into(),
                    ),
                    undo,
                ))
            },
        )
        .await;
        assert_eq!(
            result,
            Err("The service did not confirm the delete.".into())
        );
        let replay = undo_via(
            &gate,
            &store,
            &operation_id,
            |_| async { Ok(fixture_credential()) },
            |_, _| async { panic!("the same undo reached its destination twice") },
        )
        .await;
        assert_eq!(
            replay,
            Err("This send has no available Undo. Check the destination.".into())
        );
        let receipt = store
            .connection_receipt(&operation_id)
            .map_err(store_error)?;
        assert_eq!(receipt.state, SendState::Sent);
        assert_eq!(receipt.undo, None);
        Ok(())
    })
}

#[test]
fn a_confirmed_undo_rejection_preserves_the_handle_for_a_later_attempt() -> Result<(), String> {
    let (_directory, store) = store();
    tauri::async_runtime::block_on(async {
        let gate = OperationGate::default();
        let destination = connection();
        store.save_connection(&destination).map_err(store_error)?;
        let operation_id = uuid::Uuid::new_v4().to_string();
        let handle = RemoteUndo::Notion {
            page_id: "fixture-page".into(),
        };
        let original = deliver(
            &store,
            sending_receipt(&destination, None, &operation_id),
            None,
            || async { Ok(Some(handle.clone())) },
        )
        .await?;
        let result = undo_via(
            &gate,
            &store,
            &operation_id,
            |_| async { Ok(fixture_credential()) },
            |_, undo| async {
                Err((
                    connectors::ProviderFailure::Rejected("Rate limited.".into()),
                    undo,
                ))
            },
        )
        .await;
        assert_eq!(result, Err("Rate limited.".into()));
        assert_eq!(
            store
                .connection_receipt(&operation_id)
                .map_err(store_error)?,
            original
        );
        undo_via(
            &gate,
            &store,
            &operation_id,
            |_| async { Ok(fixture_credential()) },
            |_, undo| async move {
                assert_eq!(undo, handle);
                Ok(())
            },
        )
        .await?;
        let receipt = store
            .connection_receipt(&operation_id)
            .map_err(store_error)?;
        assert_eq!(receipt.state, SendState::Undone);
        assert_eq!(receipt.undo, None);
        Ok(())
    })
}

#[test]
fn a_disconnect_waiting_on_administration_fences_a_later_send() -> Result<(), String> {
    let (_directory, store) = store();
    tauri::async_runtime::block_on(async {
        let gate = OperationGate::default();
        let destination = connection();
        store.save_connection(&destination).map_err(store_error)?;
        let session = reviewable_meeting(&store, "Synthetic notes", 100);
        seed_notes(&store, session, "Do not send after disconnect.", 1);
        let request = send_request(&destination, session);

        let admin = gate.administration.write().await;
        let mut disconnect =
            std::pin::pin!(disconnect_via(&gate, &store, &destination.id, async {
                Ok(())
            }));
        assert!(disconnect.as_mut().now_or_never().is_none());
        let mut send = std::pin::pin!(send_notes_via(
            &gate,
            &store,
            &request,
            None,
            async { Ok(fixture_credential()) },
            |_, _, _| async { panic!("later send overtook the earlier revoke") },
        ));
        assert!(send.as_mut().now_or_never().is_none());

        drop(admin);
        assert!(
            send.as_mut().now_or_never().is_none(),
            "the earlier revoke must reserve the destination"
        );
        disconnect.await?;
        assert_eq!(
            send.await,
            Err("This connection has been disconnected.".into())
        );
        Ok(())
    })
}
