//! Tests for two kinds of start: one with `fail_on_agent_mismatch` set,
//! and one that waits until its run is accepted (`start_accepted`).

use super::*;
use crate::runtime::recorder::Chore;

fn session(name: &str) -> SessionId {
    SessionId::new(name).unwrap()
}

/// A start of the given agent on the given session, with
/// `fail_on_agent_mismatch` set.
fn matching_agent_on(session: &str, agent: Option<&str>) -> StartRun {
    StartRun {
        agent: agent.map(str::to_owned),
        fail_on_agent_mismatch: true,
        ..on_session(session, "q")
    }
}

/// The session's live run, as the runtime holds it.
fn live_run(h: &Harness, session: &SessionId) -> Option<RunId> {
    h.runtime
        .shared
        .lock_sessions()
        .get(session)?
        .lock()
        .live
        .as_ref()
        .map(|live| live.id)
}

/// The agent of the session's last accepted run, as the runtime holds it.
fn session_agent(h: &Harness, session: &SessionId) -> Option<String> {
    h.runtime
        .shared
        .lock_sessions()
        .get(session)
        .expect("the runtime holds the session")
        .lock()
        .queue
        .agent_of_newest_accepted_run()
        .map(str::to_owned)
}

/// How many runs the runtime holds.
fn held_run_count(h: &Harness) -> usize {
    h.runtime
        .shared
        .runs
        .read()
        .unwrap_or_else(PoisonError::into_inner)
        .len()
}

fn assert_agent_mismatch(
    refused: &Result<RunId, StartError>,
    expected_session: &SessionId,
    expected_session_agent: &str,
    expected_requested_agent: &str,
) {
    assert!(
        matches!(
            refused,
            Err(StartError::SessionAgentMismatch { session, session_agent, requested_agent })
                if session == expected_session
                    && session_agent == expected_session_agent
                    && requested_agent == expected_requested_agent
        ),
        "{refused:?}"
    );
}

/// A run store whose `newest_per_session` returns no rows.
struct RunStoreListingNoSessions {
    inner: Arc<InMemoryRunStore>,
}

#[async_trait]
impl RunStore for RunStoreListingNoSessions {
    async fn put(&self, facts: &RunFacts) -> Result<(), SessionStoreError> {
        self.inner.put(facts).await
    }

    async fn get(&self, run: &RunId) -> Result<Option<RunFacts>, SessionStoreError> {
        self.inner.get(run).await
    }

    async fn list(&self, filter: &RunFilter) -> Result<Vec<RunFacts>, SessionStoreError> {
        self.inner.list(filter).await
    }

    async fn run_with_idempotency_key(
        &self,
        key: &aura_events::idempotency::IdempotencyKey,
    ) -> Result<Option<RunFacts>, SessionStoreError> {
        self.inner.run_with_idempotency_key(key).await
    }

    async fn newest_per_session(
        &self,
        _filter: &SessionFilter,
    ) -> Result<Vec<SessionRuns>, SessionStoreError> {
        Ok(Vec::new())
    }
}

/// A run store whose `newest_per_session` always fails.
struct RunStoreFailingToListSessions {
    inner: Arc<InMemoryRunStore>,
}

#[async_trait]
impl RunStore for RunStoreFailingToListSessions {
    async fn put(&self, facts: &RunFacts) -> Result<(), SessionStoreError> {
        self.inner.put(facts).await
    }

    async fn get(&self, run: &RunId) -> Result<Option<RunFacts>, SessionStoreError> {
        self.inner.get(run).await
    }

    async fn list(&self, filter: &RunFilter) -> Result<Vec<RunFacts>, SessionStoreError> {
        self.inner.list(filter).await
    }

    async fn run_with_idempotency_key(
        &self,
        key: &aura_events::idempotency::IdempotencyKey,
    ) -> Result<Option<RunFacts>, SessionStoreError> {
        self.inner.run_with_idempotency_key(key).await
    }

    async fn newest_per_session(
        &self,
        _filter: &SessionFilter,
    ) -> Result<Vec<SessionRuns>, SessionStoreError> {
        Err(SessionStoreError::Request {
            reason: "refused".to_owned(),
        })
    }
}

/// A run store whose `newest_per_session` answers with the rows it had
/// when `freeze` was called, as a read that lands just before a newer
/// run's row would.
struct RunStoreListingStaleSessions {
    inner: Arc<InMemoryRunStore>,
    frozen_sessions: std::sync::Mutex<Option<Vec<SessionRuns>>>,
}

impl RunStoreListingStaleSessions {
    async fn freeze(&self) {
        let sessions = self
            .inner
            .newest_per_session(&SessionFilter::default())
            .await
            .expect("the in-memory store lists sessions");
        *self
            .frozen_sessions
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some(sessions);
    }
}

#[async_trait]
impl RunStore for RunStoreListingStaleSessions {
    async fn put(&self, facts: &RunFacts) -> Result<(), SessionStoreError> {
        self.inner.put(facts).await
    }

    async fn get(&self, run: &RunId) -> Result<Option<RunFacts>, SessionStoreError> {
        self.inner.get(run).await
    }

    async fn list(&self, filter: &RunFilter) -> Result<Vec<RunFacts>, SessionStoreError> {
        self.inner.list(filter).await
    }

    async fn run_with_idempotency_key(
        &self,
        key: &aura_events::idempotency::IdempotencyKey,
    ) -> Result<Option<RunFacts>, SessionStoreError> {
        self.inner.run_with_idempotency_key(key).await
    }

    async fn newest_per_session(
        &self,
        filter: &SessionFilter,
    ) -> Result<Vec<SessionRuns>, SessionStoreError> {
        let frozen_sessions = self
            .frozen_sessions
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        match frozen_sessions {
            Some(sessions) => Ok(sessions),
            None => self.inner.newest_per_session(filter).await,
        }
    }
}

// ---------------------------------------------------------------------------
// fail_on_agent_mismatch
// ---------------------------------------------------------------------------

