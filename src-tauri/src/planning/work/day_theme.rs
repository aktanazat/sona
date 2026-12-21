//! Daily Theme ("What matters today"), Filter-Scoped "Ask or Act on This View",
//! and Automation Backtest ("Dry Run on Past N Meetings").

use super::now_ms;
use crate::managers::history::HistoryManager;
use crate::meeting::session::MeetingSessionManager;
use chrono::Local;
use rusqlite::{params, Connection};
use serde::Serialize;
use specta::Type;
use std::collections::HashSet;
use std::sync::Arc;
use tauri::{AppHandle, Manager};

pub(crate) const DAY_THEME_MIGRATION: &str = "CREATE TABLE IF NOT EXISTS planning_day_themes (
    day TEXT PRIMARY KEY NOT NULL,
    theme TEXT NOT NULL,
    updated_at_ms INTEGER NOT NULL
);";

#[derive(Clone, Debug, Serialize, Type)]
#[serde(rename_all = "camelCase")]
pub struct ThemeMatchedTask {
    pub id: String,
    pub number: i64,
    pub title: String,
    pub status: String,
    pub priority: i64,
    pub project_name: Option<String>,
    pub owner_name: Option<String>,
    pub score: u32,
}

#[derive(Clone, Debug, Serialize, Type)]
#[serde(rename_all = "camelCase")]
pub struct DailyThemePlan {
    pub day: String,
    pub theme: String,
    pub matched_tasks: Vec<ThemeMatchedTask>,
}

#[derive(Clone, Debug, Serialize, Type)]
#[serde(rename_all = "camelCase")]
pub struct ViewActionResult {
    pub prompt: String,
    pub task_count: u32,
    pub answer: String,
    pub matching_handles: Vec<String>,
}

#[derive(Clone, Debug, Serialize, Type)]
#[serde(rename_all = "camelCase")]
pub struct AutomationBacktestRow {
    pub meeting_id: String,
    pub meeting_title: String,
    pub matched_trigger: bool,
    pub preview: String,
}

#[derive(Clone, Debug, Serialize, Type)]
#[serde(rename_all = "camelCase")]
pub struct AutomationBacktestReport {
    pub automation_id: String,
    pub automation_name: String,
    pub prompt: String,
    pub examined: u32,
    pub matched: u32,
    pub rows: Vec<AutomationBacktestRow>,
}

fn words(s: &str) -> HashSet<String> {
    const STOP: &[&str] = &[
        "today", "about", "focus", "work", "with", "that", "this", "from", "into", "will", "make",
        "need", "your", "them", "they", "have", "finish", "ship",
    ];
    s.split(|c: char| !c.is_alphanumeric())
        .map(str::to_ascii_lowercase)
        .filter(|w| w.len() >= 3 && !STOP.contains(&w.as_str()))
        .collect()
}

