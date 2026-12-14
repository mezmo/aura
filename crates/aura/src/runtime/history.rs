//! What a queued run starts with, read from its session's journal: the
//! prompt, history and instructions its `Accepted` holds, and the turns of
//! the runs that ended while it waited.

use std::sync::Arc;

use aura_events::instructions::RunInstructions;
use aura_events::run::{
    HistoryMessage, LifecycleEvent, SessionEvent, SessionEventPayload, SessionEventRef,
};
use aura_events::run_turns::ended_run_turns;
use aura_events::{RunId, SequenceNumber, SessionId};
use rig::completion::Message;

use crate::session_store::{JournalEntry, JournalStore, SessionStoreError};

/// Where a queued run's input is on its session's stream.
#[derive(Clone, Copy, Debug)]
pub(crate) struct QueuedInputPlace {
    /// The run's `Accepted`.
    pub(crate) accepted: SessionEventRef,
    /// The number of the run's `Queued`.
    pub(crate) queued_seq: SequenceNumber,
    /// The number of the `Accepted` of the run that held the session when
    /// this run was queued.
    pub(crate) holder_accepted_seq: SequenceNumber,
}

/// What a queued run starts with.
#[derive(Debug)]
pub(crate) struct QueuedRunInput {
    pub(crate) prompt: String,
    pub(crate) history: Vec<Message>,
    pub(crate) instructions: Option<RunInstructions>,
}

/// Why a queued run's input could not be read.
#[derive(Debug, thiserror::Error)]
pub(crate) enum QueuedInputError {
    #[error("the session journal could not be read: {0}")]
    StoreUnreadable(#[from] SessionStoreError),
    #[error("the run's Accepted event is no longer in the session journal")]
    AcceptedNotInJournal,
    #[error("a message of the run's history cannot be read: {0}")]
    UnreadableMessage(serde_json::Error),
}

/// The given queued run's prompt and instructions, as its `Accepted` holds
/// them, and the history it starts with: the history its `Accepted` holds,
/// then, for each run that ended after the
/// run was queued, that run's prompt as the user's message and its answer as
/// the assistant's, in the order those runs ended (see [`ended_run_turns`]
/// for how a run that did not finish is answered).
///
/// The journal store is read from the `Accepted` of the run that held the
/// session when this run was queued. Every run that can end while this one
/// waits was accepted at or after it, so each one's `Started` is in the
/// range.
pub(crate) async fn queued_run_input(
    journal_store: &Arc<dyn JournalStore>,
    session: &SessionId,
    run_id: RunId,
    place: QueuedInputPlace,
) -> Result<QueuedRunInput, QueuedInputError> {
    let to = SequenceNumber::try_from(u64::MAX).expect("u64::MAX is not zero");
    let events: Vec<Arc<SessionEvent>> = journal_store
        .read(session, place.holder_accepted_seq, to, usize::MAX)
        .await?
        .into_iter()
        .filter_map(|entry| match entry {
            JournalEntry::Event(event) => Some(event),
            JournalEntry::Undecodable { .. } => None,
        })
        .collect();
    let (prompt, journaled_history, instructions) = events
        .iter()
        .find(|event| event.seq == place.accepted.seq && event.id == place.accepted.id)
        .and_then(|event| match &event.payload {
            SessionEventPayload::Lifecycle(LifecycleEvent::Accepted {
                prompt,
                history,
                instructions,
                ..
            }) => Some((prompt.clone(), history.clone(), instructions.clone())),
            _ => None,
        })
        .ok_or(QueuedInputError::AcceptedNotInJournal)?;
    let mut history = journaled_history
        .into_iter()
        .map(message_from_history)
        .collect::<Result<Vec<_>, _>>()?;
    let turns = ended_run_turns(events.iter().map(AsRef::as_ref))
        .into_iter()
        .filter(|turn| turn.run_id != run_id && turn.ended_at > place.queued_seq);
    for turn in turns {
        history.push(Message::user(turn.prompt));
        history.push(Message::assistant(turn.answer));
    }
    Ok(QueuedRunInput {
        prompt,
        history,
        instructions,
    })
}

/// The given message of a start's history, as its `Accepted` keeps it.
pub(crate) fn history_from_message(message: &Message) -> Result<HistoryMessage, serde_json::Error> {
    serde_json::to_value(message).map(HistoryMessage::from_json)
}

/// The given message of a run's journaled history, as the model reads it.
fn message_from_history(message: HistoryMessage) -> Result<Message, QueuedInputError> {
    serde_json::from_value(message.as_json().clone()).map_err(QueuedInputError::UnreadableMessage)
}
