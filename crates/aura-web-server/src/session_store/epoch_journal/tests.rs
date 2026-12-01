//! Private oracles for the SQLite journal adapter: the pure
//! error-mapping cases over no database; the ordinary journal
//! contracts — envelope preservation, read paging, optimistic
//! concurrency, stream separation, reopen and the storage key bound —
//! over a fresh database file per test; and the representation
//! fixtures — the record's own JSON form, an undecodable row carried
//! in place, the stored-position ceiling, and the probe answering
//! beside a competing writer — where rows normal appends cannot
//! construct reach the file through the dev-only rusqlite.

use std::time::Duration;

use aura_events::agent::{AgentEvent, AgentEventPayload};
use aura_events::run::{LifecycleEvent, Liveness, Observer, ObserverId, ObserverKind};
use epoch::streams::{
    EventBatch, EventStreams, ExpectedVersion, StreamSequence, StreamVersion, VersionConflict,
};

use super::*;

fn stream_seq(position: u64) -> StreamSequence {
    StreamSequence::new(position).expect("a nonzero stream position")
}

fn journal_seq(position: u64) -> SequenceNumber {
    SequenceNumber::try_from(position).expect("a nonzero sequence number")
}

fn conflict(expected: ExpectedVersion, actual: StreamVersion) -> AppendError<SqliteStreamsError> {
    let pair = VersionConflict::new(expected, actual).expect("a genuine conflict");
    AppendError::Conflict(pair)
}

#[test]
fn lock_timeout_maps_to_request_not_conflict() {
    // A conflict fences the journal for good, so a transient lock wait
    // mapped onto Conflict would end a healthy journal over a
    // retryable timeout.
    let mapped = map_append_error(AppendError::LockTimeout(Duration::from_secs(5)));
    assert!(matches!(mapped, SessionStoreError::Request { .. }));
}

#[test]
fn backend_append_error_maps_to_request() {
    let backend_fault = SqliteStreamsError::Connection(rusqlite::Error::InvalidQuery);
    let mapped = map_append_error(AppendError::Backend(backend_fault));
    assert!(matches!(mapped, SessionStoreError::Request { .. }));
}

#[test]
fn conflict_keeps_expected_and_actual_numbers() {
    let mapped = map_append_error(conflict(
        ExpectedVersion::Exact(stream_seq(2)),
        StreamVersion::Exact(stream_seq(7)),
    ));
    assert_eq!(
        mapped,
        SessionStoreError::Conflict {
            expected: Some(journal_seq(2)),
            actual: Some(journal_seq(7)),
        }
    );
}

#[test]
fn no_stream_expectation_conflicts_as_expected_none() {
    // A writer that has seen nothing of the session asserts NoStream,
    // which a stream with events contradicts; the observed head must
    // survive as the conflict's actual.
    let mapped = map_append_error(conflict(
        ExpectedVersion::NoStream,
        StreamVersion::Exact(stream_seq(3)),
    ));
    assert_eq!(
        mapped,
        SessionStoreError::Conflict {
            expected: None,
            actual: Some(journal_seq(3)),
        }
    );
}

#[test]
fn missing_stream_conflict_keeps_both_sides() {
    // The missing-stream vocabulary: a number expected against a
    // stream the store does not hold keeps its expected side and
    // reports actual None, never a fabricated position.
    let mapped = map_append_error(conflict(
        ExpectedVersion::Exact(stream_seq(4)),
        StreamVersion::NoStream,
    ));
    assert_eq!(
        mapped,
        SessionStoreError::Conflict {
            expected: Some(journal_seq(4)),
            actual: None,
        }
    );
}

#[test]
fn load_backend_fault_maps_to_request() {
    let backend_fault = SqliteStreamsError::Connection(rusqlite::Error::InvalidQuery);
    let mapped = map_load_error(backend_fault);
    assert!(matches!(mapped, SessionStoreError::Request { .. }));
}

#[test]
fn load_payload_fault_maps_to_decode() {
    // A payload that is not JSON fails Epoch's first decode stage as a
    // serialization fault: a record defect for the reader to carry
    // past, not a backend failure to retry.
    let not_json = serde_json::from_str::<Value>("not json").unwrap_err();
    let mapped = map_load_error(SqliteStreamsError::Serialization(not_json));
    assert!(matches!(mapped, SessionStoreError::Decode { .. }));
}

// The ordinary journal contracts, each over a fresh database file
// through the adapter's own constructor.

/// The fixed run every fixture event that names a run belongs to.
const RUN: &str = "0191e8c0-1111-7000-8000-000000000001";

fn fixture_run() -> RunId {
    RUN.parse().expect("a well-formed UUID")
}

fn fixture_session(name: &str) -> SessionId {
    SessionId::new(name).expect("a non-blank session id")
}

/// A fixture timestamp, distinct per `offset` and fixed by the suite.
fn fixture_at(offset: u64) -> Timestamp {
    Timestamp::from_unix_millis(1_700_000_000_000 + offset)
}

