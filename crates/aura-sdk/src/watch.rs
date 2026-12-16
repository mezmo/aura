//! Watching every session, every run's events, and what the runtime tells
//! an operator, on one server.

pub(crate) mod connection;
mod runtime;

use std::collections::BTreeMap;
use std::pin::Pin;
use std::task::{Context, Poll, ready};

use aura_runtime_proto::aura::runtime::v1 as pb;
use aura_runtime_proto::aura::runtime::v1::__buffa::oneof::{
    watch_runs_response, watch_sessions_response,
};
use connectrpc::client::{ClientTransport, HttpClient, ServerStream};
use connectrpc::{ConnectError, ErrorCode};
use futures_core::Stream;

use crate::client::{Aura, never_reached_aura};
use crate::error::{RunWatchError, SessionWatchError, TransportError};
use crate::events::{EventTypeFilter, EventTypes, Pending, RunEvent};
use crate::ids::{AgentName, RunId, SessionId};
use crate::labels::Labels;
use crate::run::RunSummary;
use connection::{Connection, MessageRead, StreamOutcome};
pub use runtime::{
    RefusedStart, RefusedStartReason, RuntimeActivity, RuntimeEvent, RuntimeEventFilter,
    RuntimeEventType, RuntimeEventTypes, RuntimeWatch, SessionJournalStalled, StartIngress,
    StoreRefusalClass,
};

/// A session's run that has not ended, as the watch last saw it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RunView {
    /// The run's agent is being prepared.
    Preparing { id: RunId },
    /// The run is going, and may wait on a person to answer an approval.
    Running { id: RunId, waits_on_approval: bool },
    /// The run was asked to stop and has not ended yet.
    Stopping { id: RunId },
}

impl RunView {
    pub fn id(&self) -> &RunId {
        match self {
            Self::Preparing { id } | Self::Running { id, .. } | Self::Stopping { id } => id,
        }
    }
}

/// What a session is doing, as the watch last saw it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SessionActivity {
    /// The session's newest run has ended, and cannot be resumed.
    Ended,
    /// The session's newest run parked, and can be resumed.
    Parked,
    /// The session's newest run has not ended.
    Active(RunView),
}

/// One session, as the watch last saw it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionView {
    id: SessionId,
    agent: AgentName,
    activity: SessionActivity,
    labels: Labels,
}

impl SessionView {
    /// Behaviour rule B17, reading summaries (`BEHAVIOUR.md`): the row of a
    /// session whose id is already read, with no labels yet.
    fn from_proto(id: SessionId, session: pb::Session) -> Result<Self, TransportError> {
        Ok(Self {
            id,
            agent: AgentName::try_from(session.agent)
                .map_err(|_refusal| unexpected("a session's agent is not an agent name"))?,
            activity: session_activity(session.state, session.current_run)?,
            labels: Labels::new(),
        })
    }

    pub fn id(&self) -> &SessionId {
        &self.id
    }

    pub fn agent(&self) -> &AgentName {
        &self.agent
    }

    pub fn activity(&self) -> &SessionActivity {
        &self.activity
    }

    /// The labels of the session's newest run.
    pub fn labels(&self) -> &Labels {
        &self.labels
    }
}

/// Every session on the server, as the watch last saw them.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SessionsView {
    sessions: BTreeMap<SessionId, SessionView>,
}

impl SessionsView {
    /// Behaviour rules B14 and B17 (`BEHAVIOUR.md`): every session a
    /// snapshot holds, each with the labels of its newest run, which the
    /// snapshot holds beside it. Every run the snapshot holds is read as a
    /// run summary is.
    fn from_snapshot(snapshot: pb::SessionsSnapshot) -> Result<Self, TransportError> {
        let mut runs_by_id = snapshot
            .runs
            .into_iter()
            .map(|run| RunSummary::from_proto(run).map(|run| (run.id().as_ref().to_owned(), run)))
            .collect::<Result<BTreeMap<String, RunSummary>, TransportError>>()?;
        let sessions = snapshot
            .sessions
            .into_iter()
            .map(|session| {
                let id = session_id(&session.session_id)?;
                let labels = newest_run(&session)
                    .and_then(|run| runs_by_id.remove(run))
                    .map(|run| run.labels().clone())
                    .ok_or_else(|| {
                        unexpected("the snapshot does not hold a session's newest run")
                    })?;
                let view = SessionView {
                    labels,
                    ..SessionView::from_proto(id, session)?
                };
                Ok((view.id.clone(), view))
            })
            .collect::<Result<_, TransportError>>()?;
        Ok(Self { sessions })
    }

