//! Living Daily Agent Brief (`~/.sona/agent-brief.md` + `sona://brief`) and
//! Commute Audio Brief narration script.
//!
//! Compiles a compact (~1.5–2 KB) situational snapshot of active initiatives,
//! projects, today's focus & theme, open commitments by person (excluding
//! kept-on-Mac meetings), recent decisions, active agent sessions, and user
//! corrections that persist across every refresh.

use super::now_ms;
use crate::managers::history::{HistoryManager, HistoryStorage};
use crate::meeting::session::MeetingSessionManager;
use crate::meeting::store::MeetingStore;
use anyhow::Result;
use chrono::Local;
use rusqlite::{params, Connection};
use serde::Serialize;
use specta::Type;
use std::collections::{BTreeMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;
use tauri::{AppHandle, Manager};
use uuid::Uuid;

pub(crate) const BRIEF_NOTES_MIGRATION: &str = "CREATE TABLE IF NOT EXISTS planning_brief_notes (
    id TEXT PRIMARY KEY NOT NULL,
    kind TEXT NOT NULL CHECK(kind IN ('correction', 'priority', 'style')),
    text TEXT NOT NULL CHECK(length(trim(text)) > 0),
    updated_at_ms INTEGER NOT NULL
);";

#[derive(Clone, Debug, Serialize, Type)]
#[serde(rename_all = "camelCase")]
pub struct AgentBriefNote {
    pub id: String,
    pub kind: String,
    pub text: String,
    pub updated_at_ms: i64,
}

#[derive(Clone, Debug, Serialize, Type)]
#[serde(rename_all = "camelCase")]
pub struct AgentBrief {
    pub generated_at_ms: i64,
    pub day: String,
    pub theme: Option<String>,
    pub markdown: String,
    pub spoken_script: String,
    pub file_path: Option<String>,
    pub notes: Vec<AgentBriefNote>,
    pub stats: AgentBriefStats,
}

#[derive(Clone, Debug, Default, Serialize, Type)]
#[serde(rename_all = "camelCase")]
pub struct AgentBriefStats {
    pub focus_count: u32,
    pub overdue_count: u32,
    pub due_today_count: u32,
    pub waiting_on_count: u32,
    pub active_projects: u32,
    pub active_agents: u32,
    pub recent_meetings: u32,
}

pub(crate) fn brief_file_path() -> Option<PathBuf> {
    std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".sona").join("agent-brief.md"))
}

