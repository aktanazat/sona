//! Cross-Meeting "Signals" clustering (Linear Orbit 2026 Signals) and Living
//! Typed Objects / Structured Tables (Attio / Tana Supertags).
//!
//! - Signals: fast (<10 ms) local clustering of recurring themes, objections,
//!   open questions, and promises across non-kept meetings with exact quotes.
//! - Living Tables: user-defined object types (`Investor`, `Customer Pilot`,
//!   `Vendor`, etc.) whose rows auto-populate from meetings with per-cell
//!   quote provenance.

use super::now_ms;
use crate::managers::history::HistoryManager;
use crate::meeting::session::MeetingSessionManager;
use crate::meeting::store::MeetingStore;
use rusqlite::{params, Connection};
use serde::{Deserialize, Serialize};
use specta::Type;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;
use tauri::{AppHandle, Manager};
use uuid::Uuid;

pub(crate) const OBJECT_SCHEMAS_MIGRATION: &str =
    "CREATE TABLE IF NOT EXISTS planning_object_types (
    id TEXT PRIMARY KEY NOT NULL,
    name TEXT NOT NULL UNIQUE CHECK(length(trim(name)) > 0),
    icon TEXT NOT NULL DEFAULT 'tablecells',
    fields_json TEXT NOT NULL,
    folder_id TEXT,
    created_at_ms INTEGER NOT NULL,
    updated_at_ms INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS planning_object_records (
    id TEXT PRIMARY KEY NOT NULL,
    type_id TEXT NOT NULL REFERENCES planning_object_types(id) ON DELETE CASCADE,
    title TEXT NOT NULL CHECK(length(trim(title)) > 0),
    person_id TEXT,
    project_id TEXT,
    values_json TEXT NOT NULL DEFAULT '{}',
    provenance_json TEXT NOT NULL DEFAULT '{}',
    updated_at_ms INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS planning_object_records_type_idx
    ON planning_object_records(type_id, updated_at_ms DESC);";

#[derive(Clone, Debug, Serialize, Type)]
#[serde(rename_all = "camelCase")]
pub struct SignalQuote {
    pub meeting_id: String,
    pub meeting_title: String,
    pub quote: String,
    pub kind: String,
    pub at_ms: i64,
    pub link: String,
}

#[derive(Clone, Debug, Serialize, Type)]
#[serde(rename_all = "camelCase")]
pub struct SignalCluster {
    pub id: String,
    pub topic: String,
    pub occurrences: u32,
    pub distinct_meetings: u32,
    pub keywords: Vec<String>,
    pub quotes: Vec<SignalQuote>,
}

#[derive(Clone, Debug, Serialize, Type)]
#[serde(rename_all = "camelCase")]
pub struct SignalsReport {
    pub days: u32,
    pub meetings_scanned: u32,
    pub clusters: Vec<SignalCluster>,
}

#[derive(Clone, Debug, Deserialize, Serialize, Type)]
#[serde(rename_all = "camelCase")]
pub struct ObjectFieldDef {
    pub key: String,
    pub label: String,
    pub kind: String, // "text" | "select" | "number" | "date" | "url"
}

#[derive(Clone, Debug, Serialize, Type)]
#[serde(rename_all = "camelCase")]
pub struct ObjectType {
    pub id: String,
    pub name: String,
    pub icon: String,
    pub fields: Vec<ObjectFieldDef>,
    pub folder_id: Option<String>,
    pub record_count: u32,
    pub updated_at_ms: i64,
}

#[derive(Clone, Debug, Deserialize, Serialize, Type)]
#[serde(rename_all = "camelCase")]
pub struct CellProvenance {
    pub meeting_id: String,
    pub quote: String,
    pub updated_at_ms: i64,
}

#[derive(Clone, Debug, Serialize, Type)]
#[serde(rename_all = "camelCase")]
pub struct ObjectRecord {
    pub id: String,
    pub type_id: String,
    pub title: String,
    pub person_id: Option<String>,
    pub project_id: Option<String>,
    pub values: BTreeMap<String, String>,
    pub provenance: BTreeMap<String, CellProvenance>,
    pub updated_at_ms: i64,
}

fn tokens_of(text: &str) -> HashSet<String> {
    const STOP: &[&str] = &[
        "about", "after", "again", "before", "being", "between", "could", "doing", "going",
        "having", "maybe", "might", "other", "really", "should", "still", "their", "there",
        "these", "thing", "think", "those", "through", "today", "wants", "where", "which", "while",
        "would", "follow", "update", "meeting", "check", "needs", "someone", "people",
    ];
    text.split(|c: char| !c.is_alphanumeric())
        .map(str::to_ascii_lowercase)
        .filter(|w| w.len() >= 4 && !STOP.contains(&w.as_str()))
        .collect()
}

/// Clusters recurring phrases/themes across recent meetings in O(N) time.
pub(crate) fn compute_signals_in(
    store: &MeetingStore,
    days: u32,
    folder_filter: Option<&str>,
    now: i64,
) -> Result<SignalsReport, String> {
    let days = days.clamp(1, 365);
    let since = now - i64::from(days) * 24 * 60 * 60 * 1000;

    // Exclude kept-local series (must run before locking store.connection()).
    let kept: HashSet<String> = crate::query::KeptLocal::read(store)
        .map(|k| k.sessions().iter().map(|id| id.uuid().to_string()).collect())
        .unwrap_or_default();

    let conn = store
        .connection()
        .map_err(|_| "Meeting store unavailable.".to_string())?;

    let mut folder_meetings: Option<HashSet<String>> = None;
    if let Some(f) = folder_filter.map(str::trim).filter(|s| !s.is_empty()) {
        if let Ok(mut st) = conn.prepare(
            "SELECT mf.session_id
             FROM meeting_folder_members mf
             JOIN meeting_folders f ON f.folder_id = mf.folder_id
             WHERE lower(f.name) = lower(?1) OR f.folder_id = ?1",
        ) {
            if let Ok(rows) = st.query_map([f], |r| r.get::<_, String>(0)) {
                folder_meetings = Some(rows.flatten().collect());
            }
        }
    }

    let mut stmt = conn
        .prepare(
            "SELECT m.id,
                    COALESCE(NULLIF(trim(m.title), ''), 'Untitled meeting'),
                    COALESCE(m.started_at_utc_ms, m.created_at_utc_ms),
                    (SELECT a.content_json FROM meeting_artifact_revisions a
                     WHERE a.session_id = m.id AND a.state = 'current'
                     ORDER BY a.generated_at_utc_ms DESC LIMIT 1)
             FROM meeting_sessions m
             WHERE m.phase = 'review_ready'
               AND COALESCE(m.started_at_utc_ms, m.created_at_utc_ms) >= ?1
             ORDER BY COALESCE(m.started_at_utc_ms, m.created_at_utc_ms) DESC
             LIMIT 120",
        )
        .map_err(|e| e.to_string())?;

    let mut entries: Vec<SignalQuote> = Vec::new();
    let mut meetings_seen = HashSet::new();
    let rows = stmt
        .query_map([since], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, i64>(2)?,
                r.get::<_, Option<String>>(3)?,
            ))
        })
        .map_err(|e| e.to_string())?;

    for (mid, title, at_ms, content_json) in rows.flatten() {
        if kept.contains(&mid) {
            continue;
        }
        if let Some(ref allowed) = folder_meetings {
            if !allowed.contains(&mid) {
                continue;
            }
        }
        meetings_seen.insert(mid.clone());
        let Some(json) = content_json else {
            continue;
        };
        let Ok(artifacts) = serde_json::from_str::<crate::meeting::types::GeneratedMeetingArtifacts>(&json) else {
            continue;
        };
        let link = format!("sona://meeting/{mid}");
        let mut push = |kind: &str, text: &str| {
            let clean = text.trim();
            if clean.len() >= 16 {
                entries.push(SignalQuote {
                    meeting_id: mid.clone(),
                    meeting_title: title.clone(),
                    quote: clean.chars().take(240).collect(),
                    kind: kind.to_string(),
                    at_ms,
                    link: link.clone(),
                });
            }
        };
        for d in &artifacts.decisions {
            push("decision", &d.text);
        }
        for r in &artifacts.risks {
            push("risk", &r.text);
        }
        for q in &artifacts.key_questions {
            push("question", &q.text);
        }
        for a in &artifacts.action_items {
            push("action_item", &a.text.text);
        }
    }

    // Build inverted index of tokens -> entry indices.
    let entry_tokens: Vec<HashSet<String>> = entries.iter().map(|e| tokens_of(&e.quote)).collect();
    let mut token_freq: HashMap<String, Vec<usize>> = HashMap::new();
    for (idx, toks) in entry_tokens.iter().enumerate() {
        for tok in toks {
            token_freq.entry(tok.clone()).or_default().push(idx);
        }
    }

    // Rank tokens that recur across >=2 entries (preferring distinct meetings).
    let mut ranked: Vec<(String, Vec<usize>, usize)> = token_freq
        .into_iter()
        .filter(|(_, idxs)| idxs.len() >= 2)
        .map(|(tok, idxs)| {
            let dm: HashSet<&str> = idxs
                .iter()
                .map(|&i| entries[i].meeting_id.as_str())
                .collect();
            (tok, idxs, dm.len())
        })
        .collect();
    ranked.sort_by(|a, b| b.2.cmp(&a.2).then_with(|| b.1.len().cmp(&a.1.len())));

    let mut used = HashSet::new();
    let mut clusters = Vec::new();
    for (seed_tok, idxs, _) in ranked {
        let fresh: Vec<usize> = idxs.into_iter().filter(|i| !used.contains(i)).collect();
        if fresh.len() < 2 {
            continue;
        }
        // Collect top co-occurring keywords for a readable topic label.
        let mut co: HashMap<String, usize> = HashMap::new();
        for &i in &fresh {
            for t in &entry_tokens[i] {
                *co.entry(t.clone()).or_default() += 1;
            }
        }
        let mut kws: Vec<(String, usize)> = co.into_iter().collect();
        kws.sort_by(|a, b| b.1.cmp(&a.1));
        let top_kws: Vec<String> = kws.into_iter().take(4).map(|(k, _)| k).collect();
        let topic = if top_kws.len() >= 2 {
            format!("{} / {}", capitalize(&top_kws[0]), capitalize(&top_kws[1]))
        } else {
            capitalize(&seed_tok)
        };
        let distinct_meetings = u32::try_from(
            fresh
                .iter()
                .map(|&i| entries[i].meeting_id.as_str())
                .collect::<HashSet<_>>()
                .len(),
        )
        .unwrap_or(u32::MAX);
        let quotes: Vec<SignalQuote> = fresh.iter().take(6).map(|&i| entries[i].clone()).collect();
        for i in &fresh {
            used.insert(*i);
        }
        clusters.push(SignalCluster {
            id: format!("sig-{seed_tok}"),
            topic,
            occurrences: u32::try_from(fresh.len()).unwrap_or(u32::MAX),
            distinct_meetings,
            keywords: top_kws,
            quotes,
        });
        if clusters.len() >= 12 {
            break;
        }
    }

    Ok(SignalsReport {
        days,
        meetings_scanned: u32::try_from(meetings_seen.len()).unwrap_or(u32::MAX),
        clusters,
    })
}

