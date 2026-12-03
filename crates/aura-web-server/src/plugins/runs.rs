//! Runs and plugins: a session's turns on this pod, the runs a plugin
//! starts, and the plugin tools any run gets.

use std::collections::HashMap;
use std::panic::AssertUnwindSafe;
use std::pin::Pin;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use aura::journal::JournalItem;
use aura::runtime::{Attach, AttachError, Caller, RunTarget, SettledRun, StartRun, Subscription};
use aura::{RunTool, RunToolFactory, ToolDyn, ToolError};
use aura_config::PluginId;
use aura_events::agent::AgentEventPayload;
use aura_events::run::{LifecycleEvent, Liveness, LivenessPolicy, RunEnding, SessionEventPayload};
use aura_plugin::{
    ChatRole, RunDescription, RunHandle, RunId, RunInfo, RunOrigin, RunOutcome, RunScope,
    SessionEvent, SessionId, SessionTurn, StartError, ToolCall, ToolFailure, ToolSpec,
};
use futures_util::{FutureExt, StreamExt};
use tokio::sync::{OwnedMutexGuard, mpsc, oneshot};
use tracing::Instrument;

use super::Shared;
use super::instance::{CALL_TOOL_TIMEOUT, Instance};
use crate::types::ActiveRequestGuard;

/// How long a run's outcome waits for events the subscription already holds
/// once the runtime has settled the run.
const SETTLE_READ: Duration = Duration::from_secs(1);

/// Each session's turn on this pod.
#[derive(Default)]
pub(crate) struct Turns(Mutex<HashMap<SessionId, Arc<tokio::sync::Mutex<()>>>>);

pub(crate) struct TurnGuard {
    turns: Arc<Turns>,
    session: SessionId,
    lock: Option<OwnedMutexGuard<()>>,
}

impl Turns {
    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<SessionId, Arc<tokio::sync::Mutex<()>>>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The session's turn. Callers get the turn in the order they call,
    /// since tokio's mutex queues its waiters first in, first out. The guard
    /// exists while the caller waits, so a caller dropped midway still
    /// removes the entry.
    pub(crate) async fn take(self: &Arc<Self>, session: &SessionId) -> TurnGuard {
        let turn = Arc::clone(self.lock().entry(session.clone()).or_default());
        let mut guard = TurnGuard {
            turns: Arc::clone(self),
            session: session.clone(),
            lock: None,
        };
        guard.lock = Some(turn.lock_owned().await);
        guard
    }
}

impl Drop for TurnGuard {
    /// Lets the turn go, and removes the session's entry once nothing holds
    /// or waits for its turn.
    fn drop(&mut self) {
        drop(self.lock.take());
        let mut turns = self.turns.lock();
        if turns
            .get(&self.session)
            .is_some_and(|turn| Arc::strong_count(turn) == 1)
        {
            turns.remove(&self.session);
        }
    }
}

/// The outcome a run's terminal event stands for, with `completed` the text
/// of the run's `Completed` event. `None` for an event that does not end a
/// run.
pub(crate) fn outcome_of(ending: &LifecycleEvent, completed: Option<&str>) -> Option<RunOutcome> {
    Some(match ending.ending()? {
        RunEnding::Finished => match completed {
            Some(content) => RunOutcome::Completed {
                content: content.to_owned(),
            },
            None => RunOutcome::Failed {
                message: "the run finished without a final answer".to_owned(),
            },
        },
        RunEnding::Cancelled { cause, .. } => RunOutcome::Cancelled { cause },
        RunEnding::Failed { error } => RunOutcome::Failed { message: error },
        RunEnding::Parked => RunOutcome::Failed {
            message: "the run parked for an approval, which a plugin run cannot get".to_owned(),
        },
    })
}

fn settled_outcome(
    settled: Option<SettledRun>,
    completed: Option<&str>,
    shutting_down: bool,
) -> RunOutcome {
    settled
        .and_then(|settled| settled.ending)
        .and_then(|ending| outcome_of(&ending, completed))
        .unwrap_or_else(|| {
            if shutting_down {
                RunOutcome::Cancelled {
                    cause: aura_plugin::CancelCause::Shutdown,
                }
            } else {
                RunOutcome::Failed {
                    message: "the runtime let the run go without an ending".to_owned(),
                }
            }
        })
}

