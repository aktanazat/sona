use std::fs;

use chrono::{TimeZone, Utc};

use super::checks::{check_page, ShareCheckKind, ShareCheckSection};
use super::content::{
    page_from_draft, ActionItem, Draft, DraftContent, Include, SpeakerMode, Turn, DRAFT_VERSION,
};
use super::site::{write_tree, Change, EXPIRES_FILE, MARKER, PAGE_FILE};
use super::{blurb_of, draft, publish, Code, Paths};
use crate::meeting::detection::machine::{
    CalendarAttendee, CalendarEventSummary, ParticipationStatus,
};
use crate::meeting::series_types::MeetingSeriesRemoteOptOutSetRequest;
use crate::meeting::store::workflow_core_tests::{reviewable_meeting, store};
use crate::meeting::types::{MeetingOperationId, MeetingSessionId};

const WHEN: i64 = 1_772_640_000_000;

fn invented_draft() -> Draft {
    Draft {
        version: DRAFT_VERSION,
        meeting_id: "6f1c2a4e-0000-4000-8000-000000000001".to_owned(),
        prepared_by: None,
        include: Include {
            title: true,
            summary: true,
            action_items: true,
            decisions: false,
            notes: false,
            transcript: true,
            audio: false,
        },
        speakers: SpeakerMode::Numbered,
        for_person: None,
        moment: None,
        expires_in_days: None,
        content: DraftContent {
            title: "Greenhouse sensor review".to_owned(),
            date: Some("2026-03-04T15:00:00Z".to_owned()),
            duration_s: Some(1800),
            summary: vec!["The humidity sensors drift after two weeks.".to_owned()],
            decisions: vec!["Switch suppliers before the spring order.".to_owned()],
            action_items: vec![ActionItem {
                text: "Recalibrate bench three.".to_owned(),
                owner: None,
                due: None,
            }],
            notes: vec!["Ask about the warranty quietly.".to_owned()],
            speakers: vec!["Odile Brask".to_owned(), "Teodor Vance".to_owned()],
            transcript: vec![
                Turn {
                    s: 1,
                    t: 0.0,
                    text: "Bench three reads high again.".to_owned(),
                },
                Turn {
                    s: 0,
                    t: 4.5,
                    text: "Then we recalibrate it this week.".to_owned(),
                },
            ],
        },
        audio_available: false,
    }
}

/// A numbered page, given a draft whose speakers have names and whose notes
/// and decisions are turned off, carries none of those names or words.
#[test]
fn numbered_page_leaves_out_speaker_names_and_excluded_sections() {
    let shared_at = Utc.with_ymd_and_hms(2026, 3, 5, 9, 0, 0).unwrap();
    let built = page_from_draft(&invented_draft(), None, shared_at).unwrap();
    let json = String::from_utf8(built.json).unwrap();

    let leaked: Vec<&str> = [
        "Odile Brask",
        "Teodor Vance",
        "Ask about the warranty quietly.",
        "Switch suppliers before the spring order.",
    ]
    .into_iter()
    .filter(|private| json.contains(private))
    .collect();

    assert_eq!(leaked, Vec::<&str>::new(), "page: {json}");
    assert_eq!(
        built.page.speakers,
        Some(vec!["Speaker 1".to_owned(), "Speaker 2".to_owned()])
    );
}

/// A one-person page names that person and keeps only her action items; the
/// name matches however it is spaced or cased, and a page for a person
/// with no items, or with action items left off, is refused.
#[test]
fn person_page_keeps_only_the_persons_items() {
    let mut draft = invented_draft();
    draft.content.action_items = vec![
        ActionItem {
            text: "Recalibrate bench three.".to_owned(),
            owner: Some("  jane   doe ".to_owned()),
            due: None,
        },
        ActionItem {
            text: "Book the cold room.".to_owned(),
            owner: Some("Teodor Vance".to_owned()),
            due: None,
        },
        ActionItem {
            text: "File the drift report.".to_owned(),
            owner: None,
            due: None,
        },
    ];
    let shared_at = Utc.with_ymd_and_hms(2026, 3, 5, 9, 0, 0).unwrap();

    draft.for_person = Some("JANE  DOE".to_owned());
    let page = page_from_draft(&draft, None, shared_at).unwrap().page;
    assert_eq!(page.for_person.as_deref(), Some("JANE DOE"));
    let items = page.action_items.as_deref().unwrap();
    assert_eq!(items.len(), 1);
    assert_eq!(items[0].text, "Recalibrate bench three.");

    for (person, items_on) in [("Nobody Here", true), ("Teodor Vance", false)] {
        draft.for_person = Some(person.to_owned());
        draft.include.action_items = items_on;
        let Err(error) = page_from_draft(&draft, None, shared_at) else {
            panic!("a page for {person} with none of their items is refused");
        };
        assert_eq!(error.code, Code::NoItemsForPerson);
    }
}

