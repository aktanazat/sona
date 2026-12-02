//! Deterministic text delivery.
//!
//! Target apps do not give Sona an insertion acknowledgement for keyboard or
//! clipboard requests. This module therefore treats delivery as a one-shot
//! operation: it may fall back only before a dispatch, never after an uncertain
//! dispatch. The result is a typed receipt that history can persist without
//! claiming more certainty than the platform provides.

use crate::clipboard::{self, ClipboardDispatch};
use crate::modes::{elapsed_ms, DeliveryPlan};
use crate::settings::{ClipboardHandling, PasteMethod};
use serde::{Deserialize, Serialize};
use specta::Type;
use std::borrow::Cow;
use std::time::{Instant, SystemTime, UNIX_EPOCH};
use tauri::AppHandle;

mod call_chat;
pub use call_chat::{announce, CallChatResult};

#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Eq, Serialize, Type)]
#[serde(rename_all = "snake_case")]
pub enum DeliveryMethod {
    #[default]
    None,
    AccessibilityInsertion,
    ClipboardPaste,
    DirectTyping,
    SubmitKey,
    ExternalScript,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Eq, Serialize, Type)]
#[serde(rename_all = "snake_case")]
pub enum DeliveryOutcome {
    /// The operating system confirmed the Accessibility set operation.
    Delivered,
    /// The selected mechanism did not issue any insertion/paste event.
    #[default]
    DefinitelyNotDispatched,
    /// Input was sent or may have reached the target, but the target cannot
    /// confirm it. Never retry this outcome.
    DispatchedButUnconfirmed,
    /// Dispatched through synthetic key events while macOS held Secure Event
    /// Input, which is the one condition under which those events are known
    /// to be dropped before any application sees them. Still unconfirmed —
    /// the platform never reports where a key event landed — but not the same
    /// unconfirmed as an ordinary paste, because here Sona knows the target
    /// was locked to exactly the mechanism it used. Never retry.
    DispatchedUnderSecureInput,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize, Type)]
pub struct DeliveryReceipt {
    pub method: DeliveryMethod,
    pub outcome: DeliveryOutcome,
    pub dispatched_at_ms: u64,
    /// Time to Sona's outcome for this attempt, not time to insertion in the target.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub observation_ms: Option<u64>,
}

impl DeliveryReceipt {
    pub fn not_dispatched() -> Self {
        Self::new(
            DeliveryMethod::None,
            DeliveryOutcome::DefinitelyNotDispatched,
        )
    }

    fn new(method: DeliveryMethod, outcome: DeliveryOutcome) -> Self {
        Self {
            method,
            outcome,
            dispatched_at_ms: now_ms(),
            observation_ms: None,
        }
    }

    pub(crate) fn observed_since(mut self, started_at: Instant) -> Self {
        if self.method != DeliveryMethod::None {
            self.observation_ms = elapsed_ms(started_at, Instant::now());
        }
        self
    }
}

/// What became of one delivery.
pub enum Delivery {
    /// The route ran, and the receipt says how far it got.
    Attempted(DeliveryReceipt),
    /// Nothing went out: keyboard focus left the control that had it when
    /// the recording stopped. The words come back exactly as they were given.
    FocusMoved {
        receipt: DeliveryReceipt,
        text: String,
    },
    SubmitRefused {
        receipt: DeliveryReceipt,
        text: String,
        refusal: SubmitRefusal,
    },
}

/// The control keyboard input went to when the recording stopped. Delivery
/// compares it with the control that has focus once the text is ready, so a
/// dictation never lands in, or gets submitted to, a window the user switched
/// to while it was transcribed.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct KeyboardFocus {
    /// The frontmost app's process id.
    pub(crate) pid: Option<i32>,
    /// `CFHash` of the focused accessibility element. Equal elements hash
    /// equally, so the same control always matches itself.
    pub(crate) element: Option<usize>,
    pub(crate) editable: bool,
    pub(crate) require_confirmed_control: bool,
}

impl KeyboardFocus {
    /// Reads the focus now. Off macOS nothing is read, and delivery goes ahead
    /// as it always has.
    pub fn now() -> Self {
        #[cfg(target_os = "macos")]
        {
            crate::context::macos::keyboard_focus()
        }

        #[cfg(not(target_os = "macos"))]
        {
            Self::default()
        }
    }

