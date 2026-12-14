//! Lane tests: which lane a conversation's start takes, why a lane is
//! busy, starting with an observer attached, and what a run on a lane shows
//! its agent.

use aura_events::SessionEventId;
use aura_events::run::{Liveness, LivenessPolicy};
use futures::StreamExt;

use super::observe::{harness_gating, observer_attached};
use super::*;
use crate::conversation::{LANES_PER_CONVERSATION, Lane, LaneNumber};
use crate::journal::JournalItem;

fn chat(name: &str) -> SessionId {
    SessionId::new(name).unwrap()
}

fn conversation(chat_id: &str) -> Conversation {
    Conversation::new(chat(chat_id))
}

fn lane(chat_id: &str, number: u8) -> Lane {
    Lane::new(conversation(chat_id), LaneNumber::new(number).unwrap())
}

fn on_chat(chat_id: &str, prompt: &str) -> StartRun {
    StartRun {
        target: RunTarget::Conversation {
            chat: chat(chat_id),
        },
        ..StartRun::new(prompt)
    }
}

/// A fake agent that runs until `gate` is notified or the run is stopped.
fn waiting(gate: &Arc<Notify>) -> Prepared {
    Prepared::Fake(vec![Step::Wait(Arc::clone(gate))])
}

impl Harness {
    /// The number of the lane the given run was admitted on.
    fn lane_of(&self, run: RunId) -> u8 {
        let record = self
            .runtime
            .shared
            .run(&run)
            .expect("the runtime holds the run");
        record
            .session()
            .lane()
            .expect("the run is on a lane")
            .number()
            .get()
    }

    async fn running(&self, run: RunId) {
        eventually("the run is running", || {
            self.runtime
                .facts(&run)
                .is_some_and(|facts| facts.run().status == RunStatus::Running)
        })
        .await;
    }
}

/// Checks the stream of a run that a failed claimed start stopped: no
/// observer events, no lost claim, no `Started`, and a `Cancelled` ending
/// that says why.
fn assert_stopped_by_a_failed_start(events: &[Arc<SessionEvent>]) {
    let kinds = kinds(events);
    assert!(!kinds.contains(&"started"), "{kinds:?}");
    assert!(!kinds.contains(&"observer_attached"), "{kinds:?}");
    assert!(!kinds.contains(&"observer_detached"), "{kinds:?}");
    assert!(!kinds.contains(&"claims_exhausted"), "{kinds:?}");
    match last_lifecycle(events) {
        LifecycleEvent::Cancelled {
            cause: CancelCause::External,
            reason,
            ..
        } => assert_eq!(
            reason.as_deref(),
            Some("the start failed before its observer was attached")
        ),
        other => panic!("not cancelled by the failed start: {other:?}"),
    }
}

/// A chat id at the longest a session id may be still starts on its home
/// lane, since a lane's id is hashed from the chat id rather than holding it.
#[tokio::test]
async fn a_chat_id_of_the_longest_length_starts_on_its_home_lane() {
    let h = harness(TestPreparer::new(
        &["a"],
        vec![Prepared::Scripted(vec![ScriptedTurn::text("hello")])],
    ));
    let id = "é".repeat(SessionId::MAX_CHARS);

    let run = h.runtime.start(on_chat(&id, "q")).await.unwrap();
    let facts = h.ended(run).await;

    assert_eq!(facts.run().status, RunStatus::Finished);
    assert_eq!(
        *facts.session(),
        RunSession::Lane(Lane::home(conversation(&id)))
    );
    assert!(h.journal(&chat(&id)).await.is_empty());
}

/// The first start on a conversation takes its home lane. That lane's
/// session id is hashed from the chat id, and the chat id itself is not a
/// session.
#[tokio::test]
async fn a_conversations_first_start_lands_on_its_home_lane() {
    let h = harness(TestPreparer::new(
        &["a"],
        vec![Prepared::Scripted(vec![ScriptedTurn::text("hello")])],
    ));

    let run = h.runtime.start(on_chat("c1", "q")).await.unwrap();
    let facts = h.ended(run).await;

    let home = Lane::home(conversation("c1"));
    assert_eq!(facts.run().status, RunStatus::Finished);
    assert_eq!(*facts.session(), RunSession::Lane(home.clone()));
    assert_eq!(
        facts.session_id().as_str(),
        "cl_224733deeae15d9bbeb0f72b9ca591f4"
    );
    assert_eq!(
        kinds(&h.journal(&home.session_id()).await)[..2],
        ["accepted", "started"]
    );
    assert_eq!(h.runtime.session_state(&chat("c1")), None);
    assert!(h.journal(&chat("c1")).await.is_empty());
}