pub(crate) fn list_notes(conn: &Connection) -> Result<Vec<AgentBriefNote>> {
    let mut stmt = conn.prepare(
        "SELECT id, kind, text, updated_at_ms
         FROM planning_brief_notes
         ORDER BY updated_at_ms DESC",
    )?;
    let rows = stmt
        .query_map([], |row| {
            Ok(AgentBriefNote {
                id: row.get(0)?,
                kind: row.get(1)?,
                text: row.get(2)?,
                updated_at_ms: row.get(3)?,
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(rows)
}

pub(crate) fn save_note(
    conn: &Connection,
    id: Option<&str>,
    kind: &str,
    text: &str,
    at_ms: i64,
) -> Result<AgentBriefNote, String> {
    let clean = text.trim();
    if clean.is_empty() {
        return Err("Brief note text cannot be empty.".into());
    }
    let kind = match kind.trim().to_ascii_lowercase().as_str() {
        "correction" | "priority" | "style" => kind.trim().to_ascii_lowercase(),
        _ => "correction".to_string(),
    };
    let note_id = id
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| Uuid::new_v4().to_string());
    conn.execute(
        "INSERT INTO planning_brief_notes (id, kind, text, updated_at_ms)
         VALUES (?1, ?2, ?3, ?4)
         ON CONFLICT(id) DO UPDATE SET
           kind = excluded.kind,
           text = excluded.text,
           updated_at_ms = excluded.updated_at_ms",
        params![note_id, kind, clean, at_ms],
    )
    .map_err(|e| e.to_string())?;
    Ok(AgentBriefNote {
        id: note_id,
        kind,
        text: clean.to_string(),
        updated_at_ms: at_ms,
    })
}

pub(crate) fn delete_note(conn: &Connection, id: &str) -> Result<bool, String> {
    let n = conn
        .execute("DELETE FROM planning_brief_notes WHERE id = ?1", [id])
        .map_err(|e| e.to_string())?;
    Ok(n > 0)
}

/// What the brief takes from the meetings. It is read before history: a task
/// read holds the meeting store while it waits for history, so a brief that
/// held history while it waited for the store would stop both for good.
#[derive(Default)]
pub(crate) struct BriefMeetings {
    /// The meetings kept on this Mac; none when that could not be read, and
    /// then the brief tells of no meeting and no task drawn from one.
    kept_local: Option<HashSet<String>>,
    people: std::collections::HashMap<String, String>,
    /// Title and headline of the last week's meetings, kept-local ones left out.
    recent: Vec<(String, String)>,
}

impl BriefMeetings {
    fn read(store: &MeetingStore, now: i64) -> Self {
        let Ok(kept) = crate::query::KeptLocal::read(store) else {
            return Self::default();
        };
        let kept: HashSet<String> = kept
            .sessions()
            .iter()
            .map(|id| id.uuid().to_string())
            .collect();
        let mut out = Self::default();
        let Ok(conn) = store.connection() else {
            return out;
        };
        if let Ok(mut stmt) = conn.prepare("SELECT id, display_name FROM persons") {
            if let Ok(rows) =
                stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))
            {
                out.people.extend(rows.flatten());
            }
        }
        let since = now - 7 * 24 * 60 * 60 * 1000;
        if let Ok(mut stmt) = conn.prepare(
            "SELECT m.id, COALESCE(NULLIF(trim(m.title), ''), 'Untitled meeting'),
                    COALESCE((SELECT a.content_json FROM meeting_artifact_revisions a
                              WHERE a.session_id = m.id AND a.state = 'current'
                              ORDER BY a.generated_at_utc_ms DESC LIMIT 1), '')
             FROM meeting_sessions m
             WHERE m.phase = 'review_ready'
               AND COALESCE(m.started_at_utc_ms, m.created_at_utc_ms) >= ?1
             ORDER BY COALESCE(m.started_at_utc_ms, m.created_at_utc_ms) DESC
             LIMIT 12",
        ) {
            if let Ok(rows) = stmt.query_map([since], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                ))
            }) {
                out.recent.extend(
                    rows.flatten()
                        .filter(|(id, _, _)| !kept.contains(id))
                        .take(8)
                        .map(|(_, title, content)| (title, artifact_headline(&content))),
                );
            }
        }
        out.kept_local = Some(kept);
        out
    }
}

fn artifact_headline(content_json: &str) -> String {
    let Ok(artifacts) =
        serde_json::from_str::<crate::meeting::types::GeneratedMeetingArtifacts>(content_json)
    else {
        return String::new();
    };
    let summary_line = artifacts
        .summary
        .text
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .unwrap_or("");
    if !summary_line.is_empty() {
        return summary_line.chars().take(160).collect();
    }
    artifacts
        .decisions
        .first()
        .map(|d| d.text.trim().chars().take(160).collect())
        .unwrap_or_default()
}

