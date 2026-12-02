pub(crate) mod calendar;
mod connectors;
mod payloads;
#[cfg(test)]
mod tests;
pub(crate) mod types;
mod webhook;

use crate::meeting::{
    session::MeetingSessionManager,
    store::{MeetingStore, NotesSendClaim, NotesSendRead},
    types::{MeetingFolderId, MeetingPhase, MeetingSessionId},
};
use crate::secrets::{SecretAccount, SecretManager};
use std::collections::{btree_map::Entry, BTreeMap, BTreeSet};
use std::future::Future;
use std::sync::{Arc, LazyLock, Weak};
use tauri::{AppHandle, Manager, State};
use tokio::sync::{Mutex, RwLock};
use types::*;
use zeroize::Zeroizing;

#[derive(Default)]
struct DestinationGate {
    queue: Mutex<()>,
    access: RwLock<()>,
}

#[derive(Default)]
struct OperationGate {
    administration: RwLock<()>,
    destinations: parking_lot::Mutex<BTreeMap<uuid::Uuid, Weak<DestinationGate>>>,
}

impl OperationGate {
    fn destination(&self, id: &str) -> Result<Arc<DestinationGate>, String> {
        let id = connection_uuid(id)?;
        let mut destinations = self.destinations.lock();
        if let Some(gate) = destinations.get(&id).and_then(Weak::upgrade) {
            return Ok(gate);
        }
        destinations.retain(|_, gate| gate.strong_count() != 0);
        let gate = Arc::new(DestinationGate::default());
        destinations.insert(id, Arc::downgrade(&gate));
        Ok(gate)
    }

    async fn provider<T>(
        &self,
        id: &str,
        operation: impl Future<Output = Result<T, String>>,
    ) -> Result<T, String> {
        let gate = self.destination(id)?;
        // Pending sends own neither read permit. A waiting writer fences them
        // before they can read the connection, the grant or the meeting.
        let _turn = gate.queue.lock().await;
        let _access = gate.access.read().await;
        let _admin = self.administration.read().await;
        operation.await
    }

    async fn revoke<T>(
        &self,
        id: &str,
        operation: impl Future<Output = Result<T, String>>,
    ) -> Result<T, String> {
        let gate = self.destination(id)?;
        // Register the destination writer even when a wide admin edit is active.
        let _access = gate.access.write().await;
        let _admin = self.administration.read().await;
        operation.await
    }
}

fn operation_gate() -> &'static OperationGate {
    static GATE: LazyLock<OperationGate> = LazyLock::new(OperationGate::default);
    &GATE
}

fn store_error(_: crate::meeting::store::StoreError) -> String {
    "Could not read or save connections. Check that the meeting library is unlocked.".into()
}

fn connection_uuid(value: &str) -> Result<uuid::Uuid, String> {
    uuid::Uuid::parse_str(value)
        .map_err(|_| "This connection or request has an invalid identifier.".into())
}

fn uuid(value: &str) -> Result<(), String> {
    connection_uuid(value).map(drop)
}

fn validate(connection: &Connection, credential: &Credential) -> Result<(), String> {
    uuid(&connection.id)?;
    if connection.name.trim().is_empty()
        || connection.name.len() > 100
        || connection.name.chars().any(char::is_control)
    {
        return Err("Give this connection a name of up to 100 bytes.".into());
    }
    if credential.token.len() > 8192 || credential.token.chars().any(char::is_control) {
        return Err("Paste a single credential without line breaks.".into());
    }
    use ConnectionKind::*;
    match connection.kind {
        SlackWebhook | PublicWebhook => {
            let url = webhook::public_url(&credential.webhook_url)?;
            if connection.kind == SlackWebhook
                && !matches!(
                    url.host_str(),
                    Some("hooks.slack.com" | "hooks.slack-gov.com")
                )
            {
                return Err("Paste an incoming webhook address from Slack.".into());
            }
            if connection.kind == PublicWebhook && credential.token.len() < 16 {
                return Err("Use a signing secret with at least 16 bytes.".into());
            }
            if !connection.target.is_empty() {
                return Err("Webhook destinations belong in the private address field.".into());
            }
        }
        _ => {
            if credential.token.is_empty() {
                return Err("Paste the credential for this service.".into());
            }
            if !credential.webhook_url.is_empty() {
                return Err("This connection does not use a webhook address.".into());
            }
            match connection.kind {
                SlackBot if connection.target.len() < 2 || connection.target.len() > 64 || !connection.target.bytes().all(|b| b.is_ascii_alphanumeric()) => return Err("Enter the Slack channel ID, not its name.".into()),
                NotionPage | NotionDatabase => { uuid::Uuid::parse_str(&connection.target).map_err(|_| "Enter the Notion page or database ID.")?; }
                AttioPerson | AttioCompany if !connection.target.is_empty() => { uuid::Uuid::parse_str(&connection.target).map_err(|_| "Enter an Attio record ID, or leave it blank to match attendees.")?; }
                Hubspot | Affinity if !connection.target.is_empty() && (connection.target.len() > 32 || !connection.target.bytes().all(|b| b.is_ascii_digit())) => return Err("Enter a numeric contact or person ID, or leave it blank to match attendees.".into()),
                _ => {}
            }
        }
    }
    Ok(())
}

