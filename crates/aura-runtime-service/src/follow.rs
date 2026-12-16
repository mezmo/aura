//! `FollowRun`: a run's events, from after the last one the client saw to
//! the run's ending. The body it sends is the one `FollowSession` sends
//! too, as the HTTP events routes share theirs.

use std::collections::BTreeSet;
use std::sync::Arc;

use aura::journal::JournalItem;
use aura::runtime::RunSnapshot;
use aura::session_store::JournalEntry;
use aura_events::event_types::{EventType, EventTypeFilter, InvalidEventTypes};
use aura_events::run::SessionEventRef;
use aura_events::{RunId, SequenceNumber, SessionEventId, SessionId};
use aura_runtime_proto::aura::runtime::v1 as pb;
use connectrpc::ServiceStream;
use futures_util::{FutureExt, Stream, StreamExt};
use pb::__buffa::oneof::{follow_run_response, follow_session_response};

use crate::ServiceState;
use crate::client_error::event_for_clients;
use crate::contract_version::ContractVersion;
use crate::refusal::{Refusal, no_run, store_fault};
use crate::streams::{heartbeat_after_the_first, shutdown_with_no_run_going};
use crate::summary::event_ref;
use aura_runtime_proto::event_message::{session_event, undecodable_entry};

/// A `FollowRunRequest` read into the run, the last event the client saw,
/// and the types of event it asks to be sent.
struct FollowRequest {
    run: RunId,
    after: Option<SessionEventRef>,
    event_types: EventTypeFilter,
}

impl FollowRequest {
    /// Reads the request. A run id, an event or an event type filter that
    /// does not parse is an invalid request.
    fn parse(request: &pb::FollowRunRequest) -> Result<Self, Refusal> {
        let run = request
            .run_id
            .parse()
            .map_err(|_| Refusal::invalid_request("`run_id` must be a run id"))?;
        let after = request.after.as_option().map(event_from_ref).transpose()?;
        let event_types = event_type_filter(&request.include_types, &request.skip_types)?;
        Ok(Self {
            run,
            after,
            event_types,
        })
    }
}

/// The filter that a request's `include_types` and `skip_types` give, as
/// [`EventTypeFilter::from_types_pair`] reads the HTTP routes' `types` and
/// `skip_types`: one list or neither. Both lists, and a name that is not an
/// [`EventType`], are an invalid request in the routes' words. An empty
/// list is a list not given.
pub(crate) fn event_type_filter(
    include_types: &[String],
    skip_types: &[String],
) -> Result<EventTypeFilter, Refusal> {
    match (include_types.is_empty(), skip_types.is_empty()) {
        (true, true) => Ok(EventTypeFilter::Every),
        (false, true) => Ok(EventTypeFilter::Only(event_types_named(
            "include_types",
            include_types,
        )?)),
        (true, false) => Ok(EventTypeFilter::AllBut(event_types_named(
            "skip_types",
            skip_types,
        )?)),
        (false, false) => Err(Refusal::invalid_request(
            "`include_types` and `skip_types` cannot be given together: give one or neither",
        )),
    }
}

/// The event types the given field of a request names, each name read
/// whole.
fn event_types_named(
    field: &'static str,
    names: &[String],
) -> Result<BTreeSet<EventType>, Refusal> {
    names
        .iter()
        .map(|name| {
            EventType::known(name).ok_or_else(|| {
                let unknown = InvalidEventTypes::Unknown {
                    parameter: field,
                    name: name.clone(),
                };
                Refusal::invalid_request(unknown.to_string())
            })
        })
        .collect()
}

/// An event a client names by its id and number.
pub(crate) fn event_from_ref(event: &pb::EventRef) -> Result<SessionEventRef, Refusal> {
    let id: SessionEventId = event
        .id
        .parse()
        .map_err(|_| Refusal::invalid_request("`after.id` must be an event id"))?;
    let seq = SequenceNumber::try_from(event.seq)
        .map_err(|_| Refusal::invalid_request("`after.seq` must be 1 or more"))?;
    Ok(SessionEventRef { id, seq })
}

/// The last event a reader saw on a session's stream, and whether the
/// session's journal has it.
pub(crate) enum LastSeenEvent {
    /// The reader has seen no event.
    Nothing,
    /// The journal has the event, at the reader's id and number.
    Found(SessionEventRef, JournalEntry),
    /// The journal does not have the event.
    NotFound,
}

impl LastSeenEvent {
    pub(crate) fn number(&self) -> Option<SequenceNumber> {
        self.event_ref().map(|event| event.seq)
    }