pub(crate) fn build_in(
    hconn: &Connection,
    meetings: &BriefMeetings,
    now: i64,
    write_disk: bool,
) -> Result<AgentBrief, String> {
    let today = Local::now().format("%Y-%m-%d").to_string();
    let BriefMeetings {
        kept_local,
        people,
        recent: recent_meetings,
    } = meetings;

    let theme: Option<String> = hconn
        .query_row(
            "SELECT theme FROM planning_day_themes WHERE day = ?1",
            [&today],
            |r| r.get(0),
        )
        .ok();

    let notes = list_notes(hconn).unwrap_or_default();

    // Standing guidance text (if set).
    let guidance: Option<String> = crate::planning::work::agents::guidance(hconn)
        .ok()
        .map(|g| g.text)
        .filter(|s| !s.trim().is_empty());

    // Tasks linked to kept-local meetings must never leak into the brief.
    let mut kept_task_ids: HashSet<String> = HashSet::new();
    if kept_local.as_ref().is_none_or(|kept| !kept.is_empty()) {
        if let Ok(mut stmt) = hconn.prepare(
            "SELECT target_id, source_id FROM planning_evidence_links
             WHERE target_kind = 'task' AND source_kind = 'meeting'",
        ) {
            if let Ok(rows) =
                stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))
            {
                for (tid, mid) in rows.flatten() {
                    if kept_local.as_ref().is_none_or(|kept| kept.contains(&mid)) {
                        kept_task_ids.insert(tid);
                    }
                }
            }
        }
    }

    // Today's Focus tasks (stored as JSON array of task IDs in planning_days.focus_json).
    let mut focus_tasks: Vec<(i64, String, String)> = Vec::new();
    if let Ok(focus_json) = hconn.query_row(
        "SELECT focus_json FROM planning_days WHERE day = ?1",
        [&today],
        |r| r.get::<_, String>(0),
    ) {
        if let Ok(ids) = serde_json::from_str::<Vec<String>>(&focus_json) {
            for tid in ids {
                if kept_task_ids.contains(&tid) {
                    continue;
                }
                if let Ok(row) = hconn.query_row(
                    "SELECT number, title, status FROM planning_tasks
                     WHERE id = ?1 AND archived_at_ms IS NULL",
                    [&tid],
                    |r| {
                        Ok((
                            r.get::<_, i64>(0)?,
                            r.get::<_, String>(1)?,
                            r.get::<_, String>(2)?,
                        ))
                    },
                ) {
                    focus_tasks.push(row);
                }
            }
        }
    }

    // Active projects.
    let mut projects: Vec<(String, String, i64, i64)> = Vec::new();
    if let Ok(mut stmt) = hconn.prepare(
        "SELECT p.title, p.status,
                (SELECT COUNT(*) FROM planning_tasks t WHERE t.project_id = p.id AND t.archived_at_ms IS NULL AND t.status IN ('backlog','not_started','in_progress')),
                (SELECT COUNT(*) FROM planning_tasks t WHERE t.project_id = p.id AND t.archived_at_ms IS NULL AND t.status = 'done')
         FROM planning_projects p
         WHERE p.archived_at_ms IS NULL AND p.status IN ('active', 'planned')
         ORDER BY CASE p.status WHEN 'active' THEN 0 ELSE 1 END, p.updated_at_ms DESC
         LIMIT 10",
    ) {
        if let Ok(rows) = stmt.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, i64>(2)?,
                r.get::<_, i64>(3)?,
            ))
        }) {
            projects.extend(rows.flatten());
        }
    }

    // Open tasks (mine vs waiting_on, overdue vs due today).
    let day_end = now + 24 * 60 * 60 * 1000;
    let mut overdue: Vec<(i64, String)> = Vec::new();
    let mut due_today: Vec<(i64, String)> = Vec::new();
    let mut waiting_by_person: BTreeMap<String, Vec<(i64, String)>> = BTreeMap::new();
    let mut waiting_total = 0u32;

    if let Ok(mut stmt) = hconn.prepare(
        "SELECT id, number, title, owner_is_self, owner_person_id, due_at_ms
         FROM planning_tasks
         WHERE archived_at_ms IS NULL
           AND status IN ('backlog', 'not_started', 'in_progress')
         ORDER BY priority DESC, due_at_ms ASC NULLS LAST
         LIMIT 80",
    ) {
        if let Ok(rows) = stmt.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, i64>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, i64>(3)? != 0,
                r.get::<_, Option<String>>(4)?,
                r.get::<_, Option<i64>>(5)?,
            ))
        }) {
            for (tid, num, title, is_self, owner_pid, due_ms) in rows.flatten() {
                if kept_task_ids.contains(&tid) {
                    continue;
                }
                if is_self {
                    if let Some(d) = due_ms {
                        if d < now {
                            overdue.push((num, title));
                        } else if d <= day_end {
                            due_today.push((num, title));
                        }
                    }
                } else {
                    waiting_total += 1;
                    let who = owner_pid
                        .as_deref()
                        .and_then(|pid| people.get(pid))
                        .map(String::as_str)
                        .unwrap_or("Other")
                        .to_string();
                    let list = waiting_by_person.entry(who).or_default();
                    if list.len() < 4 {
                        list.push((num, title));
                    }
                }
            }
        }
    }

    // Active agent sessions.
    let mut active_agents: Vec<(String, String, i64, String)> = Vec::new();
    if let Ok(mut stmt) = hconn.prepare(
        "SELECT s.agent,
                CASE WHEN s.stop_requested_at_ms IS NOT NULL THEN 'stopping' ELSE 'active' END,
                t.number, t.title, t.id
         FROM planning_agent_sessions s
         JOIN planning_tasks t ON t.id = s.task_id
         WHERE s.ended_at_ms IS NULL
         ORDER BY COALESCE(s.heartbeat_at_ms, s.created_at_ms) DESC",
    ) {
        if let Ok(rows) = stmt.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, i64>(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, String>(4)?,
            ))
        }) {
            active_agents.extend(
                rows.flatten()
                    .filter(|(_, _, _, _, task)| !kept_task_ids.contains(task))
                    .take(8)
                    .map(|(agent, state, number, title, _)| (agent, state, number, title)),
            );
        }
    }

    // Compose crisp Markdown (~1.5–2 KB).
    let mut md = String::with_capacity(2048);
    md.push_str(&format!("# Sona Agent Brief ({today})\n\n"));
    if let Some(t) = theme.as_deref().filter(|s| !s.trim().is_empty()) {
        md.push_str(&format!("## Today's Theme\n{}\n\n", t.trim()));
    }
    if !focus_tasks.is_empty() {
        md.push_str("## Today's Focus\n");
        for (num, title, status) in &focus_tasks {
            md.push_str(&format!("- S-{num} [{status}] {title}\n"));
        }
        md.push('\n');
    }
    if !overdue.is_empty() || !due_today.is_empty() {
        md.push_str("## Due & Overdue\n");
        for (num, title) in overdue.iter().take(6) {
            md.push_str(&format!("- OVERDUE S-{num}: {title}\n"));
        }
        for (num, title) in due_today.iter().take(6) {
            md.push_str(&format!("- TODAY S-{num}: {title}\n"));
        }
        md.push('\n');
    }
    if !active_agents.is_empty() {
        md.push_str("## Active Agent Sessions\n");
        for (agent, state, num, title) in &active_agents {
            md.push_str(&format!("- {agent} ({state}) on S-{num}: {title}\n"));
        }
        md.push('\n');
    }
    if !projects.is_empty() {
        md.push_str("## Active Projects\n");
        for (name, status, open, done) in &projects {
            md.push_str(&format!("- {name} ({status}) — {open} open, {done} done\n"));
        }
        md.push('\n');
    }
    if !waiting_by_person.is_empty() {
        md.push_str("## Waiting On Others\n");
        for (who, items) in waiting_by_person.iter().take(6) {
            let joined = items
                .iter()
                .map(|(n, t)| format!("S-{n} {t}"))
                .collect::<Vec<_>>()
                .join("; ");
            md.push_str(&format!("- {who}: {joined}\n"));
        }
        md.push('\n');
    }
    if !recent_meetings.is_empty() {
        md.push_str("## Recent Meetings (7d)\n");
        for (title, headline) in recent_meetings.iter().take(6) {
            if headline.trim().is_empty() {
                md.push_str(&format!("- {title}\n"));
            } else {
                md.push_str(&format!("- {title}: {}\n", headline.trim()));
            }
        }
        md.push('\n');
    }
    if !notes.is_empty() {
        md.push_str("## Pinned Corrections & Directives\n");
        for note in notes.iter().take(10) {
            md.push_str(&format!("- [{}] {}\n", note.kind, note.text));
        }
        md.push('\n');
    }
    if let Some(g) = guidance {
        md.push_str("## Standing Guidance\n");
        md.push_str(g.trim());
        md.push('\n');
    }

    // Compose natural spoken Commute Audio Brief script (zero markdown symbols).
    let mut spoken = Vec::new();
    spoken.push(format!(
        "Good morning. Here is your Sona brief for {today}."
    ));
    if let Some(t) = theme.as_deref().filter(|s| !s.trim().is_empty()) {
        spoken.push(format!("Today's theme is: {}.", t.trim()));
    }
    if !focus_tasks.is_empty() {
        let list = focus_tasks
            .iter()
            .map(|(_, t, _)| t.as_str())
            .collect::<Vec<_>>()
            .join(", ");
        spoken.push(format!(
            "You have {} focus item{} today: {}.",
            focus_tasks.len(),
            if focus_tasks.len() == 1 { "" } else { "s" },
            list
        ));
    }
    if !overdue.is_empty() {
        spoken.push(format!(
            "{} task{} overdue, starting with {}.",
            overdue.len(),
            if overdue.len() == 1 { " is" } else { "s are" },
            overdue[0].1
        ));
    }
    if !active_agents.is_empty() {
        let waiting_agents: Vec<_> = active_agents
            .iter()
            .filter(|(_, s, _, _)| s == "awaiting_input")
            .collect();
        if !waiting_agents.is_empty() {
            spoken.push(format!(
                "{} agent session{} waiting on your answer, including {} on {}.",
                waiting_agents.len(),
                if waiting_agents.len() == 1 {
                    " is"
                } else {
                    "s are"
                },
                waiting_agents[0].0,
                waiting_agents[0].3
            ));
        } else {
            spoken.push(format!(
                "{} background agent session{} currently running.",
                active_agents.len(),
                if active_agents.len() == 1 {
                    " is"
                } else {
                    "s are"
                }
            ));
        }
    }
    if waiting_total > 0 {
        let top_people: Vec<_> = waiting_by_person.keys().take(3).cloned().collect();
        spoken.push(format!(
            "You are waiting on {} item{} from {}.",
            waiting_total,
            if waiting_total == 1 { "" } else { "s" },
            top_people.join(", ")
        ));
    }
    if !recent_meetings.is_empty() {
        let (title, headline) = &recent_meetings[0];
        if headline.trim().is_empty() {
            spoken.push(format!("Your most recent meeting was {title}."));
        } else {
            spoken.push(format!(
                "Most recent meeting, {title}: {}.",
                headline.trim()
            ));
        }
    }
    let spoken_script = spoken.join(" ");

    let mut written_path = None;
    if write_disk {
        if let Some(path) = brief_file_path() {
            if let Some(parent) = path.parent() {
                let _ = std::fs::create_dir_all(parent);
            }
            let tmp = path.with_extension("md.tmp");
            if std::fs::write(&tmp, &md).is_ok() && std::fs::rename(&tmp, &path).is_ok() {
                written_path = Some(path.display().to_string());
            }
        }
    }

    Ok(AgentBrief {
        generated_at_ms: now,
        day: today,
        theme,
        markdown: md,
        spoken_script,
        file_path: written_path,
        notes,
        stats: AgentBriefStats {
            focus_count: u32::try_from(focus_tasks.len()).unwrap_or(u32::MAX),
            overdue_count: u32::try_from(overdue.len()).unwrap_or(u32::MAX),
            due_today_count: u32::try_from(due_today.len()).unwrap_or(u32::MAX),
            waiting_on_count: waiting_total,
            active_projects: u32::try_from(projects.len()).unwrap_or(u32::MAX),
            active_agents: u32::try_from(active_agents.len()).unwrap_or(u32::MAX),
            recent_meetings: u32::try_from(recent_meetings.len()).unwrap_or(u32::MAX),
        },
    })
}

