//! The SSE body of the two events routes.

use std::borrow::Cow;
use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use aura::journal::JournalItem;
use aura_events::event_types::EventTypeFilter;
use aura_events::run::{LifecycleEvent, SessionEvent, SessionEventPayload, SessionEventRef};
use aura_events::{RunId, SequenceNumber};
use bytes::Bytes;
use futures_util::stream::BoxStream;
use futures_util::{FutureExt, Stream, StreamExt};

use crate::streaming::{HEARTBEAT_FRAME, client_error_message, tick};
use crate::types::AppState;
use aura_events::events_stream::{
    Gap, StreamClosing, StreamClosingReason, UnknownEvent, message_names,
};

/// The model named in a failed run's error message when the run's agent is
/// not known.
const UNKNOWN_MODEL: &str = "unknown";

/// Renders one item of a session's stream as an SSE frame, or as `None` for
/// an item the wire has no frame for.
pub(super) type Frame = fn(&JournalItem) -> Option<Bytes>;

/// The events route a body is sent on.
#[derive(Clone, Copy, Debug)]
pub(super) enum EventsRoute {
    /// `GET /aura/sessions/{id}/events`: a session's stream.
    Session,
    /// `GET /aura/runs/{id}/events`: one run's events.
    Run {
        run: RunId,
        /// The number of the last event to send.
        last_number: Option<SequenceNumber>,
        /// Whether the run's facts hold its ending.
        ending_on_record: bool,
    },
}

/// What woke the SSE body.
enum Wake {
    /// The subscription's next item, or its end.
    Item(Option<JournalItem>),
    /// The server is shutting down.
    Shutdown,
    /// The heartbeat's period elapsed.
    Heartbeat,
}

