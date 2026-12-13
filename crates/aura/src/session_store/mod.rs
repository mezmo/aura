//! Pluggable cross-instance session-state capabilities: a durable store for parked
//! HITL approvals, a per-session, per-agent skill-invocation store, a per-session
//! event journal, a store of each run's facts, and a pub/sub event bus.
//!
//! The in-memory implementations are the default; file-backed approval and
//! skill-invocation stores survive a process restart on a single host, and a
//! networked backend (e.g. Redis/Valkey) implements the same traits to make a
//! load-balanced multi-instance deployment behave like one process.
//!
//! Each backend bounds its own request latency, so every call on these traits
//! returns within a bounded time.
//!
//! See `docs/design/session-storage.md` and
//! `docs/adr/2026-07-08-session-storage.md`.

#[cfg(test)]
pub(crate) mod fault_store;
mod file;
mod memory;
mod record;
mod run_record;
mod skill_record;
mod stored_event;

use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use aura_events::idempotency::IdempotencyKey;
use aura_events::run::{SessionEvent, SessionEventPayload};
use aura_events::{RunId, SequenceNumber, SessionEventId};
use bytes::Bytes;
use futures::Stream;

use crate::config::SessionId;
use crate::hitl::{ApprovalDecision, DecisionId, ParkedApproval, ResolveError};

#[cfg(test)]
pub(crate) use fault_store::FaultInjectingStore;
pub use file::{FileApprovalStore, FileSkillInvocationStore};
pub use memory::{
    DEFAULT_MAX_ENDED_RUNS, DEFAULT_MAX_JOURNAL_ENTRIES_PER_SESSION, DEFAULT_MAX_JOURNAL_SESSIONS,
    InMemoryApprovalStore, InMemoryEventBus, InMemoryJournalStore, InMemoryRunStore,
    InMemorySkillInvocationStore,
};
pub use record::{DecisionRecord, InvalidRecord, OriginRecord, ParkedApprovalRecord, ScopeRecord};
pub(crate) use run_record::decision_id_from_event_text;
pub use run_record::{
    DEFAULT_RUN_LIST_LIMIT, DEFAULT_SESSION_LIST_LIMIT, RunDetails, RunFacts, RunFilter, RunStatus,
    RunStatuses, SessionFilter, SessionRuns,
};
pub use skill_record::{
    SKILL_INVOCATION_RECORD_VERSION, SkillInvocation, SkillInvocationRecord, SkillRecordDecodeError,
};
pub use stored_event::{
    STORED_EVENT_VERSION, journal_entry_from_stored_json, stored_json_from_event,
};

/// A fault in the backing session-store/bus backend.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum SessionStoreError {
    /// The configured backend is not compiled into this binary.
    #[error("session store backend '{backend}' requires the '{feature}' cargo feature")]
    BackendUnavailable { backend: String, feature: String },
    /// The backend connection URL failed to parse.
    #[error("invalid session store url: {reason}")]
    InvalidUrl { reason: String },
    /// Establishing the backend connection failed.
    #[error("session store connection failed: {reason}")]
    Connect { reason: String },
    /// The backend connection was not established in time.
    #[error("timed out connecting to the session store after {}s", .timeout.as_secs())]
    ConnectTimeout { timeout: Duration },
    /// A request to an established backend failed.
    #[error("session store request failed: {reason}")]
    Request { reason: String },
    /// A request to an established backend failed, and a later try of the
    /// same request can get through.
    #[error("session store request failed, and a later try can get through: {0}")]
    Recoverable(StoreFault),
    /// A stored record failed to decode.
    #[error("session store record failed to decode: {reason}")]
    Decode { reason: String },
    /// A journal append expected the session at one sequence number and the
    /// store holds it at another; `None` is a session with nothing yet.
    #[error(
        "journal append expected the session at {}, but it is at {}",
        sequence_label(expected),
        sequence_label(actual)
    )]
    Conflict {
        expected: Option<SequenceNumber>,
        actual: Option<SequenceNumber>,
    },
}

