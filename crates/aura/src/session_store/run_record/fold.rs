//! Builds a run's facts from the session events with its run id. The facts
//! start from the run's `Accepted`, and each later event of the run is
//! applied to them in journal order. They depend only on the events, so
//! facts kept in a store can be checked against the journal, or brought up
//! to date by applying the events after their newest one.

use aura_events::agent::AgentEventPayload;
use aura_events::run::{
    ChatLane, LifecycleEvent, SessionEvent, SessionEventPayload, SessionEventRef,
};
use aura_events::{
    ApprovalCompleted, ApprovalRequested, InvalidSessionId, RunId, Timestamp, TokenUsage,
};

use crate::config::SessionId;
use crate::conversation::{Conversation, Lane, LaneNumber, LaneOutOfRange, RunSession};
use crate::hitl::DecisionId;

use super::{RunDetails, RunFacts, RunStatus};

impl RunFacts {
    /// The facts of the given `Accepted` event's run, as they stand at that
    /// event. The run is preparing. It is on the session the event is on,
    /// with the agent, liveness and continued run the event gives, and has
    /// no usage, pending approval, checkpoint or ending. The event is both
    /// the run's first and its newest event, and the event's time is when
    /// the run started. A run on a lane is on the lane of the conversation
    /// between the lane's chat id and the run's agent.
    ///
    /// Logs and returns an error, leaving the run without facts, when the
    /// event:
    ///
    /// - is not an `Accepted`,
    /// - has no run id,
    /// - gives a lane number past a conversation's last lane,
    /// - gives a lane whose session id is not valid,
    /// - gives a lane whose session id is not the event's, or
    /// - gives its own run as the run it continues.
    pub(crate) fn from_accepted_event(event: &SessionEvent) -> Result<Self, InvalidAcceptedEvent> {
        let refuse = |refusal: InvalidAcceptedEvent| {
            tracing::warn!(session_id = %event.session_id, run_id = ?event.run_id, %refusal, "the session event cannot start a run's facts; the run is left without facts");
            Err(refusal)
        };
        let SessionEventPayload::Lifecycle(LifecycleEvent::Accepted {
            agent,
            liveness,
            continues,
            lane,
        }) = &event.payload
        else {
            return refuse(InvalidAcceptedEvent::NotAccepted);
        };
        let Some(run_id) = event.run_id else {
            return refuse(InvalidAcceptedEvent::NoRun);
        };
        let session = match lane {
            None => RunSession::Plain(event.session_id.clone()),
            Some(ChatLane { chat, number }) => {
                let number = match LaneNumber::new(*number) {
                    Ok(number) => number,
                    Err(out_of_range) => return refuse(out_of_range.into()),
                };
                let conversation = match Conversation::new(chat.clone(), agent.clone()) {
                    Ok(conversation) => conversation,
                    Err(invalid) => return refuse(invalid.into()),
                };
                let lane = Lane::new(conversation, number);
                let lane_session = lane.session_id();
                if lane_session != event.session_id {
                    return refuse(InvalidAcceptedEvent::LaneSessionMismatch {
                        lane_session,
                        event_session: event.session_id.clone(),
                    });
                }
                RunSession::Lane(lane)
            }
        };
        if *continues == Some(run_id) {
            return refuse(InvalidAcceptedEvent::SelfContinuation);
        }
        let accepted = SessionEventRef::from(event);
        Ok(Self {
            session,
            run: RunDetails {
                run_id,
                agent: agent.clone(),
                status: RunStatus::Preparing,
                liveness: *liveness,
                started_at: event.at,
                ended_at: None,
                usage: TokenUsage::default(),
                first_event: accepted,
                latest_event: accepted,
                pending_approvals: Vec::new(),
                checkpoint: None,
                continues: *continues,
            },
        })
    }