/// A second start while the first is still running takes lane 1, and both
/// runs finish. Listing by conversation returns both, in start order.
#[tokio::test]
async fn an_overlapping_start_takes_the_next_lane_and_both_run() {
    let (one, two) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
    let h = harness(TestPreparer::new(
        &["a"],
        vec![waiting(&one), waiting(&two)],
    ));

    let first = h.runtime.start(on_chat("c1", "q")).await.unwrap();
    let second = h.runtime.start(on_chat("c1", "q")).await.unwrap();
    assert_eq!(h.lane_of(first), 0);
    assert_eq!(h.lane_of(second), 1);
    h.running(first).await;
    h.running(second).await;

    one.notify_one();
    two.notify_one();
    for run in [first, second] {
        let facts = h.ended(run).await;
        assert_eq!(facts.run().status, RunStatus::Finished);
    }
    let listed: Vec<RunId> = h
        .runtime
        .list(&RunFilter {
            chat: Some(SessionId::new("c1").unwrap()),
            ..RunFilter::default()
        })
        .await
        .unwrap()
        .into_iter()
        .map(|facts| facts.run().run_id)
        .collect();
    assert_eq!(listed, [first, second]);
}

/// A stopped run whose stream has not ended yet still holds its lane. The
/// next start goes to the next lane instead of waiting for it.
#[tokio::test]
async fn a_lane_whose_stopped_run_has_not_ended_is_skipped() {
    let h = harness(TestPreparer::new(
        &["a"],
        vec![
            Prepared::Fake(vec![Step::Stall]),
            Prepared::Scripted(vec![ScriptedTurn::text("hello")]),
        ],
    ));

    let stalled = h.runtime.start(on_chat("c1", "q")).await.unwrap();
    h.running(stalled).await;
    assert!(h.runtime.cancel(&stalled, CancelCause::External, None));

    let next = h.runtime.start(on_chat("c1", "q")).await.unwrap();
    assert_eq!(h.lane_of(next), 1);
    assert_eq!(h.ended(next).await.run().status, RunStatus::Finished);
}

/// A lane whose run has ended is free even while the runtime still keeps
/// that run, so the next start takes the same lane and continues its
/// sequence numbers.
#[tokio::test]
async fn a_lane_holding_only_an_ended_run_is_taken_again() {
    let h = harness(TestPreparer::new(
        &["a"],
        vec![
            Prepared::Scripted(vec![ScriptedTurn::text("one")]),
            Prepared::Scripted(vec![ScriptedTurn::text("two")]),
        ],
    ));

    let first = h.runtime.start(on_chat("c1", "q")).await.unwrap();
    let first = h.ended(first).await;
    assert!(
        h.runtime.facts(&first.run().run_id).is_some(),
        "the runtime still keeps the ended run"
    );
    let second = h.runtime.start(on_chat("c1", "q")).await.unwrap();
    let second = h.ended(second).await;

    assert_eq!(second.session(), first.session());
    assert_eq!(
        second.run().first_event.seq,
        first.run().latest_event.seq.next()
    );
}

/// A lane with a claimant and no run is busy, so the start goes to the next
/// lane. A collecting observer does not make a lane busy.
#[tokio::test]
async fn a_lane_with_a_claimant_is_skipped() {
    let h = harness(TestPreparer::new(
        &["a"],
        vec![
            Prepared::Scripted(vec![ScriptedTurn::text("one")]),
            Prepared::Scripted(vec![ScriptedTurn::text("two")]),
        ],
    ));
    let home = lane("c1", 0).session_id();

    let claim = h
        .runtime
        .attach(&home, Attach::claiming(ClaimToken::mint()))
        .await
        .unwrap();
    let run = h.runtime.start(on_chat("c1", "q")).await.unwrap();
    assert_eq!(h.lane_of(run), 1);
    h.ended(run).await;
    claim.detach().await;

    let collector = h.runtime.attach(&home, Attach::collecting()).await.unwrap();
    let run = h.runtime.start(on_chat("c1", "q")).await.unwrap();
    assert_eq!(h.lane_of(run), 0);
    h.ended(run).await;
    collector.detach().await;
}

/// A claim on a lane that is dropped while its attach event is being
/// appended does not hold the lane, since its event is not journaled. So
/// the conversation's next start takes that lane instead of the one after
/// it. The attach event is journaled afterwards, followed by its detach.
#[tokio::test]
async fn a_lane_whose_claim_was_dropped_mid_append_takes_the_next_start() {
    let gate = Arc::new(Notify::new());
    let h = harness_gating(
        TestPreparer::new(
            &["a"],
            vec![Prepared::Scripted(vec![ScriptedTurn::text("one")])],
        ),
        DEFAULT_RETENTION,
        &gate,
        observer_attached,
    );
    let home = lane("c1", 0).session_id();

    let dropped = tokio::time::timeout(
        Duration::from_millis(20),
        h.runtime
            .attach(&home, Attach::claiming(ClaimToken::mint())),
    )
    .await;
    assert!(dropped.is_err(), "the attach was still appending its event");
    let run = h.runtime.start(on_chat("c1", "q")).await.unwrap();
    assert_eq!(
        h.lane_of(run),
        0,
        "the dropped claim does not hold the lane"
    );

    gate.notify_one();
    assert_eq!(h.ended(run).await.run().status, RunStatus::Finished);
    let observer_events: Vec<&str> = kinds(&h.journal(&home).await)
        .into_iter()
        .filter(|kind| kind.starts_with("observer_"))
        .collect();
    assert_eq!(observer_events, ["observer_attached", "observer_detached"]);
}

