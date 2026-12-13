//! Tests for the SQLite journal adapter.

use std::time::Duration;

use aura::session_store::STORED_EVENT_VERSION;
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
fn lock_timeout_maps_to_recoverable_not_conflict() {
    let mapped = map_append_error(AppendError::LockTimeout(Duration::from_secs(5)));
    assert!(
        matches!(mapped, SessionStoreError::Recoverable(_)),
        "{mapped:?}"
    );
    assert!(mapped.can_land_later());
}

/// A driver failure that is not one SQLite reports is the driver refusing
/// the request itself, which a later try sends again.
#[test]
fn a_driver_failure_sqlite_did_not_report_maps_to_request() {
    let backend_fault = SqliteStreamsError::Connection(rusqlite::Error::InvalidQuery);
    let mapped = map_append_error(AppendError::Backend(backend_fault));
    assert!(matches!(mapped, SessionStoreError::Request { .. }));
}

/// The failure SQLite reports with the given result code.
fn sqlite_failure(code: std::os::raw::c_int) -> SqliteStreamsError {
    SqliteStreamsError::Connection(rusqlite::Error::SqliteFailure(
        rusqlite::ffi::Error::new(code),
        None,
    ))
}

/// Each SQLite result code is classed by whether a later try can get past
/// it, the same on the append path and the read path.
#[test]
fn sqlite_failures_are_classed_by_whether_a_later_try_can_pass() {
    use rusqlite::ffi;
    let classes = [
        (ffi::SQLITE_PERM, true),
        (ffi::SQLITE_READONLY, true),
        (ffi::SQLITE_FULL, true),
        (ffi::SQLITE_CANTOPEN, true),
        (ffi::SQLITE_IOERR, true),
        (ffi::SQLITE_BUSY, true),
        (ffi::SQLITE_LOCKED, true),
        (ffi::SQLITE_ABORT, true),
        (ffi::SQLITE_NOMEM, true),
        (ffi::SQLITE_INTERRUPT, true),
        (ffi::SQLITE_NOTFOUND, false),
        (ffi::SQLITE_PROTOCOL, true),
        (ffi::SQLITE_SCHEMA, true),
        (ffi::SQLITE_MISMATCH, false),
        (ffi::SQLITE_NOLFS, false),
        (ffi::SQLITE_AUTH, false),
        (ffi::SQLITE_RANGE, false),
        (ffi::SQLITE_ERROR, false),
        (ffi::SQLITE_ERROR_RETRY, true),
        (ffi::SQLITE_READONLY_DBMOVED, false),
        (ffi::SQLITE_CORRUPT, false),
        (ffi::SQLITE_NOTADB, false),
        (ffi::SQLITE_TOOBIG, false),
        (ffi::SQLITE_CONSTRAINT, false),
        (ffi::SQLITE_MISUSE, false),
        (ffi::SQLITE_INTERNAL, false),
    ];
    for (code, can_pass) in classes {
        for mapped in [
            map_append_error(AppendError::Backend(sqlite_failure(code))),
            map_load_error(sqlite_failure(code)),
        ] {
            assert_eq!(mapped.can_land_later(), can_pass, "code {code}: {mapped:?}");
            if can_pass {
                assert!(
                    matches!(mapped, SessionStoreError::Recoverable(_)),
                    "{mapped:?}"
                );
            } else {
                assert!(
                    matches!(mapped, SessionStoreError::Request { .. }),
                    "{mapped:?}"
                );
            }
        }
    }
}

/// A recoverable refusal keeps Epoch's own error, and its message is that
/// error's.
#[test]
fn a_recoverable_refusal_keeps_the_backends_message() {
    let mapped = map_append_error(AppendError::Backend(sqlite_failure(
        rusqlite::ffi::SQLITE_FULL,
    )));
    let backend_message = sqlite_failure(rusqlite::ffi::SQLITE_FULL).to_string();
    match &mapped {
        SessionStoreError::Recoverable(fault) => assert_eq!(fault.to_string(), backend_message),
        other => panic!("not recoverable: {other:?}"),
    }
    assert!(mapped.to_string().ends_with(&backend_message), "{mapped}");
}

/// On the read path, a lock wait that ran out of time is recoverable, and an
/// event that does not decode is a decode failure.
#[test]
fn read_failures_are_classed_like_append_failures() {
    let timed_out = map_load_error(SqliteStreamsError::LockTimeout(Duration::from_secs(5)));
    assert!(
        matches!(timed_out, SessionStoreError::Recoverable(_)),
        "{timed_out:?}"
    );
    let undecodable = serde_json::from_str::<Value>("not json").expect_err("not JSON");
    let decoded = map_load_error(SqliteStreamsError::Serialization(undecodable));
    assert!(
        matches!(decoded, SessionStoreError::Decode { .. }),
        "{decoded:?}"
    );
}

