//! Replay acceptance for the SQLite journal backend over the public path.

#[cfg(feature = "session-store-sqlite")]
use std::sync::Arc;
#[cfg(feature = "session-store-sqlite")]
use std::time::Duration;

use aura::session_store::SessionStoreError;

use aura_config::SessionStoreConfig;
use aura_config::session_store::SqliteSessionStoreConfig;
use aura_web_server::session_store::build_session_store;

#[cfg(feature = "session-store-sqlite")]
use aura::hitl::PendingApprovals;
#[cfg(feature = "session-store-sqlite")]
use aura::journal::{Cursor, JournalItem};
#[cfg(feature = "session-store-sqlite")]
use aura::runtime::{Attach, Subscription};
#[cfg(feature = "session-store-sqlite")]
use aura::session_store::{JournalEntry, JournalStore};
#[cfg(feature = "session-store-sqlite")]
use aura_events::agent::{AgentEvent, AgentEventPayload};
#[cfg(feature = "session-store-sqlite")]
use aura_events::claim::ClaimToken;
#[cfg(feature = "session-store-sqlite")]
use aura_events::run::{
    DetachCause, LifecycleEvent, Liveness, ObserverId, ObserverKind, SessionEvent,
    SessionEventPayload,
};
#[cfg(feature = "session-store-sqlite")]
use aura_events::{
    RunId, SequenceNumber, SessionEventId, SessionId, Timestamp, TokenCount, TokenUsage,
};
#[cfg(feature = "session-store-sqlite")]
use aura_web_server::types::build_runtime;
#[cfg(feature = "session-store-sqlite")]
use futures::StreamExt;

#[cfg(feature = "session-store-sqlite")]
#[tokio::test]
async fn explicit_memory_database_is_volatile() {
    let config = SessionStoreConfig::Sqlite(SqliteSessionStoreConfig {
        path: ":memory:".into(),
    });
    let session = session();
    let events = seeded_events(&session, seed_run());
    {
        let store = build_session_store(&config).await.unwrap();
        store.ping().await.unwrap();
        seed(&store.journals(), &session, &events).await;
        assert_eq!(
            store.journals().latest(&session).await.unwrap(),
            Some(seq(3))
        );
    }
    let reopened = build_session_store(&config).await.unwrap();
    assert_eq!(reopened.journals().latest(&session).await.unwrap(), None);
    assert!(
        reopened
            .journals()
            .read(&session, seq(1), seq(3), 3)
            .await
            .unwrap()
            .is_empty()
    );
}

/// How long one read of the session's stream waits.
#[cfg(feature = "session-store-sqlite")]
const READ_DEADLINE: Duration = Duration::from_secs(5);

/// The sqlite backend configuration pointing at one database file
/// under `dir`.
#[cfg(feature = "session-store-sqlite")]
fn sqlite_config(dir: &tempfile::TempDir) -> SessionStoreConfig {
    SessionStoreConfig::Sqlite(SqliteSessionStoreConfig {
        path: dir.path().join("a1-replay.db"),
    })
}

/// The fixed session the seeded run and the reopened runtime share.
#[cfg(feature = "session-store-sqlite")]
fn session() -> SessionId {
    SessionId::new("a1-replay-session").expect("a fixed non-blank session id")
}

/// The seeded run's fixed id.
#[cfg(feature = "session-store-sqlite")]
fn seed_run() -> RunId {
    "0191e8c0-2222-7000-8000-000000000001"
        .parse()
        .expect("a fixed well-formed run id")
}

/// The continuation's run id, a second run on the same session.
#[cfg(feature = "session-store-sqlite")]
fn continuation_run() -> RunId {
    "0191e8c0-2222-7000-8000-000000000002"
        .parse()
        .expect("a fixed well-formed run id")
}

/// The fixture position `n`.
#[cfg(feature = "session-store-sqlite")]
fn seq(n: u64) -> SequenceNumber {
    SequenceNumber::try_from(n).expect("a sequence number starts at 1")
}

/// The fixture stamp, so no expected event depends on the clock.
#[cfg(feature = "session-store-sqlite")]
fn at(millis: u64) -> Timestamp {
    Timestamp::from_unix_millis(millis)
}

