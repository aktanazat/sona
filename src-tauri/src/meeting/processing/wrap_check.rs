//! Proactive in-meeting "5-Minute Wrap Check" and Late-Join Catch-Up.
//!
//! Runs 100% locally in <5 ms: compares the live transcript against open
//! talking points, overdue attendee tasks, and unresolved loops from earlier
//! meetings so the user never hangs up forgetting the one thing they meant to
//! ask.

use crate::managers::history::HistoryManager;
use crate::meeting::session::MeetingSessionManager;
use crate::meeting::store::MeetingStore;
use crate::meeting::types::MeetingSessionId;
use serde::Serialize;
use specta::Type;
use std::collections::HashSet;
use std::sync::Arc;
use tauri::{AppHandle, State};

const CLOSING_CUES: &[&str] = &[
    "before we wrap",
    "let's wrap",
    "lets wrap",
    "anything else",
    "last thing",
    "give you time back",
    "give you some time back",
    "we're at time",
    "we are at time",
    "hard stop",
    "next steps",
    "talk soon",
];

#[derive(Clone, Debug, Serialize, Type)]
#[serde(rename_all = "camelCase")]
pub struct WrapCheckItem {
    pub id: String,
    pub kind: String,
    pub person_name: Option<String>,
    pub text: String,
    pub handle: Option<String>,
    pub discussed: bool,
}

#[derive(Clone, Debug, Serialize, Type)]
#[serde(rename_all = "camelCase")]
pub struct MeetingWrapCheck {
    pub session_id: MeetingSessionId,
    pub should_nudge: bool,
    pub reason: String,
    pub minutes_remaining: Option<i64>,
    pub closing_cue_heard: bool,
    pub unasked: Vec<WrapCheckItem>,
    pub discussed_count: u32,
}

#[derive(Clone, Debug, Serialize, Type)]
#[serde(rename_all = "camelCase")]
pub struct MeetingLateCatchup {
    pub session_id: MeetingSessionId,
    pub minutes_covered: u32,
    pub line_count: u32,
    pub bullets: Vec<String>,
    pub speakers: Vec<String>,
}

fn content_tokens(text: &str) -> HashSet<String> {
    const STOP: &[&str] = &[
        "the", "and", "for", "with", "that", "this", "from", "about", "have", "will", "into",
        "your", "their", "they", "them", "what", "when", "where", "which", "would", "could",
        "should", "check", "ask", "follow", "update", "send", "make", "need", "talk",
    ];
    text.split(|c: char| !c.is_alphanumeric())
        .map(str::to_ascii_lowercase)
        .filter(|w| w.len() >= 3 && !STOP.contains(&w.as_str()))
        .collect()
}

pub(crate) fn item_discussed(item_text: &str, transcript_tokens: &HashSet<String>) -> bool {
    let tokens = content_tokens(item_text);
    if tokens.is_empty() {
        return false;
    }
    let hits = tokens
        .iter()
        .filter(|t| transcript_tokens.contains(*t))
        .count();
    // >=2 content words matched, or single distinctive token when short.
    hits >= 2 || (tokens.len() <= 2 && hits >= 1)
}

fn has_closing_cue(recent_lines: &[String]) -> bool {
    let tail = recent_lines
        .iter()
        .rev()
        .take(6)
        .cloned()
        .collect::<Vec<_>>()
        .join(" ")
        .to_ascii_lowercase();
    CLOSING_CUES.iter().any(|cue| tail.contains(cue))
}

