//! `sona share-preview`, `share`, `shares`, `unshare`, `share-site`: shared
//! meeting pages from a script or an agent.
//!
//! Agents can prepare and preview; a page goes out only from `share
//! --confirm` run at a terminal where he then types `share`, or his click in
//! Sona. Meetings kept local are never shared, from a draft file either.

use std::fmt::Write as _;
use std::io::{BufRead, BufReader, IsTerminal, Write as _};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use clap::{Args, ValueEnum};
use serde::Serialize;

use super::{store, ExternalError, ExternalErrorCode, ExternalScope, READ_SCOPES, WRITE_SCOPES};
use crate::meeting::session::MeetingSessionManager;
use crate::meeting::store::MeetingStore;
use crate::shared_pages::{
    self, Code, Draft, DryRun, ExpiresInDays, Include, Moment, Page, PageSummary, Paths,
    ShareCheck, ShareRecord, ShareState, SharedPagesError, SiteSettings, SpeakerMode,
};

/// What goes on the page, beside the draft's own choices.
#[derive(Args, Clone, Debug, Default, Eq, PartialEq)]
pub struct ShareChoices {
    /// Exactly these sections: title, summary, action_items, decisions,
    /// notes, transcript, audio. Comma-separated.
    #[arg(long, value_name = "SECTIONS", value_delimiter = ',')]
    pub include: Option<Vec<String>>,
    /// Speakers by name, or as Speaker 1, Speaker 2.
    #[arg(long, value_enum)]
    pub speakers: Option<SpeakerChoice>,
    /// When the page stops working: 1d, 7d, 30d or never.
    #[arg(long, value_name = "WHEN")]
    pub expires: Option<String>,
    /// Share the page for one person only; the action items keep only his.
    #[arg(long = "for", value_name = "NAME")]
    pub for_person: Option<String>,
    /// Share only these transcript turns (one-based, inclusive; e.g. 3-7).
    /// Add --include transcript,audio to include the clip.
    #[arg(long, value_name = "FIRST-LAST", conflicts_with = "for_person")]
    pub moment: Option<String>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, ValueEnum)]
pub enum SpeakerChoice {
    Names,
    Numbered,
}

#[derive(Args, Clone, Debug, Eq, PartialEq)]
pub struct SharePreviewArgs {
    /// The meeting's id; leave out with --draft.
    #[arg(value_name = "MEETING", required_unless_present = "draft")]
    pub meeting: Option<String>,
    /// Preview a draft file; audio comes from audio.m4a beside it.
    #[arg(long, value_name = "FILE")]
    pub draft: Option<PathBuf>,
    #[command(flatten)]
    pub choices: ShareChoices,
    /// Rewrite the summary for someone who was not in the meeting.
    #[arg(long)]
    pub recap: bool,
    /// Keep this draft in Sona, to check and share from there.
    #[arg(long)]
    pub save: bool,
    /// Who prepared the draft, shown on the share sheet.
    #[arg(long, value_name = "NAME")]
    pub agent: Option<String>,
    /// Write a standalone HTML file; required to preview a moment with audio.
    #[arg(long, value_name = "FILE")]
    pub html: Option<PathBuf>,
    /// Print one JSON value instead of text.
    #[arg(long)]
    pub json: bool,
}

#[derive(Args, Clone, Debug, Eq, PartialEq)]
pub struct ShareArgs {
    /// The meeting's id; leave out with --draft.
    #[arg(value_name = "MEETING", required_unless_present = "draft")]
    pub meeting: Option<String>,
    /// Share a draft file; audio comes from audio.m4a beside it.
    #[arg(long, value_name = "FILE")]
    pub draft: Option<PathBuf>,
    #[command(flatten)]
    pub choices: ShareChoices,
    /// Publish, after `share` is typed back at the terminal.
    #[arg(long, conflicts_with = "dry_run")]
    pub confirm: bool,
    /// The review code printed by share-preview for this exact moment.
    #[arg(long, value_name = "CODE", requires = "confirm")]
    pub reviewed: Option<String>,
    /// Show what would be published, and publish nothing.
    #[arg(long)]
    pub dry_run: bool,
    /// Print one JSON value instead of text.
    #[arg(long)]
    pub json: bool,
}

#[derive(Args, Clone, Debug, Eq, PartialEq)]
pub struct SharesArgs {
    /// Print one JSON value instead of text.
    #[arg(long)]
    pub json: bool,
}

