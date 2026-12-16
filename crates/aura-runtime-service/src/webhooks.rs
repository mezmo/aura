//! The webhooks a start names in `x-aura-webhook`, read and followed by
//! whatever serves the service, since posting to them is the server's work.

use std::future::Future;
use std::pin::Pin;

use aura::runtime::RunSnapshot;
use aura_events::webhooks::Webhook;
use http::HeaderMap;

/// Why a start's `x-aura-webhook` headers name no webhook AURA posts to.
pub type WebhookRefusal = Box<dyn std::error::Error + Send + Sync>;

/// The server's side of a start's webhooks: reading them from the start's
/// headers, and posting a run's events to them.
pub trait RunWebhooks: Send + Sync {
    /// The webhooks the given start headers name, none for no
    /// `x-aura-webhook` header, or why they name none AURA posts to. The
    /// refusal's text reaches the client, so it never holds a URL.
    fn webhooks_from_headers(&self, headers: &HeaderMap) -> Result<Vec<Webhook>, WebhookRefusal>;

    /// Starts posting the events of the run the given snapshot shows to
    /// each webhook its journaled `Accepted` names, as each asks for them.
    /// The future ends once the posting has started, without waiting for
    /// any delivery.
    fn follow_run<'a>(
        &'a self,
        snapshot: &'a RunSnapshot,
    ) -> Pin<Box<dyn Future<Output = ()> + Send + 'a>>;
}
