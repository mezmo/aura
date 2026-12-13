//! Reads a session's events from `GET /aura/sessions/{id}/events`.
//!
//! The runtime API sends:
//!
//! - each `SessionEvent` as JSON,
//! - a `gap` where the server no longer holds events,
//! - a last `stream_closing` when the server ends the stream early.

use std::collections::VecDeque;
use std::future::Future;
use std::pin::Pin;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use aura_events::SessionId;
use aura_events::events_stream::{Gap, StreamClosing, StreamClosingReason, message_names};
use aura_events::run::{
    LifecycleEvent, ObserverId, ObserverKind, SessionEvent, SessionEventPayload, SessionEventRef,
};
use eventsource_stream::Eventsource;
use futures_util::{Stream, StreamExt};

use crate::api::runtime::{ObserverRole, RuntimeApiError, RuntimeClient, retry_while_claimed};
use crate::api::session_history::{self, ReadItem};

/// How long to wait before reopening a stream that dropped. Tests wait less
/// so they run quickly.
const RECONNECT_DELAY: Duration = if cfg!(test) {
    Duration::from_millis(10)
} else {
    Duration::from_secs(1)
};

/// The longest wait between reopens of a stream that keeps dropping.
const MOST_RECONNECT_WAIT: Duration = if cfg!(test) {
    Duration::from_millis(40)
} else {
    Duration::from_secs(30)
};

/// How long the stream may send nothing before it counts as dropped. The
/// server sends a heartbeat every 15 seconds, so this is three missed.
/// Tests wait less so they run quickly.
const SILENCE_LIMIT: Duration = if cfg!(test) {
    Duration::from_millis(300)
} else {
    Duration::from_secs(45)
};

/// The most observers [`OBSERVERS_OF_THIS_CLI`] holds.
const OBSERVERS_REMEMBERED: usize = 64;

/// The observers this process attached to sessions, newest last.
static OBSERVERS_OF_THIS_CLI: Mutex<VecDeque<ObserverId>> = Mutex::new(VecDeque::new());

/// Whether this process attached the given observer.
///
/// The server doesn't tell a client which observer is its own. So after a
/// stream opens, the first attach of its kind (watcher or claimant) that it
/// reads is taken as its own.
pub fn is_observer_of_this_cli(observer: &ObserverId) -> bool {
    OBSERVERS_OF_THIS_CLI
        .lock()
        .is_ok_and(|observers| observers.contains(observer))
}

fn remember_observer_of_this_cli(observer: ObserverId) {
    if let Ok(mut observers) = OBSERVERS_OF_THIS_CLI.lock() {
        if observers.len() == OBSERVERS_REMEMBERED {
            observers.pop_front();
        }
        observers.push_back(observer);
    }
}

/// The kind of observer a stream attaches in the given role.
fn observer_kind_of(role: ObserverRole) -> ObserverKind {
    match role {
        ObserverRole::Watcher => ObserverKind::Collecting,
        ObserverRole::Claimant => ObserverKind::Claiming,
    }
}

/// One item of a session's stream.
#[derive(Debug)]
pub enum SessionStreamItem {
    /// An event the session's journal recorded.
    Recorded(Box<SessionEvent>),
    /// An event this build cannot read, and its place in the stream.
    Unreadable(SessionEventRef),
    /// The server no longer holds the events before this sequence number.
    Gap { resumed_at: u64 },
    /// The server is ending the stream because it is shutting down.
    ServerShuttingDown,
}

type SseFrames = Pin<
    Box<
        dyn Stream<
                Item = Result<
                    eventsource_stream::Event,
                    eventsource_stream::EventStreamError<std::io::Error>,
                >,
            > + Send,
    >,
>;

/// A reopen of the stream under way: the wait before it, then the request,
/// and the role the reopened stream attached in.
type Reopening = Pin<
    Box<dyn Future<Output = (Result<reqwest::Response, RuntimeApiError>, ObserverRole)> + Send>,
>;

/// Where a stream's events come from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EventSource {
    /// The server.
    Server,
    /// What this process read of the session, or the copy saved on this
    /// machine, and nothing more.
    SavedCopy,
}

/// What one SSE message on the stream says.
enum Frame {
    Item(SessionStreamItem),
    /// An event this build cannot read, and its place in the stream.
    Unreadable(Option<SessionEventRef>),
    /// The server closes the stream early, for the given reason.
    Closing {
        reason: Option<StreamClosingReason>,
        resume_after: Option<SessionEventRef>,
    },
    Ignored,
}

/// How long a stream keeps reopening while the server is unreachable.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReopenPolicy {
    /// Until the server refuses for good or shuts the stream down.
    UntilRefused,
    /// Until the server has been unreachable for the given time.
    GiveUpAfter(Duration),
}

