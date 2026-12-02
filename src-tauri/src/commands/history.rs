use crate::actions::process_transcription_output;
use crate::analytics::DashboardTrendRequest;
use crate::managers::{
    history::{
        HistoryEntry, HistoryManager, HistoryPage, HistorySourceKind, HistoryStats,
        HistoryStorageStatus, HistoryTrendProjection, HistoryUsageStats, KeptDictations,
        NewRunReceipt, PaginatedHistory,
    },
    transcription::{BatchDecode, SpeechEvidence, TranscriptionManager},
};
use base64::Engine;
use log::{error, info};
use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;
use std::sync::Arc;
use tauri::{AppHandle, Manager, State};

const HISTORY_AUDIO_CHUNK_BYTES: usize = 256 * 1024;
const HISTORY_AUDIO_CHUNK_BYTES_U64: u64 = 256 * 1024;

/// One bounded fragment of a history recording. The command identifies media
/// through a history row and never exposes a filesystem path to the webview.
/// The bytes travel as base64: a JSON array of numbers takes about 3.6
/// characters per byte, and every number is parsed on its own.
#[derive(serde::Serialize, specta::Type)]
pub struct HistoryAudioChunk {
    pub bytes: String,
    pub eof: bool,
}

fn read_history_audio_chunk_from_path(
    path: &Path,
    offset: u64,
) -> std::io::Result<HistoryAudioChunk> {
    let metadata = fs::symlink_metadata(path)?;
    if !metadata.file_type().is_file() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "history audio is not a regular file",
        ));
    }

    let file_len = metadata.len();
    if offset >= file_len {
        return Ok(HistoryAudioChunk {
            bytes: String::new(),
            eof: true,
        });
    }

    let bytes_to_read = usize::try_from((file_len - offset).min(HISTORY_AUDIO_CHUNK_BYTES_U64))
        .unwrap_or(HISTORY_AUDIO_CHUNK_BYTES);
    let mut file = File::open(path)?;
    file.seek(SeekFrom::Start(offset))?;
    let mut bytes = vec![0; bytes_to_read];
    let read = file.read(&mut bytes)?;
    if read == 0 {
        return Err(std::io::Error::new(
            std::io::ErrorKind::UnexpectedEof,
            "history audio ended before its metadata",
        ));
    }
    bytes.truncate(read);

    Ok(HistoryAudioChunk {
        eof: offset.saturating_add(u64::try_from(read).unwrap_or(u64::MAX)) >= file_len,
        bytes: base64::engine::general_purpose::STANDARD.encode(bytes),
    })
}

// The history pane's load failures deliberately carry no payload. A SQLite
// message can name file paths, schema, or a bound value, and the renderer has
// one translated "history could not be loaded" state for every cause; the
// cause itself belongs in the app log.
#[tauri::command]
#[specta::specta]
pub async fn get_history_entries(
    _app: AppHandle,
    history_manager: State<'_, Arc<HistoryManager>>,
    cursor: Option<i64>,
    limit: Option<usize>,
) -> Result<PaginatedHistory, ()> {
    page_shown(
        history_manager.get_history_entries(cursor, limit).await,
        "read history entries",
    )
}

#[tauri::command]
#[specta::specta]
pub async fn search_history_entries(
    _app: AppHandle,
    history_manager: State<'_, Arc<HistoryManager>>,
    query: String,
    cursor: Option<i64>,
    limit: Option<usize>,
) -> Result<PaginatedHistory, ()> {
    page_shown(
        history_manager
            .search_history_entries(&query, cursor, limit)
            .await,
        "search history entries",
    )
}

/// A page for the shell. A cursor whose dictation was deleted fails like a
/// read does: Library shows its paging error, and Try again pages on from the
/// last row it still lists.
fn page_shown(page: anyhow::Result<HistoryPage>, what: &str) -> Result<PaginatedHistory, ()> {
    match page {
        Ok(HistoryPage::Entries(page)) => Ok(page),
        Ok(HistoryPage::CursorGone) => {
            info!("Could not {what}: the cursor's dictation is gone");
            Err(())
        }
        Err(error) => {
            error!("Failed to {what}: {error:#}");
            Err(())
        }
    }
}