/// The checks flag a phone number, an address, an amount, a long digit run
/// and a person who was not in the meeting, each once and exactly as it
/// reads — but not a date, a date beside a time, a year, a version, a
/// speaker or the person the page is for.
#[test]
fn checks_flag_only_what_should_be_replaced() {
    let mut draft = invented_draft();
    draft.include.decisions = true;
    draft.include.notes = true;
    draft.for_person = Some("Marta Illen".to_owned());
    draft.content.title = "Greenhouse sensor review on 2026-11-10".to_owned();
    draft.content.summary = vec![
        "Call Odile Brask on +1 (415) 555-0132 about the drift. The review also covered Marta Illen, Al Reiss and Ted.".to_owned(),
    ];
    draft.content.decisions =
        vec!["Pay $4,500 to mirela@example.com before 10:00 on Tuesday.".to_owned()];
    draft.content.action_items = vec![ActionItem {
        text: "Follow up on ticket 9912034 by Odile Brask.".to_owned(),
        owner: Some("Marta Illen".to_owned()),
        due: Some("2026-11-12".to_owned()),
    }];
    draft.content.notes = vec![
        "The invoice was 2026 dollars for firmware 1.2.3.".to_owned(),
        "Next check-in 2026-11-24 10:30 at the shed.".to_owned(),
        "Pay $420, then call +1 (415) 555-0132 again.".to_owned(),
    ];
    draft.content.transcript = vec![
        Turn {
            s: 0,
            t: 0.0,
            text: "Order placed in 2026, total $850.".to_owned(),
        },
        Turn {
            s: 1,
            t: 4.5,
            text: "The link is https://example.com/spec.".to_owned(),
        },
    ];
    let people = [
        vec!["Marta Illen".to_owned()],
        vec!["Al Reiss".to_owned()],
        vec!["Al".to_owned()],
        vec!["Odile Brask".to_owned()],
        vec!["Ted".to_owned(), "Teodor Vance".to_owned()],
    ];
    let shared_at = Utc.with_ymd_and_hms(2026, 3, 5, 9, 0, 0).unwrap();
    let page = page_from_draft(&draft, None, shared_at).unwrap().page;

    let flags: Vec<(ShareCheckKind, ShareCheckSection, String)> =
        check_page(&page, &draft.content.speakers, &people)
            .into_iter()
            .map(|check| (check.kind, check.section, check.text))
            .collect();

    let flagged = |kind: ShareCheckKind, section: ShareCheckSection, text: &str| {
        flags
            .iter()
            .any(|(k, s, t)| *k == kind && *s == section && t == text)
    };
    assert!(flagged(
        ShareCheckKind::Phone,
        ShareCheckSection::Summary,
        "+1 (415) 555-0132"
    ));
    assert!(flagged(
        ShareCheckKind::Email,
        ShareCheckSection::Decisions,
        "mirela@example.com"
    ));
    assert!(flagged(
        ShareCheckKind::Money,
        ShareCheckSection::Decisions,
        "$4,500"
    ));
    assert!(flagged(
        ShareCheckKind::Number,
        ShareCheckSection::ActionItems,
        "9912034"
    ));
    assert!(flagged(
        ShareCheckKind::Link,
        ShareCheckSection::Transcript,
        "https://example.com/spec"
    ));
    assert!(flagged(
        ShareCheckKind::Money,
        ShareCheckSection::Transcript,
        "$850"
    ));
    assert!(flagged(
        ShareCheckKind::Money,
        ShareCheckSection::Notes,
        "$420"
    ));
    assert!(flagged(
        ShareCheckKind::Person,
        ShareCheckSection::Summary,
        "Al Reiss"
    ));
    assert_eq!(
        flags
            .iter()
            .filter(|(_, _, found)| found == "+1 (415) 555-0132")
            .count(),
        1,
        "a repeated number is one flag: {flags:?}"
    );
    assert!(
        !flags.iter().any(|(_, _, found)| {
            found.contains("2026-") || found.contains("10:30") || found == "Marta Illen"
        }),
        "no date, time or the page's own person is flagged: {flags:?}"
    );

    for text in [
        "2026-11-10",
        "2026-11-12",
        "10:00",
        "2026",
        "1.2.3",
        "Al",
        "Ted",
    ] {
        assert!(
            !flags.iter().any(|(_, _, found)| found.as_str() == text),
            "{text} should not be flagged: {flags:?}"
        );
    }
    assert!(
        !flags
            .iter()
            .any(|(kind, _, found)| *kind == ShareCheckKind::Person
                && (found == "Odile Brask" || found == "Teodor Vance")),
        "a speaker is never flagged: {flags:?}"
    );
}