pub(crate) fn compute_wrap_check(
    store: &MeetingStore,
    history: &HistoryManager,
    session_id: MeetingSessionId,
    now_ms: i64,
) -> Result<MeetingWrapCheck, String> {
    let conn = store
        .connection()
        .map_err(|_| "Meeting store unavailable.".to_string())?;
    let sid_str = session_id.uuid().to_string();
    // Gather live transcript lines from the latest transcript revision.
    let latest_rev: Option<String> = conn
        .query_row(
            "SELECT transcript_revision_id FROM meeting_transcript_revisions
              WHERE session_id = ?1
              ORDER BY created_at_utc_ms DESC LIMIT 1",
            [&sid_str],
            |r| r.get(0),
        )
        .ok();
    let lines: Vec<String> = if let Some(ref rev_id) = latest_rev {
        let mut stmt = conn
            .prepare(
                "SELECT COALESCE(
                            (SELECT e.replacement_text FROM meeting_segment_edits e
                              WHERE e.segment_id = s.segment_id
                              ORDER BY e.edit_sequence DESC LIMIT 1),
                            s.base_text
                        )
                   FROM meeting_transcript_segments s
                  WHERE s.transcript_revision_id = ?1
                  ORDER BY s.start_offset_ns, s.ordinal",
            )
            .map_err(|e| e.to_string())?;
        let collected = stmt
            .query_map([rev_id], |r| r.get::<_, String>(0))
            .map_err(|e| e.to_string())?
            .filter_map(Result::ok)
            .collect();
        collected
    } else {
        Vec::new()
    };
    let transcript_tokens: HashSet<String> = lines.iter().flat_map(|l| content_tokens(l)).collect();
    let closing_cue_heard = has_closing_cue(&lines);

    // Calendar end time if linked to a calendar event in meeting_calendar_facts.
    let end_ms: Option<i64> = conn
        .query_row(
            "SELECT event_json FROM meeting_calendar_facts WHERE session_id = ?1",
            [&sid_str],
            |r| r.get::<_, String>(0),
        )
        .ok()
        .and_then(|j| serde_json::from_str::<serde_json::Value>(&j).ok())
        .and_then(|v| v.get("end_utc_ms").and_then(serde_json::Value::as_i64));
    let minutes_remaining = end_ms.map(|end| (end - now_ms) / 60_000);

    // Gather people linked to this meeting (confirmed or suggested speakers/attendees).
    let mut people_stmt = conn
        .prepare(
            "SELECT DISTINCT p.id, p.display_name
               FROM persons p
               JOIN meeting_person_links l ON l.person_id = p.id
              WHERE l.meeting_id = ?1",
        )
        .map_err(|e| e.to_string())?;
    let people: Vec<(String, String)> = people_stmt
        .query_map([&sid_str], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
        })
        .map_err(|e| e.to_string())?
        .filter_map(Result::ok)
        .collect();

    let mut candidates: Vec<WrapCheckItem> = Vec::new();
    // 1. Talking points + open tasks for attendees from HistoryManager.
    let _ = history.with_connection(|hconn| {
        for (person_id, person_name) in &people {
            if let Ok(mut tp) = hconn.prepare(
                "SELECT id, text FROM planning_talking_points
                  WHERE person_id = ?1 AND done_at_ms IS NULL
                  ORDER BY created_at_ms ASC LIMIT 12",
            ) {
                if let Ok(rows) = tp.query_map([person_id], |r| {
                    Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
                }) {
                    for (id, text) in rows.flatten() {
                        let discussed = item_discussed(&text, &transcript_tokens);
                        candidates.push(WrapCheckItem {
                            id,
                            kind: "talking_point".into(),
                            person_name: Some(person_name.clone()),
                            text,
                            handle: None,
                            discussed,
                        });
                    }
                }
            }
            if let Ok(mut tasks) = hconn.prepare(
                "SELECT id, number, title, status FROM planning_tasks
                  WHERE archived_at_ms IS NULL
                    AND status IN ('backlog', 'not_started', 'in_progress')
                    AND (owner_person_id = ?1 OR for_person_id = ?1)
                  ORDER BY priority DESC, due_at_ms ASC NULLS LAST
                  LIMIT 10",
            ) {
                if let Ok(rows) = tasks.query_map([person_id], |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, i64>(1)?,
                        r.get::<_, String>(2)?,
                    ))
                }) {
                    for (id, num, title) in rows.flatten() {
                        let discussed = item_discussed(&title, &transcript_tokens);
                        candidates.push(WrapCheckItem {
                            id,
                            kind: "open_task".into(),
                            person_name: Some(person_name.clone()),
                            text: title,
                            handle: Some(format!("S-{num}")),
                            discussed,
                        });
                    }
                }
            }
        }
        Ok(())
    });

    // 2. Unresolved items from earlier meetings with the same people.
    for (person_id, person_name) in &people {
        if let Ok(mut lp) = conn.prepare(
            "SELECT p.meeting_id,
                    (SELECT a.content_json FROM meeting_artifact_revisions a
                      WHERE a.session_id = p.meeting_id AND a.state = 'current'
                      ORDER BY a.generated_at_utc_ms DESC LIMIT 1)
               FROM meeting_person_links p
              WHERE p.person_id = ?1
                AND p.meeting_id != ?2
              ORDER BY p.created_at_utc_ms DESC
              LIMIT 3",
        ) {
            if let Ok(rows) = lp.query_map(rusqlite::params![person_id, &sid_str], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, Option<String>>(1)?))
            }) {
                for (mid, content_json) in rows.flatten() {
                    let Some(json) = content_json else { continue };
                    let Ok(artifacts) = serde_json::from_str::<
                        crate::meeting::types::GeneratedMeetingArtifacts,
                    >(&json) else {
                        continue;
                    };
                    for (idx, item) in artifacts.action_items.iter().take(4).enumerate() {
                        let text = item.text.text.trim().to_string();
                        if text.is_empty()
                            || candidates
                                .iter()
                                .any(|c| c.text.eq_ignore_ascii_case(&text))
                        {
                            continue;
                        }
                        let discussed = item_discussed(&text, &transcript_tokens);
                        candidates.push(WrapCheckItem {
                            id: format!("{mid}-ai-{idx}"),
                            kind: "prior_loop".into(),
                            person_name: Some(person_name.clone()),
                            text,
                            handle: None,
                            discussed,
                        });
                    }
                }
            }
        }
    }

    let discussed_count =
        u32::try_from(candidates.iter().filter(|c| c.discussed).count()).unwrap_or(u32::MAX);
    let unasked: Vec<WrapCheckItem> = candidates
        .into_iter()
        .filter(|c| !c.discussed)
        .take(8)
        .collect();

    let near_end = minutes_remaining.is_some_and(|m| (0..=5).contains(&m));
    let should_nudge = !unasked.is_empty() && (near_end || closing_cue_heard);
    let reason = if !should_nudge {
        if unasked.is_empty() {
            "All tracked agenda items covered.".into()
        } else {
            format!("{} open items queued for wrap check.", unasked.len())
        }
    } else if closing_cue_heard {
        "Closing cue heard with open items remaining.".into()
    } else {
        format!(
            "{} min left with {} unasked item(s).",
            minutes_remaining.unwrap_or(0),
            unasked.len()
        )
    };

    Ok(MeetingWrapCheck {
        session_id,
        should_nudge,
        reason,
        minutes_remaining,
        closing_cue_heard,
        unasked,
        discussed_count,
    })
}