    /// Behaviour rules B14 and B17 (`BEHAVIOUR.md`): the set after one
    /// change.
    ///
    /// A change carries the session's row as AURA reads it after the event,
    /// and the run the event belongs to, read as a run summary is. Both are
    /// read before the change is applied or ignored, so one that does not
    /// hold what the contract says is an unexpected response either way.
    /// The run gives the session its labels only when it is the row's
    /// newest run. Otherwise the session keeps the labels it had, and a
    /// change of an older run of a session the set does not hold leaves the
    /// set as it is: the change carrying the newest run follows it. With no
    /// run, the session keeps the labels it had. With no row, the session
    /// has no run, and the set holds only sessions with one.
    fn apply(&mut self, change: pb::SessionChange) -> Result<ChangeOutcome, TransportError> {
        let run = change
            .run
            .into_option()
            .map(RunSummary::from_proto)
            .transpose()?;
        let Some(session) = change.session.into_option() else {
            let event = change
                .event
                .into_option()
                .ok_or_else(|| unexpected("a session change holds no event"))?;
            self.sessions.remove(&session_id(&event.session_id)?);
            return Ok(ChangeOutcome::Applied);
        };
        let id = session_id(&session.session_id)?;
        let run_is_newest = run
            .as_ref()
            .is_some_and(|run| newest_run(&session) == Some(run.id().as_ref()));
        let mut view = SessionView::from_proto(id, session)?;
        view.labels = match (run, self.sessions.get(&view.id)) {
            (Some(run), _) if run_is_newest => run.labels().clone(),
            (_, Some(known)) => known.labels.clone(),
            (Some(_), None) => return Ok(ChangeOutcome::Ignored),
            (None, None) => {
                return Err(unexpected(
                    "a change of a session the watch does not hold names no run",
                ));
            }
        };
        self.sessions.insert(view.id.clone(), view);
        Ok(ChangeOutcome::Applied)
    }

    pub fn sessions(&self) -> impl Iterator<Item = &SessionView> {
        self.sessions.values()
    }

    pub fn session(&self, id: &SessionId) -> Option<&SessionView> {
        self.sessions.get(id)
    }
}

/// What one change did to the set.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ChangeOutcome {
    /// The set holds what the change says.
    Applied,
    /// The change is of an older run of a session the set does not hold.
    Ignored,
}

/// Behaviour rule B17.3 (`BEHAVIOUR.md`): a session's newest run, its
/// current run if it has one, else its last.
fn newest_run(session: &pb::Session) -> Option<&str> {
    session
        .current_run
        .as_deref()
        .or(session.last_run.as_deref())
}

/// Behaviour rule B17, reading summaries (`BEHAVIOUR.md`): a session's
/// state as its activity. A session that is preparing, running, blocked or
/// stopping names its current run.
fn session_activity(
    state: buffa::EnumValue<pb::SessionState>,
    current_run: Option<String>,
) -> Result<SessionActivity, TransportError> {
    let live_run = || {
        current_run
            .ok_or_else(|| unexpected("a session with a live run names no current run"))
            .and_then(|run| {
                RunId::try_from(run)
                    .map_err(|_refusal| unexpected("a session's current run is not a run id"))
            })
    };
    match state.as_known() {
        Some(pb::SessionState::SESSION_STATE_PREPARING) => {
            Ok(SessionActivity::Active(RunView::Preparing {
                id: live_run()?,
            }))
        }
        Some(pb::SessionState::SESSION_STATE_RUNNING) => {
            Ok(SessionActivity::Active(RunView::Running {
                id: live_run()?,
                waits_on_approval: false,
            }))
        }
        Some(pb::SessionState::SESSION_STATE_BLOCKED) => {
            Ok(SessionActivity::Active(RunView::Running {
                id: live_run()?,
                waits_on_approval: true,
            }))
        }
        Some(pb::SessionState::SESSION_STATE_STOPPING) => {
            Ok(SessionActivity::Active(RunView::Stopping {
                id: live_run()?,
            }))
        }
        Some(pb::SessionState::SESSION_STATE_DONE) => Ok(SessionActivity::Ended),
        Some(pb::SessionState::SESSION_STATE_PARKED) => Ok(SessionActivity::Parked),
        Some(
            pb::SessionState::SESSION_STATE_UNSPECIFIED | pb::SessionState::SESSION_STATE_IDLE,
        )
        | None => Err(unexpected("a session's state is not one AURA sends")),
    }
}

