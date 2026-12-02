//! Shared meeting pages: one encrypted page per meeting on his own site.
//!
//! Nothing here runs on its own. A page goes out only from `publish`, which
//! the share sheet's button and `sona share --confirm` reach; agents can
//! build, save and preview drafts. The page is sealed on the Mac with the
//! shared-link envelope and its key travels only in the link's fragment.

mod audio;
mod checks;
mod content;
mod git;
mod registry;
mod site;
#[cfg(test)]
mod tests;

use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::Duration;

use chrono::Utc;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use specta::Type;

use crate::cloud_sync::crypto::{
    base64_url_encode, seal_share_payload, SharePayloadContext, SharePayloadDomain,
};
use crate::meeting::analytics::MeetingNotesTemplate;
use crate::meeting::processing;
use crate::meeting::processing::MeetingProcessingService;
use crate::meeting::store::{MeetingStore, StoreError};
use crate::meeting::types::{MeetingPhase, MeetingReviewSnapshot, MeetingSessionId};
use crate::query::KeptLocal;
pub(crate) use audio::draft_audio_path;
pub(crate) use checks::{check_page, people_names};

pub use checks::ShareCheck;
pub(crate) use content::{Draft, ExpiresInDays, Include, Moment, Page, PageSummary, SpeakerMode};
pub(crate) use registry::MomentPreviewFiles;
pub(crate) use registry::{DraftEntry, Paths, ShareRecord, ShareState, SiteSettings};

use content::BuiltPage;
use registry::rfc3339;
use site::Change;

const MAX_TREE_BYTES: u64 = 900 * 1000 * 1000;
const POLL_EVERY: Duration = Duration::from_secs(5);
const POLL_FOR: Duration = Duration::from_secs(4 * 60);
const PROBE_TIMEOUT: Duration = Duration::from_secs(15);
const UNTITLED: &str = "Meeting notes";

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize, Type)]
#[serde(rename_all = "snake_case")]
pub enum SharedPagesErrorCode {
    SiteNotSetUp,
    MeetingNotFound,
    TooLarge,
    AudioUnavailable,
    PushFailed,
    NotFound,
    Locked,
    RemoteNotSonaSite,
    InvalidDraft,
    InvalidMoment,
    MomentOverlap,
    MomentChanged,
    /// The page is for one person, but none of its action items are theirs.
    NoItemsForPerson,
    Unavailable,
    Failed,
    /// No meeting store is open, so the page's notes cannot be rewritten.
    NoStore,
    /// No text engine is available to rewrite the summary.
    NoEngine,
    /// The meeting is still recording; its notes are not final.
    Recording,
}

pub(crate) use SharedPagesErrorCode as Code;

#[derive(Clone, Debug)]
pub(crate) struct SharedPagesError {
    pub code: Code,
    pub message: String,
}

impl SharedPagesError {
    pub(crate) fn new(code: Code, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }
}

type Result<T, E = SharedPagesError> = std::result::Result<T, E>;

/// The meeting a draft is built from, or `None` where meetings cannot be
/// opened; a saved draft never needs one.
pub(crate) type Meetings<'a> = Option<&'a MeetingStore>;

pub(crate) fn meeting_id(value: &str) -> Result<MeetingSessionId> {
    uuid::Uuid::parse_str(value.trim())
        .map(MeetingSessionId::from_uuid)
        .map_err(|_| SharedPagesError::new(Code::MeetingNotFound, "No meeting has that id."))
}

/// The saved draft for a meeting, else one built from the meeting.
pub(crate) fn draft(paths: &Paths, meetings: Meetings<'_>, id: MeetingSessionId) -> Result<Draft> {
    ensure_shareable(meetings, id)?;
    if let Some(draft) = paths.draft::<Draft>(&id.uuid().to_string())? {
        return Ok(draft);
    }
    read_draft(meetings, id)
}

pub(crate) fn fresh_draft(meetings: Meetings<'_>, id: MeetingSessionId) -> Result<Draft> {
    ensure_shareable(meetings, id)?;
    read_draft(meetings, id)
}

fn read_draft(meetings: Meetings<'_>, id: MeetingSessionId) -> Result<Draft> {
    let store = meetings.ok_or_else(meeting_not_found)?;
    let review = store.review_snapshot(id).map_err(store_error)?;
    let notes = store
        .user_notes(id, MeetingNotesTemplate::default().into())
        .map_err(store_error)?;
    let audio_available = review.session.audio_purged_at_utc_ms.is_none()
        && review
            .tracks
            .iter()
            .any(|track| track.durable_record_count > 0);
    Ok(content::draft_from_meeting(
        &review,
        &notes.body,
        audio_available,
    ))
}

/// Saves `draft`, exporting the recording the first time audio is included.
pub(crate) fn save_draft(paths: &Paths, meetings: Meetings<'_>, draft: &Draft) -> Result<Draft> {
    check_draft(draft)?;
    if draft.moment.is_none() {
        draft_audio(paths, meetings, draft)?;
    }
    paths.save_draft(&draft.meeting_id, draft)?;
    Ok(draft.clone())
}

pub(crate) fn discard_draft(paths: &Paths, meeting_id: &str) -> Result<()> {
    paths.discard_draft(meeting_id)
}

