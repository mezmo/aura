//! Session history tests: a run whose history comes from its session starts
//! with the conversation its session's journal holds, and the fold over the
//! journal store's events alone gives the same history.

use aura_events::run::{HistoryMessage, HistorySource};

use super::*;
use crate::runtime::history::{history_from_session_events, message_for_model};

fn session(name: &str) -> SessionId {
    SessionId::new(name).unwrap()
}

/// A start on the given session whose history comes from the session.
fn from_session(session: &str, prompt: &str) -> StartRun {
    StartRun {
        history: RunHistory::FromSession,
        ..on_session(session, prompt)
    }
}

/// A fake agent that answers with the given text and finishes.
fn answering(answer: &str) -> Prepared {
    Prepared::Described(Fake::single(vec![Step::Emit(Box::new(
        AgentEventPayload::TextDelta {
            content: answer.to_owned(),
        },
    ))]))
}

/// A fake agent that answers with the given text, then runs until `gate` is
/// notified or the run is stopped.
fn answering_after(answer: &str, gate: &Arc<Notify>) -> Prepared {
    Prepared::Described(Fake::single(vec![
        Step::Emit(Box::new(AgentEventPayload::TextDelta {
            content: answer.to_owned(),
        })),
        Step::Wait(Arc::clone(gate)),
    ]))
}

impl Harness {
    /// The history the `n`th fake agent's `stream` was given, from 0.
    fn history_streamed(&self, n: usize) -> Vec<Message> {
        self.preparer.streamed.lock().unwrap()[n].history.clone()
    }

    /// The history the fold over the journal store's events alone gives the
    /// given run, as the model reads it.
    async fn history_folded(&self, session: &SessionId, run: RunId) -> Vec<Message> {
        let journal = self.journal(session).await;
        history_from_session_events(journal.iter().map(AsRef::as_ref), run)
            .expect("the session's journal folds")
            .into_iter()
            .map(message_for_model)
            .collect()
    }

    /// The given run's `Accepted`, as the journal store holds it.
    async fn accepted_of(&self, session: &SessionId, run: RunId) -> LifecycleEvent {
        self.journal(session)
            .await
            .iter()
            .filter(|event| event.run_id == Some(run))
            .find_map(|event| match &event.payload {
                SessionEventPayload::Lifecycle(accepted @ LifecycleEvent::Accepted { .. }) => {
                    Some(accepted.clone())
                }
                _ => None,
            })
            .expect("the run's Accepted is in the journal store")
    }
}

/// A run whose history comes from the session starts with the prompt, by
/// its author, and the answer of each run before it, and so does the fold of
/// the journal store's events alone. A run whose history came from the
/// session keeps the conversation for the run after it. Its `Accepted`
/// journals where its history comes from and no history.
#[tokio::test]
async fn a_run_from_the_session_starts_with_the_turns_of_the_runs_before_it() {
    let h = harness(TestPreparer::new(
        &["a"],
        vec![answering("one"), answering("two"), answering("three")],
    ));
    let s = session("s1");

    let first = h
        .runtime
        .start(StartRun {
            prompt_author: Some("U1".parse().unwrap()),
            ..on_session("s1", "q1")
        })
        .await
        .unwrap();
    h.ended(first).await;
    let second = h.runtime.start(from_session("s1", "q2")).await.unwrap();
    h.ended(second).await;
    let third = h.runtime.start(from_session("s1", "q3")).await.unwrap();
    h.ended(third).await;

    let after_first = vec![Message::user("U1: q1"), Message::assistant("one")];
    assert_eq!(h.preparer.streamed.lock().unwrap()[1].prompt, "q2");
    assert_eq!(h.history_streamed(1), after_first);
    assert_eq!(h.history_folded(&s, second).await, after_first);

    let after_second = [
        after_first,
        vec![Message::user("q2"), Message::assistant("two")],
    ]
    .concat();
    assert_eq!(h.history_streamed(2), after_second);
    assert_eq!(h.history_folded(&s, third).await, after_second);

    let LifecycleEvent::Accepted {
        history,
        history_source,
        ..
    } = h.accepted_of(&s, second).await
    else {
        unreachable!("accepted_of finds an Accepted");
    };
    assert_eq!(history_source, HistorySource::Session);
    assert_eq!(history, Vec::<HistoryMessage>::new());
}

