//! Follows a session's stream one run at a time.
//!
//! A turn reads the run it started. `/attach` reads each run as it comes.

use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use aura_events::RunId;
use aura_events::run::{LifecycleEvent, SessionEvent, SessionEventPayload, SessionEventRef};
use reqwest::StatusCode;

use crate::api::run_reply::RunReply;
use crate::api::runtime::{RuntimeApiError, SessionSummary};
use crate::api::session_events::{EventSource, SessionEventStream, SessionStreamItem};
use crate::api::stream::{StreamHandler, wait_for_cancel};

/// How long to wait before reading the session again after a read failed.
const READ_SESSION_AGAIN_AFTER: Duration = Duration::from_secs(2);

/// A read of the session's summary that is under way.
type SessionRead = Pin<Box<dyn Future<Output = Result<SessionSummary, RuntimeApiError>> + Send>>;

/// What a read of one run takes next: an item of the stream, or the
/// session's summary.
enum NextForRun {
    Item(Option<SessionStreamItem>),
    Session(Result<SessionSummary, RuntimeApiError>),
}

/// A run and the `Accepted` event that began it on its session's stream.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AcceptedRun {
    pub run_id: RunId,
    pub accepted_event: SessionEventRef,
}

/// The start of a run, as the follower first reads it.
#[derive(Debug)]
pub struct RunStart {
    pub run_id: RunId,
    /// The prompt from the run's `Started` event.
    pub prompt: Option<String>,
}

/// Why a read of one run stopped.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReadStop {
    /// The run's ending was read.
    RunEnded,
    /// A gap took the run's ending.
    RunEndingLost,
    /// The caller cancelled the read.
    Cancelled,
    /// The server ended the stream.
    StreamOver,
    /// The stream could not be reopened, for the given error.
    StreamFailed { error: String },
}

/// What a read up to a given last run finds next.
#[derive(Debug)]
pub enum NextRunUpTo {
    /// A run started.
    Started(RunStart),
    /// The last run is over, and no run is left to read before it ends.
    LastRunOver,
}

/// The session as the server described it after a gap.
#[derive(Debug, Clone, Copy)]
struct SessionAfterGap {
    /// The run going on the session then.
    current_run: Option<RunId>,
    /// The number of the session's newest event then, 0 for none.
    newest_event: u64,
}

/// A session's stream, read one run at a time.
pub struct SessionFollow {
    events: SessionEventStream,
    /// An event already read that belongs to the next read.
    held_event: Option<Box<SessionEvent>>,
    /// The runs the follower knows have ended.
    ended_runs: HashSet<RunId>,
    /// The `Accepted` event of each run whose acceptance the follower read.
    accepted_events: HashMap<RunId, SessionEventRef>,
    /// The number of the last event the stream read, skipped as unreadable,
    /// or a gap passed over.
    read_through: u64,
    /// The newest reading of the session after a gap.
    session_after_gap: Option<SessionAfterGap>,
    is_over: bool,
    /// Why the stream could not be reopened, until a read reports it.
    stream_error: Option<String>,
}

impl SessionFollow {
    pub fn new(events: SessionEventStream) -> Self {
        let read_through = events.last_seen().map_or(0, |event| event.seq.get());
        Self {
            events,
            held_event: None,
            ended_runs: HashSet::new(),
            accepted_events: HashMap::new(),
            read_through,
            session_after_gap: None,
            is_over: false,
            stream_error: None,
        }
    }

    pub fn session(&self) -> &aura_events::SessionId {
        self.events.session()
    }

    /// The last event the stream read.
    pub fn last_seen(&self) -> Option<SessionEventRef> {
        self.events.last_seen()
    }

    /// The given run with its `Accepted` event, if the follower read it.
    pub fn accepted_run(&self, run_id: RunId) -> Option<AcceptedRun> {
        self.accepted_events
            .get(&run_id)
            .map(|accepted_event| AcceptedRun {
                run_id,
                accepted_event: *accepted_event,
            })
    }

    /// Whether the server ended the stream, or the stream could not be
    /// reopened.
    #[cfg(test)]
    pub fn is_over(&self) -> bool {
        self.is_over
    }

    /// Reads until a run starts ([`Self::run_started_by`]), and returns that
    /// run. Returns `None` once the read is cancelled or the stream is over.
    pub async fn next_run(
        &mut self,
        cancel: &Arc<AtomicBool>,
        handler: &mut impl StreamHandler,
    ) -> Option<RunStart> {
        loop {
            let item = match self.held_event.take() {
                Some(event) => SessionStreamItem::Recorded(event),
                None => self.next_item(cancel).await?,
            };
            if let Some(start) = self.run_started_by(item, handler) {
                return Some(start);
            }
        }
    }

    /// Reads until a run starts, as [`Self::next_run`] does, or until the
    /// given run is over with no run left to read before its ending.
    ///
    /// The given run must already be accepted on the session. Then once
    /// the session no longer shows it as its live run, its ending is no
    /// later than the session's newest event. So after a gap, which may
    /// have taken every event of the run, the read asks the server for the
    /// session, and once the stream has read through the session's newest
    /// event then, the run is over.
    pub async fn next_run_up_to(
        &mut self,
        last_run: RunId,
        cancel: &Arc<AtomicBool>,
        handler: &mut impl StreamHandler,
    ) -> Option<NextRunUpTo> {
        let mut session_read: Option<SessionRead> = None;
        loop {
            if self.ended_runs.contains(&last_run) || self.is_read_past_ending_of(last_run) {
                return Some(NextRunUpTo::LastRunOver);
            }
            let next = match (self.held_event.take(), session_read.as_mut()) {
                (Some(event), _) => NextForRun::Item(Some(SessionStreamItem::Recorded(event))),
                (None, Some(read)) => tokio::select! {
                    summary = read => NextForRun::Session(summary),
                    item = self.next_item(cancel) => NextForRun::Item(item),
                },
                (None, None) => NextForRun::Item(self.next_item(cancel).await),
            };
            let item = match next {
                NextForRun::Item(item) => item?,
                NextForRun::Session(summary) => {
                    session_read = self.keep_session_after_gap(summary);
                    continue;
                }
            };
            if matches!(item, SessionStreamItem::Gap { .. }) {
                session_read = self.read_session_after(Duration::ZERO);
            }
            if let Some(start) = self.run_started_by(item, handler) {
                return Some(NextRunUpTo::Started(start));
            }
        }
    }