fn capitalize(s: &str) -> String {
    let mut c = s.chars();
    match c.next() {
        None => String::new(),
        Some(f) => f.to_uppercase().collect::<String>() + c.as_str(),
    }
}

pub(crate) fn list_types(conn: &Connection) -> Result<Vec<ObjectType>, String> {
    let mut stmt = conn
        .prepare(
            "SELECT t.id, t.name, t.icon, t.fields_json, t.folder_id, t.updated_at_ms,
                    (SELECT COUNT(*) FROM planning_object_records r WHERE r.type_id = t.id)
             FROM planning_object_types t
             ORDER BY t.name ASC",
        )
        .map_err(|e| e.to_string())?;
    let rows = stmt
        .query_map([], |r| {
            let fields_json: String = r.get(3)?;
            let fields: Vec<ObjectFieldDef> =
                serde_json::from_str(&fields_json).unwrap_or_default();
            Ok(ObjectType {
                id: r.get(0)?,
                name: r.get(1)?,
                icon: r.get(2)?,
                fields,
                folder_id: r.get(4)?,
                updated_at_ms: r.get(5)?,
                record_count: u32::try_from(r.get::<_, i64>(6)?.max(0)).unwrap_or(u32::MAX),
            })
        })
        .map_err(|e| e.to_string())?
        .collect::<rusqlite::Result<Vec<_>>>()
        .map_err(|e| e.to_string())?;
    Ok(rows)
}

