//! Following one run on a subscription to its session, for a reader that
//! answers from how the run ends: the session's recorded events, then the
//! run's recorded ending, or, while the record does not have it, what the
//! run's record in memory holds.

use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};

use aura_events::{RunId, SequenceNumber, SessionEventId};
use futures::{Stream, StreamExt};

use crate::journal::{EmittedEvent, JournalItem, RefusedWrite, SessionRefusals};
use crate::session_store::SessionStoreError;

use super::observe::Subscription;
use super::record::RunRecord;

/// What a reader that follows a run gets.
#[derive(Debug, Clone)]
pub enum FollowedRunItem {
    /// An item of the session's stream.
    Journal(JournalItem),
    /// An event of the run's emitted ending.
    Emitted(Arc<EmittedEvent>),
    /// The journal store's refusal that stopped the run.
    StoppedByRefusal(SessionStoreError),
    /// Word that the run's ending was given up.
    EndingGivenUp,
    /// The journal store's refusal, which no later try can pass, of an
    /// event of the run's ending.
    EndingUnavailable(SessionStoreError),
}

/// A run followed on a subscription to its session.
#[must_use = "dropping it detaches the subscription's observer"]
pub struct FollowedRun(Pin<Box<dyn Stream<Item = FollowedRunItem> + Send>>);

impl FollowedRun {
    /// Follows the given run on the given subscription, as
    /// `follow_run_record` does when the given record of the run is there,
    /// with the refused tries of the run's journal from now, and as
    /// `follow_run_without_record` does when it is not.
    pub(super) fn new(
        run: RunId,
        subscription: Subscription,
        record: Option<Arc<RunRecord>>,
    ) -> Self {
        Self(match record {
            Some(record) => {
                let refusals = record.journal_refusals_from_now();
                Box::pin(follow_run_record(run, subscription, record, refusals))
            }
            None => Box::pin(follow_run_without_record(run, subscription)),
        })
    }
}

impl Stream for FollowedRun {
    type Item = FollowedRunItem;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        self.0.as_mut().poll_next(cx)
    }
}

impl std::fmt::Debug for FollowedRun {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FollowedRun").finish_non_exhaustive()
    }
}

/// How far a follower has come towards giving the run's emitted ending.
#[derive(Clone, Copy, PartialEq, Eq)]
enum EmittedEndingFallback {
    /// The follower has not seen the run's emitted ending.
    EndingNotSeen,
    /// The follower has seen the run's emitted ending.
    Listening,
    /// The fallback to the emitted ending is armed.
    Armed,
}

/// What woke a follower of a run.
enum FollowerWake {
    /// The subscription's next item, or its end.
    Item(Option<JournalItem>),
    /// The next refused try.
    Refused(Option<RefusedWrite>),
    /// The run settled.
    Settled,
    /// A value on the run's record changed.
    RecordChanged,
}