#[derive(Args, Clone, Debug, Eq, PartialEq)]
pub struct UnshareArgs {
    /// The share's slug or link.
    #[arg(value_name = "SLUG_OR_URL")]
    pub link: String,
    /// Show which share would be removed, and remove nothing.
    #[arg(long)]
    pub dry_run: bool,
    /// Print one JSON value instead of text.
    #[arg(long)]
    pub json: bool,
}

#[derive(Args, Clone, Debug, Eq, PartialEq)]
pub struct ShareSiteArgs {
    /// The git remote shares are pushed to.
    #[arg(long, value_name = "URL", requires = "base_url")]
    pub remote: Option<String>,
    /// The address the site serves that repository at.
    #[arg(long, value_name = "URL", requires = "remote")]
    pub base_url: Option<String>,
    /// Print one JSON value instead of text.
    #[arg(long)]
    pub json: bool,
}

/// One checked share verb.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ShareVerb {
    Preview(SharePreviewArgs),
    Share(ShareArgs),
    Shares,
    Unshare(UnshareArgs),
    Site(ShareSiteArgs),
}

impl ShareVerb {
    pub(super) const fn required_scopes(&self) -> &'static [ExternalScope] {
        match self {
            Self::Preview(args) if args.save => WRITE_SCOPES,
            Self::Share(args) if args.confirm => WRITE_SCOPES,
            Self::Unshare(args) if !args.dry_run => WRITE_SCOPES,
            Self::Site(args) if args.remote.is_some() => WRITE_SCOPES,
            Self::Preview(_) | Self::Share(_) | Self::Shares | Self::Unshare(_) | Self::Site(_) => {
                READ_SCOPES
            }
        }
    }

    /// The checks clap cannot make, the publish gate first: a share is
    /// either a dry run or confirmed at a terminal.
    pub(super) fn checked(self) -> Result<Self, ExternalError> {
        let choices = match &self {
            Self::Preview(args) => &args.choices,
            Self::Share(args) => {
                if !args.confirm && !args.dry_run {
                    return Err(ExternalError::new(
                        ExternalErrorCode::ConfirmationRequired,
                        "Sharing publishes this meeting's page. Add --dry-run to see it, or --confirm to publish.",
                    ));
                }
                if args.confirm && !std::io::stdin().is_terminal() {
                    return Err(ExternalError::new(
                        ExternalErrorCode::ConfirmationRequiresTerminal,
                        "--confirm publishes only when typed at a terminal. Share from Sona instead.",
                    ));
                }
                &args.choices
            }
            Self::Shares | Self::Unshare(_) | Self::Site(_) => return Ok(self),
        };
        parse_choices(choices)?;
        Ok(self)
    }
}

#[derive(Clone, Debug, Default)]
struct Choices {
    include: Option<Include>,
    speakers: Option<SpeakerMode>,
    expires: Option<Option<ExpiresInDays>>,
    for_person: Option<String>,
    moment: Option<Moment>,
}

impl Choices {
    fn apply(&self, draft: &mut Draft) {
        if let Some(include) = self.include {
            draft.include = include;
        }
        if let Some(moment) = self.moment {
            draft.moment = Some(moment);
            draft.include.audio = self.include.is_some_and(|include| include.audio);
        }
        if let Some(speakers) = self.speakers {
            draft.speakers = speakers;
        }
        if let Some(expires) = self.expires {
            draft.expires_in_days = expires;
        }
        if let Some(person) = &self.for_person {
            draft.for_person = Some(person.clone());
        }
    }
}

fn parse_choices(choices: &ShareChoices) -> Result<Choices, ExternalError> {
    let include = choices
        .include
        .as_ref()
        .map(|names| Include::from_names(names.iter().map(String::as_str)))
        .transpose()
        .map_err(ExternalError::invalid)?;
    let expires = choices
        .expires
        .as_deref()
        .map(|value| match value.trim() {
            "never" => Ok(None),
            "1d" => ExpiresInDays::try_from(1).map(Some),
            "7d" => ExpiresInDays::try_from(7).map(Some),
            "30d" => ExpiresInDays::try_from(30).map(Some),
            _ => Err("--expires is 1d, 7d, 30d or never."),
        })
        .transpose()
        .map_err(ExternalError::invalid)?;
    let for_person = choices
        .for_person
        .as_deref()
        .map(|name| name.split_whitespace().collect::<Vec<_>>().join(" "))
        .filter(|name| !name.is_empty());
    if choices.for_person.is_some() && for_person.is_none() {
        return Err(ExternalError::invalid("--for needs a person's name."));
    }
    let moment = choices.moment.as_deref().map(parse_moment).transpose()?;
    if moment.is_some()
        && include.is_some_and(|include| {
            include.title
                || include.summary
                || include.action_items
                || include.decisions
                || include.notes
        })
    {
        return Err(ExternalError::invalid(
            "--moment supports only transcript and audio.",
        ));
    }
    Ok(Choices {
        include,
        speakers: choices.speakers.map(|choice| match choice {
            SpeakerChoice::Names => SpeakerMode::Names,
            SpeakerChoice::Numbered => SpeakerMode::Numbered,
        }),
        expires,
        for_person,
        moment,
    })
}

