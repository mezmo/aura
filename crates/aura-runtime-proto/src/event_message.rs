//! A session's journaled events, written as the contract's `SessionEvent`.

mod agent_kind;
mod lifecycle_kind;

use crate::aura::runtime::v1 as pb;
use aura_events::agent::{AgentEvent, AgentEventPayload};
use aura_events::events_stream::UnknownEvent;
use aura_events::run::{
    LifecycleEvent, LivenessPolicy, RunMetadata, SessionEvent, SessionEventPayload,
};
use aura_events::{SequenceNumber, SessionId, TokenUsage};
use buffa::MessageField;
use buffa_types::google::protobuf::Struct;
use pb::__buffa::oneof::{agent_event, lifecycle_event, session_event};

use crate::contract_version::{ContractVersion, agent_kind_version, lifecycle_kind_version};
use agent_kind::agent_kind;
use lifecycle_kind::lifecycle_kind;

/// Why an event's kind is not written as the contract's message for it.
enum KindNotWritten {
    /// The event holds a value this binary read as unknown, so it has no
    /// JSON either: its whole payload goes out as unknown.
    Unreadable,
    /// The contract's message cannot hold one of the event's values, such
    /// as tool arguments that are not a JSON object: the kind goes out as
    /// unknown, with its JSON.
    NotRepresentable,
}

/// The given event as a client of the given contract version reads it.
///
/// - An agent or lifecycle event is that kind's message, with its wire
///   type name.
/// - A kind newer than the client's version, or one whose values its
///   message cannot hold, is the `unknown` arm of its level, with its type
///   name and the JSON of its payload.
/// - An event holding a value this binary read as unknown has no JSON to
///   send. Its payload is the envelope's `unknown`, with no type name and
///   the event's envelope as JSON, as the HTTP stream's `unknown` message
///   carries it.
pub fn session_event(event: &SessionEvent, client: ContractVersion) -> pb::SessionEvent {
    let payload = match &event.payload {
        SessionEventPayload::Agent(agent) => agent_payload(agent, client),
        SessionEventPayload::Lifecycle(lifecycle) => lifecycle_payload(lifecycle, client),
        // `SessionEventPayload` is non-exhaustive: a half added later is
        // unknown here.
        _ => None,
    };
    let payload = payload.unwrap_or_else(|| {
        let envelope = serde_json::to_string(&UnknownEvent::from(event)).unwrap_or_default();
        session_event::Payload::from(pb::UnknownEvent {
            r#type: String::new(),
            json: envelope,
            ..Default::default()
        })
    });
    pb::SessionEvent {
        session_id: event.session_id.to_string(),
        run_id: event.run_id.map(|run| run.to_string()),
        id: event.id.to_string(),
        seq: event.seq.get(),
        at_unix_ms: signed(event.at.unix_millis()),
        payload: Some(payload),
        ..Default::default()
    }
}

/// An entry of the given session's journal that this binary cannot decode,
/// at the given number. Its id, run and time are read from the entry's JSON
/// where it has them, and its payload is the envelope's `unknown`, with the
/// payload's type name when the entry names one and the entry's text as
/// JSON.
pub fn undecodable_entry(session: &SessionId, seq: SequenceNumber, raw: &[u8]) -> pb::SessionEvent {
    let entry: serde_json::Value = serde_json::from_slice(raw).unwrap_or_default();
    let text_at = |pointer: &str| {
        entry
            .pointer(pointer)
            .and_then(serde_json::Value::as_str)
            .map(str::to_owned)
    };
    let type_name = text_at("/payload/event/type")
        .or_else(|| text_at("/payload/event/payload/type"))
        .unwrap_or_default();
    pb::SessionEvent {
        session_id: session.to_string(),
        run_id: text_at("/run_id"),
        id: text_at("/id").unwrap_or_default(),
        seq: seq.get(),
        at_unix_ms: entry
            .get("at")
            .and_then(serde_json::Value::as_u64)
            .map_or(0, signed),
        payload: Some(session_event::Payload::from(pb::UnknownEvent {
            r#type: type_name,
            json: String::from_utf8_lossy(raw).into_owned(),
            ..Default::default()
        })),
        ..Default::default()
    }
}

/// The agent half of an event, or `None` when it holds a value this binary
/// read as unknown.
fn agent_payload(event: &AgentEvent, client: ContractVersion) -> Option<session_event::Payload> {
    let (type_name, kind) = match agent_kind(&event.payload) {
        Ok((type_name, kind)) if client.knows(agent_kind_version(&kind)) => (type_name, kind),
        Ok((type_name, _)) => (type_name, agent_unknown(type_name, &event.payload)?),
        Err(KindNotWritten::NotRepresentable) => {
            let type_name = payload_type_name(&event.payload)?;
            let kind = agent_unknown(&type_name, &event.payload)?;
            return Some(agent_message(event, type_name, kind));
        }
        Err(KindNotWritten::Unreadable) => return None,
    };
    Some(agent_message(event, type_name.to_owned(), kind))
}

