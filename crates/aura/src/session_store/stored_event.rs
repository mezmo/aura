//! The form a durable journal store keeps a session event in: the event's
//! JSON with a `version` beside its fields, naming the shape of that JSON.
//! Every durable journal store writes an event with
//! [`stored_json_from_event`] and reads it back with
//! [`journal_entry_from_stored_json`], so the stored shape has one owner
//! whatever the backend.
//!
//! A stored event with no `version` is version 1, the shape kept before the
//! field existed. Reading compares a stored event's version with
//! [`STORED_EVENT_VERSION`]:
//!
//! - The same: the event is read as it is.
//! - Older: the event is upcast one version at a time and then read. The
//!   upcast happens on every read and is never written back, so a stored
//!   event stays as it was written, and each step gives the same result on
//!   every read.
//! - Newer, as after a rollback: the event is kept in its place as an entry
//!   this binary cannot read, and logged at debug.
//!
//! A change to [`SessionEvent`]'s JSON that a reader of the version before
//! cannot read, such as a new required field, takes a new version and a step
//! that upcasts the version before to it. An added optional field, or a new
//! kind of event, takes none: a binary that cannot read an event keeps it in
//! its place as an entry it cannot read.

use std::cmp::Ordering;
use std::sync::Arc;

use aura_events::run::SessionEvent;
use aura_events::{SequenceNumber, SessionEventId};
use bytes::Bytes;
use serde::Deserialize;
use serde_json::{Map, Value};
use uuid::Uuid;

use super::JournalEntry;

/// The version of the stored form this binary writes.
pub const STORED_EVENT_VERSION: u32 = 2;

/// The stored form's field that holds its version.
const VERSION_FIELD: &str = "version";

/// One step that upcasts a stored event's fields to the next version.
type Upcast = fn(&mut Map<String, Value>);

/// The upcast steps in version order, each with the version it upcasts from.
const UPCASTS: &[(u32, Upcast)] = &[(1, add_id_made_from_session_and_number)];

/// The namespace of the ids made for events stored before events had ids.
const MADE_ID_NAMESPACE: Uuid = Uuid::from_u128(0x70e0_4a64_999b_4f1c_b243_8066_ea42_2d6f);

/// The given event's stored form, at [`STORED_EVENT_VERSION`].
pub fn stored_json_from_event(event: &SessionEvent) -> Result<Value, serde_json::Error> {
    let Value::Object(mut fields) = serde_json::to_value(event)? else {
        unreachable!("a session event serializes as a JSON object");
    };
    fields.insert(VERSION_FIELD.to_owned(), Value::from(STORED_EVENT_VERSION));
    Ok(Value::Object(fields))
}

/// The journal entry the given stored form reads as, at the given number. An
/// entry this binary cannot read carries the stored form as it was written.
pub fn journal_entry_from_stored_json(stored: &Value, seq: SequenceNumber) -> JournalEntry {
    let entry_left_unread = || JournalEntry::Undecodable {
        seq,
        raw: Bytes::from(serde_json::to_vec(stored).expect("a JSON value serializes")),
    };
    let version = match stored.get(VERSION_FIELD) {
        None => 1,
        Some(version) => match version
            .as_u64()
            .and_then(|version| u32::try_from(version).ok())
        {
            Some(version) if version >= 1 => version,
            _ => return entry_left_unread(),
        },
    };
    let event = match version.cmp(&STORED_EVENT_VERSION) {
        Ordering::Equal => SessionEvent::deserialize(stored),
        Ordering::Less => {
            let Value::Object(mut fields) = stored.clone() else {
                return entry_left_unread();
            };
            for (_, upcast) in UPCASTS.iter().filter(|(from, _)| *from >= version) {
                upcast(&mut fields);
            }
            SessionEvent::deserialize(Value::Object(fields))
        }
        Ordering::Greater => {
            tracing::debug!(
                %seq,
                version,
                supported = STORED_EVENT_VERSION,
                "a newer binary stored this journal entry, so it is kept in its place unread"
            );
            return entry_left_unread();
        }
    };
    event.map_or_else(
        |_| entry_left_unread(),
        |event| JournalEntry::Event(Arc::new(event)),
    )
}

