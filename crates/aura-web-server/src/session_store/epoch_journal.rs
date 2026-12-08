//! SQLite-backed [`JournalStore`] over Epoch's event streams.
//!
//! Every session's journal is one stream in the file's single
//! `aura-journal` category. A stored payload is a [`SessionEvent`] in the
//! stored form [`stored_json_from_event`] writes and
//! [`journal_entry_from_stored_json`] reads.

use std::path::Path;
use std::sync::Arc;

use async_trait::async_trait;
use aura::SessionId;
use aura::session_store::{
    JournalEntry, JournalStore, SessionStoreError, StoreFault, journal_entry_from_stored_json,
    stored_json_from_event,
};
use aura_events::run::{SessionEvent, SessionEventPayload};
use aura_events::{RunId, SequenceNumber, SessionEventId, Timestamp};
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

    fn get_id(&self) -> Self::EntityId {}
}

/// The journal store over one SQLite database file.
pub struct EpochSqliteJournalStore {
    streams: SqliteEventStreams<String, JournalRecord>,
}

impl EpochSqliteJournalStore {
    /// Opens the journal over the SQLite database file at the given path
    /// and creates its schema.
    ///
    /// A file that is already there must open for reading and writing.
    /// SQLite opens a file it cannot write read-only without saying so, and
    /// the schema and the start-up ping need no write. The one connection
    /// would then refuse every write for the life of the process, so such a
    /// file fails the connect instead. A path with no file yet goes on to
    /// Epoch, which creates the file, and so does SQLite's `:memory:`.
    pub async fn connect(path: &Path) -> Result<Self, SessionStoreError> {
        if path != Path::new(":memory:") {
            match tokio::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .open(path)
                .await
            {
                Ok(_) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => {
                    return Err(SessionStoreError::Connect {
                        reason: format!(
                            "the journal file {} does not open for reading and writing: {error}",
                            path.display()
                        ),
                    });
                }
            }
        }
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

    /// A healthy backend answers the probe without taking the
    /// database's write lock.
    pub async fn ping(&self) -> Result<(), SessionStoreError> {
        // `SessionId` refuses blank ids, so no journal writes under the
        // empty key.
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
        id: SessionEventId,
        run_id: Option<RunId>,
        at: Timestamp,
        payload: SessionEventPayload,
    ) -> Result<Arc<SessionEvent>, SessionStoreError> {
        let key = session.to_string();
        if expected.is_some_and(|expected| expected.get() >= i64::MAX as u64) {
            // The ceiling is judged from the head the store holds, not
            // from the caller's expectation.
            let one = StreamSequence::new(1).expect("one is a stream position");
            let page = self.streams.load_stream_page(&key, one..=one, 0).await;
            let observed = page.map_err(map_load_error)?;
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
            id,
            seq,
            at,
            payload,
        };
        let encoded =
            stored_json_from_event(&event).map_err(|error| SessionStoreError::Request {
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
        let range = StreamSequence::new(from.get()).expect("a sequence number is nonzero")
            ..=StreamSequence::new(to.get()).expect("a sequence number is nonzero");
        let page = self
            .streams
            .load_stream_page(&key, range, limit)
            .await
            .map_err(map_load_error)?;
        Ok(page
            .entries()
            .iter()
            .map(|entry| {
                let seq = SequenceNumber::try_from(entry.position().get())
                    .expect("a stored position is nonzero");
                journal_entry_from_stored_json(entry.record().event().payload(), seq)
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

/// Translate one Epoch append failure into the store's error. A version
/// conflict is a conflict, which fences the journal (two writers detected).
/// A lock wait that ran out of time is recoverable, and a backend failure is
/// classed by [`map_backend_error`].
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
        timeout @ AppendError::LockTimeout(_) => {
            SessionStoreError::Recoverable(StoreFault::new(timeout))
        }
        AppendError::Backend(backend) => map_backend_error(backend),
    }
}

/// Translate one page-read failure into the store's error. A stored event
/// that does not decode is a decode failure, and any other failure is
/// classed by [`map_backend_error`].
fn map_load_error(error: SqliteStreamsError) -> SessionStoreError {
    match error {
        SqliteStreamsError::Serialization(error) => SessionStoreError::Decode {
            reason: error.to_string(),
        },
        other => map_backend_error(other),
    }
}

/// Translate one backend failure into the store's error: recoverable, with
/// Epoch's error kept, when [`backend_error_can_pass`] says a later try can
/// get through, and a failed request otherwise.
fn map_backend_error(error: SqliteStreamsError) -> SessionStoreError {
    if backend_error_can_pass(&error) {
        SessionStoreError::Recoverable(StoreFault::new(error))
    } else {
        SessionStoreError::Request {
            reason: error.to_string(),
        }
    }
}

/// Whether a later try of the request that met the given backend failure
/// can get through. A lock wait that ran out of time can. A closed
/// connection stays closed, and an event that does not encode never will.
/// A driver failure is classed by [`driver_error_can_pass`].
fn backend_error_can_pass(error: &SqliteStreamsError) -> bool {
    match error {
        SqliteStreamsError::LockTimeout(_) => true,
        SqliteStreamsError::Connection(error) => driver_error_can_pass(error),
        SqliteStreamsError::Handle(_) | SqliteStreamsError::Serialization(_) => false,
    }
}

/// Whether a later try of the request that met the given driver failure can
/// get through. A failure SQLite reports is classed by its code (see
/// [`sqlite_code_can_pass`]), except for two extended codes:
/// `SQLITE_ERROR_RETRY`, the one SQL error SQLite itself says to retry, can
/// pass, and `SQLITE_READONLY_DBMOVED`, a database file moved after the
/// connection opened it, cannot, since that connection never writes again.
/// Any other driver failure is the driver refusing the request itself, such
/// as a value that does not convert, and a later try sends the same request.
fn driver_error_can_pass(error: &rusqlite::Error) -> bool {
    match error {
        rusqlite::Error::SqliteFailure(failure, _) => match failure.extended_code {
            rusqlite::ffi::SQLITE_ERROR_RETRY => true,
            rusqlite::ffi::SQLITE_READONLY_DBMOVED => false,
            _ => sqlite_code_can_pass(failure.code),
        },
        // `rusqlite::Error` is `#[non_exhaustive]`.
        _ => false,
    }
}

/// Whether a later try can get past a failure SQLite reports with the given
/// code. A wrong permission, a read-only file, a full disk, a file that
/// cannot be opened and an I/O fault can each clear without a change to the
/// request, as can a code newer than this build. A corrupt file or one that
/// is not a database, an event too big to store, a constraint violation, a
/// file too large for the filesystem, a plain SQL error, and SQLite's misuse
/// or internal faults cannot.
fn sqlite_code_can_pass(code: rusqlite::ErrorCode) -> bool {
    use rusqlite::ErrorCode;
    match code {
        ErrorCode::PermissionDenied
        | ErrorCode::ReadOnly
        | ErrorCode::DiskFull
        | ErrorCode::CannotOpen
        | ErrorCode::SystemIoFailure
        | ErrorCode::DatabaseBusy
        | ErrorCode::DatabaseLocked
        | ErrorCode::OperationAborted
        | ErrorCode::OutOfMemory
        | ErrorCode::OperationInterrupted
        | ErrorCode::FileLockingProtocolFailed
        | ErrorCode::SchemaChanged => true,
        // The same statement tried again fails the same way.
        ErrorCode::DatabaseCorrupt
        | ErrorCode::NotADatabase
        | ErrorCode::TooBig
        | ErrorCode::ConstraintViolation
        | ErrorCode::ApiMisuse
        | ErrorCode::InternalMalfunction
        | ErrorCode::TypeMismatch
        | ErrorCode::ParameterOutOfRange
        | ErrorCode::AuthorizationForStatementDenied
        | ErrorCode::NotFound
        | ErrorCode::NoLargeFileSupport
        | ErrorCode::Unknown => false,
        // `ErrorCode` is `#[non_exhaustive]`, so this arm covers only codes
        // newer than this build. Such a code may clear, and giving it up
        // would lose the event.
        _ => true,
    }
}

#[cfg(test)]
mod tests;
