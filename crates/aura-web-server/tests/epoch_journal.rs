//! Replay acceptance for the SQLite journal backend over the public
//! path: the factory built from the sqlite session-store
//! configuration, the production runtime over the store it hands out,
//! and a session whose seeded events replay exactly after the store is
//! closed and reopened, with the runtime's own attach continuing the
//! stream densely past the seeded terminal event.
//!
//! The replay oracle needs the crate's `session-store-sqlite` feature;
//! the factory-rejection test runs without it, so only the
//! SQLite-dependent imports and tests are gated and the file compiles
//! in both feature states.

#[cfg(feature = "session-store-sqlite")]
use std::sync::Arc;
#[cfg(feature = "session-store-sqlite")]
use std::time::Duration;

#[cfg(not(feature = "session-store-sqlite"))]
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
use aura_events::run::{
    DetachCause, LifecycleEvent, Liveness, ObserverKind, SessionEvent, SessionEventPayload,
};
#[cfg(feature = "session-store-sqlite")]
use aura_events::{RunId, SequenceNumber, SessionId, Timestamp, TokenCount, TokenUsage};
#[cfg(feature = "session-store-sqlite")]
use aura_web_server::types::build_runtime;
#[cfg(feature = "session-store-sqlite")]
use futures::StreamExt;