fn started(prompt: &str) -> SessionEventPayload {
    SessionEventPayload::Lifecycle(LifecycleEvent::Started {
        agent: "sre".to_owned(),
        prompt: prompt.to_owned(),
        timeout: None,
        liveness: Liveness::default(),
        continues: None,
    })
}

fn text_delta(content: &str) -> SessionEventPayload {
    SessionEventPayload::Agent(AgentEvent::single_agent(AgentEventPayload::TextDelta {
        content: content.to_owned(),
    }))
}

fn observer_attached() -> SessionEventPayload {
    SessionEventPayload::Lifecycle(LifecycleEvent::ObserverAttached {
        observer: Observer {
            id: ObserverId::new("obs_1").expect("a non-empty observer id"),
            kind: ObserverKind::Collecting,
            presence: true,
        },
    })
}

/// The envelope the fixture says an append at `seq` must produce,
/// built from the fixture inputs alone.
fn expected_event(
    session: &SessionId,
    seq: u64,
    run: Option<RunId>,
    at: u64,
    payload: SessionEventPayload,
) -> SessionEvent {
    SessionEvent {
        session_id: session.clone(),
        run_id: run,
        seq: journal_seq(seq),
        at: fixture_at(at),
        payload,
    }
}

/// The three envelopes a seeded session must produce: dense seqs 1-3,
/// the fixed run on the first two and none on the third, distinct
/// timestamps, and both payload kinds.
fn fixture_events(session: &SessionId) -> Vec<SessionEvent> {
    let run = Some(fixture_run());
    vec![
        expected_event(session, 1, run, 1, started("why is checkout slow")),
        expected_event(session, 2, run, 2, text_delta("line one")),
        expected_event(session, 3, None, 3, observer_attached()),
    ]
}

/// A fresh database file and the path to open it by, held together so
/// the file outlives every store this test opens over it.
fn journal_file() -> (tempfile::NamedTempFile, String) {
    let file = tempfile::NamedTempFile::new().expect("a fresh temp file");
    let path = file.path().to_str().expect("a utf8 path").to_owned();
    (file, path)
}

/// Appends each fixture envelope's own run, timestamp and payload in
/// order, chaining every `expected` to the number the previous
/// envelope names, and asserts the store hands each one back whole.
async fn append_all(store: &EpochSqliteJournalStore, session: &SessionId, events: &[SessionEvent]) {
    for (index, event) in events.iter().enumerate() {
        let expected = index.checked_sub(1).map(|previous| events[previous].seq);
        let stored = store
            .append(
                session,
                expected,
                event.run_id,
                event.at,
                event.payload.clone(),
            )
            .await
            .expect("the append lands");
        assert_envelope(&stored, event);
    }
}

/// The positions a read returns, oldest first.
async fn read_seqs(
    store: &EpochSqliteJournalStore,
    session: &SessionId,
    from: u64,
    to: u64,
    limit: usize,
) -> Vec<u64> {
    store
        .read(session, journal_seq(from), journal_seq(to), limit)
        .await
        .expect("the page read succeeds")
        .into_iter()
        .map(|entry| entry.seq().get())
        .collect()
}

/// The event an ordinary journal entry carries: nothing in these
/// scenarios is undecodable, so a row that will not decode is a
/// failure of the read under test.
fn stored_event(entry: &JournalEntry) -> &SessionEvent {
    match entry {
        JournalEntry::Event(event) => event,
        JournalEntry::Undecodable { seq, .. } => {
            panic!("an ordinary journal row must decode, at seq {seq}")
        }
    }
}

/// Asserts the store handed back the whole envelope `expected` names:
/// session, run or its absence, position, timestamp and the complete
/// payload, the last compared as the JSON both serialize to.
fn assert_envelope(stored: &SessionEvent, expected: &SessionEvent) {
    assert_eq!(stored.session_id, expected.session_id);
    assert_eq!(stored.run_id, expected.run_id);
    assert_eq!(stored.seq, expected.seq);
    assert_eq!(stored.at, expected.at);
    assert_eq!(
        serde_json::to_value(&stored.payload).expect("a session payload serializes"),
        serde_json::to_value(&expected.payload).expect("a session payload serializes")
    );
}

/// The store mints dense numbers from the first, and append, read and
/// latest all answer with exactly the envelopes the fixture named:
/// the session id, the run id or its absence, the timestamp and the
/// whole payload. Every expected value is this suite's own
/// construction from the fixture inputs; no store return feeds an
/// expectation.
#[tokio::test]
async fn append_read_and_latest_preserve_the_whole_envelope() {
    let (_file, path) = journal_file();
    let store = EpochSqliteJournalStore::connect(&path)
        .await
        .expect("the journal store connects");
    let session = fixture_session("sess_alpha");
    let expected = fixture_events(&session);

    append_all(&store, &session, &expected).await;

    assert_eq!(store.latest(&session).await.unwrap(), Some(journal_seq(3)));

    let entries = store
        .read(&session, journal_seq(1), journal_seq(99), usize::MAX)
        .await
        .expect("the page read succeeds");
    assert_eq!(entries.len(), expected.len());
    for (entry, event) in entries.iter().zip(&expected) {
        assert_envelope(stored_event(entry), event);
    }
}