    /// Whether the stream has read through the session's newest event as
    /// the server described it after a gap, while the given run was no
    /// longer live. The run's ending is then behind the read.
    fn is_read_past_ending_of(&self, run: RunId) -> bool {
        self.session_after_gap.is_some_and(|session| {
            session.current_run != Some(run) && self.read_through >= session.newest_event
        })
    }

    /// Keeps the session's summary read after a gap. A server that holds
    /// no run of the session has nothing newer to send.
    ///
    /// Returns a new read when this one failed for another reason.
    fn keep_session_after_gap(
        &mut self,
        summary: Result<SessionSummary, RuntimeApiError>,
    ) -> Option<SessionRead> {
        match summary {
            Ok(summary) => {
                self.session_after_gap = Some(SessionAfterGap {
                    current_run: summary.current_run,
                    newest_event: summary.latest_event.map_or(0, |event| event.seq.get()),
                });
                None
            }
            Err(RuntimeApiError::Refused { status, .. }) if status == StatusCode::NOT_FOUND => {
                self.session_after_gap = Some(SessionAfterGap {
                    current_run: None,
                    newest_event: 0,
                });
                None
            }
            Err(error) => {
                tracing::debug!(%error, session = %self.events.session(), "could not read the session after a gap");
                self.read_session_after(READ_SESSION_AGAIN_AFTER)
            }
        }
    }

    /// The run the given item starts, if it starts one.
    ///
    /// A run starts with its `Started` event. If the stream missed that
    /// event, the run starts with the first thing its agent said, and the
    /// prompt is `None`. That event is kept for the read of the run.
    ///
    /// Lifecycle events outside a run's reply go to the handler.
    fn run_started_by(
        &mut self,
        item: SessionStreamItem,
        handler: &mut impl StreamHandler,
    ) -> Option<RunStart> {
        let event = match item {
            SessionStreamItem::Recorded(event) => event,
            SessionStreamItem::Gap { resumed_at } => {
                handler.on_session_gap(resumed_at);
                return None;
            }
            SessionStreamItem::Unreadable(_) => return None,
            SessionStreamItem::ServerShuttingDown => {
                self.is_over = true;
                return None;
            }
        };
        let Some(run_id) = event.run_id else {
            if matches!(event.payload, SessionEventPayload::Lifecycle(_)) {
                handler.on_lifecycle_event(&event);
            }
            return None;
        };
        match &event.payload {
            SessionEventPayload::Lifecycle(LifecycleEvent::Started { prompt, .. })
                if !self.ended_runs.contains(&run_id) =>
            {
                let prompt = Some(prompt.clone());
                self.held_event = Some(event);
                Some(RunStart { run_id, prompt })
            }
            // Other lifecycle events of a run are notes and start
            // nothing. Examples: its `Accepted`, an observer detaching
            // after its ending, or an ending without a start.
            SessionEventPayload::Lifecycle(lifecycle) => {
                if lifecycle.ends_run() {
                    self.ended_runs.insert(run_id);
                }
                handler.on_lifecycle_event(&event);
                None
            }
            SessionEventPayload::Agent(_) if self.ended_runs.contains(&run_id) => None,
            SessionEventPayload::Agent(_) => {
                // The stream missed this run's `Started`. Either the
                // stream joined partway through the run, or a gap took
                // its start.
                self.held_event = Some(event);
                Some(RunStart {
                    run_id,
                    prompt: None,
                })
            }
            // A kind of event this CLI does not know.
            _ => None,
        }
    }

    /// Reads the run's events into a reply until the run ends.
    ///
    /// Events before the run's first event are skipped, as long as no gap
    /// comes first. Session lifecycle events read while the run goes on
    /// also go to the handler.
    ///
    /// The read also stops when the caller cancels or the stream is over.
    /// The reply then holds what was read so far.
    ///
    /// After a gap, the run's ending may be among the events the gap took,
    /// and on an idle session nothing after it would say so. So the read
    /// also asks the server for the session. If the run is no longer the
    /// session's live run, its ending is no later than the session's newest
    /// event then. Once the stream has read through that event without the
    /// ending, the gap took it.
    pub async fn read_run(
        &mut self,
        run_id: RunId,
        cancel: &Arc<AtomicBool>,
        handler: &mut impl StreamHandler,
    ) -> (RunReply, ReadStop) {
        self.read_run_skipping_earlier_events(run_id, None, cancel, handler)
            .await
    }

    /// Reads the run into a reply as [`Self::read_run`] does, from a stream
    /// that may start well before the run's `Accepted`.
    ///
    /// Until the read sees the run, everything placed before its `Accepted`
    /// is skipped and goes to no handler: events of earlier runs, observers
    /// coming and going, and a gap that resumes at or before the
    /// `Accepted`, since that gap took nothing of the run.
    pub async fn read_accepted_run(
        &mut self,
        run: AcceptedRun,
        cancel: &Arc<AtomicBool>,
        handler: &mut impl StreamHandler,
    ) -> (RunReply, ReadStop) {
        self.read_run_skipping_earlier_events(run.run_id, Some(run.accepted_event), cancel, handler)
            .await
    }