impl SessionStoreError {
    /// Whether a later try of the same write can land. Only a refusal the
    /// store marks as recoverable can. A conflict cannot: it means the
    /// journal is fenced (two writers detected), and every later append
    /// returns it. Every other refusal is not known to pass.
    pub fn can_land_later(&self) -> bool {
        match self {
            Self::Recoverable(_) => true,
            Self::Conflict { .. }
            | Self::BackendUnavailable { .. }
            | Self::InvalidUrl { .. }
            | Self::Connect { .. }
            | Self::ConnectTimeout { .. }
            | Self::Request { .. }
            | Self::Decode { .. } => false,
        }
    }
}

/// A session store backend's own error.
#[derive(Clone)]
pub struct StoreFault(Arc<dyn std::error::Error + Send + Sync>);

impl StoreFault {
    /// The given backend error.
    pub fn new(error: impl std::error::Error + Send + Sync + 'static) -> Self {
        Self(Arc::new(error))
    }
}

impl std::fmt::Display for StoreFault {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.0.fmt(f)
    }
}

impl std::fmt::Debug for StoreFault {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("StoreFault").field(&self.0).finish()
    }
}

/// Two faults are equal when their messages are, since the backend's error
/// types need not be comparable.
impl PartialEq for StoreFault {
    fn eq(&self, other: &Self) -> bool {
        self.to_string() == other.to_string()
    }
}

impl Eq for StoreFault {}

fn sequence_label(seq: &Option<SequenceNumber>) -> String {
    seq.map_or_else(|| "nothing".to_owned(), |seq| format!("seq {seq}"))
}

/// Durable storage for parked conversational HITL approvals, over the
/// serializable [`ParkedApproval`] record.
#[async_trait]
pub trait ApprovalStore: Send + Sync {
    /// Persist a parked approval, keyed by its `DecisionId`. Backends with
    /// native expiry set the entry's TTL from `expires_at`; the file store
    /// keeps it until `remove`.
    async fn register(&self, parked: ParkedApproval) -> Result<(), SessionStoreError>;

    /// Look up a parked approval.
    async fn get(&self, id: &DecisionId) -> Result<Option<ParkedApproval>, SessionStoreError>;

    /// Record a terminal decision at most once per id; later attempts read
    /// as `NotFound`. The file backend moves the ticket into its decision
    /// record, other backends drop it.
    async fn resolve(
        &self,
        id: &DecisionId,
        decision: ApprovalDecision,
    ) -> Result<(), ResolveError>;

    /// Look up the decision recorded for an already-resolved approval.
    async fn decision(
        &self,
        id: &DecisionId,
    ) -> Result<Option<ApprovalDecision>, SessionStoreError>;

    /// Remove a parked entry.
    async fn remove(&self, id: &DecisionId) -> Result<(), SessionStoreError>;

    /// Remove every approval parked under a request id and return the
    /// approvals cleared. A ticket with a recorded decision is never in
    /// the return: the cleared set is the authoritative record of what
    /// the cancellation applies to.
    async fn cancel_request(
        &self,
        request_id: &str,
    ) -> Result<Vec<ParkedApproval>, SessionStoreError>;
}

/// Distinct skill-invocation records one skill log may hold.
pub const MAX_SKILL_RECORDS_PER_LOG: usize = 64;

/// One agent's skill-invocation log within a chat session.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct SkillLogKey {
    pub session_id: SessionId,
    /// The serving agent's public identifier (`aura_config::Config::agent_id`).
    pub agent_id: String,
}

impl SkillLogKey {
    #[must_use]
    pub fn new(session_id: SessionId, agent_id: impl Into<String>) -> Self {
        Self {
            session_id,
            agent_id: agent_id.into(),
        }
    }
}

/// Storage of skill-tool invocations partitioned by [`SkillLogKey`], over the
/// serializable [`SkillInvocationRecord`]. Logs are disjoint: no operation on
/// one log reads or counts another's records.
#[async_trait]
pub trait SkillInvocationStore: Send + Sync {
    /// Persist an invocation under a log. Idempotent per
    /// (log, [`SkillInvocation::dedup_key`]): the first record for a key
    /// wins and later duplicates are no-ops, so a re-invoked skill keeps its
    /// original position. A log holds at most [`MAX_SKILL_RECORDS_PER_LOG`]
    /// distinct invocations; a write past the cap is dropped with a warning,
    /// not failed. Backends with native expiry should TTL the log's entries
    /// so abandoned sessions self-clean.
    async fn record(
        &self,
        log: &SkillLogKey,
        record: SkillInvocationRecord,
    ) -> Result<(), SessionStoreError>;

