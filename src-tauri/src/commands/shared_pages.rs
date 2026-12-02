use crate::meeting::session::MeetingSessionManager;
use crate::meeting::store::MeetingStore;
use crate::shared_pages::{
    self, Draft, DraftEntry, Paths, ShareRecord, ShareState, SharedPagesErrorCode, SharedPreview,
    SiteSettings,
};
use serde::{Deserialize, Serialize};
use specta::Type;
use std::sync::Arc;
use tauri::{AppHandle, State};

#[derive(Clone, Debug, Deserialize, Type)]
pub struct SharedDraftRequest {
    pub meeting_id: String,
    #[serde(default)]
    pub fresh: bool,
}

#[derive(Clone, Debug, Deserialize, Type)]
pub struct SharedDraftBody {
    pub draft: Draft,
}

#[derive(Clone, Debug, Deserialize, Type)]
#[serde(untagged)]
pub enum SharedPreviewRequest {
    Render {
        draft: Box<Draft>,
        preview_owner: Option<uuid::Uuid>,
    },
    Release {
        release: uuid::Uuid,
    },
}

#[derive(Clone, Debug, Deserialize, Type)]
pub struct SharedPublishRequest {
    pub draft: Draft,
    pub moment_digest: Option<String>,
}

#[derive(Clone, Debug, Deserialize, Type)]
pub struct SharedRevokeRequest {
    pub slug: String,
}

#[derive(Clone, Debug, Serialize, Type)]
pub struct SharedEmpty {}

fn paths(app: &AppHandle) -> Result<Paths, SharedPagesErrorCode> {
    crate::portable::app_data_dir(app)
        .map(|dir| Paths::new(&dir))
        .map_err(|_| SharedPagesErrorCode::Failed)
}

/// The meeting store when meetings are open; a saved draft needs none.
async fn meetings(manager: &MeetingSessionManager) -> Option<Arc<MeetingStore>> {
    manager.store().await.ok()
}

async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> Result<T, shared_pages::SharedPagesError> + Send + 'static,
) -> Result<T, SharedPagesErrorCode> {
    tauri::async_runtime::spawn_blocking(work)
        .await
        .map_err(|_| SharedPagesErrorCode::Failed)?
        .map_err(|error| error.code)
}

#[tauri::command]
#[specta::specta]
pub async fn shared_draft(
    app: AppHandle,
    manager: State<'_, Arc<MeetingSessionManager>>,
    request: SharedDraftRequest,
) -> Result<Draft, SharedPagesErrorCode> {
    let paths = paths(&app)?;
    let id = shared_pages::meeting_id(&request.meeting_id).map_err(|error| error.code)?;
    let store = meetings(&manager).await;
    blocking(move || {
        if request.fresh {
            shared_pages::fresh_draft(store.as_deref(), id)
        } else {
            shared_pages::draft(&paths, store.as_deref(), id)
        }
    })
    .await
}

#[tauri::command]
#[specta::specta]
pub async fn shared_draft_save(
    app: AppHandle,
    manager: State<'_, Arc<MeetingSessionManager>>,
    request: SharedDraftBody,
) -> Result<Draft, SharedPagesErrorCode> {
    let paths = paths(&app)?;
    let store = meetings(&manager).await;
    blocking(move || shared_pages::save_draft(&paths, store.as_deref(), &request.draft)).await
}

#[tauri::command]
#[specta::specta]
pub async fn shared_draft_discard(
    app: AppHandle,
    request: SharedDraftRequest,
) -> Result<SharedEmpty, SharedPagesErrorCode> {
    let paths = paths(&app)?;
    blocking(move || shared_pages::discard_draft(&paths, &request.meeting_id))
        .await
        .map(|()| SharedEmpty {})
}

#[derive(Clone, Debug, Serialize, Type)]
pub struct SharedRecapAnswer {
    pub paragraphs: Vec<String>,
}

/// Summary paragraphs for someone who was not in the meeting, written by
/// the engine this meeting's series allows.
#[tauri::command]
#[specta::specta]
pub async fn shared_draft_recap(
    manager: State<'_, Arc<MeetingSessionManager>>,
    request: SharedDraftBody,
) -> Result<SharedRecapAnswer, SharedPagesErrorCode> {
    let store = meetings(&manager)
        .await
        .ok_or(SharedPagesErrorCode::NoStore)?;
    let meetings = Arc::clone(manager.inner());
    let draft = request.draft;
    blocking(move || shared_pages::recap(&store, meetings.processing(), &draft))
        .await
        .map(|paragraphs| SharedRecapAnswer { paragraphs })
}

#[tauri::command]
#[specta::specta]
pub async fn shared_drafts(app: AppHandle) -> Result<Vec<DraftEntry>, SharedPagesErrorCode> {
    let paths = paths(&app)?;
    blocking(move || shared_pages::drafts(&paths)).await
}

