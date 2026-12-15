//! The runtime's view of its sessions' journals. It keeps each run's record,
//! and the run's row in the run store, up to date from the run's events.

use std::panic::AssertUnwindSafe;
use std::sync::{Arc, Weak};

use aura_events::run::{LifecycleEvent, SessionEvent, SessionEventPayload};
use futures::FutureExt;

use crate::journal::JournalProjection;
use crate::session_store::RunFacts;

use super::Shared;
use super::task::panic_message;

/// The runtime's view of its sessions' journals: each run's record and its
/// row in the run store.
pub(super) struct RunProjection {
    shared: Weak<Shared>,
}

impl RunProjection {
    /// The view over the given runtime's records and run store. It holds the
    /// runtime weakly, since the runtime holds the journals and each journal
    /// holds this view.
    pub(super) fn new(shared: &Arc<Shared>) -> Self {
        Self {
            shared: Arc::downgrade(shared),
        }
    }
}

#[async_trait::async_trait]
impl JournalProjection for RunProjection {
    /// Applies the given event to the facts of the run it belongs to, and
    /// writes the facts to the run's record and to the run's row in the run
    /// store. The facts it starts from are the ones in the run's record, or,
    /// once the runtime has let the run go, the run's row in the run store:
    ///
    /// - A run with no facts gets them from its `Accepted`, through
    ///   [`RunFacts::from_accepted_event`]. That refuses and logs an
    ///   `Accepted` it cannot build facts from. Any other event of a run
    ///   with no facts changes nothing.
    /// - A run with facts has the event applied through [`RunFacts::apply`].
    ///   Its facts are written only when the event changed them.
    ///
    /// An event with no run id changes nothing. The journal store already
    /// has the event when this runs, and the row is written before the
    /// record shows the facts. So whatever a reader sees of a run, through
    /// the record or the store, comes from an event the journal store keeps.
    /// If the run store refuses the facts or panics while writing them, that
    /// is logged and counted, and the record still gets the facts, since the
    /// event they come from is kept. A run store that cannot read the facts
    /// of a run the runtime has let go, and an `Accepted` no facts are built
    /// from, are logged and counted too.
    async fn apply(&self, event: &SessionEvent) {
        let Some(run_id) = event.run_id else {
            return;
        };
        let Some(shared) = self.shared.upgrade() else {
            return;
        };
        let record = shared.run(&run_id);
        let held_facts = match &record {
            Some(record) => record.facts(),
            None => match shared.run_store.get(&run_id).await {
                Ok(row) => row,
                Err(error) => {
                    crate::metrics::record_projection_failure("run_store_read_refused");
                    tracing::warn!(%run_id, %error, "the run store could not read the run's facts to apply its event");
                    return;
                }
            },
        };
        let facts = match held_facts {
            Some(mut facts) => {
                if !facts.apply(event) {
                    return;
                }
                facts
            }
            None if matches!(
                event.payload,
                SessionEventPayload::Lifecycle(LifecycleEvent::Accepted { .. })
            ) =>
            {
                match RunFacts::from_accepted_event(event) {
                    Ok(facts) => facts,
                    // The store took the `Accepted` all the same.
                    Err(_refusal) => {
                        crate::metrics::record_projection_failure("facts_not_built");
                        if let Some(record) = &record {
                            record.note_accepted_recorded();
                        }
                        return;
                    }
                }
            }
            None => return,
        };
        match AssertUnwindSafe(async { shared.run_store.put(&facts).await })
            .catch_unwind()
            .await
        {
            Ok(Ok(())) => {}
            Ok(Err(error)) => {
                crate::metrics::record_projection_failure("run_store_write_refused");
                tracing::warn!(%run_id, %error, "the run store refused the run's facts");
            }
            Err(panic) => {
                crate::metrics::record_projection_failure("run_store_write_panicked");
                tracing::error!(
                    %run_id,
                    "the run store panicked writing the run's facts: {}",
                    panic_message(&*panic)
                );
            }
        }
        if let Some(record) = &record {
            record.publish_facts(facts);
        }
    }
}