    /// Applies the given event to the facts, and returns whether they
    /// changed. The first rule that matches the event applies:
    ///
    /// - An event on another session, an event with no run id, and an event
    ///   of another run change nothing.
    /// - An event numbered at or below the run's newest event changes
    ///   nothing, so applying an event again, or an older one, is harmless.
    ///   The run's ending is the exception. A run ends once, so its ending
    ///   applies whenever the facts have no ending yet, whatever its number.
    ///   That covers an ending recovered onto a journal numbered from 1
    ///   again.
    /// - Once the facts have an ending, nothing changes them.
    /// - A later `Accepted` changes nothing.
    /// - Any other event becomes the run's newest event, an observer's attach
    ///   or detach and `ClaimsExhausted` included. Some also change more:
    ///   - `Started` sets the status to running, unless a stop was already
    ///     asked for. Its agent, liveness and continued run change nothing,
    ///     since those are the `Accepted`'s.
    ///   - `StopRequested` sets the status to stopping.
    ///   - `ApprovalRequested` adds its decision to the pending approvals by
    ///     [`add_pending_approval`], and `ApprovalCompleted` removes it by
    ///     [`remove_pending_approval`].
    ///   - `UsageRecorded` raises each usage figure to the event's, where the
    ///     event's is higher.
    ///   - A terminal event sets the status it ends with, the usage it
    ///     carries, even below the figure so far, and its time as when the
    ///     run ended. `Parked` also sets the checkpoint, and sets the pending
    ///     approvals to the decisions it waits on. Any other ending clears
    ///     them.
    ///
    /// Each decision id is read by [`decision_id_from_event_text`].
    #[must_use]
    pub(crate) fn apply(&mut self, event: &SessionEvent) -> bool {
        if event.session_id != self.session.id()
            || event.run_id != Some(self.run.run_id)
            || (event.seq <= self.run.latest_event.seq && !event.ends_run())
            || self.run.status.is_terminal()
        {
            return false;
        }
        let run = &mut self.run;
        let run_id = run.run_id;
        let payload_changed = match &event.payload {
            SessionEventPayload::Lifecycle(lifecycle) => match lifecycle {
                LifecycleEvent::Accepted { .. } => return false,
                LifecycleEvent::Started { .. } if run.status == RunStatus::Stopping => false,
                LifecycleEvent::Started { .. } => overwrite(&mut run.status, RunStatus::Running),
                LifecycleEvent::StopRequested { .. } => {
                    overwrite(&mut run.status, RunStatus::Stopping)
                }
                LifecycleEvent::Parked {
                    checkpoint,
                    decision_ids,
                    usage,
                } => {
                    let decisions_waited_on = decision_ids
                        .iter()
                        .filter_map(|text| decision_id_from_event_text(run_id, text))
                        .collect();
                    let checkpoint_changed =
                        overwrite(&mut run.checkpoint, Some(checkpoint.clone()));
                    run.set_ending(RunStatus::Parked, event.at, *usage, decisions_waited_on)
                        | checkpoint_changed
                }
                LifecycleEvent::Finished { usage } => {
                    run.set_ending(RunStatus::Finished, event.at, *usage, Vec::new())
                }
                LifecycleEvent::Cancelled { usage, .. } => {
                    run.set_ending(RunStatus::Cancelled, event.at, *usage, Vec::new())
                }
                LifecycleEvent::Failed { usage, .. } => {
                    run.set_ending(RunStatus::Failed, event.at, *usage, Vec::new())
                }
                LifecycleEvent::ObserverAttached { .. }
                | LifecycleEvent::ObserverDetached { .. }
                | LifecycleEvent::ClaimsExhausted
                | LifecycleEvent::LivenessDecided { .. }
                | LifecycleEvent::Unknown => false,
                // A lifecycle event this build does not know only moves the
                // newest event.
                _ => false,
            },
            SessionEventPayload::Agent(agent_event) => match &agent_event.payload {
                AgentEventPayload::ApprovalRequested(requested) => {
                    add_pending_approval(&mut run.pending_approvals, run_id, requested)
                }
                AgentEventPayload::ApprovalCompleted(completed) => {
                    remove_pending_approval(&mut run.pending_approvals, run_id, completed)
                }
                AgentEventPayload::UsageRecorded { usage } => {
                    let highest_usage = TokenUsage {
                        prompt_tokens: run.usage.prompt_tokens.max(usage.prompt_tokens),
                        completion_tokens: run.usage.completion_tokens.max(usage.completion_tokens),
                        total_tokens: run.usage.total_tokens.max(usage.total_tokens),
                    };
                    overwrite(&mut run.usage, highest_usage)
                }
                // Every other agent event only moves the newest event.
                _ => false,
            },
            // A kind of event this build does not know only moves the newest
            // event.
            _ => false,
        };
        overwrite(&mut run.latest_event, SessionEventRef::from(event)) | payload_changed
    }
}