#[tauri::command]
#[specta::specta]
pub async fn get_kept_dictations(
    history_manager: State<'_, Arc<HistoryManager>>,
) -> Result<KeptDictations, ()> {
    history_manager
        .get_kept_dictations()
        .map_err(|error| error!("Failed to read kept dictations: {error:#}"))
}

#[tauri::command]
#[specta::specta]
pub async fn get_history_stats(
    _app: AppHandle,
    history_manager: State<'_, Arc<HistoryManager>>,
) -> Result<HistoryStats, ()> {
    history_manager
        .get_history_stats()
        .await
        .map_err(|error| error!("Failed to read history statistics: {error:#}"))
}

/// The Overview usage tiles: one content-free aggregate over retained
/// history. Fails with no payload for the same reason `get_history_stats`
/// does; the cause goes to the log.
#[tauri::command]
#[specta::specta]
pub async fn get_history_usage_stats(
    _app: AppHandle,
    history_manager: State<'_, Arc<HistoryManager>>,
) -> Result<HistoryUsageStats, ()> {
    history_manager
        .get_history_usage_stats()
        .await
        .map_err(|error| error!("Failed to read history usage statistics: {error:#}"))
}

/// Whether dictation history is encrypted at rest. Reads in-memory state, so it
/// answers while the database itself is locked or degraded.
#[tauri::command]
#[specta::specta]
pub fn history_storage_status(app: AppHandle) -> HistoryStorageStatus {
    app.state::<Arc<HistoryManager>>().storage_status()
}

#[tauri::command]
#[specta::specta]
pub async fn get_history_trend(
    _app: AppHandle,
    history_manager: State<'_, Arc<HistoryManager>>,
    request: DashboardTrendRequest,
) -> Result<HistoryTrendProjection, ()> {
    history_manager
        .get_history_trend(request)
        .await
        .map_err(|error| error!("Failed to read history trend: {error:#}"))
}

#[tauri::command]
#[specta::specta]
pub async fn get_history_run_receipts(
    _app: AppHandle,
    history_manager: State<'_, Arc<HistoryManager>>,
    history_id: i64,
) -> Result<Vec<crate::managers::history::HistoryRunReceipt>, String> {
    history_manager
        .get_run_receipts(history_id)
        .await
        .map_err(|error| error.to_string())
}

#[tauri::command]
#[specta::specta]
pub async fn toggle_history_entry_saved(
    _app: AppHandle,
    history_manager: State<'_, Arc<HistoryManager>>,
    id: i64,
) -> Result<(), String> {
    history_manager
        .toggle_saved_status(id)
        .await
        .map_err(|e| e.to_string())
}

/// Read a fixed-size media fragment for an existing history row. A caller
/// cannot choose a path, traversal component, or unbounded byte count.
#[tauri::command]
#[specta::specta]
pub async fn read_history_audio_chunk(
    history_manager: State<'_, Arc<HistoryManager>>,
    history_id: i64,
    offset: u64,
) -> Result<HistoryAudioChunk, ()> {
    let entry = history_manager
        .get_entry_by_id(history_id)
        .await
        .map_err(|_| ())?
        .ok_or(())?;
    let path = history_manager
        .get_audio_file_path(&entry.file_name)
        .ok_or(())?;

    tauri::async_runtime::spawn_blocking(move || read_history_audio_chunk_from_path(&path, offset))
        .await
        .map_err(|_| ())?
        .map_err(|_| ())
}

#[tauri::command]
#[specta::specta]
pub async fn delete_history_entry(
    _app: AppHandle,
    history_manager: State<'_, Arc<HistoryManager>>,
    id: i64,
) -> Result<(), String> {
    history_manager
        .delete_entry(id)
        .await
        .map_err(|e| e.to_string())
}

/// Saved history at zero keeps no new rows, so a replay has nowhere to go.
const HISTORY_OFF: &str = "Saved history is off, so the new version has nowhere to go. Set Dictations to keep above 0 in Privacy settings.";

