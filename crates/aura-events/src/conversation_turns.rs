//! What a session's ended runs said, read from the session's stream: each
//! run's prompt and its answer, as text a conversation's history can hold.

use std::collections::HashMap;

use crate::agent::AgentEventPayload;
use crate::run::{LifecycleEvent, RunEnding, SessionEvent, SessionEventPayload};
use crate::{RunId, SequenceNumber};

/// One ended run's prompt and answer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConversationTurn {
    pub run_id: RunId,
    pub prompt: String,
    pub answer: String,
    /// The number of the run's terminal event.
    pub terminal_event_number: SequenceNumber,
}

/// What has been read of one run so far.
#[derive(Default)]
struct RunRead {
    prompt: Option<String>,
    /// The run's text deltas, joined.
    text: String,
    /// The content of the run's newest `Completed` that has any.
    completed: Option<String>,
}

/// The turns of the runs that both started and ended among the given
/// events, in the order they ended.
///
/// A run's prompt is the one its `Started` gives. Its answer depends on how
/// it ended:
///
/// - Finished or parked: the content of its newest `Completed` that has
///   any, or else its text deltas joined.
/// - Cancelled: that text, then a note that the run was cancelled before the
///   answer was finished, or one that it was cancelled before any answer.
/// - Failed: that text, then a note that the run failed before the answer
///   was finished, or one that it failed before any answer. The run's error
///   is left out: it is the server's, not the conversation's.
///
/// A run that never started, such as one cancelled while it was queued, and
/// a run whose ending is not among the events, are left out.
pub fn turns_from_session_events<'a>(
    events: impl IntoIterator<Item = &'a SessionEvent>,
) -> Vec<ConversationTurn> {
    let mut runs: HashMap<RunId, RunRead> = HashMap::new();
    let mut turns = Vec::new();
    for event in events {
        let Some(run_id) = event.run_id else {
            continue;
        };
        match &event.payload {
            SessionEventPayload::Lifecycle(LifecycleEvent::Started { prompt, .. }) => {
                runs.entry(run_id).or_default().prompt = Some(prompt.clone());
            }
            SessionEventPayload::Lifecycle(lifecycle) => {
                let Some(ending) = lifecycle.ending() else {
                    continue;
                };
                let Some(read) = runs.remove(&run_id) else {
                    continue;
                };
                let Some(prompt) = read.prompt else {
                    continue;
                };
                let text = read.completed.unwrap_or(read.text).trim().to_owned();
                turns.push(ConversationTurn {
                    run_id,
                    prompt,
                    answer: answer_for_history(&ending, text),
                    terminal_event_number: event.seq,
                });
            }
            SessionEventPayload::Agent(agent_event) => match &agent_event.payload {
                AgentEventPayload::TextDelta { content } => {
                    runs.entry(run_id).or_default().text.push_str(content);
                }
                AgentEventPayload::Completed { content, .. } if !content.trim().is_empty() => {
                    runs.entry(run_id).or_default().completed = Some(content.clone());
                }
                _ => {}
            },
        }
    }
    turns
}