impl RunDetails {
    /// Writes a terminal event's status, time, usage and pending approvals,
    /// as [`RunFacts::apply`] sets them, and returns whether any of
    /// them changed.
    fn set_ending(
        &mut self,
        status: RunStatus,
        ended_at: Timestamp,
        usage: TokenUsage,
        pending_approvals: Vec<DecisionId>,
    ) -> bool {
        overwrite(&mut self.status, status)
            | overwrite(&mut self.ended_at, Some(ended_at))
            | overwrite(&mut self.usage, usage)
            | overwrite(&mut self.pending_approvals, pending_approvals)
    }
}

/// Adds the decision the given request names to the given pending
/// approvals, unless it is there already, and returns whether it added it.
fn add_pending_approval(
    pending_approvals: &mut Vec<DecisionId>,
    run_id: RunId,
    requested: &ApprovalRequested,
) -> bool {
    match decision_id_from_event_text(run_id, &requested.decision_id) {
        Some(decision_id) if !pending_approvals.contains(&decision_id) => {
            pending_approvals.push(decision_id);
            true
        }
        _ => false,
    }
}

/// Removes the decision the given completion names from the given pending
/// approvals, and returns whether it was there.
fn remove_pending_approval(
    pending_approvals: &mut Vec<DecisionId>,
    run_id: RunId,
    completed: &ApprovalCompleted,
) -> bool {
    let pending_before = pending_approvals.len();
    if let Some(decision_id) = decision_id_from_event_text(run_id, &completed.decision_id) {
        pending_approvals.retain(|pending| *pending != decision_id);
    }
    pending_approvals.len() != pending_before
}

/// The decision id in the given text, which an approval event of the given
/// run carries. Returns `None`, and logs a warning, for text that is not a
/// UUID.
pub(crate) fn decision_id_from_event_text(run_id: RunId, text: &str) -> Option<DecisionId> {
    DecisionId::parse(text)
        .inspect_err(|error| {
            tracing::warn!(run_id = %run_id, decision_id = text, %error, "an approval event carries a decision id that is not a UUID; ignoring it");
        })
        .ok()
}

/// Puts the given value in the given place, and returns whether it differs
/// from the value it replaced.
fn overwrite<T: PartialEq>(place: &mut T, value: T) -> bool {
    if *place == value {
        return false;
    }
    *place = value;
    true
}

/// Why a session event cannot start a run's facts.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub(crate) enum InvalidAcceptedEvent {
    /// The event is not an `Accepted`.
    #[error("the event is not an `Accepted`")]
    NotAccepted,
    /// The `Accepted` has no run id.
    #[error("the `Accepted` names no run")]
    NoRun,
    /// The `Accepted` gives a lane number past a conversation's last lane.
    #[error(transparent)]
    LaneOutOfRange(#[from] LaneOutOfRange),
    /// The lane in the `Accepted` has a session id that is not valid.
    #[error("the `Accepted` names a lane whose session id is not valid: {0}")]
    InvalidLaneSession(#[from] InvalidSessionId),
    /// The lane in the `Accepted` has a session id other than the event's.
    #[error(
        "the `Accepted` names lane `{lane_session}`, but the event is on session `{event_session}`"
    )]
    LaneSessionMismatch {
        lane_session: SessionId,
        event_session: SessionId,
    },
    /// The `Accepted` names its own run as the run it continues.
    #[error("the `Accepted` names its own run as the run it continues")]
    SelfContinuation,
}

#[cfg(test)]
mod tests;