fn agent_message(
    event: &AgentEvent,
    type_name: String,
    kind: agent_event::Kind,
) -> session_event::Payload {
    session_event::Payload::from(pb::AgentEvent {
        agent_id: event.agent.agent_id.clone(),
        r#type: type_name,
        agent_name: event.agent.agent_name.clone(),
        parent_agent_id: event.agent.parent_agent_id.clone(),
        kind: Some(kind),
        ..Default::default()
    })
}

/// The `unknown` arm of an agent event: its type name and its payload's
/// JSON.
fn agent_unknown(type_name: &str, payload: &AgentEventPayload) -> Option<agent_event::Kind> {
    let json = serde_json::to_string(payload).ok()?;
    Some(agent_event::Kind::from(pb::UnknownEvent {
        r#type: type_name.to_owned(),
        json,
        ..Default::default()
    }))
}

/// The `type` the given payload is tagged with on the wire.
fn payload_type_name(payload: &AgentEventPayload) -> Option<String> {
    type_tag(&serde_json::to_value(payload).ok()?)
}

/// The `type` the given lifecycle event is tagged with on the wire.
fn lifecycle_type_name(event: &LifecycleEvent) -> Option<String> {
    type_tag(&serde_json::to_value(event).ok()?)
}

fn type_tag(json: &serde_json::Value) -> Option<String> {
    json.get("type")?.as_str().map(str::to_owned)
}

/// The lifecycle half of an event, or `None` when it holds a value this
/// binary read as unknown. A kind newer than the client's version, or one
/// whose values its message cannot hold, is the `unknown` arm, with its type
/// name and the event's JSON.
fn lifecycle_payload(
    event: &LifecycleEvent,
    client: ContractVersion,
) -> Option<session_event::Payload> {
    let (type_name, kind) = match lifecycle_kind(event, client) {
        Ok((type_name, kind)) if client.knows(lifecycle_kind_version(&kind)) => {
            (type_name.to_owned(), kind)
        }
        Ok((type_name, _)) => (type_name.to_owned(), lifecycle_unknown(type_name, event)?),
        Err(KindNotWritten::NotRepresentable) => {
            let type_name = lifecycle_type_name(event)?;
            let kind = lifecycle_unknown(&type_name, event)?;
            (type_name, kind)
        }
        Err(KindNotWritten::Unreadable) => return None,
    };
    Some(session_event::Payload::from(pb::LifecycleEvent {
        r#type: type_name,
        kind: Some(kind),
        ..Default::default()
    }))
}

/// The `unknown` arm of a lifecycle event: its type name and its JSON.
fn lifecycle_unknown(type_name: &str, event: &LifecycleEvent) -> Option<lifecycle_event::Kind> {
    let json = serde_json::to_string(event).ok()?;
    Some(lifecycle_event::Kind::from(pb::UnknownEvent {
        r#type: type_name.to_owned(),
        json,
        ..Default::default()
    }))
}

/// A JSON object as a `Struct`. Any other JSON value is not one.
fn json_object(value: &serde_json::Value) -> Result<Struct, KindNotWritten> {
    if !value.is_object() {
        return Err(KindNotWritten::NotRepresentable);
    }
    serde_json::from_value(value.clone()).map_err(|_| KindNotWritten::NotRepresentable)
}

/// The contract's word for a liveness policy, or `None` for one this binary
/// read as unknown.
pub fn liveness_policy(policy: LivenessPolicy) -> Option<pb::LivenessPolicy> {
    match policy {
        LivenessPolicy::Cancel => Some(pb::LivenessPolicy::LIVENESS_POLICY_CANCEL),
        LivenessPolicy::Continue => Some(pb::LivenessPolicy::LIVENESS_POLICY_CONTINUE),
        LivenessPolicy::Park => Some(pb::LivenessPolicy::LIVENESS_POLICY_PARK),
        LivenessPolicy::Unknown => None,
        // `LivenessPolicy` is non-exhaustive: a policy added later is
        // unknown here.
        _ => None,
    }
}

/// Token counts, always set, as every usage on the contract is.
pub fn usage(tokens: &TokenUsage) -> MessageField<pb::Usage, buffa::Inline<pb::Usage>> {
    MessageField::some(pb::Usage {
        prompt_tokens: tokens.prompt_tokens.get(),
        completion_tokens: tokens.completion_tokens.get(),
        total_tokens: tokens.total_tokens.get(),
        ..Default::default()
    })
}

/// A run's metadata as the contract's map of labels.
pub fn metadata_map<Map: FromIterator<(String, String)>>(metadata: &RunMetadata) -> Map {
    metadata
        .iter()
        .map(|(key, value)| (key.to_owned(), value.to_owned()))
        .collect()
}

/// A count as the contract's 32-bit field holds it. A count past `u32::MAX`
/// is held as `u32::MAX`, since no task number, iteration or tool count
/// comes near it.
pub fn count(value: usize) -> u32 {
    u32::try_from(value).unwrap_or(u32::MAX)
}

/// A time in Unix milliseconds as the contract's signed field holds it. A
/// time past `i64::MAX` milliseconds is held as `i64::MAX`, since no clock
/// reads that late.
pub fn signed(millis: u64) -> i64 {
    i64::try_from(millis).unwrap_or(i64::MAX)
}

#[cfg(test)]
mod tests;