/// A fold for a run whose `Started` the journal no longer holds stops at
/// the run's ending, so the runs after it stay out of its history.
#[tokio::test]
async fn a_fold_stops_at_a_runs_ending_when_its_started_is_gone() {
    let h = harness(TestPreparer::new(
        &["a"],
        vec![answering("one"), answering("two"), answering("three")],
    ));
    let s = session("s1");
    let first = h.runtime.start(on_session("s1", "q1")).await.unwrap();
    h.ended(first).await;
    let second = h.runtime.start(from_session("s1", "q2")).await.unwrap();
    h.ended(second).await;
    let third = h.runtime.start(from_session("s1", "q3")).await.unwrap();
    h.ended(third).await;

    let journal = h.journal(&s).await;
    let without_second_started = journal.iter().map(AsRef::as_ref).filter(|event| {
        !(event.run_id == Some(second)
            && matches!(
                event.payload,
                SessionEventPayload::Lifecycle(LifecycleEvent::Started { .. })
            ))
    });
    let folded: Vec<Message> = history_from_session_events(without_second_started, second)
        .expect("the session's journal folds")
        .into_iter()
        .map(message_for_model)
        .collect();
    assert_eq!(folded, [Message::user("q1"), Message::assistant("one")]);
}

/// A run whose start supplied its history replaces the conversation with
/// that history, and the runs from the session after it start from there.
#[tokio::test]
async fn a_run_with_supplied_history_replaces_the_conversation() {
    let h = harness(TestPreparer::new(
        &["a"],
        vec![answering("one"), answering("two"), answering("three")],
    ));
    let s = session("s1");

    let first = h.runtime.start(on_session("s1", "q1")).await.unwrap();
    h.ended(first).await;
    let second = h
        .runtime
        .start(StartRun {
            history: RunHistory::Supplied(vec![
                Message::user("x").into(),
                Message::assistant("y").into(),
            ]),
            ..on_session("s1", "q2")
        })
        .await
        .unwrap();
    h.ended(second).await;
    let third = h.runtime.start(from_session("s1", "q3")).await.unwrap();
    h.ended(third).await;

    let expected = vec![
        Message::user("x"),
        Message::assistant("y"),
        Message::user("q2"),
        Message::assistant("two"),
    ];
    assert_eq!(h.history_streamed(2), expected);
    assert_eq!(h.history_folded(&s, third).await, expected);
}

/// A run from the session on a session with no runs before it starts with
/// no history.
#[tokio::test]
async fn a_run_from_a_fresh_session_starts_with_no_history() {
    let h = harness(TestPreparer::new(&["a"], vec![answering("one")]));
    let s = session("s1");

    let run = h.runtime.start(from_session("s1", "q1")).await.unwrap();
    assert_eq!(h.ended(run).await.run().status, RunStatus::Finished);

    assert_eq!(h.history_streamed(0), Vec::<Message>::new());
    assert_eq!(h.history_folded(&s, run).await, Vec::<Message>::new());
}

/// A queued run from the session starts with the turn of the run it waited
/// behind, once.
#[tokio::test]
async fn a_queued_run_from_the_session_holds_the_run_it_waited_behind_once() {
    let gate = Arc::new(Notify::new());
    let h = harness(TestPreparer::new(
        &["a"],
        vec![answering_after("one", &gate), answering("two")],
    ));
    let s = session("s1");

    let first = h.runtime.start(on_session("s1", "q1")).await.unwrap();
    let second = h
        .runtime
        .start(StartRun {
            when_busy: WhenBusy::Queue,
            ..from_session("s1", "q2")
        })
        .await
        .unwrap();
    h.run_reads(second, RunStatus::Queued).await;
    gate.notify_one();
    h.ended(first).await;
    h.ended(second).await;

    let expected = vec![Message::user("q1"), Message::assistant("one")];
    assert_eq!(h.history_streamed(1), expected);
    assert_eq!(h.history_folded(&s, second).await, expected);
}

