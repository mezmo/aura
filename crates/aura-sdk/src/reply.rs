//! A run's whole answer, in the way the run ended.

use aura_runtime_proto::aura::runtime::v1::__buffa::oneof::{
    agent_event, lifecycle_event, session_event,
};

use aura_runtime_proto::aura::runtime::v1 as pb;

use crate::client_tools::ClientToolCall;
use crate::error::{ReplyError, StartRefusal, TransportError};
use crate::events::{CancelCause, Ending, RunEvent, Usage};
use crate::ids::{ToolCallId, ToolName};
use crate::run::Run;

/// How a run ended, with the answer it gave.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Reply {
    /// The run finished with its whole answer.
    Answered { text: String, usage: Usage },
    /// The run was stopped, with what it had written of its answer.
    Cancelled {
        cause: CancelCause,
        /// The reason the stop gave, as AURA recorded it. Diagnostic only:
        /// any client may have written it.
        reason: Option<String>,
        partial: String,
        usage: Usage,
    },
    /// The run failed, with AURA's words for the failure. Diagnostic only:
    /// the message is for a log.
    Failed { message: String, usage: Usage },
    /// The run stopped to wait before it answered, with what it had
    /// written of its answer, and can be resumed.
    Parked { partial: String, usage: Usage },
    /// The run finished by calling tools its client runs, and waits for
    /// their results in a next run.
    ClientToolCalls {
        calls: Vec<ClientToolCall>,
        usage: Usage,
    },
}

impl Reply {
    pub fn usage(&self) -> Usage {
        match self {
            Self::Answered { usage, .. }
            | Self::Cancelled { usage, .. }
            | Self::Failed { usage, .. }
            | Self::Parked { usage, .. }
            | Self::ClientToolCalls { usage, .. } => *usage,
        }
    }
}

/// What came of starting a run and waiting for its reply.
#[derive(Debug)]
#[must_use]
pub enum ReplyOutcome {
    /// The run ended, and this is its reply.
    Replied { run: Run, reply: Reply },
    /// AURA refused the start, so no run was started.
    Refused(StartRefusal),
    /// AURA's answer to the start never came back or could not be read, so
    /// the run may or may not have started. Diagnostic only: the error is
    /// for a log.
    StartUnanswered(TransportError),
    /// The run started, and its reply could not be read.
    ReplyUnread { run: Run, error: ReplyError },
}

/// What a read of one run's events from its start holds before the run's
/// ending: the prompt its `started` event gave, the prompt's author and the
/// names of the client tools its `accepted` event names, the text written,
/// the content of its `completed` event, the tool calls it requested, and
/// whether a gap was read.
#[derive(Debug, Default)]
pub(crate) struct RunTranscript {
    prompt: Option<String>,
    prompt_author: Option<String>,
    client_tool_names: Vec<String>,
    text_written: String,
    completed_content: Option<String>,
    requested_calls: Vec<pb::ToolRequested>,
    gap_seen: bool,
}

impl RunTranscript {
    /// Behaviour rule B13 (`BEHAVIOUR.md`): adds one event of the run, and
    /// gives the run's ending once it is read.
    ///
    /// Every agent's text is joined in the order it was written, since a
    /// cancelled or parked run's partial answer is all of it. The newest
    /// `completed` read is the answer.
    pub(crate) fn add(&mut self, event: RunEvent) -> Option<Ending> {
        match event {
            RunEvent::Text { text, .. } => self.text_written.push_str(&text),
            RunEvent::Gap => self.gap_seen = true,
            RunEvent::Ended(ending) => return Some(ending),
            RunEvent::Other(other) => match &other.as_proto().payload {
                Some(session_event::Payload::Agent(agent)) => match &agent.kind {
                    Some(agent_event::Kind::Completed(completed)) => {
                        self.completed_content = Some(completed.content.clone());
                    }
                    Some(agent_event::Kind::ToolRequested(requested)) => {
                        self.requested_calls.push((**requested).clone());
                    }
                    _ => {}
                },
                Some(session_event::Payload::Lifecycle(lifecycle)) => match &lifecycle.kind {
                    Some(lifecycle_event::Kind::Started(started)) => {
                        self.prompt = Some(started.prompt.clone());
                    }
                    Some(lifecycle_event::Kind::Accepted(accepted)) => {
                        self.prompt_author.clone_from(&accepted.prompt_author);
                        self.client_tool_names = accepted
                            .client_tools
                            .iter()
                            .map(|tool| tool.name.clone())
                            .collect();
                    }
                    _ => {}
                },
                Some(session_event::Payload::Unknown(_)) | None => {}
            },
            RunEvent::Queued
            | RunEvent::Reasoning { .. }
            | RunEvent::ToolStarted { .. }
            | RunEvent::ToolFinished { .. }
            | RunEvent::ApprovalPending { .. }
            | RunEvent::Unknown { .. } => {}
        }
        None
    }