/// The terminal event's billed tokens.
#[cfg(feature = "session-store-sqlite")]
fn usage() -> TokenUsage {
    TokenUsage {
        prompt_tokens: TokenCount::new(12),
        completion_tokens: TokenCount::new(7),
        total_tokens: TokenCount::new(19),
    }
}

#[cfg(feature = "session-store-sqlite")]
fn seeded_events(session: &SessionId, run: RunId) -> Vec<SessionEvent> {
    vec![
        SessionEvent {
            session_id: session.clone(),
            run_id: Some(run),
            id: SessionEventId::mint(),
            seq: seq(1),
            at: at(1_700_000_000_000),
            payload: SessionEventPayload::Lifecycle(LifecycleEvent::Started {
                agent: "sre".to_owned(),
                prompt: "why is checkout slow".to_owned(),
                timeout: None,
                liveness: Liveness::default(),
            }),
        },
        SessionEvent {
            session_id: session.clone(),
            run_id: Some(run),
            id: SessionEventId::mint(),
            seq: seq(2),
            at: at(1_700_000_000_001),
            payload: SessionEventPayload::Agent(AgentEvent::single_agent(
                AgentEventPayload::TextDelta {
                    content: "checkout answers from the seeded run".to_owned(),
                },
            )),
        },
        SessionEvent {
            session_id: session.clone(),
            run_id: Some(run),
            id: SessionEventId::mint(),
            seq: seq(3),
            at: at(1_700_000_000_002),
            payload: SessionEventPayload::Lifecycle(LifecycleEvent::Finished { usage: usage() }),
        },
    ]
}

#[cfg(feature = "session-store-sqlite")]
fn assert_event(actual: &SessionEvent, expected: &SessionEvent, label: &str) {
    assert_eq!(
        serde_json::to_value(actual).unwrap(),
        serde_json::to_value(expected).unwrap(),
        "{label}: the event did not match its fixture expectation"
    );
}

/// Appends each fixture event and returns the events as stored, each with
/// the id the store minted for it.
#[cfg(feature = "session-store-sqlite")]
async fn seed(
    handle: &Arc<dyn JournalStore>,
    session: &SessionId,
    events: &[SessionEvent],
) -> Vec<SessionEvent> {
    let mut expected = None;
    let mut seeded = Vec::new();
    for event in events {
        let stored = handle
            .append(
                session,
                expected,
                event.id,
                event.run_id,
                event.at,
                event.payload.clone(),
            )
            .await
            .expect("a seeded append reaches the sqlite store");
        assert_eq!(
            stored.seq, event.seq,
            "the store mints the fixture's sequence"
        );
        let event = SessionEvent {
            id: stored.id,
            ..event.clone()
        };
        assert_event(&stored, &event, "a seeded event as stored");
        expected = Some(event.seq);
        seeded.push(event);
    }
    seeded
}

#[cfg(feature = "session-store-sqlite")]
async fn next_event(subscription: &mut Subscription) -> Arc<SessionEvent> {
    let item = tokio::time::timeout(READ_DEADLINE, subscription.next())
        .await
        .expect("the session's stream stalled before every expected event arrived")
        .expect("the session's stream ended before every expected event arrived");
    match item {
        JournalItem::Recorded(event) => event,
        JournalItem::Gap { resumed_at } => {
            panic!("the replay skipped positions before {resumed_at}");
        }
        JournalItem::Unknown { seq, .. } => panic!("an entry the store cannot decode sat at {seq}"),
        JournalItem::StoreUnreadable { from } => panic!("the store could not be read from {from}"),
    }
}

