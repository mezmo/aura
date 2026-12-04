//! Batches a host stream handed its plugin that the transport may still hold:
//! the one in the channel slot and the one before it, which hyper may buffer.
//! Both count against their store's cap, so a stalled reader cannot exceed it.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

/// A stalled stream never waits here, since its channel slot stays full, so
/// only streams whose plugin reads let go of their batches after this.
const RELIEVE: Duration = Duration::from_secs(1);

pub(crate) struct InFlight<'a> {
    counter: &'a AtomicUsize,
    sent: VecDeque<usize>,
}

impl<'a> InFlight<'a> {
    pub(crate) fn new(counter: &'a AtomicUsize) -> Self {
        Self {
            counter,
            sent: VecDeque::new(),
        }
    }

    /// A free slot means the batch before the last has left the transport.
    pub(crate) fn advanced(&mut self) {
        while self.sent.len() > 1 {
            self.release_oldest();
        }
    }

    pub(crate) fn sent(&mut self, bytes: usize) {
        if bytes == 0 {
            return;
        }
        self.counter.fetch_add(bytes, Ordering::Relaxed);
        self.sent.push_back(bytes);
    }

    fn release_oldest(&mut self) {
        if let Some(bytes) = self.sent.pop_front() {
            self.counter.fetch_sub(bytes, Ordering::Relaxed);
        }
    }

    /// Lets go of this stream's own batches while it waits, so streams whose
    /// plugin reads cannot deadlock on each other. `shed` frees what the store
    /// keeps, which it otherwise sheds only as data arrives, so only batches
    /// stalled streams hold can keep a stream waiting.
    pub(crate) async fn room(&mut self, over: impl Fn() -> bool, shed: impl Fn()) {
        loop {
            if over() {
                shed();
            }
            if !over() {
                return;
            }
            tokio::time::sleep(RELIEVE).await;
            self.release_oldest();
        }
    }
}

impl Drop for InFlight<'_> {
    fn drop(&mut self) {
        while !self.sent.is_empty() {
            self.release_oldest();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_stream_counts_its_last_two_batches_until_it_ends() {
        let counter = AtomicUsize::new(0);
        let mut in_flight = InFlight::new(&counter);

        in_flight.sent(10);
        in_flight.advanced();
        in_flight.sent(20);
        assert_eq!(counter.load(Ordering::Relaxed), 30);
        in_flight.advanced();
        assert_eq!(counter.load(Ordering::Relaxed), 20);
        in_flight.sent(5);
        assert_eq!(counter.load(Ordering::Relaxed), 25);

        drop(in_flight);
        assert_eq!(counter.load(Ordering::Relaxed), 0);
    }

    #[tokio::test(start_paused = true)]
    async fn a_stream_with_nothing_in_flight_gets_room_once_the_store_sheds() {
        let counter = AtomicUsize::new(100);
        let mut in_flight = InFlight::new(&counter);

        let room = in_flight.room(
            || counter.load(Ordering::Relaxed) > 50,
            || counter.store(40, Ordering::Relaxed),
        );

        tokio::time::timeout(Duration::from_secs(5), room)
            .await
            .expect("the store sheds, so the stream gets room");
    }

    #[tokio::test(start_paused = true)]
    async fn a_stream_waiting_for_room_lets_go_of_its_own_batches() {
        let counter = AtomicUsize::new(0);
        let mut in_flight = InFlight::new(&counter);
        in_flight.sent(10);
        in_flight.sent(20);

        in_flight
            .room(|| counter.load(Ordering::Relaxed) > 15, || {})
            .await;

        assert_eq!(counter.load(Ordering::Relaxed), 0);
    }
}
