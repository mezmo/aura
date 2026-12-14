//! The messages of the runtime API's events streams, other than a recorded
//! event on a session's or a run's stream, which is an unnamed message
//! holding a [`SessionEvent`](crate::run::SessionEvent) as JSON.

use serde::{Deserialize, Serialize};

use crate::run::{SessionEvent, SessionEventRef};
use crate::{RunId, SequenceNumber, SessionEventId, SessionId, Timestamp};

/// The `event:` names of an events stream's named messages.
pub mod message_names {
    /// Events the stream no longer holds were skipped.
    pub const GAP: &str = "gap";
    /// An event this server cannot decode.
    pub const UNKNOWN: &str = "unknown";
    /// The stream closes before its end.
    pub const STREAM_CLOSING: &str = "stream_closing";
    /// Every session, each with its row.
    pub const SESSIONS: &str = "sessions";
    /// A lifecycle event of any session, with the rows it changed.
    pub const LIFECYCLE: &str = "lifecycle";
    /// The reader missed events.
    pub const RESYNC: &str = "resync";
    /// An event of any run.
    pub const EVENT: &str = "event";
}

/// The data of a `gap` message.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Gap {
    /// The number of the event the stream resumes at.
    pub resumed_at: SequenceNumber,
}

/// The data of an `unknown` message: an event's envelope without its
/// payload.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UnknownEvent {
    pub session_id: SessionId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run_id: Option<RunId>,
    pub id: SessionEventId,
    pub seq: SequenceNumber,
    pub at: Timestamp,
}

impl From<&SessionEvent> for UnknownEvent {
    fn from(event: &SessionEvent) -> Self {
        Self {
            session_id: event.session_id.clone(),
            run_id: event.run_id,
            id: event.id,
            seq: event.seq,
            at: event.at,
        }
    }
}

/// The data of a `resync` message.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Resync {
    /// How many events the reader missed.
    pub missed_events: u64,
}

/// Why an events stream closes before its end.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StreamClosingReason {
    /// The server is shutting down.
    ServerShuttingDown,
    /// The session store cannot be read, or has given up a write the stream
    /// waits for.
    StoreUnavailable,
}

/// The data of a `stream_closing` message.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StreamClosing {
    pub reason: StreamClosingReason,
    /// The event a reader resumes after.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resume_after: Option<SessionEventRef>,
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    const EVENT_ID: &str = "0193b1a0-0000-7000-8000-0000000000aa";
    const RUN_ID: &str = "0193b1a0-0000-7000-8000-000000000001";

    #[test]
    fn a_closing_message_reads_back_as_it_was_written() {
        let closing = StreamClosing {
            reason: StreamClosingReason::StoreUnavailable,
            resume_after: Some(SessionEventRef {
                id: EVENT_ID.parse().expect("an event id"),
                seq: SequenceNumber::try_from(7).expect("a sequence number"),
            }),
        };
        let written = serde_json::to_value(&closing).expect("a closing message serializes");
        assert_eq!(
            written,
            json!({ "reason": "store_unavailable", "resume_after": { "id": EVENT_ID, "seq": 7 } })
        );
        let read: StreamClosing = serde_json::from_value(written).expect("it reads back");
        assert_eq!(read, closing);

        let shutting_down: StreamClosing =
            serde_json::from_value(json!({ "reason": "server_shutting_down" }))
                .expect("a closing message with nothing to resume after reads");
        assert_eq!(shutting_down.resume_after, None);
    }

    #[test]
    fn a_gap_names_where_the_stream_resumes() {
        let gap: Gap = serde_json::from_value(json!({ "resumed_at": 9 })).expect("a gap reads");
        assert_eq!(gap.resumed_at.get(), 9);
        assert_eq!(
            serde_json::to_value(gap).expect("a gap serializes"),
            json!({ "resumed_at": 9 })
        );
    }

    #[test]
    fn an_unknown_event_is_the_envelope_without_its_payload() {
        let event: SessionEvent = serde_json::from_value(json!({
            "session_id": "cs_bf6259d36b5a513f9dc8742be1dae27a",
            "run_id": RUN_ID,
            "id": EVENT_ID,
            "seq": 17,
            "at": 1_765_195_200_000_u64,
            "payload": { "kind": "lifecycle", "event": { "type": "claims_exhausted" } },
        }))
        .expect("a session event");
        let unknown = UnknownEvent::from(&event);
        let written = serde_json::to_value(&unknown).expect("an unknown event serializes");
        assert_eq!(
            written,
            json!({
                "session_id": "cs_bf6259d36b5a513f9dc8742be1dae27a",
                "run_id": RUN_ID,
                "id": EVENT_ID,
                "seq": 17,
                "at": 1_765_195_200_000_u64,
            })
        );
        let read: UnknownEvent = serde_json::from_value(written).expect("it reads back");
        assert_eq!(read, unknown);
    }
}
