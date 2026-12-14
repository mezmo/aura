//! One-line notes on what happened to a run or a session, apart from what
//! its agent said.
//!
//! For example: a stop, a cancel with its cause and reason, an observer
//! coming or going, or a gap in the stream.

use aura_events::run::{
    LifecycleEvent, LivenessPolicy, ObserverKind, SessionEvent, SessionEventPayload,
};

use crate::theme::{AuraStyle, Themed};

/// Which notes a reader wants.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NoteScope {
    /// A turn the CLI sent: what stopped or held up its run.
    Turn,
    /// A session being watched: the turn notes, plus the session's
    /// observers and its runs being accepted.
    Watch,
}

/// The note for a lifecycle event, if the scope shows one.
pub fn lifecycle_note(event: &SessionEvent, scope: NoteScope) -> Option<String> {
    let SessionEventPayload::Lifecycle(lifecycle) = &event.payload else {
        return None;
    };
    let note = match lifecycle {
        LifecycleEvent::StopRequested { cause, reason } => {
            with_reason(format!("stop requested ({cause})"), reason.as_deref())
        }
        LifecycleEvent::Cancelled { cause, reason, .. } => {
            with_reason(format!("run cancelled ({cause})"), reason.as_deref())
        }
        LifecycleEvent::Parked { decision_ids, .. } if decision_ids.is_empty() => {
            "run parked".to_owned()
        }
        LifecycleEvent::Parked { decision_ids, .. } => {
            format!("run parked, waiting on {}", decision_ids.join(", "))
        }
        LifecycleEvent::ClaimsExhausted => "nothing claims the run any more".to_owned(),
        LifecycleEvent::LivenessDecided { policy } => match policy {
            LivenessPolicy::Cancel => "the run ends since nothing claims it".to_owned(),
            LivenessPolicy::Continue => "the run goes on unclaimed".to_owned(),
            LivenessPolicy::Park => "the run parks since nothing claims it".to_owned(),
            _ => return None,
        },
        LifecycleEvent::Accepted { agent, .. } if scope == NoteScope::Watch => {
            format!("run accepted for {agent}")
        }
        // A run that fails before it starts has no reply to carry the
        // error, so the note does. A turn's reply carries its own.
        LifecycleEvent::Failed { error, .. } if scope == NoteScope::Watch => {
            format!("run failed: {error}")
        }
        LifecycleEvent::ObserverAttached { observer, .. } if scope == NoteScope::Watch => {
            format!(
                "{} attached{}",
                observer_kind(observer.kind),
                if observer.presence {
                    ", someone present"
                } else {
                    ""
                }
            )
        }
        LifecycleEvent::ObserverDetached { observer, because } if scope == NoteScope::Watch => {
            format!(
                "{} detached ({})",
                observer_kind(observer.kind),
                serde_json::to_value(because)
                    .ok()
                    .and_then(|value| value.as_str().map(str::to_owned))
                    .unwrap_or_else(|| "unknown".to_owned())
            )
        }
        _ => return None,
    };
    Some(note)
}

/// The note for a gap: events the stream skipped because the server no
/// longer holds them.
pub fn gap_note(resumed_at: u64) -> String {
    format!("some events were missed; the stream goes on at event {resumed_at}")
}

/// Prints a note as a dim line.
pub fn print_note(note: &str) {
    println!(
        "{} {}",
        "·".themed(AuraStyle::Connector),
        note.themed(AuraStyle::Muted)
    );
}

fn with_reason(note: String, reason: Option<&str>) -> String {
    match reason {
        Some(reason) if !reason.trim().is_empty() => format!("{note}: {reason}"),
        _ => note,
    }
}

fn observer_kind(kind: ObserverKind) -> &'static str {
    match kind {
        ObserverKind::Claiming => "a claiming observer",
        ObserverKind::Collecting => "an observer",
        _ => "an observer of an unknown kind",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lifecycle_event(lifecycle: serde_json::Value) -> SessionEvent {
        serde_json::from_value(serde_json::json!({
            "session_id": "cs_watch:solo:0",
            "run_id": "0193b1a0-0000-7000-8000-000000000001",
            "id": "0193b1a0-0000-7000-8000-0000000000aa",
            "seq": 4,
            "at": 1_765_195_200_000_u64,
            "payload": { "kind": "lifecycle", "event": lifecycle },
        }))
        .expect("a session event")
    }

    #[test]
    fn a_cancel_names_its_cause_and_reason() {
        let event = lifecycle_event(serde_json::json!({
            "type": "cancelled", "cause": "external", "reason": "operator asked",
            "prompt_tokens": 0, "completion_tokens": 0, "total_tokens": 0,
        }));
        assert_eq!(
            lifecycle_note(&event, NoteScope::Turn).as_deref(),
            Some("run cancelled (external): operator asked")
        );
    }

    #[test]
    fn observers_show_only_while_watching() {
        let event = lifecycle_event(serde_json::json!({
            "type": "observer_attached",
            "observer": { "id": "0193b1a0-0000-7000-8000-0000000000bb", "kind": "claiming", "presence": true },
        }));
        assert_eq!(lifecycle_note(&event, NoteScope::Turn), None);
        assert_eq!(
            lifecycle_note(&event, NoteScope::Watch).as_deref(),
            Some("a claiming observer attached, someone present")
        );
    }

    #[test]
    fn a_reset_of_the_observers_has_no_note() {
        let event = lifecycle_event(serde_json::json!({ "type": "observers_reset" }));
        assert_eq!(lifecycle_note(&event, NoteScope::Turn), None);
        assert_eq!(lifecycle_note(&event, NoteScope::Watch), None);
    }
}