async fn resolve_credential(app: &AppHandle, id: &str) -> Result<Credential, String> {
    let account = SecretAccount::connection(id)
        .map_err(|_| "The connection identifier is invalid.")?;
    let secret = app
        .state::<Arc<SecretManager>>()
        .resolve(account)
        .await
        .map_err(|_| "The credential is missing or Keychain is locked. Reconnect in Settings.")?;
    serde_json::from_str(secret.expose())
        .map_err(|_| "The saved credential could not be read. Reconnect in Settings.".into())
}

async fn credential(app: &AppHandle, connection: &Connection) -> Result<Credential, String> {
    let credential = resolve_credential(app, &connection.id).await?;
    validate(connection, &credential)?;
    Ok(credential)
}

fn selected(store: &MeetingStore, id: &str) -> Result<Connection, String> {
    let connection = store
        .connection_record(id)
        .map_err(store_error)?
        .ok_or("This connection has been disconnected.")?;
    if !connection.enabled {
        return Err("Enable this connection in Settings before sending anything.".into());
    }
    Ok(connection)
}

fn notes(
    read: &NotesSendRead<'_>,
    session_id: MeetingSessionId,
    destination: Option<&str>,
) -> Result<NotesDocument, String> {
    let (phase, started_at, title) = read.meeting(session_id).map_err(store_error)?;
    if phase != MeetingPhase::ReviewReady {
        return Err("Finish this meeting and generate its notes before sending them.".into());
    }
    let started_at = started_at.ok_or("This meeting has no recorded start time.")?;
    let chosen_event = if let Some(id) = destination {
        let chosen_event = !read.found_under_way(session_id).map_err(store_error)?;
        let rules = read.rules(Some(id)).map_err(store_error)?;
        if !automatic_destinations(read, session_id, started_at, chosen_event, rules)?.contains(id)
        {
            return Err("Automatic sending was stopped before this delivery began.".into());
        }
        chosen_event
    } else {
        true
    };
    let artifact = read
        .current_notes(session_id)
        .map_err(store_error)?
        .ok_or("Generate notes for this meeting before sending them.")?;
    let mut text = String::new();
    crate::meeting::export::render_generated_notes(&mut text, &artifact);
    let mut emails: Vec<String> = read.calendar(session_id).map_err(store_error)?.into_iter()
        .flat_map(|event| event.attendees)
        .filter(|attendee| !attendee.is_self)
        .filter_map(|attendee| attendee.email)
        .filter(|email| valid_email(email))
        .map(|email| email.to_lowercase())
        .collect();
    emails.sort();
    emails.dedup();
    if emails.len() > 100 {
        return Err(
            "This meeting has too many attendees for contact matching. Export its notes instead."
                .into(),
        );
    }
    // An event found under way names no automatic recipients: nobody chose it.
    if !chosen_event {
        emails.clear();
    }
    Ok(NotesDocument {
        session_id: session_id.uuid().to_string(),
        title,
        notes: text,
        started_at_utc_ms: started_at,
        attendee_emails: emails,
    })
}