/// A session's event stream that survives a dropped connection.
pub struct SessionEventStream {
    client: RuntimeClient,
    session: SessionId,
    role: ObserverRole,
    last_seen: Option<SessionEventRef>,
    /// Items this process read earlier, returned before the server's.
    items_read_before: VecDeque<SessionStreamItem>,
    /// Where the last gap resumed, for a gap read after the last seen event.
    gap_since_last_seen: Option<u64>,
    frames: Option<SseFrames>,
    /// A reopen under way.
    reopening: Option<Reopening>,
    /// When the server first could not serve the stream, since it last
    /// served it.
    unreachable_since: Option<Instant>,
    /// What `unreachable_since` was when the stream now open was opened.
    unreachable_since_before_open: Option<Instant>,
    /// When the stream now open was opened by a reopen.
    reopened_at: Option<Instant>,
    /// The kind of observer the stream attached as, until it reads that
    /// attach.
    unread_attach_of_this_stream: Option<ObserverKind>,
    /// An event that the stream's own attach comes after.
    event_before_attach_of_this_stream: Option<SessionEventRef>,
    /// How long to wait before the next reopen.
    reconnect_wait: Duration,
    reopen_policy: ReopenPolicy,
    source: EventSource,
    is_over: bool,
}

impl SessionEventStream {
    /// Opens the session's stream after the given event, attached in the
    /// given role.
    ///
    /// With no event given, the stream starts at the oldest event the server
    /// holds. A refusal is an error, for example when the server has no
    /// runtime API or no such session.
    ///
    /// A claim refused because the session is already claimed is retried
    /// ([`retry_while_claimed`]). Once open, the stream reopens as the given
    /// policy says ([`Self::next`]).
    pub async fn open(
        client: RuntimeClient,
        session: SessionId,
        after: Option<SessionEventRef>,
        role: ObserverRole,
        reopen_policy: ReopenPolicy,
    ) -> Result<Self, RuntimeApiError> {
        let response =
            retry_while_claimed(|| client.open_session_events(&session, after.as_ref(), role))
                .await?;
        Ok(Self {
            client,
            session,
            role,
            last_seen: after,
            items_read_before: VecDeque::new(),
            gap_since_last_seen: None,
            frames: Some(frames_of(response)),
            reopening: None,
            unreachable_since: None,
            unreachable_since_before_open: None,
            reopened_at: None,
            unread_attach_of_this_stream: Some(observer_kind_of(role)),
            event_before_attach_of_this_stream: None,
            reconnect_wait: RECONNECT_DELAY,
            reopen_policy,
            source: EventSource::Server,
            is_over: false,
        })
    }

    /// Records an event that the stream's own attach comes after, such as
    /// the `Accepted` of a run started before the stream opened. An attach
    /// of the same kind read before that event is another observer's.
    pub fn set_event_before_attach_of_this_stream(&mut self, event: SessionEventRef) {
        self.event_before_attach_of_this_stream = Some(event);
    }

    /// Opens the session's stream like [`Self::open`], replaying first what
    /// this process already read of the session.
    ///
    /// The server is then asked only for the events after the last one read.
    /// With nothing read before, the stream starts at the oldest event the
    /// server holds.
    pub async fn open_after_read_so_far(
        client: RuntimeClient,
        session: SessionId,
        role: ObserverRole,
    ) -> Result<Self, RuntimeApiError> {
        let (items, last_event) = session_history::read_so_far(&session);
        let mut stream = Self::open(
            client,
            session,
            last_event,
            role,
            ReopenPolicy::UntilRefused,
        )
        .await?;
        stream.replay_first(items);
        Ok(stream)
    }

    /// A stream of the session as this process read it, or as the copy
    /// saved on this machine holds it. It never asks the server, and ends
    /// after the last item read.
    ///
    /// `None` when nothing of the session was read or saved.
    pub fn saved_copy(client: RuntimeClient, session: SessionId) -> Option<Self> {
        let (items, last_event) = session_history::read_so_far(&session);
        if items.is_empty() {
            return None;
        }
        let mut stream = Self {
            client,
            session,
            role: ObserverRole::Watcher,
            last_seen: last_event,
            items_read_before: VecDeque::new(),
            gap_since_last_seen: None,
            frames: None,
            reopening: None,
            unreachable_since: None,
            unreachable_since_before_open: None,
            reopened_at: None,
            unread_attach_of_this_stream: None,
            event_before_attach_of_this_stream: None,
            reconnect_wait: RECONNECT_DELAY,
            reopen_policy: ReopenPolicy::UntilRefused,
            source: EventSource::SavedCopy,
            is_over: true,
        };
        stream.replay_first(items);
        Some(stream)
    }

    /// Returns the given items, read earlier, before anything else.
    fn replay_first(&mut self, items: Vec<ReadItem>) {
        self.gap_since_last_seen = match items.last() {
            Some(ReadItem::Gap { resumed_at }) => Some(*resumed_at),
            _ => None,
        };
        self.items_read_before = items
            .into_iter()
            .map(|item| match item {
                ReadItem::Event(event) => SessionStreamItem::Recorded(event),
                ReadItem::Gap { resumed_at } => SessionStreamItem::Gap { resumed_at },
            })
            .collect();
    }