pub(crate) fn set_theme_and_match(
    conn: &Connection,
    day: &str,
    theme: &str,
    now: i64,
) -> Result<DailyThemePlan, String> {
    let clean = theme.trim();
    if clean.is_empty() {
        conn.execute("DELETE FROM planning_day_themes WHERE day = ?1", [day])
            .map_err(|e| e.to_string())?;
        return Ok(DailyThemePlan {
            day: day.to_string(),
            theme: String::new(),
            matched_tasks: Vec::new(),
        });
    }
    conn.execute(
        "INSERT INTO planning_day_themes (day, theme, updated_at_ms)
         VALUES (?1, ?2, ?3)
         ON CONFLICT(day) DO UPDATE SET theme = excluded.theme, updated_at_ms = excluded.updated_at_ms",
        params![day, clean, now],
    )
    .map_err(|e| e.to_string())?;

    let theme_words = words(clean);
    let mut stmt = conn
        .prepare(
            "SELECT t.id, t.number, t.title, t.status, t.priority,
                    p.title, CASE WHEN t.owner_is_self = 1 THEN 'Me' ELSE NULL END, COALESCE(t.details, '')
             FROM planning_tasks t
             LEFT JOIN planning_projects p ON p.id = t.project_id
             WHERE t.archived_at_ms IS NULL
               AND t.status IN ('backlog', 'not_started', 'in_progress', 'triage')
             ORDER BY t.priority DESC, t.updated_at_ms DESC
             LIMIT 200",
        )
        .map_err(|e| e.to_string())?;

    let mut matched = Vec::new();
    let rows = stmt
        .query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, i64>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, i64>(4)?,
                r.get::<_, Option<String>>(5)?,
                r.get::<_, Option<String>>(6)?,
                r.get::<_, String>(7)?,
            ))
        })
        .map_err(|e| e.to_string())?;

    for (id, number, title, status, priority, project_name, owner_name, details) in rows.flatten() {
        let mut score = 0u32;
        let hay_title = words(&title);
        for w in &theme_words {
            if hay_title.contains(w) {
                score += 6;
            }
            if project_name
                .as_deref()
                .is_some_and(|p| p.to_ascii_lowercase().contains(w.as_str()))
            {
                score += 8;
            }
            if owner_name
                .as_deref()
                .is_some_and(|o| o.to_ascii_lowercase().contains(w.as_str()))
            {
                score += 7;
            }
            if details.to_ascii_lowercase().contains(w.as_str()) {
                score += 2;
            }
        }
        if score > 0 {
            score += u32::try_from(priority.clamp(0, 4)).unwrap_or(0);
            matched.push(ThemeMatchedTask {
                id,
                number,
                title,
                status,
                priority,
                project_name,
                owner_name,
                score,
            });
        }
    }
    matched.sort_by(|a, b| {
        b.score
            .cmp(&a.score)
            .then_with(|| b.priority.cmp(&a.priority))
    });
    matched.truncate(12);

    Ok(DailyThemePlan {
        day: day.to_string(),
        theme: clean.to_string(),
        matched_tasks: matched,
    })
}

#[tauri::command]
#[specta::specta]
pub async fn work_day_theme(
    app: AppHandle,
    theme: Option<String>,
    day: Option<String>,
) -> Result<DailyThemePlan, String> {
    let history = Arc::clone(&app.state::<Arc<HistoryManager>>());
    let day = day.unwrap_or_else(|| Local::now().format("%Y-%m-%d").to_string());
    let now = now_ms();
    tauri::async_runtime::spawn_blocking(move || {
        history
            .with_connection(|conn| {
                let effective_theme = match theme {
                    Some(t) => t,
                    None => conn
                        .query_row(
                            "SELECT theme FROM planning_day_themes WHERE day = ?1",
                            [&day],
                            |r| r.get::<_, String>(0),
                        )
                        .unwrap_or_default(),
                };
                if effective_theme.trim().is_empty() {
                    Ok(DailyThemePlan {
                        day,
                        theme: String::new(),
                        matched_tasks: Vec::new(),
                    })
                } else {
                    set_theme_and_match(conn, &day, &effective_theme, now)
                        .map_err(anyhow::Error::msg)
                }
            })
            .map_err(|e| e.to_string())
    })
    .await
    .map_err(|_| "Daily theme interrupted.".to_string())?
}