/// A read is inclusive on both bounds and oldest first, and its limit
/// counts the entries it returns from the range's start — not the
/// positions the range spans, and not what the whole stream holds.
#[tokio::test]
async fn read_pages_inclusively_oldest_first_with_limit_counting_entries() {
    let (_file, path) = journal_file();
    let store = EpochSqliteJournalStore::connect(&path)
        .await
        .expect("the journal store connects");
    let session = fixture_session("sess_alpha");
    append_all(&store, &session, &fixture_events(&session)).await;

    assert_eq!(
        read_seqs(&store, &session, 2, 3, usize::MAX).await,
        vec![2, 3]
    );
    assert_eq!(
        read_seqs(&store, &session, 1, 3, usize::MAX).await,
        vec![1, 2, 3]
    );
    assert_eq!(read_seqs(&store, &session, 1, 3, 2).await, vec![1, 2]);
    assert_eq!(read_seqs(&store, &session, 2, 3, 1).await, vec![2]);
}

/// A missing stream, a zero limit, a reversed range and a range past
/// the tail all read empty — the store saying "nothing here", never an
/// error, never a clamped read of what does exist — and a session the
/// store never saw has no newest number.
#[tokio::test]
async fn missing_stream_zero_limit_reversed_range_and_past_tail_read_empty() {
    let (_file, path) = journal_file();
    let store = EpochSqliteJournalStore::connect(&path)
        .await
        .expect("the journal store connects");
    let session = fixture_session("sess_alpha");
    append_all(&store, &session, &fixture_events(&session)).await;

    let unseen = fixture_session("sess_unseen");
    assert!(
        read_seqs(&store, &unseen, 1, 9, usize::MAX)
            .await
            .is_empty(),
        "a session the store never saw reads as empty"
    );
    assert_eq!(
        store.latest(&unseen).await.unwrap(),
        None,
        "a session the store never saw has no newest number"
    );
    assert!(
        read_seqs(&store, &session, 1, 3, 0).await.is_empty(),
        "a zero limit selects nothing"
    );
    assert!(
        read_seqs(&store, &session, 3, 1, usize::MAX)
            .await
            .is_empty(),
        "a reversed range selects nothing"
    );
    assert!(
        read_seqs(&store, &session, 4, 9, usize::MAX)
            .await
            .is_empty(),
        "a range past the tail selects nothing"
    );
}

/// An append whose expectation disagrees with the head is refused with
/// both numbers kept — `None` against an existing stream exactly as a
/// stale number is — and it mints nothing: the head stands, the rows
/// the session already has are the only rows, and the next honest
/// append lands densely behind them.
#[tokio::test]
async fn a_failed_append_keeps_both_numbers_and_mints_nothing() {
    let (_file, path) = journal_file();
    let store = EpochSqliteJournalStore::connect(&path)
        .await
        .expect("the journal store connects");
    let session = fixture_session("sess_alpha");
    append_all(&store, &session, &fixture_events(&session)).await;

    let stale = store
        .append(
            &session,
            Some(journal_seq(7)),
            Some(fixture_run()),
            fixture_at(9),
            text_delta("a stale writer's line"),
        )
        .await
        .expect_err("an expectation the session is not at is refused");
    assert_eq!(
        stale,
        SessionStoreError::Conflict {
            expected: Some(journal_seq(7)),
            actual: Some(journal_seq(3)),
        }
    );

    let fresh = store
        .append(
            &session,
            None,
            Some(fixture_run()),
            fixture_at(9),
            text_delta("a writer that saw nothing"),
        )
        .await
        .expect_err("an expectation of nothing is refused on an existing stream");
    assert_eq!(
        fresh,
        SessionStoreError::Conflict {
            expected: None,
            actual: Some(journal_seq(3)),
        }
    );

    assert_eq!(
        store.latest(&session).await.unwrap(),
        Some(journal_seq(3)),
        "a refused append mints nothing: the head is where it was"
    );
    assert_eq!(
        read_seqs(&store, &session, 1, 9, usize::MAX).await,
        vec![1, 2, 3],
        "a refused append adds no row"
    );

    let fourth = store
        .append(
            &session,
            Some(journal_seq(3)),
            Some(fixture_run()),
            fixture_at(4),
            text_delta("after the refusals"),
        )
        .await
        .expect("the honest append lands where the head stands");
    assert_eq!(fourth.seq, journal_seq(4));
}