/// An event that does not encode is a failed request on the append path: a
/// later try encodes the same event.
#[test]
fn an_event_that_does_not_encode_maps_to_request() {
    let unencodable = serde_json::from_str::<Value>("not json").expect_err("not JSON");
    let mapped = map_append_error(AppendError::Backend(SqliteStreamsError::Serialization(
        unencodable,
    )));
    assert!(
        matches!(mapped, SessionStoreError::Request { .. }),
        "{mapped:?}"
    );
}

/// A journal file that is there but cannot be written fails the connect.
/// SQLite would open it read-only and refuse every write.
#[cfg(unix)]
#[tokio::test]
async fn a_journal_file_that_is_read_only_at_start_fails_the_connect() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().expect("a temp dir");
    let path = dir.path().join("journal.db");
    drop(
        EpochSqliteJournalStore::connect(&path)
            .await
            .expect("a writable file connects"),
    );
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o444))
        .expect("the file is made read-only");
    // A process that may write any file, such as root, still opens it for
    // writing, so the file is not read-only to it.
    if std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(&path)
        .is_ok()
    {
        eprintln!(
            "skipped: this process can open a 0444 file for writing, so it cannot \
             make a journal file read-only"
        );
        return;
    }

    let refused = EpochSqliteJournalStore::connect(&path).await;

    assert!(
        matches!(refused, Err(SessionStoreError::Connect { .. })),
        "{:?}",
        refused.err()
    );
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
    // Epoch surfaces a non-JSON payload as a serialization fault, so it
    // maps to a decode error.
    let not_json = serde_json::from_str::<Value>("not json").unwrap_err();
    let mapped = map_load_error(SqliteStreamsError::Serialization(not_json));
    assert!(matches!(mapped, SessionStoreError::Decode { .. }));
}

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
        claim_token_hash: None,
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
        id: SessionEventId::mint(),
        seq: journal_seq(seq),
        at: fixture_at(at),
        payload,
    }
}

fn fixture_events(session: &SessionId) -> Vec<SessionEvent> {
    let run = Some(fixture_run());
    vec![
        expected_event(session, 1, run, 1, started("why is checkout slow")),
        expected_event(session, 2, run, 2, text_delta("line one")),
        expected_event(session, 3, None, 3, observer_attached()),
    ]
}

/// A fresh database file and its path, held together so the file
/// outlives the stores opened over it.
fn journal_file() -> (tempfile::NamedTempFile, std::path::PathBuf) {
    let file = tempfile::NamedTempFile::new().expect("a fresh temp file");
    let path = file.path().to_path_buf();
    (file, path)
}