/// A start with the wrong agent is refused, both while the session's run
/// is live and after it ends. The refused start creates no run and writes
/// nothing to the journal, and after the session is released it doesn't
/// reopen it either. A start with the session's own agent then works.
#[tokio::test]
async fn a_start_that_checks_the_agent_is_refused_on_another_agents_session() {
    let gate = Arc::new(Notify::new());
    let h = harness_retaining(
        TestPreparer::new(
            &["a", "b"],
            vec![
                Prepared::Fake(vec![Step::Wait(Arc::clone(&gate))]),
                Prepared::Fake(Vec::new()),
            ],
        ),
        Duration::ZERO,
    );
    let s = session("s1");
    let first = h.runtime.start(on_session("s1", "q")).await.unwrap();
    wait_for_row(&h, first, "is accepted", |_| true).await;

    let while_live = h.runtime.start(matching_agent_on("s1", Some("b"))).await;
    assert_agent_mismatch(&while_live, &s, "a", "b");
    assert_eq!(live_run(&h, &s), Some(first), "the live run goes on");
    assert_eq!(held_run_count(&h), 1, "the refused start minted no run");

    gate.notify_one();
    h.ended(first).await;
    eventually("the ended run's session is let go", || {
        h.runtime.session_state(&s).is_none()
    })
    .await;
    let journaled = kinds(&h.journal(&s).await);

    let after_end = h.runtime.start(matching_agent_on("s1", Some("b"))).await;
    assert_agent_mismatch(&after_end, &s, "a", "b");
    assert_eq!(
        h.runtime.session_state(&s),
        None,
        "the refused start opened no session"
    );
    assert_eq!(held_run_count(&h), 0, "the refused start minted no run");
    assert_eq!(
        kinds(&h.journal(&s).await),
        journaled,
        "the refused start journaled nothing"
    );
    assert_eq!(h.runs.list(&RunFilter::default()).await.unwrap().len(), 1);

    let second = h
        .runtime
        .start(matching_agent_on("s1", Some("a")))
        .await
        .unwrap();
    let facts = h.ended(second).await;
    assert_eq!(facts.run().agent, "a");
    assert_eq!(facts.run().status, RunStatus::Finished);
}

/// With the run store returning nothing, the agent check falls back to
/// the session in memory: the live run's facts while it runs, and the
/// last accepted agent after it ends. A wrong agent on a busy session gets
/// the mismatch error, not the busy error.
#[tokio::test]
async fn a_start_that_checks_the_agent_reads_the_session_the_runtime_holds() {
    let gate = Arc::new(Notify::new());
    let runs = Arc::new(InMemoryRunStore::new());
    let h = harness_over(
        TestPreparer::new(
            &["a", "b"],
            vec![
                Prepared::Fake(vec![Step::Wait(Arc::clone(&gate))]),
                Prepared::Fake(Vec::new()),
            ],
        ),
        DEFAULT_RETENTION,
        Arc::new(RunStoreListingNoSessions {
            inner: Arc::clone(&runs),
        }),
        runs,
    );
    let s = session("s1");
    let first = h.runtime.start(on_session("s1", "q")).await.unwrap();
    wait_for_row(&h, first, "is accepted", |_| true).await;
    eventually("the live run has its facts", || {
        h.runtime.facts(&first).is_some()
    })
    .await;

    let while_live = h.runtime.start(matching_agent_on("s1", Some("b"))).await;
    assert_agent_mismatch(&while_live, &s, "a", "b");
    assert_eq!(live_run(&h, &s), Some(first), "the live run goes on");

    gate.notify_one();
    h.ended(first).await;
    assert_eq!(session_agent(&h, &s).as_deref(), Some("a"));
    let after_end = h.runtime.start(matching_agent_on("s1", Some("b"))).await;
    assert_agent_mismatch(&after_end, &s, "a", "b");
    assert_eq!(held_run_count(&h), 1, "the refused starts minted no run");

    let second = h
        .runtime
        .start(matching_agent_on("s1", Some("a")))
        .await
        .unwrap();
    assert_eq!(h.ended(second).await.run().agent, "a");
}

/// A session with no runs in the run store has no agent yet, so any agent
/// can start on it.
#[tokio::test]
async fn a_start_that_checks_the_agent_runs_any_agent_on_a_session_with_no_run() {
    let h = harness(TestPreparer::new(
        &["a", "b"],
        vec![Prepared::Fake(Vec::new())],
    ));

    let run = h
        .runtime
        .start(matching_agent_on("s1", Some("b")))
        .await
        .unwrap();
    let facts = h.ended(run).await;
    assert_eq!(facts.run().agent, "b");
    assert_eq!(facts.run().status, RunStatus::Finished);
}

/// A start that names no agent is checked as the default agent (`a` here).
/// It is refused on a session whose last run was `b`, and starts on one
/// whose last run was `a`.
#[tokio::test]
async fn a_start_that_checks_the_agent_and_names_none_is_compared_as_the_default_agent() {
    let h = harness(TestPreparer::new(
        &["a", "b"],
        vec![
            Prepared::Fake(Vec::new()),
            Prepared::Fake(Vec::new()),
            Prepared::Fake(Vec::new()),
        ],
    ));
    let b_run = h
        .runtime
        .start(StartRun {
            agent: Some("b".to_owned()),
            ..on_session("s1", "q")
        })
        .await
        .unwrap();
    h.ended(b_run).await;
    let a_run = h.runtime.start(on_session("s2", "q")).await.unwrap();
    h.ended(a_run).await;

    let refused = h.runtime.start(matching_agent_on("s1", None)).await;
    assert_agent_mismatch(&refused, &session("s1"), "b", "a");

    let started = h
        .runtime
        .start(matching_agent_on("s2", None))
        .await
        .unwrap();
    assert_eq!(h.ended(started).await.run().agent, "a");
}

/// Fresh starts and conversation starts have no session agent to check, so
/// `fail_on_agent_mismatch` has no effect on them.
#[tokio::test]
async fn a_fresh_start_and_a_start_on_a_conversation_are_not_checked() {
    let h = harness(TestPreparer::new(
        &["a", "b"],
        vec![
            Prepared::Fake(Vec::new()),
            Prepared::Fake(Vec::new()),
            Prepared::Fake(Vec::new()),
        ],
    ));
    let fresh = h
        .runtime
        .start(StartRun {
            agent: Some("b".to_owned()),
            fail_on_agent_mismatch: true,
            ..StartRun::new("q")
        })
        .await
        .unwrap();
    assert_eq!(h.ended(fresh).await.run().agent, "b");

    let on_chat = |agent: &str| StartRun {
        agent: Some(agent.to_owned()),
        fail_on_agent_mismatch: true,
        target: RunTarget::Conversation {
            chat: session("c1"),
        },
        ..StartRun::new("q")
    };
    let a_on_chat = h.runtime.start(on_chat("a")).await.unwrap();
    h.ended(a_on_chat).await;
    let b_on_chat = h.runtime.start(on_chat("b")).await.unwrap();
    assert_eq!(h.ended(b_on_chat).await.run().agent, "b");
}

/// While the live run isn't accepted yet, there's no agent to compare, so
/// the start is refused as busy.
#[tokio::test]
async fn a_start_that_checks_the_agent_before_the_live_run_is_accepted_gets_the_live_run() {
    let gate = Arc::new(Notify::new());
    let h = observe::harness_gating(
        TestPreparer::new(&["a", "b"], vec![Prepared::Fake(Vec::new())]),
        DEFAULT_RETENTION,
        &gate,
        run_accepted,
    );
    let first = h.runtime.start(on_session("s1", "q")).await.unwrap();

    let refused = h.runtime.start(matching_agent_on("s1", Some("b"))).await;
    assert!(
        matches!(refused, Err(StartError::RunInProgress(live)) if live == first),
        "{refused:?}"
    );

    gate.notify_one();
    assert_eq!(h.ended(first).await.run().status, RunStatus::Finished);
}