/// Clears the draft of a page that is already on the site. The page is
/// live either way, so a failure here is logged rather than reported as a
/// failed share that would invite publishing it twice.
pub(crate) fn forget_published_draft(paths: &Paths, meeting_id: &str) {
    if let Err(error) = paths.discard_draft(meeting_id) {
        log::warn!(
            "Shared page is live but its draft could not be cleared: {}",
            error.message
        );
    }
}
/// The draft of a page shared for one person stays, without its person, so
/// the next person's version keeps his edits. As with
/// [`forget_published_draft`], a failure is logged rather than reported.
pub(crate) fn reset_published_draft(paths: &Paths, meeting_id: &str) {
    let updated = paths
        .draft::<Draft>(meeting_id)
        .and_then(|draft| match draft {
            Some(mut draft) => {
                draft.for_person = None;
                paths.save_draft(meeting_id, &draft)
            }
            None => Ok(()),
        });
    if let Err(error) = updated {
        log::warn!(
            "Shared page is live but its draft's person could not be cleared: {}",
            error.message
        );
    }
}

pub(crate) fn drafts(paths: &Paths) -> Result<Vec<DraftEntry>> {
    Ok(paths
        .drafts::<Draft>()?
        .into_iter()
        .map(|(draft, saved_at)| DraftEntry {
            title: title_of(&draft),
            meeting_id: draft.meeting_id,
            prepared_by: draft.prepared_by,
            saved_at: rfc3339(saved_at),
        })
        .collect())
}

pub(crate) fn cached_draft_audio(paths: &Paths, meetings: Meetings<'_>, draft: &Draft) -> Option<PathBuf> {
    if !draft.include.audio {
        return None;
    }
    let dir = paths.draft_dir(&draft.meeting_id).ok()?;
    let legacy = audio::draft_audio_path(&dir);
    if legacy.is_file() {
        return Some(legacy);
    }
    let session = meetings?.session_snapshot(meeting_id(&draft.meeting_id).ok()?).ok()?;
    let path = audio::generated_audio_path(&dir, session.revision);
    path.is_file().then_some(path)
}

/// The draft's exported recording when it includes audio, exporting it from
/// the meeting the first time. `None` when audio is off.
pub(crate) fn draft_audio(
    paths: &Paths,
    meetings: Meetings<'_>,
    draft: &Draft,
) -> Result<Option<PathBuf>> {
    if draft.moment.is_some() {
        return Err(moment_changed());
    }
    if !draft.include.audio {
        return Ok(None);
    }
    if let Some(path) = cached_draft_audio(paths, meetings, draft) {
        return Ok(Some(path));
    }
    let store = meetings
        .filter(|_| draft.audio_available)
        .ok_or_else(audio_unavailable)?;
    let id = meeting_id(&draft.meeting_id)?;
    ensure_shareable(Some(store), id)?;
    let review = store.review_snapshot(id).map_err(|_| audio_unavailable())?;
    let dir = paths.draft_dir(&draft.meeting_id)?;
    let path = audio::generated_audio_path(&dir, review.session.revision);
    fs::create_dir_all(&dir).map_err(registry::io_failed)?;
    audio::export(store, &review, &path)?;
    Ok(Some(path))
}

/// The exact page `draft` would share now. With audio included, `audio`
/// must name the exported recording.
pub(crate) fn build_page(draft: &Draft, audio: Option<&Path>) -> Result<BuiltPageView> {
    check_draft(draft)?;
    if draft.moment.is_some() {
        return Err(moment_changed());
    }
    let audio = match (draft.include.audio, audio) {
        (false, _) => None,
        (true, Some(path)) => Some(audio::describe(path, draft.content.duration_s)?),
        (true, None) => return Err(audio_unavailable()),
    };
    content::page_from_draft(draft, audio, Utc::now()).map(BuiltPageView)
}

/// A built page, readable but not sealable from outside this module.
pub(crate) struct BuiltPageView(BuiltPage);

impl BuiltPageView {
    pub(crate) fn page(&self) -> &Page {
        &self.0.page
    }
    pub(crate) fn into_page(self) -> Page {
        self.0.page
    }

    pub(crate) fn summary(&self) -> PageSummary {
        PageSummary::of(&self.0)
    }

    /// The share sheet's page, with the recording by file name when
    /// `audio_file_name` is given and the page has audio.
    pub(crate) fn preview_html(&self, audio_file_name: Option<&str>) -> String {
        let json = String::from_utf8_lossy(&self.0.json);
        site::preview_page(
            &json,
            audio_file_name.filter(|_| self.0.page.audio.is_some()),
        )
    }
}

#[derive(Clone, Debug, Serialize, Type)]
pub struct SharedPreview {
    pub page: Page,
    pub checks: Vec<ShareCheck>,
    pub html_path: String,
    pub audio_path: Option<String>,
    pub moment_digest: Option<String>,
}

/// The share sheet's preview: the page, its preview file in the draft's
/// folder, and the recording beside it.
pub(crate) fn preview(
    paths: &Paths,
    meetings: Meetings<'_>,
    draft: &Draft,
    owner: Option<uuid::Uuid>,
) -> Result<SharedPreview> {
    if draft.moment.is_some() {
        let owner = owner.ok_or_else(moment_changed)?;
        let store = meetings.ok_or_else(meeting_not_found)?;
        store.release_moment_preview(owner).map_err(store_error)?;
        return prepare_moment(meetings, draft)?.preview_owned(store, owner);
    }
    let audio_path = draft_audio(paths, meetings, draft)?;
    let built = build_page(draft, audio_path.as_deref())?;
    let dir = paths.draft_dir(&draft.meeting_id)?;
    let people = match meetings {
        Some(store) => checks::people_names(store)?,
        None => Vec::new(),
    };
    fs::create_dir_all(&dir).map_err(registry::io_failed)?;
    let html_path = dir.join("preview.html");
    let audio_name = audio_path
        .as_deref()
        .and_then(Path::file_name)
        .and_then(|name| name.to_str());
    fs::write(&html_path, built.preview_html(audio_name)).map_err(registry::io_failed)?;
    Ok(SharedPreview {
        checks: check_page(built.page(), &draft.content.speakers, &people),
        page: built.into_page(),
        html_path: html_path.display().to_string(),
        audio_path: audio_path.map(|path| path.display().to_string()),
        moment_digest: None,
    })
}