/// Each session is its own stream: the second session numbers from the
/// first whatever the first holds, neither session's read reaches into
/// the other, and one session's append moves no other session's newest
/// number.
#[tokio::test]
async fn sessions_number_and_read_independently() {
    let (_file, path) = journal_file();
    let store = EpochSqliteJournalStore::connect(&path)
        .await
        .expect("the journal store connects");
    let first = fixture_session("sess_alpha");
    append_all(&store, &first, &fixture_events(&first)).await;

    let second = fixture_session("sess_beta");
    let second_events = vec![expected_event(
        &second,
        1,
        Some(fixture_run()),
        5,
        text_delta("the second session's own line"),
    )];
    append_all(&store, &second, &second_events).await;

    assert_eq!(
        store.latest(&second).await.unwrap(),
        Some(journal_seq(1)),
        "a second session numbers from the first, whatever the first holds"
    );
    assert_eq!(
        store.latest(&first).await.unwrap(),
        Some(journal_seq(3)),
        "appending to the second moves no other session's head"
    );
    assert_eq!(
        read_seqs(&store, &first, 1, 9, usize::MAX).await,
        vec![1, 2, 3]
    );
    assert_eq!(read_seqs(&store, &second, 1, 9, usize::MAX).await, vec![1]);

    let second_again = store
        .append(
            &second,
            Some(journal_seq(1)),
            None,
            fixture_at(6),
            observer_attached(),
        )
        .await
        .expect("the second session continues its own numbering");
    assert_eq!(second_again.seq, journal_seq(2));
    assert_eq!(
        read_seqs(&store, &first, 1, 9, usize::MAX).await,
        vec![1, 2, 3],
        "the first session's stream is untouched by the second's appends"
    );
}

/// A clean close and reopen over the same file retains every stored
/// event, remembers the head the closed store minted, and continues
/// the dense sequence from it: the reopened store mints 4 after 3,
/// never 1 again.
#[tokio::test]
async fn a_reopen_retains_events_and_continues_the_dense_sequence() {
    let (_file, path) = journal_file();
    let session = fixture_session("sess_alpha");
    let expected = fixture_events(&session);
    {
        let store = EpochSqliteJournalStore::connect(&path)
            .await
            .expect("the first open connects");
        append_all(&store, &session, &expected).await;
    }

    let store = EpochSqliteJournalStore::connect(&path)
        .await
        .expect("the reopen connects over the same file");
    assert_eq!(
        store.latest(&session).await.unwrap(),
        Some(journal_seq(3)),
        "the head the closed store minted survives the reopen"
    );
    let entries = store
        .read(&session, journal_seq(1), journal_seq(99), usize::MAX)
        .await
        .expect("the page read succeeds");
    assert_eq!(entries.len(), expected.len());
    for (entry, event) in entries.iter().zip(&expected) {
        assert_envelope(stored_event(entry), event);
    }

    let fourth = store
        .append(
            &session,
            Some(journal_seq(3)),
            Some(fixture_run()),
            fixture_at(4),
            text_delta("after the reopen"),
        )
        .await
        .expect("the reopened store continues the dense sequence");
    assert_eq!(fourth.seq, journal_seq(4));
    assert_eq!(
        read_seqs(&store, &session, 1, 99, usize::MAX).await,
        vec![1, 2, 3, 4]
    );
}

#[tokio::test]
async fn an_overlong_session_id_with_nul_is_refused() {
    let (_file, path) = journal_file();
    let store = EpochSqliteJournalStore::connect(&path).await.unwrap();
    let session = fixture_session(&format!("a\0{}", "é".repeat(254)));
    let result = store
        .append(&session, None, None, fixture_at(0), text_delta("refused"))
        .await;
    assert!(matches!(result, Err(SessionStoreError::Request { .. })));
    assert_eq!(store.latest(&session).await.unwrap(), None);
    assert!(
        read_seqs(&store, &session, 1, 9, usize::MAX)
            .await
            .is_empty()
    );
}