#[cfg(feature = "session-store-sqlite")]
#[tokio::test]
async fn explicit_memory_database_is_volatile() {
    let config = SessionStoreConfig::Sqlite(SqliteSessionStoreConfig {
        path: ":memory:".to_owned(),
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
        path: dir
            .path()
            .join("a1-replay.db")
            .to_string_lossy()
            .into_owned(),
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

/// The continuation's fixed run id: a new run on the same session.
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

/// One seeded run: `Started` at 1, a content delta at 2, and the
/// `Finished` terminal at 3.
#[cfg(feature = "session-store-sqlite")]
fn seeded_events(session: &SessionId, run: RunId) -> Vec<SessionEvent> {
    vec![
        SessionEvent {
            session_id: session.clone(),
            run_id: Some(run),
            seq: seq(1),
            at: at(1_700_000_000_000),
            payload: SessionEventPayload::Lifecycle(LifecycleEvent::Started {
                agent: "sre".to_owned(),
                prompt: "why is checkout slow".to_owned(),
                timeout: None,
                liveness: Liveness::default(),
                continues: None,
            }),
        },
        SessionEvent {
            session_id: session.clone(),
            run_id: Some(run),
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
            seq: seq(3),
            at: at(1_700_000_000_002),
            payload: SessionEventPayload::Lifecycle(LifecycleEvent::Finished { usage: usage() }),
        },
    ]
}

/// Whole-event equality against a fixture expectation: every field of
/// the event under test, the store-minted position included, compares
/// through the event's serialized form.
#[cfg(feature = "session-store-sqlite")]
fn assert_event(actual: &SessionEvent, expected: &SessionEvent, label: &str) {
    assert_eq!(
        serde_json::to_value(actual).unwrap(),
        serde_json::to_value(expected).unwrap(),
        "{label}: the event did not match its fixture expectation"
    );
}

/// Stores the fixture events through the store's journal handle. Each
/// append expects the previous fixture position, so the store's own
/// minting is compared against the fixture's dense sequence, never
/// against an earlier append's return.
#[cfg(feature = "session-store-sqlite")]
async fn seed(handle: &Arc<dyn JournalStore>, session: &SessionId, events: &[SessionEvent]) {
    let mut expected = None;
    for event in events {
        let stored = handle
            .append(
                session,
                expected,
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
        assert_event(&stored, event, "a seeded event as stored");
        expected = Some(event.seq);
    }
}

/// Reads the subscription's next item as a stored event. A gap, an
/// entry the store cannot decode, or a stalled stream ends the oracle:
/// every expected position must arrive as a decodable event.
#[cfg(feature = "session-store-sqlite")]
async fn next_event(subscription: &mut Subscription) -> Arc<SessionEvent> {
    let item = tokio::time::timeout(READ_DEADLINE, subscription.next())
        .await
        .expect("the session's stream stalled before every expected event arrived")
        .expect("the session's stream ended before every expected event arrived");
    match item {
        JournalItem::Event(event) => event,
        JournalItem::Gap { resumed_at } => {
            panic!("the replay skipped positions before {resumed_at}");
        }
        JournalItem::Unknown { seq, .. } => panic!("an entry the store cannot decode sat at {seq}"),
    }
}

/// The public-path replay oracle. A factory or runtime that keeps its
/// journals volatile replays nothing here: the reopened session would
/// hold only the attach event at seq 1, not the seeded `Started` at
/// the same position, and the head it leaves would refuse the
/// continuation's append.
#[cfg(feature = "session-store-sqlite")]
#[tokio::test]
async fn configured_factory_runtime_replays_after_reopen() {
    let dir = tempfile::tempdir().unwrap();
    let session = session();
    let seeded = seeded_events(&session, seed_run());

    // Seed through the first instance's journal handle, then drop
    // every handle to the file.
    {
        let store = build_session_store(&sqlite_config(&dir))
            .await
            .expect("the sqlite store opens over a fresh database file");
        let handle = store.journals();
        seed(&handle, &session, &seeded).await;
    }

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

    // The runtime appends its own attach at the stored head plus one.
    // Its clock and observer id are the runtime's; everything else is
    // the session's stream shape.
    let attached = next_event(&mut subscription).await;
    assert_eq!(
        attached.seq,
        seq(4),
        "the attach lands at the stored head plus one"
    );
    assert_eq!(
        attached.session_id, session,
        "the attach stays on the same session"
    );
    assert_eq!(attached.run_id, None, "the attach belongs to no run");
    let observer = match &attached.payload {
        SessionEventPayload::Lifecycle(LifecycleEvent::ObserverAttached { observer }) => {
            observer.clone()
        }
        other => panic!("expected the observer's attach at seq 4, got {other:?}"),
    };
    assert_eq!(observer.kind, ObserverKind::Collecting);
    assert!(!observer.presence);

    // The detach is awaited before the drain, so the stream's head is
    // exact once the runtime lets the session go.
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
        seq(5),
        "the head is the seeded three plus the attach and the detach"
    );

    // Every handle from the runtime's instance is gone before the
    // file reopens.
    drop(store);
    drop(runtime);

    // A third instance appends at the captured head, and the whole
    // stream replays densely from the beginning.
    let reopened = build_session_store(&sqlite_config(&dir))
        .await
        .expect("the sqlite store reopens a third time over the same file");
    let handle = reopened.journals();
    let continuation = SessionEvent {
        session_id: session.clone(),
        run_id: Some(continuation_run()),
        seq: seq(6),
        at: at(1_700_000_000_003),
        payload: SessionEventPayload::Lifecycle(LifecycleEvent::Started {
            agent: "sre".to_owned(),
            prompt: "the session continues after the restart".to_owned(),
            timeout: None,
            liveness: Liveness::default(),
            continues: None,
        }),
    };
    let stored = handle
        .append(
            &session,
            Some(head),
            continuation.run_id,
            continuation.at,
            continuation.payload.clone(),
        )
        .await
        .expect("the append continues the stream at the captured head");
    assert_eq!(
        stored.seq,
        seq(6),
        "the continuation lands at the head plus one"
    );
    assert_event(&stored, &continuation, "the continuation event as stored");

    let entries = handle
        .read(&session, seq(1), seq(6), 64)
        .await
        .expect("the reopened store replays the whole session");
    assert_eq!(entries.len(), 6, "the stream holds exactly the six events");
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
        seq(7),
        "the six events run from 1 through 6 with no gap"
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

    let JournalEntry::Event(persisted_attach) = &entries[3] else {
        panic!("the attach event came back undecodable at seq 4");
    };
    assert_event(
        persisted_attach,
        &attached,
        "the attach event the runtime appended",
    );

    let JournalEntry::Event(persisted_detach) = &entries[4] else {
        panic!("the detach event came back undecodable at seq 5");
    };
    assert_eq!(persisted_detach.seq, seq(5));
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
        other => panic!("expected the observer's detach at seq 5, got {other:?}"),
    }

    let JournalEntry::Event(persisted_last) = &entries[5] else {
        panic!("the continuation event came back undecodable at seq 6");
    };
    assert_event(
        persisted_last,
        &continuation,
        "the continuation event after the reopen",
    );
}

/// The feature-off factory refuses the sqlite backend structurally:
/// the variant names the backend and the feature that would carry it,
/// without ever opening the configured path. The path names a file
/// nothing could open, so a body that tried the filesystem would
/// answer a connection error instead of this refusal.
#[cfg(not(feature = "session-store-sqlite"))]
#[tokio::test]
async fn feature_off_factory_refuses_the_sqlite_backend() {
    let config = SessionStoreConfig::Sqlite(SqliteSessionStoreConfig {
        path: "/nonexistent-dir/a1-feature-off.db".to_owned(),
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