/// The share's blurb is the first sentence of the first summary paragraph
/// on the page, capped at 200 characters, and absent without a summary.
#[test]
fn blurb_is_the_first_sentence_within_two_hundred_chars() {
    let shared_at = Utc.with_ymd_and_hms(2026, 3, 5, 9, 0, 0).unwrap();
    let mut draft = invented_draft();
    draft.content.summary = vec![
        "The sensors cost $4.50 each. More detail follows.".to_owned(),
        "Second paragraph.".to_owned(),
    ];
    let page = page_from_draft(&draft, None, shared_at).unwrap().page;
    assert_eq!(
        blurb_of(&page).as_deref(),
        Some("The sensors cost $4.50 each.")
    );

    draft.content.summary = vec!["x".repeat(300)];
    let page = page_from_draft(&draft, None, shared_at).unwrap().page;
    assert_eq!(
        blurb_of(&page).map(|blurb| blurb.chars().count()),
        Some(200)
    );

    draft.include.summary = false;
    let page = page_from_draft(&draft, None, shared_at).unwrap().page;
    assert_eq!(blurb_of(&page), None);
}

/// Rebuilding the site for a new share, given one share whose `expires` time
/// has passed and one still live, removes the expired one and keeps the live.
#[test]
fn site_rebuild_drops_expired_shares() {
    let root = tempfile::tempdir().unwrap();
    let now = 1_800_000_000_i64;
    let expired = "expiredExpiredExpired0";
    let live = "liveLiveLiveLiveLive00";
    for (slug, expires) in [(expired, now - 1), (live, now + 3_600)] {
        let share = root.path().join(slug);
        fs::create_dir_all(&share).unwrap();
        fs::write(share.join(PAGE_FILE), b"sealed").unwrap();
        fs::write(share.join(EXPIRES_FILE), expires.to_string()).unwrap();
    }
    let files = tempfile::tempdir().unwrap();
    fs::write(files.path().join(PAGE_FILE), b"sealed").unwrap();

    write_tree(
        root.path(),
        "https://example.test",
        &Change::Add {
            slug: "newNewNewNewNewNewNew0",
            files: files.path(),
        },
        now,
    )
    .unwrap();

    assert!(!root.path().join(expired).exists());
    assert!(root.path().join(live).join(PAGE_FILE).is_file());
    assert!(root.path().join(MARKER).is_file());
}

/// The deploy workflow's build step, run on a tree holding a share whose slug
/// starts with `-` (base64url slugs can), publishes that share.
#[test]
fn deploy_build_keeps_slug_starting_with_dash() {
    let root = tempfile::tempdir().unwrap();
    let slug = "-IKmJ-WLVs_MccgjGriYog";
    let files = tempfile::tempdir().unwrap();
    fs::write(files.path().join(PAGE_FILE), b"sealed").unwrap();
    write_tree(
        root.path(),
        "https://example.test",
        &Change::Add {
            slug,
            files: files.path(),
        },
        WHEN / 1000,
    )
    .unwrap();

    let workflow = fs::read_to_string(root.path().join(".github/workflows/pages.yml")).unwrap();
    let indent = "          ";
    let script: String = workflow
        .lines()
        .skip_while(|line| !line.trim_end().ends_with("run: |"))
        .skip(1)
        .take_while(|line| line.is_empty() || line.starts_with(indent))
        .map(|line| format!("{}\n", line.strip_prefix(indent).unwrap_or(line)))
        .collect();
    let status = std::process::Command::new("bash")
        .args(["-e", "-c", &script])
        .current_dir(root.path())
        .status()
        .unwrap();

    assert!(status.success());
    assert!(root
        .path()
        .join("_site")
        .join(slug)
        .join(PAGE_FILE)
        .is_file());
}

fn weekly(series_key: &str) -> CalendarEventSummary {
    CalendarEventSummary {
        event_key: format!("{series_key}#weekly"),
        series_key: series_key.to_owned(),
        title: "Weekly".to_owned(),
        attendee_count: 2,
        start_utc_ms: WHEN,
        end_utc_ms: WHEN + 1_800_000,
        attendees: vec![CalendarAttendee {
            name: "Mirela Osk".to_owned(),
            status: ParticipationStatus::Accepted,
            email: Some("mirela@example.com".to_owned()),
            is_self: false,
        }],
        notes: None,
        calendar_name: None,
        location: None,
        url: None,
        place: None,
    }
}