/// The run store only has accepted runs. So while the live run isn't
/// accepted yet, the store's latest run for the session is an older one. A
/// start that matches the live run's agent but not the older run's is
/// refused as busy, not as a mismatch.
#[tokio::test]
async fn a_start_that_checks_the_agent_gets_the_unaccepted_live_run_over_an_earlier_agents_run() {
    let gate = Arc::new(Notify::new());
    let h = observe::harness_gating(
        TestPreparer::new(
            &["a", "b"],
            vec![Prepared::Fake(Vec::new()), Prepared::Fake(Vec::new())],
        ),
        DEFAULT_RETENTION,
        &gate,
        run_accepted,
    );
    let s = session("s1");
    gate.notify_one();
    let b_run = h
        .runtime
        .start(StartRun {
            agent: Some("b".to_owned()),
            ..on_session("s1", "q")
        })
        .await
        .unwrap();
    assert_eq!(h.ended(b_run).await.run().agent, "b");
    let a_run = h.runtime.start(on_session("s1", "q")).await.unwrap();
    assert_eq!(live_run(&h, &s), Some(a_run));
    assert!(
        h.runtime.facts(&a_run).is_none(),
        "the live run is not yet accepted"
    );

    let refused = h.runtime.start(matching_agent_on("s1", Some("a"))).await;
    assert!(
        matches!(refused, Err(StartError::RunInProgress(live)) if live == a_run),
        "{refused:?}"
    );
    assert_eq!(held_run_count(&h), 2, "the refused start minted no run");

    gate.notify_one();
    assert_eq!(h.ended(a_run).await.run().status, RunStatus::Finished);
}

/// The store read can miss a live run accepted just after it. A start that
/// matches that live run's agent but not the store's older run is refused
/// as busy, as the check under the session's lock would refuse it, not as
/// a mismatch naming the older run's agent.
#[tokio::test]
async fn a_start_that_checks_the_agent_gets_the_live_run_accepted_after_the_store_was_read() {
    let gate = Arc::new(Notify::new());
    let runs = Arc::new(InMemoryRunStore::new());
    let stale_store = Arc::new(RunStoreListingStaleSessions {
        inner: Arc::clone(&runs),
        frozen_sessions: std::sync::Mutex::new(None),
    });
    let h = harness_over(
        TestPreparer::new(
            &["a", "b"],
            vec![
                Prepared::Fake(Vec::new()),
                Prepared::Fake(vec![Step::Wait(Arc::clone(&gate))]),
            ],
        ),
        DEFAULT_RETENTION,
        Arc::clone(&stale_store) as Arc<dyn RunStore>,
        runs,
    );
    let s = session("s1");
    let b_run = h
        .runtime
        .start(StartRun {
            agent: Some("b".to_owned()),
            ..on_session("s1", "q")
        })
        .await
        .unwrap();
    assert_eq!(h.ended(b_run).await.run().agent, "b");
    stale_store.freeze().await;

    let a_run = h.runtime.start(on_session("s1", "q")).await.unwrap();
    eventually("the live run has its facts", || {
        h.runtime.facts(&a_run).is_some()
    })
    .await;

    let refused = h.runtime.start(matching_agent_on("s1", Some("a"))).await;
    assert!(
        matches!(refused, Err(StartError::RunInProgress(live)) if live == a_run),
        "{refused:?}"
    );
    let wrong_agent = h.runtime.start(matching_agent_on("s1", Some("b"))).await;
    assert_agent_mismatch(&wrong_agent, &s, "a", "b");
    assert_eq!(held_run_count(&h), 2, "the refused starts minted no run");

    gate.notify_one();
    assert_eq!(h.ended(a_run).await.run().status, RunStatus::Finished);
}

/// The store read can miss a newer run that has already ended, while the
/// runtime still holds its session. The session in memory knows that run's
/// agent, so a start with it goes through and a start with the store's
/// older agent is refused, naming the newer one.
#[tokio::test]
async fn a_start_that_checks_the_agent_uses_the_held_sessions_agent_over_a_stale_store() {
    let runs = Arc::new(InMemoryRunStore::new());
    let stale_store = Arc::new(RunStoreListingStaleSessions {
        inner: Arc::clone(&runs),
        frozen_sessions: std::sync::Mutex::new(None),
    });
    let h = harness_over(
        TestPreparer::new(
            &["a", "b"],
            vec![
                Prepared::Fake(Vec::new()),
                Prepared::Fake(Vec::new()),
                Prepared::Fake(Vec::new()),
            ],
        ),
        DEFAULT_RETENTION,
        Arc::clone(&stale_store) as Arc<dyn RunStore>,
        runs,
    );
    let s = session("s1");
    let a_run = h.runtime.start(on_session("s1", "q")).await.unwrap();
    assert_eq!(h.ended(a_run).await.run().agent, "a");
    stale_store.freeze().await;
    let b_run = h
        .runtime
        .start(StartRun {
            agent: Some("b".to_owned()),
            ..on_session("s1", "q")
        })
        .await
        .unwrap();
    assert_eq!(h.ended(b_run).await.run().agent, "b");
    assert_eq!(session_agent(&h, &s).as_deref(), Some("b"));

    let wrong_agent = h.runtime.start(matching_agent_on("s1", Some("a"))).await;
    assert_agent_mismatch(&wrong_agent, &s, "b", "a");
    let matching = h
        .runtime
        .start(matching_agent_on("s1", Some("b")))
        .await
        .unwrap();
    assert_eq!(h.ended(matching).await.run().agent, "b");
}

/// If the run store can't be read for the agent check, the start fails
/// with the store's error, before it opens the session or mints a run.
#[tokio::test]
async fn a_start_that_checks_the_agent_fails_with_the_store_when_the_store_cannot_be_read() {
    let runs = Arc::new(InMemoryRunStore::new());
    let h = harness_over(
        TestPreparer::new(&["a"], Vec::new()),
        DEFAULT_RETENTION,
        Arc::new(RunStoreFailingToListSessions {
            inner: Arc::clone(&runs),
        }),
        runs,
    );
    let s = session("s1");

    let refused = h.runtime.start(matching_agent_on("s1", Some("a"))).await;
    assert!(
        matches!(
            &refused,
            Err(StartError::Store(SessionStoreError::Request { reason })) if reason == "refused"
        ),
        "{refused:?}"
    );
    assert_eq!(
        h.runtime.session_state(&s),
        None,
        "the refused start opened no session"
    );
    assert_eq!(held_run_count(&h), 0, "the refused start minted no run");
    assert!(h.journal(&s).await.is_empty());
}