pub(crate) struct PreparedMoment {
    draft: Draft,
    pub(crate) built: BuiltPageView,
    pub(crate) digest: String,
    audio: Option<Vec<u8>>,
    source_revision: u64,
}

pub(crate) fn prepare_moment(meetings: Meetings<'_>, draft: &Draft) -> Result<PreparedMoment> {
    check_draft(draft)?;
    let id = meeting_id(&draft.meeting_id)?;
    let store = meetings.ok_or_else(|| {
        SharedPagesError::new(
            Code::Unavailable,
            "Meetings must be open to share a moment.",
        )
    })?;
    ensure_shareable(meetings, id)?;
    let review = store.review_snapshot(id).map_err(store_error)?;
    if review.session.phase.retains_capture_lease() {
        return Err(SharedPagesError::new(
            Code::Recording,
            "Stop recording before sharing a moment.",
        ));
    }
    let moment = draft.moment.ok_or_else(moment_changed)?;
    let (isolated, window) = content::moment_from_review(draft, moment, &review)?;
    let mut hash = Sha256::new();
    hash.update(id.uuid().as_bytes());
    hash.update(moment.first.to_le_bytes());
    hash.update(moment.last.to_le_bytes());
    hash.update(window.start.to_le_bytes());
    hash.update(window.end.to_le_bytes());
    let (description, audio) = if isolated.include.audio {
        let (description, bytes) = audio::moment(store, &review, window)?;
        hash.update(Sha256::digest(&bytes));
        (Some(description), Some(bytes))
    } else {
        (None, None)
    };
    // Publishing moves only the share and expiry times forward.
    let built = content::page_from_draft(&isolated, description, chrono::DateTime::UNIX_EPOCH)?;
    hash.update(&built.json);
    Ok(PreparedMoment {
        draft: isolated,
        built: BuiltPageView(built),
        digest: base64_url_encode(&hash.finalize()),
        audio,
        source_revision: review.session.revision,
    })
}

impl PreparedMoment {
    fn preview_owned(&self, store: &MeetingStore, owner: uuid::Uuid) -> Result<SharedPreview> {
        let id = meeting_id(&self.draft.meeting_id)?;
        let _privacy = authorize_share(
            Some(store),
            id,
            self.audio.is_some(),
            Some(self.source_revision),
        )?;
        let files = MomentPreviewFiles::create(&store.moment_preview_parent(id))?;
        let preview =
            self.render_preview(Some(store), &files.dir.join("preview.html"), "clip.wav")?;
        store
            .own_moment_preview(owner, files)
            .map_err(store_error)?;
        Ok(preview)
    }

    pub(crate) fn export_preview(
        &self,
        meetings: Meetings<'_>,
        path: &Path,
    ) -> Result<SharedPreview> {
        let id = meeting_id(&self.draft.meeting_id)?;
        let _privacy = authorize_share(
            meetings,
            id,
            self.audio.is_some(),
            Some(self.source_revision),
        )?;
        self.render_preview(meetings, path, &format!("sona-clip-{}.wav", self.digest))
    }

    pub(crate) fn checks(&self, meetings: Meetings<'_>, page: &Page) -> Result<Vec<ShareCheck>> {
        let people = meetings
            .map(checks::people_names)
            .transpose()?
            .unwrap_or_default();
        Ok(check_page(page, &self.draft.content.speakers, &people))
    }

    fn render_preview(
        &self,
        meetings: Meetings<'_>,
        html_path: &Path,
        audio_name: &str,
    ) -> Result<SharedPreview> {
        let built = BuiltPageView(self.page_at(Utc::now())?);
        let checks = self.checks(meetings, built.page())?;
        let audio_path = self
            .audio
            .as_ref()
            .map(|bytes| {
                let path = html_path.with_file_name(audio_name);
                if path == html_path {
                    return Err(SharedPagesError::new(
                        Code::InvalidDraft,
                        "Choose a different HTML filename.",
                    ));
                }
                registry::write_private(&path, bytes)?;
                Ok::<_, SharedPagesError>(path)
            })
            .transpose()?;
        let html = built.preview_html(audio_path.as_ref().map(|_| audio_name));
        registry::write_private(html_path, html.as_bytes())?;
        Ok(SharedPreview {
            checks,
            page: built.into_page(),
            html_path: html_path.display().to_string(),
            audio_path: audio_path.map(|path| path.display().to_string()),
            moment_digest: Some(self.digest.clone()),
        })
    }

    pub(crate) fn page_at(&self, now: chrono::DateTime<Utc>) -> Result<BuiltPage> {
        content::page_from_draft(&self.draft, self.built.page().audio.clone(), now)
    }
}

pub(crate) fn moment_changed() -> SharedPagesError {
    SharedPagesError::new(
        Code::MomentChanged,
        "The moment changed. Preview it again before sharing.",
    )
}