/// Storage bounds a stream key at 255 characters, and a session id one
/// past that bound is a backend refusal: the append fails as `Request`
/// and lands nowhere a truncating rewrite of the key could reach, so
/// the 255-character sibling whose whole key it shares keeps a stream
/// of exactly its own events, numbering densely.
#[tokio::test]
async fn an_overlong_session_id_fails_as_request_and_cannot_alias_its_prefix() {
    let (_file, path) = journal_file();
    let store = EpochSqliteJournalStore::connect(&path)
        .await
        .expect("the journal store connects");

    // The stream-key bound the schema's CHECK enforces.
    let sibling_key = format!("sess_{}", "é".repeat(250));
    assert_eq!(sibling_key.chars().count(), 255);
    let overlong_key = format!("{sibling_key}X");
    let sibling = SessionId::new(sibling_key).expect("a non-blank session id");
    let overlong = SessionId::new(overlong_key).expect("a non-blank session id");

    let refused = store
        .append(
            &overlong,
            None,
            Some(fixture_run()),
            fixture_at(1),
            text_delta("one character past the key bound"),
        )
        .await
        .expect_err("a session id one past the key bound is refused");
    assert!(
        matches!(&refused, SessionStoreError::Request { .. }),
        "the refused append is a backend request error, got {refused:?}"
    );

    // Nothing landed: neither the overlong id nor a truncating rewrite
    // of it holds a stream.
    assert!(
        read_seqs(&store, &overlong, 1, 9, usize::MAX)
            .await
            .is_empty()
    );
    assert_eq!(store.latest(&overlong).await.unwrap(), None);
    assert!(
        read_seqs(&store, &sibling, 1, 9, usize::MAX)
            .await
            .is_empty()
    );
    assert_eq!(store.latest(&sibling).await.unwrap(), None);

    // The bound itself is valid: the 255-character sibling appends.
    let first = store
        .append(
            &sibling,
            None,
            Some(fixture_run()),
            fixture_at(2),
            text_delta("the sibling's own line"),
        )
        .await
        .expect("a key at the bound appends");
    assert_eq!(first.seq, journal_seq(1));

    // Refused again with the sibling's stream present: a truncating
    // rewrite would now conflict against the sibling's head, and the
    // refusal is still the backend's — not a fence, not a decode
    // error.
    let refused_again = store
        .append(
            &overlong,
            None,
            Some(fixture_run()),
            fixture_at(3),
            text_delta("past the bound again"),
        )
        .await
        .expect_err("an overlong session id is refused with its sibling present");
    assert!(
        matches!(&refused_again, SessionStoreError::Request { .. }),
        "the second refusal is still a backend request error, got {refused_again:?}"
    );

    // The sibling's stream is exactly its own, and it keeps numbering
    // densely: the refused long appends moved neither its head nor its
    // rows.
    assert_eq!(read_seqs(&store, &sibling, 1, 9, usize::MAX).await, vec![1]);
    let second = store
        .append(
            &sibling,
            Some(journal_seq(1)),
            None,
            fixture_at(4),
            observer_attached(),
        )
        .await
        .expect("the sibling continues numbering");
    assert_eq!(second.seq, journal_seq(2));
    assert_eq!(
        read_seqs(&store, &sibling, 1, 9, usize::MAX).await,
        vec![1, 2]
    );
}

// The representation and boundary fixtures: the record's transparent
// form over no database, and the states a normal append sequence
// cannot construct — a row this binary cannot decode, boundary
// positions at and below the storage ceiling, and a competing writer
// holding the database's write lock. Rows the public append path
// cannot produce go in through the dev-only rusqlite; these fixtures
// test the storage representation, not a production-ingress or
// crash-certification claim.

/// The largest position SQLite storage can hold.
const MAX_STORED_POSITION: u64 = i64::MAX as u64;

/// A stored position a 32-bit comparison cannot tell apart from the
/// ceiling: the colliding lower head.
const COLLIDING_LOWER_POSITION: u64 = u32::MAX as u64;

/// A transparent JSON record over the journal's own category and event
/// type, standing in for a future binary's row: the permissiveness the
/// real record's `Value` form already allows, writing a payload this
/// binary's `SessionEvent` decode cannot read.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(transparent)]
struct LooseRecord(Value);

impl Event for LooseRecord {
    type EntityId = ();

    fn event_type(&self) -> String {
        JOURNAL_EVENT_TYPE.to_owned()
    }

    fn get_id(&self) {}
}

/// Insert one stored row directly, at a position and with a payload
/// the adapter's own append path cannot produce: the sparse boundary
/// rows. `position` must be representable, and the envelope's own
/// serialization is the payload.
fn store_row(path: &str, session: &SessionId, position: u64, event: &SessionEvent) {
    let connection = rusqlite::Connection::open(path).expect("a fixture connection opens");
    connection
        .execute(
            "INSERT INTO stream_events \
             (category, stream_key, event_type, sequence, event_data, event_metadata) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            rusqlite::params![
                JOURNAL_CATEGORY,
                session.to_string(),
                JOURNAL_EVENT_TYPE,
                i64::try_from(position).expect("a representable stored position"),
                serde_json::to_string(event).expect("the fixture envelope serializes"),
                "{}",
            ],
        )
        .expect("the fixture row lands");
}