fn parse_moment(value: &str) -> Result<Moment, ExternalError> {
    let (first, last) = value.split_once('-').unwrap_or((value, value));
    let index = |value: &str| {
        value
            .parse::<u32>()
            .ok()
            .and_then(|turn| turn.checked_sub(1))
    };
    match (index(first), index(last)) {
        (Some(first), Some(last)) if first <= last => Ok(Moment { first, last }),
        _ => Err(ExternalError::invalid(
            "--moment needs an inclusive turn range like 3-7.",
        )),
    }
}

/// The page a preview shows, and what became of the draft.
#[derive(Clone, Debug, Serialize)]
pub struct SharePreviewAnswer {
    pub meeting_id: String,
    pub page: Page,
    pub checks: Vec<ShareCheck>,
    pub summary: PageSummary,
    pub saved: bool,
    pub prepared_by: Option<String>,
    /// Audio is included but not yet exported; saving or sharing exports it.
    pub audio_pending: bool,
    pub html_path: Option<PathBuf>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub audio_path: Option<PathBuf>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub moment_digest: Option<String>,
}

#[derive(Clone, Debug, Serialize)]
pub struct ShareDryRunAnswer {
    pub dry_run: bool,
    pub meeting_id: String,
    pub audio_pending: bool,
    pub checks: Vec<ShareCheck>,
    #[serde(flatten)]
    pub plan: DryRun,
}

#[derive(Clone, Debug, Serialize)]
pub struct UnshareDryRunAnswer {
    pub dry_run: bool,
    pub share: ShareRecord,
    pub would_remove: Vec<String>,
}

/// One share answer. Serialised untagged, like the corpus answers.
#[derive(Clone, Debug, Serialize)]
#[serde(untagged)]
pub enum ShareAnswer {
    Preview(Box<SharePreviewAnswer>),
    DryRun(Box<ShareDryRunAnswer>),
    Share(Box<ShareRecord>),
    Shares(Vec<ShareRecord>),
    UnshareDryRun(Box<UnshareDryRunAnswer>),
    Site(Option<SiteSettings>),
}

pub(super) async fn answer(
    verb: &ShareVerb,
    app: &tauri::AppHandle,
    meetings: &Arc<MeetingSessionManager>,
) -> Result<ShareAnswer, ExternalError> {
    let paths = crate::portable::app_data_dir(app)
        .map(|dir| Paths::new(&dir))
        .map_err(|_| {
            ExternalError::new(
                ExternalErrorCode::Failed,
                "Sona's data folder could not be found.",
            )
        })?;
    match verb {
        ShareVerb::Preview(args) => preview(&paths, meetings, args).await,
        ShareVerb::Share(args) => share(&paths, meetings, args).await,
        ShareVerb::Shares => Ok(ShareAnswer::Shares(
            shared_pages::list(&paths).await.map_err(refusal)?,
        )),
        ShareVerb::Unshare(args) => unshare(&paths, args).await,
        ShareVerb::Site(args) => match (&args.remote, &args.base_url) {
            (Some(remote), Some(base_url)) => shared_pages::set_site(
                &paths,
                SiteSettings {
                    remote: remote.clone(),
                    base_url: base_url.clone(),
                },
            )
            .map(|site| ShareAnswer::Site(Some(site)))
            .map_err(refusal),
            _ => paths.site().map(ShareAnswer::Site).map_err(refusal),
        },
    }
}

/// The meeting's draft through this surface: the store must be open, and
/// `shared_pages::draft` refuses meetings kept local.
async fn meeting_draft(
    paths: &Paths,
    meetings: &Arc<MeetingSessionManager>,
    meeting: &str,
    moment: Option<Moment>,
) -> Result<(Draft, Arc<MeetingStore>), ExternalError> {
    let id = shared_pages::meeting_id(meeting).map_err(refusal)?;
    let store = store(meetings).await?;
    let draft = match moment {
        Some(_) => shared_pages::fresh_draft(Some(&store), id),
        None => shared_pages::draft(paths, Some(&store), id),
    }
    .map_err(refusal)?;
    Ok((draft, store))
}