/// Gives the subscription's items, in order, and ends after the given run's
/// recorded terminal event, or when the subscription ends. What the run
/// emitted comes from its record, and a refused try only arms the fallback
/// to the emitted ending. Once a refusal has stopped the run, or the
/// journal has given up an event of the run's ending, no entry numbered
/// after the number that refusal holds is given.
///
/// Each time it is about to wait, after every item, and before an item that
/// says the store cannot be read, it reads the run's record for the other
/// ways it ends (see [`final_items`]). Each of those
/// waits until the subscription has passed the numbers the record holds for
/// it, so no recorded event up to them is left out. It waits on the
/// subscription's next item, a change to the refusal that stopped the run
/// or to the refusal of its ending, the run settling, a change to the emitted ending until it has seen one,
/// and the next refused try while it listens for one.
///
/// It listens for refused tries only from when it first sees the run's
/// emitted ending on the record, so a refusal sent before the run decided
/// its ending is dropped. A refused try arms the fallback only if its event
/// is written until the store takes it, and a later try can pass its
/// refusal (see [`arms_fallback`]). A refusal for good arms nothing. While
/// it listens, it also takes the refused tries already sent each time
/// before it waits, so the fallback is armed even while the subscription
/// always has an item ready.
///
/// The record holds the emitted ending before any of its events is
/// written, so each of the run's recorded events is checked against it by
/// id as it arrives.
fn follow_run_record(
    run: RunId,
    mut subscription: Subscription,
    record: Arc<RunRecord>,
    refusals: SessionRefusals,
) -> impl Stream<Item = FollowedRunItem> + Send {
    async_stream::stream! {
        let mut refusals = Some(refusals);
        let mut refusal_changes = record.watch_refusal_that_stopped_run();
        let mut ending_refusal_changes = record.watch_refusal_of_ending();
        let mut ending_changes = record.watch_emitted_ending();
        let mut fallback = EmittedEndingFallback::EndingNotSeen;
        let mut watching_settling = true;
        let mut ending_events_given_as_recorded: Vec<SessionEventId> = Vec::new();
        loop {
            if fallback == EmittedEndingFallback::EndingNotSeen && record.emitted_ending().is_some() {
                if let Some(refusals) = &mut refusals {
                    refusals.restart_from_now();
                }
                fallback = EmittedEndingFallback::Listening;
            }
            if fallback == EmittedEndingFallback::Listening
                && let Some(refusals) = &mut refusals
                && std::iter::from_fn(|| refusals.take_sent()).any(|refused| arms_fallback(&refused))
            {
                fallback = EmittedEndingFallback::Armed;
            }
            if let Some(items) = final_items(
                &record,
                &subscription,
                fallback,
                &ending_events_given_as_recorded,
            ) {
                for item in items {
                    yield item;
                }
                break;
            }

            // The subscription comes first, so no ready item waits behind a
            // change to the record, which is read after every item anyway.
            let wake = tokio::select! {
                biased;
                item = subscription.next() => FollowerWake::Item(item),
                _ = refusal_changes.changed() => FollowerWake::RecordChanged,
                _ = ending_refusal_changes.changed() => FollowerWake::RecordChanged,
                _ = ending_changes.changed(),
                    if fallback == EmittedEndingFallback::EndingNotSeen =>
                {
                    FollowerWake::RecordChanged
                }
                () = record.settled(), if watching_settling => FollowerWake::Settled,
                refused = next_refused_try(&mut refusals),
                    if fallback == EmittedEndingFallback::Listening =>
                {
                    FollowerWake::Refused(refused)
                }
            };
            match wake {
                FollowerWake::Item(None) => break,
                FollowerWake::Item(Some(item)) => {
                    // The select prefers an item to the record's wake, and a
                    // closed session's subscription gives this word as the
                    // run settles, so the record is read again first.
                    if matches!(item, JournalItem::StoreUnreadable { .. })
                        && let Some(items) = final_items(
                            &record,
                            &subscription,
                            fallback,
                            &ending_events_given_as_recorded,
                        )
                    {
                        for item in items {
                            yield item;
                        }
                        break;
                    }
                    // A refusal set while the follower waited comes before
                    // any entry past its number, so it answers whichever
                    // wake came first.
                    if record.refusal_that_stopped_run().is_some_and(|refusal_that_stopped_run| {
                        is_entry_past_number(&item, refusal_that_stopped_run.newest_recorded_number)
                    }) || record.refusal_of_ending().is_some_and(|refusal_of_ending| {
                        is_entry_past_number(&item, refusal_of_ending.newest_recorded_number)
                    }) {
                        continue;
                    }
                    if let JournalItem::Recorded(event) = &item
                        && event.run_id == Some(run)
                        && record.emitted_ending().is_some_and(|ending| {
                            ending.events.iter().any(|emitted| emitted.id == event.id)
                        })
                    {
                        ending_events_given_as_recorded.push(event.id);
                    }
                    let ends_run = is_recorded_ending(&item, run);
                    yield FollowedRunItem::Journal(item);
                    if ends_run {
                        break;
                    }
                }
                FollowerWake::Refused(Some(refused)) => {
                    if arms_fallback(&refused) {
                        fallback = EmittedEndingFallback::Armed;
                    }
                }
                FollowerWake::Refused(None) => refusals = None,
                FollowerWake::Settled => watching_settling = false,
                FollowerWake::RecordChanged => {}
            }
        }
    }
}