/// The SSE body of an events route. It reads the given items, which are a
/// session's stream from an observer's subscription or from a run's read.
/// It renders each item the given filter lets through ([`is_sent`]) with
/// the given frame, and sends a heartbeat comment every heartbeat period,
/// the first one right away. An item the filter holds back still counts
/// toward each end below, as if it had been sent.
///
/// The body ends at the first of these:
///
/// - On the run route, an item that [`ends_body`] says is the last one. The
///   item is sent first.
/// - On the run route, an event of another run at or past the last
///   number. It is not sent. The run's last event is its own, so the store
///   forgot the session and a later run numbered it again. None of the
///   run's events are left to send, so one gap past the last number is
///   sent first. Any other event of another run is skipped, since runs
///   queued on the session write their events among the run's own.
/// - On the run route, the end of the items before the run's ending, unless
///   a gap that lost the ending came last. A live run's items end that way
///   once the run settles with its ending given up. The body sends
///   `stream_closing` with `store_unavailable` first, or with
///   `server_shutting_down` when the items end because the server is
///   shutting down.
/// - On the run route, the last number reached on a run whose facts hold
///   no ending, as when its ending was given up, unless a gap reached it.
///   The body sends the item, then `stream_closing` with
///   `store_unavailable`.
/// - A store that could not be read. The body sends `stream_closing` with
///   `store_unavailable` first.
/// - On the session route, the end of the items, which comes only when the
///   runtime lets go of the session at shutdown. The body sends
///   `stream_closing` with `server_shutting_down` first.
/// - The given shutdown future resolving. Every item that is ready at the
///   same time is sent first, then `stream_closing` with
///   `server_shutting_down`.
///
/// A `stream_closing` message names, as the event to resume after, the
/// last recorded event the body sent, or else the given event the stream
/// opened after. A gap, an entry this binary cannot decode and an event
/// the filter held back are not events to resume after, so they leave that
/// event as it was. A client that resumes after the last event it was sent
/// reads again only events the filter holds back, and no gap.
///
/// On the session route the body is a session's stream, which has no end
/// of its own. The items are dropped when the body ends, which detaches the
/// observer whose subscription they come from.
pub(super) fn sse_body(
    items: impl Stream<Item = JournalItem> + Send + 'static,
    frame: Frame,
    filter: EventTypeFilter,
    route: EventsRoute,
    opened_after: Option<SessionEventRef>,
    shutdown: impl Future<Output = ()> + Send + 'static,
    heartbeat: Option<Duration>,
) -> BoxStream<'static, Result<Bytes, std::io::Error>> {
    let mut interval = crate::streaming::heartbeat(heartbeat);
    Box::pin(async_stream::stream! {
        let mut items = Box::pin(items);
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
                () = tick(&mut interval) => Wake::Heartbeat,
            };
            match wake {
                Wake::Shutdown => {
                    yield Ok(stream_closing_message(
                        StreamClosingReason::ServerShuttingDown,
                        last_sent_event,
                    ));
                    break;
                }
                Wake::Item(None) => {
                    // A drain lets go of the session's journal while the
                    // server shuts down, which also ends a run's items.
                    let shutting_down = shutdown.as_mut().now_or_never().is_some();
                    let reason = match route {
                        EventsRoute::Session => Some(StreamClosingReason::ServerShuttingDown),
                        EventsRoute::Run { .. } if gap_came_last => None,
                        EventsRoute::Run { .. } if shutting_down => {
                            Some(StreamClosingReason::ServerShuttingDown)
                        }
                        EventsRoute::Run { .. } => Some(StreamClosingReason::StoreUnavailable),
                    };
                    if let Some(reason) = reason {
                        yield Ok(stream_closing_message(reason, last_sent_event));
                    }
                    break;
                }
                Wake::Item(Some(JournalItem::StoreUnreadable { .. })) => {
                    yield Ok(stream_closing_message(
                        StreamClosingReason::StoreUnavailable,
                        last_sent_event,
                    ));
                    break;
                }
                Wake::Item(Some(item)) if is_event_of_another_run(&item, route) => {
                    let EventsRoute::Run { last_number: Some(last_number), .. } = route else {
                        continue;
                    };
                    if item.seq().is_none_or(|seq| seq < last_number) {
                        continue;
                    }
                    if let Some(gap) = frame(&JournalItem::Gap {
                        resumed_at: last_number.next(),
                    }) {
                        yield Ok(gap);
                    }
                    break;
                }
                Wake::Item(Some(item)) => {
                    let last = ends_body(&item, route);
                    if is_sent(&item, &filter) {
                        if let Some(bytes) = frame(&item) {
                            yield Ok::<Bytes, std::io::Error>(bytes);
                        }
                        if let JournalItem::Recorded(event) = &item {
                            last_sent_event = Some(SessionEventRef::from(&**event));
                        }
                    }
                    gap_came_last = matches!(item, JournalItem::Gap { .. });
                    if last {
                        if let EventsRoute::Run { ending_on_record: false, .. } = route
                            && !gap_came_last
                            && !ends_route_run(&item, route)
                        {
                            yield Ok(stream_closing_message(
                                StreamClosingReason::StoreUnavailable,
                                last_sent_event,
                            ));
                        }
                        break;
                    }
                }
                Wake::Heartbeat => yield Ok(Bytes::from_static(HEARTBEAT_FRAME)),
            }
        }
        drop(items);
    })
}

/// An SSE message named `stream_closing` whose data is a [`StreamClosing`]
/// with the given reason and the given event to resume after.
pub(super) fn stream_closing_message(
    reason: StreamClosingReason,
    resume_after: Option<SessionEventRef>,
) -> Bytes {
    let closing = StreamClosing {
        reason,
        resume_after,
    };
    let data =
        serde_json::to_string(&closing).expect("a reason and an event reference always serialize");
    message(Some(message_names::STREAM_CLOSING), data.as_bytes())
}

/// The given items with one gap put in front of them, resuming at the
/// number of the first item. When that item is already a gap, no second gap
/// is added. A store that could not be read, as the first item, is passed
/// on alone, and ends the items.
pub(super) fn opened_with_gap(
    items: impl Stream<Item = JournalItem> + Send + 'static,
) -> impl Stream<Item = JournalItem> + Send + 'static {
    async_stream::stream! {
        let mut items = Box::pin(items);
        let Some(first_item) = items.next().await else {
            return;
        };
        let Some(first_number) = first_item.seq() else {
            // A store that could not be read has no number. The body closes
            // at it, so nothing after it needs a gap.
            yield first_item;
            return;
        };
        if !matches!(first_item, JournalItem::Gap { .. }) {
            yield JournalItem::Gap {
                resumed_at: first_number,
            };
        }
        yield first_item;
        while let Some(item) = items.next().await {
            yield item;
        }
    }
}

