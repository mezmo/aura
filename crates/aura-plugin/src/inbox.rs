//! Schedules the messages an ingress answers onto runs.
//!
//! An ingress is the part of a plugin that takes messages from an outside
//! app, such as mentions in a chat app, and answers each with a run of the
//! plugin's agent. An [`Inbox`] schedules those answers. It keeps each
//! session's messages in the order they arrived, bounds how many it answers
//! at once, and calls the plugin's [`Answerer`] to build each run and to
//! deliver its answer. It is built on the [`Host`](crate::Host) API alone.
//!
//! # How a message is answered
//!
//! 1. [`Inbox::reserve`] takes a place for the message at the back of its
//!    session's line.
//! 2. [`Reservation::submit`] hands the message over, and the inbox answers
//!    it in a task it starts with [`Host::spawn`](crate::Host::spawn).
//! 3. The task waits until each message ahead of it in the line has left the
//!    line or had its start answered.
//! 4. The task takes the session's turn with
//!    [`Host::await_turn`](crate::Host::await_turn).
//! 5. Holding the turn, the task waits for one of the inbox's answer slots.
//! 6. With a slot, it asks [`Answerer::prepare`] for the run and starts it
//!    with [`Host::start_run`](crate::Host::start_run).
//! 7. It calls [`Answerer::deliver`] with the started run's [`RunHandle`],
//!    or with the host's reason when the host refused the run.
//!
//! The task holds the turn and the slot until `deliver` returns. The message
//! counts against its session from `reserve` until it leaves the line, which
//! happens when `deliver` returns, when `prepare` skips it, when the inbox
//! lets it go, and when its reservation is dropped unsubmitted.
//!
//! # Order
//!
//! A session's messages are prepared and started in the order they reserved
//! their places, whatever order they are submitted in. So an ingress that
//! checks a message before answering it, such as a dedupe against other
//! pods, reserves first and runs the check after.
//!
//! Messages of different sessions wait for each other only through the
//! limits below. The order holds within one inbox on one pod. Two messages
//! of one session that reach different pods are answered independently.
//!
//! # Limits
//!
//! [`InboxLimits`] sets three bounds.
//!
//! - `slots` bounds the messages answered at once, across sessions. A
//!   message holds a slot from just before `prepare` until `deliver`
//!   returns.
//! - `per_session` bounds the messages one session holds at once, counting
//!   reserved ones, waiting ones and the one being answered. A reservation
//!   past it fails with [`Dropped::ConversationFull`].
//! - `waiting_sessions` bounds the sessions whose message holds the turn
//!   and waits for a slot. A message whose turn comes with no slot free
//!   while that many wait is let go with [`Dropped::TooManyWaiting`].
//!
//! # Dropped messages
//!
//! The inbox lets a message go before its run for one of three reasons, each
//! a [`Dropped`] variant.
//!
//! - [`Dropped::ConversationFull`] when the session already holds
//!   `per_session` messages at `reserve`.
//! - [`Dropped::TooManyWaiting`] when no slot is free and `waiting_sessions`
//!   sessions wait for one as the message's turn comes.
//! - [`Dropped::ShuttingDown`] when shutdown has begun, as the next section
//!   describes.
//!
//! The inbox logs every drop, at `warn`, or at `debug` for shutdown, with
//! the session, the agent and the reason. [`Inbox::reserve`] returns the
//! reason to its caller. For a submitted message the inbox calls
//! [`Answerer::dropped`] once the message's task has given up its turn and
//! slot, so the plugin can do platform work such as adding a reaction. A
//! message that `prepare` skips and one whose reservation is dropped are
//! neither logged nor passed to `dropped`.
//!
//! # Shutdown
//!
//! Once [`Host::shutdown`](crate::Host::shutdown) is cancelled, `reserve`
//! refuses with [`Dropped::ShuttingDown`]. A submitted message that does not
//! yet hold a slot is let go for the same reason. A message that holds a slot
//! is prepared and started, because `start_run` goes ahead until the
//! runtime's drain begins, and it is answered within the grace period. A
//! start the drain refuses lets its message go with
//! [`Dropped::ShuttingDown`], after `prepare` has run. Each answer task is a
//! [`Host::spawn`](crate::Host::spawn) task, so the grace period waits for
//! it from `submit` until `deliver` returns.

use std::collections::{HashMap, VecDeque};
use std::num::NonZeroUsize;
use std::sync::{Arc, Mutex, PoisonError};

use async_trait::async_trait;
use tokio::sync::{Semaphore, oneshot};
use tracing::{debug, warn};

use crate::{HostHandle, PluginSession, RunDescription, RunHandle, SessionId, StartError};

/// The bounds an [`Inbox`] keeps.
///
/// The [module documentation](crate::inbox#limits) says how each bound
/// applies.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct InboxLimits {
    /// The most messages answered at once, across sessions.
    pub slots: NonZeroUsize,
    /// The most messages one session holds at once, reserved, waiting or
    /// being answered.
    pub per_session: NonZeroUsize,
    /// The most sessions whose message holds the turn and waits for a slot
    /// at once.
    pub waiting_sessions: NonZeroUsize,
}

/// Why the inbox let a message go unanswered.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Dropped {
    /// The host's shutdown had begun.
    ShuttingDown,
    /// Its session already held [`InboxLimits::per_session`] messages.
    ConversationFull,
    /// [`InboxLimits::waiting_sessions`] sessions were already waiting for a
    /// slot.
    TooManyWaiting,
}