/// A meeting whose series is kept on this Mac, handed to `publish` as a
/// draft file would be, is refused as not found before any site is read,
/// while a meeting from another series gets as far as the missing site.
#[test]
fn kept_local_meeting_is_never_shared() {
    let (_directory, store) = store();
    let data = tempfile::tempdir().unwrap();
    let paths = Paths::new(data.path());
    let kept = reviewable_meeting(&store, "Board prep", WHEN);
    let open = reviewable_meeting(&store, "Garden rota", WHEN);
    store
        .remember_calendar_facts(kept, &weekly("board-prep"))
        .unwrap();
    store
        .remember_calendar_facts(open, &weekly("garden-rota"))
        .unwrap();
    store
        .set_series_remote_opt_out(
            &MeetingSeriesRemoteOptOutSetRequest {
                operation_id: MeetingOperationId::new(),
                series_key: "board-prep".to_owned(),
                remote_intelligence_opt_out: true,
                expected_revision: store.series_revision().unwrap(),
            },
            WHEN,
        )
        .unwrap();
    let draft_for = |id: MeetingSessionId| Draft {
        meeting_id: id.uuid().to_string(),
        ..invented_draft()
    };

    let kept_publish = publish(&paths, Some(&store), &draft_for(kept), None).unwrap_err();
    let kept_draft = draft(&paths, Some(&store), kept).unwrap_err();
    let open_publish = publish(&paths, Some(&store), &draft_for(open), None).unwrap_err();

    assert_eq!(kept_publish.code, Code::MeetingNotFound);
    assert_eq!(kept_draft.code, Code::MeetingNotFound);
    assert_eq!(open_publish.code, Code::SiteNotSetUp);
}

fn moment_fixture(
    overlapping: bool,
    recorded: bool,
) -> super::Result<(
    tempfile::TempDir,
    std::sync::Arc<crate::meeting::store::MeetingStore>,
    Draft,
)> {
    let (directory, store) = store();
    let draft = moment_fixture_in(&store, overlapping, recorded)?;
    Ok((directory, store, draft))
}

fn moment_fixture_in(
    store: &std::sync::Arc<crate::meeting::store::MeetingStore>,
    overlapping: bool,
    recorded: bool,
) -> super::Result<Draft> {
    let packets = (0_u64..)
        .zip([0.875, 0.25, -0.5, -0.875])
        .filter(|_| recorded)
        .map(|(sequence, amplitude)| (sequence * 20_000_000, [amplitude; 320]));
    audio_fixture_in(store, overlapping, packets)
}

fn audio_fixture_in(
    store: &std::sync::Arc<crate::meeting::store::MeetingStore>,
    overlapping: bool,
    packets: impl IntoIterator<Item = (u64, [f32; 320])>,
) -> super::Result<Draft> {
    use crate::meeting::store::{TrackCreation, TranscriptRevisionInput, TranscriptSegmentInput};
    use crate::meeting::types::{
        AudioFormat, CapturedPacket, MeetingPlanId, MeetingStoragePlan, PacketDiscontinuityFlags,
        ProcessingDestination, SourceEpoch, SourceKind, SourceStartReport, SourceTrackId,
        TimestampBridge,
    };
    let session_id = crate::meeting::store::workflow_core_tests::recorded_meeting(
        store,
        "OUTSIDE_TITLE_G2",
        WHEN,
    );
    let plan_id = MeetingPlanId::new();
    store.with_planning_snapshot(|connection| {
        connection.execute(
            "INSERT INTO meeting_run_plans (plan_id,session_id,attempt_number,schema_version,
                 consent_id,canonical_plan_json,created_at_utc_ms) VALUES (?1,?2,1,1,'test','{}',1)",
            rusqlite::params![plan_id.uuid().to_string(), session_id.uuid().to_string()],
        )?;
        Ok(())
    }).map_err(super::store_error)?;
    let track_id = SourceTrackId::new();
    let source = SourceKind::Microphone;
    store
        .create_track(TrackCreation {
            session_id,
            plan_id,
            source_kind: source,
            requested: true,
            required: true,
            descriptor_json: "{}",
            report: SourceStartReport {
                track_id,
                source_kind: source,
                format: AudioFormat {
                    sample_rate_hz: 16_000,
                    channels: 1,
                },
                epoch: SourceEpoch::new(0),
                format_epoch: 1,
                timestamp_bridge: TimestampBridge {
                    native_anchor_value: 0,
                    native_timescale: 1_000_000_000,
                    host_monotonic_anchor_ns: 0,
                    session_offset_ns: 0,
                },
            },
        })
        .map_err(super::store_error)?;
    let mut packets = packets.into_iter().peekable();
    if packets.peek().is_some() {
        let mut writer = store
            .open_track_writer(
                session_id,
                track_id,
                MeetingStoragePlan {
                    format_version: 1,
                    record_max_payload_bytes: 4096,
                    checkpoint_interval_ms: 1,
                    source_lane_sample_capacity: 1024,
                    source_lane_descriptor_capacity: 4,
                },
            )
            .map_err(super::store_error)?;
        for (sequence, (timestamp, pcm)) in (0_u64..).zip(packets) {
            let native_timestamp = i64::try_from(timestamp)
                .map_err(|_| super::store_error(crate::meeting::store::StoreError::Invalid))?;
            writer
                .accept(
                    CapturedPacket {
                        track_id,
                        source_epoch: SourceEpoch::new(0),
                        format_epoch: 1,
                        sequence,
                        native_timestamp_value: Some(native_timestamp),
                        native_timestamp_timescale: Some(1_000_000_000),
                        host_monotonic_anchor_ns: Some(timestamp),
                        sample_rate_hz: 16_000,
                        channels: 1,
                        frame_count: 320,
                        discontinuity_flags: PacketDiscontinuityFlags::default(),
                    },
                    &pcm,
                )
                .map_err(super::store_error)?;
        }
        writer.seal().map_err(super::store_error)?;
    }
    let revision = store
        .begin_transcript_revision(TranscriptRevisionInput {
            session_id,
            engine_id: "synthetic",
            model_version: None,
            destination: &ProcessingDestination::Local,
            source_set: &[source],
            language: "en",
        })
        .map_err(super::store_error)?;
    let final_start = if overlapping { 59_000_000 } else { 60_000_000 };
    let segments = [
        (0, 20_000_000, "OUTSIDE_BEFORE_G2", "OUTSIDE_SPEAKER_G2"),
        (20_000_000, 40_000_000, "Keep the blue pebble.", "Aster"),
        (40_000_000, 60_000_000, "Keep the green pebble.", "Clover"),
        (
            final_start,
            80_000_000,
            "OUTSIDE_AFTER_G2",
            "OUTSIDE_SPEAKER_G2",
        ),
    ]
    .map(|(start, end, text, speaker)| TranscriptSegmentInput {
        track_id,
        source_kind: source,
        start_offset_ns: start,
        end_offset_ns: end,
        text: text.to_owned(),
        confidence_milli: None,
        speaker: Some(speaker.to_owned()),
    });
    store
        .append_transcript_segments(session_id, revision, &segments)
        .map_err(super::store_error)?;
    store
        .complete_transcript_revision(session_id, revision)
        .map_err(super::store_error)?;
    let mut draft = super::fresh_draft(Some(store), session_id)?;
    draft.moment = Some(super::Moment { first: 1, last: 2 });
    draft.include.audio = true;
    draft.include.notes = true;
    draft.for_person = Some("OUTSIDE_PERSON_G2".to_owned());
    draft.content.summary = vec!["OUTSIDE_SUMMARY_G2".to_owned()];
    draft.content.decisions = vec!["OUTSIDE_DECISION_G2".to_owned()];
    draft.content.action_items = vec![ActionItem {
        text: "OUTSIDE_ACTION_G2".to_owned(),
        owner: None,
        due: None,
    }];
    draft.content.notes = vec!["OUTSIDE_NOTES_G2".to_owned()];
    Ok(draft)
}