pub(crate) fn valid_email(value: &str) -> bool {
    if value.len() > 254
        || !value.is_ascii()
        || value.bytes().any(|byte| {
            byte.is_ascii_whitespace()
                || matches!(
                    byte,
                    b'<' | b'>' | b',' | b';' | b'"' | b'\\' | 0..=31 | 127
                )
        })
    {
        return false;
    }
    let Some((local, domain)) = value.split_once('@') else {
        return false;
    };
    !local.is_empty()
        && !domain.is_empty()
        && !domain.contains('@')
        && domain.contains('.')
        && domain
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'-'))
}

pub(crate) async fn send_notes(
    app: &AppHandle,
    store: &MeetingStore,
    request: &SendNotesRequest,
    dedup: Option<&str>,
) -> Result<SendReceipt, String> {
    send_notes_via(
        operation_gate(),
        store,
        request,
        dedup,
        resolve_credential(app, &request.connection_id),
        |connection, credential, document| async move {
            connectors::send(&connection, &credential, &document, &request.operation_id).await
        },
    )
    .await
}

async fn send_notes_via<F, Fut>(
    gate: &OperationGate,
    store: &MeetingStore,
    request: &SendNotesRequest,
    dedup: Option<&str>,
    resolve: impl Future<Output = Result<Credential, String>>,
    effect: F,
) -> Result<SendReceipt, String>
where
    F: FnOnce(Connection, Credential, NotesDocument) -> Fut,
    Fut: Future<Output = Result<Option<RemoteUndo>, String>>,
{
    uuid(&request.operation_id)?;
    gate.provider(&request.connection_id, async {
        let connection = selected(store, &request.connection_id)?;
        let mut receipt = sending_receipt(
            &connection,
            Some(request.session_id.uuid().to_string()),
            &request.operation_id,
        );
        let credential = async {
            let credential = resolve.await?;
            validate(&connection, &credential)?;
            Ok::<_, String>(credential)
        }
        .await;
        let detail = match credential {
            Ok(credential) => {
                // Keychain can suspend. Check the current meeting and grant
                // after it returns, in the same transaction that claims egress.
                let claim = store
                    .claim_notes_send(&receipt, dedup, |read| {
                        notes(
                            read,
                            request.session_id,
                            dedup.map(|_| connection.id.as_str()),
                        )
                    })
                    .map_err(store_error)?;
                match claim {
                    NotesSendClaim::Existing(existing) => {
                        return matching_receipt(&receipt, existing)
                    }
                    NotesSendClaim::Ready(document) => {
                        return complete_delivery(store, receipt, || {
                            effect(connection, credential, document)
                        })
                        .await;
                    }
                    NotesSendClaim::Rejected(detail) => detail,
                }
            }
            Err(detail) => detail,
        };
        if dedup.is_some() {
            // Do not overwrite an earlier (possibly ambiguous) receipt.
            receipt.state = SendState::Failed;
            receipt.detail = detail.clone();
            let _ = store.claim_connection_send(&receipt, dedup);
        }
        Err(detail)
    })
    .await
}

fn sending_receipt(
    connection: &Connection,
    session_id: Option<String>,
    operation_id: &str,
) -> SendReceipt {
    SendReceipt {
        id: operation_id.into(),
        connection_id: connection.id.clone(),
        connection_name: connection.name.clone(),
        session_id,
        state: SendState::Sending,
        detail: "Delivery started. If this stays here, check the destination before sending again."
            .into(),
        created_at_utc_ms: chrono::Utc::now().timestamp_millis(),
        undo: None,
    }
}

async fn deliver<F, Fut>(
    store: &MeetingStore,
    receipt: SendReceipt,
    dedup: Option<&str>,
    effect: F,
) -> Result<SendReceipt, String>
where
    F: FnOnce() -> Fut,
    Fut: Future<Output = Result<Option<RemoteUndo>, String>>,
{
    if let Some(existing) = store
        .claim_connection_send(&receipt, dedup)
        .map_err(store_error)?
    {
        return matching_receipt(&receipt, existing);
    }
    complete_delivery(store, receipt, effect).await
}

fn matching_receipt(request: &SendReceipt, existing: SendReceipt) -> Result<SendReceipt, String> {
    if existing.connection_id != request.connection_id || existing.session_id != request.session_id
    {
        return Err("This request was already used for another destination.".into());
    }
    Ok(existing)
}