    /// Every invocation recorded under a log, ordered by (anchor, seq).
    async fn list(
        &self,
        log: &SkillLogKey,
    ) -> Result<Vec<SkillInvocationRecord>, SessionStoreError>;
}

/// One stored entry of a session's journal, as the store hands it back.
#[derive(Debug, Clone)]
pub enum JournalEntry {
    Event(Arc<SessionEvent>),
    /// An entry at `seq` this binary cannot decode into a [`SessionEvent`].
    Undecodable {
        seq: SequenceNumber,
        raw: Bytes,
    },
}

impl JournalEntry {
    pub fn seq(&self) -> SequenceNumber {
        match self {
            Self::Event(event) => event.seq,
            Self::Undecodable { seq, .. } => *seq,
        }
    }

    /// The entry's event id. An entry this binary cannot decode has the id
    /// its stored form names, when that reads as an event id.
    pub fn event_id(&self) -> Option<SessionEventId> {
        match self {
            Self::Event(event) => Some(event.id),
            Self::Undecodable { raw, .. } => stored_event::event_id_from_stored_json(raw),
        }
    }
}

/// Append-only storage of each session's [`SessionEvent`]s, keyed by session.
#[async_trait]
pub trait JournalStore: Send + Sync {
    /// Stores an event under the given session, with the id the journal
    /// minted for it, at the session's next sequence number, which the store
    /// gives it, and returns the event as stored. Returns once the event is
    /// kept to this store's standard: at once in memory, on commit
    /// elsewhere. A failed append gives out no number. A refusal a later try
    /// can get through is [`SessionStoreError::Recoverable`].
    ///
    /// `expected` is the newest number the writer has seen for the session,
    /// `None` for a session it has seen nothing of. The store appends only
    /// when that is the newest it holds, and otherwise refuses with
    /// [`SessionStoreError::Conflict`]: someone else appended since, so there
    /// are two writers, and the second is stopped rather than interleaved. A
    /// store that remembers nothing of the session may take `expected` as
    /// where the session stands. The number given is one past it, so a
    /// session's numbers are dense and none is handed out twice.
    ///
    /// A store bounds what it keeps on its own, by count or by TTL, and lets a
    /// session's oldest entries go first, so what it holds of a session is
    /// always a suffix of its stream.
    async fn append(
        &self,
        session: &SessionId,
        expected: Option<SequenceNumber>,
        id: SessionEventId,
        run_id: Option<RunId>,
        at: aura_events::Timestamp,
        payload: SessionEventPayload,
    ) -> Result<Arc<SessionEvent>, SessionStoreError>;

    /// The first `limit` entries of the session with `seq` in `from..=to`
    /// that the store still holds, in sequence order. Entries the store no
    /// longer holds take no part in the count, so a read starting before what
    /// is retained returns the retained entries rather than nothing. An entry
    /// the store holds but cannot decode is returned as
    /// [`JournalEntry::Undecodable`] in its place rather than dropped, so a
    /// reader sees the position and not a hole.
    async fn read(
        &self,
        session: &SessionId,
        from: SequenceNumber,
        to: SequenceNumber,
        limit: usize,
    ) -> Result<Vec<JournalEntry>, SessionStoreError>;

    /// The highest sequence number given to the session, or `None` for a
    /// session the store remembers nothing of. A store remembers it at least as
    /// long as any of the session's entries and may remember it longer, and
    /// numbers from it, so a session whose entries are gone goes on numbering
    /// past the numbers it already handed out.
    async fn latest(
        &self,
        session: &SessionId,
    ) -> Result<Option<SequenceNumber>, SessionStoreError>;
}