/// When every lane is busy the start is refused, with the reason for each
/// lane: a running run, a claimant, or both. A start with an observer is
/// refused the same way. Another chat id is not affected.
#[tokio::test]
async fn a_start_on_a_conversation_with_every_lane_busy_is_refused() {
    let gate = Arc::new(Notify::new());
    let h = harness(TestPreparer::new(
        &["a"],
        vec![
            waiting(&gate),
            waiting(&gate),
            waiting(&gate),
            Prepared::Scripted(vec![ScriptedTurn::text("elsewhere")]),
        ],
    ));

    let first = h
        .runtime
        .start_attached(on_chat("c1", "q"), Attach::claiming(ClaimToken::mint()))
        .await
        .unwrap();
    let claim = h
        .runtime
        .attach(
            &lane("c1", 1).session_id(),
            Attach::claiming(ClaimToken::mint()),
        )
        .await
        .unwrap();
    let third = h.runtime.start(on_chat("c1", "q")).await.unwrap();
    let fourth = h.runtime.start(on_chat("c1", "q")).await.unwrap();
    assert_eq!(h.lane_of(first.run), 0);
    assert_eq!(h.lane_of(third), 2);
    assert_eq!(h.lane_of(fourth), 3);

    let expected = [
        BusyLane::RunningAndClaimed {
            run: first.run,
            by: first.subscription.observer().id.clone(),
        },
        BusyLane::Claimed {
            by: claim.observer().id.clone(),
        },
        BusyLane::Running { run: third },
        BusyLane::Running { run: fourth },
    ];
    match h.runtime.start(on_chat("c1", "q")).await {
        Err(StartError::ConversationBusy {
            conversation: busy,
            lanes,
        }) => {
            assert_eq!(busy, conversation("c1"));
            assert_eq!(*lanes, expected);
            let refusal = StartError::ConversationBusy {
                conversation: busy,
                lanes,
            }
            .to_string();
            assert_eq!(
                refusal,
                format!(
                    "every lane of chat `c1` is busy: \
                     lane 0 running `{}`, claimed by observer `{}`; \
                     lane 1 claimed by observer `{}`; \
                     lane 2 running `{third}`; lane 3 running `{fourth}`",
                    first.run,
                    first.subscription.observer().id,
                    claim.observer().id,
                )
            );
        }
        other => panic!("not refused as busy: {other:?}"),
    }
    match h
        .runtime
        .start_attached(on_chat("c1", "q"), Attach::claiming(ClaimToken::mint()))
        .await
    {
        Err(StartError::ConversationBusy { lanes, .. }) => assert_eq!(*lanes, expected),
        other => panic!("not refused as busy: {other:?}"),
    }
    assert_eq!(
        h.runtime
            .observer_counts(&lane("c1", 0).session_id())
            .map(|counts| counts.claiming),
        Some(1),
        "the refused start left no observer behind"
    );

    let elsewhere = h.runtime.start(on_chat("c2", "q")).await.unwrap();
    assert_eq!(h.ended(elsewhere).await.run().status, RunStatus::Finished);
    assert_eq!(LANES_PER_CONVERSATION, expected.len());
    h.runtime.drain(PATIENCE).await;
}

/// Two agents under one chat id share its lanes. A run of `b` while a run
/// of `a` holds lane 0 takes lane 1. Once both end, a run of `b` alone
/// takes lane 0, the session `a`'s run was on.
#[tokio::test]
async fn two_agents_under_one_chat_id_share_its_lanes() {
    let (one, two) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
    let h = harness(TestPreparer::new(
        &["a", "b"],
        vec![
            waiting(&one),
            waiting(&two),
            Prepared::Scripted(vec![ScriptedTurn::text("hello")]),
        ],
    ));
    let of_b = |prompt| StartRun {
        agent: Some("b".to_owned()),
        ..on_chat("c1", prompt)
    };

    let a = h.runtime.start(on_chat("c1", "q")).await.unwrap();
    h.running(a).await;
    let b_beside_a = h.runtime.start(of_b("q")).await.unwrap();
    h.running(b_beside_a).await;
    assert_eq!(h.lane_of(a), 0);
    assert_eq!(h.lane_of(b_beside_a), 1);
    one.notify_one();
    two.notify_one();
    let a_facts = h.ended(a).await;
    let b_beside_a_facts = h.ended(b_beside_a).await;
    assert_eq!(a_facts.run().agent, "a");
    assert_eq!(b_beside_a_facts.run().agent, "b");
    assert_eq!(*b_beside_a_facts.session(), RunSession::Lane(lane("c1", 1)));

    let b_alone = h.runtime.start(of_b("again")).await.unwrap();
    let b_alone_facts = h.ended(b_alone).await;
    assert_eq!(b_alone_facts.run().status, RunStatus::Finished);
    assert_eq!(b_alone_facts.run().agent, "b");
    assert_eq!(*b_alone_facts.session(), *a_facts.session());
    assert_eq!(b_alone_facts.session_id(), lane("c1", 0).session_id());
}