/// A run whose `Accepted` the journal refuses was never accepted, so it
/// leaves the session's agent as the last accepted run's.
#[tokio::test]
async fn a_run_never_accepted_leaves_the_sessions_agent() {
    let (h, refusing) = harness_refusing(
        TestPreparer::new(&["a", "b"], vec![Prepared::Fake(Vec::new())]),
        run_accepted,
        Refusal::FailedRequest,
    );
    let s = session("s1");
    let a_run = h.runtime.start(on_session("s1", "q")).await.unwrap();
    assert_eq!(h.ended(a_run).await.run().agent, "a");
    assert_eq!(session_agent(&h, &s).as_deref(), Some("a"));

    refusing.arm(1);
    let refused = h
        .runtime
        .start_accepted(StartRun {
            agent: Some("b".to_owned()),
            ..on_session("s1", "q")
        })
        .await
        .map(AcceptedStart::into_snapshot);
    assert!(matches!(&refused, Err(StartError::Store(_))), "{refused:?}");
    eventually("the refused run has let the session go", || {
        live_run(&h, &s).is_none()
    })
    .await;

    assert_eq!(session_agent(&h, &s).as_deref(), Some("a"));
    let wrong_agent = h.runtime.start(matching_agent_on("s1", Some("b"))).await;
    assert_agent_mismatch(&wrong_agent, &s, "a", "b");
}

/// A run that was accepted but whose ending was fenced (two writers
/// detected) doesn't become the session's last run, but its agent still
/// becomes the session's agent. The session is then closed, so an attach
/// is refused with the conflict and the session keeps that agent.
#[tokio::test]
async fn a_run_whose_ending_is_fenced_leaves_its_agent_as_the_sessions() {
    let (h, refusing) = harness_refusing(
        TestPreparer::new(
            &["a", "b"],
            vec![Prepared::Fake(Vec::new()), Prepared::Fake(Vec::new())],
        ),
        run_ending,
        Refusal::Conflict,
    );
    let s = session("s1");
    let finished = h.runtime.start(on_session("s1", "q")).await.unwrap();
    assert_eq!(h.ended(finished).await.run().status, RunStatus::Finished);
    assert_eq!(session_agent(&h, &s).as_deref(), Some("a"));

    refusing.arm(1);
    let fenced = h
        .runtime
        .start(StartRun {
            agent: Some("b".to_owned()),
            ..on_session("s1", "q")
        })
        .await
        .unwrap();
    assert_eq!(
        h.ended(fenced).await.run().status,
        RunStatus::Running,
        "the run's facts carry no ending"
    );
    assert_eq!(last_run(&h, &s), Some((finished, RunStatus::Finished)));
    assert_eq!(session_agent(&h, &s).as_deref(), Some("b"));

    assert!(
        matches!(
            h.runtime.attach(&s, Attach::collecting()).await,
            Err(AttachError::Store(SessionStoreError::Conflict { .. }))
        ),
        "the closed session is not reopened"
    );
    assert_eq!(session_agent(&h, &s).as_deref(), Some("b"));
}

// ---------------------------------------------------------------------------
// start_accepted
// ---------------------------------------------------------------------------

/// A journal store that panics instead of appending a run's `Accepted`.
struct PanickingOnAccepted {
    inner: Arc<InMemoryJournalStore>,
}

#[async_trait]
impl JournalStore for PanickingOnAccepted {
    async fn append(
        &self,
        session: &SessionId,
        expected: Option<SequenceNumber>,
        id: SessionEventId,
        run_id: Option<RunId>,
        at: aura_events::Timestamp,
        payload: SessionEventPayload,
    ) -> Result<Arc<SessionEvent>, SessionStoreError> {
        assert!(
            !run_accepted(&payload),
            "the journal store panicked while appending a run's Accepted"
        );
        self.inner
            .append(session, expected, id, run_id, at, payload)
            .await
    }

    async fn read(
        &self,
        session: &SessionId,
        from: SequenceNumber,
        to: SequenceNumber,
        limit: usize,
    ) -> Result<Vec<JournalEntry>, SessionStoreError> {
        self.inner.read(session, from, to, limit).await
    }

    async fn latest(
        &self,
        session: &SessionId,
    ) -> Result<Option<SequenceNumber>, SessionStoreError> {
        self.inner.latest(session).await
    }
}

/// The start returns as soon as `Accepted` is journaled, while the agent
/// is still being prepared. The snapshot shows `preparing`, and its first
/// event is the `Accepted`, the first event on the new session.
#[tokio::test]
async fn start_accepted_returns_the_run_once_its_accepted_is_journaled() {
    let gate = Arc::new(Notify::new());
    let h = harness(
        TestPreparer::new(&["a"], vec![Prepared::Fake(Vec::new())]).gated(Arc::clone(&gate)),
    );
    let s = session("s1");

    let snapshot = h
        .runtime
        .start_accepted(on_session("s1", "q"))
        .await
        .map(AcceptedStart::into_snapshot)
        .unwrap();

    let events = h.journal(&s).await;
    assert_eq!(kinds(&events), ["accepted"]);
    let run = snapshot.facts().run();
    assert_eq!(run.status, RunStatus::Preparing);
    assert_eq!(run.first_event, SessionEventRef::from(events[0].as_ref()));
    assert_eq!(snapshot.facts().session_id(), s);
    assert_eq!(
        h.runtime.facts(&run.run_id).as_ref(),
        Some(snapshot.facts())
    );

    gate.notify_one();
    assert_eq!(h.ended(run.run_id).await.run().status, RunStatus::Finished);
}

/// If the journal refuses the `Accepted`, the start fails with the store's
/// error.
#[tokio::test]
async fn start_accepted_answers_the_stores_refusal_of_the_accepted() {
    let (h, refusing) = harness_refusing(
        TestPreparer::new(&["a"], vec![Prepared::Fake(Vec::new())]),
        run_accepted,
        Refusal::FailedRequest,
    );
    refusing.arm(1);

    let refused = h
        .runtime
        .start_accepted(on_session("s1", "q"))
        .await
        .map(AcceptedStart::into_snapshot);
    assert!(
        matches!(
            &refused,
            Err(StartError::Store(SessionStoreError::Request { reason })) if reason == "refused"
        ),
        "{refused:?}"
    );
    assert_eq!(refusing.refusals_made(), 1);
    assert!(h.journal(&session("s1")).await.is_empty());
}

/// After a drain, starts are refused as shutting down.
#[tokio::test]
async fn start_accepted_after_a_drain_is_refused_as_shutting_down() {
    let h = harness(TestPreparer::new(&["a"], Vec::new()));
    h.runtime.drain(PATIENCE).await;

    let refused = h
        .runtime
        .start_accepted(on_session("s1", "q"))
        .await
        .map(AcceptedStart::into_snapshot);
    assert!(
        matches!(refused, Err(StartError::ShuttingDown)),
        "{refused:?}"
    );
}