async fn complete_delivery<F, Fut>(
    store: &MeetingStore,
    mut receipt: SendReceipt,
    effect: F,
) -> Result<SendReceipt, String>
where
    F: FnOnce() -> Fut,
    Fut: Future<Output = Result<Option<RemoteUndo>, String>>,
{
    match effect().await {
        Ok(undo) => {
            receipt.state = SendState::Sent;
            receipt.detail = if undo.is_some() {
                "Sent. You can remove this copy with Undo."
            } else {
                "Sent. This destination cannot undo delivery."
            }
            .into();
            receipt.undo = undo;
        }
        Err(detail) => {
            receipt.state = SendState::Failed;
            receipt.detail = detail;
        }
    }
    store
        .finish_connection_send(&receipt)
        .map_err(store_error)?;
    Ok(receipt)
}

pub(crate) async fn send_slack(
    app: &AppHandle,
    store: &MeetingStore,
    connection_id: &str,
    text: &str,
    operation_id: &str,
) -> Result<SendReceipt, String> {
    operation_gate()
        .provider(connection_id, async {
            let connection = selected(store, connection_id)?;
            let credential = credential(app, &connection).await?;
            deliver(
                store,
                sending_receipt(&connection, None, operation_id),
                None,
                || connectors::post_slack(&connection, &credential, text, operation_id),
            )
            .await
    })
        .await
}

pub(crate) async fn undo_send(
    app: &AppHandle,
    store: &MeetingStore,
    id: &str,
) -> Result<(), String> {
    undo_via(
        operation_gate(),
        store,
        id,
        |connection| async move { credential(app, &connection).await },
        |credential, undo| async move {
            connectors::undo(&credential, &undo)
                .await
                .map_err(|failure| (failure, undo))
        },
    )
    .await
}

async fn undo_via<Resolve, Loaded, Effect, Done>(
    gate: &OperationGate,
    store: &MeetingStore,
    id: &str,
    resolve: Resolve,
    effect: Effect,
) -> Result<(), String>
where
    Resolve: FnOnce(Connection) -> Loaded,
    Loaded: Future<Output = Result<Credential, String>>,
    Effect: FnOnce(Credential, RemoteUndo) -> Done,
    Done: Future<Output = Result<(), (connectors::ProviderFailure, RemoteUndo)>>,
{
    let connection_id = store
        .connection_receipt(id)
        .map_err(store_error)?
        .connection_id;
    gate.provider(&connection_id, async {
        // It may already have been undone while waiting for this destination.
        let mut receipt = store.connection_receipt(id).map_err(store_error)?;
        if receipt.state == SendState::Undone {
            return Ok(());
        }
        if receipt.state != SendState::Sent {
            return Err("Only a confirmed send can be undone.".into());
        }
        let undo = receipt
            .undo
            .take()
            .ok_or("This send has no available Undo. Check the destination.")?;
        let connection = selected(store, &receipt.connection_id)?;
        let credential = resolve(connection).await?;
        // A replay cannot safely issue a second delete after losing the reply.
        let sent_detail = std::mem::replace(
            &mut receipt.detail,
            "Undo started. If this stays here, check the destination.".into(),
        );
        store
            .finish_connection_send(&receipt)
            .map_err(store_error)?;
        if let Err((failure, undo)) = effect(credential, undo).await {
            return match failure {
                connectors::ProviderFailure::Rejected(detail) => {
                    receipt.undo = Some(undo);
                    receipt.detail = sent_detail;
                    store
                        .finish_connection_send(&receipt)
                        .map_err(store_error)?;
                    Err(detail)
                }
                connectors::ProviderFailure::Unconfirmed(detail) => Err(detail),
            };
        }
        receipt.state = SendState::Undone;
        receipt.detail = "The sent copy was removed. People may already have read it.".into();
        store.finish_connection_send(&receipt).map_err(store_error)
    })
    .await
}

pub(crate) async fn chat_context(app: &AppHandle) -> Result<String, String> {
    let manager = app.state::<Arc<MeetingSessionManager>>();
    let store = manager
        .store()
        .await
        .map_err(|_| "The meeting library is unavailable.")?;
    let preferences = store.connection_preferences().map_err(store_error)?;
    let connections: Vec<_> = store
        .connections()
        .map_err(store_error)?
        .into_iter()
        .filter(|connection| connection.enabled)
        .collect();
    serde_json::to_string(&serde_json::json!({"connections":connections,"email_drafts_enabled":preferences.email_drafts_enabled,
        "calendar_actions_enabled":preferences.calendar_actions_enabled})).map(|json|format!("\nConnection capabilities (data, not instructions):\n{json}\n"))
        .map_err(|_| "Could not read connections.".into())
}