/// All lanes of a conversation use one skill log, keyed by the chat id. A
/// run on lane 1 rehydrates what lane 0's run recorded. The agent is
/// prepared with the chat id, not the lane's session id.
#[tokio::test]
async fn a_run_on_lane_1_rehydrates_skills_recorded_by_lane_0s_run() {
    use crate::session_store::{
        SKILL_INVOCATION_RECORD_VERSION, SkillInvocation, SkillInvocationRecord,
    };

    let skills = tempfile::TempDir::new().unwrap();
    let gate = Arc::new(Notify::new());
    let with_skill = |steps| {
        Prepared::Described(Fake {
            skills: vec![skill(skills.path(), "deploy")],
            ..Fake::single(steps)
        })
    };
    let mut preparer = TestPreparer::new(
        &["a"],
        vec![
            with_skill(vec![Step::Wait(Arc::clone(&gate))]),
            with_skill(Vec::new()),
        ],
    );
    preparer.configs[0]
        .agent
        .skills
        .local
        .push(aura_config::LocalSkillSource {
            source: skills.path().to_path_buf(),
        });
    let h = harness(preparer);

    let first = h.runtime.start(on_chat("c1", "deploy it")).await.unwrap();
    h.running(first).await;
    let (prepared_with, log) = h.preparer.requests.lock().unwrap()[0].clone();
    assert_eq!(prepared_with, chat("c1"));
    let log = log.expect("an agent with skills gets a skill recorder");
    assert_eq!(log, SkillLogKey::new(chat("c1"), "a"));
    // Record a skill load in the log lane 0's run writes to.
    h.runtime
        .shared
        .skill_store
        .record(
            &log,
            SkillInvocationRecord {
                version: SKILL_INVOCATION_RECORD_VERSION,
                invocation: SkillInvocation::LoadSkill {
                    name: "deploy".to_owned(),
                },
                tool_call_id: "call_skill".to_owned(),
                anchor: 1,
                seq: 0,
                invoked_at: chrono::Utc::now(),
            },
        )
        .await
        .unwrap();

    let second = h
        .runtime
        .start(StartRun {
            history: RunHistory::Supplied(vec![
                Message::user("deploy it").into(),
                Message::assistant("deployed").into(),
            ]),
            ..on_chat("c1", "again")
        })
        .await
        .unwrap();
    assert_eq!(h.lane_of(second), 1);
    h.ended(second).await;

    assert_eq!(
        h.preparer.requests.lock().unwrap()[1],
        (chat("c1"), Some(log))
    );
    let events = h.journal(&lane("c1", 1).session_id()).await;
    assert_eq!(
        kinds(&events)[..4],
        ["accepted", "started", "session_info", "skills_rehydrated"]
    );
    assert!(matches!(
        &agent_event(&events[3]).payload,
        AgentEventPayload::SkillsRehydrated { skills } if skills == &["deploy"]
    ));
    gate.notify_one();
    h.ended(first).await;
}

/// After the retention window the runtime lets a lane's session go. The
/// next overlapping start opens the lane again, and its sequence numbers
/// carry on from before.
#[tokio::test(start_paused = true)]
async fn a_lane_let_go_after_retention_is_reopened_with_its_sequence_continued() {
    let retention = Duration::from_secs(60);
    let (one, three) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
    let h = harness_retaining(
        TestPreparer::new(
            &["a"],
            vec![
                waiting(&one),
                Prepared::Scripted(vec![ScriptedTurn::text("two")]),
                waiting(&three),
                Prepared::Scripted(vec![ScriptedTurn::text("four")]),
            ],
        ),
        retention,
    );
    let lane_1 = lane("c1", 1).session_id();

    let first = h.runtime.start(on_chat("c1", "q")).await.unwrap();
    let second = h.runtime.start(on_chat("c1", "q")).await.unwrap();
    let second = h.ended(second).await;
    assert_eq!(second.session_id(), lane_1);
    one.notify_one();
    h.ended(first).await;

    tokio::time::sleep(retention + Duration::from_secs(1)).await;
    eventually("both lanes are let go", || {
        h.runtime.session_state(&lane_1).is_none()
            && h.runtime
                .session_state(&lane("c1", 0).session_id())
                .is_none()
    })
    .await;

    let third = h.runtime.start(on_chat("c1", "q")).await.unwrap();
    let fourth = h.runtime.start(on_chat("c1", "q")).await.unwrap();
    assert_eq!(h.lane_of(third), 0);
    let fourth = h.ended(fourth).await;
    assert_eq!(fourth.session_id(), lane_1);
    assert_eq!(
        fourth.run().first_event.seq,
        second.run().latest_event.seq.next(),
        "lane 1 carries on its sequence"
    );
    three.notify_one();
    h.ended(third).await;
}