/// The given item as the events routes send it. An `observer_attached`
/// event goes without its claim token hash, and an `accepted` without its
/// idempotency key. In a run's `failed` event, the
/// run's own error is replaced by the [`client_error_message`] that chat
/// completions send for that error, for the model of the run's agent and
/// under the server's `debug_provider_errors`. When the run's agent is not
/// known, the message gives [`UNKNOWN_MODEL`] as the model. Every other item
/// is returned unchanged. The journal keeps the hash, the key and the run's
/// own error.
pub(super) async fn item_for_clients(state: &AppState, item: JournalItem) -> JournalItem {
    match item {
        JournalItem::Recorded(event) => {
            JournalItem::Recorded(event_for_clients(state, event).await)
        }
        other => other,
    }
}

/// The given event as the runtime's routes send it: an attach without its
/// claim token hash ([`SessionEvent::without_claim_token_hash`]), an
/// `accepted` without its idempotency key
/// ([`SessionEvent::without_idempotency_key`]), a run's `failed` event with
/// its error replaced, as [`item_for_clients`] describes, and any other
/// event unchanged.
pub(super) async fn event_for_clients(
    state: &AppState,
    event: Arc<SessionEvent>,
) -> Arc<SessionEvent> {
    let without_hash = match event.without_claim_token_hash() {
        Cow::Owned(without_hash) => Some(without_hash),
        Cow::Borrowed(_) => None,
    };
    let event = without_hash.map_or(event, Arc::new);
    let without_key = match event.without_idempotency_key() {
        Cow::Owned(without_key) => Some(without_key),
        Cow::Borrowed(_) => None,
    };
    let event = without_key.map_or(event, Arc::new);
    let SessionEventPayload::Lifecycle(LifecycleEvent::Failed { error, usage }) = &event.payload
    else {
        return event;
    };
    let model = match event.run_id {
        Some(run) => model_of_run(state, run).await,
        None => None,
    };
    let error = client_error_message(
        model.as_deref().unwrap_or(UNKNOWN_MODEL),
        error,
        state.debug_provider_errors,
    );
    Arc::new(SessionEvent {
        session_id: event.session_id.clone(),
        run_id: event.run_id,
        id: event.id,
        seq: event.seq,
        at: event.at,
        payload: SessionEventPayload::Lifecycle(LifecycleEvent::Failed {
            error,
            usage: *usage,
        }),
    })
}

/// The model of the given run's agent, as chat completions name it:
/// `"{provider}/{model}"` from the agent's config. `None` when neither the
/// runtime nor the run store holds the run, or when no loaded config has
/// the run's agent id.
async fn model_of_run(state: &AppState, run: RunId) -> Option<String> {
    let snapshot = match state.runtime.run(&run).await {
        Ok(snapshot) => snapshot?,
        Err(error) => {
            tracing::warn!(run_id = %run, %error, "the run store failed to read a failed run's agent");
            return None;
        }
    };
    let agent = snapshot.facts().run().agent.as_str();
    let config = state
        .configs
        .iter()
        .find(|config| config.agent_id() == agent)?;
    let (provider, model) = config.get_provider_info();
    Some(format!("{provider}/{model}"))
}

/// Whether a body under the given filter sends the given item. A gap and
/// an entry this binary cannot decode are sent whatever the filter, so a
/// filtered reader still learns of what it missed. An event is sent when
/// the filter sends it ([`EventTypeFilter::sends`]).
fn is_sent(item: &JournalItem, filter: &EventTypeFilter) -> bool {
    match item {
        JournalItem::Recorded(event) => filter.sends(event),
        JournalItem::Gap { .. }
        | JournalItem::Unknown { .. }
        | JournalItem::StoreUnreadable { .. } => true,
    }
}