    pub(crate) fn event_ref(&self) -> Option<SessionEventRef> {
        match self {
            Self::Found(event, _) => Some(*event),
            Self::Nothing | Self::NotFound => None,
        }
    }

    /// Whether the event is the given run's terminal event. An entry this
    /// binary cannot decode is not.
    fn ends_run(&self, run: RunId) -> bool {
        matches!(
            self,
            Self::Found(_, JournalEntry::Event(event)) if event.run_id == Some(run) && event.ends_run()
        )
    }
}

/// The run's events, as `GET /aura/runs/{id}/events` reads them. Refused
/// before the stream opens, in this order:
///
/// - any claim token, refused in `lib.rs` before the request is read
///   ([`no_claim_token_sent`](crate::claim::no_claim_token_sent));
/// - a run id, an event or an event type filter that does not parse
///   ([`event_type_filter`]): an invalid request;
/// - a run neither the runtime nor the run store holds: not found;
/// - a store that fails a read: [`store_fault`].
///
/// Every stream sends a heartbeat first. Then:
///
/// - When the client's last event is the run's ending, nothing more.
/// - When the journal has lost the run's last event, one gap and nothing
///   more: the run's events are gone, and a journal reopened since may
///   number the session from the start.
/// - When the client has read the whole run, nothing more if the run's
///   facts hold its ending. Otherwise its ending was given up, and nothing
///   will end the run on the stream, so one `stream_closing` with
///   `store_unavailable` that names the client's last event.
/// - Otherwise the run's events after the client's last one, as
///   [`events_body`] sends them on the run route, opening with a gap when
///   the journal does not have the client's last event.
pub(crate) async fn follow_run(
    state: &Arc<ServiceState>,
    client: ContractVersion,
    request: pb::FollowRunRequest,
) -> Result<ServiceStream<pb::FollowRunResponse>, Refusal> {
    let FollowRequest {
        run,
        after,
        event_types,
    } = FollowRequest::parse(&request)?;
    // The client's last event is looked up before the snapshot the events
    // are read from. A session's appends are serialized, and each is
    // applied to the run's facts before the next, so a snapshot read after
    // the lookup already shows any ending before the client's last event.
    let session = run_snapshot(state, run).await?.facts().session_id();
    let last_seen = last_seen_event(state, &session, after).await?;
    if last_seen.ends_run(run) {
        return Ok(fixed_stream(Vec::new()));
    }
    let snapshot = run_snapshot(state, run).await?;
    // The lost check comes before the client's number is compared with the
    // run's, so both numbers come from the same numbering of the session.
    // The run's last event counts as kept when its entry is one this binary
    // cannot decode, since the body sends that entry as it is.
    if let Some(to) = snapshot.last_event_to_read() {
        match state.runtime.entry_in_journal_store(&session, to).await {
            Ok(Some(_)) => {}
            Ok(None) => return Ok(fixed_stream(vec![gap(last_seen.event_ref())])),
            Err(error) => return Err(store_fault(&error)),
        }
    }
    let Some(range) = snapshot.events_after(last_seen.number()) else {
        return Ok(fixed_stream(read_through(&snapshot, &last_seen)));
    };
    let items = state.runtime.run_events(&snapshot, range);
    let route = EventsRoute::Run(RunRoute {
        run,
        last_number: range.to.map(|event| event.seq),
        ending_on_record: snapshot.facts().run().status.is_terminal(),
    });
    Ok(events_body(
        Arc::clone(state),
        client,
        items,
        session,
        route,
        event_types,
        last_seen,
    ))
}

/// What a client that has read the whole run the given snapshot shows, up
/// to the given last event, is sent after the heartbeat: nothing when the
/// run's facts hold its ending, and otherwise one `stream_closing` with
/// `store_unavailable` naming the client's last event.
fn read_through(snapshot: &RunSnapshot, last_seen: &LastSeenEvent) -> Vec<StreamMessage> {
    if snapshot.facts().run().status.is_terminal() {
        return Vec::new();
    }
    vec![closing(
        pb::StreamClosingReason::STREAM_CLOSING_REASON_STORE_UNAVAILABLE,
        last_seen.event_ref(),
    )]
}

async fn run_snapshot(state: &ServiceState, run: RunId) -> Result<RunSnapshot, Refusal> {
    match state.runtime.run(&run).await {
        Ok(Some(snapshot)) => Ok(snapshot),
        Ok(None) => Err(no_run(run)),
        Err(error) => Err(store_fault(&error)),
    }
}

