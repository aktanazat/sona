use super::super::client::{UploadCommittedResponse, UploadCreatedResponse};
use super::{
    base64_url_encode, credentials, map_store_error, random_array, random_opaque_id,
    seal_object_revision_payload, sha256_base64url, sign_canonical_upload_envelope,
    stable_idempotency_value, CanonicalUploadEnvelopeInput, CloudAccess, CloudClient,
    CloudClientError, CloudCredentials, CloudErrorCode, CloudHead, CloudRuntimeError,
    CloudSyncRuntime, IdempotencyKey, ObjectContentKind, ObjectRevisionCryptoContext,
    ObjectUploadPlan, UploadChunk, UploadChunkPlan, UploadKind,
};
use futures_util::{stream, StreamExt, TryStreamExt};
use serde::{Deserialize, Serialize};

// Match the phone's window: at most three independent chunk PUTs per revision.
const CHUNKS_IN_FLIGHT: usize = 3;

/// One object revision sealed and waiting to upload. Sealed payloads include
/// their nonces and are persisted before the first request, so a retry sends
/// the same bytes instead of resealing a revision.
#[derive(Clone, Serialize, Deserialize)]
pub(super) struct StagedRevision {
    pub(super) object_id: String,
    pub(super) revision_id: String,
    pub(super) upload_id: String,
    pub(super) base_revision_id: Option<String>,
    pub(super) manifest: Vec<u8>,
    pub(super) chunks: Vec<Vec<u8>>,
}

/// How an upload of a staged revision ended without committing.
pub(super) enum UploadRefused {
    /// The service will never take these bytes: the base revision moved, the
    /// upload is gone or was purged, or its key already holds other bytes.
    /// The caller drops the staged revision and stages again from the
    /// current head, under new ids.
    Restage(CloudRuntimeError),
    /// Anything else; the same staged bytes are retried later.
    Retry(CloudRuntimeError),
}

pub(super) fn stage(
    access: &CloudAccess,
    source_format: &str,
    object_id: String,
    manifest_plaintext: &[u8],
    chunk_plaintexts: &[&[u8]],
) -> Result<StagedRevision, CloudRuntimeError> {
    let revision_id = random_opaque_id()?;
    let total =
        u64::try_from(chunk_plaintexts.len()).map_err(|_| CloudRuntimeError::IntegrityFailure)?;
    let context = ObjectRevisionCryptoContext {
        vault_id: &access.state.vault_id,
        object_id: &object_id,
        revision_id: &revision_id,
        index: 0,
        total,
        content_kind: ObjectContentKind::Manifest,
        source_format,
    };
    let manifest = seal_object_revision_payload(
        &*access.keys.vault_root,
        &context,
        &random_array::<12>()?,
        manifest_plaintext,
    )
    .map_err(|_| CloudRuntimeError::IntegrityFailure)?;
    let mut chunks = Vec::with_capacity(chunk_plaintexts.len());
    for (index, chunk) in chunk_plaintexts.iter().enumerate() {
        let index = u64::try_from(index).map_err(|_| CloudRuntimeError::IntegrityFailure)?;
        let context = ObjectRevisionCryptoContext {
            index,
            content_kind: ObjectContentKind::Chunk,
            ..context
        };
        chunks.push(
            seal_object_revision_payload(
                &*access.keys.vault_root,
                &context,
                &random_array::<12>()?,
                chunk,
            )
            .map_err(|_| CloudRuntimeError::IntegrityFailure)?,
        );
    }
    let base_revision_id = access
        .store
        .cloud_head(&object_id)
        .map_err(map_store_error)?
        .and_then(|head| head.remote_revision_id);
    Ok(StagedRevision {
        object_id,
        revision_id,
        upload_id: random_opaque_id()?,
        base_revision_id,
        manifest,
        chunks,
    })
}

