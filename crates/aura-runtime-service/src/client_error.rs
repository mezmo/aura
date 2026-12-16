//! An event as clients are shown it: a failed run's error, and an attach's
//! claim token hash.

use std::borrow::Cow;
use std::sync::Arc;

use aura_events::RunId;
use aura_events::run::{LifecycleEvent, SessionEvent, SessionEventPayload};

use crate::ServiceState;

/// The model named in a failed run's error message when the run's agent is
/// not known.
const UNKNOWN_MODEL: &str = "unknown";

/// User-facing message when context overflow is detected.
const CONTEXT_OVERFLOW_MESSAGE: &str = "My tools returned more data than I can work with at once.\n\n\
    **To help me out, try:**\n\
    - Narrowing your search with filters\n\
    - Asking for a summary instead of full results\n\
    - Splitting into smaller requests";

/// The given event as clients get it: an attach without its claim token
/// hash ([`SessionEvent::without_claim_token_hash`]), an `accepted` without
/// its idempotency key ([`SessionEvent::without_idempotency_key`]), a run's
/// `failed` event with its error replaced by the [`client_error_message`]
/// for the model of the run's agent, under the state's
/// `debug_provider_errors`, and any other event unchanged. When the run's
/// agent is not known, the message gives [`UNKNOWN_MODEL`] as the model.
/// The journal keeps the hash, the key and the run's own error.
pub(crate) async fn event_for_clients(
    state: &ServiceState,
    event: Arc<SessionEvent>,
) -> Arc<SessionEvent> {
    let without_hash = match event.without_claim_token_hash() {
        Cow::Owned(without_hash) => Some(without_hash),
        Cow::Borrowed(_) => None,
    };
    let event = without_hash.map_or(event, Arc::new);
    let without_key = match event.without_idempotency_key() {
        Cow::Owned(without_key) => Some(without_key),
        Cow::Borrowed(_) => None,
    };
    let event = without_key.map_or(event, Arc::new);
    let SessionEventPayload::Lifecycle(LifecycleEvent::Failed { error, usage }) = &event.payload
    else {
        return event;
    };
    let model = match event.run_id {
        Some(run) => model_of_run(state, run).await,
        None => None,
    };
    let error = client_error_message(
        model.as_deref().unwrap_or(UNKNOWN_MODEL),
        error,
        state.debug_provider_errors,
    );
    Arc::new(SessionEvent {
        session_id: event.session_id.clone(),
        run_id: event.run_id,
        id: event.id,
        seq: event.seq,
        at: event.at,
        payload: SessionEventPayload::Lifecycle(LifecycleEvent::Failed {
            error,
            usage: *usage,
        }),
    })
}

/// The model of the given run's agent, as chat completions name it:
/// `"{provider}/{model}"` from the agent's config. `None` when neither the
/// runtime nor the run store holds the run, or when no loaded config has
/// the run's agent id.
async fn model_of_run(state: &ServiceState, run: RunId) -> Option<String> {
    let snapshot = match state.runtime.run(&run).await {
        Ok(snapshot) => snapshot?,
        Err(error) => {
            tracing::warn!(run_id = %run, %error, "the run store failed to read a failed run's agent");
            return None;
        }
    };
    let agent = snapshot.facts().run().agent.as_str();
    let config = state
        .agent_configs
        .iter()
        .find(|config| config.agent_id() == agent)?;
    let (provider, model) = config.get_provider_info();
    Some(format!("{provider}/{model}"))
}

/// The text a client is shown in place of the given error, for a run whose
/// agent's model is the given one (`"{provider}/{model}"`). A context
/// overflow gets a message that suggests asking for less. Any other error
/// gets [`provider_error_message`], which includes the provider's own error
/// text only when the debug flag is on.
fn client_error_message(model: &str, error: &str, debug: bool) -> String {
    if is_context_overflow_error(error) {
        CONTEXT_OVERFLOW_MESSAGE.to_owned()
    } else {
        provider_error_message(model, error, debug)
    }
}

fn is_context_overflow_error(error: &str) -> bool {
    let lower = error.to_lowercase();
    lower.contains("context_length_exceeded")
        || lower.contains("maximum context length")
        || lower.contains("maximum number of tokens")
        || lower.contains("token limit")
        || lower.contains("tokens exceeded")
        || (lower.contains("resulted in") && lower.contains("tokens"))
        || (lower.contains("context") && lower.contains("exceeded"))
}

/// The provider's error text is in a form the provider owns, so it is shown
/// as it is rather than parsed, and only when the debug flag is on.
fn provider_error_message(model: &str, error: &str, debug: bool) -> String {
    if debug {
        format!(
            "The upstream model provider ({model}) returned an error: {}",
            truncate_error_detail(error.trim())
        )
    } else {
        format!(
            "The upstream model provider ({model}) returned an error and the request \
             could not be completed. Please try again or contact support if the \
             issue persists."
        )
    }
}

/// Bounds the detail shown, so a large provider body such as an HTML error
/// page cannot flood the stream. Cuts on a character boundary.
fn truncate_error_detail(detail: &str) -> String {
    const MAX_DETAIL_CHARS: usize = 500;
    if detail.chars().count() <= MAX_DETAIL_CHARS {
        return detail.to_owned();
    }
    let truncated: String = detail.chars().take(MAX_DETAIL_CHARS).collect();
    format!("{truncated}…")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_context_overflow_suggests_asking_for_less() {
        assert_eq!(
            client_error_message("openai/gpt", "context_length_exceeded", false),
            CONTEXT_OVERFLOW_MESSAGE
        );
    }

    #[test]
    fn a_provider_error_is_shown_only_under_debug() {
        let hidden = client_error_message("openai/gpt", "boom", false);
        assert!(hidden.contains("(openai/gpt)") && !hidden.contains("boom"));
        let shown = client_error_message("openai/gpt", " boom ", true);
        assert_eq!(
            shown,
            "The upstream model provider (openai/gpt) returned an error: boom"
        );
    }

    #[test]
    fn a_long_detail_is_cut_at_500_characters() {
        let detail = "é".repeat(600);
        let cut = truncate_error_detail(&detail);
        assert_eq!(cut.chars().count(), 501);
        assert!(cut.ends_with('…'));
    }
}
