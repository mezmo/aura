//! `WatchSessions`: every session's lifecycle events, after a snapshot of
//! every session.

use std::sync::Arc;

use aura::runtime::{BroadcastItem, PageLimit, SessionQuery};
use aura::session_store::SessionStoreError;
use aura_events::run::SessionEvent;
use aura_runtime_proto::aura::runtime::v1 as pb;
use buffa::MessageField;
use connectrpc::ServiceStream;
use futures_util::StreamExt;

use crate::ServiceState;
use crate::client_error::event_for_clients;
use crate::contract_version::ContractVersion;
use crate::follow::stream_closing;
use crate::streams::{heartbeat_after_the_first, shutdown_with_no_run_going};
use crate::summary;
use aura_runtime_proto::event_message::session_event;

/// What woke the watch.
enum Wake {
    /// The next lifecycle item, or the end of them.
    Item(Option<BroadcastItem>),
    /// The server is shutting down with no run going.
    Shutdown,
    /// The heartbeat's period elapsed.
    Heartbeat,
}

/// The session watch. It reads the runtime's lifecycle events from the
/// moment it is called, before it lists anything, so no event between the
/// listing and the first change is lost. It sends:
///
/// - a heartbeat first, then every heartbeat period;
/// - a `sessions` snapshot: every session the run store holds, each with
///   its newest run;
/// - for each lifecycle event, a `change` with the event as clients get it
///   ([`event_for_clients`]), the session read when it is sent, and the
///   run read then when the event has a run id. A session or run the read
///   does not find is left unset;
/// - for a reader that fell behind, a `resync` with how many events it
///   missed, then a new snapshot.
///
/// The watch ends at the first of these:
///
/// - A read of a session or run that fails: `stream_closing` with
///   `store_unavailable` first.
/// - The end of the lifecycle events, or the server shutting down with no
///   run going: `stream_closing` with `server_shutting_down` first.
pub(crate) fn watch_sessions(
    state: Arc<ServiceState>,
    client: ContractVersion,
) -> ServiceStream<pb::WatchSessionsResponse> {
    let mut items = state.runtime.lifecycle_events();
    let shutdown = shutdown_with_no_run_going(&state);
    Box::pin(async_stream::stream! {
        yield Ok(heartbeat());
        let mut heartbeat_timer = heartbeat_after_the_first();
        let mut shutdown = std::pin::pin!(shutdown);
        match sessions_snapshot(&state, client).await {
            Ok(snapshot) => yield Ok(snapshot),
            Err(error) => {
                tracing::warn!(%error, "the session watch could not list the sessions");
                yield Ok(closing(pb::StreamClosingReason::STREAM_CLOSING_REASON_STORE_UNAVAILABLE));
                return;
            }
        }
        loop {
            let wake = tokio::select! {
                biased;
                item = items.next() => Wake::Item(item),
                () = &mut shutdown => Wake::Shutdown,
                _ = heartbeat_timer.tick() => Wake::Heartbeat,
            };
            match wake {
                Wake::Item(Some(BroadcastItem::Event(event))) => {
                    match session_change(&state, client, event).await {
                        Ok(change) => yield Ok(change),
                        Err(error) => {
                            tracing::warn!(%error, "the session watch could not read a session or run");
                            yield Ok(closing(
                                pb::StreamClosingReason::STREAM_CLOSING_REASON_STORE_UNAVAILABLE,
                            ));
                            break;
                        }
                    }
                }
                Wake::Item(Some(BroadcastItem::ReaderFellBehind { missed_events })) => {
                    yield Ok(resync(missed_events));
                    match sessions_snapshot(&state, client).await {
                        Ok(snapshot) => yield Ok(snapshot),
                        Err(error) => {
                            tracing::warn!(%error, "the session watch could not list the sessions again");
                            yield Ok(closing(
                                pb::StreamClosingReason::STREAM_CLOSING_REASON_STORE_UNAVAILABLE,
                            ));
                            break;
                        }
                    }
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
    })
}

/// Every session the run store holds, read page by page, and each one's
/// newest run: its current run, else its last ended one, as a client of the
/// given contract version reads it. A run the read does not find is left
/// out.
async fn sessions_snapshot(
    state: &ServiceState,
    client: ContractVersion,
) -> Result<pb::WatchSessionsResponse, SessionStoreError> {
    let mut sessions = Vec::new();
    let mut after = None;
    loop {
        let page = state
            .runtime
            .sessions(&SessionQuery {
                limit: PageLimit::MAX,
                after,
                ..SessionQuery::default()
            })
            .await?;
        sessions.extend(page.sessions().iter().cloned());
        match page.next() {
            Some(next) => after = Some(next.clone()),
            None => break,
        }
    }
    let mut runs = Vec::new();
    for session in &sessions {
        let Some(newest_run) = session.current_run().or(session.last_ended_run()) else {
            continue;
        };
        if let Some(run) = state.runtime.run(&newest_run).await? {
            runs.push(summary::run(&run, client));
        }
    }
    let snapshot = pb::SessionsSnapshot {
        sessions: sessions.iter().map(summary::session).collect(),
        runs,
        ..Default::default()
    };
    Ok(pb::WatchSessionsResponse {
        item: Some(snapshot.into()),
        ..Default::default()
    })
}

/// The `change` for the given event: the event as clients get it, with its
/// session and its run as the runtime reads them now.
async fn session_change(
    state: &ServiceState,
    client: ContractVersion,
    event: Arc<SessionEvent>,
) -> Result<pb::WatchSessionsResponse, SessionStoreError> {
    let event = event_for_clients(state, event).await;
    let session = state.runtime.session(&event.session_id).await?;
    let run = match event.run_id {
        Some(run) => state.runtime.run(&run).await?,
        None => None,
    };
    let change = pb::SessionChange {
        event: MessageField::some(session_event(&event, client)),
        session: session.as_ref().map(summary::session).into(),
        run: run.as_ref().map(|run| summary::run(run, client)).into(),
        ..Default::default()
    };
    Ok(pb::WatchSessionsResponse {
        item: Some(change.into()),
        ..Default::default()
    })
}

fn heartbeat() -> pb::WatchSessionsResponse {
    pb::WatchSessionsResponse {
        item: Some(pb::Heartbeat::default().into()),
        ..Default::default()
    }
}

fn resync(missed_events: u64) -> pb::WatchSessionsResponse {
    pb::WatchSessionsResponse {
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
fn closing(reason: pb::StreamClosingReason) -> pb::WatchSessionsResponse {
    pb::WatchSessionsResponse {
        item: Some(stream_closing(reason, None).into()),
        ..Default::default()
    }
}