impl std::fmt::Display for Dropped {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::ShuttingDown => "the server is shutting down",
            Self::ConversationFull => "too many messages are queued in its session",
            Self::TooManyWaiting => "too many sessions are waiting for an answer slot",
        })
    }
}

impl std::error::Error for Dropped {}

/// What [`Answerer::prepare`] decides for a message.
#[derive(Debug)]
pub enum Prepared {
    /// Start this run to answer the message.
    Run(RunDescription),
    /// Leave the message unanswered.
    Skip,
}

/// How the host answered a message's start, as [`Answerer::deliver`] gets
/// it.
#[derive(Debug)]
pub enum Delivery {
    /// The run started. Its handle reads the run's events and its outcome.
    Started(RunHandle),
    /// The host did not start the run.
    Refused {
        /// The host's reason, for logs.
        message: String,
    },
}

/// The plugin's side of an [`Inbox`], which builds each message's run and
/// delivers its answer.
///
/// `M` is the ingress's message type. For each message it answers, the inbox
/// calls [`prepare`](Answerer::prepare) and then
/// [`deliver`](Answerer::deliver) from the message's own task, so calls for
/// different messages may run at once. It calls
/// [`dropped`](Answerer::dropped) for a submitted message it lets go before
/// its run.
#[async_trait]
pub trait Answerer<M: Send + Sync + 'static>: Send + Sync {
    /// Builds the run that answers `message`, or skips the message.
    ///
    /// The inbox calls this once the message holds its session's turn and an
    /// answer slot, so no other message of the session is being answered on
    /// this pod. Read the conversation here. The history should keep the
    /// session's earlier messages and the answers posted to them, including
    /// answers newer than `message`. An earlier message's `deliver` returns
    /// before this call, and the answer it posted may be newer than
    /// `message`, so a read or filter bounded at `message`'s own time drops
    /// that answer.
    ///
    /// Return [`Prepared::Skip`] to leave the message unanswered, with no
    /// call to `deliver` or `dropped` and no log line.
    async fn prepare(&self, message: &M) -> Prepared;

    /// Receives the run started for `message`, or the host's refusal to start
    /// it.
    ///
    /// The inbox calls this once for each message whose run started or that
    /// the host refused with [`StartError::Failed`], which the host has
    /// already logged. The inbox holds the session's turn and the answer slot
    /// until this returns, so the session's next message is prepared only
    /// afterwards and its history holds this answer. Read the run's events or
    /// await its outcome on the [`RunHandle`], and post the answer before
    /// returning.
    ///
    /// An ingress that marks a message as taken up, such as with a reaction,
    /// does so at the top of the [`Delivery::Started`] arm. Every message it
    /// marks then gets its reply, since a message the inbox lets go never
    /// reaches this call.
    ///
    /// # Cancellation
    ///
    /// The shutdown's grace period waits for this call. When the call still
    /// runs once the grace period and the runtime's drain are over, the host
    /// aborts its task, which drops the future.
    async fn deliver(&self, message: &M, delivery: Delivery);

    /// Takes a submitted message the inbox let go before its run, with the
    /// reason.
    ///
    /// The inbox calls this from the message's task, which has already given
    /// up the session's turn and its answer slot, so the session's next
    /// message goes on meanwhile. A let-go can come after `prepare`, when the
    /// runtime's drain refuses the start. The inbox has already logged the
    /// drop, so this is for platform work, such as a reaction or handing the
    /// message to another pod. The shutdown's grace period waits for it. The
    /// default does nothing.
    async fn dropped(&self, _message: &M, _reason: Dropped) {}
}

/// Answers an ingress's messages through its host, in order within each
/// session and at most [`InboxLimits::slots`] at once.
///
/// The [module documentation](crate::inbox) describes how a message is
/// answered, the order and limits the inbox keeps, why it lets a message go,
/// and what shutdown does. Cloning an inbox is cheap, and the clones share
/// its lines, slots and [`Answerer`].
pub struct Inbox<M> {
    shared: Arc<Shared<M>>,
}

impl<M> Clone for Inbox<M> {
    fn clone(&self) -> Self {
        Self {
            shared: Arc::clone(&self.shared),
        }
    }
}

struct Shared<M> {
    host: HostHandle,
    answerer: Arc<dyn Answerer<M>>,
    per_session: usize,
    lines: Arc<Lines>,
    slots: Arc<Semaphore>,
    waiting: Arc<Semaphore>,
}