/// The answer a run that ended as given gives, from the given text.
fn answer_for_history(ending: &RunEnding, text: String) -> String {
    let (partial_answer_note, missing_answer_note) = match ending {
        RunEnding::Finished | RunEnding::Parked => return text,
        RunEnding::Cancelled { .. } => (
            "[Cancelled before the answer was finished]",
            "[Cancelled before any answer]",
        ),
        RunEnding::Failed { .. } => (
            "[Failed before the answer was finished]",
            "[Failed before any answer]",
        ),
    };
    if text.is_empty() {
        missing_answer_note.to_owned()
    } else {
        format!("{text}\n\n{partial_answer_note}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::AgentEvent;
    use crate::run::{CancelCause, Liveness};
    use crate::{EmittingAgent, SessionEventId, SessionId, Timestamp, TokenUsage};

    struct Stream {
        events: Vec<SessionEvent>,
    }

    impl Stream {
        fn new() -> Self {
            Self { events: Vec::new() }
        }

        fn push(&mut self, run_id: RunId, payload: SessionEventPayload) -> &mut Self {
            let seq = SequenceNumber::try_from(self.events.len() as u64 + 1).unwrap();
            self.events.push(SessionEvent {
                session_id: SessionId::new("s1").unwrap(),
                run_id: Some(run_id),
                id: SessionEventId::mint(),
                seq,
                at: Timestamp::from_unix_millis(0),
                payload,
            });
            self
        }

        fn lifecycle(&mut self, run_id: RunId, event: LifecycleEvent) -> &mut Self {
            self.push(run_id, SessionEventPayload::Lifecycle(event))
        }

        fn agent(&mut self, run_id: RunId, payload: AgentEventPayload) -> &mut Self {
            self.push(
                run_id,
                SessionEventPayload::Agent(AgentEvent::new(EmittingAgent::single_agent(), payload)),
            )
        }

        fn started(&mut self, run_id: RunId, prompt: &str) -> &mut Self {
            self.lifecycle(
                run_id,
                LifecycleEvent::Started {
                    agent: "a".to_owned(),
                    prompt: prompt.to_owned(),
                    timeout: None,
                    liveness: Liveness::default(),
                },
            )
        }

        fn said(&mut self, run_id: RunId, text: &str) -> &mut Self {
            self.agent(
                run_id,
                AgentEventPayload::TextDelta {
                    content: text.to_owned(),
                },
            )
        }

        fn completed(&mut self, run_id: RunId, text: &str) -> &mut Self {
            self.agent(
                run_id,
                AgentEventPayload::Completed {
                    content: text.to_owned(),
                    usage: TokenUsage::default(),
                },
            )
        }
    }

    fn cancelled() -> LifecycleEvent {
        LifecycleEvent::Cancelled {
            cause: CancelCause::External,
            reason: None,
            usage: TokenUsage::default(),
        }
    }

    fn failed() -> LifecycleEvent {
        LifecycleEvent::Failed {
            error: "the provider timed out".to_owned(),
            usage: TokenUsage::default(),
        }
    }

    fn finished() -> LifecycleEvent {
        LifecycleEvent::Finished {
            usage: TokenUsage::default(),
        }
    }

    fn answers(stream: &Stream) -> Vec<(String, String)> {
        turns_from_session_events(&stream.events)
            .into_iter()
            .map(|turn| (turn.prompt, turn.answer))
            .collect()
    }

    /// A finished run's answer is its `Completed`, which wins over its text
    /// deltas, and an empty `Completed` leaves the deltas.
    #[test]
    fn a_finished_runs_answer_is_its_completed_content_or_its_text() {
        let (first, second) = (RunId::mint(), RunId::mint());
        let mut stream = Stream::new();
        stream
            .started(first, "p1")
            .said(first, "draft")
            .completed(first, "Final answer")
            .lifecycle(first, finished())
            .started(second, "p2")
            .said(second, "Hello ")
            .said(second, "there")
            .completed(second, "")
            .lifecycle(second, finished());

        assert_eq!(
            answers(&stream),
            [
                ("p1".to_owned(), "Final answer".to_owned()),
                ("p2".to_owned(), "Hello there".to_owned()),
            ]
        );
    }

    /// A cancelled or failed run's text is marked as cut short, and a failed
    /// run's error stays out of the answer.
    #[test]
    fn a_run_that_did_not_finish_is_marked_and_keeps_its_error_out() {
        let runs: Vec<RunId> = (0..4).map(|_| RunId::mint()).collect();
        let mut stream = Stream::new();
        stream
            .started(runs[0], "p1")
            .said(runs[0], "Partial")
            .completed(runs[0], "")
            .lifecycle(runs[0], cancelled())
            .started(runs[1], "p2")
            .lifecycle(runs[1], cancelled())
            .started(runs[2], "p3")
            .said(runs[2], "Partial")
            .lifecycle(runs[2], failed())
            .started(runs[3], "p4")
            .lifecycle(runs[3], failed());

        assert_eq!(
            answers(&stream),
            [
                (
                    "p1".to_owned(),
                    "Partial\n\n[Cancelled before the answer was finished]".to_owned()
                ),
                ("p2".to_owned(), "[Cancelled before any answer]".to_owned()),
                (
                    "p3".to_owned(),
                    "Partial\n\n[Failed before the answer was finished]".to_owned()
                ),
                ("p4".to_owned(), "[Failed before any answer]".to_owned()),
            ]
        );
        assert!(
            !turns_from_session_events(&stream.events)
                .iter()
                .any(|turn| turn.answer.contains("timed out")),
            "a failed run's error stays out of its answer"
        );
    }

    /// A run that never started, and one still going, give no turn. Turns
    /// come in the order their runs ended, each with its ending's number.
    #[test]
    fn only_runs_that_started_and_ended_give_turns_in_the_order_they_ended() {
        let (never_started, still_going, overlapping, first_to_end) =
            (RunId::mint(), RunId::mint(), RunId::mint(), RunId::mint());
        let mut stream = Stream::new();
        stream
            .lifecycle(never_started, LifecycleEvent::Queued)
            .lifecycle(never_started, cancelled())
            .started(still_going, "going")
            .said(still_going, "...")
            .started(overlapping, "later")
            .started(first_to_end, "sooner")
            .completed(first_to_end, "one")
            .lifecycle(first_to_end, finished())
            .completed(overlapping, "two")
            .lifecycle(overlapping, finished());

        let turns = turns_from_session_events(&stream.events);
        assert_eq!(
            turns
                .iter()
                .map(|turn| (turn.run_id, turn.terminal_event_number.get()))
                .collect::<Vec<_>>(),
            [(first_to_end, 8), (overlapping, 10)]
        );
    }
}
