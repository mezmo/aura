//! The runtime's recorder: one task that does the async work a `Drop` or a
//! synchronous call cannot do itself. It is handed:
//!
//! - an observer's detach to write, by a dropped subscription
//! - a session to let go, by a dropped attach whose event was never appended
//! - the append of an attach event to settle, by a dropped attach whose
//!   event was being appended
//! - a run's `StopRequested` to write, by the run's first stop
//! - a queued run with no task to end, by the run's first stop
//! - a closed session's subscriptions to end once a run settles, by the
//!   give-up of part of that run's ending (see `Shared::close_session`)
//!
//! Each chore runs on a task of its own, so a write that stalls on one
//! session holds up no other.

use std::sync::{Arc, Weak};

use aura_events::SessionId;
use aura_events::run::DetachCause;
use tokio::sync::{mpsc, oneshot};
use tokio::task::{AbortHandle, JoinSet};

use super::Shared;
use super::observe::{DroppedAttach, PendingDetach};
use super::record::{RunRecord, StopRequestedWrite};

/// Work handed to the recorder.
pub(super) enum Chore {
    /// An observer's detach, to write to its session's stream.
    Detach {
        pending: PendingDetach,
        recorded: oneshot::Sender<()>,
    },
    /// A session to let go if it holds nothing.
    LetGo(SessionId),
    /// An attach whose caller went while its event was being appended, to
    /// settle (see `Shared::settle_dropped_attach`).
    DroppedAttach(DroppedAttach),
    /// A run's first stop, to write to its session's stream.
    StopRequested(StopRequestedWrite),
    /// A stopped run, to end if it is queued with no task.
    EndQueuedRun(Arc<RunRecord>),
    /// A run whose session is closed, whose session's subscriptions end once
    /// it settles.
    CloseSubscriptionsOnceSettled(Arc<RunRecord>),
}

impl Chore {
    pub(super) async fn run(self, shared: Arc<Shared>) {
        match self {
            Self::Detach { pending, recorded } => {
                shared.record_detach(pending, DetachCause::Released).await;
                let _ = recorded.send(());
            }
            Self::LetGo(id) => shared.let_go_if_idle(&id),
            Self::DroppedAttach(dropped) => shared.settle_dropped_attach(dropped).await,
            Self::StopRequested(stop) => stop.journal(&shared).await,
            Self::EndQueuedRun(record) => shared.end_queued_run(&record),
            Self::CloseSubscriptionsOnceSettled(record) => {
                record.settled().await;
                shared.close_subscriptions(&record.session().id());
            }
        }
    }
}

/// The recorder's queue and its task.
pub(super) struct Recorder {
    chores: mpsc::UnboundedSender<Chore>,
    task: AbortHandle,
}

impl Recorder {
    /// Starts the recorder on the current tokio runtime. It holds `shared`
    /// weakly, since `shared` holds the recorder, and ends once `shared` is
    /// gone.
    fn start(shared: Weak<Shared>) -> Self {
        let (chores, mut queue) = mpsc::unbounded_channel::<Chore>();
        let task = tokio::spawn(async move {
            let mut running = JoinSet::new();
            loop {
                tokio::select! {
                    chore = queue.recv() => {
                        let Some(chore) = chore else { break };
                        let Some(shared) = shared.upgrade() else { break };
                        running.spawn(chore.run(shared));
                    }
                    Some(_) = running.join_next(), if !running.is_empty() => {}
                }
            }
            while running.join_next().await.is_some() {}
        });
        Self {
            chores,
            task: task.abort_handle(),
        }
    }
}

impl Shared {
    /// Starts the recorder if it is not running yet. Must run on a tokio
    /// runtime.
    pub(super) fn start_recorder(self: &Arc<Self>) {
        self.recorder
            .get_or_init(|| Recorder::start(Arc::downgrade(self)));
    }

    /// Hands `chore` to the recorder. A chore the recorder will not run is
    /// dropped here instead, which releases what it holds; that happens
    /// only once a drain has stopped the recorder, or the runtime is gone.
    pub(super) fn hand_off(&self, chore: Chore) {
        if let Some(recorder) = self.recorder.get() {
            let _ = recorder.chores.send(chore);
        }
    }

    /// Stops the recorder and every chore it is running.
    pub(super) fn stop_recorder(&self) {
        if let Some(recorder) = self.recorder.get() {
            recorder.task.abort();
        }
    }

    /// Takes the recorder's place before it starts, and returns the queue
    /// of chores handed to it, for a test to run each when it chooses.
    #[cfg(test)]
    pub(super) fn hold_chores(&self) -> mpsc::UnboundedReceiver<Chore> {
        let (chores, queue) = mpsc::unbounded_channel();
        let task = tokio::spawn(std::future::pending::<()>()).abort_handle();
        assert!(
            self.recorder.set(Recorder { chores, task }).is_ok(),
            "the recorder has not started"
        );
        queue
    }
}
