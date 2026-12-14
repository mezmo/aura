//! Author tests: the prompt and the user messages of a start's history may
//! name who wrote them. Each author is journaled on the run's `Accepted`
//! apart from its message's text, and reaches the model at the start of
//! that text, as `<author>: <text>`. A queued run reads its own authors back
//! from its `Accepted`, and an earlier run's prompt keeps its author in the
//! history the queued run gains.

use aura_events::message_author::MessageAuthor;

use super::*;
use crate::runtime::EarlierMessage;

fn author(name: &str) -> MessageAuthor {
    name.parse().expect("an author")
}

/// A user's text by the given author.
fn by(name: &str, text: &str) -> EarlierMessage {
    EarlierMessage::Authored {
        author: author(name),
        text: text.to_owned(),
    }
}

/// A start on the given session whose prompt the given author wrote.
fn written_by(name: &str, session: &str, prompt: &str) -> StartRun {
    StartRun {
        prompt_author: Some(author(name)),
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
/// notified.
fn answering_after(answer: &str, gate: &Arc<Notify>) -> Prepared {
    Prepared::Described(Fake::single(vec![
        Step::Emit(Box::new(AgentEventPayload::TextDelta {
            content: answer.to_owned(),
        })),
        Step::Wait(Arc::clone(gate)),
    ]))
}

impl Harness {
    /// The given run's `Accepted` and `Started`, as the journal store holds
    /// them.
    async fn accepted_and_started(
        &self,
        session: &SessionId,
        run: RunId,
    ) -> (LifecycleEvent, LifecycleEvent) {
        let journal = self.journal(session).await;
        let of_run = |wanted: fn(&LifecycleEvent) -> bool| {
            journal
                .iter()
                .filter(|event| event.run_id == Some(run))
                .find_map(|event| match &event.payload {
                    SessionEventPayload::Lifecycle(lifecycle) if wanted(lifecycle) => {
                        Some(lifecycle.clone())
                    }
                    _ => None,
                })
                .expect("the run's event is in the journal store")
        };
        (
            of_run(|event| matches!(event, LifecycleEvent::Accepted { .. })),
            of_run(|event| matches!(event, LifecycleEvent::Started { .. })),
        )
    }
}

/// The prompt's author and a user history message's author reach the model
/// at the start of their text. The run's `Accepted` keeps each author apart
/// from its text, and its `Started` names the prompt as the start gave it.
#[tokio::test]
async fn each_author_reaches_the_model_at_the_start_of_their_message() {
    let h = harness(TestPreparer::new(&["a"], vec![answering("done")]));

    let run = h
        .runtime
        .start(StartRun {
            history: RunHistory::Supplied(vec![
                by("U1", "before"),
                Message::assistant("earlier").into(),
            ]),
            ..written_by("U2", "s1", "q")
        })
        .await
        .unwrap();
    h.ended(run).await;

    let streamed = h.preparer.streamed.lock().unwrap().clone();
    let [StreamedInput { prompt, history }] = &streamed[..] else {
        panic!("one run was streamed");
    };
    assert_eq!(prompt, "U2: q");
    assert_eq!(
        history,
        &vec![Message::user("U1: before"), Message::assistant("earlier")]
    );

    let (accepted, started) = h
        .accepted_and_started(&SessionId::new("s1").unwrap(), run)
        .await;
    let LifecycleEvent::Accepted {
        prompt,
        prompt_author,
        history,
        ..
    } = accepted
    else {
        unreachable!("the event is an `Accepted`");
    };
    assert_eq!(prompt, "q");
    assert_eq!(prompt_author, Some(author("U2")));
    assert_eq!(
        history
            .iter()
            .map(|message| (message.as_json().clone(), message.author().cloned()))
            .collect::<Vec<_>>(),
        [
            (
                serde_json::to_value(Message::user("before")).unwrap(),
                Some(author("U1"))
            ),
            (
                serde_json::to_value(Message::assistant("earlier")).unwrap(),
                None
            ),
        ]
    );
    let LifecycleEvent::Started { prompt, .. } = started else {
        unreachable!("the event is a `Started`");
    };
    assert_eq!(prompt, "q");
}

/// A start whose messages name no author streams its prompt and history as
/// it gave them, and journals no author.
#[tokio::test]
async fn messages_without_authors_reach_the_model_as_given() {
    let h = harness(TestPreparer::new(&["a"], vec![answering("done")]));

    let run = h
        .runtime
        .start(StartRun {
            history: RunHistory::Supplied(vec![
                Message::user("before").into(),
                Message::assistant("earlier").into(),
            ]),
            ..on_session("s1", "q")
        })
        .await
        .unwrap();
    h.ended(run).await;

    let streamed = h.preparer.streamed.lock().unwrap().clone();
    let [StreamedInput { prompt, history }] = &streamed[..] else {
        panic!("one run was streamed");
    };
    assert_eq!(prompt, "q");
    assert_eq!(
        history,
        &vec![Message::user("before"), Message::assistant("earlier")]
    );
    let (accepted, _) = h
        .accepted_and_started(&SessionId::new("s1").unwrap(), run)
        .await;
    let LifecycleEvent::Accepted {
        prompt_author,
        history,
        ..
    } = accepted
    else {
        unreachable!("the event is an `Accepted`");
    };
    assert_eq!(prompt_author, None);
    assert!(history.iter().all(|message| message.author().is_none()));
}

/// A queued run reads its own prompt's and history's authors back from its
/// `Accepted` at its turn, and the prompt of the run that ended while it
/// waited joins its history with that run's author.
#[tokio::test]
async fn a_queued_run_carries_its_own_authors_and_an_earlier_runs_prompt_author() {
    let gate = Arc::new(Notify::new());
    let h = harness(TestPreparer::new(
        &["a"],
        vec![answering_after("one", &gate), answering("two")],
    ));

    let first = h.runtime.start(written_by("U1", "s1", "q1")).await.unwrap();
    let second = h
        .runtime
        .start(StartRun {
            when_busy: WhenBusy::Queue,
            history: RunHistory::Supplied(vec![by("U3", "before")]),
            ..written_by("U2", "s1", "q2")
        })
        .await
        .unwrap();
    h.run_reads(second, RunStatus::Queued).await;

    gate.notify_one();
    h.ended(first).await;
    h.ended(second).await;

    let streamed = h.preparer.streamed.lock().unwrap().clone();
    let StreamedInput { prompt, history } = &streamed[1];
    assert_eq!(prompt, "U2: q2");
    assert_eq!(
        history,
        &vec![
            Message::user("U3: before"),
            Message::user("U1: q1"),
            Message::assistant("one"),
        ]
    );
}
