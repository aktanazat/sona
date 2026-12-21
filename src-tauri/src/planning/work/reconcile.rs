//! Zero-Effort Loop Closure ("Reply Watch" + Git/PR Auto-Closure).
//!
//! Scans local git repos / GitHub PRs (for `S-N` task handles), local Gmail
//! via `gws` (read-only), and local iMessage `chat.db` (read-only) to detect:
//! - Branches / open PRs referencing a Backlog/Todo task -> In Progress + PR link
//! - Merged PRs / `fixes S-N` commits -> Done with PR/commit evidence
//! - Outbound email/iMessage fulfilling an `i_owe` task -> Close + flip to waiting_on
//! - Inbound reply from a person on a `waiting_on` task -> Reply Arrived notice

use super::items;
use super::types::{WorkActivityKind, WorkActor, WorkStatus};
use super::{now_ms, run_history, Done, Effects};
use crate::managers::history::HistoryManager;
use crate::planning::store;
use rusqlite::{params, Connection, OpenFlags};
use serde::{Deserialize, Serialize};
use specta::Type;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use tauri::{AppHandle, Manager};

pub(crate) const PROJECT_REPOS_MIGRATION: &str =
    "CREATE TABLE IF NOT EXISTS planning_project_repos (
    project_id TEXT PRIMARY KEY NOT NULL,
    repo_path TEXT NOT NULL CHECK(length(trim(repo_path)) > 0),
    updated_at_ms INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS planning_reconcile_seen (
    source_key TEXT PRIMARY KEY NOT NULL,
    task_id TEXT NOT NULL,
    action TEXT NOT NULL,
    seen_at_ms INTEGER NOT NULL
);";

#[derive(Clone, Debug, Serialize, Type)]
#[serde(rename_all = "camelCase")]
pub struct ProjectRepoBinding {
    pub project_id: String,
    pub project_name: String,
    pub repo_path: String,
}

#[derive(Clone, Debug, Serialize, Type)]
#[serde(rename_all = "camelCase")]
pub struct ReconcileMatch {
    pub source_key: String,
    pub channel: String,
    pub task_id: String,
    pub task_number: i64,
    pub task_title: String,
    pub proposed_action: String,
    pub evidence: String,
    pub summary: String,
    pub applied: bool,
}

#[derive(Clone, Debug, Serialize, Type)]
#[serde(rename_all = "camelCase")]
pub struct ReconcileChannelStatus {
    pub channel: String,
    pub status: String,
    pub detail: String,
}

#[derive(Clone, Debug, Serialize, Type)]
#[serde(rename_all = "camelCase")]
pub struct ReconcileReport {
    pub applied_mode: bool,
    pub examined_tasks: u32,
    pub matches: Vec<ReconcileMatch>,
    pub channels: Vec<ReconcileChannelStatus>,
}

#[derive(Clone, Debug)]
struct OpenTaskRow {
    id: String,
    number: i64,
    title: String,
    status: String,
    owner_is_self: bool,
    owner_name: String,
    created_at_ms: i64,
}

/// Extracts all `S-<num>` task handles referenced in arbitrary text, returning
/// `(number, is_closing_keyword)`.
pub(crate) fn extract_handles(text: &str) -> Vec<(i64, bool)> {
    let mut out = Vec::new();
    let lower = text.to_ascii_lowercase();
    let bytes = text.as_bytes();
    let mut i = 0;
    while i + 2 < bytes.len() {
        let is_s = bytes[i] == b'S' || bytes[i] == b's';
        let boundary_ok = i == 0 || !bytes[i - 1].is_ascii_alphanumeric();
        if is_s && boundary_ok && bytes[i + 1] == b'-' && bytes[i + 2].is_ascii_digit() {
            let mut j = i + 2;
            while j < bytes.len() && bytes[j].is_ascii_digit() {
                j += 1;
            }
            let end_ok = j == bytes.len() || !bytes[j].is_ascii_alphanumeric();
            if end_ok {
                if let Ok(num) = text[i + 2..j].parse::<i64>() {
                    let prefix_start = i.saturating_sub(24);
                    let prefix = &lower[prefix_start..i];
                    let closes = [
                        "fix ",
                        "fixes ",
                        "fixed ",
                        "close ",
                        "closes ",
                        "closed ",
                        "resolve ",
                        "resolves ",
                        "resolved ",
                        "done ",
                    ]
                    .iter()
                    .any(|kw| prefix.contains(kw));
                    out.push((num, closes));
                }
            }
            i = j;
        } else {
            i += 1;
        }
    }
    out
}

