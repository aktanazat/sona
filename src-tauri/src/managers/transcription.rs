use crate::audio_toolkit::lang_id::restrict_detected_language;
use crate::audio_toolkit::ort_session::{
    capability_label as ort_capability_label, configure_transcribe_provider,
    report_transcribe_session, OrtProvider, DEFAULT_ASR_PROVIDER,
};
use crate::audio_toolkit::{
    apply_british_spelling, apply_emoji_replacements, apply_literal_punctuation,
    apply_prompted_vocabulary_entries, apply_spoken_edits, apply_text_replacements,
    apply_vocabulary_entries, detect_output_language, normalize_transcription_output,
    remove_filler_words, OutputLanguageEvidence,
};
use crate::managers::audio::AudioRecordingManager;
use crate::managers::model::{EngineType, ModelManager};
use crate::modes::{elapsed_ms, AsrPlan, CaptureClock, CaptureTimingReceipt};
#[cfg(feature = "cloud-realtime")]
use crate::modes::{CloudRunPlan, CloudSttProvider};
use crate::settings::{
    get_settings, vocabulary_initial_prompt, ModelUnloadTimeout, OrtAcceleratorSetting,
    TranscribeAcceleratorSetting, VocabularyEntry, VocabularyPrompt,
};
use crate::snippets::apply_snippets;
use anyhow::Result;
use log::{debug, error, info, warn};
use serde::{Deserialize, Serialize};
use specta::Type;
use std::cell::Cell;
use std::ops::Range;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicU8, Ordering};
use std::sync::{mpsc, Arc, Condvar, Mutex, MutexGuard, OnceLock};
use std::thread;
use std::time::{Duration, Instant, SystemTime};
use tauri::{AppHandle, Emitter, Manager};
use tauri_specta::Event;
use transcribe_cpp::{
    Backend, Feature, Model, ModelOptions, RunExtension, RunOptions, Session, StreamOptions, Task,
    Transcript, WhisperRunOptions,
};
use transcribe_rs::{
    onnx::{
        canary::CanaryModel,
        cohere::CohereModel,
        gigaam::GigaAMModel,
        moonshine::{MoonshineModel, MoonshineVariant, StreamingModel},
        parakeet::{ParakeetModel, ParakeetParams, TimestampGranularity},
        sense_voice::{SenseVoiceModel, SenseVoiceParams},
        Quantization,
    },
    SpeechModel, TranscribeOptions,
};
#[cfg(feature = "cloud-realtime")]
use zeroize::Zeroizing;

mod audio_chunks;
mod chunked_preview;
mod diagnosis;
use audio_chunks::transcribe_windows;
#[cfg(feature = "cloud-realtime")]
use chunked_preview::append_preview_segment;
use chunked_preview::{ChunkedTranscript, SEGMENT_GAP};
use diagnosis::{seconds, FilterOutcome, NativeRuns, SAMPLING_SEED};
pub use diagnosis::{DecodeDiagnosis, DecodeSwitches, TextFilter};

const STREAM_PERF_LOG_INTERVAL: Duration = Duration::from_secs(5);
const STREAM_FINALIZE_REPLY_TIMEOUT: Duration = Duration::from_secs(30);
const STREAM_PREVIEW_QUEUE_SAMPLES: usize = 2 * 16_000;
const STREAM_PREVIEW_FRAME_SAMPLES: usize = 480;
const STREAM_PREVIEW_QUEUE_CAPACITY: usize =
    STREAM_PREVIEW_QUEUE_SAMPLES / STREAM_PREVIEW_FRAME_SAMPLES;
const STREAM_CONTROL_POLL_INTERVAL: Duration = Duration::from_millis(20);
const PAUSE_AFTER_SPEECH: Duration = Duration::from_millis(1_200);
const PAUSE_BEFORE_SPEECH: Duration = Duration::from_secs(8);
const PAUSE_LONGEST: Duration = Duration::from_secs(20);
#[cfg(feature = "cloud-realtime")]
const CLOUD_EVENT_POLL_INTERVAL: Duration = Duration::from_millis(20);
#[cfg(feature = "cloud-realtime")]
const CLOUD_FINALIZE_TIMEOUT: Duration = Duration::from_secs(8);

/// parakeet-unified defaults to 1040 ms chunks with 1040 ms lookahead, so a
/// spoken word reaches the screen about 1.5 s late. 560/560 halves that, and
/// on real dictations its final text matched a full-context decode as well
/// or better; the encoder then costs about 12% of real time on an M5 Pro.
fn live_stream_options(variant: &str) -> StreamOptions {
    if variant != "unified-en-0.6b" {
        return StreamOptions::default();
    }
    StreamOptions {
        family: Some(transcribe_cpp::StreamExtension::ParakeetBuffered(
            transcribe_cpp::ParakeetBufferedStreamOptions {
                left_ms: None,
                chunk_ms: Some(560),
                right_ms: Some(560),
            },
        )),
        ..StreamOptions::default()
    }
}

const ENGINE_PANIC_LOG_MESSAGE: &str = "Transcription engine panicked; the model has been unloaded";
const ENGINE_PANIC_EVENT_MESSAGE: &str = "Transcription engine failed and the model was unloaded";
const ENGINE_PANIC_ERROR_MESSAGE: &str =
    "Transcription engine failed; the model was unloaded and will reload on the next attempt";

#[derive(Clone, Debug, Serialize)]
pub struct ModelStateEvent {
    pub event_type: String,
    pub model_id: Option<String>,
    pub model_name: Option<String>,
    pub error: Option<String>,
}

fn engine_panic_model_state_event() -> ModelStateEvent {
    ModelStateEvent {
        event_type: "unloaded".to_string(),
        model_id: None,
        model_name: None,
        error: Some(ENGINE_PANIC_EVENT_MESSAGE.to_string()),
    }
}

/// Live transcription snapshot emitted to the overlay during a streaming run.
/// The append-only `committed` prefix and revisable `tentative` suffix
/// include their own spacing and are concatenated exactly as sent.
#[derive(Clone, Debug, Serialize, Deserialize, Type, tauri_specta::Event)]
pub struct StreamTextEvent {
    pub committed: String,
    pub tentative: String,
}

/// Phase of the streaming overlay card, emitted to drive its UI state.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, Type)]
#[serde(rename_all = "lowercase")]
pub enum StreamPhase {
    /// Receiving audio / live text (or waiting for the stream to begin). Rust
    /// does not emit this today; the frontend starts in this phase and Rust only
    /// emits transitions away from it.
    Listening,
    /// Finalizing or post-processing — show a spinner.
    Working,
}

/// Semantic kind of "working" phase, used to localize the spinner label.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, Type)]
#[serde(rename_all = "lowercase")]
pub enum StreamWorkKind {
    Transcribing,
    Polishing,
}

/// The source currently shown by the live overlay. Cloud failures switch to
/// local_fallback before any batch decoding begins; provider partials never
/// become delivery text.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, Type)]
#[serde(rename_all = "snake_case")]
pub enum StreamEngine {
    Local,
    Cloud,
    LocalFallback,
}

#[derive(Clone, Debug, Serialize, Deserialize, Type, tauri_specta::Event)]
pub struct StreamEngineEvent {
    pub engine: StreamEngine,
}

/// Emitted to switch the streaming overlay to a working spinner.
#[derive(Clone, Debug, Serialize, Deserialize, Type, tauri_specta::Event)]
pub struct StreamPhaseEvent {
    pub phase: StreamPhase,
    /// Present only when `phase` is `Working`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub kind: Option<StreamWorkKind>,
}

/// Audio is drained before finalization; cancellation can discard queued audio.
enum StreamCmd {
    Feed(PreviewPacket),
    Finalize(mpsc::Sender<Option<FinalizedStreamText>>),
    Cancel,
}

/// Lossless terminal controls use a separate lane from bounded preview audio.
enum StreamControl {
    Finalize(mpsc::Sender<Option<FinalizedStreamText>>),
    Cancel,
}

enum ChunkedPreviewOutcome {
    Finished(Option<mpsc::Sender<Option<FinalizedStreamText>>>),
    Panicked,
}

impl From<StreamControl> for StreamCmd {
    fn from(control: StreamControl) -> Self {
        match control {
            StreamControl::Finalize(reply) => Self::Finalize(reply),
            StreamControl::Cancel => Self::Cancel,
        }
    }
}

struct PreviewPacket {
    samples: Vec<f32>,
    recycle: mpsc::SyncSender<Vec<f32>>,
}

impl std::ops::Deref for PreviewPacket {
    type Target = [f32];

    fn deref(&self) -> &[f32] {
        &self.samples
    }
}

impl Drop for PreviewPacket {
    fn drop(&mut self) {
        let _ = self.recycle.try_send(std::mem::take(&mut self.samples));
    }
}

struct StreamRoute {
    audio_tx: mpsc::SyncSender<PreviewPacket>,
    recycle_tx: mpsc::SyncSender<Vec<f32>>,
    recycled: mpsc::Receiver<Vec<f32>>,
    control_tx: mpsc::Sender<StreamControl>,
    claim: Arc<WorkerClaim>,
}

struct StreamLanes {
    audio_rx: mpsc::Receiver<PreviewPacket>,
    control_rx: mpsc::Receiver<StreamControl>,
    pending_finalize: Option<mpsc::Sender<Option<FinalizedStreamText>>>,
    claim: Arc<WorkerClaim>,
}

/// Whether a local stream worker reached the engine before its dictation
/// ended. The worker queues behind any other engine owner, such as a long
/// import, and the first side to move the claim out of `QUEUED` decides: a
/// worker that got the engine answers finalize, and a worker that finalize
/// gave up on leaves without streaming.
struct WorkerClaim(AtomicU8);

impl WorkerClaim {
    const QUEUED: u8 = 0;
    const SERVING: u8 = 1;
    const ABANDONED: u8 = 2;

    fn new() -> Self {
        Self(AtomicU8::new(Self::QUEUED))
    }

    /// The worker holds the engine gate. False when finalize already sent the
    /// dictation to batch without it.
    fn serve(&self) -> bool {
        self.0
            .compare_exchange(
                Self::QUEUED,
                Self::SERVING,
                Ordering::AcqRel,
                Ordering::Acquire,
            )
            .is_ok()
    }

    /// Finalize stops waiting for a worker still queued. False once the worker
    /// holds the engine gate and will answer.
    fn abandon(&self) -> bool {
        self.0
            .compare_exchange(
                Self::QUEUED,
                Self::ABANDONED,
                Ordering::AcqRel,
                Ordering::Acquire,
            )
            .is_ok()
    }
}

impl StreamLanes {
    fn recv(&mut self) -> Result<StreamCmd, mpsc::RecvError> {
        loop {
            if let Some(cmd) = self.recv_within(STREAM_CONTROL_POLL_INTERVAL)? {
                return Ok(cmd);
            }
        }
    }

    /// [`Self::recv`], or `None` once `wait` passes with no command.
    fn recv_within(&mut self, wait: Duration) -> Result<Option<StreamCmd>, mpsc::RecvError> {
        let deadline = Instant::now() + wait;
        loop {
            if let Some(reply) = self.pending_finalize.take() {
                match self.audio_rx.try_recv() {
                    Ok(pcm) => {
                        self.pending_finalize = Some(reply);
                        return Ok(Some(StreamCmd::Feed(pcm)));
                    }
                    Err(mpsc::TryRecvError::Empty | mpsc::TryRecvError::Disconnected) => {
                        return Ok(Some(StreamCmd::Finalize(reply)));
                    }
                }
            }

            match self.control_rx.try_recv() {
                Ok(StreamControl::Cancel) => return Ok(Some(StreamCmd::Cancel)),
                Ok(StreamControl::Finalize(reply)) => {
                    self.pending_finalize = Some(reply);
                    continue;
                }
                Err(mpsc::TryRecvError::Disconnected) => {
                    return self.control_rx.recv().map(|control| Some(control.into()));
                }
                Err(mpsc::TryRecvError::Empty) => {}
            }

            let remaining = deadline.saturating_duration_since(Instant::now());
            match self
                .audio_rx
                .recv_timeout(remaining.min(STREAM_CONTROL_POLL_INTERVAL))
            {
                Ok(pcm) => return Ok(Some(StreamCmd::Feed(pcm))),
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    if Instant::now() >= deadline {
                        return Ok(None);
                    }
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    return self.control_rx.recv().map(|control| Some(control.into()));
                }
            }
        }
    }

    #[cfg(feature = "cloud-realtime")]
    /// Wait for one bounded audio/control command, or return None so a cloud
    /// worker can drive provider input and its required idle keepalive.
    fn poll(&mut self) -> Option<StreamCmd> {
        loop {
            if let Some(reply) = self.pending_finalize.take() {
                return match self.audio_rx.try_recv() {
                    Ok(pcm) => {
                        self.pending_finalize = Some(reply);
                        Some(StreamCmd::Feed(pcm))
                    }
                    Err(mpsc::TryRecvError::Empty | mpsc::TryRecvError::Disconnected) => {
                        Some(StreamCmd::Finalize(reply))
                    }
                };
            }

            match self.control_rx.try_recv() {
                Ok(StreamControl::Cancel) => return Some(StreamCmd::Cancel),
                Ok(StreamControl::Finalize(reply)) => {
                    self.pending_finalize = Some(reply);
                    continue;
                }
                Err(mpsc::TryRecvError::Disconnected) => return None,
                Err(mpsc::TryRecvError::Empty) => {}
            }

            match self.audio_rx.recv_timeout(STREAM_CONTROL_POLL_INTERVAL) {
                Ok(pcm) => return Some(StreamCmd::Feed(pcm)),
                Err(mpsc::RecvTimeoutError::Timeout) => return None,
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    return match self.control_rx.recv_timeout(STREAM_CONTROL_POLL_INTERVAL) {
                        Ok(StreamControl::Cancel) => Some(StreamCmd::Cancel),
                        Ok(StreamControl::Finalize(reply)) => Some(StreamCmd::Finalize(reply)),
                        Err(
                            mpsc::RecvTimeoutError::Timeout | mpsc::RecvTimeoutError::Disconnected,
                        ) => None,
                    };
                }
            }
        }
    }
}

struct FinalizedStreamText {
    text: String,
    output_language: OutputLanguageEvidence,
    /// The streaming model's supported languages, for text-based detection.
    supported_languages: Vec<String>,
}

/// Routes real-time audio frames to the active streaming worker. Shared between
/// the [`TranscriptionManager`] (opens/closes the route) and the audio recorder's
/// per-frame callback (feeds frames). The recorder holds an `Arc<StreamRouter>`
/// directly, so an unarmed frame costs only atomic loads — no Tauri state lookup
/// or mutex lock.
pub struct StreamRouter {
    route: Mutex<Option<StreamRoute>>,
    /// True while a worker exists, including a degraded preview awaiting its engine return.
    open: AtomicBool,
    /// Stops copies into preview as soon as its bounded lane fills.
    accepting_audio: AtomicBool,
    /// Makes finalization return batch fallback only after the worker returns its engine.
    preview_degraded: AtomicBool,
    /// Starts an ASR worker only after VAD forwards the first speech frame.
    /// Silence must not load a model or open a cloud connection.
    first_speech_start: Mutex<Option<Box<dyn FnOnce() + Send + 'static>>>,
    first_speech_armed: AtomicBool,
    /// Told of each speech frame while a recording should end at its first
    /// pause. See [`Self::finish_at_pause`].
    pause_watch: Mutex<Option<mpsc::SyncSender<()>>>,
    pause_watched: AtomicBool,
}

impl StreamRouter {
    fn new() -> Self {
        Self {
            route: Mutex::new(None),
            open: AtomicBool::new(false),
            accepting_audio: AtomicBool::new(false),
            preview_degraded: AtomicBool::new(false),
            first_speech_start: Mutex::new(None),
            first_speech_armed: AtomicBool::new(false),
            pause_watch: Mutex::new(None),
            pause_watched: AtomicBool::new(false),
        }
    }

    fn open(&self) -> StreamLanes {
        let (audio_tx, audio_rx) = mpsc::sync_channel(STREAM_PREVIEW_QUEUE_CAPACITY);
        // One decoder can hold a packet while the bounded lane holds the rest.
        let (recycle_tx, recycled) = mpsc::sync_channel(STREAM_PREVIEW_QUEUE_CAPACITY + 1);
        let (control_tx, control_rx) = mpsc::channel();
        let claim = Arc::new(WorkerClaim::new());
        *self
            .route
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(StreamRoute {
            audio_tx,
            recycle_tx,
            recycled,
            control_tx,
            claim: Arc::clone(&claim),
        });
        self.preview_degraded.store(false, Ordering::Release);
        self.accepting_audio.store(true, Ordering::Release);
        self.open.store(true, Ordering::Release);
        StreamLanes {
            audio_rx,
            control_rx,
            pending_finalize: None,
            claim,
        }
    }

    fn arm_on_first_speech(&self, start: impl FnOnce() + Send + 'static) {
        let mut pending = self
            .first_speech_start
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if pending.is_some() {
            warn!("replacing a stream start that was still waiting for speech");
        }
        *pending = Some(Box::new(start));
        self.first_speech_armed.store(true, Ordering::Release);
    }

    fn take(&self) -> Option<StreamRoute> {
        // Serializing with feed preserves the data-before-finalize ordering.
        self.accepting_audio.store(false, Ordering::Release);
        self.open.store(false, Ordering::Release);
        self.first_speech_armed.store(false, Ordering::Release);
        let route = self
            .route
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take();
        self.first_speech_start
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take();
        route
    }

    fn clear(&self) {
        self.accepting_audio.store(false, Ordering::Release);
        self.open.store(false, Ordering::Release);
        self.first_speech_armed.store(false, Ordering::Release);
        *self
            .route
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = None;
        self.first_speech_start
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take();
    }

    /// Ends the next recording when its speaker pauses: `finish` runs once no
    /// speech frame has come for [`PAUSE_AFTER_SPEECH`] after the first, when
    /// none has come for [`PAUSE_BEFORE_SPEECH`], or after [`PAUSE_LONGEST`].
    /// Speech frames are the ones voice detection forwards, so its hangover
    /// is part of the pause. A later watch, or [`Self::end_pause_watch`],
    /// drops this one without running it.
    pub fn finish_at_pause(&self, finish: impl FnOnce() + Send + 'static) {
        let (heard_tx, heard_rx) = mpsc::sync_channel(1);
        *self
            .pause_watch
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(heard_tx);
        self.pause_watched.store(true, Ordering::Release);
        thread::spawn(move || {
            let started = Instant::now();
            let mut wait = PAUSE_BEFORE_SPEECH;
            loop {
                match heard_rx.recv_timeout(wait) {
                    Ok(()) if started.elapsed() < PAUSE_LONGEST => wait = PAUSE_AFTER_SPEECH,
                    Ok(()) | Err(mpsc::RecvTimeoutError::Timeout) => break,
                    Err(mpsc::RecvTimeoutError::Disconnected) => return,
                }
            }
            finish();
        });
    }

    pub fn end_pause_watch(&self) {
        self.pause_watched.store(false, Ordering::Release);
        self.pause_watch
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take();
    }

    /// Live preview is best-effort. A full lane is terminal for preview, never for capture.
    pub fn feed(&self, frame: &[f32]) {
        if self.pause_watched.load(Ordering::Acquire) {
            if let Ok(mut watch) = self.pause_watch.try_lock() {
                if let Some(Err(mpsc::TrySendError::Disconnected(()))) =
                    watch.as_ref().map(|heard| heard.try_send(()))
                {
                    *watch = None;
                    self.pause_watched.store(false, Ordering::Release);
                }
            }
        }
        if self.first_speech_armed.load(Ordering::Acquire) {
            // Keep this lock across `start`: cancellation either clears this
            // one-shot before it can run, or takes the route it creates.
            let mut pending = self
                .first_speech_start
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if let Some(start) = pending.take() {
                self.first_speech_armed.store(false, Ordering::Release);
                start();
            }
        }

        if !self.accepting_audio.load(Ordering::Acquire) {
            return;
        }
        let route = self
            .route
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let Some(route) = route.as_ref() else {
            return;
        };
        for chunk in frame.chunks(STREAM_PREVIEW_FRAME_SAMPLES) {
            if !self.accepting_audio.load(Ordering::Acquire) {
                break;
            }
            let mut samples = route
                .recycled
                .try_recv()
                .unwrap_or_else(|_| Vec::with_capacity(STREAM_PREVIEW_FRAME_SAMPLES));
            samples.clear();
            samples.extend_from_slice(chunk);
            match route.audio_tx.try_send(PreviewPacket {
                samples,
                recycle: route.recycle_tx.clone(),
            }) {
                Ok(()) => {}
                Err(mpsc::TrySendError::Full(_)) => {
                    self.disable_preview("decoder backlog reached the two-second limit");
                    break;
                }
                Err(mpsc::TrySendError::Disconnected(_)) => {
                    self.disable_preview("preview worker stopped receiving audio");
                    break;
                }
            }
        }
    }

    pub fn is_open(&self) -> bool {
        self.open.load(Ordering::Acquire)
    }

    fn preview_degraded(&self) -> bool {
        self.preview_degraded.load(Ordering::Acquire)
    }

    fn disable_preview(&self, reason: &str) {
        if !self.preview_degraded.swap(true, Ordering::AcqRel) {
            warn!("Live preview disabled ({reason}); final transcription will use complete batch audio");
        }
        self.accepting_audio.store(false, Ordering::Release);
    }
}

#[cfg(feature = "cloud-realtime")]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CloudStreamFailure {
    Authentication,
    Quota,
    Network,
    Protocol,
    Disconnected,
    Backpressure,
    MissingFinal,
    /// The native credential store could not produce this provider's key on
    /// the worker: locked, unavailable, busy, or holding an unusable entry.
    KeyUnavailable,
}

#[cfg(feature = "cloud-realtime")]
impl From<crate::cloud_stt::CloudError> for CloudStreamFailure {
    fn from(error: crate::cloud_stt::CloudError) -> Self {
        match error {
            crate::cloud_stt::CloudError::Authentication => Self::Authentication,
            crate::cloud_stt::CloudError::Quota => Self::Quota,
            crate::cloud_stt::CloudError::Network => Self::Network,
            crate::cloud_stt::CloudError::Protocol
            | crate::cloud_stt::CloudError::AudioFrameTooLarge
            | crate::cloud_stt::CloudError::Finalized => Self::Protocol,
            crate::cloud_stt::CloudError::Disconnected => Self::Disconnected,
            crate::cloud_stt::CloudError::Backpressure => Self::Backpressure,
        }
    }
}

/// Key resolution happens on the cloud worker, so its failures share the one
/// terminal-state lattice the rest of the session uses.
#[cfg(feature = "cloud-realtime")]
impl From<crate::secrets::SttSecretVerificationError> for CloudStreamFailure {
    fn from(error: crate::secrets::SttSecretVerificationError) -> Self {
        use crate::secrets::SttSecretVerificationError as KeyError;
        match error {
            KeyError::NotConfigured | KeyError::Authentication => Self::Authentication,
            KeyError::Quota => Self::Quota,
            KeyError::Network => Self::Network,
            KeyError::Unavailable
            | KeyError::Locked
            | KeyError::Busy
            | KeyError::Backend
            | KeyError::Corrupt
            | KeyError::Invalid
            | KeyError::ConsentRequired
            | KeyError::Protocol => Self::KeyUnavailable,
        }
    }
}

/// Resolves this run's provider key. Called exactly once, on the cloud worker,
/// immediately before connect; the key is used and dropped there and never
/// cached by the manager.
#[cfg(feature = "cloud-realtime")]
pub type CloudKeySource = Box<dyn FnOnce() -> Result<Zeroizing<String>, CloudStreamFailure> + Send>;

/// A cloud final is usable only after the provider closed the finalized session
/// with at least one timestamped final segment. Every other terminal state is
/// deliberately routed through frozen local fallback or held history.
#[cfg(feature = "cloud-realtime")]
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CloudStreamFinalization {
    Final(String),
    Failed {
        failure: CloudStreamFailure,
        audio_sent: bool,
    },
}

#[cfg(feature = "cloud-realtime")]
trait CloudTransport: Send {
    fn send_audio(&mut self, samples: &[f32]) -> Result<(), CloudStreamFailure>;
    fn poll_event(
        &mut self,
        wait: Duration,
    ) -> Result<Option<crate::cloud_stt::CloudEvent>, CloudStreamFailure>;
    fn finalize(&mut self) -> Result<(), CloudStreamFailure>;
}

#[cfg(feature = "cloud-realtime")]
trait CloudTransportFactory: Send + Sync {
    fn connect(
        &self,
        plan: &CloudRunPlan,
        api_key: Zeroizing<String>,
    ) -> Result<Box<dyn CloudTransport>, CloudStreamFailure>;
}

#[cfg(feature = "cloud-realtime")]
struct DirectCloudTransport(crate::cloud_stt::CloudSession);

#[cfg(feature = "cloud-realtime")]
impl CloudTransport for DirectCloudTransport {
    fn send_audio(&mut self, samples: &[f32]) -> Result<(), CloudStreamFailure> {
        tauri::async_runtime::block_on(self.0.send_audio(samples)).map_err(Into::into)
    }

    fn poll_event(
        &mut self,
        wait: Duration,
    ) -> Result<Option<crate::cloud_stt::CloudEvent>, CloudStreamFailure> {
        match tauri::async_runtime::block_on(tokio::time::timeout(wait, self.0.next_event())) {
            Ok(result) => result.map(Some).map_err(Into::into),
            Err(_) => Ok(None),
        }
    }

    fn finalize(&mut self) -> Result<(), CloudStreamFailure> {
        tauri::async_runtime::block_on(self.0.finalize()).map_err(Into::into)
    }
}

#[cfg(feature = "cloud-realtime")]
struct DirectCloudTransportFactory;

#[cfg(feature = "cloud-realtime")]
impl CloudTransportFactory for DirectCloudTransportFactory {
    fn connect(
        &self,
        plan: &CloudRunPlan,
        api_key: Zeroizing<String>,
    ) -> Result<Box<dyn CloudTransport>, CloudStreamFailure> {
        if !plan.timestamps() {
            return Err(CloudStreamFailure::Protocol);
        }
        let provider = match plan.provider() {
            CloudSttProvider::DeepgramNova3 => crate::cloud_stt::CloudProvider::DeepgramNova3,
            CloudSttProvider::ElevenLabsScribeV2 => {
                crate::cloud_stt::CloudProvider::ElevenLabsScribeV2
            }
        };
        let config = crate::cloud_stt::CloudRunConfig::new(
            provider,
            plan.language().map(str::to_owned),
            plan.keyterms().to_vec(),
            false,
        );
        tauri::async_runtime::block_on(crate::cloud_stt::CloudSession::connect(config, api_key))
            .map(|session| Box::new(DirectCloudTransport(session)) as Box<dyn CloudTransport>)
            .map_err(Into::into)
    }
}

enum LoadedEngine {
    /// Whisper-family models (whisper, breeze-asr, custom .bin/.gguf) via
    /// transcribe-cpp. Holds the live `Session`, which keeps its `Model` alive
    /// internally, so repeated dictation reuses the session without reloading.
    TranscribeCpp(Session),
    Parakeet(ParakeetModel),
    Moonshine(MoonshineModel),
    MoonshineStreaming(StreamingModel),
    SenseVoice(SenseVoiceModel),
    GigaAM(GigaAMModel),
    Canary(CanaryModel),
    Cohere(CohereModel),
}

/// What a resident engine was built from. A run's frozen plan is served by the
/// resident engine only when it asks for exactly this build, so a changed
/// accelerator or GPU reloads on the next use of any kind.
#[derive(Clone, Debug, PartialEq, Eq)]
struct EngineBuild {
    model_id: String,
    transcribe_accelerator: TranscribeAcceleratorSetting,
    transcribe_gpu_device: Option<String>,
    ort_accelerator: OrtAcceleratorSetting,
}

impl EngineBuild {
    fn for_plan(plan: &AsrPlan) -> Self {
        Self {
            model_id: plan.model_id.clone(),
            transcribe_accelerator: plan.transcribe_accelerator,
            transcribe_gpu_device: plan.transcribe_gpu_device.clone(),
            ort_accelerator: plan.ort_accelerator,
        }
    }
}

/// The one native engine. A batch or stream owner takes it out while holding
/// the engine gate and puts it back before releasing the gate; while it is
/// out the slot keeps its build, so the model still reads as loaded.
enum EngineSlot {
    Empty,
    Resident(EngineBuild, LoadedEngine),
    Leased(EngineBuild),
}

impl EngineSlot {
    fn build(&self) -> Option<&EngineBuild> {
        match self {
            Self::Empty => None,
            Self::Resident(build, _) | Self::Leased(build) => Some(build),
        }
    }

    fn serves(&self, wanted: &EngineBuild) -> bool {
        matches!(self, Self::Resident(build, _) if build == wanted)
    }

    fn lease(&mut self, wanted: &EngineBuild) -> Option<LoadedEngine> {
        match std::mem::replace(self, Self::Empty) {
            Self::Resident(build, engine) if build == *wanted => {
                *self = Self::Leased(build);
                Some(engine)
            }
            unchanged => {
                *self = unchanged;
                None
            }
        }
    }

    fn put_back(&mut self, engine: LoadedEngine) {
        match std::mem::replace(self, Self::Empty) {
            Self::Leased(build) => *self = Self::Resident(build, engine),
            unchanged => {
                info!("The engine slot changed while its engine was out; dropping that engine");
                *self = unchanged;
            }
        }
    }
}

/// The engine's transition state: how many model loads are in flight and
/// whether an unload is running. One owner for both facts, so serialization
/// (loaders wait for loaders) and status reporting (the UI shows a spinner)
/// can never disagree.
struct EngineTransition {
    /// Nested load scopes. An outer scope may be opened by a queueing caller
    /// (see [`TranscriptionManager::try_start_loading`]) before the inner load
    /// boundary opens its own.
    load_depth: Mutex<u32>,
    load_idle: Condvar,
}

impl EngineTransition {
    fn new() -> Self {
        Self {
            load_depth: Mutex::new(0),
            load_idle: Condvar::new(),
        }
    }