/// The event id the given stored form names, when it reads as one. A stored
/// form this binary cannot read still names its id, unless it is a version
/// 1 form, which kept none.
pub(super) fn event_id_from_stored_json(stored: &[u8]) -> Option<SessionEventId> {
    #[derive(Deserialize)]
    struct StoredId {
        id: SessionEventId,
    }
    serde_json::from_slice::<StoredId>(stored)
        .ok()
        .map(|stored| stored.id)
}

/// Version 1 to 2: events gained an id. An event stored without one gets an
/// id made from its session id and number, so every read gives it the same
/// id. An id already there is kept.
fn add_id_made_from_session_and_number(fields: &mut Map<String, Value>) {
    let (Some(Value::String(session)), Some(seq)) = (
        fields.get("session_id"),
        fields.get("seq").and_then(Value::as_u64),
    ) else {
        return;
    };
    let mut name = seq.to_be_bytes().to_vec();
    name.extend_from_slice(session.as_bytes());
    let id = Uuid::new_v5(&MADE_ID_NAMESPACE, &name);
    fields
        .entry("id")
        .or_insert_with(|| Value::String(id.to_string()));
}

#[cfg(test)]
mod tests {
    use aura_events::run::{LifecycleEvent, Liveness, RunMetadata, SessionEventPayload};
    use aura_events::{RunId, SessionEventId, SessionId, Timestamp};

    use super::*;

    fn number(n: u64) -> SequenceNumber {
        SequenceNumber::try_from(n).expect("a nonzero sequence number")
    }

    fn fixture_event(session: &str, seq: u64) -> SessionEvent {
        SessionEvent {
            session_id: SessionId::new(session).expect("a valid session id"),
            run_id: Some(RunId::mint()),
            id: SessionEventId::mint(),
            seq: number(seq),
            at: Timestamp::from_unix_millis(1_700_000_000_000),
            payload: SessionEventPayload::Lifecycle(LifecycleEvent::ClaimsExhausted),
        }
    }

    /// The event as a store kept it before events had ids: its JSON with no
    /// `version` and no `id`.
    fn stored_before_ids(event: &SessionEvent) -> Value {
        let Value::Object(mut fields) = serde_json::to_value(event).expect("an event serializes")
        else {
            unreachable!("a session event serializes as a JSON object");
        };
        fields.remove("id");
        Value::Object(fields)
    }

    fn read_event(stored: &Value, seq: u64) -> Arc<SessionEvent> {
        match journal_entry_from_stored_json(stored, number(seq)) {
            JournalEntry::Event(event) => event,
            JournalEntry::Undecodable { raw, .. } => {
                panic!(
                    "the stored event did not read: {}",
                    String::from_utf8_lossy(&raw)
                )
            }
        }
    }

    fn as_json(event: &SessionEvent) -> Value {
        serde_json::to_value(event).expect("an event serializes")
    }

    #[test]
    fn an_event_reads_back_as_it_was_stored() {
        let event = fixture_event("s1", 4);

        let stored = stored_json_from_event(&event).expect("the event's stored form");

        assert_eq!(stored[VERSION_FIELD], STORED_EVENT_VERSION);
        assert_eq!(as_json(&read_event(&stored, 4)), as_json(&event));
    }

    #[test]
    fn an_event_stored_before_events_had_ids_reads_with_the_same_id_every_time() {
        let event = fixture_event("s1", 4);
        let stored = stored_before_ids(&event);

        let first_read = read_event(&stored, 4);
        let second_read = read_event(&stored, 4);

        assert_eq!(first_read.id, second_read.id);
        let mut without_id = as_json(&first_read);
        without_id
            .as_object_mut()
            .expect("an event is a JSON object")
            .remove("id");
        assert_eq!(
            without_id, stored,
            "every field but the id is the stored one"
        );
        let other_number = read_event(&stored_before_ids(&fixture_event("s1", 5)), 5);
        let other_session = read_event(&stored_before_ids(&fixture_event("s2", 4)), 4);
        assert_ne!(first_read.id, other_number.id);
        assert_ne!(first_read.id, other_session.id);
    }

    #[test]
    fn an_event_stored_with_an_id_and_no_version_keeps_its_id() {
        let event = fixture_event("s1", 4);
        let stored = serde_json::to_value(&event).expect("an event serializes");

        assert_eq!(read_event(&stored, 4).id, event.id);
    }