/// Behaviour rule B17, reading summaries (`BEHAVIOUR.md`): a session id
/// AURA sends in the form it gives one. The refusal's words are fixed,
/// since AURA may echo a secret back (B19.5).
fn session_id(text: &str) -> Result<SessionId, TransportError> {
    SessionId::try_from(text)
        .map_err(|_refusal| unexpected("a session id is not in the form AURA gives one"))
}

/// A message from AURA that does not hold what the contract says it holds.
fn unexpected(diagnostic: &'static str) -> TransportError {
    TransportError::unexpected_response(diagnostic)
}

/// Whether the session watch has read the snapshot its stream starts from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StreamSnapshot {
    NotYetRead,
    Read,
}

/// Every session on the server, kept current: each item is the whole set.
pub struct SessionWatch {
    aura: Aura,
    view: SessionsView,
    snapshot: StreamSnapshot,
    connection: Connection<SessionsStream, pb::WatchSessionsResponse>,
}

impl SessionWatch {
    pub(crate) fn new(aura: Aura) -> Self {
        Self {
            aura,
            view: SessionsView::default(),
            snapshot: StreamSnapshot::NotYetRead,
            connection: Connection::new(),
        }
    }

    /// Behaviour rules B10, B11 and B14 (`BEHAVIOUR.md`): one message of the
    /// stream, as the whole set it gives the program, if any.
    ///
    /// A snapshot replaces the set, and a change updates it; each gives the
    /// set, but a change of an older run of a session the set does not
    /// hold gives nothing. A `resync` gives nothing, and the watch waits
    /// for the snapshot AURA sends after it, as it does when its stream
    /// opens. A change while it waits is an unexpected response. A
    /// heartbeat gives nothing, and so does a message of a kind newer than
    /// the client, which reads with no item (B10.3). A message that cannot
    /// be read ends the watch with the error.
    fn read_message(
        &mut self,
        message: pb::WatchSessionsResponse,
    ) -> Option<<Self as Stream>::Item> {
        let read = match message.item {
            None => return None,
            Some(watch_sessions_response::Item::Sessions(snapshot)) => {
                SessionsView::from_snapshot(*snapshot).map(|view| {
                    self.view = view;
                    self.snapshot = StreamSnapshot::Read;
                    ChangeOutcome::Applied
                })
            }
            Some(watch_sessions_response::Item::Change(change)) => match self.snapshot {
                StreamSnapshot::Read => self.view.apply(*change),
                StreamSnapshot::NotYetRead => Err(unexpected(
                    "a session change came before the snapshot of its stream",
                )),
            },
            Some(watch_sessions_response::Item::Resync(_)) => {
                self.snapshot = StreamSnapshot::NotYetRead;
                return None;
            }
            Some(watch_sessions_response::Item::Heartbeat(_)) => return None,
            Some(watch_sessions_response::Item::Closing(_)) => return self.stopped(None),
        };
        match read {
            Ok(ChangeOutcome::Applied) => {
                self.connection.item_given();
                Some(Ok(self.view.clone()))
            }
            Ok(ChangeOutcome::Ignored) => None,
            Err(error) => {
                self.connection.end();
                Some(Err(error.into()))
            }
        }
    }

    /// Behaviour rule B9, reopening a dropped stream (`BEHAVIOUR.md`): after
    /// a stream that stopped, sets the watch to open it again, waiting for
    /// the snapshot the reopened stream starts from, or gives the refusal
    /// that ends it.
    fn stopped(&mut self, failure: Option<ConnectError>) -> Option<<Self as Stream>::Item> {
        match failure.and_then(|error| session_watch_refusal(&error)) {
            Some(refusal) => {
                self.connection.end();
                Some(Err(refusal))
            }
            None => {
                self.snapshot = StreamSnapshot::NotYetRead;
                self.connection.reopen();
                None
            }
        }
    }
}

impl Stream for SessionWatch {
    type Item = Result<SessionsView, SessionWatchError>;