/// If a drain happens while the store is holding back the `Accepted`, the
/// run is released before it is accepted, and the waiting start returns
/// shutting down.
#[tokio::test(start_paused = true)]
async fn a_drain_while_the_accepted_is_held_back_ends_the_wait_as_shutting_down() {
    let gate = Arc::new(Notify::new());
    let h = observe::harness_gating(
        TestPreparer::new(&["a"], vec![Prepared::Fake(Vec::new())]),
        DEFAULT_RETENTION,
        &gate,
        run_accepted,
    );
    let s = session("s1");
    let waiting = tokio::spawn({
        let runtime = Arc::clone(&h.runtime);
        async move {
            runtime
                .start_accepted(on_session("s1", "q"))
                .await
                .map(AcceptedStart::into_snapshot)
        }
    });
    eventually("the run is admitted", || live_run(&h, &s).is_some()).await;

    h.runtime.drain(Duration::from_secs(1)).await;

    let refused = tokio::time::timeout(PATIENCE, waiting)
        .await
        .expect("the start answers once the drain lets the run go")
        .unwrap();
    assert!(
        matches!(refused, Err(StartError::ShuttingDown)),
        "{refused:?}"
    );
}

/// A store that panics on the run's `Accepted` is answered as a refusal by
/// the session's writer, so the start fails with the store's error, and
/// the run is held until it is let go.
#[tokio::test]
async fn start_accepted_answers_a_store_panic_on_the_accepted_as_a_refusal() {
    let runs = Arc::new(InMemoryRunStore::new());
    let journals = Arc::new(InMemoryJournalStore::new());
    let h = harness_with(
        TestPreparer::new(&["a"], vec![Prepared::Fake(Vec::new())]),
        DEFAULT_RETENTION,
        Arc::clone(&runs) as Arc<dyn RunStore>,
        runs,
        Arc::new(PanickingOnAccepted {
            inner: Arc::clone(&journals),
        }),
        journals,
    );

    let refused = h
        .runtime
        .start_accepted(on_session("s1", "q"))
        .await
        .map(AcceptedStart::into_snapshot);
    let held: Vec<RunId> = h
        .runtime
        .shared
        .runs
        .read()
        .unwrap_or_else(PoisonError::into_inner)
        .keys()
        .copied()
        .collect();
    assert!(
        matches!(
            &refused,
            Err(StartError::Store(SessionStoreError::Request { .. })) if held.len() == 1
        ),
        "{refused:?}, held runs {held:?}"
    );
}

/// If the caller stops waiting before the run is accepted, the run keeps
/// going. It is accepted once the store takes the `Accepted`, and it
/// finishes.
#[tokio::test]
async fn dropping_start_accepted_before_the_run_is_accepted_leaves_the_run_going() {
    let gate = Arc::new(Notify::new());
    let h = observe::harness_gating(
        TestPreparer::new(&["a"], vec![Prepared::Fake(Vec::new())]),
        DEFAULT_RETENTION,
        &gate,
        run_accepted,
    );
    let s = session("s1");

    let mut waiting = Box::pin(h.runtime.start_accepted(on_session("s1", "q")));
    assert!(
        tokio::time::timeout(Duration::from_millis(20), &mut waiting)
            .await
            .is_err(),
        "the start waits while the run's `Accepted` is held back"
    );
    let run = live_run(&h, &s).expect("the start admitted its run");
    drop(waiting);

    gate.notify_one();
    assert_eq!(h.ended(run).await.run().status, RunStatus::Finished);
}

/// A session with a claimant refuses the start, naming the claimant. The
/// refused start leaves no live run and writes nothing to the journal. A
/// plain `start` on the same session still works.
#[tokio::test]
async fn start_accepted_on_a_claimed_session_is_refused_with_the_claimant() {
    let h = harness(TestPreparer::new(&["a"], vec![Prepared::Fake(Vec::new())]));
    let s = session("s1");
    let claimant = h
        .runtime
        .attach(&s, Attach::claiming(ClaimToken::mint()))
        .await
        .unwrap();
    let journaled = kinds(&h.journal(&s).await);
    assert_eq!(journaled, ["observer_attached"]);

    let refused = h
        .runtime
        .start_accepted(on_session("s1", "q"))
        .await
        .map(AcceptedStart::into_snapshot);
    assert!(
        matches!(&refused, Err(StartError::AlreadyClaimed { by }) if by == &claimant.observer().id),
        "{refused:?}"
    );
    assert_eq!(live_run(&h, &s), None);
    assert_eq!(held_run_count(&h), 0);
    assert_eq!(kinds(&h.journal(&s).await), journaled);

    let run = h.runtime.start(on_session("s1", "q")).await.unwrap();
    assert_eq!(h.ended(run).await.run().status, RunStatus::Finished);
    drop(claimant);
}

/// A claiming attach that lands between a `start_accepted`'s admission and
/// its run's `Accepted` refuses a start without the claim's token: the
/// claim is checked under the journal's append lock as the `Accepted` is
/// appended, so the start is refused with the claim's holder and no
/// `Accepted` is written. The same race with the claim's token runs.
#[tokio::test]
async fn a_claim_landing_before_a_starts_accepted_refuses_it_unless_it_has_the_token() {
    for start_has_the_token in [false, true] {
        let gate = Arc::new(Notify::new());
        let h = observe::harness_gating(
            TestPreparer::new(&["a"], vec![Prepared::Fake(Vec::new())]),
            DEFAULT_RETENTION,
            &gate,
            observe::observer_attached,
        );
        let s = session("s1");
        let token = ClaimToken::mint();

        // The claim's attach holds the journal's lock while the store holds
        // its event, so the run's `Accepted` waits behind it.
        let mut claim = Box::pin(h.runtime.attach(&s, Attach::claiming(token.clone())));
        assert!(
            tokio::time::timeout(Duration::from_millis(20), claim.as_mut())
                .await
                .is_err(),
            "the claim's attach event is being appended"
        );
        let start = tokio::spawn({
            let runtime = Arc::clone(&h.runtime);
            let claim_token = start_has_the_token.then(|| token.clone());
            async move {
                runtime
                    .start_accepted(StartRun {
                        claim_token,
                        ..on_session("s1", "q")
                    })
                    .await
                    .map(AcceptedStart::into_snapshot)
            }
        });
        eventually("the start is admitted", || live_run(&h, &s).is_some()).await;

        gate.notify_one();
        let claim = claim.await.expect("the claim lands");
        let started = tokio::time::timeout(PATIENCE, start)
            .await
            .expect("the start is answered")
            .unwrap();
        let (_, holders) = observe::assert_observers_are_the_fold(&h, &s, "the start is answered")
            .await
            .expect("the claim is held");
        assert_eq!(holders, [claim.observer().clone()]);
        if start_has_the_token {
            let snapshot = started.expect("a start with the claim's token runs");
            assert_eq!(
                h.ended(snapshot.facts().run().run_id).await.run().status,
                RunStatus::Finished
            );
            assert_eq!(
                kinds(&h.journal(&s).await)[..2],
                ["observer_attached", "accepted"]
            );
        } else {
            match started {
                Err(StartError::AlreadyClaimed { by }) => assert_eq!(by, claim.observer().id),
                other => panic!("expected AlreadyClaimed, got {other:?}"),
            }
            assert_eq!(kinds(&h.journal(&s).await), ["observer_attached"]);
        }
        drop(claim);
    }
}