/// Filter-scoped "Ask or Act on This View": answers questions or drafts
/// consolidated follow-ups strictly over the visible `task_ids` on screen.
#[tauri::command]
#[specta::specta]
pub async fn work_view_act(
    app: AppHandle,
    task_ids: Vec<String>,
    prompt: String,
) -> Result<ViewActionResult, String> {
    let clean_prompt = prompt.trim().to_string();
    if clean_prompt.is_empty() {
        return Err("Enter a question or instruction for this view.".into());
    }
    if task_ids.is_empty() {
        return Ok(ViewActionResult {
            prompt: clean_prompt,
            task_count: 0,
            answer: "No tasks in the current view.".into(),
            matching_handles: Vec::new(),
        });
    }
    let history = Arc::clone(&app.state::<Arc<HistoryManager>>());
    let ids = task_ids.clone();
    let rows: Vec<(i64, String, String, i64, String, Option<String>)> =
        tauri::async_runtime::spawn_blocking(move || {
            history
                .with_connection(|conn| {
                    let mut out = Vec::new();
                    for id in ids.iter().take(60) {
                        if let Ok(row) = conn.query_row(
                            "SELECT number, title, status, priority,
                                    CASE WHEN owner_is_self = 1 THEN 'Me' ELSE 'Other' END,
                                    details
                             FROM planning_tasks WHERE id = ?1",
                            [id],
                            |r| {
                                Ok((
                                    r.get(0)?,
                                    r.get(1)?,
                                    r.get(2)?,
                                    r.get(3)?,
                                    r.get(4)?,
                                    r.get(5)?,
                                ))
                            },
                        ) {
                            out.push(row);
                        }
                    }
                    Ok(out)
                })
                .map_err(|e| e.to_string())
        })
        .await
        .map_err(|_| "Could not load view tasks.".to_string())??;

    let handles: Vec<String> = rows.iter().map(|(n, ..)| format!("S-{n}")).collect();
    let mut context = String::new();
    for (num, title, status, priority, owner, quote) in &rows {
        context.push_str(&format!(
            "- S-{num} [{status}, P{priority}, owner={owner}] {title}"
        ));
        if let Some(q) = quote.as_deref().filter(|s| !s.trim().is_empty()) {
            context.push_str(&format!(" | quote: \"{}\"", q.trim()));
        }
        context.push('\n');
    }

    // Try fast `omp --thinking=low`, else deterministic grouped summary.
    let full_prompt = format!(
        "Answer concisely using ONLY these {} filtered Sona tasks on screen. Cite handles like S-12.\n\nInstruction: {clean_prompt}\n\nTasks:\n{context}",
        rows.len()
    );
    let llm_answer = tauri::async_runtime::spawn_blocking(move || {
        let bin = std::env::var_os("HOME")
            .map(|h| std::path::PathBuf::from(h).join(".bun/bin/omp"))
            .filter(|p| p.is_file())
            .unwrap_or_else(|| std::path::PathBuf::from("omp"));
        let mut child = std::process::Command::new(bin)
            .args(["--no-session", "--thinking=low", "-p"])
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null())
            .spawn()
            .ok()?;
        if let Some(mut stdin) = child.stdin.take() {
            use std::io::Write;
            let _ = stdin.write_all(full_prompt.as_bytes());
        }
        let out = child.wait_with_output().ok()?;
        out.status
            .success()
            .then(|| String::from_utf8_lossy(&out.stdout).trim().to_string())
            .filter(|s| !s.is_empty())
    })
    .await
    .ok()
    .flatten();

    let answer = llm_answer.unwrap_or_else(|| {
        format!(
            "{} task(s) in view:\n{}",
            rows.len(),
            rows.iter()
                .take(15)
                .map(|(n, t, st, _, owner, _)| format!("- S-{n} ({st}, {owner}): {t}"))
                .collect::<Vec<_>>()
                .join("\n")
        )
    });

    Ok(ViewActionResult {
        prompt: clean_prompt,
        task_count: u32::try_from(rows.len()).unwrap_or(u32::MAX),
        answer,
        matching_handles: handles,
    })
}