/// Runs a stored recording through an already-frozen plan and saves the result
/// as a new history row linked back to `source`.
///
/// Retry and audio reprocess differ only in which plan they freeze. Neither
/// ever delivers the text to whatever app happens to be focused.
async fn replay_stored_recording(
    app: &AppHandle,
    history_manager: &Arc<HistoryManager>,
    transcription_manager: &Arc<TranscriptionManager>,
    source: HistoryEntry,
    run: crate::modes::RunPlan,
) -> Result<(), String> {
    if crate::settings::get_settings(app).history_limit == 0 {
        return Err(HISTORY_OFF.to_string());
    }
    let audio_path = history_manager
        .get_audio_file_path(&source.file_name)
        .ok_or_else(|| format!("History entry {} has no stored recording", source.id))?;
    let samples = crate::audio_toolkit::read_wav_samples(&audio_path)
        .map_err(|e| format!("Failed to load audio: {}", e))?;
    if samples.is_empty() {
        return Err("Recording has no audio samples".to_string());
    }
    let duration_ms = u64::try_from(samples.len())
        .ok()
        .and_then(|count| count.checked_mul(1_000))
        .map(|count| count / u64::from(crate::audio_toolkit::constants::WHISPER_SAMPLE_RATE));

    transcription_manager.initiate_model_load(run.asr());
    let manager = Arc::clone(transcription_manager);
    let asr = run.asr().clone();
    let decode = tauri::async_runtime::spawn_blocking(move || {
        manager.transcribe_with_evidence(&asr, &samples, SpeechEvidence::Detected)
    })
    .await
    .map_err(|error| format!("Transcription task panicked: {error}"))?
    .map_err(|error| error.to_string())?;
    let transcription = replay_transcript(&decode)?.to_owned();
    save_reprocess_result(
        app,
        history_manager,
        source.id,
        transcription,
        run,
        ReprocessMedia::Recording {
            file_name: source.file_name,
            duration_ms,
            realtime_factor: decode.realtime_factor,
        },
    )
    .await
}

enum ReprocessMedia {
    Recording {
        file_name: String,
        duration_ms: Option<u64>,
        realtime_factor: Option<f32>,
    },
    Transcript,
}

async fn save_reprocess_result(
    app: &AppHandle,
    history_manager: &HistoryManager,
    parent_id: i64,
    transcription: String,
    run: crate::modes::RunPlan,
    media: ReprocessMedia,
) -> Result<(), String> {
    let processed = process_transcription_output(app, &transcription, &run).await;
    if matches!(&media, ReprocessMedia::Transcript) {
        use crate::modes::RewriteOutcome;

        match processed.rewrite {
            RewriteOutcome::Applied => {}
            RewriteOutcome::NoCredential => {
                return Err("Add the cleanup provider’s key in Settings.".into());
            }
            RewriteOutcome::TooLong => {
                return Err("The transcript is too long for this cleanup mode.".into());
            }
            RewriteOutcome::Failed => {
                return Err("Cleanup failed. Try again or choose another mode.".into());
            }
            RewriteOutcome::NotRequested | RewriteOutcome::Unavailable => {
                return Err("Choose a mode with cleanup available.".into());
            }
        }
    }
    let (file_name, duration_ms, source_kind, receipt) = match media {
        ReprocessMedia::Recording {
            file_name,
            duration_ms,
            realtime_factor,
        } => (
            file_name,
            duration_ms,
            Some(HistorySourceKind::Microphone),
            run.mode_receipt().with_realtime_factor(realtime_factor),
        ),
        ReprocessMedia::Transcript => (
            String::new(),
            None,
            None,
            run.mode_receipt_with_engine(None, false),
        ),
    };
    let word_count = u64::try_from(processed.final_text.split_whitespace().count()).ok();
    let saved = history_manager
        .save_derived_entry_with_receipt(
            parent_id,
            file_name,
            transcription,
            run.post_process_requested(),
            processed.post_processed_text,
            NewRunReceipt {
                run: receipt.with_rewrite(processed.rewrite),
                context: run.context().receipt().clone(),
                started_at_ms: run.run_started_at_ms,
                completed_at_ms: current_time_ms(),
                duration_ms,
                word_count,
                source_kind,
                has_audio: source_kind.is_some(),
                capture_status: None,
                application_identifier: None,
            },
        )
        .map_err(|error| error.to_string())?
        .ok_or_else(|| HISTORY_OFF.to_string())?;
    history_manager
        .append_delivery_attempt(
            saved.id,
            run.run_id,
            crate::delivery::DeliveryReceipt::not_dispatched(),
        )
        .map_err(|error| error.to_string())?;
    Ok(())
}