/// Whether the given item is the last one a body on the given route sends.
/// On the session route no item is. On the run route it is the run's
/// terminal event, or an item that reaches the last number. A gap that
/// resumes at the last number does not reach it, because the item at that
/// number comes next.
fn ends_body(item: &JournalItem, route: EventsRoute) -> bool {
    let EventsRoute::Run { last_number, .. } = route else {
        return false;
    };
    let ends_run = ends_route_run(item, route);
    let reaches_last_number = last_number.is_some_and(|last_number| match item {
        JournalItem::Recorded(event) => event.seq >= last_number,
        JournalItem::Unknown { seq, .. } => *seq >= last_number,
        JournalItem::Gap { resumed_at } => *resumed_at > last_number,
        JournalItem::StoreUnreadable { .. } => false,
    });
    ends_run || reaches_last_number
}

/// Whether the given item is the terminal event of the run the given route
/// reads. On the session route no item is.
fn ends_route_run(item: &JournalItem, route: EventsRoute) -> bool {
    let EventsRoute::Run { run, .. } = route else {
        return false;
    };
    match item {
        JournalItem::Recorded(event) => event.run_id == Some(run) && event.ends_run(),
        JournalItem::Gap { .. }
        | JournalItem::Unknown { .. }
        | JournalItem::StoreUnreadable { .. } => false,
    }
}

/// Whether the given item is an event of a run other than the one the given
/// route reads. On the session route no item is.
fn is_event_of_another_run(item: &JournalItem, route: EventsRoute) -> bool {
    let EventsRoute::Run { run, .. } = route else {
        return false;
    };
    match item {
        JournalItem::Recorded(event) => event.run_id.is_some_and(|id| id != run),
        JournalItem::Gap { .. }
        | JournalItem::Unknown { .. }
        | JournalItem::StoreUnreadable { .. } => false,
    }
}

/// The frame of the envelope projection, which sends a session's events as
/// they are:
///
/// - An event is its unnamed [`event_message`].
/// - A gap is its [`gap_message`].
/// - An entry this binary cannot decode has no `SessionEvent` to write as
///   JSON. Such an entry is one unnamed SSE message whose data is the bytes
///   the store holds.
/// - A store that could not be read has no frame: the body answers it with
///   [`stream_closing_message`].
pub(super) fn envelope_frame(item: &JournalItem) -> Option<Bytes> {
    match item {
        JournalItem::Recorded(event) => event_message(None, event),
        JournalItem::Gap { resumed_at } => Some(gap_message(*resumed_at)),
        // An entry this binary cannot decode goes to the client as the
        // store holds it, so a claim token hash inside it goes out too. That
        // is acceptable: the hash is keyed with a key the process that wrote
        // it kept only in memory, and a hash grants nothing, since the
        // server only compares the hash of a token a client presents.
        JournalItem::Unknown { raw, .. } => Some(message(None, raw)),
        JournalItem::StoreUnreadable { .. } => None,
    }
}

/// The message of the given event, named as given: its data is the
/// event's [`event_data`]. An event that fails to serialize as JSON is an
/// SSE message named `unknown` whose data is an [`UnknownEvent`] as JSON on
/// one line: the event's ids, `seq` and `at`, without its payload. An event
/// that holds a variant read as unknown fails that way.
pub(super) fn event_message(name: Option<&str>, event: &SessionEvent) -> Option<Bytes> {
    match event_data(event) {
        Ok(json) => Some(message(name, json.as_bytes())),
        Err(error) => {
            tracing::debug!(
                session_id = %event.session_id,
                seq = %event.seq,
                %error,
                "an event could not be written as JSON; sending it as `unknown`"
            );
            let marker = serde_json::to_string(&UnknownEvent::from(event)).ok()?;
            Some(message(Some(message_names::UNKNOWN), marker.as_bytes()))
        }
    }
}

/// The data of an event's message on the events routes: the event as
/// JSON on one line, its `id` and `seq` included.
pub(super) fn event_data(event: &SessionEvent) -> serde_json::Result<String> {
    serde_json::to_string(event)
}

/// An SSE message named `gap` whose data is `{"resumed_at": <seq>}`, the
/// number the stream resumes at.
pub(super) fn gap_message(resumed_at: SequenceNumber) -> Bytes {
    let data =
        serde_json::to_string(&Gap { resumed_at }).expect("a sequence number always serializes");
    message(Some(message_names::GAP), data.as_bytes())
}