/// Storage of each run's [`RunFacts`], keyed by run.
#[async_trait]
pub trait RunStore: Send + Sync {
    /// Stores `facts` for the run, replacing what the store held for it.
    ///
    /// Each store bounds what it keeps, by count or by TTL, and never drops
    /// a run that hasn't ended. A run put as ended is never put as live
    /// again: a resumed run is a new run.
    async fn put(&self, facts: &RunFacts) -> Result<(), SessionStoreError>;

    /// The run's record, or `None` for a run the store does not hold.
    async fn get(&self, run: &RunId) -> Result<Option<RunFacts>, SessionStoreError>;

    /// The first [`RunFilter::limit`] runs the filter selects, in run-id
    /// order, which for minted ids is the order the runs were started in.
    /// When [`RunFilter::after`] is set, only runs after that id are listed,
    /// so the last id of one page gets the next page.
    async fn list(&self, filter: &RunFilter) -> Result<Vec<RunFacts>, SessionStoreError>;

    /// The run whose facts hold the given idempotency key, or `None` when
    /// the store holds no such run. A key goes with its run's row.
    async fn run_with_idempotency_key(
        &self,
        key: &IdempotencyKey,
    ) -> Result<Option<RunFacts>, SessionStoreError>;

    /// Lists sessions, one row for each session id, each with its newest
    /// run.
    ///
    /// Runs are grouped by [`RunFacts::session_id`]. Each lane of a
    /// conversation has a session id of its own, so a conversation with
    /// runs on two lanes is two rows, not one.
    ///
    /// The filter is applied to each session's newest run only. A session
    /// whose newest run does not match is left out, even when one of its
    /// older runs would have matched.
    ///
    /// The first matching rows come back in session-id order, at most
    /// [`SessionFilter::limit`] of them. To page, pass the last row's session
    /// id as [`SessionFilter::after`], and the listing starts after that id.
    async fn newest_per_session(
        &self,
        filter: &SessionFilter,
    ) -> Result<Vec<SessionRuns>, SessionStoreError>;
}

/// The payload stream returned by [`EventBus::subscribe`].
pub type Subscription = Pin<Box<dyn Stream<Item = Bytes> + Send>>;

/// Cross-instance pub/sub.
///
/// Payloads are opaque bytes; topic naming and payload encoding belong to the
/// publishing subsystem.
#[async_trait]
pub trait EventBus: Send + Sync {
    /// Publish a payload to a topic. Fire-and-forget; delivery is
    /// best-effort and publishing to a topic with no subscribers is not an
    /// error.
    async fn publish(&self, topic: &str, payload: Bytes) -> Result<(), SessionStoreError>;

    /// Subscribe to a topic, receiving every payload published after this
    /// call returns. The stream ends when the subscription is dropped or the
    /// backend closes the topic.
    async fn subscribe(&self, topic: &str) -> Result<Subscription, SessionStoreError>;
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A fault's message is the backend error's, and the refusal's message
    /// carries it once. Two faults are equal when their messages are.
    #[test]
    fn a_store_fault_reads_and_compares_as_the_backends_message() {
        let fault = StoreFault::new(std::io::Error::other("disk full"));
        assert_eq!(fault.to_string(), "disk full");
        assert_eq!(fault, StoreFault::new(std::io::Error::other("disk full")));
        assert_ne!(fault, StoreFault::new(std::io::Error::other("read-only")));

        let refusal = SessionStoreError::Recoverable(fault);
        assert_eq!(refusal.to_string().matches("disk full").count(), 1);
        assert!(std::error::Error::source(&refusal).is_none());
        assert_eq!(refusal.clone(), refusal);
    }

    /// Only a recoverable refusal can land later.
    #[test]
    fn only_a_recoverable_refusal_can_land_later() {
        let recoverable =
            SessionStoreError::Recoverable(StoreFault::new(std::io::Error::other("busy")));
        assert!(recoverable.can_land_later());
        for lasting in [
            SessionStoreError::Request {
                reason: "refused".to_owned(),
            },
            SessionStoreError::Conflict {
                expected: None,
                actual: None,
            },
            SessionStoreError::Decode {
                reason: "bad".to_owned(),
            },
        ] {
            assert!(!lasting.can_land_later(), "{lasting}");
        }
    }
}