pub(crate) fn publish_moment(
    paths: &Paths,
    meetings: Meetings<'_>,
    draft: &Draft,
    preview_digest: &str,
) -> Result<ShareRecord> {
    let prepared = prepare_moment(meetings, draft)?;
    if prepared.digest != preview_digest {
        return Err(moment_changed());
    }
    let now = Utc::now();
    let built = prepared.page_at(now)?;
    let mut audio = prepared.audio.as_deref();
    publish_built(
        paths,
        meetings,
        draft,
        &built,
        audio.as_mut().map(|bytes| bytes as &mut dyn Read),
        now,
        Some(prepared.source_revision),
    )
}

/// What a dry run of `share` reports: the page's numbers and the files a
/// push would write, with `<slug>` standing for the slug a real share draws.
#[derive(Clone, Debug, Serialize)]
pub struct DryRun {
    pub page: PageSummary,
    pub files: Vec<String>,
}

pub(crate) fn dry_run(built: &BuiltPageView) -> DryRun {
    let summary = built.summary();
    let mut files = site::site_file_names();
    files.push("<slug>/index.html".to_owned());
    files.push(format!("<slug>/{}", site::PAGE_FILE));
    files.extend((0..summary.audio_parts).map(|index| format!("<slug>/audio.{index}.sona")));
    if built.page().expires_at.is_some() {
        files.push(format!("<slug>/{}", site::EXPIRES_FILE));
    }
    DryRun {
        page: summary,
        files,
    }
}

/// The old cache and user-supplied audio have no verified original-mix
/// revision. Keep their exact bytes rather than transcoding them.
fn progressive_source<'a>(
    paths: &Paths,
    meetings: Meetings<'a>,
    draft: &Draft,
    audio_path: Option<&Path>,
) -> Result<Option<(&'a MeetingStore, MeetingReviewSnapshot)>> {
    let Some(path) = audio_path.filter(|_| draft.include.audio) else {
        return Ok(None);
    };
    let dir = paths.draft_dir(&draft.meeting_id)?;
    let revision = path
        .file_name()
        .and_then(|name| name.to_str())
        .and_then(|name| name.strip_prefix("recording-"))
        .and_then(|name| name.strip_suffix(".m4a"))
        .and_then(|value| value.parse::<u64>().ok())
        .filter(|rev| path == audio::generated_audio_path(&dir, *rev));
    let Some(revision) = revision else {
        return Ok(None);
    };
    let store = meetings.ok_or_else(audio_unavailable)?;
    let id = meeting_id(&draft.meeting_id)?;
    ensure_shareable(meetings, id)?;
    let review = store.review_snapshot(id).map_err(store_error)?;
    if review.session.revision != revision || review.session.phase.retains_capture_lease() {
        return Err(audio_unavailable());
    }
    Ok(audio::has_segments(&review).then_some((store, review)))
}

pub(crate) fn dry_run_recording(
    paths: &Paths,
    meetings: Meetings<'_>,
    draft: &Draft,
    audio_path: Option<&Path>,
    preview: &BuiltPageView,
) -> Result<DryRun> {
    let Some((store, review)) = progressive_source(paths, meetings, draft, audio_path)? else {
        return Ok(dry_run(preview));
    };
    let audio = audio::segments(store, &review, |_, _, _| Ok(()))?;
    let planned = content::page_from_draft(draft, Some(audio), Utc::now())?;
    Ok(dry_run(&BuiltPageView(planned)))
}

/// Seals the page and recording, pushes them as a new share, and returns
/// the row in `publishing`. The caller then waits with [`settle`].
pub(crate) fn publish(
    paths: &Paths,
    meetings: Meetings<'_>,
    draft: &Draft,
    audio_path: Option<&Path>,
) -> Result<ShareRecord> {
    check_draft(draft)?;
    if draft.moment.is_some() {
        return Err(moment_changed());
    }
    ensure_shareable(meetings, meeting_id(&draft.meeting_id)?)?;
    paths.require_site()?;
    let now = Utc::now();
    if let Some((store, review)) = progressive_source(paths, meetings, draft, audio_path)? {
        let slug = base64_url_encode(&random::<16>()?);
        let root = random::<32>()?;
        let files = tempfile::tempdir().map_err(registry::io_failed)?;
        let mut bytes = 0;
        let description = audio::segments(store, &review, |index, total, part| {
            bytes += seal_file(&root, &slug, files.path(), index, total, SharePayloadDomain::Chunk, part)?;
            Ok(())
        })?;
        let built = content::page_from_draft(draft, Some(description), now)?;
        bytes += seal_file(&root, &slug, files.path(), 0, 1, SharePayloadDomain::Manifest, &built.json)?;
        return publish_staged(
            paths,
            meetings,
            draft,
            &built,
            PublishFiles { root, slug, files, bytes, source_revision: Some(review.session.revision) },
            now,
        );
    }
    let mut audio = match (draft.include.audio, audio_path) {
        (false, _) => None,
        (true, Some(path)) => Some(audio::open(path, draft.content.duration_s)?),
        (true, None) => return Err(audio_unavailable()),
    };
    let built = content::page_from_draft(
        draft,
        audio.as_ref().map(|(page_audio, _)| page_audio.clone()),
        now,
    )?;
    publish_built(
        paths,
        meetings,
        draft,
        &built,
        audio.as_mut().map(|(_, file)| file as &mut dyn Read),
        now,
        None,
    )
}

fn seal_file(
    root: &[u8; 32],
    slug: &str,
    dir: &Path,
    index: u64,
    total: u64,
    domain: SharePayloadDomain,
    data: &[u8],
) -> Result<u64> {
    let name = match domain {
        SharePayloadDomain::Manifest => site::PAGE_FILE.to_owned(),
        SharePayloadDomain::Chunk => format!("audio.{index}.sona"),
    };
    let sealed = seal(root, slug, index, total, domain, data)?;
    fs::write(dir.join(name), &sealed).map_err(registry::io_failed)?;
    u64::try_from(sealed.len()).map_err(|_| audio_unavailable())
}

