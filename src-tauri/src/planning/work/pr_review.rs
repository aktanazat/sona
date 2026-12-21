//! Meeting-Grounded PR & Diff Review ("Did we ship what we actually promised
//! on the call?").
//!
//! Reads a git diff (working tree, branch vs base, or GitHub PR via `gh pr diff`),
//! separates core logic files from boilerplate/tests/lockfiles (Linear Guided
//! Review layout), and verifies the diff against the exact meeting quotes,
//! decisions, and acceptance criteria linked to the task.

use super::items;
use super::now_ms;
use crate::managers::history::HistoryManager;
use crate::meeting::session::MeetingSessionManager;
use rusqlite::params;
use serde::{Deserialize, Serialize};
use specta::Type;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use tauri::{AppHandle, Manager};

const MAX_DIFF_BYTES: usize = 28_000;

#[derive(Clone, Debug, Serialize, Type)]
#[serde(rename_all = "camelCase")]
pub struct GuidedDiffFile {
    pub path: String,
    pub category: String, // "core" | "test" | "boilerplate"
    pub additions: u32,
    pub deletions: u32,
}

#[derive(Clone, Debug, Deserialize, Serialize, Type)]
#[serde(rename_all = "camelCase")]
pub struct PromiseCheck {
    pub requirement: String,
    pub status: String, // "satisfied" | "partial" | "missed"
    pub evidence: String,
    pub source_quote: Option<String>,
}

#[derive(Clone, Debug, Serialize, Type)]
#[serde(rename_all = "camelCase")]
pub struct TaskDiffReview {
    pub task_id: String,
    pub task_number: i64,
    pub task_title: String,
    pub repo_path: String,
    pub summary: String,
    pub core_files: Vec<GuidedDiffFile>,
    pub secondary_files: Vec<GuidedDiffFile>,
    pub checks: Vec<PromiseCheck>,
    pub risks: Vec<String>,
    pub meeting_quotes_used: u32,
    pub posted_comment_id: Option<String>,
}

fn classify_file(path: &str) -> &'static str {
    let low = path.to_ascii_lowercase();
    if low.ends_with(".lock")
        || low.ends_with("package-lock.json")
        || low.ends_with("bun.lock")
        || low.ends_with("cargo.lock")
        || low.ends_with(".pbxproj")
        || low.ends_with(".svg")
        || low.ends_with(".snap")
        || low.contains("generated")
    {
        "boilerplate"
    } else if low.contains("test") || low.contains("spec") || low.ends_with("_test.rs") {
        "test"
    } else {
        "core"
    }
}

pub(crate) fn parse_diff_stats(diff: &str) -> (Vec<GuidedDiffFile>, Vec<GuidedDiffFile>) {
    let mut core = Vec::new();
    let mut secondary = Vec::new();
    let mut cur_path: Option<String> = None;
    let mut adds = 0u32;
    let mut dels = 0u32;

    let flush = |path: Option<String>,
                 adds: u32,
                 dels: u32,
                 core: &mut Vec<GuidedDiffFile>,
                 secondary: &mut Vec<GuidedDiffFile>| {
        if let Some(p) = path {
            let cat = classify_file(&p);
            let entry = GuidedDiffFile {
                path: p,
                category: cat.to_string(),
                additions: adds,
                deletions: dels,
            };
            if cat == "core" {
                core.push(entry);
            } else {
                secondary.push(entry);
            }
        }
    };

    for line in diff.lines() {
        if let Some(rest) = line.strip_prefix("diff --git a/") {
            flush(cur_path.take(), adds, dels, &mut core, &mut secondary);
            adds = 0;
            dels = 0;
            let p = rest.split(" b/").nth(1).unwrap_or(rest).to_string();
            cur_path = Some(p);
        } else if line.starts_with('+') && !line.starts_with("+++") {
            adds += 1;
        } else if line.starts_with('-') && !line.starts_with("---") {
            dels += 1;
        }
    }
    flush(cur_path.take(), adds, dels, &mut core, &mut secondary);
    core.sort_by(|a, b| (b.additions + b.deletions).cmp(&(a.additions + a.deletions)));
    (core, secondary)
}