    pub(crate) fn for_spoken_send() -> Self {
        #[cfg(target_os = "macos")]
        {
            crate::context::macos::keyboard_focus_for_spoken_send()
        }
        #[cfg(not(target_os = "macos"))]
        {
            Self::default()
        }
    }

    fn confirms_text_field(self, current: Self) -> bool {
        self.editable
            && current.editable
            && self.pid.is_some()
            && self.pid == current.pid
            && self.element.is_some()
            && self.element == current.element
    }

    pub(crate) fn requiring_confirmation(mut self) -> Self {
        self.require_confirmed_control = true;
        self
    }

    /// Ordinary stops refuse a proven change. A stop made from the keyed cancel
    /// warning may deliver only once the control it displaced is confirmed.
    /// Whether `current` is known to be another control. A part either read
    /// could not reach proves nothing, so it never refuses a delivery.
    fn differs_from(self, current: Self) -> bool {
        if self.require_confirmed_control {
            return self.pid.is_none()
                || self.element.is_none()
                || self.pid != current.pid
                || self.element != current.element;
        }
        fn known_and_different<T: PartialEq>(stopped: Option<T>, current: Option<T>) -> bool {
            matches!((stopped, current), (Some(stopped), Some(current)) if stopped != current)
        }
        known_and_different(self.pid, current.pid)
            || known_and_different(self.element, current.element)
    }
}

