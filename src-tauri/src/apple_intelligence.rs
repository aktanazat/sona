use crate::meeting::local_generator::AppleIntelligenceBlocker;
use std::collections::HashMap;
use std::ffi::{CStr, CString};
use std::future::Future;
use std::os::raw::{c_char, c_int};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{LazyLock, Mutex};
use std::time::Duration;
use tokio::sync::oneshot;

#[repr(C)]
pub struct AppleLLMResponse {
    pub response: *mut c_char,
    pub success: c_int,
    pub error_message: *mut c_char,
    pub failure_kind: c_int,
}

extern "C" {
    pub fn apple_intelligence_status() -> c_int;
    pub fn free_apple_llm_response(response: *mut AppleLLMResponse);
}

/// The reason Apple Intelligence cannot answer right now, or `None` when it
/// can. Status codes are defined once, in `swift/apple_intelligence_bridge.h`;
/// the meeting engine status carries the variant to the settings and meetings
/// pages, and its `Display` is the diagnostic line for `sona.log`.
pub fn apple_intelligence_blocker() -> Option<AppleIntelligenceBlocker> {
    // SAFETY: The Swift bridge exports this no-argument function for the lifetime of the process.
    match unsafe { apple_intelligence_status() } {
        0 => None,
        1 => Some(AppleIntelligenceBlocker::NotEnabled),
        2 => Some(AppleIntelligenceBlocker::ModelNotReady),
        3 => Some(AppleIntelligenceBlocker::DeviceNotEligible),
        4 => Some(AppleIntelligenceBlocker::OsTooOld),
        _ => Some(AppleIntelligenceBlocker::Unknown),
    }
}

pub fn check_apple_intelligence_availability() -> bool {
    apple_intelligence_blocker().is_none()
}

/// Why the model did not answer, when it said why. The codes are the
/// `APPLE_LLM_FAILURE_*` defines in `swift/apple_intelligence_bridge.h`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum AppleFailureKind {
    /// The safety guardrail stopped the request or the reply.
    Guardrail,
    /// The instructions, the input and the reply did not fit the window.
    ContextWindow,
    /// The model declined to answer.
    Refusal,
    UnsupportedLanguage,
    /// The bridge's own deadline ended the wait.
    TimedOut,
    /// The model answered, but the app could not read or use the reply. The
    /// message says why without quoting the reply.
    UnusableReply,
    /// Anything else; the message is the only account of it.
    Other,
}

impl AppleFailureKind {
    const fn from_code(code: c_int) -> Self {
        match code {
            1 => Self::Guardrail,
            2 => Self::ContextWindow,
            3 => Self::Refusal,
            4 => Self::UnsupportedLanguage,
            _ => Self::Other,
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct AppleGenerationError {
    pub kind: AppleFailureKind,
    /// The error's own text, for the log.
    pub message: String,
    /// Which request of a meeting pass this was, when the pass makes more
    /// than one.
    pub pass: Option<&'static str>,
}

impl AppleGenerationError {
    pub(crate) fn during(self, pass: &'static str) -> Self {
        Self {
            pass: Some(pass),
            ..self
        }
    }

    pub(crate) fn unusable_reply(message: String) -> Self {
        Self {
            kind: AppleFailureKind::UnusableReply,
            message,
            pass: None,
        }
    }
}

impl std::fmt::Display for AppleGenerationError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl From<String> for AppleGenerationError {
    fn from(message: String) -> Self {
        Self {
            kind: AppleFailureKind::Other,
            message,
            pass: None,
        }
    }
}

impl From<&str> for AppleGenerationError {
    fn from(message: &str) -> Self {
        message.to_string().into()
    }
}

type GenerationResult = Result<String, AppleGenerationError>;
type GenerationSender = oneshot::Sender<GenerationResult>;
/// Receives the whole text a streaming rewrite has written so far.
pub(crate) type PartialSink = Box<dyn Fn(&str) + Send + Sync>;

static NEXT_REQUEST: AtomicU64 = AtomicU64::new(1);
static REQUESTS: LazyLock<Mutex<HashMap<u64, GenerationSender>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));
static PARTIALS: LazyLock<Mutex<HashMap<u64, PartialSink>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

#[repr(i32)]
#[derive(Clone, Copy)]
pub(crate) enum ResponseShape {
    Text = 0,
    Json = 1,
    MeetingNotes = 2,
    MeetingLedger = 3,
    MeetingPlainNotes = 4,
}

impl ResponseShape {
    fn deadline(self) -> Duration {
        const ONE_GENERATION: Duration = Duration::from_secs(30);
        match self {
            Self::Text | Self::Json | Self::MeetingPlainNotes => ONE_GENERATION,
            // A meeting pass the guardrails stop runs up to five generations.
            Self::MeetingNotes | Self::MeetingLedger => ONE_GENERATION.saturating_mul(5),
        }
    }
}

extern "C" {
    fn start_apple_intelligence_generation(
        request_id: u64,
        system_prompt: *const c_char,
        user_content: *const c_char,
        max_tokens: i32,
        response_shape: ResponseShape,
        json_schema: *const c_char,
        partial: Option<extern "C" fn(u64, *const c_char)>,
        completion: extern "C" fn(u64, *mut AppleLLMResponse),
    );
    fn cancel_apple_intelligence_generation(request_id: u64);
    fn prewarm_apple_intelligence(system_prompt: *const c_char);
}

/// Loads the on-device model ahead of a request opened with these
/// instructions. The first rewrite a process asks for measured 1.94 s; with
/// a prewarm while the user was still speaking, 1.79 s.
pub fn prewarm(system_prompt: &str) {
    let Ok(system) = CString::new(system_prompt) else {
        return;
    };
    // SAFETY: The bridge copies the prompt before returning.
    unsafe { prewarm_apple_intelligence(system.as_ptr()) };
}

fn requests() -> &'static Mutex<HashMap<u64, GenerationSender>> {
    &REQUESTS
}