    /// Open a load scope unconditionally. Used at the real load boundary, which
    /// may run inside a caller's scope.
    fn begin_load(self: &Arc<Self>) -> LoadingGuard {
        *lock_recover(&self.load_depth) += 1;
        LoadingGuard {
            transition: Arc::clone(self),
        }
    }

    /// Open a load scope only when no load is running, so a caller can refuse
    /// to queue a second one.
    fn try_begin_load(self: &Arc<Self>) -> Option<LoadingGuard> {
        let mut depth = lock_recover(&self.load_depth);
        if *depth > 0 {
            return None;
        }
        *depth = 1;
        drop(depth);
        Some(LoadingGuard {
            transition: Arc::clone(self),
        })
    }

    fn loads_in_flight(&self) -> bool {
        *lock_recover(&self.load_depth) > 0
    }

    /// Block until no load scope is open. Callers must not hold the engine
    /// lease gate, or a queued loader could never finish.
    fn wait_for_load_idle(&self) {
        let mut depth = lock_recover(&self.load_depth);
        while *depth > 0 {
            depth = self
                .load_idle
                .wait(depth)
                .unwrap_or_else(|poisoned| poisoned.into_inner());
        }
    }
}

/// RAII guard that closes one load scope and wakes waiters when the last scope
/// closes. Ensures the load state is always released, even on early returns or
/// panics.
pub struct LoadingGuard {
    transition: Arc<EngineTransition>,
}

impl Drop for LoadingGuard {
    fn drop(&mut self) {
        // Recover from a poisoned mutex instead of panicking, because a panic
        // inside Drop calls abort().
        let mut depth = match self.transition.load_depth.lock() {
            Ok(depth) => depth,
            Err(poisoned) => {
                warn!("Recovered poisoned load_depth mutex during LoadingGuard drop after an earlier panic this session");
                poisoned.into_inner()
            }
        };
        *depth = depth.saturating_sub(1);
        if *depth == 0 {
            self.transition.load_idle.notify_all();
        }
    }
}

type IdleWakeup = (Mutex<()>, Condvar);

fn finish_counted_activity(
    active: &AtomicU64,
    last_activity: &AtomicU64,
    idle_wakeup: &IdleWakeup,
) {
    let _wake = lock_recover(&idle_wakeup.0);
    last_activity.store(TranscriptionManager::now_ms(), Ordering::Relaxed);
    active.fetch_sub(1, Ordering::AcqRel);
    idle_wakeup.1.notify_all();
}

/// Keeps automatic model unloading suspended while a media import owns its
/// bounded decode/transcription lifecycle.
pub struct MediaImportActivityGuard {
    active_media_imports: Arc<AtomicU64>,
    last_activity: Arc<AtomicU64>,
    idle_wakeup: Arc<IdleWakeup>,
    _quiet_activity: crate::planning::quiet::ForegroundActivity,
}

impl Drop for MediaImportActivityGuard {
    fn drop(&mut self) {
        finish_counted_activity(
            &self.active_media_imports,
            &self.last_activity,
            &self.idle_wakeup,
        );
    }
}

struct BatchUseGuard {
    active_batch_uses: Arc<AtomicU64>,
    last_activity: Arc<AtomicU64>,
    idle_wakeup: Arc<IdleWakeup>,
    _quiet_activity: crate::planning::quiet::ForegroundActivity,
}

impl Drop for BatchUseGuard {
    fn drop(&mut self) {
        finish_counted_activity(
            &self.active_batch_uses,
            &self.last_activity,
            &self.idle_wakeup,
        );
    }
}

/// RAII guard that clears the streaming worker flags on any worker exit -
/// normal return, early return, or a panic in an engine call that unwinds the
/// detached worker thread. Tokens prevent an older worker from clearing a newer
/// worker's state if a start/finalize race ever slips through.
struct StreamWorkerGuard {
    worker_id: u64,
    active_stream_worker: Arc<AtomicU64>,
    stream_active: Arc<AtomicBool>,
    last_activity: Arc<AtomicU64>,
    idle_wakeup: Arc<IdleWakeup>,
}

impl Drop for StreamWorkerGuard {
    fn drop(&mut self) {
        let _wake = lock_recover(&self.idle_wakeup.0);
        self.last_activity
            .store(TranscriptionManager::now_ms(), Ordering::Relaxed);
        if self.active_stream_worker.load(Ordering::Acquire) == self.worker_id {
            self.stream_active.store(false, Ordering::Release);
        }
        let _ = self.active_stream_worker.compare_exchange(
            self.worker_id,
            0,
            Ordering::AcqRel,
            Ordering::Acquire,
        );
        self.idle_wakeup.1.notify_all();
    }
}

#[derive(Clone)]
pub struct TranscriptionManager {
    engine: Arc<Mutex<EngineSlot>>,
    /// Serializes loading, streaming, and batch use of the one native engine.
    engine_lease_gate: Arc<Mutex<()>>,
    model_manager: Arc<ModelManager>,
    app_handle: AppHandle,
    last_activity: Arc<AtomicU64>,
    shutdown_signal: Arc<AtomicBool>,
    watcher_handle: Arc<Mutex<Option<thread::JoinHandle<()>>>>,
    idle_wakeup: Arc<IdleWakeup>,
    /// Load and unload progress; see [`EngineTransition`].
    transition: Arc<EngineTransition>,
    /// Routes real-time audio frames to the active streaming worker; see
    /// [`StreamRouter`]. Shared with the audio recorder so per-frame feeds skip
    /// Tauri state and the manager lock.
    router: Arc<StreamRouter>,
    /// True only while a transcribe-cpp `Stream` is actually in flight (set by
    /// the worker once `stream()` succeeds). Used for overlay/UI decisions.
    stream_active: Arc<AtomicBool>,
    /// Streaming uses three independent flags: router open = frames should
    /// route, worker active = no second worker may start, stream active = UI
    /// should show a live session. Whether the engine is out is the slot's.
    ///
    /// Monotonic id source for stream workers; zero means "no worker".
    next_stream_worker_id: Arc<AtomicU64>,
    /// Nonzero while a stream worker exists, even if it has not leased the engine
    /// yet. This prevents a second worker from starting after finalize/cancel
    /// closes the router but before the first worker has fully exited.
    active_stream_worker: Arc<AtomicU64>,
    /// Active import jobs suspend automatic model unloading while they decode
    /// and wait for the engine. A manual unload remains user-controlled.
    active_media_imports: Arc<AtomicU64>,
    /// Batch calls register before waiting for the engine lease, so the idle
    /// watcher cannot unload ahead of already-queued transcription work.
    active_batch_uses: Arc<AtomicU64>,
    /// The one injectable provider connector. Production supplies the direct
    /// BYOK WebSocket path; focused manager tests supply deterministic fakes.
    #[cfg(feature = "cloud-realtime")]
    cloud_transport_factory: Arc<dyn CloudTransportFactory>,
    #[cfg(feature = "cloud-realtime")]
    cloud_finalization: Arc<Mutex<Option<mpsc::Receiver<CloudStreamFinalization>>>>,
}

/// One batch decode's transcript and the speed the engine achieved on it.
///
/// The realtime factor is audio seconds per decode second — 13.8 means the
/// model consumed 1.05 s of audio in 76 ms — and it is the only measurement of
/// this engine's actual throughput on this machine's hardware. It is carried
/// back to the caller rather than stashed on the manager because the receipt
/// that records it belongs to one run, and a shared slot would let a meeting
/// chunk's decode be filed under a dictation.
///
/// `None` means the decode was not timed: empty audio never reached the engine,
/// or the elapsed span rounded to zero, or the sample count did not fit the
/// arithmetic. A ratio nobody could compute is absent, never infinite and never
/// a stand-in zero.
#[derive(Clone, Debug, PartialEq)]
pub struct BatchDecode {
    /// What the caller delivers: the model's output after Sona's own
    /// post-processing (vocabulary correction, filler removal, spoken edits).
    pub text: String,
    pub realtime_factor: Option<f32>,
    /// Whether the *model* produced any text for this audio, measured before
    /// post-processing ran. A decode that only repeats its vocabulary prompt
    /// produced nothing: Whisper echoes its prompt over audio with no speech,
    /// and over noisy speech the prompt displaced (see [`SpeechEvidence`]).
    ///
    /// This is the only honest answer to "did the microphone capture speech",
    /// and it is not recoverable from `text`: filler removal (on by default)
    /// and spoken edits both empty a real transcript on purpose, so an empty
    /// `text` means either "nothing was said" or "everything said was
    /// removed", and those are different outcomes for the capture receipt.
    pub model_produced_text: bool,
    pub spoken_send: bool,
}

impl BatchDecode {
    /// A transcript that no timed decode produced.
    fn untimed(text: String) -> Self {
        Self {
            model_produced_text: !text.trim().is_empty(),
            text,
            realtime_factor: None,
            spoken_send: false,
        }
    }
}

/// What the caller of a batch decode knows about speech in its audio.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SpeechEvidence {
    /// Only the decode can tell. A Whisper decode that returns nothing or only
    /// its vocabulary prompt means nothing was said, and only a stretch the
    /// prompt was written over, beside words the model heard, is decoded
    /// again without the prompt.
    Unknown,
    /// Voice detection heard no speech, and the short clip is decoded only so
    /// quiet speech it missed is not lost. Whisper decodes it without the
    /// vocabulary prompt, which makes it write vocabulary words over silence,
    /// and a decode of no words or only a phrase Whisper writes over silence
    /// ("Thank you.") means nothing was said.
    Undetected,
    /// Voice detection forwarded speech, or a person asked for this recording
    /// to be transcribed. A stretch of a Whisper window that hears nothing or
    /// only its vocabulary prompt here means the prompt displaced noisy
    /// speech, so that stretch is decoded again without the prompt.
    Detected,
}

fn lock_recover<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    match mutex.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum IdleWait {
    Indefinite,
    Deadline(Duration),
    Busy(Duration),
    Unload { idle_ms: u64, limit_seconds: u64 },
}

fn idle_wait(
    model_resident: bool,
    timeout: ModelUnloadTimeout,
    last_activity_ms: u64,
    now_ms: u64,
    blocked: bool,
) -> IdleWait {
    if !model_resident || timeout == ModelUnloadTimeout::Never {
        return IdleWait::Indefinite;
    }
    let idle_ms = now_ms.saturating_sub(last_activity_ms);
    if timeout == ModelUnloadTimeout::Immediately {
        return if blocked {
            IdleWait::Indefinite
        } else {
            IdleWait::Unload {
                idle_ms,
                limit_seconds: 0,
            }
        };
    }
    let Some(limit_seconds) = timeout.to_seconds() else {
        return IdleWait::Indefinite;
    };
    let limit_ms = limit_seconds.saturating_mul(1_000);
    if idle_ms <= limit_ms {
        return IdleWait::Deadline(Duration::from_millis(
            limit_ms.saturating_sub(idle_ms).saturating_add(1),
        ));
    }
    if blocked {
        return IdleWait::Busy(Duration::from_millis(limit_ms.saturating_add(1)));
    }
    IdleWait::Unload {
        idle_ms,
        limit_seconds,
    }
}

fn automatic_unload_blocked(
    app_handle: &AppHandle,
    transition: &EngineTransition,
    active_stream_worker: &AtomicU64,
    active_media_imports: &AtomicU64,
    active_batch_uses: &AtomicU64,
    current_batch_allowance: u64,
) -> bool {
    let recording = app_handle
        .try_state::<Arc<AudioRecordingManager>>()
        .is_some_and(|manager| manager.is_recording());
    recording
        || transition.loads_in_flight()
        || active_stream_worker.load(Ordering::Acquire) != 0
        || active_media_imports.load(Ordering::Acquire) != 0
        || active_batch_uses.load(Ordering::Acquire) > current_batch_allowance
}

fn unload_engine(app_handle: &AppHandle, engine: &Mutex<EngineSlot>) -> Result<()> {
    let unload_start = std::time::Instant::now();
    debug!("Starting to unload model");
    *lock_recover(engine) = EngineSlot::Empty;
    crate::memory::trim_freed_memory();
    let _ = app_handle.emit(
        "model-state-changed",
        ModelStateEvent {
            event_type: "unloaded".to_string(),
            model_id: None,
            model_name: None,
            error: None,
        },
    );
    debug!(
        "Model unloaded (took {}ms)",
        unload_start.elapsed().as_millis()
    );
    Ok(())
}

struct IdleWatcherContext {
    app_handle: AppHandle,
    engine: Arc<Mutex<EngineSlot>>,
    engine_lease_gate: Arc<Mutex<()>>,
    last_activity: Arc<AtomicU64>,
    shutdown_signal: Arc<AtomicBool>,
    idle_wakeup: Arc<IdleWakeup>,
    transition: Arc<EngineTransition>,
    active_stream_worker: Arc<AtomicU64>,
    active_media_imports: Arc<AtomicU64>,
    active_batch_uses: Arc<AtomicU64>,
}

impl IdleWatcherContext {
    fn from_manager(manager: &TranscriptionManager) -> Self {
        Self {
            app_handle: manager.app_handle.clone(),
            engine: Arc::clone(&manager.engine),
            engine_lease_gate: Arc::clone(&manager.engine_lease_gate),
            last_activity: Arc::clone(&manager.last_activity),
            shutdown_signal: Arc::clone(&manager.shutdown_signal),
            idle_wakeup: Arc::clone(&manager.idle_wakeup),
            transition: Arc::clone(&manager.transition),
            active_stream_worker: Arc::clone(&manager.active_stream_worker),
            active_media_imports: Arc::clone(&manager.active_media_imports),
            active_batch_uses: Arc::clone(&manager.active_batch_uses),
        }
    }

    fn model_resident(&self) -> bool {
        lock_recover(&self.engine).build().is_some()
    }

    fn unload_blocked(&self) -> bool {
        automatic_unload_blocked(
            &self.app_handle,
            &self.transition,
            &self.active_stream_worker,
            &self.active_media_imports,
            &self.active_batch_uses,
            0,
        )
    }

    fn unload_if_idle(&self) -> Result<bool> {
        let _engine_lease = lock_recover(&self.engine_lease_gate);
        let timeout = get_settings(&self.app_handle).model_unload_timeout;
        if !matches!(
            idle_wait(
                self.model_resident(),
                timeout,
                self.last_activity.load(Ordering::Relaxed),
                TranscriptionManager::now_ms(),
                self.unload_blocked(),
            ),
            IdleWait::Unload { .. }
        ) {
            return Ok(false);
        }
        unload_engine(&self.app_handle, &self.engine)?;
        Ok(true)
    }

    fn run(self) {
        debug!("Idle watcher thread started");
        let mut wake = lock_recover(&self.idle_wakeup.0);
        loop {
            if self.shutdown_signal.load(Ordering::Acquire) {
                break;
            }
            if !self.model_resident() {
                wake = self
                    .idle_wakeup
                    .1
                    .wait(wake)
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                continue;
            }

            let timeout = get_settings(&self.app_handle).model_unload_timeout;
            let now_ms = TranscriptionManager::now_ms();
            let decision = idle_wait(
                true,
                timeout,
                self.last_activity.load(Ordering::Relaxed),
                now_ms,
                self.unload_blocked(),
            );
            match decision {
                IdleWait::Indefinite => {
                    wake = self
                        .idle_wakeup
                        .1
                        .wait(wake)
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                }
                IdleWait::Deadline(wait) => {
                    wake = self
                        .idle_wakeup
                        .1
                        .wait_timeout(wake, wait)
                        .unwrap_or_else(|poisoned| poisoned.into_inner())
                        .0;
                }
                IdleWait::Busy(wait) => {
                    self.last_activity.store(now_ms, Ordering::Relaxed);
                    wake = self
                        .idle_wakeup
                        .1
                        .wait_timeout(wake, wait)
                        .unwrap_or_else(|poisoned| poisoned.into_inner())
                        .0;
                }
                IdleWait::Unload {
                    idle_ms,
                    limit_seconds,
                } => {
                    drop(wake);
                    let unload_started = std::time::Instant::now();
                    match self.unload_if_idle() {
                        Ok(true) => info!(
                            "Model unloaded after {}s idle (limit: {}s, took {}ms)",
                            idle_ms / 1_000,
                            limit_seconds,
                            unload_started.elapsed().as_millis()
                        ),
                        Ok(false) => {
                            self.last_activity
                                .store(TranscriptionManager::now_ms(), Ordering::Relaxed);
                        }
                        Err(error) => error!("Failed to unload idle model: {error}"),
                    }
                    wake = lock_recover(&self.idle_wakeup.0);
                }
            }
        }
        debug!("Idle watcher thread shutting down gracefully");
    }
}
impl TranscriptionManager {
    pub fn new(app_handle: &AppHandle, model_manager: Arc<ModelManager>) -> Result<Self> {
        let manager = Self {
            engine: Arc::new(Mutex::new(EngineSlot::Empty)),
            engine_lease_gate: Arc::new(Mutex::new(())),
            model_manager,
            app_handle: app_handle.clone(),
            last_activity: Arc::new(AtomicU64::new(Self::now_ms())),
            shutdown_signal: Arc::new(AtomicBool::new(false)),
            watcher_handle: Arc::new(Mutex::new(None)),
            idle_wakeup: Arc::new((Mutex::new(()), Condvar::new())),
            transition: Arc::new(EngineTransition::new()),
            router: Arc::new(StreamRouter::new()),
            stream_active: Arc::new(AtomicBool::new(false)),
            next_stream_worker_id: Arc::new(AtomicU64::new(1)),
            active_stream_worker: Arc::new(AtomicU64::new(0)),
            active_media_imports: Arc::new(AtomicU64::new(0)),
            active_batch_uses: Arc::new(AtomicU64::new(0)),
            #[cfg(feature = "cloud-realtime")]
            cloud_transport_factory: Arc::new(DirectCloudTransportFactory),
            #[cfg(feature = "cloud-realtime")]
            cloud_finalization: Arc::new(Mutex::new(None)),
        };

        let watcher = IdleWatcherContext::from_manager(&manager);
        let handle = thread::Builder::new()
            .name("sona-model-idle".to_owned())
            .spawn(move || watcher.run())?;
        *lock_recover(&manager.watcher_handle) = Some(handle);

        Ok(manager)
    }

