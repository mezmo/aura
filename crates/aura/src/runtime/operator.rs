//! The runtime's operator events: what the runtime tells an operator that
//! no session's journal records, as one stream.
//!
//! A journal that keeps refusing an event the session owes it, and a start
//! refused before its run is admitted, leave nothing on any session's
//! stream. This module sends them to one broadcast of their own, apart from
//! the broadcasts of journaled events, that any number of readers can
//! follow: the stalled journals as a session's ordered writer reports them,
//! and the refused starts as the boundary that answered them reports them.
//! Nothing here reads a store, so the broadcast goes on while the store
//! fails.

use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};

use aura_events::SessionId;
use futures::Stream;
use tokio::sync::broadcast;

use crate::journal::{FIRST_STALLED_ATTEMPT, SessionJournalStalled, StalledJournalHook};

use super::Shared;
use super::start::StartError;

/// Operator events buffered for each reader of
/// [`AgentRuntime::operator_events`](super::AgentRuntime::operator_events).
pub const OPERATOR_EVENTS_CAPACITY: usize = 1024;

/// What the runtime tells an operator.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum OperatorEvent {
    /// The journal store refused an event a session owes its journal, again.
    SessionJournalStalled(SessionJournalStalled),
    /// A start was refused before its run was admitted.
    StartRefused(StartRefused),
}

impl OperatorEvent {
    pub fn event_type(&self) -> OperatorEventType {
        match self {
            Self::SessionJournalStalled(_) => OperatorEventType::SessionJournalStalled,
            Self::StartRefused(_) => OperatorEventType::StartRefused,
        }
    }
}

/// The type of an [`OperatorEvent`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum OperatorEventType {
    SessionJournalStalled,
    StartRefused,
}

impl OperatorEventType {
    pub const ALL: [Self; 2] = [Self::SessionJournalStalled, Self::StartRefused];

    /// The type's name on the wire.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::SessionJournalStalled => "session_journal_stalled",
            Self::StartRefused => "start_refused",
        }
    }

    /// The type the given wire name names, if any.
    pub fn from_name(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|kind| kind.as_str() == name)
    }
}

/// A start refused before its run was admitted.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StartRefused {
    pub ingress: StartIngress,
    /// The runtime session the start named.
    pub session_id: Option<SessionId>,
    /// The agent the start named.
    pub agent: Option<String>,
    pub reason: StartRefusalReason,
    /// The HTTP status the refusal is answered with.
    pub status: u16,
}

/// Where a start came in.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StartIngress {
    /// `POST /aura/runs`.
    RunsApi,
    /// A chat completion on the runtime path.
    ChatCompletions,
    /// `StartRun` on the runtime contract's service.
    RuntimeService,
}

impl StartIngress {
    /// The ingress's name on the wire and in metric labels.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::RunsApi => "runs_api",
            Self::ChatCompletions => "chat_completions",
            Self::RuntimeService => "runtime_service",
        }
    }
}

/// Why a start was refused before its run was admitted.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StartRefusalReason {
    /// The request does not parse, or is not a start the runtime takes.
    InvalidRequest,
    AgentNotFound,
    /// Several agents are loaded, and the start named none.
    AgentRequired,
    /// The session, or every lane of the conversation, has a run going.
    SessionBusy,
    /// The session's claim is held with another token.
    SessionClaimed,
    /// The session's newest run is another agent's.
    AgentMismatch,
    /// The start offers client tools to an agent that takes none.
    ClientToolsNotTaken,
    /// The agent does not connect an MCP server the start names.
    McpServerNotAllowed,
    /// The agent cannot honour the liveness policy the start asks for.
    LivenessPolicyUnsupported,
    ShuttingDown,
    /// The session store refused a write the start needed.
    StoreUnavailable,
    InternalError,
}

impl StartRefusalReason {
    /// The reason's name on the wire and in metric labels.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::InvalidRequest => "invalid_request",
            Self::AgentNotFound => "agent_not_found",
            Self::AgentRequired => "agent_required",
            Self::SessionBusy => "session_busy",
            Self::SessionClaimed => "session_claimed",
            Self::AgentMismatch => "agent_mismatch",
            Self::ClientToolsNotTaken => "client_tools_not_taken",
            Self::McpServerNotAllowed => "mcp_server_not_allowed",
            Self::LivenessPolicyUnsupported => "liveness_policy_unsupported",
            Self::ShuttingDown => "shutting_down",
            Self::StoreUnavailable => "store_unavailable",
            Self::InternalError => "internal_error",
        }
    }
}