#[cfg(feature = "session-store-sqlite")]
#[tokio::test]
async fn configured_factory_runtime_replays_after_reopen() {
    let dir = tempfile::tempdir().unwrap();
    let session = session();
    let seeded = {
        let store = build_session_store(&sqlite_config(&dir))
            .await
            .expect("the sqlite store opens over a fresh database file");
        let handle = store.journals();
        seed(&handle, &session, &seeded_events(&session, seed_run())).await
    };

    // The runtime serves observation only here, so no agent config is
    // needed.
    let store = build_session_store(&sqlite_config(&dir))
        .await
        .expect("the sqlite store reopens over the same database file");
    let runtime = build_runtime(
        &Arc::new(Vec::new()),
        None,
        &PendingApprovals::new(),
        None,
        &store,
    );
    let mut subscription = runtime
        .attach(&session, Attach::collecting().from(Cursor::Start))
        .await
        .expect("the runtime attaches to the stored session");

    for expected in &seeded {
        let event = next_event(&mut subscription).await;
        assert_eq!(event.seq, expected.seq, "the replay keeps the seeded order");
        assert_event(&event, expected, "a seeded event replayed after the reopen");
    }

    // This process has not opened the session before and its journal holds
    // events, so its opening journals a reset of the session's observers
    // first.
    let reset = next_event(&mut subscription).await;
    assert_eq!(
        reset.seq,
        seq(4),
        "the reset lands at the stored head plus one"
    );
    assert_eq!(reset.run_id, None, "the reset belongs to no run");
    assert!(
        matches!(
            reset.payload,
            SessionEventPayload::Lifecycle(LifecycleEvent::ObserversReset)
        ),
        "expected the observers' reset at seq 4, got {:?}",
        reset.payload
    );

    // The attach's clock and observer id are the runtime's. Everything
    // else is the session's stream shape.
    let attached = next_event(&mut subscription).await;
    assert_eq!(attached.seq, seq(5), "the attach lands after the reset");
    assert_eq!(
        attached.session_id, session,
        "the attach stays on the same session"
    );
    assert_eq!(attached.run_id, None, "the attach belongs to no run");
    let observer = match &attached.payload {
        SessionEventPayload::Lifecycle(LifecycleEvent::ObserverAttached { observer, .. }) => {
            observer.clone()
        }
        other => panic!("expected the observer's attach at seq 5, got {other:?}"),
    };
    assert_eq!(observer.kind, ObserverKind::Collecting);
    assert!(!observer.presence);

    // The detach is awaited before the drain, so the head is exact once
    // the runtime lets the session go.
    tokio::time::timeout(READ_DEADLINE, subscription.detach())
        .await
        .expect("the observer's detach never reached the session's stream");
    runtime.drain(Duration::ZERO).await;
    let head = store
        .journals()
        .latest(&session)
        .await
        .expect("the store still reads the session's head")
        .expect("the runtime's attach and detach reached the store");
    assert_eq!(
        head,
        seq(6),
        "the head is the seeded three plus the reset, the attach and the detach"
    );

    drop(store);
    drop(runtime);

    let reopened = build_session_store(&sqlite_config(&dir))
        .await
        .expect("the sqlite store reopens a third time over the same file");
    let handle = reopened.journals();
    let continuation = SessionEvent {
        session_id: session.clone(),
        run_id: Some(continuation_run()),
        id: SessionEventId::mint(),
        seq: seq(7),
        at: at(1_700_000_000_003),
        payload: SessionEventPayload::Lifecycle(LifecycleEvent::Started {
            agent: "sre".to_owned(),
            prompt: "the session continues after the restart".to_owned(),
            timeout: None,
            liveness: Liveness::default(),
        }),
    };
    let stored = handle
        .append(
            &session,
            Some(head),
            SessionEventId::mint(),
            continuation.run_id,
            continuation.at,
            continuation.payload.clone(),
        )
        .await
        .expect("the append continues the stream at the captured head");
    assert_eq!(
        stored.seq,
        seq(7),
        "the continuation lands at the head plus one"
    );
    let continuation = SessionEvent {
        id: stored.id,
        ..continuation
    };
    assert_event(&stored, &continuation, "the continuation event as stored");

    let entries = handle
        .read(&session, seq(1), seq(7), 64)
        .await
        .expect("the reopened store replays the whole session");
    assert_eq!(
        entries.len(),
        7,
        "the stream holds exactly the seven events"
    );
    let mut expected_seq = SequenceNumber::FIRST;
    for entry in &entries {
        assert_eq!(
            entry.seq(),
            expected_seq,
            "the stream stays dense across the reopen"
        );
        expected_seq = expected_seq.next();
    }
    assert_eq!(
        expected_seq,
        seq(8),
        "the seven events run from 1 through 7 with no gap"
    );

    for (entry, expected) in entries.iter().zip(&seeded) {
        let JournalEntry::Event(event) = entry else {
            panic!(
                "a seeded event came back undecodable at position {}",
                entry.seq()
            )
        };
        assert_event(event, expected, "a seeded event after both reopens");
    }

    let JournalEntry::Event(persisted_reset) = &entries[3] else {
        panic!("the reset came back undecodable at seq 4");
    };
    assert_event(persisted_reset, &reset, "the reset the runtime appended");

    let JournalEntry::Event(persisted_attach) = &entries[4] else {
        panic!("the attach event came back undecodable at seq 5");
    };
    assert_event(
        persisted_attach,
        &attached,
        "the attach event the runtime appended",
    );

    let JournalEntry::Event(persisted_detach) = &entries[5] else {
        panic!("the detach event came back undecodable at seq 6");
    };
    assert_eq!(persisted_detach.seq, seq(6));
    assert_eq!(persisted_detach.session_id, session);
    assert_eq!(
        persisted_detach.run_id, None,
        "the detach belongs to no run"
    );
    match &persisted_detach.payload {
        SessionEventPayload::Lifecycle(LifecycleEvent::ObserverDetached {
            observer: gone,
            because,
        }) => {
            assert_eq!(gone, &observer, "the same observer leaves as arrived");
            assert_eq!(*because, DetachCause::Released);
        }
        other => panic!("expected the observer's detach at seq 6, got {other:?}"),
    }

    let JournalEntry::Event(persisted_last) = &entries[6] else {
        panic!("the continuation event came back undecodable at seq 7");
    };
    assert_event(
        persisted_last,
        &continuation,
        "the continuation event after the reopen",
    );
}