    /// Lock the engine slot, recovering from poison if a previous transcription panicked.
    fn lock_engine(&self) -> MutexGuard<'_, EngineSlot> {
        self.engine.lock().unwrap_or_else(|poisoned| {
            warn!("Engine mutex was poisoned by a previous panic, recovering");
            poisoned.into_inner()
        })
    }

    pub fn is_model_loaded(&self) -> bool {
        self.lock_engine().build().is_some()
    }

    fn lock_engine_lease_gate(&self) -> MutexGuard<'_, ()> {
        self.engine_lease_gate.lock().unwrap_or_else(|poisoned| {
            warn!("Engine lease gate was poisoned by a previous panic, recovering");
            poisoned.into_inner()
        })
    }

    /// Wait for a loader without holding the engine gate, then recheck after
    /// acquiring it so a queued loader cannot race a batch or stream owner.
    fn wait_for_load_then_lock_engine_lease(&self) -> MutexGuard<'_, ()> {
        loop {
            self.transition.wait_for_load_idle();
            let lease = self.lock_engine_lease_gate();
            if !self.transition.loads_in_flight() {
                return lease;
            }
            drop(lease);
        }
    }

    /// Begin a bounded file-import lifecycle without granting it a separate
    /// engine. The returned guard is held by MediaImportManager's one worker.
    pub fn begin_media_import(&self) -> MediaImportActivityGuard {
        let quiet_activity = crate::planning::quiet::foreground_activity();
        self.active_media_imports.fetch_add(1, Ordering::AcqRel);
        self.touch_activity();
        self.signal_idle_watcher();
        MediaImportActivityGuard {
            active_media_imports: Arc::clone(&self.active_media_imports),
            last_activity: Arc::clone(&self.last_activity),
            idle_wakeup: Arc::clone(&self.idle_wakeup),
            _quiet_activity: quiet_activity,
        }
    }

    fn begin_batch_use(&self) -> BatchUseGuard {
        let quiet_activity = crate::planning::quiet::foreground_activity();
        self.active_batch_uses.fetch_add(1, Ordering::AcqRel);
        self.touch_activity();
        self.signal_idle_watcher();
        BatchUseGuard {
            active_batch_uses: Arc::clone(&self.active_batch_uses),
            last_activity: Arc::clone(&self.last_activity),
            idle_wakeup: Arc::clone(&self.idle_wakeup),
            _quiet_activity: quiet_activity,
        }
    }

    /// Open a load scope only when no load is in progress. Returns a
    /// [`LoadingGuard`] whose [`Drop`] impl closes the scope and wakes waiters,
    /// or `None` if a load is already running.
    pub fn try_start_loading(&self) -> Option<LoadingGuard> {
        self.transition.try_begin_load()
    }

    pub fn unload_model(&self) -> Result<()> {
        let _engine_lease = self.lock_engine_lease_gate();
        let result = unload_engine(&self.app_handle, &self.engine);
        self.signal_idle_watcher();
        result
    }

    fn now_ms() -> u64 {
        let elapsed = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap_or_default();
        u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX)
    }

    /// Reset the idle timer to now.
    fn touch_activity(&self) {
        self.last_activity.store(Self::now_ms(), Ordering::Relaxed);
    }

    pub(crate) fn signal_idle_watcher(&self) {
        drop(lock_recover(&self.idle_wakeup.0));
        self.idle_wakeup.1.notify_all();
    }

    /// Unloads the model immediately if the setting is enabled and no other
    /// capture, load, stream, import, or batch is waiting for it.
    pub fn maybe_unload_immediately(&self, context: &str) {
        if automatic_unload_blocked(
            &self.app_handle,
            &self.transition,
            &self.active_stream_worker,
            &self.active_media_imports,
            &self.active_batch_uses,
            1,
        ) {
            return;
        }
        let settings = get_settings(&self.app_handle);
        if settings.model_unload_timeout == ModelUnloadTimeout::Immediately
            && self.is_model_loaded()
        {
            info!("Immediately unloading model after {}", context);
            if let Err(e) = self.unload_model() {
                warn!("Failed to immediately unload model: {}", e);
            }
        }
    }

    pub fn load_model(&self, model_id: &str) -> Result<()> {
        self.load_model_with_device(model_id, None)
    }

    /// Like [`load_model`](Self::load_model), but lets a caller hard-select the
    /// compute device for this one load by its `transcribe_cpp::devices()`
    /// registry index. This command-facing path snapshots the current settings
    /// before loading; recording paths use [`load_model_for_plan`](Self::load_model_for_plan).
    pub fn load_model_with_device(
        &self,
        model_id: &str,
        device_index: Option<usize>,
    ) -> Result<()> {
        let settings = get_settings(&self.app_handle);
        self.load_model_with_configuration(
            model_id,
            device_index,
            settings.transcribe_accelerator,
            settings.transcribe_gpu_device.as_deref(),
            settings.ort_accelerator,
        )
    }

    /// Load exactly the model and accelerator choices frozen for one run.
    pub fn load_model_for_plan(&self, plan: &AsrPlan) -> Result<()> {
        self.load_model_with_configuration(
            &plan.model_id,
            None,
            plan.transcribe_accelerator,
            plan.transcribe_gpu_device.as_deref(),
            plan.ort_accelerator,
        )
    }

    fn load_model_for_plan_while_leased(&self, plan: &AsrPlan) -> Result<()> {
        self.load_model_with_configuration_while_leased(
            &plan.model_id,
            None,
            plan.transcribe_accelerator,
            plan.transcribe_gpu_device.as_deref(),
            plan.ort_accelerator,
        )
    }

    fn load_model_with_configuration(
        &self,
        model_id: &str,
        device_index: Option<usize>,
        accelerator: TranscribeAcceleratorSetting,
        selected_gpu_device: Option<&str>,
        ort_accelerator: OrtAcceleratorSetting,
    ) -> Result<()> {
        let _engine_lease = self.lock_engine_lease_gate();
        self.load_model_with_configuration_while_leased(
            model_id,
            device_index,
            accelerator,
            selected_gpu_device,
            ort_accelerator,
        )
    }

    fn load_model_with_configuration_while_leased(
        &self,
        model_id: &str,
        device_index: Option<usize>,
        accelerator: TranscribeAcceleratorSetting,
        selected_gpu_device: Option<&str>,
        ort_accelerator: OrtAcceleratorSetting,
    ) -> Result<()> {
        let _activity = crate::planning::quiet::foreground_activity();
        // Every load path funnels through here, so this is the one place that
        // has to mark the engine as loading. Nested inside a caller's scope
        // (see `initiate_model_load`) it just adds depth.
        let _loading = self.transition.begin_load();
        let ort_provider = apply_ort_accelerator(ort_accelerator);

        let load_start = std::time::Instant::now();
        debug!("Starting to load model: {}", model_id);

        // Emit loading started event
        let _ = self.app_handle.emit(
            "model-state-changed",
            ModelStateEvent {
                event_type: "loading_started".to_string(),
                model_id: Some(model_id.to_string()),
                model_name: None,
                error: None,
            },
        );

        let model_info = self.model_manager.get_model_info(model_id).ok_or_else(|| {
            if model_id.trim().is_empty() {
                anyhow::anyhow!("No transcription model is selected")
            } else {
                anyhow::anyhow!("Model not found: {model_id}")
            }
        })?;

        if !model_info.is_downloaded {
            let error_msg = "Model not downloaded";
            let _ = self.app_handle.emit(
                "model-state-changed",
                ModelStateEvent {
                    event_type: "loading_failed".to_string(),
                    model_id: Some(model_id.to_string()),
                    model_name: Some(model_info.name.clone()),
                    error: Some(error_msg.to_string()),
                },
            );
            return Err(anyhow::anyhow!(error_msg));
        }

        let model_path = self.model_manager.get_model_path(model_id)?;

        // Drop the current engine BEFORE building the new one so transcribe-cpp
        // frees the previous native context first — avoids holding two models at
        // once (peak memory on large GGUFs). If the new load fails, status reads
        // "no loaded model", not the dropped engine.
        *self.lock_engine() = EngineSlot::Empty;
        crate::memory::trim_freed_memory();

        // Create appropriate engine based on model type
        let emit_loading_failed = |error_msg: &str| {
            let _ = self.app_handle.emit(
                "model-state-changed",
                ModelStateEvent {
                    event_type: "loading_failed".to_string(),
                    model_id: Some(model_id.to_string()),
                    model_name: Some(model_info.name.clone()),
                    error: Some(error_msg.to_string()),
                },
            );
        };
        let is_onnx = !matches!(&model_info.engine_type, EngineType::TranscribeCpp);

        let loaded_engine = match model_info.engine_type {
            EngineType::TranscribeCpp => {
                // The whisper backend is selected at model-load time from the
                // already-frozen run choices, unless this is the explicit CLI
                // device-index path.
                let (backend, device) = match device_index {
                    Some(index) => resolve_device_index(index).inspect_err(|e| {
                        emit_loading_failed(&e.to_string());
                    })?,
                    None => {
                        let device = resolve_gpu_device(accelerator, selected_gpu_device);
                        let backend = if device.is_some() {
                            Backend::Auto
                        } else {
                            select_transcribe_backend(accelerator)
                        };
                        (backend, device)
                    }
                };
                let requested_device = device
                    .as_ref()
                    .map(transcribe_device_label)
                    .unwrap_or_else(|| "automatic".to_string());
                let model_options = ModelOptions {
                    backend,
                    device,
                    ..ModelOptions::default()
                };
                let model = Model::load_with(&model_path, &model_options).map_err(|e| {
                    let error_msg = format!("Failed to load whisper model {}: {}", model_id, e);
                    emit_loading_failed(&error_msg);
                    anyhow::anyhow!(error_msg)
                })?;
                // The bound backend may differ from the request (e.g. CPU
                // fallback under Auto); log what actually loaded.
                let bound_backend = model.backend();
                let session = model.session().map_err(|e| {
                    let error_msg = format!(
                        "Failed to create session for whisper model {}: {}",
                        model_id, e
                    );
                    emit_loading_failed(&error_msg);
                    anyhow::anyhow!(error_msg)
                })?;
                // Reconcile the registry's advertised capabilities with the
                // loaded model's real ones (GGUF metadata) so badges/gating
                // reflect runtime truth, not the pre-download probe. The
                // load-completed event below triggers the frontend refresh.
                let caps = session.model().capabilities().map_err(|e| {
                    let error_msg = format!(
                        "Failed to read capabilities of whisper model {}: {}",
                        model_id, e
                    );
                    emit_loading_failed(&error_msg);
                    anyhow::anyhow!(error_msg)
                })?;
                self.model_manager.set_runtime_capabilities(
                    model_id,
                    caps.supports_streaming,
                    caps.supports_translate,
                    caps.supports_language_detect,
                    caps.languages.clone(),
                );
                let bound_device = model
                    .device()
                    .map(|device| transcribe_device_label(&device))
                    .unwrap_or_else(|_| "unknown".to_string());
                info!(
                    "Loaded whisper model '{}' (requested {:?}, requested device '{}', \
                     bound backend '{}', bound device '{}', supports_streaming={}, \
                     supports_translate={}, supports_language_detect={})",
                    model_id,
                    backend,
                    requested_device,
                    bound_backend,
                    bound_device,
                    caps.supports_streaming,
                    caps.supports_translate,
                    caps.supports_language_detect
                );
                LoadedEngine::TranscribeCpp(session)
            }
            EngineType::Parakeet => {
                let engine =
                    ParakeetModel::load(&model_path, &Quantization::Int8).map_err(|e| {
                        let error_msg =
                            format!("Failed to load parakeet model {}: {}", model_id, e);
                        emit_loading_failed(&error_msg);
                        anyhow::anyhow!(error_msg)
                    })?;
                LoadedEngine::Parakeet(engine)
            }
            EngineType::Moonshine => {
                let engine = MoonshineModel::load(
                    &model_path,
                    MoonshineVariant::Base,
                    &Quantization::default(),
                )
                .map_err(|e| {
                    let error_msg = format!("Failed to load moonshine model {}: {}", model_id, e);
                    emit_loading_failed(&error_msg);
                    anyhow::anyhow!(error_msg)
                })?;
                LoadedEngine::Moonshine(engine)
            }
            EngineType::MoonshineStreaming => {
                let engine = StreamingModel::load(&model_path, 0, &Quantization::default())
                    .map_err(|e| {
                        let error_msg = format!(
                            "Failed to load moonshine streaming model {}: {}",
                            model_id, e
                        );
                        emit_loading_failed(&error_msg);
                        anyhow::anyhow!(error_msg)
                    })?;
                LoadedEngine::MoonshineStreaming(engine)
            }
            EngineType::SenseVoice => {
                let engine =
                    SenseVoiceModel::load(&model_path, &Quantization::Int8).map_err(|e| {
                        let error_msg =
                            format!("Failed to load SenseVoice model {}: {}", model_id, e);
                        emit_loading_failed(&error_msg);
                        anyhow::anyhow!(error_msg)
                    })?;
                LoadedEngine::SenseVoice(engine)
            }
            EngineType::GigaAM => {
                let engine = GigaAMModel::load(&model_path, &Quantization::Int8).map_err(|e| {
                    let error_msg = format!("Failed to load gigaam model {}: {}", model_id, e);
                    emit_loading_failed(&error_msg);
                    anyhow::anyhow!(error_msg)
                })?;
                LoadedEngine::GigaAM(engine)
            }
            EngineType::Canary => {
                let engine = CanaryModel::load(&model_path, &Quantization::Int8).map_err(|e| {
                    let error_msg = format!("Failed to load canary model {}: {}", model_id, e);
                    emit_loading_failed(&error_msg);
                    anyhow::anyhow!(error_msg)
                })?;
                LoadedEngine::Canary(engine)
            }
            EngineType::Cohere => {
                let engine = CohereModel::load(&model_path, &Quantization::Int8).map_err(|e| {
                    let error_msg = format!("Failed to load cohere model {}: {}", model_id, e);
                    emit_loading_failed(&error_msg);
                    anyhow::anyhow!(error_msg)
                })?;
                LoadedEngine::Cohere(engine)
            }
        };
        if is_onnx {
            report_transcribe_session(model_id, ort_provider);
        }

        *self.lock_engine() = EngineSlot::Resident(
            EngineBuild {
                model_id: model_id.to_string(),
                transcribe_accelerator: accelerator,
                transcribe_gpu_device: selected_gpu_device.map(str::to_owned),
                ort_accelerator,
            },
            loaded_engine,
        );

        // Reset idle timer so the watcher doesn't immediately unload a just-loaded model
        self.touch_activity();
        self.signal_idle_watcher();
        // Parsing the model leaves tens of megabytes of freed tokenizer and
        // metadata allocations behind.
        crate::memory::trim_freed_memory();

        // Emit loading completed event
        let _ = self.app_handle.emit(
            "model-state-changed",
            ModelStateEvent {
                event_type: "loading_completed".to_string(),
                model_id: Some(model_id.to_string()),
                model_name: Some(model_info.name.clone()),
                error: None,
            },
        );

        let load_duration = load_start.elapsed();
        debug!(
            "Successfully loaded transcription model: {} (took {}ms)",
            model_id,
            load_duration.as_millis()
        );
        Ok(())
    }

    /// Kicks off loading the exact model and runtime choices frozen for a run.
    pub fn initiate_model_load(&self, plan: &AsrPlan) {
        let Some(loading) = self.transition.try_begin_load() else {
            return;
        };

        if self.lock_engine().build() == Some(&EngineBuild::for_plan(plan)) {
            return;
        }

        let self_clone = self.clone();
        let plan = plan.clone();
        thread::spawn(move || {
            // Hold the scope opened above until this thread finishes, so a
            // waiting stream or batch owner sees no gap between the decision to
            // load and the load itself.
            let _loading = loading;
            if let Err(e) = self_clone.load_model_for_plan(&plan) {
                error!("Failed to load frozen run model: {}", e);
            }
        });
    }

    pub fn get_current_model(&self) -> Option<String> {
        self.lock_engine()
            .build()
            .map(|build| build.model_id.clone())
    }

    /// Returns the configured local ASR model only when its verified asset is
    /// already installed. Meeting capture never turns an unavailable local model
    /// into a remote request.
    pub fn meeting_selected_asr_model_id(&self) -> Option<String> {
        let plan = AsrPlan::from_settings(&get_settings(&self.app_handle));
        self.model_manager
            .get_model_info(&plan.model_id)
            .filter(|model| model.is_downloaded)
            .map(|_| plan.model_id)
    }

    /// Freezes the selected local ASR model and language into a meeting run.
    /// The caller supplies both values from the immutable meeting plan, so later
    /// settings edits cannot change an in-flight or recovered meeting.
    pub fn meeting_asr_plan_for(&self, model_id: &str, language: &str) -> Option<AsrPlan> {
        if !self
            .model_manager
            .get_model_info(model_id)
            .is_some_and(|model| model.is_downloaded)
        {
            return None;
        }
        Some(AsrPlan::from_meeting(
            &get_settings(&self.app_handle),
            model_id,
            language,
        ))
    }

    /// Whether the one native engine is already committed to work somebody is
    /// waiting on: a dictation recording, a streaming worker, a media import,
    /// or a load in flight.
    ///
    /// These are the same facts the idle watcher reads to decide it must not
    /// unload — asked with a batch allowance of zero, because any batch decode
    /// in flight is also somebody's turn. A background pass over a running
    /// meeting asks before it starts and skips its turn when the answer is
    /// yes: a provisional transcript is worth less than the words a person is
    /// waiting to see appear.
    pub fn engine_busy(&self) -> bool {
        automatic_unload_blocked(
            &self.app_handle,
            &self.transition,
            &self.active_stream_worker,
            &self.active_media_imports,
            &self.active_batch_uses,
            0,
        )
    }

    /// The compute backend the currently-loaded engine is bound to, for
    /// diagnostics (e.g. confirming `--device-index` actually bound a GPU rather
    /// than falling back to CPU/auto). transcribe-cpp (whisper-family) reports
    /// its real backend string; ONNX engines report "onnx"; `None` when no
    /// model is loaded.
    pub fn current_backend(&self) -> Option<String> {
        match &*self.lock_engine() {
            EngineSlot::Resident(_, LoadedEngine::TranscribeCpp(session)) => {
                Some(session.model().backend().to_string())
            }
            EngineSlot::Resident(_, _) => Some("onnx".to_string()),
            EngineSlot::Empty | EngineSlot::Leased(_) => None,
        }
    }

    /// Whether a live streaming run is currently in flight.
    pub fn is_streaming(&self) -> bool {
        self.stream_active.load(Ordering::Acquire)
    }

    /// Shared handle to the stream router, used by the audio recorder to feed
    /// real-time frames without going through Tauri state on every frame.
    pub fn stream_router(&self) -> Arc<StreamRouter> {
        Arc::clone(&self.router)
    }

    /// Start a local streaming worker once VAD has forwarded speech.
    ///
    /// The model itself is warmed at recording start, not here: a capture that
    /// reaches the model pays the load either way, so gating it on speech only
    /// chose a later moment. What is gated is the worker, which decodes nothing
    /// on a silent capture. It waits out any in-flight warm load on the engine's
    /// existing load scope (see `run_stream_worker`).
    pub(crate) fn arm_stream_on_first_speech(
        &self,
        asr: &AsrPlan,
        clock: Option<Arc<CaptureClock>>,
    ) {
        let manager = self.clone();
        let asr = asr.clone();
        self.router.arm_on_first_speech(move || {
            manager.start_stream(&asr, clock);
        });
    }

    /// Resolve the native key and open a remote session only after VAD has
    /// forwarded speech. Unlike a local load, a silent capture wastes this
    /// outright: it costs a credential read and a network round trip and
    /// produces nothing reusable.
    #[cfg(feature = "cloud-realtime")]
    pub(crate) fn arm_cloud_stream_on_first_speech(
        &self,
        plan: &CloudRunPlan,
        key_source: CloudKeySource,
        clock: Arc<CaptureClock>,
    ) {
        let manager = self.clone();
        let plan = plan.clone();
        self.router.arm_on_first_speech(move || {
            if !manager.start_cloud_stream(&plan, key_source, clock) {
                warn!("cloud stream could not start after speech was detected");
            }
        });
    }

    /// Begin a live streaming transcription on the held engine's session.
    /// Audio frames pushed via [`StreamRouter::feed`] (captured directly by the
    /// audio recorder) are decoded incrementally and emitted to the overlay as
    /// [`StreamTextEvent`].
    ///
    /// Non-blocking: spawns a worker that waits for any in-progress model load,
    /// verifies the model supports streaming, then begins the stream. If the
    /// model can't stream, the worker idles until finalize/cancel and reports
    /// `None` so the caller falls back to batch transcription. Frames sent
    /// before the stream begins queue on the channel and are not lost.
    fn start_stream(&self, asr: &AsrPlan, clock: Option<Arc<CaptureClock>>) {
        if self.router.is_open() || self.active_stream_worker.load(Ordering::Acquire) != 0 {
            warn!("start_stream called while a stream worker is already active");
            return;
        }
        let worker_id = self.next_stream_worker_id.fetch_add(1, Ordering::Relaxed);
        if self
            .active_stream_worker
            .compare_exchange(0, worker_id, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            warn!("start_stream lost a race with another stream worker");
            return;
        }
        self.touch_activity();
        self.signal_idle_watcher();
        let lanes = self.router.open();
        self.stream_active.store(false, Ordering::Release);

        let manager = self.clone();
        let asr = asr.clone();
        thread::spawn(move || manager.run_stream_worker(lanes, worker_id, asr, clock));
    }

    /// Open one direct cloud session on a worker after VAD forwards speech. The
    /// recorder callback only arms the existing bounded router; it never owns a
    /// socket, key, allocation-heavy conversion, or network wait.
    ///
    /// `key_source` is invoked on that worker, never on the caller's thread:
    /// resolving a native credential can block on a keychain prompt or a
    /// locked secret service, and the caller is the shortcut serialization
    /// thread that also has to service cancel presses.
    #[cfg(feature = "cloud-realtime")]
    fn start_cloud_stream(
        &self,
        plan: &CloudRunPlan,
        key_source: CloudKeySource,
        clock: Arc<CaptureClock>,
    ) -> bool {
        if self.router.is_open() || self.active_stream_worker.load(Ordering::Acquire) != 0 {
            warn!("start_cloud_stream called while a stream worker is already active");
            return false;
        }
        let worker_id = self.next_stream_worker_id.fetch_add(1, Ordering::Relaxed);
        if self
            .active_stream_worker
            .compare_exchange(0, worker_id, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            warn!("start_cloud_stream lost a race with another stream worker");
            return false;
        }
        self.touch_activity();
        self.signal_idle_watcher();

        let lanes = self.router.open();
        let (result_tx, result_rx) = mpsc::sync_channel(1);
        *self
            .cloud_finalization
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(result_rx);
        self.stream_active.store(true, Ordering::Release);
        self.emit_stream_engine(StreamEngine::Cloud);

        let manager = self.clone();
        let plan = plan.clone();
        thread::spawn(move || {
            manager.run_cloud_stream_worker(lanes, worker_id, plan, key_source, result_tx, clock)
        });
        true
    }

    #[cfg(feature = "cloud-realtime")]
    fn run_cloud_stream_worker(
        &self,
        lanes: StreamLanes,
        worker_id: u64,
        plan: CloudRunPlan,
        key_source: CloudKeySource,
        result_tx: mpsc::SyncSender<CloudStreamFinalization>,
        clock: Arc<CaptureClock>,
    ) {
        let _activity = crate::planning::quiet::foreground_activity();
        let _worker = StreamWorkerGuard {
            worker_id,
            active_stream_worker: Arc::clone(&self.active_stream_worker),
            stream_active: Arc::clone(&self.stream_active),
            last_activity: Arc::clone(&self.last_activity),
            idle_wakeup: Arc::clone(&self.idle_wakeup),
        };
        run_cloud_transport_session(
            lanes,
            self.cloud_transport_factory.as_ref(),
            &plan,
            key_source,
            self.router.as_ref(),
            |event, final_segments, interim| {
                consume_cloud_event_with_preview(
                    event,
                    final_segments,
                    interim,
                    |segments, preview| self.emit_cloud_preview(segments, preview, &clock),
                )
            },
            result_tx,
            &|| {
                crate::slow_connection::announce(
                    &self.app_handle,
                    crate::slow_connection::SlowStage::Transcription,
                )
            },
        );
    }

    fn run_stream_worker(
        &self,
        mut lanes: StreamLanes,
        worker_id: u64,
        asr: AsrPlan,
        clock: Option<Arc<CaptureClock>>,
    ) {
        let _activity = crate::planning::quiet::foreground_activity();
        let _worker = StreamWorkerGuard {
            worker_id,
            active_stream_worker: Arc::clone(&self.active_stream_worker),
            stream_active: Arc::clone(&self.stream_active),
            last_activity: Arc::clone(&self.last_activity),
            idle_wakeup: Arc::clone(&self.idle_wakeup),
        };

        // start_stream races the background load kicked off when recording
        // starts, and any decode already holding the engine, so wait those out
        // before taking the engine.
        let _engine_lease = self.wait_for_load_then_lock_engine_lease();
        if !lanes.claim.serve() {
            info!("Live preview: the dictation ended while its worker waited for the engine");
            return;
        }
        let model_id = asr.model_id.clone();

        // Take the engine out of its slot so we own it during streaming,
        // structurally excluding any concurrent batch transcription (which
        // transcribe-cpp's compute_lock would refuse anyway). Put back when the
        // worker exits.
        let leased = self.lock_engine().lease(&EngineBuild::for_plan(&asr));
        let Some(mut engine) = leased else {
            info!(
                "Live preview: the resident engine was not built for frozen model '{}'; \
                 using batch fallback",
                model_id
            );
            self.router.clear();
            drain_until_finalize(lanes);
            return;
        };

        // Only transcribe-cpp models expose streaming; ONNX engines fall back to
        // batch. The loaded session (not the ModelManager copy) is the source of
        // truth for run-path capabilities.
        let (supports_streaming, supports_translate, languages) = match &engine {
            LoadedEngine::TranscribeCpp(session) => {
                let model = session.model();
                match model.capabilities() {
                    Ok(caps) => {
                        info!(
                            "Live preview: model '{}' arch='{}' variant='{}' supports_streaming={} \
                 supports_translate={} languages={:?}",
                            model_id,
                            model.arch(),
                            model.variant(),
                            caps.supports_streaming,
                            caps.supports_translate,
                            caps.languages,
                        );
                        (
                            caps.supports_streaming,
                            caps.supports_translate,
                            caps.languages,
                        )
                    }
                    Err(e) => {
                        warn!(
                            "Live preview: model '{}' has no readable capabilities ({}); \
                 using batch transcription",
                            model_id, e
                        );
                        (false, false, Vec::new())
                    }
                }
            }
            _ => {
                info!(
                    "Live preview: model '{}' is not a transcribe-cpp model; \
                 streaming is unavailable, using batch transcription",
                    model_id
                );
                (false, false, Vec::new())
            }
        };

        // A restricted set needs a short draft before one language is chosen.
        // Do not accept an unrestricted stream as this dictation's final.
        if asr.language_candidates.len() > 1 {
            self.lock_engine().put_back(engine);
            self.router.clear();
            drain_until_finalize(lanes);
            return;
        }

        // Build options from the frozen ASR plan, never from mutable settings.
        let effective_language =
            effective_language_for_plan(&asr, self.model_manager.as_ref(), &model_id);
        let run_plan = transcribe_cpp_run_plan(
            asr.translate_to_english,
            &effective_language,
            &languages,
            supports_translate,
        );
        let output_language = resolve_output_language_evidence(
            &asr,
            run_plan.language.as_deref(),
            &languages,
            run_plan.target_language.as_deref() == Some("en"),
        );
        let run_options = RunOptions {
            task: run_plan.task,
            language: run_plan.language,
            target_language: run_plan.target_language,
            ..Default::default()
        };

        if !supports_streaming {
            let preview = match &mut engine {
                LoadedEngine::TranscribeCpp(session) => {
                    info!("Live preview: model '{model_id}' cannot stream; drafting each voice segment");
                    self.stream_active.store(true, Ordering::Release);
                    Some(self.run_chunked_preview(
                        &mut lanes,
                        session,
                        &run_options,
                        clock.as_deref(),
                    ))
                }
                _ => None,
            };
            match preview {
                Some(ChunkedPreviewOutcome::Finished(Some(reply))) => {
                    self.lock_engine().put_back(engine);
                    let _ = reply.send(None);
                }
                Some(ChunkedPreviewOutcome::Finished(None)) => {
                    self.lock_engine().put_back(engine);
                }
                Some(ChunkedPreviewOutcome::Panicked) => {
                    drop(engine);
                    *self.lock_engine() = EngineSlot::Empty;
                    crate::memory::trim_freed_memory();
                    let _ = self
                        .app_handle
                        .emit("model-state-changed", engine_panic_model_state_event());
                    self.router.clear();
                    drain_until_finalize(lanes);
                }
                None => {
                    self.lock_engine().put_back(engine);
                    self.router.clear();
                    drain_until_finalize(lanes);
                }
            }
            return;
        }

        // Run the stream on the held session. The Stream borrows the session
        // (and thus the engine) for its lifetime, so the feed/finalize loop
        // lives in a labeled block — when it exits, the borrow is released and
        // the engine can be put back.
        let mut finalize_reply: Option<mpsc::Sender<Option<FinalizedStreamText>>> = None;
        let mut finalize_result: Option<Option<FinalizedStreamText>> = None;
        let stream_started = 'stream: {
            let session = match &mut engine {
                LoadedEngine::TranscribeCpp(s) => s,
                _ => break 'stream false,
            };

            // Read the backend string before beginning the stream — the
            // `Stream` borrows `session` mutably for its lifetime, so we can't
            // call `session.model()` once it exists.
            let backend = session.model().backend();
            let stream_options = live_stream_options(&session.model().variant());

            let mut stream = match session.stream(&run_options, &stream_options) {
                Ok(s) => s,
                Err(e) => {
                    error!("Failed to begin stream: {}", e);
                    break 'stream false;
                }
            };

            self.stream_active.store(true, Ordering::Release);
            self.touch_activity();
            info!(
                "Live streaming transcription started (model '{}', backend '{}')",
                model_id, backend
            );

            let mut perf = StreamPerf::new();
            while let Ok(cmd) = lanes.recv() {
                match cmd {
                    StreamCmd::Feed(pcm) => {
                        if self.router.preview_degraded() {
                            continue;
                        }
                        self.touch_activity();
                        perf.record_feed(pcm.len());
                        let feed_start = Instant::now();
                        match stream.feed(&pcm) {
                            Ok(update) => {
                                perf.record_compute(feed_start.elapsed());
                                perf.record_update(
                                    update.revision,
                                    update.input_received_ms,
                                    update.audio_committed_ms,
                                    update.buffered_ms,
                                );
                                if update.committed_changed || update.tentative_changed {
                                    let text = stream.text();
                                    perf.record_emit();
                                    self.emit_stream_text(
                                        text.committed,
                                        text.tentative,
                                        clock.as_deref(),
                                    );
                                }
                                perf.maybe_log();
                            }
                            Err(e) => {
                                perf.record_compute(feed_start.elapsed());
                                warn!("stream feed failed: {}", e);
                                self.router.disable_preview("stream decoder rejected audio");
                            }
                        }
                    }
                    StreamCmd::Finalize(reply) => {
                        if self.router.preview_degraded() {
                            stream.reset();
                            perf.log_finalized(0);
                            finalize_reply = Some(reply);
                            finalize_result = Some(None);
                            break;
                        }

                        let finalize_start = Instant::now();
                        let result = match stream.finalize() {
                            Ok(update) => {
                                perf.record_compute(finalize_start.elapsed());
                                perf.record_update(
                                    update.revision,
                                    update.input_received_ms,
                                    update.audio_committed_ms,
                                    update.buffered_ms,
                                );
                                let output_language = match &output_language {
                                    OutputLanguageEvidence::Unknown => {
                                        with_model_detected_language(
                                            OutputLanguageEvidence::Unknown,
                                            stream.snapshot().language,
                                        )
                                    }
                                    resolved => resolved.clone(),
                                };
                                Some(FinalizedStreamText {
                                    text: stream.text().full,
                                    output_language,
                                    supported_languages: languages.clone(),
                                })
                            }
                            Err(e) => {
                                perf.record_compute(finalize_start.elapsed());
                                error!(
                                "stream finalize failed: {}; falling back to batch transcription",
                                e
                            );
                                None
                            }
                        };
                        let chars = match &result {
                            Some(finalized) => finalized.text.len(),
                            None => 0,
                        };
                        perf.log_finalized(chars);
                        finalize_reply = Some(reply);
                        finalize_result = Some(result);
                        break;
                    }
                    StreamCmd::Cancel => {
                        stream.reset();
                        break;
                    }
                }
            }

            true
        };
        // `stream` + the `&mut engine` borrow are released here.

        if !stream_started {
            // Stream never began (model doesn't support streaming or begin
            // failed); drain so the finalize handshake still completes and the
            // caller falls back to batch transcription. Return the engine first
            // so the fallback can immediately use it.
            self.lock_engine().put_back(engine);
            drain_until_finalize(lanes);
            return;
        }

        self.lock_engine().put_back(engine);
        if let (Some(reply), Some(result)) = (finalize_reply, finalize_result) {
            let _ = reply.send(result);
        }
        // `_worker` drops here, clearing this worker's flags after the engine
        // is back in its slot.
    }

    /// Draft live words on a model that cannot stream, segment by segment,
    /// until the dictation ends. Returns the finalize reply when it ended
    /// normally; the caller answers it with no text so the complete recording
    /// is decoded as the dictation.
    fn run_chunked_preview(
        &self,
        lanes: &mut StreamLanes,
        session: &mut Session,
        options: &RunOptions,
        clock: Option<&CaptureClock>,
    ) -> ChunkedPreviewOutcome {
        let mut transcript = ChunkedTranscript::default();
        loop {
            let paused = match lanes.recv_within(SEGMENT_GAP) {
                Ok(Some(StreamCmd::Feed(pcm))) => {
                    if self.router.preview_degraded() {
                        continue;
                    }
                    self.touch_activity();
                    transcript.push(&pcm);
                    false
                }
                Ok(Some(StreamCmd::Finalize(reply))) => {
                    return ChunkedPreviewOutcome::Finished(Some(reply));
                }
                Ok(Some(StreamCmd::Cancel)) | Err(_) => {
                    return ChunkedPreviewOutcome::Finished(None);
                }
                Ok(None) => true,
            };
            // Once the dictation has ended, its last frames only need draining.
            if lanes.pending_finalize.is_some() || self.router.preview_degraded() {
                continue;
            }
            let Some(due) = transcript.due(paused) else {
                continue;
            };
            match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                session.run(transcript.segment(), options)
            })) {
                Ok(Ok(decoded)) => {
                    if transcript.apply(due, &decoded.text) {
                        self.emit_stream_text(
                            transcript.committed().to_owned(),
                            transcript.tentative(),
                            clock,
                        );
                    }
                }
                Ok(Err(error)) => {
                    warn!("live preview decode failed: {error}");
                    self.router
                        .disable_preview("live preview decode was rejected");
                }
                Err(_) => {
                    error!("{ENGINE_PANIC_LOG_MESSAGE}");
                    self.router.disable_preview("live preview engine panicked");
                    return ChunkedPreviewOutcome::Panicked;
                }
            }
        }
    }

    #[cfg(feature = "cloud-realtime")]
    fn emit_cloud_preview(&self, final_segments: &[String], interim: &str, clock: &CaptureClock) {
        let capacity = final_segments.iter().map(String::len).sum::<usize>()
            + final_segments.len()
            + interim.len();
        let mut preview = String::with_capacity(capacity);
        for segment in final_segments {
            append_preview_segment(&mut preview, segment);
        }
        if !interim.trim().is_empty() {
            append_preview_segment(&mut preview, interim);
        }
        // Provider text is preview-only. Committed remains empty until the
        // post-stop outcome selects an actual final engine result.
        self.emit_stream_text(String::new(), preview, Some(clock));
    }

    /// Finalize the active cloud worker. Timeout is an external recovery
    /// boundary: the worker is discarded and the caller performs one frozen
    /// local fallback (or records Held when fallback is disabled).
    #[cfg(feature = "cloud-realtime")]
    pub fn finalize_cloud_stream(&self) -> CloudStreamFinalization {
        let Some(route) = self.router.take() else {
            return CloudStreamFinalization::Failed {
                failure: CloudStreamFailure::Disconnected,
                audio_sent: false,
            };
        };
        let receiver = self
            .cloud_finalization
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take();
        let Some(receiver) = receiver else {
            let _ = route.control_tx.send(StreamControl::Cancel);
            return CloudStreamFinalization::Failed {
                failure: CloudStreamFailure::Protocol,
                audio_sent: false,
            };
        };
        let (reply_tx, _reply_rx) = mpsc::channel();
        if route
            .control_tx
            .send(StreamControl::Finalize(reply_tx))
            .is_err()
        {
            return CloudStreamFinalization::Failed {
                failure: CloudStreamFailure::Disconnected,
                audio_sent: false,
            };
        }
        match receiver.recv_timeout(STREAM_FINALIZE_REPLY_TIMEOUT) {
            Ok(outcome) => outcome,
            Err(mpsc::RecvTimeoutError::Timeout | mpsc::RecvTimeoutError::Disconnected) => {
                CloudStreamFinalization::Failed {
                    failure: CloudStreamFailure::MissingFinal,
                    audio_sent: true,
                }
            }
        }
    }

    /// Flush the active stream and return its final, post-filtered text
    /// alongside whether the model produced anything before post-processing.
    ///
    /// `Ok(None)` means no usable stream was active and the caller may fall back
    /// to batch transcription. `Err` means finalize itself failed or timed out.
    /// A timeout may still leave the worker holding the engine, so callers
    /// should surface it instead of immediately starting a batch fallback.
    ///
    /// The [`BatchDecode`] shape is shared with the batch path so callers pick
    /// between the two without a second vocabulary of outcomes. A stream times
    /// no batch decode, so its `realtime_factor` is always `None`.
    pub fn finalize_stream(&self, asr: &AsrPlan) -> Result<Option<BatchDecode>> {
        let Some(route) = self.router.take() else {
            return Ok(None);
        };
        // A worker still queued behind another engine owner would answer only
        // after that owner finishes, which can be minutes into an import.
        if route.claim.abandon() {
            return Ok(None);
        }
        let (reply_tx, reply_rx) = mpsc::channel();
        if route
            .control_tx
            .send(StreamControl::Finalize(reply_tx))
            .is_err()
        {
            return Ok(None);
        }
        // Closing the audio lane wakes a worker waiting on it at once, after it
        // has drained every frame, instead of at its next control poll.
        drop(route.audio_tx);
        let finalized = match reply_rx.recv_timeout(STREAM_FINALIZE_REPLY_TIMEOUT) {
            Ok(Some(finalized)) => finalized,
            Ok(None) => return Ok(None),
            Err(mpsc::RecvTimeoutError::Disconnected) => return Ok(None),
            Err(mpsc::RecvTimeoutError::Timeout) => {
                self.stream_active.store(false, Ordering::Release);
                return Err(anyhow::anyhow!(
                    "Timed out waiting {:?} for live transcription to finalize",
                    STREAM_FINALIZE_REPLY_TIMEOUT
                ));
            }
        };

        // Streaming models do not receive a decode prompt, so custom words
        // always go through the shared fuzzy post-correction path.
        let model_produced_text = !finalized.text.trim().is_empty();
        let (text, spoken_send) = take_spoken_send(
            finalized.text,
            asr,
            &finalized.output_language,
            model_produced_text,
        );
        let filtered = post_process_transcription_text(
            text,
            asr,
            None,
            &finalized.output_language,
            &finalized.supported_languages,
        );

        self.maybe_unload_immediately("streaming transcription");
        Ok(Some(BatchDecode {
            text: filtered,
            realtime_factor: None,
            model_produced_text,
            spoken_send,
        }))
    }

    /// Abandon any active stream without producing text (e.g. on cancel).
    pub fn cancel_stream(&self) {
        if let Some(route) = self.router.take() {
            let _ = route.control_tx.send(StreamControl::Cancel);
        }
        #[cfg(feature = "cloud-realtime")]
        self.cloud_finalization
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take();
        self.stream_active.store(false, Ordering::Release);
    }

    /// Emit a working-phase event to the streaming overlay (spinner + label).
    pub fn emit_stream_working(&self, kind: StreamWorkKind) {
        let _ = StreamPhaseEvent {
            phase: StreamPhase::Working,
            kind: Some(kind),
        }
        .emit(&self.app_handle);
    }
    #[cfg(feature = "cloud-realtime")]
    pub fn emit_stream_engine(&self, engine: StreamEngine) {
        let _ = StreamEngineEvent { engine }.emit(&self.app_handle);
    }
    fn emit_stream_text(&self, committed: String, tentative: String, clock: Option<&CaptureClock>) {
        if let Some(clock) = clock {
            clock.observe_partial(&committed, &tentative);
        }
        let _ = StreamTextEvent {
            committed,
            tentative,
        }
        .emit(&self.app_handle);
    }
    #[cfg(feature = "cloud-realtime")]
    pub fn clear_stream_preview(&self) {
        self.emit_stream_text(String::new(), String::new(), None);
    }
    /// Batch-transcribe shared completed PCM without copying it.
    pub fn transcribe_shared(&self, asr: &AsrPlan, audio: &[f32]) -> Result<BatchDecode> {
        self.transcribe_with_evidence(asr, audio, SpeechEvidence::Unknown)
    }

    /// [`Self::transcribe_shared`] given what the caller knows about speech in
    /// the audio.
    pub fn transcribe_with_evidence(
        &self,
        asr: &AsrPlan,
        audio: &[f32],
        speech: SpeechEvidence,
    ) -> Result<BatchDecode> {
        self.transcribe_shared_with(asr, audio, speech, &DecodeSwitches::default(), None)
    }

    /// [`Self::transcribe_with_evidence`] with parts of the decode switched off
    /// and, when `diagnosis` is given, a record of what each part did. Default
    /// switches are the app's own decode; the headless `--diagnose` and
    /// `--without-*` flags are the only callers that pass anything else.
    pub fn transcribe_shared_with(
        &self,
        asr: &AsrPlan,
        audio: &[f32],
        speech: SpeechEvidence,
        switches: &DecodeSwitches,
        diagnosis: Option<&mut DecodeDiagnosis>,
    ) -> Result<BatchDecode> {
        self.decode_observed(asr, audio, speech, switches, diagnosis, None)
    }

    pub(crate) fn transcribe_capture(
        &self,
        asr: &AsrPlan,
        audio: &[f32],
        speech: SpeechEvidence,
        timing: &mut CaptureTimingReceipt,
    ) -> Result<BatchDecode> {
        self.decode_observed(
            asr,
            audio,
            speech,
            &DecodeSwitches::default(),
            None,
            Some(timing),
        )
    }

    fn decode_observed(
        &self,
        asr: &AsrPlan,
        audio: &[f32],
        speech: SpeechEvidence,
        switches: &DecodeSwitches,
        mut diagnosis: Option<&mut DecodeDiagnosis>,
        mut timing: Option<&mut CaptureTimingReceipt>,
    ) -> Result<BatchDecode> {
        #[cfg(debug_assertions)]
        if std::env::var("SONA_FORCE_TRANSCRIPTION_FAILURE").is_ok() {
            return Err(anyhow::anyhow!(
                "Simulated transcription failure (SONA_FORCE_TRANSCRIPTION_FAILURE)"
            ));
        }
        if let Some(diagnosis) = diagnosis.as_deref_mut() {
            diagnosis.switches = switches.clone();
            diagnosis.model = asr.model_id.clone();
        }

        let _batch_use = self.begin_batch_use();

        let st = std::time::Instant::now();
        let audio_len = audio.len();

        debug!("Audio vector length: {}", audio_len);

        if audio.is_empty() {
            debug!("Empty audio vector");
            self.maybe_unload_immediately("empty audio");
            return Ok(BatchDecode::untimed(String::new()));
        }

        // The native engine has one owner. Wait without holding the loading
        // mutex, then retain the lease across a load and the complete engine
        // call so imports and dictation make forward progress in FIFO order.
        let wait = timing.as_ref().map(|_| Instant::now());
        let engine_lease = self.wait_for_load_then_lock_engine_lease();
        if let (Some(timing), Some(start)) = (timing.as_deref_mut(), wait) {
            timing.engine_wait_ms = elapsed_ms(start, Instant::now());
        }
        let active_model = asr.model_id.clone();
        let build = EngineBuild::for_plan(asr);
        let model_is_ready = self.lock_engine().serves(&build);
        if !model_is_ready {
            let start = timing.as_ref().map(|_| Instant::now());
            let loaded = self.load_model_for_plan_while_leased(asr);
            if let (Some(timing), Some(start)) = (timing.as_deref_mut(), start) {
                timing.model_load_ms = elapsed_ms(start, Instant::now());
            }
            loaded?;
        }
        let validated_language =
            effective_language_for_plan(asr, self.model_manager.as_ref(), &active_model);
        if validated_language != asr.language {
            debug!(
                "Frozen language intent '{}' resolved to '{}' for model '{}'",
                asr.language, validated_language, active_model
            );
        }

        // Whether the loaded model is actually whisper-family (arch string).
        // Non-whisper archs (e.g. Voxtral Small) can advertise
        // Feature::InitialPrompt yet reject the whisper-kind run extension
        // with INVALID_ARG, so the whisper extension must be gated on the
        // arch, not on the feature (see #1601).
        let mut model_is_whisper = false;
        let mut vocabulary_prompt: Option<VocabularyPrompt> = None;
        let mut decoded_without_prompt = false;

        // Perform transcription with the appropriate engine.
        // We use catch_unwind to prevent engine panics from poisoning the mutex,
        // which would make the app hang indefinitely on subsequent operations.
        let (result, output_language, model_languages) = {
            // Take the engine out so we own it during transcription. If the
            // engine panics it is not put back, and the slot empties instead of
            // poisoning the mutex. No mutex is held during the engine call.
            let leased = self.lock_engine().lease(&build);
            let Some(mut engine) = leased else {
                return Err(anyhow::anyhow!(
                    "Model failed to load after auto-load attempt. Please check your model settings."
                ));
            };

            // Probe live transcribe-cpp capabilities once (cheap GGUF-metadata
            // reads); the loaded session is the source of truth, not the
            // ModelManager copy. The whisper run extension is kind-tagged, so
            // non-whisper archs (parakeet, voxtral, …) reject it with
            // INVALID_ARG; attach it — and translate — only where supported.
            let mut model_supports_translate = false;
            let mut model_languages = self
                .model_manager
                .get_model_info(&active_model)
                .map(|info| info.supported_languages)
                .unwrap_or_default();
            let mut output_was_translated = false;
            let mut applied_language_hint: Option<String> = None;
            let mut model_detected_language: Option<String> = None;
            if let LoadedEngine::TranscribeCpp(session) = &engine {
                let model = session.model();
                let caps = model.capabilities()?;
                let model_takes_initial_prompt = model.supports(Feature::InitialPrompt);
                model_is_whisper = model.arch() == "whisper";
                model_supports_translate = caps.supports_translate;
                model_languages = caps.languages;
                debug!(
                    "transcribe-cpp model '{}' on '{}': initial_prompt={}, translate={}, languages={:?}",
                    active_model,
                    model.backend(),
                    model_takes_initial_prompt,
                    model_supports_translate,
                    model_languages
                );
                if let Some(diagnosis) = diagnosis.as_deref_mut() {
                    diagnosis.engine =
                        format!("transcribe-cpp {} on {}", model.arch(), model.backend());
                }
            } else if let Some(diagnosis) = diagnosis.as_deref_mut() {
                diagnosis.engine = "transcribe-rs onnx".to_owned();
                diagnosis.no_speech_check = FilterOutcome::NotApplied("this engine has none");
            }

            let decode_start = timing.as_ref().map(|_| Instant::now());
            let transcribe_result = catch_unwind(AssertUnwindSafe(|| -> Result<String> {
                let restricted_language = restricted_language_for_audio(
                    &mut engine,
                    audio,
                    &asr.language_candidates,
                    &model_languages,
                )?;
                let validated_language = restricted_language.unwrap_or(validated_language);
                match &mut engine {
                    LoadedEngine::TranscribeCpp(session) => {
                        // Only actual whisper-family sessions receive a decode
                        // prompt, only for plans that ask for one, and never for
                        // a clip voice detection heard no speech in. The prompt
                        // holds the whole entries whisper keeps; its written forms
                        // receive exact correction, and the entries left out get
                        // fuzzy matching.
                        let initial_prompt = (model_is_whisper
                            && asr.prompt_vocabulary
                            && !switches.without_prompt
                            && speech != SpeechEvidence::Undetected)
                            .then(|| {
                                let model = session.model();
                                // Meeting words go in front, where the prompt
                                // drops first, and only prime: `first_entry`
                                // is re-counted over his own words, which alone
                                // receive correction.
                                let primed: Vec<VocabularyEntry> = asr
                                    .meeting_words
                                    .iter()
                                    .chain(&asr.custom_words)
                                    .cloned()
                                    .collect();
                                vocabulary_initial_prompt(&primed, |prompt| {
                                    whisper_prompt_fits(&model, prompt)
                                })
                                .map(|mut prompt| {
                                    prompt.first_entry =
                                        prompt.first_entry.saturating_sub(asr.meeting_words.len());
                                    prompt
                                })
                            })
                            .flatten();
                        vocabulary_prompt.clone_from(&initial_prompt);
                        let initial_prompt = initial_prompt.map(|prompt| prompt.text);
                        let no_speech = if model_is_whisper && switches.without_no_speech_check {
                            NoSpeechCheck::Off
                        } else if asr.log_probability_skip {
                            NoSpeechCheck::for_model(&session.model())
                        } else {
                            NoSpeechCheck::Published
                        };
                        let seed =
                            (model_is_whisper && diagnosis.is_some()).then_some(SAMPLING_SEED);
                        let family = whisper_run_extension(initial_prompt, no_speech, seed);
                        let run_plan = transcribe_cpp_run_plan(
                            asr.translate_to_english,
                            &validated_language,
                            &model_languages,
                            model_supports_translate,
                        );
                        output_was_translated = run_plan.target_language.as_deref() == Some("en");
                        applied_language_hint = run_plan.language.clone();

                        let run_options = RunOptions {
                            task: run_plan.task,
                            language: run_plan.language,
                            target_language: run_plan.target_language,
                            family,
                            ..Default::default()
                        };

                        debug!(
                            "transcribe-cpp run: task={:?}, language={:?}, initial_prompt={}, no_speech={:?}",
                            run_options.task,
                            run_options.language,
                            vocabulary_prompt.is_some(),
                            no_speech
                        );

                        let max_samples = transcribe_cpp_window_samples(session, audio.len())?;
                        let recovery = vocabulary_prompt.as_ref().map(|prompt| {
                            SpanRecovery::new(
                                switches
                                    .keeps(TextFilter::PromptEcho)
                                    .then(|| prompt.text.clone()),
                                &run_options,
                                no_speech,
                                seed,
                                speech,
                            )
                        });
                        let mut diagnosed_runs = diagnosis.is_some().then(NativeRuns::default);
                        let text = transcribe_windows(audio, max_samples, |window| {
                            transcribe_cpp_window(
                                session,
                                window,
                                &run_options,
                                recovery.as_ref(),
                                &mut model_detected_language,
                                diagnosed_runs.as_mut(),
                                3,
                            )
                        })?;
                        if let (Some(diagnosis), Some(runs)) =
                            (diagnosis.as_deref_mut(), diagnosed_runs)
                        {
                            runs.report_into(diagnosis);
                            diagnosis.sampling_seed = seed;
                            diagnosis.no_speech_check = if !model_is_whisper {
                                FilterOutcome::NotApplied("this engine has none")
                            } else if no_speech == NoSpeechCheck::Off {
                                FilterOutcome::SwitchedOff
                            } else {
                                let unchecked_options = RunOptions {
                                    family: whisper_run_extension(
                                        vocabulary_prompt
                                            .as_ref()
                                            .map(|prompt| prompt.text.clone()),
                                        NoSpeechCheck::Off,
                                        seed,
                                    ),
                                    ..run_options.clone()
                                };
                                let unchecked = transcribe_windows(audio, max_samples, |window| {
                                    transcribe_cpp_window(
                                        session,
                                        window,
                                        &unchecked_options,
                                        recovery.as_ref(),
                                        &mut None,
                                        None,
                                        3,
                                    )
                                })?;
                                FilterOutcome::Ran {
                                    before: unchecked.chars().count(),
                                    after: text.chars().count(),
                                }
                            };
                        }
                        decoded_without_prompt = recovery
                            .as_ref()
                            .is_some_and(|recovery| recovery.recovered_words.get());
                        Ok(text)
                    }
                    LoadedEngine::Parakeet(parakeet_engine) => {
                        let params = ParakeetParams {
                            timestamp_granularity: Some(TimestampGranularity::Segment),
                            ..Default::default()
                        };
                        parakeet_engine
                            .transcribe_with(audio, &params)
                            .map(|r| r.text)
                            .map_err(|e| anyhow::anyhow!("Parakeet transcription failed: {}", e))
                    }
                    // Moonshine rejects input longer than 64 seconds.
                    LoadedEngine::Moonshine(moonshine_engine) => {
                        transcribe_windows(audio, 64 * 16_000, |window| {
                            moonshine_engine
                                .transcribe(window, &TranscribeOptions::default())
                                .map(|r| r.text)
                                .map_err(|e| {
                                    anyhow::anyhow!("Moonshine transcription failed: {}", e)
                                })
                        })
                    }
                    // Streaming encoding still has a finite batch decoder
                    // token budget. Long captures need separate utterances.
                    LoadedEngine::MoonshineStreaming(streaming_engine) => {
                        transcribe_windows(audio, 30 * 16_000, |window| {
                            streaming_engine
                                .transcribe(window, &TranscribeOptions::default())
                                .map(|r| r.text)
                                .map_err(|e| {
                                    anyhow::anyhow!(
                                        "Moonshine streaming transcription failed: {}",
                                        e
                                    )
                                })
                        })
                    }
                    LoadedEngine::SenseVoice(sense_voice_engine) => {
                        let language = match normalize_cjk_language(&validated_language) {
                            "zh" => Some("zh".to_string()),
                            "en" => Some("en".to_string()),
                            "ja" => Some("ja".to_string()),
                            "ko" => Some("ko".to_string()),
                            "yue" => Some("yue".to_string()),
                            _ => None,
                        };
                        applied_language_hint = language.clone();
                        let params = SenseVoiceParams {
                            language,
                            use_itn: Some(true),
                        };
                        // Match the model's trained 30-second utterance window.
                        transcribe_windows(audio, 30 * 16_000, |window| {
                            sense_voice_engine
                                .transcribe_with(window, &params)
                                .map(|r| r.text)
                                .map_err(|e| {
                                    anyhow::anyhow!("SenseVoice transcription failed: {}", e)
                                })
                        })
                    }
                    // GigaAM's upstream inference window is 25 seconds.
                    LoadedEngine::GigaAM(gigaam_engine) => {
                        transcribe_windows(audio, 25 * 16_000, |window| {
                            gigaam_engine
                                .transcribe(window, &TranscribeOptions::default())
                                .map(|r| r.text)
                                .map_err(|e| anyhow::anyhow!("GigaAM transcription failed: {}", e))
                        })
                    }
                    LoadedEngine::Canary(canary_engine) => {
                        output_was_translated = asr.translate_to_english;
                        let lang = if validated_language == "auto" {
                            None
                        } else {
                            Some(validated_language.clone())
                        };
                        applied_language_hint = lang.clone();
                        let options = TranscribeOptions {
                            language: lang,
                            translate: asr.translate_to_english,
                            ..Default::default()
                        };
                        // The decoder's position table has 1,024 entries;
                        // it cannot emit a whole long dictation in one call.
                        transcribe_windows(audio, 30 * 16_000, |window| {
                            canary_engine
                                .transcribe(window, &options)
                                .map(|r| r.text)
                                .map_err(|e| anyhow::anyhow!("Canary transcription failed: {}", e))
                        })
                    }
                    LoadedEngine::Cohere(cohere_engine) => {
                        let lang = if validated_language == "auto" {
                            None
                        } else {
                            Some(normalize_cjk_language(&validated_language).to_string())
                        };
                        applied_language_hint = lang.clone();
                        let options = TranscribeOptions {
                            language: lang,
                            ..Default::default()
                        };
                        // Cohere's per-call output budget is 512 tokens.
                        transcribe_windows(audio, 30 * 16_000, |window| {
                            cohere_engine
                                .transcribe(window, &options)
                                .map(|r| r.text)
                                .map_err(|e| anyhow::anyhow!("Cohere transcription failed: {}", e))
                        })
                    }
                }
            }));
            if let (Some(timing), Some(start)) = (timing, decode_start) {
                timing.local_decode_ms = elapsed_ms(start, Instant::now());
            }

            let text = match transcribe_result {
                Ok(inner_result) => {
                    // Success or normal error: return the engine unless a model
                    // switch/unload invalidated it while it was in use.
                    self.lock_engine().put_back(engine);
                    inner_result?
                }
                Err(_) => {
                    // Engine panicked — do NOT put it back (it's in an unknown state).
                    // The engine is dropped here, effectively unloading it.
                    error!("{ENGINE_PANIC_LOG_MESSAGE}");

                    // Empty the slot so the next attempt reloads.
                    *self.lock_engine() = EngineSlot::Empty;
                    crate::memory::trim_freed_memory();

                    let _ = self
                        .app_handle
                        .emit("model-state-changed", engine_panic_model_state_event());

                    return Err(anyhow::anyhow!(ENGINE_PANIC_ERROR_MESSAGE));
                }
            };

            if let Some(diagnosis) = diagnosis.as_deref_mut() {
                diagnosis.language_hint.clone_from(&applied_language_hint);
                diagnosis
                    .detected_language
                    .clone_from(&model_detected_language);
            }
            let output_language = with_model_detected_language(
                resolve_output_language_evidence(
                    asr,
                    applied_language_hint.as_deref(),
                    &model_languages,
                    output_was_translated,
                ),
                model_detected_language,
            );
            debug!("Output language evidence: {:?}", output_language);

            (text, output_language, model_languages)
        };

        drop(engine_lease);
        // Whisper primes only the first 30 s chunk with the prompt, so text
        // past it, or decoded again without the prompt, gets the fuzzy
        // correction unprompted runs (non-Whisper engines and meetings) get.
        // The post-processor owns that distinction for every engine.
        //
        // Whether the model produced anything is read here, before the
        // post-processor runs, because filler removal and spoken edits can
        // empty a real transcript and the capture receipt must not read that as
        // a silent microphone.
        let echo_prompt = vocabulary_prompt
            .as_ref()
            .map(|prompt| prompt.text.as_str())
            .filter(|_| !decoded_without_prompt && switches.keeps(TextFilter::PromptEcho));
        let vocabulary_only_applies =
            !asr.prompt_vocabulary && switches.keeps(TextFilter::VocabularyOnly);
        let model_produced_text = model_heard_text(&result, echo_prompt)
            && !(vocabulary_only_applies && repeats_only_vocabulary(&result, &asr.custom_words))
            && !(model_is_whisper
                && speech == SpeechEvidence::Undetected
                && is_whisper_silence_phrase(&result));
        if let Some(diagnosis) = diagnosis.as_deref_mut() {
            let chars = result.chars().count();
            diagnosis.engine_chars = chars;
            diagnosis.prompt_words = vocabulary_prompt
                .as_ref()
                .map(|prompt| prompt_words(&prompt.text).count());
            diagnosis.prompt_echo = match (vocabulary_prompt.as_ref(), echo_prompt) {
                (None, _) => FilterOutcome::NotApplied("no prompt"),
                (Some(_), None) if decoded_without_prompt => {
                    FilterOutcome::NotApplied("part was decoded again without the prompt")
                }
                (Some(_), None) => FilterOutcome::SwitchedOff,
                (Some(_), Some(prompt)) => FilterOutcome::whole(
                    chars,
                    !result.trim().is_empty() && repeats_decode_prompt(&result, prompt),
                ),
            };
            diagnosis.vocabulary_only = if asr.prompt_vocabulary {
                FilterOutcome::NotApplied("prompted plans skip it")
            } else if !vocabulary_only_applies {
                FilterOutcome::SwitchedOff
            } else {
                FilterOutcome::whole(chars, repeats_only_vocabulary(&result, &asr.custom_words))
            };
        }
        let (result, spoken_send) = take_spoken_send(
            result,
            asr,
            &output_language,
            model_produced_text && switches.keeps(TextFilter::PostProcessing),
        );
        let filtered_result = if switches.keeps(TextFilter::PostProcessing) {
            post_process_transcription_text(
                result,
                asr,
                vocabulary_prompted_from(
                    vocabulary_prompt.as_ref(),
                    decoded_without_prompt,
                    audio_len,
                ),
                &output_language,
                &model_languages,
            )
        } else {
            result
        };
        if let Some(diagnosis) = diagnosis.as_deref_mut() {
            let filtered_chars = filtered_result.chars().count();
            diagnosis.post_processing = if switches.keeps(TextFilter::PostProcessing) {
                FilterOutcome::Ran {
                    before: diagnosis.engine_chars,
                    after: filtered_chars,
                }
            } else {
                FilterOutcome::SwitchedOff
            };
            diagnosis.result_chars = if model_produced_text {
                filtered_chars
            } else {
                0
            };
        }

        let et = std::time::Instant::now();
        let translation_note = if asr.translate_to_english {
            " (translated)"
        } else {
            ""
        };
        // Real-time factor. Input PCM is 16 kHz mono, so audio length in seconds
        // is samples / 16000. `speedup` is audio_secs / elapsed_secs — e.g. 4.00x
        // means transcribed 4x faster than real time
        let elapsed_secs = (et - st).as_secs_f64();
        let audio_secs = u64::try_from(audio_len)
            .map(samples_to_seconds)
            .unwrap_or(f64::INFINITY);
        let speedup = real_time_factor(audio_secs, elapsed_secs);
        info!(
            "Transcription completed in {:.2}s for {:.2}s of audio ({:.2}x real-time){}",
            elapsed_secs, audio_secs, speedup, translation_note
        );

        let final_result = if model_produced_text {
            filtered_result
        } else {
            String::new()
        };

        if !final_result.is_empty() {
            info!("Transcription completed");
        } else if model_produced_text {
            info!("Transcription result was emptied by post-processing");
        } else {
            info!("Transcription result is empty");
        }

        self.maybe_unload_immediately("transcription");
        crate::memory::trim_freed_memory();

        Ok(BatchDecode {
            text: final_result,
            realtime_factor: finite_realtime_factor(speedup),
            model_produced_text,
            spoken_send,
        })
    }
}