/// Upload, commit and record the head of a staged revision. The upload takes
/// ownership of its chunk buffers; the caller's persisted copy keeps them.
pub(super) async fn upload(
    runtime: &CloudSyncRuntime,
    access: &CloudAccess,
    source_format: &str,
    staged: &mut StagedRevision,
) -> Result<(), UploadRefused> {
    let retry = UploadRefused::Retry;
    let chunks: Vec<UploadChunkPlan> = staged
        .chunks
        .iter()
        .enumerate()
        .map(|(index, bytes)| {
            Ok(UploadChunkPlan {
                index: u32::try_from(index).map_err(|_| CloudRuntimeError::IntegrityFailure)?,
                size: u64::try_from(bytes.len())
                    .map_err(|_| CloudRuntimeError::IntegrityFailure)?,
                sha256: sha256_base64url(bytes),
            })
        })
        .collect::<Result<_, CloudRuntimeError>>()
        .map_err(retry)?;
    let descriptors: Vec<UploadChunk<'_>> = chunks
        .iter()
        .map(|chunk| UploadChunk {
            index: u64::from(chunk.index),
            size: chunk.size,
            sha256: &chunk.sha256,
        })
        .collect();
    let manifest_digest = sha256_base64url(&staged.manifest);
    let total_bytes = chunks.iter().map(|chunk| chunk.size).sum();
    let signature = sign_canonical_upload_envelope(
        &CanonicalUploadEnvelopeInput {
            vault_id: &access.state.vault_id,
            kind: UploadKind::Object,
            object_id: Some(&staged.object_id),
            revision_id: Some(&staged.revision_id),
            base_revision_id: staged.base_revision_id.as_deref(),
            share_id: None,
            manifest_digest: &manifest_digest,
            crypto_version: 1,
            total_bytes,
            chunks: &descriptors,
        },
        &*access.keys.signing_seed,
    )
    .map_err(|_| retry(CloudRuntimeError::IntegrityFailure))?;
    let plan = ObjectUploadPlan {
        version: 1,
        crypto_version: 1,
        upload_id: staged.upload_id.clone(),
        object_id: staged.object_id.clone(),
        revision_id: staged.revision_id.clone(),
        base_revision_id: staged.base_revision_id.clone(),
        manifest: base64_url_encode(&staged.manifest),
        manifest_sha256: manifest_digest,
        chunk_count: u32::try_from(chunks.len())
            .map_err(|_| retry(CloudRuntimeError::IntegrityFailure))?,
        chunks,
        total_bytes,
        writer_signature: base64_url_encode(&signature),
    };
    let key = |operation: &str| {
        IdempotencyKey::new(stable_idempotency_value(&[
            source_format,
            &plan.upload_id,
            operation,
        ]))
        .map_err(|error| retry(CloudRuntimeError::Client(error)))
    };
    let credentials = credentials(access).map_err(retry)?;
    runtime
        .require_request_permission(&access.state)
        .map_err(retry)?;
    let created = access
        .client
        .create_object_upload(&credentials, &key("create")?, &plan)
        .await;
    runtime.persist_clock(&access.store, &access.client);
    let sent = complete_upload(
        &access.client,
        &credentials,
        &key,
        || runtime.require_request_permission(&access.state),
        created.map_err(refused)?,
        &staged.upload_id,
        &mut staged.chunks,
    )
    .await;
    let committed = match sent {
        Err(UploadRefused::Restage(error)) => {
            if let CloudRuntimeError::Client(CloudClientError::Api(api)) = &error {
                if leaves_session_open(&api.code) && runtime.request_permitted(&access.state) {
                    cancel(access, &credentials, &key("cancel")?, &staged.upload_id).await;
                }
            }
            return Err(UploadRefused::Restage(error));
        }
        other => other?,
    };
    if committed.state != "committed"
        || committed.upload_id != staged.upload_id
        || committed.revision_id.as_deref() != Some(&staged.revision_id)
        || committed.share_id.is_some()
    {
        return Err(retry(CloudRuntimeError::IntegrityFailure));
    }
    access
        .store
        .upsert_cloud_head(&CloudHead {
            object_id: staged.object_id.clone(),
            source_session_id: None,
            remote_revision_id: Some(staged.revision_id.clone()),
            tombstone: false,
            acknowledged_revision_id: Some(staged.revision_id.clone()),
            change_sequence: committed.change_sequence.unwrap_or(0),
        })
        .map_err(|error| retry(map_store_error(error)))
}