/// The record's transparent representation, over no database: the
/// fixtures' own assumptions, pinned where the adapter's read path
/// cannot observe them.
#[test]
fn a_journal_record_is_its_payload_with_a_fixed_type_and_no_identity() {
    let session = fixture_session("sess_record");
    let event = expected_event(
        &session,
        1,
        Some(fixture_run()),
        1,
        started("a fixture prompt"),
    );
    let payload = serde_json::to_value(&event).expect("a session event serializes");

    let record = JournalRecord::new(payload.clone());
    assert_eq!(
        record.payload(),
        &payload,
        "the record hands back the payload it was built from"
    );
    assert_eq!(
        serde_json::to_value(&record).expect("a record serializes"),
        payload,
        "the record's form is the payload itself, with no wrapper around it"
    );
    let back: JournalRecord =
        serde_json::from_value(payload).expect("any valid JSON decodes as a record");
    assert_eq!(
        back.payload(),
        record.payload(),
        "the payload survives the round trip"
    );

    assert_eq!(
        record.event_type(),
        JOURNAL_EVENT_TYPE.to_owned(),
        "the event type is the fixed string, not a discriminator read out of the payload"
    );
    assert!(
        JOURNAL_EVENT_TYPE.chars().count() <= 255,
        "the event type sits under the storage's length bound"
    );
    // Unit identity: nothing in the record names a stream, so the
    // stream key must travel with the append call.
    record.get_id();
}

/// A row whose payload names a top-level `SessionEventPayload.kind` no
/// current binary knows returns in place as `Undecodable` with the
/// stored JSON, and the read continues past it: neither a skipped row
/// nor a failed read. An unknown nested tag is not this fixture —
/// nested unknowns decode as `Unknown` — so the failure the read
/// carries comes from the payload's kind alone.
#[tokio::test]
async fn an_undecodable_row_returns_in_place_with_its_json_and_the_read_continues() {
    let (_file, path) = journal_file();
    let store = EpochSqliteJournalStore::connect(&path)
        .await
        .expect("the journal store connects");

    // The loose writer over the same file and category: a second
    // `SqliteEventStreams` whose record type accepts any JSON, so its
    // appends leave rows this binary cannot decode. Normal ingress
    // cannot produce the row — a future binary's append is the
    // real-world source — so the fixture's scope is exactly this
    // store's own tables.
    let loose = SqliteEventStreams::<String, LooseRecord>::open(&path, JOURNAL_CATEGORY)
        .await
        .expect("the loose writer opens the same file");

    let session = fixture_session("sess_gamma");
    let first = expected_event(
        &session,
        1,
        Some(fixture_run()),
        1,
        started("a seeded prompt"),
    );
    let third = expected_event(
        &session,
        3,
        Some(fixture_run()),
        3,
        text_delta("the valid suffix"),
    );

    // A full envelope whose payload names a kind this binary has never
    // read, sitting between two decodable events.
    let foreign = serde_json::json!({
        "session_id": session.as_str(),
        "run_id": RUN,
        "seq": 2,
        "at": fixture_at(2).unix_millis(),
        "payload": {
            "kind": "hologram",
            "event": {
                "type": "started",
                "agent": "a future binary",
                "prompt": "a payload kind this binary has never read",
            },
        },
    });
    assert!(
        serde_json::from_value::<SessionEvent>(foreign.clone()).is_err(),
        "the fixture's top-level kind must not deserialize as a current session event"
    );

    store
        .append(
            &session,
            None,
            first.run_id,
            first.at,
            first.payload.clone(),
        )
        .await
        .expect("the seeded append lands");
    let landed = loose
        .append(
            ExpectedVersion::Exact(stream_seq(1)),
            &session.to_string(),
            &EventBatch::new(vec![LooseRecord(foreign.clone())])
                .expect("a single record is nonempty"),
        )
        .await
        .expect("the foreign row lands");
    assert_eq!(
        landed.get(),
        2,
        "the foreign row sits at the stream's head plus one"
    );
    store
        .append(
            &session,
            Some(journal_seq(2)),
            third.run_id,
            third.at,
            third.payload.clone(),
        )
        .await
        .expect("the suffix append lands behind the foreign row");

    // The whole stream: the foreign entry sits in position order
    // carrying its stored JSON, and the read continues past it.
    let entries = store
        .read(&session, journal_seq(1), journal_seq(3), usize::MAX)
        .await
        .expect("the page read succeeds");
    assert_eq!(
        entries.len(),
        3,
        "an undecodable row is one entry of three, not a hole in the stream"
    );
    assert_envelope(stored_event(&entries[0]), &first);
    assert_eq!(
        entries[1].seq(),
        journal_seq(2),
        "the undecodable entry sits at its stored position"
    );
    match &entries[1] {
        JournalEntry::Undecodable { raw, .. } => assert_eq!(
            raw.to_vec(),
            serde_json::to_vec(&foreign).expect("the fixture value serializes"),
            "the carried bytes are the stored JSON re-serialized, not the original bytes"
        ),
        JournalEntry::Event(event) => {
            panic!("a row this binary cannot decode came back as an event: {event:?}")
        }
    }
    assert_envelope(stored_event(&entries[2]), &third);

    // From the undecodable position with one slot: the limit counts the
    // selected row, so a body that skipped the row would hand back the
    // suffix instead, and one that stopped the read at it errors here.
    let limited = store
        .read(&session, journal_seq(2), journal_seq(3), 1)
        .await
        .expect("the limited read succeeds");
    assert_eq!(
        limited.len(),
        1,
        "the limit counts the selected row, decodable or not"
    );
    match &limited[0] {
        JournalEntry::Undecodable { seq, .. } => assert_eq!(
            *seq,
            journal_seq(2),
            "a read from the undecodable position returns that row first"
        ),
        JournalEntry::Event(event) => {
            panic!("the limited read skipped the undecodable row: {event:?}")
        }
    }
}