/// One SSE message: an `event:` line when `name` is given, then a `data:`
/// line for each line of `data`, then a blank line. A client joins the
/// `data:` lines with a newline, so data that holds line breaks reaches it
/// whole; a line break left inside one `data:` line would end the field and
/// leave the rest unread.
pub(super) fn message(name: Option<&str>, data: &[u8]) -> Bytes {
    let mut frame = Vec::with_capacity(data.len() + 32);
    if let Some(name) = name {
        frame.extend_from_slice(b"event: ");
        frame.extend_from_slice(name.as_bytes());
        frame.push(b'\n');
    }
    for line in sse_lines(data) {
        frame.extend_from_slice(b"data: ");
        frame.extend_from_slice(line);
        frame.push(b'\n');
    }
    frame.push(b'\n');
    Bytes::from(frame)
}

/// `data` cut at each line break SSE recognises: `\r\n`, `\n` and a lone
/// `\r`. Data with no line break is one line, the empty data included.
fn sse_lines(data: &[u8]) -> impl Iterator<Item = &[u8]> {
    let mut rest = Some(data);
    std::iter::from_fn(move || {
        let current = rest?;
        match current.iter().position(|&b| b == b'\n' || b == b'\r') {
            Some(at) => {
                let width = if current[at..].starts_with(b"\r\n") {
                    2
                } else {
                    1
                };
                rest = Some(&current[at + width..]);
                Some(&current[..at])
            }
            None => {
                rest = None;
                Some(current)
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use aura::journal::JournalItem;
    use aura_events::run::{LifecycleEvent, SessionEvent, SessionEventPayload};
    use aura_events::{RunId, SequenceNumber, SessionEventId, SessionId, Timestamp};
    use bytes::Bytes;
    use serde_json::{Value, json};

    use super::envelope_frame;

    /// The time every event here is stamped with, in Unix milliseconds.
    const AT: u64 = 1_763_568_000_000;

    /// The id every event here carries.
    const EVENT_ID: &str = "0191e8c0-2222-7000-8000-000000000001";

    fn seq(n: u64) -> SequenceNumber {
        SequenceNumber::try_from(n).expect("a sequence number")
    }

    /// An event of lane 0 of chat `c-42`, numbered `number`.
    fn event(run_id: Option<RunId>, number: u64, payload: SessionEventPayload) -> JournalItem {
        JournalItem::Recorded(Arc::new(SessionEvent {
            session_id: SessionId::new("cl_d6fc53d8b30f50b4842783ded56e9a16")
                .expect("a session id"),
            run_id,
            id: EVENT_ID
                .parse::<SessionEventId>()
                .expect("a well-formed UUID"),
            seq: seq(number),
            at: Timestamp::from_unix_millis(AT),
            payload,
        }))
    }

    /// The value of an SSE line for `name`: what follows its colon, less one
    /// leading space.
    fn field_of<'a>(line: &'a str, name: &str) -> Option<&'a str> {
        let value = line.strip_prefix(name)?.strip_prefix(':')?;
        Some(value.strip_prefix(' ').unwrap_or(value))
    }

    /// The frame's `event:` name, if it has one, and its data as JSON, read
    /// as an SSE client reads them. Panics unless the frame is one message
    /// that ends in a blank line and holds one `data:` line.
    fn message_of(frame: &Bytes) -> (Option<String>, Value) {
        let frame = std::str::from_utf8(frame).expect("UTF-8");
        let text = frame
            .strip_suffix("\n\n")
            .unwrap_or_else(|| panic!("a frame ends in a blank line: {frame:?}"));
        let mut lines = text.split('\n');
        let first = lines.next().unwrap_or_default();
        let (name, data_line) = match field_of(first, "event") {
            Some(name) => (Some(name.to_owned()), lines.next().unwrap_or_default()),
            None => (None, first),
        };
        let data = field_of(data_line, "data")
            .unwrap_or_else(|| panic!("a frame has a data line: {frame:?}"));
        assert_eq!(lines.next(), None, "a frame has one data line: {frame:?}");
        let data = serde_json::from_str(data)
            .unwrap_or_else(|error| panic!("the data is JSON ({error}): {frame:?}"));
        (name, data)
    }

    #[test]
    fn an_event_is_one_unnamed_message_whose_data_is_the_event_as_json() {
        let run = RunId::mint();
        let item = event(
            Some(run),
            17,
            SessionEventPayload::Lifecycle(LifecycleEvent::ClaimsExhausted),
        );

        let frame = envelope_frame(&item).expect("an event has a frame");
        assert_eq!(
            message_of(&frame),
            (
                None,
                json!({
                    "session_id": "cl_d6fc53d8b30f50b4842783ded56e9a16",
                    "run_id": run.to_string(),
                    "id": EVENT_ID,
                    "seq": 17,
                    "at": AT,
                    "payload": { "kind": "lifecycle", "event": { "type": "claims_exhausted" } },
                })
            )
        );
    }

    #[test]
    fn a_gap_is_a_gap_message_naming_where_the_stream_resumes() {
        let frame =
            envelope_frame(&JournalItem::Gap { resumed_at: seq(9) }).expect("a gap has a frame");
        assert_eq!(
            message_of(&frame),
            (Some("gap".to_owned()), json!({ "resumed_at": 9 }))
        );
    }

    /// The stored bytes are sent the way an event's JSON is: as the data of
    /// one unnamed message.
    #[test]
    fn an_entry_this_binary_cannot_decode_is_sent_as_the_bytes_the_store_holds() {
        const RAW: &str = r#"{"session_id":"cl_d6fc53d8b30f50b4842783ded56e9a16","seq":5,"at":1,"payload":{"kind":"later","event":{}}}"#;
        let frame = envelope_frame(&JournalItem::Unknown {
            seq: seq(5),
            raw: Bytes::from_static(RAW.as_bytes()),
        })
        .expect("an undecodable entry has a frame");
        assert_eq!(frame, format!("data: {RAW}\n\n").as_bytes());
    }

    /// Stored bytes that hold line breaks go out as one `data:` line for
    /// each of their lines, which a client joins with a newline. Every line
    /// break SSE recognises ends a line: `\r\n`, `\n` and a lone `\r`.
    #[test]
    fn an_entry_with_line_breaks_is_one_data_line_for_each() {
        let frame = envelope_frame(&JournalItem::Unknown {
            seq: seq(5),
            raw: Bytes::from_static(b"{\n  \"a\": 1,\r\n  \"b\": 2\r}"),
        })
        .expect("an undecodable entry has a frame");
        assert_eq!(
            frame,
            "data: {\ndata:   \"a\": 1,\ndata:   \"b\": 2\ndata: }\n\n".as_bytes()
        );
    }

    /// The event decodes, but its lifecycle variant is one this binary
    /// reads as unknown, which cannot be written as JSON.
    #[test]
    fn an_event_with_an_inner_unknown_is_an_unknown_message_with_its_envelope() {
        let run = RunId::mint();
        let item = event(
            Some(run),
            17,
            SessionEventPayload::Lifecycle(LifecycleEvent::Unknown),
        );

        let frame = envelope_frame(&item).expect("the event has a frame");
        assert_eq!(
            message_of(&frame),
            (
                Some("unknown".to_owned()),
                json!({
                    "session_id": "cl_d6fc53d8b30f50b4842783ded56e9a16",
                    "run_id": run.to_string(),
                    "id": EVENT_ID,
                    "seq": 17,
                    "at": AT,
                })
            )
        );
    }

    #[test]
    fn an_unknown_message_for_an_event_with_no_run_has_no_run_id() {
        let item = event(
            None,
            18,
            SessionEventPayload::Lifecycle(LifecycleEvent::Unknown),
        );

        let frame = envelope_frame(&item).expect("the event has a frame");
        assert_eq!(
            message_of(&frame),
            (
                Some("unknown".to_owned()),
                json!({ "session_id": "cl_d6fc53d8b30f50b4842783ded56e9a16", "id": EVENT_ID, "seq": 18, "at": AT })
            )
        );
    }
}
