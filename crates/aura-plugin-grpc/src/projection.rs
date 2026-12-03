use aura_events::agent::{AgentEvent, AgentEventPayload};
use aura_events::run::{SessionEvent, SessionEventPayload};

const TURN_BREAK: &str = "\n\n";

/// Reads a run's session events as the pieces of its answer, in order from
/// the run's first event. The pieces join to the answer
/// `RunOutcome::Completed` carries. An orchestrated agent's coordinator and
/// workers stream no text, so its answer arrives whole at the end.
#[derive(Debug, Default)]
pub(crate) struct Projection {
    earlier_text: bool,
    current_text: bool,
}

impl Projection {
    pub(crate) fn project(&mut self, event: &SessionEvent) -> Option<String> {
        let SessionEventPayload::Agent(AgentEvent { payload, .. }) = &event.payload else {
            return None;
        };
        match payload {
            AgentEventPayload::TurnStarted { .. } => {
                self.earlier_text |= self.current_text;
                self.current_text = false;
                None
            }
            AgentEventPayload::TextDelta { content } => Some(if self.breaks_before(content) {
                format!("{TURN_BREAK}{content}")
            } else {
                content.clone()
            }),
            _ => None,
        }
    }

    /// Whether the answer puts [`TURN_BREAK`] before `content`. Rig joins each
    /// streamed turn's text with a blank line (`accumulated_texts.join("\n\n")`),
    /// so the first non-empty delta of a turn after one that streamed text takes
    /// the break. An orchestrated run emits no `TurnStarted`.
    fn breaks_before(&mut self, content: &str) -> bool {
        if content.is_empty() {
            return false;
        }
        let opens = !self.current_text;
        self.current_text = true;
        opens && self.earlier_text
    }
}

#[cfg(test)]
mod tests {
    use aura_events::agent::{ResultFormat, ToolOutcome};
    use aura_events::{
        EmittingAgent, RunId, SequenceNumber, SessionId, Timestamp, ToolCallId, ToolName,
    };

    use super::*;

    fn event(agent: EmittingAgent, payload: AgentEventPayload) -> SessionEvent {
        SessionEvent {
            session_id: SessionId::new("acme.bot:k:c").unwrap(),
            run_id: Some(RunId::mint()),
            seq: SequenceNumber::FIRST,
            at: Timestamp::from_unix_millis(1_700_000_000_000),
            payload: SessionEventPayload::Agent(AgentEvent::new(agent, payload)),
        }
    }

    fn turn(turn: usize) -> AgentEventPayload {
        AgentEventPayload::TurnStarted { turn }
    }

    fn text(content: &str) -> AgentEventPayload {
        AgentEventPayload::TextDelta {
            content: content.to_owned(),
        }
    }

    fn tool_call() -> [AgentEventPayload; 3] {
        [
            AgentEventPayload::ToolRequested {
                tool_call_id: ToolCallId::new("call_1"),
                tool_name: ToolName::new("search"),
                arguments: serde_json::json!({}),
                unparsed_arguments: None,
            },
            AgentEventPayload::ToolStart {
                tool_call_id: ToolCallId::new("call_1"),
                tool_name: ToolName::new("search"),
                progress_token: None,
                arguments: None,
                task_id: None,
            },
            AgentEventPayload::ToolComplete {
                tool_call_id: ToolCallId::new("call_1"),
                tool_name: ToolName::new("search"),
                duration_ms: 3,
                outcome: ToolOutcome::Success {
                    result: "found".to_owned(),
                    format: ResultFormat::default(),
                },
                task_id: None,
            },
        ]
    }

    fn deltas_as(agent: &EmittingAgent, payloads: Vec<AgentEventPayload>) -> Vec<String> {
        let mut projection = Projection::default();
        payloads
            .into_iter()
            .filter_map(|payload| projection.project(&event(agent.clone(), payload)))
            .collect()
    }

    fn deltas(payloads: Vec<AgentEventPayload>) -> Vec<String> {
        deltas_as(&EmittingAgent::single_agent(), payloads)
    }

    #[test]
    fn a_turns_first_text_after_an_earlier_turns_text_opens_with_a_blank_line() {
        let mut payloads = vec![turn(1), text("Checking"), text(" the logs.")];
        payloads.extend(tool_call());
        payloads.extend([turn(2), text("It was"), text(" a config change.")]);

        assert_eq!(
            deltas(payloads),
            ["Checking", " the logs.", "\n\nIt was", " a config change."]
        );
    }

    #[test]
    fn text_after_a_tool_call_within_one_turn_joins_as_it_streams() {
        let mut payloads = vec![turn(1), text("Checking.")];
        payloads.extend(tool_call());
        payloads.push(text(" Found it."));
        payloads.extend(tool_call());
        payloads.extend([turn(2), text("Done.")]);

        assert_eq!(deltas(payloads), ["Checking.", " Found it.", "\n\nDone."]);
    }

    #[test]
    fn a_turn_with_no_text_adds_no_blank_line() {
        let mut payloads = vec![turn(1)];
        payloads.extend(tool_call());
        payloads.extend([turn(2), text("A")]);
        payloads.extend(tool_call());
        payloads.push(turn(3));
        payloads.extend(tool_call());
        payloads.extend([turn(4), text(""), text("B")]);

        assert_eq!(deltas(payloads), ["A", "", "\n\nB"]);
    }

    #[test]
    fn whitespace_is_text_and_passes_through() {
        let mut payloads = vec![turn(1), text(" \n")];
        payloads.extend(tool_call());
        payloads.extend([turn(2), text("  A  ")]);

        assert_eq!(deltas(payloads), [" \n", "\n\n  A  "]);
    }

    #[test]
    fn an_orchestrated_answer_passes_through_as_it_streams() {
        let answer = ["Two nodes", " are idle.\n\n", "Drain them."];
        let payloads = answer.iter().map(|chunk| text(chunk)).collect();

        assert_eq!(deltas_as(&EmittingAgent::coordinator(), payloads), answer);
    }

    #[test]
    fn a_lifecycle_event_adds_nothing() {
        let lifecycle = SessionEvent {
            payload: SessionEventPayload::Lifecycle(
                aura_events::run::LifecycleEvent::ClaimsExhausted,
            ),
            ..event(EmittingAgent::single_agent(), text("x"))
        };
        assert_eq!(Projection::default().project(&lifecycle), None);
    }
}