/// Reads `run`'s events off `subscription` into `events` and works out how
/// the run ended. The journal decides when it holds the run's ending.
/// Otherwise, once the runtime settles the run, whatever the subscription
/// already holds is read for up to [`SETTLE_READ`] before the ending the
/// runtime returns decides. A gap makes the run a failure, unless it comes
/// before the run's `Started` and `Started` arrives: the subscription attaches
/// before an earlier run on the session ends, so such a gap holds only that
/// run's events.
///
/// The runtime records a run's ending on its `span` only once its agent is
/// prepared, so the ending of a run that never started is recorded here.
pub(crate) async fn follow_run(
    shared: Arc<Shared>,
    run: RunId,
    span: tracing::Span,
    mut subscription: Subscription,
    events: mpsc::UnboundedSender<SessionEvent>,
) -> RunOutcome {
    let settled = shared.runtime.settled(&run);
    tokio::pin!(settled);
    let mut settled_run: Option<Option<SettledRun>> = None;
    let read_until = tokio::time::sleep(Duration::MAX);
    tokio::pin!(read_until);
    let mut completed: Option<String> = None;
    let mut gap = false;
    let mut gap_before_start = false;
    let mut started = false;
    let mut ending: Option<RunEnding> = None;
    let mut ended: Option<RunOutcome> = None;
    loop {
        tokio::select! {
            biased;
            item = subscription.next() => match item {
                None => break,
                Some(JournalItem::Gap { .. }) if started => gap = true,
                Some(JournalItem::Gap { .. }) => gap_before_start = true,
                Some(JournalItem::Unknown { .. }) => {}
                Some(JournalItem::Event(event)) if event.run_id == Some(run) => {
                    if let SessionEventPayload::Agent(agent) = &event.payload
                        && let AgentEventPayload::Completed { content, .. } = &agent.payload
                    {
                        completed = Some(content.clone());
                    }
                    if !events.is_closed() {
                        let _ = events.send(event.as_ref().clone());
                    }
                    if let SessionEventPayload::Lifecycle(lifecycle) = &event.payload {
                        started |= matches!(lifecycle, LifecycleEvent::Started { .. });
                        if let Some(outcome) = outcome_of(lifecycle, completed.as_deref()) {
                            ending = lifecycle.ending();
                            ended = Some(outcome);
                            break;
                        }
                    }
                }
                Some(JournalItem::Event(_)) => {}
            },
            settled = &mut settled, if settled_run.is_none() => {
                settled_run = Some(settled);
                read_until
                    .as_mut()
                    .reset(tokio::time::Instant::now() + SETTLE_READ);
            }
            () = &mut read_until, if settled_run.is_some() => break,
        }
    }
    drop(subscription);
    let outcome = match ended {
        Some(outcome) => outcome,
        None => {
            let settled = match settled_run {
                Some(settled) => settled,
                None => settled.await,
            };
            ending = settled
                .as_ref()
                .and_then(|settled| settled.ending.as_ref()?.ending());
            settled_outcome(
                settled,
                completed.as_deref(),
                shared.shutdown.is_cancelled(),
            )
        }
    };
    if !started {
        record_unstarted(&span, ending, &outcome);
    }
    if gap || (gap_before_start && !started) {
        return RunOutcome::Failed {
            message: "the run's events had a gap".to_owned(),
        };
    }
    outcome
}

/// Records on `span` how a run that never started ended. The run's `ending`
/// decides, and the `outcome` the host gave it stands in for a run the
/// runtime let go without one.
fn record_unstarted(span: &tracing::Span, ending: Option<RunEnding>, outcome: &RunOutcome) {
    let ending = ending.or_else(|| match outcome {
        RunOutcome::Cancelled { cause } => Some(RunEnding::Cancelled {
            cause: *cause,
            reason: None,
        }),
        RunOutcome::Failed { message } => Some(RunEnding::Failed {
            error: message.clone(),
        }),
        _ => None,
    });
    if let Some(ending) = &ending {
        aura::runtime::record_ending(span, ending);
    }
}

pub struct PluginRun {
    pub run_id: RunId,
    pub run_tools: RunToolFactory,
    guidance: Option<String>,
}

