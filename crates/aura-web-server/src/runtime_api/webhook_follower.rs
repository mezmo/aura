//! Following a run's events for the webhooks its start named, and posting
//! each event a webhook asks for, for `POST /aura/runs` and the runtime
//! service's `StartRun` alike.

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use aura::journal::{JournalItem, JournalSubscription};
use aura::runtime::RunSnapshot;
use aura_events::event_types::EventTypeFilter;
use aura_events::run::{LifecycleEvent, SessionEvent, SessionEventPayload};
use aura_events::webhooks::Webhook;
use aura_runtime_service::{RunWebhooks, WebhookRefusal};
use axum::http::HeaderMap;
use bytes::Bytes;
use futures_util::StreamExt;
use reqwest::Url;

use super::events::{event_data, event_for_clients};
use super::shutdown_with_no_run_going;
use crate::types::AppState;
use crate::webhooks::{WebhookOfRun, webhooks_from_headers};

/// The server's webhooks for the runtime service's starts: read with the
/// server's allowlist and posted by its delivery, as `POST /aura/runs` reads
/// and posts them.
pub(crate) struct ServerRunWebhooks(pub(crate) Arc<AppState>);

impl RunWebhooks for ServerRunWebhooks {
    fn webhooks_from_headers(&self, headers: &HeaderMap) -> Result<Vec<Webhook>, WebhookRefusal> {
        Ok(webhooks_from_headers(headers, &self.0.webhook_allowlist)?)
    }

    fn follow_run<'a>(
        &'a self,
        snapshot: &'a RunSnapshot,
    ) -> Pin<Box<dyn Future<Output = ()> + Send + 'a>> {
        Box::pin(follow_run_for_webhooks(&self.0, snapshot))
    }
}

/// Starts one task for each webhook of the run the given snapshot shows,
/// read from the run's `Accepted` in the journal store, so a run whose
/// `Accepted` names none gets no task. Each task reads the run's events
/// from its `Accepted` to its ending, as `GET /aura/runs/{id}/events` reads
/// them, and posts each event its webhook asks for ([`post_run_events`]).
/// The tasks of one run deliver independently of each other.
///
/// A task ends once the server has begun shutting down and the runtime has
/// no run going, as an events route's body does
/// ([`shutdown_with_no_run_going`]). What it has not delivered by then is
/// dropped, and nothing waits for it.
pub(crate) async fn follow_run_for_webhooks(state: &Arc<AppState>, snapshot: &RunSnapshot) {
    let facts = snapshot.facts();
    let run = facts.run().run_id;
    let webhooks = match state
        .runtime
        .event_in_journal_store(&facts.session().id(), facts.run().first_event)
        .await
    {
        Ok(Some(accepted)) => match webhooks_of_accepted(&accepted) {
            Some(webhooks) => webhooks,
            None => {
                tracing::warn!(run_id = %run, "the run's first event is not an `Accepted`, so nothing is posted to its webhooks");
                return;
            }
        },
        Ok(None) => {
            tracing::warn!(run_id = %run, "the journal store does not hold the run's `Accepted`, so nothing is posted to its webhooks");
            return;
        }
        Err(error) => {
            tracing::warn!(run_id = %run, %error, "the run's `Accepted` could not be read, so nothing is posted to its webhooks");
            return;
        }
    };
    if webhooks.is_empty() {
        return;
    }
    // A run's events always begin with its `Accepted`, so there is a range
    // to read.
    let Some(range) = snapshot.events_after(None) else {
        return;
    };
    for (index, webhook) in webhooks.into_iter().enumerate() {
        let place = index + 1;
        // The URL was read from a parsed URL when the start was read.
        let Ok(url) = Url::parse(&webhook.url) else {
            tracing::warn!(run_id = %run, webhook = place, "a webhook's URL does not parse; nothing is posted to it");
            continue;
        };
        let events = state.runtime.run_events(snapshot, range);
        let webhook_of_run = WebhookOfRun { run, place, url };
        let filter = EventTypeFilter::Only(webhook.events);
        let running = state.webhook_delivery.follower_started();
        let shutdown = shutdown_with_no_run_going(state);
        let state = Arc::clone(state);
        tokio::spawn(async move {
            let _running = running;
            tokio::select! {
                () = post_run_events(&state, events, &webhook_of_run, &filter) => {}
                () = shutdown => {}
            }
        });
    }
}

/// The webhooks the given event names when it is an `Accepted`.
fn webhooks_of_accepted(event: &SessionEvent) -> Option<Vec<Webhook>> {
    match &event.payload {
        SessionEventPayload::Lifecycle(LifecycleEvent::Accepted { webhooks, .. }) => {
            Some(webhooks.clone())
        }
        _ => None,
    }
}

/// Posts each of the given events of the webhook's run that the given
/// filter sends ([`EventTypeFilter::sends`]), so the run's ending goes
/// whatever the filter names. Each is posted as the run events route sends
/// it: through [`event_for_clients`], as the JSON of [`event_data`].
/// Deliveries are in order: the next event is not posted until the one
/// before it has landed or been given up
/// ([`WebhookDelivery::deliver`](crate::webhooks::WebhookDelivery)).
///
/// Events of other runs on the session, such as runs queued behind this
/// one, are passed over. The read ends after the run's ending, or when the
/// events end. A gap, an entry this binary cannot decode, an event that
/// cannot be written as JSON and a store that could not be read post
/// nothing: each is logged as a warning and the read goes on, and the
/// receiver can read what it missed from the run's events route.
async fn post_run_events(
    state: &AppState,
    mut events: JournalSubscription,
    webhook: &WebhookOfRun,
    filter: &EventTypeFilter,
) {
    while let Some(item) = events.next().await {
        let event = match item {
            JournalItem::Recorded(event) => event,
            JournalItem::Gap { resumed_at } => {
                tracing::warn!(
                    run_id = %webhook.run,
                    webhook = webhook.place,
                    origin = %webhook.origin(),
                    %resumed_at,
                    "the journal no longer holds some of the run's events; the webhook is not sent them"
                );
                continue;
            }
            JournalItem::Unknown { seq, .. } => {
                tracing::warn!(
                    run_id = %webhook.run,
                    webhook = webhook.place,
                    origin = %webhook.origin(),
                    %seq,
                    "an event this binary cannot decode is not sent to the webhook"
                );
                continue;
            }
            JournalItem::StoreUnreadable { from } => {
                tracing::warn!(
                    run_id = %webhook.run,
                    webhook = webhook.place,
                    origin = %webhook.origin(),
                    %from,
                    "the journal store could not be read while following the run for a webhook"
                );
                continue;
            }
        };
        if event.run_id != Some(webhook.run) {
            continue;
        }
        let ends_run = event.ends_run();
        if filter.sends(&event) {
            let event = event_for_clients(state, event).await;
            match event_data(&event) {
                Ok(json) => {
                    state
                        .webhook_delivery
                        .deliver(webhook, Bytes::from(json))
                        .await
                }
                Err(error) => tracing::warn!(
                    run_id = %webhook.run,
                    webhook = webhook.place,
                    origin = %webhook.origin(),
                    seq = %event.seq,
                    %error,
                    "an event that cannot be written as JSON is not sent to the webhook"
                ),
            }
        }
        if ends_run {
            break;
        }
    }
}
