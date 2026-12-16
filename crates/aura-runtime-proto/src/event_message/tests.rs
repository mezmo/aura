//! Events recorded from the HTTP runtime API (`tests/transcripts/`), mapped
//! here and compared with the conformance frames written from the same
//! recordings (`sdk/conformance/frames/`).

use std::path::PathBuf;

use crate::aura::runtime::v1 as pb;
use aura_events::run::SessionEvent;
use serde_json::Value;

use super::session_event;
use crate::contract_version::ContractVersion;

fn transcript(name: &str) -> String {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/transcripts")
        .join(name);
    std::fs::read_to_string(&path).unwrap_or_else(|error| panic!("{}: {error}", path.display()))
}

fn frames(name: &str) -> Vec<Value> {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../sdk/conformance/frames")
        .join(name);
    let text = std::fs::read_to_string(&path)
        .unwrap_or_else(|error| panic!("{}: {error}", path.display()));
    serde_json::from_str(&text).expect("a frames file is a JSON list")
}

/// The JSON of each `data:` line of an SSE transcript.
fn sse_data(name: &str) -> Vec<Value> {
    transcript(name)
        .lines()
        .filter_map(|line| line.strip_prefix("data: "))
        .map(|data| serde_json::from_str(data).expect("a data line is JSON"))
        .collect()
}

/// Every JSON number as a float, since a `Struct` holds its numbers as
/// doubles and writes `1` back as `1.0`.
fn numbers_as_floats(value: Value) -> Value {
    match value {
        Value::Number(number) => number
            .as_f64()
            .and_then(serde_json::Number::from_f64)
            .map_or(Value::Null, Value::Number),
        Value::Array(items) => Value::Array(items.into_iter().map(numbers_as_floats).collect()),
        Value::Object(fields) => Value::Object(
            fields
                .into_iter()
                .map(|(key, value)| (key, numbers_as_floats(value)))
                .collect(),
        ),
        other => other,
    }
}

fn mapped(event: &Value) -> Value {
    let event: SessionEvent =
        serde_json::from_value(event.clone()).expect("a transcript event is a SessionEvent");
    let message = pb::FollowRunResponse {
        item: Some(session_event(&event, ContractVersion::CURRENT).into()),
        ..Default::default()
    };
    numbers_as_floats(serde_json::to_value(&message).expect("a message writes as JSON"))
}

/// Maps every event of the given run events transcript and compares each
/// with its frame, in order.
fn assert_follow_transcript_matches(transcript_name: &str, frames_name: &str) {
    let events = sse_data(transcript_name);
    let frames = frames(frames_name);
    assert_eq!(events.len(), frames.len(), "{transcript_name}: event count");
    for (index, (event, frame)) in events.iter().zip(frames).enumerate() {
        assert_eq!(
            mapped(event),
            numbers_as_floats(frame),
            "{transcript_name}: event {index}"
        );
    }
}

#[test]
fn a_finished_run_maps_to_its_frames() {
    assert_follow_transcript_matches("finished-events.sse", "finished-events.json");
}

#[test]
fn a_resumed_read_maps_to_its_frames() {
    assert_follow_transcript_matches("resumed-events.sse", "resumed-events.json");
}

#[test]
fn a_cancelled_run_maps_to_its_frames() {
    assert_follow_transcript_matches("cancelled-events.sse", "cancelled-events.json");
}

#[test]
fn an_orchestrated_run_maps_to_its_frames() {
    assert_follow_transcript_matches(
        "orchestrated-planned-events.sse",
        "orchestrated-planned-events.json",
    );
}

#[test]
fn the_lifecycle_streams_events_map_to_their_frames() {
    let messages = sse_data("lifecycle.sse");
    let frames = frames("lifecycle.json");
    assert_eq!(messages.len(), frames.len(), "lifecycle.sse: message count");
    for (index, (message, frame)) in messages.iter().zip(frames).enumerate() {
        let mapped_event = mapped(&message["event"]);
        assert_eq!(
            mapped_event["event"],
            numbers_as_floats(frame["change"]["event"].clone()),
            "lifecycle.sse: message {index}"
        );
    }
}

/// A kind newer than the client goes out in its level's `unknown` arm,
/// with its type name and its payload's JSON.
#[test]
fn a_kind_newer_than_the_client_is_unknown_with_its_json() {
    let event: SessionEvent = serde_json::from_value(serde_json::json!({
        "session_id": "cs_17da359a8f64504a9a8460d7dd8b6450",
        "run_id": "01a26c27-6715-78c0-b5c4-cfbcdeffeec5",
        "id": "01a26c27-0000-7000-8000-000000000001",
        "seq": 1,
        "at": 1_797_110_851_349_u64,
        "payload": { "kind": "agent", "event": {
            "agent": { "agent_id": "main" },
            "payload": { "type": "text_delta", "content": "hi" }
        } }
    }))
    .expect("a session event");
    let SessionEvent { payload, .. } = &event;
    let aura_events::run::SessionEventPayload::Agent(agent) = payload else {
        panic!("an agent event");
    };
    let kind = super::agent_unknown("text_delta", &agent.payload).expect("an unknown arm");
    assert_eq!(
        serde_json::to_value(&kind).expect("a kind writes as JSON"),
        serde_json::json!({
            "unknown": { "type": "text_delta", "json": "{\"type\":\"text_delta\",\"content\":\"hi\"}" }
        })
    );
}