#[cfg(target_os = "macos")]
#[test]
fn sealed_recording_segments_decode_independently_at_the_original_frame_boundary() {
    use crate::cloud_sync::crypto::{open_share_payload, SharePayloadContext, SharePayloadDomain};
    let (directory, store) = store();
    let tones = [400.0_f32, 1200.0].map(|frequency| {
        let mut sample = 0.0;
        [(); 320].map(|()| {
            let value = (std::f32::consts::TAU * frequency * sample / 16_000.0).sin() * 0.6;
            sample += 1.0;
            value
        })
    });
    let draft = audio_fixture_in(
        &store,
        false,
        [44_980_000_000, 45_000_000_000].into_iter().zip(tones),
    )
    .unwrap();
    let id = super::meeting_id(&draft.meeting_id).unwrap();
    let review = store.review_snapshot(id).unwrap();
    let key = [33; 32];
    let slug = "synthetic-segment-test";
    let manifest = super::audio::segments(&store, &review, |index, total, bytes| {
        super::seal_file(
            &key, slug, directory.path(), index, total, SharePayloadDomain::Chunk, bytes,
        ).map(|_| ())
    }).unwrap();
    let timeline = manifest.segments.unwrap();
    assert_eq!(timeline.sample_rate, 16000);
    assert_eq!(timeline.parts.iter().map(|part| (part.start_frame, part.frames)).collect::<Vec<_>>(),
               [(0, 720_000), (720_000, 320)]);
    for (index, part) in (0_u64..).zip(timeline.parts) {
        let sealed = fs::read(directory.path().join(format!("audio.{index}.sona"))).unwrap();
        let audio = open_share_payload(&key, &SharePayloadContext {
            share_id: slug, index, total: 2, domain: SharePayloadDomain::Chunk,
        }, &sealed).unwrap();
        assert_eq!(u64::try_from(audio.len()).unwrap(), part.bytes);
        let encoded = directory.path().join(format!("verified-{index}.mp4"));
        let decoded = directory.path().join(format!("verified-{index}.wav"));
        fs::write(&encoded, audio).unwrap();
        let converted = std::process::Command::new("/usr/bin/afconvert")
            .args(["-f", "WAVE", "-d", "LEI16"]).arg(encoded).arg(&decoded)
            .status().unwrap();
        assert!(converted.success());
        let mut wav = hound::WavReader::open(decoded).unwrap();
        assert_eq!(u64::from(wav.duration()), part.frames);
        wav.seek(u32::try_from(part.frames - 320).unwrap()).unwrap();
        let samples = wav.samples::<i16>().collect::<Result<Vec<_>, _>>().unwrap();
        let energy = |frequency| {
            let mut phase = 0.0_f32;
            let mut sum = 0.0_f32;
            for sample in &samples {
                sum += f32::from(*sample) * phase.sin();
                phase += std::f32::consts::TAU * frequency / 16_000.0;
            }
            sum.abs()
        };
        let (expected, neighbor) = if index == 0 { (400.0, 1200.0) } else { (1200.0, 400.0) };
        assert!(energy(expected) > 5.0 * energy(neighbor));
    }
}