/// Dispatches text from one frozen mode. Optional learning reads its own consent.
///
/// This function owns the two decisions every route shares: the exact text
/// that gets dispatched, and what still has to happen once a route dispatched
/// it. Routes below only move bytes. When keyboard focus left the control
/// that had it at `stopped_at`, nothing goes out and the words come back.
pub fn deliver(
    app: &AppHandle,
    text: String,
    settings: &DeliveryPlan,
    stopped_at: KeyboardFocus,
) -> Delivery {
    let started_at = Instant::now();
    if let Some(refusal) = settings
        .submit
        .and_then(SubmitRequest::spoken_target)
        .and_then(spoken_submit_refusal)
    {
        return Delivery::SubmitRefused {
            receipt: DeliveryReceipt::new(
                primary_method(settings),
                DeliveryOutcome::DefinitelyNotDispatched,
            )
            .observed_since(started_at),
            text,
            refusal,
        };
    }
    let composed = compose_final_text(&text, settings);
    #[cfg(target_os = "macos")]
    let observation = if settings.submit.is_none()
        && !matches!(
            settings.paste_method,
            PasteMethod::None | PasteMethod::ExternalScript
        ) {
        crate::context::macos::corrections::prepare(app, &composed)
    } else {
        crate::context::macos::corrections::cancel();
        None
    };
    let focus_moved = focus_left(settings, stopped_at, KeyboardFocus::now);
    let receipt = if focus_moved {
        log::warn!("Keyboard focus could not be confirmed; text was not delivered");
        DeliveryReceipt::new(
            primary_method(settings),
            DeliveryOutcome::DefinitelyNotDispatched,
        )
    } else {
        dispatch(app, &composed, settings)
    }
    .observed_since(started_at);
    #[cfg(target_os = "macos")]
    if let Some(observation) = observation {
        let _ = observation.send(receipt.outcome);
    }
    if focus_moved {
        Delivery::FocusMoved { receipt, text }
    } else {
        Delivery::Attempted(receipt)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SubmitRequest {
    Configured(crate::settings::AutoSubmitKey),
    SpokenEnter { target: KeyboardFocus, run_id: u64 },
}

impl SubmitRequest {
    pub(crate) fn key(self) -> crate::settings::AutoSubmitKey {
        match self {
            Self::Configured(key) => key,
            Self::SpokenEnter { .. } => crate::settings::AutoSubmitKey::Enter,
        }
    }

    pub(crate) fn spoken_target(self) -> Option<KeyboardFocus> {
        match self {
            Self::Configured(_) => None,
            Self::SpokenEnter { target, .. } => Some(target),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SubmitRefusal {
    FocusUnconfirmed,
    SecureInput,
    InputUnavailable,
    PasteUnconfirmed,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SubmitOutcome {
    Refused(SubmitRefusal),
    Requested,
    Unconfirmed,
}

impl SubmitOutcome {
    pub(crate) fn receipt(self) -> DeliveryReceipt {
        let outcome = match self {
            Self::Refused(_) => DeliveryOutcome::DefinitelyNotDispatched,
            Self::Requested | Self::Unconfirmed => DeliveryOutcome::DispatchedButUnconfirmed,
        };
        DeliveryReceipt::new(DeliveryMethod::SubmitKey, outcome)
    }
}

pub(crate) fn spoken_submit_refusal(stopped_at: KeyboardFocus) -> Option<SubmitRefusal> {
    if secure_input_holds_keys_now() {
        Some(SubmitRefusal::SecureInput)
    } else if !stopped_at.confirms_text_field(KeyboardFocus::for_spoken_send()) {
        Some(SubmitRefusal::FocusUnconfirmed)
    } else {
        None
    }
}

pub(crate) fn submit_spoken(
    app: &AppHandle,
    stopped_at: KeyboardFocus,
    run_id: u64,
) -> SubmitOutcome {
    clipboard::send_auto_submit(
        app,
        SubmitRequest::SpokenEnter {
            target: stopped_at,
            run_id,
        },
    )
}

/// Begins copying the clipboard aside while the words are still spoken, for
/// a route that may paste through it, so the paste finds every type a slow
/// app renders already read instead of waiting for them.
#[cfg(target_os = "macos")]
pub fn copy_clipboard_aside(settings: &DeliveryPlan) {
    if is_clipboard_family(settings.paste_method) {
        clipboard::PasteboardSnapshot::copy_general_aside();
    }
}

fn dispatch(app: &AppHandle, text: &str, settings: &DeliveryPlan) -> DeliveryReceipt {
    let primary = primary_method(settings);
    #[cfg(target_os = "macos")]
    if should_prefer_accessibility(settings) {
        match crate::context::macos::insert_into_focused_editable(text) {
            crate::context::macos::AccessibilityInsertion::Delivered => {
                finish_after_dispatch(app, settings, text);
                return DeliveryReceipt::new(
                    DeliveryMethod::AccessibilityInsertion,
                    DeliveryOutcome::Delivered,
                );
            }
            crate::context::macos::AccessibilityInsertion::DispatchedButUnconfirmed => {
                // Same certainty class as a clipboard chord that returned
                // without a local error: the request left Sona. The user's
                // configured finishing applies to both.
                finish_after_dispatch(app, settings, text);
                return DeliveryReceipt::new(
                    DeliveryMethod::AccessibilityInsertion,
                    DeliveryOutcome::DispatchedButUnconfirmed,
                );
            }
            crate::context::macos::AccessibilityInsertion::NotDispatched => {
                // Only this branch may use a fallback. The AX request did not
                // commit a value, so no duplicate text can result.
            }
        }
    }

    // Sampled before dispatch, because that is when the events go out and
    // Secure Event Input can end at any moment. Sona already runs this
    // monitor for its own shortcuts; asking it here is what keeps a
    // suppressed paste distinguishable from an ordinary unconfirmed one.
    let dispatched = dispatched_outcome(settings.paste_method, secure_input_holds_keys_now());

    let clipboard_dispatch = clipboard::paste_frozen(text, app, settings);
    if clipboard_dispatch_owes_finishing(&clipboard_dispatch) {
        finish_after_dispatch(app, settings, text);
    }

    match clipboard_dispatch {
        ClipboardDispatch::DefinitelyNotDispatched(error) => {
            log::warn!("Text delivery was not dispatched: {error}");
            DeliveryReceipt::new(primary, DeliveryOutcome::DefinitelyNotDispatched)
        }
        // Every state that reached a backend carries the same certainty: the
        // platform never reports where the insertion landed. What each of them
        // still owes the user was decided once, above.
        ClipboardDispatch::Dispatched
        | ClipboardDispatch::DispatchedWithBackendError
        | ClipboardDispatch::DispatchedAndFinished => DeliveryReceipt::new(primary, dispatched),
    }
}

/// Whether the user left the control that had focus when the recording
/// stopped. Only routes where Sona inserts at the focus are checked: `None`
/// inserts nothing, and an external script picks its own target.
fn focus_left(
    settings: &DeliveryPlan,
    stopped_at: KeyboardFocus,
    now: impl FnOnce() -> KeyboardFocus,
) -> bool {
    sona_inserts(settings.paste_method) && stopped_at.differs_from(now())
}

/// Whether this route inserts text by posting synthetic key events, which is
/// what Secure Event Input suppresses. Accessibility insertion is not one of
/// them (it is a cross-process attribute write, and it refuses secure fields
/// on its own), and an external script owns whatever mechanism it chooses.
fn uses_synthetic_keys(method: PasteMethod) -> bool {
    is_clipboard_family(method) || method == PasteMethod::Direct
}

/// The receipt value for a route that has dispatched. The platform never says
/// where a key event landed, so neither of these claims delivery; they differ
/// in whether Sona knows the events were posted into a system that drops
/// them.
fn dispatched_outcome(method: PasteMethod, secure_input_active: bool) -> DeliveryOutcome {
    if secure_input_active && uses_synthetic_keys(method) {
        DeliveryOutcome::DispatchedUnderSecureInput
    } else {
        DeliveryOutcome::DispatchedButUnconfirmed
    }
}

/// Live Secure Event Input check. Only macOS has the state.
fn secure_input_holds_keys_now() -> bool {
    #[cfg(target_os = "macos")]
    {
        crate::secure_input::is_enabled_now()
    }

    #[cfg(not(target_os = "macos"))]
    {
        false
    }
}

/// The one place a trailing space is added, so every route dispatches the same
/// string and the receipt describes the same delivery.
fn compose_final_text<'a>(text: &'a str, settings: &DeliveryPlan) -> Cow<'a, str> {
    if settings.append_trailing_space {
        Cow::Owned(format!("{text} "))
    } else {
        Cow::Borrowed(text)
    }
}

fn primary_method(settings: &DeliveryPlan) -> DeliveryMethod {
    match settings.paste_method {
        PasteMethod::None => DeliveryMethod::None,
        PasteMethod::Direct => DeliveryMethod::DirectTyping,
        PasteMethod::ExternalScript => DeliveryMethod::ExternalScript,
        PasteMethod::CtrlV | PasteMethod::CtrlShiftV | PasteMethod::ShiftInsert => {
            DeliveryMethod::ClipboardPaste
        }
    }
}

/// Accessibility insertion is a better *implementation* of the clipboard-paste
/// intent: it writes at the caret, leaves the clipboard alone, and can confirm
/// the result. It is not a better implementation of the other methods —
/// `Direct` is chosen precisely for targets where paste and AX do not work
/// (terminals, VMs, remote desktops), and `ExternalScript` delegates insertion
/// entirely. Preferring AX for those would discard the user's explicit choice.
#[cfg(target_os = "macos")]
fn should_prefer_accessibility(settings: &DeliveryPlan) -> bool {
    is_clipboard_family(settings.paste_method)
}

fn is_clipboard_family(method: PasteMethod) -> bool {
    matches!(
        method,
        PasteMethod::CtrlV | PasteMethod::CtrlShiftV | PasteMethod::ShiftInsert
    )
}

/// What a dispatch state owes the user, in one place.
///
/// An exhaustive match, not a `matches!`: a new dispatch state has to state
/// its own answer here rather than inheriting a silent `false`.
fn clipboard_dispatch_owes_finishing(dispatch: &ClipboardDispatch) -> bool {
    match dispatch {
        // The one state that proves a route invoked its input backend.
        ClipboardDispatch::Dispatched => true,
        // Nothing was dispatched; or a backend error left the insertion
        // unproven, so no submit key and no clipboard rewrite may follow it;
        // or the reliable transaction already ran this mode's finishing,
        // timed against the target's own paste receipt.
        ClipboardDispatch::DefinitelyNotDispatched(_)
        | ClipboardDispatch::DispatchedWithBackendError
        | ClipboardDispatch::DispatchedAndFinished => false,
    }
}

/// What Sona still owes the user after a route dispatched text.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Finishing {
    submit: Option<SubmitRequest>,
    copy_final_to_clipboard: bool,
}

/// Sona owes finishing exactly for the insertions it performs itself. `None`
/// dispatched nothing, and an external script owns everything after its own
/// insertion — pressing Enter or rewriting the clipboard behind it would fight
/// the script.
fn finishing_plan(settings: &DeliveryPlan) -> Finishing {
    let handy_inserted = sona_inserts(settings.paste_method);
    Finishing {
        submit: handy_inserted.then_some(settings.submit).flatten(),
        copy_final_to_clipboard: handy_inserted
            && settings.clipboard_handling == ClipboardHandling::CopyToClipboard,
    }
}

/// The methods where Sona inserts the text at the keyboard focus itself.
fn sona_inserts(method: PasteMethod) -> bool {
    is_clipboard_family(method) || method == PasteMethod::Direct
}

/// Gives the target application time to process the insertion before the
/// submit key, so Enter cannot arrive ahead of the text.
const AUTO_SUBMIT_DELAY_MS: u64 = 50;

/// Runs the finishing steps for a dispatch that already happened. A failure
/// here is logged and never retried: the text is already on its way.
fn finish_after_dispatch(app: &AppHandle, settings: &DeliveryPlan, text: &str) {
    let finishing = finishing_plan(settings);

    if let Some(request) = finishing.submit {
        std::thread::sleep(std::time::Duration::from_millis(AUTO_SUBMIT_DELAY_MS));
        let _ = clipboard::send_auto_submit(app, request);
    }
    if finishing.copy_final_to_clipboard {
        if let Err(error) = clipboard::write_text_to_clipboard(app, text) {
            log::warn!("Delivery dispatched, but copying final text failed: {error}");
        }
    }
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|elapsed| u64::try_from(elapsed.as_millis()).ok())
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::settings::{AutoSubmitKey, TypingTool};

    const EVERY_METHOD: [PasteMethod; 6] = [
        PasteMethod::CtrlV,
        PasteMethod::CtrlShiftV,
        PasteMethod::ShiftInsert,
        PasteMethod::Direct,
        PasteMethod::ExternalScript,
        PasteMethod::None,
    ];

    fn plan(paste_method: PasteMethod) -> DeliveryPlan {
        DeliveryPlan {
            paste_method,
            clipboard_handling: ClipboardHandling::DontModify,
            submit: None,
            auto_submit_key: AutoSubmitKey::Enter,
            append_trailing_space: false,
            paste_delay_ms: 0,
            paste_delay_after_ms: 0,
            reliable_paste: false,
            typing_tool: TypingTool::Auto,
            external_script_path: None,
        }
    }

    #[test]
    fn spoken_send_requires_a_known_unchanged_text_field() {
        let stopped = KeyboardFocus {
            pid: Some(100),
            element: Some(7),
            editable: true,
            ..KeyboardFocus::default()
        };
        assert!(stopped.confirms_text_field(stopped));
        for current in [
            KeyboardFocus::default(),
            KeyboardFocus {
                pid: None,
                ..stopped
            },
            KeyboardFocus {
                element: None,
                ..stopped
            },
            KeyboardFocus {
                pid: Some(200),
                ..stopped
            },
            KeyboardFocus {
                element: Some(8),
                ..stopped
            },
            KeyboardFocus {
                editable: false,
                ..stopped
            },
        ] {
            assert!(!stopped.confirms_text_field(current), "{current:?}");
        }
        assert!(!KeyboardFocus {
            editable: false,
            ..stopped
        }
        .confirms_text_field(stopped));
    }

    #[test]
    fn spoken_send_receipts_never_claim_the_target_submitted() {
        for (result, expected) in [
            (
                SubmitOutcome::Refused(SubmitRefusal::FocusUnconfirmed),
                DeliveryOutcome::DefinitelyNotDispatched,
            ),
            (
                SubmitOutcome::Refused(SubmitRefusal::SecureInput),
                DeliveryOutcome::DefinitelyNotDispatched,
            ),
            (
                SubmitOutcome::Refused(SubmitRefusal::InputUnavailable),
                DeliveryOutcome::DefinitelyNotDispatched,
            ),
            (
                SubmitOutcome::Refused(SubmitRefusal::PasteUnconfirmed),
                DeliveryOutcome::DefinitelyNotDispatched,
            ),
            (
                SubmitOutcome::Requested,
                DeliveryOutcome::DispatchedButUnconfirmed,
            ),
            (
                SubmitOutcome::Unconfirmed,
                DeliveryOutcome::DispatchedButUnconfirmed,
            ),
        ] {
            let receipt = result.receipt();
            assert_eq!(receipt.method, DeliveryMethod::SubmitKey);
            assert_eq!(receipt.outcome, expected);
        }
    }

    /// The H1 regression trap: Accessibility insertion replaces the clipboard
    /// chord only. `Direct` and `ExternalScript` are explicit mechanism
    /// choices and must reach their own backend.
    #[test]
    fn accessibility_replaces_only_the_clipboard_family() {
        assert!(is_clipboard_family(PasteMethod::CtrlV));
        assert!(is_clipboard_family(PasteMethod::CtrlShiftV));
        assert!(is_clipboard_family(PasteMethod::ShiftInsert));
        assert!(!is_clipboard_family(PasteMethod::Direct));
        assert!(!is_clipboard_family(PasteMethod::ExternalScript));
        assert!(!is_clipboard_family(PasteMethod::None));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn accessibility_preference_follows_the_clipboard_family() {
        for method in EVERY_METHOD {
            assert_eq!(
                should_prefer_accessibility(&plan(method)),
                is_clipboard_family(method),
                "accessibility preference for {method:?}"
            );
        }
    }

    #[test]
    fn trailing_space_is_appended_once_for_every_route() {
        for method in EVERY_METHOD {
            let mut settings = plan(method);
            settings.append_trailing_space = true;
            assert_eq!(
                compose_final_text("hello", &settings),
                "hello ",
                "composed text for {method:?}"
            );

            settings.append_trailing_space = false;
            assert_eq!(
                compose_final_text("hello", &settings),
                "hello",
                "composed text for {method:?}"
            );
        }
    }

    #[test]
    fn every_handy_insertion_finishes_the_configured_way() {
        for method in [
            PasteMethod::CtrlV,
            PasteMethod::CtrlShiftV,
            PasteMethod::ShiftInsert,
            PasteMethod::Direct,
        ] {
            let mut settings = plan(method);
            settings.submit = Some(SubmitRequest::Configured(AutoSubmitKey::Enter));
            settings.clipboard_handling = ClipboardHandling::CopyToClipboard;
            assert_eq!(
                finishing_plan(&settings),
                Finishing {
                    submit: settings.submit,
                    copy_final_to_clipboard: true,
                },
                "finishing for {method:?}"
            );
        }
    }

    #[test]
    fn external_script_and_disabled_delivery_never_finish_in_handy() {
        for method in [PasteMethod::ExternalScript, PasteMethod::None] {
            let mut settings = plan(method);
            settings.submit = Some(SubmitRequest::Configured(AutoSubmitKey::Enter));
            settings.clipboard_handling = ClipboardHandling::CopyToClipboard;
            assert_eq!(
                finishing_plan(&settings),
                Finishing {
                    submit: None,
                    copy_final_to_clipboard: false,
                },
                "finishing for {method:?}"
            );
        }
    }

    #[test]
    fn finishing_stays_off_when_the_user_disabled_it() {
        for method in EVERY_METHOD {
            assert_eq!(
                finishing_plan(&plan(method)),
                Finishing {
                    submit: None,
                    copy_final_to_clipboard: false,
                },
                "finishing for {method:?}"
            );
        }
    }
    #[test]
    fn only_a_dispatched_clipboard_route_earns_coordinator_finishing() {
        assert!(clipboard_dispatch_owes_finishing(
            &ClipboardDispatch::Dispatched
        ));
        assert!(!clipboard_dispatch_owes_finishing(
            &ClipboardDispatch::DefinitelyNotDispatched("refused".to_string())
        ));
        assert!(!clipboard_dispatch_owes_finishing(
            &ClipboardDispatch::DispatchedWithBackendError
        ));
        assert!(!clipboard_dispatch_owes_finishing(
            &ClipboardDispatch::DispatchedAndFinished
        ));
    }

    /// Text dictated into one window must not be typed into, or submitted
    /// in, the window the user switched to while it was transcribed. Only a
    /// part both reads reached can prove a move; anything unread keeps the
    /// old behavior of delivering.
    #[test]
    fn delivery_refuses_a_control_the_user_left_after_stopping() {
        let stopped_at = KeyboardFocus {
            pid: Some(100),
            element: Some(7),
            ..KeyboardFocus::default()
        };
        let moved = [
            KeyboardFocus {
                pid: Some(200),
                element: Some(9),
                ..KeyboardFocus::default()
            },
            KeyboardFocus {
                pid: Some(100),
                element: Some(8),
                ..KeyboardFocus::default()
            },
            KeyboardFocus {
                pid: Some(200),
                element: None,
                ..KeyboardFocus::default()
            },
        ];
        let unproven = [
            stopped_at,
            KeyboardFocus {
                pid: Some(100),
                element: None,
                ..KeyboardFocus::default()
            },
            KeyboardFocus::default(),
        ];

        for method in EVERY_METHOD {
            let mut settings = plan(method);
            settings.submit = Some(SubmitRequest::Configured(AutoSubmitKey::Enter));
            for current in moved {
                assert_eq!(
                    focus_left(&settings, stopped_at, || current),
                    sona_inserts(method),
                    "{method:?} after focus moved to {current:?}"
                );
            }
            for current in unproven {
                assert!(
                    !focus_left(&settings, stopped_at, || current),
                    "{method:?} with focus {current:?}"
                );
            }
            assert!(
                !focus_left(&settings, KeyboardFocus::default(), || moved[0]),
                "{method:?} with nothing read at stop"
            );
        }
    }

    #[test]
    fn stop_from_cancel_warning_delivers_only_to_the_restored_control() {
        let original = KeyboardFocus {
            pid: Some(100),
            element: Some(7),
            ..KeyboardFocus::default()
        };
        let warning = KeyboardFocus {
            element: Some(8),
            ..original
        };
        let unknown_control = KeyboardFocus {
            element: None,
            ..original
        };
        let stopped_at = original.requiring_confirmation();
        let settings = plan(PasteMethod::CtrlV);

        assert!(focus_left(&settings, stopped_at, || warning));
        assert!(focus_left(&settings, stopped_at, || unknown_control));
        assert!(focus_left(
            &settings,
            unknown_control.requiring_confirmation(),
            || original
        ));
        assert!(!focus_left(&settings, stopped_at, || original));
    }

    /// A dictation that vanishes into a password field used to produce the
    /// same receipt as one that landed. Secure Event Input is the one thing
    /// Sona can observe about that, and only the routes it actually
    /// suppresses may carry the distinction.
    #[test]
    fn secure_input_separates_a_suppressed_dispatch_from_an_ordinary_one() {
        for method in EVERY_METHOD {
            assert_eq!(
                dispatched_outcome(method, false),
                DeliveryOutcome::DispatchedButUnconfirmed,
                "no secure input, {method:?}"
            );
        }

        for method in [
            PasteMethod::CtrlV,
            PasteMethod::CtrlShiftV,
            PasteMethod::ShiftInsert,
            PasteMethod::Direct,
        ] {
            assert_eq!(
                dispatched_outcome(method, true),
                DeliveryOutcome::DispatchedUnderSecureInput,
                "secure input, {method:?}"
            );
        }

        // An external script owns its own insertion mechanism, and `None`
        // dispatched nothing, so neither may blame Secure Input.
        for method in [PasteMethod::ExternalScript, PasteMethod::None] {
            assert_eq!(
                dispatched_outcome(method, true),
                DeliveryOutcome::DispatchedButUnconfirmed,
                "secure input, {method:?}"
            );
        }
    }

    /// A receipt is persisted history. Any new field carrying transcript text
    /// would leak it into the delivery record, so the field set is pinned.
    #[test]
    fn receipt_serializes_exactly_the_content_free_field_set() {
        let receipt = DeliveryReceipt::new(
            DeliveryMethod::ClipboardPaste,
            DeliveryOutcome::DispatchedButUnconfirmed,
        )
        .observed_since(Instant::now());
        let serialized = serde_json::to_value(&receipt).expect("receipt serializes");
        let mut fields = serialized
            .as_object()
            .expect("receipt is a JSON object")
            .keys()
            .cloned()
            .collect::<Vec<_>>();
        fields.sort();

        assert_eq!(
            fields,
            ["dispatched_at_ms", "method", "observation_ms", "outcome"]
        );
    }
}