/// A short name for the given event, as the restart tests compare them.
#[cfg(feature = "session-store-sqlite")]
fn kind(event: &SessionEvent) -> &'static str {
    match &event.payload {
        SessionEventPayload::Lifecycle(LifecycleEvent::ObserverAttached { .. }) => {
            "observer_attached"
        }
        SessionEventPayload::Lifecycle(LifecycleEvent::ObserverDetached { .. }) => {
            "observer_detached"
        }
        SessionEventPayload::Lifecycle(LifecycleEvent::ObserversReset) => "observers_reset",
        _ => "other",
    }
}

#[cfg(feature = "session-store-sqlite")]
fn kinds(events: &[Arc<SessionEvent>]) -> Vec<&'static str> {
    events.iter().map(|event| kind(event)).collect()
}

/// The holders of the session's claim as a reader folds them from the given
/// events alone: each claiming attach joins, each detach leaves, and a reset
/// leaves none.
#[cfg(feature = "session-store-sqlite")]
fn claim_holders_folded_from(events: &[Arc<SessionEvent>]) -> Vec<ObserverId> {
    let mut holders = Vec::new();
    for event in events {
        let SessionEventPayload::Lifecycle(lifecycle) = &event.payload else {
            continue;
        };
        match lifecycle {
            LifecycleEvent::ObserverAttached { observer, .. }
                if observer.kind == ObserverKind::Claiming =>
            {
                holders.push(observer.id.clone());
            }
            LifecycleEvent::ObserverDetached { observer, .. } => {
                holders.retain(|holder| *holder != observer.id);
            }
            LifecycleEvent::ObserversReset => holders.clear(),
            _ => {}
        }
    }
    holders
}

/// The session's whole journal as a new connection to the database file
/// reads it.
#[cfg(feature = "session-store-sqlite")]
async fn journal_from_a_new_connection(
    dir: &tempfile::TempDir,
    session: &SessionId,
) -> Vec<Arc<SessionEvent>> {
    let store = build_session_store(&sqlite_config(dir))
        .await
        .expect("the sqlite store opens over the same database file");
    let journals = store.journals();
    let newest = journals
        .latest(session)
        .await
        .expect("the store reads the session's head")
        .expect("the session's journal holds events");
    journals
        .read(session, SequenceNumber::FIRST, newest, 64)
        .await
        .expect("the store reads the session's journal")
        .into_iter()
        .map(|entry| match entry {
            JournalEntry::Event(event) => event,
            other => panic!("an entry the store cannot decode sat at {}", other.seq()),
        })
        .collect()
}