impl StartError {
    /// Why the start was refused before its run was admitted, as an
    /// operator event names it, or `None` when the run's `Accepted` was
    /// journaled before the start failed.
    pub fn refusal_before_admission(&self) -> Option<StartRefusalReason> {
        Some(match self {
            Self::QueueOnLane => StartRefusalReason::InvalidRequest,
            Self::AgentRequired => StartRefusalReason::AgentRequired,
            Self::NoSuchAgent(_) => StartRefusalReason::AgentNotFound,
            Self::RunInProgress(_) | Self::ConversationBusy { .. } => {
                StartRefusalReason::SessionBusy
            }
            Self::AlreadyClaimed { .. } => StartRefusalReason::SessionClaimed,
            Self::McpServerNotAllowed(_) => StartRefusalReason::McpServerNotAllowed,
            Self::PolicyUnsupported { .. } => StartRefusalReason::LivenessPolicyUnsupported,
            Self::SessionAgentMismatch { .. } => StartRefusalReason::AgentMismatch,
            Self::ShuttingDown => StartRefusalReason::ShuttingDown,
            Self::Store(_) | Self::BehindRefusedWrite { .. } => {
                StartRefusalReason::StoreUnavailable
            }
            Self::RunEndedBeforeAccepted { .. } => StartRefusalReason::InternalError,
            Self::FailedAfterAccepted { .. } => return None,
        })
    }
}

impl Shared {
    /// Sends the given refused start to the operator events, and counts it.
    pub(super) fn report_start_refused(&self, refused: StartRefused) {
        crate::metrics::record_refused_start(refused.ingress.as_str(), refused.reason.as_str());
        tracing::debug!(
            ingress = refused.ingress.as_str(),
            session_id = ?refused.session_id,
            agent = ?refused.agent,
            reason = refused.reason.as_str(),
            status = refused.status,
            "a start was refused before its run was admitted"
        );
        self.operator_events
            .send(OperatorEvent::StartRefused(refused));
    }
}

/// What a reader of the operator events gets.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum OperatorItem {
    Event(OperatorEvent),
    /// The reader fell behind the broadcast's buffer, and this many events
    /// went by unread.
    ReaderFellBehind {
        missed_events: u64,
    },
}

/// The operator events sent from when the stream was made.
#[must_use = "a stream does nothing unless polled"]
pub struct OperatorEvents(Pin<Box<dyn Stream<Item = OperatorItem> + Send>>);

impl OperatorEvents {
    /// Reads the given receiver until its broadcast closes. A reader that
    /// falls behind is told how many events it missed, and goes on from the
    /// oldest event the broadcast still has.
    fn new(receiver: broadcast::Receiver<OperatorEvent>) -> Self {
        Self(Box::pin(futures::stream::unfold(
            receiver,
            |mut receiver| async move {
                let item = match receiver.recv().await {
                    Ok(event) => OperatorItem::Event(event),
                    Err(broadcast::error::RecvError::Lagged(missed_events)) => {
                        OperatorItem::ReaderFellBehind { missed_events }
                    }
                    Err(broadcast::error::RecvError::Closed) => return None,
                };
                Some((item, receiver))
            },
        )))
    }
}

impl Stream for OperatorEvents {
    type Item = OperatorItem;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        self.0.as_mut().poll_next(cx)
    }
}

/// The runtime's broadcast of operator events.
#[derive(Clone)]
pub(super) struct OperatorBroadcast(broadcast::Sender<OperatorEvent>);

impl OperatorBroadcast {
    pub(super) fn new() -> Self {
        Self(broadcast::Sender::new(OPERATOR_EVENTS_CAPACITY))
    }

    /// The operator events sent from now on.
    pub(super) fn events(&self) -> OperatorEvents {
        OperatorEvents::new(self.0.subscribe())
    }

