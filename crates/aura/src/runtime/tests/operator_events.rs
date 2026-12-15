//! What the runtime tells an operator: a session's journal that keeps
//! refusing an owed event, and a start refused before its run is admitted.

use futures::{FutureExt, StreamExt};

use super::refusals::session;
use super::*;
use crate::conversation::LANES_PER_CONVERSATION;
use crate::journal::{RefusalClass, SessionJournalStalled};

/// How long, on the paused clock, a test waits for a journal that retries a
/// lasting refusal every 5s.
const RETRY_PATIENCE: Duration = Duration::from_secs(600);

/// Whether the given payload is a run's `ClaimsExhausted`, for a refusing
/// store.
fn claims_exhausted(payload: &SessionEventPayload) -> bool {
    matches!(
        payload,
        SessionEventPayload::Lifecycle(LifecycleEvent::ClaimsExhausted)
    )
}

/// Every operator event the given stream holds now, without waiting.
fn operator_events_sent(events: &mut OperatorEvents) -> Vec<OperatorItem> {
    let mut sent = Vec::new();
    while let Some(Some(item)) = events.next().now_or_never() {
        sent.push(item);
    }
    sent
}

/// The stalled journals among the given operator events.
fn stalls(items: &[OperatorItem]) -> Vec<SessionJournalStalled> {
    items
        .iter()
        .filter_map(|item| match item {
            OperatorItem::Event(OperatorEvent::SessionJournalStalled(stalled)) => {
                Some(stalled.clone())
            }
            _ => None,
        })
        .collect()
}

/// The refused starts among the given operator events.
fn refused_starts(items: &[OperatorItem]) -> Vec<StartRefused> {
    items
        .iter()
        .filter_map(|item| match item {
            OperatorItem::Event(OperatorEvent::StartRefused(refused)) => Some(refused.clone()),
            _ => None,
        })
        .collect()
}

