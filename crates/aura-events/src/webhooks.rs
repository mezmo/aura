//! The URLs a start asks AURA to post its run's events to, as the run's
//! `Accepted` records them.

use std::collections::BTreeSet;

use serde::{Deserialize, Serialize};

use crate::event_types::EventType;

/// A URL a start asks AURA to post its run's events to, and the types of
/// the events to post there.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Webhook {
    /// The `http` or `https` URL AURA posts to.
    pub url: String,
    pub events: BTreeSet<EventType>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_webhook_is_its_url_and_its_event_types_by_name() {
        let webhook = Webhook {
            url: "https://hooks.example.com/aura".to_owned(),
            events: ["finished", "failed"]
                .into_iter()
                .map(|name| EventType::known(name).expect("an event type"))
                .collect(),
        };
        let json = serde_json::to_value(&webhook).unwrap();
        assert_eq!(
            json,
            serde_json::json!({
                "url": "https://hooks.example.com/aura",
                "events": ["failed", "finished"]
            })
        );
        assert_eq!(serde_json::from_value::<Webhook>(json).unwrap(), webhook);
    }

    #[test]
    fn a_webhook_naming_an_unknown_event_type_does_not_read() {
        let read = serde_json::from_value::<Webhook>(serde_json::json!({
            "url": "https://hooks.example.com/aura",
            "events": ["finished", "no_such_type"]
        }));
        assert!(read.is_err());
    }
}
