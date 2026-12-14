//! An event's `type` as clients read it, and the filter a reader of a
//! session's stream gives by those types.

use std::collections::BTreeSet;

use serde::{Deserialize, Serialize};

use crate::agent::AgentEventPayload;
use crate::run::{LifecycleEvent, SessionEvent, SessionEventPayload};

/// The name of an event's `type` on the wire: the `type` of an
/// [`AgentEventPayload`] or of a [`LifecycleEvent`] this crate knows.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct EventType(String);

impl TryFrom<String> for EventType {
    type Error = NotAnEventType;

    fn try_from(name: String) -> Result<Self, NotAnEventType> {
        Self::known(&name).ok_or(NotAnEventType(name))
    }
}

impl From<EventType> for String {
    fn from(event_type: EventType) -> Self {
        event_type.0
    }
}

/// A name that is not an [`EventType`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NotAnEventType(pub String);

impl std::fmt::Display for NotAnEventType {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "`{}` is not an event type", self.0)
    }
}

impl std::error::Error for NotAnEventType {}

impl EventType {
    /// The given name as an event type, or `None` when neither event enum
    /// has a variant of that `type`.
    ///
    /// Each enum is read from an object that holds only the name as its
    /// `type`, so the names are the ones the enums' serde attributes give,
    /// with no list of them kept here. A name an enum does not know reads as
    /// its `Unknown` variant. A name it knows reads as that variant, or
    /// fails for the fields the object lacks.
    pub fn known(name: &str) -> Option<Self> {
        let tagged = serde_json::json!({ "type": name });
        let agent_knows = !matches!(
            AgentEventPayload::deserialize(&tagged),
            Ok(AgentEventPayload::Unknown)
        );
        let lifecycle_knows = !matches!(
            LifecycleEvent::deserialize(&tagged),
            Ok(LifecycleEvent::Unknown)
        );
        (agent_knows || lifecycle_knows).then(|| Self(name.to_owned()))
    }

    /// The `type` the given event has on the wire, or `None` for an event
    /// whose variant this crate does not know, which has no `type` to write.
    pub fn name_of_event(event: &SessionEvent) -> Option<String> {
        Self::name_of_payload(&event.payload)
    }

    /// The `type` an event with the given payload has on the wire, or
    /// `None` for a variant this crate does not know.
    pub fn name_of_payload(payload: &SessionEventPayload) -> Option<String> {
        let payload = match payload {
            SessionEventPayload::Agent(agent) => serde_json::to_value(&agent.payload),
            SessionEventPayload::Lifecycle(lifecycle) => serde_json::to_value(lifecycle),
        };
        match payload.ok()?.get("type")? {
            serde_json::Value::String(name) => Some(name.clone()),
            _ => None,
        }
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// Which events a reader of a session's stream is sent, by their `type`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum EventTypeFilter {
    /// Every event.
    #[default]
    Every,
    /// Only the events of these types (`types`).
    Only(BTreeSet<EventType>),
    /// Every event but those of these types (`skip_types`).
    AllBut(BTreeSet<EventType>),
}

impl EventTypeFilter {
    /// The filter that `types` and `skip_types` give, each a list of event
    /// types separated by commas. A reader gives one or neither. Both at
    /// once, an empty list, and a name that is not an [`EventType`] are an
    /// error.
    pub fn from_types_pair(
        types: Option<&str>,
        skip_types: Option<&str>,
    ) -> Result<Self, InvalidEventTypes> {
        match (types, skip_types) {
            (None, None) => Ok(Self::Every),
            (Some(list), None) => Ok(Self::Only(event_types_in_list("types", list)?)),
            (None, Some(list)) => Ok(Self::AllBut(event_types_in_list("skip_types", list)?)),
            (Some(_), Some(_)) => Err(InvalidEventTypes::Both),
        }
    }

    /// Whether the filter sends the given event. A run's terminal event and
    /// an event whose type this crate does not know are sent whatever the
    /// filter, so a filtered reader still sees a run end. Any other event is
    /// sent when its type passes the filter.
    pub fn sends(&self, event: &SessionEvent) -> bool {
        if matches!(self, Self::Every) || event.ends_run() {
            return true;
        }
        EventType::name_of_event(event).is_none_or(|name| self.passes(&name))
    }

    /// Whether an event of the given type passes the filter.
    fn passes(&self, name: &str) -> bool {
        let named = |types: &BTreeSet<EventType>| types.iter().any(|known| known.0 == name);
        match self {
            Self::Every => true,
            Self::Only(types) => named(types),
            Self::AllBut(types) => !named(types),
        }
    }
}

/// The event types in the given list, which the given parameter sent,
/// separated by commas.
fn event_types_in_list(
    parameter: &'static str,
    list: &str,
) -> Result<BTreeSet<EventType>, InvalidEventTypes> {
    if list.is_empty() {
        return Err(InvalidEventTypes::Empty { parameter });
    }
    list.split(',')
        .map(|name| {
            EventType::known(name).ok_or_else(|| InvalidEventTypes::Unknown {
                parameter,
                name: name.to_owned(),
            })
        })
        .collect()
}

/// A `types` or `skip_types` that does not parse.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InvalidEventTypes {
    /// `types` and `skip_types` together.
    Both,
    /// A list with no name in it.
    Empty { parameter: &'static str },
    /// A name that is not an [`EventType`].
    Unknown {
        parameter: &'static str,
        name: String,
    },
}

impl std::fmt::Display for InvalidEventTypes {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Both => f.write_str(
                "`types` and `skip_types` cannot be given together: give one or neither",
            ),
            Self::Empty { parameter } => write!(
                f,
                "`{parameter}` names no event type: give one or more, separated by commas"
            ),
            Self::Unknown { parameter, name } => {
                write!(
                    f,
                    "`{parameter}` names `{name}`, which is not an event type"
                )
            }
        }
    }
}

