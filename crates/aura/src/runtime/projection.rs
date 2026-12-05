//! The runtime's view of its sessions' journals: each run's record and its
//! row in the run store, kept from the run's events.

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
    /// runtime weakly, since the runtime holds the journals that hold it.
    pub(super) fn new(shared: &Arc<Shared>) -> Self {
        Self {
            shared: Arc::downgrade(shared),
        }
    }
}

#[async_trait::async_trait]
impl JournalProjection for RunProjection {
    /// Applies the given event to the facts of the run it names, and writes
    /// them to the run's record and its row in the run store. The facts are
    /// the ones the run's record holds, or, once the runtime has let the run
    /// go, its row in the run store:
    ///
    /// - A run with no facts gets them from its `Accepted`, by
    ///   [`RunFacts::from_accepted_event`], which refuses and logs one that
    ///   cannot start them. Any other event of such a run changes nothing.
    /// - A run with facts takes the event through [`RunFacts::apply`], and
    ///   its facts are written only when the event changed them.
    ///
    /// An event that names no run changes nothing. The journal store already
    /// holds the event, and the row is written before the record shows the
    /// facts, so whatever a reader sees of a run, through the record or the
    /// store, comes from an event the journal store keeps. A store that
    /// refuses the facts, or panics writing them, is logged, and the record
    /// still gets them, since the event they come from is kept.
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
                    Err(_refusal) => return,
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
                tracing::warn!(%run_id, %error, "the run store refused the run's facts");
            }
            Err(panic) => {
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