/// Dry-run backtest of a saved Automation against the last `N` non-kept
/// meetings — writes nothing to the DB.
#[tauri::command]
#[specta::specta]
pub async fn work_automation_test(
    app: AppHandle,
    automation_id: String,
    last: Option<u32>,
) -> Result<AutomationBacktestReport, String> {
    let history = Arc::clone(&app.state::<Arc<HistoryManager>>());
    let store = app
        .state::<Arc<MeetingSessionManager>>()
        .store()
        .await
        .map_err(|_| "Meeting store unavailable.".to_string())?;
    let limit = last.unwrap_or(5).clamp(1, 20);

    let (auto_id, auto_name, auto_prompt) = tauri::async_runtime::spawn_blocking(move || {
        history
            .with_connection(|conn| {
                conn.query_row(
                    "SELECT id, name, prompt FROM planning_loops WHERE id = ?1 OR lower(name) = lower(?1)",
                    [&automation_id],
                    |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?)),
                )
                .map_err(anyhow::Error::from)
            })
            .map_err(|_| format!("Automation not found: {automation_id}"))
    })
    .await
    .map_err(|_| "Automation lookup failed.".to_string())??;

    let prompt_words = words(&auto_prompt);
    let rows = tauri::async_runtime::spawn_blocking(move || {
        // Must read kept-local before locking store.connection().
        let kept: HashSet<String> = crate::query::KeptLocal::read(&store)
            .map(|k| k.sessions().iter().map(|id| id.uuid().to_string()).collect())
            .unwrap_or_default();
        let conn = store
            .connection()
            .map_err(|_| "Meeting store unavailable.".to_string())?;

        let mut stmt = conn
            .prepare(
                "SELECT m.id, COALESCE(NULLIF(trim(m.title), ''), 'Untitled meeting'),
                        COALESCE((SELECT a.content_json FROM meeting_artifact_revisions a
                                  WHERE a.session_id = m.id AND a.state = 'current'
                                  ORDER BY a.generated_at_utc_ms DESC LIMIT 1), '')
                 FROM meeting_sessions m
                 WHERE m.phase = 'review_ready'
                 ORDER BY COALESCE(m.started_at_utc_ms, m.created_at_utc_ms) DESC
                 LIMIT ?1",
            )
            .map_err(|e| e.to_string())?;
        let mut out = Vec::new();
        for row in stmt
            .query_map([i64::from(limit * 2)], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                ))
            })
            .map_err(|e| e.to_string())?
            .flatten()
        {
            if kept.contains(&row.0) {
                continue;
            }
            let (headline, loop_count) = serde_json::from_str::<
                crate::meeting::types::GeneratedMeetingArtifacts,
            >(&row.2)
            .map(|a| {
                let first_line = a
                    .summary
                    .text
                    .lines()
                    .map(str::trim)
                    .find(|l| !l.is_empty())
                    .unwrap_or("")
                    .chars()
                    .take(140)
                    .collect::<String>();
                let count = a.action_items.len() + a.key_questions.len();
                (first_line, count)
            })
            .unwrap_or_default();
            let combined = format!("{} {}", row.1, headline).to_ascii_lowercase();
            let hits: Vec<&String> = prompt_words
                .iter()
                .filter(|w| combined.contains(w.as_str()))
                .collect();
            let matched = !hits.is_empty() || loop_count > 0;
            let preview = if hits.is_empty() {
                format!("{loop_count} open item(s); summary: {}", headline.trim())
            } else {
                format!(
                    "Matched [{}]; {loop_count} open item(s) — {}",
                    hits.iter().take(3).map(|s| s.as_str()).collect::<Vec<_>>().join(", "),
                    headline.trim()
                )
            };
            out.push(AutomationBacktestRow {
                meeting_id: row.0,
                meeting_title: row.1,
                matched_trigger: matched,
                preview,
            });
            if out.len() >= usize::try_from(limit).unwrap_or(usize::MAX) {
                break;
            }
        }
        Ok::<_, String>(out)
    })
    .await
    .map_err(|_| "Backtest interrupted.".to_string())??;

    let matched =
        u32::try_from(rows.iter().filter(|r| r.matched_trigger).count()).unwrap_or(u32::MAX);
    Ok(AutomationBacktestReport {
        automation_id: auto_id,
        automation_name: auto_name,
        prompt: auto_prompt,
        examined: u32::try_from(rows.len()).unwrap_or(u32::MAX),
        matched,
        rows,
    })
}