pub(crate) fn save_type(
    conn: &Connection,
    id: Option<&str>,
    name: &str,
    icon: Option<&str>,
    fields: &[ObjectFieldDef],
    folder_id: Option<&str>,
    now: i64,
) -> Result<ObjectType, String> {
    let clean_name = name.trim();
    if clean_name.is_empty() {
        return Err("Object type name cannot be empty.".into());
    }
    if fields.is_empty() {
        return Err("Define at least one field.".into());
    }
    let tid = id
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| Uuid::new_v4().to_string());
    let icon = icon
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("tablecells");
    let fields_json = serde_json::to_string(fields).map_err(|e| e.to_string())?;
    conn.execute(
        "INSERT INTO planning_object_types (id, name, icon, fields_json, folder_id, created_at_ms, updated_at_ms)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?6)
         ON CONFLICT(id) DO UPDATE SET
           name = excluded.name,
           icon = excluded.icon,
           fields_json = excluded.fields_json,
           folder_id = excluded.folder_id,
           updated_at_ms = excluded.updated_at_ms",
        params![tid, clean_name, icon, fields_json, folder_id, now],
    )
    .map_err(|e| e.to_string())?;
    let count: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM planning_object_records WHERE type_id = ?1",
            [&tid],
            |r| r.get(0),
        )
        .unwrap_or(0);
    Ok(ObjectType {
        id: tid,
        name: clean_name.to_string(),
        icon: icon.to_string(),
        fields: fields.to_vec(),
        folder_id: folder_id.map(str::to_owned),
        record_count: u32::try_from(count.max(0)).unwrap_or(u32::MAX),
        updated_at_ms: now,
    })
}