fn run_cmd(program: &str, args: &[&str], cwd: Option<&Path>) -> Option<String> {
    let mut cmd = Command::new(program);
    cmd.args(args)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .stdout(Stdio::piped());
    if let Some(dir) = cwd {
        cmd.current_dir(dir);
    }
    let out = cmd.output().ok()?;
    if !out.status.success() {
        return None;
    }
    Some(String::from_utf8_lossy(&out.stdout).into_owned())
}

#[derive(Deserialize)]
struct GhPr {
    number: i64,
    title: String,
    state: String,
    url: String,
    #[serde(rename = "headRefName")]
    head_ref_name: String,
}

fn scan_git_repo(
    repo: &Path,
    by_number: &HashMap<i64, OpenTaskRow>,
) -> (Vec<ReconcileMatch>, String) {
    if !repo.join(".git").exists() {
        return (Vec::new(), format!("Not a git repo: {}", repo.display()));
    }
    let mut matches = Vec::new();
    let mut seen_keys = HashSet::new();

    // 1. Recent git commits (last 14 days).
    if let Some(log) = run_cmd(
        "git",
        &[
            "log",
            "--since=14.days",
            "--max-count=80",
            "--pretty=format:%H\t%s",
        ],
        Some(repo),
    ) {
        for line in log.lines() {
            let Some((sha, subject)) = line.split_once('\t') else {
                continue;
            };
            let short = &sha[..sha.len().min(8)];
            for (num, closes) in extract_handles(subject) {
                let Some(task) = by_number.get(&num) else {
                    continue;
                };
                let action = if closes { "done" } else { "in_progress" };
                if action == "in_progress" && task.status == "in_progress" {
                    continue;
                }
                let key = format!("git:commit:{short}:S-{num}");
                if !seen_keys.insert(key.clone()) {
                    continue;
                }
                matches.push(ReconcileMatch {
                    source_key: key,
                    channel: "git".into(),
                    task_id: task.id.clone(),
                    task_number: task.number,
                    task_title: task.title.clone(),
                    proposed_action: action.into(),
                    evidence: format!("commit {short} ({}): {subject}", repo.display()),
                    summary: format!("Commit {short} references S-{num}: {subject}"),
                    applied: false,
                });
            }
        }
    }

    // 2. Local branches mentioning S-N.
    if let Some(branches) = run_cmd("git", &["branch", "--format=%(refname:short)"], Some(repo)) {
        for br in branches.lines().map(str::trim).filter(|s| !s.is_empty()) {
            for (num, _) in extract_handles(br) {
                let Some(task) = by_number.get(&num) else {
                    continue;
                };
                if task.status == "in_progress" {
                    continue;
                }
                let key = format!("git:branch:{br}:S-{num}");
                if !seen_keys.insert(key.clone()) {
                    continue;
                }
                matches.push(ReconcileMatch {
                    source_key: key,
                    channel: "git".into(),
                    task_id: task.id.clone(),
                    task_number: task.number,
                    task_title: task.title.clone(),
                    proposed_action: "in_progress".into(),
                    evidence: format!("branch {br} in {}", repo.display()),
                    summary: format!("Active branch `{br}` references S-{num}"),
                    applied: false,
                });
            }
        }
    }

    // 3. GitHub PRs via `gh` CLI (if available).
    if let Some(pr_json) = run_cmd(
        "gh",
        &[
            "pr",
            "list",
            "--state",
            "all",
            "--limit",
            "30",
            "--json",
            "number,title,state,url,headRefName",
        ],
        Some(repo),
    ) {
        if let Ok(prs) = serde_json::from_str::<Vec<GhPr>>(&pr_json) {
            for pr in prs {
                let hay = format!("{} {}", pr.title, pr.head_ref_name);
                for (num, _) in extract_handles(&hay) {
                    let Some(task) = by_number.get(&num) else {
                        continue;
                    };
                    let state_up = pr.state.to_ascii_uppercase();
                    let action = if state_up == "MERGED" {
                        "done"
                    } else if state_up == "OPEN" && task.status != "in_progress" {
                        "in_progress"
                    } else {
                        continue;
                    };
                    let key = format!("gh:pr:{}:{state_up}:S-{num}", pr.number);
                    if !seen_keys.insert(key.clone()) {
                        continue;
                    }
                    matches.push(ReconcileMatch {
                        source_key: key,
                        channel: "github".into(),
                        task_id: task.id.clone(),
                        task_number: task.number,
                        task_title: task.title.clone(),
                        proposed_action: action.into(),
                        evidence: pr.url.clone(),
                        summary: format!("PR #{} ({state_up}): {}", pr.number, pr.title),
                        applied: false,
                    });
                }
            }
        }
    }

    let detail = format!("Scanned {}", repo.display());
    (matches, detail)
}