struct GenerationRequest {
    id: u64,
}

impl Drop for GenerationRequest {
    fn drop(&mut self) {
        requests()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .remove(&self.id);
        PARTIALS
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .remove(&self.id);
        // SAFETY: The bridge accepts any request id; already-finished requests are a no-op.
        unsafe { cancel_apple_intelligence_generation(self.id) };
    }
}

extern "C" fn generation_partial(request_id: u64, text: *const c_char) {
    if text.is_null() {
        return;
    }
    // SAFETY: Swift passes a NUL-terminated string that lives for this call.
    let text = unsafe { CStr::from_ptr(text) }.to_string_lossy();
    if let Some(sink) = PARTIALS
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .get(&request_id)
    {
        sink(&text);
    }
}

extern "C" fn generation_completed(request_id: u64, response_ptr: *mut AppleLLMResponse) {
    let result = if response_ptr.is_null() {
        Err("Null response from Apple LLM".into())
    } else {
        // SAFETY: Swift transfers one live response to this callback, including ownership of its strings.
        let response = unsafe { &*response_ptr };
        let result = if response.success == 1 {
            if response.response.is_null() {
                Ok(String::new())
            } else {
                // SAFETY: Swift response strings are NUL-terminated and live until the paired free below.
                Ok(unsafe { CStr::from_ptr(response.response) }
                    .to_string_lossy()
                    .into_owned())
            }
        } else {
            let message = if response.error_message.is_null() {
                "Unknown error".to_string()
            } else {
                // SAFETY: The error string has the same lifetime as the enclosing response.
                unsafe { CStr::from_ptr(response.error_message) }
                    .to_string_lossy()
                    .into_owned()
            };
            Err(AppleGenerationError {
                kind: AppleFailureKind::from_code(response.failure_kind),
                message,
                pass: None,
            })
        };
        // SAFETY: This callback is the sole owner of this Swift allocation, even after cancellation.
        unsafe { free_apple_llm_response(response_ptr) };
        result
    };
    #[cfg(test)]
    let result = test_receipts::complete(request_id, result);
    let sender = requests()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .remove(&request_id);
    if let Some(sender) = sender {
        let _ = sender.send(result);
    }
}

async fn await_generation(
    receiver: oneshot::Receiver<GenerationResult>,
    deadline: impl Future<Output = ()>,
) -> GenerationResult {
    tokio::select! {
        biased;
        result = receiver => result.unwrap_or_else(|_| Err("Apple Intelligence generation ended without a response".into())),
        () = deadline => Err(AppleGenerationError {
            kind: AppleFailureKind::TimedOut,
            message: "Apple Intelligence generation timed out".to_string(),
            pass: None,
        }),
    }
}

/// A text rewrite. `on_partial`, when given, hears the text as it is written.
pub async fn process_text_with_system_prompt_async(
    system_prompt: &str,
    user_content: &str,
    max_tokens: i32,
    on_partial: Option<PartialSink>,
) -> GenerationResult {
    generate(
        system_prompt,
        user_content,
        max_tokens,
        ResponseShape::Text,
        None,
        None,
        on_partial,
    )
    .await
}