/// Looks up the last event the client saw in the session's journal:
/// `Nothing` when the client gave no event, `Found` when the journal has an
/// entry at its number with its id, and `NotFound` otherwise. A store fault
/// is [`store_fault`]'s refusal.
pub(crate) async fn last_seen_event(
    state: &ServiceState,
    session: &SessionId,
    after: Option<SessionEventRef>,
) -> Result<LastSeenEvent, Refusal> {
    let Some(after) = after else {
        return Ok(LastSeenEvent::Nothing);
    };
    match state.runtime.entry_in_journal_store(session, after).await {
        Ok(Some(entry)) => Ok(LastSeenEvent::Found(after, entry)),
        Ok(None) => Ok(LastSeenEvent::NotFound),
        Err(error) => Err(store_fault(&error)),
    }
}

/// The stream a body sends.
#[derive(Clone, Debug)]
pub(crate) enum EventsRoute {
    /// `FollowSession`: a session's stream.
    Session,
    /// `FollowRun`: one run's events.
    Run(RunRoute),
}

/// The run a body reads, and where it ends.
#[derive(Clone, Debug)]
pub(crate) struct RunRoute {
    run: RunId,
    /// The number of the last event to send.
    last_number: Option<SequenceNumber>,
    /// Whether the run's facts hold its ending.
    ending_on_record: bool,
}

/// One message of a session's stream, as both follows send it.
pub(crate) enum StreamMessage {
    Event(pb::SessionEvent),
    Gap(pb::Gap),
    Closing(pb::StreamClosing),
    Heartbeat,
}

impl From<StreamMessage> for pb::FollowRunResponse {
    fn from(message: StreamMessage) -> Self {
        let item = match message {
            StreamMessage::Event(event) => follow_run_response::Item::from(event),
            StreamMessage::Gap(gap) => gap.into(),
            StreamMessage::Closing(closing) => closing.into(),
            StreamMessage::Heartbeat => pb::Heartbeat::default().into(),
        };
        Self {
            item: Some(item),
            ..Default::default()
        }
    }
}

impl From<StreamMessage> for pb::FollowSessionResponse {
    fn from(message: StreamMessage) -> Self {
        let item = match message {
            StreamMessage::Event(event) => follow_session_response::Item::from(event),
            StreamMessage::Gap(gap) => gap.into(),
            StreamMessage::Closing(closing) => closing.into(),
            StreamMessage::Heartbeat => pb::Heartbeat::default().into(),
        };
        Self {
            item: Some(item),
            ..Default::default()
        }
    }
}

/// What woke the body.
enum Wake {
    /// The read's next item, or its end.
    Item(Option<JournalItem>),
    /// The server is shutting down with no run going.
    Shutdown,
    /// The heartbeat's period elapsed.
    Heartbeat,
}

/// A stream that sends a heartbeat, then the given messages, then ends.
fn fixed_stream<M: From<StreamMessage>>(messages: Vec<StreamMessage>) -> ServiceStream<M> {
    let messages = std::iter::once(heartbeat())
        .chain(messages)
        .map(|message| Ok(M::from(message)));
    Box::pin(futures_util::stream::iter(messages))
}

