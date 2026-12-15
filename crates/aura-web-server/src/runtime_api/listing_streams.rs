//! The SSE bodies of `GET /aura/sessions` and `GET /aura/runs` when the
//! client asks for a stream: every session, then every session's lifecycle
//! events, each with its session and its run; and every run's events.

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use aura::runtime::{BroadcastEvents, BroadcastItem, PageLimit, SessionPage, SessionQuery};
use aura::session_store::SessionStoreError;
use aura_events::events_stream::{Resync, StreamClosingReason, message_names};
use aura_events::run::SessionEvent;
use axum::http::{HeaderMap, header};
use bytes::Bytes;
use futures_util::StreamExt;
use futures_util::stream::BoxStream;

use super::events::{event_for_clients, event_message, message, stream_closing_message};
use super::wire::{EveryRunEventsQuery, LifecycleMessage, SessionsMessage};
use crate::streaming::{HEARTBEAT_FRAME, tick};
use crate::types::AppState;

/// The media type of an SSE stream.
const EVENT_STREAM: &str = "text/event-stream";

/// Whether the request's `Accept` header lists an SSE stream with a
/// quality value above 0. `q=0` means the client does not want the type, so
/// a stream listed that way is not asked for. A quality value that does not
/// parse as a number is left out, as if the stream were listed without one.
pub(super) fn accepts_event_stream(headers: &HeaderMap) -> bool {
    headers
        .get_all(header::ACCEPT)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(','))
        .any(|media_range| {
            let mut parts = media_range.split(';');
            let media_type = parts.next().unwrap_or_default().trim();
            media_type.eq_ignore_ascii_case(EVENT_STREAM) && quality_of(parts) > 0.0
        })
}

/// The quality value among the given parameters of a media range: the
/// number of its `q` parameter, or 1 when it has none that parses.
fn quality_of<'a>(parameters: impl Iterator<Item = &'a str>) -> f32 {
    parameters
        .filter_map(|parameter| parameter.split_once('='))
        .find(|(name, _)| name.trim().eq_ignore_ascii_case("q"))
        .and_then(|(_, value)| value.trim().parse::<f32>().ok())
        .unwrap_or(1.0)
}

/// What woke the body.
enum Wake {
    /// The next item of the broadcast, or the end of them.
    Item(Option<BroadcastItem>),
    /// The server is shutting down.
    Shutdown,
    /// The heartbeat's period elapsed.
    Heartbeat,
}

/// The SSE body of the lifecycle stream: [`broadcast_body`] that opens with
/// the [`sessions_message`], sends it again after each `resync`, and makes
/// each event's [`lifecycle_message`]. The given items hold every event
/// from when they were joined, which is before the body lists the sessions,
/// so no event between the listing and the first `lifecycle` message is
/// lost.
pub(super) fn lifecycle_body(
    state: Arc<AppState>,
    items: BroadcastEvents,
    shutdown: impl Future<Output = ()> + Send + 'static,
    heartbeat: Option<Duration>,
) -> BoxStream<'static, Result<Bytes, std::io::Error>> {
    let state_for_listing = Arc::clone(&state);
    broadcast_body(
        items,
        move || {
            let state = Arc::clone(&state_for_listing);
            async move { sessions_message(&state).await.map(Some) }
        },
        move |event| {
            let state = Arc::clone(&state);
            async move { lifecycle_message(&state, event).await }
        },
        shutdown,
        heartbeat,
    )
}

/// The SSE body of the stream of every run's events: [`broadcast_body`]
/// with no listing, and each event's [`every_run_message`] under the given
/// query.
pub(super) fn every_run_body(
    state: Arc<AppState>,
    query: EveryRunEventsQuery,
    items: BroadcastEvents,
    shutdown: impl Future<Output = ()> + Send + 'static,
    heartbeat: Option<Duration>,
) -> BoxStream<'static, Result<Bytes, std::io::Error>> {
    let query = Arc::new(query);
    broadcast_body(
        items,
        || std::future::ready(Ok(None)),
        move |event| {
            let state = Arc::clone(&state);
            let query = Arc::clone(&query);
            async move { every_run_message(&state, &query, event).await }
        },
        shutdown,
        heartbeat,
    )
}