    async fn read_run_skipping_earlier_events(
        &mut self,
        run_id: RunId,
        accepted_event: Option<SessionEventRef>,
        cancel: &Arc<AtomicBool>,
        handler: &mut impl StreamHandler,
    ) -> (RunReply, ReadStop) {
        let mut reply = RunReply::new(run_id);
        let mut has_seen_run = false;
        let mut has_seen_gap = false;
        let mut session_read: Option<SessionRead> = None;
        // The number of the last event that can be the run's ending.
        let mut last_event_for_ending: Option<u64> = None;
        if let Some(event) = self.held_event.take() {
            has_seen_run = event.run_id == Some(run_id);
            reply.apply(&event, handler);
        }
        loop {
            if reply.ending().is_some() {
                self.ended_runs.insert(run_id);
                return (reply, ReadStop::RunEnded);
            }
            if last_event_for_ending.is_some_and(|last| self.read_through >= last) {
                self.ended_runs.insert(run_id);
                return (reply, ReadStop::RunEndingLost);
            }
            let next = match session_read.as_mut() {
                Some(read) => tokio::select! {
                    summary = read => NextForRun::Session(summary),
                    item = self.next_item(cancel) => NextForRun::Item(item),
                },
                None => NextForRun::Item(self.next_item(cancel).await),
            };
            let item = match next {
                NextForRun::Item(item) => item,
                // A live run's ending is still to come. Only a reading
                // taken during this read counts: an earlier one may be
                // from before this run was accepted.
                NextForRun::Session(summary) => {
                    session_read = self.keep_session_after_gap(summary);
                    if session_read.is_none() {
                        last_event_for_ending = self
                            .session_after_gap
                            .filter(|session| session.current_run != Some(run_id))
                            .map(|session| session.newest_event);
                    }
                    continue;
                }
            };
            let Some(item) = item else {
                let stop = if cancel.load(Ordering::Relaxed) {
                    ReadStop::Cancelled
                } else if let Some(error) = self.stream_error.take() {
                    ReadStop::StreamFailed { error }
                } else {
                    ReadStop::StreamOver
                };
                return (reply, stop);
            };
            if !has_seen_run
                && accepted_event.is_some_and(|accepted| is_placed_before(&item, accepted))
            {
                continue;
            }
            match item {
                SessionStreamItem::Recorded(event) => match event.run_id {
                    Some(id) if id == run_id => {
                        has_seen_run = true;
                        reply.apply(&event, handler);
                    }
                    Some(id) if self.ended_runs.contains(&id) => {
                        if matches!(event.payload, SessionEventPayload::Lifecycle(_)) {
                            handler.on_lifecycle_event(&event);
                        }
                    }
                    // A session runs one run at a time. An event of another
                    // run means a gap took this run's ending. Keep the event
                    // for the next read.
                    Some(_) if has_seen_run || has_seen_gap => {
                        self.ended_runs.insert(run_id);
                        self.held_event = Some(event);
                        return (reply, ReadStop::RunEndingLost);
                    }
                    Some(_) => {}
                    None => {
                        if matches!(event.payload, SessionEventPayload::Lifecycle(_)) {
                            if has_seen_run {
                                handler.on_lifecycle_event(&event);
                            }
                            // While a run is live, an attach or detach names
                            // it. One that names no run after a gap means the
                            // gap took the run's ending. A stream that reopens
                            // attaches again, so a gap read on a reopen is
                            // followed by such an event. Without a gap, the
                            // ending is still to come.
                            if has_seen_gap {
                                self.ended_runs.insert(run_id);
                                return (reply, ReadStop::RunEndingLost);
                            }
                        }
                    }
                },
                // A gap before the run's first event may have taken the
                // run's start, so the handler hears of every gap.
                SessionStreamItem::Unreadable(_) => {}
                SessionStreamItem::Gap { resumed_at } => {
                    has_seen_gap = true;
                    handler.on_session_gap(resumed_at);
                    // Past the run's start, or the event after its
                    // `Accepted`, the gap took some of the run's events, and
                    // its answer may be missing a part even if its ending
                    // comes.
                    let took_run_events = has_seen_run
                        || accepted_event
                            .is_none_or(|accepted| resumed_at > accepted.seq.get() + 1);
                    if took_run_events {
                        reply.note_lost_events();
                    }
                    if last_event_for_ending.is_none() {
                        session_read = self.read_session_after(Duration::ZERO);
                    }
                }
                SessionStreamItem::ServerShuttingDown => {
                    self.is_over = true;
                    return (reply, ReadStop::StreamOver);
                }
            }
        }
    }

    /// Reads the session's summary after the given wait.
    ///
    /// `None` for a stream of the saved copy, which never asks the server.
    /// A gap there is passed over without a summary.
    fn read_session_after(&self, wait: Duration) -> Option<SessionRead> {
        if self.events.source() == EventSource::SavedCopy {
            return None;
        }
        let client = self.events.client().clone();
        let session = self.events.session().clone();
        Some(Box::pin(async move {
            tokio::time::sleep(wait).await;
            client.session(&session).await
        }))
    }

    /// Returns the stream's next item, or `None` once the read is cancelled
    /// or the stream is over.
    async fn next_item(&mut self, cancel: &Arc<AtomicBool>) -> Option<SessionStreamItem> {
        if self.is_over || cancel.load(Ordering::Relaxed) {
            return None;
        }
        let item = tokio::select! {
            biased;
            () = wait_for_cancel(cancel) => return None,
            item = self.events.next() => item,
        };
        match item {
            Some(Ok(item)) => {
                match &item {
                    SessionStreamItem::Recorded(event) => {
                        self.read_through = self.read_through.max(event.seq.get());
                    }
                    SessionStreamItem::Unreadable(event) => {
                        self.read_through = self.read_through.max(event.seq.get());
                    }
                    // The numbers before a gap may not be the numbers after
                    // it: a server that restarted numbers the session again
                    // from 1. So the read goes on from where the stream
                    // resumed, which may be below what was read before.
                    SessionStreamItem::Gap { resumed_at } => {
                        self.read_through = resumed_at.saturating_sub(1);
                    }
                    SessionStreamItem::ServerShuttingDown => {}
                }
                if let SessionStreamItem::Recorded(event) = &item
                    && let Some(run_id) = event.run_id
                    && matches!(
                        event.payload,
                        SessionEventPayload::Lifecycle(LifecycleEvent::Accepted { .. })
                    )
                {
                    self.accepted_events
                        .insert(run_id, SessionEventRef::from(&**event));
                }
                Some(item)
            }
            Some(Err(error)) => {
                tracing::warn!(%error, session = %self.events.session(), "the session's stream could not be read again");
                self.is_over = true;
                self.stream_error = Some(error.to_string());
                None
            }
            None => {
                self.is_over = true;
                None
            }
        }
    }
}

