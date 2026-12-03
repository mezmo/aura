use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, SystemTime};

use aura_plugin::{PluginBus, RunHandle, RunId, RunOutcome, SessionEvent, StoreError};
use aura_plugin_proto::v1;
use backon::Retryable;
use futures_util::StreamExt;
use futures_util::stream::BoxStream;
use tokio::sync::{Notify, watch};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use crate::backlog::Backlog;
use crate::backoff::backoff;
use crate::limits::{EVENT_OVERHEAD, MAX_KEPT_EVENTS_FOR_ENTRY, MAX_KEPT_EVENTS_LEN};

pub(crate) const SESSION_EVENT_SCHEMA: u32 = 1;

/// Room in a `RunsServiceEventsResponse` beside its events, for `next`.
const OFFSET_ROOM: usize = 32;

const RENEW_BACKOFF: Duration = Duration::from_secs(1);

const MAX_RENEW_BACKOFF: Duration = Duration::from_secs(30);

/// The followers of one entry's runs on this pod, which `RunsService.Events`
/// and `Status` find.
pub(crate) struct Followers {
    runs: Mutex<HashMap<RunId, Arc<Follower>>>,
    bytes: Arc<AtomicUsize>,
    max_bytes: usize,
}

impl Default for Followers {
    fn default() -> Self {
        Self::within(MAX_KEPT_EVENTS_FOR_ENTRY)
    }
}

impl Followers {
    fn within(max_bytes: usize) -> Self {
        Self {
            runs: Mutex::default(),
            bytes: Arc::default(),
            max_bytes,
        }
    }

    fn runs(&self) -> MutexGuard<'_, HashMap<RunId, Arc<Follower>>> {
        self.runs.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Follows the run under the returned hold. `find` returns the follower
    /// while a reader or delivery holds it, and the follower stays where
    /// `shed` reaches it until the run has ended and nothing holds it.
    pub(crate) fn follow(self: &Arc<Self>, handle: RunHandle) -> Hold {
        let follower = Follower::spawn(handle, self);
        let held = follower.hold();
        let followers = Arc::downgrade(self);
        tokio::spawn(async move {
            let run = follower;
            run.ended().await;
            loop {
                run.released().await;
                let Some(followers) = followers.upgrade() else {
                    return;
                };
                if followers.let_go_of(&run) {
                    return;
                }
            }
        });
        held
    }

    /// Takes the hold under the map's lock, where `let_go_of` looks for holds.
    /// A run is found only while a reader or delivery holds it, however long
    /// after the run's end that is.
    pub(crate) fn find(&self, run_id: &RunId) -> Option<Hold> {
        self.runs()
            .get(run_id)
            .filter(|follower| follower.held())
            .map(Follower::hold)
    }

    /// Does nothing while a reader or delivery holds the follower.
    fn let_go_of(&self, follower: &Follower) -> bool {
        let mut runs = self.runs();
        if follower.held() {
            return false;
        }
        runs.remove(&follower.run_id());
        let mut log = follower.log();
        let freed = log.let_go() + std::mem::take(&mut log.outcome_bytes);
        self.bytes.fetch_sub(freed, Ordering::Relaxed);
        true
    }

    fn above(&self, bytes: usize) -> bool {
        self.bytes.load(Ordering::Relaxed) > bytes
    }

    pub(crate) fn over(&self) -> bool {
        self.above(self.max_bytes)
    }

    pub(crate) fn counter(&self) -> &AtomicUsize {
        &self.bytes
    }

    /// Lets go of events once the followers keep more than `max_bytes`, down to
    /// seven eighths of it. Ended runs go first, earliest first. Then live runs
    /// lose their oldest events, largest first, each down to an even share.
    /// An ended run keeps its outcome, which counts until `let_go_of` drops the
    /// run, so held outcomes past the cap hold readers back. Takes the map's
    /// lock before any log's, and one log's at a time.
    pub(crate) fn shed(&self) {
        let runs = self.runs();
        if !self.over() {
            return;
        }
        let target = self.max_bytes - self.max_bytes / 8;
        let mut ended = Vec::new();
        let mut live = Vec::new();
        for follower in runs.values() {
            let log = follower.log();
            match log.ended {
                _ if log.bytes == 0 => {}
                Some(ended_at) => ended.push((ended_at, follower)),
                None => live.push((log.bytes, follower)),
            }
        }
        ended.sort_by_key(|(ended_at, _)| *ended_at);
        for (_, follower) in ended {
            if !self.above(target) {
                return;
            }
            let freed = follower.log().let_go();
            self.bytes.fetch_sub(freed, Ordering::Relaxed);
            follower.progress.send_modify(|_| {});
        }
        let share = target / live.len().max(1);
        live.sort_by_key(|(bytes, _)| std::cmp::Reverse(*bytes));
        for (_, follower) in live {
            if !self.above(target) {
                return;
            }
            let freed = follower.log().trim_to(share);
            self.bytes.fetch_sub(freed, Ordering::Relaxed);
            follower.progress.send_modify(|_| {});
        }
    }
}