/// The items that end a follower of the given run now, in order, or `None`
/// while it goes on. The record is read in this order, and the first that
/// applies decides:
///
/// 1. A refusal stopped the run: `StoppedByRefusal` once the subscription
///    has passed the refusal's number, and `None` until then, whatever the
///    rest of the record says.
/// 2. The journal store refused an event of the run's ending in a way no
///    later try can pass, and the journal is not fenced (two writers
///    detected): `EndingUnavailable` once the subscription has passed the
///    newest number the journal had given at that refusal, and `None` until
///    then. The run need not have settled.
/// 3. The run settled with no ending in its facts: `EndingGivenUp` once the
///    subscription has passed both the emitted ending's number and the run's
///    newest recorded event in its facts, and `None` until then. Nothing more
///    is written for a settled run, so that event is the last of the run the
///    follower gives, and a closing reading recorded before the terminal
///    event was given up comes before `EndingGivenUp`. A record with no
///    emitted ending, or no facts, has no number of that kind to pass. A run
///    that settled with its ending in its facts goes on, since the ending
///    comes on the subscription.
/// 4. The fallback is armed and the subscription has passed the emitted
///    ending's number: as `Emitted`, each event of the emitted ending that
///    is not among the given events already given as recorded.
fn final_items(
    record: &RunRecord,
    subscription: &Subscription,
    fallback: EmittedEndingFallback,
    ending_events_given_as_recorded: &[SessionEventId],
) -> Option<Vec<FollowedRunItem>> {
    if let Some(refusal_that_stopped_run) = record.refusal_that_stopped_run() {
        return subscription
            .has_passed(refusal_that_stopped_run.newest_recorded_number)
            .then(|| {
                vec![FollowedRunItem::StoppedByRefusal(
                    refusal_that_stopped_run.refusal.clone(),
                )]
            });
    }
    if let Some(refusal_of_ending) = record.refusal_of_ending() {
        return subscription
            .has_passed(refusal_of_ending.newest_recorded_number)
            .then(|| {
                vec![FollowedRunItem::EndingUnavailable(
                    refusal_of_ending.refusal.clone(),
                )]
            });
    }
    if record.is_settled() {
        let facts = record.facts();
        if !facts
            .as_ref()
            .is_some_and(|facts| facts.run().status.is_terminal())
        {
            let caught_up = record
                .emitted_ending()
                .is_none_or(|ending| subscription.has_passed(ending.newest_recorded_number))
                && facts.as_ref().is_none_or(|facts| {
                    subscription.has_passed(Some(facts.run().latest_event.seq))
                });
            return caught_up.then(|| vec![FollowedRunItem::EndingGivenUp]);
        }
    }
    if fallback != EmittedEndingFallback::Armed {
        return None;
    }
    let ending = record
        .emitted_ending()
        .filter(|ending| subscription.has_passed(ending.newest_recorded_number))?;
    Some(
        ending
            .events
            .iter()
            .filter(|emitted| !ending_events_given_as_recorded.contains(&emitted.id))
            .map(|emitted| FollowedRunItem::Emitted(Arc::clone(emitted)))
            .collect(),
    )
}

/// Gives the subscription's items, in order, and ends after the given run's
/// recorded terminal event, or when the subscription ends.
fn follow_run_without_record(
    run: RunId,
    mut subscription: Subscription,
) -> impl Stream<Item = FollowedRunItem> + Send {
    async_stream::stream! {
        while let Some(item) = subscription.next().await {
            let ends_run = is_recorded_ending(&item, run);
            yield FollowedRunItem::Journal(item);
            if ends_run {
                break;
            }
        }
    }
}

/// Whether the given refused try arms the fallback to the emitted ending:
/// its event is written until the store takes it, and a later try can pass
/// its refusal.
fn arms_fallback(refused: &RefusedWrite) -> bool {
    refused.kind.is_written_until_recorded() && refused.error.can_land_later()
}

/// The next refused try among the given refusals, or `None` once the
/// journal they follow is gone. Never resolves when there are none to
/// follow.
async fn next_refused_try(refusals: &mut Option<SessionRefusals>) -> Option<RefusedWrite> {
    match refusals {
        Some(refusals) => refusals.next().await,
        None => std::future::pending().await,
    }
}

/// Whether the given item is an entry of the store, an event or one this
/// binary cannot decode, numbered past the given number. Every entry is
/// past no number.
fn is_entry_past_number(item: &JournalItem, number: Option<SequenceNumber>) -> bool {
    let entry_number = match item {
        JournalItem::Recorded(event) => event.seq,
        JournalItem::Unknown { seq, .. } => *seq,
        JournalItem::Gap { .. } | JournalItem::StoreUnreadable { .. } => return false,
    };
    number.is_none_or(|number| entry_number > number)
}

/// Whether the given item is the given run's recorded terminal event.
fn is_recorded_ending(item: &JournalItem, run: RunId) -> bool {
    matches!(item, JournalItem::Recorded(event) if event.run_id == Some(run) && event.ends_run())
}