/// A runtime over a new connection to the database file, as a server
/// process builds one, with no agent config. Its run store is the new
/// connection's, in memory as on every backend.
#[cfg(feature = "session-store-sqlite")]
async fn process_over_the_file(
    dir: &tempfile::TempDir,
) -> (
    Arc<dyn aura_web_server::session_store::SessionStore>,
    Arc<aura::runtime::AgentRuntime>,
) {
    let store = build_session_store(&sqlite_config(dir))
        .await
        .expect("the sqlite store opens over the database file");
    let runtime = build_runtime(
        &Arc::new(Vec::new()),
        None,
        &PendingApprovals::new(),
        None,
        &store,
    );
    (store, runtime)
}

/// A process that claims the given session and then stops without warning,
/// and the holder of its claim. It writes no detach: its runtime goes before
/// the claim's subscription, so the subscription's drop finds no runtime to
/// write one through, as a process that stopped writes none. Its connection
/// to the database file is closed once it is gone.
#[cfg(feature = "session-store-sqlite")]
async fn claim_and_stop_without_warning(
    dir: &tempfile::TempDir,
    session: &SessionId,
) -> ObserverId {
    let (store, runtime) = process_over_the_file(dir).await;
    let connection = Arc::downgrade(&store.journals());
    let claim = runtime
        .attach(session, Attach::claiming(ClaimToken::mint()))
        .await
        .expect("the claim on a fresh session is granted");
    let holder = claim.observer().id.clone();

    drop(runtime);
    drop(claim);
    drop(store);
    assert!(
        connection.upgrade().is_none(),
        "the stopped process still holds its connection to the database file"
    );
    holder
}

/// A process that stops while a client holds a session's claim writes no
/// detach. The process started after it, over a new connection to the same
/// database file, journals a reset before its own first write, so the
/// journal alone folds to the new claim's holder, and the new claim is
/// granted.
#[cfg(feature = "session-store-sqlite")]
#[tokio::test]
async fn a_restarted_runtime_journals_that_no_earlier_observer_is_attached() {
    let dir = tempfile::tempdir().unwrap();
    let session = session();
    let holder_before_restart = claim_and_stop_without_warning(&dir, &session).await;

    let (_store, after_restart) = process_over_the_file(&dir).await;
    let claim_after_restart = after_restart
        .attach(&session, Attach::claiming(ClaimToken::mint()))
        .await
        .expect("the claim is granted");
    let holder_after_restart = claim_after_restart.observer().id.clone();
    assert_eq!(
        after_restart.claimant(&session).as_ref(),
        Some(&holder_after_restart)
    );

    let events = journal_from_a_new_connection(&dir, &session).await;
    assert_eq!(
        kinds(&events),
        ["observer_attached", "observers_reset", "observer_attached"]
    );
    assert_eq!(events[1].run_id, None, "the reset names no run");
    assert_eq!(
        claim_holders_folded_from(&events[..1]),
        [holder_before_restart],
        "the journal folds to the stopped process's claim before the reset"
    );
    assert_eq!(
        claim_holders_folded_from(&events),
        [holder_after_restart],
        "the journal alone folds to the claim held after the restart"
    );
    drop(claim_after_restart);
}