fn build(
    history: &HistoryStorage,
    store: Option<&MeetingStore>,
    now: i64,
    write_disk: bool,
) -> Result<AgentBrief, String> {
    let meetings = store.map_or_else(BriefMeetings::default, |store| {
        BriefMeetings::read(store, now)
    });
    history
        .with_connection(|hconn| {
            build_in(hconn, &meetings, now, write_disk).map_err(anyhow::Error::msg)
        })
        .map_err(|e| e.to_string())
}

#[tauri::command]
#[specta::specta]
pub async fn work_agent_brief(
    app: AppHandle,
    write_disk: Option<bool>,
) -> Result<AgentBrief, String> {
    let history = Arc::clone(&app.state::<Arc<HistoryManager>>());
    let store = app.state::<Arc<MeetingSessionManager>>().store().await.ok();
    let write = write_disk.unwrap_or(true);
    let now = now_ms();
    tauri::async_runtime::spawn_blocking(move || {
        build(history.storage(), store.as_deref(), now, write)
    })
    .await
    .map_err(|_| "Agent brief build interrupted.".to_string())?
}

#[tauri::command]
#[specta::specta]
pub async fn work_agent_brief_note_save(
    app: AppHandle,
    id: Option<String>,
    kind: String,
    text: String,
) -> Result<AgentBriefNote, String> {
    let history = Arc::clone(&app.state::<Arc<HistoryManager>>());
    let now = now_ms();
    tauri::async_runtime::spawn_blocking(move || {
        history
            .with_connection(|hconn| {
                save_note(hconn, id.as_deref(), &kind, &text, now).map_err(anyhow::Error::msg)
            })
            .map_err(|e| e.to_string())
    })
    .await
    .map_err(|_| "Could not save brief note.".to_string())?
}