    /// Where the stream's events come from.
    pub fn source(&self) -> EventSource {
        self.source
    }

    /// When a reopen first found the server unreachable, if the stream has
    /// not reopened since.
    pub fn unreachable_since(&self) -> Option<Instant> {
        self.unreachable_since
    }

    /// The client the stream reads with.
    pub fn client(&self) -> &RuntimeClient {
        &self.client
    }

    /// The session the stream reads.
    pub fn session(&self) -> &SessionId {
        &self.session
    }

    /// The last event the stream read. A later read can resume after it.
    pub fn last_seen(&self) -> Option<SessionEventRef> {
        self.last_seen
    }

    /// Returns the stream's next item.
    ///
    /// A stream that drops, or sends nothing for [`SILENCE_LIMIT`], is
    /// reopened after the last event it read, so no event repeats and none
    /// is missed. Reopening goes on, waiting
    /// longer each time up to [`MOST_RECONNECT_WAIT`], until the server
    /// answers.
    ///
    /// Returns `None` once the server has shut the stream down for good.
    /// Returns an error when the server refuses a reopen for a reason that
    /// trying again does not change, such as a session it does not have.
    ///
    /// Dropping the returned future loses nothing: a reopen under way is
    /// kept, and the next call goes on with it.
    pub async fn next(&mut self) -> Option<Result<SessionStreamItem, RuntimeApiError>> {
        if let Some(item) = self.items_read_before.pop_front() {
            return Some(Ok(item));
        }
        loop {
            if self.is_over {
                return None;
            }
            let Some(frames) = self.frames.as_mut() else {
                let wait = self.reconnect_wait;
                let reopening = match self.reopening.take() {
                    Some(reopening) => reopening,
                    None => {
                        self.reconnect_wait = (wait * 2).min(MOST_RECONNECT_WAIT);
                        self.reopen_after(wait)
                    }
                };
                let (reopened, role) = self.reopening.insert(reopening).await;
                self.reopening = None;
                match reopened {
                    Ok(response) => {
                        self.unread_attach_of_this_stream = Some(observer_kind_of(role));
                        self.unreachable_since_before_open = self.unreachable_since.take();
                        self.reopened_at = Some(Instant::now());
                        self.frames = Some(frames_of(response));
                    }
                    Err(error) if is_unreachable(&error) => {
                        tracing::debug!(%error, session = %self.session, "the session stream could not be opened again; trying again");
                        if let Some(given_up) = self.note_not_served(error) {
                            return Some(Err(given_up));
                        }
                    }
                    Err(error) => {
                        self.is_over = true;
                        return Some(Err(error));
                    }
                }
                continue;
            };
            match frames.next().await {
                Some(Ok(message)) => match frame_from_message(&message) {
                    Frame::Item(item) => {
                        match &item {
                            SessionStreamItem::Recorded(event) => {
                                self.note_attach_of_this_stream(event);
                                session_history::keep_event(&self.session, self.last_seen, event);
                                self.last_seen = Some(SessionEventRef::from(&**event));
                                self.gap_since_last_seen = None;
                            }
                            // A gap does not move the stream's place. A
                            // stream reopened after the same event, by a
                            // reconnect or a later `/attach`, gets the same
                            // gap again, so skip it.
                            SessionStreamItem::Gap { resumed_at }
                                if self.gap_since_last_seen == Some(*resumed_at) =>
                            {
                                continue;
                            }
                            SessionStreamItem::Gap { resumed_at } => {
                                self.gap_since_last_seen = Some(*resumed_at);
                                session_history::keep_gap(
                                    &self.session,
                                    self.last_seen,
                                    *resumed_at,
                                );
                            }
                            SessionStreamItem::Unreadable(_)
                            | SessionStreamItem::ServerShuttingDown => {}
                        }
                        if matches!(item, SessionStreamItem::ServerShuttingDown) {
                            self.is_over = true;
                        }
                        self.reconnect_wait = RECONNECT_DELAY;
                        return Some(Ok(item));
                    }
                    // The reader is given the event's place, so a reader
                    // waiting to read through it is not left waiting.
                    Frame::Unreadable(Some(position)) => {
                        self.last_seen = Some(position);
                        self.gap_since_last_seen = None;
                        self.reconnect_wait = RECONNECT_DELAY;
                        return Some(Ok(SessionStreamItem::Unreadable(position)));
                    }
                    Frame::Unreadable(None) => {}
                    Frame::Closing {
                        reason,
                        resume_after,
                    } => {
                        if resume_after.is_some() {
                            self.last_seen = resume_after;
                        }
                        self.frames = None;
                        if reason == Some(StreamClosingReason::ServerShuttingDown) {
                            // The stream is not reopened, so this is its
                            // last item.
                            self.is_over = true;
                            return Some(Ok(SessionStreamItem::ServerShuttingDown));
                        }
                        tracing::debug!(?reason, session = %self.session, "the server closed the session stream; reading on");
                        if reason == Some(StreamClosingReason::StoreUnavailable) {
                            // A stream the store closed soon after it was
                            // reopened was not served, so the time the server
                            // could not serve it goes on from before that
                            // reopen. One closed later starts the time again.
                            if self
                                .reopened_at
                                .is_some_and(|at| at.elapsed() < SILENCE_LIMIT)
                            {
                                self.unreachable_since = self.unreachable_since_before_open;
                            }
                            if let Some(given_up) =
                                self.note_not_served(RuntimeApiError::StoreUnavailable)
                            {
                                return Some(Err(given_up));
                            }
                        }
                    }
                    Frame::Ignored => {}
                },
                Some(Err(error)) => {
                    tracing::debug!(%error, session = %self.session, "the session stream dropped; reading on");
                    self.frames = None;
                }
                None => self.frames = None,
            }
        }
    }
}