#[tauri::command]
#[specta::specta]
pub async fn shared_preview(
    app: AppHandle,
    manager: State<'_, Arc<MeetingSessionManager>>,
    request: SharedPreviewRequest,
) -> Result<Option<SharedPreview>, SharedPagesErrorCode> {
    let paths = paths(&app)?;
    let store = meetings(&manager).await;
    blocking(move || match request {
        SharedPreviewRequest::Render {
            draft,
            preview_owner,
        } => shared_pages::preview(&paths, store.as_deref(), &draft, preview_owner).map(Some),
        SharedPreviewRequest::Release { release } => {
            if let Some(store) = store {
                store.release_moment_preview(release).map_err(|_| {
                    shared_pages::SharedPagesError::new(
                        SharedPagesErrorCode::Failed,
                        "The moment preview could not be cleared.",
                    )
                })?;
            }
            Ok(None)
        }
    })
    .await
}

/// Publishes one meeting's page. Only the share sheet's Share button sends
/// this; it answers once the page is live, or still publishing after four
/// minutes of checking.
#[tauri::command]
#[specta::specta]
pub async fn shared_publish(
    app: AppHandle,
    manager: State<'_, Arc<MeetingSessionManager>>,
    request: SharedPublishRequest,
) -> Result<ShareRecord, SharedPagesErrorCode> {
    let paths = paths(&app)?;
    let store = meetings(&manager).await;
    let pushed = {
        let paths = paths.clone();
        blocking(move || request.submit(&paths, store.as_deref())).await?
    };
    shared_pages::settle(&paths, &pushed.slug, ShareState::Live)
        .await
        .map_err(|error| error.code)
}

impl SharedPublishRequest {
    fn submit(
        self,
        paths: &Paths,
        store: Option<&MeetingStore>,
    ) -> Result<ShareRecord, shared_pages::SharedPagesError> {
        let draft = self.draft;
        match (draft.moment, self.moment_digest.as_deref()) {
            (Some(_), Some(digest)) => {
                return shared_pages::publish_moment(paths, store, &draft, digest)
            }
            (Some(_), None) | (None, Some(_)) => return Err(shared_pages::moment_changed()),
            (None, None) => {}
        }
        let audio = shared_pages::draft_audio(paths, store, &draft)?;
        let record = shared_pages::publish(paths, store, &draft, audio.as_deref())?;
        if record.for_person.is_some() {
            shared_pages::reset_published_draft(paths, &draft.meeting_id);
        } else {
            shared_pages::forget_published_draft(paths, &draft.meeting_id);
        }
        Ok(record)
    }
}

#[tauri::command]
#[specta::specta]
pub async fn shared_list(app: AppHandle) -> Result<Vec<ShareRecord>, SharedPagesErrorCode> {
    let paths = paths(&app)?;
    shared_pages::list(&paths).await.map_err(|error| error.code)
}

#[tauri::command]
#[specta::specta]
pub async fn shared_revoke(
    app: AppHandle,
    request: SharedRevokeRequest,
) -> Result<ShareRecord, SharedPagesErrorCode> {
    let paths = paths(&app)?;
    let removing = {
        let paths = paths.clone();
        blocking(move || shared_pages::revoke(&paths, &request.slug)).await?
    };
    if removing.state != ShareState::Removing {
        return Ok(removing);
    }
    shared_pages::settle(&paths, &removing.slug, ShareState::Removed)
        .await
        .map_err(|error| error.code)
}

#[tauri::command]
#[specta::specta]
pub async fn shared_site_get(app: AppHandle) -> Result<Option<SiteSettings>, SharedPagesErrorCode> {
    let paths = paths(&app)?;
    blocking(move || paths.site()).await
}

#[tauri::command]
#[specta::specta]
pub async fn shared_site_set(
    app: AppHandle,
    request: SiteSettings,
) -> Result<SiteSettings, SharedPagesErrorCode> {
    let paths = paths(&app)?;
    blocking(move || shared_pages::set_site(&paths, request)).await
}

#[cfg(test)]
mod tests {
    use super::{Paths, SharedPagesErrorCode, SharedPublishRequest};

    #[test]
    fn native_moment_publish_requires_matching_review_argument_shape() {
        let directory = tempfile::tempdir().unwrap();
        let paths = Paths::new(directory.path());
        let mut payload = serde_json::json!({
            "draft": {
                "version": 1,
                "meeting_id": "6f1c2a4e-0000-4000-8000-000000000001",
                "include": crate::shared_pages::Include::default(),
                "speakers": "names",
                "content": {
                    "title": "Synthetic",
                    "summary": [],
                    "decisions": [],
                    "action_items": [],
                    "notes": [],
                    "speakers": [],
                    "transcript": []
                },
                "audio_available": false,
                "moment": { "first": 1, "last": 2 }
            }
        });
        let request: SharedPublishRequest = serde_json::from_value(payload.clone()).unwrap();
        assert_eq!(
            request.submit(&paths, None).unwrap_err().code,
            SharedPagesErrorCode::MomentChanged
        );
        payload["draft"]["moment"] = serde_json::Value::Null;
        payload["moment_digest"] = serde_json::json!("stale-moment-review");
        let request: SharedPublishRequest = serde_json::from_value(payload).unwrap();
        assert_eq!(
            request.submit(&paths, None).unwrap_err().code,
            SharedPagesErrorCode::MomentChanged
        );
    }
}