async fn complete_upload(
    client: &CloudClient,
    credentials: &CloudCredentials<'_>,
    key: &impl Fn(&str) -> Result<IdempotencyKey, UploadRefused>,
    require_permission: impl Fn() -> Result<(), CloudRuntimeError>,
    created: UploadCreatedResponse,
    upload_id: &str,
    chunks: &mut Vec<Vec<u8>>,
) -> Result<UploadCommittedResponse, UploadRefused> {
    let integrity = || UploadRefused::Retry(CloudRuntimeError::IntegrityFailure);
    if created.upload_id != upload_id || created.share_id.is_some() {
        return Err(integrity());
    }
    let chunk_count = u32::try_from(chunks.len()).map_err(|_| integrity())?;
    let mut accepted = created.accepted_indexes;
    accepted.sort_unstable();
    if accepted.windows(2).any(|pair| pair[0] == pair[1])
        || accepted.last().is_some_and(|&index| index >= chunk_count)
    {
        return Err(integrity());
    }
    match created.state.as_str() {
        "active" => {
            let require_permission = &require_permission;
            let mut accepted = accepted.into_iter().peekable();
            let pending = (0_u32..)
                .zip(std::mem::take(chunks))
                .filter(move |(index, _): &(u32, Vec<u8>)| accepted.next_if_eq(index).is_none());
            // Dropping the buffer on failure drops the other in-flight requests;
            // no detached sender can keep filling the window or reach commit.
            stream::iter(pending)
                .map(|(index, bytes)| async move {
                    let key = key(&format!("chunk-{index}"))?;
                    require_permission().map_err(UploadRefused::Retry)?;
                    let response = client
                        .upload_chunk(credentials, &key, upload_id, index, bytes)
                        .await
                        .map_err(refused)?;
                    if response.upload_id != upload_id
                        || response.index != index
                        || !response.accepted
                    {
                        return Err(integrity());
                    }
                    Ok(())
                })
                .buffer_unordered(CHUNKS_IN_FLIGHT)
                .try_collect::<()>()
                .await?;
        }
        "committed" => {}
        _ => return Err(UploadRefused::Restage(CloudRuntimeError::Deferred)),
    }
    let key = key("commit")?;
    require_permission().map_err(UploadRefused::Retry)?;
    client
        .commit_upload(credentials, &key, upload_id)
        .await
        .map_err(refused)
}

fn refused(error: CloudClientError) -> UploadRefused {
    let restage = matches!(&error, CloudClientError::Api(api) if restages(&api.code));
    let error = CloudRuntimeError::Client(error);
    if restage {
        UploadRefused::Restage(error)
    } else {
        UploadRefused::Retry(error)
    }
}

/// Refusals the same bytes can never get past: for a claim, stale means
/// another writer created the object first; a purged session answers
/// upload_incomplete.
fn restages(code: &CloudErrorCode) -> bool {
    matches!(
        code,
        CloudErrorCode::NotFound
            | CloudErrorCode::StaleRevision
            | CloudErrorCode::UploadIncomplete
            | CloudErrorCode::IdempotencyConflict
    )
}

/// Whether a refused upload's session is still open on the service: a
/// stale base or a conflicting key leaves it active until it expires, and
/// open sessions count against the vault's limit. A purged or missing one
/// is already gone.
fn leaves_session_open(code: &CloudErrorCode) -> bool {
    matches!(
        code,
        CloudErrorCode::StaleRevision | CloudErrorCode::IdempotencyConflict
    )
}

/// Close an abandoned session. Best effort: a refusal leaves it to expire.
async fn cancel(
    access: &CloudAccess,
    credentials: &CloudCredentials<'_>,
    key: &IdempotencyKey,
    upload_id: &str,
) {
    match access
        .client
        .cancel_upload(credentials, key, upload_id)
        .await
    {
        Ok(cancelled) if cancelled.upload_id == upload_id && cancelled.state == "cancelled" => {}
        Ok(_) => log::warn!("The service did not cancel an abandoned upload"),
        Err(error) => log::warn!("An abandoned upload was not cancelled: {error:?}"),
    }
}

#[cfg(test)]
mod tests {
    use std::{cell::Cell, time::Duration};

    use tokio::{
        io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
        net::{TcpListener, TcpStream},
        time::timeout,
    };

    use super::*;

    const UPLOAD_ID: &str = "test_upload_12345";
    const REVISION_ID: &str = "test_revision_123";
    const TRANSFER_DEADLINE: Duration = Duration::from_secs(5);

    async fn worker() -> (TcpListener, CloudClient) {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind Worker");
        let endpoint = format!("http://{}", listener.local_addr().expect("Worker address"));
        (listener, CloudClient::new(&endpoint).expect("Worker client"))
    }

