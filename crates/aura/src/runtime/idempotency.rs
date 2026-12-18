//! The idempotency keys of starts still being admitted.
//!
//! This is admission state, as a session's live run is, and not the record.
//! A key belongs to a run once that run's `Accepted`, which holds the key,
//! is journaled, and the run store's projection of `Accepted` events is
//! what finds the run by its key. A reservation only keeps two starts with
//! one key from both admitting a run while neither `Accepted` has landed.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, PoisonError};

use aura_events::idempotency::IdempotencyKey;
use tokio::sync::watch;

/// The keys reserved by starts that have not yet journaled their run's
/// `Accepted` or been refused.
#[derive(Clone, Default)]
pub(super) struct IdempotencyKeyReservations {
    /// Each reserved key, with a receiver whose sender the reservation
    /// holds.
    keys: Arc<Mutex<HashMap<IdempotencyKey, watch::Receiver<()>>>>,
}

impl IdempotencyKeyReservations {
    /// Reserves the given key, or returns the reservation of the start that
    /// holds it.
    pub(super) fn reserve(
        &self,
        key: &IdempotencyKey,
    ) -> Result<IdempotencyKeyReservation, ReservationOfAnotherStart> {
        let mut keys = self.keys.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(held) = keys.get(key) {
            return Err(ReservationOfAnotherStart(held.clone()));
        }
        let (held, waiters) = watch::channel(());
        keys.insert(key.clone(), waiters);
        Ok(IdempotencyKeyReservation {
            key: key.clone(),
            keys: Arc::clone(&self.keys),
            _held: held,
        })
    }

    #[cfg(test)]
    pub(super) fn is_reserved(&self, key: &IdempotencyKey) -> bool {
        self.keys
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .contains_key(key)
    }
}

/// One start's hold on an idempotency key. Dropping it lets the key go and
/// wakes every start waiting on it.
pub(super) struct IdempotencyKeyReservation {
    key: IdempotencyKey,
    keys: Arc<Mutex<HashMap<IdempotencyKey, watch::Receiver<()>>>>,
    /// Dropped after the key leaves `keys`, which closes the waiters'
    /// receivers.
    _held: watch::Sender<()>,
}

impl IdempotencyKeyReservation {
    pub(super) fn key(&self) -> &IdempotencyKey {
        &self.key
    }
}

impl Drop for IdempotencyKeyReservation {
    fn drop(&mut self) {
        self.keys
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&self.key);
    }
}

/// The reservation another start holds on a key.
pub(super) struct ReservationOfAnotherStart(watch::Receiver<()>);

impl ReservationOfAnotherStart {
    /// Waits until the start that holds the key lets it go.
    pub(super) async fn let_go(mut self) {
        // The sender never sends, so this returns once it is dropped.
        let _ = self.0.changed().await;
    }
}