/// Canary accepts a long window in one pass but drops most of its words:
/// on clean LibriSpeech, canary-180m-flash lost none in 33 s, 31% in 62 s
/// and 75% in 130 s. Its ONNX engine decodes 30 s windows too.
const CANARY_WINDOW_SAMPLES: usize = 30 * 16_000;

/// How many samples a transcribe-cpp session decodes in one pass.
fn transcribe_cpp_window_samples(session: &Session, audio_samples: usize) -> Result<usize> {
    let limit_ms = session.limits()?.effective_max_audio_ms;
    let max_samples = if limit_ms > 0 {
        usize::try_from(limit_ms)?.saturating_mul(16)
    } else {
        audio_samples
    };
    Ok(if session.model().arch() == "canary" {
        max_samples.min(CANARY_WINDOW_SAMPLES)
    } else {
        max_samples
    })
}

/// Input bounds are advisory for models whose prompt and audio share context.
/// Split only when the native decoder reports that a real limit was reached;
/// never accept its incomplete transcript as the completed dictation.
/// At most three halving levels are allowed; another failure keeps the engine's
/// original error rather than repeatedly decoding an unusable fragment.
fn transcribe_cpp_window(
    session: &mut Session,
    audio: &[f32],
    options: &RunOptions,
    recovery: Option<&SpanRecovery>,
    detected_language: &mut Option<String>,
    mut diagnosed_runs: Option<&mut NativeRuns>,
    splits_left: u8,
) -> Result<String> {
    match session.run(audio, options) {
        Ok(transcript) => {
            let recovered = recovery
                .map(|recovery| recovery.recover(session, audio, &transcript))
                .unwrap_or_default();
            if let Some(runs) = diagnosed_runs {
                runs.record(&session.model(), audio.len(), &transcript, &recovered);
            }
            let text = if recovered.is_empty() {
                transcript.text
            } else {
                splice_recovered(&transcript, &recovered)
            };
            if detected_language.is_none() {
                *detected_language = transcript.language;
            }
            Ok(text)
        }
        Err(
            transcribe_cpp::Error::InputTooLong(_) | transcribe_cpp::Error::OutputTruncated { .. },
        ) if splits_left > 0 && audio.len() > 16_000 => {
            transcribe_windows(audio, audio.len() / 2, |window| {
                transcribe_cpp_window(
                    session,
                    window,
                    options,
                    recovery,
                    detected_language,
                    diagnosed_runs.as_deref_mut(),
                    splits_left - 1,
                )
            })
        }
        Err(error) => Err(anyhow::anyhow!(
            "transcribe-cpp transcription failed: {}",
            error
        )),
    }
}

/// The shortest stretch of a whisper window, in milliseconds, that may hold
/// no heard words before it is decoded again. Whole silent windows are
/// decoded again at any length.
const LOST_SPAN_MS: i64 = 5_000;

/// What a prompted whisper window falls back on where it heard nothing.
/// Over steady room noise the vocabulary prompt makes whisper write the
/// prompt for a whole 30 s chunk and seek past it, so the chunk's speech
/// vanishes while later chunks decode. Without the prompt the same audio
/// decodes.
struct SpanRecovery {
    /// The prompt whose bare repetition counts as hearing nothing.
    echo_prompt: Option<String>,
    /// The window's decode without the prompt.
    unprompted: RunOptions,
    /// What voice detection said about the window, which decides which
    /// stretches that heard nothing are decoded again.
    speech: SpeechEvidence,
    /// Whether any span came back with words, so the transcript is no
    /// longer wholly a prompted decode.
    recovered_words: Cell<bool>,
}

/// Words decoded again for a span where the window first heard nothing.
struct RecoveredSpan {
    span: Range<i64>,
    text: String,
}

impl SpanRecovery {
    fn new(
        echo_prompt: Option<String>,
        options: &RunOptions,
        no_speech: NoSpeechCheck,
        seed: Option<u32>,
        speech: SpeechEvidence,
    ) -> Self {
        Self {
            echo_prompt,
            unprompted: RunOptions {
                family: whisper_run_extension(None, no_speech, seed),
                ..options.clone()
            },
            speech,
            recovered_words: Cell::new(false),
        }
    }

    fn heard_spans(&self, transcript: &Transcript) -> Vec<Range<i64>> {
        transcript
            .segments
            .iter()
            .filter(|segment| model_heard_text(&segment.text, self.echo_prompt.as_deref()))
            .map(|segment| segment.t0_ms..segment.t1_ms)
            .collect()
    }

    /// Whether whisper wrote only its prompt over part of `span`.
    fn echoes_within(&self, transcript: &Transcript, span: &Range<i64>) -> bool {
        transcript.segments.iter().any(|segment| {
            span.contains(&(segment.t0_ms + (segment.t1_ms - segment.t0_ms) / 2))
                && !segment.text.trim().is_empty()
                && !model_heard_text(&segment.text, self.echo_prompt.as_deref())
        })
    }

    /// The stretches of a window of `audio_ms` to decode again without the
    /// prompt.
    fn spans_to_redo(&self, transcript: &Transcript, audio_ms: i64) -> Vec<Range<i64>> {
        let heard = self.heard_spans(transcript);
        match self.speech {
            SpeechEvidence::Detected => lost_spans(&heard, audio_ms),
            // Without voice detection only real words heard elsewhere show
            // the capture holds speech, and a stretch is lost only where the
            // prompt was written over it: decoded again, a pause turns into
            // the phrases whisper writes over silence.
            SpeechEvidence::Unknown | SpeechEvidence::Undetected if !heard.is_empty() => {
                lost_spans(&heard, audio_ms)
                    .into_iter()
                    .filter(|span| self.echoes_within(transcript, span))
                    .collect()
            }
            SpeechEvidence::Unknown | SpeechEvidence::Undetected => Vec::new(),
        }
    }

    fn recover(
        &self,
        session: &mut Session,
        audio: &[f32],
        transcript: &Transcript,
    ) -> Vec<RecoveredSpan> {
        let audio_ms = i64::try_from(audio.len() / 16).unwrap_or(i64::MAX);
        self.spans_to_redo(transcript, audio_ms)
            .into_iter()
            .map(|span| {
                let samples = &audio[sample_at(span.start).min(audio.len())
                    ..sample_at(span.end).min(audio.len())];
                let text = match session.run(samples, &self.unprompted) {
                    Ok(retry) if !is_whisper_silence_phrase(&retry.text) => {
                        info!(
                            "Whisper heard nothing in {:.1}-{:.1}s of a window holding speech; decoded again without the prompt: {} characters",
                            seconds(span.start),
                            seconds(span.end),
                            retry.text.chars().count()
                        );
                        self.recovered_words.set(true);
                        retry.text
                    }
                    Ok(_) => {
                        warn!(
                            "Whisper heard nothing in {:.1}-{:.1}s of a window holding speech, even decoded again without the prompt",
                            seconds(span.start),
                            seconds(span.end)
                        );
                        String::new()
                    }
                    Err(error) => {
                        warn!(
                            "Decoding {:.1}-{:.1}s again without the prompt failed: {error}",
                            seconds(span.start),
                            seconds(span.end)
                        );
                        String::new()
                    }
                };
                RecoveredSpan { span, text }
            })
            .collect()
    }
}

/// A window's segments with each recovered span's words in place of the
/// segments inside it, in audio order and whisper's own spacing.
fn splice_recovered(transcript: &Transcript, recovered: &[RecoveredSpan]) -> String {
    let mut pieces: Vec<(i64, String)> = transcript
        .segments
        .iter()
        .filter(|segment| {
            let middle = segment.t0_ms + (segment.t1_ms - segment.t0_ms) / 2;
            !recovered
                .iter()
                .any(|recovered| recovered.span.contains(&middle))
        })
        .map(|segment| (segment.t0_ms, segment.text.clone()))
        .chain(
            recovered
                .iter()
                .filter(|recovered| !recovered.text.trim().is_empty())
                .map(|recovered| (recovered.span.start, format!(" {}", recovered.text.trim()))),
        )
        .collect();
    pieces.sort_by_key(|(start, _)| *start);
    pieces
        .into_iter()
        .map(|(_, text)| text)
        .collect::<String>()
        .trim()
        .to_owned()
}

fn sample_at(ms: i64) -> usize {
    usize::try_from(ms.max(0))
        .unwrap_or(usize::MAX)
        .saturating_mul(16)
}

/// The stretches of a window of `audio_ms` that no heard segment covers:
/// the whole window when nothing was heard, otherwise every uncovered
/// stretch of at least [`LOST_SPAN_MS`]. `heard` is in audio order, as
/// whisper emits segments.
fn lost_spans(heard: &[Range<i64>], audio_ms: i64) -> Vec<Range<i64>> {
    if heard.is_empty() {
        return if audio_ms > 0 {
            vec![0..audio_ms]
        } else {
            Vec::new()
        };
    }
    let mut lost = Vec::new();
    let mut covered_to = 0;
    for span in heard.iter().chain(std::iter::once(&(audio_ms..audio_ms))) {
        let start = span.start.min(audio_ms);
        if start - covered_to >= LOST_SPAN_MS {
            lost.push(covered_to..start);
        }
        covered_to = covered_to.max(span.end.min(audio_ms));
    }
    lost
}