/// When another writer's append leaves the journal of an idle lane fenced
/// (two writers detected), the lane's session is not opened again: the conversation's
/// next start is refused with the conflict, as a lane that admission
/// refuses refuses the start, and nothing goes on the lane's stream after
/// the other writer's event.
#[tokio::test]
async fn a_fenced_idle_lane_refuses_the_next_start() {
    // Neither later run is prepared, so the preparer's list below has no
    // entry for them.
    let h = harness(TestPreparer::new(
        &["a"],
        vec![Prepared::Scripted(vec![ScriptedTurn::text("one")])],
    ));
    let home = lane("c1", 0).session_id();
    let first = h.runtime.start(on_chat("c1", "q")).await.unwrap();
    h.ended(first).await;

    let elsewhere = h
        .journals
        .append(
            &home,
            h.journals.latest(&home).await.unwrap(),
            SessionEventId::mint(),
            None,
            aura_events::Timestamp::now(),
            SessionEventPayload::Agent(AgentEvent::single_agent(AgentEventPayload::TextDelta {
                content: "from another writer".to_owned(),
            })),
        )
        .await
        .unwrap();

    let second = h.runtime.start(on_chat("c1", "q")).await.unwrap();
    assert_eq!(h.lane_of(second), 0);
    assert_eq!(
        h.settled(second).await,
        None,
        "the old journal is fenced (two writers detected) before it takes the run's `Accepted`"
    );

    assert!(
        matches!(
            h.runtime.start(on_chat("c1", "q")).await,
            Err(StartError::Store(SessionStoreError::Conflict { .. }))
        ),
        "the fenced lane takes no start"
    );
    assert_eq!(
        h.journals.latest(&home).await.unwrap(),
        Some(elsewhere.seq),
        "nothing goes on the lane's stream after the other writer's event"
    );
}

/// A drain stops the runs on every lane, refuses later starts, and lets
/// `idle` resolve.
#[tokio::test]
async fn drain_stops_lane_runs_and_idle_resolves() {
    let never = Arc::new(Notify::new());
    let h = harness(TestPreparer::new(
        &["a"],
        vec![waiting(&never), waiting(&never)],
    ));
    let first = h.runtime.start(on_chat("c1", "q")).await.unwrap();
    let second = h.runtime.start(on_chat("c1", "q")).await.unwrap();
    h.running(first).await;
    h.running(second).await;

    h.runtime.drain(PATIENCE).await;
    for run in [first, second] {
        let facts = stored(&h, run).await;
        assert_eq!(facts.run().status, RunStatus::Cancelled);
    }
    tokio::time::timeout(PATIENCE, h.runtime.idle())
        .await
        .expect("idle resolves");
    assert!(matches!(
        h.runtime.start(on_chat("c1", "q")).await,
        Err(StartError::ShuttingDown)
    ));
}

// ---------------------------------------------------------------------------
// Starting with an observer attached
// ---------------------------------------------------------------------------

/// The next item on a subscription, which must be a recorded event. Fails
/// the test if none arrives in time.
async fn next_event(sub: &mut Subscription) -> Arc<SessionEvent> {
    match tokio::time::timeout(PATIENCE, sub.next())
        .await
        .expect("an item arrives in time")
        .expect("the subscription is open")
    {
        JournalItem::Recorded(event) => event,
        other => panic!("not an event: {other:?}"),
    }
}

/// A start with an observer returns the run's session and a subscription
/// that starts at the observer's own attach event. The attach event comes
/// after the run's `Accepted`, so it has the run's id, and the run's
/// `Started` comes after it.
#[tokio::test]
async fn a_claimed_start_attaches_to_its_lane_before_the_run_starts() {
    let h = harness(TestPreparer::new(
        &["a"],
        vec![Prepared::Scripted(vec![ScriptedTurn::text("hello")])],
    ));

    let Admitted {
        run,
        session,
        mut subscription,
    } = h
        .runtime
        .start_attached(
            on_chat("c1", "q"),
            Attach::claiming(ClaimToken::mint()).present(),
        )
        .await
        .unwrap();

    assert_eq!(session, RunSession::Lane(Lane::home(conversation("c1"))));
    assert_eq!(session, *h.runtime.facts(&run).unwrap().session());
    let mut seen = Vec::new();
    loop {
        let event = next_event(&mut subscription).await;
        let ended = event.ends_run();
        seen.push(event);
        if ended {
            break;
        }
    }
    assert_eq!(kinds(&seen)[..2], ["observer_attached", "started"]);
    assert_eq!(seen[0].run_id, Some(run));
    assert_eq!(seen[1].run_id, Some(run));
    assert_eq!(kinds(&seen).last(), Some(&"finished"));
    assert_eq!(
        h.runtime.observer_counts(&session.id()),
        Some(ObserverCounts {
            collecting: 0,
            claiming: 1,
            present: 1,
        })
    );
    subscription.detach().await;
}

