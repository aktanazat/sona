use crate::actions;
use crate::delivery::KeyboardFocus;
use crate::modes::{RunPlan, TranscriptionIntent};
use crate::tray::{set_tray_state, TrayIconState};
use crate::utils::{cancel_capture, hide_recording_overlay};
use log::{debug, error, warn};
use std::sync::mpsc::{self, Sender};
use std::thread;
use std::time::{Duration, Instant};
use tauri::{AppHandle, Emitter};
use tauri_specta::Event as _;

mod duration;
use duration::{DurationAction, MeetingSuggestion, RecordingDeadline};

#[derive(Clone, Debug, serde::Serialize, specta::Type, tauri_specta::Event)]
pub struct DictationDurationWarningEvent {
    /// None clears the warning when the recording leaves its active stage.
    pub remaining_seconds: Option<u32>,
}

#[derive(Clone, Debug, serde::Serialize, specta::Type, tauri_specta::Event)]
pub struct DictationCancelWarningEvent {
    pub prompt_id: Option<u64>,
}

#[derive(Clone, Copy, Debug, serde::Deserialize, specta::Type)]
#[serde(rename_all = "snake_case")]
pub enum DictationCancelChoice {
    Keep,
    Cancel,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum CancelPolicy {
    Immediate,
    ConfirmLongRecording,
}

pub(crate) enum CancelRequest {
    Ask,
    Immediate,
    Answer {
        prompt_id: u64,
        choice: DictationCancelChoice,
    },
}

pub(crate) const DICTATION_MEETING_SUGGESTION_EVENT: &str = "dictation-meeting-suggestion";

#[derive(Clone, serde::Serialize)]
struct DictationMeetingSuggestion {
    elapsed_seconds: u32,
}

const DEBOUNCE: Duration = Duration::from_millis(30);
/// X11 auto-repeat sends a release/press pair while a key is held, so Linux
/// waits this long before a release counts. The macOS and Windows listeners
/// report a held key's repeats as presses alone; waiting there only delays
/// every stop.
const RELEASE_GRACE: Duration = if cfg!(target_os = "linux") {
    Duration::from_millis(50)
} else {
    Duration::ZERO
};

/// A physical tap runs 80-150 ms from key-down to key-up, while deliberate
/// hold-to-talk stays down well past this before releasing. A release this
/// soon after its press is therefore a tap, and a tap has to latch the
/// recording open: stopping at key-up captures 30-60 ms of audio, which the
/// no-speech path then discards.
const TAP_LATCH_THRESHOLD: Duration = Duration::from_millis(400);

/// What a push-to-talk edge does to the release-grace machinery.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PttAction {
    /// Not a grace-window decision: the stage logic in
    /// [`CoordinatorState::on_input`] decides.
    Passthrough,
    /// Arm the grace window; the outcome is what its expiry means.
    Defer(GraceOutcome),
    CancelRelease,
    /// The key is up, but this release cannot end the recording.
    IgnoreRelease,
}

/// What an expired grace window does to the recording it was armed for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum GraceOutcome {
    /// The chord was held past [`TAP_LATCH_THRESHOLD`]: hold-to-talk, so the
    /// release ends the recording.
    Stop,
    /// The chord was tapped: keep recording and let the next press end it.
    Latch,
}

/// The recording in flight, as the edge being classified sees it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ActiveRecording {
    /// Nothing is recording this edge's intent: idle, busy, or another intent.
    Unrelated,
    /// Recording this intent with releases disarmed; the next press stops it.
    Latched,
    /// Recording this intent while its press is still logically down.
    Held {
        /// The press edge is younger than [`TAP_LATCH_THRESHOLD`], so a
        /// release now is a tap rather than the end of a hold.
        tapped: bool,
    },
}

struct PendingRelease {
    intent: TranscriptionIntent,
    shortcut_label: String,
    deadline: Instant,
    outcome: GraceOutcome,
}

/// A press that arrived while the pipeline was still processing the previous
/// transcription. Toggle-style triggers (signals, CLI flags, some pedals) flip
/// state on every edge, so dropping a busy press desyncs the parity: the next
/// edge then starts a recording nobody will ever stop.
struct PendingPress {
    intent: TranscriptionIntent,
    shortcut_label: String,
    /// When its key went down. The recording it opens times a tap from here,
    /// not from the drain, so a press held through the drain stops on release.
    pressed_at: Instant,
    /// Whether the start it eventually produces latches; see [`start_effect`].
    latched: bool,
}

/// What to do with an input that arrives while the pipeline is busy.
/// `remembered` is whether a press for the same intent is already waiting for
/// the pipeline to drain.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BusyAction {
    Ignore,
    /// Remember the press; start recording when the pipeline finishes.
    Remember,
    /// Cancel a previously remembered press. Toggle: two presses during one
    /// busy window net to no-op. Push-to-talk: the key is already back up, so
    /// the remembered press must not fire.
    Forget,
}

fn classify_busy_input(is_pressed: bool, push_to_talk: bool, remembered: bool) -> BusyAction {
    match (push_to_talk, is_pressed) {
        // Toggle: presses alternate remember/forget to preserve parity.
        (false, true) if remembered => BusyAction::Forget,
        (false, true) => BusyAction::Remember,
        // Toggle mode ignores releases.
        (false, false) => BusyAction::Ignore,
        // Push-to-talk: a press while busy means the key is being held, so
        // start as soon as the pipeline drains.
        (true, true) => BusyAction::Remember,
        (true, false) if remembered => BusyAction::Forget,
        (true, false) => BusyAction::Ignore,
    }
}

/// A keyboard, signal, or CLI edge for one transcription intent.
struct InputEvent {
    intent: TranscriptionIntent,
    shortcut_label: String,
    is_pressed: bool,
    push_to_talk: bool,
    /// Signals and CLI toggles rather than physical keys. They fire on every
    /// edge by design and must never be debounced: dropping one desyncs toggle
    /// parity and leaves recording wedged on.
    external: bool,
    /// When the edge happened, stamped as it was sent: a tap is timed key to
    /// key, however long the edge waited behind earlier commands.
    at: Instant,
}

/// Commands processed sequentially by the coordinator thread.
enum Command {
    Input(InputEvent),
    /// End whatever is recording; see [`CoordinatorState::on_finish`].
    Finish {
        source: String,
    },
    /// End whatever is recording and press the submit key once its words
    /// are delivered; see [`CoordinatorState::on_submit`].
    Submit {
        source: String,
    },
    #[cfg(target_os = "macos")]
    InterruptMouseShortcut,
    Cancel(CancelRequest),
    /// The pipeline of this run delivered its result or gave up.
    ProcessingFinished {
        run_id: u64,
    },
}

struct CancelPrompt {
    id: u64,
    focus_before_warning: KeyboardFocus,
}

enum Stage {
    Idle,
    Recording {
        intent: TranscriptionIntent,
        run_plan: Box<RunPlan>,
        /// When the press that opened this recording went down.
        pressed_at: Instant,
        /// Releases no longer stop this recording; the next press does.
        latched: bool,
        duration: RecordingDeadline,
        suggestion: MeetingSuggestion,
        cancel_prompt: Option<CancelPrompt>,
    },
    /// The pipeline of `run_id` owns the capture. Only that run's finish ends
    /// the wait; a cancel abandons it.
    Processing {
        run_id: u64,
    },
}

/// A recording to open, and the press that asked for it.
struct StartRequest {
    intent: TranscriptionIntent,
    shortcut_label: String,
    /// Press provenance for the recording this opens, threaded back
    /// through [`CoordinatorState::on_started`] so a recording always
    /// knows whether a release can stop it.
    pressed_at: Instant,
    latched: bool,
}

/// A side effect decided by [`CoordinatorState`]. The coordinator thread is
/// the only executor, so every decision stays testable without an `AppHandle`.
enum Effect {
    Start(StartRequest),
    Stop {
        intent: TranscriptionIntent,
        shortcut_label: String,
        run_plan: Box<RunPlan>,
        cancel_prompt: Option<CancelPrompt>,
    },
    /// The pipeline this machine waited for is done: the overlay and the tray
    /// go idle, and only then does a press remembered meanwhile record.
    Settled(Option<StartRequest>),
    DurationWarning,
    CancelWarning(Option<u64>),
    CancelCapture {
        cancel_pending: bool,
    },
    /// A tap latched the recording open: no key holds it any more.
    Latched,
    MeetingSuggestion {
        elapsed_seconds: u32,
    },
}

/// Turn a press edge into the start it triggers. Signals and CLI toggles have
/// no key to release, so the recording they open latches at once: only their
/// next edge can stop it.
fn start_effect(input: InputEvent) -> Effect {
    Effect::Start(StartRequest {
        intent: input.intent,
        shortcut_label: input.shortcut_label,
        pressed_at: input.at,
        latched: input.external,
    })
}