#[cfg(feature = "cloud-realtime")]
fn consume_cloud_event_with_preview<F>(
    event: crate::cloud_stt::CloudEvent,
    final_segments: &mut Vec<String>,
    interim: &mut String,
    mut emit_preview: F,
) -> Result<bool, CloudStreamFailure>
where
    F: FnMut(&[String], &str),
{
    match event {
        crate::cloud_stt::CloudEvent::Interim { text, .. } => {
            *interim = text;
            emit_preview(final_segments, interim);
            Ok(false)
        }
        crate::cloud_stt::CloudEvent::Final { text, words } => {
            if !text.trim().is_empty() && !words.is_empty() {
                final_segments.push(text.trim().to_owned());
            }
            interim.clear();
            emit_preview(final_segments, interim);
            Ok(false)
        }
        crate::cloud_stt::CloudEvent::ProviderError(error) => Err(error.into()),
        crate::cloud_stt::CloudEvent::Closed => Ok(true),
    }
}
#[cfg(feature = "cloud-realtime")]
fn run_cloud_transport_session<F>(
    mut lanes: StreamLanes,
    factory: &dyn CloudTransportFactory,
    plan: &CloudRunPlan,
    key_source: CloudKeySource,
    router: &StreamRouter,
    mut consume_event: F,
    result_tx: mpsc::SyncSender<CloudStreamFinalization>,
    on_slow: &(dyn Fn() + Sync),
) where
    F: FnMut(
        crate::cloud_stt::CloudEvent,
        &mut Vec<String>,
        &mut String,
    ) -> Result<bool, CloudStreamFailure>,
{
    let mut audio_sent = false;
    // The key is resolved here, not by the caller: a native store read can
    // block, and no audio has been sent yet, so a failure lands on the same
    // pre-connect path as an unreachable provider.
    let api_key = match key_source() {
        Ok(api_key) => api_key,
        Err(failure) => {
            router.disable_preview("cloud provider key was unavailable");
            drain_cloud_until_finalize(
                lanes,
                result_tx,
                CloudStreamFinalization::Failed {
                    failure,
                    audio_sent,
                },
            );
            return;
        }
    };
    let mut latency = crate::slow_connection::TranscriptionLatency::default();
    let connecting = Instant::now();
    let warned_during_connect = AtomicBool::new(false);
    let connect_result = std::thread::scope(|scope| {
        let (done_tx, done_rx) = mpsc::channel::<()>();
        let warned_flag = &warned_during_connect;
        scope.spawn(move || {
            if matches!(
                done_rx.recv_timeout(crate::slow_connection::SLOW_CONNECT),
                Err(mpsc::RecvTimeoutError::Timeout)
            ) {
                warned_flag.store(true, Ordering::Release);
                on_slow();
            }
        });
        let result = factory.connect(plan, api_key);
        drop(done_tx);
        result
    });
    let already_warned = warned_during_connect.load(Ordering::Acquire);
    if already_warned {
        let _ = latency.connected(crate::slow_connection::SLOW_CONNECT);
    }
    let mut transport = match connect_result {
        Ok(transport) => {
            if !already_warned && latency.connected(connecting.elapsed()) {
                on_slow();
            }
            transport
        }
        Err(failure) => {
            if matches!(
                failure,
                CloudStreamFailure::Network | CloudStreamFailure::Disconnected
            ) && !already_warned
                && latency.timed_out()
            {
                on_slow();
            }
            router.disable_preview("cloud session could not connect");
            drain_cloud_until_finalize(
                lanes,
                result_tx,
                CloudStreamFinalization::Failed {
                    failure,
                    audio_sent,
                },
            );
            return;
        }
    };
    let mut final_segments = Vec::new();
    let mut interim = String::new();

    loop {
        match lanes.poll() {
            Some(StreamCmd::Feed(frame)) => {
                if router.preview_degraded() {
                    drain_cloud_until_finalize(
                        lanes,
                        result_tx,
                        CloudStreamFinalization::Failed {
                            failure: CloudStreamFailure::Backpressure,
                            audio_sent,
                        },
                    );
                    return;
                }
                if let Err(failure) = transport.send_audio(&frame) {
                    router.disable_preview("cloud audio send failed");
                    drain_cloud_until_finalize(
                        lanes,
                        result_tx,
                        CloudStreamFinalization::Failed {
                            failure,
                            audio_sent,
                        },
                    );
                    return;
                }
                audio_sent = true;
                let audio = u64::try_from(frame.len()).unwrap_or(u64::MAX);
                if latency.sent(Duration::from_nanos(audio.saturating_mul(62_500))) {
                    on_slow();
                }
                match transport.poll_event(Duration::from_millis(1)) {
                    Ok(Some(event)) => {
                        latency.replied();
                        match consume_event(event, &mut final_segments, &mut interim) {
                            Ok(false) => {}
                            Ok(true) => {
                                drain_cloud_until_finalize(
                                    lanes,
                                    result_tx,
                                    CloudStreamFinalization::Failed {
                                        failure: CloudStreamFailure::Disconnected,
                                        audio_sent,
                                    },
                                );
                                return;
                            }
                            Err(failure) => {
                                router.disable_preview("cloud provider rejected the session");
                                drain_cloud_until_finalize(
                                    lanes,
                                    result_tx,
                                    CloudStreamFinalization::Failed {
                                        failure,
                                        audio_sent,
                                    },
                                );
                                return;
                            }
                        }
                    }
                    Ok(None) => {}
                    Err(failure) => {
                        router.disable_preview("cloud provider disconnected");
                        drain_cloud_until_finalize(
                            lanes,
                            result_tx,
                            CloudStreamFinalization::Failed {
                                failure,
                                audio_sent,
                            },
                        );
                        return;
                    }
                }
            }
            None => match transport.poll_event(CLOUD_EVENT_POLL_INTERVAL) {
                Ok(Some(event)) => {
                    latency.replied();
                    match consume_event(event, &mut final_segments, &mut interim) {
                        Ok(false) => {}
                        Ok(true) => {
                            drain_cloud_until_finalize(
                                lanes,
                                result_tx,
                                CloudStreamFinalization::Failed {
                                    failure: CloudStreamFailure::Disconnected,
                                    audio_sent,
                                },
                            );
                            return;
                        }
                        Err(failure) => {
                            router.disable_preview("cloud provider rejected the session");
                            drain_cloud_until_finalize(
                                lanes,
                                result_tx,
                                CloudStreamFinalization::Failed {
                                    failure,
                                    audio_sent,
                                },
                            );
                            return;
                        }
                    }
                }
                Ok(None) => {}
                Err(failure) => {
                    router.disable_preview("cloud provider disconnected");
                    drain_cloud_until_finalize(
                        lanes,
                        result_tx,
                        CloudStreamFinalization::Failed {
                            failure,
                            audio_sent,
                        },
                    );
                    return;
                }
            },
            Some(StreamCmd::Finalize(reply)) => {
                let _ = reply.send(None);
                if router.preview_degraded() {
                    let _ = result_tx.send(CloudStreamFinalization::Failed {
                        failure: CloudStreamFailure::Backpressure,
                        audio_sent,
                    });
                    return;
                }
                if let Err(failure) = transport.finalize() {
                    let _ = result_tx.send(CloudStreamFinalization::Failed {
                        failure,
                        audio_sent,
                    });
                    return;
                }

                let finalizing = Instant::now();
                let deadline = finalizing + CLOUD_FINALIZE_TIMEOUT;
                loop {
                    if latency.awaiting_final(finalizing.elapsed()) {
                        on_slow();
                    }
                    let remaining = deadline.saturating_duration_since(Instant::now());
                    if remaining.is_zero() {
                        if latency.timed_out() {
                            on_slow();
                        }
                        let _ = result_tx.send(CloudStreamFinalization::Failed {
                            failure: CloudStreamFailure::MissingFinal,
                            audio_sent,
                        });
                        return;
                    }
                    match transport.poll_event(remaining.min(CLOUD_EVENT_POLL_INTERVAL)) {
                        Ok(Some(event)) => {
                            match consume_event(event, &mut final_segments, &mut interim) {
                                Ok(false) => {}
                                Ok(true) => {
                                    let outcome = if final_segments.is_empty() {
                                        CloudStreamFinalization::Failed {
                                            failure: CloudStreamFailure::MissingFinal,
                                            audio_sent,
                                        }
                                    } else {
                                        CloudStreamFinalization::Final(final_segments.join(" "))
                                    };
                                    let _ = result_tx.send(outcome);
                                    return;
                                }
                                Err(failure) => {
                                    let _ = result_tx.send(CloudStreamFinalization::Failed {
                                        failure,
                                        audio_sent,
                                    });
                                    return;
                                }
                            }
                        }
                        Ok(None) => {}
                        Err(failure) => {
                            let _ = result_tx.send(CloudStreamFinalization::Failed {
                                failure,
                                audio_sent,
                            });
                            return;
                        }
                    }
                }
            }
            Some(StreamCmd::Cancel) => return,
        }
    }
}

struct StreamPerf {
    feed_count: u64,
    emit_count: u64,
    streamed_samples: u64,
    stream_compute_elapsed: Duration,
    last_log: Instant,
    latest_revision: i32,
    latest_input_received_ms: i64,
    latest_audio_committed_ms: i64,
    latest_buffered_ms: i64,
}

impl StreamPerf {
    fn new() -> Self {
        Self {
            feed_count: 0,
            emit_count: 0,
            streamed_samples: 0,
            stream_compute_elapsed: Duration::ZERO,
            last_log: Instant::now(),
            latest_revision: 0,
            latest_input_received_ms: 0,
            latest_audio_committed_ms: 0,
            latest_buffered_ms: 0,
        }
    }

    fn record_feed(&mut self, samples: usize) {
        self.feed_count += 1;
        self.streamed_samples += u64::try_from(samples).unwrap_or(u64::MAX);
    }

    fn record_compute(&mut self, elapsed: Duration) {
        self.stream_compute_elapsed += elapsed;
    }

    fn record_update(
        &mut self,
        revision: i32,
        input_received_ms: i64,
        audio_committed_ms: i64,
        buffered_ms: i64,
    ) {
        self.latest_revision = revision;
        self.latest_input_received_ms = input_received_ms;
        self.latest_audio_committed_ms = audio_committed_ms;
        self.latest_buffered_ms = buffered_ms;
    }

    fn record_emit(&mut self) {
        self.emit_count += 1;
    }

    fn maybe_log(&mut self) {
        if self.last_log.elapsed() < STREAM_PERF_LOG_INTERVAL {
            return;
        }

        let audio_secs = self.audio_secs();
        let compute_secs = self.compute_secs();
        debug!(
            "Live preview perf: {:.2}s streamed audio, {:.2}s model compute ({:.2}x real-time), \
             input_received={:.2}s, committed_audio={:.2}s, buffered={}ms, revision={}, \
             {} frames fed, {} updates emitted",
            audio_secs,
            compute_secs,
            real_time_factor(audio_secs, compute_secs),
            self.latest_input_received_ms as f64 / 1000.0,
            self.latest_audio_committed_ms as f64 / 1000.0,
            self.latest_buffered_ms,
            self.latest_revision,
            self.feed_count,
            self.emit_count,
        );
        self.last_log = Instant::now();
    }

    fn log_finalized(&self, chars: usize) {
        let audio_secs = self.audio_secs();
        let compute_secs = self.compute_secs();
        info!(
            "Live preview finalized in {:.2}s model compute for {:.2}s streamed audio ({:.2}x real-time): \
             input_received={:.2}s, committed_audio={:.2}s, buffered={}ms, revision={}, \
             {} frames fed, {} updates emitted, {} chars",
            compute_secs,
            audio_secs,
            real_time_factor(audio_secs, compute_secs),
            self.latest_input_received_ms as f64 / 1000.0,
            self.latest_audio_committed_ms as f64 / 1000.0,
            self.latest_buffered_ms,
            self.latest_revision,
            self.feed_count,
            self.emit_count,
            chars
        );
    }

    fn audio_secs(&self) -> f64 {
        samples_to_seconds(self.streamed_samples)
    }

    fn compute_secs(&self) -> f64 {
        self.stream_compute_elapsed.as_secs_f64()
    }
}

fn samples_to_seconds(samples: u64) -> f64 {
    Duration::from_secs(samples / 16_000).as_secs_f64()
        + Duration::from_nanos((samples % 16_000) * 62_500).as_secs_f64()
}

fn real_time_factor(audio_secs: f64, compute_secs: f64) -> f64 {
    if compute_secs > 0.0 {
        audio_secs / compute_secs
    } else {
        0.0
    }
}

/// Narrow a logged realtime factor to the one a receipt may claim.
///
/// `real_time_factor` reports 0.0 when the decode was too fast to time, and
/// infinity when the sample count overflowed the seconds arithmetic. Neither is
/// a throughput anybody measured, so both become absent instead of being
/// persisted as a number a reader would believe.
fn finite_realtime_factor(factor: f64) -> Option<f32> {
    (factor.is_finite() && factor > 0.0).then_some(factor as f32)
}

fn normalize_cjk_language(language: &str) -> &str {
    match language {
        "zh-Hans" | "zh-Hant" => "zh",
        other => other,
    }
}

fn base_language_code(language: &str) -> &str {
    language.split(&['-', '_'][..]).next().unwrap_or(language)
}

/// The bindings expose a detected language, not per-language probabilities.
/// Decode at most five seconds without translation, identify its text within
/// the selected set, then pass one fixed hint to the complete decode. Engines
/// with no hint input retain their own automatic recognition.
fn restricted_language_for_audio(
    engine: &mut LoadedEngine,
    audio: &[f32],
    selected: &[String],
    supported: &[String],
) -> Result<Option<String>> {
    if selected.len() < 2 {
        return Ok(None);
    }
    if !matches!(
        engine,
        LoadedEngine::TranscribeCpp(_)
            | LoadedEngine::SenseVoice(_)
            | LoadedEngine::Canary(_)
            | LoadedEngine::Cohere(_)
    ) {
        return Ok(None);
    }
    let candidates: Vec<String> = selected
        .iter()
        .filter(|code| {
            supported.is_empty()
                || supported.iter().any(|language| {
                    base_language_code(language).eq_ignore_ascii_case(base_language_code(code))
                })
        })
        .cloned()
        .collect();
    let Some(primary) = candidates.first() else {
        return Ok(None);
    };
    if candidates.len() == 1 {
        return Ok(Some(primary.clone()));
    }
    let sample = &audio[..audio.len().min(5 * 16_000)];
    let fixed_probe_options = || TranscribeOptions {
        language: Some(normalize_cjk_language(primary).to_string()),
        ..Default::default()
    };
    let (text, detected) = match engine {
        LoadedEngine::TranscribeCpp(session) => {
            let model = session.model();
            // CTC/TDT Parakeet variants choose their own output language.
            if model.arch() == "parakeet" {
                return Ok(None);
            }
            let options = RunOptions {
                language: (!model.capabilities()?.supports_language_detect)
                    .then(|| normalize_cjk_language(primary).to_string()),
                ..Default::default()
            };
            let draft = session.run(sample, &options)?;
            (draft.text, draft.language)
        }
        LoadedEngine::SenseVoice(model) => {
            let draft = model.transcribe_with(sample, &SenseVoiceParams::default())?;
            (draft.text, None)
        }
        LoadedEngine::Canary(model) => {
            let draft = model.transcribe(sample, &fixed_probe_options())?;
            (draft.text, None)
        }
        LoadedEngine::Cohere(model) => {
            let draft = model.transcribe(sample, &fixed_probe_options())?;
            (draft.text, None)
        }
        _ => return Ok(None),
    };
    Ok(
        restrict_detected_language(detected.as_deref(), &text, &candidates)
            .map(|language| crate::managers::model::effective_language(language, supported, true)),
    )
}

/// Resolve the persisted language intent into the language a specific model can
/// use without writing the coerced value back to settings.
fn effective_language_for_plan(
    asr: &AsrPlan,
    model_manager: &ModelManager,
    model_id: &str,
) -> String {
    match model_manager.get_model_info(model_id) {
        Some(info) => crate::managers::model::effective_language(
            &asr.language,
            &info.supported_languages,
            info.supports_language_detection,
        ),
        None => asr.language.clone(),
    }
}

/// Resolve how confidently Sona knows the language of the text produced by a
/// transcription run. The UI language is deliberately not part of this
/// decision.
fn resolve_output_language_evidence(
    asr: &AsrPlan,
    applied_language_hint: Option<&str>,
    supported_languages: &[String],
    translated_to_english: bool,
) -> OutputLanguageEvidence {
    if translated_to_english {
        return OutputLanguageEvidence::TranslatedToEnglish;
    }

    if let Some(language) = applied_language_hint.filter(|lang| !lang.is_empty() && *lang != "auto")
    {
        if asr.language != "auto"
            && base_language_code(&asr.language) == base_language_code(language)
        {
            return OutputLanguageEvidence::UserSelected(language.to_string());
        }
        return OutputLanguageEvidence::ModelConstrained(language.to_string());
    }

    if let [language] = supported_languages {
        return OutputLanguageEvidence::ModelConstrained(language.clone());
    }

    OutputLanguageEvidence::Unknown
}

/// Upgrade [`OutputLanguageEvidence::Unknown`] with the language the model
/// itself detected during the run (audio-based LID, e.g. Whisper in auto
/// mode). Stronger evidence resolved before the run is never overridden.
fn with_model_detected_language(
    evidence: OutputLanguageEvidence,
    detected: Option<String>,
) -> OutputLanguageEvidence {
    match (evidence, detected) {
        (OutputLanguageEvidence::Unknown, Some(language))
            if !language.is_empty() && language != "auto" =>
        {
            OutputLanguageEvidence::ModelDetected(language)
        }
        (evidence, _) => evidence,
    }
}

/// Which of whisper's no-speech skips a decode runs. Whisper drops a 30 s
/// pass, at whichever temperature it reached, when its no-speech score is
/// above the threshold and its average log probability is below -1.0
/// (transcribe-cpp-sys 0.2.2 `src/arch/whisper/model.cpp:2370-2387`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum NoSpeechCheck {
    /// Whisper's published threshold, 0.6.
    Published,
    /// A threshold below every score, so the log probability decides alone.
    LogProbabilityOnly,
    /// No skip: the headless `--without-no-speech-check`, and the decode
    /// `--diagnose` measures the check against.
    Off,
}

impl NoSpeechCheck {
    /// The skip the app runs with `model`. large-v3-turbo scores no speech at
    /// 0.001 or less for every input, digital silence included, at F16, Q8_0
    /// and Q4_K_M, so the published skip never fires on it; small, medium and
    /// large-v3 score non-speech up to 0.96 and more. On the N8 clips
    /// (`STATE-MACHINES.md`), the log probability alone cut turbo's made-up
    /// text over 124 non-speech clips from 108 to 52, and from 106 to 43 with
    /// a vocabulary, and lost no word of 96 spoken clips at clean, +6 dB,
    /// 0 dB, quiet or far. Applied after the fact on small, the same rule
    /// cost words at 0 dB. The model is named by the variant transcribe-cpp
    /// reads from the file: the converter's `stt.variant` in a GGUF, the
    /// layer counts of a ggml `.bin`.
    fn for_model(model: &Model) -> Self {
        if model.arch() == "whisper" && model.variant() == "whisper-large-v3-turbo" {
            Self::LogProbabilityOnly
        } else {
            Self::Published
        }
    }
}

/// Build the whisper run extension for one decode: the vocabulary prompt,
/// the no-speech threshold `no_speech` names, and a fixed fallback sampling
/// seed for a headless check.
///
/// `None` — no extension at all — when there is nothing to carry, which is
/// also the whole answer for non-whisper archs: the caller resolves a prompt,
/// a seed and a check other than [`NoSpeechCheck::Published`] only for
/// whisper-family sessions.
///
/// Every other knob stays at whisper's published recipe, which
/// `transcribe_whisper_run_ext_init()` (transcribe-cpp-sys 0.2.2,
/// `src/arch/whisper/public.cpp:58-75`) already sets: 27 fixture decodes
/// across whisper-tiny.en, small.en and large-v3-turbo were byte-identical
/// with those values pinned and left unset. `logprob_thold` is also the bar a
/// temperature must clear (`model.cpp:2363`): on whisper-small.en, raising it
/// far enough to skip true silence (-0.83) sends real quiet speech (-0.30)
/// down the temperature ladder.
fn whisper_run_extension(
    initial_prompt: Option<String>,
    no_speech: NoSpeechCheck,
    seed: Option<u32>,
) -> Option<RunExtension> {
    let no_speech_thold = match no_speech {
        NoSpeechCheck::Published => None,
        NoSpeechCheck::LogProbabilityOnly => Some(f32::NEG_INFINITY),
        NoSpeechCheck::Off => Some(f32::INFINITY),
    };
    (initial_prompt.is_some() || no_speech_thold.is_some() || seed.is_some()).then(|| {
        RunExtension::Whisper(WhisperRunOptions {
            initial_prompt,
            no_speech_thold,
            seed,
            ..Default::default()
        })
    })
}

fn prompt_words(text: &str) -> impl Iterator<Item = &str> + Clone {
    text.split(|character: char| !character.is_alphanumeric())
        .filter(|word| !word.is_empty())
}

/// The most prompt tokens whisper keeps: half its 448-token decoder context,
/// less one (`max_prev_context_tokens`, transcribe-cpp-sys 0.2.2
/// `src/arch/whisper/public.cpp:69`). A longer prompt loses its head,
/// mid-entry (`src/arch/whisper/model.cpp:1609-1612`).
const WHISPER_PROMPT_TOKENS: usize = 223;

/// Whisper primes only the first 30 s chunk of a decode with its prompt
/// (`prompt_condition` FIRST_SEGMENT, `src/arch/whisper/model.cpp:1751-1756`).
const WHISPER_PROMPTED_SAMPLES: usize = 30 * 16_000;

/// Whether whisper keeps all of `prompt`, tokenized as the native run does:
/// trimmed, after one space (`src/arch/whisper/model.cpp:1546-1559`).
fn whisper_prompt_fits(model: &Model, prompt: &str) -> bool {
    model
        .tokenize(&format!(" {}", prompt.trim()))
        .is_ok_and(|tokens| tokens.len() <= WHISPER_PROMPT_TOKENS)
}

/// The first vocabulary entry the whole decode was prompted with, or `None`
/// when part of it was decoded without the prompt: again after an echo, or
/// past the first 30 s chunk.
fn vocabulary_prompted_from(
    prompt: Option<&VocabularyPrompt>,
    decoded_without_prompt: bool,
    audio_samples: usize,
) -> Option<usize> {
    prompt
        .filter(|_| !decoded_without_prompt && audio_samples <= WHISPER_PROMPTED_SAMPLES)
        .map(|prompt| prompt.first_entry)
}

/// Everything whisper wrote, unprompted, over the 8 silent and noise-only
/// 14-15 s clips measured with large-v3-turbo, small, small.en, base.en and
/// medium, apart from text with no words.
const WHISPER_SILENCE_PHRASES: [&str; 6] = [
    "you",
    "so",
    "thank you",
    "thanks for watching",
    "thank you for watching",
    "thanks for watching please subscribe and hit that like button",
];

/// Whether `text` has no words, or only a phrase whisper writes over
/// silence, ignoring case and punctuation.
fn is_whisper_silence_phrase(text: &str) -> bool {
    let words = prompt_words(text);
    words.clone().next().is_none()
        || WHISPER_SILENCE_PHRASES.iter().any(|phrase| {
            let mut forms = phrase.split(' ');
            words
                .clone()
                .all(|word| forms.next().is_some_and(|form| same_word(word, form)))
                && forms.next().is_none()
        })
}

/// Whether a decode carries text the model heard: anything but nothing, or
/// its own prompt repeated in order from its first word.
fn model_heard_text(text: &str, prompt: Option<&str>) -> bool {
    !text.trim().is_empty() && !prompt.is_some_and(|prompt| repeats_decode_prompt(text, prompt))
}

fn repeats_decode_prompt(text: &str, prompt: &str) -> bool {
    let mut spoken = 0;
    for (word, expected) in prompt_words(text).zip(prompt_words(prompt).cycle()) {
        if !same_word(word, expected) {
            return false;
        }
        spoken += 1;
    }
    spoken > 0
}

/// Whether `text` has words and each one, ignoring case and punctuation, is
/// a word of a spoken or written vocabulary form. An unprompted meeting
/// chunk like this is the model hearing silence.
pub(crate) fn repeats_only_vocabulary(text: &str, vocabulary: &[VocabularyEntry]) -> bool {
    let mut words = prompt_words(text).peekable();
    words.peek().is_some()
        && words.all(|word| {
            vocabulary
                .iter()
                .filter(|entry| entry.is_usable())
                .flat_map(|entry| prompt_words(&entry.spoken).chain(prompt_words(&entry.written)))
                .any(|form| same_word(word, form))
        })
}

fn same_word(left: &str, right: &str) -> bool {
    left.chars()
        .flat_map(char::to_lowercase)
        .eq(right.chars().flat_map(char::to_lowercase))
}

struct TranscribeCppRunPlan {
    task: Task,
    language: Option<String>,
    target_language: Option<String>,
}

/// Build the transcribe-cpp language/task options shared by batch and live
/// streaming paths.
fn transcribe_cpp_run_plan(
    translate_to_english: bool,
    effective_language: &str,
    model_languages: &[String],
    model_supports_translate: bool,
) -> TranscribeCppRunPlan {
    let requested_language = match effective_language {
        "auto" => None,
        other => Some(normalize_cjk_language(other).to_string()),
    };
    // Only pass a language the loaded model actually advertises (per
    // capabilities().languages); otherwise auto-detect rather than failing with
    // UNSUPPORTED_LANGUAGE. Language-agnostic models report an empty list, so
    // they always stay on auto.
    let language = requested_language.filter(|lang| model_languages.iter().any(|l| l == lang));
    let (task, target_language) = cpp_translation_task(
        translate_to_english,
        model_supports_translate,
        language.as_deref(),
    );

    TranscribeCppRunPlan {
        task,
        language,
        target_language,
    }
}

/// The passes a local decode gets, run over a cloud provider's final. Filler
/// removal, replacements, snippets, spoken edits and vocabulary are the
/// user's settings, not the engine's, so a dictation must not lose them by
/// taking the cloud route. The provider already received the vocabulary as
/// keyterms, so entries are matched exactly, as after a prompted local decode.
#[cfg(feature = "cloud-realtime")]
pub(crate) fn finalize_cloud_text(
    text: String,
    asr: &AsrPlan,
    cloud: &CloudRunPlan,
) -> BatchDecode {
    let evidence = resolve_output_language_evidence(asr, cloud.language(), &[], false);
    let model_produced_text = !text.trim().is_empty();
    let (text, spoken_send) = take_spoken_send(text, asr, &evidence, model_produced_text);
    let text = post_process_transcription_text(
        text,
        asr,
        (!cloud.keyterms().is_empty()).then_some(0),
        &evidence,
        &[],
    );
    BatchDecode {
        text,
        realtime_factor: None,
        model_produced_text,
        spoken_send,
    }
}

fn take_spoken_send(
    mut text: String,
    asr: &AsrPlan,
    language: &OutputLanguageEvidence,
    eligible: bool,
) -> (String, bool) {
    use crate::audio_toolkit::spoken_edits::{spoken_send_prefix, DEFAULT_SPOKEN_SEND_KEYWORD};
    let word = asr
        .spoken_send_keyword
        .as_deref()
        .unwrap_or(DEFAULT_SPOKEN_SEND_KEYWORD);
    let prefix_length = (eligible && asr.spoken_send_enabled && !asr.translate_to_english)
        .then(|| spoken_send_prefix(&text, language, word))
        .flatten()
        .map(str::len);
    if let Some(length) = prefix_length {
        text.truncate(length);
        (text, true)
    } else {
        (text, false)
    }
}