impl<M: Send + Sync + 'static> Inbox<M> {
    /// Builds an inbox that answers through `host` with `answerer`, within
    /// `limits`.
    ///
    /// Build one inbox per instance and keep it on the instance, since tasks
    /// an earlier attempt of
    /// [`PluginInstance::run_background`](crate::PluginInstance::run_background)
    /// started outlive it.
    pub fn new(host: HostHandle, limits: InboxLimits, answerer: Arc<dyn Answerer<M>>) -> Self {
        Self {
            shared: Arc::new(Shared {
                host,
                answerer,
                per_session: limits.per_session.get(),
                lines: Arc::default(),
                slots: Arc::new(Semaphore::new(limits.slots.get())),
                waiting: Arc::new(Semaphore::new(limits.waiting_sessions.get())),
            }),
        }
    }

    /// Takes a place at the back of `session`'s line for a message to submit
    /// later.
    ///
    /// Reserve as the message arrives, before any check that may take a
    /// while, such as a dedupe against other pods. The session's messages
    /// then keep their arrival order whatever order the checks finish in.
    /// Submit the message with [`Reservation::submit`], or drop the
    /// reservation to give the place up.
    ///
    /// # Errors
    ///
    /// Returns [`Dropped::ShuttingDown`] once
    /// [`Host::shutdown`](crate::Host::shutdown) is cancelled, and
    /// [`Dropped::ConversationFull`] when `session` already holds
    /// [`InboxLimits::per_session`] messages. The inbox logs either refusal
    /// and calls no [`Answerer`] method for it.
    pub fn reserve(&self, session: PluginSession) -> Result<Reservation<M>, Dropped> {
        let shared = &self.shared;
        let entered = if shared.host.shutdown().is_cancelled() {
            Err(Dropped::ShuttingDown)
        } else {
            // The place is taken here, not in the answer task, since spawned
            // tasks may first run in any order.
            shared
                .lines
                .enter(session.id(), shared.per_session)
                .ok_or(Dropped::ConversationFull)
        };
        let place = entered.inspect_err(|&reason| shared.log_drop(&session, reason))?;
        Ok(Reservation {
            shared: Arc::clone(shared),
            session,
            place,
        })
    }
}

/// A message's place in its session's line, from [`Inbox::reserve`].
///
/// The place counts against the session's [`InboxLimits::per_session`] until
/// the message leaves the line. Dropping the reservation unsubmitted gives the
/// place up, and the session's later messages move up.
pub struct Reservation<M> {
    shared: Arc<Shared<M>>,
    session: PluginSession,
    place: Place,
}

impl<M: Send + Sync + 'static> Reservation<M> {
    /// The session whose line holds this place.
    #[must_use]
    pub fn session(&self) -> &PluginSession {
        &self.session
    }

    /// Whether another of the session's messages was held when this one took
    /// its place.
    ///
    /// Such a message waits for that one's turn first.
    #[must_use]
    pub fn behind(&self) -> bool {
        self.place.behind
    }

    /// Hands `message` to the inbox, which answers it in a task started with
    /// [`Host::spawn`](crate::Host::spawn).
    pub fn submit(self, message: M) {
        let Self {
            shared,
            session,
            place,
        } = self;
        let task = Arc::clone(&shared);
        shared.host.spawn(Box::pin(async move {
            if let Some(reason) = task.answer(place, &session, &message).await {
                task.let_go(&session, &message, reason).await;
            }
        }));
    }
}

impl<M: Send + Sync + 'static> Shared<M> {
    fn log_drop(&self, session: &PluginSession, reason: Dropped) {
        let agent = &self.host.agent().id;
        match reason {
            Dropped::ShuttingDown => debug!(%session, %agent, %reason, "plugin message dropped"),
            Dropped::ConversationFull | Dropped::TooManyWaiting => {
                warn!(%session, %agent, %reason, "plugin message dropped");
            }
        }
    }

    async fn let_go(&self, session: &PluginSession, message: &M, reason: Dropped) {
        self.log_drop(session, reason);
        self.answerer.dropped(message, reason).await;
    }

    /// Answers `message`, or returns why it lets the message go. The turn,
    /// slot and place the answer took are given up by the time it returns.
    async fn answer(
        &self,
        mut place: Place,
        session: &PluginSession,
        message: &M,
    ) -> Option<Dropped> {
        let shutdown = self.host.shutdown();
        tokio::select! {
            biased;
            () = place.ticket() => {}
            () = shutdown.cancelled() => {
                return Some(Dropped::ShuttingDown);
            }
        }

        let Ok(turn) = self.host.await_turn(session).await else {
            return Some(Dropped::ShuttingDown);
        };
        if shutdown.is_cancelled() {
            return Some(Dropped::ShuttingDown);
        }

        // A message that finds a slot free never counts as waiting, so
        // `waiting` counts only the messages that wait.
        let _slot = match Arc::clone(&self.slots).try_acquire_owned() {
            Ok(slot) => slot,
            Err(_) => {
                let Ok(_waiting) = Arc::clone(&self.waiting).try_acquire_owned() else {
                    return Some(Dropped::TooManyWaiting);
                };
                let slot = tokio::select! {
                    biased;
                    () = shutdown.cancelled() => {
                        return Some(Dropped::ShuttingDown);
                    }
                    slot = Arc::clone(&self.slots).acquire_owned() => slot,
                };
                let Ok(slot) = slot else {
                    return None;
                };
                slot
            }
        };

        let prepared = self.answerer.prepare(message).await;
        let Prepared::Run(run) = prepared else {
            return None;
        };

        let delivery = match self.host.start_run(&turn, run).await {
            Ok(handle) => Delivery::Started(handle),
            Err(StartError::ShuttingDown) => {
                return Some(Dropped::ShuttingDown);
            }
            Err(StartError::Failed { message: why }) => Delivery::Refused { message: why },
        };
        place.pass_ticket();
        self.answerer.deliver(message, delivery).await;
        None
    }
}

/// Each session's messages, and the line they take its turn in.
#[derive(Default)]
struct Lines(Mutex<HashMap<SessionId, Line>>);

#[derive(Default)]
struct Line {
    /// Messages the inbox holds for the session.
    held: usize,
    /// Whether a message holds the ticket.
    serving: bool,
    /// Those waiting for the ticket, first in line at the front.
    waiting: VecDeque<oneshot::Sender<()>>,
}