fn sealed_files(
    root: &[u8; 32],
    slug: &str,
    built: &BuiltPage,
    audio: Option<&mut dyn Read>,
) -> Result<(tempfile::TempDir, u64)> {
    let dir = tempfile::tempdir().map_err(registry::io_failed)?;
    let mut written = seal_file(root, slug, dir.path(), 0, 1, SharePayloadDomain::Manifest, &built.json)?;
    if let (Some(description), Some(audio)) = (&built.page.audio, audio) {
        let total = u64::from(description.parts);
        let mut remaining = usize::try_from(description.bytes).map_err(|_| audio_unavailable())?;
        let mut part = vec![0; remaining.min(audio::PART_BYTES)];
        for index in 0..total {
            let bytes = &mut part[..remaining.min(audio::PART_BYTES)];
            audio.read_exact(bytes).map_err(|_| audio_unavailable())?;
            written += seal_file(root, slug, dir.path(), index, total, SharePayloadDomain::Chunk, bytes)?;
            remaining -= bytes.len();
        }
        if remaining != 0
            || !matches!(
                audio.read_exact(&mut [0]),
                Err(error) if error.kind() == std::io::ErrorKind::UnexpectedEof
            )
        {
            return Err(audio_unavailable());
        }
    }
    Ok((dir, written))
}

fn publish_built(
    paths: &Paths,
    meetings: Meetings<'_>,
    draft: &Draft,
    built: &BuiltPage,
    audio: Option<&mut dyn Read>,
    now: chrono::DateTime<Utc>,
    source_revision: Option<u64>,
) -> Result<ShareRecord> {
    let slug = base64_url_encode(&random::<16>()?);
    let root = random::<32>()?;
    let (files, bytes) = sealed_files(&root, &slug, built, audio)?;
    publish_staged(
        paths, meetings, draft, built,
        PublishFiles { root, slug, files, bytes, source_revision },
        now,
    )
}

struct PublishFiles {
    root: [u8; 32],
    slug: String,
    files: tempfile::TempDir,
    bytes: u64,
    source_revision: Option<u64>,
}

fn publish_staged(
    paths: &Paths,
    meetings: Meetings<'_>,
    draft: &Draft,
    built: &BuiltPage,
    staged: PublishFiles,
    now: chrono::DateTime<Utc>,
) -> Result<ShareRecord> {
    let PublishFiles { root, slug, files, bytes: pushed_bytes, source_revision } = staged;
    let includes_audio = built.page.audio.is_some();
    if let Some(expires_at) = built.expires_at {
        fs::write(files.path().join(site::EXPIRES_FILE), expires_at.timestamp().to_string())
            .map_err(registry::io_failed)?;
    }
    let id = meeting_id(&draft.meeting_id)?;
    let _publication = paths.publication_lock()?;
    let site = paths.require_site()?;
    let record = ShareRecord {
        url: Some(format!(
            "{}/{slug}/#v=1&k={}",
            site.base_url,
            base64_url_encode(&root)
        )),
        meeting_id: draft.meeting_id.clone(),
        title: if draft.moment.is_some() {
            "Shared moment".to_owned()
        } else {
            title_of(draft)
        },
        for_person: built.page.for_person.clone(),
        blurb: blurb_of(&built.page),
        include: PageSummary::of(built)
            .sections
            .into_iter()
            .map(str::to_owned)
            .collect(),
        speakers: draft.speakers,
        created_at: rfc3339(now),
        expires_at: built.page.expires_at.clone(),
        state: ShareState::Publishing,
        state_at: rfc3339(now),
        bytes: pushed_bytes,
        error: None,
        slug: slug.clone(),
    };
    {
        let _registry = paths.lock()?;
        let mut shares = paths.shares()?;
        shares.insert(0, record.clone());
        paths.save_shares(&shares)?;
    }
    let pushed = push(
        paths,
        &site,
        &Change::Add {
            slug: &slug,
            files: files.path(),
        },
        || {
            authorize_share(meetings, id, includes_audio, source_revision).map_err(|error| {
                if draft.moment.is_none() && error.code == Code::MomentChanged {
                    audio_unavailable()
                } else {
                    error
                }
            })
        },
    );
    match pushed {
        Ok(()) => Ok(record),
        Err(error) => {
            let _registry = paths.lock()?;
            let mut shares = paths.shares()?;
            let failed = update(&mut shares, &slug, |row| {
                if row.state != ShareState::Publishing {
                    return;
                }
                row.state = ShareState::Failed;
                row.state_at = rfc3339(Utc::now());
                row.url = None;
                row.error = Some(error.message.clone());
            });
            if failed.is_some() {
                paths.save_shares(&shares)?;
            }
            Err(error)
        }
    }
}