/// Waits until the given store has refused the given number of appends.
async fn until_refused(refusing: &RefusingOnceArmed, count: usize) {
    tokio::time::timeout(RETRY_PATIENCE, async {
        while refusing.refusals_made() < count {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("the store did not refuse {count} appends in time"));
}

/// A run on `s1` whose claimant has left while the store refuses the
/// run's `ClaimsExhausted` as the given refusal, with an operator events
/// stream opened before the claimant left.
async fn claimant_left_while_refused(
    refusal: Refusal,
) -> (Harness, Arc<RefusingOnceArmed>, RunId, OperatorEvents) {
    let (h, refusing) = harness_refusing(
        TestPreparer::new(&["a"], vec![Prepared::Fake(vec![Step::Stall])]),
        claims_exhausted,
        refusal,
    );
    let claimant = h
        .runtime
        .attach(&session("s1"), Attach::claiming(ClaimToken::mint()))
        .await
        .unwrap();
    let run = h.runtime.start(on_session("s1", "q")).await.unwrap();
    eventually("the run is running", || {
        h.runtime
            .facts(&run)
            .is_some_and(|facts| facts.run().status == RunStatus::Running)
    })
    .await;
    let events = h.runtime.operator_events();
    match refusal {
        Refusal::Conflict => refusing.arm(1),
        Refusal::FailedRequest | Refusal::Recoverable => refusing.arm_for_good(),
    }
    drop(claimant);
    (h, refusing, run, events)
}

/// The `ClaimsExhausted` the store took for the given run.
async fn journaled_claims_exhausted(h: &Harness) -> Arc<SessionEvent> {
    h.journal(&session("s1"))
        .await
        .into_iter()
        .find(|event| claims_exhausted(&event.payload))
        .expect("the ClaimsExhausted landed")
}

/// Checks the stalled journals an owed event sent while the store refused
/// it the given number of times with the given class: one for each refused
/// try from the fifth, with the attempt rising, naming the event as it
/// landed.
async fn assert_one_stall_per_refused_try_from_the_fifth(
    h: &Harness,
    refused_tries: usize,
    refusal_class: RefusalClass,
    sent: &[OperatorItem],
) {
    let landed = journaled_claims_exhausted(h).await;
    let attempts: Vec<u32> = stalls(sent).iter().map(|stalled| stalled.attempt).collect();
    let expected: Vec<u32> = (5..=u32::try_from(refused_tries).unwrap()).collect();
    assert_eq!(attempts, expected);
    for stalled in stalls(sent) {
        assert_eq!(
            stalled,
            SessionJournalStalled {
                session_id: session("s1"),
                run_id: landed.run_id,
                event_id: landed.id,
                event_type: Some("claims_exhausted".to_owned()),
                attempt: stalled.attempt,
                refusal_class,
            }
        );
    }
}

/// An owed event the store refuses as lasting sends nothing on its first
/// four tries, then a stalled journal on its fifth and on each refused try
/// after it, with the attempt rising, until it lands.
#[tokio::test(start_paused = true)]
async fn a_lasting_refusal_signals_a_stalled_journal_from_the_fifth_try_until_it_lands() {
    let (h, refusing, run, mut events) = claimant_left_while_refused(Refusal::FailedRequest).await;

    until_refused(&refusing, 4).await;
    assert_eq!(stalls(&operator_events_sent(&mut events)), []);
    until_refused(&refusing, 7).await;
    refusing.arm(0);
    h.ended(run).await;
    tokio::time::sleep(Duration::from_secs(60)).await;

    let sent = operator_events_sent(&mut events);
    assert_one_stall_per_refused_try_from_the_fifth(
        &h,
        refusing.refusals_made(),
        RefusalClass::Request,
        &sent,
    )
    .await;
}

/// A refusal a later try can pass counts its tries the same way.
#[tokio::test(start_paused = true)]
async fn a_recoverable_refusal_counts_its_tries_the_same_way() {
    let (h, refusing, run, mut events) = claimant_left_while_refused(Refusal::Recoverable).await;

    until_refused(&refusing, 8).await;
    refusing.arm(0);
    h.ended(run).await;
    tokio::time::sleep(Duration::from_secs(60)).await;

    let sent = operator_events_sent(&mut events);
    assert_one_stall_per_refused_try_from_the_fifth(
        &h,
        refusing.refusals_made(),
        RefusalClass::Recoverable,
        &sent,
    )
    .await;
}

/// A conflict fences the journal (two writers detected) and sends no
/// stalled journal.
#[tokio::test(start_paused = true)]
async fn a_conflict_signals_no_stalled_journal() {
    let (_h, refusing, _run, mut events) = claimant_left_while_refused(Refusal::Conflict).await;

    until_refused(&refusing, 1).await;
    tokio::time::sleep(Duration::from_secs(120)).await;

    assert_eq!(stalls(&operator_events_sent(&mut events)), []);
}

/// A reader that joins while the journal is stalled hears of the next
/// refused try, within one retry.
#[tokio::test(start_paused = true)]
async fn a_reader_that_joins_late_hears_the_next_refused_try() {
    let (h, refusing, run, _early) = claimant_left_while_refused(Refusal::FailedRequest).await;
    until_refused(&refusing, 6).await;

    let mut late = h.runtime.operator_events();
    let heard = tokio::time::timeout(
        crate::journal::writes::LASTING_REFUSAL_WAIT + Duration::from_secs(1),
        late.next(),
    )
    .await
    .expect("a refused try comes within one retry");

    match heard {
        Some(OperatorItem::Event(OperatorEvent::SessionJournalStalled(stalled))) => {
            assert!(stalled.attempt >= 6, "{stalled:?}");
            assert_eq!(stalled.run_id, Some(run));
            assert_eq!(stalled.event_type.as_deref(), Some("claims_exhausted"));
        }
        other => panic!("not a stalled journal: {other:?}"),
    }
}

/// The runtime reports no refused start itself, since only the boundary
/// that answers a start knows how it answered. A start refused because its
/// session has a run going, or every lane of its conversation does, says
/// so as `session_busy`.
#[tokio::test]
async fn a_start_on_a_busy_session_is_refused_as_session_busy_and_sends_nothing() {
    let h = harness(TestPreparer::new(
        &["a"],
        vec![
            Prepared::Fake(vec![Step::Stall]),
            Prepared::Fake(vec![Step::Stall]),
            Prepared::Fake(vec![Step::Stall]),
            Prepared::Fake(vec![Step::Stall]),
            Prepared::Fake(vec![Step::Stall]),
        ],
    ));
    h.runtime.start(on_session("s1", "q")).await.unwrap();
    for _ in 0..LANES_PER_CONVERSATION {
        h.runtime
            .start(StartRun {
                target: RunTarget::Conversation {
                    chat: session("c1"),
                },
                ..StartRun::new("q")
            })
            .await
            .unwrap();
    }
    let mut events = h.runtime.operator_events();

    let Err(busy) = h.runtime.start(on_session("s1", "again")).await else {
        panic!("the busy session refuses the start");
    };
    assert!(matches!(busy, StartError::RunInProgress(_)), "{busy:?}");
    assert_eq!(
        busy.refusal_before_admission(),
        Some(StartRefusalReason::SessionBusy)
    );
    let Err(every_lane_busy) = h
        .runtime
        .start(StartRun {
            target: RunTarget::Conversation {
                chat: session("c1"),
            },
            ..StartRun::new("again")
        })
        .await
    else {
        panic!("the busy conversation refuses the start");
    };
    assert!(
        matches!(every_lane_busy, StartError::ConversationBusy { .. }),
        "{every_lane_busy:?}"
    );
    assert_eq!(
        every_lane_busy.refusal_before_admission(),
        Some(StartRefusalReason::SessionBusy)
    );

    assert_eq!(refused_starts(&operator_events_sent(&mut events)), []);
}

/// A start on a session whose claim another token holds is refused as
/// `session_claimed`.
#[tokio::test]
async fn a_start_on_a_claimed_session_is_refused_as_session_claimed() {
    let h = harness(TestPreparer::new(&["a"], vec![Prepared::Fake(Vec::new())]));
    let _claimant = h
        .runtime
        .attach(&session("s1"), Attach::claiming(ClaimToken::mint()))
        .await
        .unwrap();
    let mut events = h.runtime.operator_events();

    let refused = h
        .runtime
        .start_accepted(on_session("s1", "q"))
        .await
        .map(AcceptedStart::into_snapshot);
    let Err(refused) = refused else {
        panic!("the claim refuses the start");
    };
    assert!(
        matches!(refused, StartError::AlreadyClaimed { .. }),
        "{refused:?}"
    );
    assert_eq!(
        refused.refusal_before_admission(),
        Some(StartRefusalReason::SessionClaimed)
    );

    assert_eq!(refused_starts(&operator_events_sent(&mut events)), []);
}

/// A start that checks the agent, on another agent's session, is refused
/// as `agent_mismatch`.
#[tokio::test]
async fn a_start_on_another_agents_session_is_refused_as_agent_mismatch() {
    let h = harness(TestPreparer::new(
        &["a", "b"],
        vec![Prepared::Fake(vec![Step::Stall])],
    ));
    let first = h.runtime.start(on_session("s1", "q")).await.unwrap();
    wait_for_row(&h, first, "is accepted", |_| true).await;

    let Err(refused) = h
        .runtime
        .start(StartRun {
            agent: Some("b".to_owned()),
            fail_on_agent_mismatch: true,
            ..on_session("s1", "q")
        })
        .await
    else {
        panic!("the session's agent refuses the start");
    };
    assert!(
        matches!(refused, StartError::SessionAgentMismatch { .. }),
        "{refused:?}"
    );
    assert_eq!(
        refused.refusal_before_admission(),
        Some(StartRefusalReason::AgentMismatch)
    );
}

/// The counters a stalled journal and a refused start add to are served on
/// the Prometheus endpoint, and no label of any series holds an id.
#[cfg(feature = "otel")]
#[tokio::test(start_paused = true)]
async fn the_counters_hold_a_stall_and_a_refused_start_with_no_id_in_a_label() {
    crate::metrics::init(false).expect("metrics init");
    let (h, refusing, run, _events) = claimant_left_while_refused(Refusal::FailedRequest).await;
    until_refused(&refusing, 6).await;
    h.runtime.report_start_refused(StartRefused {
        ingress: StartIngress::RunsApi,
        session_id: Some(session("s1")),
        agent: Some("a".to_owned()),
        reason: StartRefusalReason::SessionBusy,
        status: 409,
    });
    refusing.arm(0);
    h.ended(run).await;
    let landed = journaled_claims_exhausted(&h).await;

    let text = crate::metrics::render_prometheus().expect("render");

    for series in [
        r#"aura_journal_refused_attempts_total{aura_refusal_class="request"}"#,
        r#"aura_journal_stalled_signals_total{aura_refusal_class="request"}"#,
        r#"aura_runtime_refused_starts_total{aura_ingress="runs_api",aura_reason="session_busy"}"#,
    ] {
        assert!(text.contains(series), "missing `{series}` in:\n{text}");
    }
    for id in [
        run.to_string(),
        landed.id.to_string(),
        session("s1").to_string(),
    ] {
        let label_value = format!("=\"{id}\"");
        assert!(
            !text.contains(&label_value),
            "`{id}` is a label value in:\n{text}"
        );
    }
}

/// A start whose run's `Accepted` landed was admitted, so it sends nothing
/// even when the observer it attaches is refused after that.
#[tokio::test]
async fn a_start_whose_attach_is_refused_after_its_accepted_landed_sends_nothing() {
    let (h, refusing) = harness_refusing(
        TestPreparer::new(&["a"], vec![Prepared::Fake(vec![Step::Stall])]),
        super::observe::observer_attached,
        Refusal::FailedRequest,
    );
    refusing.arm(1);
    let mut events = h.runtime.operator_events();

    let started = h
        .runtime
        .start_attached(on_session("s1", "q"), Attach::claiming(ClaimToken::mint()))
        .await;
    let Err(refused) = started else {
        panic!("the start's attach is refused");
    };
    assert!(
        matches!(
            refused,
            StartError::FailedAfterAccepted {
                failure: FailureAfterAccepted::AttachRefused(AttachError::Store(_)),
                ..
            }
        ),
        "{refused:?}"
    );
    assert_eq!(refused.refusal_before_admission(), None);
    assert!(
        h.journal(&session("s1")).await.iter().any(|event| matches!(
            event.payload,
            SessionEventPayload::Lifecycle(LifecycleEvent::Accepted { .. })
        )),
        "the run's `Accepted` landed: {refused:?}"
    );

    assert_eq!(refused_starts(&operator_events_sent(&mut events)), []);
}

/// A run store that refuses every write of a run's facts.
struct RunStoreRefusingWrites {
    inner: Arc<InMemoryRunStore>,
}

#[async_trait]
impl RunStore for RunStoreRefusingWrites {
    async fn put(&self, _facts: &RunFacts) -> Result<(), SessionStoreError> {
        Err(SessionStoreError::Request {
            reason: "the run store takes no writes".to_owned(),
        })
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
        self.inner.newest_per_session(filter).await
    }
}

/// A run store that refuses or panics on the facts of a journaled event is
/// counted as a projection failure, each under a label of its own.
#[cfg(feature = "otel")]
#[tokio::test]
async fn a_run_store_refusing_or_panicking_on_a_runs_facts_is_counted_as_a_projection_failure() {
    crate::metrics::init(false).expect("metrics init");
    let runs = Arc::new(InMemoryRunStore::new());
    let refusing = harness_over(
        TestPreparer::new(&["a"], vec![Prepared::Fake(Vec::new())]),
        DEFAULT_RETENTION,
        Arc::new(RunStoreRefusingWrites {
            inner: Arc::clone(&runs),
        }),
        runs,
    );
    let run = refusing.runtime.start(on_session("s1", "q")).await.unwrap();
    refusing.ended(run).await;
    let runs = Arc::new(InMemoryRunStore::new());
    let panicking = harness_over(
        TestPreparer::new(&["a"], vec![Prepared::Fake(Vec::new())]),
        DEFAULT_RETENTION,
        Arc::new(PanickingRunStore {
            inner: Arc::clone(&runs),
            ending_writes: std::sync::atomic::AtomicUsize::new(0),
        }),
        runs,
    );
    let run = panicking
        .runtime
        .start(on_session("s1", "q"))
        .await
        .unwrap();
    panicking.ended(run).await;

    let text = crate::metrics::render_prometheus().expect("render");
    for series in [
        r#"aura_journal_projection_failures_total{aura_failure="run_store_write_refused"}"#,
        r#"aura_journal_projection_failures_total{aura_failure="run_store_write_panicked"}"#,
    ] {
        assert!(text.contains(series), "missing `{series}` in:\n{text}");
    }
}