#[tauri::command]
#[specta::specta]
pub async fn work_agent_brief_note_delete(app: AppHandle, id: String) -> Result<bool, String> {
    let history = Arc::clone(&app.state::<Arc<HistoryManager>>());
    tauri::async_runtime::spawn_blocking(move || {
        history
            .with_connection(|hconn| delete_note(hconn, &id).map_err(anyhow::Error::msg))
            .map_err(|e| e.to_string())
    })
    .await
    .map_err(|_| "Could not delete brief note.".to_string())?
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn brief_notes_roundtrip_and_markdown_render() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE planning_day_themes (day TEXT PRIMARY KEY, theme TEXT NOT NULL, updated_at_ms INTEGER NOT NULL);
             CREATE TABLE planning_days (day TEXT PRIMARY KEY, focus_json TEXT NOT NULL, planned_at_ms INTEGER NOT NULL);
             CREATE TABLE planning_tasks (id TEXT PRIMARY KEY, number INTEGER NOT NULL, title TEXT NOT NULL, status TEXT NOT NULL, priority INTEGER NOT NULL DEFAULT 0, owner_is_self INTEGER NOT NULL DEFAULT 1, owner_person_id TEXT, due_at_ms INTEGER, project_id TEXT, archived_at_ms INTEGER);
             CREATE TABLE planning_projects (id TEXT PRIMARY KEY, title TEXT NOT NULL, status TEXT NOT NULL, updated_at_ms INTEGER NOT NULL, archived_at_ms INTEGER);
             CREATE TABLE planning_agent_sessions (id TEXT PRIMARY KEY, task_id TEXT NOT NULL, agent TEXT NOT NULL, created_at_ms INTEGER NOT NULL, heartbeat_at_ms INTEGER, stop_requested_at_ms INTEGER, ended_at_ms INTEGER);
             CREATE TABLE planning_evidence_links (id TEXT PRIMARY KEY, target_kind TEXT NOT NULL, target_id TEXT NOT NULL, source_kind TEXT NOT NULL, source_id TEXT NOT NULL);
             CREATE TABLE planning_guidance (version INTEGER PRIMARY KEY, text TEXT NOT NULL, saved_at_ms INTEGER NOT NULL, saved_by TEXT NOT NULL);",
        )
        .unwrap();
        conn.execute_batch(BRIEF_NOTES_MIGRATION).unwrap();
        conn.execute(
            "INSERT INTO planning_projects (id, title, status, updated_at_ms) VALUES ('p1', 'Sona', 'active', 100)",
            [],
        )
        .unwrap();
        let saved =
            save_note(&conn, None, "correction", "Ali is at MagLab, not MIT.", 100).unwrap();
        assert_eq!(saved.kind, "correction");
        let brief = build_in(&conn, &BriefMeetings::default(), 200, false).unwrap();
        assert_eq!(brief.stats.active_projects, 1);
        assert!(brief.markdown.contains("Sona"));
        assert!(brief.markdown.contains("Ali is at MagLab, not MIT."));
        assert!(brief.spoken_script.contains("Good morning"));
        assert!(delete_note(&conn, &saved.id).unwrap());
    }

    /// The brief is rebuilt after every meeting. It read the meetings while it
    /// held history, the order that stopped Sona until it was reopened.
    #[test]
    fn a_brief_reads_the_meetings_before_it_takes_history() {
        let (directory, meetings) = crate::meeting::store::workflow_core_tests::store();
        let path = directory.path().join("history.db");
        // PANIC: a fixture that cannot open its database is a broken test.
        let conn = Connection::open(&path).expect("a history database");
        crate::planning::schema::apply_all(&conn).expect("the planner schema");
        drop(conn);

        let brief = build(
            &HistoryStorage::at_startup(path),
            Some(&meetings),
            1_700_000_000_000,
            false,
        );

        assert_eq!(brief.expect("a brief").stats.recent_meetings, 0);
    }

    /// The brief goes to agents. A task drawn from a meeting kept on this Mac
    /// was left out of the due list, and its title still told under Focus and
    /// beside the agent working on it.
    #[test]
    fn a_brief_tells_no_task_drawn_from_a_meeting_kept_on_this_mac() {
        let conn = Connection::open_in_memory().unwrap();
        crate::planning::schema::apply_all(&conn).unwrap();
        let day = Local::now().format("%Y-%m-%d").to_string();
        conn.execute_batch(&format!(
            "PRAGMA foreign_keys = OFF;
             INSERT INTO planning_days (day, focus_json, planned_at_ms) VALUES ('{day}', '[\"kept\",\"open\",\"typed\"]', 1);"
        ))
        .unwrap();
        for (id, title) in [
            ("kept", "Severance"),
            ("open", "Berths"),
            ("typed", "Crane"),
        ] {
            conn.execute(
                "INSERT INTO planning_tasks
                    (id, number, title, owner_is_self, status, priority, sort_order, revision,
                     status_changed_at_ms, created_at_ms, updated_at_ms)
                 VALUES (?1, (SELECT COUNT(*) + 1 FROM planning_tasks), ?2, 1, 'in_progress', 0, 1, 1, 1, 1, 1)",
                [id, title],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO planning_agent_sessions (id, task_id, agent, created_at_ms)
                 VALUES (?1, ?1, 'omp', 1)",
                [id],
            )
            .unwrap();
        }
        for (task, meeting) in [("kept", "m-kept"), ("open", "m-open")] {
            conn.execute(
                "INSERT INTO planning_evidence_links
                    (id, target_kind, target_id, source_kind, source_id, revision, created_at_ms)
                 VALUES (?1, 'task', ?1, 'meeting', ?2, 1, 1)",
                [task, meeting],
            )
            .unwrap();
        }
        let told = |kept_local: Option<HashSet<String>>| {
            let meetings = BriefMeetings {
                kept_local,
                ..BriefMeetings::default()
            };
            let brief = build_in(&conn, &meetings, 200, false).unwrap();
            ["Severance", "Berths", "Crane"].map(|title| brief.markdown.contains(title))
        };

        assert_eq!(told(Some(HashSet::new())), [true, true, true]);
        assert_eq!(
            told(Some(HashSet::from(["m-kept".to_string()]))),
            [false, true, true]
        );
        // Which meetings are kept could not be read, so no meeting's task is told.
        assert_eq!(told(None), [false, false, true]);
    }
}