fn classify_ptt_event(
    pending_release_intent: Option<&TranscriptionIntent>,
    is_pressed: bool,
    push_to_talk: bool,
    intent: &TranscriptionIntent,
    recording: ActiveRecording,
) -> PttAction {
    if !push_to_talk {
        return PttAction::Passthrough;
    }

    if is_pressed {
        if pending_release_intent == Some(intent) {
            PttAction::CancelRelease
        } else {
            PttAction::Passthrough
        }
    } else {
        match recording {
            ActiveRecording::Unrelated => PttAction::Passthrough,
            // A latched recording outlives its key.
            ActiveRecording::Latched => PttAction::IgnoreRelease,
            // The armed window already owns this release; letting a repeat of
            // it through would stop a recording the window is about to latch.
            ActiveRecording::Held { .. } if pending_release_intent == Some(intent) => {
                PttAction::IgnoreRelease
            }
            ActiveRecording::Held { tapped: true } => PttAction::Defer(GraceOutcome::Latch),
            ActiveRecording::Held { tapped: false } => PttAction::Defer(GraceOutcome::Stop),
        }
    }
}

/// Pure lifecycle state machine: it owns every transition decision (push-to-talk
/// grace, debounce, busy-pipeline remember/forget, cancel, drain) and produces
/// [`Effect`]s instead of touching the app, so tests exercise the production
/// logic rather than a copy of it.
struct CoordinatorState {
    stage: Stage,
    last_press: Option<Instant>,
    last_mouse_press: Option<Instant>,
    pending_release: Option<PendingRelease>,
    pending_press: Option<PendingPress>,
    last_cancel_prompt: u64,
}

impl CoordinatorState {
    fn new() -> Self {
        Self {
            stage: Stage::Idle,
            last_press: None,
            last_mouse_press: None,
            pending_release: None,
            pending_press: None,
            last_cancel_prompt: 0,
        }
    }

    /// Deadline of the deferred release, if any. Drives `recv_timeout`.
    fn grace_deadline(&self) -> Option<Instant> {
        self.pending_release
            .as_ref()
            .map(|pending| pending.deadline)
    }

    fn next_deadline(&self) -> Option<Instant> {
        let (recording_deadline, suggestion_deadline) = match &self.stage {
            Stage::Recording {
                duration,
                suggestion,
                ..
            } => (Some(duration.next_deadline()), suggestion.next_deadline()),
            Stage::Idle | Stage::Processing { .. } => (None, None),
        };
        self.grace_deadline()
            .into_iter()
            .chain(recording_deadline)
            .chain(suggestion_deadline)
            .min()
    }

    /// Check on every loop, not just receive timeouts: repeated keyboard
    /// events cannot keep a held dictation running beyond the duration cap.
    fn on_timer(&mut self, now: Instant) -> Option<Effect> {
        let action = match &mut self.stage {
            Stage::Recording { duration, .. } => duration.action(now),
            Stage::Idle | Stage::Processing { .. } => None,
        };
        match action {
            Some(DurationAction::Finish) => {
                return self.on_finish("duration-limit".to_string());
            }
            Some(DurationAction::Warn) => return Some(Effect::DurationWarning),
            None => {}
        }
        let suggestion = match &mut self.stage {
            Stage::Recording { suggestion, .. } => suggestion.take(now),
            Stage::Idle | Stage::Processing { .. } => None,
        };
        if let Some(elapsed_seconds) = suggestion {
            return Some(Effect::MeetingSuggestion { elapsed_seconds });
        }
        if self
            .grace_deadline()
            .is_some_and(|deadline| now >= deadline)
        {
            self.on_grace_expired()
        } else {
            None
        }
    }

    /// How the recording in flight relates to `intent` for an edge at `at`.
    fn active_recording(&self, intent: &TranscriptionIntent, at: Instant) -> ActiveRecording {
        match &self.stage {
            Stage::Recording {
                intent: active,
                pressed_at,
                latched,
                ..
            } if active == intent => {
                if *latched {
                    ActiveRecording::Latched
                } else {
                    ActiveRecording::Held {
                        tapped: at.duration_since(*pressed_at) < TAP_LATCH_THRESHOLD,
                    }
                }
            }
            _ => ActiveRecording::Unrelated,
        }
    }

    fn on_input(&mut self, input: InputEvent, now: Instant) -> Option<Effect> {
        // The tray, HUD and integrations toggle the active mode, not a physical binding.
        if input.external
            && input.intent == TranscriptionIntent::ActiveMode
            && matches!(
                self.stage,
                Stage::Recording {
                    intent: TranscriptionIntent::ActiveModeMouse,
                    ..
                }
            )
        {
            return self.on_finish(input.shortcut_label);
        }
        let pending_release_intent = self.pending_release.as_ref().map(|pending| &pending.intent);
        let recording = self.active_recording(&input.intent, input.at);

        match classify_ptt_event(
            pending_release_intent,
            input.is_pressed,
            input.push_to_talk,
            &input.intent,
            recording,
        ) {
            PttAction::CancelRelease => {
                self.pending_release = None;
                return None;
            }
            PttAction::Defer(outcome) => {
                self.pending_release = Some(PendingRelease {
                    intent: input.intent,
                    shortcut_label: input.shortcut_label,
                    deadline: now + RELEASE_GRACE,
                    outcome,
                });
                return None;
            }
            PttAction::IgnoreRelease => return None,
            PttAction::Passthrough => {}
        }

        // Debounce rapid-fire press events (key repeat / double-tap).
        // Push-to-talk releases may be deferred above to absorb X11 auto-repeat.
        // External triggers are exempt: each one is a deliberate edge from the
        // user's own integration, and dropping it desyncs toggle parity.
        if input.is_pressed && !input.external {
            let last_press = if input.intent == TranscriptionIntent::ActiveModeMouse {
                &mut self.last_mouse_press
            } else {
                &mut self.last_press
            };
            if last_press.is_some_and(|then| now.duration_since(then) < DEBOUNCE) {
                debug!("Debounced transcription intent: {:?}", input.intent);
                return None;
            }
            *last_press = Some(now);
        }

        if matches!(self.stage, Stage::Processing { .. }) {
            self.remember_or_forget(input);
            return None;
        }

        match (input.push_to_talk, input.is_pressed) {
            // Push-to-talk: hold to talk, or tap to latch and press again to stop.
            (true, true) => match recording {
                // The tap that latched this recording is over; this press ends it.
                ActiveRecording::Latched => {
                    self.stop_recording(&input.intent, input.shortcut_label)
                }
                // The chord is still down, so the OS is repeating it, not the user.
                ActiveRecording::Held { .. } => None,
                ActiveRecording::Unrelated if matches!(self.stage, Stage::Idle) => {
                    Some(start_effect(input))
                }
                ActiveRecording::Unrelated => None,
            },
            // Every push-to-talk release is decided by the grace window above.
            (true, false) => None,
            (false, true) => match recording {
                // Toggle: pressing the recording intent again stops it.
                ActiveRecording::Latched | ActiveRecording::Held { .. } => {
                    self.stop_recording(&input.intent, input.shortcut_label)
                }
                ActiveRecording::Unrelated if matches!(self.stage, Stage::Idle) => {
                    Some(start_effect(input))
                }
                ActiveRecording::Unrelated => {
                    debug!(
                        "Ignoring transcription intent {:?}: another intent is recording",
                        input.intent
                    );
                    None
                }
            },
            // Toggle mode ignores releases.
            (false, false) => None,
        }
    }

    /// A busy pipeline cannot change lifecycle now, so classify the input
    /// against any already-remembered press instead of dropping it silently.
    fn remember_or_forget(&mut self, input: InputEvent) {
        // Only one press can be remembered. Once an intent has claimed it,
        // inputs for a different intent are ignored, the same rule as a
        // different intent pressed while recording, rather than replacing the
        // remembered press and breaking its parity.
        if let Some(pending) = &self.pending_press {
            if pending.intent != input.intent {
                debug!(
                    "Ignoring transcription intent {:?}: {:?} is already pending",
                    input.intent, pending.intent
                );
                return;
            }
        }

        match classify_busy_input(
            input.is_pressed,
            input.push_to_talk,
            self.pending_press.is_some(),
        ) {
            BusyAction::Remember => {
                debug!("Remembering press for {:?}: pipeline busy", input.intent);
                self.pending_press = Some(PendingPress {
                    intent: input.intent,
                    shortcut_label: input.shortcut_label,
                    pressed_at: input.at,
                    latched: input.external,
                });
            }
            BusyAction::Forget => {
                debug!("Forgetting remembered press for {:?}", input.intent);
                self.pending_press = None;
            }
            BusyAction::Ignore => {
                debug!(
                    "Ignoring transcription intent {:?}: pipeline busy",
                    input.intent
                )
            }
        }
    }

    /// The `RELEASE_GRACE` window elapsed with no cancelling press, so the
    /// release was genuine rather than auto-repeat: end a hold, or hold a tap
    /// open until the next press.
    fn on_grace_expired(&mut self) -> Option<Effect> {
        let pending = self.pending_release.take()?;
        /* Letting go while the cancel question is open is not a stop: the answer decides,
         * so the recording stays open until it comes. */
        let asking = matches!(self.stage, Stage::Recording { cancel_prompt: Some(_), .. });
        match pending.outcome {
            GraceOutcome::Stop if !asking => self.stop_recording(&pending.intent, pending.shortcut_label),
            GraceOutcome::Stop | GraceOutcome::Latch => self.latch(&pending.intent).then_some(Effect::Latched),
        }
    }