/// `prompted_from` is the first of `asr.custom_words` the decode was prompted
/// with, so it and every later entry are matched exactly, and the entries
/// before it fuzzily, as after an unprompted decode.
fn post_process_transcription_text(
    raw: String,
    asr: &AsrPlan,
    prompted_from: Option<usize>,
    output_language: &OutputLanguageEvidence,
    supported_languages: &[String],
) -> String {
    fail_open_text_transform(raw, |raw| {
        // Filler removal runs first, on the recogniser's own words, because
        // every later pass *authors* text: a replacement's written form, a
        // snippet expansion, a vocabulary correction. Rescanning that output
        // for fillers deletes spans the user never spoke. Measured on stock
        // settings, with this pass at the tail: `Ha Long Bay is beautiful.`
        // became `Long Bay is beautiful.` (`ha` is a built-in English filler),
        // and a replacement whose written form is `Ha Long Bay` lost the same
        // word. It also destroyed dictated punctuation — `a um comma b` became
        // `a b`, because literal punctuation had already produced `a um, b` and
        // the filler match took the comma with the word. From here the pass
        // sees `um` and `comma` as the two separate tokens the user spoke.
        //
        // Nothing it needs is produced by the pipeline. `output_language` and
        // `supported_languages` are both the caller's, resolved by
        // `resolve_output_language_evidence` before any text pass runs, so the
        // `Unknown` text-detection fallback moves here intact — and reads
        // better evidence than it did at the tail, where snippets and emoji
        // rules had already rewritten its sample. The upgrade stays local to
        // this pass: the passes below keep the caller's evidence exactly as
        // they had it.
        let filler_language = match output_language {
            OutputLanguageEvidence::Unknown
                if asr.filler_word_removal_enabled && asr.custom_filler_words.is_none() =>
            {
                match detect_output_language(&raw, supported_languages) {
                    Some(language) => {
                        debug!("Text-based language detection resolved '{}'", language);
                        OutputLanguageEvidence::TextDetected(language)
                    }
                    None => OutputLanguageEvidence::Unknown,
                }
            }
            other => other.clone(),
        };
        let corrected = remove_filler_words(
            &raw,
            &filler_language,
            &asr.custom_filler_words,
            asr.filler_word_removal_enabled,
        );

        let corrected = apply_literal_punctuation(
            &corrected,
            output_language,
            asr.literal_punctuation,
            &asr.custom_words,
        );
        let corrected = apply_british_spelling(
            &corrected,
            output_language,
            asr.english_spelling,
            &asr.custom_words,
        );
        let corrected = if asr.replacements_enabled {
            apply_text_replacements(&corrected, &asr.replacements_rules)
        } else {
            corrected
        };
        let corrected = match prompted_from {
            _ if asr.custom_words.is_empty() => corrected,
            Some(first_prompted) => apply_prompted_vocabulary_entries(
                &corrected,
                &asr.custom_words,
                first_prompted,
                asr.correction_threshold,
            ),
            None => {
                apply_vocabulary_entries(&corrected, &asr.custom_words, asr.correction_threshold)
            }
        };
        // After vocabulary correction, before snippets. Correction can *create*
        // the command phrase (a misheard "scratch back" becomes "scratch that"
        // through a vocabulary entry, and the literal-punctuation stage above
        // supplies the pause boundary the matcher needs), so running earlier
        // would miss those. Snippets must not see it: a deleted clause could
        // otherwise leave a half-expanded trigger, and a command phrase is not
        // text the user asked to expand.
        let corrected = apply_spoken_edits(&corrected, output_language, asr.spoken_edits_enabled);
        let corrected = if asr.snippets_enabled {
            crate::snippets::fill_placeholders(
                &apply_snippets(&corrected, &asr.snippets),
                &chrono::Local::now(),
                crate::clipboard::current_text,
            )
            .text
        } else {
            corrected
        };
        let corrected = if asr.emoji_replacements_enabled {
            apply_emoji_replacements(&corrected, &asr.emoji_replacements)
        } else {
            corrected
        };
        normalize_transcription_output(&corrected)
    })
}

/// Optional text cleanup must never discard a successful model result. The
/// transform is pure and owns its input, so recovering the untouched text is
/// safe even if a bug in custom-word or filler filtering unwinds.
fn fail_open_text_transform<F>(raw: String, transform: F) -> String
where
    F: FnOnce(String) -> String,
{
    let fallback = raw.clone();
    match catch_unwind(AssertUnwindSafe(|| transform(raw))) {
        Ok(processed) => processed,
        Err(_) => {
            error!("Optional transcription text post-processing panicked; using the raw result");
            fallback
        }
    }
}

/// Decide a transcribe-cpp run's task + translation target from settings.
///
/// "Translate to English" only fires where the model advertises translation.
/// Unlike transcribe-rs (which forces the target to English itself when its
/// `translate` flag is set), transcribe-cpp requires an explicit
/// `target_language`: a null target defaults to the *source*, so a non-English
/// source silently becomes e.g. es→es and Canary rejects the unadvertised pair.
/// An English source is skipped entirely — en→en is not a real translation, and
/// it's reachable by default since auto-detect-less models coerce intent to "en".
///
/// Returns `(task, target_language)` ready to drop into `RunOptions`.
fn cpp_translation_task(
    translate_to_english: bool,
    model_supports_translate: bool,
    source_language: Option<&str>,
) -> (Task, Option<String>) {
    let translate_to_en =
        translate_to_english && model_supports_translate && source_language != Some("en");
    if translate_to_en {
        (Task::Translate, Some("en".to_string()))
    } else {
        (Task::Transcribe, None)
    }
}

/// Drain a stream command channel, ignoring fed audio, until the caller
/// finalizes or cancels. Used when streaming can't actually run (model not
/// loaded / not streaming-capable) so the finalize handshake still completes
/// and the caller falls back to batch transcription.
fn drain_until_finalize(mut lanes: StreamLanes) {
    while let Ok(cmd) = lanes.recv() {
        match cmd {
            StreamCmd::Feed(_) => {}
            StreamCmd::Finalize(reply) => {
                let _ = reply.send(None);
                break;
            }
            StreamCmd::Cancel => break,
        }
    }
}
#[cfg(feature = "cloud-realtime")]
fn drain_cloud_until_finalize(
    mut lanes: StreamLanes,
    result_tx: mpsc::SyncSender<CloudStreamFinalization>,
    outcome: CloudStreamFinalization,
) {
    while let Ok(command) = lanes.recv() {
        match command {
            StreamCmd::Feed(_) => {}
            StreamCmd::Finalize(reply) => {
                let _ = reply.send(None);
                let _ = result_tx.send(outcome);
                break;
            }
            StreamCmd::Cancel => break,
        }
    }
}
/// Initialize the transcribe-cpp native backend once at startup: route native +
/// ggml diagnostics into the `log` facade and register compute backend modules.
/// In a static build (macOS Metal) `init_backends_default` is a harmless no-op;
/// in a `dynamic-backends` build it loads the per-ISA CPU / GPU modules. Must run
/// before the first model load.
pub fn init_transcribe_backend() {
    transcribe_cpp::init_logging();
    match transcribe_cpp::init_backends_default() {
        Ok(()) => {
            if transcribe_gpu_disabled_for_host() {
                warn!(
                    "Windows x64 build is running under emulation on an ARM64 host; \
                     disabling transcribe.cpp GPU acceleration and using CPU"
                );
            }
        }
        Err(e) => warn!("Failed to initialize transcribe-cpp backends: {}", e),
    }
}

/// Logs the compute devices [`init_transcribe_backend`] registered. Listing
/// them is what first opens the GPU, and on macOS that loads ggml's Metal
/// library: about 30 ms from the system's shader cache, and 7.4-7.7 s to
/// compile it when the cache does not hold it. The app therefore lists them
/// off its startup path; a model load that comes first waits on the same
/// compile by itself.
pub fn report_compute_devices() {
    let devices = transcribe_compute_devices();
    info!(
        "transcribe-cpp initialized with {} compute device(s): [{}]",
        devices.len(),
        devices
            .iter()
            .map(|d| format!("{} ({})", d.name, d.kind))
            .collect::<Vec<_>>()
            .join(", ")
    );
}

/// Human-readable list of the transcribe-cpp compute devices registered at
/// startup, for the `--list-devices` flag. The reported `index` is the
/// value to pass to `--device-index`. Backends must be initialized first
/// (see [`init_transcribe_backend`]).
pub fn describe_compute_devices() -> Vec<String> {
    transcribe_compute_devices()
        .into_iter()
        .map(|d| {
            let idx = d
                .index
                .map(|i| i.to_string())
                .unwrap_or_else(|| "-".to_string());
            let name = if d.description.is_empty() {
                d.name
            } else {
                d.description
            };
            let vram_mb = d.memory_total / (1024 * 1024);
            format!(
                "index={} kind={} name={} vram={}MB",
                idx, d.kind, name, vram_mb
            )
        })
        .collect()
}

/// Resolve a `--list-devices` registry index to an exact opaque device handle
/// for a transcribe-cpp model load (the `--device-index` flag). In 0.2 index 0
/// is an exact selection too; only an omitted index requests automatic device
/// selection. Errors if the index isn't a registered, loadable primary device.
fn resolve_device_index(index: usize) -> Result<(Backend, Option<transcribe_cpp::Device>)> {
    let device = transcribe_compute_devices()
        .into_iter()
        .find(|d| d.index == Some(index))
        .ok_or_else(|| {
            anyhow::anyhow!("No compute device with index {index} (see --list-devices)")
        })?;
    if matches!(
        device.device_type,
        transcribe_cpp::DeviceType::Accel | transcribe_cpp::DeviceType::Unknown
    ) {
        return Err(anyhow::anyhow!(
            "Device index {index} ({}) cannot host a model",
            device.kind
        ));
    }

    // 0.2's opaque handle makes every index, including zero, an exact
    // selection. Backend::Auto accepts any primary device and cannot conflict
    // with the selected device's vendor backend.
    Ok((Backend::Auto, Some(device)))
}

/// Map Sona's whisper accelerator setting to a transcribe-cpp [`Backend`].
///
/// `Auto` lets the library pick the best device (with CPU fallback), while
/// `Cpu` forces strict CPU. `Gpu` only remains as the companion setting for an
/// exact device; without a valid exact device it has the retired generic GPU
/// state's new Auto semantics. An emulated x64 process on Windows ARM64 forces
/// strict CPU for every setting.
fn select_transcribe_backend(setting: TranscribeAcceleratorSetting) -> Backend {
    select_transcribe_backend_for_host(setting, transcribe_gpu_disabled_for_host())
}

fn select_transcribe_backend_for_host(
    setting: TranscribeAcceleratorSetting,
    gpu_disabled: bool,
) -> Backend {
    match effective_transcribe_accelerator(setting, gpu_disabled) {
        TranscribeAcceleratorSetting::Cpu => Backend::Cpu,
        TranscribeAcceleratorSetting::Auto | TranscribeAcceleratorSetting::Gpu => Backend::Auto,
    }
}

/// Resolve the user's persisted GPU identity to a fresh opaque 0.2 device
/// handle. Registry indices and handles are process-local, so settings store a
/// key based on the backend's stable `device_id` (falling back to name for
/// backends such as Metal that do not report one).
fn resolve_gpu_device(
    setting: TranscribeAcceleratorSetting,
    gpu_device: Option<&str>,
) -> Option<transcribe_cpp::Device> {
    if transcribe_gpu_disabled_for_host() || setting != TranscribeAcceleratorSetting::Gpu {
        return None;
    }
    let gpu_device = gpu_device?;
    let resolved = transcribe_compute_devices().into_iter().find(|device| {
        is_transcribe_gpu_device(device) && transcribe_device_key(device) == gpu_device
    });
    if resolved.is_none() {
        warn!(
            "Stored transcribe GPU device '{}' is no longer available; using automatic device selection",
            gpu_device
        );
    }
    resolved
}

fn transcribe_device_key(device: &transcribe_cpp::Device) -> String {
    let (identity_kind, identity) = match device.device_id.as_deref() {
        Some(device_id) => ("id", device_id),
        None => ("name", device.name.as_str()),
    };
    serde_json::to_string(&(device.kind.as_str(), identity_kind, identity))
        .unwrap_or_else(|error| unreachable!("device identity tuple is JSON serializable: {error}"))
}

fn transcribe_device_label(device: &transcribe_cpp::Device) -> String {
    if device.description.is_empty() {
        device.name.clone()
    } else {
        device.description.clone()
    }
}

/// Resolve a stored preference to a provider this build can initialize.
///
/// The macOS CoreML path remains benchmark-only until it clears the per-model
/// gate, so Auto is deliberately the measured CPU default.
fn configured_ort_provider(setting: OrtAcceleratorSetting) -> OrtProvider {
    match setting {
        OrtAcceleratorSetting::Auto => DEFAULT_ASR_PROVIDER,
        OrtAcceleratorSetting::Cpu
        | OrtAcceleratorSetting::Cuda
        | OrtAcceleratorSetting::DirectMl
        | OrtAcceleratorSetting::Rocm => OrtProvider::Cpu,
    }
}

fn ort_accelerator_log_line(provider: OrtProvider, capabilities: &str) -> String {
    format!("ORT accelerator set to: {provider} (compiled capability: {capabilities})")
}

/// Apply a frozen ORT provider choice before the corresponding model load.
fn apply_ort_accelerator(setting: OrtAcceleratorSetting) -> OrtProvider {
    if !matches!(
        setting,
        OrtAcceleratorSetting::Auto | OrtAcceleratorSetting::Cpu
    ) {
        warn!(
            "ORT accelerator {:?} is not a compiled provider for this target; using CPU",
            setting
        );
    }
    let provider = configure_transcribe_provider(configured_ort_provider(setting));
    info!(
        "{}",
        ort_accelerator_log_line(provider, ort_capability_label())
    );
    provider
}

/// Apply the currently persisted accelerator preference outside a run.
pub fn apply_accelerator_settings(app: &tauri::AppHandle) {
    let settings = get_settings(app);
    info!(
        "transcribe.cpp accelerator preference: {:?} (applied on next model load)",
        settings.transcribe_accelerator
    );
    apply_ort_accelerator(settings.ort_accelerator);
}

#[derive(Serialize, Clone, Debug, Type)]
pub struct GpuDeviceOption {
    pub id: String,
    pub name: String,
    pub total_vram_mb: usize,
}

static GPU_DEVICES: OnceLock<Vec<GpuDeviceOption>> = OnceLock::new();

fn transcribe_gpu_disabled_for_host() -> bool {
    crate::utils::is_windows_x64_emulated_on_arm64()
}

fn effective_transcribe_accelerator(
    setting: TranscribeAcceleratorSetting,
    gpu_disabled: bool,
) -> TranscribeAcceleratorSetting {
    if gpu_disabled {
        TranscribeAcceleratorSetting::Cpu
    } else {
        setting
    }
}

fn is_transcribe_gpu_device(device: &transcribe_cpp::Device) -> bool {
    matches!(
        device.device_type,
        transcribe_cpp::DeviceType::Gpu | transcribe_cpp::DeviceType::Igpu
    )
}

fn transcribe_device_allowed(kind: &str, gpu_disabled: bool) -> bool {
    !gpu_disabled || matches!(kind, "cpu" | "accel")
}

fn transcribe_compute_devices() -> Vec<transcribe_cpp::Device> {
    let devices = transcribe_cpp::devices();
    let gpu_disabled = transcribe_gpu_disabled_for_host();
    if !gpu_disabled {
        return devices;
    }

    devices
        .into_iter()
        .filter(|device| transcribe_device_allowed(&device.kind, gpu_disabled))
        .collect()
}

fn available_transcribe_accelerators(gpu_disabled: bool) -> Vec<String> {
    if gpu_disabled {
        vec!["cpu".to_string()]
    } else {
        vec!["auto".to_string(), "cpu".to_string(), "gpu".to_string()]
    }
}

fn cached_gpu_devices() -> &'static [GpuDeviceOption] {
    // GPU compute devices transcribe-cpp registered at startup. `id` is a
    // persistent identity key, never the process-local registry index. It uses
    // the backend's device_id where available and its name otherwise (Metal).
    // `total_vram_mb` is 0 when the backend does not report capacity.
    GPU_DEVICES.get_or_init(|| {
        transcribe_compute_devices()
            .into_iter()
            .filter(is_transcribe_gpu_device)
            .map(|d| GpuDeviceOption {
                id: transcribe_device_key(&d),
                name: transcribe_device_label(&d),
                total_vram_mb: usize::try_from(d.memory_total / (1024 * 1024))
                    .unwrap_or(usize::MAX),
            })
            .collect()
    })
}

#[derive(Serialize, Clone, Debug, Type)]
pub struct AvailableAccelerators {
    pub transcribe: Vec<String>,
    pub ort: Vec<String>,
    pub gpu_devices: Vec<GpuDeviceOption>,
}

/// Return the accelerators available to this process on its current host.
pub fn get_available_accelerators() -> AvailableAccelerators {
    use transcribe_rs::accel::OrtAccelerator;

    let ort_options: Vec<String> = OrtAccelerator::available()
        .into_iter()
        .map(|a| a.to_string())
        .collect();

    let transcribe_options = available_transcribe_accelerators(transcribe_gpu_disabled_for_host());

    AvailableAccelerators {
        transcribe: transcribe_options,
        ort: ort_options,
        gpu_devices: cached_gpu_devices().to_vec(),
    }
}