async fn append_all(store: &EpochSqliteJournalStore, session: &SessionId, events: &[SessionEvent]) {
    for (index, event) in events.iter().enumerate() {
        let expected = index.checked_sub(1).map(|previous| events[previous].seq);
        let stored = store
            .append(
                session,
                expected,
                event.id,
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

fn stored_event(entry: &JournalEntry) -> &SessionEvent {
    match entry {
        JournalEntry::Event(event) => event,
        JournalEntry::Undecodable { seq, .. } => {
            panic!("an ordinary journal row must decode, at seq {seq}")
        }
    }
}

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
            SessionEventId::mint(),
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
            SessionEventId::mint(),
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
            SessionEventId::mint(),
            Some(fixture_run()),
            fixture_at(4),
            text_delta("after the refusals"),
        )
        .await
        .expect("the honest append lands where the head stands");
    assert_eq!(fourth.seq, journal_seq(4));
}

#[tokio::test]
async fn independent_writers_racing_one_head_commit_exactly_one_event() {
    let (_file, path) = journal_file();
    let first = EpochSqliteJournalStore::connect(&path).await.unwrap();
    let second = EpochSqliteJournalStore::connect(&path).await.unwrap();
    let session = fixture_session("sess_competing_writers");
    append_all(&first, &session, &fixture_events(&session)).await;
    let barrier = tokio::sync::Barrier::new(2);

    let (left, right) = tokio::join!(
        async {
            barrier.wait().await;
            first
                .append(
                    &session,
                    Some(journal_seq(3)),
                    SessionEventId::mint(),
                    Some(fixture_run()),
                    fixture_at(4),
                    text_delta("first writer"),
                )
                .await
        },
        async {
            barrier.wait().await;
            second
                .append(
                    &session,
                    Some(journal_seq(3)),
                    SessionEventId::mint(),
                    Some(fixture_run()),
                    fixture_at(5),
                    text_delta("second writer"),
                )
                .await
        },
    );
    let (winner, loser) = match (left, right) {
        (Ok(event), Err(error)) | (Err(error), Ok(event)) => (event, error),
        results => panic!("expected one committed event and one conflict, got {results:?}"),
    };
    assert_eq!(winner.seq, journal_seq(4));
    assert_eq!(
        loser,
        SessionStoreError::Conflict {
            expected: Some(journal_seq(3)),
            actual: Some(journal_seq(4)),
        }
    );
    for store in [&first, &second] {
        assert_eq!(store.latest(&session).await.unwrap(), Some(journal_seq(4)));
        let entries = store
            .read(&session, journal_seq(1), journal_seq(9), usize::MAX)
            .await
            .unwrap();
        assert_eq!(entries.len(), 4);
        assert_eq!(
            entries
                .iter()
                .map(|entry| entry.seq().get())
                .collect::<Vec<_>>(),
            vec![1, 2, 3, 4]
        );
        assert_envelope(stored_event(&entries[3]), &winner);
    }
}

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
            SessionEventId::mint(),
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
            SessionEventId::mint(),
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
async fn a_session_id_at_the_character_bound_supports_journal_operations() {
    let (_file, path) = journal_file();
    let store = EpochSqliteJournalStore::connect(&path)
        .await
        .expect("the journal store connects");

    let sibling = SessionId::new("é".repeat(SessionId::MAX_CHARS)).unwrap();
    assert!(
        read_seqs(&store, &sibling, 1, 9, usize::MAX)
            .await
            .is_empty()
    );
    assert_eq!(store.latest(&sibling).await.unwrap(), None);

    let first = store
        .append(
            &sibling,
            None,
            SessionEventId::mint(),
            Some(fixture_run()),
            fixture_at(2),
            text_delta("the sibling's own line"),
        )
        .await
        .expect("a key at the bound appends");
    assert_eq!(first.seq, journal_seq(1));

    assert_eq!(read_seqs(&store, &sibling, 1, 9, usize::MAX).await, vec![1]);
    let second = store
        .append(
            &sibling,
            Some(journal_seq(1)),
            SessionEventId::mint(),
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

/// The largest position SQLite storage can hold.
const MAX_STORED_POSITION: u64 = i64::MAX as u64;

/// `u32::MAX` as a stored position.
const COLLIDING_LOWER_POSITION: u64 = u32::MAX as u64;

/// A JSON fixture record.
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

/// Insert one stored row directly, at a position the append path
/// cannot reach.
fn store_row(path: &Path, session: &SessionId, position: u64, event: &SessionEvent) {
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
                stored_json_from_event(event)
                    .expect("the fixture envelope serializes")
                    .to_string(),
                "{}",
            ],
        )
        .expect("the fixture row lands");
}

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
    // Nothing in the record names a stream, so the stream key must
    // travel with the append call.
    record.get_id();
}

/// Nested unknowns decode as `Unknown`, so the fixture puts its
/// unknown in the payload's kind alone.
#[tokio::test]
async fn an_undecodable_row_returns_in_place_with_its_json_and_the_read_continues() {
    let (_file, path) = journal_file();
    let store = EpochSqliteJournalStore::connect(&path)
        .await
        .expect("the journal store connects");

    // A second stream handle whose record type accepts any JSON, so
    // its appends leave rows this binary cannot decode.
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
            SessionEventId::mint(),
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
            SessionEventId::mint(),
            third.run_id,
            third.at,
            third.payload.clone(),
        )
        .await
        .expect("the suffix append lands behind the foreign row");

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

#[tokio::test]
async fn an_appended_event_is_stored_at_the_current_version() {
    let (_file, path) = journal_file();
    let store = EpochSqliteJournalStore::connect(&path)
        .await
        .expect("the journal store connects");
    let session = fixture_session("sess_version");

    store
        .append(
            &session,
            None,
            SessionEventId::mint(),
            Some(fixture_run()),
            fixture_at(1),
            started("a prompt"),
        )
        .await
        .expect("the append lands");

    let event_data: String = rusqlite::Connection::open(&path)
        .expect("a fixture connection opens")
        .query_row(
            "SELECT event_data FROM stream_events WHERE stream_key = ?1",
            [session.to_string()],
            |row| row.get(0),
        )
        .expect("the appended row is there");
    let stored: Value = serde_json::from_str(&event_data).expect("the stored row is JSON");
    assert_eq!(stored["version"], STORED_EVENT_VERSION);
}