/// The SSE body of one of the runtime's broadcasts. It sends:
///
/// - first, the message the given listing function reads from the store,
///   or nothing when it reads none;
/// - a heartbeat comment every heartbeat period, the first one once the
///   listing is read;
/// - for each event, the message the given function makes of it, or
///   nothing when it makes none;
/// - for a reader that fell behind, one `resync` message with how many
///   events it missed, then the listing function's message again.
///
/// The body ends at the first of these:
///
/// - A read of the store, for the listing or an event's message, that
///   fails. The body sends `stream_closing` with `store_unavailable` first.
/// - The end of the items, or the given shutdown future resolving, during a
///   read of the store too. The body sends `stream_closing` with
///   `server_shutting_down` first.
fn broadcast_body<Listing, Message>(
    items: BroadcastEvents,
    mut listing_message: impl FnMut() -> Listing + Send + 'static,
    mut message_of_event: impl FnMut(Arc<SessionEvent>) -> Message + Send + 'static,
    shutdown: impl Future<Output = ()> + Send + 'static,
    heartbeat: Option<Duration>,
) -> BoxStream<'static, Result<Bytes, std::io::Error>>
where
    Listing: Future<Output = Result<Option<Bytes>, SessionStoreError>> + Send,
    Message: Future<Output = Result<Option<Bytes>, SessionStoreError>> + Send,
{
    let mut interval = crate::streaming::heartbeat(heartbeat);
    Box::pin(async_stream::stream! {
        let mut items = items;
        let mut shutdown = std::pin::pin!(shutdown);
        match read_unless_shutdown(listing_message(), shutdown.as_mut(), "the listing").await {
            StoreRead::Answered(frame) => {
                if let Some(frame) = frame {
                    yield Ok(frame);
                }
            }
            StoreRead::Closing(frame) => {
                yield Ok(frame);
                return;
            }
        }
        loop {
            let wake = tokio::select! {
                biased;
                item = items.next() => Wake::Item(item),
                () = &mut shutdown => Wake::Shutdown,
                () = tick(&mut interval) => Wake::Heartbeat,
            };
            match wake {
                Wake::Item(Some(BroadcastItem::Event(event))) => {
                    let read = message_of_event(event);
                    match read_unless_shutdown(read, shutdown.as_mut(), "a session or run").await {
                        StoreRead::Answered(frame) => {
                            if let Some(frame) = frame {
                                yield Ok(frame);
                            }
                        }
                        StoreRead::Closing(frame) => {
                            yield Ok(frame);
                            break;
                        }
                    }
                }
                Wake::Item(Some(BroadcastItem::ReaderFellBehind { missed_events })) => {
                    yield Ok(resync_message(missed_events));
                    let read = listing_message();
                    match read_unless_shutdown(read, shutdown.as_mut(), "the listing again").await {
                        StoreRead::Answered(frame) => {
                            if let Some(frame) = frame {
                                yield Ok(frame);
                            }
                        }
                        StoreRead::Closing(frame) => {
                            yield Ok(frame);
                            break;
                        }
                    }
                }
                Wake::Item(None) | Wake::Shutdown => {
                    yield Ok(stream_closing_message(
                        StreamClosingReason::ServerShuttingDown,
                        None,
                    ));
                    break;
                }
                Wake::Heartbeat => yield Ok(Bytes::from_static(HEARTBEAT_FRAME)),
            }
        }
    })
}

/// How a read of the store ended for a listing stream.
enum StoreRead {
    /// The read answered with the message to send, or with none.
    Answered(Option<Bytes>),
    /// The `stream_closing` message to send before the stream ends.
    Closing(Bytes),
}

/// The given read of the store, raced against the given shutdown. A read
/// that fails is logged, naming what it read, and closes the stream with
/// `store_unavailable`. A shutdown that resolves first closes it with
/// `server_shutting_down`. An answer that is ready when the shutdown is
/// ready too is kept.
async fn read_unless_shutdown(
    read: impl Future<Output = Result<Option<Bytes>, SessionStoreError>>,
    shutdown: Pin<&mut impl Future<Output = ()>>,
    what_is_read: &'static str,
) -> StoreRead {
    let answer = tokio::select! {
        biased;
        answer = read => answer,
        () = shutdown => {
            return StoreRead::Closing(stream_closing_message(
                StreamClosingReason::ServerShuttingDown,
                None,
            ));
        }
    };
    match answer {
        Ok(frame) => StoreRead::Answered(frame),
        Err(error) => {
            tracing::warn!(%error, read = what_is_read, "a listing stream could not read the store");
            StoreRead::Closing(stream_closing_message(
                StreamClosingReason::StoreUnavailable,
                None,
            ))
        }
    }
}

/// The `lifecycle` message of the given event: the event as clients get it
/// ([`event_for_clients`]), with its session and, when the event has a run
/// id, its run, as the runtime reads them now. A session or a run that the
/// read does not find is left out of the message. `None` for an event that
/// cannot be written as JSON, which is logged and skipped.
async fn lifecycle_message(
    state: &AppState,
    event: Arc<SessionEvent>,
) -> Result<Option<Bytes>, SessionStoreError> {
    let event = event_for_clients(state, event).await;
    let session = state.runtime.session(&event.session_id).await?;
    let run = match event.run_id {
        Some(run) => state.runtime.run(&run).await?,
        None => None,
    };
    let message_data = LifecycleMessage::new(&event, session.as_ref(), run.as_ref());
    match serde_json::to_string(&message_data) {
        Ok(data) => Ok(Some(message(
            Some(message_names::LIFECYCLE),
            data.as_bytes(),
        ))),
        Err(error) => {
            tracing::debug!(
                session_id = %event.session_id,
                seq = %event.seq,
                %error,
                "a lifecycle event could not be written as JSON; skipping it"
            );
            Ok(None)
        }
    }
}