fn scan_imessage(tasks: &[OpenTaskRow]) -> (Vec<ReconcileMatch>, ReconcileChannelStatus) {
    let Some(home) = std::env::var_os("HOME").map(PathBuf::from) else {
        return (
            Vec::new(),
            ReconcileChannelStatus {
                channel: "imessage".into(),
                status: "unavailable".into(),
                detail: "No home directory.".into(),
            },
        );
    };
    let db_path = home.join("Library/Messages/chat.db");
    let Ok(conn) = Connection::open_with_flags(&db_path, OpenFlags::SQLITE_OPEN_READ_ONLY) else {
        return (
            Vec::new(),
            ReconcileChannelStatus {
                channel: "imessage".into(),
                status: "unavailable".into(),
                detail: "Messages database not readable (Full Disk Access off).".into(),
            },
        );
    };

    // Apple Messages timestamp: nanoseconds since 2001-01-01.
    let apple_epoch_offset_ms: i64 = 978_307_200_000;
    let seven_days_ago_ms = now_ms() - 7 * 24 * 60 * 60 * 1000;
    let cutoff_apple_ns = (seven_days_ago_ms - apple_epoch_offset_ms).max(0) * 1_000_000;

    let Ok(mut stmt) = conn.prepare(
        "SELECT m.ROWID, m.is_from_me, COALESCE(m.text, ''), COALESCE(h.id, ''), m.date
         FROM message m
         LEFT JOIN handle h ON h.ROWID = m.handle_id
         WHERE m.date >= ?1 AND length(trim(COALESCE(m.text, ''))) > 4
         ORDER BY m.date DESC
         LIMIT 120",
    ) else {
        return (
            Vec::new(),
            ReconcileChannelStatus {
                channel: "imessage".into(),
                status: "unavailable".into(),
                detail: "Could not query Messages.".into(),
            },
        );
    };
    let msgs: Vec<(i64, bool, String, String, i64)> = stmt
        .query_map([cutoff_apple_ns], |r| {
            let apple_ns: i64 = r.get(4)?;
            let utc_ms = (apple_ns / 1_000_000) + apple_epoch_offset_ms;
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, i64>(1)? != 0,
                r.get::<_, String>(2)?,
                r.get::<_, String>(3)?,
                utc_ms,
            ))
        })
        .ok()
        .map(|rows| rows.flatten().collect())
        .unwrap_or_default();

    let mut matches = Vec::new();
    for task in tasks {
        let owner_low = task.owner_name.trim().to_ascii_lowercase();
        let keywords: Vec<String> = task
            .title
            .split(|c: char| !c.is_alphanumeric())
            .map(str::to_ascii_lowercase)
            .filter(|w| w.len() >= 4)
            .collect();
        if keywords.is_empty() {
            continue;
        }
        for (rowid, is_from_me, text, handle, msg_ms) in &msgs {
            if *msg_ms < task.created_at_ms {
                continue;
            }
            let text_low = text.to_ascii_lowercase();
            let handle_low = handle.to_ascii_lowercase();
            let hits = keywords
                .iter()
                .filter(|k| text_low.contains(k.as_str()))
                .count();
            let owner_hit = !owner_low.is_empty()
                && (handle_low.contains(&owner_low) || text_low.contains(&owner_low));
            if hits < 2 && !(hits >= 1 && owner_hit) {
                continue;
            }
            if task.owner_is_self && *is_from_me {
                matches.push(ReconcileMatch {
                    source_key: format!("imessage:out:{rowid}:S-{}", task.number),
                    channel: "imessage".into(),
                    task_id: task.id.clone(),
                    task_number: task.number,
                    task_title: task.title.clone(),
                    proposed_action: "done".into(),
                    evidence: format!("iMessage to {handle}"),
                    summary: format!(
                        "Sent iMessage matching S-{}: \"{}\"",
                        task.number,
                        text.chars().take(100).collect::<String>()
                    ),
                    applied: false,
                });
                break;
            } else if !task.owner_is_self && !*is_from_me {
                matches.push(ReconcileMatch {
                    source_key: format!("imessage:in:{rowid}:S-{}", task.number),
                    channel: "imessage".into(),
                    task_id: task.id.clone(),
                    task_number: task.number,
                    task_title: task.title.clone(),
                    proposed_action: "reply_arrived".into(),
                    evidence: format!("iMessage from {handle}"),
                    summary: format!(
                        "Reply arrived from {handle}: \"{}\"",
                        text.chars().take(100).collect::<String>()
                    ),
                    applied: false,
                });
                break;
            }
        }
    }

    (
        matches,
        ReconcileChannelStatus {
            channel: "imessage".into(),
            status: "ok".into(),
            detail: format!("Checked {} recent messages.", msgs.len()),
        },
    )
}