fn load_diff(repo: &Path, base: Option<&str>, pr_ref: Option<&str>) -> Result<String, String> {
    if let Some(pr) = pr_ref.map(str::trim).filter(|s| !s.is_empty()) {
        let out = Command::new("gh")
            .args(["pr", "diff", pr])
            .current_dir(repo)
            .stdin(Stdio::null())
            .output()
            .map_err(|e| format!("Failed to run gh pr diff: {e}"))?;
        if out.status.success() {
            return Ok(String::from_utf8_lossy(&out.stdout).into_owned());
        }
        return Err(String::from_utf8_lossy(&out.stderr).trim().to_string());
    }
    let range = base
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|b| format!("{b}...HEAD"));
    let mut args = vec!["diff"];
    if let Some(r) = range.as_deref() {
        args.push(r);
    }
    let out = Command::new("git")
        .args(&args)
        .current_dir(repo)
        .stdin(Stdio::null())
        .output()
        .map_err(|e| format!("Failed to run git diff: {e}"))?;
    if !out.status.success() {
        return Err(String::from_utf8_lossy(&out.stderr).trim().to_string());
    }
    let mut text = String::from_utf8_lossy(&out.stdout).into_owned();
    if text.trim().is_empty() && range.is_none() {
        // Fallback to last commit diff if working tree is clean.
        if let Ok(last) = Command::new("git")
            .args(["show", "--format=", "HEAD"])
            .current_dir(repo)
            .stdin(Stdio::null())
            .output()
        {
            if last.status.success() {
                text = String::from_utf8_lossy(&last.stdout).into_owned();
            }
        }
    }
    Ok(text)
}