impl PluginRun {
    /// A run that no plugin gives a tool.
    pub(crate) fn without_plugins(run_id: RunId) -> Self {
        Self {
            run_id,
            run_tools: aura::no_run_tools(),
            guidance: None,
        }
    }

    /// What the run's scopes tell every agent of the run, for its run
    /// prompt.
    pub fn guidance(&self) -> Option<&str> {
        self.guidance.as_deref()
    }
}

struct PluginTool {
    instance: Arc<Instance>,
    /// The instance's scope for the run.
    scope: Arc<dyn RunScope>,
    spec: Arc<ToolSpec>,
}

impl ToolDyn for PluginTool {
    fn name(&self) -> String {
        self.spec.name.clone()
    }

    fn definition<'a>(
        &'a self,
        _prompt: String,
    ) -> Pin<Box<dyn Future<Output = aura::RigToolDefinition> + Send + 'a>> {
        Box::pin(async move {
            aura::RigToolDefinition {
                name: self.spec.name.clone(),
                description: self.spec.description.clone(),
                parameters: self.spec.parameters.clone(),
            }
        })
    }

    fn call<'a>(
        &'a self,
        args: String,
    ) -> Pin<Box<dyn Future<Output = Result<String, ToolError>> + Send + 'a>> {
        let name = self.spec.name.clone();
        let span = tracing::info_span!(
            "plugin.tool_call",
            tool.name = %name,
            tool.namespace = %self.instance.id,
            agent = %self.instance.agent.id,
        );
        Box::pin(
            async move {
                let span = tracing::Span::current();
                let args: serde_json::Value =
                    serde_json::from_str(&args).map_err(ToolError::JsonError)?;
                record_input(&span, &args);
                let result = self.dispatch(&name, args).await;
                record_result(&span, &result);
                match result {
                    Ok(value) => Ok(serde_json::to_string(&value).map_err(ToolError::JsonError)?),
                    Err(failure) => Err(ToolError::ToolCallError(Box::new(failure))),
                }
            }
            .instrument(span),
        )
    }
}

impl PluginTool {
    async fn dispatch(
        &self,
        name: &str,
        args: serde_json::Value,
    ) -> Result<serde_json::Value, ToolFailure> {
        let call = ToolCall {
            name: name.to_owned(),
            args,
        };
        let called = AssertUnwindSafe(self.scope.call_tool(call)).catch_unwind();
        match tokio::time::timeout(CALL_TOOL_TIMEOUT, called).await {
            Ok(Ok(result)) => result,
            Ok(Err(panic)) => Err(ToolFailure::new(format!(
                "{name} panicked: {}",
                aura::runtime::panic_message(&*panic)
            ))),
            Err(_) => Err(ToolFailure::new(format!(
                "{name} timed out after {} s",
                CALL_TOOL_TIMEOUT.as_secs()
            ))),
        }
    }
}

fn record_input(span: &tracing::Span, args: &serde_json::Value) {
    if let serde_json::Value::Object(map) = args {
        aura::logging::set_span_attribute(
            span,
            aura::logging::ATTR_TOOL_PARAMETERS_COUNT,
            map.len() as i64,
        );
    }
    if aura::logging::should_record_content() {
        aura::logging::set_span_attribute(
            span,
            aura::logging::ATTR_TOOL_PARAMETERS,
            aura::logging::truncate_for_otel(&args.to_string()),
        );
    }
}

fn record_result(span: &tracing::Span, result: &Result<serde_json::Value, ToolFailure>) {
    match result {
        Ok(value) => {
            aura::logging::set_span_ok(span);
            if aura::logging::should_record_content() {
                aura::logging::set_span_attribute(
                    span,
                    aura::logging::ATTR_TOOL_RESULT,
                    aura::logging::truncate_for_otel(&value.to_string()),
                );
            }
        }
        Err(failure) => aura::logging::set_span_error(span, failure.message.clone()),
    }
}