fn scan_gmail_gws(tasks: &[OpenTaskRow]) -> (Vec<ReconcileMatch>, ReconcileChannelStatus) {
    // Try `gws-personal` first (Aktan's standard personal Gmail wrapper), else `gws`.
    let bin = if Command::new("gws-personal")
        .arg("--version")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok()
    {
        "gws-personal"
    } else if Command::new("gws")
        .arg("--version")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok()
    {
        "gws"
    } else {
        return (
            Vec::new(),
            ReconcileChannelStatus {
                channel: "gmail".into(),
                status: "unavailable".into(),
                detail: "gws CLI not installed.".into(),
            },
        );
    };

    let Some(raw) = run_cmd(
        bin,
        &[
            "gmail",
            "users",
            "threads",
            "list",
            "--params",
            r#"{"userId":"me","q":"newer_than:7d","maxResults":25}"#,
        ],
        None,
    ) else {
        return (
            Vec::new(),
            ReconcileChannelStatus {
                channel: "gmail".into(),
                status: "unavailable".into(),
                detail: format!("{bin} returned no threads."),
            },
        );
    };
    // Strip any keyring stderr banner before JSON `{`.
    let json_start = raw.find('{').unwrap_or(0);
    let Ok(val) = serde_json::from_str::<serde_json::Value>(&raw[json_start..]) else {
        return (
            Vec::new(),
            ReconcileChannelStatus {
                channel: "gmail".into(),
                status: "unavailable".into(),
                detail: "Could not parse Gmail threads JSON.".into(),
            },
        );
    };
    let threads = val
        .get("threads")
        .and_then(|t| t.as_array())
        .cloned()
        .unwrap_or_default();

    let mut matches = Vec::new();
    for task in tasks {
        let keywords: Vec<String> = task
            .title
            .split(|c: char| !c.is_alphanumeric())
            .map(str::to_ascii_lowercase)
            .filter(|w| w.len() >= 4)
            .collect();
        if keywords.is_empty() {
            continue;
        }
        for th in &threads {
            let tid = th.get("id").and_then(|v| v.as_str()).unwrap_or("");
            let snippet = th.get("snippet").and_then(|v| v.as_str()).unwrap_or("");
            let low = snippet.to_ascii_lowercase();
            let hits = keywords.iter().filter(|k| low.contains(k.as_str())).count();
            if hits >= 2 {
                let action = if task.owner_is_self {
                    "done"
                } else {
                    "reply_arrived"
                };
                matches.push(ReconcileMatch {
                    source_key: format!("gmail:thread:{tid}:S-{}", task.number),
                    channel: "gmail".into(),
                    task_id: task.id.clone(),
                    task_number: task.number,
                    task_title: task.title.clone(),
                    proposed_action: action.into(),
                    evidence: format!("https://mail.google.com/mail/u/0/#all/{tid}"),
                    summary: format!(
                        "Gmail thread matches S-{}: \"{}\"",
                        task.number,
                        snippet.chars().take(110).collect::<String>()
                    ),
                    applied: false,
                });
                break;
            }
        }
    }
    (
        matches,
        ReconcileChannelStatus {
            channel: "gmail".into(),
            status: "ok".into(),
            detail: format!("Checked {} recent Gmail threads via {bin}.", threads.len()),
        },
    )
}