/// An event holding a value this binary read as unknown goes out as the
/// envelope's `unknown`, with the envelope as JSON.
#[test]
fn an_event_this_binary_cannot_read_is_the_envelopes_unknown() {
    let event: SessionEvent = serde_json::from_value(serde_json::json!({
        "session_id": "cs_17da359a8f64504a9a8460d7dd8b6450",
        "id": "01a26c27-0000-7000-8000-000000000002",
        "seq": 2,
        "at": 5,
        "payload": { "kind": "lifecycle", "event": { "type": "handed_over" } }
    }))
    .expect("a session event");
    assert_eq!(
        serde_json::to_value(session_event(&event, ContractVersion::CURRENT))
            .expect("an event writes as JSON"),
        serde_json::json!({
            "sessionId": "cs_17da359a8f64504a9a8460d7dd8b6450",
            "id": "01a26c27-0000-7000-8000-000000000002",
            "seq": "2",
            "atUnixMs": "5",
            "unknown": {
                "json": "{\"session_id\":\"cs_17da359a8f64504a9a8460d7dd8b6450\",\"id\":\"01a26c27-0000-7000-8000-000000000002\",\"seq\":2,\"at\":5}"
            }
        })
    );
}

/// Tool arguments that are not a JSON object put the kind in the `unknown`
/// arm, since a `Struct` holds only an object.
#[test]
fn arguments_that_are_not_an_object_make_the_kind_unknown() {
    let event: SessionEvent = serde_json::from_value(serde_json::json!({
        "session_id": "cs_17da359a8f64504a9a8460d7dd8b6450",
        "id": "01a26c27-0000-7000-8000-000000000003",
        "seq": 3,
        "at": 5,
        "payload": { "kind": "agent", "event": {
            "agent": { "agent_id": "main" },
            "payload": { "type": "tool_requested", "tool_call_id": "c1", "tool_name": "t", "arguments": [1] }
        } }
    }))
    .expect("a session event");
    let written = serde_json::to_value(session_event(&event, ContractVersion::CURRENT))
        .expect("an event writes as JSON");
    assert_eq!(
        written["agent"],
        serde_json::json!({
            "agentId": "main",
            "type": "tool_requested",
            "unknown": {
                "type": "tool_requested",
                "json": "{\"type\":\"tool_requested\",\"tool_call_id\":\"c1\",\"tool_name\":\"t\",\"arguments\":[1]}"
            }
        })
    );
}

/// An `accepted` whose history comes from the session writes
/// `HISTORY_SOURCE_SESSION`, and one whose start supplied its history
/// leaves the field out, as the HTTP events routes do.
#[test]
fn an_accepted_names_its_history_source_only_when_it_is_the_session() {
    let accepted = |history_source: Option<&str>| {
        let mut event = serde_json::json!({
            "type": "accepted",
            "agent": "sre",
            "liveness": { "policy": "cancel", "grace_ms": 0 },
            "prompt": "and then?"
        });
        if let Some(source) = history_source {
            event["history_source"] = source.into();
        }
        let event: SessionEvent = serde_json::from_value(serde_json::json!({
            "session_id": "cs_17da359a8f64504a9a8460d7dd8b6450",
            "run_id": "01a26c27-6715-78c0-b5c4-cfbcdeffeec5",
            "id": "01a26c27-0000-7000-8000-000000000004",
            "seq": 4,
            "at": 5,
            "payload": { "kind": "lifecycle", "event": event }
        }))
        .expect("a session event");
        serde_json::to_value(session_event(&event, ContractVersion::CURRENT))
            .expect("an event writes as JSON")["lifecycle"]["accepted"]
            .clone()
    };

    assert_eq!(
        accepted(Some("session"))["historySource"],
        "HISTORY_SOURCE_SESSION"
    );
    for supplied in [None, Some("supplied")] {
        let written = accepted(supplied);
        assert!(written.get("historySource").is_none(), "{written}");
    }
}

/// A reset of the session's observers is its own kind, with no run, to a
/// client that knows it, and the `unknown` arm with its JSON to an older one.
#[test]
fn an_observers_reset_is_its_own_kind_from_version_4() {
    let event: SessionEvent = serde_json::from_value(serde_json::json!({
        "session_id": "cs_17da359a8f64504a9a8460d7dd8b6450",
        "id": "01a26c27-0000-7000-8000-000000000005",
        "seq": 5,
        "at": 5,
        "payload": { "kind": "lifecycle", "event": { "type": "observers_reset" } }
    }))
    .expect("a session event");
    let written = |client| {
        serde_json::to_value(session_event(&event, client)).expect("an event writes as JSON")
    };

    assert_eq!(
        written(ContractVersion::CURRENT),
        serde_json::json!({
            "sessionId": "cs_17da359a8f64504a9a8460d7dd8b6450",
            "id": "01a26c27-0000-7000-8000-000000000005",
            "seq": "5",
            "atUnixMs": "5",
            "lifecycle": { "type": "observers_reset", "observersReset": {} }
        })
    );
    let older = ContractVersion::new(3).expect("version 3 is served");
    assert_eq!(
        written(older)["lifecycle"],
        serde_json::json!({
            "type": "observers_reset",
            "unknown": { "type": "observers_reset", "json": "{\"type\":\"observers_reset\"}" }
        })
    );
}