#[test]
fn sealed_moment_has_only_selected_words_and_exact_preview_samples() {
    use crate::cloud_sync::crypto::{open_share_payload, SharePayloadContext, SharePayloadDomain};
    let (directory, store, draft) = moment_fixture(false, true).unwrap();
    let paths = Paths::new(directory.path());
    let preview = super::preview(&paths, Some(&store), &draft, Some(uuid::Uuid::new_v4())).unwrap();
    let prepared = super::prepare_moment(Some(&store), &draft).unwrap();
    let built = prepared.page_at(chrono::DateTime::UNIX_EPOCH).unwrap();
    let root = [23; 32];
    let slug = "synthetic-moment";
    let mut audio = prepared.audio.as_deref().unwrap();
    let (files, _) = super::sealed_files(&root, slug, &built, Some(&mut audio)).unwrap();
    let mut names = fs::read_dir(files.path())
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .collect::<Vec<_>>();
    names.sort();
    assert_eq!(names, ["audio.0.sona", PAGE_FILE]);
    let decrypt = |ciphertext: &[u8], domain| {
        open_share_payload(
            &root,
            &SharePayloadContext {
                share_id: slug,
                index: 0,
                total: 1,
                domain,
            },
            ciphertext,
        )
        .unwrap()
    };
    let json = decrypt(&fs::read(files.path().join(PAGE_FILE)).unwrap(), SharePayloadDomain::Manifest);
    assert!(!String::from_utf8_lossy(&json).contains("OUTSIDE_"));
    let page: super::Page = serde_json::from_slice(&json).unwrap();
    assert_eq!(page.speakers.as_deref().unwrap(), ["Aster", "Clover"]);
    assert_eq!(page.transcript, preview.page.transcript);
    assert_eq!(
        page.transcript
            .unwrap()
            .iter()
            .map(|turn| (turn.t, turn.text.as_str()))
            .collect::<Vec<_>>(),
        [
            (0.0, "Keep the blue pebble."),
            (0.02, "Keep the green pebble.")
        ]
    );
    assert!(
        page.title.is_none()
            && page.duration_s.is_none()
            && page.date.is_none()
            && page.for_person.is_none()
            && page.notes.is_none()
            && page.summary.is_none()
            && page.action_items.is_none()
            && page.decisions.is_none()
    );
    let wav = decrypt(&fs::read(files.path().join("audio.0.sona")).unwrap(), SharePayloadDomain::Chunk);
    assert_eq!(wav, fs::read(preview.audio_path.unwrap()).unwrap());
    let mut reader = hound::WavReader::new(std::io::Cursor::new(wav)).unwrap();
    assert_eq!(reader.spec().sample_rate, 16_000);
    let samples = reader
        .samples::<i16>()
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
    assert_eq!(samples, [vec![8191; 320], vec![-16383; 320]].concat());
}

#[test]
fn moment_does_not_publish_after_selection_or_transcript_changes() {
    let (directory, store, mut draft) = moment_fixture(false, true).unwrap();
    let paths = Paths::new(directory.path());
    let digest = super::preview(&paths, Some(&store), &draft, Some(uuid::Uuid::new_v4()))
        .unwrap()
        .moment_digest
        .unwrap();
    draft.moment = Some(super::Moment { first: 2, last: 2 });
    let changed = super::publish_moment(&paths, Some(&store), &draft, &digest).unwrap_err();
    assert_eq!(changed.code, Code::MomentChanged);
    let id = super::meeting_id(&draft.meeting_id).unwrap();
    let review = store.review_snapshot(id).unwrap();
    let segment_id = review.transcript[2].base.segment_id.uuid().to_string();
    store.with_planning_snapshot(|connection| {
        connection.execute(
            "INSERT INTO meeting_segment_edits (segment_id,edit_sequence,replacement_text,removed,operator_at_utc_ms)
                VALUES (?1,1,'New words',0,1)",
            [segment_id],
        )?;
        Ok(())
    }).unwrap();
    assert_eq!(
        super::publish_moment(&paths, Some(&store), &draft, &digest)
            .unwrap_err()
            .code,
        Code::MomentChanged
    );
    assert!(paths.shares().unwrap().is_empty());
}