impl Shared {
    /// Calls `begin_run` on each instance of `agent` that gives `run.origin`
    /// a tool, and returns their tools as one factory with their scopes'
    /// guidance, in the agent's plugin order and separated by blank lines.
    /// `own` is the starting instance's entry id and scope, which
    /// stands in for that instance's `begin_run`. A failed `begin_run`
    /// refuses the run.
    pub(crate) async fn begin_runs(
        &self,
        agent: &str,
        run: RunInfo,
        mut own: Option<(PluginId, Arc<dyn RunScope>)>,
    ) -> Result<PluginRun, StartError> {
        let giving: Vec<(Arc<Instance>, Vec<Arc<ToolSpec>>)> = self
            .instances_of(agent)
            .map(|instance| (Arc::clone(instance), instance.tools(&run.origin)))
            .filter(|(_, tools)| !tools.is_empty())
            .collect();
        let begun = futures_util::future::join_all(giving.iter().map(|(instance, _)| {
            let own = own
                .take_if(|(id, _)| *id == instance.id)
                .map(|(_, scope)| scope);
            let run = run.clone();
            async move {
                match own {
                    Some(scope) => Ok(scope),
                    None => instance.begin_run(run).await,
                }
            }
        }))
        .await;

        let mut refusal = None;
        let mut guidance = Vec::new();
        let mut tools = Vec::new();
        for ((instance, specs), begun) in giving.into_iter().zip(begun) {
            let scope = match begun {
                Ok(scope) => {
                    guidance.extend(
                        instance
                            .guidance(&*scope, run.run_id)
                            .filter(|text| !text.trim().is_empty()),
                    );
                    scope
                }
                Err(error) => {
                    tracing::warn!(
                        plugin = %instance.id,
                        agent = %instance.agent.id,
                        run_id = %run.run_id,
                        %error,
                        "plugin begin_run failed"
                    );
                    refusal.get_or_insert_with(|| StartError::Failed {
                        message: format!("plugin `{}` refused the run: {error}", instance.id),
                    });
                    continue;
                }
            };
            tools.extend(
                specs
                    .into_iter()
                    .map(|spec| (Arc::clone(&instance), scope.clone(), spec)),
            );
        }
        if let Some(refusal) = refusal {
            return Err(refusal);
        }

        let run_tools: RunToolFactory = Arc::new(move || {
            tools
                .iter()
                .map(|(instance, scope, spec)| {
                    let tool = PluginTool {
                        instance: Arc::clone(instance),
                        scope: Arc::clone(scope),
                        spec: Arc::clone(spec),
                    };
                    RunTool::new(Box::new(tool)).with_namespace(instance.id.clone())
                })
                .collect()
        });
        Ok(PluginRun {
            run_id: run.run_id,
            run_tools,
            guidance: (!guidance.is_empty()).then(|| guidance.join("\n\n")),
        })
    }

    /// Starts a run that the instance `instance` asked for, on the turn's
    /// session, with every scope's guidance after the run's own run prompt,
    /// and logs every refusal but shutdown. See
    /// [`aura_plugin::Host::start_run`].
    pub(crate) async fn start_run(
        self: &Arc<Self>,
        instance: &Arc<Instance>,
        turn: &SessionTurn,
        run: RunDescription,
    ) -> Result<RunHandle, StartError> {
        let started = self.try_start_run(instance, turn, run).await;
        if let Err(StartError::Failed { message }) = &started {
            tracing::error!(
                plugin = %instance.id,
                agent = %instance.agent.id,
                error = %message,
                "plugin run refused"
            );
        }
        started
    }