/// Pushes the removal of a share and returns its row in `removing`. A failed
/// publish may still have reached the remote, so it is removed the same way.
pub(crate) fn revoke(paths: &Paths, slug: &str) -> Result<ShareRecord> {
    let _publication = paths.publication_lock()?;
    let registry = paths.lock()?;
    let mut shares = paths.shares()?;
    let row = shares
        .iter()
        .find(|row| row.slug == slug)
        .cloned()
        .ok_or_else(|| SharedPagesError::new(Code::NotFound, "No share has that link."))?;
    match row.state {
        ShareState::Removed => return Ok(row.seen_at(Utc::now())),
        ShareState::Publishing
        | ShareState::Live
        | ShareState::Failed
        | ShareState::Removing
        | ShareState::Expired => {}
    }
    let site = paths.require_site()?;
    let removing = update(&mut shares, slug, |row| {
        row.state = ShareState::Removing;
        row.state_at = rfc3339(Utc::now());
        row.error = None;
    });
    paths.save_shares(&shares)?;
    drop(registry);
    if let Err(error) = push(paths, &site, &Change::Remove(slug), || Ok(())) {
        let _registry = paths.lock()?;
        let mut shares = paths.shares()?;
        update(&mut shares, slug, |current| {
            if current.state != ShareState::Removing {
                return;
            }
            current.state = row.state;
            current.state_at = row.state_at.clone();
            current.error = Some(error.message.clone());
        });
        paths.save_shares(&shares)?;
        return Err(error);
    }
    removing.ok_or_else(|| SharedPagesError::new(Code::NotFound, "No share has that link."))
}

fn push<G>(
    paths: &Paths,
    site: &SiteSettings,
    change: &Change<'_>,
    authorize: impl FnMut() -> Result<G>,
) -> Result<()> {
    git::publish(
        &paths.clone_dir(),
        &site.remote,
        |dir| {
            let written = site::write_tree(dir, &site.base_url, change, Utc::now().timestamp())
                .map_err(registry::io_failed)?;
            if written.bytes > MAX_TREE_BYTES {
                return Err(SharedPagesError::new(
                    Code::TooLarge,
                    "The site would be larger than 900 MB. Remove a share with audio first.",
                ));
            }
            Ok(())
        },
        authorize,
    )
}

/// Entered only once Git has staged the commit, again on every lease retry.
fn authorize_share(
    meetings: Meetings<'_>,
    id: MeetingSessionId,
    includes_audio: bool,
    source_revision: Option<u64>,
) -> Result<Option<fs::File>> {
    let fence = meetings
        .map(MeetingStore::share_privacy_fence)
        .transpose()
        .map_err(store_error)?;
    ensure_shareable(meetings, id)?;
    if let Some(store) = meetings {
        let snapshot = store.session_snapshot(id).map_err(store_error)?;
        if snapshot.phase == MeetingPhase::Deleting
            || snapshot.transcript_purged_at_utc_ms.is_some()
        {
            return Err(meeting_not_found());
        }
        if includes_audio && snapshot.audio_purged_at_utc_ms.is_some() {
            return Err(audio_unavailable());
        }
        if source_revision.is_some_and(|revision| revision != snapshot.revision) {
            return Err(moment_changed());
        }
    }
    Ok(fence)
}

/// Waits for a pushed share to reach `target` at the site, checking now and
/// then every 5 seconds for up to 4 minutes. On timeout the row stays
/// pending and the next list checks it again.
pub(crate) async fn settle(paths: &Paths, slug: &str, target: ShareState) -> Result<ShareRecord> {
    let site = paths.require_site()?;
    let client = probe_client()?;
    let started = std::time::Instant::now();
    loop {
        let seen = probe(&client, &site, slug).await;
        if reached(seen, target) {
            let paths = paths.clone();
            let slug = slug.to_owned();
            return tauri::async_runtime::spawn_blocking(move || mark(&paths, &slug, target))
                .await
                .map_err(|_| {
                    SharedPagesError::new(Code::Failed, "The share could not be updated.")
                })?;
        }
        if started.elapsed() + POLL_EVERY > POLL_FOR {
            return current(paths, slug);
        }
        tokio::time::sleep(POLL_EVERY).await;
    }
}

/// Every share, newest first, as he sees it now. Each pending row is
/// checked once against the site.
pub(crate) async fn list(paths: &Paths) -> Result<Vec<ShareRecord>> {
    let shares = paths.shares()?;
    let mut reached_rows = Vec::new();
    if let Some(site) = paths.site()? {
        let client = probe_client()?;
        for row in &shares {
            let target = match row.state {
                ShareState::Publishing => ShareState::Live,
                ShareState::Removing => ShareState::Removed,
                _ => continue,
            };
            if reached(probe(&client, &site, &row.slug).await, target) {
                reached_rows.push((row.slug.clone(), target));
            }
        }
    }
    let now = Utc::now();
    let forgets_link = shares
        .iter()
        .any(|row| row.url.is_some() && row.state == ShareState::Live && row.has_expired(now));
    if reached_rows.is_empty() && !forgets_link {
        return Ok(shares.into_iter().map(|row| row.seen_at(now)).collect());
    }
    let paths = paths.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let _lock = paths.lock()?;
        let mut shares = paths.shares()?;
        for (slug, target) in &reached_rows {
            update(&mut shares, slug, |row| arrive(row, *target));
        }
        let now = Utc::now();
        for row in &mut shares {
            if row.state == ShareState::Live && row.has_expired(now) {
                row.url = None;
            }
        }
        paths.save_shares(&shares)?;
        Ok(shares.into_iter().map(|row| row.seen_at(now)).collect())
    })
    .await
    .map_err(|_| SharedPagesError::new(Code::Failed, "The shares could not be read."))?
}

/// The share a link or slug names.
pub(crate) fn slug_of(link: &str) -> Result<String> {
    let path = link.split('#').next().unwrap_or_default();
    path.split('/')
        .rev()
        .find(|segment| !segment.is_empty())
        .filter(|segment| site::is_slug(segment))
        .map(str::to_owned)
        .ok_or_else(|| SharedPagesError::new(Code::NotFound, "That is not a shared page link."))
}