async fn history_entry_or_error(
    history_manager: &Arc<HistoryManager>,
    id: i64,
) -> Result<HistoryEntry, String> {
    history_manager
        .get_entry_by_id(id)
        .await
        .map_err(|e| e.to_string())?
        .ok_or_else(|| format!("History entry {} not found", id))
}

#[tauri::command]
#[specta::specta]
pub async fn retry_history_entry_transcription(
    app: AppHandle,
    history_manager: State<'_, Arc<HistoryManager>>,
    transcription_manager: State<'_, Arc<TranscriptionManager>>,
    id: i64,
) -> Result<(), String> {
    let entry = history_entry_or_error(&history_manager, id).await?;
    // Retries use a new frozen run but deliberately do not capture Sona's
    // history window as application context.
    let run = crate::modes::RunPlan::for_retry(
        &crate::settings::get_settings(&app),
        entry.post_process_requested,
    )
    .map_err(|error| error.to_string())?;
    replay_stored_recording(&app, &history_manager, &transcription_manager, entry, run).await
}

#[derive(Clone, Copy, Debug, serde::Deserialize, specta::Type)]
#[serde(rename_all = "snake_case")]
pub enum HistoryReprocessInput {
    Recording,
    Transcript,
}

/// Creates a child of an existing entry, from its recording or by
/// cleaning up its saved transcript without loading or running an ASR model.
#[tauri::command]
#[specta::specta]
pub async fn reprocess_history_entry(
    app: AppHandle,
    history_manager: State<'_, Arc<HistoryManager>>,
    transcription_manager: State<'_, Arc<TranscriptionManager>>,
    id: i64,
    mode_id: String,
    input: Option<HistoryReprocessInput>,
) -> Result<(), String> {
    let entry = history_entry_or_error(&history_manager, id).await?;
    let settings = crate::settings::get_settings(&app);
    let run = crate::modes::RunPlan::for_reprocess(&settings, &mode_id)
        .map_err(|error| error.to_string())?;
    match input.unwrap_or(HistoryReprocessInput::Recording) {
        HistoryReprocessInput::Recording => {
            replay_stored_recording(&app, &history_manager, &transcription_manager, entry, run)
                .await
        }
        HistoryReprocessInput::Transcript => {
            if settings.history_limit == 0 {
                return Err(HISTORY_OFF.into());
            }
            if entry.transcription_text.trim().is_empty() {
                return Err("This entry has no saved transcript.".into());
            }
            if !run.post_process_requested() {
                return Err("Choose a mode with cleanup available.".into());
            }
            save_reprocess_result(
                &app,
                &history_manager,
                entry.id,
                entry.transcription_text,
                run,
                ReprocessMedia::Transcript,
            )
            .await
        }
    }
}

fn current_time_ms() -> u64 {
    u64::try_from(chrono::Utc::now().timestamp_millis()).unwrap_or(0)
}

#[tauri::command]
#[specta::specta]
pub async fn update_history_limit(
    app: AppHandle,
    history_manager: State<'_, Arc<HistoryManager>>,
    limit: usize,
) -> Result<(), String> {
    crate::settings::update_settings(&app, |settings| {
        settings.history_limit = limit;
    })?;
    crate::settings::release_history_cleanup(&app)?;

    history_manager
        .cleanup_old_entries()
        .map_err(|e| e.to_string())?;

    Ok(())
}