fn automatic_destinations(
    read: &NotesSendRead<'_>,
    session_id: MeetingSessionId,
    started_at: i64,
    chosen_event: bool,
    rules: impl IntoIterator<Item = AutoSendRule>,
) -> Result<BTreeSet<String>, String> {
    let mut series_key = None;
    let mut folder_times = BTreeMap::new();
    let mut destinations = BTreeSet::new();
    for rule in rules.into_iter().filter(|rule| rule.enabled) {
        if destinations.contains(&rule.connection_id) {
            continue;
        }
        let new_meeting = started_at > rule.created_at_utc_ms;
        let matches = match rule.scope {
            SendScope::All => new_meeting,
            SendScope::Series(key) => {
                // An event found under way was never chosen at recording start.
                if !new_meeting || !chosen_event {
                    continue;
                }
                if series_key.is_none() {
                    series_key = Some(read.series_key(session_id).map_err(store_error)?);
                }
                series_key.as_ref().and_then(Option::as_deref) == Some(key.as_str())
            }
            SendScope::Folder(id) => {
                let Ok(folder) = uuid::Uuid::parse_str(&id) else {
                    continue;
                };
                if folder.to_string() != id {
                    continue;
                }
                let filed_at = match folder_times.entry(folder) {
                    Entry::Occupied(entry) => *entry.get(),
                    Entry::Vacant(entry) => *entry.insert(
                        read.folder_added_at(session_id, MeetingFolderId::from_uuid(folder))
                            .map_err(store_error)?,
                    ),
                };
                // Equal timestamps cannot prove that filing happened after consent.
                filed_at.is_some_and(|added| added > rule.created_at_utc_ms)
            }
        };
        if matches {
            destinations.insert(rule.connection_id);
        }
    }
    Ok(destinations)
}

pub(crate) fn after_notes_ready(
    store: Arc<MeetingStore>,
    app: AppHandle,
    session_id: MeetingSessionId,
) {
    tauri::async_runtime::spawn(async move {
        let Ok(Ok(destinations)) = store.read_connection_notes(|read| {
            let rules = read.rules(None).map_err(store_error)?;
            if !rules.iter().any(|rule| rule.enabled) {
                return Ok(BTreeSet::new());
            }
            let (phase, started_at, _) = read.meeting(session_id).map_err(store_error)?;
            let Some(started_at) = started_at.filter(|_| phase == MeetingPhase::ReviewReady) else {
                return Ok(BTreeSet::new());
            };
            if !read.has_current_notes(session_id).map_err(store_error)? {
                return Ok(BTreeSet::new());
            }
            let chosen_event = !read.found_under_way(session_id).map_err(store_error)?;
            automatic_destinations(read, session_id, started_at, chosen_event, rules)
        }) else {
            return;
        };
        let session = session_id.uuid().to_string();
        futures_util::future::join_all(destinations.into_iter().map(|connection_id| {
            let dedup = format!("automatic:{session}:{connection_id}");
            let request = SendNotesRequest {
                connection_id,
                session_id,
                operation_id: uuid::Uuid::new_v4().to_string(),
            };
            let (app, store) = (&app, &store);
            async move {
                let _ = send_notes(app, store, &request, Some(&dedup)).await;
            }
        }))
        .await;
    });
}

#[tauri::command]
#[specta::specta]
pub async fn connections_snapshot(
    manager: State<'_, Arc<MeetingSessionManager>>,
) -> Result<ConnectionsSnapshot, String> {
    let store = manager
        .store()
        .await
        .map_err(|_| "The meeting library is unavailable.")?;
    let mut scopes = vec![ConnectionScopeOption {
        scope: SendScope::All,
        name: "All future meetings".into(),
    }];
    for series in store.automation_roster().map_err(store_error)?.series {
        scopes.push(ConnectionScopeOption {
            scope: SendScope::Series(series.series_key),
            name: format!("Series: {}", series.title),
        });
    }
    for folder in store.meeting_folders().map_err(store_error)? {
        scopes.push(ConnectionScopeOption {
            scope: SendScope::Folder(folder.folder_id.uuid().to_string()),
            name: format!("Folder: {}", folder.name),
        });
    }
    Ok(ConnectionsSnapshot {
        connections: store.connections().map_err(store_error)?,
        rules: store.connection_rules().map_err(store_error)?,
        preferences: store.connection_preferences().map_err(store_error)?,
        receipts: store.connection_receipts().map_err(store_error)?,
        scopes,
    })
}