    /// Keep `intent`'s recording open past its key-up, so a 100 ms chord still
    /// captures a whole utterance. Whether it latched.
    fn latch(&mut self, intent: &TranscriptionIntent) -> bool {
        match &mut self.stage {
            Stage::Recording {
                intent: active,
                latched,
                ..
            } if active == intent => {
                debug!("Tap latch: recording continues until next press");
                *latched = true;
                true
            }
            _ => false,
        }
    }

    /// A cancel ends every stage. The pipeline it interrupts discards its
    /// result, so nothing is left to wait for and the next press records.
    fn on_cancel(&mut self) {
        self.pending_release = None;
        // An explicit cancel abandons a remembered start too: the user asked
        // for silence, not for a deferred recording.
        self.pending_press = None;
        self.stage = Stage::Idle;
    }

    fn request_cancel(
        &mut self,
        request: CancelRequest,
        policy: CancelPolicy,
        now: Instant,
        read_focus: impl FnOnce() -> KeyboardFocus,
    ) -> Option<Effect> {
        match request {
            CancelRequest::Answer { prompt_id, choice } => {
                let Stage::Recording { cancel_prompt, .. } = &mut self.stage else {
                    return None;
                };
                if cancel_prompt.as_ref().map(|prompt| prompt.id) != Some(prompt_id) {
                    return None;
                }
                if matches!(choice, DictationCancelChoice::Keep) {
                    *cancel_prompt = None;
                    return Some(Effect::CancelWarning(None));
                }
            }
            CancelRequest::Ask if policy == CancelPolicy::ConfirmLongRecording => {
                match &mut self.stage {
                    Stage::Recording {
                        duration,
                        cancel_prompt,
                        ..
                    } if duration.needs_cancel_confirmation(now) => {
                        if cancel_prompt.is_some() {
                            return None;
                        }
                        self.last_cancel_prompt += 1;
                        let id = self.last_cancel_prompt;
                        *cancel_prompt = Some(CancelPrompt {
                            id,
                            focus_before_warning: read_focus().requiring_confirmation(),
                        });
                        return Some(Effect::CancelWarning(Some(id)));
                    }
                    _ => {}
                }
            }
            CancelRequest::Ask | CancelRequest::Immediate => {}
        }
        let cancel_pending = matches!(
            self.stage,
            Stage::Recording {
                cancel_prompt: Some(_),
                ..
            }
        );
        self.on_cancel();
        Some(Effect::CancelCapture { cancel_pending })
    }

    /// The pipeline of `run_id` is done. Only the one this machine still waits
    /// for settles it: a pipeline abandoned by a cancel finishes while the
    /// next recording may already be open.
    fn on_processing_finished(&mut self, run_id: u64) -> Option<Effect> {
        if !matches!(self.stage, Stage::Processing { run_id: waiting } if waiting == run_id) {
            debug!("Ignoring the finish of run {run_id}: it is not the run in flight");
            return None;
        }
        self.stage = Stage::Idle;
        let next = self.pending_press.take().map(|pending| {
            debug!(
                "Pipeline drained; starting the press remembered for {:?}",
                pending.intent
            );
            StartRequest {
                intent: pending.intent,
                shortcut_label: pending.shortcut_label,
                pressed_at: pending.pressed_at,
                latched: pending.latched,
            }
        });
        Some(Effect::Settled(next))
    }

    /// Reconcile with the executor: recording began only if it produced a plan.
    fn on_started(
        &mut self,
        intent: TranscriptionIntent,
        pressed_at: Instant,
        latched: bool,
        recording_started_at: Instant,
        run_plan: Option<Box<RunPlan>>,
    ) {
        if let Some(run_plan) = run_plan {
            self.stage = Stage::Recording {
                intent,
                run_plan,
                pressed_at,
                latched,
                duration: RecordingDeadline::new(recording_started_at),
                suggestion: MeetingSuggestion::new(recording_started_at),
                cancel_prompt: None,
            };
        }
    }

    /// A Stop button rather than a shortcut edge: it ends the recording in
    /// flight whatever intent opened it, and it is never remembered. While
    /// the pipeline is busy or idle it does nothing, so a stop can never
    /// turn into the start of the next recording the way a toggle press does.
    fn on_finish(&mut self, source: String) -> Option<Effect> {
        if !matches!(self.stage, Stage::Recording { .. }) {
            return None;
        }
        self.pending_release = None;
        self.hand_over_recording(source)
    }

    /// The Send shortcut: a Stop button whose dictation also presses the
    /// submit key after it is delivered. Only this run's plan changes, so the
    /// auto-submit setting and every later dictation stay as they were.
    fn on_submit(&mut self, source: String) -> Option<Effect> {
        let Stage::Recording { run_plan, .. } = &mut self.stage else {
            return None;
        };
        run_plan.submit_after_delivery();
        self.on_finish(source)
    }

    #[cfg(target_os = "macos")]
    fn on_mouse_shortcut_interrupted(&mut self) -> Option<Effect> {
        let mouse = TranscriptionIntent::ActiveModeMouse;
        self.last_mouse_press = None;
        if self
            .pending_press
            .as_ref()
            .is_some_and(|press| press.intent == mouse)
        {
            self.pending_press = None;
        }
        if self
            .pending_release
            .as_ref()
            .is_some_and(|release| release.intent == mouse)
        {
            self.pending_release = None;
        }
        self.stop_recording(&mouse, "Mouse button".to_string())
    }

    /// Hand the active recording's plan to the executor. Returns None when
    /// `intent` is not the intent currently recording.
    fn stop_recording(
        &mut self,
        intent: &TranscriptionIntent,
        shortcut_label: String,
    ) -> Option<Effect> {
        if !matches!(&self.stage, Stage::Recording { intent: active, .. } if active == intent) {
            return None;
        }
        self.hand_over_recording(shortcut_label)
    }

    fn hand_over_recording(&mut self, shortcut_label: String) -> Option<Effect> {
        match std::mem::replace(&mut self.stage, Stage::Idle) {
            Stage::Recording {
                intent,
                run_plan,
                cancel_prompt,
                ..
            } => {
                self.stage = Stage::Processing {
                    run_id: run_plan.run_id,
                };
                Some(Effect::Stop {
                    intent,
                    shortcut_label,
                    run_plan,
                    cancel_prompt,
                })
            }
            other => {
                self.stage = other;
                None
            }
        }
    }
}

/// Serialises all transcription lifecycle events through a single thread
/// to eliminate race conditions between keyboard shortcuts, signals, and
/// the async transcribe-paste pipeline.
pub struct TranscriptionCoordinator {
    tx: Sender<Command>,
}

impl TranscriptionCoordinator {
    pub(crate) fn new(app: AppHandle, cancel_policy: CancelPolicy) -> Self {
        let (tx, rx) = mpsc::channel();

        thread::spawn(move || {
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                let mut state = CoordinatorState::new();

                loop {
                    if let Some(effect) = state.on_timer(Instant::now()) {
                        execute(&app, &mut state, effect);
                        continue;
                    }
                    let cmd = match state.next_deadline() {
                        Some(deadline) => {
                            match rx
                                .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                            {
                                Ok(cmd) => cmd,
                                Err(mpsc::RecvTimeoutError::Timeout) => continue,
                                Err(mpsc::RecvTimeoutError::Disconnected) => break,
                            }
                        }
                        None => match rx.recv() {
                            Ok(cmd) => cmd,
                            Err(_) => break,
                        },
                    };

                    let effect = match cmd {
                        Command::Input(input) => state.on_input(input, Instant::now()),
                        Command::Finish { source } => state.on_finish(source),
                        Command::Submit { source } => state.on_submit(source),
                        #[cfg(target_os = "macos")]
                        Command::InterruptMouseShortcut => state.on_mouse_shortcut_interrupted(),
                        Command::Cancel(request) => state.request_cancel(
                            request,
                            cancel_policy,
                            Instant::now(),
                            KeyboardFocus::now,
                        ),
                        Command::ProcessingFinished { run_id } => {
                            state.on_processing_finished(run_id)
                        }
                    };

                    if let Some(effect) = effect {
                        execute(&app, &mut state, effect);
                    }
                }
                debug!("Transcription coordinator exited");
            }));
            if let Err(e) = result {
                error!("Transcription coordinator panicked: {e:?}");
            }
        });

        Self { tx }
    }

    /// Route a keyboard event that has already resolved to a typed
    /// transcription intent.
    pub fn send_shortcut_input(
        &self,
        intent: TranscriptionIntent,
        shortcut_label: &str,
        is_pressed: bool,
        push_to_talk: bool,
    ) {
        self.send(InputEvent {
            intent,
            shortcut_label: shortcut_label.to_string(),
            is_pressed,
            push_to_talk,
            external: false,
            at: Instant::now(),
        });
    }

    /// Signals, the tray, and CLI toggles are semantic inputs, not hidden
    /// shortcut IDs. They arrive already debounced by whatever produced them,
    /// and each edge flips the toggle, so none of them may be dropped.
    pub fn send_intent(&self, intent: TranscriptionIntent, source: &str) {
        self.send(InputEvent {
            intent,
            shortcut_label: source.to_string(),
            is_pressed: true,
            push_to_talk: false,
            external: true,
            at: Instant::now(),
        });
    }

    fn send(&self, input: InputEvent) {
        if self.tx.send(Command::Input(input)).is_err() {
            warn!("Transcription coordinator channel closed");
        }
    }

    /// A Stop button. Ends the recording in flight whatever intent opened
    /// it, and does nothing at any other stage.
    pub fn send_finish(&self, source: &str) {
        if self
            .tx
            .send(Command::Finish {
                source: source.to_string(),
            })
            .is_err()
        {
            warn!("Transcription coordinator channel closed");
        }
    }

    /// The Send shortcut. Like a Stop button it never starts a recording.
    pub fn send_submit(&self, source: &str) {
        if self
            .tx
            .send(Command::Submit {
                source: source.to_string(),
            })
            .is_err()
        {
            warn!("Transcription coordinator channel closed");
        }
    }

    #[cfg(target_os = "macos")]
    pub(crate) fn interrupt_mouse_shortcut(&self) {
        if self.tx.send(Command::InterruptMouseShortcut).is_err() {
            warn!("Transcription coordinator channel closed");
        }
    }

    pub(crate) fn send_cancel(&self, request: CancelRequest) {
        if self.tx.send(Command::Cancel(request)).is_err() {
            warn!("Transcription coordinator channel closed");
        }
    }

    /// The pipeline of `run_id` is done, its delivery included.
    pub fn notify_processing_finished(&self, run_id: u64) {
        if self
            .tx
            .send(Command::ProcessingFinished { run_id })
            .is_err()
        {
            warn!("Transcription coordinator channel closed");
        }
    }
}