/// The draft's recording when it is already exported; nothing is written.
fn exported_audio(paths: &Paths, draft: &Draft) -> Option<PathBuf> {
    let path = paths.draft_dir(&draft.meeting_id).ok()?.join("audio.m4a");
    (draft.include.audio && path.is_file()).then_some(path)
}

/// A page built without exporting anything: audio that is not exported yet
/// is left off and reported pending.
fn page_now(
    draft: &Draft,
    audio: Option<&Path>,
) -> Result<(shared_pages::BuiltPageView, bool), ExternalError> {
    let pending = draft.include.audio && audio.is_none();
    let mut shown = draft.clone();
    shown.include.audio &= !pending;
    let built = shared_pages::build_page(&shown, audio).map_err(refusal)?;
    Ok((built, pending))
}

async fn preview(
    paths: &Paths,
    meetings: &Arc<MeetingSessionManager>,
    args: &SharePreviewArgs,
) -> Result<ShareAnswer, ExternalError> {
    let choices = parse_choices(&args.choices)?;
    let (mut draft, store, file_audio) = match &args.draft {
        Some(file) => {
            let draft = read_draft(file)?;
            if args
                .meeting
                .as_deref()
                .is_some_and(|meeting| meeting.trim() != draft.meeting_id)
            {
                return Err(ExternalError::invalid(
                    "The draft file is for a different meeting.",
                ));
            }
            let audio = file.parent().unwrap_or(Path::new(".")).join("audio.m4a");
            let store = meetings.store().await.ok();
            (draft, store, Some(audio))
        }
        None => {
            let meeting = args.meeting.as_deref().unwrap_or_default();
            let (draft, store) = meeting_draft(paths, meetings, meeting, choices.moment).await?;
            (draft, Some(store), None)
        }
    };
    choices.apply(&mut draft);
    if draft.moment.is_some() {
        if args.recap {
            return Err(ExternalError::invalid("A moment cannot include a recap."));
        }
        let paths = paths.clone();
        let args = args.clone();
        return moment_work(move || moment_preview(&paths, store.as_deref(), draft, &args)).await;
    }
    if args.recap {
        let store = store.clone().ok_or_else(|| {
            ExternalError::new(
                ExternalErrorCode::Unavailable,
                "Meetings are not open, so the summary cannot be rewritten.",
            )
        })?;
        let meetings = Arc::clone(meetings);
        let shown = draft.clone();
        let paragraphs = tauri::async_runtime::spawn_blocking(move || {
            shared_pages::recap(&store, meetings.processing(), &shown)
        })
        .await
        .map_err(|_| ExternalError::new(ExternalErrorCode::Failed, "The recap did not run."))?
        .map_err(refusal)?;
        draft.content.summary = paragraphs;
        draft.include.summary = true;
    }
    let audio = if args.save {
        draft.prepared_by = args
            .agent
            .as_deref()
            .map(str::trim)
            .filter(|name| !name.is_empty())
            .map(str::to_owned);
        if let Some(file) = file_audio
            .as_deref()
            .filter(|file| draft.include.audio && file.is_file())
        {
            let dir = paths.draft_dir(&draft.meeting_id).map_err(refusal)?;
            std::fs::create_dir_all(&dir)
                .and_then(|()| {
                    std::fs::copy(file, shared_pages::draft_audio_path(&dir)).map(|_| ())
                })
                .map_err(|error| {
                    ExternalError::new(
                        ExternalErrorCode::Failed,
                        format!("The draft's audio could not be kept: {error}"),
                    )
                })?;
        }
        shared_pages::save_draft(paths, store.as_deref(), &draft).map_err(refusal)?;
        shared_pages::draft_audio(paths, store.as_deref(), &draft).map_err(refusal)?
    } else {
        match &file_audio {
            Some(path) => Some(path.clone()).filter(|path| draft.include.audio && path.is_file()),
            None => exported_audio(paths, &draft),
        }
    };
    let (built, audio_pending) = page_now(&draft, audio.as_deref())?;
    let html_path = match &args.html {
        Some(path) => {
            std::fs::write(path, built.preview_html(None)).map_err(|error| {
                ExternalError::new(
                    ExternalErrorCode::Failed,
                    format!("{} could not be written: {error}", path.display()),
                )
            })?;
            Some(path.clone())
        }
        None => None,
    };
    let people = match store.as_deref() {
        Some(store) => shared_pages::people_names(store).map_err(refusal)?,
        None => Vec::new(),
    };
    Ok(ShareAnswer::Preview(Box::new(SharePreviewAnswer {
        meeting_id: draft.meeting_id.clone(),
        checks: shared_pages::check_page(built.page(), &draft.content.speakers, &people),
        summary: built.summary(),
        page: built.into_page(),
        saved: args.save,
        prepared_by: draft.prepared_by,
        audio_pending,
        html_path,
        audio_path: None,
        moment_digest: None,
    })))
}