pub(crate) fn set_site(paths: &Paths, settings: SiteSettings) -> Result<SiteSettings> {
    let remote = settings.remote.trim().to_owned();
    let base_url = settings.base_url.trim().trim_end_matches('/').to_owned();
    if remote.is_empty() || remote.chars().any(char::is_whitespace) || remote.starts_with('-') {
        return Err(SharedPagesError::new(
            Code::InvalidDraft,
            "The remote is not a git URL.",
        ));
    }
    let parsed = reqwest::Url::parse(&base_url)
        .map_err(|_| SharedPagesError::new(Code::InvalidDraft, "The base URL is not a URL."))?;
    if !matches!(parsed.scheme(), "https" | "http")
        || parsed.query().is_some()
        || parsed.fragment().is_some()
    {
        return Err(SharedPagesError::new(
            Code::InvalidDraft,
            "The base URL must be an http or https address without a query.",
        ));
    }
    let settings = SiteSettings { remote, base_url };
    let _publication = paths.publication_lock()?;
    let _lock = paths.lock()?;
    paths.set_site(&settings)?;
    Ok(settings)
}

pub(crate) fn current(paths: &Paths, slug: &str) -> Result<ShareRecord> {
    paths
        .shares()?
        .into_iter()
        .find(|row| row.slug == slug)
        .map(|row| row.seen_at(Utc::now()))
        .ok_or_else(|| SharedPagesError::new(Code::NotFound, "No share has that link."))
}

fn mark(paths: &Paths, slug: &str, target: ShareState) -> Result<ShareRecord> {
    let _lock = paths.lock()?;
    let mut shares = paths.shares()?;
    let row = update(&mut shares, slug, |row| arrive(row, target))
        .ok_or_else(|| SharedPagesError::new(Code::NotFound, "No share has that link."))?;
    paths.save_shares(&shares)?;
    Ok(row.seen_at(Utc::now()))
}

/// Moves a pending row to what the site showed; a row another write has
/// since moved on is left alone.
fn arrive(row: &mut ShareRecord, target: ShareState) {
    let pending = match target {
        ShareState::Live => ShareState::Publishing,
        ShareState::Removed => ShareState::Removing,
        _ => return,
    };
    if row.state != pending {
        return;
    }
    row.state = target;
    row.state_at = rfc3339(Utc::now());
    if target == ShareState::Removed {
        row.url = None;
    }
}

