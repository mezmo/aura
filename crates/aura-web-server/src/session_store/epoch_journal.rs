//! SQLite-backed [`JournalStore`] over Epoch's event streams.
//!
//! Every session's journal is one stream in the file's single
//! `aura-journal` category; a stored payload is a serialized
//! [`SessionEvent`] value.
//!
//! `epoch_journal/DESIGN.md` carries the type map and the hole
//! inventory.

// Skeleton entry (typed-holes): the constructor, private helpers and
// category constant are unreachable until the P73 fill units wire
// them; the last fill unit removes this allowance.
#![allow(dead_code)]

use std::sync::Arc;

use async_trait::async_trait;
use aura::SessionId;
use aura::session_store::{JournalEntry, JournalStore, SessionStoreError};
use aura_events::run::{SessionEvent, SessionEventPayload};
use aura_events::{RunId, SequenceNumber, Timestamp};
use bytes::Bytes;
use epoch::decider::Event;
use epoch::streams::sqlite::{SqliteEventStreams, SqliteStreamsError};
use epoch::streams::{
    AppendError, EventBatch, EventStreams, ExpectedVersion, StreamSequence, StreamVersion,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// The Epoch repository category every AURA journal stream is stored under.
const JOURNAL_CATEGORY: &str = "aura-journal";

/// The event type every stored journal record is written with.
const JOURNAL_EVENT_TYPE: &str = "aura.session_event";

/// A stored [`SessionEvent`] as JSON.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(transparent)]
pub struct JournalRecord(Value);

impl JournalRecord {
    #[must_use]
    pub fn new(payload: Value) -> Self {
        Self(payload)
    }

    /// The stored JSON payload.
    #[must_use]
    pub fn payload(&self) -> &Value {
        &self.0
    }
}

impl Event for JournalRecord {
    type EntityId = ();

    fn event_type(&self) -> String {
        JOURNAL_EVENT_TYPE.to_owned()
    }

    fn get_id(&self) {}
}

/// The journal store over one SQLite database file: every session's
/// journal is one stream of [`JournalRecord`]s under
/// [`JOURNAL_CATEGORY`].
pub struct EpochSqliteJournalStore {
    streams: SqliteEventStreams<String, JournalRecord>,
}

impl EpochSqliteJournalStore {
    /// Open the database file at `path` and apply its pending schema
    /// migrations, so a fresh file is ready to serve at once and a
    /// reopened file continues its streams.
    pub async fn connect(path: &str) -> Result<Self, SessionStoreError> {
        let streams = SqliteEventStreams::<String, JournalRecord>::open(path, JOURNAL_CATEGORY)
            .await
            .map_err(|error| SessionStoreError::Connect {
                reason: error.to_string(),
            })?;
        streams
            .migrate()
            .await
            .map_err(|error| SessionStoreError::Connect {
                reason: error.to_string(),
            })?;
        Ok(Self { streams })
    }

    /// Backend health probe: the store's own page read held to a
    /// head-only read, so a healthy backend answers without taking the
    /// database's write lock.
    pub async fn ping(&self) -> Result<(), SessionStoreError> {
        // `SessionId` refuses blank ids, so no journal writes under the
        // empty key, and a zero-limit page observes the head there
        // without reading a row or taking the write lock.
        let one = StreamSequence::new(1).expect("one is a stream position");
        self.streams
            .load_stream_page(&String::new(), one..=one, 0)
            .await
            .map_err(map_load_error)?;
        Ok(())
    }
}

#[async_trait]
impl JournalStore for EpochSqliteJournalStore {
    async fn append(
        &self,
        session: &SessionId,
        expected: Option<SequenceNumber>,
        run_id: Option<RunId>,
        at: Timestamp,
        payload: SessionEventPayload,
    ) -> Result<Arc<SessionEvent>, SessionStoreError> {
        let key = session.to_string();
        if key.chars().count() > 255 {
            return Err(SessionStoreError::Request {
                reason: "the session id exceeds 255 characters".to_owned(),
            });
        }
        if expected.is_some_and(|expected| expected.get() >= i64::MAX as u64) {
            // A zero-limit page selects no rows and still observes the head,
            // so the ceiling is judged from what the store holds rather than
            // from the caller's expectation.
            let one = StreamSequence::new(1).expect("one is a stream position");
            let page = self.streams.load_stream_page(&key, one..=one, 0).await;
            let observed = page.map_err(|error| SessionStoreError::Request {
                reason: error.to_string(),
            })?;
            let actual = match observed.at() {
                StreamVersion::NoStream => None,
                StreamVersion::Exact(position) => Some(
                    SequenceNumber::try_from(position.get()).expect("a stored position is nonzero"),
                ),
            };
            if actual == expected {
                return Err(SessionStoreError::Request {
                    reason: "the journal has reached the storage ceiling".to_owned(),
                });
            }
            return Err(SessionStoreError::Conflict { expected, actual });
        }

        let seq = expected.map_or(SequenceNumber::FIRST, SequenceNumber::next);
        let event = SessionEvent {
            session_id: session.clone(),
            run_id,
            seq,
            at,
            payload,
        };
        let encoded = serde_json::to_value(&event).map_err(|error| SessionStoreError::Request {
            reason: error.to_string(),
        })?;
        let record = JournalRecord::new(encoded);
        let batch = EventBatch::new(vec![record]).expect("one record is nonempty");
        let version = match expected {
            Some(expected) => ExpectedVersion::Exact(
                StreamSequence::new(expected.get()).expect("a sequence number is nonzero"),
            ),
            None => ExpectedVersion::NoStream,
        };
        let position = self
            .streams
            .append(version, &key, &batch)
            .await
            .map_err(map_append_error)?;
        debug_assert_eq!(
            position.get(),
            seq.get(),
            "the store's new position is the sequence stamped into the event"
        );
        Ok(Arc::new(event))
    }

    async fn read(
        &self,
        session: &SessionId,
        from: SequenceNumber,
        to: SequenceNumber,
        limit: usize,
    ) -> Result<Vec<JournalEntry>, SessionStoreError> {
        let key = session.to_string();
        let start = from.get();
        let range = StreamSequence::new(start).expect("a sequence number is nonzero")
            ..=StreamSequence::new(to.get()).expect("a sequence number is nonzero");
        let page = self
            .streams
            .load_stream_page(&key, range, limit)
            .await
            .map_err(map_load_error)?;
        Ok(page
            .records()
            .iter()
            .enumerate()
            .map(|(offset, record)| {
                // The store keeps every position of the stream, so the
                // offset from the page's start is the entry's own.
                let seq = SequenceNumber::try_from(start + offset as u64)
                    .expect("a stored position is nonzero");
                decode_entry(record.event(), seq)
            })
            .collect())
    }

    async fn latest(
        &self,
        session: &SessionId,
    ) -> Result<Option<SequenceNumber>, SessionStoreError> {
        let key = session.to_string();
        let one = StreamSequence::new(1).expect("one is a stream position");
        let page = self
            .streams
            .load_stream_page(&key, one..=one, 0)
            .await
            .map_err(map_load_error)?;
        match page.at() {
            StreamVersion::NoStream => Ok(None),
            StreamVersion::Exact(position) => Ok(Some(
                SequenceNumber::try_from(position.get()).expect("a stored position is nonzero"),
            )),
        }
    }
}

/// Translate one Epoch append failure into the store's error.
fn map_append_error(error: AppendError<SqliteStreamsError>) -> SessionStoreError {
    match error {
        AppendError::Conflict(conflict) => SessionStoreError::Conflict {
            expected: match conflict.expected() {
                ExpectedVersion::NoStream => None,
                ExpectedVersion::Exact(position) => Some(
                    SequenceNumber::try_from(position.get()).expect("a stored position is nonzero"),
                ),
                ExpectedVersion::Any | ExpectedVersion::StreamExists => {
                    unreachable!("the adapter asserts NoStream or Exact only")
                }
            },
            actual: match conflict.actual() {
                StreamVersion::NoStream => None,
                StreamVersion::Exact(position) => Some(
                    SequenceNumber::try_from(position.get()).expect("a stored position is nonzero"),
                ),
            },
        },
        // A lock wait or a backend fault is a retryable request failure; mapping
        // either onto Conflict would fence a healthy journal.
        other => SessionStoreError::Request {
            reason: other.to_string(),
        },
    }
}

/// Translate one page-read failure into the store's error.
///
/// A payload that fails to parse as JSON is a decode error; every
/// other fault is a request error.
fn map_load_error(error: SqliteStreamsError) -> SessionStoreError {
    match error {
        SqliteStreamsError::Serialization(error) => SessionStoreError::Decode {
            reason: error.to_string(),
        },
        other => SessionStoreError::Request {
            reason: other.to_string(),
        },
    }
}

/// Decode one stored record into its journal entry at `seq`: a payload
/// that decodes as a [`SessionEvent`] is that event, and one that does
/// not is the position's undecodable entry carrying the stored JSON.
fn decode_entry(record: &JournalRecord, seq: SequenceNumber) -> JournalEntry {
    match SessionEvent::deserialize(record.payload()) {
        Ok(event) => JournalEntry::Event(Arc::new(event)),
        Err(_) => JournalEntry::Undecodable {
            seq,
            raw: Bytes::from(
                serde_json::to_vec(record.payload()).expect("a stored JSON payload re-serializes"),
            ),
        },
    }
}

#[cfg(test)]
mod tests;