pub(crate) fn compute_late_catchup(
    store: &MeetingStore,
    session_id: MeetingSessionId,
    minutes_window: u32,
) -> Result<MeetingLateCatchup, String> {
    let conn = store
        .connection()
        .map_err(|_| "Meeting store unavailable.".to_string())?;
    let window_ns = i64::from(minutes_window.clamp(1, 60)) * 60 * 1_000_000_000;
    let sid_str = session_id.uuid().to_string();
    let latest_rev: Option<String> = conn
        .query_row(
            "SELECT transcript_revision_id FROM meeting_transcript_revisions
              WHERE session_id = ?1
              ORDER BY created_at_utc_ms DESC LIMIT 1",
            [&sid_str],
            |r| r.get(0),
        )
        .ok();
    let Some(rev_id) = latest_rev else {
        return Ok(MeetingLateCatchup {
            session_id,
            minutes_covered: minutes_window,
            line_count: 0,
            bullets: Vec::new(),
            speakers: Vec::new(),
        });
    };
    let max_offset_ns: i64 = conn
        .query_row(
            "SELECT COALESCE(MAX(s.end_offset_ns), 0)
               FROM meeting_transcript_segments s
              WHERE s.transcript_revision_id = ?1",
            [&rev_id],
            |r| r.get(0),
        )
        .unwrap_or(0);
    let cutoff_ns = (max_offset_ns - window_ns).max(0);
    let mut stmt = conn
        .prepare(
            "SELECT COALESCE(sp.display_name, ''),
                    COALESCE(
                        (SELECT e.replacement_text FROM meeting_segment_edits e
                          WHERE e.segment_id = s.segment_id
                          ORDER BY e.edit_sequence DESC LIMIT 1),
                        s.base_text
                    )
               FROM meeting_transcript_segments s
               LEFT JOIN meeting_speakers sp ON sp.speaker_id = s.speaker_id
              WHERE s.transcript_revision_id = ?1 AND s.start_offset_ns >= ?2
              ORDER BY s.start_offset_ns, s.ordinal",
        )
        .map_err(|e| e.to_string())?;
    let rows: Vec<(String, String)> = stmt
        .query_map(rusqlite::params![&rev_id, cutoff_ns], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
        })
        .map_err(|e| e.to_string())?
        .filter_map(Result::ok)
        .collect();

    let mut speakers = Vec::new();
    let mut seen_speakers = HashSet::new();
    let mut scored: Vec<(usize, String)> = Vec::new();
    for (idx, (sp, text)) in rows.iter().enumerate() {
        let sp_clean = sp.trim();
        if !sp_clean.is_empty() && seen_speakers.insert(sp_clean.to_string()) {
            speakers.push(sp_clean.to_string());
        }
        let trimmed = text.trim();
        if trimmed.len() < 24 {
            continue;
        }
        let low = trimmed.to_ascii_lowercase();
        let mut score = (trimmed.len() / 20).min(8);
        for kw in [
            "decide",
            "agreed",
            "ship",
            "launch",
            "price",
            "pricing",
            "block",
            "deadline",
            "friday",
            "monday",
            "next week",
            "send",
            "will",
            "budget",
            "timeline",
            "risk",
        ] {
            if low.contains(kw) {
                score += 4;
            }
        }
        if idx + 8 >= rows.len() {
            score += 2;
        }
        let formatted = if sp_clean.is_empty() {
            trimmed.chars().take(180).collect()
        } else {
            format!(
                "{sp_clean}: {}",
                trimmed.chars().take(160).collect::<String>()
            )
        };
        scored.push((score, formatted));
    }
    scored.sort_by(|a, b| b.0.cmp(&a.0));
    let bullets: Vec<String> = scored.into_iter().take(4).map(|(_, s)| s).collect();
    Ok(MeetingLateCatchup {
        session_id,
        minutes_covered: minutes_window.clamp(1, 60),
        line_count: u32::try_from(rows.len()).unwrap_or(u32::MAX),
        bullets,
        speakers,
    })
}