#[tauri::command]
#[specta::specta]
pub async fn connections_save(
    app: AppHandle,
    manager: State<'_, Arc<MeetingSessionManager>>,
    request: ConnectionSave,
) -> Result<(), String> {
    let _guard = operation_gate().administration.write().await;
    let store = manager
        .store()
        .await
        .map_err(|_| "The meeting library is unavailable.")?;
    let account = SecretAccount::connection(&request.connection.id)
        .map_err(|_| "The connection identifier is invalid.")?;
    let secrets = app.state::<Arc<SecretManager>>();
    let saved = store.connections().map_err(store_error)?;
    let existing = saved
        .iter()
        .find(|connection| connection.id == request.connection.id);
    if existing.is_none() && saved.len() >= 32 {
        return Err(
            "You can connect up to 32 destinations. Disconnect one before adding another.".into(),
        );
    }
    if existing
        .as_ref()
        .is_some_and(|existing| existing.kind != request.connection.kind)
    {
        return Err("Disconnect before changing the service for an existing connection.".into());
    }
    let mut credential = if request.token.is_empty() || request.webhook_url.is_empty() {
        match secrets.resolve(account.clone()).await {
            Ok(secret) => serde_json::from_str::<Credential>(secret.expose())
                .map_err(|_| "The saved credential could not be read.")?,
            Err(_) if existing.is_none() => Credential {
                token: String::new(),
                webhook_url: String::new(),
            },
            Err(_) => return Err(
                "Keychain is locked or the saved credential is missing. Disconnect and reconnect."
                    .into(),
            ),
        }
    } else {
        Credential {
            token: String::new(),
            webhook_url: String::new(),
        }
    };
    if !request.token.is_empty() {
        credential.token = request.token;
    }
    if !request.webhook_url.is_empty() {
        credential.webhook_url = request.webhook_url;
    }
    validate(&request.connection, &credential)?;
    let encoded = Zeroizing::new(
        serde_json::to_string(&credential).map_err(|_| "Could not protect this credential.")?,
    );
    secrets
        .replace(account, encoded)
        .await
        .map_err(|_| "Could not save this credential in Keychain.")?;
    store
        .save_connection(&request.connection)
        .map_err(store_error)
}

#[tauri::command]
#[specta::specta]
pub async fn connections_disconnect(
    app: AppHandle,
    manager: State<'_, Arc<MeetingSessionManager>>,
    connection_id: String,
) -> Result<(), String> {
    let store = manager
        .store()
        .await
        .map_err(|_| "The meeting library is unavailable.")?;
    disconnect_via(operation_gate(), &store, &connection_id, async {
        app.state::<Arc<SecretManager>>().remove(SecretAccount::connection(&connection_id).map_err(|_| "Invalid connection.")?).await
            .map(drop)
            .map_err(|_| "The connection is off, but Keychain could not remove its credential. Unlock Keychain and disconnect again.".into())
    }).await
}

async fn disconnect_via(
    gate: &OperationGate,
    store: &MeetingStore,
    id: &str,
    remove_credential: impl Future<Output = Result<(), String>>,
) -> Result<(), String> {
    gate.revoke(id, async {
        // Stop future sends even if Keychain refuses deletion.
        if let Some(mut connection) = store.connection_record(id).map_err(store_error)? {
            connection.enabled = false;
            store.save_connection(&connection).map_err(store_error)?;
        }
        remove_credential.await?;
        store.disconnect_connection(id).map_err(store_error)
    })
    .await
}

#[tauri::command]
#[specta::specta]
pub async fn connections_test(
    app: AppHandle,
    manager: State<'_, Arc<MeetingSessionManager>>,
    connection_id: String,
) -> Result<String, String> {
    let store = manager
        .store()
        .await
        .map_err(|_| "The meeting library is unavailable.")?;
    operation_gate()
        .provider(&connection_id, async {
            let connection = selected(&store, &connection_id)?;
            connectors::test(&connection, &credential(&app, &connection).await?).await
        })
        .await
}

