//! What the runtime does when a session's journal gives up an event that
//! has happened: the one place a give-up changes what the runtime holds.

use aura_events::run::SessionEventPayload;

use crate::journal::EmittedEvent;
use crate::session_store::SessionStoreError;

use super::{ClosedSessionCause, Shared, recorder};

impl Shared {
    /// Closes the session of the given event for the rest of the process.
    /// The event has happened, and the session's journal gave it up with the
    /// given refusal, so the session's stream will never hold it. The claim
    /// and the runs the stream folds to are then known to be incomplete, and
    /// nothing more is decided from them:
    ///
    /// - The session is kept among the closed sessions, apart from its
    ///   record, so letting the session go does not open it again. Every
    ///   later start and attach on it is refused with the refusal: at
    ///   admission (`admit`), and at its write's turn
    ///   (`Registered::write_attach`, `task::accept`) for one already
    ///   waiting in the session's line. A session already closed keeps the
    ///   cause it was closed with.
    /// - Its subscriptions end with a `JournalItem::StoreUnreadable` once
    ///   they have given the events recorded before the close (see
    ///   `SessionJournal::close`). When the event given up is part of a
    ///   run's ending, they end once that run settles, so a reader following
    ///   the run hears how its ending went from the run's record first (see
    ///   `follow::final_items`).
    ///
    /// The runs already going on the session go on. A restart opens the
    /// session again.
    pub(super) fn close_session(&self, event: &EmittedEvent, refusal: &SessionStoreError) {
        let id = &event.session_id;
        let newly_closed = match self.lock_closed_sessions().entry(id.clone()) {
            std::collections::hash_map::Entry::Vacant(entry) => {
                entry.insert(ClosedSessionCause::EventGivenUp(refusal.clone()));
                true
            }
            std::collections::hash_map::Entry::Occupied(_) => false,
        };
        if newly_closed {
            tracing::error!(session_id = %id, %refusal, "the session journal gave up an event that has happened; the session takes no more starts or attaches in this process");
        }
        let ending_run = event
            .run_id
            .filter(|_| is_part_of_a_runs_ending(&event.payload))
            .and_then(|run| self.run(&run))
            .filter(|record| !record.is_settled());
        match ending_run {
            Some(record) => self.hand_off(recorder::Chore::CloseSubscriptionsOnceSettled(record)),
            None => self.close_subscriptions(id),
        }
    }
}

/// Whether the given payload, of an event the journal emitted for a run, is
/// part of the run's ending: one of its closing readings, the only agent
/// events emitted, or its terminal event.
fn is_part_of_a_runs_ending(payload: &SessionEventPayload) -> bool {
    match payload {
        SessionEventPayload::Agent(_) => true,
        SessionEventPayload::Lifecycle(lifecycle) => lifecycle.ends_run(),
        _ => false,
    }
}