/// Run one decision from [`CoordinatorState`].
fn execute(app: &AppHandle, state: &mut CoordinatorState, effect: Effect) {
    match effect {
        Effect::Start(request) => begin(app, state, request),
        Effect::Stop {
            intent,
            shortcut_label,
            run_plan,
            cancel_prompt,
        } => {
            let _ = DictationDurationWarningEvent {
                remaining_seconds: None,
            }
            .emit(app);
            if cancel_prompt.is_some() {
                let _ = DictationCancelWarningEvent { prompt_id: None }.emit(app);
            }
            actions::stop_transcription(
                app,
                &intent.recording_id(),
                &shortcut_label,
                *run_plan,
                cancel_prompt.map(|prompt| prompt.focus_before_warning),
            );
        }
        Effect::Settled(next) => {
            hide_recording_overlay(app);
            set_tray_state(app, TrayIconState::Idle, None);
            if let Some(request) = next {
                begin(app, state, request);
            }
        }
        Effect::DurationWarning => {
            let _ = DictationDurationWarningEvent {
                remaining_seconds: Some(60),
            }
            .emit(app);
        }
        Effect::CancelWarning(prompt_id) => {
            let _ = DictationCancelWarningEvent { prompt_id }.emit(app);
        }
        Effect::CancelCapture { cancel_pending } => {
            if cancel_pending {
                let _ = DictationCancelWarningEvent { prompt_id: None }.emit(app);
            }
            let _ = DictationDurationWarningEvent {
                remaining_seconds: None,
            }
            .emit(app);
            cancel_capture(app);
        }
        Effect::Latched => crate::shortcut::release_bare_recording_keys(app),
        Effect::MeetingSuggestion { elapsed_seconds } => {
            if let Err(error) = app.emit(
                DICTATION_MEETING_SUGGESTION_EVENT,
                DictationMeetingSuggestion { elapsed_seconds },
            ) {
                warn!("Failed to emit {DICTATION_MEETING_SUGGESTION_EVENT}: {error}");
            }
        }
    }
}

/// Open the recording `request` asks for and report it back, so the machine
/// only ever holds a recording the microphone actually opened.
fn begin(app: &AppHandle, state: &mut CoordinatorState, request: StartRequest) {
    let _ = DictationDurationWarningEvent {
        remaining_seconds: None,
    }
    .emit(app);
    let run_plan = start(app, &request.intent, &request.shortcut_label);
    let hands_free = request.latched && run_plan.is_some();
    state.on_started(
        request.intent,
        request.pressed_at,
        request.latched,
        Instant::now(),
        run_plan,
    );
    if hands_free {
        crate::shortcut::release_bare_recording_keys(app);
    }
}