#[test]
fn overlapping_unselected_turn_requires_disabling_clip_or_expanding_range() {
    let (directory, store, mut draft) = moment_fixture(true, true).unwrap();
    let paths = Paths::new(directory.path());
    assert_eq!(
        super::preview(&paths, Some(&store), &draft, Some(uuid::Uuid::new_v4()))
            .unwrap_err()
            .code,
        Code::MomentOverlap
    );
    draft.moment.as_mut().unwrap().last = 3;
    let preview = super::preview(&paths, Some(&store), &draft, Some(uuid::Uuid::new_v4())).unwrap();
    assert_eq!(preview.page.transcript.unwrap().len(), 3);
    assert!(preview.audio_path.is_some());
}

#[test]
fn unrecorded_meeting_can_share_the_moment_without_audio() {
    let (directory, store, mut draft) = moment_fixture(false, false).unwrap();
    let paths = Paths::new(directory.path());
    assert_eq!(
        super::preview(&paths, Some(&store), &draft, Some(uuid::Uuid::new_v4()))
            .unwrap_err()
            .code,
        Code::AudioUnavailable
    );
    draft.include.audio = false;
    let preview = super::preview(&paths, Some(&store), &draft, Some(uuid::Uuid::new_v4())).unwrap();
    assert_eq!(preview.page.transcript.unwrap().len(), 2);
    assert_eq!((preview.audio_path, preview.page.audio), (None, None));
}

#[test]
fn moment_publish_does_not_use_preview_audio_after_recording_is_purged() {
    let (directory, store, draft) = moment_fixture(false, true).unwrap();
    let paths = Paths::new(directory.path());
    let preview = super::preview(&paths, Some(&store), &draft, Some(uuid::Uuid::new_v4())).unwrap();
    purge_fixture_audio(&store, &draft);
    assert_eq!(
        super::publish_moment(
            &paths,
            Some(&store),
            &draft,
            &preview.moment_digest.unwrap()
        )
        .unwrap_err()
        .code,
        Code::AudioUnavailable
    );
}

fn purge_fixture_audio(store: &crate::meeting::store::MeetingStore, draft: &Draft) {
    use crate::meeting::types::MeetingRetentionPolicy;
    let id = super::meeting_id(&draft.meeting_id);
    // PANIC: the fixture cannot exercise retention without a committed end time.
    let id = id.expect("fixture meeting id");
    // PANIC: this test needs an ended recording to exercise the real retention sweep.
    store
        .with_planning_snapshot(|connection| {
            connection.execute(
                "UPDATE meeting_sessions SET ended_at_utc_ms = ?1 WHERE id = ?2",
                rusqlite::params![WHEN, &draft.meeting_id],
            )?;
            Ok(())
        })
        .expect("finish synthetic recording");
    // PANIC: the fixture's retention setting is part of its setup.
    let revision = store
        .audio_retention_policy()
        .expect("audio retention policy")
        .revision;
    // PANIC: do not continue the test unless its real part-retention writer runs.
    store
        .set_audio_retention_policy(
            MeetingOperationId::new(),
            WHEN,
            revision,
            &MeetingRetentionPolicy::DeleteAfterDays { days: 30 },
        )
        .expect("set audio retention");
    assert!(matches!(
        store.purge_audio_at(id, WHEN + 31 * 86_400_000),
        Ok(true)
    ));
}

#[test]
fn automatic_moment_preview_files_leave_with_their_owner_or_purge() {
    let (directory, store, mut draft) = moment_fixture(false, true).unwrap();
    let paths = Paths::new(directory.path());
    let owner = Some(uuid::Uuid::new_v4());
    let first = super::preview(&paths, Some(&store), &draft, owner).unwrap();
    let first_audio = first.audio_path.unwrap();
    assert!(std::path::Path::new(&first_audio).is_file());
    assert!(!std::path::Path::new(&first.html_path)
        .starts_with(paths.draft_dir(&draft.meeting_id).unwrap()));
    draft.moment.as_mut().unwrap().first = 2;
    let second = super::preview(&paths, Some(&store), &draft, owner).unwrap();
    assert!(!std::path::Path::new(&first.html_path).exists());
    assert!(!std::path::Path::new(&first_audio).exists());
    let second_audio = second.audio_path.unwrap();
    assert!(std::path::Path::new(&second_audio).is_file());
    store.release_moment_preview(owner.unwrap()).unwrap();
    assert!(!std::path::Path::new(&second.html_path).exists());
    assert!(!std::path::Path::new(&second_audio).exists());

    let third = super::preview(&paths, Some(&store), &draft, owner).unwrap();
    let external = directory.path().join("user-export.html");
    let exported = super::prepare_moment(Some(&store), &draft)
        .unwrap()
        .export_preview(Some(&store), &external)
        .unwrap();
    purge_fixture_audio(&store, &draft);
    assert!(!std::path::Path::new(&third.html_path).exists());
    assert!(!std::path::Path::new(&third.audio_path.unwrap()).exists());
    assert!(external.is_file());
    assert!(std::path::Path::new(&exported.audio_path.unwrap()).is_file());
}