/// Whether the item comes before the given event on the session's stream.
/// A gap that resumes at the event comes before it.
fn is_placed_before(item: &SessionStreamItem, event: SessionEventRef) -> bool {
    match item {
        SessionStreamItem::Recorded(recorded) => recorded.seq < event.seq,
        SessionStreamItem::Unreadable(unreadable) => unreadable.seq < event.seq,
        SessionStreamItem::Gap { resumed_at } => *resumed_at <= event.seq.get(),
        SessionStreamItem::ServerShuttingDown => false,
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::api::runtime::ObserverRole;
    use crate::test_fixtures::session_events::{finished, frame, lifecycle, started, text_delta};

    const FIRST_RUN: &str = "0193b1a0-0000-7000-8000-000000000001";
    const SECOND_RUN: &str = "0193b1a0-0000-7000-8000-000000000002";
    const THIRD_RUN: &str = "0193b1a0-0000-7000-8000-000000000003";

    /// Records the text and the gaps the handler is given.
    #[derive(Default)]
    struct TextRecorder {
        text: String,
        gaps: Vec<u64>,
    }

    impl StreamHandler for TextRecorder {
        fn on_token(&mut self, token: &str) {
            self.text.push_str(token);
        }

        fn on_session_gap(&mut self, resumed_at: u64) {
            self.gaps.push(resumed_at);
        }
    }

    const SHUTTING_DOWN: &str =
        "event: stream_closing\ndata: {\"reason\":\"server_shutting_down\"}\n\n";

    async fn follow_body(body: String) -> SessionFollow {
        let (address, _) = crate::test_fixtures::serve_sse_bodies(vec![body]).await;
        let mut config = crate::test_fixtures::app_config();
        config.api_url = format!("http://{address}");
        let session = aura_events::SessionId::new("cs_1:solo:0").expect("a session id");
        let events = SessionEventStream::open(
            crate::test_fixtures::runtime_client(config),
            session,
            None,
            ObserverRole::Watcher,
            crate::api::session_events::ReopenPolicy::UntilRefused,
        )
        .await
        .expect("the stream opens");
        SessionFollow::new(events)
    }

    /// A follower over a stream that sends the body and then stays open,
    /// like an idle session's stream.
    async fn follow_body_left_open(body: String) -> SessionFollow {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("a local port");
        let address = listener.local_addr().expect("an address");
        tokio::spawn(async move {
            let Ok((mut socket, _)) = listener.accept().await else {
                return;
            };
            // Any later request, such as asking whether a run ended, finds
            // no server.
            drop(listener);
            let mut request = vec![0_u8; 4096];
            let _ = socket.read(&mut request).await;
            let head = "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\n\r\n";
            let _ = socket.write_all(format!("{head}{body}").as_bytes()).await;
            std::future::pending::<()>().await;
        });
        let mut config = crate::test_fixtures::app_config();
        config.api_url = format!("http://{address}");
        let session = aura_events::SessionId::new("cs_1:solo:0").expect("a session id");
        let events = SessionEventStream::open(
            crate::test_fixtures::runtime_client(config),
            session,
            None,
            ObserverRole::Watcher,
            crate::api::session_events::ReopenPolicy::UntilRefused,
        )
        .await
        .expect("the stream opens");
        SessionFollow::new(events)
    }

    /// Each run the follower reads, by its prompt and the reply's text.
    async fn replies_of(
        follow: &mut SessionFollow,
        handler: &mut TextRecorder,
    ) -> Vec<(Option<String>, String)> {
        let cancel = Arc::new(AtomicBool::new(false));
        let mut replies = Vec::new();
        let reading = async {
            while let Some(run) = follow.next_run(&cancel, handler).await {
                let (reply, stop) = follow.read_run(run.run_id, &cancel, handler).await;
                assert!(
                    matches!(stop, ReadStop::RunEnded | ReadStop::RunEndingLost),
                    "{stop:?}"
                );
                replies.push((run.prompt, reply.text().to_owned()));
            }
        };
        // A run read in error waits for an ending that never comes.
        tokio::time::timeout(std::time::Duration::from_secs(5), reading)
            .await
            .expect("every run ends");
        replies
    }

    fn accepted() -> serde_json::Value {
        lifecycle(
            json!({ "type": "accepted", "agent": "solo", "liveness": { "policy": "cancel", "grace_ms": 0 } }),
        )
    }

    fn observer(change: &str) -> serde_json::Value {
        lifecycle(json!({
            "type": change,
            "observer": { "id": "ob_3313eab0349d41158018601aa092fe18", "kind": "collecting", "presence": false },
            "because": "released",
        }))
    }

    fn gap(resumed_at: u64) -> String {
        format!("event: gap\ndata: {{\"resumed_at\":{resumed_at}}}\n\n")
    }

    #[tokio::test]
    async fn an_event_of_an_ended_run_does_not_start_it_again() {
        let detached = lifecycle(json!({
            "type": "observer_detached",
            "observer": { "id": "ob_3313eab0349d41158018601aa092fe18", "kind": "collecting", "presence": false },
            "because": "released",
        }));
        let body = [
            frame(1, Some(FIRST_RUN), started("first")),
            frame(2, Some(FIRST_RUN), text_delta("one")),
            frame(3, Some(FIRST_RUN), finished()),
            frame(4, Some(FIRST_RUN), detached.clone()),
            frame(5, Some(SECOND_RUN), started("second")),
            frame(6, Some(SECOND_RUN), text_delta("two")),
            frame(7, Some(SECOND_RUN), finished()),
            frame(8, Some(FIRST_RUN), detached),
            frame(9, Some(FIRST_RUN), text_delta("stray")),
            frame(10, Some(THIRD_RUN), started("third")),
            frame(11, Some(THIRD_RUN), text_delta("three")),
            frame(12, Some(THIRD_RUN), finished()),
            SHUTTING_DOWN.to_owned(),
        ]
        .concat();
        let mut follow = follow_body(body).await;
        let mut handler = TextRecorder::default();

        let replies = replies_of(&mut follow, &mut handler).await;

        let expected = [("first", "one"), ("second", "two"), ("third", "three")]
            .map(|(prompt, text)| (Some(prompt.to_owned()), text.to_owned()));
        assert_eq!(replies, expected);
        assert!(follow.is_over());
    }

    #[tokio::test]
    async fn after_a_gap_the_stream_joins_a_run_already_going() {
        let body = [
            "event: gap\ndata: {\"resumed_at\":42}\n\n".to_owned(),
            frame(42, Some(FIRST_RUN), text_delta("tail")),
            frame(43, Some(FIRST_RUN), finished()),
            SHUTTING_DOWN.to_owned(),
        ]
        .concat();
        let mut follow = follow_body(body).await;
        let mut handler = TextRecorder::default();

        let replies = replies_of(&mut follow, &mut handler).await;

        assert_eq!(replies, [(None, "tail".to_owned())]);
        assert_eq!(handler.gaps, [42]);
    }

    #[tokio::test]
    async fn a_gap_before_the_runs_first_event_is_told() {
        let body = [
            "event: gap\ndata: {\"resumed_at\":42}\n\n".to_owned(),
            frame(42, Some(FIRST_RUN), text_delta("tail")),
            frame(43, Some(FIRST_RUN), finished()),
            SHUTTING_DOWN.to_owned(),
        ]
        .concat();
        let mut follow = follow_body(body).await;
        let mut handler = TextRecorder::default();
        let cancel = Arc::new(AtomicBool::new(false));
        let run_id = FIRST_RUN.parse().expect("a run id");

        let (reply, stop) = follow.read_run(run_id, &cancel, &mut handler).await;

        assert_eq!(stop, ReadStop::RunEnded);
        assert_eq!(reply.text(), "tail");
        assert_eq!(handler.gaps, [42]);
    }

    #[tokio::test]
    async fn a_gap_inside_a_run_does_not_start_it_again_after_its_ending() {
        let body = [
            frame(1, Some(FIRST_RUN), accepted()),
            frame(2, Some(FIRST_RUN), started("first")),
            frame(3, Some(FIRST_RUN), text_delta("one")),
            gap(5),
            frame(5, Some(FIRST_RUN), finished()),
            frame(6, Some(FIRST_RUN), observer("observer_detached")),
            frame(7, Some(SECOND_RUN), accepted()),
            frame(8, Some(SECOND_RUN), started("second")),
            frame(9, Some(SECOND_RUN), text_delta("two")),
            frame(10, Some(SECOND_RUN), finished()),
            SHUTTING_DOWN.to_owned(),
        ]
        .concat();
        let mut follow = follow_body(body).await;
        let mut handler = TextRecorder::default();

        let replies = replies_of(&mut follow, &mut handler).await;

        let expected = [("first", "one"), ("second", "two")]
            .map(|(prompt, text)| (Some(prompt.to_owned()), text.to_owned()));
        assert_eq!(replies, expected);
    }

    #[tokio::test]
    async fn a_gap_between_runs_does_not_start_an_ended_run_again() {
        let body = [
            frame(1, Some(FIRST_RUN), started("first")),
            frame(2, Some(FIRST_RUN), finished()),
            gap(9),
            frame(9, Some(FIRST_RUN), observer("observer_detached")),
            frame(10, Some(SECOND_RUN), accepted()),
            frame(11, Some(SECOND_RUN), started("second")),
            frame(12, Some(SECOND_RUN), text_delta("two")),
            frame(13, Some(SECOND_RUN), finished()),
            SHUTTING_DOWN.to_owned(),
        ]
        .concat();
        let mut follow = follow_body(body).await;
        let mut handler = TextRecorder::default();

        let replies = replies_of(&mut follow, &mut handler).await;

        let expected = [("first", ""), ("second", "two")]
            .map(|(prompt, text)| (Some(prompt.to_owned()), text.to_owned()));
        assert_eq!(replies, expected);
    }

    #[tokio::test]
    async fn a_run_with_only_lifecycle_after_a_gap_starts_nothing() {
        let body = [
            frame(1, Some(FIRST_RUN), accepted()),
            gap(3),
            frame(3, Some(FIRST_RUN), observer("observer_attached")),
            frame(4, Some(FIRST_RUN), finished()),
            frame(6, Some(SECOND_RUN), accepted()),
            frame(7, Some(SECOND_RUN), started("second")),
            frame(8, Some(SECOND_RUN), finished()),
            SHUTTING_DOWN.to_owned(),
        ]
        .concat();
        let mut follow = follow_body(body).await;
        let mut handler = TextRecorder::default();

        let replies = replies_of(&mut follow, &mut handler).await;

        assert_eq!(replies, [(Some("second".to_owned()), String::new())]);
    }

    #[tokio::test]
    async fn a_late_event_of_a_run_whose_ending_a_gap_took_starts_nothing() {
        let body = [
            frame(1, Some(FIRST_RUN), accepted()),
            gap(5),
            frame(5, Some(FIRST_RUN), observer("observer_detached")),
            frame(6, Some(SECOND_RUN), accepted()),
            frame(7, Some(SECOND_RUN), started("second")),
            frame(8, Some(SECOND_RUN), text_delta("two")),
            frame(9, Some(SECOND_RUN), finished()),
            SHUTTING_DOWN.to_owned(),
        ]
        .concat();
        let mut follow = follow_body(body).await;
        let mut handler = TextRecorder::default();

        let replies = replies_of(&mut follow, &mut handler).await;

        assert_eq!(replies, [(Some("second".to_owned()), "two".to_owned())]);
    }

    #[tokio::test]
    async fn a_run_whose_ending_a_gap_took_gives_way_to_the_next() {
        let body = [
            frame(1, Some(FIRST_RUN), started("first")),
            frame(2, Some(FIRST_RUN), text_delta("one")),
            gap(4),
            frame(4, Some(SECOND_RUN), accepted()),
            frame(5, Some(SECOND_RUN), started("second")),
            frame(6, Some(SECOND_RUN), text_delta("two")),
            frame(7, Some(SECOND_RUN), finished()),
            SHUTTING_DOWN.to_owned(),
        ]
        .concat();
        let mut follow = follow_body(body).await;
        let mut handler = TextRecorder::default();

        let replies = replies_of(&mut follow, &mut handler).await;

        let expected = [("first", "one"), ("second", "two")]
            .map(|(prompt, text)| (Some(prompt.to_owned()), text.to_owned()));
        assert_eq!(replies, expected);
        assert_eq!(handler.gaps, [4]);
    }

    #[tokio::test]
    async fn an_event_of_no_run_after_a_gap_ends_the_run_whose_ending_it_took() {
        let attached = lifecycle(json!({
            "type": "observer_attached",
            "observer": { "id": "ob_3313eab0349d41158018601aa092fe18", "kind": "collecting", "presence": false },
        }));
        // The stream stays open after the attach, as an idle session's does.
        let body = [
            frame(1, Some(FIRST_RUN), started("first")),
            frame(2, Some(FIRST_RUN), text_delta("one")),
            gap(5),
            frame(5, None, attached),
        ]
        .concat();
        let mut follow = follow_body_left_open(body).await;
        let mut handler = TextRecorder::default();
        let cancel = Arc::new(AtomicBool::new(false));

        let reading = async {
            let run = follow.next_run(&cancel, &mut handler).await.expect("a run");
            follow.read_run(run.run_id, &cancel, &mut handler).await
        };
        let (reply, stop) = tokio::time::timeout(std::time::Duration::from_secs(5), reading)
            .await
            .expect("the read ends");

        assert_eq!(stop, ReadStop::RunEndingLost);
        assert_eq!(reply.text(), "one");
    }

    #[tokio::test]
    async fn an_attach_of_no_run_after_a_gap_before_the_run_ends_the_read() {
        let attached = lifecycle(json!({
            "type": "observer_attached",
            "observer": { "id": "ob_3313eab0349d41158018601aa092fe18", "kind": "collecting", "presence": false },
        }));
        // A server that restarted holds none of the run, and the reopened
        // stream's own attach names no run.
        let body = [gap(1), frame(1, None, attached)].concat();
        let mut follow = follow_body_left_open(body).await;
        let mut handler = TextRecorder::default();
        let cancel = Arc::new(AtomicBool::new(false));
        let run_id = FIRST_RUN.parse().expect("a run id");

        let (reply, stop) = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            follow.read_run(run_id, &cancel, &mut handler),
        )
        .await
        .expect("the read ends");

        assert_eq!(stop, ReadStop::RunEndingLost);
        assert_eq!(reply.text(), "");
    }

    /// A follower over a stream that sends the body and then stays open, on
    /// a server that answers the next request, a read of the session, with
    /// the given response.
    async fn follow_body_left_open_with_session(
        body: String,
        session: crate::test_fixtures::CannedResponse,
    ) -> SessionFollow {
        use crate::test_fixtures::CannedResponse;
        let (address, _) = crate::test_fixtures::serve_responses(vec![
            CannedResponse::sse_left_open(body),
            session,
        ])
        .await;
        let mut config = crate::test_fixtures::app_config();
        config.api_url = format!("http://{address}");
        let session = aura_events::SessionId::new("cs_1:solo:0").expect("a session id");
        let events = SessionEventStream::open(
            crate::test_fixtures::runtime_client(config),
            session,
            None,
            ObserverRole::Watcher,
            crate::api::session_events::ReopenPolicy::UntilRefused,
        )
        .await
        .expect("the stream opens");
        SessionFollow::new(events)
    }

    fn session_summary(
        current_run: Option<&str>,
        latest_seq: u64,
    ) -> crate::test_fixtures::CannedResponse {
        crate::test_fixtures::CannedResponse::json(
            200,
            json!({
                "session_id": "cs_1:solo:0",
                "agent": "solo",
                "state": if current_run.is_some() { "running" } else { "idle" },
                "current_run": current_run,
                "latest_event": {
                    "id": format!("0193b1a0-0000-7000-8000-{latest_seq:012}"),
                    "seq": latest_seq,
                },
            }),
        )
    }

    /// Reads the first run of the follower, for at most the given time.
    async fn read_first_run(
        follow: &mut SessionFollow,
        within: std::time::Duration,
    ) -> Option<(RunReply, ReadStop)> {
        let mut handler = TextRecorder::default();
        let cancel = Arc::new(AtomicBool::new(false));
        let reading = async {
            let run = follow.next_run(&cancel, &mut handler).await.expect("a run");
            follow.read_run(run.run_id, &cancel, &mut handler).await
        };
        tokio::time::timeout(within, reading).await.ok()
    }

    fn run_id(id: &str) -> RunId {
        serde_json::from_value(json!(id)).expect("a run id")
    }

    /// Reads up to the given last run, for at most the given time.
    async fn next_run_up_to(
        follow: &mut SessionFollow,
        last_run: &str,
        within: std::time::Duration,
    ) -> Option<NextRunUpTo> {
        let mut handler = TextRecorder::default();
        let cancel = Arc::new(AtomicBool::new(false));
        let reading = follow.next_run_up_to(run_id(last_run), &cancel, &mut handler);
        tokio::time::timeout(within, reading)
            .await
            .expect("the read ends")
    }

    #[tokio::test]
    async fn after_a_restart_numbers_the_session_again_the_new_run_is_waited_for() {
        use crate::test_fixtures::CannedResponse;
        // The CLI read the session through event 100. The server restarted,
        // and a run on the session since then holds events 1 to 10, so the
        // stream opens with a gap at 1. The session's summary comes before
        // the run's events.
        let (address, _) = crate::test_fixtures::serve_responses(vec![
            CannedResponse::sse_left_open(gap(1)),
            session_summary(None, 10),
        ])
        .await;
        let mut config = crate::test_fixtures::app_config();
        config.api_url = format!("http://{address}");
        let read_before_restart: SessionEventRef = serde_json::from_value(json!({
            "id": "0193b1a0-0000-7000-8000-000000000100",
            "seq": 100,
        }))
        .expect("an event ref");
        let events = SessionEventStream::open(
            crate::test_fixtures::runtime_client(config),
            aura_events::SessionId::new("cs_1:solo:0").expect("a session id"),
            Some(read_before_restart),
            ObserverRole::Watcher,
            crate::api::session_events::ReopenPolicy::UntilRefused,
        )
        .await
        .expect("the stream opens");
        let mut follow = SessionFollow::new(events);

        let mut handler = TextRecorder::default();
        let cancel = Arc::new(AtomicBool::new(false));
        let reading = follow.next_run_up_to(run_id(FIRST_RUN), &cancel, &mut handler);
        let next = tokio::time::timeout(std::time::Duration::from_millis(500), reading).await;

        assert!(
            next.is_err(),
            "the run's events are still to come, not {next:?}"
        );
    }

    #[tokio::test]
    async fn a_gap_that_took_the_whole_last_run_on_an_idle_session_ends_the_wait() {
        let mut follow = follow_body_left_open_with_session(gap(5), session_summary(None, 4)).await;

        let next = next_run_up_to(&mut follow, FIRST_RUN, std::time::Duration::from_secs(5)).await;

        assert!(matches!(next, Some(NextRunUpTo::LastRunOver)));
    }

    #[tokio::test]
    async fn a_run_after_the_gap_starts_while_the_last_run_is_live() {
        let body = [gap(3), frame(3, Some(FIRST_RUN), started("first"))].concat();
        let mut follow =
            follow_body_left_open_with_session(body, session_summary(Some(FIRST_RUN), 3)).await;

        let next = next_run_up_to(&mut follow, FIRST_RUN, std::time::Duration::from_secs(5)).await;

        let Some(NextRunUpTo::Started(start)) = next else {
            panic!("the run starts, not {next:?}");
        };
        assert_eq!(start.run_id, run_id(FIRST_RUN));
        assert_eq!(start.prompt.as_deref(), Some("first"));
    }

    #[tokio::test]
    async fn an_unreadable_event_counts_toward_reading_through_the_session() {
        // The session's newest event is one this CLI cannot read.
        let unreadable = json!({
            "id": "0193b1a0-0000-7000-8000-000000000004",
            "seq": 4,
            "payload": "not an event",
        });
        let body = [
            frame(1, Some(FIRST_RUN), started("first")),
            frame(2, Some(FIRST_RUN), text_delta("one")),
            gap(4),
            format!("data: {unreadable}\n\n"),
        ]
        .concat();
        let mut follow = follow_body_left_open_with_session(body, session_summary(None, 4)).await;

        let (_, stop) = read_first_run(&mut follow, std::time::Duration::from_secs(5))
            .await
            .expect("the read ends");

        assert_eq!(stop, ReadStop::RunEndingLost);
    }

    #[tokio::test]
    async fn a_gap_that_took_the_ending_on_an_idle_session_ends_the_read() {
        // Nothing comes after the gap, as on an idle session.
        let body = [
            frame(1, Some(FIRST_RUN), started("first")),
            frame(2, Some(FIRST_RUN), text_delta("one")),
            gap(5),
        ]
        .concat();
        let mut follow = follow_body_left_open_with_session(body, session_summary(None, 4)).await;

        let (reply, stop) = read_first_run(&mut follow, std::time::Duration::from_secs(5))
            .await
            .expect("the read ends");

        assert_eq!(stop, ReadStop::RunEndingLost);
        assert_eq!(reply.text(), "one");
    }

    #[tokio::test]
    async fn an_ending_after_the_gap_is_read_when_the_session_shows_the_run_ended() {
        let body = [
            frame(1, Some(FIRST_RUN), started("first")),
            frame(2, Some(FIRST_RUN), text_delta("one")),
            gap(4),
            frame(4, Some(FIRST_RUN), text_delta(" two")),
            frame(5, Some(FIRST_RUN), finished()),
        ]
        .concat();
        let mut follow = follow_body_left_open_with_session(body, session_summary(None, 5)).await;

        let (reply, stop) = read_first_run(&mut follow, std::time::Duration::from_secs(5))
            .await
            .expect("the read ends");

        assert_eq!(stop, ReadStop::RunEnded);
        assert_eq!(reply.text(), "one two");
    }

    #[tokio::test]
    async fn a_gap_on_a_session_the_server_no_longer_holds_ends_the_read() {
        let body = [
            frame(1, Some(FIRST_RUN), started("first")),
            frame(2, Some(FIRST_RUN), text_delta("one")),
            gap(5),
        ]
        .concat();
        let not_found = crate::test_fixtures::CannedResponse::json(
            404,
            json!({ "error": { "message": "no session", "type": "not_found" } }),
        );
        let mut follow = follow_body_left_open_with_session(body, not_found).await;

        let (_, stop) = read_first_run(&mut follow, std::time::Duration::from_secs(5))
            .await
            .expect("the read ends");

        assert_eq!(stop, ReadStop::RunEndingLost);
    }

    #[tokio::test]
    async fn a_gap_while_the_run_is_live_waits_for_its_ending() {
        let body = [
            frame(1, Some(FIRST_RUN), started("first")),
            frame(2, Some(FIRST_RUN), text_delta("one")),
            gap(5),
        ]
        .concat();
        let mut follow =
            follow_body_left_open_with_session(body, session_summary(Some(FIRST_RUN), 4)).await;

        let read = read_first_run(&mut follow, std::time::Duration::from_millis(300)).await;

        assert!(read.is_none(), "the read waits for the run's ending");
    }

    #[tokio::test]
    async fn an_accepted_run_is_read_past_a_gap_and_earlier_runs_before_it() {
        let accepted_event: SessionEventRef = serde_json::from_value(
            json!({ "id": "0193b1a0-0000-7000-8000-000000000006", "seq": 6 }),
        )
        .expect("an event ref");
        let body = [
            gap(3),
            frame(3, Some(FIRST_RUN), text_delta("earlier")),
            frame(4, Some(FIRST_RUN), finished()),
            frame(5, None, observer("observer_detached")),
            frame(6, Some(SECOND_RUN), accepted()),
            frame(7, Some(SECOND_RUN), started("second")),
            frame(8, Some(SECOND_RUN), text_delta("two")),
            frame(9, Some(SECOND_RUN), finished()),
        ]
        .concat();
        let mut follow = follow_body_left_open(body).await;
        let mut handler = TextRecorder::default();
        let cancel = Arc::new(AtomicBool::new(false));
        let run = AcceptedRun {
            run_id: run_id(SECOND_RUN),
            accepted_event,
        };

        let (reply, stop) = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            follow.read_accepted_run(run, &cancel, &mut handler),
        )
        .await
        .expect("the run ends");

        assert_eq!(stop, ReadStop::RunEnded);
        assert_eq!(reply.text(), "two");
        assert_eq!(handler.text, "two");
        assert!(handler.gaps.is_empty(), "the gap took nothing of the run");
        assert!(reply.into_turn_result().is_ok(), "the answer is whole");
    }

    #[tokio::test]
    async fn a_gap_inside_a_run_marks_its_answer_incomplete_though_it_ended() {
        let accepted_event = serde_json::from_value(json!({
            "id": "0193b1a0-0000-7000-8000-000000000001",
            "seq": 1,
        }))
        .expect("an event ref");
        let body = [
            frame(2, Some(FIRST_RUN), started("first")),
            frame(3, Some(FIRST_RUN), text_delta("one")),
            gap(6),
            frame(6, Some(FIRST_RUN), text_delta(" three")),
            frame(7, Some(FIRST_RUN), finished()),
        ]
        .concat();
        let mut follow = follow_body_left_open(body).await;
        let mut handler = TextRecorder::default();
        let cancel = Arc::new(AtomicBool::new(false));
        let run = AcceptedRun {
            run_id: run_id(FIRST_RUN),
            accepted_event,
        };

        let (reply, stop) = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            follow.read_accepted_run(run, &cancel, &mut handler),
        )
        .await
        .expect("the run ends");

        assert_eq!(stop, ReadStop::RunEnded);
        assert_eq!(
            reply.answer_for_history(),
            "one three\n\n[This answer may be incomplete: the session's stream lost some of the run's events]"
        );
        let failure = reply
            .into_turn_result()
            .expect_err("an answer a gap took part of is the turn's error");
        assert_eq!(
            failure.cause,
            crate::api::run_reply::TurnFailureCause::RunEventsLost
        );
        assert_eq!(failure.partial_answer, "one three");
    }

    #[tokio::test]
    async fn a_saved_copy_is_read_through_its_newest_run_without_the_server() {
        use crate::api::session_history;
        let session = aura_events::SessionId::new("cs_follow_saved_copy").expect("a session id");
        // A server that no longer has the session. Asked after the gap, it
        // would end the read before either run.
        let (address, _) = crate::test_fixtures::serve_responses(vec![
            crate::test_fixtures::CannedResponse::json(
                404,
                json!({ "error": { "message": "no session", "type": "not_found" } }),
            ),
        ])
        .await;
        let mut config = crate::test_fixtures::app_config();
        config.api_url = format!("http://{address}");
        session_history::keep_gap(&session, None, 2);
        let frames = [
            frame(2, Some(FIRST_RUN), accepted()),
            frame(3, Some(FIRST_RUN), started("first")),
            frame(4, Some(FIRST_RUN), text_delta("one")),
            frame(5, Some(FIRST_RUN), finished()),
            frame(6, Some(SECOND_RUN), accepted()),
            frame(7, Some(SECOND_RUN), started("second")),
            frame(8, Some(SECOND_RUN), text_delta("two")),
            frame(9, Some(SECOND_RUN), finished()),
        ];
        let mut read_after = None;
        for frame in frames {
            let event: aura_events::run::SessionEvent =
                serde_json::from_str(frame.trim_start_matches("data: ").trim())
                    .expect("a session event");
            session_history::keep_event(&session, read_after, &event);
            read_after = Some(SessionEventRef::from(&event));
        }
        let newest = session_history::newest_run_read(&session).expect("a run with its agent");
        assert_eq!(newest.run_id, run_id(SECOND_RUN));
        assert_eq!(newest.agent, "solo");
        let events =
            SessionEventStream::saved_copy(crate::test_fixtures::runtime_client(config), session)
                .expect("a saved copy");
        let mut follow = SessionFollow::new(events);
        let mut handler = TextRecorder::default();
        let cancel = Arc::new(AtomicBool::new(false));

        let reading = async {
            let mut texts = Vec::new();
            while let Some(NextRunUpTo::Started(run)) = follow
                .next_run_up_to(newest.run_id, &cancel, &mut handler)
                .await
            {
                let (reply, stop) = follow.read_run(run.run_id, &cancel, &mut handler).await;
                assert_eq!(stop, ReadStop::RunEnded);
                texts.push(reply.text().to_owned());
            }
            texts
        };
        let texts = tokio::time::timeout(std::time::Duration::from_secs(5), reading)
            .await
            .expect("the read ends");

        assert_eq!(texts, ["one", "two"]);
        assert_eq!(handler.gaps, [2]);
    }
}