#[derive(Clone, Debug, Serialize, Type)]
#[serde(rename_all = "camelCase")]
pub struct InlineAgentResult {
    pub agent: String,
    pub instruction: String,
    pub output: String,
    pub duration_ms: u64,
}

/// Inline `@agent` runner for Notes and Meeting Notes (Char-style): runs an
/// inline `@claude`, `@codex`, `@omp`, or `@sona` bullet with the surrounding
/// note text as context and returns a concise result card to embed inline.
#[tauri::command]
#[specta::specta]
pub async fn work_inline_agent_run(
    _app: AppHandle,
    agent: String,
    instruction: String,
    note_context: String,
) -> Result<InlineAgentResult, String> {
    let clean_inst = instruction.trim().to_string();
    if clean_inst.is_empty() {
        return Err("Write an instruction after @agent.".into());
    }
    let clean_agent = agent.trim().to_string();
    let started = std::time::Instant::now();
    let bounded_ctx: String = note_context.chars().take(12_000).collect();
    let prompt = format!(
        "You are executing an inline @{clean_agent} request inside a Sona note. Be crisp, direct, and ready to paste back into the note (no preamble).\n\nInstruction: {clean_inst}\n\nNote context:\n{bounded_ctx}"
    );
    let output = tauri::async_runtime::spawn_blocking(move || {
        let bin = std::env::var_os("HOME")
            .map(|h| std::path::PathBuf::from(h).join(".bun/bin/omp"))
            .filter(|p| p.is_file())
            .unwrap_or_else(|| std::path::PathBuf::from("omp"));
        let mut child = std::process::Command::new(bin)
            .args(["--no-session", "--thinking=low", "-p"])
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .map_err(|e| format!("Could not launch inline agent ({e})."))?;
        if let Some(mut stdin) = child.stdin.take() {
            use std::io::Write;
            let _ = stdin.write_all(prompt.as_bytes());
        }
        let out = child
            .wait_with_output()
            .map_err(|e| format!("Inline agent failed ({e})."))?;
        if !out.status.success() {
            let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
            return Err(if err.is_empty() {
                "Inline agent exited with an error.".into()
            } else {
                err
            });
        }
        let text = String::from_utf8_lossy(&out.stdout).trim().to_string();
        if text.is_empty() {
            return Err("Inline agent returned an empty response.".into());
        }
        Ok(text)
    })
    .await
    .map_err(|_| "Inline agent task cancelled.".to_string())??;

    Ok(InlineAgentResult {
        agent: clean_agent,
        instruction: clean_inst,
        output,
        duration_ms: u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn daily_theme_scores_matching_tasks_highest() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE planning_projects (id TEXT PRIMARY KEY, title TEXT NOT NULL);
             CREATE TABLE planning_tasks (id TEXT PRIMARY KEY, number INTEGER NOT NULL, title TEXT NOT NULL, status TEXT NOT NULL, priority INTEGER NOT NULL DEFAULT 0, project_id TEXT, owner_is_self INTEGER NOT NULL DEFAULT 1, details TEXT, archived_at_ms INTEGER, updated_at_ms INTEGER NOT NULL DEFAULT 0);",
        )
        .unwrap();
        conn.execute_batch(DAY_THEME_MIGRATION).unwrap();
        conn.execute("INSERT INTO planning_projects VALUES ('p1', 'Verulam')", [])
            .unwrap();
        conn.execute(
            "INSERT INTO planning_tasks VALUES ('t1', 1, 'Finalize investor deck', 'not_started', 3, 'p1', 1, 'Q1 fundraising', NULL, 10)",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO planning_tasks VALUES ('t2', 2, 'Buy groceries', 'not_started', 1, NULL, 1, '', NULL, 10)",
            [],
        )
        .unwrap();
        let plan =
            set_theme_and_match(&conn, "2026-12-20", "Verulam investor deck today", 100).unwrap();
        assert_eq!(plan.matched_tasks.len(), 1);
        assert_eq!(plan.matched_tasks[0].number, 1);
    }
}