/// A run's events and outcome, read by a task of its own so the run outlives
/// any call that watches it.
pub(crate) struct Follower {
    run_id: RunId,
    log: Mutex<Log>,
    /// Whether the run's outcome is known, and a tick for each change to the
    /// log.
    progress: watch::Sender<bool>,
    holds: AtomicUsize,
    released: Notify,
    followed: Arc<AtomicUsize>,
}

#[derive(Default)]
struct Log {
    events: VecDeque<v1::SessionEvent>,
    /// The index among the run's events of the first one kept.
    first: usize,
    bytes: usize,
    outcome: Option<RunOutcome>,
    outcome_bytes: usize,
    ended: Option<Instant>,
    /// On the clock the host and the plugin share.
    ended_at: Option<SystemTime>,
}

pub(crate) fn event_cost(event: &v1::SessionEvent) -> usize {
    event.json.len() + EVENT_OVERHEAD
}

fn outcome_cost(outcome: &RunOutcome) -> usize {
    let text = match outcome {
        RunOutcome::Completed { content } => content.len(),
        RunOutcome::Failed { message } => message.len(),
        RunOutcome::Cancelled { .. } => 0,
    };
    text + EVENT_OVERHEAD
}

impl Log {
    fn cost(event: &v1::SessionEvent) -> usize {
        event_cost(event)
    }

    /// Returns the bytes kept and the bytes let go.
    fn push(&mut self, event: &SessionEvent) -> (usize, usize) {
        let Some(event) = whole(event) else {
            return (0, 0);
        };
        let kept = Self::cost(&event);
        self.bytes += kept;
        self.events.push_back(event);
        let mut gone = 0;
        while self.bytes > MAX_KEPT_EVENTS_LEN && self.events.len() > 1 {
            if let Some(oldest) = self.events.pop_front() {
                gone += Self::cost(&oldest);
                self.bytes -= Self::cost(&oldest);
                self.first += 1;
            }
        }
        (kept, gone)
    }

    fn let_go(&mut self) -> usize {
        self.first = self.end();
        self.events = VecDeque::new();
        std::mem::take(&mut self.bytes)
    }

    fn trim_to(&mut self, bytes: usize) -> usize {
        let mut freed = 0;
        while self.bytes > bytes
            && let Some(oldest) = self.events.pop_front()
        {
            freed += Self::cost(&oldest);
            self.bytes -= Self::cost(&oldest);
            self.first += 1;
        }
        freed
    }

    /// How many events the run has had, kept or not.
    fn end(&self) -> usize {
        self.first + self.events.len()
    }
}

impl Follower {
    /// The follower joins the map before its first event, so a shed reaches
    /// every event the map counts.
    fn spawn(mut handle: RunHandle, followers: &Arc<Followers>) -> Arc<Self> {
        let follower = Arc::new(Self {
            run_id: handle.run_id(),
            log: Mutex::default(),
            progress: watch::Sender::new(false),
            holds: AtomicUsize::new(0),
            released: Notify::new(),
            followed: Arc::clone(&followers.bytes),
        });
        followers
            .runs()
            .insert(follower.run_id(), Arc::clone(&follower));
        let reader = Arc::clone(&follower);
        let followers = Arc::downgrade(followers);
        tokio::spawn(async move {
            {
                let mut events = handle.events();
                while let Some(event) = events.next().await {
                    {
                        let mut log = reader.log();
                        let (kept, gone) = log.push(&event);
                        reader.followed.fetch_add(kept, Ordering::Relaxed);
                        reader.followed.fetch_sub(gone, Ordering::Relaxed);
                    }
                    reader.progress.send_modify(|_| {});
                    if let Some(followers) = followers.upgrade()
                        && followers.over()
                    {
                        followers.shed();
                    }
                }
            }
            let outcome = handle.outcome().await;
            {
                let mut log = reader.log();
                log.outcome_bytes = outcome_cost(&outcome);
                reader
                    .followed
                    .fetch_add(log.outcome_bytes, Ordering::Relaxed);
                log.outcome = Some(outcome);
                log.ended = Some(Instant::now());
                log.ended_at = Some(SystemTime::now());
            }
            reader.progress.send_replace(true);
        });
        follower
    }