pub(crate) fn list_records(conn: &Connection, type_id: &str) -> Result<Vec<ObjectRecord>, String> {
    let mut stmt = conn
        .prepare(
            "SELECT id, type_id, title, person_id, project_id, values_json, provenance_json, updated_at_ms
             FROM planning_object_records
             WHERE type_id = ?1
             ORDER BY updated_at_ms DESC",
        )
        .map_err(|e| e.to_string())?;
    let rows = stmt
        .query_map([type_id], |r| {
            let v_json: String = r.get(5)?;
            let p_json: String = r.get(6)?;
            Ok(ObjectRecord {
                id: r.get(0)?,
                type_id: r.get(1)?,
                title: r.get(2)?,
                person_id: r.get(3)?,
                project_id: r.get(4)?,
                values: serde_json::from_str(&v_json).unwrap_or_default(),
                provenance: serde_json::from_str(&p_json).unwrap_or_default(),
                updated_at_ms: r.get(7)?,
            })
        })
        .map_err(|e| e.to_string())?
        .collect::<rusqlite::Result<Vec<_>>>()
        .map_err(|e| e.to_string())?;
    Ok(rows)
}

pub(crate) fn save_record(
    conn: &Connection,
    id: Option<&str>,
    type_id: &str,
    title: &str,
    person_id: Option<&str>,
    project_id: Option<&str>,
    values: &BTreeMap<String, String>,
    provenance: &BTreeMap<String, CellProvenance>,
    now: i64,
) -> Result<ObjectRecord, String> {
    let clean = title.trim();
    if clean.is_empty() {
        return Err("Record title cannot be empty.".into());
    }
    let rid = id
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| Uuid::new_v4().to_string());
    let v_json = serde_json::to_string(values).map_err(|e| e.to_string())?;
    let p_json = serde_json::to_string(provenance).map_err(|e| e.to_string())?;
    conn.execute(
        "INSERT INTO planning_object_records (id, type_id, title, person_id, project_id, values_json, provenance_json, updated_at_ms)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
         ON CONFLICT(id) DO UPDATE SET
           title = excluded.title,
           person_id = excluded.person_id,
           project_id = excluded.project_id,
           values_json = excluded.values_json,
           provenance_json = excluded.provenance_json,
           updated_at_ms = excluded.updated_at_ms",
        params![rid, type_id, clean, person_id, project_id, v_json, p_json, now],
    )
    .map_err(|e| e.to_string())?;
    Ok(ObjectRecord {
        id: rid,
        type_id: type_id.to_string(),
        title: clean.to_string(),
        person_id: person_id.map(str::to_owned),
        project_id: project_id.map(str::to_owned),
        values: values.clone(),
        provenance: provenance.clone(),
        updated_at_ms: now,
    })
}

#[tauri::command]
#[specta::specta]
pub async fn work_signals(
    app: AppHandle,
    days: Option<u32>,
    folder: Option<String>,
) -> Result<SignalsReport, String> {
    let store = app
        .state::<Arc<MeetingSessionManager>>()
        .store()
        .await
        .map_err(|_| "Meeting store unavailable.".to_string())?;
    let now = now_ms();
    let d = days.unwrap_or(30);
    tauri::async_runtime::spawn_blocking(move || {
        compute_signals_in(&store, d, folder.as_deref(), now)
    })
    .await
    .map_err(|_| "Signals computation interrupted.".to_string())?
}

