//! Opening a session's journal: one opening at a time per session, each on a
//! task of its own, and the `ObserversReset` the first opening in this
//! process journals.

use std::sync::atomic::Ordering;
use std::sync::{Arc, PoisonError};

use aura_events::SessionId;
use aura_events::run::{LifecycleEvent, SessionEventPayload};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use crate::journal::{FIRST_STALLED_ATTEMPT, SessionJournal, SessionJournalStalled};
use crate::session_store::SessionStoreError;

use super::broadcasts::RuntimeProjection;
use super::observe::ObserverProjection;
use super::projection::RunProjection;
use super::record::SessionRecord;
use super::{Refused, Shared};

/// A session's opening, as a start or attach that needs the session finds
/// it.
pub(super) enum SessionOpening {
    /// The opening was begun by the call that found it, and the task runs it
    /// to its outcome.
    Begun {
        outcome: JoinHandle<Result<(), Refused>>,
    },
    /// Another start or attach had begun it, and `over` is the signal that
    /// it has ended.
    AlreadyUnderWay { over: CancellationToken },
}

/// A session's entry among the sessions being opened, held by the task
/// opening it.
struct SessionBeingOpened {
    shared: Arc<Shared>,
    session: SessionId,
    /// The signal that the opening is over, which the starts and attaches
    /// waiting for it wait on.
    over: CancellationToken,
}

impl Drop for SessionBeingOpened {
    /// Ends the opening, so the starts and attaches waiting for it begin
    /// again.
    fn drop(&mut self) {
        self.shared
            .sessions_being_opened
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&self.session);
        self.over.cancel();
    }
}

impl Shared {
    /// Begins opening the journal of the session `id` on a task of its own,
    /// or, when another start or attach has begun it, returns the signal that
    /// its opening is over. The caller holds `admission`.
    ///
    /// The task runs the opening to its end whether or not anyone waits for
    /// it, as an append does (see `AppendPermit::append`): a caller that goes
    /// away stops waiting and changes nothing. So the session's
    /// `ObserversReset`, the record of this process opening it, and its
    /// record among the sessions all land together or not at all, and no
    /// second opening begins while the task runs.
    pub(super) fn begin_opening(self: &Arc<Self>, id: &SessionId) -> SessionOpening {
        let mut being_opened = self
            .sessions_being_opened
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if let Some(over) = being_opened.get(id) {
            return SessionOpening::AlreadyUnderWay { over: over.clone() };
        }
        let over = CancellationToken::new();
        being_opened.insert(id.clone(), over.clone());
        let session_being_opened = SessionBeingOpened {
            shared: Arc::clone(self),
            session: id.clone(),
            over,
        };
        SessionOpening::Begun {
            outcome: tokio::spawn(Arc::clone(self).open_session(session_being_opened)),
        }
    }

    /// Opens the given session's journal, journals its `ObserversReset` if
    /// it needs one, and adds the session's record under `admission`. A
    /// refusal from the store adds nothing.
    ///
    /// The record is added only while no drain has begun, and the session is
    /// not closed for the rest of the process, both checked under
    /// `admission`: a drain sets `draining` under it before it lets go of
    /// every session, and a conflict on the opening's own reset closes the
    /// session under it (see `Shared::end_ownership`). The opening ends at
    /// shutdown, without waiting for a store that does not answer.
    async fn open_session(
        self: Arc<Self>,
        session_being_opened: SessionBeingOpened,
    ) -> Result<(), Refused> {
        let id = &session_being_opened.session;
        let journal = tokio::select! {
            opened = self.open_journal(id) => opened?,
            () = self.shut_down.cancelled() => return Err(Refused::ShuttingDown),
        };

        let _admitted = self.lock_admission();
        if self.draining.load(Ordering::Acquire) {
            return Err(Refused::ShuttingDown);
        }
        if let Some(refusal) = self.refusal_of_closed_session(id) {
            return Err(Refused::Store(refusal));
        }
        self.lock_sessions().insert(
            id.clone(),
            Arc::new(SessionRecord::new(id.clone(), journal)),
        );
        // Ends the opening while `admission` is still held, so a start or
        // attach that takes it next finds the record.
        drop(session_being_opened);
        Ok(())
    }

    /// Opens the session `id`'s journal and journals its `ObserversReset`
    /// if it needs one.
    async fn open_journal(
        self: &Arc<Self>,
        id: &SessionId,
    ) -> Result<SessionJournal, SessionStoreError> {
        let journal = SessionJournal::open_reporting_stalls(
            id.clone(),
            Arc::clone(&self.journal_store),
            Box::new(RuntimeProjection::new(
                self,
                ObserverProjection::new(self),
                RunProjection::new(self),
                self.broadcasts.clone(),
            )),
            Arc::new(log_stalled_journal),
        )
        .await?;
        // A session whose writer still owed writes when it was checked is
        // let go once the writer's line empties (see `let_go_if_idle_admitted`).
        let shared = Arc::downgrade(self);
        let session_id = id.clone();
        journal.set_line_emptied_hook(Arc::new(move || {
            if let Some(shared) = shared.upgrade() {
                shared.let_go_if_idle(&session_id);
            }
        }));
        self.journal_observers_reset_on_first_opening(&journal)
            .await?;
        Ok(journal)
    }

    /// Appends an `ObserversReset` to the given journal, once, when this
    /// process has not opened its session before and the journal already
    /// holds events. Those events may show observers attached to a process
    /// that is gone, which wrote no detach for them, and this process starts
    /// the session with none. A session whose journal holds no events had
    /// nothing attached, and gets none.
    ///
    /// The session counts as opened by this process once the reset lands, or
    /// at once when it needs none. So a session this process let go and
    /// opens again gets no reset, since this process journaled its own
    /// detaches. A refusal is returned. The next opening tries again, unless
    /// the refusal was a conflict, which fences the journal (two writers
    /// detected) and closes the session for the rest of the process (see
    /// `Shared::end_ownership`).
    async fn journal_observers_reset_on_first_opening(
        &self,
        journal: &SessionJournal,
    ) -> Result<(), SessionStoreError> {
        let id = journal.session_id();
        let opened_before = self
            .sessions_this_process_opened
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .contains(id);
        if opened_before {
            return Ok(());
        }
        if journal.latest().is_some() {
            journal
                .append(
                    None,
                    SessionEventPayload::Lifecycle(LifecycleEvent::ObserversReset),
                )
                .await?;
        }
        self.sessions_this_process_opened
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(id.clone());
        Ok(())
    }
}

/// Logs a refused try of an owed event that the session's journal store
/// keeps refusing. The writer logs the first such try itself and reports
/// each one here, so every tenth after it is logged.
fn log_stalled_journal(stalled: &SessionJournalStalled) {
    let tries_since_first_stalled = stalled.attempt.saturating_sub(FIRST_STALLED_ATTEMPT);
    if tries_since_first_stalled == 0 || !tries_since_first_stalled.is_multiple_of(10) {
        return;
    }
    let SessionJournalStalled {
        session_id,
        run_id,
        event_id,
        event_type,
        attempt,
        refusal_class,
    } = stalled;
    tracing::warn!(%session_id, ?run_id, %event_id, ?event_type, attempt, ?refusal_class, "the session journal is still stalled on an event the store keeps refusing");
}