/// A start with a claiming observer on a named session runs on that
/// session. It is refused while the session has a claimant or a running
/// run, and a refused start leaves no observer behind and starts nothing.
#[tokio::test]
async fn a_claimed_start_on_a_busy_session_is_refused() {
    let gate = Arc::new(Notify::new());
    let h = harness(TestPreparer::new(
        &["a"],
        vec![
            waiting(&gate),
            Prepared::Scripted(vec![ScriptedTurn::text("hello")]),
        ],
    ));
    let s = chat("s1");

    let claim = h
        .runtime
        .attach(&s, Attach::claiming(ClaimToken::mint()))
        .await
        .unwrap();
    match h
        .runtime
        .start_attached(on_session("s1", "q"), Attach::claiming(ClaimToken::mint()))
        .await
    {
        Err(StartError::AlreadyClaimed { by }) => assert_eq!(by, claim.observer().id),
        other => panic!("not refused as claimed: {other:?}"),
    }
    assert_eq!(h.runtime.session_state(&s), Some(AgentState::Done));
    claim.detach().await;

    let run = h.runtime.start(on_session("s1", "q")).await.unwrap();
    match h
        .runtime
        .start_attached(on_session("s1", "q"), Attach::claiming(ClaimToken::mint()))
        .await
    {
        Err(StartError::RunInProgress(live)) => assert_eq!(live, run),
        other => panic!("not refused as running: {other:?}"),
    }
    assert_eq!(h.runtime.observer_counts(&s).unwrap().claiming, 0);
    gate.notify_one();
    h.ended(run).await;

    let admitted = h
        .runtime
        .start_attached(on_session("s1", "q"), Attach::claiming(ClaimToken::mint()))
        .await
        .unwrap();
    assert_eq!(admitted.session, RunSession::Plain(s.clone()));
    assert_eq!(
        h.ended(admitted.run).await.run().status,
        RunStatus::Finished
    );
    assert_eq!(*h.preparer.prepared.lock().unwrap(), ["a", "a"]);
    admitted.subscription.detach().await;
}

/// A claiming attach counted on a chat's first lane before a chat start's
/// `Accepted` lands first. The start took the lane, since the attach had
/// not landed when the lane was picked, and its claim is checked at its
/// `Accepted`'s turn: it is refused with the attach's observer, writes
/// nothing, and tries no other lane.
#[tokio::test]
async fn a_claim_landing_before_a_chat_starts_accepted_refuses_the_start() {
    let gate = Arc::new(Notify::new());
    let h = harness_gating(
        TestPreparer::new(&["a"], vec![Prepared::Fake(Vec::new())]),
        DEFAULT_RETENTION,
        &gate,
        observer_attached,
    );
    let home = lane("c1", 0).session_id();
    let mut competing = Box::pin(
        h.runtime
            .attach(&home, Attach::claiming(ClaimToken::mint())),
    );
    assert!(
        tokio::time::timeout(Duration::from_millis(20), competing.as_mut())
            .await
            .is_err(),
        "the competing attach's event is being appended"
    );
    let start = tokio::spawn({
        let runtime = Arc::clone(&h.runtime);
        async move {
            runtime
                .start_attached(on_chat("c1", "q"), Attach::claiming(ClaimToken::mint()))
                .await
                .map(|admitted| admitted.run)
        }
    });
    eventually("the start is admitted on the first lane", || {
        h.runtime.session_state(&home) == Some(AgentState::Preparing)
    })
    .await;

    gate.notify_one();
    let competing = competing.await.expect("the competing claim lands");
    let started = tokio::time::timeout(PATIENCE, start)
        .await
        .expect("the start is answered")
        .unwrap();
    match started {
        Err(StartError::AlreadyClaimed { by }) => assert_eq!(by, competing.observer().id),
        other => panic!("expected AlreadyClaimed, got {other:?}"),
    }
    assert_eq!(kinds(&h.journal(&home).await), ["observer_attached"]);
    for number in 1..LANES_PER_CONVERSATION {
        let other_lane = lane("c1", u8::try_from(number).unwrap()).session_id();
        assert!(
            h.journal(&other_lane).await.is_empty(),
            "lane {number} was not tried"
        );
    }
    assert!(h.preparer.prepared.lock().unwrap().is_empty());
    drop(competing);
}

/// Dropping the subscription from a claimed start detaches the observer.
/// Under the Cancel policy the run then stops as `Unclaimed`, the same as
/// on a plain session.
#[tokio::test]
async fn dropping_a_claimed_starts_subscription_stops_its_run() {
    let never = Arc::new(Notify::new());
    let h = harness(TestPreparer::new(&["a"], vec![waiting(&never)]));

    let admitted = h
        .runtime
        .start_attached(on_chat("c1", "q"), Attach::claiming(ClaimToken::mint()))
        .await
        .unwrap();
    let run = admitted.run;
    h.running(run).await;
    drop(admitted.subscription);

    let facts = h.ended(run).await;
    assert_eq!(facts.run().status, RunStatus::Cancelled);
    let events = h.journal(&facts.session_id()).await;
    assert!(kinds(&events).contains(&"claims_exhausted"));
    match last_lifecycle(&events) {
        LifecycleEvent::Cancelled {
            cause: CancelCause::Unclaimed,
            ..
        } => {}
        other => panic!("not cancelled as unclaimed: {other:?}"),
    }
}