/// The last representable append: a stream whose head sits one below
/// the ceiling still appends onto it, and the append that would leave
/// the representable range is refused as the backend's without a row
/// or a head change.
#[tokio::test]
async fn the_last_representable_append_lands_and_exhaustion_refuses_without_a_change() {
    let (_file, path) = journal_file();
    let store = EpochSqliteJournalStore::connect(&path)
        .await
        .expect("the journal store connects");

    // The last representable position but one, as one sparse row.
    let session = fixture_session("sess_ceiling_last");
    let seeded = expected_event(
        &session,
        MAX_STORED_POSITION - 1,
        None,
        1,
        observer_attached(),
    );
    store_row(&path, &session, MAX_STORED_POSITION - 1, &seeded);

    let last_expected = expected_event(
        &session,
        MAX_STORED_POSITION,
        Some(fixture_run()),
        2,
        text_delta("the last representable line"),
    );
    let last = store
        .append(
            &session,
            Some(journal_seq(MAX_STORED_POSITION - 1)),
            last_expected.run_id,
            last_expected.at,
            last_expected.payload.clone(),
        )
        .await
        .expect("the append from the last-but-one position lands");
    assert_envelope(&last, &last_expected);

    let refused = store
        .append(
            &session,
            Some(journal_seq(MAX_STORED_POSITION)),
            None,
            fixture_at(3),
            observer_attached(),
        )
        .await
        .expect_err("an append onto the exhausted head is refused");
    assert!(
        matches!(&refused, SessionStoreError::Request { .. }),
        "exhausted storage is a backend refusal, got {refused:?}"
    );
    assert_eq!(
        store.latest(&session).await.unwrap(),
        Some(journal_seq(MAX_STORED_POSITION)),
        "the head is the last representable position, unmoved by the refusal"
    );
    assert_eq!(
        read_seqs(&store, &session, 1, MAX_STORED_POSITION, usize::MAX).await,
        vec![MAX_STORED_POSITION - 1, MAX_STORED_POSITION],
        "the refusal added no row: the session holds exactly its two events"
    );
}

/// A stored maximum row: reads reach it — an upper bound past every
/// representable position narrows to include it, and a lower bound
/// past them selects nothing, so a clamped bind cannot alias it — and
/// appends at or past the ceiling answer from the head the store
/// actually read: exhaustion at the maximum, both numbers on the
/// conflict past it, and no row or head change from either refusal.
#[tokio::test]
async fn a_stored_maximum_row_answers_reads_and_refuses_appends_beyond_the_ceiling() {
    let (_file, path) = journal_file();
    let store = EpochSqliteJournalStore::connect(&path)
        .await
        .expect("the journal store connects");

    // The sparse maximum: one row at the largest position storage can
    // hold, a state no append sequence reaches in practice.
    let session = fixture_session("sess_ceiling_max");
    let max_row = expected_event(&session, MAX_STORED_POSITION, None, 1, observer_attached());
    store_row(&path, &session, MAX_STORED_POSITION, &max_row);

    assert_eq!(
        store.latest(&session).await.unwrap(),
        Some(journal_seq(MAX_STORED_POSITION)),
        "the head probe reads the boundary row"
    );
    assert_eq!(
        read_seqs(&store, &session, 1, MAX_STORED_POSITION, usize::MAX).await,
        vec![MAX_STORED_POSITION],
        "a range over the whole representable span returns the row it holds"
    );
    let narrowed = read_seqs(
        &store,
        &session,
        MAX_STORED_POSITION,
        MAX_STORED_POSITION + 1,
        usize::MAX,
    )
    .await;
    assert_eq!(
        narrowed,
        vec![MAX_STORED_POSITION],
        "an upper bound past every representable position narrows to include the row"
    );
    let past = read_seqs(
        &store,
        &session,
        MAX_STORED_POSITION + 1,
        MAX_STORED_POSITION + 5,
        usize::MAX,
    )
    .await;
    assert!(
        past.is_empty(),
        "a cursor past every representable position selects nothing, never the boundary row"
    );

    // The head matches the expectation at the ceiling: the storage is
    // exhausted, and the refusal is the backend's without an append
    // being attempted.
    let exhausted = store
        .append(
            &session,
            Some(journal_seq(MAX_STORED_POSITION)),
            Some(fixture_run()),
            fixture_at(2),
            text_delta("one append the storage cannot hold"),
        )
        .await
        .expect_err("an append at the exhausted head is refused");
    assert!(
        matches!(&exhausted, SessionStoreError::Request { .. }),
        "exhausted storage is a backend refusal, got {exhausted:?}"
    );

    // The first position past the ceiling, against the maximum head:
    // both numbers survive the conflict.
    let beyond = store
        .append(
            &session,
            Some(journal_seq(MAX_STORED_POSITION + 1)),
            Some(fixture_run()),
            fixture_at(3),
            text_delta("the first position past the ceiling"),
        )
        .await
        .expect_err("an expectation past the ceiling is refused against the maximum head");
    assert_eq!(
        beyond,
        SessionStoreError::Conflict {
            expected: Some(journal_seq(MAX_STORED_POSITION + 1)),
            actual: Some(journal_seq(MAX_STORED_POSITION)),
        }
    );

    assert_eq!(
        store.latest(&session).await.unwrap(),
        Some(journal_seq(MAX_STORED_POSITION)),
        "the refused appends moved no head"
    );
    assert_eq!(
        read_seqs(&store, &session, 1, MAX_STORED_POSITION, usize::MAX).await,
        vec![MAX_STORED_POSITION],
        "the refused appends added no row"
    );
}

