//! The SSE body of `GET /aura/runtime`: what the runtime tells an operator,
//! each event as a message named for its type.

use std::future::Future;
use std::time::Duration;

use aura::journal::SessionJournalStalled;
use aura::runtime::{OperatorEvent, OperatorEvents, OperatorItem, StartRefused};
use aura_events::events_stream::StreamClosingReason;
use aura_events::{RunId, SessionEventId, SessionId};
use bytes::Bytes;
use futures_util::StreamExt;
use futures_util::stream::BoxStream;
use serde::Serialize;

use super::events::{message, stream_closing_message};
use super::listing_streams::resync_message;
use super::wire::OperatorEventTypeFilter;
use crate::streaming::{HEARTBEAT_FRAME, tick};

/// What woke the body.
enum Wake {
    /// The next operator event, or the end of them.
    Item(Option<OperatorItem>),
    /// The server is shutting down.
    Shutdown,
    /// The heartbeat's period elapsed.
    Heartbeat,
}

/// The SSE body of the runtime's operator events. It sends a heartbeat
/// comment every heartbeat period, the first one right away, and for each
/// of the given items:
///
/// - An event the given filter sends is one message named for its type,
///   whose data is the event's fields ([`event_message`]). An event the
///   filter holds back, or that has no message, sends nothing.
/// - A reader that fell behind is one `resync` message with how many events
///   it missed, whatever the filter.
///
/// It reads no store, so nothing a store does ends it. It ends once the
/// items end or the given shutdown future resolves, after a
/// `stream_closing` message with `server_shutting_down`. A shutdown ends it
/// at once, ahead of any events still waiting, and a heartbeat goes out
/// each period however many events are waiting.
pub(super) fn runtime_body(
    items: OperatorEvents,
    filter: OperatorEventTypeFilter,
    shutdown: impl Future<Output = ()> + Send + 'static,
    heartbeat: Option<Duration>,
) -> BoxStream<'static, Result<Bytes, std::io::Error>> {
    let mut interval = crate::streaming::heartbeat(heartbeat);
    Box::pin(async_stream::stream! {
        let mut items = items;
        let mut shutdown = std::pin::pin!(shutdown);
        loop {
            // Shutdown first, then a heartbeat whose period has passed,
            // so neither waits behind events that keep coming. A tick is
            // ready once a period, so events still go out between them.
            let wake = tokio::select! {
                biased;
                () = &mut shutdown => Wake::Shutdown,
                () = tick(&mut interval) => Wake::Heartbeat,
                item = items.next() => Wake::Item(item),
            };
            match wake {
                Wake::Item(Some(OperatorItem::Event(event))) => {
                    if filter.sends(&event)
                        && let Some(frame) = event_message(&event)
                    {
                        yield Ok(frame);
                    }
                }
                Wake::Item(Some(OperatorItem::ReaderFellBehind { missed_events })) => {
                    yield Ok(resync_message(missed_events));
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

/// The data of a `session_journal_stalled` message.
#[derive(Serialize)]
struct SessionJournalStalledData<'a> {
    session_id: &'a SessionId,
    run_id: Option<RunId>,
    event_id: SessionEventId,
    event_type: Option<&'a str>,
    attempt: u32,
    refusal_class: &'static str,
}

/// The data of a `start_refused` message.
#[derive(Serialize)]
struct StartRefusedData<'a> {
    ingress: &'static str,
    session_id: Option<&'a SessionId>,
    agent: Option<&'a str>,
    reason: &'static str,
    status: u16,
}

/// The message of the given event, named for its type, or `None` for an
/// event this route has no message for. A field with no value is sent as
/// `null`.
fn event_message(event: &OperatorEvent) -> Option<Bytes> {
    let data = match event {
        OperatorEvent::SessionJournalStalled(stalled) => {
            let SessionJournalStalled {
                session_id,
                run_id,
                event_id,
                event_type,
                attempt,
                refusal_class,
            } = stalled;
            serde_json::to_string(&SessionJournalStalledData {
                session_id,
                run_id: *run_id,
                event_id: *event_id,
                event_type: event_type.as_deref(),
                attempt: *attempt,
                refusal_class: refusal_class.as_str(),
            })
        }
        OperatorEvent::StartRefused(refused) => {
            let StartRefused {
                ingress,
                session_id,
                agent,
                reason,
                status,
            } = refused;
            serde_json::to_string(&StartRefusedData {
                ingress: ingress.as_str(),
                session_id: session_id.as_ref(),
                agent: agent.as_deref(),
                reason: reason.as_str(),
                status: *status,
            })
        }
        // `OperatorEvent` is non-exhaustive, so an event added to it lands
        // here until this route has a message for it.
        _ => return None,
    }
    .expect("ids, names and numbers always serialize");
    Some(message(Some(event.event_type().as_str()), data.as_bytes()))
}