fn omp_review(prompt: &str) -> Option<String> {
    let candidates = [
        std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".bun/bin/omp")),
        Some(PathBuf::from("omp")),
    ];
    let bin = candidates
        .into_iter()
        .flatten()
        .find(|p| p.as_os_str() == "omp" || p.is_file())?;
    let mut child = Command::new(bin)
        .args(["--no-session", "--thinking=low", "-p"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    if let Some(mut stdin) = child.stdin.take() {
        use std::io::Write;
        let _ = stdin.write_all(prompt.as_bytes());
    }
    let out = child.wait_with_output().ok()?;
    if !out.status.success() {
        return None;
    }
    Some(String::from_utf8_lossy(&out.stdout).into_owned())
}

#[derive(Deserialize)]
struct LlmReviewReply {
    summary: String,
    #[serde(default)]
    checks: Vec<PromiseCheck>,
    #[serde(default)]
    risks: Vec<String>,
}

fn parse_llm_review(raw: &str) -> Option<LlmReviewReply> {
    let start = raw.find('{')?;
    let end = raw.rfind('}')?;
    serde_json::from_str::<LlmReviewReply>(&raw[start..=end]).ok()
}

#[tauri::command]
#[specta::specta]
pub async fn work_task_review(
    app: AppHandle,
    task_id: String,
    repo_path: Option<String>,
    base_ref: Option<String>,
    pr_ref: Option<String>,
    post_comment: Option<bool>,
) -> Result<TaskDiffReview, String> {
    let history = Arc::clone(&app.state::<Arc<HistoryManager>>());
    let store = app.state::<Arc<MeetingSessionManager>>().store().await.ok();
    let tid_arg = task_id.clone();

    let (task, subtasks, bound_repo, meeting_quotes) = tauri::async_runtime::spawn_blocking(move || {
        let (task, subtasks, bound_repo, linked_meetings) = history
            .with_connection(|conn| {
                // Accept either UUID or `S-12` handle.
                let resolved_id = if let Some(num) = tid_arg
                    .trim()
                    .strip_prefix("S-")
                    .or_else(|| tid_arg.trim().strip_prefix("s-"))
                    .and_then(|n| n.parse::<i64>().ok())
                {
                    conn.query_row(
                        "SELECT id FROM planning_tasks WHERE number = ?1",
                        [num],
                        |r| r.get::<_, String>(0),
                    )?
                } else {
                    tid_arg.clone()
                };
                let task = items::item(conn, &resolved_id)?;
                let mut ev_stmt = conn.prepare(
                    "SELECT source_id, caption FROM planning_evidence_links
                     WHERE target_kind = 'task' AND target_id = ?1 AND source_kind = 'meeting'",
                )?;
                let linked_meetings: Vec<(String, Option<String>)> = ev_stmt
                    .query_map([&task.id], |r| Ok((r.get(0)?, r.get(1)?)))?
                    .flatten()
                    .collect();
                let mut st = conn.prepare(
                    "SELECT title, status FROM planning_tasks WHERE parent_id = ?1 AND archived_at_ms IS NULL",
                )?;
                let subtasks: Vec<(String, String)> = st
                    .query_map([&task.id], |r| Ok((r.get(0)?, r.get(1)?)))?
                    .flatten()
                    .collect();
                let repo: Option<String> = task.project_id.as_deref().and_then(|pid| {
                    conn.query_row(
                        "SELECT repo_path FROM planning_project_repos WHERE project_id = ?1",
                        [pid],
                        |r| r.get::<_, String>(0),
                    )
                    .ok()
                });
                Ok((task, subtasks, repo, linked_meetings))
            })
            .map_err(|e| e.to_string())?;

        // Pull meeting quotes from linked meetings if available & not kept-local.
        let mut quotes = Vec::new();
        let kept: std::collections::HashSet<String> = store
            .as_deref()
            .and_then(|s| crate::query::KeptLocal::read(s).ok())
            .map(|k| k.sessions().iter().map(|id| id.uuid().to_string()).collect())
            .unwrap_or_default();
        for (mid, caption) in &linked_meetings {
            if kept.contains(mid) {
                continue;
            }
            if let Some(cap) = caption.as_deref().filter(|s| !s.trim().is_empty()) {
                let c = cap.trim().to_string();
                if !quotes.contains(&c) {
                    quotes.push(c);
                }
            }
            if let Some(store) = store.as_deref() {
                if let Ok(mconn) = store.connection() {
                    if let Ok(json) = mconn.query_row(
                        "SELECT content_json FROM meeting_artifact_revisions
                         WHERE session_id = ?1 AND state = 'current'
                         ORDER BY generated_at_utc_ms DESC LIMIT 1",
                        [mid],
                        |r| r.get::<_, Option<String>>(0),
                    ) {
                        if let Some(json) = json {
                            if let Ok(artifacts) = serde_json::from_str::<
                                crate::meeting::types::GeneratedMeetingArtifacts,
                            >(&json)
                            {
                                for item in artifacts.action_items.iter().take(6) {
                                    let t = item.text.text.trim().to_string();
                                    if !t.is_empty() && !quotes.contains(&t) {
                                        quotes.push(t);
                                    }
                                }
                                for dec in artifacts.decisions.iter().take(4) {
                                    let t = dec.text.trim().to_string();
                                    if !t.is_empty() && !quotes.contains(&t) {
                                        quotes.push(t);
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
        Ok::<_, String>((task, subtasks, bound_repo, quotes))
    })
    .await
    .map_err(|_| "Could not load task for review.".to_string())??;

    let repo = repo_path
        .map(PathBuf::from)
        .or_else(|| bound_repo.map(PathBuf::from))
        .ok_or_else(|| {
            "Provide a repo_path or bind a git repo to this task's project first.".to_string()
        })?;

    let repo_clone = repo.clone();
    let diff = tauri::async_runtime::spawn_blocking(move || {
        load_diff(&repo_clone, base_ref.as_deref(), pr_ref.as_deref())
    })
    .await
    .map_err(|_| "Git diff interrupted.".to_string())??;

    if diff.trim().is_empty() {
        return Err("No diff found in repository.".into());
    }

    let (core_files, secondary_files) = parse_diff_stats(&diff);
    let truncated_diff: String = diff.chars().take(MAX_DIFF_BYTES).collect();
    let quotes_block = if meeting_quotes.is_empty() {
        "(none)".to_string()
    } else {
        meeting_quotes
            .iter()
            .map(|q| format!("- \"{q}\""))
            .collect::<Vec<_>>()
            .join("\n")
    };
    let subtasks_block = if subtasks.is_empty() {
        "(none)".to_string()
    } else {
        subtasks
            .iter()
            .map(|(t, s)| format!("- [{s}] {t}"))
            .collect::<Vec<_>>()
            .join("\n")
    };

    let prompt = format!(
        "You are Sona's Meeting-Grounded PR Review Agent. Compare the git diff against the task spec AND the exact promises/quotes from the meeting. Return ONLY valid JSON matching:\n{{\"summary\":\"2-sentence core-first review\",\"checks\":[{{\"requirement\":\"...\",\"status\":\"satisfied|partial|missed\",\"evidence\":\"file/symbol or what is missing\",\"sourceQuote\":\"exact quote or null\"}}],\"risks\":[\"...\"]}}\n\nTask S-{}: {}\nDetails: {}\nSub-tasks:\n{}\nMeeting quotes & commitments:\n{}\n\nGit diff:\n{}",
        task.number,
        task.title,
        task.details.as_deref().unwrap_or("(none)"),
        subtasks_block,
        quotes_block,
        truncated_diff
    );

    let llm_result = tauri::async_runtime::spawn_blocking(move || {
        omp_review(&prompt).and_then(|raw| parse_llm_review(&raw))
    })
    .await
    .ok()
    .flatten();

    let (summary, checks, risks) = match llm_result {
        Some(parsed) => (parsed.summary, parsed.checks, parsed.risks),
        None => {
            // Deterministic fallback when no LLM is reachable.
            let checks = meeting_quotes
                .iter()
                .map(|q| {
                    let tokens: Vec<String> = q
                        .split(|c: char| !c.is_alphanumeric())
                        .map(str::to_ascii_lowercase)
                        .filter(|w| w.len() >= 4)
                        .collect();
                    let diff_low = truncated_diff.to_ascii_lowercase();
                    let hits = tokens
                        .iter()
                        .filter(|t| diff_low.contains(t.as_str()))
                        .count();
                    PromiseCheck {
                        requirement: q.clone(),
                        status: if hits >= 2 { "partial" } else { "missed" }.into(),
                        evidence: format!("{hits} keyword(s) found in diff (offline check)."),
                        source_quote: Some(q.clone()),
                    }
                })
                .collect();
            (
                format!(
                    "{} core file(s) and {} secondary file(s) changed for S-{}.",
                    core_files.len(),
                    secondary_files.len(),
                    task.number
                ),
                checks,
                Vec::new(),
            )
        }
    };

    let mut posted_comment_id = None;
    if post_comment.unwrap_or(false) {
        let history = Arc::clone(&app.state::<Arc<HistoryManager>>());
        let tid = task.id.clone();
        let mut body = format!("**Meeting-Grounded Diff Review**\n\n{summary}\n");
        if !checks.is_empty() {
            body.push_str("\n**Promise Verification**\n");
            for c in &checks {
                body.push_str(&format!(
                    "- [{}] {} — {}\n",
                    c.status, c.requirement, c.evidence
                ));
            }
        }
        if !risks.is_empty() {
            body.push_str("\n**Risks**\n");
            for r in &risks {
                body.push_str(&format!("- {r}\n"));
            }
        }
        let cid = uuid::Uuid::new_v4().to_string();
        let now = now_ms();
        let cid_clone = cid.clone();
        let ok = tauri::async_runtime::spawn_blocking(move || {
            history.with_connection(|conn| {
                conn.execute(
                    "INSERT INTO planning_task_comments (id, subject_kind, subject_id, parent_id, author_kind, author_name, body, created_at_ms, updated_at_ms)
                     VALUES (?1, 'task', ?2, NULL, 'sona', 'Sona Review', ?3, ?4, ?4)",
                    params![cid_clone, tid, body, now],
                )?;
                Ok(())
            })
        })
        .await
        .is_ok();
        if ok {
            posted_comment_id = Some(cid);
        }
    }

    Ok(TaskDiffReview {
        task_id: task.id,
        task_number: task.number,
        task_title: task.title,
        repo_path: repo.display().to_string(),
        summary,
        core_files,
        secondary_files,
        checks,
        risks,
        meeting_quotes_used: u32::try_from(meeting_quotes.len()).unwrap_or(u32::MAX),
        posted_comment_id,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn guided_diff_separates_core_from_boilerplate_and_tests() {
        let sample = "diff --git a/src/engine.rs b/src/engine.rs\n+let hz = 10;\n-let hz = 1;\ndiff --git a/Cargo.lock b/Cargo.lock\n+version = 1\ndiff --git a/src/engine_test.rs b/src/engine_test.rs\n+assert_eq!(10, 10);\n";
        let (core, secondary) = parse_diff_stats(sample);
        assert_eq!(core.len(), 1);
        assert_eq!(core[0].path, "src/engine.rs");
        assert_eq!(core[0].additions, 1);
        assert_eq!(core[0].deletions, 1);
        assert_eq!(secondary.len(), 2);
    }
}