    /// Refuses a session outside the instance's own prefix, and any run of
    /// an agent with a `[hitl]` block, before a scope begins. The instance
    /// holds the run from just before the runtime starts it until its
    /// outcome is known, so `cancel_run` can stop it. Once the run is
    /// started, logs its ending when it ends.
    async fn try_start_run(
        self: &Arc<Self>,
        instance: &Arc<Instance>,
        turn: &SessionTurn,
        run: RunDescription,
    ) -> Result<RunHandle, StartError> {
        let run_id = run.run_id.unwrap_or_else(RunId::mint);
        let session = turn.session().id();
        let prefix = instance.session_prefix();
        let refused = if !session.as_str().starts_with(&prefix) {
            Some(format!(
                "session `{session}` is outside the instance's prefix `{prefix}`"
            ))
        } else if instance.agent.has_hitl {
            Some(format!(
                "agent `{}` has a [hitl] block, and a plugin run has nobody to approve a gated \
                 tool",
                instance.agent.id
            ))
        } else {
            None
        };
        if let Some(message) = refused {
            return Err(StartError::Failed { message });
        }

        let RunDescription {
            prompt,
            history,
            run_prompt,
            scope,
            trace_fields,
            run_id: _,
        } = run;
        let plugin_run = self
            .begin_runs(
                &instance.agent.id,
                RunInfo {
                    run_id,
                    origin: RunOrigin::Plugin {
                        id: instance.id.to_string(),
                    },
                },
                scope.map(|scope| (instance.id.clone(), scope)),
            )
            .await?;

        let subscription = match self.runtime.attach(session, Attach::collecting()).await {
            Ok(subscription) => subscription,
            Err(refused) => {
                let refused = match refused {
                    AttachError::ShuttingDown => StartError::ShuttingDown,
                    other => StartError::Failed {
                        message: other.to_string(),
                    },
                };
                return Err(refused);
            }
        };

        let (span, trace_fields) = run_span(instance.plugin, &trace_fields);
        let run_prompt = [run_prompt.as_deref(), plugin_run.guidance()]
            .into_iter()
            .flatten()
            .collect::<Vec<_>>()
            .join("\n\n");
        span.record("run.id", tracing::field::display(run_id));
        let history: Vec<aura::Message> = history
            .iter()
            .map(|turn| match turn.role {
                ChatRole::User => aura::Message::user(&turn.text),
                ChatRole::Assistant => aura::Message::assistant(&turn.text),
            })
            .collect();
        let start = || StartRun {
            agent: Some(instance.agent.id.clone()),
            req_headers: None,
            client_tools: None,
            run_tools: Arc::clone(&plugin_run.run_tools),
            target: RunTarget::Session(session.clone()),
            run_id: Some(run_id),
            continues: None,
            prompt: prompt.clone(),
            run_prompt: (!run_prompt.is_empty()).then(|| run_prompt.clone()),
            history: history.clone(),
            timeout: self.streaming_timeout,
            liveness: Liveness {
                policy: LivenessPolicy::Continue,
                grace: Duration::ZERO,
            },
            caller: Some(Caller::default()),
            skill_memory: false,
            span: span.clone(),
        };
        // The runtime writes a run's ending before it frees the session, so
        // the turn may come while the run that held it is still live.
        let started = loop {
            match self.runtime.start(start()).await {
                Err(aura::runtime::StartError::RunInProgress(live)) => {
                    self.runtime.settled(&live).await;
                }
                started => break started,
            }
        };
        if let Err(refused) = started {
            drop(subscription);
            aura::logging::set_span_error(&span, refused.to_string());
            let refused = match refused {
                aura::runtime::StartError::ShuttingDown => StartError::ShuttingDown,
                other => StartError::Failed {
                    message: other.to_string(),
                },
            };
            return Err(refused);
        }
        // Nothing from here to the return awaits, so a caller that drops
        // this future once the runtime has taken the run never leaves it
        // started unawares.
        let held = instance.hold_run(run_id);
        tracing::info!(
            run.id = %run_id,
            plugin = %instance.id,
            agent = %instance.agent.id,
            fields = %trace_fields,
            "plugin run started"
        );

        let (events_tx, events) = mpsc::unbounded_channel();
        let (outcome_tx, outcome) = oneshot::channel();
        let shared = Arc::clone(self);
        let (plugin, agent) = (instance.id.clone(), instance.agent.id.clone());
        let active = ActiveRequestGuard::waiting(Arc::clone(&self.tracker));
        self.tracker.track_task(tokio::spawn(async move {
            let _active = active;
            let outcome = follow_run(shared, run_id, span, subscription, events_tx).await;
            drop(held);
            log_ending(run_id, &plugin, &agent, &outcome);
            let _ = outcome_tx.send(outcome);
        }));
        Ok(RunHandle::new(run_id, events, outcome))
    }
}

/// Logs how a plugin run ended, with its `run.id`, plugin and agent.
pub(super) fn log_ending(run_id: RunId, plugin: &str, agent: &str, outcome: &RunOutcome) {
    match outcome {
        RunOutcome::Completed { .. } => tracing::debug!(
            run.id = %run_id,
            plugin = %plugin,
            agent = %agent,
            "plugin run completed"
        ),
        RunOutcome::Cancelled { cause } => tracing::warn!(
            run.id = %run_id,
            plugin = %plugin,
            agent = %agent,
            %cause,
            "plugin run cancelled"
        ),
        RunOutcome::Failed { message } => tracing::error!(
            run.id = %run_id,
            plugin = %plugin,
            agent = %agent,
            error = %message,
            "plugin run failed"
        ),
    }
}