fn update(
    shares: &mut [ShareRecord],
    slug: &str,
    change: impl FnOnce(&mut ShareRecord),
) -> Option<ShareRecord> {
    let row = shares.iter_mut().find(|row| row.slug == slug)?;
    change(row);
    Some(row.clone())
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Seen {
    Present,
    Gone,
    Unknown,
}

fn reached(seen: Seen, target: ShareState) -> bool {
    matches!(
        (seen, target),
        (Seen::Present, ShareState::Live) | (Seen::Gone, ShareState::Removed)
    )
}

fn probe_client() -> Result<reqwest::Client> {
    reqwest::Client::builder()
        .timeout(PROBE_TIMEOUT)
        .build()
        .map_err(|_| SharedPagesError::new(Code::Failed, "The site could not be checked."))
}

async fn probe(client: &reqwest::Client, site: &SiteSettings, slug: &str) -> Seen {
    let url = format!("{}/{slug}/{}", site.base_url, site::PAGE_FILE);
    match client
        .get(url)
        .header(reqwest::header::CACHE_CONTROL, "no-cache")
        .send()
        .await
    {
        Ok(response) if response.status().is_success() => Seen::Present,
        Ok(response) if response.status() == reqwest::StatusCode::NOT_FOUND => Seen::Gone,
        _ => Seen::Unknown,
    }
}

fn check_draft(draft: &Draft) -> Result<()> {
    if draft.version != content::DRAFT_VERSION {
        return Err(SharedPagesError::new(
            Code::InvalidDraft,
            "The draft is not a version 1 draft.",
        ));
    }
    meeting_id(&draft.meeting_id).map(|_| ()).map_err(|_| {
        SharedPagesError::new(
            Code::InvalidDraft,
            "The draft's meeting id is not a meeting id.",
        )
    })
}

fn title_of(draft: &Draft) -> String {
    let title = draft
        .content
        .title
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    if title.is_empty() {
        UNTITLED.to_owned()
    } else {
        title
    }
}

/// The recap's request to the engine: someone who was not in the meeting,
/// two to four short paragraphs, only what the page says.
const RECAP_INSTRUCTIONS: &str = "Rewrite the summary of these meeting notes \
    for someone who was not in the meeting. Use only facts present in the \
    page below; do not guess, and do not use names the page does not carry. \
    Write in plain words and short sentences. Reply as one JSON object \
    {\"paragraphs\": [..]} holding two to four short paragraphs.";
const RECAP_MAX_TOKENS: i32 = 700;

#[derive(Deserialize)]
struct RecapReply {
    paragraphs: Vec<String>,
}

/// Summary paragraphs for someone who was not in the meeting, written by
/// the text engine this meeting's series allows, from the page the draft
/// would publish. Runs blocking: callers send it to a worker thread.
pub(crate) fn recap(
    store: &MeetingStore,
    processing: &MeetingProcessingService,
    draft: &Draft,
) -> Result<Vec<String>> {
    check_draft(draft)?;
    let id = meeting_id(&draft.meeting_id)?;
    ensure_shareable(Some(store), id)?;
    let snapshot = store.session_snapshot(id).map_err(store_error)?;
    if snapshot.phase.capture_mode().is_some() {
        return Err(SharedPagesError::new(
            Code::Recording,
            "The meeting is still recording; its notes are not final.",
        ));
    }
    let generator = processing
        .text_generator_for_session(store, id)
        .filter(|generator| generator.is_available())
        .ok_or_else(|| {
            SharedPagesError::new(
                Code::NoEngine,
                "No text engine is available to rewrite the summary.",
            )
        })?;
    let mut shown = draft.clone();
    shown.include.audio = false;
    let built = build_page(&shown, None)?;
    let budget =
        processing::evidence_budget(generator.as_ref(), RECAP_INSTRUCTIONS, RECAP_MAX_TOKENS);
    let evidence = recap_evidence(built.page(), budget)?;
    let answer = generator
        .generate(
            RECAP_INSTRUCTIONS,
            &evidence,
            RECAP_MAX_TOKENS,
            processing::ReplyShape::Json,
        )
        .map_err(|_| {
            SharedPagesError::new(Code::Failed, "The engine could not rewrite the summary.")
        })?;
    let reply: RecapReply = processing::first_json_value(&answer).map_err(|()| {
        SharedPagesError::new(Code::Failed, "The engine's rewrite could not be read.")
    })?;
    reply
        .paragraphs
        .into_iter()
        .take(4)
        .map(|paragraph| {
            let paragraph = paragraph.trim().to_owned();
            if paragraph.len() > content::MAX_TEXT_BYTES {
                return Err(SharedPagesError::new(
                    Code::TooLarge,
                    "A rewritten paragraph is larger than 64 KiB.",
                ));
            }
            Ok(paragraph)
        })
        .filter(|paragraph| match paragraph {
            Ok(text) => !text.is_empty(),
            Err(_) => true,
        })
        .collect()
}

/// The page as engine evidence. When it does not fit the engine's budget
/// the transcript leaves with its speakers, then the notes; a page still
/// too large is refused rather than cut mid-section.
fn recap_evidence(page: &Page, budget: usize) -> Result<String> {
    let mut shown = page.clone();
    let mut pack = serde_json::to_string(&shown)
        .map_err(|_| SharedPagesError::new(Code::Failed, "The page could not be encoded."))?;
    if pack.len() > budget {
        shown.transcript = None;
        shown.speakers = None;
        pack = serde_json::to_string(&shown)
            .map_err(|_| SharedPagesError::new(Code::Failed, "The page could not be encoded."))?;
    }
    if pack.len() > budget {
        shown.notes = None;
        pack = serde_json::to_string(&shown)
            .map_err(|_| SharedPagesError::new(Code::Failed, "The page could not be encoded."))?;
    }
    if pack.len() > budget {
        return Err(SharedPagesError::new(
            Code::TooLarge,
            "The page is larger than the engine can read.",
        ));
    }
    Ok(pack)
}

/// The first sentence of the first summary paragraph the page carries, at
/// most 200 characters: the share's blurb for copying with its link. A
/// sentence ends at `.`, `!` or `?` before a space or the paragraph's end,
/// so "$4.50" stays whole. `None` when no summary is on the page.
fn blurb_of(page: &Page) -> Option<String> {
    let paragraph = page.summary.as_ref()?.first()?;
    let end = paragraph
        .char_indices()
        .find(|&(at, mark)| {
            matches!(mark, '.' | '!' | '?')
                && paragraph[at + 1..]
                    .chars()
                    .next()
                    .is_none_or(char::is_whitespace)
        })
        .map_or(paragraph.len(), |(at, _)| at + 1);
    let sentence = paragraph[..end].trim();
    if sentence.is_empty() {
        return None;
    }
    Some(sentence.chars().take(200).collect())
}

fn seal(
    root: &[u8; 32],
    slug: &str,
    index: u64,
    total: u64,
    domain: SharePayloadDomain,
    plaintext: &[u8],
) -> Result<Vec<u8>> {
    let context = SharePayloadContext {
        share_id: slug,
        index,
        total,
        domain,
    };
    seal_share_payload(root, &context, &random::<12>()?, plaintext)
        .map_err(|_| SharedPagesError::new(Code::Failed, "The page could not be encrypted."))
}

fn random<const N: usize>() -> Result<[u8; N]> {
    let mut bytes = [0_u8; N];
    getrandom::fill(&mut bytes)
        .map_err(|_| SharedPagesError::new(Code::Failed, "No random bytes were available."))?;
    Ok(bytes)
}

fn store_error(error: StoreError) -> SharedPagesError {
    match error {
        StoreError::NotFound => meeting_not_found(),
        _ => SharedPagesError::new(Code::Failed, "The meeting could not be read."),
    }
}

fn meeting_not_found() -> SharedPagesError {
    SharedPagesError::new(Code::MeetingNotFound, "No meeting has that id.")
}

/// A meeting whose series is kept on this Mac is never shared. Without the
/// store only a portable profile, which holds no meetings, may go on.
pub(crate) fn ensure_shareable(meetings: Meetings<'_>, id: MeetingSessionId) -> Result<()> {
    let Some(store) = meetings else {
        if crate::portable::is_portable() {
            return Ok(());
        }
        return Err(SharedPagesError::new(
            Code::Unavailable,
            "Meetings are not open, so this meeting cannot be checked for sharing.",
        ));
    };
    let kept_local = KeptLocal::read(store)
        .map_err(|_| SharedPagesError::new(Code::Failed, "The meeting could not be read."))?;
    if kept_local.hides(id) {
        return Err(meeting_not_found());
    }
    Ok(())
}

fn audio_unavailable() -> SharedPagesError {
    SharedPagesError::new(
        Code::AudioUnavailable,
        "The recording is not available to share.",
    )
}
