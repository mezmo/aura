//! `WatchRuns`: every run's events, across sessions, from the moment the
//! watch opens.

use std::sync::Arc;

use aura::runtime::BroadcastItem;
use aura::session_store::SessionStoreError;
use aura_events::SessionId;
use aura_events::event_types::EventTypeFilter;
use aura_events::run::SessionEvent;
use aura_runtime_proto::aura::runtime::v1 as pb;
use aura_runtime_proto::event_message::session_event;
use connectrpc::ServiceStream;
use futures_util::StreamExt;

use crate::ServiceState;
use crate::client_error::event_for_clients;
use crate::contract_version::ContractVersion;
use crate::follow::{event_type_filter, stream_closing};
use crate::refusal::Refusal;
use crate::streams::{heartbeat_after_the_first, shutdown_with_no_run_going};

/// A `WatchRunsRequest` read into the types of event, the agent and the
/// session it asks for.
struct WatchRunsQuery {
    event_types: EventTypeFilter,
    /// The agent whose runs the client asks for, by its `Config::agent_id`.
    agent: Option<String>,
    session: Option<SessionId>,
}

impl WatchRunsQuery {
    /// Reads the request as `GET /aura/runs` reads its stream's query: the
    /// type filter as the follows read it ([`event_type_filter`]), a blank
    /// agent and a session id that does not parse each an invalid request.
    /// A blank agent names no agent, so it is refused rather than matching
    /// no run.
    fn parse(request: &pb::WatchRunsRequest) -> Result<Self, Refusal> {
        let event_types = event_type_filter(&request.include_types, &request.skip_types)?;
        if request
            .agent
            .as_deref()
            .is_some_and(|agent| agent.trim().is_empty())
        {
            return Err(Refusal::invalid_request("`agent` cannot be blank"));
        }
        let session = request
            .session_id
            .as_deref()
            .map(SessionId::new)
            .transpose()
            .map_err(|_| Refusal::invalid_request("`session_id` must be a session id"))?;
        Ok(Self {
            event_types,
            agent: request.agent.clone(),
            session,
        })
    }
}

/// What woke the watch.
enum Wake {
    /// The next item of the broadcast, or the end of them.
    Item(Option<BroadcastItem>),
    /// The server is shutting down with no run going.
    Shutdown,
    /// The heartbeat's period elapsed.
    Heartbeat,
}

/// The run watch, as `GET /aura/runs` streams every run's events. A request
/// that does not parse ([`WatchRunsQuery::parse`]) is refused before the
/// watch reads anything. Otherwise the watch reads the runtime's events of
/// every run from the moment it is called, and sends:
///
/// - a heartbeat first, then every heartbeat period;
/// - for each event the query lets through ([`is_sent`]), the event as
///   clients get it ([`event_for_clients`]), written for the given contract
///   version;
/// - for a reader that fell behind, a `resync` with how many events it
///   missed.
///
/// The watch ends at the first of these:
///
/// - A read of a run, to learn its agent, that fails: `stream_closing` with
///   `store_unavailable` first.
/// - The end of the events, or the server shutting down with no run going:
///   `stream_closing` with `server_shutting_down` first.
pub(crate) fn watch_runs(
    state: Arc<ServiceState>,
    client: ContractVersion,
    request: &pb::WatchRunsRequest,
) -> Result<ServiceStream<pb::WatchRunsResponse>, Refusal> {
    let query = WatchRunsQuery::parse(request)?;
    let mut items = state.runtime.events_of_every_run();
    let shutdown = shutdown_with_no_run_going(&state);
    Ok(Box::pin(async_stream::stream! {
        yield Ok(heartbeat());
        let mut heartbeat_timer = heartbeat_after_the_first();
        let mut shutdown = std::pin::pin!(shutdown);
        loop {
            let wake = tokio::select! {
                biased;
                item = items.next() => Wake::Item(item),
                () = &mut shutdown => Wake::Shutdown,
                _ = heartbeat_timer.tick() => Wake::Heartbeat,
            };
            match wake {
                Wake::Item(Some(BroadcastItem::Event(event))) => {
                    match is_sent(&state, &query, &event).await {
                        Ok(false) => {}
                        Ok(true) => {
                            let event = event_for_clients(&state, event).await;
                            yield Ok(event_message(session_event(&event, client)));
                        }
                        Err(error) => {
                            tracing::warn!(%error, "the run watch could not read a run");
                            yield Ok(closing(
                                pb::StreamClosingReason::STREAM_CLOSING_REASON_STORE_UNAVAILABLE,
                            ));
                            break;
                        }
                    }
                }
                Wake::Item(Some(BroadcastItem::ReaderFellBehind { missed_events })) => {
                    yield Ok(resync(missed_events));
                }
                Wake::Item(None) | Wake::Shutdown => {
                    yield Ok(closing(
                        pb::StreamClosingReason::STREAM_CLOSING_REASON_SERVER_SHUTTING_DOWN,
                    ));
                    break;
                }
                Wake::Heartbeat => yield Ok(heartbeat()),
            }
        }
    }))
}

/// Whether the given query lets the given run's event through: its type
/// passes the query's type filter ([`EventTypeFilter::sends`], which lets a
/// run's ending through whatever the filter), it is on the query's session,
/// and its run is the query's agent's. A run's agent is read from the
/// runtime, which holds it while it runs and for a while after, and else
/// from the run store; a run neither holds is no agent's, so it is held
/// back under an agent filter.
async fn is_sent(
    state: &ServiceState,
    query: &WatchRunsQuery,
    event: &SessionEvent,
) -> Result<bool, SessionStoreError> {
    if !query.event_types.sends(event) {
        return Ok(false);
    }
    if query
        .session
        .as_ref()
        .is_some_and(|session| *session != event.session_id)
    {
        return Ok(false);
    }
    let Some(agent) = &query.agent else {
        return Ok(true);
    };
    let Some(run) = event.run_id else {
        return Ok(false);
    };
    let snapshot = state.runtime.run(&run).await?;
    Ok(snapshot.is_some_and(|snapshot| snapshot.facts().run().agent == *agent))
}

fn event_message(event: pb::SessionEvent) -> pb::WatchRunsResponse {
    pb::WatchRunsResponse {
        item: Some(event.into()),
        ..Default::default()
    }
}

fn heartbeat() -> pb::WatchRunsResponse {
    pb::WatchRunsResponse {
        item: Some(pb::Heartbeat::default().into()),
        ..Default::default()
    }
}

fn resync(missed_events: u64) -> pb::WatchRunsResponse {
    pb::WatchRunsResponse {
        item: Some(
            pb::Resync {
                missed_events,
                ..Default::default()
            }
            .into(),
        ),
        ..Default::default()
    }
}

/// A `stream_closing`. The watch has no position to resume after, so it
/// names none.
fn closing(reason: pb::StreamClosingReason) -> pb::WatchRunsResponse {
    pb::WatchRunsResponse {
        item: Some(stream_closing(reason, None).into()),
        ..Default::default()
    }
}