#[tauri::command]
#[specta::specta]
pub async fn meeting_wrap_check(
    app: AppHandle,
    manager: State<'_, Arc<MeetingSessionManager>>,
    history: State<'_, Arc<HistoryManager>>,
    session_id: MeetingSessionId,
) -> Result<MeetingWrapCheck, String> {
    let _ = app;
    let store = manager
        .store()
        .await
        .map_err(|_| "Meeting store unavailable.".to_string())?;
    let history = Arc::clone(&history);
    let now = chrono::Utc::now().timestamp_millis();
    tauri::async_runtime::spawn_blocking(move || {
        compute_wrap_check(&store, &history, session_id, now)
    })
    .await
    .map_err(|_| "Wrap check failed.".to_string())?
}

#[tauri::command]
#[specta::specta]
pub async fn meeting_late_catchup(
    manager: State<'_, Arc<MeetingSessionManager>>,
    session_id: MeetingSessionId,
    minutes: Option<u32>,
) -> Result<MeetingLateCatchup, String> {
    let store = manager
        .store()
        .await
        .map_err(|_| "Meeting store unavailable.".to_string())?;
    let window = minutes.unwrap_or(10);
    tauri::async_runtime::spawn_blocking(move || compute_late_catchup(&store, session_id, window))
        .await
        .map_err(|_| "Catch-up failed.".to_string())?
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wrap_check_detects_discussed_vs_unasked_and_closing_cues() {
        let tokens = content_tokens(
            "We settled the NDA timeline for Friday and reviewed the cryostat specs.",
        );
        assert!(item_discussed("Ask about NDA timeline", &tokens));
        assert!(!item_discussed(
            "Confirm Q1 enterprise pricing floor",
            &tokens
        ));
        assert!(has_closing_cue(&[
            "Sounds good.".into(),
            "Alright, before we wrap, anything else?".into(),
        ]));
        assert!(!has_closing_cue(&[
            "Let's keep going on the roadmap.".into()
        ]));
    }
}