async fn generate(
    system_prompt: &str,
    user_content: &str,
    max_tokens: i32,
    response_shape: ResponseShape,
    json_schema: Option<&str>,
    cancellation: Option<&crate::planning::quiet::Cancellation>,
    on_partial: Option<PartialSink>,
) -> GenerationResult {
    let _foreground = cancellation
        .is_none()
        .then(crate::planning::quiet::foreground_activity);
    if cancellation.is_some_and(|signal| signal.is_cancelled()) {
        return Err("Apple Intelligence generation cancelled".into());
    }
    let system_cstr = CString::new(system_prompt).map_err(|error| error.to_string())?;
    let user_cstr = CString::new(user_content).map_err(|error| error.to_string())?;
    let schema_cstr = json_schema
        .map(CString::new)
        .transpose()
        .map_err(|error| error.to_string())?;
    let id = NEXT_REQUEST.fetch_add(1, Ordering::Relaxed);
    let (sender, receiver) = oneshot::channel();
    requests()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .insert(id, sender);
    let _request = GenerationRequest { id };
    let partial = on_partial.map(|sink| {
        PARTIALS
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .insert(id, sink);
        generation_partial as extern "C" fn(u64, *const c_char)
    });
    #[cfg(test)]
    test_receipts::start(
        id,
        response_shape,
        max_tokens,
        system_prompt,
        user_content,
        json_schema,
    )?;
    // SAFETY: Swift copies the request strings before returning and invokes the callback at most once.
    unsafe {
        start_apple_intelligence_generation(
            id,
            system_cstr.as_ptr(),
            user_cstr.as_ptr(),
            max_tokens,
            response_shape,
            schema_cstr
                .as_ref()
                .map_or(std::ptr::null(), |schema| schema.as_ptr()),
            partial,
            generation_completed,
        )
    };
    if let Some(cancellation) = cancellation {
        tokio::select! {
            biased;
            () = cancellation.cancelled() => Err("Apple Intelligence generation cancelled".into()),
            result = await_generation(receiver, tokio::time::sleep(response_shape.deadline())) => result,
        }
    } else {
        await_generation(receiver, tokio::time::sleep(response_shape.deadline())).await
    }
}

pub(crate) fn process_with_response_shape(
    system_prompt: &str,
    user_content: &str,
    max_tokens: i32,
    response_shape: ResponseShape,
    json_schema: Option<&str>,
) -> GenerationResult {
    tauri::async_runtime::block_on(generate(
        system_prompt,
        user_content,
        max_tokens,
        response_shape,
        json_schema,
        None,
        None,
    ))
}

pub(crate) fn process_with_response_shape_cancellable(
    system_prompt: &str,
    user_content: &str,
    max_tokens: i32,
    response_shape: ResponseShape,
    json_schema: Option<&str>,
    cancellation: &crate::planning::quiet::Cancellation,
) -> GenerationResult {
    tauri::async_runtime::block_on(generate(
        system_prompt,
        user_content,
        max_tokens,
        response_shape,
        json_schema,
        Some(cancellation),
        None,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_held_generation_releases_the_waiter_at_its_deadline() {
        let (sender, receiver) = oneshot::channel();
        let result = await_generation(receiver, std::future::ready(())).await;
        assert_eq!(
            result.map_err(|error| error.kind),
            Err(AppleFailureKind::TimedOut)
        );
        assert!(sender.send(Ok("late output".to_string())).is_err());
    }

    #[tokio::test]
    async fn a_completed_generation_preserves_the_provider_error() {
        let (sender, receiver) = oneshot::channel();
        let refused = AppleGenerationError {
            kind: AppleFailureKind::Guardrail,
            message: "May contain unsafe content".to_string(),
            pass: None,
        };
        sender.send(Err(refused.clone())).expect("live receiver");
        assert_eq!(
            await_generation(receiver, std::future::pending()).await,
            Err(refused)
        );
    }

    #[test]
    fn cancelling_a_request_prevents_a_late_callback_from_delivering() {
        let id = NEXT_REQUEST.fetch_add(1, Ordering::Relaxed);
        let (sender, mut receiver) = oneshot::channel();
        requests().lock().expect("requests").insert(id, sender);
        drop(GenerationRequest { id });
        generation_completed(id, std::ptr::null_mut());
        assert_eq!(
            receiver.try_recv(),
            Err(oneshot::error::TryRecvError::Closed)
        );
    }

    /// The live card hears a rewrite only while its request is alive: text
    /// the bridge sends after the request ended must not reach the next
    /// dictation's card.
    #[test]
    fn written_text_reaches_its_request_until_the_request_ends() {
        let id = NEXT_REQUEST.fetch_add(1, Ordering::Relaxed);
        let heard = std::sync::Arc::new(Mutex::new(Vec::<String>::new()));
        let sink_heard = heard.clone();
        PARTIALS.lock().expect("partials").insert(
            id,
            Box::new(move |text: &str| {
                sink_heard.lock().expect("heard").push(text.to_string());
            }),
        );
        let request = GenerationRequest { id };
        let first = CString::new("Hi Nolan").expect("text");
        generation_partial(id, first.as_ptr());
        generation_partial(id + 1, first.as_ptr());
        drop(request);
        let late = CString::new("Hi Nolan, the deck").expect("text");
        generation_partial(id, late.as_ptr());
        assert_eq!(*heard.lock().expect("heard"), vec!["Hi Nolan".to_string()]);
    }
}

#[cfg(test)]
pub(crate) mod test_receipts;