/// A claim holder's detach is refused, the store recovers, and a start
/// without the claim's token arrives before the detach is tried again. The
/// start's `Accepted` waits its turn behind the detach, so the claim it is
/// checked against is the one the landed events give: the holder is gone,
/// and the start goes ahead. The session has no live run, so the detach
/// writes no `ClaimsExhausted`.
#[tokio::test]
async fn a_start_waits_behind_a_refused_detach_and_goes_ahead_once_it_lands() {
    let (h, refusing) = harness_refusing(
        TestPreparer::new(&["a"], vec![Prepared::Fake(Vec::new())]),
        observe::observer_detached,
        Refusal::Recoverable,
    );
    let s = session("s1");
    let holder = h
        .runtime
        .attach(&s, Attach::claiming(ClaimToken::mint()))
        .await
        .unwrap();

    refusing.arm_for_good();
    drop(holder);
    eventually("the store has refused the detach three times", || {
        refusing.refusals_made() >= 3
    })
    .await;
    refusing.arm(0);
    let start = tokio::spawn({
        let runtime = Arc::clone(&h.runtime);
        async move {
            runtime
                .start_accepted(on_session("s1", "q"))
                .await
                .map(AcceptedStart::into_snapshot)
        }
    });
    eventually("the start is admitted", || {
        h.runtime.session_state(&s) == Some(AgentState::Preparing)
    })
    .await;
    tokio::time::sleep(Duration::from_millis(20)).await;
    assert_eq!(
        kinds(&h.journal(&s).await),
        ["observer_attached"],
        "the start waits behind the detach, which has not been tried again"
    );

    let snapshot = tokio::time::timeout(PATIENCE, start)
        .await
        .expect("the start is answered")
        .unwrap()
        .expect("the start goes ahead once the holder's detach lands");
    assert_eq!(
        h.ended(snapshot.facts().run().run_id).await.run().status,
        RunStatus::Finished
    );
    let events = h.journal(&s).await;
    assert_eq!(
        kinds(&events)[..3],
        ["observer_attached", "observer_detached", "accepted"]
    );
    assert!(!kinds(&events).contains(&"claims_exhausted"));
}

/// A start behind a detach the store goes on refusing is refused as an
/// attach would be, with the store's refusal, and writes no `Accepted`.
#[tokio::test]
async fn a_start_behind_a_write_the_store_refuses_is_refused_with_no_accepted() {
    let (h, refusing) = harness_refusing(
        TestPreparer::new(&["a"], vec![Prepared::Fake(Vec::new())]),
        observe::observer_detached,
        Refusal::Recoverable,
    );
    let s = session("s1");
    let holder = h
        .runtime
        .attach(&s, Attach::claiming(ClaimToken::mint()))
        .await
        .unwrap();

    refusing.arm_for_good();
    drop(holder);
    eventually("the store has refused the detach", || {
        refusing.refusals_made() >= 1
    })
    .await;
    let started = tokio::time::timeout(PATIENCE, h.runtime.start_accepted(on_session("s1", "q")))
        .await
        .expect("the start is answered");
    match started {
        Err(StartError::BehindRefusedWrite {
            refusal: SessionStoreError::Recoverable(_),
        }) => {}
        other => panic!("expected BehindRefusedWrite, got {other:?}"),
    }
    assert_eq!(kinds(&h.journal(&s).await), ["observer_attached"]);
    h.runtime.drain(Duration::ZERO).await;
}

/// A start behind a detach the store goes on refusing is answered as being
/// behind a refused write, however the threads woken by the refusal are
/// scheduled: the answer comes with the refusal, so it never reads a run
/// that has not heard of the refusal yet.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_start_behind_a_refused_write_is_answered_so_on_every_schedule() {
    for attempt in 0..50 {
        let (h, refusing) = harness_refusing(
            TestPreparer::new(&["a"], vec![Prepared::Fake(Vec::new())]),
            observe::observer_detached,
            Refusal::Recoverable,
        );
        let s = session("s1");
        let holder = h
            .runtime
            .attach(&s, Attach::claiming(ClaimToken::mint()))
            .await
            .unwrap();
        refusing.arm_for_good();
        drop(holder);
        eventually("the store has refused the detach", || {
            refusing.refusals_made() >= 1
        })
        .await;
        let started =
            tokio::time::timeout(PATIENCE, h.runtime.start_accepted(on_session("s1", "q")))
                .await
                .expect("the start is answered");
        match started {
            Err(StartError::BehindRefusedWrite {
                refusal: SessionStoreError::Recoverable(_),
            }) => {}
            other => panic!("attempt {attempt}: expected BehindRefusedWrite, got {other:?}"),
        }
        h.runtime.drain(Duration::ZERO).await;
    }
}

/// The oldest holder of a session's claim drops, and a start without the
/// claim's token is admitted while the holder's detach is held in the
/// store. The start's `Accepted` waits its turn behind the detach, and its
/// claim is checked only then: the holder is gone, and the start runs.
#[tokio::test]
async fn a_start_behind_the_last_holders_held_detach_runs_once_the_detach_lands() {
    let gate = Arc::new(Notify::new());
    let h = observe::harness_gating(
        TestPreparer::new(&["a"], vec![Prepared::Fake(Vec::new())]),
        DEFAULT_RETENTION,
        &gate,
        observe::observer_detached,
    );
    let s = session("s1");
    let holder = h
        .runtime
        .attach(&s, Attach::claiming(ClaimToken::mint()))
        .await
        .unwrap();

    drop(holder);
    let start = tokio::spawn({
        let runtime = Arc::clone(&h.runtime);
        async move {
            runtime
                .start_accepted(on_session("s1", "q"))
                .await
                .map(AcceptedStart::into_snapshot)
        }
    });
    eventually("the start is admitted", || live_run(&h, &s).is_some()).await;
    tokio::time::sleep(Duration::from_millis(20)).await;
    assert!(!start.is_finished(), "the start waits behind the detach");
    assert_eq!(kinds(&h.journal(&s).await), ["observer_attached"]);

    gate.notify_one();
    let snapshot = tokio::time::timeout(PATIENCE, start)
        .await
        .expect("the start is answered")
        .unwrap()
        .expect("the start runs once the holder's detach lands");
    assert_eq!(
        h.ended(snapshot.facts().run().run_id).await.run().status,
        RunStatus::Finished
    );
    let events = h.journal(&s).await;
    assert_eq!(
        kinds(&events)[..3],
        ["observer_attached", "observer_detached", "accepted"]
    );
    assert!(!kinds(&events).contains(&"claims_exhausted"));
}