    #[test]
    fn an_event_a_newer_binary_stored_is_kept_in_its_place_unread() {
        let mut stored =
            stored_json_from_event(&fixture_event("s1", 4)).expect("the event's stored form");
        stored[VERSION_FIELD] = Value::from(STORED_EVENT_VERSION + 1);

        match journal_entry_from_stored_json(&stored, number(4)) {
            JournalEntry::Undecodable { seq, raw } => {
                assert_eq!(seq, number(4));
                assert_eq!(
                    raw.to_vec(),
                    serde_json::to_vec(&stored).expect("a JSON value serializes"),
                    "the entry carries the stored form as it was written"
                );
            }
            JournalEntry::Event(event) => panic!("a newer stored event was read: {event:?}"),
        }
    }

    #[test]
    fn a_stored_event_whose_version_is_not_a_version_is_kept_in_its_place_unread() {
        for version in [Value::from(0), Value::from("two"), Value::from(-1)] {
            let mut stored =
                stored_json_from_event(&fixture_event("s1", 4)).expect("the event's stored form");
            stored[VERSION_FIELD] = version.clone();

            assert!(
                matches!(
                    journal_entry_from_stored_json(&stored, number(4)),
                    JournalEntry::Undecodable { .. }
                ),
                "version {version} was read"
            );
        }
    }

    fn accepted_event(metadata: RunMetadata) -> SessionEvent {
        SessionEvent {
            payload: SessionEventPayload::Lifecycle(LifecycleEvent::Accepted {
                agent: "sre".to_owned(),
                liveness: Liveness::default(),
                lane: None,
                metadata,
                idempotency_key: None,
                prompt: String::new(),
                prompt_author: None,
                history: Vec::new(),
                history_source: aura_events::run::HistorySource::Supplied,
                instructions: None,
                mcp_servers: Vec::new(),
                client_tools: Vec::new(),
                webhooks: Vec::new(),
            }),
            ..fixture_event("s1", 1)
        }
    }

    fn metadata_of(event: &SessionEvent) -> &RunMetadata {
        match &event.payload {
            SessionEventPayload::Lifecycle(LifecycleEvent::Accepted { metadata, .. }) => metadata,
            other => panic!("not Accepted: {other:?}"),
        }
    }

    /// An `Accepted` stored at the current version without a `metadata`
    /// field, as one with no metadata is written, reads back with no
    /// metadata. One stored with metadata reads it back.
    #[test]
    fn an_accepted_stored_without_metadata_reads_with_none() {
        let thread = RunMetadata::from_iter([("thread".to_owned(), "t1".to_owned())]);
        let mut stored = stored_json_from_event(&accepted_event(thread.clone()))
            .expect("the event's stored form");
        assert_eq!(metadata_of(&read_event(&stored, 1)), &thread);

        stored["payload"]["event"]
            .as_object_mut()
            .expect("a lifecycle event is a JSON object")
            .remove("metadata")
            .expect("the stored `Accepted` has metadata");
        assert_eq!(
            stored["payload"],
            stored_json_from_event(&accepted_event(RunMetadata::default()))
                .expect("the event's stored form")["payload"],
            "an `Accepted` with no metadata is stored without the field"
        );
        assert!(metadata_of(&read_event(&stored, 1)).is_empty());
    }

    #[test]
    fn each_version_before_the_current_one_has_one_upcast_in_order() {
        let froms: Vec<u32> = UPCASTS.iter().map(|(from, _)| *from).collect();

        assert_eq!(froms, (1..STORED_EVENT_VERSION).collect::<Vec<_>>());
    }

    #[test]
    fn an_entry_left_unread_still_names_its_id() {
        let event = fixture_event("s1", 4);
        let mut newer = stored_json_from_event(&event).expect("the stored form");
        newer[VERSION_FIELD] = Value::from(STORED_EVENT_VERSION + 1);

        let entry = journal_entry_from_stored_json(&newer, number(4));

        assert!(
            matches!(entry, JournalEntry::Undecodable { .. }),
            "{entry:?}"
        );
        assert_eq!(entry.event_id(), Some(event.id));
    }

    #[test]
    fn a_stored_form_with_no_id_names_none() {
        let stored = stored_before_ids(&fixture_event("s1", 4));

        assert_eq!(
            event_id_from_stored_json(&serde_json::to_vec(&stored).expect("JSON writes")),
            None
        );
    }
}