    fn credentials() -> CloudCredentials<'static> {
        CloudCredentials::new("test_vault_12345", "test_device_12345", &[7; 32])
            .expect("test credentials")
    }

    fn key(operation: &str) -> Result<IdempotencyKey, UploadRefused> {
        IdempotencyKey::new(stable_idempotency_value(&[UPLOAD_ID, operation])).map_err(refused)
    }

    fn created(accepted_indexes: Vec<u32>) -> UploadCreatedResponse {
        UploadCreatedResponse {
            upload_id: UPLOAD_ID.into(),
            state: "active".into(),
            accepted_indexes,
            share_id: None,
        }
    }

    async fn request(listener: &TcpListener) -> (String, TcpStream) {
        let (socket, _) = listener.accept().await.expect("accept request");
        let mut socket = BufReader::new(socket);
        let mut line = String::new();
        socket.read_line(&mut line).await.expect("request line");
        let mut header = String::new();
        let mut length = 0;
        loop {
            header.clear();
            let count = socket.read_line(&mut header).await.expect("request header");
            assert_ne!(count, 0, "headers truncated");
            if header == "\r\n" {
                break;
            }
            let (name, value) = header.split_once(':').expect("header separator");
            if name.eq_ignore_ascii_case("content-length") {
                length = value.trim().parse().expect("content length");
            }
        }
        socket
            .read_exact(&mut vec![0; length])
            .await
            .expect("request body");
        (line, socket.into_inner())
    }

    async fn chunk(listener: &TcpListener) -> (u32, TcpStream) {
        let (line, socket) = request(listener).await;
        let prefix = format!("PUT /v1/uploads/{UPLOAD_ID}/chunks/");
        let (index, _) = line
            .strip_prefix(&prefix)
            .and_then(|suffix| suffix.split_once(' '))
            .expect("expected chunk PUT");
        (index.parse().expect("chunk index"), socket)
    }

    async fn first_window(listener: &TcpListener) -> Vec<(u32, TcpStream)> {
        let mut window = Vec::new();
        for _ in 0..3 {
            window.push(chunk(listener).await);
        }
        window.sort_by_key(|(index, _)| *index);
        window
    }

    async fn respond(mut socket: TcpStream, body: &str) {
        let length = body.len();
        let response = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json; charset=utf-8\r\n\
             Content-Length: {length}\r\nConnection: close\r\n\r\n{body}"
        );
        socket
            .write_all(response.as_bytes())
            .await
            .expect("write response");
        socket.shutdown().await.expect("close response");
    }

    async fn accept_chunk(socket: TcpStream, index: u32) {
        respond(
            socket,
            &format!(r#"{{"upload_id":"{UPLOAD_ID}","index":{index},"accepted":true}}"#),
        )
        .await;
    }

    #[tokio::test]
    async fn missing_chunks_fill_three_slots_and_commit_waits_for_the_last_acknowledgment() {
        let (listener, client) = worker().await;
        let mut bytes = vec![vec![7; 32]; 6];
        let credentials = credentials();
        let started = Cell::new(0);
        let released = Cell::new(0);
        let send = complete_upload(
            &client,
            &credentials,
            &key,
            || {
                started.set(started.get() + 1);
                assert!(
                    started.get() <= released.get() + 3,
                    "more than three outstanding writes"
                );
                if started.get() == 6 {
                    assert_eq!(released.get(), 5, "commit started before every chunk receipt");
                }
                Ok(())
            },
            created(vec![1]),
            UPLOAD_ID,
            &mut bytes,
        );
        let service = async {
            let mut window = first_window(&listener).await;
            assert_eq!(
                window.iter().map(|(index, _)| *index).collect::<Vec<_>>(),
                [0, 2, 3]
            );
            let (held_index, held) = window.remove(0);
            for ((index, socket), expected_next) in window.into_iter().rev().zip([4, 5]) {
                released.set(released.get() + 1);
                accept_chunk(socket, index).await;
                let (next, socket) = chunk(&listener).await;
                assert_eq!(next, expected_next);
                released.set(released.get() + 1);
                accept_chunk(socket, next).await;
            }
            assert_eq!(started.get(), 5);
            released.set(released.get() + 1);
            accept_chunk(held, held_index).await;
            let (line, socket) = request(&listener).await;
            assert_eq!(
                line,
                format!("POST /v1/uploads/{UPLOAD_ID}/commit HTTP/1.1\r\n")
            );
            respond(
                socket,
                &format!(
                    r#"{{"upload_id":"{UPLOAD_ID}","state":"committed","revision_id":"{REVISION_ID}"}}"#
                ),
            )
            .await;
        };
        let (result, ()) = timeout(TRANSFER_DEADLINE, async { tokio::join!(send, service) })
            .await
            .expect("finish transfer");
        assert!(matches!(result, Ok(receipt) if receipt.revision_id.as_deref() == Some(REVISION_ID)));
        assert_eq!(started.get(), 6, "five PUTs and one commit after create");
    }

    #[tokio::test]
    async fn duplicate_or_out_of_range_accepted_indexes_stop_before_any_write() {
        let (_, client) = worker().await;
        for indexes in [vec![1, 1], vec![2]] {
            let result = complete_upload(
                &client,
                &credentials(),
                &key,
                || panic!("invalid accepted indexes must stop before a request"),
                created(indexes),
                UPLOAD_ID,
                &mut vec![vec![7; 32]; 2],
            )
            .await;
            assert!(matches!(
                result,
                Err(UploadRefused::Retry(CloudRuntimeError::IntegrityFailure))
            ));
        }
    }

    #[tokio::test]
    async fn a_mismatched_chunk_receipt_stops_without_refilling_or_committing() {
        let (listener, client) = worker().await;
        let credentials = credentials();
        let mut bytes = vec![vec![7; 32]; 5];
        let started = Cell::new(0);
        let send = complete_upload(
            &client,
            &credentials,
            &key,
            || {
                started.set(started.get() + 1);
                assert!(started.get() <= 3, "unexpected write after the rejected receipt");
                Ok(())
            },
            created(vec![]),
            UPLOAD_ID,
            &mut bytes,
        );
        let service = async {
            let mut window = first_window(&listener).await;
            let (_, socket) = window.pop().expect("third chunk");
            accept_chunk(socket, 0).await;
            window
        };
        let (result, _unanswered) = timeout(TRANSFER_DEADLINE, async { tokio::join!(send, service) })
            .await
            .expect("return without waiting for the other chunk replies");
        assert!(matches!(
            result,
            Err(UploadRefused::Retry(CloudRuntimeError::IntegrityFailure))
        ));
    }

    #[tokio::test]
    async fn revocation_during_chunk_upload_stops_unstarted_writes() {
        let (listener, client) = worker().await;
        let credentials = credentials();
        let mut bytes = vec![vec![7; 32]; 5];
        let allowed = Cell::new(true);
        let send = complete_upload(
            &client,
            &credentials,
            &key,
            || {
                if allowed.get() {
                    Ok(())
                } else {
                    Err(CloudRuntimeError::Deferred)
                }
            },
            created(vec![]),
            UPLOAD_ID,
            &mut bytes,
        );
        let service = async {
            let mut window = first_window(&listener).await;
            allowed.set(false);
            let (index, socket) = window.pop().expect("third chunk");
            accept_chunk(socket, index).await;
            window
        };
        let (result, _unanswered) = timeout(TRANSFER_DEADLINE, async { tokio::join!(send, service) })
            .await
            .expect("return after revocation");
        assert!(matches!(
            result,
            Err(UploadRefused::Retry(CloudRuntimeError::Deferred))
        ));
    }

    #[tokio::test]
    async fn dropping_a_transfer_with_unanswered_chunks_does_not_start_more_writes() {
        let (listener, client) = worker().await;
        let credentials = credentials();
        let mut bytes = vec![vec![7; 32]; 5];
        let started = Cell::new(0);
        let send = complete_upload(
            &client,
            &credentials,
            &key,
            || {
                started.set(started.get() + 1);
                assert!(started.get() <= 3, "unexpected write after cancellation");
                Ok(())
            },
            created(vec![]),
            UPLOAD_ID,
            &mut bytes,
        );
        let _unanswered = timeout(TRANSFER_DEADLINE, async {
            tokio::select! {
                _ = send => panic!("transfer completed without any chunk receipts"),
                window = first_window(&listener) => window,
            }
        })
        .await
        .expect("first window is pending");
        assert_eq!(started.get(), 3);
    }

    #[test]
    fn a_purged_or_conflicting_upload_is_staged_again() {
        assert!(restages(&CloudErrorCode::UploadIncomplete));
        assert!(restages(&CloudErrorCode::IdempotencyConflict));
        assert!(restages(&CloudErrorCode::StaleRevision));
        assert!(!restages(&CloudErrorCode::QuotaExceeded));
    }

    #[test]
    fn a_refused_session_still_open_is_cancelled_and_a_purged_one_is_not() {
        assert!(leaves_session_open(&CloudErrorCode::StaleRevision));
        assert!(leaves_session_open(&CloudErrorCode::IdempotencyConflict));
        assert!(!leaves_session_open(&CloudErrorCode::UploadIncomplete));
        assert!(!leaves_session_open(&CloudErrorCode::NotFound));
    }
}
