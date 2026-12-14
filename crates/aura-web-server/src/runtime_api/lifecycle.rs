//! The SSE body of `GET /aura/sessions` when the client asks for a stream:
//! every session, then every session's lifecycle events, each with its
//! session and its run.

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use aura::runtime::{LifecycleEvents, LifecycleItem, PageLimit, SessionPage, SessionQuery};
use aura::session_store::SessionStoreError;
use aura_events::events_stream::{Resync, StreamClosingReason, message_names};
use aura_events::run::SessionEvent;
use axum::http::{HeaderMap, header};
use bytes::Bytes;
use futures_util::StreamExt;
use futures_util::stream::BoxStream;

use super::events::{event_for_clients, message, stream_closing_message};
use super::wire::{LifecycleMessage, SessionsMessage};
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
    /// The next lifecycle item, or the end of them.
    Item(Option<LifecycleItem>),
    /// The server is shutting down.
    Shutdown,
    /// The heartbeat's period elapsed.
    Heartbeat,
}

/// The SSE body of the lifecycle stream. The given items hold every event
/// from when they were joined, which is before the body lists the sessions,
/// so no event between the listing and the first `lifecycle` message is
/// lost. The body sends:
///
/// - first, a `sessions` message with every session the run store holds
///   ([`sessions_message`]);
/// - a heartbeat comment every heartbeat period, the first one once the
///   `sessions` message is sent;
/// - for each event, a `lifecycle` message with the event, the session read
///   after it, and the run read after it when the event has a run id. A run
///   failure's error is replaced as the events routes replace it
///   ([`event_for_clients`]). A session or a run that the read does not find
///   is left out of the message;
/// - for a reader that fell behind, one `resync` message with how many
///   events it missed, then a new `sessions` message.
///
/// The body ends at the first of these:
///
/// - A read of the sessions, a session or a run that fails. The body sends
///   `stream_closing` with `store_unavailable` first.
/// - The end of the items, or the given shutdown future resolving, during a
///   read of the store too. The body sends `stream_closing` with
///   `server_shutting_down` first.
pub(super) fn lifecycle_body(
    state: Arc<AppState>,
    items: LifecycleEvents,
    shutdown: impl Future<Output = ()> + Send + 'static,
    heartbeat: Option<Duration>,
) -> BoxStream<'static, Result<Bytes, std::io::Error>> {
    let mut interval = crate::streaming::heartbeat(heartbeat);
    Box::pin(async_stream::stream! {
        let mut items = items;
        let mut shutdown = std::pin::pin!(shutdown);
        match unless_shutdown(sessions_message(&state), shutdown.as_mut()).await {
            Some(Ok(frame)) => yield Ok(frame),
            Some(Err(error)) => {
                tracing::warn!(%error, "the lifecycle stream could not list the sessions");
                yield Ok(stream_closing_message(StreamClosingReason::StoreUnavailable, None));
                return;
            }
            None => {
                yield Ok(stream_closing_message(StreamClosingReason::ServerShuttingDown, None));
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
                Wake::Item(Some(LifecycleItem::Event(event))) => {
                    match unless_shutdown(lifecycle_message(&state, event), shutdown.as_mut()).await {
                        Some(Ok(Some(frame))) => yield Ok(frame),
                        Some(Ok(None)) => {}
                        None => {
                            yield Ok(stream_closing_message(
                                StreamClosingReason::ServerShuttingDown,
                                None,
                            ));
                            break;
                        }
                        Some(Err(error)) => {
                            tracing::warn!(%error, "the lifecycle stream could not read a session or run");
                            yield Ok(stream_closing_message(
                                StreamClosingReason::StoreUnavailable,
                                None,
                            ));
                            break;
                        }
                    }
                }
                Wake::Item(Some(LifecycleItem::ReaderFellBehind { missed_events })) => {
                    yield Ok(resync_message(missed_events));
                    match unless_shutdown(sessions_message(&state), shutdown.as_mut()).await {
                        Some(Ok(frame)) => yield Ok(frame),
                        None => {
                            yield Ok(stream_closing_message(
                                StreamClosingReason::ServerShuttingDown,
                                None,
                            ));
                            break;
                        }
                        Some(Err(error)) => {
                            tracing::warn!(%error, "the lifecycle stream could not list the sessions again");
                            yield Ok(stream_closing_message(
                                StreamClosingReason::StoreUnavailable,
                                None,
                            ));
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

/// The answer of the given read of the store, or `None` when the given
/// shutdown resolves first. An answer that is ready when the shutdown is
/// ready too is kept.
async fn unless_shutdown<T>(
    read: impl Future<Output = T>,
    shutdown: Pin<&mut impl Future<Output = ()>>,
) -> Option<T> {
    tokio::select! {
        biased;
        answer = read => Some(answer),
        () = shutdown => None,
    }
}

/// The `lifecycle` message of the given event: the event as clients get it,
/// with its session and its run as the runtime reads them now. `None` for
/// an event that cannot be written as JSON, which is logged and skipped.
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

/// A `resync` message saying how many lifecycle events the reader missed.
fn resync_message(missed_events: u64) -> Bytes {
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
