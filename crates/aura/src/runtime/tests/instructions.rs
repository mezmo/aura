//! Instructions tests: a start's instructions end its agent's system prompt
//! for that run, and every worker's preamble under orchestration. They are
//! journaled on the run's `Accepted`, and a queued run reads its own back
//! from there at its turn.

use aura_events::instructions::RunInstructions;

use super::*;

fn instructions(text: &str) -> RunInstructions {
    text.parse().expect("instructions")
}

/// A start on the given session with the given instructions.
fn instructed_on(session: &str, prompt: &str, text: &str) -> StartRun {
    StartRun {
        instructions: Some(instructions(text)),
        ..on_session(session, prompt)
    }
}

/// A fake agent that finishes at once.
fn finishing() -> Prepared {
    Prepared::Described(Fake::single(Vec::new()))
}

/// A fake agent that runs until `gate` is notified or the run is stopped.
fn waiting_for(gate: &Arc<Notify>) -> Prepared {
    Prepared::Described(Fake::single(vec![Step::Wait(Arc::clone(gate))]))
}

/// Agent `a`, with its own system prompt.
fn single_agent_config() -> Config {
    let mut config = config("a");
    config.agent.system_prompt = "You answer.".to_owned();
    config
}

/// Agent `a` under orchestration, with two workers and no
/// `worker_system_prompt`.
fn orchestrated_config() -> Config {
    let mut config = single_agent_config();
    let mut orchestration: aura_config::OrchestrationConfig =
        serde_json::from_value(serde_json::json!({ "enabled": true })).unwrap();
    for (name, preamble) in [("finder", "You search."), ("counter", "You count.")] {
        let worker: aura_config::WorkerConfig = serde_json::from_value(serde_json::json!({
            "description": name,
            "preamble": preamble,
        }))
        .unwrap();
        orchestration.workers.insert(name.to_owned(), worker);
    }
    config.orchestration = Some(orchestration);
    config
}

impl Harness {
    /// The configs the runtime gave the preparer, in order.
    fn configs_prepared(&self) -> Vec<Config> {
        self.preparer
            .configs_given_to_prepare
            .lock()
            .unwrap()
            .clone()
    }

    /// The instructions on the given run's `Accepted`, as the journal store
    /// holds it.
    async fn journaled_instructions(
        &self,
        session: &SessionId,
        run: RunId,
    ) -> Option<RunInstructions> {
        self.journal(session)
            .await
            .iter()
            .filter(|event| event.run_id == Some(run))
            .find_map(|event| match &event.payload {
                SessionEventPayload::Lifecycle(LifecycleEvent::Accepted {
                    instructions, ..
                }) => Some(instructions.clone()),
                _ => None,
            })
            .expect("the run's `Accepted` is in the journal store")
    }
}

/// A harness whose one agent, `a`, has the given config.
fn harness_for(config: Config, queued: Vec<Prepared>) -> Harness {
    let mut preparer = TestPreparer::new(&["a"], queued);
    preparer.configs = vec![config];
    harness(preparer)
}

/// The agent is prepared from its config with the run's instructions added
/// to the end of its system prompt, after a blank line, and the run's
/// `Accepted` keeps them.
#[tokio::test]
async fn a_runs_instructions_end_its_agents_system_prompt() {
    let h = harness_for(single_agent_config(), vec![finishing()]);

    let run = h
        .runtime
        .start(instructed_on("s1", "q", "Answer in French."))
        .await
        .unwrap();
    h.ended(run).await;

    let [prepared] = &h.configs_prepared()[..] else {
        panic!("one run was prepared");
    };
    assert_eq!(
        prepared.agent.system_prompt,
        "You answer.\n\nAnswer in French."
    );
    assert_eq!(
        h.journaled_instructions(&SessionId::new("s1").unwrap(), run)
            .await,
        Some(instructions("Answer in French."))
    );
}