/// A session the restarted process opened, journaling its reset, and then
/// let go, is opened again with no second reset: this process journaled its
/// own detaches.
#[cfg(feature = "session-store-sqlite")]
#[tokio::test]
async fn a_second_opening_after_the_session_is_let_go_journals_no_second_reset() {
    let dir = tempfile::tempdir().unwrap();
    let session = session();
    claim_and_stop_without_warning(&dir, &session).await;

    let (_store, after_restart) = process_over_the_file(&dir).await;
    let first_claim = after_restart
        .attach(&session, Attach::claiming(ClaimToken::mint()))
        .await
        .expect("the claim is granted");
    tokio::time::timeout(READ_DEADLINE, first_claim.detach())
        .await
        .expect("the claim's detach never reached the session's stream");
    tokio::time::timeout(READ_DEADLINE, async {
        while after_restart.observer_counts(&session).is_some() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the runtime never let the session go");
    let second_claim = after_restart
        .attach(&session, Attach::claiming(ClaimToken::mint()))
        .await
        .expect("the second claim is granted");
    let holder = second_claim.observer().id.clone();

    let events = journal_from_a_new_connection(&dir, &session).await;
    assert_eq!(
        kinds(&events),
        [
            "observer_attached",
            "observers_reset",
            "observer_attached",
            "observer_detached",
            "observer_attached"
        ]
    );
    assert_eq!(claim_holders_folded_from(&events), [holder]);
    drop(second_claim);
}

/// The path could never open, so a factory that tried the filesystem
/// would answer a connection error instead.
#[cfg(not(feature = "session-store-sqlite"))]
#[tokio::test]
async fn feature_off_factory_refuses_the_sqlite_backend() {
    let config = SessionStoreConfig::Sqlite(SqliteSessionStoreConfig {
        path: "/nonexistent-dir/a1-feature-off.db".into(),
    });
    match build_session_store(&config).await {
        Err(SessionStoreError::BackendUnavailable { backend, feature }) => {
            assert_eq!(backend, "sqlite");
            assert_eq!(feature, "session-store-sqlite");
        }
        Err(other) => panic!("expected BackendUnavailable, got {other:?}"),
        Ok(_) => panic!("the factory opened a sqlite store this binary cannot carry"),
    }
}

/// Two processes over one database file, both running. The first claims the
/// session, then the second opens it, journaling its reset and its own claim.
/// The first process's next write to the session meets the second's events,
/// so the store refuses it with a conflict: the first process no longer owns
/// the session. It refuses every later attach with that conflict, its open
/// claim reads its own event and then word that the store cannot be read,
/// and it writes nothing more, its claim's detach included. The second
/// process goes on owning the session.
#[cfg(feature = "session-store-sqlite")]
#[tokio::test]
async fn a_second_writer_on_the_file_ends_the_first_processs_ownership() {
    let dir = tempfile::tempdir().unwrap();
    let session = session();
    let (_first_store, first_process) = process_over_the_file(&dir).await;
    let mut first_claim = first_process
        .attach(&session, Attach::claiming(ClaimToken::mint()))
        .await
        .expect("the first process's claim on a fresh session is granted");

    let (_second_store, second_process) = process_over_the_file(&dir).await;
    let second_claim = second_process
        .attach(&session, Attach::claiming(ClaimToken::mint()))
        .await
        .expect("the second process's claim is granted after its reset");

    let refused = first_process
        .attach(&session, Attach::collecting())
        .await
        .err();
    assert!(
        matches!(
            refused,
            Some(aura::runtime::AttachError::Store(
                SessionStoreError::Conflict { .. }
            ))
        ),
        "the first process's attach was not refused with the conflict: {refused:?}"
    );
    let refused_again = first_process
        .attach(&session, Attach::collecting())
        .await
        .err();
    assert!(
        matches!(
            refused_again,
            Some(aura::runtime::AttachError::Store(
                SessionStoreError::Conflict { .. }
            ))
        ),
        "a later attach on the first process was not refused with the conflict: {refused_again:?}"
    );

    let first_claims_event = next_event(&mut first_claim).await;
    assert_eq!(kind(&first_claims_event), "observer_attached");
    let after_the_conflict = tokio::time::timeout(READ_DEADLINE, first_claim.next())
        .await
        .expect("the first process's claim stalled after its own event");
    assert!(
        matches!(
            after_the_conflict,
            Some(JournalItem::StoreUnreadable { .. })
        ),
        "the first process's claim read on past the conflict: {after_the_conflict:?}"
    );
    drop(first_claim);
    tokio::time::timeout(READ_DEADLINE, async {
        while first_process.observer_counts(&session).is_some() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the first process never let the session go");

    let second_holder = second_claim.observer().id.clone();
    assert_eq!(
        second_process.claimant(&session).as_ref(),
        Some(&second_holder)
    );
    tokio::time::timeout(READ_DEADLINE, second_claim.detach())
        .await
        .expect("the second process's detach never reached the session's stream");

    let events = journal_from_a_new_connection(&dir, &session).await;
    assert_eq!(
        kinds(&events),
        [
            "observer_attached",
            "observers_reset",
            "observer_attached",
            "observer_detached"
        ],
        "the first process wrote to the session after the conflict"
    );
    assert!(
        matches!(
            &events[3].payload,
            SessionEventPayload::Lifecycle(LifecycleEvent::ObserverDetached { observer, .. })
                if observer.id == second_holder
        ),
        "the last detach is not the second process's"
    );
}
