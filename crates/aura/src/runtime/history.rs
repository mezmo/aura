//! What a queued run starts with, read from its session's journal: the
//! prompt, history, instructions, MCP servers and client tools its
//! `Accepted` holds, and the turns of the runs that ended while it waited.
//! The history a run whose history comes from its session starts with,
//! folded from the session's journal. And how a run's prompt and history,
//! with who wrote each message, are journaled and sent to the model.

use std::collections::HashMap;
use std::sync::Arc;

use aura_events::client_tools::ClientTool;
use aura_events::instructions::RunInstructions;
use aura_events::mcp_servers::McpServerOfRun;
use aura_events::message_author::MessageAuthor;
use aura_events::run::{
    HistoryMessage, HistorySource, LifecycleEvent, SessionEvent, SessionEventPayload,
    SessionEventRef,
};
use aura_events::run_turns::{RunTurn, ended_run_turns};
use aura_events::{RunId, SequenceNumber, SessionId};
use rig::completion::Message;
use rig::completion::message::UserContent;

use crate::session_store::{JournalEntry, JournalStore, SessionStoreError};

use super::start::{EarlierMessage, RunHistory};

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
    pub(crate) history: RunHistory,
    pub(crate) instructions: Option<RunInstructions>,
    pub(crate) mcp_servers: Vec<McpServerOfRun>,
    pub(crate) client_tools: Vec<ClientTool>,
}

/// Why a run's input could not be read from its session's journal.
#[derive(Debug, thiserror::Error)]
pub(crate) enum RunInputError {
    #[error("the session journal could not be read: {0}")]
    StoreUnreadable(#[from] SessionStoreError),
    #[error("the run's Accepted event is no longer in the session journal")]
    AcceptedNotInJournal,
    #[error("a message of the run's history cannot be read: {0}")]
    UnreadableMessage(serde_json::Error),
    #[error("a message of the run's history names an author but is not a user's text")]
    AuthorOffUserText,
}

/// The given queued run's prompt, its author, the run's instructions, MCP
/// servers and client tools, as its `Accepted` holds them, and the history it
/// starts with.
///
/// A run whose history its start supplied starts with the history its
/// `Accepted` holds, with each message's author, then, for each run that
/// ended after the run was queued, that run's turn (see [`push_turn`]), in
/// the order those runs ended. A run whose history comes from the session
/// starts with the history [`history_from_session_events`] folds when the
/// run is prepared, which holds those turns too.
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
) -> Result<QueuedRunInput, RunInputError> {
    let events = session_events_from(journal_store, session, place.holder_accepted_seq).await?;
    let (
        prompt,
        prompt_author,
        journaled_history,
        history_source,
        instructions,
        mcp_servers,
        client_tools,
    ) = events
        .iter()
        .find(|event| event.seq == place.accepted.seq && event.id == place.accepted.id)
        .and_then(|event| match &event.payload {
            SessionEventPayload::Lifecycle(LifecycleEvent::Accepted {
                prompt,
                prompt_author,
                history,
                history_source,
                instructions,
                mcp_servers,
                client_tools,
                ..
            }) => Some((
                prompt.clone(),
                prompt_author.clone(),
                history.clone(),
                *history_source,
                instructions.clone(),
                mcp_servers.clone(),
                client_tools.clone(),
            )),
            _ => None,
        })
        .ok_or(RunInputError::AcceptedNotInJournal)?;
    let history = match history_source {
        HistorySource::Session => RunHistory::FromSession,
        HistorySource::Supplied => {
            let mut history = journaled_history
                .into_iter()
                .map(message_from_history)
                .collect::<Result<Vec<_>, _>>()?;
            let turns = ended_run_turns(events.iter().map(AsRef::as_ref))
                .into_iter()
                .filter(|turn| turn.run_id != run_id && turn.ended_at > place.queued_seq);
            for turn in turns {
                push_turn(&mut history, turn);
            }
            RunHistory::Supplied(history)
        }
    };
    Ok(QueuedRunInput {
        prompt,
        prompt_author,
        history,
        instructions,
        mcp_servers,
        client_tools,
    })
}

/// The history the given run, whose history comes from its session, starts
/// with: the session's journal store read from its first event and folded by
/// [`history_from_session_events`].
pub(crate) async fn history_from_session_journal(
    journal_store: &Arc<dyn JournalStore>,
    session: &SessionId,
    run_id: RunId,
) -> Result<Vec<EarlierMessage>, RunInputError> {
    let events = session_events_from(journal_store, session, SequenceNumber::FIRST).await?;
    history_from_session_events(events.iter().map(AsRef::as_ref), run_id)
}

/// Whether the given event is a run's `Started` or its ending: where a fold
/// for that run stops, so a journal that lost the run's `Started` still
/// leaves out the runs after it.
fn is_start_or_ending(event: &SessionEvent) -> bool {
    match &event.payload {
        SessionEventPayload::Lifecycle(lifecycle) => {
            matches!(lifecycle, LifecycleEvent::Started { .. }) || lifecycle.ending().is_some()
        }
        _ => false,
    }
}