/// The run's `agent.stream` root, with each trace field as an attribute
/// under the plugin's name, so a plugin cannot overwrite the run's own
/// attributes, and the fields as `key=value` pairs. The pairs go in the
/// span's `plugin.fields`, so every log line within the run carries them,
/// and are returned for the start's own log line.
pub(super) fn run_span(plugin: &str, fields: &[(String, String)]) -> (tracing::Span, String) {
    let span = tracing::info_span!(
        parent: None,
        "agent.stream",
        run.id = tracing::field::Empty,
        plugin.fields = tracing::field::Empty,
    );
    let mut pairs = Vec::new();
    for (key, value) in fields {
        let key = format!("{plugin}.{key}");
        pairs.push(format!("{key}={value}"));
        aura::logging::set_span_attribute(&span, key, value.clone());
    }
    let pairs = pairs.join(" ");
    if !pairs.is_empty() {
        span.record("plugin.fields", tracing::field::display(&pairs));
    }
    (span, pairs)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn holders(turns: &Turns, session: &SessionId) -> usize {
        turns.lock().get(session).map_or(0, Arc::strong_count)
    }

    async fn until_holders(turns: &Turns, session: &SessionId, count: usize) {
        while holders(turns, session) < count {
            tokio::task::yield_now().await;
        }
    }

    #[tokio::test]
    async fn turns_go_in_the_order_take_is_called() {
        let turns = Arc::new(Turns::default());
        let session = SessionId::new("probe:A1:C1").unwrap();
        let first = turns.take(&session).await;
        let order = Arc::new(Mutex::new(Vec::new()));
        let mut waiting = Vec::new();
        for (queued, name) in ["b", "c", "d"].into_iter().enumerate() {
            waiting.push(tokio::spawn({
                let (turns, session, order) =
                    (Arc::clone(&turns), session.clone(), Arc::clone(&order));
                async move {
                    let turn = turns.take(&session).await;
                    order.lock().unwrap().push(name);
                    drop(turn);
                }
            }));
            until_holders(&turns, &session, queued + 3).await;
        }

        drop(first);
        for waiter in waiting {
            waiter.await.unwrap();
        }

        assert_eq!(*order.lock().unwrap(), ["b", "c", "d"]);
    }

    #[tokio::test]
    async fn a_session_entry_goes_once_nothing_holds_or_waits_for_its_turn() {
        let turns = Arc::new(Turns::default());
        let session = SessionId::new("probe:A1:C1").unwrap();
        let first = turns.take(&session).await;
        let waiting = tokio::spawn({
            let (turns, session) = (Arc::clone(&turns), session.clone());
            async move { turns.take(&session).await }
        });
        until_holders(&turns, &session, 3).await;

        drop(first);
        assert!(
            turns.lock().contains_key(&session),
            "a waiting turn keeps the entry"
        );
        let second = waiting.await.unwrap();
        drop(second);

        assert!(turns.lock().is_empty());
    }

    #[tokio::test]
    async fn a_waiter_dropped_after_the_holder_removes_the_entry() {
        let turns = Arc::new(Turns::default());
        let session = SessionId::new("probe:A1:C1").unwrap();
        let first = turns.take(&session).await;
        let waiting = tokio::spawn({
            let (turns, session) = (Arc::clone(&turns), session.clone());
            async move { turns.take(&session).await }
        });
        until_holders(&turns, &session, 3).await;

        drop(first);
        waiting.abort();
        assert!(waiting.await.is_err_and(|error| error.is_cancelled()));

        assert!(turns.lock().is_empty());
    }

    #[test]
    fn a_run_let_go_without_an_ending_failed_unless_shutdown_stopped_it() {
        assert_eq!(
            settled_outcome(None, Some("done"), false),
            RunOutcome::Failed {
                message: "the runtime let the run go without an ending".to_owned()
            }
        );
        assert_eq!(
            settled_outcome(None, None, true),
            RunOutcome::Cancelled {
                cause: aura_plugin::CancelCause::Shutdown
            }
        );
    }
}