pub(crate) fn set_project_repo(
    conn: &Connection,
    project_id: &str,
    repo_path: Option<&str>,
    at_ms: i64,
) -> Result<(), String> {
    match repo_path.map(str::trim).filter(|s| !s.is_empty()) {
        Some(path) => {
            let p = Path::new(path);
            if !p.exists() {
                return Err(format!("Path does not exist: {path}"));
            }
            conn.execute(
                "INSERT INTO planning_project_repos (project_id, repo_path, updated_at_ms)
                 VALUES (?1, ?2, ?3)
                 ON CONFLICT(project_id) DO UPDATE SET
                   repo_path = excluded.repo_path,
                   updated_at_ms = excluded.updated_at_ms",
                params![project_id, path, at_ms],
            )
            .map_err(|e| e.to_string())?;
        }
        None => {
            conn.execute(
                "DELETE FROM planning_project_repos WHERE project_id = ?1",
                [project_id],
            )
            .map_err(|e| e.to_string())?;
        }
    }
    Ok(())
}

pub(crate) fn list_project_repos(conn: &Connection) -> Result<Vec<ProjectRepoBinding>, String> {
    let mut stmt = conn
        .prepare(
            "SELECT r.project_id, p.title, r.repo_path
             FROM planning_project_repos r
             JOIN planning_projects p ON p.id = r.project_id
             ORDER BY p.title ASC",
        )
        .map_err(|e| e.to_string())?;
    let rows = stmt
        .query_map([], |r| {
            Ok(ProjectRepoBinding {
                project_id: r.get(0)?,
                project_name: r.get(1)?,
                repo_path: r.get(2)?,
            })
        })
        .map_err(|e| e.to_string())?
        .collect::<rusqlite::Result<Vec<_>>>()
        .map_err(|e| e.to_string())?;
    Ok(rows)
}

#[tauri::command]
#[specta::specta]
pub async fn work_project_repo_set(
    app: AppHandle,
    project_id: String,
    repo_path: Option<String>,
) -> Result<Vec<ProjectRepoBinding>, String> {
    let history = Arc::clone(&app.state::<Arc<HistoryManager>>());
    let now = now_ms();
    tauri::async_runtime::spawn_blocking(move || {
        history
            .with_connection(|conn| {
                set_project_repo(conn, &project_id, repo_path.as_deref(), now)
                    .map_err(anyhow::Error::msg)?;
                list_project_repos(conn).map_err(anyhow::Error::msg)
            })
            .map_err(|e| e.to_string())
    })
    .await
    .map_err(|_| "Could not update project repo.".to_string())?
}

#[tauri::command]
#[specta::specta]
pub async fn work_project_repos(app: AppHandle) -> Result<Vec<ProjectRepoBinding>, String> {
    let history = Arc::clone(&app.state::<Arc<HistoryManager>>());
    tauri::async_runtime::spawn_blocking(move || {
        history
            .with_connection(|conn| list_project_repos(conn).map_err(anyhow::Error::msg))
            .map_err(|e| e.to_string())
    })
    .await
    .map_err(|_| "Could not list project repos.".to_string())?
}