    fn log(&self) -> MutexGuard<'_, Log> {
        self.log.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub(crate) fn run_id(&self) -> RunId {
        self.run_id
    }

    /// Keeps the follower in the map, and found, until the hold drops.
    /// `shed` may still trim a held run's events.
    pub(crate) fn hold(self: &Arc<Self>) -> Hold {
        self.holds.fetch_add(1, Ordering::Relaxed);
        Hold(Arc::clone(self))
    }

    fn held(&self) -> bool {
        self.holds.load(Ordering::Relaxed) > 0
    }

    async fn released(&self) {
        loop {
            let released = self.released.notified();
            tokio::pin!(released);
            released.as_mut().enable();
            if !self.held() {
                return;
            }
            released.await;
        }
    }

    pub(crate) fn outcome(&self) -> Option<(RunOutcome, SystemTime)> {
        let log = self.log();
        log.outcome.clone().zip(log.ended_at)
    }

    pub(crate) async fn ended(&self) {
        let _ = self.progress.subscribe().wait_for(|ended| *ended).await;
    }

    /// Resolves once the run has ended, with when it ended.
    pub(crate) async fn ended_on(&self) -> Instant {
        self.ended().await;
        self.log().ended.unwrap_or_else(Instant::now)
    }
}

impl Drop for Follower {
    fn drop(&mut self) {
        let log = self.log.get_mut().unwrap_or_else(PoisonError::into_inner);
        self.followed
            .fetch_sub(log.bytes + log.outcome_bytes, Ordering::Relaxed);
    }
}

pub(crate) struct Hold(Arc<Follower>);

impl Drop for Hold {
    fn drop(&mut self) {
        if self.0.holds.fetch_sub(1, Ordering::Relaxed) == 1 {
            self.0.released.notify_waiters();
        }
    }
}

impl Hold {
    pub(crate) fn follower(&self) -> &Arc<Follower> {
        &self.0
    }
}

pub(crate) struct Read {
    pub(crate) events: Vec<v1::SessionEvent>,
    pub(crate) next: u64,
    /// Set once the read reaches the run's last event and the run has ended.
    pub(crate) outcome: Option<(RunOutcome, SystemTime)>,
}

fn offset(index: usize) -> u64 {
    u64::try_from(index).unwrap_or(u64::MAX)
}

impl Follower {
    /// Reads from `from` the events that fit `target`, and at least one,
    /// within a `RunsServiceEventsResponse` of at most `limit` bytes. Reading
    /// resumes at the first event kept when `from` is older, and passes over
    /// an event too large for `limit` alone.
    pub(crate) fn read(&self, from: u64, target: usize, limit: usize) -> Read {
        let log = self.log();
        let mut cursor = usize::try_from(from).unwrap_or(usize::MAX).max(log.first);
        let mut events = Vec::new();
        let mut bytes = 0;
        for event in log.events.iter().skip(cursor - log.first) {
            let len = prost::encoding::message::encoded_len(1, event);
            if len + OFFSET_ROOM > limit {
                oversized(self.run_id, event, len, limit);
                cursor += 1;
                continue;
            }
            if !events.is_empty() && (bytes + len > target || bytes + len + OFFSET_ROOM > limit) {
                break;
            }
            bytes += len;
            events.push(event.clone());
            cursor += 1;
        }
        let outcome = log
            .outcome
            .clone()
            .zip(log.ended_at)
            .filter(|_| cursor >= log.end());
        Read {
            next: offset(cursor),
            events,
            outcome,
        }
    }

    /// Waits until the run has an event at `next` or later, or has ended.
    pub(crate) async fn changed(&self, next: u64) {
        let mut changed = self.progress.subscribe();
        loop {
            {
                let log = self.log();
                if offset(log.end()) > next || log.outcome.is_some() {
                    return;
                }
            }
            if changed.changed().await.is_err() {
                return;
            }
        }
    }
}

