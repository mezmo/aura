//! The payloads a bus subscription holds for its plugin, within what the
//! entry's subscriptions on this pod hold together.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak};

use crate::limits::{MAX_QUEUED_BUS_PAYLOADS, MAX_WAITING_BUS_BYTES, PAYLOAD_OVERHEAD};

#[derive(Default)]
pub(crate) struct EntryHeld {
    bytes: AtomicUsize,
    backlogs: Mutex<Vec<Weak<Mutex<Held>>>>,
    #[cfg(test)]
    taken: AtomicUsize,
}

pub(crate) struct Backlog {
    held: Arc<Mutex<Held>>,
    entry: Arc<EntryHeld>,
}

struct Held {
    payloads: VecDeque<Vec<u8>>,
    bytes: usize,
    max_bytes: usize,
    behind: u64,
    logged_as: Option<String>,
}

fn size(payload: &[u8]) -> usize {
    payload.len()
}

pub(crate) fn cost(payload: &[u8]) -> usize {
    size(payload) + PAYLOAD_OVERHEAD
}

fn lock_held(held: &Mutex<Held>) -> MutexGuard<'_, Held> {
    held.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Held {
    fn held(&self) -> usize {
        self.bytes + self.payloads.len() * PAYLOAD_OVERHEAD
    }

    fn pop_oldest(&mut self, entry: &EntryHeld) -> bool {
        let Some(oldest) = self.payloads.pop_front() else {
            return false;
        };
        self.bytes -= size(&oldest);
        entry.bytes.fetch_sub(cost(&oldest), Ordering::Relaxed);
        true
    }

    /// Warns as a logged backlog starts losing payloads, and counts the rest
    /// until it is empty again.
    fn lost(&mut self, count: u64) {
        if count == 0 {
            return;
        }
        if self.behind == 0
            && let Some(entry) = &self.logged_as
        {
            tracing::warn!(
                entry = %entry,
                "a grpc plugin's bus subscription fell behind and lets its oldest payloads go"
            );
        }
        self.behind += count;
    }

    fn caught_up(&mut self) {
        let dropped = std::mem::take(&mut self.behind);
        if dropped > 0
            && let Some(entry) = &self.logged_as
        {
            tracing::warn!(
                entry = %entry,
                dropped,
                "a grpc plugin's bus subscription caught up after letting payloads go"
            );
        }
    }
}

impl EntryHeld {
    fn backlogs(&self) -> MutexGuard<'_, Vec<Weak<Mutex<Held>>>> {
        self.backlogs.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub(crate) fn over_cap(&self) -> bool {
        self.bytes.load(Ordering::Relaxed) > MAX_WAITING_BUS_BYTES
    }

    pub(crate) fn counter(&self) -> &AtomicUsize {
        &self.bytes
    }

    /// `shed` with no backlog just pushed to, for a stream waiting for room.
    pub(crate) fn relieve(&self) {
        self.shed(None);
    }

    /// Lets go of the oldest payloads of the backlogs holding more than an even
    /// share, largest first and `pushed` last, until the entry fits its cap.
    /// Takes the list's lock before any backlog's, and one backlog's at a time,
    /// so concurrent pushes never wait on each other in a cycle.
    fn shed(&self, pushed: Option<&Arc<Mutex<Held>>>) {
        let mut backlogs = self.backlogs();
        backlogs.retain(|backlog| backlog.strong_count() > 0);
        let share = MAX_WAITING_BUS_BYTES / backlogs.len().max(1);
        let mut over: Vec<(usize, Arc<Mutex<Held>>)> = backlogs
            .iter()
            .filter_map(Weak::upgrade)
            .filter(|backlog| pushed.is_none_or(|pushed| !Arc::ptr_eq(backlog, pushed)))
            .map(|backlog| {
                let held = lock_held(&backlog).held();
                (held, backlog)
            })
            .filter(|(held, _)| *held > share)
            .collect();
        over.sort_by_key(|(held, _)| std::cmp::Reverse(*held));
        for backlog in over.iter().map(|(_, backlog)| backlog).chain(pushed) {
            let mut held = lock_held(backlog);
            let mut dropped = 0;
            while self.over_cap() && held.held() > share && held.pop_oldest(self) {
                dropped += 1;
            }
            held.lost(dropped);
            if !self.over_cap() {
                break;
            }
        }
    }
}

#[cfg(test)]
impl EntryHeld {
    pub(crate) fn held(&self) -> usize {
        self.bytes.load(Ordering::Relaxed)
    }

    /// How many payloads the entry's subscribers have taken.
    pub(crate) fn taken(&self) -> usize {
        self.taken.load(Ordering::Relaxed)
    }
}

impl Backlog {
    pub(crate) fn within(entry: &Arc<EntryHeld>, max_bytes: usize) -> Self {
        let held = Arc::new(Mutex::new(Held {
            payloads: VecDeque::new(),
            bytes: 0,
            max_bytes,
            behind: 0,
            logged_as: None,
        }));
        entry.backlogs().push(Arc::downgrade(&held));
        Self {
            held,
            entry: Arc::clone(entry),
        }
    }

