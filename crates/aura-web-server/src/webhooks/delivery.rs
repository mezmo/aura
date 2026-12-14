//! Posting a run's events to a webhook, each event as one POST that is tried
//! again until it lands, is refused, or runs out of time.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use aura_events::RunId;
use axum::http::StatusCode;
use bytes::Bytes;
use reqwest::Url;
use reqwest::header::CONTENT_TYPE;
use tokio::time::Instant;

/// How AURA tries to deliver one event to a webhook.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DeliveryPolicy {
    /// The wait after a delivery's first failed try.
    pub first_wait: Duration,
    /// The longest wait between two tries.
    pub longest_wait: Duration,
    /// How long after its first try a delivery may still be tried.
    pub budget: Duration,
    /// How long one try waits for the receiver's answer.
    pub try_timeout: Duration,
}

impl Default for DeliveryPolicy {
    fn default() -> Self {
        Self {
            first_wait: Duration::from_secs(1),
            longest_wait: Duration::from_secs(5 * 60),
            budget: Duration::from_secs(60 * 60),
            try_timeout: Duration::from_secs(10),
        }
    }
}

/// What the server posts a run's events to its webhooks with: the policy
/// each delivery follows, the HTTP client, and a count of the followers
/// running.
#[derive(Clone, Debug)]
pub struct WebhookDelivery {
    policy: DeliveryPolicy,
    client: reqwest::Client,
    followers_running: Arc<AtomicUsize>,
}

impl Default for WebhookDelivery {
    fn default() -> Self {
        Self::new(DeliveryPolicy::default())
    }
}

impl WebhookDelivery {
    /// Deliveries under the given policy, with a client that follows no
    /// redirect: a webhook's receiver is the URL its start named and passed
    /// the allowlist with, and no other.
    pub fn new(policy: DeliveryPolicy) -> Self {
        Self::with_client(policy, reqwest::Client::builder())
    }

    /// Deliveries under the given policy whose client sends every host's
    /// requests to 127.0.0.1, at the URL's port, and uses no proxy, so a
    /// test never reaches past this machine.
    #[cfg(test)]
    pub(crate) fn for_tests(policy: DeliveryPolicy) -> Self {
        Self::with_client(
            policy,
            reqwest::Client::builder()
                .no_proxy()
                .dns_resolver(Arc::new(LoopbackResolver)),
        )
    }

    fn with_client(policy: DeliveryPolicy, client: reqwest::ClientBuilder) -> Self {
        let client = client
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .expect("the HTTP client for webhooks builds");
        Self {
            policy,
            client,
            followers_running: Arc::new(AtomicUsize::new(0)),
        }
    }

    /// How many followers are delivering a run's events now.
    pub fn followers_running(&self) -> usize {
        self.followers_running.load(Ordering::SeqCst)
    }

    /// Counts a follower as running until the returned guard is dropped.
    pub(crate) fn follower_started(&self) -> FollowerRunning {
        self.followers_running.fetch_add(1, Ordering::SeqCst);
        FollowerRunning(Arc::clone(&self.followers_running))
    }

    /// Posts the given JSON to the given webhook as one delivery, and
    /// returns once it has landed or been given up.
    ///
    /// A try lands when the receiver answers 2xx. A 4xx other than 408 and
    /// 429, and a 3xx, since redirects are not followed, give the delivery
    /// up at once. Any other answer, a try that gets no answer within the
    /// policy's try timeout, and a try that fails to connect or send, are
    /// tried again: first after the policy's first wait, then after twice
    /// the wait before, up to its longest wait. A delivery whose next try
    /// would start past the policy's budget, counted from its first try, is
    /// given up. A delivery given up is logged as a warning that names the
    /// run, the webhook's place and its origin, and never the whole URL,
    /// whose path or query may hold a token.
    pub(crate) async fn deliver(&self, webhook: &WebhookOfRun, json: Bytes) {
        let first_try = Instant::now();
        let mut wait = self.policy.first_wait;
        let mut tries: u32 = 0;
        loop {
            tries += 1;
            let failure = match self.try_once(webhook, json.clone()).await {
                TryOutcome::Landed => return,
                TryOutcome::Refused(status) => {
                    tracing::warn!(
                        run_id = %webhook.run,
                        webhook = webhook.place,
                        origin = %webhook.origin(),
                        status = status.as_u16(),
                        "the webhook refused an event; it is not tried again"
                    );
                    return;
                }
                TryOutcome::Failed(failure) => failure,
            };
            if first_try.elapsed() + wait > self.policy.budget {
                tracing::warn!(
                    run_id = %webhook.run,
                    webhook = webhook.place,
                    origin = %webhook.origin(),
                    tries,
                    last_failure = %failure,
                    "an event was not delivered to the webhook in time; it is given up"
                );
                return;
            }
            tokio::time::sleep(wait).await;
            wait = (wait * 2).min(self.policy.longest_wait);
        }
    }