    /// Behaviour rules B9, B10, B11, B14 and B17 (`BEHAVIOUR.md`):
    /// reopening, silence, closing, the watch starting from the full set, and
    /// reading summaries.
    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let this = self.get_mut();
        loop {
            let item = match ready!(this.connection.poll_message(
                cx,
                || open_session_watch(&this.aura),
                next_sessions_message,
            )) {
                StreamOutcome::Message(message) => this.read_message(message),
                StreamOutcome::Stopped(failure) => this.stopped(failure),
                StreamOutcome::Ended => return Poll::Ready(None),
            };
            if let Some(item) = item {
                return Poll::Ready(Some(item));
            }
        }
    }
}

/// Behaviour rule B9.3 (`BEHAVIOUR.md`): the refusal that ends the session
/// watch, or `None` for a failure a later try can get past.
///
/// A refusal is read by its code alone. A call that never reached AURA, and
/// AURA's `UNAVAILABLE`, are tried again. The watch sends no query, so every
/// other code is AURA's own failure. A refusal keeps none of AURA's words
/// (B19.4).
fn session_watch_refusal(error: &ConnectError) -> Option<SessionWatchError> {
    if never_reached_aura(error) || error.code == ErrorCode::Unavailable {
        return None;
    }
    Some(SessionWatchError::Internal {
        code: error.code.as_str(),
    })
}

/// What the run watch read next.
#[derive(Debug, Clone, PartialEq)]
pub enum RunActivity {
    /// One event of some run on the server.
    Event {
        run: RunId,
        session: SessionId,
        event: RunEvent,
    },
    /// Events of any run were skipped here, and how many, as far as AURA
    /// counted them.
    Missed { missed_events: Option<u64> },
}

/// Whether a watch with no position to reopen after has missed events it
/// has not told the program of.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MissedEvents {
    /// AURA has sent nothing on the watch yet.
    NothingSentYet,
    /// The program has been told of every stretch the watch missed.
    AllTold,
    /// A stretch the program has not been told of yet.
    Untold,
}

/// What a watch with no position to reopen after owes the program about
/// the events it may have missed while its stream was stopped, and the item
/// read that waits behind that news.
#[derive(Debug)]
struct MissedStretches<T> {
    missed: MissedEvents,
    /// An item read and not given to the program yet.
    item_after_missed: Option<T>,
}

impl<T> MissedStretches<T> {
    fn new() -> Self {
        Self {
            missed: MissedEvents::NothingSentYet,
            item_after_missed: None,
        }
    }

    /// AURA sent a message on the watch, a heartbeat included.
    fn message_read(&mut self) {
        if self.missed == MissedEvents::NothingSentYet {
            self.missed = MissedEvents::AllTold;
        }
    }

    /// Behaviour rules B9.4 and B40.11 (`BEHAVIOUR.md`): the item to give
    /// the program now, which is the given news of a stretch missed when
    /// one is untold, the read item then waiting its turn.
    fn give(&mut self, item: T, news_of_missed: T) -> T {
        if self.missed == MissedEvents::Untold {
            self.missed = MissedEvents::AllTold;
            self.item_after_missed = Some(item);
            return news_of_missed;
        }
        item
    }

    /// Behaviour rules B9.6 and B40.11 (`BEHAVIOUR.md`): the watch's stream
    /// stopped and is to be opened again. Once AURA has sent anything, a
    /// stop leaves a stretch untold: the watch has no position to reopen
    /// after. A try that fails while it is untold adds nothing to it.
    fn stream_stopped(&mut self) {
        if self.missed == MissedEvents::AllTold {
            self.missed = MissedEvents::Untold;
        }
    }

    /// The item read that waits behind the news of a stretch missed.
    fn take_waiting(&mut self) -> Option<T> {
        self.item_after_missed.take()
    }
}

/// A watch of every run's events, before it opens.
#[derive(Debug, Clone)]
pub struct WatchRuns {
    aura: Aura,
    filter: EventTypeFilter,
}

impl WatchRuns {
    pub(crate) fn new(aura: Aura) -> Self {
        Self {
            aura,
            filter: EventTypeFilter::Every,
        }
    }

    /// Reads only events of these types, in place of any filter set before.
    ///
    /// Behaviour rule B11, a filter by type (`BEHAVIOUR.md`): a run's
    /// ending, resyncs and closings come whatever the filter, and the
    /// events' numbers skip those left out.
    pub fn include(mut self, types: EventTypes) -> Self {
        self.filter = EventTypeFilter::Only(types);
        self
    }