#[tauri::command]
#[specta::specta]
pub async fn work_reconcile(
    app: AppHandle,
    apply: Option<bool>,
    repo_path: Option<String>,
    channels: Option<Vec<String>>,
) -> Result<ReconcileReport, String> {
    let apply = apply.unwrap_or(false);
    let wanted: HashSet<String> = channels
        .unwrap_or_else(|| vec!["git".into(), "gmail".into(), "imessage".into()])
        .into_iter()
        .map(|s| s.to_ascii_lowercase())
        .collect();
    let history = Arc::clone(&app.state::<Arc<HistoryManager>>());
    let mstore = app
        .state::<Arc<crate::meeting::session::MeetingSessionManager>>()
        .store()
        .await
        .ok();
    let (tasks, repos, already_seen) = tauri::async_runtime::spawn_blocking(move || {
        let mut people: HashMap<String, String> = HashMap::new();
        if let Some(store) = mstore.as_deref() {
            if let Ok(mconn) = store.connection() {
                if let Ok(mut st) = mconn.prepare("SELECT id, display_name FROM persons") {
                    if let Ok(rows) =
                        st.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))
                    {
                        for (id, name) in rows.flatten() {
                            people.insert(id, name);
                        }
                    }
                }
            }
        }
        history
            .with_connection(|conn| {
                let mut stmt = conn.prepare(
                    "SELECT id, number, title, status, owner_is_self,
                            owner_person_id, created_at_ms
                     FROM planning_tasks
                     WHERE archived_at_ms IS NULL
                       AND status IN ('backlog', 'not_started', 'in_progress')
                     ORDER BY updated_at_ms DESC
                     LIMIT 150",
                )?;
                let tasks = stmt
                    .query_map([], |r| {
                        let owner_pid: Option<String> = r.get(5)?;
                        let owner_name = owner_pid
                            .as_deref()
                            .and_then(|pid| people.get(pid))
                            .cloned()
                            .unwrap_or_default();
                        Ok(OpenTaskRow {
                            id: r.get(0)?,
                            number: r.get(1)?,
                            title: r.get(2)?,
                            status: r.get(3)?,
                            owner_is_self: r.get::<_, i64>(4)? != 0,
                            owner_name,
                            created_at_ms: r.get(6)?,
                        })
                    })?
                    .collect::<rusqlite::Result<Vec<_>>>()?;
                let repos = list_project_repos(conn).unwrap_or_default();
                let seen: HashSet<String> = conn
                    .prepare("SELECT source_key FROM planning_reconcile_seen")?
                    .query_map([], |r| r.get::<_, String>(0))?
                    .flatten()
                    .collect();
                Ok((tasks, repos, seen))
            })
            .map_err(|e| e.to_string())
    })
    .await
    .map_err(|_| "Reconcile read interrupted.".to_string())??;

    let examined_tasks = u32::try_from(tasks.len()).unwrap_or(u32::MAX);
    let by_number: HashMap<i64, OpenTaskRow> =
        tasks.iter().map(|t| (t.number, t.clone())).collect();

    let mut repo_paths: Vec<PathBuf> = repos
        .into_iter()
        .map(|r| PathBuf::from(r.repo_path))
        .collect();
    if let Some(extra) = repo_path.filter(|s| !s.trim().is_empty()) {
        let p = PathBuf::from(extra);
        if !repo_paths.contains(&p) {
            repo_paths.push(p);
        }
    }

    let (mut all_matches, channel_statuses) = tauri::async_runtime::spawn_blocking(move || {
        let mut all_matches = Vec::new();
        let mut statuses = Vec::new();

        std::thread::scope(|s| {
            let git_handle = if wanted.contains("git") || wanted.contains("github") {
                Some(s.spawn(|| {
                    if repo_paths.is_empty() {
                        return (
                            Vec::new(),
                            ReconcileChannelStatus {
                                channel: "git".into(),
                                status: "unconfigured".into(),
                                detail: "Bind a project repo to watch commits and PRs.".into(),
                            },
                        );
                    }
                    let mut m = Vec::new();
                    let mut details = Vec::new();
                    for rp in &repo_paths {
                        let (rm, d) = scan_git_repo(rp, &by_number);
                        m.extend(rm);
                        details.push(d);
                    }
                    (
                        m,
                        ReconcileChannelStatus {
                            channel: "git".into(),
                            status: "ok".into(),
                            detail: details.join("; "),
                        },
                    )
                }))
            } else {
                None
            };

            let imsg_handle = if wanted.contains("imessage") {
                Some(s.spawn(|| scan_imessage(&tasks)))
            } else {
                None
            };

            let gmail_handle = if wanted.contains("gmail") || wanted.contains("mail") {
                Some(s.spawn(|| scan_gmail_gws(&tasks)))
            } else {
                None
            };

            if let Some(h) = git_handle {
                if let Ok((m, st)) = h.join() {
                    all_matches.extend(m);
                    statuses.push(st);
                }
            }
            if let Some(h) = imsg_handle {
                if let Ok((m, st)) = h.join() {
                    all_matches.extend(m);
                    statuses.push(st);
                }
            }
            if let Some(h) = gmail_handle {
                if let Ok((m, st)) = h.join() {
                    all_matches.extend(m);
                    statuses.push(st);
                }
            }
        });

        (all_matches, statuses)
    })
    .await
    .map_err(|_| "Reconcile scan interrupted.".to_string())?;

    all_matches.retain(|m| !already_seen.contains(&m.source_key));

    if apply && !all_matches.is_empty() {
        let now = now_ms();
        for m in &mut all_matches {
            let target_status = match m.proposed_action.as_str() {
                "done" => Some(WorkStatus::Done),
                "in_progress" => Some(WorkStatus::InProgress),
                _ => None,
            };
            let op_id = format!("reconcile:{}", m.source_key);
            let tid = m.task_id.clone();
            let ev = m.evidence.clone();
            let sk = m.source_key.clone();
            let act = m.proposed_action.clone();
            let applied = run_history(&app, |conn| {
                store::mutate(conn, &op_id, "work_reconcile", &tid, now, |tx| {
                    let mut effects = Effects::default();
                    if let Some(st) = target_status {
                        let prev_status: String = tx
                            .query_row(
                                "SELECT status FROM planning_tasks WHERE id = ?1",
                                [&tid],
                                |r| r.get(0),
                            )
                            .unwrap_or_default();
                        tx.execute(
                            "UPDATE planning_tasks SET status = ?1, updated_at_ms = ?2, completed_at_ms = CASE WHEN ?1 = 'done' THEN ?2 ELSE completed_at_ms END WHERE id = ?3",
                            params![st.as_str(), now, tid],
                        )?;
                        let _ = items::record(
                            tx,
                            &tid,
                            now,
                            WorkActor::Sona,
                            WorkActivityKind::Status,
                            Some(&prev_status),
                            Some(st.as_str()),
                        );
                        let updated = items::item(tx, &tid)?;
                        effects.item(&updated);
                    }
                    let _ = tx.execute(
                        "INSERT OR IGNORE INTO planning_reconcile_seen (source_key, task_id, action, seen_at_ms)
                         VALUES (?1, ?2, ?3, ?4)",
                        params![sk, tid, act, now],
                    );
                    if !ev.is_empty() {
                        let _ = tx.execute(
                            "INSERT INTO planning_task_comments (id, subject_kind, subject_id, parent_id, author_kind, author_name, body, created_at_ms, updated_at_ms)
                             VALUES (?1, 'task', ?2, NULL, 'sona', 'Sona', ?3, ?4, ?4)",
                            params![
                                uuid::Uuid::new_v4().to_string(),
                                tid,
                                format!("Loop closure ({act}): {ev}"),
                                now
                            ],
                        );
                    }
                    Ok(Done {
                        value: true,
                        effects,
                    })
                })
            })
            .unwrap_or(false);
            m.applied = applied;
        }
    }

    Ok(ReconcileReport {
        applied_mode: apply,
        examined_tasks,
        matches: all_matches,
        channels: channel_statuses,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extract_handles_finds_closing_and_progress_refs() {
        let refs = extract_handles("feat: implement telemetry fixes S-12 and relates to S-45");
        assert_eq!(refs, vec![(12, true), (45, false)]);
        assert!(extract_handles("CSS-99 is not a task").is_empty());
    }
}