impl SessionEventStream {
    /// Notes that the server could not serve the stream, the given error
    /// being why. Under [`ReopenPolicy::GiveUpAfter`], once the server has
    /// not served it for the policy's time, the stream is over and the
    /// error to return says so.
    fn note_not_served(&mut self, error: RuntimeApiError) -> Option<RuntimeApiError> {
        let since = *self.unreachable_since.get_or_insert_with(Instant::now);
        let ReopenPolicy::GiveUpAfter(limit) = self.reopen_policy else {
            return None;
        };
        if since.elapsed() < limit {
            return None;
        }
        self.is_over = true;
        Some(RuntimeApiError::UnreachableFor {
            time: limit,
            last_try: Box::new(error),
        })
    }

    /// Remembers the stream's observer, once the stream reads its attach:
    /// the first attach of the stream's kind after the event the attach is
    /// known to come after, if one was given.
    fn note_attach_of_this_stream(&mut self, event: &SessionEvent) {
        if let SessionEventPayload::Lifecycle(LifecycleEvent::ObserverAttached { observer, .. }) =
            &event.payload
            && self.unread_attach_of_this_stream == Some(observer.kind)
            && self
                .event_before_attach_of_this_stream
                .is_none_or(|before| before.seq < event.seq)
        {
            self.unread_attach_of_this_stream = None;
            remember_observer_of_this_cli(observer.id.clone());
        }
    }

    /// Reopens the stream after the last event it read, once the given
    /// wait is over. Gives the response and the role the stream attached
    /// in.
    ///
    /// The server may still hold this stream's claim from before the
    /// connection dropped, and refuse a new claim. The stream then reopens
    /// as a watcher, because the turn still has to be read. The next reopen
    /// tries to claim again.
    fn reopen_after(&self, wait: Duration) -> Reopening {
        let client = self.client.clone();
        let session = self.session.clone();
        let last_seen = self.last_seen;
        let role = self.role;
        Box::pin(async move {
            tokio::time::sleep(wait).await;
            let reopened = client
                .open_session_events(&session, last_seen.as_ref(), role)
                .await;
            match reopened {
                Err(RuntimeApiError::SessionClaimed { .. }) if role == ObserverRole::Claimant => {
                    tracing::warn!(%session, "the session is still claimed from before the stream dropped; reading on without the claim");
                    let reopened = client
                        .open_session_events(&session, last_seen.as_ref(), ObserverRole::Watcher)
                        .await;
                    (reopened, ObserverRole::Watcher)
                }
                reopened => (reopened, role),
            }
        })
    }
}

/// The SSE messages of a response.
///
/// A response that sends nothing for [`SILENCE_LIMIT`] ends with an error,
/// since its connection may have died without closing.
fn frames_of(response: reqwest::Response) -> SseFrames {
    let chunks = Box::pin(response.bytes_stream());
    let chunks = futures_util::stream::unfold(chunks, |mut chunks| async move {
        let chunk = match tokio::time::timeout(SILENCE_LIMIT, chunks.next()).await {
            Ok(Some(chunk)) => chunk.map_err(std::io::Error::other),
            Ok(None) => return None,
            Err(_) => Err(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                "the server sent nothing, not even a heartbeat",
            )),
        };
        Some((chunk, chunks))
    });
    Box::pin(chunks.eventsource())
}

/// Whether the server could not answer the request: it could not be
/// reached, did not answer in time, or answered with a server error, as a
/// proxy in front of it does while it is down.
pub fn is_unreachable(error: &RuntimeApiError) -> bool {
    match error {
        RuntimeApiError::Unreachable(_)
        | RuntimeApiError::NoAnswer
        | RuntimeApiError::StoreUnavailable => true,
        RuntimeApiError::Refused { status, .. } => status.is_server_error(),
        _ => false,
    }
}