    /// Reads every event but those of these types, in place of any filter
    /// set before.
    ///
    /// Behaviour rule B11, a filter by type (`BEHAVIOUR.md`), as for
    /// [`WatchRuns::include`].
    pub fn skip(mut self, types: EventTypes) -> Self {
        self.filter = EventTypeFilter::AllBut(types);
        self
    }

    pub fn events(self) -> RunWatch {
        RunWatch::new(self.aura, self.filter)
    }
}

/// Every run's events, across sessions, from the moment the watch opens.
pub struct RunWatch {
    aura: Aura,
    filter: EventTypeFilter,
    connection: Connection<RunsStream, pb::WatchRunsResponse>,
    missed: MissedStretches<RunActivity>,
}

impl RunWatch {
    fn new(aura: Aura, filter: EventTypeFilter) -> Self {
        Self {
            aura,
            filter,
            connection: Connection::new(),
            missed: MissedStretches::new(),
        }
    }

    /// Behaviour rules B10, B11 and B12 (`BEHAVIOUR.md`): one message of the
    /// stream, as the item it gives the program, if any.
    ///
    /// An event gives the event, and a `resync` gives `Missed` with AURA's
    /// count. A heartbeat gives nothing, and so does a message of a kind
    /// newer than the client, which reads with no item (B10.3). A message
    /// that cannot be read ends the watch with the error.
    fn read_message(&mut self, message: pb::WatchRunsResponse) -> Option<<Self as Stream>::Item> {
        self.missed.message_read();
        let activity = match message.item {
            None => return None,
            Some(watch_runs_response::Item::Event(event)) => run_activity(*event),
            Some(watch_runs_response::Item::Resync(resync)) => Ok(RunActivity::Missed {
                missed_events: Some(resync.missed_events),
            }),
            Some(watch_runs_response::Item::Heartbeat(_)) => return None,
            Some(watch_runs_response::Item::Closing(_)) => return self.stopped(None),
        };
        match activity {
            Ok(activity) => Some(Ok(self.give(activity))),
            Err(error) => {
                self.connection.end();
                Some(Err(error.into()))
            }
        }
    }

    /// Behaviour rule B9.4 (`BEHAVIOUR.md`): the item to give the program
    /// now, which is `Missed` with no count when a stretch is untold, the
    /// read item then waiting its turn.
    fn give(&mut self, activity: RunActivity) -> RunActivity {
        self.connection.item_given();
        self.missed.give(
            activity,
            RunActivity::Missed {
                missed_events: None,
            },
        )
    }

    /// Behaviour rules B9.3 to B9.6 (`BEHAVIOUR.md`): after a stream that
    /// stopped, sets the watch to open it again, or gives the refusal that
    /// ends it.
    ///
    /// Once AURA has sent anything, a stop leaves a stretch untold: the
    /// watch has no position to reopen after. A try that fails while it is
    /// untold adds nothing to it.
    fn stopped(&mut self, failure: Option<ConnectError>) -> Option<<Self as Stream>::Item> {
        if let Some(refusal) = failure.and_then(|error| run_watch_refusal(&error)) {
            self.connection.end();
            return Some(Err(refusal));
        }
        self.missed.stream_stopped();
        self.connection.reopen();
        None
    }
}

/// Behaviour rule B12, reading an event (`BEHAVIOUR.md`): an event of one
/// run, with the run and the session it belongs to.
fn run_activity(event: pb::SessionEvent) -> Result<RunActivity, TransportError> {
    let run = event
        .run_id
        .as_deref()
        .ok_or_else(|| unexpected("an event on the run watch belongs to no run"))
        .and_then(|run| {
            RunId::try_from(run).map_err(|_refusal| unexpected("an event's run is not a run id"))
        })?;
    let session = session_id(&event.session_id)?;
    Ok(RunActivity::Event {
        run,
        session,
        event: RunEvent::from_session_event(event)?,
    })
}

impl Stream for RunWatch {
    type Item = Result<RunActivity, RunWatchError>;

    /// Behaviour rules B9, B10, B11 and B12 (`BEHAVIOUR.md`): reopening,
    /// silence, closing and falling behind, and reading an event.
    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let this = self.get_mut();
        if let Some(item) = this.missed.take_waiting() {
            return Poll::Ready(Some(Ok(item)));
        }
        loop {
            let item = match ready!(this.connection.poll_message(
                cx,
                || open_run_watch(&this.aura, &this.filter),
                next_runs_message,
            )) {
                StreamOutcome::Message(message) => this.read_message(message),
                StreamOutcome::Stopped(failure) => this.stopped(failure),
                StreamOutcome::Ended => return Poll::Ready(None),
            };
            if let Some(item) = item {
                return Poll::Ready(Some(item));
            }
        }
    }
}