/// A queued run whose start supplied its history replaces the conversation
/// with the history it started with: its own, then the turns of the runs
/// that ended while it waited.
#[tokio::test]
async fn a_queued_run_with_supplied_history_replaces_the_conversation_with_what_it_started_with() {
    let gate = Arc::new(Notify::new());
    let h = harness(TestPreparer::new(
        &["a"],
        vec![
            answering_after("one", &gate),
            answering("two"),
            answering("three"),
        ],
    ));
    let s = session("s1");

    let first = h.runtime.start(on_session("s1", "q1")).await.unwrap();
    let second = h
        .runtime
        .start(StartRun {
            history: RunHistory::Supplied(vec![
                Message::user("x").into(),
                Message::assistant("y").into(),
            ]),
            when_busy: WhenBusy::Queue,
            ..on_session("s1", "q2")
        })
        .await
        .unwrap();
    h.run_reads(second, RunStatus::Queued).await;
    gate.notify_one();
    h.ended(first).await;
    h.ended(second).await;
    let third = h.runtime.start(from_session("s1", "q3")).await.unwrap();
    h.ended(third).await;

    let second_started_with = vec![
        Message::user("x"),
        Message::assistant("y"),
        Message::user("q1"),
        Message::assistant("one"),
    ];
    assert_eq!(h.history_streamed(1), second_started_with);
    let expected = [
        second_started_with,
        vec![Message::user("q2"), Message::assistant("two")],
    ]
    .concat();
    assert_eq!(h.history_streamed(2), expected);
    assert_eq!(h.history_folded(&s, third).await, expected);
}

/// A cancelled run before a run from the session gives its text so far and
/// a note, never the cancel's reason.
#[tokio::test]
async fn a_cancelled_run_gives_its_text_so_far_and_a_note() {
    let gate = Arc::new(Notify::new());
    let h = harness(TestPreparer::new(
        &["a"],
        vec![answering_after("half an answer", &gate), answering("two")],
    ));
    let s = session("s1");

    let first = h.runtime.start(on_session("s1", "q1")).await.unwrap();
    h.run_reads(first, RunStatus::Running).await;
    h.runtime.cancel(
        &first,
        CancelCause::External,
        Some("secret reason".to_owned()),
    );
    assert_eq!(h.ended(first).await.run().status, RunStatus::Cancelled);
    let second = h.runtime.start(from_session("s1", "q2")).await.unwrap();
    h.ended(second).await;

    let expected = vec![
        Message::user("q1"),
        Message::assistant("half an answer\n\n[Cancelled before the answer was finished]"),
    ];
    assert_eq!(h.history_streamed(1), expected);
    assert_eq!(h.history_folded(&s, second).await, expected);
}

/// A journal store that refuses every read once it is armed.
struct RefusingReads {
    inner: Arc<dyn JournalStore>,
    armed: std::sync::atomic::AtomicBool,
}

#[async_trait]
impl JournalStore for RefusingReads {
    async fn append(
        &self,
        session: &SessionId,
        expected: Option<SequenceNumber>,
        id: SessionEventId,
        run_id: Option<RunId>,
        at: aura_events::Timestamp,
        payload: SessionEventPayload,
    ) -> Result<Arc<SessionEvent>, SessionStoreError> {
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
        if self.armed.load(std::sync::atomic::Ordering::SeqCst) {
            return Err(SessionStoreError::Request {
                reason: "the store is down".to_owned(),
            });
        }
        self.inner.read(session, from, to, limit).await
    }

    async fn latest(
        &self,
        session: &SessionId,
    ) -> Result<Option<SequenceNumber>, SessionStoreError> {
        self.inner.latest(session).await
    }
}

/// A run from the session whose session's journal cannot be read fails
/// without preparing its agent, and so without `Started`.
#[tokio::test]
async fn a_run_from_the_session_fails_without_starting_when_its_journal_cannot_be_read() {
    let runs = Arc::new(InMemoryRunStore::new());
    let journals = Arc::new(InMemoryJournalStore::new());
    let store = Arc::new(RefusingReads {
        inner: Arc::clone(&journals) as Arc<dyn JournalStore>,
        armed: std::sync::atomic::AtomicBool::new(true),
    });
    let h = harness_with(
        TestPreparer::new(&["a"], vec![answering("one")]),
        DEFAULT_RETENTION,
        Arc::clone(&runs) as Arc<dyn RunStore>,
        runs,
        Arc::clone(&store) as Arc<dyn JournalStore>,
        journals,
    );
    let s = session("s1");

    let run = h.runtime.start(from_session("s1", "q1")).await.unwrap();
    assert_eq!(h.ended(run).await.run().status, RunStatus::Failed);

    let journal = h.journal(&s).await;
    assert_eq!(kinds(&journal), ["accepted", "failed"]);
    let Some(SessionEventPayload::Lifecycle(LifecycleEvent::Failed { error, .. })) =
        journal.last().map(|event| &event.payload)
    else {
        panic!("the run ends Failed");
    };
    assert!(
        error.contains("could not be read from its session's journal"),
        "{error}"
    );
    assert!(h.preparer.streamed.lock().unwrap().is_empty());
}