/// The history the given run starts with when its history comes from its
/// session, folded from the given events of the session's stream: those
/// before the run's `Started`, or all of them when they hold none.
///
/// The fold starts from an empty conversation and takes each run that
/// started and ended among those events, in the order they ended (see
/// [`ended_run_turns`]):
///
/// - A run whose history its start supplied replaces the conversation with
///   the history that run started with: the history its `Accepted` holds,
///   then, when it was queued, the turns of the runs that ended while it
///   waited.
/// - A run whose history came from its session, and a run whose `Accepted`
///   is not among the events, keep the conversation.
///
/// Then the run's own turn is added (see [`push_turn`]).
pub(crate) fn history_from_session_events<'a>(
    events: impl IntoIterator<Item = &'a SessionEvent>,
    run_id: RunId,
) -> Result<Vec<EarlierMessage>, RunInputError> {
    let events: Vec<&SessionEvent> = events
        .into_iter()
        .take_while(|event| !(event.run_id == Some(run_id) && is_start_or_ending(event)))
        .collect();
    let starts = run_starts(&events);
    let turns = ended_run_turns(events.iter().copied());
    let mut conversation = Vec::new();
    for (index, turn) in turns.iter().enumerate() {
        if let Some(start) = starts.get(&turn.run_id)
            && start.history_source == HistorySource::Supplied
        {
            conversation = start
                .history
                .iter()
                .cloned()
                .map(message_from_history)
                .collect::<Result<_, _>>()?;
            if let (Some(queued_at), Some(started_at)) = (start.queued_at, start.started_at) {
                let ended_while_queued = turns[..index].iter().filter(|earlier| {
                    earlier.ended_at > queued_at && earlier.ended_at < started_at
                });
                for earlier in ended_while_queued {
                    push_turn(&mut conversation, earlier.clone());
                }
            }
        }
        push_turn(&mut conversation, turn.clone());
    }
    Ok(conversation)
}

/// What a run's start gave its history, as the session's stream holds it.
struct RunStart<'a> {
    history_source: HistorySource,
    /// The history its `Accepted` holds.
    history: &'a [HistoryMessage],
    /// The number of its `Queued`.
    queued_at: Option<SequenceNumber>,
    /// The number of its `Started`.
    started_at: Option<SequenceNumber>,
}

/// The start of each run whose `Accepted` is among the given events, by run.
fn run_starts<'a>(events: &[&'a SessionEvent]) -> HashMap<RunId, RunStart<'a>> {
    let mut starts = HashMap::new();
    for event in events {
        let (Some(run_id), SessionEventPayload::Lifecycle(lifecycle)) =
            (event.run_id, &event.payload)
        else {
            continue;
        };
        match lifecycle {
            LifecycleEvent::Accepted {
                history,
                history_source,
                ..
            } => {
                starts.insert(
                    run_id,
                    RunStart {
                        history_source: *history_source,
                        history,
                        queued_at: None,
                        started_at: None,
                    },
                );
            }
            LifecycleEvent::Queued => {
                if let Some(start) = starts.get_mut(&run_id) {
                    start.queued_at = Some(event.seq);
                }
            }
            LifecycleEvent::Started { .. } => {
                if let Some(start) = starts.get_mut(&run_id) {
                    start.started_at = Some(event.seq);
                }
            }
            _ => {}
        }
    }
    starts
}

/// Adds the given ended run's turn to the given history: its prompt, by the
/// author its `Accepted` names, as the user's message, and its answer as the
/// assistant's (see [`ended_run_turns`] for how a run that did not finish is
/// answered).
fn push_turn(history: &mut Vec<EarlierMessage>, turn: RunTurn) {
    history.push(match turn.prompt_author {
        Some(author) => EarlierMessage::Authored {
            author,
            text: turn.prompt,
        },
        None => EarlierMessage::Plain(Message::user(turn.prompt)),
    });
    history.push(EarlierMessage::Plain(Message::assistant(turn.answer)));
}

/// The events of the given session's stream from the given number on, as
/// the journal store holds them, leaving out entries it cannot decode.
async fn session_events_from(
    journal_store: &Arc<dyn JournalStore>,
    session: &SessionId,
    from: SequenceNumber,
) -> Result<Vec<Arc<SessionEvent>>, SessionStoreError> {
    let to = SequenceNumber::try_from(u64::MAX).expect("u64::MAX is not zero");
    Ok(journal_store
        .read(session, from, to, usize::MAX)
        .await?
        .into_iter()
        .filter_map(|entry| match entry {
            JournalEntry::Event(event) => Some(event),
            JournalEntry::Undecodable { .. } => None,
        })
        .collect())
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
fn message_from_history(message: HistoryMessage) -> Result<EarlierMessage, RunInputError> {
    let read: Message = serde_json::from_value(message.as_json().clone())
        .map_err(RunInputError::UnreadableMessage)?;
    let Some(author) = message.author() else {
        return Ok(EarlierMessage::Plain(read));
    };
    let Message::User { content } = read else {
        return Err(RunInputError::AuthorOffUserText);
    };
    match (content.len(), content.first()) {
        (1, UserContent::Text(text)) => Ok(EarlierMessage::Authored {
            author: author.clone(),
            text: text.text,
        }),
        _ => Err(RunInputError::AuthorOffUserText),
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