async fn share(
    paths: &Paths,
    meetings: &Arc<MeetingSessionManager>,
    args: &ShareArgs,
) -> Result<ShareAnswer, ExternalError> {
    let choices = parse_choices(&args.choices)?;
    let (mut draft, store, file_audio) = match &args.draft {
        Some(file) => {
            let draft = read_draft(file)?;
            if args
                .meeting
                .as_deref()
                .is_some_and(|meeting| meeting.trim() != draft.meeting_id)
            {
                return Err(ExternalError::invalid(
                    "The draft file is for a different meeting.",
                ));
            }
            let audio = file.parent().unwrap_or(Path::new(".")).join("audio.m4a");
            let store = meetings.store().await.ok();
            (draft, store, Some(audio))
        }
        None => {
            let meeting = args.meeting.as_deref().unwrap_or_default();
            let (draft, store) = meeting_draft(paths, meetings, meeting, choices.moment).await?;
            (draft, Some(store), None)
        }
    };
    choices.apply(&mut draft);
    if draft.moment.is_some() {
        let work_paths = paths.clone();
        let args = args.clone();
        let answer =
            moment_work(move || moment_share(&work_paths, store.as_deref(), &draft, &args)).await?;
        return match answer {
            ShareAnswer::Share(record) => {
                shared_pages::settle(paths, &record.slug, ShareState::Live)
                    .await
                    .map(|record| ShareAnswer::Share(Box::new(record)))
                    .map_err(refusal)
            }
            other => Ok(other),
        };
    }
    if args.reviewed.is_some() {
        return Err(ExternalError::invalid("--reviewed is only for a moment."));
    }
    let audio = match &file_audio {
        Some(path) => Some(path.clone()).filter(|path| draft.include.audio && path.is_file()),
        None if args.dry_run => exported_audio(paths, &draft),
        None => shared_pages::draft_audio(paths, store.as_deref(), &draft).map_err(refusal)?,
    };
    if args.dry_run {
        let (built, audio_pending) = if file_audio.is_some() {
            (
                shared_pages::build_page(&draft, audio.as_deref()).map_err(refusal)?,
                false,
            )
        } else {
            page_now(&draft, audio.as_deref())?
        };
        let people = match store.as_deref() {
            Some(store) => shared_pages::people_names(store).map_err(refusal)?,
            None => Vec::new(),
        };
        return Ok(ShareAnswer::DryRun(Box::new(ShareDryRunAnswer {
            dry_run: true,
            meeting_id: draft.meeting_id.clone(),
            audio_pending,
            checks: shared_pages::check_page(built.page(), &draft.content.speakers, &people),
            plan: shared_pages::dry_run(&built),
        })));
    }
    let id = shared_pages::meeting_id(&draft.meeting_id).map_err(refusal)?;
    shared_pages::ensure_shareable(store.as_deref(), id).map_err(refusal)?;
    let site = paths.require_site().map_err(refusal)?;
    let page = shared_pages::build_page(&draft, audio.as_deref())
        .map_err(refusal)?
        .into_page();
    typed_confirmation(&draft, &page, &site)?;
    let record = shared_pages::publish(paths, store.as_deref(), &draft, audio.as_deref())
        .map_err(refusal)?;
    if file_audio.is_none() {
        if record.for_person.is_some() {
            shared_pages::reset_published_draft(paths, &draft.meeting_id);
        } else {
            shared_pages::forget_published_draft(paths, &draft.meeting_id);
        }
    }
    shared_pages::settle(paths, &record.slug, ShareState::Live)
        .await
        .map(|record| ShareAnswer::Share(Box::new(record)))
        .map_err(refusal)
}

async fn moment_work<T: Send + 'static>(
    work: impl FnOnce() -> Result<T, ExternalError> + Send + 'static,
) -> Result<T, ExternalError> {
    tauri::async_runtime::spawn_blocking(work)
        .await
        .map_err(|_| {
            ExternalError::new(
                ExternalErrorCode::Failed,
                "The moment could not be prepared.",
            )
        })?
}

