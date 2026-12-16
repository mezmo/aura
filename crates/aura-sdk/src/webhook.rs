//! A URL AURA posts a run's events to, and reading what it posts.

use std::fmt;
use std::str::FromStr;

use aura_events::run::SessionEvent;
use aura_runtime_proto::aura::runtime::v1 as pb;
use aura_runtime_proto::aura::runtime::v1::__buffa::oneof::{
    agent_event, lifecycle_event, session_event,
};
use aura_runtime_proto::contract_version::ContractVersion;
use aura_runtime_proto::event_message;

use crate::client::secret_header_value;
use crate::error::{DeliveryError, WebhookUrlError};
use crate::events::{EventTypes, RunEvent, event_position};
use crate::ids::{Position, RunId};
use crate::url::{RedactedUrl, parse_http_url};

/// An `http` or `https` URL that can travel in the `x-aura-webhook` header.
#[derive(Clone, PartialEq, Eq, Hash)]
pub struct WebhookUrl(http::Uri);

impl FromStr for WebhookUrl {
    type Err = WebhookUrlError;

    /// Behaviour rule B6, webhooks (`BEHAVIOUR.md`).
    ///
    /// Only visible ASCII but `;` and `,` can travel in the header and read
    /// back as written.
    fn from_str(text: &str) -> Result<Self, WebhookUrlError> {
        let header_safe =
            |character: char| character.is_ascii_graphic() && !matches!(character, ';' | ',');
        if !text.chars().all(header_safe) {
            return Err(WebhookUrlError::NotHeaderSafe);
        }
        Ok(Self(parse_http_url(text)?))
    }
}

impl TryFrom<&str> for WebhookUrl {
    type Error = WebhookUrlError;

    fn try_from(text: &str) -> Result<Self, WebhookUrlError> {
        text.parse()
    }
}

impl fmt::Display for WebhookUrl {
    /// Behaviour rule B19, secrets never print (`BEHAVIOUR.md`).
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        RedactedUrl(&self.0).fmt(f)
    }
}

impl fmt::Debug for WebhookUrl {
    /// Behaviour rule B19, secrets never print (`BEHAVIOUR.md`).
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "WebhookUrl({})", RedactedUrl(&self.0))
    }
}

/// Where AURA posts a run's events, and which event types it posts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Webhook {
    pub url: WebhookUrl,
    pub events: EventTypes,
}

impl Webhook {
    pub fn new(url: WebhookUrl, events: EventTypes) -> Self {
        Self { url, events }
    }

    /// The `x-aura-webhook` value: the URL, then `; events=` and the type
    /// names joined by commas.
    ///
    /// Behaviour rule B6, webhooks (`BEHAVIOUR.md`).
    pub(crate) fn header_value(&self) -> http::HeaderValue {
        let names: Vec<&str> = self.events.iter().map(AsRef::as_ref).collect();
        let text = format!("{}; events={}", self.url.0, names.join(","));
        secret_header_value(&text).expect("a webhook URL and event type names are visible ASCII")
    }
}

/// One event AURA posted to a webhook: the run it belongs to, its place on
/// its session's stream, and the event.
#[derive(Debug, Clone, PartialEq)]
pub struct Delivery {
    pub run: RunId,
    pub position: Position,
    pub event: RunEvent,
}

/// Reads the body of a POST AURA sent to a webhook.
///
/// Behaviour rules B6 and B12, webhooks and reading an event
/// (`BEHAVIOUR.md`).
///
/// The body is one event as the runtime API's events route sends it: the
/// JSON of `aura_events::run::SessionEvent`. It is written as the
/// contract's message the way the service writes it, for this client's
/// contract version, and read from there as a followed event is, so a
/// delivery and a follow read an event alike. An event holding a value
/// this client's `aura-events` reads as unknown, such as a kind newer than
/// it, is the envelope's `unknown`, with the type name the body gives and
/// the body as its JSON. An event of no run is not one AURA posts. No
/// refusal's words repeat the body.
pub fn parse(body: &[u8]) -> Result<Delivery, DeliveryError> {
    let event: SessionEvent = serde_json::from_slice(body).map_err(|error| {
        DeliveryError::new(match error.classify() {
            serde_json::error::Category::Data => "the body is not an event of a session",
            _ => "the body is not JSON",
        })
    })?;
    let run = event
        .run_id
        .ok_or_else(|| DeliveryError::new("the event belongs to no run"))
        .and_then(|run| {
            RunId::try_from(run.to_string())
                .map_err(|refusal| DeliveryError::new(refusal.to_string()))
        })?;
    let mut message = event_message::session_event(&event, ContractVersion::CURRENT);
    if is_unknown_at_any_level(&message) {
        message = event_message::undecodable_entry(&event.session_id, event.seq, body);
    }
    let position =
        event_position(&message).map_err(|error| DeliveryError::new(error.to_string()))?;
    let event = RunEvent::from_session_event(message)
        .map_err(|error| DeliveryError::new(error.to_string()))?;
    Ok(Delivery {
        run,
        position,
        event,
    })
}

/// Whether the mapping wrote the event, or the agent or lifecycle event
/// inside it, as its `unknown` arm.
fn is_unknown_at_any_level(message: &pb::SessionEvent) -> bool {
    match &message.payload {
        Some(session_event::Payload::Unknown(_)) => true,
        Some(session_event::Payload::Agent(agent)) => {
            matches!(agent.kind, Some(agent_event::Kind::Unknown(_)))
        }
        Some(session_event::Payload::Lifecycle(lifecycle)) => {
            matches!(lifecycle.kind, Some(lifecycle_event::Kind::Unknown(_)))
        }
        None => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ENVELOPE: &str = r#""session_id":"cs_17da359a8f64504a9a8460d7dd8b6450","id":"01a26c27-7bfd-7ae2-a1f7-5034f1d1ce85","at":1797110856701"#;

    /// Behaviour rule B6.5 (`BEHAVIOUR.md`): a refusal says why, and its
    /// words never repeat the body, even where serde's own would.
    #[test]
    fn a_refusal_says_why_and_never_repeats_the_body() {
        let secret = "sk-not-for-a-log";
        let refused = [
            (format!("{secret} is not JSON"), "the body is not JSON"),
            (
                format!(r#"{{{ENVELOPE},"seq":"{secret}","payload":{{}}}}"#),
                "the body is not an event of a session",
            ),
            (
                format!(
                    r#"{{{ENVELOPE},"seq":2,"payload":{{"kind":"lifecycle","event":{{"type":"observer_attached","observer":{{"id":"{secret}","kind":"claiming","presence":true}}}}}}}}"#
                ),
                "the event belongs to no run",
            ),
        ];
        for (body, why) in refused {
            let words = parse(body.as_bytes())
                .expect_err("a body that is not one event of a run")
                .to_string();
            assert!(words.contains(why), "{words:?} says {why:?}");
            assert!(!words.contains(secret), "{words:?} repeats the body");
        }
    }
}