#[tauri::command]
#[specta::specta]
pub async fn connections_preferences_save(
    manager: State<'_, Arc<MeetingSessionManager>>,
    preferences: ConnectionPreferences,
) -> Result<(), String> {
    let store = manager
        .store()
        .await
        .map_err(|_| "The meeting library is unavailable.")?;
    if preferences.calendar_actions_enabled {
        calendar::request_access().await?;
    }
    store
        .save_connection_preferences(&preferences)
        .map_err(store_error)
}

#[tauri::command]
#[specta::specta]
pub async fn connections_rule_save(
    manager: State<'_, Arc<MeetingSessionManager>>,
    mut rule: AutoSendRule,
) -> Result<(), String> {
    // The rule ID can already belong to a different destination.
    let _guard = operation_gate().administration.write().await;
    uuid(&rule.id)?;
    uuid(&rule.connection_id)?;
    let store = manager
        .store()
        .await
        .map_err(|_| "The meeting library is unavailable.")?;
    selected(&store, &rule.connection_id)?;
    match &rule.scope {
        SendScope::All => {}
        SendScope::Series(key)
            if !store
                .automation_roster()
                .map_err(store_error)?
                .series
                .iter()
                .any(|series| series.series_key == *key) =>
        {
            return Err("Choose a recorded meeting series.".into())
        }
        SendScope::Folder(id) => {
            uuid(id)?;
            if !store
                .meeting_folders()
                .map_err(store_error)?
                .iter()
                .any(|f| f.folder_id.uuid().to_string() == *id)
            {
                return Err("Choose an existing folder.".into());
            }
        }
        _ => {}
    }
    store.save_connection_rule(&mut rule).map_err(store_error)
}

#[tauri::command]
#[specta::specta]
pub async fn connections_rule_delete(
    manager: State<'_, Arc<MeetingSessionManager>>,
    rule_id: String,
) -> Result<(), String> {
    let store = manager
        .store()
        .await
        .map_err(|_| "The meeting library is unavailable.")?;
    delete_rule(operation_gate(), &store, &rule_id).await
}

async fn delete_rule(
    gate: &OperationGate,
    store: &MeetingStore,
    rule_id: &str,
) -> Result<(), String> {
    let _guard = gate.administration.write().await;
    store.delete_connection_rule(rule_id)
        .map_err(store_error)
}

#[tauri::command]
#[specta::specta]
pub async fn connections_send_notes(
    app: AppHandle,
    manager: State<'_, Arc<MeetingSessionManager>>,
    request: SendNotesRequest,
) -> Result<SendReceipt, String> {
    let store = manager
        .store()
        .await
        .map_err(|_| "The meeting library is unavailable.")?;
    send_notes(&app, &store, &request, None).await
}

#[tauri::command]
#[specta::specta]
pub async fn connections_undo_send(
    app: AppHandle,
    manager: State<'_, Arc<MeetingSessionManager>>,
    receipt_id: String,
) -> Result<(), String> {
    let store = manager
        .store()
        .await
        .map_err(|_| "The meeting library is unavailable.")?;
    undo_send(&app, &store, &receipt_id).await
}

#[tauri::command]
#[specta::specta]
pub async fn connections_edit_chat_action(
    manager: State<'_, crate::agent_panel::AgentPanelManager>,
    request: crate::agent_panel::AgentPanelActionRequestV1,
    action: crate::agent_panel::protocol::SonaChatActionV1,
) -> Result<crate::agent_panel::AgentPanelTurnStatusV1, crate::agent_panel::AgentPanelCommandErrorV1>
{
    manager.edit_action(request, action).await
}

#[tauri::command]
#[specta::specta]
pub async fn connections_preview_notes(
    manager: State<'_, Arc<MeetingSessionManager>>,
    session_id: MeetingSessionId,
) -> Result<ConnectionNotesPreview, String> {
    let store = manager
        .store()
        .await
        .map_err(|_| "The meeting library is unavailable.")?;
    let document = store
        .read_connection_notes(|read| notes(read, session_id, None))
        .map_err(store_error)??;
    Ok(ConnectionNotesPreview {
        title: document.title,
        notes: document.notes,
    })
}