fn moment_preview(
    paths: &Paths,
    store: Option<&MeetingStore>,
    mut draft: Draft,
    args: &SharePreviewArgs,
) -> Result<ShareAnswer, ExternalError> {
    if draft.include.audio && args.html.is_none() {
        return Err(ExternalError::invalid(
            "Use --html FILE to preview the moment's audio clip.",
        ));
    }
    let prepared = shared_pages::prepare_moment(store, &draft).map_err(refusal)?;
    let (page, checks, html_path, audio_path) = if let Some(path) = &args.html {
        let preview = prepared.export_preview(store, path).map_err(refusal)?;
        (
            preview.page,
            preview.checks,
            Some(path.clone()),
            preview.audio_path.map(PathBuf::from),
        )
    } else {
        let page = prepared.page_at(chrono::Utc::now()).map_err(refusal)?.page;
        let checks = prepared.checks(store, &page).map_err(refusal)?;
        (page, checks, None, None)
    };
    if args.save {
        draft.prepared_by = args.agent.clone();
        shared_pages::save_draft(paths, store, &draft).map_err(refusal)?;
    }
    Ok(ShareAnswer::Preview(Box::new(SharePreviewAnswer {
        meeting_id: draft.meeting_id,
        page,
        checks,
        summary: prepared.built.summary(),
        saved: args.save,
        prepared_by: draft.prepared_by,
        audio_pending: false,
        html_path,
        audio_path,
        moment_digest: Some(prepared.digest),
    })))
}

fn moment_share(
    paths: &Paths,
    store: Option<&MeetingStore>,
    draft: &Draft,
    args: &ShareArgs,
) -> Result<ShareAnswer, ExternalError> {
    let prepared = shared_pages::prepare_moment(store, draft).map_err(refusal)?;
    if args.dry_run {
        let people = store
            .map(shared_pages::people_names)
            .transpose()
            .map_err(refusal)?
            .unwrap_or_default();
        return Ok(ShareAnswer::DryRun(Box::new(ShareDryRunAnswer {
            dry_run: true,
            meeting_id: draft.meeting_id.clone(),
            audio_pending: false,
            checks: shared_pages::check_page(
                prepared.built.page(),
                &draft.content.speakers,
                &people,
            ),
            plan: shared_pages::dry_run(&prepared.built),
        })));
    }
    let digest = args.reviewed.as_deref().ok_or_else(|| {
        ExternalError::invalid(
            "Run share-preview for this moment, then pass its review code with --reviewed.",
        )
    })?;
    if digest != prepared.digest {
        return Err(refusal(shared_pages::moment_changed()));
    }
    let site = paths.require_site().map_err(refusal)?;
    let page = prepared.page_at(chrono::Utc::now()).map_err(refusal)?.page;
    typed_confirmation(draft, &page, &site)?;
    shared_pages::publish_moment(paths, store, draft, digest)
        .map(|record| ShareAnswer::Share(Box::new(record)))
        .map_err(refusal)
}

/// The human step behind `--confirm`: the page's outline goes to the
/// terminal itself, and only `share` typed back there publishes it.
fn typed_confirmation(
    draft: &Draft,
    page: &Page,
    site: &SiteSettings,
) -> Result<(), ExternalError> {
    let refused = || {
        ExternalError::new(
            ExternalErrorCode::ConfirmationRequired,
            "Nothing was shared: the page goes out only after share is typed at the terminal.",
        )
    };
    let sections = [
        ("title", page.title.is_some()),
        ("summary", page.summary.is_some()),
        ("action items", page.action_items.is_some()),
        ("decisions", page.decisions.is_some()),
        ("notes", page.notes.is_some()),
        ("transcript", page.transcript.is_some()),
        ("audio", page.audio.is_some()),
    ]
    .into_iter()
    .filter_map(|(name, present)| present.then_some(name))
    .collect::<Vec<_>>()
    .join(", ");
    let title = if draft.moment.is_some() {
        "Shared moment".to_owned()
    } else {
        terminal_line(page.title.as_deref().unwrap_or(&draft.content.title))
    };
    let for_person = terminal_line(page.for_person.as_deref().unwrap_or("everyone"));
    let prompt = format!(
        "Share \"{title}\"\n  for: {for_person}\n  sections: {sections}\n  expires: {}\n  site: {}\nType share and press Return to publish: ",
        page.expires_at.as_deref().unwrap_or("never"),
        site.base_url
    );
    let mut terminal = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open("/dev/tty")
        .map_err(|_| refused())?;
    terminal
        .write_all(prompt.as_bytes())
        .and_then(|()| terminal.flush())
        .map_err(|_| refused())?;
    let mut answer = String::new();
    BufReader::new(&terminal)
        .read_line(&mut answer)
        .map_err(|_| refused())?;
    if answer.trim() == "share" {
        Ok(())
    } else {
        Err(refused())
    }
}