    /// Sends the given event to every reader, without waiting. Having no
    /// reader is not an error.
    pub(super) fn send(&self, event: OperatorEvent) {
        let _ = self.0.send(event);
    }

    /// The hook a session's ordered writer reports each refused try of a
    /// stalled owed event to (see `OrderedWriter::note_owed_refused`). It
    /// sends every report as [`OperatorEvent::SessionJournalStalled`] and
    /// counts it. The writer logs the first stalled try with the store's
    /// error; the hook logs every tenth try after it, so a journal stalled
    /// for hours logs a line every 50s or so while every try is still sent.
    pub(super) fn stalled_journal_hook(&self) -> StalledJournalHook {
        let broadcast = self.clone();
        Arc::new(move |stalled: &SessionJournalStalled| {
            crate::metrics::record_stalled_journal_signal(stalled.refusal_class.as_str());
            log_every_tenth_stalled_try(stalled);
            broadcast.send(OperatorEvent::SessionJournalStalled(stalled.clone()));
        })
    }
}

/// Logs the given refused try when it is a tenth after the first stalled
/// try of its event.
fn log_every_tenth_stalled_try(stalled: &SessionJournalStalled) {
    let tries_since_first_stalled = stalled.attempt.saturating_sub(FIRST_STALLED_ATTEMPT);
    if tries_since_first_stalled == 0 || !tries_since_first_stalled.is_multiple_of(10) {
        return;
    }
    let SessionJournalStalled {
        session_id,
        run_id,
        event_id,
        event_type,
        attempt,
        refusal_class,
    } = stalled;
    tracing::warn!(%session_id, ?run_id, %event_id, ?event_type, attempt, ?refusal_class, "the session journal is still stalled on an event the store keeps refusing");
}

#[cfg(test)]
mod tests {
    use aura_events::{RunId, SessionEventId};
    use futures::StreamExt;

    use super::*;
    use crate::journal::RefusalClass;

    fn stalled(attempt: u32) -> OperatorEvent {
        OperatorEvent::SessionJournalStalled(SessionJournalStalled {
            session_id: SessionId::new("s1").unwrap(),
            run_id: Some(RunId::mint()),
            event_id: SessionEventId::mint(),
            event_type: Some("finished".to_owned()),
            attempt,
            refusal_class: RefusalClass::Request,
        })
    }

    fn attempt_of(item: Option<OperatorItem>) -> u32 {
        match item {
            Some(OperatorItem::Event(OperatorEvent::SessionJournalStalled(stalled))) => {
                stalled.attempt
            }
            other => panic!("not a stalled journal: {other:?}"),
        }
    }

    /// A reader that falls behind is told how many events it missed, then
    /// reads on from the oldest event the broadcast still has.
    #[tokio::test]
    async fn a_reader_that_falls_behind_is_told_how_many_events_it_missed() {
        let sender = broadcast::Sender::new(2);
        let mut events = OperatorEvents::new(sender.subscribe());
        for attempt in 5..=9 {
            sender.send(stalled(attempt)).unwrap();
        }

        assert_eq!(
            events.next().await,
            Some(OperatorItem::ReaderFellBehind { missed_events: 3 })
        );
        assert_eq!(attempt_of(events.next().await), 8);
        assert_eq!(attempt_of(events.next().await), 9);
    }

    /// The runtime's broadcast holds `OPERATOR_EVENTS_CAPACITY` events for
    /// a reader, and one more puts it behind by one.
    #[tokio::test]
    async fn the_runtimes_broadcast_holds_1024_events_for_a_reader() {
        let broadcast = OperatorBroadcast::new();
        let mut events = broadcast.events();
        for attempt in 0..=1024 {
            broadcast.send(stalled(5 + attempt));
        }

        assert_eq!(
            events.next().await,
            Some(OperatorItem::ReaderFellBehind { missed_events: 1 })
        );
        assert_eq!(attempt_of(events.next().await), 6);
    }

    #[test]
    fn every_type_is_read_back_from_its_name() {
        for kind in OperatorEventType::ALL {
            assert_eq!(OperatorEventType::from_name(kind.as_str()), Some(kind));
        }
        assert_eq!(OperatorEventType::from_name("lifecycle"), None);
    }
}