impl Drop for TranscriptionManager {
    fn drop(&mut self) {
        // The watcher owns only the engine handles it needs, not a manager
        // clone. `watcher_handle` therefore counts manager clones exactly.
        if Arc::strong_count(&self.watcher_handle) > 1 {
            return;
        }

        self.shutdown_signal.store(true, Ordering::Release);
        self.signal_idle_watcher();

        // Wait for the thread to finish gracefully.
        // Use match instead of unwrap to avoid panicking if the mutex is
        // poisoned — a panic inside Drop calls abort().
        let mut guard = match self.watcher_handle.lock() {
            Ok(g) => g,
            Err(e) => {
                warn!("Recovered poisoned watcher_handle mutex during TranscriptionManager drop — a panic occurred earlier this session");
                e.into_inner()
            }
        };
        if let Some(handle) = guard.take() {
            if let Err(e) = handle.join() {
                warn!("Failed to join idle watcher thread: {:?}", e);
            } else {
                debug!("Idle watcher thread joined successfully");
            }
        }
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::settings::{
        AppSettings, EmojiReplacement, EnglishSpelling, ReplacementRule, VocabularyEntry,
    };
    #[cfg(feature = "cloud-realtime")]
    use std::collections::VecDeque;
    #[cfg(feature = "cloud-realtime")]
    #[cfg(feature = "cloud-realtime")]
    use zeroize::Zeroizing;

    #[test]
    fn idle_watcher_has_no_deadline_without_a_resident_model() {
        assert_eq!(
            idle_wait(false, ModelUnloadTimeout::Sec15, 0, 60_000, false,),
            IdleWait::Indefinite
        );
    }

    #[test]
    fn idle_watcher_defers_expired_deadline_while_work_is_queued() {
        assert_eq!(
            idle_wait(true, ModelUnloadTimeout::Sec15, 0, 15_001, true),
            IdleWait::Busy(Duration::from_millis(15_001))
        );
        assert_eq!(
            idle_wait(true, ModelUnloadTimeout::Sec15, 0, 15_001, false),
            IdleWait::Unload {
                idle_ms: 15_001,
                limit_seconds: 15,
            }
        );
    }

    #[test]
    fn immediate_unload_waits_for_active_work_then_runs_on_its_signal() {
        assert_eq!(
            idle_wait(true, ModelUnloadTimeout::Immediately, 10, 20, true),
            IdleWait::Indefinite
        );
        assert_eq!(
            idle_wait(true, ModelUnloadTimeout::Immediately, 10, 20, false),
            IdleWait::Unload {
                idle_ms: 10,
                limit_seconds: 0,
            }
        );
    }

    fn languages(codes: &[&str]) -> Vec<String> {
        codes.iter().map(|code| (*code).to_string()).collect()
    }

    #[test]
    fn meeting_language_reaches_engine_options_without_dictation_translation() {
        let settings = AppSettings {
            selected_language: "auto".to_string(),
            dictation_languages: languages(&["en", "fr"]),
            translate_to_english: true,
            ..Default::default()
        };
        let meeting = AsrPlan::from_meeting(&settings, "meeting-model", "ja");
        let options = transcribe_cpp_run_plan(
            meeting.translate_to_english,
            &meeting.language,
            &languages(&["en", "fr", "ja"]),
            true,
        );
        assert_eq!(options.language.as_deref(), Some("ja"));
        assert_eq!(options.task, Task::Transcribe);
        assert_eq!(options.target_language, None);
        assert!(meeting.language_candidates.is_empty());
    }

    #[test]
    fn meeting_transcript_applies_vocabulary_and_enabled_replacements() {
        let settings = AppSettings {
            custom_words: vec![VocabularyEntry {
                spoken: "north star".to_string(),
                written: "Northstar".to_string(),
            }],
            replacements_rules: vec![ReplacementRule {
                spoken: "our company".to_string(),
                written: "north star".to_string(),
                enabled: true,
            }],
            replacements_enabled: true,
            filler_word_removal_enabled: false,
            ..Default::default()
        };
        let meeting = AsrPlan::from_meeting(&settings, "meeting-model", "en");
        assert_eq!(
            post_process_transcription_text(
                "our company met north star yesterday.".to_string(),
                &meeting,
                None,
                &OutputLanguageEvidence::UserSelected("en".to_string()),
                &languages(&["en"]),
            ),
            "Northstar met Northstar yesterday."
        );
    }

    #[test]
    fn mode_language_overrides_dictation_candidates() {
        let settings = AppSettings {
            dictation_languages: languages(&["en", "fr"]),
            ..Default::default()
        };
        let mut mode = settings.modes[0].asr.clone();
        mode.language = "ja".to_string();
        let plan = AsrPlan::from_mode(&settings, &mode);
        assert_eq!(plan.language, "ja");
        assert!(plan.language_candidates.is_empty());
        mode.language = "auto".to_string();
        let automatic = AsrPlan::from_mode(&settings, &mode);
        assert_eq!(automatic.language, "auto");
        assert_eq!(automatic.language_candidates, languages(&["en", "fr"]));
    }

    #[test]
    fn one_dictation_language_is_fixed_without_detection() {
        let settings = AppSettings {
            dictation_languages: languages(&["uk"]),
            ..Default::default()
        };
        let plan = AsrPlan::from_settings(&settings);
        assert_eq!(plan.language, "uk");
        assert!(plan.language_candidates.is_empty());
    }

    /// The whole point of the deterministic-replacement stage is that the text
    /// it produces survives every later stage. `normalize_transcription_output`
    /// used to collapse any run of two or more whitespace characters into one
    /// space, which silently flattened a paragraph break back into a space, so
    /// these assertions run the real pipeline rather than the stage alone.
    #[test]
    fn a_replacement_paragraph_break_survives_the_whole_pipeline() {
        let settings = AppSettings {
            replacements_rules: vec![ReplacementRule {
                spoken: "new paragraph".to_string(),
                written: "\n\n".to_string(),
                enabled: true,
            }],
            filler_word_removal_enabled: false,
            ..Default::default()
        };
        let asr = AsrPlan::from_settings(&settings);
        let english = OutputLanguageEvidence::UserSelected("en-US".to_string());

        assert_eq!(
            post_process_transcription_text(
                "first thought new paragraph second thought".to_string(),
                &asr,
                None,
                &english,
                &[],
            ),
            "first thought\n\nsecond thought"
        );
    }

    #[test]
    fn a_spoken_paragraph_break_survives_the_whole_pipeline() {
        let settings = AppSettings {
            filler_word_removal_enabled: false,
            ..Default::default()
        };
        let mut asr = AsrPlan::from_settings(&settings);
        asr.literal_punctuation = true;
        let english = OutputLanguageEvidence::UserSelected("en-US".to_string());

        assert_eq!(
            post_process_transcription_text(
                "first thought new paragraph second thought new line third".to_string(),
                &asr,
                None,
                &english,
                &[],
            ),
            "first thought\n\nsecond thought\nthird"
        );
    }

    #[test]
    fn replacements_run_before_vocabulary_so_a_rewritten_phrase_is_not_also_corrected() {
        let settings = AppSettings {
            replacements_rules: vec![ReplacementRule {
                spoken: "dot com".to_string(),
                written: ".com".to_string(),
                enabled: true,
            }],
            custom_words: vec![VocabularyEntry {
                spoken: "dot com".to_string(),
                written: "DotCom".to_string(),
            }],
            filler_word_removal_enabled: false,
            ..Default::default()
        };
        let asr = AsrPlan::from_settings(&settings);
        let english = OutputLanguageEvidence::UserSelected("en-US".to_string());

        assert_eq!(
            post_process_transcription_text(
                "example dot com".to_string(),
                &asr,
                None,
                &english,
                &[],
            ),
            "example .com"
        );
    }

    #[test]
    fn disabling_replacements_leaves_the_transcript_alone() {
        let settings = AppSettings {
            replacements_enabled: false,
            filler_word_removal_enabled: false,
            ..Default::default()
        };
        let asr = AsrPlan::from_settings(&settings);
        let english = OutputLanguageEvidence::UserSelected("en-US".to_string());

        assert_eq!(
            post_process_transcription_text(
                "write to me at sign example dot com".to_string(),
                &asr,
                None,
                &english,
                &[],
            ),
            "write to me at sign example dot com"
        );
    }

    #[test]
    fn engine_transition_refuses_a_second_queued_load_until_the_scope_closes() {
        let transition = Arc::new(EngineTransition::new());

        let first = transition.try_begin_load().expect("first load scope");
        assert!(transition.loads_in_flight());
        assert!(transition.try_begin_load().is_none());

        drop(first);
        assert!(!transition.loads_in_flight());
        assert!(transition.try_begin_load().is_some());
    }

    #[test]
    fn engine_transition_stays_loading_until_the_outer_load_scope_closes() {
        let transition = Arc::new(EngineTransition::new());

        let outer = transition.try_begin_load().expect("outer load scope");
        let inner = transition.begin_load();
        drop(inner);
        assert!(transition.loads_in_flight());

        drop(outer);
        assert!(!transition.loads_in_flight());
    }

    #[test]
    fn engine_transition_wakes_waiters_when_the_last_load_scope_closes() {
        let transition = Arc::new(EngineTransition::new());
        let loading = transition.begin_load();
        let (started_tx, started_rx) = mpsc::channel();

        let loader = {
            let transition = Arc::clone(&transition);
            thread::spawn(move || {
                started_tx.send(()).expect("signal the waiter");
                thread::sleep(Duration::from_millis(20));
                drop(loading);
                assert!(!transition.loads_in_flight());
            })
        };

        started_rx.recv().expect("loader started");
        transition.wait_for_load_idle();
        assert!(!transition.loads_in_flight());
        loader.join().expect("loader finished");
    }

    #[cfg(feature = "cloud-realtime")]
    #[derive(Default)]
    struct FakeCloudTransportState {
        connects: usize,
        frames: Vec<Vec<f32>>,
        connect_failure: Option<CloudStreamFailure>,
        send_failure_at: Option<(usize, CloudStreamFailure)>,
        disconnect_after_frames: Option<usize>,
        disconnect_triggered: bool,
        pre_finalize_events: VecDeque<Result<crate::cloud_stt::CloudEvent, CloudStreamFailure>>,
        post_finalize_events: VecDeque<Result<crate::cloud_stt::CloudEvent, CloudStreamFailure>>,
        finalize_failure: Option<CloudStreamFailure>,
        finalized: bool,
        finalize_calls: usize,
    }

    #[cfg(feature = "cloud-realtime")]
    #[derive(Clone)]
    struct FakeCloudTransportFactory {
        state: Arc<Mutex<FakeCloudTransportState>>,
    }

    #[cfg(feature = "cloud-realtime")]
    struct FakeCloudTransport {
        state: Arc<Mutex<FakeCloudTransportState>>,
    }

    #[cfg(feature = "cloud-realtime")]
    impl CloudTransportFactory for FakeCloudTransportFactory {
        fn connect(
            &self,
            _plan: &CloudRunPlan,
            _api_key: Zeroizing<String>,
        ) -> Result<Box<dyn CloudTransport>, CloudStreamFailure> {
            let mut state = self.state.lock().expect("fake cloud state");
            state.connects += 1;
            if let Some(failure) = state.connect_failure {
                return Err(failure);
            }
            Ok(Box::new(FakeCloudTransport {
                state: Arc::clone(&self.state),
            }))
        }
    }

    #[cfg(feature = "cloud-realtime")]
    impl CloudTransport for FakeCloudTransport {
        fn send_audio(&mut self, samples: &[f32]) -> Result<(), CloudStreamFailure> {
            let mut state = self.state.lock().expect("fake cloud state");
            let frame_index = state.frames.len();
            if let Some((failure_at, failure)) = state.send_failure_at {
                if frame_index == failure_at {
                    return Err(failure);
                }
            }
            state.frames.push(samples.to_vec());
            Ok(())
        }

        fn poll_event(
            &mut self,
            _wait: Duration,
        ) -> Result<Option<crate::cloud_stt::CloudEvent>, CloudStreamFailure> {
            let mut state = self.state.lock().expect("fake cloud state");
            if !state.finalized
                && !state.disconnect_triggered
                && state
                    .disconnect_after_frames
                    .is_some_and(|boundary| state.frames.len() >= boundary)
            {
                state.disconnect_triggered = true;
                return Err(CloudStreamFailure::Disconnected);
            }
            let event = if state.finalized {
                state.post_finalize_events.pop_front()
            } else {
                state.pre_finalize_events.pop_front()
            };
            event.map_or(Ok(None), |event| event.map(Some))
        }

        fn finalize(&mut self) -> Result<(), CloudStreamFailure> {
            let mut state = self.state.lock().expect("fake cloud state");
            state.finalize_calls += 1;
            state.finalized = true;
            state.finalize_failure.map_or(Ok(()), Err)
        }
    }

    #[cfg(feature = "cloud-realtime")]
    fn cloud_plan() -> CloudRunPlan {
        use crate::modes::{CloudSttProvider, RequestedEngine, RunPlan, TranscriptionIntent};

        let mut settings = crate::settings::get_default_settings();
        let mode = settings.modes.first_mut().expect("default mode");
        mode.asr.requested_engine = RequestedEngine::DeepgramNova3;
        mode.asr.local_fallback_model_id = Some("frozen-fallback".to_string());
        let provider = settings
            .cloud_stt_provider_mut(CloudSttProvider::DeepgramNova3)
            .expect("default Deepgram provider");
        provider.consent_version = crate::settings::CLOUD_STT_CONSENT_VERSION;
        provider.audio_transfer_consent = true;
        provider.privacy_consent = true;
        provider.local_fallback_consent = true;

        RunPlan::for_intent(&settings, &TranscriptionIntent::ActiveMode)
            .expect("valid cloud plan")
            .cloud()
            .expect("cloud plan")
            .clone()
    }

    #[cfg(feature = "cloud-realtime")]
    fn run_fake_cloud(
        factory: Arc<FakeCloudTransportFactory>,
        frames: &[Vec<f32>],
    ) -> CloudStreamFinalization {
        run_fake_cloud_with_key(factory, frames, || {
            Ok(Zeroizing::new("test-key".to_string()))
        })
    }

    #[cfg(feature = "cloud-realtime")]
    fn run_fake_cloud_with_key(
        factory: Arc<FakeCloudTransportFactory>,
        frames: &[Vec<f32>],
        key_source: impl FnOnce() -> Result<Zeroizing<String>, CloudStreamFailure> + Send + 'static,
    ) -> CloudStreamFinalization {
        let router = Arc::new(StreamRouter::new());
        let lanes = router.open();
        let plan = cloud_plan();
        let (result_tx, result_rx) = mpsc::sync_channel(1);
        let worker_router = Arc::clone(&router);
        let worker_factory = Arc::clone(&factory);
        let worker = thread::spawn(move || {
            run_cloud_transport_session(
                lanes,
                worker_factory.as_ref(),
                &plan,
                Box::new(key_source),
                worker_router.as_ref(),
                |event, final_segments, interim| {
                    consume_cloud_event_with_preview(event, final_segments, interim, |_, _| {})
                },
                result_tx,
                &|| {},
            );
        });

        for frame in frames {
            router.feed(frame);
        }
        let route = router.take().expect("active cloud route");
        let (reply_tx, _reply_rx) = mpsc::channel();
        route
            .control_tx
            .send(StreamControl::Finalize(reply_tx))
            .expect("finalize cloud route");
        let finalization = result_rx
            .recv_timeout(Duration::from_secs(1))
            .expect("cloud finalization");
        worker.join().expect("cloud worker");
        finalization
    }

    #[test]
    fn first_speech_start_is_one_shot_and_cancellation_clears_it() {
        use std::sync::atomic::AtomicUsize;

        let router = StreamRouter::new();
        let starts = Arc::new(AtomicUsize::new(0));
        let first_starts = Arc::clone(&starts);
        router.arm_on_first_speech(move || {
            first_starts.fetch_add(1, Ordering::AcqRel);
        });

        assert_eq!(starts.load(Ordering::Acquire), 0);
        router.feed(&[0.25; STREAM_PREVIEW_FRAME_SAMPLES]);
        router.feed(&[0.25; STREAM_PREVIEW_FRAME_SAMPLES]);
        assert_eq!(starts.load(Ordering::Acquire), 1);

        let cancelled_starts = Arc::new(AtomicUsize::new(0));
        let cancelled_counter = Arc::clone(&cancelled_starts);
        router.arm_on_first_speech(move || {
            cancelled_counter.fetch_add(1, Ordering::AcqRel);
        });
        assert!(router.take().is_none());
        router.feed(&[0.25; STREAM_PREVIEW_FRAME_SAMPLES]);
        assert_eq!(cancelled_starts.load(Ordering::Acquire), 0);
    }

    #[test]
    fn a_pause_after_speech_finishes_only_the_latest_watch() {
        let router = StreamRouter::new();
        let (finished_tx, finished_rx) = mpsc::channel();
        let replaced_tx = finished_tx.clone();
        router.finish_at_pause(move || {
            let _ = replaced_tx.send("replaced");
        });
        router.finish_at_pause(move || {
            let _ = finished_tx.send("latest");
        });
        let spoke = Instant::now();
        for _ in 0..5 {
            router.feed(&[0.25; STREAM_PREVIEW_FRAME_SAMPLES]);
        }

        assert_eq!(
            finished_rx.recv_timeout(Duration::from_secs(5)),
            Ok("latest")
        );
        let paused = spoke.elapsed();
        assert!(paused >= PAUSE_AFTER_SPEECH && paused < PAUSE_BEFORE_SPEECH);
        assert!(finished_rx
            .recv_timeout(Duration::from_millis(200))
            .is_err());
    }

    #[test]
    fn an_ended_pause_watch_never_finishes() {
        let router = StreamRouter::new();
        let (finished_tx, finished_rx) = mpsc::channel();
        router.finish_at_pause(move || {
            let _ = finished_tx.send(());
        });
        router.end_pause_watch();
        router.feed(&[0.25; STREAM_PREVIEW_FRAME_SAMPLES]);

        assert_eq!(
            finished_rx.recv_timeout(Duration::from_secs(5)),
            Err(mpsc::RecvTimeoutError::Disconnected)
        );
    }

    fn smoothed_onset_and_continuation() -> (Vec<Vec<f32>>, Vec<f32>) {
        use crate::audio_toolkit::vad::{
            SmoothedVad, VadFrame, VoiceActivityDetector, VAD_ONSET_FRAMES, VAD_PREFILL_FRAMES,
            VAD_STREAMING_HANGOVER_FRAMES,
        };

        struct SignalVad;

        impl VoiceActivityDetector for SignalVad {
            fn push_frame<'a>(&'a mut self, frame: &'a [f32]) -> Result<VadFrame<'a>> {
                Ok(if frame[0] > 0.0 {
                    VadFrame::Speech(frame)
                } else {
                    VadFrame::Noise
                })
            }
        }

        let input: Vec<f32> = (0..18 * STREAM_PREVIEW_FRAME_SAMPLES)
            .map(|sample| {
                let amplitude =
                    f32::from(u16::try_from(sample + 1).expect("fixture sample fits u16"))
                        / 16_000.0;
                if sample < 15 * STREAM_PREVIEW_FRAME_SAMPLES {
                    -amplitude
                } else {
                    amplitude
                }
            })
            .collect();
        let mut vad = SmoothedVad::new(
            Box::new(SignalVad),
            VAD_PREFILL_FRAMES,
            VAD_STREAMING_HANGOVER_FRAMES,
            VAD_ONSET_FRAMES,
        );
        let mut packets = Vec::new();
        for frame in input.chunks(STREAM_PREVIEW_FRAME_SAMPLES) {
            if let VadFrame::Speech(pcm) = vad.push_frame(frame).expect("smoothed speech frame") {
                packets.push(pcm.to_vec());
            }
        }
        (packets, input[STREAM_PREVIEW_FRAME_SAMPLES..].to_vec())
    }

    #[test]
    fn local_speech_onset_is_received_before_finalize_and_live_audio_continues() {
        let (packets, expected) = smoothed_onset_and_continuation();
        assert_eq!(packets.len(), 2);
        assert_eq!(packets[0].len(), 7_680);
        let router = Arc::new(StreamRouter::new());
        let (lanes_tx, lanes_rx) = mpsc::sync_channel(1);
        let start_router = Arc::clone(&router);
        router.arm_on_first_speech(move || {
            lanes_tx
                .send(start_router.open())
                .expect("first speech opens local stream");
        });

        router.feed(&packets[0]);
        let mut lanes = lanes_rx
            .try_recv()
            .expect("first speech started local stream");
        let mut onset = Vec::new();
        for packet in lanes.audio_rx.try_iter() {
            onset.extend_from_slice(&packet);
        }
        assert_eq!(onset, expected[..7_680]);

        router.feed(&packets[1]);
        let route = router.take().expect("local stream remains open");
        let (reply_tx, _reply_rx) = mpsc::channel();
        route
            .control_tx
            .send(StreamControl::Finalize(reply_tx))
            .expect("finalize local stream");
        let StreamCmd::Feed(continuation) = lanes.recv().expect("live continuation") else {
            panic!("finalize overtook live continuation");
        };
        assert_eq!(&*continuation, &expected[7_680..]);
        assert!(matches!(
            lanes.recv().expect("finalize after live audio"),
            StreamCmd::Finalize(_)
        ));
        assert!(!router.preview_degraded());
    }

    #[test]
    fn aggregated_audio_preserves_partial_tail_and_order_before_finalize() {
        let router = StreamRouter::new();
        let mut lanes = router.open();
        let aggregated: Vec<f32> = (0_u16..1_097)
            .map(|sample| f32::from(sample) / 1_600.0)
            .collect();
        let continuation = vec![-0.75; 31];
        router.feed(&aggregated);
        router.feed(&continuation);
        let route = router.take().expect("active stream route");
        let (reply_tx, _reply_rx) = mpsc::channel();
        route
            .control_tx
            .send(StreamControl::Finalize(reply_tx))
            .expect("finalize after partial tail");

        let mut frames = Vec::new();
        loop {
            match lanes.recv().expect("audio before finalize") {
                StreamCmd::Feed(pcm) => frames.push(pcm.to_vec()),
                StreamCmd::Finalize(_) => break,
                StreamCmd::Cancel => panic!("stream unexpectedly cancelled"),
            }
        }
        assert_eq!(
            frames.iter().map(Vec::len).collect::<Vec<_>>(),
            [480, 480, 137, 31]
        );
        let received: Vec<f32> = frames.into_iter().flatten().collect();
        let expected: Vec<f32> = aggregated.into_iter().chain(continuation).collect();
        assert_eq!(received, expected);
        assert!(!router.preview_degraded());
    }

    #[test]
    fn preview_queue_overflow_preserves_finalize_order() {
        let router = StreamRouter::new();
        let mut lanes = router.open();
        let frame = vec![0.25; STREAM_PREVIEW_FRAME_SAMPLES];

        for _ in 0..STREAM_PREVIEW_QUEUE_CAPACITY {
            router.feed(&frame);
        }
        router.feed(&frame);

        assert!(router.preview_degraded());
        let route = router.take().expect("active stream route");
        let (reply_tx, _reply_rx) = mpsc::channel();
        route
            .control_tx
            .send(StreamControl::Finalize(reply_tx))
            .expect("lossless finalize control");

        for _ in 0..STREAM_PREVIEW_QUEUE_CAPACITY {
            assert!(matches!(
                lanes.recv().expect("queued frame"),
                StreamCmd::Feed(_)
            ));
        }
        assert!(matches!(
            lanes.recv().expect("finalize after queued frames"),
            StreamCmd::Finalize(_)
        ));
    }

    #[test]
    fn decoder_stall_bounds_preview_audio_memory() {
        let router = StreamRouter::new();
        let lanes = router.open();
        let audio: Vec<f32> = (0..STREAM_PREVIEW_QUEUE_SAMPLES * 4)
            .map(|sample| {
                rustfft::num_traits::ToPrimitive::to_f32(&sample)
                    .expect("fixture sample is exactly representable in f32")
            })
            .collect();

        router.feed(&audio);

        assert!(router.preview_degraded());
        let mut queued = Vec::new();
        for packet in lanes.audio_rx.try_iter() {
            queued.extend_from_slice(&packet);
        }
        let capacity_samples = STREAM_PREVIEW_QUEUE_CAPACITY * STREAM_PREVIEW_FRAME_SAMPLES;
        assert_eq!(queued, audio[..capacity_samples]);
        assert!(queued.len() <= STREAM_PREVIEW_QUEUE_SAMPLES);

        router.feed(&[0.75; STREAM_PREVIEW_FRAME_SAMPLES]);
        assert!(matches!(lanes.audio_rx.try_recv(), Err(mpsc::TryRecvError::Empty)));
    }

    /// A stream worker waits behind any other engine owner, such as a long
    /// import, before it can answer finalize. Finalize gives up on a worker
    /// still waiting, which then leaves without the engine, and waits for a
    /// worker that already holds it.
    #[test]
    fn finalize_abandons_a_stream_worker_still_waiting_for_the_engine() {
        let router = StreamRouter::new();
        let lanes = router.open();
        let route = router.take().expect("an open route");
        assert!(route.claim.abandon(), "finalize stops waiting");
        assert!(!lanes.claim.serve(), "the worker leaves without the engine");

        let lanes = router.open();
        assert!(lanes.claim.serve(), "the worker holds the engine");
        let route = router.take().expect("an open route");
        assert!(!route.claim.abandon(), "finalize waits for its answer");
    }

    #[test]
    fn ort_settings_fall_back_to_an_available_provider() {
        let provider = configured_ort_provider(OrtAcceleratorSetting::Auto);
        assert_eq!(provider, OrtProvider::Cpu);
        for unavailable in [
            OrtAcceleratorSetting::Cuda,
            OrtAcceleratorSetting::DirectMl,
            OrtAcceleratorSetting::Rocm,
        ] {
            assert_eq!(configured_ort_provider(unavailable), OrtProvider::Cpu);
        }
    }

    #[test]
    fn normal_hosts_preserve_every_transcribe_accelerator_setting() {
        for setting in [
            TranscribeAcceleratorSetting::Auto,
            TranscribeAcceleratorSetting::Cpu,
            TranscribeAcceleratorSetting::Gpu,
        ] {
            assert_eq!(effective_transcribe_accelerator(setting, false), setting);
        }
        assert_eq!(
            available_transcribe_accelerators(false),
            ["auto", "cpu", "gpu"]
        );
        assert_eq!(
            select_transcribe_backend_for_host(TranscribeAcceleratorSetting::Auto, false),
            Backend::Auto
        );
        assert_eq!(
            select_transcribe_backend_for_host(TranscribeAcceleratorSetting::Cpu, false),
            Backend::Cpu
        );
        assert_eq!(
            select_transcribe_backend_for_host(TranscribeAcceleratorSetting::Gpu, false),
            Backend::Auto
        );
        for kind in ["cpu", "accel", "metal", "cuda", "vulkan", "gpu"] {
            assert!(transcribe_device_allowed(kind, false));
        }
    }

    #[test]
    fn emulated_x64_on_arm64_forces_every_transcribe_setting_to_cpu() {
        for setting in [
            TranscribeAcceleratorSetting::Auto,
            TranscribeAcceleratorSetting::Cpu,
            TranscribeAcceleratorSetting::Gpu,
        ] {
            assert_eq!(
                effective_transcribe_accelerator(setting, true),
                TranscribeAcceleratorSetting::Cpu
            );
            assert_eq!(
                select_transcribe_backend_for_host(setting, true),
                Backend::Cpu
            );
        }
        assert_eq!(available_transcribe_accelerators(true), ["cpu"]);
        assert!(transcribe_device_allowed("cpu", true));
        assert!(transcribe_device_allowed("accel", true));
        for kind in ["metal", "cuda", "vulkan", "gpu", "unknown"] {
            assert!(!transcribe_device_allowed(kind, true));
        }
    }

    #[test]
    fn optional_text_transform_falls_back_to_raw_text_after_panic() {
        let raw = "原始轉錄。".to_string();
        let result = fail_open_text_transform(raw.clone(), |_| {
            panic!("simulated optional cleanup failure")
        });

        assert_eq!(result, raw);
    }

    #[test]
    fn prompted_whisper_corrects_spoken_forms_without_reapplying_honored_forms() {
        let settings = AppSettings {
            custom_words: vec![
                VocabularyEntry {
                    spoken: "north star".to_string(),
                    written: "Northstar".to_string(),
                },
                VocabularyEntry {
                    spoken: "color".to_string(),
                    written: "BrandColor".to_string(),
                },
            ],
            filler_word_removal_enabled: false,
            ..Default::default()
        };
        let asr = AsrPlan::from_settings(&settings);

        assert_eq!(
            post_process_transcription_text(
                "north starr north star Northstar color BrandColor".to_string(),
                &asr,
                Some(0),
                &OutputLanguageEvidence::Unknown,
                &[],
            ),
            "north starr Northstar Northstar BrandColor BrandColor",
        );
        assert_eq!(
            post_process_transcription_text(
                "north starr".to_string(),
                &asr,
                None,
                &OutputLanguageEvidence::Unknown,
                &[],
            ),
            "Northstar"
        );
    }

    #[test]
    fn literal_punctuation_then_british_spelling_then_vocabulary_is_deterministic() {
        let settings = AppSettings {
            custom_words: vec![
                VocabularyEntry {
                    spoken: "north star".to_string(),
                    written: "Northstar".to_string(),
                },
                VocabularyEntry {
                    spoken: "color".to_string(),
                    written: "BrandColor".to_string(),
                },
            ],
            english_spelling: EnglishSpelling::British,
            filler_word_removal_enabled: false,
            ..Default::default()
        };
        let mut asr = AsrPlan::from_settings(&settings);
        asr.literal_punctuation = true;
        let english = OutputLanguageEvidence::UserSelected("en-US".to_string());

        assert_eq!(
            post_process_transcription_text(
                "organize comma north star".to_string(),
                &asr,
                None,
                &english,
                &[],
            ),
            "organise, Northstar"
        );
        assert_eq!(
            post_process_transcription_text("color".to_string(), &asr, None, &english, &[]),
            "BrandColor"
        );
    }

    #[test]
    fn emoji_replacement_stays_off_without_an_explicit_toggle_even_for_code_text() {
        let disabled = AppSettings {
            emoji_replacements: vec![EmojiReplacement {
                spoken: "smiley face".to_string(),
                written: "🙂".to_string(),
            }],
            emoji_replacements_enabled: false,
            filler_word_removal_enabled: false,
            ..Default::default()
        };
        let source = "const smiley face = 1".to_string();
        assert_eq!(
            post_process_transcription_text(
                source.clone(),
                &AsrPlan::from_settings(&disabled),
                None,
                &OutputLanguageEvidence::Unknown,
                &[],
            ),
            source
        );

        let mut enabled = disabled;
        enabled.emoji_replacements_enabled = true;
        assert_eq!(
            post_process_transcription_text(
                "const smiley face = 1".to_string(),
                &AsrPlan::from_settings(&enabled),
                None,
                &OutputLanguageEvidence::Unknown,
                &[],
            ),
            "const 🙂 = 1"
        );
    }

    #[test]
    fn snippets_expand_after_vocabulary_and_before_emoji_replacement() {
        let settings = AppSettings {
            custom_words: vec![VocabularyEntry {
                spoken: "north star".to_string(),
                written: "Northstar".to_string(),
            }],
            snippets: vec![crate::snippets::Snippet {
                id: "one".to_string(),
                trigger: "northstar".to_string(),
                expansion: "the Northstar plan".to_string(),
                enabled: true,
                created_at: 0,
                updated_at: 0,
            }],
            emoji_replacements: vec![EmojiReplacement {
                spoken: "plan".to_string(),
                written: "📋".to_string(),
            }],
            emoji_replacements_enabled: true,
            filler_word_removal_enabled: false,
            ..Default::default()
        };

        assert_eq!(
            post_process_transcription_text(
                "north star".to_string(),
                &AsrPlan::from_settings(&settings),
                None,
                &OutputLanguageEvidence::Unknown,
                &[],
            ),
            "the Northstar 📋"
        );

        let mut disabled = settings;
        disabled.snippets_enabled = false;
        assert_eq!(
            post_process_transcription_text(
                "north star".to_string(),
                &AsrPlan::from_settings(&disabled),
                None,
                &OutputLanguageEvidence::Unknown,
                &[],
            ),
            "Northstar"
        );
    }

    #[test]
    fn spoken_edits_run_after_vocabulary_correction_and_before_snippets() {
        // The vocabulary entry is what turns the misheard phrase into the
        // command, so the command can only fire if spoken edits run after
        // correction. The snippet trigger is the command's own word, so it can
        // only stay unexpanded if spoken edits run before expansion.
        let settings = AppSettings {
            custom_words: vec![VocabularyEntry {
                spoken: "scratch back".to_string(),
                written: "scratch that".to_string(),
            }],
            snippets: vec![crate::snippets::Snippet {
                id: "one".to_string(),
                trigger: "that".to_string(),
                expansion: "THAT".to_string(),
                enabled: true,
                created_at: 0,
                updated_at: 0,
            }],
            spoken_edits_enabled: true,
            filler_word_removal_enabled: false,
            ..Default::default()
        };
        let english = OutputLanguageEvidence::UserSelected("en-US".to_string());

        assert_eq!(
            post_process_transcription_text(
                "Keep this. Drop this. Scratch back.".to_string(),
                &AsrPlan::from_settings(&settings),
                None,
                &english,
                &[],
            ),
            "Keep this."
        );

        // The roadmap's named false positive, through the whole pipeline.
        assert_eq!(
            post_process_transcription_text(
                "We should scratch that plan.".to_string(),
                &AsrPlan::from_settings(&settings),
                None,
                &english,
                &[],
            ),
            "We should scratch THAT plan."
        );

        // Gate off: the phrase is transcribed, and the snippet then expands the
        // word the command would have consumed — visible proof the stage was
        // skipped rather than reordered.
        let mut disabled = settings;
        disabled.spoken_edits_enabled = false;
        assert_eq!(
            post_process_transcription_text(
                "Keep this. Drop this. Scratch back.".to_string(),
                &AsrPlan::from_settings(&disabled),
                None,
                &english,
                &[],
            ),
            "Keep this. Drop this. scratch THAT."
        );
    }

    #[test]
    fn portuguese_transcription_does_not_use_english_ui_filler_words() {
        let settings = AppSettings {
            app_language: "en".to_string(),
            selected_language: "pt-BR".to_string(),
            ..Default::default()
        };
        let supported = languages(&["en", "pt"]);
        let evidence = resolve_output_language_evidence(
            &AsrPlan::from_settings(&settings),
            Some("pt"),
            &supported,
            false,
        );

        let result = post_process_transcription_text(
            "eu vi um carro".to_string(),
            &AsrPlan::from_settings(&settings),
            None,
            &evidence,
            &supported,
        );

        assert_eq!(
            evidence,
            OutputLanguageEvidence::UserSelected("pt".to_string())
        );
        assert_eq!(result, "eu vi um carro");
    }

    #[test]
    fn auto_language_without_detection_skips_gated_filler_removal() {
        let settings = AppSettings {
            selected_language: "auto".to_string(),
            ..Default::default()
        };
        let evidence = resolve_output_language_evidence(
            &AsrPlan::from_settings(&settings),
            None,
            &languages(&["en", "pt"]),
            false,
        );

        // Too short for a reliable text detection, so the gated "um" must
        // survive; the universal "uhm" is removed regardless.
        let result = post_process_transcription_text(
            "um uhm ok".to_string(),
            &AsrPlan::from_settings(&settings),
            None,
            &evidence,
            &languages(&["en", "pt"]),
        );

        assert_eq!(evidence, OutputLanguageEvidence::Unknown);
        assert_eq!(result, "um ok");
    }

    #[test]
    fn unknown_evidence_with_confident_text_detection_removes_gated_fillers() {
        let settings = AppSettings {
            selected_language: "auto".to_string(),
            ..Default::default()
        };

        let result = post_process_transcription_text(
            "um so the weather forecast said it would probably rain throughout the whole weekend"
                .to_string(),
            &AsrPlan::from_settings(&settings),
            None,
            &OutputLanguageEvidence::Unknown,
            &languages(&["en", "pt", "es", "de"]),
        );

        assert_eq!(
            result,
            "So the weather forecast said it would probably rain throughout the whole weekend"
        );
    }

    #[test]
    fn unknown_evidence_with_portuguese_text_preserves_um() {
        let settings = AppSettings {
            selected_language: "auto".to_string(),
            ..Default::default()
        };

        let result = post_process_transcription_text(
            "eu vi um carro na rua ontem de manhã quando fui ao mercado".to_string(),
            &AsrPlan::from_settings(&settings),
            None,
            &OutputLanguageEvidence::Unknown,
            &languages(&["en", "pt", "es", "de"]),
        );

        assert_eq!(
            result,
            "eu vi um carro na rua ontem de manhã quando fui ao mercado"
        );
    }

    #[test]
    fn model_detected_language_upgrades_unknown_evidence_only() {
        assert_eq!(
            with_model_detected_language(OutputLanguageEvidence::Unknown, Some("en".to_string())),
            OutputLanguageEvidence::ModelDetected("en".to_string())
        );
        assert_eq!(
            with_model_detected_language(OutputLanguageEvidence::Unknown, Some("auto".to_string())),
            OutputLanguageEvidence::Unknown
        );
        assert_eq!(
            with_model_detected_language(OutputLanguageEvidence::Unknown, None),
            OutputLanguageEvidence::Unknown
        );
        assert_eq!(
            with_model_detected_language(
                OutputLanguageEvidence::UserSelected("pt".to_string()),
                Some("en".to_string())
            ),
            OutputLanguageEvidence::UserSelected("pt".to_string())
        );
    }

    #[test]
    fn auto_language_uses_single_language_model_as_evidence() {
        let settings = AppSettings {
            selected_language: "auto".to_string(),
            ..Default::default()
        };

        let evidence = resolve_output_language_evidence(
            &AsrPlan::from_settings(&settings),
            None,
            &languages(&["en"]),
            false,
        );

        assert_eq!(
            evidence,
            OutputLanguageEvidence::ModelConstrained("en".to_string())
        );
    }

    #[test]
    fn unsupported_explicit_language_uses_model_fallback_as_evidence() {
        let settings = AppSettings {
            selected_language: "pt".to_string(),
            ..Default::default()
        };

        let evidence = resolve_output_language_evidence(
            &AsrPlan::from_settings(&settings),
            Some("en"),
            &languages(&["en", "de"]),
            false,
        );

        assert_eq!(
            evidence,
            OutputLanguageEvidence::ModelConstrained("en".to_string())
        );
    }

    #[test]
    fn ignored_user_language_is_not_output_evidence() {
        let settings = AppSettings {
            // Parakeet V3 ignores language hints and auto-detects even when a
            // selection from the previously active model remains persisted.
            selected_language: "en".to_string(),
            ..Default::default()
        };
        let supported = languages(&["en", "de", "pt"]);

        let evidence = resolve_output_language_evidence(
            &AsrPlan::from_settings(&settings),
            None,
            &supported,
            false,
        );
        assert_eq!(evidence, OutputLanguageEvidence::Unknown);

        let result = post_process_transcription_text(
            "eu vi um carro".to_string(),
            &AsrPlan::from_settings(&settings),
            None,
            &evidence,
            &supported,
        );
        assert_eq!(result, "eu vi um carro");
    }

    #[test]
    fn unapplied_transcribe_cpp_language_is_not_output_evidence() {
        let settings = AppSettings {
            selected_language: "en".to_string(),
            ..Default::default()
        };
        let supported = languages(&[]);
        let plan = transcribe_cpp_run_plan(false, "en", &supported, false);

        assert_eq!(plan.language, None);
        assert_eq!(
            resolve_output_language_evidence(
                &AsrPlan::from_settings(&settings),
                plan.language.as_deref(),
                &supported,
                false,
            ),
            OutputLanguageEvidence::Unknown
        );
    }

    #[test]
    fn translated_output_is_treated_as_english() {
        let settings = AppSettings {
            selected_language: "pt".to_string(),
            ..Default::default()
        };

        let evidence = resolve_output_language_evidence(
            &AsrPlan::from_settings(&settings),
            Some("pt"),
            &languages(&["en", "pt"]),
            true,
        );

        assert_eq!(evidence, OutputLanguageEvidence::TranslatedToEnglish);
    }

    /// A bare hesitation is removed when filler cleanup is enabled.
    #[test]
    fn a_bare_hesitation_is_removed_from_the_delivered_transcript() {
        let settings = AppSettings {
            filler_word_removal_enabled: true,
            ..AppSettings::default()
        };
        let asr = AsrPlan::from_settings(&settings);
        let english = OutputLanguageEvidence::UserSelected("en-US".to_string());

        let raw = "Um.".to_string();
        let delivered =
            post_process_transcription_text(raw, &asr, None, &english, &languages(&["en"]));

        assert_eq!(delivered, "", "filler removal empties a bare hesitation");
    }

    /// Filler removal runs before every pass that authors text, and this is the
    /// dependency that decides it: `apply_literal_punctuation` turns dictated
    /// punctuation words into punctuation, so with filler removal at the tail
    /// it saw `a um, b` and took the comma away with the word — `a um comma b`
    /// delivered as `a b`, losing punctuation the user asked for out loud. From
    /// the head it sees `um` and `comma` as the two tokens actually spoken.
    ///
    /// The second case is the class this reorder was made for: a replacement's
    /// written form is text the pipeline authored, and rescanning it for
    /// fillers deleted a word the user never spoke.
    ///
    /// Both directions are asserted, so reordering this pipeline back fails
    /// here rather than in someone's dictation. Note what is deliberately NOT
    /// claimed: pass order protects text the pipeline *authored*, and a filler
    /// the recogniser itself produced is still removed. Whether a given token
    /// counts as a filler at all is the built-in list's business
    /// (`audio_toolkit::text::gated_filler_words_for_language`), which is where
    /// the other half of the `Ha Long Bay` defect was fixed. Neither half is
    /// sufficient alone.
    #[test]
    fn filler_removal_precedes_the_passes_that_author_text() {
        let settings = AppSettings {
            filler_word_removal_enabled: true,
            replacements_enabled: true,
            replacements_rules: vec![crate::settings::ReplacementRule {
                spoken: "amei".to_string(),
                written: "Ah Mei".to_string(),
                enabled: true,
            }],
            snippets: vec![crate::snippets::Snippet {
                id: "one".to_string(),
                trigger: "signoff".to_string(),
                expansion: "Yours, Ah Mei".to_string(),
                enabled: true,
                created_at: 0,
                updated_at: 0,
            }],
            ..AppSettings::default()
        };
        let mut asr = AsrPlan::from_settings(&settings);
        asr.literal_punctuation = true;
        let english = OutputLanguageEvidence::UserSelected("en-US".to_string());
        let deliver = |raw: &str| {
            post_process_transcription_text(
                raw.to_string(),
                &asr,
                None,
                &english,
                &languages(&["en"]),
            )
        };

        // Dictated punctuation survives a filler spoken beside it.
        assert_eq!(deliver("a um comma b"), "a, b");
        assert_eq!(deliver("hello um period"), "hello.");
        // And a filler is still removed there, so this is not just literal
        // punctuation winning: the same input without the filler agrees.
        assert_eq!(deliver("a comma b"), "a, b");

        // A written form is not rescanned for fillers, and `Ah Mei` is the
        // shape that proves it: `ah` is on the gated English list, so filler
        // removal at the tail deletes it and these two assertions are what
        // fail. `Ha Long Bay` was the reported defect, but `ha` has since left
        // the list, so a written form carrying it can no longer fail in either
        // order - the fixture has to use a token the list still gates.
        assert_eq!(deliver("amei is a singer"), "Ah Mei is a singer");
        // The same for a snippet expansion, which is authored two passes later.
        assert_eq!(deliver("signoff"), "Yours, Ah Mei");

        // A literal mention of a punctuation word is still left alone.
        assert_eq!(deliver("the word comma itself"), "the word comma itself");
    }

    /// `BatchDecode::untimed` never sees post-processing, so its flag is just
    /// the emptiness of the text it carries.
    #[test]
    fn an_untimed_decode_reports_whether_it_carries_text() {
        assert!(!BatchDecode::untimed(String::new()).model_produced_text);
        assert!(!BatchDecode::untimed("  \t\n".to_string()).model_produced_text);
        assert!(BatchDecode::untimed("Test.".to_string()).model_produced_text);
    }

    #[test]
    fn a_decode_that_only_repeats_its_vocabulary_prompt_heard_nothing() {
        for (text, prompt, heard) in [
            ("Sona.", Some("Sona"), false),
            (" sona Sona ", Some("Sona"), false),
            ("Sona, Fennel, Tauri.", Some("Sona, Fennel, Tauri"), false),
            ("Sona.", Some("Sona, Fennel, Tauri"), false),
            ("  ", Some("Sona"), false),
            ("", None, false),
            ("Sona.", None, true),
            ("Sona is ready.", Some("Sona"), true),
            ("Fennel.", Some("Sona, Fennel, Tauri"), true),
            ("Thank you.", Some("Sona"), true),
        ] {
            assert_eq!(
                model_heard_text(text, prompt),
                heard,
                "{text:?} prompted with {prompt:?}"
            );
        }
    }

    fn segment(t0_ms: i64, t1_ms: i64, text: &str) -> transcribe_cpp::Segment {
        transcribe_cpp::Segment {
            t0_ms,
            t1_ms,
            text: text.to_owned(),
            ..Default::default()
        }
    }

    #[test]
    fn a_window_that_heard_only_its_prompt_is_decoded_again_and_spliced_in_order() {
        let recovery = SpanRecovery::new(
            Some("Sona".to_owned()),
            &RunOptions::default(),
            NoSpeechCheck::Published,
            None,
            SpeechEvidence::Detected,
        );
        let first_window_lost = Transcript {
            segments: vec![
                segment(0, 29_980, " Sona"),
                segment(30_000, 32_500, " so any deliveries need to be rescheduled."),
                segment(
                    35_760,
                    39_840,
                    " Finally, the new hire starts next Tuesday.",
                ),
                segment(32_600, 33_400, " Sona."),
            ],
            ..Default::default()
        };
        assert_eq!(
            lost_spans(&recovery.heard_spans(&first_window_lost), 40_150),
            vec![0..30_000]
        );
        let recovered = [RecoveredSpan {
            span: 0..30_000,
            text: " Okay, here is the plan for this week.".to_owned(),
        }];
        assert_eq!(
            splice_recovered(&first_window_lost, &recovered),
            "Okay, here is the plan for this week. so any deliveries need to be rescheduled. Sona. Finally, the new hire starts next Tuesday."
        );

        let nothing_heard = Transcript {
            segments: vec![segment(0, 13_880, " Sona.")],
            ..Default::default()
        };
        assert_eq!(
            lost_spans(&recovery.heard_spans(&nothing_heard), 3_500),
            vec![0..3_500]
        );
        assert_eq!(lost_spans(&[], 3_500), vec![0..3_500]);

        let short_pauses = Transcript {
            segments: vec![
                segment(0, 4_000, " Please send the contract."),
                segment(8_500, 12_000, " And remind Maria."),
            ],
            ..Default::default()
        };
        assert!(lost_spans(&recovery.heard_spans(&short_pauses), 15_000).is_empty());
    }

    /// Without voice detection, a pause decoded again without the prompt turns
    /// into the phrases whisper writes over silence, so only a stretch whose
    /// words the prompt replaced is decoded again. With speech detected, every
    /// stretch that heard nothing is.
    #[test]
    fn without_voice_detection_only_a_stretch_written_over_by_the_prompt_is_decoded_again() {
        let first_window_lost = Transcript {
            segments: vec![
                segment(0, 29_980, " Sona"),
                segment(30_000, 32_500, " so any deliveries need to be rescheduled."),
            ],
            ..Default::default()
        };
        let long_pause = Transcript {
            segments: vec![
                segment(0, 4_000, " Please send the contract."),
                segment(10_000, 12_000, " And remind Maria."),
            ],
            ..Default::default()
        };
        let only_the_prompt = Transcript {
            segments: vec![segment(0, 13_880, " Sona.")],
            ..Default::default()
        };
        for (speech, expected) in [
            (SpeechEvidence::Unknown, [vec![0..30_000], vec![], vec![]]),
            (
                SpeechEvidence::Detected,
                [vec![0..30_000], vec![4_000..10_000], vec![0..15_000]],
            ),
        ] {
            let recovery = SpanRecovery::new(
                Some("Sona".to_owned()),
                &RunOptions::default(),
                NoSpeechCheck::Published,
                None,
                speech,
            );
            assert_eq!(
                [
                    recovery.spans_to_redo(&first_window_lost, 32_500),
                    recovery.spans_to_redo(&long_pause, 12_000),
                    recovery.spans_to_redo(&only_the_prompt, 15_000),
                ],
                expected,
                "{speech:?}"
            );
        }
    }

    /// Whisper primes only the first 30 s chunk with the prompt, so a longer
    /// decode, or one partly decoded again without the prompt, gets fuzzy
    /// correction for every entry.
    #[test]
    fn only_a_decode_whisper_primed_throughout_counts_as_prompted() {
        let prompt = VocabularyPrompt {
            text: "Bravo, Charlie".to_owned(),
            first_entry: 1,
        };
        assert_eq!(
            vocabulary_prompted_from(Some(&prompt), false, 20 * 16_000),
            Some(1)
        );
        assert_eq!(
            vocabulary_prompted_from(Some(&prompt), false, 40 * 16_000),
            None
        );
        assert_eq!(
            vocabulary_prompted_from(Some(&prompt), true, 20 * 16_000),
            None
        );
        assert_eq!(vocabulary_prompted_from(None, false, 20 * 16_000), None);
    }

    #[test]
    fn only_a_phrase_whisper_writes_over_silence_reads_as_silence() {
        for (text, silence) in [
            ("Thank you.", true),
            (" thanks for watching!", true),
            (
                "Thanks for watching please subscribe and hit that like button....",
                true,
            ),
            (".", true),
            ("So", true),
            ("Thank you, Maria.", false),
            ("So we ship Friday.", false),
            ("Sona", false),
        ] {
            assert_eq!(is_whisper_silence_phrase(text), silence, "{text:?}");
        }
    }

    const SPOKEN_PLAN: &str = "Okay so here is the plan for this week. First, the quarterly budget review moves to Thursday afternoon, and Maria will send the draft numbers to the finance team before noon on Wednesday. Second, the vendor contract still needs a signature, so Jordan is going to call their legal team tomorrow morning and push for a final version by Friday. Third, we are pausing the mobile redesign until the research interviews are finished, which should be about two weeks from now. Also, please remember that the office is closed on Monday for the holiday, so any deliveries need to be rescheduled. Finally, the new hire starts next Tuesday, and Priya will run the onboarding session at ten in the morning in the large conference room.";

    /// `text` as macOS says it in Samantha's voice, at 16 kHz.
    fn said_speech(dir: &std::path::Path, text: &str) -> Vec<f32> {
        let aiff = dir.join("speech.aiff");
        let wav = dir.join("speech.wav");
        let said = std::process::Command::new("say")
            .args(["-v", "Samantha", "-o"])
            .arg(&aiff)
            .arg(text)
            .status()
            .expect("say runs");
        assert!(said.success());
        let converted = std::process::Command::new("afconvert")
            .args(["-f", "WAVE", "-d", "LEI16@16000", "-c", "1"])
            .arg(&aiff)
            .arg(&wav)
            .status()
            .expect("afconvert runs");
        assert!(converted.success());
        hound::WavReader::open(&wav)
            .expect("the converted speech opens")
            .into_samples::<i16>()
            .map(|sample| f32::from(sample.expect("a sample")) / 32_768.0)
            .collect()
    }

    /// About 40 s of synthetic speech 9 dB under steady pink noise at the
    /// level of a real office room, the mix where a "Sona" prompt made
    /// whisper-large-v3-turbo write only "Sona" for the first 30 s window.
    fn noisy_multi_window_speech(dir: &std::path::Path) -> Vec<f32> {
        let speech = said_speech(dir, SPOKEN_PLAN);
        assert!(speech.len() > 35 * 16_000, "the speech spans two windows");

        let noise = pink_noise(speech.len());
        let noise_gain = 0.02 / rms(&noise);
        let speech_gain = 0.02 * 10_f32.powf(-9.0 / 20.0) / rms(&speech);
        speech
            .iter()
            .zip(&noise)
            .map(|(speech, noise)| speech * speech_gain + noise * noise_gain)
            .collect()
    }

    /// Steady pink noise from a fixed seed.
    fn pink_noise(samples: usize) -> Vec<f32> {
        let mut state = 0x2545_f491_4f6c_dd1d_u64;
        let mut pink = [0.0_f32; 7];
        (0..samples)
            .map(|_| {
                state ^= state << 13;
                state ^= state >> 7;
                state ^= state << 17;
                let high = u16::try_from(state >> 48).expect("the top 16 bits");
                let low = u8::try_from((state >> 40) & 0xff).expect("the next 8 bits");
                let white = (f32::from(high) * 256.0 + f32::from(low)) / 16_777_216.0 * 2.0 - 1.0;
                pink[0] = 0.99886 * pink[0] + white * 0.055_517_9;
                pink[1] = 0.99332 * pink[1] + white * 0.075_075_9;
                pink[2] = 0.969 * pink[2] + white * 0.153_852;
                pink[3] = 0.8665 * pink[3] + white * 0.310_485_6;
                pink[4] = 0.55 * pink[4] - white * 0.532_952_2;
                pink[5] = -0.7616 * pink[5] - white * 0.016_898;
                let sample = pink[..6].iter().sum::<f32>() + pink[6] + white * 0.5362;
                pink[6] = white * 0.115_926;
                sample
            })
            .collect()
    }

    fn rms(samples: &[f32]) -> f32 {
        let (sum, count) = samples
            .iter()
            .fold((0.0_f32, 0.0_f32), |(sum, count), sample| {
                (sum + sample * sample, count + 1.0)
            });
        (sum / count).sqrt()
    }

    fn test_whisper_model() -> Model {
        let model_path = std::env::var("SONA_WHISPER_MODEL")
            .expect("SONA_WHISPER_MODEL names a whisper model file");
        Model::load_with(std::path::Path::new(&model_path), &ModelOptions::default())
            .expect("the whisper model loads")
    }

    #[test]
    #[ignore = "decodes synthetic speech with the whisper model SONA_WHISPER_MODEL names; needs macOS say"]
    fn a_noisy_first_window_lost_to_the_prompt_is_decoded_again() {
        let dir = tempfile::tempdir().expect("a temporary directory");
        let audio = noisy_multi_window_speech(dir.path());
        let model = test_whisper_model();
        let mut session = model.session().expect("a whisper session");
        let prompt = vocabulary_initial_prompt(
            &[VocabularyEntry {
                spoken: "Sona".to_owned(),
                written: "Sona".to_owned(),
            }],
            |prompt| whisper_prompt_fits(&model, prompt),
        )
        .expect("a one-entry prompt fits")
        .text;
        let options = RunOptions {
            family: whisper_run_extension(
                Some(prompt.clone()),
                NoSpeechCheck::for_model(&model),
                Some(SAMPLING_SEED),
            ),
            ..Default::default()
        };
        // Dictation with voice detection on, and every decode without it:
        // imports, chat voice, dictation with voice detection off.
        for speech in [SpeechEvidence::Detected, SpeechEvidence::Unknown] {
            let recovery = SpanRecovery::new(
                Some(prompt.clone()),
                &options,
                NoSpeechCheck::for_model(&model),
                Some(SAMPLING_SEED),
                speech,
            );
            let text = transcribe_cpp_window(
                &mut session,
                &audio,
                &options,
                Some(&recovery),
                &mut None,
                None,
                3,
            )
            .expect("the window decodes")
            .to_lowercase();
            assert!(
                text.contains("quarterly budget") && !text.starts_with("sona"),
                "{speech:?}: the prompt stands in for the first window's words: {text}"
            );
            assert!(
                text.contains("conference room"),
                "{speech:?}: the last window's words are missing: {text}"
            );
        }
    }

    /// What whisper writes, unprompted, over a short clip of silence or room
    /// noise that voice detection heard no speech in reads as silence.
    #[test]
    #[ignore = "decodes silence with the whisper model SONA_WHISPER_MODEL names"]
    fn whisper_writes_only_silence_phrases_over_a_clip_without_speech() {
        let model = test_whisper_model();
        let mut session = model.session().expect("a whisper session");
        let options = RunOptions {
            family: whisper_run_extension(
                None,
                NoSpeechCheck::for_model(&model),
                Some(SAMPLING_SEED),
            ),
            ..Default::default()
        };
        let noise = pink_noise(10 * 16_000);
        let gain = 0.02 / rms(&noise);
        for (clip, audio) in [
            ("silence", vec![0.0; 10 * 16_000]),
            (
                "room noise",
                noise.iter().map(|sample| sample * gain).collect(),
            ),
        ] {
            let text = session
                .run(&audio, &options)
                .expect("the clip decodes")
                .text;
            assert!(is_whisper_silence_phrase(&text), "{clip}: {text:?}");
        }
    }

    /// Room noise that voice detection forwarded: the prompted decode writes
    /// only its prompt, and the decode without it writes no words or only a
    /// phrase whisper writes over silence. Neither is something said.
    #[test]
    #[ignore = "decodes room noise with the whisper model SONA_WHISPER_MODEL names"]
    fn room_noise_decoded_again_without_the_prompt_still_heard_nothing() {
        let model = test_whisper_model();
        let mut session = model.session().expect("a whisper session");
        let prompt = vocabulary_initial_prompt(
            &[VocabularyEntry {
                spoken: "Sona".to_owned(),
                written: "Sona".to_owned(),
            }],
            |prompt| whisper_prompt_fits(&model, prompt),
        )
        .expect("a one-entry prompt fits")
        .text;
        let options = RunOptions {
            family: whisper_run_extension(
                Some(prompt.clone()),
                NoSpeechCheck::for_model(&model),
                Some(SAMPLING_SEED),
            ),
            ..Default::default()
        };
        let noise = pink_noise(10 * 16_000);
        let gain = 0.02 / rms(&noise);
        let audio: Vec<f32> = noise.iter().map(|sample| sample * gain).collect();
        let recovery = SpanRecovery::new(
            Some(prompt.clone()),
            &options,
            NoSpeechCheck::for_model(&model),
            Some(SAMPLING_SEED),
            SpeechEvidence::Detected,
        );
        let text = transcribe_cpp_window(
            &mut session,
            &audio,
            &options,
            Some(&recovery),
            &mut None,
            None,
            3,
        )
        .expect("the noise decodes");
        assert!(!model_heard_text(&text, Some(&prompt)), "{text:?}");
    }

    /// A vocabulary too long for whisper's prompt is cut to its last whole
    /// entries, which whisper keeps in full.
    #[test]
    #[ignore = "tokenizes with the whisper model SONA_WHISPER_MODEL names"]
    fn a_long_vocabulary_prompt_keeps_whole_entries_whisper_keeps() {
        let model = test_whisper_model();
        let entries: Vec<VocabularyEntry> = (1..=80)
            .map(|n| VocabularyEntry {
                spoken: format!("kestrel {n}"),
                written: format!("Kestrel Project {n}"),
            })
            .collect();
        let prompt =
            vocabulary_initial_prompt(&entries, |prompt| whisper_prompt_fits(&model, prompt))
                .expect("the last entries fit");
        let tokens = model
            .tokenize(&format!(" {}", prompt.text))
            .expect("the prompt tokenizes")
            .len();
        assert!(tokens <= WHISPER_PROMPT_TOKENS, "{tokens} tokens");
        assert!(
            prompt.first_entry > 0,
            "80 entries fit whole: {tokens} tokens"
        );
        assert!(
            prompt
                .text
                .starts_with(&format!("{}, ", entries[prompt.first_entry].written))
                && prompt.text.ends_with("Kestrel Project 80"),
            "{}",
            prompt.text
        );
    }

    /// A minute and a half of clear speech keeps its words through Canary,
    /// which drops most of them when it decodes that much in one pass.
    #[test]
    #[ignore = "decodes synthetic speech with the Canary model SONA_CANARY_MODEL names; needs macOS say"]
    fn canary_keeps_the_words_of_a_long_capture() {
        let dir = tempfile::tempdir().expect("a temporary directory");
        let audio = said_speech(dir.path(), &format!("{SPOKEN_PLAN} {SPOKEN_PLAN}"));
        let model_path = std::env::var("SONA_CANARY_MODEL")
            .expect("SONA_CANARY_MODEL names a Canary model file");
        let model = Model::load_with(std::path::Path::new(&model_path), &ModelOptions::default())
            .expect("the Canary model loads");
        let mut session = model.session().expect("a Canary session");
        let options = RunOptions {
            language: Some("en".to_owned()),
            ..Default::default()
        };
        let max_samples =
            transcribe_cpp_window_samples(&session, audio.len()).expect("the session's limits");
        let text = transcribe_windows(&audio, max_samples, |window| {
            transcribe_cpp_window(&mut session, window, &options, None, &mut None, None, 3)
        })
        .expect("the speech decodes");
        let said = 2 * SPOKEN_PLAN.split_whitespace().count();
        let heard = text.split_whitespace().count();
        assert!(heard * 10 >= said * 9, "{heard} of {said} words: {text}");
    }

    fn a_resident_cpu_engine() -> (EngineBuild, EngineSlot) {
        let session = test_whisper_model().session().expect("a whisper session");
        let on_the_cpu = EngineBuild {
            model_id: "test-whisper".to_owned(),
            transcribe_accelerator: TranscribeAcceleratorSetting::Cpu,
            transcribe_gpu_device: None,
            ort_accelerator: OrtAcceleratorSetting::Auto,
        };
        let slot = EngineSlot::Resident(on_the_cpu.clone(), LoadedEngine::TranscribeCpp(session));
        (on_the_cpu, slot)
    }

    /// While a decode holds the engine the slot keeps its build, so a
    /// dictation starting meanwhile finds the model loaded and starts no
    /// second load.
    #[test]
    #[ignore = "loads the whisper model SONA_WHISPER_MODEL names"]
    fn a_leased_engine_still_reads_as_loaded() {
        let (on_the_cpu, mut slot) = a_resident_cpu_engine();

        let engine = slot.lease(&on_the_cpu).expect("the resident engine");
        assert_eq!(
            slot.build(),
            Some(&on_the_cpu),
            "a leased engine reads as loaded"
        );
        assert!(slot.lease(&on_the_cpu).is_none(), "one owner at a time");
        slot.put_back(engine);
        assert!(slot.serves(&on_the_cpu));
    }

    /// A plan naming another accelerator is not served by the resident build,
    /// so a changed setting reloads at the next use of any kind.
    #[test]
    #[ignore = "loads the whisper model SONA_WHISPER_MODEL names"]
    fn a_changed_accelerator_is_not_served_by_the_resident_engine() {
        let (on_the_cpu, mut slot) = a_resident_cpu_engine();
        let on_the_gpu = EngineBuild {
            transcribe_accelerator: TranscribeAcceleratorSetting::Auto,
            ..on_the_cpu.clone()
        };

        assert!(!slot.serves(&on_the_gpu), "a changed accelerator reloads");
        assert!(slot.lease(&on_the_gpu).is_none());
        assert!(slot.serves(&on_the_cpu), "a refused lease keeps the engine");
    }

    #[test]
    fn a_meeting_chunk_of_only_vocabulary_words_repeats_only_vocabulary() {
        let vocabulary = [
            VocabularyEntry {
                spoken: "Sona".to_string(),
                written: "Sona".to_string(),
            },
            VocabularyEntry {
                spoken: "north star".to_string(),
                written: "Northstar".to_string(),
            },
        ];
        for (text, only_vocabulary) in [
            ("Sona Sona", true),
            ("Northstar, north star. sona", true),
            ("Sona is ready.", false),
            ("  ", false),
        ] {
            assert_eq!(
                repeats_only_vocabulary(text, &vocabulary),
                only_vocabulary,
                "{text:?}"
            );
        }
    }

    /// Sona sets two whisper decode fields, the vocabulary prompt and the
    /// no-speech threshold its model needs, and defers every other threshold
    /// to transcribe-cpp's own recipe. See `whisper_run_extension` and
    /// `NoSpeechCheck::for_model` for the measurements behind that; this pins
    /// the decision so a future edit has to argue with the evidence rather
    /// than quietly re-tune the decoder.
    #[test]
    fn the_whisper_extension_carries_the_prompt_and_the_no_speech_check() {
        assert_eq!(
            whisper_run_extension(None, NoSpeechCheck::Published, None),
            None
        );

        let Some(RunExtension::Whisper(options)) = whisper_run_extension(
            Some("Sona, Tauri.".to_string()),
            NoSpeechCheck::Published,
            None,
        ) else {
            panic!("a prompt must produce a whisper run extension");
        };
        assert_eq!(options.initial_prompt.as_deref(), Some("Sona, Tauri."));
        assert_eq!(options.no_speech_thold, None);
        assert_eq!(options.logprob_thold, None);
        assert_eq!(options.compression_ratio_thold, None);
        assert_eq!(options.temperature, None);
        assert_eq!(options.temperature_inc, None);

        let threshold = |no_speech: NoSpeechCheck| {
            let Some(RunExtension::Whisper(options)) = whisper_run_extension(None, no_speech, None)
            else {
                panic!("{no_speech:?} must produce a whisper run extension");
            };
            assert_eq!(options.initial_prompt, None);
            assert_eq!(options.logprob_thold, None);
            assert_eq!(options.compression_ratio_thold, None);
            assert_eq!(options.temperature, None);
            assert_eq!(options.temperature_inc, None);
            options.no_speech_thold
        };
        assert!(
            threshold(NoSpeechCheck::LogProbabilityOnly).is_some_and(|value| value < 0.0),
            "large-v3-turbo scores no speech at 0.000, so the check must sit below it"
        );
        assert!(
            threshold(NoSpeechCheck::Off).is_some_and(|value| value > 1.0),
            "the check left off must sit above every score"
        );
    }

    #[test]
    fn transcribe_cpp_run_plan_maps_chinese_variants() {
        let plan = transcribe_cpp_run_plan(false, "zh-Hant", &languages(&["zh"]), true);

        assert!(matches!(plan.task, Task::Transcribe));
        assert_eq!(plan.language.as_deref(), Some("zh"));
        assert_eq!(plan.target_language, None);
    }

    #[test]
    fn transcribe_cpp_run_plan_skips_english_translation() {
        let plan = transcribe_cpp_run_plan(true, "en", &languages(&["en", "es"]), true);

        assert!(matches!(plan.task, Task::Transcribe));
        assert_eq!(plan.language.as_deref(), Some("en"));
        assert_eq!(plan.target_language, None);
    }

    #[test]
    fn transcribe_cpp_run_plan_translates_supported_non_english() {
        let plan = transcribe_cpp_run_plan(true, "es", &languages(&["en", "es"]), true);

        assert!(matches!(plan.task, Task::Translate));
        assert_eq!(plan.language.as_deref(), Some("es"));
        assert_eq!(plan.target_language.as_deref(), Some("en"));
    }

    #[test]
    fn transcribe_cpp_run_plan_requires_model_translation_support() {
        let plan = transcribe_cpp_run_plan(true, "es", &languages(&["en", "es"]), false);

        assert!(matches!(plan.task, Task::Transcribe));
        assert_eq!(plan.language.as_deref(), Some("es"));
        assert_eq!(plan.target_language, None);
    }

    #[cfg(feature = "cloud-realtime")]
    #[test]
    fn stream_engine_event_encodes_cloud_and_local_fallback() {
        assert_eq!(
            serde_json::to_value(StreamEngineEvent {
                engine: StreamEngine::Cloud,
            })
            .expect("cloud event JSON"),
            serde_json::json!({ "engine": "cloud" })
        );
        assert_eq!(
            serde_json::to_value(StreamEngineEvent {
                engine: StreamEngine::LocalFallback,
            })
            .expect("fallback event JSON"),
            serde_json::json!({ "engine": "local_fallback" })
        );
    }

    #[cfg(feature = "cloud-realtime")]
    #[test]
    fn cloud_speech_onset_and_partial_tail_keep_the_stream_live() {
        use crate::cloud_stt::{CloudEvent, CloudWord};

        let state = Arc::new(Mutex::new(FakeCloudTransportState {
            pre_finalize_events: VecDeque::from([Ok(CloudEvent::Interim {
                text: "provider interim".to_string(),
                words: Vec::new(),
            })]),
            post_finalize_events: VecDeque::from([
                Ok(CloudEvent::Final {
                    text: "provider final".to_string(),
                    words: vec![CloudWord {
                        text: "provider".to_string(),
                        start: Duration::from_millis(0),
                        end: Duration::from_millis(250),
                        speaker: None,
                    }],
                }),
                Ok(CloudEvent::Closed),
            ]),
            ..Default::default()
        }));
        let factory = Arc::new(FakeCloudTransportFactory {
            state: Arc::clone(&state),
        });
        let (mut frames, mut expected) = smoothed_onset_and_continuation();
        let tail = vec![-0.25; 137];
        frames.push(tail.clone());
        expected.extend(tail);

        let finalization = run_fake_cloud(factory, &frames);

        assert_eq!(
            finalization,
            CloudStreamFinalization::Final("provider final".to_string())
        );
        let state = state.lock().expect("fake cloud state");
        assert_eq!(state.connects, 1);
        assert_eq!(state.finalize_calls, 1);
        assert!(state
            .frames
            .iter()
            .all(|frame| frame.len() <= STREAM_PREVIEW_FRAME_SAMPLES));
        assert_eq!(
            state.frames.iter().flatten().copied().collect::<Vec<_>>(),
            expected
        );
    }

    #[cfg(feature = "cloud-realtime")]
    #[test]
    fn cloud_disconnect_maps_to_a_failed_finalization_at_every_frame_boundary() {
        let frames = vec![vec![0.1], vec![0.2], vec![0.3]];

        for boundary in 0..=frames.len() {
            let mut fake = FakeCloudTransportState::default();
            if boundary == 0 {
                fake.send_failure_at = Some((0, CloudStreamFailure::Disconnected));
            } else {
                fake.disconnect_after_frames = Some(boundary);
            }
            let state = Arc::new(Mutex::new(fake));
            let factory = Arc::new(FakeCloudTransportFactory {
                state: Arc::clone(&state),
            });

            let finalization = run_fake_cloud(factory, &frames);

            assert_eq!(
                finalization,
                CloudStreamFinalization::Failed {
                    failure: CloudStreamFailure::Disconnected,
                    audio_sent: boundary != 0,
                },
                "disconnect boundary {boundary}"
            );
            assert_eq!(
                state.lock().expect("fake cloud state").frames,
                frames[..boundary].to_vec(),
                "PCM captured before boundary {boundary}"
            );
        }
    }

    #[cfg(feature = "cloud-realtime")]
    #[test]
    fn fake_cloud_transport_maps_terminal_failures_without_provider_data() {
        let one_frame = vec![vec![0.25, -0.5]];
        let assert_failure = |fake: FakeCloudTransportState,
                              expected_failure: CloudStreamFailure,
                              audio_sent: bool| {
            let state = Arc::new(Mutex::new(fake));
            let factory = Arc::new(FakeCloudTransportFactory {
                state: Arc::clone(&state),
            });
            assert_eq!(
                run_fake_cloud(factory, &one_frame),
                CloudStreamFinalization::Failed {
                    failure: expected_failure,
                    audio_sent,
                }
            );
        };

        for failure in [
            CloudStreamFailure::Authentication,
            CloudStreamFailure::Quota,
            CloudStreamFailure::Protocol,
        ] {
            assert_failure(
                FakeCloudTransportState {
                    connect_failure: Some(failure),
                    ..Default::default()
                },
                failure,
                false,
            );
        }
        assert_failure(
            FakeCloudTransportState {
                send_failure_at: Some((0, CloudStreamFailure::Backpressure)),
                ..Default::default()
            },
            CloudStreamFailure::Backpressure,
            false,
        );
        assert_failure(
            FakeCloudTransportState {
                post_finalize_events: VecDeque::from([Ok(crate::cloud_stt::CloudEvent::Closed)]),
                ..Default::default()
            },
            CloudStreamFailure::MissingFinal,
            true,
        );
    }

    /// A key that cannot be resolved must look exactly like a provider that
    /// could not be reached: no frame was sent, so the run is free to fall back
    /// to the frozen local model or be held.
    #[cfg(feature = "cloud-realtime")]
    #[test]
    fn unresolvable_key_fails_before_connect_without_sending_audio() {
        let state = Arc::new(Mutex::new(FakeCloudTransportState::default()));
        let factory = Arc::new(FakeCloudTransportFactory {
            state: Arc::clone(&state),
        });

        let finalization = run_fake_cloud_with_key(factory, &[vec![0.25, -0.5]], || {
            Err(CloudStreamFailure::KeyUnavailable)
        });

        assert_eq!(
            finalization,
            CloudStreamFinalization::Failed {
                failure: CloudStreamFailure::KeyUnavailable,
                audio_sent: false,
            }
        );
        let state = state.lock().expect("fake cloud state");
        assert_eq!(state.connects, 0);
        assert!(state.frames.is_empty());
    }

    #[cfg(feature = "cloud-realtime")]
    #[test]
    fn key_resolution_errors_map_to_one_terminal_failure_each() {
        use crate::secrets::SttSecretVerificationError as KeyError;

        for (error, expected) in [
            (KeyError::NotConfigured, CloudStreamFailure::Authentication),
            (KeyError::Authentication, CloudStreamFailure::Authentication),
            (KeyError::Quota, CloudStreamFailure::Quota),
            (KeyError::Network, CloudStreamFailure::Network),
            (KeyError::Unavailable, CloudStreamFailure::KeyUnavailable),
            (KeyError::Locked, CloudStreamFailure::KeyUnavailable),
            (KeyError::Busy, CloudStreamFailure::KeyUnavailable),
            (KeyError::Backend, CloudStreamFailure::KeyUnavailable),
            (KeyError::Corrupt, CloudStreamFailure::KeyUnavailable),
            (KeyError::Invalid, CloudStreamFailure::KeyUnavailable),
            (
                KeyError::ConsentRequired,
                CloudStreamFailure::KeyUnavailable,
            ),
            (KeyError::Protocol, CloudStreamFailure::KeyUnavailable),
        ] {
            assert_eq!(
                CloudStreamFailure::from(error),
                expected,
                "key error {error:?}"
            );
        }
    }
}