impl Line {
    fn pass_ticket(&mut self) {
        while let Some(next) = self.waiting.pop_front() {
            if next.send(()).is_ok() {
                return;
            }
        }
        self.serving = false;
    }
}

/// A message's place in its session's line. It counts the message until it
/// leaves, and its ticket is the right to ask for the session's turn.
struct Place {
    lines: Arc<Lines>,
    session: SessionId,
    ticket: Ticket,
    /// Another message of the session was held when this one entered.
    behind: bool,
}

enum Ticket {
    Waiting(oneshot::Receiver<()>),
    Held,
    Passed,
}

impl Lines {
    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<SessionId, Line>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn enter(self: &Arc<Self>, session: &SessionId, cap: usize) -> Option<Place> {
        let mut lines = self.lock();
        if lines.get(session).is_some_and(|line| line.held >= cap) {
            return None;
        }
        let line = lines.entry(session.clone()).or_default();
        let behind = line.held > 0;
        line.held += 1;
        let ticket = if line.serving {
            let (next, ticket) = oneshot::channel();
            line.waiting.push_back(next);
            Ticket::Waiting(ticket)
        } else {
            line.serving = true;
            Ticket::Held
        };
        Some(Place {
            lines: Arc::clone(self),
            session: session.clone(),
            ticket,
            behind,
        })
    }
}

impl Place {
    /// Resolves once the place holds the ticket.
    async fn ticket(&mut self) {
        if let Ticket::Waiting(ticket) = &mut self.ticket {
            let _ = ticket.await;
            self.ticket = Ticket::Held;
        }
    }

    fn pass_ticket(&mut self) {
        if matches!(self.ticket, Ticket::Held) {
            self.ticket = Ticket::Passed;
            if let Some(line) = self.lines.lock().get_mut(&self.session) {
                line.pass_ticket();
            }
        }
    }
}