/// Begin recording for `intent`. Returns the plan it started with, or None
/// when no plan could be built or the microphone never opened.
fn start(
    app: &AppHandle,
    intent: &TranscriptionIntent,
    shortcut_label: &str,
) -> Option<Box<RunPlan>> {
    let settings = crate::settings::get_settings(app);
    let run_plan = match RunPlan::for_intent(&settings, intent) {
        Ok(plan) => plan,
        Err(error) => {
            warn!("Could not build run plan for {intent:?}: {error}");
            // A refusal the user caused deliberately deserves an answer rather
            // than a silent no-op; every other rejection stays a log line.
            crate::command_mode::report_refused_run(app, intent, &error);
            return None;
        }
    };
    let recording_id = intent.recording_id();
    if actions::start_transcription(app, &recording_id, shortcut_label, &run_plan) {
        Some(Box::new(run_plan))
    } else {
        debug!("Start for {intent:?} did not begin recording; staying idle");
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn active_mode() -> TranscriptionIntent {
        TranscriptionIntent::ActiveMode
    }

    #[test]
    fn push_to_talk_release_classification_covers_every_recording_state() {
        let intent = active_mode();
        // A tap defers into a latch, so the recording survives its key-up.
        assert_eq!(
            classify_ptt_event(
                None,
                false,
                true,
                &intent,
                ActiveRecording::Held { tapped: true }
            ),
            PttAction::Defer(GraceOutcome::Latch)
        );
        // A latched recording ignores releases; only the next press ends it.
        assert_eq!(
            classify_ptt_event(None, false, true, &intent, ActiveRecording::Latched),
            PttAction::IgnoreRelease
        );
        // An armed window owns the release: a duplicate must not shortcut it.
        assert_eq!(
            classify_ptt_event(
                Some(&intent),
                false,
                true,
                &intent,
                ActiveRecording::Held { tapped: true }
            ),
            PttAction::IgnoreRelease
        );
        // Nothing is recording this intent: the stage logic decides.
        assert_eq!(
            classify_ptt_event(None, false, true, &intent, ActiveRecording::Unrelated),
            PttAction::Passthrough
        );
    }

    #[test]
    fn push_to_talk_press_matching_pending_release_cancels_release() {
        let intent = active_mode();
        assert_eq!(
            classify_ptt_event(
                Some(&intent),
                true,
                true,
                &intent,
                ActiveRecording::Held { tapped: false }
            ),
            PttAction::CancelRelease
        );
    }

    #[test]
    fn toggle_mode_press_and_release_pass_through() {
        let intent = active_mode();
        assert_eq!(
            classify_ptt_event(
                Some(&intent),
                true,
                false,
                &intent,
                ActiveRecording::Held { tapped: false }
            ),
            PttAction::Passthrough
        );
        assert_eq!(
            classify_ptt_event(None, false, false, &intent, ActiveRecording::Latched),
            PttAction::Passthrough
        );
    }

    #[test]
    fn legacy_binding_id_is_not_a_transcription_binding() {
        assert!(
            TranscriptionIntent::from_binding(crate::modes::LEGACY_POST_PROCESS_BINDING_ID)
                .is_none()
        );
        assert_eq!(
            TranscriptionIntent::from_binding("transcribe"),
            Some(TranscriptionIntent::ActiveMode)
        );
    }

    /// The command chord is a first-class intent, so the hybrid tap/hold rules
    /// have to apply to it byte-for-byte. A command that stopped at key-up
    /// would capture 30-60 ms of audio and refuse for no speech.
    #[test]
    fn the_command_intent_follows_the_same_tap_and_hold_rules() {
        let command = TranscriptionIntent::Command;
        assert_eq!(
            classify_ptt_event(
                None,
                false,
                true,
                &command,
                ActiveRecording::Held { tapped: true }
            ),
            PttAction::Defer(GraceOutcome::Latch)
        );
        assert_eq!(
            classify_ptt_event(
                None,
                false,
                true,
                &command,
                ActiveRecording::Held { tapped: false }
            ),
            PttAction::Defer(GraceOutcome::Stop)
        );
        assert_eq!(
            classify_ptt_event(None, false, true, &command, ActiveRecording::Latched),
            PttAction::IgnoreRelease
        );
    }

    /// Dictation and command are separate recordings. Releasing one must never
    /// end the other, or the command chord would stop a dictation mid-sentence.
    #[test]
    fn a_command_edge_never_touches_a_dictation_recording() {
        let command = TranscriptionIntent::Command;
        assert_eq!(
            classify_ptt_event(
                Some(&active_mode()),
                true,
                true,
                &command,
                ActiveRecording::Unrelated
            ),
            PttAction::Passthrough
        );

        let mut harness = Harness::new();
        press_and_hold(&mut harness);
        harness.advance(Duration::from_millis(800));
        harness.input(command, false, true);
        assert!(
            harness.state.grace_deadline().is_none(),
            "a command release must not arm the dictation's release"
        );
        assert_eq!((harness.starts, harness.stops), (1, 0));
        assert!(harness.is_recording());
    }

    #[test]
    fn a_command_hold_records_and_stops_on_release() {
        let mut harness = Harness::new();
        harness.input(TranscriptionIntent::Command, true, true);
        assert!(harness.is_recording());

        harness.advance(Duration::from_millis(800));
        harness.input(TranscriptionIntent::Command, false, true);
        assert_eq!(harness.stops, 0, "the grace window owns the stop");

        harness.advance(RELEASE_GRACE);
        harness.grace_expired();
        assert_eq!((harness.starts, harness.stops), (1, 1));
        assert!(harness.is_processing());
    }

    /// Drives the production state machine. The executor is stubbed: a start,
    /// alone or carried by a settle, becomes a recording with a real run plan
    /// unless the test says the microphone refused.
    struct Harness {
        state: CoordinatorState,
        clock: Instant,
        starts: u32,
        stops: u32,
        /// How many times the overlay and the tray were set idle.
        settles: u32,
        warnings: u32,
        latches: u32,
        microphone_opens: bool,
        /// The run the last stop handed to the pipeline.
        handed_over: Option<u64>,
        /// Whether that run presses the submit key after delivery.
        handed_over_submits: Option<bool>,
    }

    impl Harness {
        fn new() -> Self {
            Self {
                state: CoordinatorState::new(),
                clock: Instant::now(),
                starts: 0,
                stops: 0,
                settles: 0,
                warnings: 0,
                latches: 0,
                microphone_opens: true,
                handed_over: None,
                handed_over_submits: None,
            }
        }

        fn run_plan() -> Box<RunPlan> {
            let settings = crate::settings::get_default_settings();
            Box::new(
                RunPlan::for_intent(&settings, &TranscriptionIntent::ActiveMode)
                    .expect("default settings always resolve the active mode"),
            )
        }

        fn apply(&mut self, effect: Option<Effect>) {
            match effect {
                Some(Effect::Start(request)) => self.begin(request),
                Some(Effect::Stop { run_plan, .. }) => {
                    self.stops += 1;
                    self.handed_over = Some(run_plan.run_id);
                    self.handed_over_submits = Some(run_plan.delivery().submit.is_some());
                }
                Some(Effect::Settled(next)) => {
                    self.settles += 1;
                    if let Some(request) = next {
                        self.begin(request);
                    }
                }
                Some(Effect::DurationWarning) => self.warnings += 1,
                Some(Effect::Latched) => self.latches += 1,
                Some(Effect::MeetingSuggestion { .. }) => {}
                Some(Effect::CancelWarning(_) | Effect::CancelCapture { .. }) => {}
                None => {}
            }
        }

        fn begin(&mut self, request: StartRequest) {
            self.starts += 1;
            let plan = self.microphone_opens.then(Self::run_plan);
            self.state.on_started(
                request.intent,
                request.pressed_at,
                request.latched,
                self.clock,
                plan,
            );
        }

        fn input(&mut self, intent: TranscriptionIntent, is_pressed: bool, push_to_talk: bool) {
            self.advance(Duration::from_millis(5));
            let effect = self.state.on_input(
                InputEvent {
                    intent,
                    shortcut_label: "test".to_string(),
                    is_pressed,
                    push_to_talk,
                    external: false,
                    at: self.clock,
                },
                self.clock,
            );
            self.apply(effect);
        }

        fn external_press(&mut self, intent: TranscriptionIntent, push_to_talk: bool) {
            self.advance(Duration::from_millis(5));
            let effect = self.state.on_input(
                InputEvent {
                    intent,
                    shortcut_label: "signal".to_string(),
                    is_pressed: true,
                    push_to_talk,
                    external: true,
                    at: self.clock,
                },
                self.clock,
            );
            self.apply(effect);
        }

        fn grace_expired(&mut self) {
            let effect = self.state.on_grace_expired();
            self.apply(effect);
        }

        /// The pipeline the last stop started finishes.
        fn processing_finished(&mut self) {
            let run_id = self
                .handed_over
                .expect("a stop handed a run to the pipeline");
            self.processing_finished_for(run_id);
        }

        fn processing_finished_for(&mut self, run_id: u64) {
            let effect = self.state.on_processing_finished(run_id);
            self.apply(effect);
        }

        fn finish(&mut self) {
            let effect = self.state.on_finish("button".to_string());
            self.apply(effect);
        }

        fn submit(&mut self) {
            let effect = self.state.on_submit("send".to_string());
            self.apply(effect);
        }

        fn cancel(&mut self, request: CancelRequest) -> Option<Effect> {
            self.state.request_cancel(
                request,
                CancelPolicy::ConfirmLongRecording,
                self.clock,
                KeyboardFocus::default,
            )
        }

        fn advance(&mut self, by: Duration) {
            self.clock += by;
        }

        fn is_recording(&self) -> bool {
            matches!(self.state.stage, Stage::Recording { .. })
        }

        fn is_processing(&self) -> bool {
            matches!(self.state.stage, Stage::Processing { .. })
        }

        fn is_idle(&self) -> bool {
            matches!(self.state.stage, Stage::Idle)
        }
    }

    fn press_and_hold(harness: &mut Harness) {
        harness.input(active_mode(), true, true);
    }

    /// X11 auto-repeat delivers release/press pairs while the key is held.
    fn autorepeat_burst(harness: &mut Harness) {
        press_and_hold(harness);
        for _ in 0..6 {
            harness.input(active_mode(), false, true);
            harness.input(active_mode(), true, true);
        }
    }

    /// Send ends a held dictation with the submit key pressed for that run
    /// alone: the next dictation goes back to its mode's own choice, the key
    /// still held when Send ended it stops nothing, and Send while nothing
    /// records starts nothing.
    #[test]
    fn send_submits_only_the_dictation_it_ends() {
        let mut harness = Harness::new();
        harness.submit();
        assert!(harness.is_idle(), "Send never starts a recording");

        press_and_hold(&mut harness);
        harness.advance(Duration::from_millis(900));
        harness.submit();
        assert_eq!(harness.stops, 1);
        assert_eq!(harness.handed_over_submits, Some(true));

        harness.input(active_mode(), false, true);
        harness.advance(RELEASE_GRACE);
        harness.grace_expired();
        assert_eq!(harness.stops, 1, "the released chord found nothing to stop");

        harness.processing_finished();
        harness.input(active_mode(), true, false);
        harness.advance(Duration::from_millis(500));
        harness.input(active_mode(), true, false);
        assert_eq!(harness.stops, 2);
        assert_eq!(
            harness.handed_over_submits,
            Some(false),
            "the next dictation follows its mode again"
        );
    }

    #[test]
    fn x11_autorepeat_burst_does_not_toggle_recording() {
        let mut harness = Harness::new();
        autorepeat_burst(&mut harness);
        assert_eq!((harness.starts, harness.stops), (1, 0));
        assert!(harness.is_recording());
        // Each repeat press cancels the release before its grace window
        // expires, so the burst never latches. A latch here would hand the
        // stop to the very next repeat press.
        assert_eq!(
            harness
                .state
                .active_recording(&active_mode(), harness.clock),
            ActiveRecording::Held { tapped: true }
        );
    }

    #[test]
    fn genuine_release_after_grace_stops_recording_once() {
        let mut harness = Harness::new();
        autorepeat_burst(&mut harness);
        // A deliberate hold outlives the tap window, so its release stops.
        harness.advance(TAP_LATCH_THRESHOLD);
        harness.input(active_mode(), false, true);
        harness.grace_expired();
        assert_eq!((harness.starts, harness.stops), (1, 1));
        assert!(harness.is_processing());
    }

    #[test]
    fn push_to_talk_tap_latches_the_recording_open() {
        let mut harness = Harness::new();
        press_and_hold(&mut harness);
        harness.advance(Duration::from_millis(100));
        harness.input(active_mode(), false, true);
        assert!(
            harness.is_recording(),
            "a tap must not stop the recording at key-up"
        );

        harness.advance(RELEASE_GRACE);
        harness.grace_expired();
        assert_eq!((harness.starts, harness.stops), (1, 0));
        assert!(harness.is_recording(), "the tap latched the recording open");
        assert_eq!(
            harness.latches, 1,
            "a latched recording gives up the bare cancel key"
        );

        // The latch hands the stop to the next press.
        harness.input(active_mode(), true, true);
        assert_eq!((harness.starts, harness.stops), (1, 1));
        assert!(harness.is_processing());
    }

    #[test]
    fn push_to_talk_hold_release_stops_at_grace_expiry() {
        let mut harness = Harness::new();
        press_and_hold(&mut harness);
        harness.advance(Duration::from_millis(800));
        harness.input(active_mode(), false, true);
        assert!(
            harness.state.grace_deadline().is_some(),
            "a hold-release waits out the grace window before stopping"
        );
        assert_eq!(harness.stops, 0);

        harness.advance(RELEASE_GRACE);
        harness.grace_expired();
        assert_eq!((harness.starts, harness.stops), (1, 1));
        assert!(harness.is_processing());
    }

    #[test]
    fn a_mouse_hold_starts_and_stops_on_mouse_release() {
        let mut harness = Harness::new();
        let mouse = TranscriptionIntent::ActiveModeMouse;
        harness.input(mouse.clone(), true, true);
        assert!(harness.is_recording());
        harness.advance(Duration::from_millis(800));
        harness.input(mouse, false, true);
        harness.advance(RELEASE_GRACE);
        harness.grace_expired();
        assert_eq!((harness.starts, harness.stops), (1, 1));
        assert!(harness.is_processing());
    }

    #[test]
    fn a_mouse_release_or_interruption_does_not_stop_a_keyboard_hold() {
        let mut harness = Harness::new();
        press_and_hold(&mut harness);
        harness.advance(Duration::from_millis(800));
        let mouse = TranscriptionIntent::ActiveModeMouse;
        harness.input(mouse.clone(), true, true);
        harness.input(mouse, false, true);
        #[cfg(target_os = "macos")]
        {
            let effect = harness.state.on_mouse_shortcut_interrupted();
            harness.apply(effect);
        }
        harness.advance(RELEASE_GRACE);
        harness.grace_expired();
        assert_eq!((harness.starts, harness.stops), (1, 0));
        assert!(harness.is_recording());
        harness.input(active_mode(), false, true);
        harness.advance(RELEASE_GRACE);
        harness.grace_expired();
        assert!(harness.is_processing());
    }

    #[test]
    fn a_mouse_press_does_not_debounce_the_keyboard_stop() {
        let mut harness = Harness::new();
        harness.input(active_mode(), true, false);
        harness.advance(Duration::from_millis(800));
        harness.input(TranscriptionIntent::ActiveModeMouse, true, false);
        harness.input(active_mode(), true, false);
        assert_eq!((harness.starts, harness.stops), (1, 1));
        assert!(harness.is_processing());
    }

    #[test]
    fn an_explicit_active_mode_toggle_stops_mouse_dictation() {
        let mut harness = Harness::new();
        let mouse = TranscriptionIntent::ActiveModeMouse;
        harness.input(mouse.clone(), true, true);
        harness.external_press(active_mode(), false);
        assert!(harness.is_processing());
        harness.input(mouse, false, true);
        harness.processing_finished();
        assert_eq!((harness.starts, harness.stops), (1, 1));
        assert!(harness.is_idle());
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn an_interrupted_mouse_binding_stops_its_run_and_discards_its_queued_press() {
        let mut harness = Harness::new();
        let mouse = TranscriptionIntent::ActiveModeMouse;
        harness.input(mouse.clone(), true, true);
        harness.input(mouse.clone(), false, true);
        let effect = harness.state.on_mouse_shortcut_interrupted();
        harness.apply(effect);
        assert!(harness.is_processing());
        harness.advance(Duration::from_millis(800));
        harness.input(mouse, true, true);
        let effect = harness.state.on_mouse_shortcut_interrupted();
        harness.apply(effect);
        harness.processing_finished();
        assert_eq!((harness.starts, harness.stops), (1, 1));
        assert!(harness.is_idle());
    }

    #[test]
    fn a_release_at_the_latch_threshold_is_a_hold() {
        let mut harness = Harness::new();
        press_and_hold(&mut harness);
        let pressed_at = harness.clock;
        assert_eq!(
            harness
                .state
                .active_recording(&active_mode(), pressed_at + TAP_LATCH_THRESHOLD),
            ActiveRecording::Held { tapped: false }
        );
        assert_eq!(
            harness.state.active_recording(
                &active_mode(),
                pressed_at + TAP_LATCH_THRESHOLD - Duration::from_millis(1)
            ),
            ActiveRecording::Held { tapped: true }
        );
    }

    #[test]
    fn repeat_presses_of_a_held_chord_produce_no_effect() {
        let mut harness = Harness::new();
        press_and_hold(&mut harness);
        // macOS repeats key-down with no intervening key-up, far enough apart
        // to clear DEBOUNCE.
        for _ in 0..4 {
            harness.advance(DEBOUNCE);
            harness.input(active_mode(), true, true);
        }
        assert_eq!((harness.starts, harness.stops), (1, 0));
        assert!(harness.is_recording());
        assert!(
            harness.state.grace_deadline().is_none(),
            "a repeat press must not arm a release"
        );
    }

    #[test]
    fn a_release_after_a_tap_stop_is_ignored_by_the_busy_pipeline() {
        let mut harness = Harness::new();
        press_and_hold(&mut harness);
        harness.advance(Duration::from_millis(100));
        harness.input(active_mode(), false, true);
        harness.advance(RELEASE_GRACE);
        harness.grace_expired();
        harness.input(active_mode(), true, true);
        assert!(harness.is_processing());

        // The key-up of the press that stopped the tap lands mid-pipeline.
        harness.input(active_mode(), false, true);
        assert_eq!((harness.starts, harness.stops), (1, 1));
        assert!(harness.is_processing());

        harness.processing_finished();
        assert_eq!(harness.starts, 1, "a bare release must not arm a start");
        assert!(harness.is_idle());
    }

    #[test]
    fn external_edges_toggle_under_push_to_talk() {
        let mut harness = Harness::new();
        harness.external_press(active_mode(), true);
        assert!(harness.is_recording());

        // A signal has no key to release, so it latches on the press edge and
        // the next edge stops it, debounce window or not.
        harness.external_press(active_mode(), true);
        assert_eq!((harness.starts, harness.stops), (1, 1));
        assert!(harness.is_processing());
    }

    #[test]
    fn a_failed_start_leaves_the_machine_idle() {
        let mut harness = Harness::new();
        harness.microphone_opens = false;
        harness.input(active_mode(), true, false);
        assert_eq!(harness.starts, 1);
        assert!(
            harness.is_idle(),
            "a start that never recorded must not arm a stop"
        );
        assert_eq!(harness.state.next_deadline(), None);
        harness.advance(Duration::from_secs(20 * 60));
        assert!(harness.state.on_timer(harness.clock).is_none());
    }

    #[test]
    fn busy_toggle_press_is_remembered_and_starts_when_the_pipeline_drains() {
        let mut harness = Harness::new();
        harness.input(active_mode(), true, false);
        harness.advance(DEBOUNCE);
        harness.input(active_mode(), true, false);
        assert!(harness.is_processing());

        // The press that lands mid-pipeline is the user's next recording.
        harness.advance(DEBOUNCE);
        harness.input(active_mode(), true, false);
        assert_eq!(
            harness.starts, 1,
            "nothing starts while the pipeline is busy"
        );

        harness.processing_finished();
        assert_eq!(harness.starts, 2);
        assert!(harness.is_recording());
    }

    #[test]
    fn two_busy_toggle_presses_cancel_out() {
        let mut harness = Harness::new();
        harness.input(active_mode(), true, false);
        harness.advance(DEBOUNCE);
        harness.input(active_mode(), true, false);

        harness.advance(DEBOUNCE);
        harness.input(active_mode(), true, false);
        harness.advance(DEBOUNCE);
        harness.input(active_mode(), true, false);

        harness.processing_finished();
        assert_eq!(
            harness.starts, 1,
            "an even number of busy presses is a no-op"
        );
        assert!(harness.is_idle());
    }

    /// The Stop button is not a toggle edge. Pressed while the pipeline is
    /// still working it is dropped, never remembered: it must not open the
    /// microphone again the moment the previous dictation lands.
    #[test]
    fn a_finish_during_processing_starts_nothing_when_the_pipeline_drains() {
        let mut harness = Harness::new();
        harness.input(active_mode(), true, false);
        harness.advance(DEBOUNCE);
        harness.finish();
        assert!(harness.is_processing());

        harness.finish();
        harness.processing_finished();
        assert_eq!(harness.starts, 1, "a stop is never a deferred start");
        assert!(harness.is_idle());
    }

    /// The button ends whatever is recording, including a recording that a
    /// command shortcut opened, which the dictation toggle would ignore.
    #[test]
    fn a_finish_ends_a_recording_another_intent_opened() {
        let mut harness = Harness::new();
        harness.input(TranscriptionIntent::Command, true, true);
        assert!(harness.is_recording());

        harness.advance(DEBOUNCE);
        harness.input(active_mode(), true, false);
        assert_eq!(
            harness.stops, 0,
            "the dictation toggle belongs to its own intent"
        );

        harness.finish();
        assert_eq!((harness.starts, harness.stops), (1, 1));
        assert!(harness.is_processing());
    }

    #[test]
    fn a_push_to_talk_release_during_the_busy_window_forgets_the_press() {
        let mut harness = Harness::new();
        press_and_hold(&mut harness);
        // A hold, so its release stops the recording instead of latching it.
        harness.advance(TAP_LATCH_THRESHOLD);
        harness.input(active_mode(), false, true);
        harness.grace_expired();
        assert!(harness.is_processing());

        // The user tapped again while the pipeline was busy, then let go before
        // it drained: the tap is over, so nothing should start.
        harness.advance(DEBOUNCE);
        harness.input(active_mode(), true, true);
        harness.input(active_mode(), false, true);

        harness.processing_finished();
        assert_eq!(harness.starts, 1);
        assert!(harness.is_idle());
    }

    #[test]
    fn a_second_intent_never_steals_a_pending_busy_press() {
        let mut harness = Harness::new();
        harness.input(active_mode(), true, false);
        harness.advance(DEBOUNCE);
        harness.input(active_mode(), true, false);

        harness.advance(DEBOUNCE);
        harness.input(active_mode(), true, false);
        harness.advance(DEBOUNCE);
        harness.input(TranscriptionIntent::ActiveModeWithPostProcess, true, false);

        harness.processing_finished();
        assert_eq!(harness.starts, 2);
        assert!(matches!(
            &harness.state.stage,
            Stage::Recording { intent, .. } if intent == &active_mode()
        ));
    }

    #[test]
    fn cancel_drops_a_remembered_press() {
        let mut harness = Harness::new();
        harness.input(active_mode(), true, false);
        harness.advance(DEBOUNCE);
        harness.input(active_mode(), true, false);
        harness.advance(DEBOUNCE);
        harness.input(active_mode(), true, false);

        harness.state.on_cancel();
        harness.processing_finished();
        assert_eq!(
            harness.starts, 1,
            "cancel means silence, not a deferred start"
        );
        assert!(harness.is_idle());
    }

    #[test]
    fn a_dictation_of_thirty_seconds_or_less_cancels_without_warning() {
        let mut harness = Harness::new();
        harness.external_press(active_mode(), false);
        harness.advance(Duration::from_secs(30));
        assert!(matches!(
            harness.cancel(CancelRequest::Ask),
            Some(Effect::CancelCapture {
                cancel_pending: false
            })
        ));
        assert!(harness.is_idle());
    }

    #[test]
    fn a_long_dictation_keeps_recording_until_cancel_is_confirmed() {
        let mut harness = Harness::new();
        harness.external_press(active_mode(), false);
        harness.advance(Duration::from_millis(30_001));
        let Some(Effect::CancelWarning(Some(prompt_id))) = harness.cancel(CancelRequest::Ask)
        else {
            panic!("Cancel must ask before stopping a long recording");
        };
        assert!(harness.cancel(CancelRequest::Ask).is_none());
        assert!(harness.is_recording());
        let keep = harness.cancel(CancelRequest::Answer {
            prompt_id,
            choice: DictationCancelChoice::Keep,
        });
        assert!(matches!(keep, Some(Effect::CancelWarning(None))));
        assert!(harness.is_recording());
        let Some(Effect::CancelWarning(Some(new_prompt))) = harness.cancel(CancelRequest::Ask)
        else {
            panic!("A new request must warn again while still recording");
        };
        let stale = harness.cancel(CancelRequest::Answer {
            prompt_id,
            choice: DictationCancelChoice::Cancel,
        });
        assert!(stale.is_none());
        assert!(harness.is_recording());
        let confirmed = harness.cancel(CancelRequest::Answer {
            prompt_id: new_prompt,
            choice: DictationCancelChoice::Cancel,
        });
        assert!(matches!(
            confirmed,
            Some(Effect::CancelCapture {
                cancel_pending: true
            })
        ));
        assert!(harness.is_idle());
    }

    #[test]
    fn letting_go_of_a_held_key_while_cancel_asks_does_not_deliver_the_dictation() {
        let mut harness = Harness::new();
        press_and_hold(&mut harness);
        harness.advance(Duration::from_millis(30_001));
        let Some(Effect::CancelWarning(Some(prompt_id))) = harness.cancel(CancelRequest::Ask)
        else {
            panic!("Cancel must ask before stopping a long recording");
        };
        harness.input(active_mode(), false, true);
        harness.advance(RELEASE_GRACE);
        harness.grace_expired();
        assert_eq!(harness.stops, 0, "the release must not stop and deliver while the question is open");
        assert!(harness.is_recording());
        let confirmed = harness.cancel(CancelRequest::Answer {
            prompt_id,
            choice: DictationCancelChoice::Cancel,
        });
        assert!(matches!(confirmed, Some(Effect::CancelCapture { .. })));
        assert!(harness.is_idle());
    }

    #[test]
    fn a_warning_cannot_cancel_a_later_dictation() {
        let mut harness = Harness::new();
        harness.external_press(active_mode(), false);
        harness.advance(Duration::from_secs(31));
        let Some(Effect::CancelWarning(Some(prompt_id))) = harness.cancel(CancelRequest::Ask)
        else {
            panic!("Expected an active cancel warning");
        };
        let stop = harness.state.on_finish("Stop recording".to_string());
        assert!(matches!(
            stop,
            Some(Effect::Stop {
                cancel_prompt: Some(_),
                ..
            })
        ));
        harness.apply(stop);
        harness.processing_finished();
        harness.external_press(active_mode(), false);
        harness.advance(Duration::from_secs(31));
        let new_warning = harness.cancel(CancelRequest::Ask);
        assert!(matches!(new_warning, Some(Effect::CancelWarning(Some(id))) if id != prompt_id));
        let stale = harness.cancel(CancelRequest::Answer {
            prompt_id,
            choice: DictationCancelChoice::Cancel,
        });
        assert!(stale.is_none());
        assert!(harness.is_recording());
    }

    #[test]
    fn external_toggles_keep_parity_inside_the_debounce_window() {
        let mut harness = Harness::new();
        harness.external_press(active_mode(), false);
        assert!(harness.is_recording());

        // 5 ms later, well inside DEBOUNCE: a keyboard repeat would be dropped,
        // but a signal or CLI edge is deliberate and must still toggle.
        harness.external_press(active_mode(), false);
        assert_eq!((harness.starts, harness.stops), (1, 1));
        assert!(harness.is_processing());
    }

    #[test]
    fn keyboard_presses_inside_the_debounce_window_are_dropped() {
        let mut harness = Harness::new();
        harness.input(active_mode(), true, false);
        harness.input(active_mode(), true, false);
        assert_eq!((harness.starts, harness.stops), (1, 0));
        assert!(harness.is_recording());
    }

    #[test]
    fn busy_classification_covers_every_edge() {
        // Toggle: alternate remember/forget, ignore releases.
        assert_eq!(
            classify_busy_input(true, false, false),
            BusyAction::Remember
        );
        assert_eq!(classify_busy_input(true, false, true), BusyAction::Forget);
        assert_eq!(classify_busy_input(false, false, false), BusyAction::Ignore);
        assert_eq!(classify_busy_input(false, false, true), BusyAction::Ignore);
        // Push-to-talk: a held key starts on drain, a release cancels it.
        assert_eq!(classify_busy_input(true, true, false), BusyAction::Remember);
        assert_eq!(classify_busy_input(true, true, true), BusyAction::Remember);
        assert_eq!(classify_busy_input(false, true, true), BusyAction::Forget);
        assert_eq!(classify_busy_input(false, true, false), BusyAction::Ignore);
    }

    #[test]
    fn a_held_dictation_warns_once_and_hands_its_capture_to_processing_at_twenty_minutes() {
        let mut harness = Harness::new();
        press_and_hold(&mut harness);
        harness.advance(Duration::from_secs(19 * 60));
        let warning = harness.state.on_timer(harness.clock);
        harness.apply(warning);
        let repeated = harness.state.on_timer(harness.clock);
        harness.apply(repeated);
        assert_eq!(harness.warnings, 1);
        assert!(harness.is_recording());

        harness.advance(Duration::from_secs(60));
        let finish = harness.state.on_timer(harness.clock);
        assert!(matches!(&finish, Some(Effect::Stop { intent, .. }) if intent == &active_mode()));
        harness.apply(finish);
        assert_eq!(harness.stops, 1);
        assert!(harness.is_processing());
        assert_eq!(harness.state.next_deadline(), None);
    }

    #[test]
    fn a_hands_free_dictation_also_finishes_at_twenty_minutes() {
        let mut harness = Harness::new();
        harness.external_press(active_mode(), false);
        harness.advance(Duration::from_secs(20 * 60));
        let finish = harness.state.on_timer(harness.clock);
        harness.apply(finish);
        assert_eq!(harness.stops, 1);
        assert!(harness.is_processing());
    }

    #[test]
    fn cancel_and_manual_stop_remove_duration_deadlines() {
        let mut harness = Harness::new();
        harness.input(active_mode(), true, false);
        harness.state.on_cancel();
        assert_eq!(harness.state.next_deadline(), None);
        harness.advance(Duration::from_secs(20 * 60));
        assert!(harness.state.on_timer(harness.clock).is_none());

        harness.input(active_mode(), true, false);
        harness.finish();
        harness.advance(Duration::from_secs(20 * 60));
        assert!(harness.state.on_timer(harness.clock).is_none());
        assert_eq!(harness.stops, 1);
    }

    #[test]
    fn duration_finish_clears_a_pending_key_release() {
        let mut harness = Harness::new();
        press_and_hold(&mut harness);
        harness.advance(Duration::from_secs(20 * 60) - RELEASE_GRACE);
        harness.input(active_mode(), false, true);
        harness.advance(RELEASE_GRACE);
        let finish = harness.state.on_timer(harness.clock);
        harness.apply(finish);
        assert_eq!(harness.stops, 1);
        assert_eq!(harness.state.next_deadline(), None);
        assert!(harness.state.on_grace_expired().is_none());
    }

    /// A cancel while the pipeline still works abandons it, so the next press
    /// records instead of waiting for a result nobody will see.
    #[test]
    fn a_cancel_during_processing_lets_the_next_press_record() {
        let mut harness = Harness::new();
        press_and_hold(&mut harness);
        harness.advance(TAP_LATCH_THRESHOLD);
        harness.input(active_mode(), false, true);
        harness.advance(RELEASE_GRACE);
        harness.grace_expired();
        assert!(harness.is_processing());

        harness.state.on_cancel();
        harness.advance(DEBOUNCE);
        press_and_hold(&mut harness);
        assert_eq!(
            harness.starts, 2,
            "the press after a cancel starts a recording"
        );
        assert!(harness.is_recording());
    }

    /// The pipeline a cancel abandoned still finishes later, when the next
    /// recording may be open. Its finish must neither end that recording nor
    /// set the overlay and the tray idle over it.
    #[test]
    fn an_abandoned_pipeline_finishing_leaves_the_next_recording_alone() {
        let mut harness = Harness::new();
        harness.input(active_mode(), true, false);
        harness.advance(DEBOUNCE);
        harness.input(active_mode(), true, false);
        let abandoned = harness.handed_over.expect("the toggle handed its run over");

        harness.state.on_cancel();
        harness.advance(DEBOUNCE);
        harness.input(active_mode(), true, false);
        assert!(harness.is_recording());

        harness.processing_finished_for(abandoned);
        assert!(
            harness.is_recording(),
            "an abandoned run's finish must not end the next recording"
        );
        assert_eq!(harness.settles, 0, "nor show idle over it");
    }

    /// The idle the overlay and the tray show comes from the machine once the
    /// pipeline it waits for is done, and a press remembered meanwhile
    /// records only after that idle, so nothing hides the new recording.
    #[test]
    fn a_remembered_press_records_after_the_pipeline_settles() {
        let mut harness = Harness::new();
        harness.input(active_mode(), true, false);
        harness.advance(DEBOUNCE);
        harness.input(active_mode(), true, false);
        harness.advance(DEBOUNCE);
        harness.input(active_mode(), true, false);
        assert_eq!(
            harness.settles, 0,
            "nothing settles while the pipeline works"
        );

        let run_id = harness.handed_over.expect("the toggle handed its run over");
        let effect = harness.state.on_processing_finished(run_id);
        assert!(
            matches!(&effect, Some(Effect::Settled(Some(request))) if request.intent == active_mode()),
            "the finish settles the UI and carries the remembered press"
        );
        harness.apply(effect);
        assert_eq!((harness.starts, harness.settles), (2, 1));
        assert!(harness.is_recording());
    }

    /// A press held through the drain started its key-down long before the
    /// drain, so letting go is the end of a hold, not a tap that latches.
    #[test]
    fn a_press_held_through_the_drain_stops_on_release() {
        let mut harness = Harness::new();
        press_and_hold(&mut harness);
        harness.advance(TAP_LATCH_THRESHOLD);
        harness.input(active_mode(), false, true);
        harness.advance(RELEASE_GRACE);
        harness.grace_expired();
        assert!(harness.is_processing());

        press_and_hold(&mut harness);
        harness.advance(Duration::from_secs(2));
        harness.processing_finished();
        assert!(harness.is_recording());

        harness.advance(Duration::from_millis(100));
        harness.input(active_mode(), false, true);
        harness.advance(RELEASE_GRACE);
        harness.grace_expired();
        assert_eq!(
            (harness.starts, harness.stops, harness.latches),
            (2, 2, 0),
            "a two-second hold is not a tap"
        );
    }

    /// A tap is timed key to key. Read 500 ms after its press because the
    /// coordinator was busy, a release that came 100 ms after it still latches.
    #[test]
    fn a_tap_taken_late_still_latches() {
        let mut harness = Harness::new();
        press_and_hold(&mut harness);
        let released_at = harness.clock + Duration::from_millis(100);
        harness.advance(Duration::from_millis(500));
        let effect = harness.state.on_input(
            InputEvent {
                intent: active_mode(),
                shortcut_label: "test".to_string(),
                is_pressed: false,
                push_to_talk: true,
                external: false,
                at: released_at,
            },
            harness.clock,
        );
        harness.apply(effect);
        harness.advance(RELEASE_GRACE);
        harness.grace_expired();
        assert_eq!(
            (harness.stops, harness.latches),
            (0, 1),
            "a 100 ms tap latches however late it is read"
        );
        assert!(harness.is_recording());
    }

    /// One input of the cancel-question properties below, checked as it
    /// lands. `asked` holds every question asked so far, oldest first.
    ///
    /// Two fixed bugs are held here: letting go of the key while the cancel
    /// question is open stopped and pasted the dictation, and an old
    /// question's answer could cancel a later dictation. Along the way, a run
    /// is never handed over more often than one started.
    fn cancel_question_step(harness: &mut Harness, asked: &mut Vec<u64>, action: u64, at: &str) {
        let asking = matches!(
            harness.state.stage,
            Stage::Recording {
                cancel_prompt: Some(_),
                ..
            }
        );
        let current = asked.last().copied();
        let stops = harness.stops;
        let stage = std::mem::discriminant(&harness.state.stage);
        match action {
            0 => harness.input(active_mode(), true, true),
            1 => harness.input(active_mode(), false, true),
            2 => {
                harness.advance(RELEASE_GRACE);
                harness.grace_expired();
            }
            3 => harness.advance(Duration::from_secs(31)),
            4 => {
                let effect = harness.cancel(CancelRequest::Ask);
                if let Some(Effect::CancelWarning(Some(id))) = &effect {
                    asked.push(*id);
                }
                harness.apply(effect);
            }
            5 | 6 => {
                let Some(&prompt_id) = asked.last() else {
                    return;
                };
                let choice = if action == 5 {
                    DictationCancelChoice::Keep
                } else {
                    DictationCancelChoice::Cancel
                };
                let effect = harness.cancel(CancelRequest::Answer { prompt_id, choice });
                harness.apply(effect);
            }
            7 => {
                // An answer to the first question ever asked, which is stale
                // once a later one was asked.
                let Some(&stale) = asked.first() else {
                    return;
                };
                if Some(stale) == current {
                    return;
                }
                let effect = harness.cancel(CancelRequest::Answer {
                    prompt_id: stale,
                    choice: DictationCancelChoice::Cancel,
                });
                assert!(effect.is_none(), "{at}: a stale answer acted");
                assert_eq!(
                    std::mem::discriminant(&harness.state.stage),
                    stage,
                    "{at}: a stale answer moved the dictation"
                );
            }
            8 => {
                if harness.is_processing() {
                    harness.processing_finished();
                }
            }
            _ => harness.input(active_mode(), true, false),
        }
        if asking && matches!(action, 1..=3) {
            assert_eq!(
                harness.stops, stops,
                "{at}: input stopped a dictation while the cancel question was open"
            );
        }
        assert!(
            harness.stops <= harness.starts,
            "{at}: more runs handed over than started"
        );
    }

    /// The cancel-question properties over 1,500 seeded walks of 40 inputs.
    #[test]
    fn no_input_order_stops_a_dictation_the_cancel_question_still_holds() {
        let mut seed: u64 = 0x5eed_c0de;
        let mut next = move |bound: u64| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed % bound
        };
        for walk in 0..1_500 {
            let mut harness = Harness::new();
            let mut asked = Vec::new();
            for step in 0..40 {
                let action = next(10);
                cancel_question_step(
                    &mut harness,
                    &mut asked,
                    action,
                    &format!("walk {walk} step {step}"),
                );
            }
        }
    }

    /// The same properties for every sequence of up to five inputs, all
    /// 10^5 of them: a proof within that bound rather than a sample. The
    /// release bug needs exactly five (press, 31 s, ask, release, grace).
    #[test]
    fn every_five_input_sequence_keeps_the_cancel_question_holding() {
        const INPUTS: u64 = 10;
        const LENGTH: u32 = 5;
        for sequence in 0..INPUTS.pow(LENGTH) {
            let mut harness = Harness::new();
            let mut asked = Vec::new();
            let mut rest = sequence;
            for step in 0..LENGTH {
                let action = rest % INPUTS;
                rest /= INPUTS;
                cancel_question_step(
                    &mut harness,
                    &mut asked,
                    action,
                    &format!("sequence {sequence:05} step {step}"),
                );
            }
        }
    }
}
