//! Tool limit tests: a run's calls past its agent's `[agent.tool_limits]`
//! get a tool error and the run goes on, and the calls a run has made under
//! a limit can be worked out from its journal alone.

use std::sync::atomic::{AtomicUsize, Ordering};

use aura_config::ToolLimits;
use aura_events::agent::ToolOutcome;

use super::*;
use crate::builder::PreparedAgent;
use crate::config::AgentBuildContext;
use crate::orchestration::ScriptedToolCall;
use crate::provider_agent::BuilderState;
use crate::run_context::BoundRun;

/// A native tool that counts the times it ran.
#[derive(Clone)]
struct CountingTool {
    name: &'static str,
    runs: Arc<AtomicUsize>,
}

impl rig::tool::Tool for CountingTool {
    const NAME: &'static str = "counting_tool";
    type Error = rig::tool::ToolError;
    type Args = serde_json::Value;
    type Output = String;

    fn name(&self) -> String {
        self.name.to_owned()
    }

    async fn definition(&self, _prompt: String) -> rig::completion::ToolDefinition {
        rig::completion::ToolDefinition {
            name: self.name.to_owned(),
            description: "counts its runs".to_owned(),
            parameters: serde_json::json!({"type": "object", "properties": {}}),
        }
    }

    async fn call(&self, _args: serde_json::Value) -> Result<String, Self::Error> {
        self.runs.fetch_add(1, Ordering::SeqCst);
        Ok(format!("{} ran", self.name))
    }
}

fn tool_limits(toml: &str) -> ToolLimits {
    let config = aura_config::load_config_from_str(&format!(
        "[agent]\nname = \"a\"\nsystem_prompt = \"p\"\n\n[agent.llm]\nprovider = \"openai\"\n\
         api_key = \"test\"\nmodel = \"gpt-4o\"\n\n[agent.tool_limits]\n{toml}"
    ))
    .expect("the config loads");
    config.agent.tool_limits
}

/// A prepared agent over a model playing `turns`, with `tools` as its
/// native run tools behind the tool limits `limits`, placed as `prepare`
/// places them. The slot it hands back holds each run the agent serves.
async fn limited_agent(
    limits: ToolLimits,
    turns: Vec<ScriptedTurn>,
    tools: Vec<CountingTool>,
) -> (Arc<PreparedAgent>, Arc<BoundRun>) {
    let run = Arc::new(BoundRun::default());
    let mut build_context = AgentBuildContext::default();
    build_context.agent.tool_limits = limits;
    build_context.add_tool_limit_layer(&run);
    let state = BuilderState::new(
        &build_context.agent_labels(),
        rig::agent::AgentBuilder::new(ScriptedCompletionModel::new(turns)),
    );
    let agent = PreparedAgent::add_all_tools(
        state,
        &build_context,
        &None,
        &run,
        tools
            .into_iter()
            .map(|tool| Box::new(tool) as Box<dyn rig::tool::ToolDyn>)
            .collect(),
    )
    .await
    .expect("the tools are added")
    .build();
    let mut prepared = prepared_agent(
        ProviderAgent::Scripted(agent),
        ForwardedHeaders::default(),
        None,
    );
    prepared.turn_nudge = None;
    prepared.run = Arc::clone(&run);
    (Arc::new(prepared), run)
}

fn call(id: &str, tool: &str) -> ScriptedToolCall {
    ScriptedToolCall::new(id, tool, serde_json::json!({}))
}

/// The outcome the journal records for the tool call `id`.
fn outcome_of<'a>(events: &'a [Arc<SessionEvent>], id: &str) -> &'a ToolOutcome {
    events
        .iter()
        .find_map(|event| match &event.payload {
            SessionEventPayload::Agent(AgentEvent {
                payload:
                    AgentEventPayload::ToolComplete {
                        tool_call_id,
                        outcome,
                        ..
                    },
                ..
            }) if tool_call_id.as_str() == id => Some(outcome),
            _ => None,
        })
        .unwrap_or_else(|| panic!("the journal completes call {id}"))
}

/// The calls the journal says a run asked for under the limit written as
/// `pattern`: its `ToolRequested` events whose tool the pattern matches.
fn calls_under_from_journal(events: &[Arc<SessionEvent>], run: RunId, pattern: &str) -> u32 {
    let pattern = aura_config::GlobPattern::new(pattern).expect("a pattern");
    let calls = events
        .iter()
        .filter(|event| event.run_id == Some(run))
        .filter(|event| match &event.payload {
            SessionEventPayload::Agent(AgentEvent {
                payload: AgentEventPayload::ToolRequested { tool_name, .. },
                ..
            }) => pattern.matches(None, tool_name.as_str()),
            _ => false,
        })
        .count();
    u32::try_from(calls).expect("a small count")
}