/// An expectation at the ceiling answers from the head the store
/// actually read, never an assumed one: nothing for a stream it never
/// saw, and both numbers at full width against the colliding lower
/// head, a stored position a 32-bit comparison would mistake for the
/// ceiling. Exhaustion answered for every at-ceiling expectation, or
/// a comparison narrowed to 32 bits, fails here.
#[tokio::test]
async fn an_at_ceiling_expectation_conflicts_with_the_head_the_store_actually_read() {
    let (_file, path) = journal_file();
    let store = EpochSqliteJournalStore::connect(&path)
        .await
        .expect("the journal store connects");

    let unseen = fixture_session("sess_ceiling_unseen");
    let missing = store
        .append(
            &unseen,
            Some(journal_seq(MAX_STORED_POSITION)),
            Some(fixture_run()),
            fixture_at(1),
            text_delta("a writer naming the ceiling of a stream it never saw"),
        )
        .await
        .expect_err("an at-ceiling expectation against no stream is refused");
    assert_eq!(
        missing,
        SessionStoreError::Conflict {
            expected: Some(journal_seq(MAX_STORED_POSITION)),
            actual: None,
        }
    );
    assert_eq!(
        store.latest(&unseen).await.unwrap(),
        None,
        "the refused append mints nothing on a stream the store never saw"
    );

    // The colliding lower head: a sparse position below the ceiling
    // whose 32-bit narrowing is the ceiling's own, so a guard compared
    // at that width would answer exhaustion here. The conflict must
    // keep both numbers at full width, and the refusal must change
    // neither the head nor the row the stream holds.
    let low = fixture_session("sess_ceiling_low");
    let low_head = expected_event(&low, COLLIDING_LOWER_POSITION, None, 1, observer_attached());
    store_row(&path, &low, COLLIDING_LOWER_POSITION, &low_head);
    let colliding = store
        .append(
            &low,
            Some(journal_seq(MAX_STORED_POSITION)),
            None,
            fixture_at(9),
            observer_attached(),
        )
        .await
        .expect_err("an at-ceiling expectation against the colliding head is refused");
    assert_eq!(
        colliding,
        SessionStoreError::Conflict {
            expected: Some(journal_seq(MAX_STORED_POSITION)),
            actual: Some(journal_seq(COLLIDING_LOWER_POSITION)),
        }
    );
    assert_eq!(
        store.latest(&low).await.unwrap(),
        Some(journal_seq(COLLIDING_LOWER_POSITION)),
        "the refused append mints nothing: the colliding head stands"
    );
    assert_eq!(
        read_seqs(&store, &low, 1, COLLIDING_LOWER_POSITION + 1, usize::MAX).await,
        vec![COLLIDING_LOWER_POSITION],
        "the refused append added no row beside the fixture's own"
    );
}

/// The health probe beside a competing writer: a page probe answers
/// while another connection holds the database's write lock, while a
/// probe shaped as a migration must take that lock and cannot — the
/// discriminator schema equality alone cannot draw.
#[tokio::test]
async fn the_probe_answers_beside_a_held_write_transaction() {
    let (_file, path) = journal_file();
    let store = EpochSqliteJournalStore::connect(&path)
        .await
        .expect("the journal store connects");

    // The competing writer holds the database's write lock after
    // normal setup; every write path, `migrate` included, must now
    // wait on it.
    let holder = rusqlite::Connection::open(&path).expect("a fixture connection opens");
    holder
        .execute_batch("BEGIN IMMEDIATE")
        .expect("the fixture takes the database's write lock");

    store
        .ping()
        .await
        .expect("the probe answers beside a competing writer");

    holder
        .execute_batch("ROLLBACK")
        .expect("the fixture releases the database's write lock");
}