#[test]
fn git_refuses_a_moment_kept_local_while_its_commit_is_staged() {
    let (directory, store, draft) = moment_fixture(false, true).unwrap();
    let id = super::meeting_id(&draft.meeting_id).unwrap();
    let series = "synthetic-privacy";
    store.remember_calendar_facts(id, &weekly(series)).unwrap();
    let prepared = super::prepare_moment(Some(&store), &draft).unwrap();
    let remote = directory.path().join("remote.git");
    let clone = directory.path().join("clone");
    let git = |args: &[&str]| {
        std::process::Command::new("/usr/bin/git")
            .args(args)
            .output()
            .unwrap()
    };
    let remote_name = remote.to_str().unwrap();
    let clone_name = clone.to_str().unwrap();
    assert!(git(&["init", "--bare", "--quiet", remote_name])
        .status
        .success());
    assert!(git(&["init", "--quiet", clone_name]).status.success());
    assert!(git(&["-C", clone_name, "config", "user.name", "Synthetic"])
        .status
        .success());
    assert!(git(&[
        "-C",
        clone_name,
        "config",
        "user.email",
        "fixture@example.invalid"
    ])
    .status
    .success());
    let error = super::git::publish(
        &clone,
        remote_name,
        |dir| {
            fs::write(dir.join(MARKER), b"synthetic").map_err(super::registry::io_failed)?;
            store
                .set_series_remote_opt_out(
                    &MeetingSeriesRemoteOptOutSetRequest {
                        operation_id: MeetingOperationId::new(),
                        series_key: series.to_owned(),
                        remote_intelligence_opt_out: true,
                        expected_revision: store.series_revision().map_err(super::store_error)?,
                    },
                    WHEN,
                )
                .map_err(super::store_error)?;
            Ok(())
        },
        || super::authorize_share(Some(&store), id, true, Some(prepared.source_revision)),
    )
    .unwrap_err();
    assert_eq!(error.code, Code::MeetingNotFound);
    assert!(git(&["--git-dir", remote_name, "show-ref"])
        .stdout
        .is_empty());
}

#[test]
fn holding_publish_permission_does_not_stop_another_recording_checkpoint() {
    use crate::meeting::types::{CapturedPacket, MeetingStoragePlan, SourceEpoch};
    let (_directory, store, draft) = moment_fixture(false, true).unwrap();
    let id = super::meeting_id(&draft.meeting_id).unwrap();
    let other = moment_fixture_in(&store, false, false).unwrap();
    let other_id = super::meeting_id(&other.meeting_id).unwrap();
    let track_id = store.review_snapshot(other_id).unwrap().tracks[0].track_id;
    let mut writer = store
        .open_track_writer(
            other_id,
            track_id,
            MeetingStoragePlan {
                format_version: 1,
                record_max_payload_bytes: 4096,
                checkpoint_interval_ms: 1,
                source_lane_sample_capacity: 1024,
                source_lane_descriptor_capacity: 4,
            },
        )
        .unwrap();
    let gate = super::authorize_share(Some(&store), id, true, None).unwrap();
    let (completed, result) = std::sync::mpsc::channel();
    let worker = std::thread::spawn(move || {
        let checkpoint = writer
            .accept(
                CapturedPacket {
                    track_id,
                    source_epoch: SourceEpoch::new(0),
                    format_epoch: 1,
                    sequence: 0,
                    native_timestamp_value: None,
                    native_timestamp_timescale: None,
                    host_monotonic_anchor_ns: None,
                    sample_rate_hz: 16_000,
                    channels: 1,
                    frame_count: 320,
                    discontinuity_flags: Default::default(),
                },
                &[0.2; 320],
            )
            .and_then(|_| writer.seal());
        let _ = completed.send(checkpoint);
    });
    let checkpoint = result.recv_timeout(std::time::Duration::from_secs(5));
    drop(gate);
    worker.join().unwrap();
    assert_eq!(checkpoint.unwrap(), Ok(()));
    assert_eq!(
        store.review_snapshot(other_id).unwrap().tracks[0].durable_record_count,
        1
    );
}
