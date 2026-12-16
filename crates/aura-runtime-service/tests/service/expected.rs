//! The messages the tests expect, in the normalized form
//! [`normalized`](crate::support::normalized) gives.

use serde_json::{Value, json};

/// The given object with the fields of `more` added, or replaced.
pub fn with(mut object: Value, more: Value) -> Value {
    let (Value::Object(fields), Value::Object(more)) = (&mut object, more) else {
        unreachable!("both are objects");
    };
    fields.extend(more);
    object
}

/// An event as an `EventRef` names it: `<event N>`, numbered `seq`.
pub fn event_ref(event: u64, seq: u64) -> Value {
    json!({ "id": format!("<event {event}>"), "seq": seq.to_string() })
}

pub fn heartbeat() -> Value {
    json!({ "heartbeat": {} })
}

/// An event of run `<run R>` on session `<session S>`, numbered `seq`,
/// with the given payload, as its `<event N>` names it.
pub fn event(event: u64, seq: u64, run: u64, session: u64, payload: Value) -> Value {
    with(
        json!({
            "atUnixMs": "<time>",
            "id": format!("<event {event}>"),
            "runId": format!("<run {run}>"),
            "seq": seq.to_string(),
            "sessionId": format!("<session {session}>"),
        }),
        payload,
    )
}

pub fn followed(event: Value) -> Value {
    json!({ "event": event })
}

pub fn gap(after: Option<Value>) -> Value {
    match after {
        Some(after) => json!({ "gap": { "after": after } }),
        None => json!({ "gap": {} }),
    }
}

pub fn closing(reason: &str, resume_after: Option<Value>) -> Value {
    let reason = format!("STREAM_CLOSING_REASON_{reason}");
    match resume_after {
        Some(after) => json!({ "closing": { "reason": reason, "resumeAfter": after } }),
        None => json!({ "closing": { "reason": reason } }),
    }
}

pub fn usage() -> Value {
    json!({ "completionTokens": "5", "promptTokens": "12", "totalTokens": "17" })
}

pub fn liveness(policy: &str) -> Value {
    json!({ "policy": format!("LIVENESS_POLICY_{policy}") })
}

/// A lifecycle event's payload: its type name and the fields of its kind.
pub fn lifecycle(type_name: &str, fields: Value) -> Value {
    let kind = to_camel_case(type_name);
    json!({ "lifecycle": { "type": type_name, kind: fields } })
}

/// The proto3 JSON name of a field: `stop_requested` is `stopRequested`.
fn to_camel_case(field: &str) -> String {
    let mut words = field.split('_');
    let first = words.next().unwrap_or_default().to_owned();
    words.fold(first, |name, word| {
        let mut letters = word.chars();
        match letters.next() {
            Some(initial) => name + &initial.to_uppercase().collect::<String>() + letters.as_str(),
            None => name,
        }
    })
}

pub fn accepted(agent: &str, prompt: &str) -> Value {
    lifecycle(
        "accepted",
        json!({ "agent": agent, "liveness": liveness("CONTINUE"), "prompt": prompt }),
    )
}

pub fn started(agent: &str, prompt: &str) -> Value {
    lifecycle(
        "started",
        json!({ "agent": agent, "liveness": liveness("CONTINUE"), "prompt": prompt }),
    )
}

pub fn session_info() -> Value {
    json!({ "agent": {
        "agentId": "main",
        "type": "session_info",
        "sessionInfo": { "model": "test/fake" },
    } })
}

pub fn text_delta(content: &str) -> Value {
    json!({ "agent": {
        "agentId": "main",
        "type": "text_delta",
        "textDelta": { "content": content },
    } })
}

pub fn completed() -> Value {
    json!({ "agent": {
        "agentId": "main",
        "type": "completed",
        "completed": { "content": "Hello, world.", "usage": usage() },
    } })
}

pub fn usage_reading(usage: Value) -> Value {
    json!({ "agent": {
        "agentId": "main",
        "type": "usage",
        "usage": { "usage": usage },
    } })
}

pub fn finished() -> Value {
    lifecycle("finished", json!({ "usage": usage() }))
}

/// The payloads of a run that answers "Hello, world.", from its `accepted`
/// to its `finished`.
pub fn answered_run_payloads(agent: &str) -> Vec<Value> {
    vec![
        accepted(agent, "Say hello"),
        started(agent, "Say hello"),
        session_info(),
        text_delta("Hello"),
        text_delta(", world."),
        completed(),
        usage_reading(usage()),
        finished(),
    ]
}

/// The events numbered `from` on of a run that answers "Hello, world." as
/// the first run on its session, as `FollowRun` sends them. The first one
/// sent is `<event first_name>`.
pub fn answered_run_messages(
    agent: &str,
    run: u64,
    session: u64,
    from: u64,
    first_name: u64,
) -> Vec<Value> {
    answered_run_payloads(agent)
        .into_iter()
        .zip(1..)
        .filter(|(_, seq)| *seq >= from)
        .zip(first_name..)
        .map(|((payload, seq), name)| followed(event(name, seq, run, session, payload)))
        .collect()
}

/// The summary of a run, with the fields every run has.
pub struct RunSummary<'a> {
    pub run: u64,
    pub session: u64,
    pub agent: &'a str,
    pub status: &'a str,
    /// The first event's name and number.
    pub first_event: (u64, u64),
    /// The latest event's name and number.
    pub latest_event: (u64, u64),
}

impl RunSummary<'_> {
    /// The summary's JSON, with the fields of `more` added.
    pub fn json(&self, more: Value) -> Value {
        with(
            json!({
                "agent": self.agent,
                "firstEvent": event_ref(self.first_event.0, self.first_event.1),
                "latestEvent": event_ref(self.latest_event.0, self.latest_event.1),
                "liveness": liveness("CONTINUE"),
                "observers": {},
                "runId": format!("<run {}>", self.run),
                "sessionId": format!("<session {}>", self.session),
                "startedAtUnixMs": "<time>",
                "status": format!("RUN_STATUS_{}", self.status),
                "usage": {},
            }),
            more,
        )
    }
}

/// The fields a run that answered "Hello, world." has beyond those every
/// run has.
pub fn answered() -> Value {
    json!({ "endedAtUnixMs": "<time>", "usage": usage() })
}

/// The summary of session `<session S>`, with the given state, latest
/// event and fields beyond those every session has.
pub fn session_summary(
    session: u64,
    agent: &str,
    state: &str,
    latest_event: (u64, u64),
    more: Value,
) -> Value {
    with(
        json!({
            "agent": agent,
            "latestEvent": event_ref(latest_event.0, latest_event.1),
            "observers": {},
            "sessionId": format!("<session {session}>"),
            "state": format!("SESSION_STATE_{state}"),
        }),
        more,
    )
}