#[tauri::command]
#[specta::specta]
pub async fn update_recording_retention_period(
    app: AppHandle,
    history_manager: State<'_, Arc<HistoryManager>>,
    period: String,
) -> Result<(), String> {
    use crate::settings::RecordingRetentionPeriod;

    /* Parse through serde rather than a second hand-written table: the enum's
     * own aliases already accept both the bindings spelling the UI sends and
     * the older digit-attached one, and a table here would drift from them. */
    let retention_period: RecordingRetentionPeriod =
        serde_json::from_value(serde_json::Value::String(period.clone()))
            .map_err(|_| format!("Invalid retention period: {}", period))?;

    crate::settings::update_settings(&app, |settings| {
        settings.recording_retention_period = retention_period;
    })?;
    crate::settings::release_history_cleanup(&app)?;

    history_manager
        .cleanup_old_entries()
        .map_err(|e| e.to_string())?;

    Ok(())
}

/// The text a replay saves. Only a decode the model wrote nothing for has no
/// speech; text that cleanup (filler removal, spoken edits) emptied is saved
/// empty, as dictation saves it.
fn replay_transcript(decode: &BatchDecode) -> Result<&str, String> {
    if decode.model_produced_text {
        Ok(&decode.text)
    } else {
        Err("Recording contains no speech".to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_replay_that_cleanup_emptied_is_saved_rather_than_called_silent() {
        let emptied = BatchDecode {
            text: String::new(),
            realtime_factor: None,
            model_produced_text: true,
            spoken_send: false,
        };
        assert_eq!(replay_transcript(&emptied), Ok(""));
        let silent = BatchDecode {
            model_produced_text: false,
            ..emptied
        };
        assert_eq!(
            replay_transcript(&silent),
            Err("Recording contains no speech".to_string())
        );
    }

    #[test]
    fn history_audio_reads_are_bounded_and_path_free() {
        let directory = tempfile::tempdir().expect("temporary directory");
        let path = directory.path().join("recording.wav");
        let payload = vec![0xA5; HISTORY_AUDIO_CHUNK_BYTES + 17];
        fs::write(&path, &payload).expect("recording fixture");

        let decode = |chunk: &HistoryAudioChunk| {
            base64::engine::general_purpose::STANDARD
                .decode(&chunk.bytes)
                .expect("base64 bytes")
        };
        let first = read_history_audio_chunk_from_path(&path, 0).expect("first chunk");
        assert_eq!(decode(&first).len(), HISTORY_AUDIO_CHUNK_BYTES);
        assert!(!first.eof);

        let last = read_history_audio_chunk_from_path(
            &path,
            u64::try_from(HISTORY_AUDIO_CHUNK_BYTES).expect("chunk offset"),
        )
        .expect("last chunk");
        assert_eq!(decode(&last), vec![0xA5; 17]);
        assert!(last.eof);

        let end = read_history_audio_chunk_from_path(
            &path,
            u64::try_from(payload.len()).expect("fixture length"),
        )
        .expect("end marker");
        assert!(end.bytes.is_empty());
        assert!(end.eof);

        let serialized = serde_json::to_string(&first).expect("chunk serialization");
        assert!(!serialized.contains(path.to_string_lossy().as_ref()));
        assert!(
            serialized.len() <= HISTORY_AUDIO_CHUNK_BYTES.div_ceil(3) * 4 + 32,
            "a {HISTORY_AUDIO_CHUNK_BYTES} byte chunk took {} bytes of JSON",
            serialized.len()
        );
    }

    #[cfg(unix)]
    #[test]
    fn history_audio_rejects_symlinks() {
        use std::os::unix::fs::symlink;

        let directory = tempfile::tempdir().expect("temporary directory");
        let target = directory.path().join("recording.wav");
        let link = directory.path().join("recording-link.wav");
        fs::write(&target, [0xA5]).expect("recording fixture");
        symlink(&target, &link).expect("fixture symlink");

        assert!(read_history_audio_chunk_from_path(&link, 0).is_err());
    }
}