    /// One POST of the given JSON to the given webhook.
    async fn try_once(&self, webhook: &WebhookOfRun, json: Bytes) -> TryOutcome {
        let sent = self
            .client
            .post(webhook.url.clone())
            .header(CONTENT_TYPE, "application/json")
            .timeout(self.policy.try_timeout)
            .body(json)
            .send()
            .await;
        match sent {
            Ok(response) => outcome_of_status(response.status()),
            // `without_url` keeps the URL, which may hold a token, out of
            // the log.
            Err(error) => TryOutcome::Failed(error.without_url().to_string()),
        }
    }
}

/// What the receiver's status makes of one try.
fn outcome_of_status(status: StatusCode) -> TryOutcome {
    if status.is_success() {
        return TryOutcome::Landed;
    }
    let worth_trying_again = status == StatusCode::REQUEST_TIMEOUT
        || status == StatusCode::TOO_MANY_REQUESTS
        || status.is_server_error();
    if worth_trying_again {
        TryOutcome::Failed(format!("the receiver answered {status}"))
    } else {
        TryOutcome::Refused(status)
    }
}

/// How one try of a delivery went.
enum TryOutcome {
    Landed,
    /// The receiver answered with a status no later try changes.
    Refused(StatusCode),
    /// The try failed in a way a later try can get past, for the given
    /// reason.
    Failed(String),
}

/// One webhook of a run, as its deliveries name it.
#[derive(Clone, Debug)]
pub(crate) struct WebhookOfRun {
    pub(crate) run: RunId,
    /// The webhook's place among its start's, counted from 1.
    pub(crate) place: usize,
    pub(crate) url: Url,
}

impl WebhookOfRun {
    /// The webhook's scheme, host and port, which a log may name.
    pub(crate) fn origin(&self) -> String {
        self.url.origin().ascii_serialization()
    }
}

/// A follower counted as running, until this is dropped.
#[derive(Debug)]
pub(crate) struct FollowerRunning(Arc<AtomicUsize>);

impl Drop for FollowerRunning {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

/// Resolves every host to 127.0.0.1.
#[cfg(test)]
struct LoopbackResolver;

#[cfg(test)]
impl reqwest::dns::Resolve for LoopbackResolver {
    fn resolve(&self, _: reqwest::dns::Name) -> reqwest::dns::Resolving {
        let loopback = std::net::SocketAddr::from(([127, 0, 0, 1], 0));
        Box::pin(async move { Ok(Box::new(std::iter::once(loopback)) as reqwest::dns::Addrs) })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_2xx_lands_and_only_408_429_and_5xx_are_tried_again() {
        for status in [200, 201, 202, 204, 299] {
            let status = StatusCode::from_u16(status).unwrap();
            assert!(
                matches!(outcome_of_status(status), TryOutcome::Landed),
                "{status}"
            );
        }
        for status in [408, 429, 500, 502, 503, 504] {
            let status = StatusCode::from_u16(status).unwrap();
            assert!(
                matches!(outcome_of_status(status), TryOutcome::Failed(_)),
                "{status}"
            );
        }
        for status in [301, 302, 307, 308, 400, 401, 403, 404, 410, 413, 422] {
            let status = StatusCode::from_u16(status).unwrap();
            assert!(
                matches!(outcome_of_status(status), TryOutcome::Refused(_)),
                "{status}"
            );
        }
    }

    #[test]
    fn the_default_policy_waits_from_1s_up_to_5_minutes_for_an_hour() {
        assert_eq!(
            DeliveryPolicy::default(),
            DeliveryPolicy {
                first_wait: Duration::from_secs(1),
                longest_wait: Duration::from_secs(300),
                budget: Duration::from_secs(3600),
                try_timeout: Duration::from_secs(10),
            }
        );
    }
}