impl Drop for Place {
    fn drop(&mut self) {
        let mut lines = self.lines.lock();
        let Some(line) = lines.get_mut(&self.session) else {
            return;
        };
        match std::mem::replace(&mut self.ticket, Ticket::Passed) {
            Ticket::Held => line.pass_ticket(),

            // Under the lock no one can pass the ticket meanwhile, so after
            // `close` the receiver holds it exactly when it was passed here.
            Ticket::Waiting(mut ticket) => {
                ticket.close();
                if ticket.try_recv().is_ok() {
                    line.pass_ticket();
                } else {
                    line.waiting.retain(|next| !next.is_closed());
                }
            }
            Ticket::Passed => {}
        }
        line.held -= 1;
        if line.held == 0 {
            lines.remove(&self.session);
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    use futures::FutureExt;
    use futures::future::BoxFuture;
    use tokio::sync::mpsc;
    use tokio_util::sync::CancellationToken;

    use super::*;
    use crate::{
        AgentView, Host, PluginBus, PluginKv, PluginRecords, ReportedStatus, RunId, RunOutcome,
        SessionTurn, ShuttingDown,
    };

    pub(crate) struct FakeHost {
        agent: AgentView,
        shutdown: CancellationToken,
        turns: Mutex<HashMap<SessionId, Arc<tokio::sync::Mutex<()>>>>,
        refusals: Mutex<VecDeque<StartError>>,
        started: Mutex<Vec<(String, RunId)>>,
        spawned: AtomicUsize,
    }

    impl FakeHost {
        pub(crate) fn new() -> Self {
            Self {
                agent: AgentView {
                    id: "solo".to_owned(),
                    has_hitl: false,
                },
                shutdown: CancellationToken::new(),
                turns: Mutex::default(),
                refusals: Mutex::default(),
                started: Mutex::default(),
                spawned: AtomicUsize::new(0),
            }
        }

        fn refuse_next(&self, error: StartError) {
            self.refusals.lock().unwrap().push_back(error);
        }

        fn run_of(&self, prompt: &str) -> RunId {
            let started = self.started.lock().unwrap();
            started.iter().find(|(p, _)| p == prompt).unwrap().1
        }
    }

    #[async_trait]
    impl Host for FakeHost {
        fn agent(&self) -> &AgentView {
            &self.agent
        }

        fn shutdown(&self) -> CancellationToken {
            self.shutdown.clone()
        }

        fn set_status(&self, _status: ReportedStatus, _reason: Option<String>) {}

        fn session(&self, rest: &str) -> PluginSession {
            PluginSession::new(SessionId::new(format!("test:{rest}")).unwrap())
        }

        async fn await_turn(&self, session: &PluginSession) -> Result<SessionTurn, ShuttingDown> {
            let lock = {
                let mut turns = self.turns.lock().unwrap();
                Arc::clone(turns.entry(session.id().clone()).or_default())
            };
            if let Ok(guard) = Arc::clone(&lock).try_lock_owned() {
                return Ok(SessionTurn::new(session.clone(), guard));
            }
            tokio::select! {
                biased;
                () = self.shutdown.cancelled() => Err(ShuttingDown),
                guard = lock.lock_owned() => Ok(SessionTurn::new(session.clone(), guard)),
            }
        }

        async fn start_run(
            &self,
            _turn: &SessionTurn,
            run: RunDescription,
        ) -> Result<RunHandle, StartError> {
            if let Some(error) = self.refusals.lock().unwrap().pop_front() {
                return Err(error);
            }
            let run_id = RunId::mint();
            self.started
                .lock()
                .unwrap()
                .push((run.prompt.clone(), run_id));
            let (_events_tx, events) = mpsc::unbounded_channel();
            let (outcome_tx, outcome) = oneshot::channel();
            outcome_tx
                .send(RunOutcome::Completed {
                    content: run.prompt,
                })
                .unwrap();
            Ok(RunHandle::new(run_id, events, outcome))
        }

        fn cancel_run(&self, _run: RunId, _reason: Option<String>) -> bool {
            unreachable!("the inbox never cancels a run")
        }

        fn spawn(&self, task: BoxFuture<'static, ()>) {
            self.spawned.fetch_add(1, Ordering::SeqCst);
            tokio::spawn(task);
        }

        fn kv(&self) -> PluginKv {
            unreachable!("the inbox never reads the store")
        }

        fn records(&self) -> PluginRecords {
            unreachable!("the inbox never reads the store")
        }

        fn bus(&self) -> PluginBus {
            unreachable!("the inbox never uses the bus")
        }
    }

    #[derive(Clone, Debug, PartialEq, Eq)]
    enum Call {
        Prepare(&'static str),
        Deliver(&'static str, Delivered),
        Dropped(&'static str, Dropped),
    }

    /// A delivery as the recorder saw it, with a started run read to its
    /// outcome.
    #[derive(Clone, Debug, PartialEq, Eq)]
    enum Delivered {
        Ran { run_id: RunId, outcome: RunOutcome },
        Refused { message: String },
    }

    struct Recorder {
        shutdown: CancellationToken,
        calls: Mutex<Vec<Call>>,
        held: Mutex<HashMap<&'static str, oneshot::Receiver<()>>>,
    }

    impl Recorder {
        fn record(&self, call: Call) {
            self.calls.lock().unwrap().push(call);
        }

        fn calls(&self) -> Vec<Call> {
            self.calls.lock().unwrap().clone()
        }

        /// Holds the message's `deliver` or `dropped` until the sender sends.
        fn hold(&self, message: &'static str) -> oneshot::Sender<()> {
            let (release, held) = oneshot::channel();
            self.held.lock().unwrap().insert(message, held);
            release
        }

        async fn wait_if_held(&self, message: &'static str) {
            let held = self.held.lock().unwrap().remove(message);
            if let Some(held) = held {
                held.await.unwrap();
            }
        }
    }

    #[async_trait]
    impl Answerer<&'static str> for Recorder {
        /// Skips a message starting with `skip`, begins shutdown while
        /// preparing one starting with `stop`, never finishes preparing one
        /// starting with `hang`, and lets other tasks run while preparing one
        /// starting with `slow`.
        async fn prepare(&self, message: &&'static str) -> Prepared {
            self.record(Call::Prepare(message));
            if message.starts_with("skip") {
                return Prepared::Skip;
            }
            if message.starts_with("hang") {
                std::future::pending::<()>().await;
            }
            if message.starts_with("slow") {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
            if message.starts_with("stop") {
                self.shutdown.cancel();
            }
            Prepared::Run(RunDescription::new(*message))
        }

        async fn deliver(&self, message: &&'static str, delivery: Delivery) {
            let delivered = match delivery {
                Delivery::Started(handle) => Delivered::Ran {
                    run_id: handle.run_id(),
                    outcome: handle.outcome().await,
                },
                Delivery::Refused { message } => Delivered::Refused { message },
            };
            self.record(Call::Deliver(message, delivered));
            self.wait_if_held(message).await;
        }

        async fn dropped(&self, message: &&'static str, reason: Dropped) {
            self.record(Call::Dropped(message, reason));
            self.wait_if_held(message).await;
        }
    }

    fn setup(limits: InboxLimits) -> (Arc<FakeHost>, Arc<Recorder>, Inbox<&'static str>) {
        let host = Arc::new(FakeHost::new());
        let recorder = Arc::new(Recorder {
            shutdown: host.shutdown.clone(),
            calls: Mutex::default(),
            held: Mutex::default(),
        });
        let inbox = Inbox::new(
            Arc::clone(&host) as HostHandle,
            limits,
            Arc::clone(&recorder) as Arc<dyn Answerer<&'static str>>,
        );
        (host, recorder, inbox)
    }

    const fn n(limit: usize) -> NonZeroUsize {
        NonZeroUsize::new(limit).unwrap()
    }

    const ROOMY: InboxLimits = InboxLimits {
        slots: n(4),
        per_session: n(4),
        waiting_sessions: n(4),
    };

    /// Reserves `message`'s place and submits it, as an ingress that checks
    /// nothing first does.
    fn submit(
        inbox: &Inbox<&'static str>,
        session: PluginSession,
        message: &'static str,
    ) -> Result<(), Dropped> {
        inbox
            .reserve(session)
            .map(|reservation| reservation.submit(message))
    }

    /// Returns once every task is blocked, since paused time advances only
    /// when the runtime is idle.
    async fn settle() {
        tokio::time::sleep(Duration::from_secs(1)).await;
    }

    fn answered(host: &FakeHost, message: &'static str) -> Call {
        Call::Deliver(
            message,
            Delivered::Ran {
                run_id: host.run_of(message),
                outcome: RunOutcome::Completed {
                    content: message.to_owned(),
                },
            },
        )
    }

    #[tokio::test(start_paused = true)]
    async fn a_full_session_drops_its_next_message() {
        let (host, recorder, inbox) = setup(InboxLimits {
            per_session: n(2),
            ..ROOMY
        });
        for message in ["a1", "a2"] {
            submit(&inbox, host.session("a"), message).unwrap();
        }
        assert_eq!(
            submit(&inbox, host.session("a"), "a3"),
            Err(Dropped::ConversationFull)
        );
        submit(&inbox, host.session("b"), "b1").unwrap();
        assert!(recorder.calls().is_empty());

        settle().await;
        submit(&inbox, host.session("a"), "a4").unwrap();
        settle().await;
        let calls = recorder.calls();
        for message in ["a1", "a2", "a4", "b1"] {
            assert!(calls.contains(&answered(&host, message)), "{calls:?}");
        }
        assert!(!calls.contains(&Call::Prepare("a3")), "{calls:?}");
    }

    #[tokio::test(start_paused = true)]
    async fn too_many_waiting_sessions_drops_one_while_the_others_run() {
        let (host, recorder, inbox) = setup(InboxLimits {
            slots: n(1),
            waiting_sessions: n(1),
            ..ROOMY
        });
        let release = recorder.hold("a1");
        submit(&inbox, host.session("a"), "a1").unwrap();
        settle().await;
        submit(&inbox, host.session("b"), "b1").unwrap();
        settle().await;
        submit(&inbox, host.session("c"), "c1").unwrap();
        settle().await;
        assert_eq!(
            recorder.calls(),
            [
                Call::Prepare("a1"),
                answered(&host, "a1"),
                Call::Dropped("c1", Dropped::TooManyWaiting),
            ]
        );

        release.send(()).unwrap();
        settle().await;
        assert_eq!(
            recorder.calls()[3..],
            [Call::Prepare("b1"), answered(&host, "b1")]
        );
    }

    /// A message that finds a slot free is answered while every waiting
    /// place is taken, as when another session's message counts as waiting.
    #[tokio::test(start_paused = true)]
    async fn a_message_with_a_free_slot_is_answered_however_many_wait() {
        let (host, recorder, inbox) = setup(InboxLimits {
            waiting_sessions: n(1),
            ..ROOMY
        });
        let _waiting = Arc::clone(&inbox.shared.waiting)
            .try_acquire_owned()
            .unwrap();
        submit(&inbox, host.session("a"), "a1").unwrap();
        settle().await;
        assert_eq!(
            recorder.calls(),
            [Call::Prepare("a1"), answered(&host, "a1")]
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_let_go_message_frees_its_turn_before_dropped_runs() {
        let (host, recorder, inbox) = setup(InboxLimits {
            slots: n(1),
            waiting_sessions: n(1),
            ..ROOMY
        });
        let delivering = recorder.hold("a1");
        let dropping = recorder.hold("c1");
        submit(&inbox, host.session("a"), "a1").unwrap();
        settle().await;
        submit(&inbox, host.session("b"), "b1").unwrap();
        settle().await;
        submit(&inbox, host.session("c"), "c1").unwrap();
        settle().await;
        assert_eq!(
            recorder.calls().last(),
            Some(&Call::Dropped("c1", Dropped::TooManyWaiting))
        );
        assert!(host.await_turn(&host.session("c")).now_or_never().is_some());

        dropping.send(()).unwrap();
        delivering.send(()).unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn the_turn_is_held_until_the_reply() {
        let (host, recorder, inbox) = setup(ROOMY);
        let session = host.session("a");
        let release = recorder.hold("a1");
        submit(&inbox, session.clone(), "a1").unwrap();
        submit(&inbox, session.clone(), "a2").unwrap();
        settle().await;
        assert_eq!(
            recorder.calls(),
            [Call::Prepare("a1"), answered(&host, "a1"),]
        );
        assert!(host.await_turn(&session).now_or_never().is_none());

        release.send(()).unwrap();
        settle().await;
        assert_eq!(
            recorder.calls()[2..],
            [Call::Prepare("a2"), answered(&host, "a2")]
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_skipped_message_is_not_delivered() {
        let (host, recorder, inbox) = setup(ROOMY);
        submit(&inbox, host.session("a"), "skip").unwrap();
        settle().await;
        assert_eq!(recorder.calls(), [Call::Prepare("skip")]);
        assert!(host.started.lock().unwrap().is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn a_run_refused_at_shutdown_is_dropped_and_not_delivered() {
        let (host, recorder, inbox) = setup(ROOMY);
        host.refuse_next(StartError::ShuttingDown);
        submit(&inbox, host.session("a"), "a1").unwrap();
        settle().await;
        assert_eq!(
            recorder.calls(),
            [
                Call::Prepare("a1"),
                Call::Dropped("a1", Dropped::ShuttingDown),
            ]
        );
        assert!(host.started.lock().unwrap().is_empty());
    }

    /// Shutdown begins while the message holds its slot, so it is answered
    /// within the grace period.
    #[tokio::test(start_paused = true)]
    async fn a_message_holding_a_slot_is_answered_after_shutdown_begins() {
        let (host, recorder, inbox) = setup(ROOMY);
        submit(&inbox, host.session("a"), "stop").unwrap();
        settle().await;
        assert!(host.shutdown.is_cancelled());
        assert_eq!(
            recorder.calls(),
            [Call::Prepare("stop"), answered(&host, "stop")]
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_message_waiting_for_its_turn_is_let_go_at_shutdown() {
        let (host, recorder, inbox) = setup(ROOMY);
        let release = recorder.hold("a1");
        submit(&inbox, host.session("a"), "a1").unwrap();
        submit(&inbox, host.session("a"), "a2").unwrap();
        settle().await;
        host.shutdown.cancel();
        settle().await;
        assert_eq!(
            recorder.calls(),
            [
                Call::Prepare("a1"),
                answered(&host, "a1"),
                Call::Dropped("a2", Dropped::ShuttingDown),
            ]
        );
        release.send(()).unwrap();
        settle().await;
    }

    #[tokio::test(start_paused = true)]
    async fn a_message_waiting_for_its_ticket_is_let_go_at_shutdown() {
        let (host, recorder, inbox) = setup(ROOMY);
        submit(&inbox, host.session("a"), "hang").unwrap();
        submit(&inbox, host.session("a"), "a2").unwrap();
        settle().await;
        host.shutdown.cancel();
        settle().await;
        assert_eq!(
            recorder.calls(),
            [
                Call::Prepare("hang"),
                Call::Dropped("a2", Dropped::ShuttingDown),
            ]
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_message_waiting_for_a_slot_is_let_go_at_shutdown() {
        let (host, recorder, inbox) = setup(InboxLimits {
            slots: n(1),
            ..ROOMY
        });
        let release = recorder.hold("a1");
        submit(&inbox, host.session("a"), "a1").unwrap();
        submit(&inbox, host.session("b"), "b1").unwrap();
        settle().await;
        host.shutdown.cancel();
        settle().await;
        assert_eq!(
            recorder.calls(),
            [
                Call::Prepare("a1"),
                answered(&host, "a1"),
                Call::Dropped("b1", Dropped::ShuttingDown),
            ]
        );
        release.send(()).unwrap();
        settle().await;
    }

    #[tokio::test(start_paused = true)]
    async fn a_run_the_host_will_not_start_is_delivered_as_refused() {
        let (host, recorder, inbox) = setup(ROOMY);
        host.refuse_next(StartError::Failed {
            message: "no agent".to_owned(),
        });
        submit(&inbox, host.session("a"), "a1").unwrap();
        settle().await;
        assert_eq!(
            recorder.calls(),
            [
                Call::Prepare("a1"),
                Call::Deliver(
                    "a1",
                    Delivered::Refused {
                        message: "no agent".to_owned()
                    }
                ),
            ]
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_session_prepares_its_messages_in_reserve_order() {
        let (host, recorder, inbox) = setup(ROOMY);
        let session = host.session("a");
        let first = inbox.reserve(session.clone()).unwrap();
        let second = inbox.reserve(session.clone()).unwrap();
        assert_eq!(second.session(), &session);
        assert!(!first.behind());
        assert!(second.behind());
        assert!(!inbox.reserve(host.session("b")).unwrap().behind());
        second.submit("a2");
        settle().await;
        assert!(recorder.calls().is_empty());

        first.submit("a1");
        settle().await;
        assert_eq!(
            recorder.calls(),
            [
                Call::Prepare("a1"),
                answered(&host, "a1"),
                Call::Prepare("a2"),
                answered(&host, "a2"),
            ]
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_dropped_reservation_lets_the_next_message_go_and_frees_its_count() {
        let (host, recorder, inbox) = setup(InboxLimits {
            per_session: n(2),
            ..ROOMY
        });
        let session = host.session("a");
        let first = inbox.reserve(session.clone()).unwrap();
        let second = inbox.reserve(session.clone()).unwrap();
        let release = recorder.hold("a2");
        second.submit("a2");
        settle().await;
        assert!(recorder.calls().is_empty());

        drop(first);
        let third = inbox.reserve(session.clone()).unwrap();
        settle().await;
        assert_eq!(
            recorder.calls(),
            [Call::Prepare("a2"), answered(&host, "a2")]
        );

        third.submit("a3");
        release.send(()).unwrap();
        settle().await;
        assert_eq!(
            recorder.calls()[2..],
            [Call::Prepare("a3"), answered(&host, "a3")]
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_reserve_at_the_session_cap_is_refused_and_spawns_nothing() {
        let (host, recorder, inbox) = setup(InboxLimits {
            per_session: n(1),
            ..ROOMY
        });
        let session = host.session("a");
        let _held = inbox.reserve(session.clone()).unwrap();
        assert_eq!(
            inbox.reserve(session).err(),
            Some(Dropped::ConversationFull)
        );
        settle().await;
        assert_eq!(host.spawned.load(Ordering::SeqCst), 0);
        assert!(recorder.calls().is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn a_reserve_after_shutdown_is_refused() {
        let (host, recorder, inbox) = setup(ROOMY);
        host.shutdown.cancel();
        assert_eq!(
            inbox.reserve(host.session("a")).err(),
            Some(Dropped::ShuttingDown)
        );
        assert_eq!(host.spawned.load(Ordering::SeqCst), 0);
        assert!(recorder.calls().is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn a_cloned_inbox_shares_its_lines_slots_and_answerer() {
        let (host, recorder, inbox) = setup(InboxLimits {
            slots: n(1),
            per_session: n(1),
            ..ROOMY
        });
        let clone = inbox.clone();
        let release = recorder.hold("a1");
        submit(&clone, host.session("a"), "a1").unwrap();
        assert_eq!(
            submit(&inbox, host.session("a"), "a2"),
            Err(Dropped::ConversationFull)
        );
        submit(&inbox, host.session("b"), "b1").unwrap();
        settle().await;
        assert_eq!(
            recorder.calls(),
            [Call::Prepare("a1"), answered(&host, "a1")]
        );

        release.send(()).unwrap();
        settle().await;
        assert_eq!(
            recorder.calls()[2..],
            [Call::Prepare("b1"), answered(&host, "b1")]
        );
    }

    #[derive(Clone, Default)]
    struct Captured(Arc<Mutex<Vec<u8>>>);

    impl Captured {
        fn line_with(&self, needle: &str) -> String {
            let logged = String::from_utf8(self.0.lock().unwrap().clone()).unwrap();
            logged
                .lines()
                .find(|line| line.contains(needle))
                .unwrap_or_else(|| panic!("no line with {needle} in {logged}"))
                .to_owned()
        }
    }

    thread_local! {
        static CAPTURING: std::cell::RefCell<Option<Captured>> =
            const { std::cell::RefCell::new(None) };
    }

    /// Writes a log line into the capture of the thread that logs it, if it
    /// has one.
    struct ThreadSink;

    impl std::io::Write for ThreadSink {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            CAPTURING.with(|capturing| {
                if let Some(captured) = &*capturing.borrow() {
                    captured.0.lock().unwrap().extend_from_slice(buf);
                }
            });
            Ok(buf.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    /// Captures this thread's log lines. One global subscriber writes every
    /// thread's lines, since a thread's own subscriber can miss a callsite
    /// whose interest another test's thread cached first.
    fn capture() -> Captured {
        static INSTALL: std::sync::Once = std::sync::Once::new();
        INSTALL.call_once(|| {
            let subscriber = tracing_subscriber::fmt()
                .with_max_level(tracing::Level::DEBUG)
                .with_writer(|| ThreadSink)
                .with_ansi(false)
                .finish();
            let _ = tracing::subscriber::set_global_default(subscriber);
        });
        let captured = Captured::default();
        CAPTURING.with(|capturing| *capturing.borrow_mut() = Some(captured.clone()));
        captured
    }

    #[tokio::test(start_paused = true)]
    async fn the_inbox_logs_each_drop_with_its_session_and_reason() {
        let captured = capture();

        let (host, recorder, inbox) = setup(InboxLimits {
            per_session: n(1),
            slots: n(1),
            waiting_sessions: n(1),
        });
        let release = recorder.hold("a1");
        submit(&inbox, host.session("a"), "a1").unwrap();
        assert!(submit(&inbox, host.session("a"), "a2").is_err());
        settle().await;
        submit(&inbox, host.session("b"), "b1").unwrap();
        settle().await;
        submit(&inbox, host.session("c"), "c1").unwrap();
        settle().await;
        release.send(()).unwrap();
        settle().await;
        host.shutdown.cancel();
        assert!(submit(&inbox, host.session("d"), "d1").is_err());

        for (session, level, reason) in [
            ("test:a", "WARN", Dropped::ConversationFull),
            ("test:c", "WARN", Dropped::TooManyWaiting),
            ("test:d", "DEBUG", Dropped::ShuttingDown),
        ] {
            let line = captured.line_with(&format!("session={session}"));
            assert!(line.contains(level), "{line}");
            assert!(line.contains(&format!("reason={reason}")), "{line}");
            assert!(line.contains("agent=solo"), "{line}");
        }
        assert_eq!(
            recorder
                .calls()
                .into_iter()
                .filter(|call| matches!(call, Call::Dropped(..)))
                .collect::<Vec<_>>(),
            [Call::Dropped("c1", Dropped::TooManyWaiting)]
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_session_prepares_its_messages_in_submit_order() {
        const MESSAGES: usize = 64;
        for round in 0..20 {
            let (host, recorder, inbox) = setup(InboxLimits {
                per_session: n(MESSAGES),
                ..ROOMY
            });
            let session = host.session("a");
            let sent: Vec<&'static str> = (0..MESSAGES)
                .map(|i| -> &'static str { format!("r{round}m{i}").leak() })
                .collect();
            for &message in &sent {
                submit(&inbox, session.clone(), message).unwrap();
            }
            let delivered = || {
                recorder
                    .calls()
                    .iter()
                    .filter(|call| matches!(call, Call::Deliver(..)))
                    .count()
            };
            tokio::time::timeout(Duration::from_secs(10), async {
                while delivered() < MESSAGES {
                    tokio::time::sleep(Duration::from_millis(1)).await;
                }
            })
            .await
            .expect("every message is answered");

            let prepared: Vec<&'static str> = recorder
                .calls()
                .into_iter()
                .filter_map(|call| match call {
                    Call::Prepare(message) => Some(message),
                    _ => None,
                })
                .collect();
            assert_eq!(prepared, sent, "round {round}");
        }
    }

    #[test]
    fn a_message_leaving_the_line_passes_the_ticket_on() {
        let lines = Arc::new(Lines::default());
        let session = SessionId::new("test:a").unwrap();
        let mut first = lines.enter(&session, 4).unwrap();
        let second = lines.enter(&session, 4).unwrap();
        let third = lines.enter(&session, 4).unwrap();
        let mut fourth = lines.enter(&session, 4).unwrap();
        assert!(first.ticket().now_or_never().is_some());

        drop(second);
        first.pass_ticket();
        assert!(fourth.ticket().now_or_never().is_none());
        drop(third);
        assert!(fourth.ticket().now_or_never().is_some());

        drop(first);
        drop(fourth);
        assert!(lines.lock().is_empty());
    }
}