/// A row as this store wrote it before events had ids: the event's JSON
/// with no `version` and no `id`.
#[tokio::test]
async fn a_row_stored_before_events_had_ids_reads_with_the_same_id_every_time() {
    let (_file, path) = journal_file();
    let store = EpochSqliteJournalStore::connect(&path)
        .await
        .expect("the journal store connects");
    let loose = SqliteEventStreams::<String, LooseRecord>::open(&path, JOURNAL_CATEGORY)
        .await
        .expect("the loose writer opens the same file");
    let session = fixture_session("sess_before_ids");
    let event = expected_event(
        &session,
        1,
        Some(fixture_run()),
        1,
        started("a prompt stored before ids"),
    );
    let mut row = serde_json::to_value(&event).expect("a session event serializes");
    row.as_object_mut()
        .expect("a session event is a JSON object")
        .remove("id");
    loose
        .append(
            ExpectedVersion::NoStream,
            &session.to_string(),
            &EventBatch::new(vec![LooseRecord(row)]).expect("a single record is nonempty"),
        )
        .await
        .expect("the row lands");

    let mut ids = Vec::new();
    for _ in 0..2 {
        let entries = store
            .read(&session, journal_seq(1), journal_seq(1), usize::MAX)
            .await
            .expect("the page read succeeds");
        let read = stored_event(&entries[0]);
        assert_envelope(read, &event);
        ids.push(read.id);
    }
    assert_eq!(ids[0], ids[1], "each read gives the row the same id");

    let next = store
        .append(
            &session,
            Some(journal_seq(1)),
            SessionEventId::mint(),
            Some(fixture_run()),
            fixture_at(2),
            text_delta("after the old row"),
        )
        .await
        .expect("an append after the old row lands");
    assert_eq!(next.seq, journal_seq(2));
}

#[tokio::test]
async fn undecodable_rows_keep_their_stored_positions_across_gaps() {
    let (_file, path) = journal_file();
    let store = EpochSqliteJournalStore::connect(&path).await.unwrap();
    let session = fixture_session("sess_sparse");
    for position in [5, MAX_STORED_POSITION] {
        let event = expected_event(&session, position, None, 1, observer_attached());
        store_row(&path, &session, position, &event);
    }
    rusqlite::Connection::open(&path)
        .unwrap()
        .execute(
            "UPDATE stream_events SET event_data = '{}' WHERE stream_key = ?1",
            [session.to_string()],
        )
        .unwrap();

    let entries = store
        .read(&session, journal_seq(1), journal_seq(u64::MAX), usize::MAX)
        .await
        .unwrap();
    assert_eq!(entries.len(), 2);
    for (entry, position) in entries.iter().zip([5, MAX_STORED_POSITION]) {
        assert!(
            matches!(entry, JournalEntry::Undecodable { seq, .. } if *seq == journal_seq(position))
        );
    }
}

#[tokio::test]
async fn the_last_representable_append_lands_and_exhaustion_refuses_without_a_change() {
    let (_file, path) = journal_file();
    let store = EpochSqliteJournalStore::connect(&path)
        .await
        .expect("the journal store connects");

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
            SessionEventId::mint(),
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
            SessionEventId::mint(),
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

#[tokio::test]
async fn a_stored_maximum_row_answers_reads_and_refuses_appends_beyond_the_ceiling() {
    let (_file, path) = journal_file();
    let store = EpochSqliteJournalStore::connect(&path)
        .await
        .expect("the journal store connects");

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

    let exhausted = store
        .append(
            &session,
            Some(journal_seq(MAX_STORED_POSITION)),
            SessionEventId::mint(),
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

    let beyond = store
        .append(
            &session,
            Some(journal_seq(MAX_STORED_POSITION + 1)),
            SessionEventId::mint(),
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

/// The colliding head equals the ceiling at 32 bits, so the conflict
/// must compare at full width.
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
            SessionEventId::mint(),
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

    let low = fixture_session("sess_ceiling_low");
    let low_head = expected_event(&low, COLLIDING_LOWER_POSITION, None, 1, observer_attached());
    store_row(&path, &low, COLLIDING_LOWER_POSITION, &low_head);
    let colliding = store
        .append(
            &low,
            Some(journal_seq(MAX_STORED_POSITION)),
            SessionEventId::mint(),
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

#[tokio::test]
async fn the_probe_answers_beside_a_held_write_transaction() {
    let (_file, path) = journal_file();
    let store = EpochSqliteJournalStore::connect(&path)
        .await
        .expect("the journal store connects");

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