/// The `event` message of the given run's event, when the given query lets
/// it through ([`is_sent`]): the event as the run events route sends it
/// ([`event_for_clients`], then [`event_message`]). `None` for an event the
/// query holds back.
async fn every_run_message(
    state: &AppState,
    query: &EveryRunEventsQuery,
    event: Arc<SessionEvent>,
) -> Result<Option<Bytes>, SessionStoreError> {
    if !is_sent(state, query, &event).await? {
        return Ok(None);
    }
    let event = event_for_clients(state, event).await;
    Ok(event_message(Some(message_names::EVENT), &event))
}

/// Whether the given query lets the given run's event through: its type
/// passes the query's type filter ([`EventTypeFilter::sends`], which lets a
/// run's ending through whatever the filter), it is on the query's session,
/// and its run is the query's agent's. A run's agent is read from the
/// runtime, which holds it while it runs and for a while after, and else
/// from the run store; a run neither holds is no agent's, so it is held
/// back under an agent filter.
///
/// [`EventTypeFilter::sends`]: aura_events::event_types::EventTypeFilter::sends
async fn is_sent(
    state: &AppState,
    query: &EveryRunEventsQuery,
    event: &SessionEvent,
) -> Result<bool, SessionStoreError> {
    if !query.event_types.sends(event) {
        return Ok(false);
    }
    if query
        .session_id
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

/// The `sessions` message: every session the run store holds, read page by
/// page until a page has no next one, each as `GET /aura/sessions` lists it.
async fn sessions_message(state: &AppState) -> Result<Bytes, SessionStoreError> {
    let mut pages: Vec<SessionPage> = Vec::new();
    loop {
        let query = SessionQuery {
            limit: PageLimit::MAX,
            after: pages.last().and_then(SessionPage::next).cloned(),
            ..SessionQuery::default()
        };
        let page = state.runtime.sessions(&query).await?;
        let is_last = page.next().is_none();
        pages.push(page);
        if is_last {
            break;
        }
    }
    let sessions = SessionsMessage::new(pages.iter().flat_map(SessionPage::sessions));
    let data = serde_json::to_vec(&sessions).expect("a session summary always serializes");
    Ok(message(Some(message_names::SESSIONS), &data))
}

/// A `resync` message saying how many events the reader missed.
pub(super) fn resync_message(missed_events: u64) -> Bytes {
    let data = serde_json::to_string(&Resync { missed_events }).expect("a count always serializes");
    message(Some(message_names::RESYNC), data.as_bytes())
}

#[cfg(test)]
mod tests {
    use axum::http::HeaderValue;

    use super::*;

    fn accept(values: &[&str]) -> HeaderMap {
        let mut headers = HeaderMap::new();
        for value in values {
            headers.append(header::ACCEPT, HeaderValue::from_str(value).unwrap());
        }
        headers
    }

    #[test]
    fn an_event_stream_anywhere_in_accept_asks_for_the_stream() {
        for values in [
            &["text/event-stream"][..],
            &["Text/Event-Stream"],
            &["application/json, text/event-stream;q=0.9"],
            &["application/json", " text/event-stream "],
            &["text/event-stream;q=0.001"],
            &["text/event-stream;q=high"],
        ] {
            assert!(accepts_event_stream(&accept(values)), "{values:?}");
        }
    }

    #[test]
    fn json_any_type_or_no_accept_gets_the_listing() {
        for values in [&[][..], &["application/json"], &["*/*"], &["text/*"]] {
            assert!(!accepts_event_stream(&accept(values)), "{values:?}");
        }
    }

    /// `q=0` says the client does not want the type.
    #[test]
    fn an_event_stream_listed_with_q_0_gets_the_listing() {
        for values in [
            &["application/json, text/event-stream;q=0"][..],
            &["text/event-stream; Q=0.0"],
            &["text/event-stream;charset=utf-8;q=0.000"],
        ] {
            assert!(!accepts_event_stream(&accept(values)), "{values:?}");
        }
    }

    #[test]
    fn a_resync_message_says_how_many_events_were_missed() {
        assert_eq!(
            resync_message(3),
            Bytes::from_static(b"event: resync\ndata: {\"missed_events\":3}\n\n")
        );
    }
}