/// Reads one SSE message of the stream.
fn frame_from_message(message: &eventsource_stream::Event) -> Frame {
    match message.event.as_str() {
        "" | "message" => match serde_json::from_str::<SessionEvent>(&message.data) {
            Ok(event) => Frame::Item(SessionStreamItem::Recorded(Box::new(event))),
            Err(error) => {
                tracing::debug!(%error, "a session event this build cannot read");
                Frame::Unreadable(serde_json::from_str::<SessionEventRef>(&message.data).ok())
            }
        },
        message_names::UNKNOWN => {
            Frame::Unreadable(serde_json::from_str::<SessionEventRef>(&message.data).ok())
        }
        message_names::GAP => match serde_json::from_str::<Gap>(&message.data) {
            Ok(Gap { resumed_at }) => Frame::Item(SessionStreamItem::Gap {
                resumed_at: resumed_at.get(),
            }),
            Err(_) => Frame::Ignored,
        },
        message_names::STREAM_CLOSING => closing_frame(&message.data),
        _ => Frame::Ignored,
    }
}

/// Reads a `stream_closing` message.
///
/// A reason this build does not know still closes the stream, and the
/// message's `resume_after` is still read.
fn closing_frame(data: &str) -> Frame {
    if let Ok(StreamClosing {
        reason,
        resume_after,
    }) = serde_json::from_str::<StreamClosing>(data)
    {
        return Frame::Closing {
            reason: Some(reason),
            resume_after,
        };
    }
    let Ok(message) = serde_json::from_str::<serde_json::Value>(data) else {
        return Frame::Ignored;
    };
    Frame::Closing {
        reason: None,
        resume_after: message
            .get("resume_after")
            .and_then(|place| serde_json::from_value(place.clone()).ok()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const EVENT_ID: &str = "0191e8c0-2222-7000-8000-000000000001";
    const RUN_ID: &str = "0191e8c0-1111-7000-8000-000000000001";

    fn message(event: &str, data: serde_json::Value) -> eventsource_stream::Event {
        eventsource_stream::Event {
            event: event.to_owned(),
            data: data.to_string(),
            id: String::new(),
            retry: None,
        }
    }

    fn text_delta(seq: u64) -> serde_json::Value {
        json!({
            "session_id": "cs_1:solo:0",
            "run_id": RUN_ID,
            "id": EVENT_ID,
            "seq": seq,
            "at": 1_765_195_200_000_u64,
            "payload": {
                "kind": "agent",
                "event": {
                    "agent": { "agent_id": "main" },
                    "payload": { "type": "text_delta", "content": "Hi" }
                }
            }
        })
    }

    #[test]
    fn an_unnamed_message_is_a_recorded_event() {
        let Frame::Item(SessionStreamItem::Recorded(event)) =
            frame_from_message(&message("message", text_delta(3)))
        else {
            panic!("a recorded event");
        };
        assert_eq!(event.seq.get(), 3);
    }

    #[test]
    fn an_unreadable_message_keeps_its_place() {
        let unreadable = json!({ "id": EVENT_ID, "seq": 4, "payload": "not an event" });
        let Frame::Unreadable(Some(position)) = frame_from_message(&message("", unreadable)) else {
            panic!("an unreadable event with its place");
        };
        assert_eq!(position.seq.get(), 4);

        let marker =
            json!({ "session_id": "s", "id": EVENT_ID, "seq": 5, "at": 1_765_195_200_000_u64 });
        let Frame::Unreadable(Some(position)) = frame_from_message(&message("unknown", marker))
        else {
            panic!("an unknown event with its place");
        };
        assert_eq!(position.seq.get(), 5);
    }

    #[test]
    fn a_gap_says_where_the_stream_resumes() {
        let Frame::Item(SessionStreamItem::Gap { resumed_at }) =
            frame_from_message(&message("gap", json!({ "resumed_at": 9 })))
        else {
            panic!("a gap");
        };
        assert_eq!(resumed_at, 9);
    }

    #[test]
    fn a_closing_message_names_its_reason_and_place() {
        let closing = json!({
            "reason": "store_unavailable",
            "resume_after": { "id": EVENT_ID, "seq": 7 }
        });
        let Frame::Closing {
            reason,
            resume_after,
        } = frame_from_message(&message("stream_closing", closing))
        else {
            panic!("a closing message");
        };
        assert_eq!(reason, Some(StreamClosingReason::StoreUnavailable));
        assert_eq!(resume_after.map(|event| event.seq.get()), Some(7));
    }

    #[test]
    fn a_closing_message_with_a_reason_this_build_does_not_know_still_closes() {
        let closing = json!({
            "reason": "a_later_reason",
            "resume_after": { "id": EVENT_ID, "seq": 7 }
        });
        let Frame::Closing {
            reason,
            resume_after,
        } = frame_from_message(&message("stream_closing", closing))
        else {
            panic!("a closing message");
        };
        assert_eq!(reason, None);
        assert_eq!(resume_after.map(|event| event.seq.get()), Some(7));
    }

    #[tokio::test]
    async fn a_dropped_stream_reads_on_after_the_last_event() {
        let first = format!("data: {}\n\n", text_delta(1));
        let second = format!(
            "data: {}\n\nevent: stream_closing\ndata: {}\n\n",
            text_delta(2),
            json!({ "reason": "server_shutting_down", "resume_after": { "id": EVENT_ID, "seq": 2 } })
        );
        let (address, request_lines) =
            crate::test_fixtures::serve_sse_bodies(vec![first, second]).await;
        let mut config = crate::test_fixtures::app_config();
        config.api_url = format!("http://{address}");
        let session = SessionId::new("cs_1:solo:0").expect("a session id");
        let mut stream = SessionEventStream::open(
            crate::test_fixtures::runtime_client(config),
            session,
            None,
            ObserverRole::Watcher,
            ReopenPolicy::UntilRefused,
        )
        .await
        .expect("the stream opens");

        let mut numbers = Vec::new();
        while let Some(item) = stream.next().await {
            match item.expect("an item") {
                SessionStreamItem::Recorded(event) => numbers.push(event.seq.get()),
                SessionStreamItem::ServerShuttingDown => numbers.push(0),
                SessionStreamItem::Gap { .. } | SessionStreamItem::Unreadable(_) => {
                    panic!("no gap and nothing unreadable")
                }
            }
        }
        assert_eq!(numbers, [1, 2, 0]);
        let request_lines = request_lines.lock().expect("the request lines").clone();
        assert_eq!(request_lines.len(), 2, "{request_lines:?}");
        assert!(
            request_lines[1].contains(&format!("after_id={EVENT_ID}&after_seq=1")),
            "{request_lines:?}"
        );
    }

    fn observer_attached(seq: u64, observer: &str, kind: &str) -> serde_json::Value {
        json!({
            "session_id": "cs_1:solo:0",
            "id": EVENT_ID,
            "seq": seq,
            "at": 1_765_195_200_000_u64,
            "payload": { "kind": "lifecycle", "event": {
                "type": "observer_attached",
                "observer": { "id": observer, "kind": kind, "presence": false },
            } },
        })
    }

    #[tokio::test]
    async fn a_stream_takes_the_first_attach_of_its_kind_as_its_own() {
        let claimant = "ob_00000000000000000000000000000c1a";
        let watcher = "ob_00000000000000000000000000000a7c";
        let someone_else = "ob_00000000000000000000000000000e15";
        let body = format!(
            "data: {}\n\ndata: {}\n\ndata: {}\n\nevent: stream_closing\ndata: {}\n\n",
            observer_attached(1, claimant, "claiming"),
            observer_attached(2, watcher, "collecting"),
            observer_attached(3, someone_else, "collecting"),
            json!({ "reason": "server_shutting_down", "resume_after": { "id": EVENT_ID, "seq": 3 } })
        );
        let (address, _) = crate::test_fixtures::serve_sse_bodies(vec![body]).await;
        let mut config = crate::test_fixtures::app_config();
        config.api_url = format!("http://{address}");
        let session = SessionId::new("cs_1:solo:0").expect("a session id");
        let mut stream = SessionEventStream::open(
            crate::test_fixtures::runtime_client(config),
            session,
            None,
            ObserverRole::Watcher,
            ReopenPolicy::UntilRefused,
        )
        .await
        .expect("the stream opens");
        while stream.next().await.is_some() {}

        let is_this_clis = |id: &str| is_observer_of_this_cli(&ObserverId::new(id).expect("an id"));
        assert!(is_this_clis(watcher));
        assert!(!is_this_clis(claimant));
        assert!(!is_this_clis(someone_else));
    }

    #[tokio::test]
    async fn a_stream_that_keeps_ending_empty_reopens_until_it_reads() {
        let mut bodies = vec![String::new(); 6];
        bodies.push(format!(
            "data: {}\n\nevent: stream_closing\ndata: {}\n\n",
            text_delta(1),
            json!({ "reason": "server_shutting_down", "resume_after": { "id": EVENT_ID, "seq": 1 } })
        ));
        let (address, request_lines) = crate::test_fixtures::serve_sse_bodies(bodies).await;
        let mut config = crate::test_fixtures::app_config();
        config.api_url = format!("http://{address}");
        let session = SessionId::new("cs_1:solo:0").expect("a session id");
        let mut stream = SessionEventStream::open(
            crate::test_fixtures::runtime_client(config),
            session,
            None,
            ObserverRole::Watcher,
            ReopenPolicy::UntilRefused,
        )
        .await
        .expect("the stream opens");

        let Some(Ok(SessionStreamItem::Recorded(event))) = stream.next().await else {
            panic!("the event after the empty bodies");
        };
        assert_eq!(event.seq.get(), 1);
        assert_eq!(request_lines.lock().expect("the request lines").len(), 7);
    }

    #[tokio::test]
    async fn a_store_that_keeps_closing_the_stream_counts_toward_giving_up() {
        let closed_by_the_store = || {
            crate::test_fixtures::CannedResponse::sse(format!(
                "event: stream_closing\ndata: {}\n\n",
                json!({ "reason": "store_unavailable", "resume_after": null })
            ))
        };
        let (address, requests) = crate::test_fixtures::serve_responses(
            std::iter::repeat_with(closed_by_the_store)
                .take(200)
                .collect(),
        )
        .await;
        let mut config = crate::test_fixtures::app_config();
        config.api_url = format!("http://{address}");
        let mut stream = SessionEventStream::open(
            crate::test_fixtures::runtime_client(config),
            SessionId::new("cs_1:solo:0").expect("a session id"),
            None,
            ObserverRole::Watcher,
            ReopenPolicy::GiveUpAfter(Duration::from_millis(150)),
        )
        .await
        .expect("the stream opens");

        let next = tokio::time::timeout(Duration::from_secs(2), stream.next())
            .await
            .expect("the stream gives up");

        let Some(Err(RuntimeApiError::UnreachableFor { last_try, .. })) = next else {
            panic!("the stream gives up, not {next:?}");
        };
        assert!(
            matches!(*last_try, RuntimeApiError::StoreUnavailable),
            "{last_try:?}"
        );
        let reopens = requests.lock().expect("the requests").len();
        assert!(
            reopens < 200,
            "it gave up before the server stopped answering"
        );
    }

    #[tokio::test]
    async fn a_stream_that_goes_silent_is_reopened_after_the_last_event() {
        let first = format!("data: {}\n\n", text_delta(1));
        let second = format!(
            "data: {}\n\nevent: stream_closing\ndata: {}\n\n",
            text_delta(2),
            json!({ "reason": "server_shutting_down", "resume_after": { "id": EVENT_ID, "seq": 2 } })
        );
        let (address, requests) = crate::test_fixtures::serve_responses(vec![
            crate::test_fixtures::CannedResponse::sse_left_open(first),
            crate::test_fixtures::CannedResponse::sse(second),
        ])
        .await;
        let mut config = crate::test_fixtures::app_config();
        config.api_url = format!("http://{address}");
        let session = SessionId::new("cs_1:solo:0").expect("a session id");
        let mut stream = SessionEventStream::open(
            crate::test_fixtures::runtime_client(config),
            session,
            None,
            ObserverRole::Watcher,
            ReopenPolicy::UntilRefused,
        )
        .await
        .expect("the stream opens");

        let mut numbers = Vec::new();
        while let Some(item) = stream.next().await {
            if let SessionStreamItem::Recorded(event) = item.expect("an item") {
                numbers.push(event.seq.get());
            }
        }
        assert_eq!(numbers, [1, 2]);
        let requests = requests.lock().expect("the requests").clone();
        assert_eq!(requests.len(), 2, "{requests:?}");
        assert!(
            requests[1]
                .line
                .contains(&format!("after_id={EVENT_ID}&after_seq=1")),
            "{requests:?}"
        );
    }

    #[tokio::test]
    async fn a_claimant_still_held_from_before_a_drop_reads_on_as_a_watcher_until_it_claims_again()
    {
        use crate::test_fixtures::session_events::{frame, started, text_delta};
        use crate::test_fixtures::{CannedResponse, serve_responses};
        const RUN: &str = "0193b1a0-0000-7000-8000-000000000001";
        let (address, requests) = serve_responses(vec![
            CannedResponse::sse(frame(1, Some(RUN), started("q"))),
            CannedResponse::json(
                409,
                json!({ "error": { "message": "the session is claimed", "type": "session_claimed" } }),
            ),
            CannedResponse::sse(frame(2, Some(RUN), text_delta("a"))),
            CannedResponse::sse(frame(3, Some(RUN), text_delta("b"))),
        ])
        .await;
        let mut config = crate::test_fixtures::app_config();
        config.api_url = format!("http://{address}");
        let session = SessionId::new("cs_1:solo:0").expect("a session id");
        let mut stream = SessionEventStream::open(
            crate::test_fixtures::runtime_client(config),
            session,
            None,
            ObserverRole::Claimant,
            ReopenPolicy::UntilRefused,
        )
        .await
        .expect("the stream opens");

        let mut numbers = Vec::new();
        for _ in 0..3 {
            match stream.next().await {
                Some(Ok(SessionStreamItem::Recorded(event))) => numbers.push(event.seq.get()),
                other => panic!("a recorded event, not {other:?}"),
            }
        }
        assert_eq!(numbers, [1, 2, 3]);
        let lines: Vec<String> = requests
            .lock()
            .expect("the requests")
            .iter()
            .map(|request| request.line.clone())
            .collect();
        assert!(lines[0].contains("claim=true&presence=true"), "{lines:?}");
        assert!(lines[1].contains("claim=true&presence=true"), "{lines:?}");
        assert!(!lines[2].contains("claim"), "{lines:?}");
        assert!(lines[3].contains("claim=true&presence=true"), "{lines:?}");
    }

    #[tokio::test]
    async fn a_gap_sent_again_after_a_reconnect_is_given_once() {
        use crate::test_fixtures::session_events::{frame, started, text_delta};
        use crate::test_fixtures::{CannedResponse, serve_responses};
        const RUN: &str = "0193b1a0-0000-7000-8000-000000000001";
        let gap = "event: gap\ndata: {\"resumed_at\":5}\n\n";
        let (address, _requests) = serve_responses(vec![
            CannedResponse::sse(format!("{}{gap}", frame(1, Some(RUN), started("q")))),
            CannedResponse::sse(format!("{gap}{}", frame(5, Some(RUN), text_delta("a")))),
        ])
        .await;
        let mut config = crate::test_fixtures::app_config();
        config.api_url = format!("http://{address}");
        let session = SessionId::new("cs_gap_sent_again").expect("a session id");
        let mut stream = SessionEventStream::open(
            crate::test_fixtures::runtime_client(config),
            session,
            None,
            ObserverRole::Watcher,
            ReopenPolicy::UntilRefused,
        )
        .await
        .expect("the stream opens");

        let mut items = Vec::new();
        for _ in 0..3 {
            match stream.next().await {
                Some(Ok(SessionStreamItem::Recorded(event))) => items.push(event.seq.get()),
                Some(Ok(SessionStreamItem::Gap { resumed_at })) => items.push(resumed_at + 1000),
                other => panic!("an event or a gap, not {other:?}"),
            }
        }
        assert_eq!(items, [1, 1005, 5]);
    }

    #[tokio::test]
    async fn a_claim_refused_while_the_last_claim_is_let_go_is_tried_again() {
        use crate::test_fixtures::session_events::{frame, started};
        use crate::test_fixtures::{CannedResponse, serve_responses};
        const RUN: &str = "0193b1a0-0000-7000-8000-000000000001";
        let claimed = || {
            CannedResponse::json(
                409,
                json!({ "error": { "message": "the session is claimed", "type": "session_claimed" } }),
            )
        };
        let (address, requests) = serve_responses(vec![
            claimed(),
            claimed(),
            CannedResponse::sse(frame(1, Some(RUN), started("q"))),
        ])
        .await;
        let mut config = crate::test_fixtures::app_config();
        config.api_url = format!("http://{address}");
        let session = SessionId::new("cs_1:solo:0").expect("a session id");
        let mut stream = SessionEventStream::open(
            crate::test_fixtures::runtime_client(config),
            session,
            None,
            ObserverRole::Claimant,
            ReopenPolicy::UntilRefused,
        )
        .await
        .expect("the stream opens once the claim is let go");
        assert!(matches!(
            stream.next().await,
            Some(Ok(SessionStreamItem::Recorded(_)))
        ));
        assert_eq!(requests.lock().expect("the requests").len(), 3);
    }

    #[tokio::test]
    async fn a_claim_held_by_another_client_is_refused() {
        use crate::test_fixtures::{CannedResponse, serve_responses};
        let claimed = (0..20)
            .map(|_| {
                CannedResponse::json(
                    409,
                    json!({ "error": { "message": "the session is claimed", "type": "session_claimed" } }),
                )
            })
            .collect();
        let (address, _requests) = serve_responses(claimed).await;
        let mut config = crate::test_fixtures::app_config();
        config.api_url = format!("http://{address}");
        let session = SessionId::new("cs_1:solo:0").expect("a session id");
        let opened = SessionEventStream::open(
            crate::test_fixtures::runtime_client(config),
            session,
            None,
            ObserverRole::Claimant,
            ReopenPolicy::UntilRefused,
        )
        .await;
        assert!(matches!(
            opened,
            Err(RuntimeApiError::SessionClaimed { .. })
        ));
    }

    #[tokio::test]
    async fn a_reopen_goes_on_across_reads_cut_short_and_notes_an_unreachable_server() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("a local port");
        let address = listener.local_addr().expect("an address");
        // The server sends one event and goes away, so every reopen finds
        // nothing listening.
        tokio::spawn(async move {
            let Ok((mut socket, _)) = listener.accept().await else {
                return;
            };
            drop(listener);
            let mut request = vec![0_u8; 4096];
            let _ = socket.read(&mut request).await;
            let head = "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\n\r\n";
            let body = format!("data: {}\n\n", text_delta(1));
            let _ = socket.write_all(format!("{head}{body}").as_bytes()).await;
        });
        let mut config = crate::test_fixtures::app_config();
        config.api_url = format!("http://{address}");
        let session = SessionId::new("cs_1:solo:0").expect("a session id");
        let mut stream = SessionEventStream::open(
            crate::test_fixtures::runtime_client(config),
            session,
            None,
            ObserverRole::Watcher,
            ReopenPolicy::UntilRefused,
        )
        .await
        .expect("the stream opens");
        assert!(matches!(
            stream.next().await,
            Some(Ok(SessionStreamItem::Recorded(_)))
        ));

        // Each read is cut short before the wait for a reopen is over, as
        // a watch's timer cuts its reads short.
        let noted = tokio::time::timeout(Duration::from_secs(5), async {
            while stream.unreachable_since().is_none() {
                let _ = tokio::time::timeout(RECONNECT_DELAY / 2, stream.next()).await;
            }
        })
        .await;

        assert!(noted.is_ok(), "the reopen got as far as the server");
    }
}