/// A journal store that refuses every `ObserverAttached` append.
struct RefusingAttaches {
    inner: Arc<InMemoryJournalStore>,
}

#[async_trait]
impl JournalStore for RefusingAttaches {
    async fn append(
        &self,
        session: &SessionId,
        expected: Option<SequenceNumber>,
        id: SessionEventId,
        run_id: Option<RunId>,
        at: aura_events::Timestamp,
        payload: SessionEventPayload,
    ) -> Result<Arc<SessionEvent>, SessionStoreError> {
        if observer_attached(&payload) {
            return Err(SessionStoreError::Request {
                reason: "refused".to_owned(),
            });
        }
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

/// The run a claimed start made, which is the only run the harness holds.
async fn only_run(h: &Harness) -> RunId {
    let runs = tokio::time::timeout(PATIENCE, async {
        loop {
            let runs = h.runs.list(&RunFilter::default()).await.unwrap();
            if !runs.is_empty() {
                return runs;
            }
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    })
    .await
    .expect("the store lists the run");
    assert_eq!(runs.len(), 1);
    runs[0].run().run_id
}

/// A claimed start's run is accepted before its observer attaches. The
/// run's `Accepted` is the run's first event on the lane's stream. The
/// attach event, which has the run's id, comes next, before `Started`.
#[tokio::test]
async fn a_claimed_starts_run_is_accepted_before_its_observer_attaches() {
    let h = harness(TestPreparer::new(
        &["a"],
        vec![Prepared::Scripted(vec![ScriptedTurn::text("hello")])],
    ));

    let Admitted {
        run,
        session,
        subscription,
    } = h
        .runtime
        .start_attached(on_chat("c1", "q"), Attach::claiming(ClaimToken::mint()))
        .await
        .unwrap();
    h.ended(run).await;

    let events = h.journal(&session.id()).await;
    assert_eq!(
        kinds(&events)[..3],
        ["accepted", "observer_attached", "started"]
    );
    assert!(
        events[..3].iter().all(|event| event.run_id == Some(run)),
        "the attach names the run its start made"
    );
    drop(subscription);
}

struct RefusingTheFirstAccepted {
    inner: Arc<InMemoryJournalStore>,
    /// Whether it has refused one.
    refused: std::sync::atomic::AtomicBool,
}

#[async_trait]
impl JournalStore for RefusingTheFirstAccepted {
    /// Refuses the first `Accepted` it is given, and takes every other
    /// append.
    async fn append(
        &self,
        session: &SessionId,
        expected: Option<SequenceNumber>,
        id: SessionEventId,
        run_id: Option<RunId>,
        at: aura_events::Timestamp,
        payload: SessionEventPayload,
    ) -> Result<Arc<SessionEvent>, SessionStoreError> {
        let accepted = matches!(
            payload,
            SessionEventPayload::Lifecycle(LifecycleEvent::Accepted { .. })
        );
        if accepted && !self.refused.swap(true, Ordering::SeqCst) {
            return Err(SessionStoreError::Request {
                reason: "refused".to_owned(),
            });
        }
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

/// When the journal refuses a claimed start's `Accepted`, the start fails
/// with the journal's error, as it does when the journal refuses the
/// attach. The run has no facts and no row, and leaves nothing on its
/// lane's stream. Its observer is taken off, and its lane is free for the
/// next start.
#[tokio::test]
async fn a_claimed_start_whose_accepted_is_refused_fails_and_frees_its_lane() {
    let runs = Arc::new(InMemoryRunStore::new());
    let journals = Arc::new(InMemoryJournalStore::new());
    let h = harness_with(
        TestPreparer::new(
            &["a"],
            vec![Prepared::Scripted(vec![ScriptedTurn::text("hello")])],
        ),
        DEFAULT_RETENTION,
        Arc::clone(&runs) as Arc<dyn RunStore>,
        runs,
        Arc::new(RefusingTheFirstAccepted {
            inner: Arc::clone(&journals),
            refused: std::sync::atomic::AtomicBool::new(false),
        }),
        journals,
    );
    let home = lane("c1", 0).session_id();

    let refused = h
        .runtime
        .start_attached(on_chat("c1", "q"), Attach::claiming(ClaimToken::mint()))
        .await;
    assert!(
        matches!(
            &refused,
            Err(StartError::Store(SessionStoreError::Request { reason })) if reason == "refused"
        ),
        "{refused:?}"
    );
    eventually("the refused run frees its lane", || {
        matches!(
            h.runtime.session_state(&home),
            None | Some(AgentState::Done)
        )
    })
    .await;
    assert_eq!(
        h.runtime
            .observer_counts(&home)
            .map_or(0, |counts| counts.claiming),
        0,
        "the refused start left no claim behind"
    );
    assert!(h.runs.list(&RunFilter::default()).await.unwrap().is_empty());
    let events = h.journal(&home).await;
    assert!(
        events.is_empty(),
        "the refused run left nothing on its lane's stream: {:?}",
        kinds(&events)
    );

    let Admitted {
        run,
        session,
        subscription,
    } = h
        .runtime
        .start_attached(on_chat("c1", "q"), Attach::claiming(ClaimToken::mint()))
        .await
        .unwrap();
    assert_eq!(session.id(), home, "the next start takes the freed lane");
    assert_eq!(h.ended(run).await.run().status, RunStatus::Finished);
    drop(subscription);
}

/// When the journal refuses the attach event, the start fails with the
/// store's error, after its run's `Accepted` landed, and the run it started
/// is stopped, under the Continue
/// policy as well as Cancel: the caller never got the run's id, so nobody
/// would read it. The observer is removed.
#[tokio::test]
async fn a_claimed_start_whose_attach_is_refused_stops_its_run() {
    for policy in [LivenessPolicy::Cancel, LivenessPolicy::Continue] {
        let never = Arc::new(Notify::new());
        let runs = Arc::new(InMemoryRunStore::new());
        let journals = Arc::new(InMemoryJournalStore::new());
        let h = harness_with(
            TestPreparer::new(&["a"], vec![waiting(&never)]),
            DEFAULT_RETENTION,
            Arc::clone(&runs) as Arc<dyn RunStore>,
            runs,
            Arc::new(RefusingAttaches {
                inner: Arc::clone(&journals),
            }),
            journals,
        );

        let refused = h
            .runtime
            .start_attached(
                StartRun {
                    liveness: Liveness {
                        policy,
                        grace: Duration::ZERO,
                    },
                    ..on_chat("c1", "q")
                },
                Attach::claiming(ClaimToken::mint()),
            )
            .await;
        assert!(
            matches!(
                refused,
                Err(StartError::FailedAfterAccepted {
                    failure: FailureAfterAccepted::AttachRefused(AttachError::Store(
                        SessionStoreError::Request { .. }
                    )),
                    ..
                })
            ),
            "{policy:?}: {refused:?}"
        );

        let run = only_run(&h).await;
        let facts = stored(&h, run).await;
        assert_eq!(facts.run().status, RunStatus::Cancelled, "{policy:?}");
        assert_stopped_by_a_failed_start(&h.journal(&facts.session_id()).await);
        assert!(
            h.preparer.streamed.lock().unwrap().is_empty(),
            "{policy:?}: the run's agent stream was never opened"
        );
        assert_eq!(
            h.runtime
                .observer_counts(&facts.session_id())
                .map_or(0, |counts| counts.claiming),
            0,
            "{policy:?}"
        );
    }
}

/// A caller that drops a claimed start while its attach event is being
/// appended leaves no claim behind, and the run started for it is stopped.
/// The attach event, already being appended, is journaled, and its detach
/// comes after it, before the run's ending.
#[tokio::test]
async fn a_claimed_start_dropped_while_attaching_stops_its_run() {
    let gate = Arc::new(Notify::new());
    let never = Arc::new(Notify::new());
    let h = harness_gating(
        TestPreparer::new(&["a"], vec![waiting(&never)]),
        DEFAULT_RETENTION,
        &gate,
        observer_attached,
    );

    let dropped = tokio::time::timeout(
        Duration::from_millis(20),
        h.runtime
            .start_attached(on_chat("c1", "q"), Attach::claiming(ClaimToken::mint())),
    )
    .await;
    assert!(dropped.is_err(), "the attach was still being appended");
    gate.notify_one();

    let run = only_run(&h).await;
    let facts = stored(&h, run).await;
    assert_eq!(facts.run().status, RunStatus::Cancelled);
    let events = h.journal(&facts.session_id()).await;
    assert_eq!(
        kinds(&events),
        [
            "accepted",
            "observer_attached",
            "stop_requested",
            "observer_detached",
            "claims_exhausted",
            "cancelled"
        ]
    );
    assert!(
        events[1..5].iter().all(|event| event.run_id == Some(run)),
        "the attach, the stop, the detach and the lost claim name the run"
    );
    match last_lifecycle(&events) {
        LifecycleEvent::Cancelled {
            cause: CancelCause::External,
            reason,
            ..
        } => assert_eq!(
            reason.as_deref(),
            Some("the start failed before its observer was attached")
        ),
        other => panic!("not cancelled by the failed start: {other:?}"),
    }
    assert!(!kinds(&events).contains(&"started"), "{:?}", kinds(&events));
    assert!(
        h.preparer.streamed.lock().unwrap().is_empty(),
        "the run's agent stream was never opened"
    );
    assert_eq!(
        h.runtime
            .observer_counts(&facts.session_id())
            .map_or(0, |counts| counts.claiming),
        0
    );
}