/// Names the event's run, sequence number, kind and size, never its content.
fn oversized(run_id: RunId, event: &v1::SessionEvent, len: usize, limit: usize) {
    let read: serde_json::Value = serde_json::from_str(&event.json).unwrap_or_default();
    let payload = &read["payload"];
    let kind = payload["event"]["payload"]["type"]
        .as_str()
        .or_else(|| payload["event"]["kind"].as_str())
        .unwrap_or("unknown");
    tracing::warn!(
        run.id = %run_id,
        seq = read["seq"].as_u64(),
        kind,
        size = len,
        limit,
        "a run's event is past what a grpc plugin's Events message holds, so the plugin \
         reads it as skipped"
    );
}

fn whole(event: &SessionEvent) -> Option<v1::SessionEvent> {
    match serde_json::to_string(event) {
        Ok(json) => Some(v1::SessionEvent {
            schema: SESSION_EVENT_SCHEMA,
            json,
        }),
        Err(error) => {
            tracing::warn!(%error, "a session event did not serialize for a grpc plugin");
            None
        }
    }
}

pub(crate) struct Queue {
    payloads: Backlog,
    progress: watch::Sender<bool>,
}

impl Queue {
    fn new(backlog: Backlog) -> Self {
        Self {
            payloads: backlog,
            progress: watch::Sender::default(),
        }
    }

    fn push(&self, payload: Vec<u8>) {
        self.payloads.push(payload);
        self.progress.send_modify(|_| {});
    }

    fn end(&self) {
        self.progress.send_replace(true);
    }

    fn ended(&self) -> bool {
        *self.progress.borrow()
    }

    /// `None` once the payloads have ended and been taken.
    pub(crate) fn take(&self, max_bytes: usize) -> Option<Vec<Vec<u8>>> {
        // `ended` is read before emptiness. The reader pushes every payload
        // before it ends them, so the other order could miss one pushed
        // between the two reads.
        if self.ended() && self.payloads.is_empty() {
            return None;
        }
        Some(self.payloads.take(max_bytes))
    }

    pub(crate) async fn ready(&self) {
        let mut progress = self.progress.subscribe();
        while !self.ended() && self.payloads.is_empty() {
            if progress.changed().await.is_err() {
                return;
            }
        }
    }
}

pub(crate) struct Renewal {
    pub(crate) bus: PluginBus,
    pub(crate) topic: String,
    pub(crate) shutdown: CancellationToken,
    pub(crate) entry: String,
}

impl Renewal {
    /// Waits a first step before it subscribes, so a stream the store ends at
    /// once is not renewed in a loop.
    async fn subscribe_again(&self) -> Result<BoxStream<'static, Vec<u8>>, StoreError> {
        tokio::time::sleep(RENEW_BACKOFF).await;
        (|| self.bus.subscribe(&self.topic))
            .retry(backoff(RENEW_BACKOFF, MAX_RENEW_BACKOFF))
            .notify(|error, _| {
                tracing::warn!(
                    entry = %self.entry,
                    topic = %self.topic,
                    %error,
                    "a grpc plugin's bus subscription could not subscribe again"
                );
            })
            .await
    }
}

/// A bus subscription's payloads, read by a task of its own until it drops. A
/// plugin that falls behind loses the oldest.
pub(crate) struct Subscription {
    pub(crate) payloads: Arc<Queue>,
    stop: CancellationToken,
}

impl Subscription {
    /// Subscribes again after a backoff when the store ends the stream. The
    /// payloads end only when a stream ends after the entry's shutdown has
    /// begun.
    pub(crate) fn spawn(
        stream: BoxStream<'static, Vec<u8>>,
        renewal: Renewal,
        backlog: Backlog,
    ) -> Self {
        let payloads = Arc::new(Queue::new(backlog.logged_as(renewal.entry.clone())));
        let stop = CancellationToken::new();
        let reader = Arc::clone(&payloads);
        let stopped = stop.clone();
        tokio::spawn(async move {
            let mut stream = stream;
            'reading: loop {
                loop {
                    tokio::select! {
                        () = stopped.cancelled() => break 'reading,
                        payload = stream.next() => match payload {
                            Some(payload) => reader.push(payload),
                            None => break,
                        },
                    }
                }
                stream = tokio::select! {
                    () = stopped.cancelled() => break 'reading,
                    () = renewal.shutdown.cancelled() => break 'reading,
                    renewed = renewal.subscribe_again() => match renewed {
                        Ok(stream) => stream,
                        Err(_) => break 'reading,
                    },
                };
            }
            reader.end();
        });
        Self { payloads, stop }
    }
}