/// The body of a session's events, as the HTTP events routes' SSE body
/// sends them, read from the given items of the given session's stream: a
/// heartbeat first and then every heartbeat period, and each of the items.
/// When the journal does not have the client's last event, the items open
/// with one gap ([`opened_with_gap`]). A recorded event the given filter
/// sends ([`EventTypeFilter::sends`]) goes out as [`event_for_clients`]
/// gives it, and one it holds back is not sent. A gap and an entry this
/// binary cannot decode are sent whatever the filter, the entry as
/// [`undecodable_entry`] gives it. An item the filter holds back still
/// counts toward each end below, as if it had been sent.
///
/// The body ends at the first of these:
///
/// - On the run route, the run's terminal event, or an item that reaches
///   the last number. The item is sent first. When the item is not the
///   run's ending and the run's facts hold no ending, `stream_closing` with
///   `store_unavailable` follows, unless a gap reached the last number.
/// - On the run route, an event of another run at or past the last number,
///   which is not sent: the store forgot the session and a later run
///   numbered it again, so one gap is sent first. Other events of another
///   run are skipped.
/// - On the run route, the end of the items before the run's ending,
///   unless a gap came last. `stream_closing` is sent first:
///   `server_shutting_down` when the server is shutting down, and
///   `store_unavailable` otherwise.
/// - On the session route, the end of the items, which comes only when the
///   runtime lets go of the session at shutdown: `stream_closing` with
///   `server_shutting_down` first.
/// - A store that could not be read: `stream_closing` with
///   `store_unavailable` first.
/// - The server shutting down with no run going. Every item ready at the
///   same time is sent first, then `stream_closing` with
///   `server_shutting_down`.
///
/// A gap and a `stream_closing` name the last event the body sent, an
/// entry this binary cannot decode included when its id reads, or else the
/// event the stream opened after. The client reads an undecodable entry
/// as an event at its id and number, so it is the client's last event too.
/// An event the filter held back is not, so a client that resumes after
/// the last event it was sent reads again only events the filter holds
/// back, and no gap.
///
/// On the session route the items are an observer's subscription, and
/// dropping the body drops them, which detaches the observer.
pub(crate) fn events_body<M: From<StreamMessage> + Send + 'static>(
    state: Arc<ServiceState>,
    client: ContractVersion,
    items: impl Stream<Item = JournalItem> + Send + 'static,
    session: SessionId,
    route: EventsRoute,
    event_types: EventTypeFilter,
    last_seen: LastSeenEvent,
) -> ServiceStream<M> {
    let shutdown = shutdown_with_no_run_going(&state);
    let opened_after = last_seen.event_ref();
    let items = match last_seen {
        LastSeenEvent::NotFound => opened_with_gap(items).boxed(),
        LastSeenEvent::Nothing | LastSeenEvent::Found(..) => items.boxed(),
    };
    let messages = async_stream::stream! {
        yield heartbeat();
        let mut heartbeat_timer = heartbeat_after_the_first();
        let mut items = items;
        let mut shutdown = std::pin::pin!(shutdown);
        let mut last_sent_event = opened_after;
        let mut gap_came_last = false;
        loop {
            // Items are checked first, so an item that is ready goes out
            // before a shutdown or a heartbeat that is ready at the same time.
            let wake = tokio::select! {
                biased;
                item = items.next() => Wake::Item(item),
                () = &mut shutdown => Wake::Shutdown,
                _ = heartbeat_timer.tick() => Wake::Heartbeat,
            };
            match wake {
                Wake::Shutdown => {
                    yield closing(
                        pb::StreamClosingReason::STREAM_CLOSING_REASON_SERVER_SHUTTING_DOWN,
                        last_sent_event,
                    );
                    break;
                }
                Wake::Item(None) => {
                    // A drain lets go of the session's journal while the
                    // server shuts down, which also ends a run's items.
                    let reason = match &route {
                        EventsRoute::Session => {
                            Some(pb::StreamClosingReason::STREAM_CLOSING_REASON_SERVER_SHUTTING_DOWN)
                        }
                        EventsRoute::Run(_) if gap_came_last => None,
                        EventsRoute::Run(_) if shutdown.as_mut().now_or_never().is_some() => {
                            Some(pb::StreamClosingReason::STREAM_CLOSING_REASON_SERVER_SHUTTING_DOWN)
                        }
                        EventsRoute::Run(_) => {
                            Some(pb::StreamClosingReason::STREAM_CLOSING_REASON_STORE_UNAVAILABLE)
                        }
                    };
                    if let Some(reason) = reason {
                        yield closing(reason, last_sent_event);
                    }
                    break;
                }
                Wake::Item(Some(JournalItem::StoreUnreadable { .. })) => {
                    yield closing(
                        pb::StreamClosingReason::STREAM_CLOSING_REASON_STORE_UNAVAILABLE,
                        last_sent_event,
                    );
                    break;
                }
                Wake::Item(Some(item)) if is_event_of_another_run(&item, &route) => {
                    // Runs queued on the session write their events among
                    // this run's, and a queued run waits among the events
                    // of the runs ahead of it, so another run's event is
                    // skipped. The run's last event is its own, so another
                    // run's event at or past that number means the store
                    // numbered the session again.
                    let numbered_again = match &route {
                        EventsRoute::Run(run_route) => run_route
                            .last_number
                            .zip(item.seq())
                            .is_some_and(|(last_number, seq)| seq >= last_number),
                        EventsRoute::Session => false,
                    };
                    if !numbered_again {
                        continue;
                    }
                    yield gap(last_sent_event);
                    break;
                }
                Wake::Item(Some(item)) => {
                    let last = ends_body(&item, &route);
                    let ends_run = ends_route_run(&item, &route);
                    gap_came_last = matches!(item, JournalItem::Gap { .. });
                    match item {
                        JournalItem::Recorded(event) if !event_types.sends(&event) => {}
                        JournalItem::Recorded(event) => {
                            let event = event_for_clients(&state, event).await;
                            yield StreamMessage::Event(session_event(&event, client));
                            last_sent_event = Some(SessionEventRef::from(&*event));
                        }
                        JournalItem::Gap { .. } => yield gap(last_sent_event),
                        JournalItem::Unknown { seq, raw } => {
                            yield StreamMessage::Event(undecodable_entry(&session, seq, &raw));
                            let entry = JournalEntry::Undecodable { seq, raw };
                            if let Some(id) = entry.event_id() {
                                last_sent_event = Some(SessionEventRef { id, seq });
                            }
                        }
                        JournalItem::StoreUnreadable { .. } => {}
                    }
                    if last {
                        let ending_on_record = match &route {
                            EventsRoute::Run(run_route) => run_route.ending_on_record,
                            EventsRoute::Session => true,
                        };
                        if !ending_on_record && !gap_came_last && !ends_run {
                            yield closing(
                                pb::StreamClosingReason::STREAM_CLOSING_REASON_STORE_UNAVAILABLE,
                                last_sent_event,
                            );
                        }
                        break;
                    }
                }
                Wake::Heartbeat => yield heartbeat(),
            }
        }
    };
    Box::pin(messages.map(|message| Ok(M::from(message))))
}