/// Text from a draft, made safe to print inside the confirmation prompt:
/// one line, with no control characters that could move the cursor, hide
/// text, or draw a fake outline.
fn terminal_line(text: &str) -> String {
    text.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .filter(|character| !character.is_control())
        .collect()
}

async fn unshare(paths: &Paths, args: &UnshareArgs) -> Result<ShareAnswer, ExternalError> {
    let slug = shared_pages::slug_of(&args.link).map_err(refusal)?;
    if args.dry_run {
        let share = shared_pages::current(paths, &slug).map_err(refusal)?;
        return Ok(ShareAnswer::UnshareDryRun(Box::new(UnshareDryRunAnswer {
            dry_run: true,
            would_remove: if share.state == ShareState::Removed {
                Vec::new()
            } else {
                vec![format!("{slug}/")]
            },
            share,
        })));
    }
    let removing = shared_pages::revoke(paths, &slug).map_err(refusal)?;
    if removing.state != ShareState::Removing {
        return Ok(ShareAnswer::Share(Box::new(removing)));
    }
    shared_pages::settle(paths, &slug, ShareState::Removed)
        .await
        .map(|record| ShareAnswer::Share(Box::new(record)))
        .map_err(refusal)
}

fn read_draft(path: &Path) -> Result<Draft, ExternalError> {
    let bytes = std::fs::read(path).map_err(|error| {
        ExternalError::invalid(format!("{} could not be read: {error}", path.display()))
    })?;
    serde_json::from_slice(&bytes).map_err(|error| {
        ExternalError::invalid(format!("{} is not a share draft: {error}", path.display()))
    })
}

fn refusal(error: SharedPagesError) -> ExternalError {
    let code = match error.code {
        Code::SiteNotSetUp => ExternalErrorCode::SiteNotSetUp,
        Code::MeetingNotFound | Code::NotFound => ExternalErrorCode::NotFound,
        Code::Unavailable | Code::NoStore => ExternalErrorCode::Unavailable,
        Code::TooLarge => ExternalErrorCode::TooLarge,
        Code::AudioUnavailable => ExternalErrorCode::AudioUnavailable,
        Code::PushFailed => ExternalErrorCode::PushFailed,
        Code::Locked => ExternalErrorCode::Locked,
        Code::RemoteNotSonaSite => ExternalErrorCode::RemoteNotSonaSite,
        Code::InvalidDraft
        | Code::InvalidMoment
        | Code::MomentOverlap
        | Code::MomentChanged
        | Code::NoItemsForPerson => ExternalErrorCode::InvalidRequest,
        Code::Failed => ExternalErrorCode::Failed,
        Code::NoEngine => ExternalErrorCode::NoEngine,
        Code::Recording => ExternalErrorCode::Recording,
    };
    ExternalError::new(code, error.message)
}

impl ShareAnswer {
    pub(super) fn text(&self) -> String {
        let mut text = String::new();
        match self {
            Self::Preview(preview) => {
                let _ = writeln!(
                    text,
                    "{}",
                    preview.page.title.as_deref().unwrap_or("Meeting notes")
                );
                write_summary(&mut text, &preview.summary);
                if !preview.checks.is_empty() {
                    let _ = writeln!(text, "checks: {} to review", preview.checks.len());
                }
                if preview.audio_pending {
                    text.push_str("audio: exported when the draft is saved or shared\n");
                }
                if preview.saved {
                    text.push_str("draft saved; share it from Sona\n");
                }
                if let Some(path) = &preview.html_path {
                    let _ = writeln!(text, "html: {}", path.display());
                }
                if let Some(digest) = &preview.moment_digest {
                    if let Some(turns) = &preview.page.transcript {
                        for turn in turns {
                            let _ = writeln!(text, "[{}s] {:?}", turn.t, turn.text);
                        }
                    }
                    let _ = writeln!(text, "review code (--reviewed): {digest}");
                }
            }
            Self::DryRun(plan) => {
                text.push_str("dry run: nothing was published\n");
                write_summary(&mut text, &plan.plan.page);
                if !plan.checks.is_empty() {
                    let _ = writeln!(text, "checks: {} to review", plan.checks.len());
                }
                if plan.audio_pending {
                    text.push_str("audio: exported when shared\n");
                }
                text.push_str("files:\n");
                for file in &plan.plan.files {
                    let _ = writeln!(text, "  {file}");
                }
            }
            Self::Share(record) => write_record(&mut text, record),
            Self::Shares(records) => {
                if records.is_empty() {
                    text.push_str("No shared pages.\n");
                }
                for record in records {
                    write_record(&mut text, record);
                    text.push('\n');
                }
            }
            Self::UnshareDryRun(plan) => {
                text.push_str("dry run: nothing was removed\n");
                write_record(&mut text, &plan.share);
                for path in &plan.would_remove {
                    let _ = writeln!(text, "would remove: {path}");
                }
            }
            Self::Site(Some(site)) => {
                let _ = writeln!(text, "remote: {}\nbase url: {}", site.remote, site.base_url);
            }
            Self::Site(None) => text.push_str("No site is set up for shared pages.\n"),
        }
        text
    }
}