/// Under orchestration, every worker's preamble and the worker system
/// prompt end with the run's instructions too, since a worker's preamble
/// takes the place of the system prompt.
#[tokio::test]
async fn every_workers_preamble_ends_with_the_runs_instructions() {
    let h = harness_for(orchestrated_config(), vec![finishing()]);

    let run = h
        .runtime
        .start(instructed_on("s1", "q", "Answer in French."))
        .await
        .unwrap();
    h.ended(run).await;

    let [prepared] = &h.configs_prepared()[..] else {
        panic!("one run was prepared");
    };
    assert_eq!(
        prepared.agent.system_prompt,
        "You answer.\n\nAnswer in French."
    );
    let orchestration = prepared
        .orchestration
        .as_ref()
        .expect("the config is orchestrated");
    assert_eq!(
        orchestration.workers["finder"].preamble,
        "You search.\n\nAnswer in French."
    );
    assert_eq!(
        orchestration.workers["counter"].preamble,
        "You count.\n\nAnswer in French."
    );
    assert_eq!(
        orchestration.worker_system_prompt.as_deref(),
        Some("\n\nAnswer in French.")
    );
}

/// A run with no instructions is prepared from its agent's config as it is
/// loaded, and its `Accepted` has none.
#[tokio::test]
async fn a_run_without_instructions_is_prepared_from_the_config_as_loaded() {
    let h = harness_for(orchestrated_config(), vec![finishing()]);

    let run = h.runtime.start(on_session("s1", "q")).await.unwrap();
    h.ended(run).await;

    let [prepared] = &h.configs_prepared()[..] else {
        panic!("one run was prepared");
    };
    assert_eq!(
        serde_json::to_value(prepared).unwrap(),
        serde_json::to_value(&h.preparer.configs[0]).unwrap()
    );
    assert_eq!(
        h.journaled_instructions(&SessionId::new("s1").unwrap(), run)
            .await,
        None
    );
}

/// A queued run is prepared with its own instructions, read back from its
/// `Accepted` when its turn comes, not with those of the run ahead of it.
/// A queued run without instructions gets none.
#[tokio::test]
async fn a_queued_run_is_prepared_with_its_own_instructions() {
    let gate = Arc::new(Notify::new());
    let h = harness_for(
        single_agent_config(),
        vec![waiting_for(&gate), finishing(), finishing()],
    );
    let s = SessionId::new("s1").unwrap();

    let first = h
        .runtime
        .start(instructed_on("s1", "q1", "Answer in French."))
        .await
        .unwrap();
    let second = h
        .runtime
        .start(StartRun {
            when_busy: WhenBusy::Queue,
            ..instructed_on("s1", "q2", "Answer in German.")
        })
        .await
        .unwrap();
    let third = h
        .runtime
        .start(StartRun {
            when_busy: WhenBusy::Queue,
            ..on_session("s1", "q3")
        })
        .await
        .unwrap();
    eventually("the second run is queued", || {
        h.runtime
            .facts(&second)
            .is_some_and(|facts| facts.run().status == RunStatus::Queued)
    })
    .await;
    eventually("the third run is queued", || {
        h.runtime
            .facts(&third)
            .is_some_and(|facts| facts.run().status == RunStatus::Queued)
    })
    .await;

    gate.notify_one();
    h.ended(first).await;
    h.ended(second).await;
    h.ended(third).await;

    let system_prompts: Vec<_> = h
        .configs_prepared()
        .into_iter()
        .map(|config| config.agent.system_prompt)
        .collect();
    assert_eq!(
        system_prompts,
        [
            "You answer.\n\nAnswer in French.",
            "You answer.\n\nAnswer in German.",
            "You answer.",
        ]
    );
    assert_eq!(
        h.journaled_instructions(&s, second).await,
        Some(instructions("Answer in German."))
    );
    assert_eq!(h.journaled_instructions(&s, third).await, None);
}
