//! What a queued run starts with, read from its session's journal: the
//! prompt, history, instructions and MCP servers its `Accepted` holds, and
//! the turns of the runs that ended while it waited. And how a run's prompt
//! and history, with who wrote each message, are journaled and sent to the
//! model.

use std::sync::Arc;

use aura_events::instructions::RunInstructions;
use aura_events::mcp_servers::McpServerOfRun;
use aura_events::message_author::MessageAuthor;
use aura_events::run::{
    HistoryMessage, LifecycleEvent, SessionEvent, SessionEventPayload, SessionEventRef,
};
use aura_events::run_turns::ended_run_turns;
use aura_events::{RunId, SequenceNumber, SessionId};
use rig::completion::Message;
use rig::completion::message::UserContent;

use crate::session_store::{JournalEntry, JournalStore, SessionStoreError};

use super::start::EarlierMessage;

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
    pub(crate) prompt_author: Option<MessageAuthor>,
    pub(crate) history: Vec<EarlierMessage>,
    pub(crate) instructions: Option<RunInstructions>,
    pub(crate) mcp_servers: Vec<McpServerOfRun>,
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
    #[error("a message of the run's history names an author but is not a user's text")]
    AuthorOffUserText,
}

/// The given queued run's prompt, its author, the run's instructions and
/// MCP servers, as its `Accepted` holds them, and the history it starts
/// with: the history its `Accepted` holds, with each message's author, then,
/// for each run that ended after the run was queued, that run's prompt, by
/// the author its `Accepted` names, as the user's message and its answer as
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
    let (prompt, prompt_author, journaled_history, instructions, mcp_servers) = events
        .iter()
        .find(|event| event.seq == place.accepted.seq && event.id == place.accepted.id)
        .and_then(|event| match &event.payload {
            SessionEventPayload::Lifecycle(LifecycleEvent::Accepted {
                prompt,
                prompt_author,
                history,
                instructions,
                mcp_servers,
                ..
            }) => Some((
                prompt.clone(),
                prompt_author.clone(),
                history.clone(),
                instructions.clone(),
                mcp_servers.clone(),
            )),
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
        history.push(match turn.prompt_author {
            Some(author) => EarlierMessage::Authored {
                author,
                text: turn.prompt,
            },
            None => EarlierMessage::Plain(Message::user(turn.prompt)),
        });
        history.push(EarlierMessage::Plain(Message::assistant(turn.answer)));
    }
    Ok(QueuedRunInput {
        prompt,
        prompt_author,
        history,
        instructions,
        mcp_servers,
    })
}

/// The given message of a start's history, as its `Accepted` keeps it: the
/// message's JSON, and an authored user's text as a user message with its
/// author kept beside it.
pub(crate) fn history_from_message(
    message: &EarlierMessage,
) -> Result<HistoryMessage, serde_json::Error> {
    match message {
        EarlierMessage::Plain(message) => {
            serde_json::to_value(message).map(HistoryMessage::from_json)
        }
        EarlierMessage::Authored { author, text } => {
            match serde_json::to_value(Message::user(text.as_str()))? {
                serde_json::Value::Object(keys) => {
                    Ok(HistoryMessage::by_author(keys, author.clone()))
                }
                other => Err(serde::ser::Error::custom(format!(
                    "a user message is JSON {other}, not an object"
                ))),
            }
        }
    }
}

/// The given message of a run's journaled history, with its author. A
/// message with an author is read back as the user's text it was journaled
/// from.
fn message_from_history(message: HistoryMessage) -> Result<EarlierMessage, QueuedInputError> {
    let read: Message = serde_json::from_value(message.as_json().clone())
        .map_err(QueuedInputError::UnreadableMessage)?;
    let Some(author) = message.author() else {
        return Ok(EarlierMessage::Plain(read));
    };
    let Message::User { content } = read else {
        return Err(QueuedInputError::AuthorOffUserText);
    };
    match (content.len(), content.first()) {
        (1, UserContent::Text(text)) => Ok(EarlierMessage::Authored {
            author: author.clone(),
            text: text.text,
        }),
        _ => Err(QueuedInputError::AuthorOffUserText),
    }
}

/// The given text as the model reads a message by the given author: the
/// author at its start, as `<author>: <text>`, the way a transcript reads.
/// This is the one place an author reaches the model, since the model's
/// messages have no field for it. Text with no author is sent as it is.
pub(crate) fn text_for_model(author: Option<&MessageAuthor>, text: String) -> String {
    match author {
        Some(author) => format!("{author}: {text}"),
        None => text,
    }
}

/// The given message of a run's history as the model reads it: an authored
/// user's text as a user message, its text given its author as
/// [`text_for_model`] does.
pub(crate) fn message_for_model(message: EarlierMessage) -> Message {
    match message {
        EarlierMessage::Plain(message) => message,
        EarlierMessage::Authored { author, text } => {
            Message::user(text_for_model(Some(&author), text))
        }
    }
}