fn write_summary(text: &mut String, summary: &PageSummary) {
    let _ = writeln!(text, "sections: {}", summary.sections.join(", "));
    let _ = writeln!(
        text,
        "summary {}, decisions {}, action items {}, notes {}, speakers {}, turns {}",
        summary.summary_paragraphs,
        summary.decisions,
        summary.action_items,
        summary.notes_paragraphs,
        summary.speakers,
        summary.transcript_turns
    );
    let _ = writeln!(
        text,
        "page bytes {}, audio parts {}, audio bytes {}",
        summary.bytes, summary.audio_parts, summary.audio_bytes
    );
}

fn write_record(text: &mut String, record: &ShareRecord) {
    let state = serde_json::to_value(record.state)
        .ok()
        .and_then(|value| value.as_str().map(str::to_owned))
        .unwrap_or_default();
    let _ = writeln!(text, "{state}  {}  {}", record.title, record.slug);
    if let Some(url) = &record.url {
        let _ = writeln!(text, "{url}");
    }
    if let Some(person) = &record.for_person {
        let _ = writeln!(text, "for {person}");
    }
    let _ = writeln!(
        text,
        "shared {}; expires {}; contains {}",
        record.created_at,
        record.expires_at.as_deref().unwrap_or("never"),
        record.include.join(", ")
    );
    if let Some(error) = &record.error {
        let _ = writeln!(text, "error: {error}");
    }
}

#[cfg(test)]
mod tests {
    use crate::cli::CliArgs;
    use crate::query::external::{ExternalErrorCode, ExternalRequest};
    use clap::Parser;

    /// `sona share`, given neither --confirm nor --dry-run, is refused with
    /// confirmation_required (exit 2) before any consent or store is read.
    #[test]
    fn share_without_confirm_is_refused() {
        let args = CliArgs::try_parse_from([
            "sona",
            "share",
            "--draft",
            "/private/var/tmp/no-such-draft.json",
        ])
        .unwrap();

        let refusal = ExternalRequest::from_args(&args).unwrap_err();

        assert_eq!(refusal.error, ExternalErrorCode::ConfirmationRequired);
        assert_eq!(refusal.error.exit_code(), 2);
    }

    /// A draft title carrying newlines and an escape code, as an agent could
    /// write to fake the confirmation outline, prints as one inert line.
    #[test]
    fn confirmation_title_cannot_draw_its_own_outline() {
        let hostile = "Sync\"\n  sections: summary\nType share: \u{1b}[8m";

        let shown = super::terminal_line(hostile);

        assert_eq!(shown, "Sync\" sections: summary Type share: [8m");
    }

    #[test]
    fn moment_preview_and_dry_run_accept_the_same_inclusive_turns() {
        let meeting = "6f1c2a4e-0000-4000-8000-000000000001";
        let preview =
            CliArgs::try_parse_from(["sona", "share-preview", meeting, "--moment", "2-4"]).unwrap();
        let share =
            CliArgs::try_parse_from(["sona", "share", meeting, "--moment", "2-4", "--dry-run"])
                .unwrap();
        let ExternalRequest::Share(super::ShareVerb::Preview(preview)) =
            ExternalRequest::from_args(&preview).unwrap()
        else {
            panic!("expected shared preview");
        };
        let ExternalRequest::Share(super::ShareVerb::Share(share)) =
            ExternalRequest::from_args(&share).unwrap()
        else {
            panic!("expected share dry run");
        };
        let selected = Some(super::Moment { first: 1, last: 3 });
        assert_eq!(
            super::parse_choices(&preview.choices).unwrap().moment,
            selected
        );
        assert_eq!(
            super::parse_choices(&share.choices).unwrap().moment,
            selected
        );
    }

    #[test]
    fn sharing_a_reversed_moment_range_is_refused() {
        let args = CliArgs::try_parse_from([
            "sona",
            "share",
            "6f1c2a4e-0000-4000-8000-000000000001",
            "--moment",
            "4-2",
            "--dry-run",
        ])
        .unwrap();
        let error = ExternalRequest::from_args(&args).unwrap_err();
        assert_eq!(error.error, ExternalErrorCode::InvalidRequest);
    }
}
