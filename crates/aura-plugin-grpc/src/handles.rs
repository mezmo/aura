use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak};

use tokio_util::sync::CancellationToken;

use crate::calls::{Call, Held};
use crate::host::inbox::Place;
use crate::limits::MAX_HANDLES;

#[derive(Clone)]
pub(crate) struct ProcessRef {
    pub(crate) generation: u64,
    pub(crate) exited: CancellationToken,
    pub(crate) stopping: CancellationToken,
}

impl ProcessRef {
    pub(crate) fn new(generation: u64) -> Self {
        Self {
            generation,
            exited: CancellationToken::new(),
            stopping: CancellationToken::new(),
        }
    }
}

struct Slot {
    /// The call whose record of the handle goes when the handle does.
    call: Weak<Call>,
    place: Place,
}

/// The largest id every language's protobuf reads exactly.
const MAX_ID: u64 = (1 << 53) - 1;

/// Why the host gave out no handle.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Refused {
    /// The call has ended or the ids have run out.
    Ended,
    /// The entry already holds `MAX_HANDLES` places.
    Full,
}

/// An entry's places in line, whose ids never repeat on this pod while the
/// host runs.
#[derive(Default)]
pub(crate) struct Handles {
    next: AtomicU64,
    places: Mutex<HashMap<u64, Slot>>,
}

impl Handles {
    fn places(&self) -> MutexGuard<'_, HashMap<u64, Slot>> {
        self.places.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// `None` for a handle the host no longer holds.
    pub(crate) fn with<R>(&self, id: u64, f: impl FnOnce(&mut Place) -> R) -> Option<R> {
        self.places().get_mut(&id).map(|slot| f(&mut slot.place))
    }

    #[cfg(test)]
    pub(crate) fn contains(&self, id: u64) -> bool {
        self.places().contains_key(&id)
    }

    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.places().len()
    }

    /// Gives `call` the place until the call ends. The cap counts every
    /// place, so no one long call holds the host's memory without bound.
    pub(crate) fn insert_place(&self, call: &Arc<Call>, place: Place) -> Result<u64, Refused> {
        let id = self.next.fetch_add(1, Ordering::Relaxed) + 1;
        if id > MAX_ID {
            return Err(Refused::Ended);
        }
        {
            let mut places = self.places();
            if places.len() >= MAX_HANDLES {
                return Err(Refused::Full);
            }
            places.insert(
                id,
                Slot {
                    call: Arc::downgrade(call),
                    place,
                },
            );
        }
        if call.hold(Held::Place(id)) {
            return Ok(id);
        }
        drop(self.places().remove(&id));
        Err(Refused::Ended)
    }

    /// Also drops the owning call's record of the place, so a long call keeps
    /// no record of places it no longer holds.
    pub(crate) fn release(&self, id: u64) {
        let call = self
            .places()
            .remove(&id)
            .and_then(|slot| slot.call.upgrade());
        if let Some(call) = call {
            call.forget(Held::Place(id));
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;
    use crate::calls::{CallSpec, Export};
    use crate::entry::tests::entry;

    fn place() -> Place {
        Place::submitting()
    }

    #[tokio::test]
    async fn a_handle_given_inside_a_call_lasts_until_the_call_ends() {
        let entry = entry();
        let call = entry.begin(CallSpec::new(Export::Prepare).within(Duration::from_secs(60)));

        let id = entry.handles.insert_place(call.call(), place()).unwrap();
        assert!(entry.handles.contains(id));

        drop(call);

        assert!(!entry.handles.contains(id));
    }

    #[tokio::test]
    async fn a_handle_given_to_an_ended_call_is_let_go_at_once() {
        let entry = entry();
        let call = entry.begin(CallSpec::new(Export::Prepare));
        let held = Arc::clone(call.call());
        drop(call);

        let id = entry.handles.insert_place(&held, place());

        assert_eq!(id, Err(Refused::Ended));
        assert_eq!(entry.handles.len(), 0);
    }

    #[tokio::test]
    async fn ids_never_repeat_and_a_release_of_a_stale_one_does_nothing() {
        let entry = entry();
        let call = entry.begin(CallSpec::new(Export::Background));
        let owner = Arc::clone(call.call());
        let first = entry.handles.insert_place(&owner, place()).unwrap();
        entry.handles.release(first);
        entry.handles.release(first);

        let second = entry.handles.insert_place(&owner, place()).unwrap();

        assert_ne!(first, second);
        assert!(entry.handles.with(first, |_| ()).is_none());
    }

    #[tokio::test]
    async fn no_id_passes_two_to_the_53rd_less_one() {
        let entry = entry();
        let call = entry.begin(CallSpec::new(Export::Background));
        let owner = Arc::clone(call.call());
        entry.handles.next.store(MAX_ID - 1, Ordering::Relaxed);

        let last = entry.handles.insert_place(&owner, place());
        let past = entry.handles.insert_place(&owner, place());

        assert_eq!(last, Ok(MAX_ID));
        assert_eq!(past, Err(Refused::Ended));
        assert_eq!(entry.handles.len(), 1);
    }

    #[tokio::test]
    async fn an_entry_holds_at_most_max_handles_places() {
        let entry = entry();
        let call = entry.begin(CallSpec::new(Export::Background));
        let owner = Arc::clone(call.call());
        for _ in 0..MAX_HANDLES {
            entry.handles.insert_place(&owner, place()).unwrap();
        }

        let past = entry.handles.insert_place(&owner, place());

        assert_eq!(past, Err(Refused::Full));
        assert_eq!(entry.handles.len(), MAX_HANDLES);
    }

    /// A long call, such as `BackgroundService.Run`, keeps no record of a
    /// place it gave back.
    #[tokio::test]
    async fn a_released_handle_leaves_its_calls_record() {
        let entry = entry();
        let call = entry.begin(CallSpec::new(Export::Background));
        let owner = Arc::clone(call.call());
        for _ in 0..100 {
            let id = entry.handles.insert_place(&owner, place()).unwrap();
            entry.handles.release(id);
        }

        assert_eq!(call.call().held_len(), 0);
    }
}