/// The same as above with two more holders of the claim's token: the
/// detach of the oldest leaves the claim held, so at its `Accepted`'s turn
/// the start is refused, naming the oldest holder left. Nothing is written
/// for the start, and the runtime holds no run for it.
#[tokio::test]
async fn a_start_behind_a_held_detach_is_refused_while_another_holder_remains() {
    let gate = Arc::new(Notify::new());
    let h = observe::harness_gating(
        TestPreparer::new(&["a"], vec![Prepared::Fake(Vec::new())]),
        DEFAULT_RETENTION,
        &gate,
        observe::observer_detached,
    );
    let s = session("s1");
    let token = ClaimToken::mint();
    let mut holders = Vec::new();
    for _ in 0..3 {
        holders.push(
            h.runtime
                .attach(&s, Attach::claiming(token.clone()))
                .await
                .unwrap(),
        );
    }
    let oldest_left = holders[1].observer().id.clone();

    drop(holders.remove(0));
    let start = tokio::spawn({
        let runtime = Arc::clone(&h.runtime);
        async move {
            runtime
                .start_accepted(on_session("s1", "q"))
                .await
                .map(AcceptedStart::into_snapshot)
        }
    });
    eventually("the start is admitted", || live_run(&h, &s).is_some()).await;
    gate.notify_one();

    let started = tokio::time::timeout(PATIENCE, start)
        .await
        .expect("the start is answered")
        .unwrap();
    match started {
        Err(StartError::AlreadyClaimed { by }) => assert_eq!(by, oldest_left),
        other => panic!("expected AlreadyClaimed, got {other:?}"),
    }
    assert_eq!(
        kinds(&h.journal(&s).await),
        [
            "observer_attached",
            "observer_attached",
            "observer_attached",
            "observer_detached"
        ]
    );
    assert_eq!(live_run(&h, &s), None);
    assert_eq!(held_run_count(&h), 0);
    drop(holders);
}

/// The next chore handed to the recorder, which the test holds.
async fn next_chore(chores: &mut tokio::sync::mpsc::UnboundedReceiver<Chore>) -> Chore {
    tokio::time::timeout(PATIENCE, chores.recv())
        .await
        .expect("a chore is handed to the recorder")
        .expect("the recorder's queue is open")
}

/// A run the claim refuses is stopped while it waits for its `Accepted`.
/// The stop's place is written only if the `Accepted` lands, so it is let
/// go with it: once the last detach is written, no place is left in the
/// session's line, and with no observer left the session is let go.
#[tokio::test]
async fn a_stop_of_a_run_the_claim_refused_is_let_go_with_its_accepted() {
    let h = harness(TestPreparer::new(&["a"], Vec::new()));
    let mut chores = h.runtime.shared.hold_chores();
    let s = session("s1");
    let claimant = h
        .runtime
        .attach(&s, Attach::claiming(ClaimToken::mint()))
        .await
        .unwrap();
    let claimant_id = claimant.observer().id.clone();
    let collector = h.runtime.attach(&s, Attach::collecting()).await.unwrap();
    let session_record = h
        .runtime
        .shared
        .lock_sessions()
        .get(&s)
        .cloned()
        .expect("the runtime holds the session");

    // The collector's detach is counted first, and its chore held, so the
    // start's `Accepted` waits behind it.
    drop(collector);
    let collector_detach = next_chore(&mut chores).await;
    assert!(matches!(collector_detach, Chore::Detach { .. }));
    let start = tokio::spawn({
        let runtime = Arc::clone(&h.runtime);
        async move {
            runtime
                .start_accepted(on_session("s1", "q"))
                .await
                .map(AcceptedStart::into_snapshot)
        }
    });
    eventually("the start is admitted", || live_run(&h, &s).is_some()).await;
    let run = live_run(&h, &s).unwrap();
    drop(claimant);
    let claimant_detach = next_chore(&mut chores).await;
    assert!(matches!(claimant_detach, Chore::Detach { .. }));
    assert!(h.runtime.cancel(&run, CancelCause::External, None));
    let end_queued_run = next_chore(&mut chores).await;
    assert!(matches!(end_queued_run, Chore::EndQueuedRun(_)));

    let shared = Arc::clone(&h.runtime.shared);
    collector_detach.run(Arc::clone(&shared)).await;
    let started = tokio::time::timeout(PATIENCE, start)
        .await
        .expect("the start is answered")
        .unwrap();
    match started {
        Err(StartError::AlreadyClaimed { by }) => assert_eq!(by, claimant_id),
        other => panic!("expected AlreadyClaimed, got {other:?}"),
    }
    assert_eq!(held_run_count(&h), 0);
    claimant_detach.run(Arc::clone(&shared)).await;

    assert!(session_record.journal.places_in_line().is_empty());
    assert!(
        h.runtime.observer_counts(&s).is_none(),
        "the session is let go"
    );
    assert_eq!(
        kinds(&h.journal(&s).await),
        [
            "observer_attached",
            "observer_attached",
            "observer_detached",
            "observer_detached"
        ]
    );
}