/// Behaviour rule B9.3 (`BEHAVIOUR.md`): the refusal that ends the run
/// watch, or `None` for a failure a later try can get past.
///
/// A refusal is read by its code alone. A call that never reached AURA, and
/// AURA's `UNAVAILABLE`, are tried again. `INVALID_ARGUMENT` refuses the
/// watch's query, and every other code is AURA's own failure. A refusal
/// keeps none of AURA's words (B19.4).
fn run_watch_refusal(error: &ConnectError) -> Option<RunWatchError> {
    if never_reached_aura(error) {
        return None;
    }
    match error.code {
        ErrorCode::Unavailable => None,
        ErrorCode::InvalidArgument => Some(RunWatchError::Refused),
        code => Some(RunWatchError::Internal {
            code: code.as_str(),
        }),
    }
}

/// An open stream of the session watch, as the transport reads it.
type SessionsStream = ServerStream<
    <HttpClient as ClientTransport>::ResponseBody,
    pb::__buffa::view::WatchSessionsResponseView<'static>,
>;

/// An open stream of the run watch, as the transport reads it.
type RunsStream = ServerStream<
    <HttpClient as ClientTransport>::ResponseBody,
    pb::__buffa::view::WatchRunsResponseView<'static>,
>;

fn open_session_watch(aura: &Aura) -> Pending<Result<SessionsStream, ConnectError>> {
    let aura = aura.clone();
    Box::pin(async move {
        aura.rpc()
            .watch_sessions(pb::WatchSessionsRequest::default())
            .await
    })
}

/// Behaviour rule B11.5, a filter by type (`BEHAVIOUR.md`): opens the run
/// watch with its filter, the same on every open, a reopen included.
fn open_run_watch(
    aura: &Aura,
    filter: &EventTypeFilter,
) -> Pending<Result<RunsStream, ConnectError>> {
    let request = pb::WatchRunsRequest {
        include_types: filter.include_types(),
        skip_types: filter.skip_types(),
        ..Default::default()
    };
    let aura = aura.clone();
    Box::pin(async move { aura.rpc().watch_runs(request).await })
}

/// Reads the next message of an open session watch.
fn next_sessions_message(
    mut stream: SessionsStream,
) -> Pending<MessageRead<SessionsStream, pb::WatchSessionsResponse>> {
    Box::pin(async move {
        let message = stream
            .message::<pb::WatchSessionsResponse>()
            .await
            .map(|read| read.map(|message| message.to_owned_message()));
        MessageRead { stream, message }
    })
}

/// Reads the next message of an open run watch.
fn next_runs_message(
    mut stream: RunsStream,
) -> Pending<MessageRead<RunsStream, pb::WatchRunsResponse>> {
    Box::pin(async move {
        let message = stream
            .message::<pb::WatchRunsResponse>()
            .await
            .map(|read| read.map(|message| message.to_owned_message()));
        MessageRead { stream, message }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A transport failure the client library raises itself, such as its own
    /// timeout, carries its cause as a source whatever its code.
    fn raised_by_the_transport(code: ErrorCode) -> ConnectError {
        ConnectError::new(code, "the request timed out")
            .with_source(std::io::Error::from(std::io::ErrorKind::TimedOut))
    }

    #[test]
    fn a_watch_that_never_reached_aura_is_tried_again_whatever_its_code() {
        for code in [
            ErrorCode::DeadlineExceeded,
            ErrorCode::Internal,
            ErrorCode::InvalidArgument,
        ] {
            let error = raised_by_the_transport(code);
            assert!(
                session_watch_refusal(&error).is_none(),
                "{code:?} raised by the transport, on the session watch"
            );
            assert!(
                run_watch_refusal(&error).is_none(),
                "{code:?} raised by the transport, on the run watch"
            );
        }
        let refused = ConnectError::new(ErrorCode::InvalidArgument, "refused");
        assert!(matches!(
            session_watch_refusal(&refused),
            Some(SessionWatchError::Internal {
                code: "invalid_argument"
            })
        ));
        assert!(matches!(
            run_watch_refusal(&refused),
            Some(RunWatchError::Refused)
        ));
    }
}
