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
use epoch::decider::Event;
use epoch::streams::AppendError;
use epoch::streams::sqlite::{SqliteEventStreams, SqliteStreamsError};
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
    #[expect(unused_variables, reason = "todo!() body; filled by P73 (F1)")]
    pub async fn connect(path: &str) -> Result<Self, SessionStoreError> {
        todo!("P73 F1: open the streams over the database file, then migrate")
    }

    /// Backend health probe: the store's own page read held to a
    /// head-only read, so a healthy backend answers without taking the
    /// database's write lock.
    pub async fn ping(&self) -> Result<(), SessionStoreError> {
        todo!("P73 F3: zero-limit head-only page read over a probe key")
    }
}

#[async_trait]
impl JournalStore for EpochSqliteJournalStore {
    #[expect(unused_variables, reason = "todo!() body; filled by P73 (F1)")]
    async fn append(
        &self,
        session: &SessionId,
        expected: Option<SequenceNumber>,
        run_id: Option<RunId>,
        at: Timestamp,
        payload: SessionEventPayload,
    ) -> Result<Arc<SessionEvent>, SessionStoreError> {
        todo!("P73 F1: resolve the ceiling, stamp the seq, append, map the outcome")
    }

    #[expect(unused_variables, reason = "todo!() body; filled by P73 (F2)")]
    async fn read(
        &self,
        session: &SessionId,
        from: SequenceNumber,
        to: SequenceNumber,
        limit: usize,
    ) -> Result<Vec<JournalEntry>, SessionStoreError> {
        todo!("P73 F2: page the range and decode every record in position order")
    }

    #[expect(unused_variables, reason = "todo!() body; filled by P73 (F2)")]
    async fn latest(
        &self,
        session: &SessionId,
    ) -> Result<Option<SequenceNumber>, SessionStoreError> {
        todo!("P73 F2: head-only page probe, NoStream as None")
    }
}

/// Translate one Epoch append failure into the store's error.
#[expect(unused_variables, reason = "todo!() body; filled by P73 (F1)")]
fn map_append_error(error: AppendError<SqliteStreamsError>) -> SessionStoreError {
    todo!("P73 F1: LockTimeout and Backend to Request, Conflict to Conflict")
}

/// Translate one page-read failure into the store's error.
///
/// A payload that fails to parse as JSON is a decode error; every
/// other fault is a request error.
#[expect(unused_variables, reason = "todo!() body; filled by P73 (F2)")]
fn map_load_error(error: SqliteStreamsError) -> SessionStoreError {
    todo!("P73 F2: backend faults to Request, payload faults to Decode")
}

/// Decode one stored record into its journal entry at `seq`: a payload
/// that decodes as a [`SessionEvent`] is that event, and one that does
/// not is the position's undecodable entry carrying the stored JSON.
#[expect(unused_variables, reason = "todo!() body; filled by P73 (F2)")]
fn decode_entry(record: &JournalRecord, seq: SequenceNumber) -> JournalEntry {
    todo!("P73 F2: decode the payload or return it undecodable")
}

#[cfg(test)]
mod tests;