/// A run that calls a limited tool one time more than its limit gets a tool
/// error for that call and finishes. A tool no limit names runs every time
/// it is called. The calls the journal shows under the limit are the
/// runtime's count.
#[tokio::test]
async fn a_call_past_its_limit_gets_a_tool_error_and_the_run_finishes() {
    let lookups = Arc::new(AtomicUsize::new(0));
    let searches = Arc::new(AtomicUsize::new(0));
    let (prepared, bound) = limited_agent(
        tool_limits("\"look*\" = 2"),
        vec![
            ScriptedTurn::tool_calls(vec![
                call("call_0", "lookup"),
                call("call_1", "search"),
                call("call_2", "lookup"),
                call("call_3", "search"),
                call("call_4", "lookup"),
                call("call_5", "search"),
            ]),
            ScriptedTurn::text("done"),
        ],
        vec![
            CountingTool {
                name: "lookup",
                runs: Arc::clone(&lookups),
            },
            CountingTool {
                name: "search",
                runs: Arc::clone(&searches),
            },
        ],
    )
    .await;
    let h = harness(TestPreparer::new(&["a"], vec![Prepared::Ready(prepared)]));

    let run = h.runtime.start(on_session("s1", "q")).await.unwrap();
    h.ended(run).await;
    let events = h.journal(&SessionId::new("s1").unwrap()).await;

    assert_eq!(
        kinds(&events).last(),
        Some(&"finished"),
        "{:?}",
        kinds(&events)
    );
    assert_eq!(
        lookups.load(Ordering::SeqCst),
        2,
        "the calls up to the limit ran"
    );
    assert_eq!(
        searches.load(Ordering::SeqCst),
        3,
        "the unlimited tool ran every time"
    );
    for id in ["call_0", "call_2", "call_1", "call_3", "call_5"] {
        assert!(
            matches!(outcome_of(&events, id), ToolOutcome::Success { .. }),
            "{id}: {:?}",
            outcome_of(&events, id)
        );
    }
    let ToolOutcome::Failure { error } = outcome_of(&events, "call_4") else {
        panic!(
            "the call past the limit fails: {:?}",
            outcome_of(&events, "call_4")
        );
    };
    assert!(error.contains("`lookup` was not called"), "{error}");
    assert!(
        error.contains("tool limit `look*` allows 2 calls per run"),
        "{error}"
    );

    let counted = bound
        .get()
        .expect("the agent's slot holds the run")
        .calls_per_tool_limit()
        .calls_under("look*");
    assert_eq!(counted, 3);
    assert_eq!(calls_under_from_journal(&events, run, "look*"), counted);
}

/// Each run starts a count of its own: the limit is per run, not per agent.
#[tokio::test]
async fn a_new_run_on_the_same_prepared_agent_starts_a_fresh_count() {
    let lookups = Arc::new(AtomicUsize::new(0));
    let (prepared, bound) = limited_agent(
        tool_limits("lookup = 1"),
        vec![
            ScriptedTurn::tool_calls(vec![call("call_0", "lookup")]),
            ScriptedTurn::text("first"),
            ScriptedTurn::tool_calls(vec![call("call_1", "lookup")]),
            ScriptedTurn::text("second"),
        ],
        vec![CountingTool {
            name: "lookup",
            runs: Arc::clone(&lookups),
        }],
    )
    .await;
    let h = harness(TestPreparer::new(
        &["a"],
        vec![
            Prepared::Ready(Arc::clone(&prepared)),
            Prepared::Ready(prepared),
        ],
    ));

    let first = h.runtime.start(on_session("s1", "q")).await.unwrap();
    h.ended(first).await;
    let second = h.runtime.start(on_session("s1", "q")).await.unwrap();
    h.ended(second).await;
    let events = h.journal(&SessionId::new("s1").unwrap()).await;

    assert_eq!(lookups.load(Ordering::SeqCst), 2, "each run's one call ran");
    assert!(matches!(
        outcome_of(&events, "call_1"),
        ToolOutcome::Success { .. }
    ));
    let counted = bound
        .get()
        .expect("the agent's slot holds the second run")
        .calls_per_tool_limit()
        .calls_under("lookup");
    assert_eq!(counted, 1);
    assert_eq!(calls_under_from_journal(&events, second, "lookup"), counted);
}