/// A drain that finishes after the claim refused a start's run, before the
/// start reads the refusal, leaves the start's answer as the claim's
/// refusal rather than a shutdown: for `start_accepted`, and for
/// `start_attached`, whose wait for its attach's turn races the drain.
#[tokio::test]
async fn a_drain_after_the_claim_refused_a_start_still_answers_already_claimed() {
    for attached in [false, false, true, true, true, true, true, true] {
        let gate = Arc::new(Notify::new());
        let h = observe::harness_gating(
            TestPreparer::new(&["a"], Vec::new()),
            DEFAULT_RETENTION,
            &gate,
            observe::observer_detached,
        );
        let s = session("s1");
        let claimant = h
            .runtime
            .attach(&s, Attach::claiming(ClaimToken::mint()))
            .await
            .unwrap();
        let collector = h.runtime.attach(&s, Attach::collecting()).await.unwrap();
        // The collector's detach is held in the store, so the start's
        // `Accepted` waits behind it.
        drop(collector);

        let mut start: std::pin::Pin<Box<dyn Future<Output = Result<RunId, StartError>> + Send>> =
            if attached {
                Box::pin({
                    let runtime = Arc::clone(&h.runtime);
                    async move {
                        runtime
                            .start_attached(
                                on_session("s1", "q"),
                                Attach::claiming(ClaimToken::mint()),
                            )
                            .await
                            .map(|admitted| admitted.run)
                    }
                })
            } else {
                Box::pin({
                    let runtime = Arc::clone(&h.runtime);
                    async move {
                        runtime
                            .start_accepted(on_session("s1", "q"))
                            .await
                            .map(AcceptedStart::into_snapshot)
                            .map(|snapshot| snapshot.facts().run().run_id)
                    }
                })
            };
        assert!(
            tokio::time::timeout(Duration::from_millis(20), start.as_mut())
                .await
                .is_err(),
            "the start waits behind the detach"
        );
        let record = h
            .runtime
            .shared
            .lock_sessions()
            .get(&s)
            .and_then(|session| session.lock().live.clone())
            .expect("the start is admitted");
        gate.notify_one();
        tokio::time::timeout(PATIENCE, record.settled())
            .await
            .expect("the claim refuses the run");
        h.runtime.drain(Duration::ZERO).await;

        match start.await {
            Err(StartError::AlreadyClaimed { by }) => assert_eq!(by, claimant.observer().id),
            other => panic!("attached={attached}: expected AlreadyClaimed, got {other:?}"),
        }
        drop(claimant);
    }
}

/// An observer that only collects holds no claim, so the start runs.
#[tokio::test]
async fn start_accepted_runs_on_a_session_whose_only_observer_collects() {
    let h = harness(TestPreparer::new(&["a"], vec![Prepared::Fake(Vec::new())]));
    let s = session("s1");
    let collector = h.runtime.attach(&s, Attach::collecting()).await.unwrap();

    let snapshot = h
        .runtime
        .start_accepted(on_session("s1", "q"))
        .await
        .map(AcceptedStart::into_snapshot)
        .unwrap();
    assert_eq!(
        h.ended(snapshot.facts().run().run_id).await.run().status,
        RunStatus::Finished
    );
    drop(collector);
}

/// On a session that has both a claimant and a live run, the start is
/// refused as busy. With `fail_on_agent_mismatch` and the wrong agent, the
/// mismatch error wins over both.
#[tokio::test]
async fn start_accepted_on_a_claimed_busy_session_gets_the_live_run_or_the_agent_mismatch() {
    let gate = Arc::new(Notify::new());
    let h = harness(TestPreparer::new(
        &["a", "b"],
        vec![Prepared::Fake(vec![Step::Wait(Arc::clone(&gate))])],
    ));
    let s = session("s1");
    let claimant = h
        .runtime
        .attach(&s, Attach::claiming(ClaimToken::mint()))
        .await
        .unwrap();
    let live = h.runtime.start(on_session("s1", "q")).await.unwrap();
    wait_for_row(&h, live, "is accepted", |_| true).await;

    let busy = h
        .runtime
        .start_accepted(on_session("s1", "q"))
        .await
        .map(AcceptedStart::into_snapshot);
    assert!(
        matches!(busy, Err(StartError::RunInProgress(run)) if run == live),
        "{busy:?}"
    );
    let other_agent = h
        .runtime
        .start_accepted(matching_agent_on("s1", Some("b")))
        .await
        .map(AcceptedStart::into_snapshot)
        .map(|snapshot| snapshot.facts().run().run_id);
    assert_agent_mismatch(&other_agent, &s, "a", "b");

    gate.notify_one();
    assert_eq!(h.ended(live).await.run().status, RunStatus::Finished);
    drop(claimant);
}

/// Once the claimant detaches, the same start that was refused now runs.
#[tokio::test]
async fn start_accepted_runs_once_the_claimant_has_detached() {
    let h = harness(TestPreparer::new(&["a"], vec![Prepared::Fake(Vec::new())]));
    let s = session("s1");
    let claimant = h
        .runtime
        .attach(&s, Attach::claiming(ClaimToken::mint()))
        .await
        .unwrap();
    let refused = h
        .runtime
        .start_accepted(on_session("s1", "q"))
        .await
        .map(AcceptedStart::into_snapshot);
    assert!(
        matches!(refused, Err(StartError::AlreadyClaimed { .. })),
        "{refused:?}"
    );

    claimant.detach().await;
    let snapshot = h
        .runtime
        .start_accepted(on_session("s1", "q"))
        .await
        .map(AcceptedStart::into_snapshot)
        .unwrap();
    assert_eq!(
        h.ended(snapshot.facts().run().run_id).await.run().status,
        RunStatus::Finished
    );
}

/// A start that presents the claim's token runs on the claimed session,
/// with no observer of its own. One with another token is refused, as one
/// with none is.
#[tokio::test]
async fn start_accepted_with_the_claims_token_runs_on_the_claimed_session() {
    let h = harness(TestPreparer::new(&["a"], vec![Prepared::Fake(Vec::new())]));
    let s = session("s1");
    let token = ClaimToken::mint();
    let claimant = h
        .runtime
        .attach(&s, Attach::claiming(token.clone()))
        .await
        .unwrap();

    let other_token = h
        .runtime
        .start_accepted(StartRun {
            claim_token: Some(ClaimToken::mint()),
            ..on_session("s1", "q")
        })
        .await
        .map(AcceptedStart::into_snapshot);
    assert!(
        matches!(&other_token, Err(StartError::AlreadyClaimed { by }) if by == &claimant.observer().id),
        "{other_token:?}"
    );

    let snapshot = h
        .runtime
        .start_accepted(StartRun {
            claim_token: Some(token),
            ..on_session("s1", "q")
        })
        .await
        .map(AcceptedStart::into_snapshot)
        .unwrap();
    let run = snapshot.facts().run().run_id;
    assert_eq!(h.ended(run).await.run().status, RunStatus::Finished);
    assert_eq!(
        h.runtime.observer_counts(&s).unwrap().claiming,
        1,
        "the start took no claim of its own"
    );
    drop(claimant);
}

/// A token presented on a session nobody claims changes nothing: the start
/// runs and takes no claim.
#[tokio::test]
async fn start_accepted_with_a_token_on_an_unclaimed_session_takes_no_claim() {
    let h = harness(TestPreparer::new(&["a"], vec![Prepared::Fake(Vec::new())]));
    let s = session("s1");
    let snapshot = h
        .runtime
        .start_accepted(StartRun {
            claim_token: Some(ClaimToken::mint()),
            ..on_session("s1", "q")
        })
        .await
        .map(AcceptedStart::into_snapshot)
        .unwrap();
    let run = snapshot.facts().run().run_id;
    assert_eq!(h.ended(run).await.run().status, RunStatus::Finished);
    assert!(
        !kinds(&h.journal(&s).await).contains(&"observer_attached"),
        "the start attached no observer"
    );
}