impl Drop for Subscription {
    fn drop(&mut self) {
        self.stop.cancel();
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use aura_events::agent::{AgentEvent, AgentEventPayload};
    use aura_events::run::SessionEventPayload;
    use aura_events::{SequenceNumber, SessionId, Timestamp};
    use tokio::sync::{mpsc, oneshot};

    use super::*;

    pub(crate) fn event(seq: u64, run_id: RunId, text: &str) -> SessionEvent {
        SessionEvent {
            session_id: SessionId::new("acme.bot:k:c").unwrap(),
            run_id: Some(run_id),
            seq: SequenceNumber::try_from(seq).unwrap(),
            at: Timestamp::from_unix_millis(1_700_000_000_000),
            payload: SessionEventPayload::Agent(AgentEvent::single_agent(
                AgentEventPayload::TextDelta {
                    content: text.to_owned(),
                },
            )),
        }
    }

    pub(crate) struct Scripted {
        pub(crate) events: mpsc::UnboundedSender<SessionEvent>,
        pub(crate) outcome: oneshot::Sender<RunOutcome>,
        pub(crate) run_id: RunId,
    }

    pub(crate) fn scripted() -> (Scripted, RunHandle) {
        let (events, events_rx) = mpsc::unbounded_channel();
        let (outcome, outcome_rx) = oneshot::channel();
        let run_id = RunId::mint();
        (
            Scripted {
                events,
                outcome,
                run_id,
            },
            RunHandle::new(run_id, events_rx, outcome_rx),
        )
    }

    #[test]
    fn a_follower_keeps_its_runs_newest_events_within_its_cap() {
        let mut log = Log::default();
        let note = "x".repeat(1024 * 1024);
        let run_id = RunId::mint();

        for seq in 1..=100 {
            log.push(&event(seq, run_id, &note));
        }

        assert!(log.bytes <= MAX_KEPT_EVENTS_LEN, "{}", log.bytes);
        assert_eq!(log.end(), 100);
        assert!(log.first > 30, "{}", log.first);
    }

    async fn ended(events: &[&str]) -> Arc<Follower> {
        let followers = Arc::new(Followers::default());
        let (run, handle) = scripted();
        let held = followers.follow(handle);
        let follower = Arc::clone(held.follower());
        for (seq, text) in (1..).zip(events) {
            run.events.send(event(seq, run.run_id, text)).unwrap();
        }
        drop(run.events);
        run.outcome
            .send(RunOutcome::Completed {
                content: "done".to_owned(),
            })
            .unwrap();
        follower.ended().await;
        follower
    }

    #[tokio::test]
    async fn every_read_from_an_offset_reads_on_and_ends_with_the_outcome() {
        let follower = ended(&["a", "b", "c"]).await;

        let first = follower.read(0, 1, usize::MAX);
        assert_eq!((first.events.len(), first.next), (1, 1));
        assert!(first.outcome.is_none());
        let rest = follower.read(first.next, usize::MAX, usize::MAX);
        assert_eq!((rest.events.len(), rest.next), (2, 3));
        assert!(matches!(
            rest.outcome,
            Some((RunOutcome::Completed { .. }, _))
        ));

        let again = follower.read(0, usize::MAX, usize::MAX);
        assert_eq!(again.events.len(), 3, "offsets keep no state between reads");
    }

    #[tokio::test]
    async fn a_wait_wakes_for_new_events_and_for_the_runs_end() {
        let followers = Arc::new(Followers::default());
        let (run, handle) = scripted();
        let held = followers.follow(handle);
        let follower = Arc::clone(held.follower());

        let waiter = Arc::clone(&follower);
        let woken = tokio::spawn(async move { waiter.changed(0).await });
        run.events.send(event(1, run.run_id, "hi")).unwrap();
        tokio::time::timeout(Duration::from_secs(5), woken)
            .await
            .unwrap()
            .unwrap();

        assert_eq!(follower.read(0, usize::MAX, usize::MAX).next, 1);
        drop(run.events);
        run.outcome
            .send(RunOutcome::Failed {
                message: "boom".to_owned(),
            })
            .unwrap();
        tokio::time::timeout(Duration::from_secs(5), follower.changed(1))
            .await
            .unwrap();
        assert!(matches!(
            follower.read(1, usize::MAX, usize::MAX).outcome,
            Some((RunOutcome::Failed { .. }, _))
        ));
    }

    #[test]
    fn a_read_behind_the_first_kept_event_resumes_there() {
        let followers = Arc::new(Followers::default());
        let follower = Arc::new(Follower {
            run_id: RunId::mint(),
            log: Mutex::default(),
            progress: watch::Sender::new(false),
            holds: AtomicUsize::new(0),
            released: Notify::new(),
            followed: Arc::clone(&followers.bytes),
        });
        {
            let mut log = follower.log();
            for seq in 1..=5 {
                log.push(&event(seq, follower.run_id, "x"));
            }
            log.first = 2;
            log.events.drain(..2);
        }

        let read = follower.read(0, usize::MAX, usize::MAX);
        assert_eq!((read.events.len(), read.next), (3, 5));
    }

    #[tokio::test]
    async fn an_event_no_message_holds_is_passed_over() {
        let follower = ended(&["small", &"x".repeat(4_000), "after"]).await;

        let read = follower.read(0, usize::MAX, 1_024);

        assert_eq!(read.events.len(), 2);
        assert!(read.events[0].json.contains("small"));
        assert!(read.events[1].json.contains("after"));
        assert_eq!(read.next, 3, "one event lost");
        assert!(read.outcome.is_some(), "the read moved past the run");
    }

    #[tokio::test]
    async fn a_batch_stops_at_its_target_and_within_the_limit() {
        let x = "x".repeat(200);
        let follower = ended(&[&x, &x, &x, &x]).await;
        let one = prost::encoding::message::encoded_len(
            1,
            &whole(&event(1, follower.run_id, &x)).unwrap(),
        );

        let first = follower.read(0, one, usize::MAX);
        let second = follower.read(first.next, usize::MAX, 2 * one + OFFSET_ROOM);
        let rest = follower.read(second.next, usize::MAX, usize::MAX);

        assert_eq!(first.events.len(), 1);
        assert_eq!(second.events.len(), 2);
        assert_eq!(rest.events.len(), 1);
        assert_eq!(rest.next, 4);
    }

    #[tokio::test]
    async fn an_ended_runs_outcome_counts_until_the_run_is_let_go() {
        let followers = Arc::new(Followers::within(4096));
        let (run, handle) = scripted();
        let held = followers.follow(handle);
        let follower = Arc::clone(held.follower());
        drop(run.events);
        let answer = "x".repeat(8192);
        run.outcome
            .send(RunOutcome::Completed {
                content: answer.clone(),
            })
            .unwrap();
        follower.ended().await;
        let counted = || followers.counter().load(Ordering::Relaxed);

        assert_eq!(counted(), answer.len() + EVENT_OVERHEAD);
        followers.shed();
        assert!(followers.over(), "a shed keeps a held run's outcome");

        drop(held);
        drop(follower);
        tokio::time::timeout(Duration::from_secs(5), async {
            while counted() != 0 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("letting the run go frees its outcome");
    }

    /// Other streams' batches push the entry over its cap after the last event
    /// arrived, so only the reader's own wait can shed the ended run's events.
    #[tokio::test(start_paused = true)]
    async fn a_reader_waiting_for_room_sheds_what_an_ended_run_keeps() {
        let followers = Arc::new(Followers::within(4096));
        let (run, handle) = scripted();
        let held = followers.follow(handle);
        let follower = Arc::clone(held.follower());
        for seq in 1..=20 {
            run.events
                .send(event(seq, run.run_id, &"x".repeat(100)))
                .unwrap();
        }
        drop(run.events);
        run.outcome
            .send(RunOutcome::Completed {
                content: "done".to_owned(),
            })
            .unwrap();
        follower.ended().await;
        followers.counter().fetch_add(2048, Ordering::Relaxed);
        assert!(
            followers.over(),
            "{}",
            followers.counter().load(Ordering::Relaxed)
        );

        let reader = Arc::new(AtomicUsize::new(0));
        let mut in_flight = crate::in_flight::InFlight::new(&reader);
        let room = in_flight.room(|| followers.over(), || followers.shed());

        tokio::time::timeout(Duration::from_secs(5), room)
            .await
            .expect("the ended run's events are shed, so the reader gets room");
    }
}