/// The given items with one gap put in front of them, resuming at the
/// number of the first item. When that item is already a gap, no second gap
/// is added. A store that could not be read, as the first item, is passed
/// on alone, and ends the items.
fn opened_with_gap(
    items: impl Stream<Item = JournalItem> + Send + 'static,
) -> impl Stream<Item = JournalItem> + Send + 'static {
    async_stream::stream! {
        let mut items = Box::pin(items);
        let Some(first_item) = items.next().await else {
            return;
        };
        let Some(first_number) = first_item.seq() else {
            yield first_item;
            return;
        };
        if !matches!(first_item, JournalItem::Gap { .. }) {
            yield JournalItem::Gap { resumed_at: first_number };
        }
        yield first_item;
        while let Some(item) = items.next().await {
            yield item;
        }
    }
}

/// Whether the given item is the last one a body on the given route sends.
/// On the session route no item is. On the run route it is the run's
/// terminal event, or an item that reaches the last number. A gap that
/// resumes at the last number does not reach it, because the item at that
/// number comes next.
fn ends_body(item: &JournalItem, route: &EventsRoute) -> bool {
    let EventsRoute::Run(run_route) = route else {
        return false;
    };
    let reaches_last_number = run_route.last_number.is_some_and(|last_number| match item {
        JournalItem::Recorded(event) => event.seq >= last_number,
        JournalItem::Unknown { seq, .. } => *seq >= last_number,
        JournalItem::Gap { resumed_at } => *resumed_at > last_number,
        JournalItem::StoreUnreadable { .. } => false,
    });
    ends_route_run(item, route) || reaches_last_number
}

/// Whether the given item is the terminal event of the run a body on the
/// given route reads. On the session route no item is.
fn ends_route_run(item: &JournalItem, route: &EventsRoute) -> bool {
    let EventsRoute::Run(run_route) = route else {
        return false;
    };
    match item {
        JournalItem::Recorded(event) => event.run_id == Some(run_route.run) && event.ends_run(),
        JournalItem::Gap { .. }
        | JournalItem::Unknown { .. }
        | JournalItem::StoreUnreadable { .. } => false,
    }
}

/// Whether the given item is an event of a run other than the one a body on
/// the given route reads. On the session route no item is.
fn is_event_of_another_run(item: &JournalItem, route: &EventsRoute) -> bool {
    let EventsRoute::Run(run_route) = route else {
        return false;
    };
    match item {
        JournalItem::Recorded(event) => event.run_id.is_some_and(|id| id != run_route.run),
        JournalItem::Gap { .. }
        | JournalItem::Unknown { .. }
        | JournalItem::StoreUnreadable { .. } => false,
    }
}

fn heartbeat() -> StreamMessage {
    StreamMessage::Heartbeat
}

/// A gap after the given event: the events after it, up to the next item,
/// are gone.
fn gap(after: Option<SessionEventRef>) -> StreamMessage {
    StreamMessage::Gap(pb::Gap {
        after: after.map(event_ref).into(),
        ..Default::default()
    })
}

fn closing(
    reason: pb::StreamClosingReason,
    resume_after: Option<SessionEventRef>,
) -> StreamMessage {
    StreamMessage::Closing(stream_closing(reason, resume_after))
}

pub(crate) fn stream_closing(
    reason: pb::StreamClosingReason,
    resume_after: Option<SessionEventRef>,
) -> pb::StreamClosing {
    pb::StreamClosing {
        reason: reason.into(),
        resume_after: resume_after.map(event_ref).into(),
        ..Default::default()
    }
}