    pub(crate) fn logged_as(self, entry: impl Into<String>) -> Self {
        self.lock().logged_as = Some(entry.into());
        self
    }

    fn lock(&self) -> MutexGuard<'_, Held> {
        lock_held(&self.held)
    }

    /// A push that takes the entry past `MAX_WAITING_BUS_BYTES` sheds as
    /// [`EntryHeld::shed`] does.
    pub(crate) fn push(&self, payload: Vec<u8>) {
        {
            let mut held = self.lock();
            held.bytes += size(&payload);
            self.entry
                .bytes
                .fetch_add(cost(&payload), Ordering::Relaxed);
            held.payloads.push_back(payload);
            let mut dropped = 0;
            while held.payloads.len() > MAX_QUEUED_BUS_PAYLOADS
                || (held.bytes > held.max_bytes && held.payloads.len() > 1)
            {
                held.pop_oldest(&self.entry);
                dropped += 1;
            }
            held.lost(dropped);
        }
        if self.entry.over_cap() {
            self.entry.shed(Some(&self.held));
        }
    }

    /// At least one payload.
    pub(crate) fn take(&self, max_bytes: usize) -> Vec<Vec<u8>> {
        let mut held = self.lock();
        let mut taken = Vec::new();
        let mut bytes = 0;
        while let Some(next) = held.payloads.front() {
            if !taken.is_empty() && bytes + size(next) > max_bytes {
                break;
            }
            let Some(payload) = held.payloads.pop_front() else {
                break;
            };
            bytes += size(&payload);
            held.bytes -= size(&payload);
            self.entry
                .bytes
                .fetch_sub(cost(&payload), Ordering::Relaxed);
            taken.push(payload);
        }
        if held.payloads.is_empty() {
            held.caught_up();
        }
        #[cfg(test)]
        self.entry.taken.fetch_add(taken.len(), Ordering::Relaxed);
        taken
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.lock().payloads.is_empty()
    }
}

impl Drop for Backlog {
    fn drop(&mut self) {
        let this = Arc::as_ptr(&self.held);
        self.entry
            .backlogs()
            .retain(|backlog| backlog.strong_count() > 0 && backlog.as_ptr() != this);
        let mut held = self.lock();
        self.entry.bytes.fetch_sub(held.held(), Ordering::Relaxed);
        held.payloads.clear();
        held.bytes = 0;
        held.caught_up();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::limits::MAX_QUEUED_BUS_BYTES;

    #[test]
    fn a_full_subscription_lets_its_oldest_payloads_go() {
        let entry = Arc::default();
        let backlog = Backlog::within(&entry, MAX_QUEUED_BUS_BYTES);

        for n in 0..(MAX_QUEUED_BUS_PAYLOADS + 3) {
            backlog.push(n.to_string().into_bytes());
        }

        let kept = backlog.take(usize::MAX);
        assert_eq!(kept.len(), MAX_QUEUED_BUS_PAYLOADS);
        assert_eq!(kept[0], b"3");
    }

    #[test]
    fn a_take_fits_its_byte_cap_but_reads_at_least_one() {
        let entry = Arc::default();
        let backlog = Backlog::within(&entry, MAX_QUEUED_BUS_BYTES);
        for _ in 0..3 {
            backlog.push(vec![0; 10]);
        }

        assert_eq!(backlog.take(5).len(), 1);
        assert_eq!(backlog.take(20).len(), 2);
        assert!(backlog.is_empty());
    }

    #[test]
    fn stalled_subscriptions_shed_so_one_read_promptly_keeps_its_payloads() {
        let entry: Arc<EntryHeld> = Arc::default();
        let stalled: Vec<Backlog> = (0..5)
            .map(|_| Backlog::within(&entry, MAX_QUEUED_BUS_BYTES))
            .collect();
        let prompt = Backlog::within(&entry, MAX_QUEUED_BUS_BYTES);
        let payload = vec![0; 1024 * 1024];

        for _ in 0..15 {
            for backlog in &stalled {
                backlog.push(payload.clone());
            }
        }
        prompt.push(payload.clone());

        assert!(!entry.over_cap());
        assert_eq!(prompt.take(usize::MAX).len(), 1);
        let kept: usize = stalled
            .iter()
            .map(|backlog| backlog.take(usize::MAX).len())
            .sum();
        assert!(kept < 5 * 15, "{kept}");
    }

    #[test]
    fn a_dropped_backlog_hands_back_what_it_held() {
        let entry: Arc<EntryHeld> = Arc::default();
        let backlog = Backlog::within(&entry, MAX_QUEUED_BUS_BYTES);
        backlog.push(vec![0; 100]);

        drop(backlog);

        assert_eq!(entry.bytes.load(Ordering::Relaxed), 0);
        assert!(entry.backlogs().is_empty());
    }
}