impl std::error::Error for InvalidEventTypes {}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use crate::agent::{AgentEvent, AgentEventPayload};
    use crate::run::{LifecycleEvent, SessionEvent, SessionEventPayload};
    use crate::{RunId, SequenceNumber, SessionEventId, SessionId, Timestamp, TokenUsage};

    use super::{EventType, EventTypeFilter, InvalidEventTypes};

    /// The given names as a set of event types. Panics on a name that is
    /// not one.
    fn event_types(names: &[&str]) -> BTreeSet<EventType> {
        names
            .iter()
            .map(|name| EventType::known(name).unwrap_or_else(|| panic!("`{name}` is a type")))
            .collect()
    }

    /// An event of a run on the session `s1` with the given payload.
    fn event_with(payload: SessionEventPayload) -> SessionEvent {
        SessionEvent {
            session_id: SessionId::new("s1").expect("a session id"),
            run_id: Some(RunId::mint()),
            id: SessionEventId::mint(),
            seq: SequenceNumber::try_from(1).expect("a sequence number"),
            at: Timestamp::from_unix_millis(0),
            payload,
        }
    }

    fn reasoning() -> SessionEventPayload {
        SessionEventPayload::Agent(AgentEvent::single_agent(AgentEventPayload::Reasoning {
            content: "hm".to_owned(),
            task_id: None,
        }))
    }

    fn finished() -> SessionEventPayload {
        SessionEventPayload::Lifecycle(LifecycleEvent::Finished {
            usage: TokenUsage::default(),
        })
    }

    #[test]
    fn types_or_skip_types_give_the_filter() {
        assert_eq!(
            EventTypeFilter::from_types_pair(None, None),
            Ok(EventTypeFilter::Every)
        );
        assert_eq!(
            EventTypeFilter::from_types_pair(Some("reasoning,finished"), None),
            Ok(EventTypeFilter::Only(event_types(&[
                "reasoning",
                "finished"
            ])))
        );
        assert_eq!(
            EventTypeFilter::from_types_pair(None, Some("text_delta")),
            Ok(EventTypeFilter::AllBut(event_types(&["text_delta"])))
        );
    }

    #[test]
    fn both_an_empty_list_and_a_name_no_event_has_are_refused() {
        for (types, skip_types, refusal) in [
            (
                Some("reasoning"),
                Some("text_delta"),
                InvalidEventTypes::Both,
            ),
            (
                Some(""),
                None,
                InvalidEventTypes::Empty { parameter: "types" },
            ),
            (
                Some("reasoning,,finished"),
                None,
                InvalidEventTypes::Unknown {
                    parameter: "types",
                    name: String::new(),
                },
            ),
            (
                None,
                Some("thinking"),
                InvalidEventTypes::Unknown {
                    parameter: "skip_types",
                    name: "thinking".to_owned(),
                },
            ),
            (
                Some("unknown"),
                None,
                InvalidEventTypes::Unknown {
                    parameter: "types",
                    name: "unknown".to_owned(),
                },
            ),
            (
                Some("Reasoning"),
                None,
                InvalidEventTypes::Unknown {
                    parameter: "types",
                    name: "Reasoning".to_owned(),
                },
            ),
        ] {
            assert_eq!(
                EventTypeFilter::from_types_pair(types, skip_types),
                Err(refusal),
                "{types:?} {skip_types:?}"
            );
        }
    }

    /// Every agent and lifecycle event type that goes on the wire is a name
    /// the filter takes, read back from the event.
    #[test]
    fn the_type_of_each_event_on_the_wire_is_an_event_type() {
        let usage = TokenUsage::default();
        let payloads = [
            reasoning(),
            SessionEventPayload::Agent(AgentEvent::single_agent(
                AgentEventPayload::UsageRecorded { usage },
            )),
            SessionEventPayload::Lifecycle(LifecycleEvent::Queued),
            SessionEventPayload::Lifecycle(LifecycleEvent::ClaimsExhausted),
            SessionEventPayload::Lifecycle(LifecycleEvent::ObserversReset),
            finished(),
        ];
        let mut names = Vec::new();
        for payload in payloads {
            let name =
                EventType::name_of_event(&event_with(payload)).expect("the event has a type");
            assert!(EventType::known(&name).is_some(), "`{name}` is a type");
            names.push(name);
        }
        assert_eq!(
            names,
            [
                "reasoning",
                "usage_recorded",
                "queued",
                "claims_exhausted",
                "observers_reset",
                "finished"
            ]
        );
    }

    /// An event whose variant this crate reads as unknown has no type.
    #[test]
    fn an_event_this_crate_does_not_know_has_no_type() {
        let event = event_with(SessionEventPayload::Lifecycle(LifecycleEvent::Unknown));
        assert_eq!(EventType::name_of_event(&event), None);
    }

    /// A run's ending and an event of a type this crate does not know are
    /// sent whatever the filter; any other event by its type.
    #[test]
    fn the_filter_sends_an_ending_and_an_unknown_type_whatever_it_names() {
        let only_tool_start = EventTypeFilter::Only(event_types(&["tool_start"]));
        let all_but_finished = EventTypeFilter::AllBut(event_types(&["finished", "reasoning"]));
        let unknown = event_with(SessionEventPayload::Lifecycle(LifecycleEvent::Unknown));
        for filter in [&only_tool_start, &all_but_finished] {
            assert!(filter.sends(&event_with(finished())), "{filter:?}");
            assert!(filter.sends(&unknown), "{filter:?}");
            assert!(!filter.sends(&event_with(reasoning())), "{filter:?}");
        }
        assert!(EventTypeFilter::Every.sends(&event_with(reasoning())));
    }
}