#[tauri::command]
#[specta::specta]
pub async fn work_schema_list(app: AppHandle) -> Result<Vec<ObjectType>, String> {
    let history = Arc::clone(&app.state::<Arc<HistoryManager>>());
    tauri::async_runtime::spawn_blocking(move || {
        history
            .with_connection(|conn| list_types(conn).map_err(anyhow::Error::msg))
            .map_err(|e| e.to_string())
    })
    .await
    .map_err(|_| "Could not list object types.".to_string())?
}

#[tauri::command]
#[specta::specta]
pub async fn work_schema_save(
    app: AppHandle,
    id: Option<String>,
    name: String,
    icon: Option<String>,
    fields: Vec<ObjectFieldDef>,
    folder_id: Option<String>,
) -> Result<ObjectType, String> {
    let history = Arc::clone(&app.state::<Arc<HistoryManager>>());
    let now = now_ms();
    tauri::async_runtime::spawn_blocking(move || {
        history
            .with_connection(|conn| {
                save_type(
                    conn,
                    id.as_deref(),
                    &name,
                    icon.as_deref(),
                    &fields,
                    folder_id.as_deref(),
                    now,
                )
                .map_err(anyhow::Error::msg)
            })
            .map_err(|e| e.to_string())
    })
    .await
    .map_err(|_| "Could not save object type.".to_string())?
}

#[tauri::command]
#[specta::specta]
pub async fn work_schema_delete(app: AppHandle, id: String) -> Result<bool, String> {
    let history = Arc::clone(&app.state::<Arc<HistoryManager>>());
    tauri::async_runtime::spawn_blocking(move || {
        history
            .with_connection(|conn| {
                let n = conn.execute("DELETE FROM planning_object_types WHERE id = ?1", [&id])?;
                Ok(n > 0)
            })
            .map_err(|e| e.to_string())
    })
    .await
    .map_err(|_| "Could not delete object type.".to_string())?
}

#[tauri::command]
#[specta::specta]
pub async fn work_schema_records(
    app: AppHandle,
    type_id: String,
) -> Result<Vec<ObjectRecord>, String> {
    let history = Arc::clone(&app.state::<Arc<HistoryManager>>());
    tauri::async_runtime::spawn_blocking(move || {
        history
            .with_connection(|conn| list_records(conn, &type_id).map_err(anyhow::Error::msg))
            .map_err(|e| e.to_string())
    })
    .await
    .map_err(|_| "Could not list object records.".to_string())?
}

#[tauri::command]
#[specta::specta]
pub async fn work_schema_record_save(
    app: AppHandle,
    id: Option<String>,
    type_id: String,
    title: String,
    person_id: Option<String>,
    project_id: Option<String>,
    values: BTreeMap<String, String>,
    provenance: Option<BTreeMap<String, CellProvenance>>,
) -> Result<ObjectRecord, String> {
    let history = Arc::clone(&app.state::<Arc<HistoryManager>>());
    let now = now_ms();
    let prov = provenance.unwrap_or_default();
    tauri::async_runtime::spawn_blocking(move || {
        history
            .with_connection(|conn| {
                save_record(
                    conn,
                    id.as_deref(),
                    &type_id,
                    &title,
                    person_id.as_deref(),
                    project_id.as_deref(),
                    &values,
                    &prov,
                    now,
                )
                .map_err(anyhow::Error::msg)
            })
            .map_err(|e| e.to_string())
    })
    .await
    .map_err(|_| "Could not save object record.".to_string())?
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn object_schema_and_record_roundtrip() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(OBJECT_SCHEMAS_MIGRATION).unwrap();
        let fields = vec![
            ObjectFieldDef {
                key: "stage".into(),
                label: "Stage".into(),
                kind: "select".into(),
            },
            ObjectFieldDef {
                key: "check_size".into(),
                label: "Check size".into(),
                kind: "text".into(),
            },
        ];
        let ty = save_type(&conn, None, "Investor", None, &fields, None, 100).unwrap();
        let mut vals = BTreeMap::new();
        vals.insert("stage".into(), "Partner meeting".into());
        vals.insert("check_size".into(), "$1M".into());
        let rec = save_record(
            &conn,
            None,
            &ty.id,
            "Conviction",
            None,
            None,
            &vals,
            &BTreeMap::new(),
            101,
        )
        .unwrap();
        assert_eq!(
            rec.values.get("check_size").map(String::as_str),
            Some("$1M")
        );
        assert_eq!(list_records(&conn, &ty.id).unwrap().len(), 1);
    }
}