    /// The prompt the run's `started` event gave, if one was read.
    pub(crate) fn take_prompt(&mut self) -> Option<String> {
        self.prompt.take()
    }

    /// The prompt's author the run's `accepted` event named, if it named
    /// one.
    pub(crate) fn take_prompt_author(&mut self) -> Option<String> {
        self.prompt_author.take()
    }

    /// Whether a gap was read: events the run sent that AURA no longer
    /// holds.
    pub(crate) fn gap_seen(&self) -> bool {
        self.gap_seen
    }

    /// Behaviour rules B13.2 to B13.5, B13.7 and B32 (`BEHAVIOUR.md`): the
    /// reply the run's ending gives.
    ///
    /// A finished run that requested calls of the client tools its
    /// `accepted` offered ended to wait for their results, whatever else it
    /// wrote. Since a gap may have taken some of those calls, a gap read
    /// beside them loses the reply.
    ///
    /// A finished run's answer is its `completed` content. One read with no
    /// `completed` lost it to a gap, and one with no gap read is an
    /// unexpected response, since AURA sends `completed` before `finished`.
    ///
    /// A cancelled run that started sends an empty `completed` before
    /// `cancelled`, so a gap with no `completed` read took it. With no gap,
    /// a missing `completed` means the run was cancelled before it started.
    /// A gap that took only some text leaves the partial answer without it.
    pub(crate) fn into_reply(self, ending: Ending) -> Result<Reply, ReplyError> {
        let client_calls = self.client_tool_calls()?;
        Ok(match ending {
            Ending::Finished { .. } if !client_calls.is_empty() && self.gap_seen => {
                return Err(ReplyError::LostEvents);
            }
            Ending::Finished { usage } if !client_calls.is_empty() => Reply::ClientToolCalls {
                calls: client_calls,
                usage,
            },
            Ending::Finished { usage } => match self.completed_content {
                Some(text) => Reply::Answered { text, usage },
                None if self.gap_seen => return Err(ReplyError::LostEvents),
                None => {
                    return Err(unexpected("a finished run's events hold no `completed`"));
                }
            },
            Ending::Cancelled { .. } if self.completed_content.is_none() && self.gap_seen => {
                return Err(ReplyError::LostEvents);
            }
            Ending::Cancelled {
                cause,
                reason,
                usage,
            } => Reply::Cancelled {
                cause,
                reason,
                partial: self.text_written,
                usage,
            },
            Ending::Failed { message, usage } => Reply::Failed { message, usage },
            Ending::Parked { usage, .. } => Reply::Parked {
                partial: self.text_written,
                usage,
            },
        })
    }

    /// The calls the run requested of the client tools its `accepted`
    /// offered, in the order it requested them, each with its arguments as
    /// the JSON text the model wrote. A call with a blank id or tool name
    /// is an unexpected response.
    fn client_tool_calls(&self) -> Result<Vec<ClientToolCall>, ReplyError> {
        self.requested_calls
            .iter()
            .filter(|requested| self.client_tool_names.contains(&requested.tool_name))
            .map(|requested| {
                let id = ToolCallId::try_from(requested.tool_call_id.as_str())
                    .map_err(|_refusal| unexpected("a client tool call's id is blank"))?;
                let tool = ToolName::try_from(requested.tool_name.as_str())
                    .map_err(|_refusal| unexpected("a client tool call's tool name is blank"))?;
                let arguments = match (
                    &requested.unparsed_arguments,
                    requested.arguments.as_option(),
                ) {
                    (Some(text), _) => text.clone(),
                    (None, Some(arguments)) => {
                        serde_json::to_string(arguments).expect("a protobuf Struct writes as JSON")
                    }
                    (None, None) => "{}".to_owned(),
                };
                Ok(ClientToolCall::new(id, tool, arguments))
            })
            .collect()
    }

    /// Behaviour rule B13.7 (`BEHAVIOUR.md`): why a run's events ended
    /// before its ending. After a gap the gap took the ending, and with no
    /// gap AURA ended the stream early, which is an unexpected response.
    pub(crate) fn ended_before_the_ending(&self) -> ReplyError {
        if self.gap_seen {
            ReplyError::LostEvents
        } else {
            unexpected("a run's events ended before the run's ending")
        }
    }
}

/// A reply the run's events cannot give, as an unexpected response.
fn unexpected(diagnostic: &'static str) -> ReplyError {
    ReplyError::Stream(TransportError::unexpected_response(diagnostic).into())
}
